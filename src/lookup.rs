//! The block lookup service: the one place that knows which block servers hold which
//! block.
//!
//! It issues `client_id`s and `block_id`s, places each new block on a set of servers,
//! and answers where a block is.
//!
//! A *group* is a set of partitions that share block files. No partition outside the group
//! uses those files, so each group can be cleaned up apart from the others. The service
//! keeps a small *open pool* of blocks for each group, and one for blocks of no group. It
//! hands out the blocks of a pool in turn, so that many clients write to the same few
//! blocks.
//!
//! Every change to that state is appended to a journal first and replayed when the service
//! starts.
//!
//! It also coordinates every seal (see [`seal`]) and repairs sealed blocks whose
//! servers are lost. It has sealed blocks rewritten or deleted when part or all of what they
//! hold is no longer used (see [`rewrite`]). And it keeps the table of partitions (see
//! [`partitions`]):
//! it creates them on partition servers, and names each one's primary. Block servers register when they start and then send heartbeats.
//! A server not heard from for `heartbeat_timeout` is lost: it gets no new blocks, its
//! open blocks are sealed, and its place in each sealed block's set is taken by
//! another server.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::time::Duration;

use crate::service::{Envelope, Outbox, Service, SyncDone, SyncJob, names};
use crate::wire::{BlockState, Keep, ListedBlock, Message, NO_GROUP, NodeId, Retention, Time};

mod journal;
mod line;
mod partitions;
mod retention;
mod rewrite;
mod seal;

use journal::Journal;
pub(crate) use journal::{Record, framed, read as read_journal};
use line::Lines;
pub(crate) use partitions::{PartitionSummary, majority};
use partitions::{Partitions, Promised};
use rewrite::Rewrites;
use seal::Seal;

/// Settings of the lookup service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookupConfig {
    /// How many servers hold each block.
    pub replication: usize,
    /// How many open blocks of each group are handed out in turn.
    pub open_pool_size: usize,
    /// A server not heard from for this long is treated as lost.
    pub heartbeat_timeout: Duration,
    /// How long a seal waits for servers that have not answered, and for a builder.
    pub seal_timeout: Duration,
    /// How long the service waits for a server's reply during a seal or a repair
    /// before sending its request again.
    pub retry_interval: Duration,
    /// Whether each journal record is synced to disk before any message that depends
    /// on it is sent.
    pub sync_journal: bool,
    /// How many partition servers hold each partition.
    pub partition_replication: usize,
    /// How many groups new partitions are spread over. Each group has block files of its
    /// own, so it can be cleaned up without reading the partitions of other groups. A
    /// partition keeps the group it was given, so a new number holds only for partitions
    /// made later.
    pub groups: u32,
    /// How long a block may stay open before its seal is started, full or not.
    pub max_open_age: Duration,
    /// How long after a block has taken its last write it may still be used by work that
    /// has not committed. Until then the group's *line* stays below it, and the clean-up
    /// leaves it alone. With `None` no line ever moves, which suits a system with no
    /// sweeper to use it.
    pub unfinished_for: Option<Duration>,
    /// How often a new line is picked.
    pub line_every: Duration,
    /// The retention of new partitions, until an administrator sets one for them. The journal
    /// holds that one, and it wins over this from then on.
    pub retention: Retention,
    /// The shortest window that a retention may have. A transaction reads its base until it
    /// commits, so its base must be kept for as long as a transaction may take.
    pub shortest_window: Duration,
    /// How far apart the snapshots of a retention must be at least.
    pub closest_snapshots: Duration,
    /// The bytes a second that a server reads of the sealed files it rewrites, on average.
    /// After a file of `n` bytes, the server's next rewrite starts `n / rewrite_rate`
    /// seconds later.
    pub rewrite_rate: u64,
}

impl Default for LookupConfig {
    /// Three copies of each block, a pool of two, a 10-second heartbeat timeout, a
    /// 30-second seal timeout, a retry a second, a synced journal, three members for
    /// each partition and one group. A block is open for 10 minutes at the most. No line
    /// moves, and one would be picked every hour. Every version is kept, and a window must be
    /// 24 hours at least, and snapshots an hour apart. A server rewrites 16 MiB a second.
    fn default() -> Self {
        Self {
            replication: 3,
            open_pool_size: 2,
            heartbeat_timeout: Duration::from_secs(10),
            seal_timeout: Duration::from_secs(30),
            retry_interval: Duration::from_secs(1),
            sync_journal: true,
            partition_replication: 3,
            groups: 1,
            max_open_age: Duration::from_secs(600),
            unfinished_for: None,
            line_every: Duration::from_secs(3600),
            retention: Retention::default(),
            shortest_window: Duration::from_secs(24 * 3600),
            closest_snapshots: Duration::from_secs(3600),
            rewrite_rate: 16 << 20,
        }
    }
}

impl LookupConfig {
    /// Checks the rules the settings must follow.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.replication == 0 {
            return Err("replication must be at least 1");
        }
        if self.open_pool_size == 0 {
            return Err("open_pool_size must be at least 1");
        }
        if self.partition_replication == 0 {
            return Err("partition_replication must be at least 1");
        }
        if self.groups == 0 {
            return Err("groups must be at least 1");
        }
        if self.line_every.is_zero() {
            return Err("line_every must be longer than zero");
        }
        if matches!(self.retention.versions, Keep::For(window) if window < self.shortest_window) {
            return Err("the window of new partitions is shorter than shortest_window");
        }
        if self.closest_snapshots.is_zero() {
            return Err("closest_snapshots must be longer than zero");
        }
        if (self.retention.snapshots).is_some_and(|s| s.every < self.closest_snapshots) {
            return Err("the snapshots of new partitions are closer than closest_snapshots");
        }
        if self.rewrite_rate == 0 {
            return Err("rewrite_rate must be at least 1");
        }
        Ok(())
    }
}

/// How many client ids one journal record reserves.
const CLIENT_ID_BATCH: u32 = 64;

/// The most blocks or partitions one reply lists.
const LISTED_AT_ONCE: usize = 4096;

/// The name of the journal file in the service's directory.
pub(crate) const JOURNAL_FILE: &str = "lookup.journal";

#[derive(Debug, Clone, PartialEq, Eq)]
struct BlockInfo {
    servers: Vec<NodeId>,
    group: u32,
    created: Time,
    /// When it was known to take no more writes, once a server had frozen it.
    closed: Option<Time>,
    state: BlockState,
    /// The servers known to hold the sealed version.
    holders: BTreeSet<NodeId>,
    /// While a block that was sealed is being sealed again, because no live server
    /// held its sealed version: that version's length and checksum.
    previous: Option<(u64, u32)>,
}

/// A block as the journal holds it, for tools that read a stopped system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockSummary {
    pub(crate) block_id: u64,
    pub(crate) group: u32,
    pub(crate) servers: Vec<NodeId>,
    pub(crate) state: BlockState,
    pub(crate) holders: Vec<NodeId>,
}

/// The open blocks of one group being handed out.
#[derive(Debug, Default)]
struct Pool {
    /// Oldest first.
    blocks: Vec<u64>,
    /// Where in `blocks` the next hand-out starts.
    cursor: usize,
}

/// The block lookup service.
#[derive(Debug)]
pub struct LookupService {
    config: LookupConfig,
    journal: Journal,
    next_client_id: u32,
    /// Client ids below this are reserved in the journal.
    client_ids_reserved: u32,
    next_block_id: u64,
    blocks: BTreeMap<u64, BlockInfo>,
    /// Each registered server and when it was last heard from.
    servers: BTreeMap<NodeId, Time>,
    /// Every server registered or named in a block's set.
    known: BTreeSet<NodeId>,
    /// The servers seen as lost at the last check.
    lost: BTreeSet<NodeId>,
    /// When the service first saw the time. A server it has not heard from since
    /// counts as heard from then, so a restart gives every server time to register.
    started: Option<Time>,
    /// Each group's open blocks, and those of no group.
    pools: BTreeMap<u32, Pool>,
    lines: Lines,
    /// Where in the list of live servers the next block's set starts.
    placement_cursor: usize,
    /// The seals that have not reached a sealed version yet.
    seals: BTreeMap<u64, Seal>,
    /// Sealed blocks with a server that lacks the sealed version or is lost.
    needs_repair: BTreeSet<u64>,
    /// For each lost server being replaced, by block: the server taking its place.
    replacing: BTreeMap<(u64, NodeId), NodeId>,
    rewrites: Rewrites,
    last_repair: Option<Time>,
    /// The last stamp issued. `Freeze`, `Fetch`, `Rewrite` and `Drop` go out with a stamp
    /// as their request id, and replies echo it. Stamps grow with the time, so they keep
    /// growing across a restart of the service.
    last_stamp: u64,
    /// The stamp issued when the service started.
    start_stamp: u64,
    /// The stamp issued when each server last registered. A reply to a request
    /// stamped before that describes a server that has restarted since, and is
    /// ignored.
    registered_stamp: BTreeMap<NodeId, u64>,
    /// The stamp of the last `Drop` sent to each server, by block. A reply about the
    /// block to a request stamped before it describes a copy since dropped.
    dropped_stamp: BTreeMap<(u64, NodeId), u64>,
    /// The partitions and the partition servers.
    partitions: Partitions,
}

impl LookupService {
    /// Opens the service whose journal lives in `dir`, creating both if they are
    /// missing, and replays the journal. Seals that were under way start again from
    /// the freeze, and sealed blocks not yet copied everywhere are repaired.
    pub fn open(dir: impl AsRef<Path>, config: LookupConfig) -> io::Result<Self> {
        config
            .validate()
            .map_err(|why| io::Error::new(io::ErrorKind::InvalidInput, why))?;
        let dir = dir.as_ref();
        names::create_dirs(dir)?;
        let (journal, records) = Journal::open(&dir.join(JOURNAL_FILE), config.sync_journal)?;
        Ok(Self::replayed(config, journal, records))
    }

    /// The service whose journal is in `dir`, replayed without changing the file, for
    /// tools that read a stopped system: a journal it could not append to. A damaged
    /// tail is left out of the replay and left in the file.
    pub(crate) fn read_only(dir: &Path) -> io::Result<Self> {
        let path = dir.join(JOURNAL_FILE);
        let (journal, records) = Journal::read_only(&path)?;
        let config = LookupConfig {
            sync_journal: false,
            ..LookupConfig::default()
        };
        Ok(Self::replayed(config, journal, records))
    }

    /// The service with `records` replayed into it, on `journal`.
    fn replayed(config: LookupConfig, journal: Journal, records: Vec<Record>) -> Self {
        let mut service = Self {
            config,
            journal,
            next_client_id: 1,
            client_ids_reserved: 1,
            next_block_id: 1,
            blocks: BTreeMap::new(),
            servers: BTreeMap::new(),
            known: BTreeSet::new(),
            lost: BTreeSet::new(),
            started: None,
            pools: BTreeMap::new(),
            lines: Lines::default(),
            placement_cursor: 0,
            seals: BTreeMap::new(),
            needs_repair: BTreeSet::new(),
            replacing: BTreeMap::new(),
            rewrites: Rewrites::default(),
            last_repair: None,
            last_stamp: 0,
            start_stamp: 0,
            registered_stamp: BTreeMap::new(),
            dropped_stamp: BTreeMap::new(),
            partitions: Partitions::new(),
        };
        for record in records {
            service.replay(record);
        }
        for (&block_id, block) in &service.blocks {
            service.known.extend(block.servers.iter().copied());
            match block.state {
                BlockState::Open => {
                    let pool = service.pools.entry(block.group).or_default();
                    pool.blocks.push(block_id);
                }
                BlockState::Sealing => {
                    service.seals.insert(block_id, Seal::new());
                }
                BlockState::Sealed { .. } => {
                    if block.servers.iter().any(|s| !block.holders.contains(s)) {
                        service.needs_repair.insert(block_id);
                    }
                }
            }
        }
        service
    }

    /// Every block the journal holds, in order: its set, its state and the servers
    /// known to hold its sealed version.
    pub(crate) fn block_summaries(&self) -> Vec<BlockSummary> {
        self.blocks
            .iter()
            .map(|(&block_id, b)| BlockSummary {
                block_id,
                group: b.group,
                servers: b.servers.clone(),
                state: b.state,
                holders: b.holders.iter().copied().collect(),
            })
            .collect()
    }

    /// Every partition the journal holds, in order.
    pub(crate) fn partition_summaries(&self) -> Vec<PartitionSummary> {
        self.partitions.summaries()
    }

    fn replay(&mut self, record: Record) {
        match record {
            Record::PartitionCreated { .. }
            | Record::RetentionSet { .. }
            | Record::CutMoved { .. }
            | Record::EpochStarted { .. }
            | Record::PrimaryAppointed { .. }
            | Record::PartitionMembers { .. } => self.partitions.replay(&record),
            Record::ClientIdsReserved { upto } => {
                self.client_ids_reserved = self.client_ids_reserved.max(upto);
                self.next_client_id = self.client_ids_reserved;
            }
            Record::BlockCreated {
                block_id,
                group,
                at,
                servers,
            } => {
                self.blocks.insert(
                    block_id,
                    BlockInfo {
                        servers,
                        group,
                        created: at,
                        closed: None,
                        state: BlockState::Open,
                        holders: BTreeSet::new(),
                        previous: None,
                    },
                );
                self.next_block_id = self.next_block_id.max(block_id + 1);
            }
            // From `Open`, a seal; from `Sealed`, the block is sealed again because no
            // live server holds the sealed version.
            Record::BlockClosed { block_id, at } => {
                if let Some(block) = self.blocks.get_mut(&block_id) {
                    block.closed = Some(at);
                }
            }
            Record::LinePicked { group, line, at } => self.lines.replay(group, line, at),
            Record::SealStarted { block_id } => {
                if let Some(block) = self.blocks.get_mut(&block_id) {
                    block.previous = match block.state {
                        BlockState::Sealed { length, checksum } => Some((length, checksum)),
                        _ => None,
                    };
                    block.state = BlockState::Sealing;
                    block.holders.clear();
                }
            }
            Record::Sealed {
                block_id,
                length,
                checksum,
            } => {
                if let Some(block) = self.blocks.get_mut(&block_id) {
                    block.state = BlockState::Sealed { length, checksum };
                    block.holders.clear();
                    block.previous = None;
                }
            }
            Record::Freed { block_id } => {
                self.blocks.remove(&block_id);
            }
            Record::CopyHeld { block_id, server } => {
                if let Some(block) = self.blocks.get_mut(&block_id) {
                    block.holders.insert(server);
                }
            }
            Record::CopyLost { block_id, server } => {
                if let Some(block) = self.blocks.get_mut(&block_id) {
                    block.holders.remove(&server);
                }
            }
            Record::ServerReplaced { block_id, old, new } => {
                if let Some(block) = self.blocks.get_mut(&block_id) {
                    for server in &mut block.servers {
                        if *server == old {
                            *server = new;
                        }
                    }
                    block.holders.remove(&old);
                    block.holders.insert(new);
                }
            }
            Record::BlockServers { block_id, servers } => {
                if let Some(block) = self.blocks.get_mut(&block_id) {
                    block.holders.retain(|h| servers.contains(h));
                    block.servers = servers;
                }
            }
        }
    }

    /// Notes the first time the service sees.
    fn note_start(&mut self, now: Time) {
        if self.started.is_none() {
            self.started = Some(now);
            self.start_stamp = self.stamp(now);
        }
    }

    /// A new stamp: larger than every stamp issued before, by this run of the service
    /// or an earlier one, as long as the clock moves forward.
    fn stamp(&mut self, now: Time) -> u64 {
        self.last_stamp = (self.last_stamp + 1).max(now.0.saturating_mul(1 << 16));
        self.last_stamp
    }

    /// Whether a reply from `server` about `block_id`, echoing `stamp`, answers a
    /// request sent since the server last registered and since it was last told to
    /// drop the block.
    fn is_fresh(&self, server: NodeId, block_id: u64, stamp: u64) -> bool {
        let registered = self
            .registered_stamp
            .get(&server)
            .copied()
            .unwrap_or(self.start_stamp);
        let dropped = self
            .dropped_stamp
            .get(&(block_id, server))
            .copied()
            .unwrap_or(0);
        stamp > registered && stamp > dropped
    }

    /// Tells `server` to delete `block_id`.
    fn send_drop(&mut self, server: NodeId, block_id: u64, now: Time, out: &mut Outbox) {
        let stamp = self.stamp(now);
        self.dropped_stamp.insert((block_id, server), stamp);
        out.send(server, stamp, Message::Drop { block_id });
    }

    /// Appends a record and applies it. The record is synced at the sync point, before
    /// any message that depends on it leaves.
    fn record(&mut self, record: Record) -> io::Result<()> {
        self.journal.append(&record)?;
        self.replay(record);
        Ok(())
    }

    /// The open blocks of `group`, or of none (`NO_GROUP`), being handed out.
    pub fn pool(&self, group: u32) -> &[u64] {
        self.pools.get(&group).map_or(&[], |p| &p.blocks)
    }

    /// Whether `block_id` is being handed out.
    fn in_pool(&self, block_id: u64) -> bool {
        self.blocks
            .get(&block_id)
            .is_some_and(|b| self.pool(b.group).contains(&block_id))
    }

    /// Whether `group` exists. It does if new partitions are put in it or if a partition
    /// already has it. `NO_GROUP` counts as existing.
    fn has_group(&self, group: u32) -> bool {
        group == NO_GROUP || group <= self.config.groups || self.partitions.has_group(group)
    }

    /// The servers heard from within `heartbeat_timeout` of `now`, in order.
    pub fn live_servers(&self, now: Time) -> Vec<NodeId> {
        self.servers
            .iter()
            .filter(|(_, last)| now <= last.after(self.config.heartbeat_timeout))
            .map(|(&id, _)| id)
            .collect()
    }

    /// Whether `server` has been silent for longer than `heartbeat_timeout`.
    fn is_lost(&self, server: NodeId, now: Time) -> bool {
        let last = self
            .servers
            .get(&server)
            .copied()
            .or(self.started)
            .unwrap_or(now);
        now > last.after(self.config.heartbeat_timeout)
    }

    /// A block's state, for tests and tools.
    pub fn block_state(&self, block_id: u64) -> Option<BlockState> {
        self.blocks.get(&block_id).map(|b| b.state)
    }

    /// A partition's id, latest epoch, primary in that epoch and members, for tests
    /// and tools.
    pub fn partition(&self, name: &str) -> Option<(u64, u64, Option<NodeId>, Vec<NodeId>)> {
        self.partitions.describe(name)
    }

    /// Issues a client id, or `None` if the journal could not record it.
    fn register_client(&mut self) -> Option<Message> {
        if self.next_client_id == u32::MAX {
            return None;
        }
        if self.next_client_id >= self.client_ids_reserved {
            let upto = self.client_ids_reserved.saturating_add(CLIENT_ID_BATCH);
            self.journal
                .append(&Record::ClientIdsReserved { upto })
                .ok()?;
            self.client_ids_reserved = upto;
        }
        let client_id = self.next_client_id;
        self.next_client_id += 1;
        Some(Message::ClientRegistered { client_id })
    }

    /// Hands out an open block of `group`. `None` if the journal could not record a
    /// change, so the client times out and asks again.
    fn next_block(
        &mut self,
        group: u32,
        full: Option<u64>,
        failed: Option<u64>,
        now: Time,
        out: &mut Outbox,
    ) -> Option<Message> {
        if let Some(block_id) = full
            && self.in_pool(block_id)
        {
            self.start_seal(block_id, now, out).ok()?;
        }
        if !self.has_group(group) {
            return Some(Message::NotFound);
        }
        while self.pool(group).len() < self.config.open_pool_size {
            match self.create_block(group, now).ok()? {
                Some(block_id) => {
                    let pool = self.pools.entry(group).or_default();
                    pool.blocks.push(block_id);
                }
                None => break,
            }
        }
        let pool = self.pools.entry(group).or_default();
        if pool.blocks.is_empty() {
            return Some(Message::NoServers);
        }
        // In turn, passing over the block that just failed if there is another.
        let n = pool.blocks.len();
        let start = pool.cursor % n;
        let pick = (0..n)
            .map(|i| (start + i) % n)
            .find(|&i| Some(pool.blocks[i]) != failed)
            .unwrap_or(start);
        pool.cursor = pick + 1;
        let block_id = pool.blocks[pick];
        Some(Message::BlockAssigned {
            block_id,
            servers: self.blocks[&block_id].servers.clone(),
        })
    }

    /// Creates a block of `group` on `replication` live servers, chosen in rotation.
    /// `None` if too few servers are alive.
    fn create_block(&mut self, group: u32, now: Time) -> io::Result<Option<u64>> {
        let live = self.live_servers(now);
        if live.len() < self.config.replication {
            return Ok(None);
        }
        let start = self.placement_cursor % live.len();
        let servers: Vec<NodeId> = (0..self.config.replication)
            .map(|i| live[(start + i) % live.len()])
            .collect();
        let block_id = self.next_block_id;
        self.record(Record::BlockCreated {
            block_id,
            group,
            at: now,
            servers,
        })?;
        self.placement_cursor += 1;
        Ok(Some(block_id))
    }

    fn locate(&self, block_id: u64) -> Message {
        match self.blocks.get(&block_id) {
            Some(block) => Message::Located {
                block_id,
                servers: block.servers.clone(),
                state: block.state,
            },
            None => Message::NotFound,
        }
    }

    /// The blocks of `group` from the id `from` on, as many as one reply lists.
    fn list_blocks(&self, group: u32, from: u64) -> Message {
        let mut of_group = (self.blocks.range(from..)).filter(|(_, b)| b.group == group);
        let blocks: Vec<ListedBlock> = (of_group.by_ref().take(LISTED_AT_ONCE))
            .map(|(&block_id, block)| ListedBlock {
                block_id,
                state: block.state,
                servers: match block.state {
                    BlockState::Sealed { .. } => block.holders.iter().copied().collect(),
                    _ => block.servers.clone(),
                },
            })
            .collect();
        Message::BlockList {
            line: self.lines.of(group),
            blocks,
            done: of_group.next().is_none(),
        }
    }

    /// Records a server and compares the blocks it holds with the journal: a sealed
    /// copy it holds is noted, one it lacks or holds in another version is repaired,
    /// and a block that was freed, or whose set it is not in, is dropped.
    fn register_server(
        &mut self,
        server: NodeId,
        held: &[(u64, BlockState)],
        now: Time,
        out: &mut Outbox,
    ) {
        self.servers.insert(server, now);
        self.known.insert(server);
        self.lost.remove(&server);
        let stamp = self.stamp(now);
        self.registered_stamp.insert(server, stamp);
        let held: BTreeMap<u64, BlockState> = held.iter().copied().collect();
        let pending_targets: BTreeSet<(u64, NodeId)> = self
            .replacing
            .iter()
            .map(|(&(block_id, _), &new)| (block_id, new))
            .collect();
        // Sealed copies of blocks being sealed: adopted after the loop.
        let mut adopt = Vec::new();
        for (&block_id, &state) in &held {
            let Some(block) = self.blocks.get(&block_id) else {
                // One the journal never knew is not dropped, in case the journal is the
                // one at fault.
                if self.was_freed(block_id) {
                    self.drop_freed(server, block_id, now, out);
                }
                continue;
            };
            let sealing_copy = match state {
                BlockState::Sealed { length, checksum } if block.state == BlockState::Sealing => {
                    Some((length, checksum))
                }
                _ => None,
            };
            if !block.servers.contains(&server) {
                // A copy of the version sealed before is kept, and adopted if a lost
                // member's place is free, even when this service has restarted and no
                // longer knows the server was replacing one.
                let old_version = sealing_copy.filter(|&v| block.previous == Some(v));
                if let Some(version) = old_version {
                    adopt.push((block_id, version));
                } else if !pending_targets.contains(&(block_id, server)) {
                    self.send_drop(server, block_id, now, out);
                }
                continue;
            }
            if let Some(version) = sealing_copy {
                adopt.push((block_id, version));
                continue;
            }
            if let BlockState::Sealed { .. } = block.state {
                let holder = block.holders.contains(&server);
                let sealed = block.state;
                if state == sealed && !holder {
                    let _ = self.record(Record::CopyHeld { block_id, server });
                } else if state != sealed && holder {
                    let _ = self.record(Record::CopyLost { block_id, server });
                }
                if state != sealed {
                    self.needs_repair.insert(block_id);
                }
            }
        }
        // A server holding a sealed version of a block being sealed ends that seal, as
        // its answer to the freeze would.
        for (block_id, (length, checksum)) in adopt {
            if self.blocks[&block_id].servers.contains(&server) {
                self.on_already_sealed(server, block_id, length, checksum, now, out);
            } else {
                self.on_fetched(server, block_id, length, checksum, now, out);
            }
        }
        // Sealed blocks it should hold but did not list.
        let missing: Vec<(u64, bool)> = self
            .blocks
            .iter()
            .filter(|(id, b)| {
                matches!(b.state, BlockState::Sealed { .. })
                    && b.servers.contains(&server)
                    && !held.contains_key(id)
            })
            .map(|(&id, b)| (id, b.holders.contains(&server)))
            .collect();
        for (block_id, holder) in missing {
            if holder {
                let _ = self.record(Record::CopyLost { block_id, server });
            }
            self.needs_repair.insert(block_id);
        }
    }
}

impl Service for LookupService {
    /// Whether records were appended to the journal since the last sync began.
    fn unsynced(&self) -> bool {
        self.journal.has_unsynced()
    }

    /// Begins a sync of the journal, if records were appended since the last began.
    fn begin_sync(&mut self) -> io::Result<Option<SyncJob>> {
        let Some(handle) = self.journal.begin_sync() else {
            return Ok(None);
        };
        Ok(Some(SyncJob::files(
            handle.map(|h| (0, h)).into_iter().collect(),
        )))
    }

    /// Ends the sync of the journal. A failure stops the service.
    fn end_sync(&mut self, done: SyncDone) -> io::Result<()> {
        let result = done
            .into_results()
            .into_iter()
            .next()
            .map_or(Ok(()), |(_, result)| result);
        self.journal.end_sync(result)
    }

    fn sync(&mut self) -> io::Result<()> {
        crate::service::sync_inline(self)
    }

    fn handle(&mut self, envelope: Envelope, now: Time, out: &mut Outbox) {
        self.note_start(now);
        let from = envelope.from;
        let reply = match &envelope.message {
            Message::RegisterClient => self.register_client(),
            Message::NextBlock {
                group,
                full,
                failed,
            } => self.next_block(*group, *full, *failed, now, out),
            Message::Locate { block_id } => Some(self.locate(*block_id)),
            Message::ListPartitions { after } => Some(self.partitions.list(*after)),
            Message::ListBlocks { group, from } => Some(self.list_blocks(*group, *from)),
            Message::CountServers => Some(Message::ServerCount {
                block_servers: count(self.live_servers(now).len()),
                partition_servers: count(self.live_partition_servers(now).len()),
            }),
            Message::RegisterServer { blocks } => {
                self.register_server(from, blocks, now, out);
                Some(Message::ServerRegistered {
                    existing_below: self.next_block_id,
                })
            }
            // A server seen as lost registers again, so that what it holds is
            // compared with the journal: it may have been replaced meanwhile.
            Message::Heartbeat if self.partitions.knows(from) => {
                if self.partitions.heartbeat(from, now) {
                    None
                } else {
                    Some(Message::Reregister)
                }
            }
            Message::Heartbeat => match self.servers.get_mut(&from) {
                Some(last) if !self.lost.contains(&from) => {
                    *last = now;
                    None
                }
                _ => Some(Message::Reregister),
            },
            Message::CreatePartition { name, kind, caps } => {
                self.create_partition(name, kind, *caps, now, out)
            }
            Message::LocatePartition { name } => Some(self.locate_partition(name)),
            Message::RegisterPartitionServer { partitions } => {
                let reply_to = (from, envelope.request_id);
                self.register_partition_server(from, partitions, now, out, reply_to);
                None
            }
            Message::Promised {
                partition_id,
                epoch,
                promise,
                fresh,
                last_epoch,
                length,
            } => {
                let reply = Promised {
                    stamp: envelope.request_id,
                    epoch: *epoch,
                    promise: *promise,
                    fresh: *fresh,
                    last: (*last_epoch, *length),
                };
                self.on_promised(from, *partition_id, reply, now, out);
                None
            }
            Message::Appointed {
                partition_id,
                epoch,
            } => {
                self.on_appointed(from, *partition_id, *epoch);
                None
            }
            Message::LineMoved {
                partition_id,
                line,
                cut,
            } => {
                self.on_line_moved(*partition_id, *line, *cut);
                None
            }
            Message::SetRetention {
                name,
                retention,
                only_check,
            } => self.set_retention(name.as_deref(), *retention, *only_check),
            Message::GetRetention { name } => Some(self.retention(name.as_deref())),
            Message::MoveCut {
                partition_id,
                cut,
                retention,
                added,
                drop_before,
            } => self.move_cut(*partition_id, *cut, *retention, added.clone(), *drop_before),
            Message::GetSnapshots { name } => Some(self.snapshots(name)),
            Message::Ping { token } => Some(Message::Pong { token: *token }),
            Message::RequestSeal { block_id } => {
                if self.in_pool(*block_id) {
                    let _ = self.start_seal(*block_id, now, out);
                }
                None
            }
            Message::Frozen {
                block_id,
                complete,
                piece,
            } => {
                self.on_frozen(from, *block_id, *complete, piece.clone(), now, out);
                None
            }
            Message::AlreadySealed {
                block_id,
                length,
                checksum,
            } if self.is_fresh(from, *block_id, envelope.request_id) => {
                self.on_already_sealed(from, *block_id, *length, *checksum, now, out);
                None
            }
            Message::Built {
                block_id,
                attempt,
                length,
                checksum,
            } => {
                self.on_built(from, *block_id, *attempt, *length, *checksum, now, out);
                None
            }
            Message::BuildFailed { block_id, attempt } => {
                self.on_build_failed(from, *block_id, *attempt, now, out);
                None
            }
            Message::Fetched {
                block_id,
                length,
                checksum,
            } if self.is_fresh(from, *block_id, envelope.request_id) => {
                self.on_fetched(from, *block_id, *length, *checksum, now, out);
                None
            }
            Message::Rewrite {
                block_id,
                length,
                checksum,
                keep,
            } => {
                let (request, version) = (envelope.request_id, (*length, *checksum));
                self.on_rewrite(from, request, *block_id, version, keep.clone(), now, out);
                None
            }
            Message::RewriteEnded {
                block_id,
                length,
                checksum,
                end,
            } if self.is_fresh(from, *block_id, envelope.request_id) => {
                self.on_rewrite_ended(from, *block_id, (*length, *checksum), *end, now, out);
                None
            }
            Message::Dropped { block_id } => {
                self.on_dropped(from, *block_id, envelope.request_id);
                None
            }
            Message::FetchFailed {
                block_id,
                source,
                length,
                checksum,
            } => {
                self.on_fetch_failed(*block_id, *source, *length, *checksum);
                None
            }
            _ => None,
        };
        if let Some(reply) = reply {
            out.reply(&envelope, reply);
        }
    }

    fn tick(&mut self, now: Time, out: &mut Outbox) {
        self.note_start(now);
        self.check_lost(now, out);
        self.seal_old_blocks(now, out);
        self.drive_seals(now, out);
        self.drive_partitions(now, out);
        self.drive_lines(now, out);
        self.drive_rewrites(now, out);
        if self
            .last_repair
            .is_none_or(|t| now >= t.after(self.config.retry_interval))
        {
            self.last_repair = Some(now);
            self.repair(now, out);
            self.repeat_drops(now, out);
        }
    }
}

/// A count of servers as a message carries it.
fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests;
