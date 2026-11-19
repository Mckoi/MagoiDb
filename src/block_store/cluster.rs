//! A [`BlockStore`] whose blocks are allocations replicated on block servers.
//!
//! The client asks the lookup service for an open block and writes each allocation to
//! every server in that block's set. A write counts only once every server has
//! acknowledged it. If any server refuses or does not answer, the client writes the
//! same bytes to another block under a new id, and the copies left behind are
//! orphans that nobody reads. A key the client returns can therefore be read from any
//! server in the set.
//!
//! The client picks each allocation's id itself: the block, its own `client_id` and a
//! sequence number. It caches what it writes and reads, and since allocations never
//! change, nothing in the cache goes stale.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::time::Duration;

use super::{BlockKey, BlockStore, BlockStoreError};
use crate::transport::Endpoint;
use crate::wire::chunk::{self, Codec};
use crate::wire::{
    AllocId, MAX_PAYLOAD, Message, NodeId, RejectReason, Time, allocation_checksum, crc32c,
    decode_frame, encode_frame,
};

/// Settings of a client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientConfig {
    /// How long to wait for a reply before sending a request again.
    pub request_timeout: Duration,
    /// How many times a request is sent before giving up on it, and how many blocks
    /// may fail to store an allocation before its write fails. A block that stored
    /// others of the same window and then had no room for it does not count: that is
    /// the window running on into the next block.
    pub max_attempts: usize,
    /// The most bytes of allocations kept in the cache.
    pub cache_budget: usize,
    /// Whether to ask servers for the allocations stored beside the one read.
    pub neighbours: bool,
    /// The most bytes of allocations that [`write_many`](BlockStore::write_many) sends
    /// at once, as one window. It is best no larger than the gap between the servers'
    /// soft and hard limits, so that a window that reaches a block's soft limit rarely
    /// runs past the hard one.
    pub max_in_flight: usize,
}

impl Default for ClientConfig {
    /// A 5-second timeout, 3 attempts, a 16 MiB cache and windows of 4 MiB.
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(5),
            max_attempts: 3,
            cache_budget: 16 << 20,
            neighbours: true,
            max_in_flight: 4 << 20,
        }
    }
}

/// Counts of what a client has done.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientStats {
    /// Writes that returned a key.
    pub writes: u64,
    /// Groups of allocations sent to a block's servers together: one for each block
    /// that a window of writes tried, and one for each single write.
    pub batches: u64,
    /// Times a write gave up on a block and moved to another.
    pub moved_on: u64,
    /// Blocks the client reported full.
    pub full_blocks: u64,
    /// Reads answered from the cache.
    pub cache_hits: u64,
    /// Reads that went to a server.
    pub cache_misses: u64,
    /// Allocations that arrived beside the one read, in a chunk of a sealed block.
    pub neighbours_received: u64,
    /// Reads answered by an allocation that arrived as a neighbour.
    pub neighbours_used: u64,
}

/// A [`BlockStore`] backed by block servers, reached through an [`Endpoint`].
///
/// It is used from one thread, like the B-tree: [`read`](BlockStore::read) takes
/// `&self` but sends messages and fills the cache, so the client's state sits in a
/// `RefCell`. [`free`](BlockStore::free) is not supported.
pub struct ClusterBlockStore<E: Endpoint> {
    client: RefCell<Client<E>>,
}

impl<E: Endpoint> ClusterBlockStore<E> {
    /// A client that talks to the lookup service at `lookup`. It registers, and so gets
    /// its `client_id`, on its first write.
    pub fn new(endpoint: E, lookup: NodeId, config: ClientConfig) -> Self {
        Self {
            client: RefCell::new(Client {
                endpoint,
                lookup,
                cache: Cache::new(config.cache_budget),
                config,
                client_id: None,
                next_request: 0,
                current: None,
                full: None,
                next_seq: HashMap::new(),
                sets: HashMap::new(),
                read_turn: 0,
                stats: ClientStats::default(),
            }),
        }
    }

    pub fn stats(&self) -> ClientStats {
        self.client.borrow().stats
    }

    /// This client's id, once it has registered.
    pub fn client_id(&self) -> Option<u32> {
        self.client.borrow().client_id
    }
}

impl<E: Endpoint> fmt::Debug for ClusterBlockStore<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let client = self.client.borrow();
        f.debug_struct("ClusterBlockStore")
            .field("node", &client.endpoint.id())
            .field("client_id", &client.client_id)
            .field("current", &client.current)
            .field("stats", &client.stats)
            .finish_non_exhaustive()
    }
}

impl<E: Endpoint> BlockStore for ClusterBlockStore<E> {
    fn write(&mut self, bytes: &[u8]) -> Result<BlockKey, BlockStoreError> {
        let mut results = self.client.get_mut().write_many(&[bytes]);
        results.pop().expect("one result for one block")
    }

    /// Sends the blocks in windows of up to `max_in_flight` bytes. Each window's
    /// allocations go to their block's servers together, and the client waits for
    /// every reply before it sends the next window.
    fn write_many(&mut self, blocks: &[&[u8]]) -> Vec<Result<BlockKey, BlockStoreError>> {
        self.client.get_mut().write_many(blocks)
    }

    fn read(&self, key: BlockKey) -> Result<Vec<u8>, BlockStoreError> {
        self.client.borrow_mut().read(key)
    }

    /// Always fails: reclaiming space is not designed yet.
    fn free(&mut self, _key: BlockKey) -> Result<(), BlockStoreError> {
        Err(BlockStoreError::Unsupported)
    }
}

struct Client<E> {
    endpoint: E,
    lookup: NodeId,
    config: ClientConfig,
    client_id: Option<u32>,
    next_request: u64,
    /// The block being written to.
    current: Option<u64>,
    /// A block found full, to report in the next `NextBlock`.
    full: Option<u64>,
    /// The next sequence number in each block this client has written to. Kept after
    /// moving on, in case the block is handed out again.
    next_seq: HashMap<u64, u32>,
    /// The server set of each block the client knows.
    sets: HashMap<u64, Vec<NodeId>>,
    cache: Cache,
    /// Where the next read starts in a server set.
    read_turn: usize,
    stats: ClientStats,
}

/// How one allocation of a window went in one block.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// Every server in the set holds it.
    Stored,
    /// A server reported it larger than it accepts: the write fails.
    TooLarge,
    /// A server had no room for it: it goes to another block.
    Full,
    /// A server refused it for another reason, or did not answer: it goes to another
    /// block.
    Failed,
}

/// A result of [`BlockStore::write`].
type WriteResult = Result<BlockKey, BlockStoreError>;

impl<E: Endpoint> Client<E> {
    fn attempts(&self) -> usize {
        self.config.max_attempts.max(1)
    }

    /// Writes the blocks in windows of up to `max_in_flight` bytes, one window at a
    /// time. After a window in which an allocation failed, no other is sent, and the
    /// blocks left get that allocation's error.
    fn write_many(&mut self, blocks: &[&[u8]]) -> Vec<WriteResult> {
        let mut results: Vec<WriteResult> = Vec::with_capacity(blocks.len());
        while results.len() < blocks.len() {
            let start = results.len();
            if blocks[start].len() > MAX_PAYLOAD {
                results.resize(blocks.len(), Err(BlockStoreError::TooLarge));
                break;
            }
            let client_id = match self.register() {
                Ok(client_id) => client_id,
                Err(err) => {
                    results.resize(blocks.len(), Err(err));
                    break;
                }
            };
            let mut end = start + 1;
            let mut bytes = blocks[start].len();
            while let Some(next) = blocks.get(end)
                && next.len() <= MAX_PAYLOAD
                && bytes + next.len() <= self.config.max_in_flight
            {
                bytes += next.len();
                end += 1;
            }
            let window = self.write_window(client_id, &blocks[start..end]);
            let failure = window.iter().find_map(|r| r.as_ref().err().cloned());
            results.extend(window);
            if let Some(err) = failure {
                results.resize(blocks.len(), Err(err));
            }
        }
        results
    }

    /// Writes one window. Each allocation goes to every server in the current block's
    /// set, all of them at once, and those that not every server stored are written
    /// again in another block, under new ids.
    ///
    /// An allocation fails `Unavailable` once `max_attempts` blocks have not stored
    /// it. A block counts against an allocation unless it only ran out of room for it
    /// after storing others of the window: that is the window running on into the next
    /// block, and each such block stores at least one allocation.
    fn write_window(&mut self, client_id: u32, blocks: &[&[u8]]) -> Vec<WriteResult> {
        let attempts = self.attempts();
        let mut results: Vec<Option<WriteResult>> = vec![None; blocks.len()];
        let mut tries = vec![0; blocks.len()];
        let mut count_try = |results: &mut [Option<WriteResult>], i: usize| {
            tries[i] += 1;
            if tries[i] >= attempts {
                results[i] = Some(Err(BlockStoreError::Unavailable));
            }
        };
        let mut failed = None;
        loop {
            let pending: Vec<usize> = (0..blocks.len())
                .filter(|&i| results[i].is_none())
                .collect();
            if pending.is_empty() {
                break;
            }
            let block_id = match self.current {
                Some(block_id) => block_id,
                None => match self.next_block(failed) {
                    Ok((block_id, servers)) => {
                        if !self.create_block(block_id, &servers) {
                            self.stats.moved_on += 1;
                            failed = Some(block_id);
                            for &i in &pending {
                                count_try(&mut results, i);
                            }
                            continue;
                        }
                        self.current = Some(block_id);
                        block_id
                    }
                    Err(err) => {
                        for &i in &pending {
                            results[i] = Some(Err(err.clone()));
                        }
                        break;
                    }
                },
            };
            let seq = self.next_seq.get(&block_id).copied().unwrap_or(0);
            let next = u32::try_from(pending.len())
                .ok()
                .and_then(|n| seq.checked_add(n));
            let Some(next) = next else {
                // The block holds as many allocations from this client as ids allow.
                self.retire(block_id, true);
                for &i in &pending {
                    count_try(&mut results, i);
                }
                continue;
            };
            self.next_seq.insert(block_id, next);
            let ids: Vec<AllocId> = (seq..next)
                .map(|seq| AllocId {
                    block_id,
                    client_id,
                    seq,
                })
                .collect();
            let messages: Vec<Message> = pending
                .iter()
                .zip(&ids)
                .map(|(&i, &id)| Message::WriteTo {
                    alloc_id: id.as_u128(),
                    checksum: allocation_checksum(id, blocks[i]),
                    bytes: blocks[i].to_vec(),
                })
                .collect();
            let (outcomes, full) = self.write_to(block_id, &messages);
            let stored_any = outcomes.contains(&Outcome::Stored);
            for ((&i, &id), &outcome) in pending.iter().zip(&ids).zip(&outcomes) {
                match outcome {
                    Outcome::Stored => {
                        self.stats.writes += 1;
                        self.cache.insert(id.as_u128(), blocks[i], false);
                        results[i] = Some(Ok(BlockKey::from_u128(id.as_u128())));
                    }
                    Outcome::TooLarge => results[i] = Some(Err(BlockStoreError::TooLarge)),
                    // Ran on past the block's room: no try is used.
                    Outcome::Full if stored_any => {}
                    Outcome::Full | Outcome::Failed => count_try(&mut results, i),
                }
            }
            let moving = outcomes
                .iter()
                .any(|o| matches!(o, Outcome::Full | Outcome::Failed));
            if moving {
                self.stats.moved_on += 1;
                if full {
                    self.retire(block_id, true);
                } else {
                    self.retire(block_id, false);
                    failed = Some(block_id);
                }
            } else if full {
                self.retire(block_id, true);
            }
        }
        results
            .into_iter()
            .map(|r| r.expect("every allocation has a result"))
            .collect()
    }

    /// Stops writing to `block_id`, and reports it full in the next `NextBlock` if
    /// `full`.
    fn retire(&mut self, block_id: u64, full: bool) {
        if self.current == Some(block_id) {
            self.current = None;
        }
        if full {
            self.stats.full_blocks += 1;
            self.full = Some(block_id);
        }
    }

    /// Sends each `WriteTo` in `messages` to every server in `block_id`'s set, and
    /// returns how each went, and whether the block is full: a server reported it past
    /// its soft limit, or had no room for an allocation.
    fn write_to(&mut self, block_id: u64, messages: &[Message]) -> (Vec<Outcome>, bool) {
        let servers = self.sets[&block_id].clone();
        self.stats.batches += 1;
        let mut block_full = false;
        let outcomes = self
            .call_each(&servers, messages)
            .iter()
            .map(|replies| {
                let mut full = false;
                let mut stored = 0;
                for reply in replies {
                    match reply {
                        Some(Message::Written { full: f }) => {
                            stored += 1;
                            full |= f;
                        }
                        Some(Message::Rejected {
                            reason: RejectReason::TooLarge,
                        }) => return Outcome::TooLarge,
                        Some(Message::Rejected {
                            reason: RejectReason::Full,
                        }) => full = true,
                        _ => {}
                    }
                }
                block_full |= full;
                if stored == servers.len() {
                    Outcome::Stored
                } else if full {
                    Outcome::Full
                } else {
                    Outcome::Failed
                }
            })
            .collect();
        (outcomes, block_full)
    }

    /// Registers with the lookup service if this client has not yet.
    fn register(&mut self) -> Result<u32, BlockStoreError> {
        if let Some(client_id) = self.client_id {
            return Ok(client_id);
        }
        match self.call(self.lookup, &Message::RegisterClient) {
            Some(Message::ClientRegistered { client_id }) => {
                self.client_id = Some(client_id);
                Ok(client_id)
            }
            _ => Err(BlockStoreError::Unavailable),
        }
    }

    /// Asks the lookup service for an open block, reporting the one found full, if any.
    ///
    /// It has the budget of a `call`: `max_attempts` sends, `request_timeout` apart.
    /// `NoServers`, too few servers alive to place a block, is waited out like silence:
    /// the client asks again half a `request_timeout` later, within the same budget,
    /// since a server that was briefly lost may register again.
    fn next_block(&mut self, failed: Option<u64>) -> Result<(u64, Vec<NodeId>), BlockStoreError> {
        let full = self.full;
        let message = Message::NextBlock { full, failed };
        let timeout = self.config.request_timeout;
        let sends = u32::try_from(self.attempts()).unwrap_or(u32::MAX);
        let budget = self.endpoint.now().after(timeout.saturating_mul(sends));
        let mut sent = Vec::new();
        loop {
            let now = self.endpoint.now();
            // A closed endpoint gets no reply and waits for none, so on a simulated
            // network, where the clock moves only in a wait, the budget never ends.
            if now >= budget || self.endpoint.is_closed() {
                return Err(BlockStoreError::Unavailable);
            }
            sent.push(self.send(self.lookup, &message));
            let deadline = now.after(timeout).min(budget);
            let Some((_, reply)) = self.wait_reply(|r| sent.contains(&r), deadline) else {
                continue;
            };
            if self.full == full {
                // The lookup service has handled the report.
                self.full = None;
            }
            match reply {
                Message::BlockAssigned { block_id, servers } if !servers.is_empty() => {
                    self.sets.insert(block_id, servers.clone());
                    return Ok((block_id, servers));
                }
                Message::NoServers => {
                    let until = self.endpoint.now().after(timeout / 2).min(budget);
                    // Nothing is waited for: frames that arrive meanwhile are dropped.
                    self.wait_reply(|_| false, until);
                }
                _ => return Err(BlockStoreError::Unavailable),
            }
        }
    }

    /// Creates the block on every server in its set. False if any did not.
    fn create_block(&mut self, block_id: u64, servers: &[NodeId]) -> bool {
        self.call_each(servers, &[Message::NewBlock { block_id }])
            .iter()
            .flatten()
            .all(|reply| *reply == Some(Message::Ok))
    }

    fn read(&mut self, key: BlockKey) -> Result<Vec<u8>, BlockStoreError> {
        let id = AllocId::from_u128(key.as_u128());
        if let Some((bytes, neighbour)) = self.cache.get(id.as_u128()) {
            self.stats.cache_hits += 1;
            self.stats.neighbours_used += u64::from(neighbour);
            return Ok(bytes);
        }
        self.stats.cache_misses += 1;
        let mut corrupt = false;
        let mut all_not_found = false;
        for pass in 0..2 {
            let servers = match self.sets.get(&id.block_id) {
                Some(servers) if pass == 0 => servers.clone(),
                _ => self.locate(key)?,
            };
            let start = self.read_turn;
            self.read_turn = self.read_turn.wrapping_add(1);
            let mut not_found = 0;
            for i in 0..servers.len() {
                let server = servers[(start + i) % servers.len()];
                let message = Message::Read {
                    alloc_id: id.as_u128(),
                    neighbours: self.config.neighbours,
                };
                let request = self.send(server, &message);
                let deadline = self.endpoint.now().after(self.config.request_timeout);
                match self.wait_reply(|r| r == request, deadline) {
                    Some((
                        _,
                        Message::Allocation {
                            alloc_id,
                            checksum,
                            bytes,
                        },
                    )) if alloc_id == id.as_u128() => {
                        if allocation_checksum(id, &bytes) == checksum {
                            self.cache.insert(alloc_id, &bytes, false);
                            return Ok(bytes);
                        }
                        corrupt = true;
                    }
                    Some((
                        _,
                        Message::Chunk {
                            block_id,
                            codec,
                            raw_length,
                            checksum,
                            bytes,
                        },
                    )) if block_id == id.block_id => {
                        match self.unpack_chunk(id, codec, raw_length, checksum, &bytes) {
                            Ok(Some(bytes)) => return Ok(bytes),
                            Ok(None) => not_found += 1,
                            Err(()) => corrupt = true,
                        }
                    }
                    Some((_, Message::NotFound)) => not_found += 1,
                    _ => {}
                }
            }
            all_not_found = not_found == servers.len();
        }
        Err(if corrupt {
            BlockStoreError::Corrupt(key)
        } else if all_not_found {
            BlockStoreError::NotFound(key)
        } else {
            BlockStoreError::Unavailable
        })
    }

    /// Checks a chunk of `id`'s block, caches every allocation in it, and returns
    /// `id`'s bytes if the chunk holds them. `Err` if the chunk is damaged.
    fn unpack_chunk(
        &mut self,
        id: AllocId,
        codec: u8,
        raw_length: u32,
        checksum: u32,
        stored: &[u8],
    ) -> Result<Option<Vec<u8>>, ()> {
        if crc32c(stored) != checksum {
            return Err(());
        }
        let codec = Codec::from_u8(codec).ok_or(())?;
        let raw = codec
            .decompress(stored, raw_length as usize)
            .map_err(|_| ())?;
        let entries = chunk::decode(&raw).map_err(|_| ())?;
        let mut wanted = None;
        for (local, bytes) in entries {
            let other = AllocId::from_local(id.block_id, local);
            if other == id {
                wanted = Some(bytes);
            } else {
                self.stats.neighbours_received += 1;
                self.cache.insert(other.as_u128(), &bytes, true);
            }
        }
        // Last, so that it is the newest entry in the cache.
        if let Some(bytes) = &wanted {
            self.cache.insert(id.as_u128(), bytes, false);
        }
        Ok(wanted)
    }

    /// Asks the lookup service for the server set of `key`'s block.
    fn locate(&mut self, key: BlockKey) -> Result<Vec<NodeId>, BlockStoreError> {
        let block_id = AllocId::from_u128(key.as_u128()).block_id;
        match self.call(self.lookup, &Message::Locate { block_id }) {
            Some(Message::Located {
                block_id: b,
                servers,
                ..
            }) if b == block_id => {
                self.sets.insert(block_id, servers.clone());
                Ok(servers)
            }
            Some(Message::NotFound) => Err(BlockStoreError::NotFound(key)),
            _ => Err(BlockStoreError::Unavailable),
        }
    }

    /// Sends a request and returns its id.
    fn send(&mut self, to: NodeId, message: &Message) -> u64 {
        self.next_request += 1;
        let request = self.next_request;
        let frame = encode_frame(request, self.endpoint.id(), message);
        self.endpoint.send(to, frame);
        request
    }

    /// Waits until `deadline` for a reply to a request that `waiting` accepts, and
    /// returns that request's id with the reply. Other frames are dropped.
    fn wait_reply(
        &mut self,
        waiting: impl Fn(u64) -> bool,
        deadline: Time,
    ) -> Option<(u64, Message)> {
        loop {
            let now = self.endpoint.now();
            if now >= deadline {
                return None;
            }
            let (sender, frame) = self.endpoint.recv(deadline.since(now))?;
            let Ok(frame) = decode_frame(&frame) else {
                continue;
            };
            if frame.from == sender && waiting(frame.request_id) {
                return Some((frame.request_id, frame.message));
            }
        }
    }

    /// Sends `message` to `to` up to `max_attempts` times, `request_timeout` apart, and
    /// returns the first reply to any of them.
    fn call(&mut self, to: NodeId, message: &Message) -> Option<Message> {
        let mut sent = Vec::new();
        for _ in 0..self.attempts() {
            sent.push(self.send(to, message));
            let deadline = self.endpoint.now().after(self.config.request_timeout);
            if let Some((_, reply)) = self.wait_reply(|r| sent.contains(&r), deadline) {
                return Some(reply);
            }
        }
        None
    }

    /// Sends each of `messages` to every server in `servers`, all at once, and collects
    /// the replies: `replies[m][s]` is server `s`'s reply to message `m`. Servers that
    /// have not answered a message after `request_timeout` are sent it again, up to
    /// `max_attempts` times in all. A message is settled once every server has answered
    /// it, or once one has refused it, and is not sent again. The requests must be
    /// safe to repeat.
    fn call_each(&mut self, servers: &[NodeId], messages: &[Message]) -> Vec<Vec<Option<Message>>> {
        let mut replies: Vec<Vec<Option<Message>>> =
            vec![vec![None; servers.len()]; messages.len()];
        let settled = |replies: &[Option<Message>]| {
            replies.iter().all(Option::is_some)
                || replies
                    .iter()
                    .any(|r| matches!(r, Some(Message::Rejected { .. })))
        };
        let mut unsettled = messages.len();
        let mut sent: HashMap<u64, (usize, usize)> = HashMap::new();
        for _ in 0..self.attempts() {
            // Every frame of a round is encoded before the first is sent, so that they
            // reach the servers close together and share their sync points.
            let mut frames = Vec::new();
            for (m, message) in messages.iter().enumerate() {
                if settled(&replies[m]) {
                    continue;
                }
                for (s, &server) in servers.iter().enumerate() {
                    if replies[m][s].is_none() {
                        self.next_request += 1;
                        let request = self.next_request;
                        sent.insert(request, (m, s));
                        frames.push((server, encode_frame(request, self.endpoint.id(), message)));
                    }
                }
            }
            for (server, frame) in frames {
                self.endpoint.send(server, frame);
            }
            let deadline = self.endpoint.now().after(self.config.request_timeout);
            while unsettled > 0 {
                let Some((request, reply)) = self.wait_reply(|r| sent.contains_key(&r), deadline)
                else {
                    break;
                };
                let (m, s) = sent[&request];
                if replies[m][s].is_some() || settled(&replies[m]) {
                    continue;
                }
                replies[m][s] = Some(reply);
                if settled(&replies[m]) {
                    unsettled -= 1;
                }
            }
            if unsettled == 0 {
                break;
            }
        }
        replies
    }
}

/// Allocations kept in memory, dropping the oldest first. Each is marked if it
/// arrived as a neighbour and has not been read since.
struct Cache {
    budget: usize,
    used: usize,
    map: HashMap<u128, (Vec<u8>, bool)>,
    order: VecDeque<u128>,
}

/// What an entry costs beyond its bytes, roughly, so that empty allocations count.
const CACHE_ENTRY_OVERHEAD: usize = 64;

impl Cache {
    fn new(budget: usize) -> Self {
        Self {
            budget,
            used: 0,
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// The bytes, and whether this is the first read of an allocation that arrived as
    /// a neighbour.
    fn get(&mut self, id: u128) -> Option<(Vec<u8>, bool)> {
        let (bytes, neighbour) = self.map.get_mut(&id)?;
        Some((bytes.clone(), std::mem::take(neighbour)))
    }

    fn insert(&mut self, id: u128, bytes: &[u8], neighbour: bool) {
        let cost = bytes.len() + CACHE_ENTRY_OVERHEAD;
        if cost > self.budget || self.map.contains_key(&id) {
            return;
        }
        self.used += cost;
        self.map.insert(id, (bytes.to_vec(), neighbour));
        self.order.push_back(id);
        while self.used > self.budget {
            let oldest = self.order.pop_front().expect("used > 0 means an entry");
            let (bytes, _) = self.map.remove(&oldest).expect("every queued id is cached");
            self.used -= bytes.len() + CACHE_ENTRY_OVERHEAD;
        }
    }
}

#[cfg(test)]
mod tests;
