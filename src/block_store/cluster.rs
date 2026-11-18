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
    /// How many times a request is sent before giving up on it, and how many blocks a
    /// write tries before failing.
    pub max_attempts: usize,
    /// The most bytes of allocations kept in the cache.
    pub cache_budget: usize,
    /// Whether to ask servers for the allocations stored beside the one read.
    pub neighbours: bool,
}

impl Default for ClientConfig {
    /// A 5-second timeout, 3 attempts and a 16 MiB cache.
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(5),
            max_attempts: 3,
            cache_budget: 16 << 20,
            neighbours: true,
        }
    }
}

/// Counts of what a client has done.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientStats {
    /// Writes that returned a key.
    pub writes: u64,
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
        self.client.get_mut().write(bytes)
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

/// How a write to one block went.
enum Outcome {
    Stored {
        full: bool,
    },
    /// The block cannot take the allocation: move on and report it full.
    Full,
    /// Some server refused or did not answer: move on.
    Failed,
}

impl<E: Endpoint> Client<E> {
    fn attempts(&self) -> usize {
        self.config.max_attempts.max(1)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<BlockKey, BlockStoreError> {
        if bytes.len() > MAX_PAYLOAD {
            return Err(BlockStoreError::TooLarge);
        }
        let client_id = self.register()?;
        let mut failed = None;
        for _ in 0..self.attempts() {
            let block_id = match self.current {
                Some(block_id) => block_id,
                None => {
                    let (block_id, servers) = self.next_block(failed)?;
                    if !self.create_block(block_id, &servers) {
                        self.stats.moved_on += 1;
                        failed = Some(block_id);
                        continue;
                    }
                    self.current = Some(block_id);
                    block_id
                }
            };
            let seq = self.next_seq.get(&block_id).copied().unwrap_or(0);
            let Some(next) = seq.checked_add(1) else {
                // The block holds as many allocations from this client as ids allow.
                self.retire(block_id, true);
                continue;
            };
            self.next_seq.insert(block_id, next);
            let id = AllocId {
                block_id,
                client_id,
                seq,
            };
            match self.write_to(id, bytes)? {
                Outcome::Stored { full } => {
                    if full {
                        self.retire(block_id, true);
                    }
                    self.stats.writes += 1;
                    self.cache.insert(id.as_u128(), bytes, false);
                    return Ok(BlockKey::from_u128(id.as_u128()));
                }
                Outcome::Full => {
                    self.stats.moved_on += 1;
                    self.retire(block_id, true);
                }
                Outcome::Failed => {
                    self.stats.moved_on += 1;
                    self.retire(block_id, false);
                    failed = Some(block_id);
                }
            }
        }
        Err(BlockStoreError::Unavailable)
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

    /// Sends the allocation to every server in its block's set.
    fn write_to(&mut self, id: AllocId, bytes: &[u8]) -> Result<Outcome, BlockStoreError> {
        let servers = self.sets[&id.block_id].clone();
        let message = Message::WriteTo {
            alloc_id: id.as_u128(),
            checksum: allocation_checksum(id, bytes),
            bytes: bytes.to_vec(),
        };
        let replies = self.call_all(&servers, &message);
        let mut full = false;
        let mut stored = 0;
        for reply in &replies {
            match reply {
                Some(Message::Written { full: f }) => {
                    stored += 1;
                    full |= f;
                }
                Some(Message::Rejected {
                    reason: RejectReason::TooLarge,
                }) => return Err(BlockStoreError::TooLarge),
                Some(Message::Rejected {
                    reason: RejectReason::Full,
                }) => full = true,
                _ => {}
            }
        }
        Ok(if stored == servers.len() {
            Outcome::Stored { full }
        } else if full {
            Outcome::Full
        } else {
            Outcome::Failed
        })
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
    fn next_block(&mut self, failed: Option<u64>) -> Result<(u64, Vec<NodeId>), BlockStoreError> {
        let full = self.full;
        let reply = self.call(self.lookup, &Message::NextBlock { full, failed });
        if reply.is_some() && self.full == full {
            // The lookup service has handled the report.
            self.full = None;
        }
        match reply {
            Some(Message::BlockAssigned { block_id, servers }) if !servers.is_empty() => {
                self.sets.insert(block_id, servers.clone());
                Ok((block_id, servers))
            }
            _ => Err(BlockStoreError::Unavailable),
        }
    }

    /// Creates the block on every server in its set. False if any did not.
    fn create_block(&mut self, block_id: u64, servers: &[NodeId]) -> bool {
        self.call_all(servers, &Message::NewBlock { block_id })
            .iter()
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

    /// Sends `message` to every server in `servers` and collects their replies. Servers
    /// that have not answered after `request_timeout` are sent it again, up to
    /// `max_attempts` times in all. Stops early once a server refuses. The request must
    /// be safe to repeat.
    fn call_all(&mut self, servers: &[NodeId], message: &Message) -> Vec<Option<Message>> {
        let mut replies: Vec<Option<Message>> = vec![None; servers.len()];
        let mut sent: HashMap<u64, usize> = HashMap::new();
        let refused = |replies: &[Option<Message>]| {
            replies
                .iter()
                .any(|r| matches!(r, Some(Message::Rejected { .. })))
        };
        for _ in 0..self.attempts() {
            for (i, &server) in servers.iter().enumerate() {
                if replies[i].is_none() {
                    let request = self.send(server, message);
                    sent.insert(request, i);
                }
            }
            let deadline = self.endpoint.now().after(self.config.request_timeout);
            while replies.iter().any(Option::is_none) {
                let Some((request, reply)) = self.wait_reply(|r| sent.contains_key(&r), deadline)
                else {
                    break;
                };
                let slot = &mut replies[sent[&request]];
                if slot.is_none() {
                    *slot = Some(reply);
                }
                if refused(&replies) {
                    return replies;
                }
            }
            if replies.iter().all(Option::is_some) {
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
