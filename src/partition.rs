//! The partition service: for each named database, a commit log of B-tree roots, and
//! the decision of which new roots may be added.
//!
//! A *partition* is one named database: a name, a type and a commit log. Each is held
//! by a fixed set of partition servers, its *members*: one *primary*, named by the
//! lookup service for each *epoch*, and the replicas. Every client that commits to a
//! partition talks to its primary.
//!
//! A commit goes like this:
//!
//! 1. The client asks the primary for the head and opens a `BTree` at that root.
//! 2. It edits the tree and flushes it. Only this client knows the new root.
//! 3. It sends `Commit` with its base and the new root, and waits.
//! 4. The primary hands the proposal to the partition's merge worker, which runs the
//!    type's [`MergeFunction`] and answers accept, merge or reject.
//! 5. On accept or merge, the primary appends an entry to its log and sends it to the
//!    replicas. Once a majority of the members hold it, it is committed and the client
//!    is answered.
//!
//! A [`PartitionServer`] is an ordinary [`Service`]: it holds the logs, the queues,
//! the replication state and the roles, and never blocks. Each partition it is primary
//! for has a worker thread, started through a [`WorkerHost`], that it talks to only by
//! messages. Replication and failover are in [`replicate`]. The client is
//! [`PartitionClient`].

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::block_store::{ClientConfig, ClusterBlockStore};
use crate::btree::BTreeConfig;
use crate::service::{Envelope, Outbox, Service, SyncDone, SyncJob, names};
use crate::wire::{
    Bounds, HeldPartition, Message, NodeId, Outcome, PartitionMeta, RejectReason, Time,
};

mod client;
mod log;
pub mod merge;
mod replicate;
mod worker;

pub use crate::host::{LocalHost, WorkerHost};
pub use client::{
    CommitError, Entries, Head, PartitionClient, PartitionClientConfig, PartitionError,
    PartitionInfo, PendingCommit,
};
pub use merge::{Decision, HeadOnly, MergeFunction, Proposal, Registry};

pub use crate::wire::{CommitRejection, TreeCaps};

use log::Log;
#[cfg(test)]
pub(crate) use log::old_path;
pub(crate) use log::{
    LogFile, OLD_EXTENSION, TEMPORARY_EXTENSION, check_old_file, copy_old_file,
    read_file as read_log_file,
};
#[cfg(test)]
pub(crate) use log::{MoveStep, read as read_log};
pub(crate) use log::{new_file as new_log_file, write_file as write_log_file};
use replicate::{Primary, Searched};

/// The default of [`PartitionServerConfig::max_between`]: 4,096 entries, whose logs the
/// table model's catch-up reads in about 3.7 seconds on the second machine
/// (`docs/schema-change-plan.md`, step 1).
pub const MAX_BETWEEN: usize = 4096;

/// The default of [`PartitionServerConfig::log_tail`]: 8,192 entries, about 1 MB of a
/// busy partition's in memory (`docs/commit-log-plan.md`, assumption 3).
pub const LOG_TAIL: usize = 8192;

/// Settings of a partition server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionServerConfig {
    /// How often the server sends the lookup service a heartbeat, and how often it
    /// repeats its registration until the lookup service answers.
    pub heartbeat_interval: Duration,
    /// How often a primary sends each replica an `Append`, and its worker an
    /// unanswered `Evaluate`.
    pub retry_interval: Duration,
    /// Whether a log write is synced to disk before it is acknowledged.
    pub sync_log: bool,
    /// How long a base may have been out of date before a commit on it is rejected.
    pub max_base_age: Duration,
    /// How many commits may wait for one partition's worker.
    pub max_queue: usize,
    /// How long a worker may take over one job.
    pub evaluate_timeout: Duration,
    /// The most roots of the entries between a commit's base and the head that an
    /// `Evaluate` carries, for a merge function that reads them
    /// (`docs/schema-change-plan.md`, section 9). Past it, the job carries none, and says
    /// so.
    pub max_between: usize,
    /// The most entries in one `Append`.
    pub append_batch: usize,
    /// How many entries a member keeps in memory and in its log file, at the least
    /// (`docs/commit-log-plan.md`): once it holds twice as many, the committed entries
    /// before the last `log_tail` move out to its old file, read from it when asked.
    pub log_tail: usize,
    /// The memory budget of the worker's tree.
    pub worker_memory_budget: usize,
    /// The budget of the worker's block cache.
    pub worker_cache_budget: usize,
    /// How long the worker's block client waits for a reply.
    pub worker_request_timeout: Duration,
}

impl Default for PartitionServerConfig {
    /// A heartbeat and a retry a second, a synced log, bases up to an hour old, 64
    /// queued commits, 30 seconds a job, the roots of up to 4,096 entries between, 1024
    /// entries an `Append`, 8,192 entries kept in memory (up to 16,384), and for the
    /// worker a 64 MiB tree, a 16 MiB cache and a 5-second block timeout.
    fn default() -> Self {
        Self {
            heartbeat_interval: Duration::from_secs(1),
            retry_interval: Duration::from_secs(1),
            sync_log: true,
            max_base_age: Duration::from_secs(3600),
            max_queue: 64,
            evaluate_timeout: Duration::from_secs(30),
            max_between: MAX_BETWEEN,
            append_batch: 1024,
            log_tail: LOG_TAIL,
            worker_memory_budget: 64 << 20,
            worker_cache_budget: 16 << 20,
            worker_request_timeout: Duration::from_secs(5),
        }
    }
}

impl PartitionServerConfig {
    /// Checks the rules the settings must follow.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.append_batch == 0 {
            return Err("append_batch must be at least 1");
        }
        // An `Append` of that many entries must fit in a frame.
        if self.append_batch > (crate::wire::MAX_PAYLOAD / crate::wire::partition::ENTRY_LEN) {
            return Err("append_batch must fit in a frame");
        }
        if self.max_queue == 0 {
            return Err("max_queue must be at least 1");
        }
        if self.log_tail == 0 {
            return Err("log_tail must be at least 1");
        }
        // An `Evaluate` of that many roots, each 17 bytes, must fit in a frame.
        if self.max_between > (crate::wire::MAX_PAYLOAD - 128) / 17 {
            return Err("max_between must fit in a frame");
        }
        Ok(())
    }
}

/// The caps of trees built with `config`, or `None` if they do not fit the caps'
/// fields.
pub fn caps_of(config: &BTreeConfig) -> Option<TreeCaps> {
    Some(TreeCaps {
        max_leaf_size: u32::try_from(config.max_leaf_size).ok()?,
        max_branch_entries: u16::try_from(config.max_branch_entries).ok()?,
        max_root_entries: u16::try_from(config.max_root_entries).ok()?,
    })
}

/// A tree config with a partition's caps, and the defaults
/// [`BTreeConfig::new`] derives for the rest.
pub fn tree_config(caps: TreeCaps) -> BTreeConfig {
    BTreeConfig {
        max_root_entries: usize::from(caps.max_root_entries),
        ..BTreeConfig::new(
            caps.max_leaf_size as usize,
            usize::from(caps.max_branch_entries),
        )
    }
}

/// One partition a server holds.
#[derive(Debug)]
struct Partition {
    log: Log,
    /// The promise the log held when this run opened it. This server may become
    /// primary only in a later epoch: one first promised in this run. A server that
    /// restarts is never primary again in an epoch it promised before, so a late
    /// `Appoint` cannot make it one.
    promised_before: u64,
    /// Set while this server is the partition's primary.
    primary: Option<Primary>,
    /// The entries this member knows to be committed, as the primary or from an
    /// `Append`: the most that may move out. After a restart, its log's start.
    committed: u64,
    /// After a move that failed, when to try again.
    move_after: Option<Time>,
}

/// One partition server.
pub struct PartitionServer<H: WorkerHost> {
    dir: PathBuf,
    config: PartitionServerConfig,
    /// This server's own address, which `Appoint` names.
    me: NodeId,
    lookup: NodeId,
    host: H,
    registry: merge::Registry<ClusterBlockStore<H::Endpoint>>,
    partitions: BTreeMap<u64, Partition>,
    /// The partitions whose logs the sync in flight covers, each with its file's
    /// `sync_id`.
    syncing: Vec<(u64, u64)>,
    /// Whether the lookup service has acknowledged this run's registration.
    registered: bool,
    /// The first request id of this run, from the time it started.
    run_base: Option<u64>,
    last_register: Option<Time>,
    last_heartbeat: Option<Time>,
    next_request: u64,
}

/// The extension of a log file, named by partition id in hexadecimal.
pub(crate) const LOG_EXTENSION: &str = "log";

/// The name of a partition's log file in a partition server's directory.
pub(crate) fn log_file_name(partition_id: u64) -> String {
    format!("{partition_id:016x}.{LOG_EXTENSION}")
}

impl<H: WorkerHost> PartitionServer<H> {
    /// Opens the server at `me` whose logs live in `dir`, creating the directory if it
    /// is missing, and replays every log. It holds no role until the lookup service
    /// appoints it again.
    pub fn open(
        dir: impl Into<PathBuf>,
        config: PartitionServerConfig,
        me: NodeId,
        lookup: NodeId,
        host: H,
        registry: merge::Registry<ClusterBlockStore<H::Endpoint>>,
    ) -> io::Result<Self> {
        config
            .validate()
            .map_err(|why| io::Error::new(io::ErrorKind::InvalidInput, why))?;
        let dir = dir.into();
        names::create_dirs(&dir)?;
        let mut partitions = BTreeMap::new();
        let paths = std::fs::read_dir(&dir)?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<io::Result<Vec<_>>>()?;
        // Before anything is deleted or answered from: a process that died between a
        // rename and its sync leaves a name a power loss may still undo.
        names::sync_dir(&dir, true)?;
        for tmp in &paths {
            if partition_id_of(tmp, log::TEMPORARY_EXTENSION).is_some() {
                finish_creation(tmp, &tmp.with_extension(LOG_EXTENSION))?;
            }
        }
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            let Some(id) = partition_id_of(&path, LOG_EXTENSION) else {
                continue;
            };
            // A damaged log is not dropped: this member may have voted or acknowledged
            // entries, and coming back without them could lose a committed entry.
            let log = Log::open(&path, config.sync_log).map_err(|err| {
                io::Error::new(err.kind(), format!("log file {}: {err}", path.display()))
            })?;
            partitions.insert(
                id,
                Partition {
                    promised_before: log.promise(),
                    committed: log.start(),
                    log,
                    primary: None,
                    move_after: None,
                },
            );
        }
        Ok(Self {
            dir,
            config,
            me,
            lookup,
            host,
            registry,
            partitions,
            syncing: Vec::new(),
            registered: false,
            run_base: None,
            last_register: None,
            last_heartbeat: None,
            next_request: 0,
        })
    }

    pub fn config(&self) -> &PartitionServerConfig {
        &self.config
    }

    /// The epoch in which this server is the partition's primary, if it is.
    pub fn primary_epoch(&self, partition_id: u64) -> Option<u64> {
        self.partitions
            .get(&partition_id)?
            .primary
            .as_ref()
            .map(|p| p.epoch)
    }

    /// The entries this server holds of a partition, those moved out to its old file
    /// included, for tests and tools. `None` if it does not hold the partition or
    /// cannot read them.
    pub fn log_entries(&self, partition_id: u64) -> Option<Vec<crate::wire::LogEntry>> {
        let log = &self.partitions.get(&partition_id)?.log;
        log.read_entries(1, log.len()).ok()
    }

    /// The last entry this server has moved out of a partition's log, for tests.
    #[cfg(test)]
    pub(crate) fn log_start(&self, partition_id: u64) -> Option<u64> {
        Some(self.partitions.get(&partition_id)?.log.start())
    }

    /// Marks a partition's log failed, as a move that failed after its rename does, for
    /// tests.
    #[cfg(test)]
    pub(crate) fn fail_log(&mut self, partition_id: u64) {
        if let Some(p) = self.partitions.get_mut(&partition_id) {
            p.log.fail();
        }
    }

    /// How many clients this server, as a partition's primary, remembers, for tests.
    #[cfg(test)]
    pub(crate) fn clients_remembered(&self, partition_id: u64) -> Option<usize> {
        Some(
            self.partitions
                .get(&partition_id)?
                .primary
                .as_ref()?
                .clients_remembered(),
        )
    }

    fn log_path(&self, partition_id: u64) -> PathBuf {
        self.dir.join(log_file_name(partition_id))
    }

    fn request_id(&mut self) -> u64 {
        self.next_request += 1;
        self.run_base.unwrap_or(0) + self.next_request
    }

    /// Notes the first time this run sees: its requests' ids start from it.
    fn note_start(&mut self, now: Time) {
        self.run_base.get_or_insert(now.0 << 20);
    }

    fn is_this_run(&self, request_id: u64) -> bool {
        request_id > self.run_base.unwrap_or(0)
    }

    /// What this server holds, for its registration.
    fn held(&self) -> Vec<HeldPartition> {
        self.partitions
            .iter()
            .map(|(&partition_id, p)| HeldPartition {
                partition_id,
                promise: p.log.promise(),
                last_epoch: p.log.last_epoch(),
                length: p.log.len(),
                primary: p.primary.is_some(),
            })
            .collect()
    }

    /// The partition, creating it from `meta` if this server does not hold it.
    fn partition_or_create(
        &mut self,
        partition_id: u64,
        meta: &PartitionMeta,
    ) -> Option<&mut Partition> {
        if !self.partitions.contains_key(&partition_id) {
            let path = self.log_path(partition_id);
            let log = match Log::create(&path, meta.clone(), self.config.sync_log) {
                Ok(log) => log,
                Err(_) => {
                    let _ = std::fs::remove_file(log::temporary_path(&path));
                    let _ = std::fs::remove_file(&path);
                    return None;
                }
            };
            self.partitions.insert(
                partition_id,
                Partition {
                    log,
                    promised_before: 0,
                    primary: None,
                    committed: 0,
                    move_after: None,
                },
            );
        }
        self.partitions.get_mut(&partition_id)
    }

    /// Starts a merge worker for a partition of type `meta.kind`.
    fn start_worker(&self, meta: &PartitionMeta) -> NodeId {
        let factory = self.registry.factory(&meta.kind);
        let lookup = self.lookup;
        let group = meta.group;
        let mut tree = tree_config(meta.caps);
        tree.memory_budget = self.config.worker_memory_budget;
        let client = ClientConfig {
            request_timeout: self.config.worker_request_timeout,
            cache_budget: self.config.worker_cache_budget,
            ..ClientConfig::default()
        };
        let evaluate_timeout = self.config.evaluate_timeout;
        self.host.start(Box::new(move |jobs, blocks| {
            let setup = worker::WorkerSetup {
                lookup,
                group,
                tree,
                client,
                evaluate_timeout,
                function: factory(),
            };
            worker::run(jobs, blocks, setup);
        }))
    }

    fn on_get_head(&self, partition_id: u64) -> Message {
        match self.ready_primary(partition_id) {
            Ok((p, primary)) => Message::Head {
                epoch: primary.epoch,
                index: primary.commit,
                root: p.log.root_at(primary.commit),
                line: primary.in_force(&p.log).line,
                cut: primary.in_force(&p.log).cut,
            },
            Err(reply) => *reply,
        }
    }

    /// The version at `index`. One before the cut is answered `Reclaimed`, with its root, from
    /// which the client learns whether a snapshot keeps it. An entry that cannot be read from
    /// the old file is answered `Rejected` with `Io`, which the client takes as
    /// `Unavailable`.
    fn on_get_entry(&self, partition_id: u64, index: u64) -> Message {
        match self.ready_primary(partition_id) {
            Ok((p, primary)) if index <= primary.commit => match p.log.read_root(index) {
                Ok(root) if index < primary.in_force(&p.log).cut => {
                    Message::Reclaimed { index, root }
                }
                Ok(root) => Message::Entry { index, root },
                Err(_) => Message::Rejected {
                    reason: RejectReason::Io,
                },
            },
            Ok(_) => Message::NotFound,
            Err(reply) => *reply,
        }
    }

    /// The committed entries from `from` on, as many as one reply holds.
    fn on_get_entries(&self, partition_id: u64, from: u64, most: u64) -> Message {
        let most = most.clamp(1, ENTRIES_AT_ONCE);
        match self.ready_primary(partition_id) {
            Ok((p, primary)) => {
                let head = primary.commit;
                let to = head.min(from.max(1).saturating_add(most - 1));
                let cut = primary.in_force(&p.log).cut;
                match p.log.read_entries(from, to) {
                    Ok(entries) => Message::Entries { head, cut, entries },
                    Err(_) => Message::Rejected {
                        reason: RejectReason::Io,
                    },
                }
            }
            Err(reply) => *reply,
        }
    }

    /// Answers with the version that was the newest at `time`, which is the last committed
    /// entry added at that time or before. Answers `NotFound` if there was none.
    fn on_get_version(&self, partition_id: u64, time: Time) -> Message {
        match self.ready_primary(partition_id) {
            Ok((p, primary)) => match p.log.index_at(time, primary.commit) {
                Ok(0) => Message::NotFound,
                Ok(index) => self.on_get_entry(partition_id, index),
                Err(_) => Message::Rejected {
                    reason: RejectReason::Io,
                },
            },
            Err(reply) => *reply,
        }
    }

    /// The partition and its primary state, if this server is its primary and has
    /// finished taking over. Otherwise the reply to give, boxed: a `Message` is as large
    /// as an `Evaluate`.
    fn ready_primary(&self, partition_id: u64) -> Result<(&Partition, &Primary), Box<Message>> {
        let p = self
            .partitions
            .get(&partition_id)
            .ok_or(Message::NotPrimary)?;
        let primary = p.primary.as_ref().ok_or(Message::NotPrimary)?;
        if !primary.is_ready() {
            return Err(Box::new(Message::NotReady));
        }
        Ok((p, primary))
    }

    /// Handles a `Commit`, with the checks of section 4 in their order, but the second
    /// (already committed), which is a search of the log from the commit's base
    /// (`docs/commit-log-plan.md`, section 5) and comes after the fourth.
    fn on_commit(&mut self, request: Commit, now: Time, out: &mut Outbox) {
        let Some(p) = self.partitions.get_mut(&request.partition_id) else {
            out.send(request.client, request.request_id, Message::NotPrimary);
            return;
        };
        let Some(primary) = &mut p.primary else {
            out.send(request.client, request.request_id, Message::NotPrimary);
            return;
        };
        // 1. Not primary in that epoch, or not ready.
        if primary.epoch != request.epoch {
            out.send(request.client, request.request_id, Message::NotPrimary);
            return;
        }
        if !primary.is_ready() {
            out.send(request.client, request.request_id, Message::NotReady);
            return;
        }
        // 3. A seq this primary has given a final rejection for, while it remembers the
        // client: that answer again.
        if let Some(answer) = primary.rejection_of(request.commit_id) {
            out.send(request.client, request.request_id, answer.clone());
            return;
        }
        // 4. Queued, being evaluated, appended and not yet committed, or searched for:
        // the answer will come, to the latest request.
        if let Some(waiting) = primary.find_waiting(request.commit_id) {
            waiting.client = request.client;
            waiting.request_id = request.request_id;
            return;
        }
        primary.heard(request.commit_id, false, now);
        // 5, first. A base that is an entry of this log, read from the old file if it
        // has moved out. A commit on one that cannot be read is worth sending again.
        let head = primary.commit;
        let base_root = if request.base_index <= head {
            match p.log.read_root(request.base_index) {
                Ok(root) => Some(root),
                Err(_) => {
                    primary.reject(&p.log, &request, CommitRejection::Unavailable, now, out);
                    return;
                }
            }
        } else {
            None
        };
        if base_root != Some(request.base_root) {
            // Nothing can have been added on a base that is not in the log.
            return self.after_search(request, false, now, out);
        }
        // 2. Already committed: an entry of its client after its base with its seq or a
        // later one. A commit is sent again on the base it was first sent on, so its
        // entry, and any later one of its client, comes after it.
        let from = request.base_index + 1;
        let budget = primary.search_budget;
        self.search_from(request, from, budget, now, out);
    }

    /// Searches the log for `commit`'s entry from `from` to the head, reading at most
    /// `budget` entries, which it takes from the primary's budget for this tick. What
    /// it finds answers the commit; reaching the head goes on to the checks after the
    /// search; otherwise the commit waits for the next piece, in `tick`, or is `Busy`
    /// if `max_queue` commits wait for theirs already.
    fn search_from(&mut self, commit: Commit, from: u64, budget: u64, now: Time, out: &mut Outbox) {
        let max_queue = self.config.max_queue;
        let p = self
            .partitions
            .get_mut(&commit.partition_id)
            .expect("its primary searches");
        let primary = p.primary.as_mut().expect("its primary searches");
        let to = primary.commit;
        let searched = replicate::search(&p.log, commit.commit_id, from, to, budget);
        let read = match searched {
            Ok(Searched::Found(entry)) => entry.index + 1 - from,
            Ok(Searched::Nothing) => (to + 1).saturating_sub(from),
            Ok(Searched::Stopped(next)) => next - from,
            Err(_) => 0,
        };
        primary.search_budget = primary.search_budget.saturating_sub(read);
        match searched {
            Ok(Searched::Found(entry)) if entry.commit_id == commit.commit_id => {
                let answer = Message::Committed {
                    index: entry.index,
                    root: entry.root,
                };
                out.send(commit.client, commit.request_id, answer);
            }
            // A later commit of its client: this one was never added, since a client's
            // seqs only rise along the log.
            Ok(Searched::Found(_)) => {
                primary.reject(&p.log, &commit, CommitRejection::Superseded, now, out);
            }
            Ok(Searched::Nothing) => self.after_search(commit, true, now, out),
            // In `tick` the searches were taken out, so one already waiting always has
            // room again; one begun on arrival finds none past `max_queue`.
            Ok(Searched::Stopped(next)) if primary.searches.len() < max_queue => {
                primary.searches.push((commit, next));
            }
            Ok(Searched::Stopped(_)) => {
                primary.reject(&p.log, &commit, CommitRejection::Busy, now, out);
            }
            Err(_) => primary.reject(&p.log, &commit, CommitRejection::Unavailable, now, out),
        }
    }

    /// Gives the primary a new budget of `SEARCH_PIECE` entries for this tick, and goes
    /// on with each search of the log the commits waiting for one have, to the head as
    /// it is now, each its share of the budget. What is left is for searches begun on
    /// arrival until the next tick.
    fn drive_searches(&mut self, partition_id: u64, now: Time, out: &mut Outbox) {
        let Some(primary) = self
            .partitions
            .get_mut(&partition_id)
            .and_then(|p| p.primary.as_mut())
        else {
            return;
        };
        primary.search_budget = replicate::SEARCH_PIECE;
        let searches = std::mem::take(&mut primary.searches);
        let mut left = searches.len() as u64;
        for (commit, next) in searches {
            let Some(primary) = self
                .partitions
                .get_mut(&partition_id)
                .and_then(|p| p.primary.as_mut())
            else {
                return;
            };
            let share = (primary.search_budget / left).max(1);
            left -= 1;
            self.search_from(commit, next, share, now, out);
        }
    }

    /// The checks after the search of the log: a commit below one of its client this
    /// primary has answered or queued, a base not in the log (`known` false), blocks of
    /// another group or from below the line, a base that is not kept any more or out of date
    /// for too long, and a full queue; then the commit is queued.
    fn after_search(&mut self, request: Commit, known: bool, now: Time, out: &mut Outbox) {
        let p = self
            .partitions
            .get_mut(&request.partition_id)
            .expect("its primary checks it");
        let primary = p.primary.as_mut().expect("its primary checks it");
        // 3, continued. Below a seq of the same client that this primary has answered
        // or queued: not in the log after its base (rule 2), not waiting (rule 4), and
        // never evaluated, since it would be added after the later one. Superseded.
        let (client_id, seq) = split_commit_id(request.commit_id);
        if primary
            .latest_seq(client_id)
            .is_some_and(|latest| seq < latest)
        {
            primary.reject(&p.log, &request, CommitRejection::Superseded, now, out);
            return;
        }
        // 5. A base that is not an entry of this log.
        if !known {
            primary.reject(&p.log, &request, CommitRejection::UnknownBase, now, out);
            return;
        }
        // 6. Its blocks belong to another group. That group's clean-up would not ask this
        // partition whether it uses them, and would delete them.
        if request.group != p.log.meta().group {
            primary.reject(&p.log, &request, CommitRejection::WrongGroup, now, out);
            return;
        }
        // 7. It wrote to a block below the line, which may be deleted already. This comes
        // after the search, because a commit that was added before the line moved is still
        // `Committed`.
        if primary.is_expired(&p.log, request.oldest) {
            primary.reject(&p.log, &request, CommitRejection::Expired, now, out);
            return;
        }
        // 8. A base that is not kept any more, or out of date for too long. The first is told
        // by its index, because a new primary counts the age of every base from its own start.
        let head_root = p.log.root_at(primary.commit);
        if primary.is_base_gone(&p.log, &request)
            || primary.base_age(request.base_index, request.base_root, head_root, now)
                > Some(self.config.max_base_age)
        {
            primary.reject(&p.log, &request, CommitRejection::BaseTooOld, now, out);
            return;
        }
        // 9. A full queue.
        if primary.queue.len() >= self.config.max_queue {
            primary.reject(&p.log, &request, CommitRejection::Busy, now, out);
            return;
        }
        // 10. Queued.
        let partition_id = request.partition_id;
        primary.heard(request.commit_id, true, now);
        primary.queue.push_back(request);
        self.drive_queue(partition_id, now, out);
    }

    /// The lookup service asks for the line and the cut `asked` in the partition's log, and
    /// asks again until a committed entry holds them. It is told each time what the last
    /// committed entry holds. It may ask for a higher line each time, and what it asked for
    /// before is in the log by then.
    fn on_move_line(
        &mut self,
        from: NodeId,
        request_id: u64,
        (partition_id, epoch): (u64, u64),
        asked: Bounds,
        now: Time,
        out: &mut Outbox,
    ) {
        let Some(p) = self.partitions.get_mut(&partition_id) else {
            return;
        };
        let Some(primary) = &mut p.primary else {
            return;
        };
        if primary.epoch != epoch || !primary.is_ready() {
            return;
        }
        let Bounds { line, cut } = primary.in_force(&p.log);
        let moved = Message::LineMoved {
            partition_id,
            line,
            cut,
        };
        out.send(from, request_id, moved);
        if line >= asked.line && cut >= asked.cut {
            return;
        }
        primary.asked.line = primary.asked.line.max(asked.line);
        // A cut names a committed entry. One past the head was not worked out from this log.
        if asked.cut <= primary.commit {
            primary.asked.cut = primary.asked.cut.max(asked.cut);
        }
        self.drive_queue(partition_id, now, out);
    }

    /// Adds the entry that moves the line or the cut, if one is asked for that the log does
    /// not hold. Returns whether it added one.
    fn append_line(&mut self, partition_id: u64, now: Time, out: &mut Outbox) -> bool {
        let Some(p) = self.partitions.get_mut(&partition_id) else {
            return false;
        };
        let Some(primary) = &mut p.primary else {
            return false;
        };
        let Bounds { line, cut } = p.log.last().bounds();
        if primary.asked.line <= line && primary.asked.cut <= cut {
            return false;
        }
        let entry = crate::wire::LogEntry {
            line: primary.asked.line.max(line),
            cut: primary.asked.cut.max(cut),
            ..p.log.next_entry(primary.epoch, now)
        };
        if p.log.append(&[entry]).is_err() {
            // The commits go on, and the next one tries again.
            return false;
        }
        primary.current = Some(Current::Line { index: entry.index });
        self.replicate_new_entry(partition_id, now, out);
        self.advance_commit(partition_id, now, out);
        true
    }

    /// Goes on to the next piece of work of `partition_id`, if the one before is done. An
    /// entry that moves the line or the cut comes first, so that no commit is being evaluated when it
    /// is added. Then the next queued commit is evaluated.
    fn drive_queue(&mut self, partition_id: u64, now: Time, out: &mut Outbox) {
        let Some(p) = self.partitions.get_mut(&partition_id) else {
            return;
        };
        let Some(primary) = &mut p.primary else {
            return;
        };
        if !primary.is_ready() || primary.current.is_some() {
            return;
        }
        if self.append_line(partition_id, now, out) {
            return;
        }
        let Some(p) = self.partitions.get_mut(&partition_id) else {
            return;
        };
        let Some(primary) = &mut p.primary else {
            return;
        };
        let (Some(worker), Some(commit)) = (primary.worker, primary.queue.pop_front()) else {
            return;
        };
        // The line may have moved while the commit waited. It cannot move again before the
        // commit's entry is added.
        if primary.is_expired(&p.log, commit.oldest) {
            primary.reject(&p.log, &commit, CommitRejection::Expired, now, out);
            return self.drive_queue(partition_id, now, out);
        }
        // So may the cut.
        if primary.is_base_gone(&p.log, &commit) {
            primary.reject(&p.log, &commit, CommitRejection::BaseTooOld, now, out);
            return self.drive_queue(partition_id, now, out);
        }
        primary.next_job += 1;
        let job = primary.next_job;
        let Ok(evaluate) = primary.evaluate_message(&p.log, &commit, job, self.config.max_between)
        else {
            // The roots between its base and the head cannot be read from the old file.
            primary.reject(&p.log, &commit, CommitRejection::Unavailable, now, out);
            return self.drive_queue(partition_id, now, out);
        };
        out.send(worker, job, evaluate);
        primary.current = Some(Current::Evaluating {
            commit,
            job,
            started: now,
            last_sent: now,
        });
    }

    /// A worker's answer.
    fn on_verdict(
        &mut self,
        from: NodeId,
        partition_id: u64,
        job: u64,
        outcome: Outcome,
        now: Time,
        out: &mut Outbox,
    ) {
        let Some(p) = self.partitions.get_mut(&partition_id) else {
            return;
        };
        let Some(primary) = &mut p.primary else {
            return;
        };
        let matches = matches!(
            &primary.current,
            Some(Current::Evaluating { job: j, .. }) if *j == job
        );
        if !matches || primary.worker != Some(from) {
            return;
        }
        let Some(Current::Evaluating { commit, .. }) = primary.current.take() else {
            unreachable!("checked above");
        };
        let root = match outcome {
            Outcome::Accept => commit.root,
            // The worker's own blocks are from below the line. The client's are not, so
            // the commit is worth sending again, to be merged into new blocks.
            Outcome::Merged { oldest, .. } if primary.is_expired(&p.log, oldest) => {
                primary.reject(&p.log, &commit, CommitRejection::Unavailable, now, out);
                self.drive_queue(partition_id, now, out);
                return;
            }
            Outcome::Merged { root, .. } => root,
            Outcome::Reject(reason) => {
                primary.reject(&p.log, &commit, reason, now, out);
                self.drive_queue(partition_id, now, out);
                return;
            }
            Outcome::Failed => {
                primary.reject(&p.log, &commit, CommitRejection::Unavailable, now, out);
                self.drive_queue(partition_id, now, out);
                return;
            }
        };
        let entry = crate::wire::LogEntry {
            commit_id: commit.commit_id,
            root,
            ..p.log.next_entry(primary.epoch, now)
        };
        if p.log.append(&[entry]).is_err() {
            primary.reject(&p.log, &commit, CommitRejection::Unavailable, now, out);
            self.drive_queue(partition_id, now, out);
            return;
        }
        primary.current = Some(Current::Appended {
            commit,
            index: entry.index,
        });
        self.replicate_new_entry(partition_id, now, out);
        self.advance_commit(partition_id, now, out);
    }

    /// Resends an unanswered `Evaluate`, and replaces a worker that has not answered
    /// in twice `evaluate_timeout`.
    fn drive_worker(&mut self, partition_id: u64, now: Time, out: &mut Outbox) {
        let retry = self.config.retry_interval;
        let limit = self.config.evaluate_timeout * 2;
        let Some(p) = self.partitions.get_mut(&partition_id) else {
            return;
        };
        let Some(primary) = &mut p.primary else {
            return;
        };
        let Some(Current::Evaluating {
            started,
            last_sent,
            job,
            commit,
        }) = &mut primary.current
        else {
            return;
        };
        if now >= started.after(limit) {
            let commit = commit.clone();
            primary.current = None;
            if let Some(old) = primary.worker.take() {
                self.host.stop(old);
            }
            let meta = p.log.meta().clone();
            let worker = self.start_worker(&meta);
            let p = self
                .partitions
                .get_mut(&partition_id)
                .expect("checked above");
            let primary = p.primary.as_mut().expect("checked above");
            primary.worker = Some(worker);
            primary.reject(&p.log, &commit, CommitRejection::Unavailable, now, out);
            self.drive_queue(partition_id, now, out);
        } else if now >= last_sent.after(retry) {
            *last_sent = now;
            let job = *job;
            let commit = commit.clone();
            // Not sent this time if the roots cannot be read: the worker's time limit
            // ends the job if they never can.
            let evaluate = primary.evaluate_message(&p.log, &commit, job, self.config.max_between);
            if let (Some(worker), Ok(evaluate)) = (primary.worker, evaluate) {
                out.send(worker, job, evaluate);
            }
        }
    }

    /// Moves the committed entries before the last `log_tail` of each log that holds
    /// twice that many out to its old file (`docs/commit-log-plan.md`, section 3). Its
    /// syncs are made here. A move that fails is tried again after `retry_interval`,
    /// unless it marked the log failed, which stops the server at its next sync point.
    fn move_entries(&mut self, now: Time) {
        let tail = self.config.log_tail as u64;
        for p in self.partitions.values_mut() {
            // A `log_tail` past any log's length moves nothing.
            if (p.log.entries().len() as u64) < tail.saturating_mul(2)
                || p.move_after.is_some_and(|t| now < t)
            {
                continue;
            }
            // A primary moves by its own commit point alone, which starts at the log's
            // start and walks the entries in memory from there: what it knew as a
            // replica may be ahead of it until its no-op entry is committed.
            let committed = p.primary.as_ref().map_or(p.committed, |pr| pr.commit);
            let upto = committed.min(p.log.len() - tail);
            if upto <= p.log.start() {
                continue;
            }
            p.move_after = match p.log.move_out(upto) {
                Ok(()) => None,
                Err(_) => Some(now.after(self.config.retry_interval)),
            };
        }
    }

    /// Stops being the partition's primary: stops the worker and answers every waiting
    /// commit `NotPrimary`.
    fn step_down(&mut self, partition_id: u64, out: &mut Outbox) {
        let Some(p) = self.partitions.get_mut(&partition_id) else {
            return;
        };
        let Some(primary) = p.primary.take() else {
            return;
        };
        p.committed = p.committed.max(primary.commit);
        if let Some(worker) = primary.worker {
            self.host.stop(worker);
        }
        let current = primary.current.and_then(Current::commit);
        let searched = primary.searches.into_iter().map(|(commit, _)| commit);
        for commit in current.into_iter().chain(primary.queue).chain(searched) {
            out.send(commit.client, commit.request_id, Message::NotPrimary);
        }
    }
}

/// `[client_id: u32] [seq: u32]`.
pub(crate) fn split_commit_id(commit_id: u64) -> (u32, u32) {
    ((commit_id >> 32) as u32, commit_id as u32)
}

/// A log file left under its temporary name at startup. With its first record whole,
/// its creation got as far as the rename, which a crash undid, and the server may
/// have answered from it since: it is renamed into place. Otherwise the creation was
/// cut short, before the server answered for the partition, and it is deleted. So is
/// one beside a log file, which is the partition's log.
fn finish_creation(tmp: &Path, path: &Path) -> io::Result<()> {
    if !path.exists() {
        match Log::open(tmp, false) {
            Ok(log) => {
                drop(log);
                names::rename(tmp, path)?;
                return names::sync_dir(names::dir_of(path), true);
            }
            Err(err) if err.kind() == io::ErrorKind::InvalidData => {}
            Err(err) => return Err(err),
        }
    }
    std::fs::remove_file(tmp)
}

/// Appends `entries`, which must continue it, to the log file at `path`, as a member
/// would, for tests that leave a log as a crash would.
#[cfg(test)]
pub(crate) fn append_to_log(path: &Path, entries: &[crate::wire::LogEntry]) -> io::Result<()> {
    Log::open(path, false)?.append(entries)
}

/// Cuts the log file at `path` back to `length` entries, as a member does when a
/// primary's log replaces its tail.
#[cfg(test)]
pub(crate) fn cut_log(path: &Path, length: u64) -> io::Result<()> {
    Log::open(path, false)?.replace_from(length, &[])
}

/// Moves the entries of the log file at `path` up to `upto` out to its old file, as a
/// member does once they are committed, stopping after `step`.
#[cfg(test)]
pub(crate) fn move_log(path: &Path, upto: u64, step: MoveStep) -> io::Result<()> {
    Log::open(path, false)?.move_until(upto, step)
}

/// The partition id in a path named like a log file with `extension`, if it is one.
pub(crate) fn partition_id_of(path: &Path, extension: &str) -> Option<u64> {
    if path.extension()? != extension {
        return None;
    }
    let stem = path.file_stem()?.to_str()?;
    if stem.len() != 16 {
        return None;
    }
    u64::from_str_radix(stem, 16).ok()
}

/// A commit as the primary holds it while it waits.
#[derive(Debug, Clone)]
struct Commit {
    partition_id: u64,
    epoch: u64,
    /// Where the answer goes: the client and its latest request.
    client: NodeId,
    request_id: u64,
    commit_id: u64,
    base_index: u64,
    base_root: Option<u128>,
    root: Option<u128>,
    /// The group its blocks were written for.
    group: u32,
    /// The oldest block that anything was stored in for it.
    oldest: Option<u64>,
}

/// The most entries one `Entries` holds.
const ENTRIES_AT_ONCE: u64 = 4096;

/// What a primary is working on: a commit, or an entry that moves the line or the cut. Only
/// one at a time.
#[derive(Debug)]
enum Current {
    /// Sent to the worker as `job`.
    Evaluating {
        commit: Commit,
        job: u64,
        started: Time,
        last_sent: Time,
    },
    /// In the log at `index`, not yet committed.
    Appended { commit: Commit, index: u64 },
    /// The entry at `index` moves the line or the cut, and is not yet committed.
    Line { index: u64 },
}

impl Current {
    fn commit(self) -> Option<Commit> {
        match self {
            Current::Evaluating { commit, .. } | Current::Appended { commit, .. } => Some(commit),
            Current::Line { .. } => None,
        }
    }

    fn commit_mut(&mut self) -> Option<&mut Commit> {
        match self {
            Current::Evaluating { commit, .. } | Current::Appended { commit, .. } => Some(commit),
            Current::Line { .. } => None,
        }
    }
}

impl<H: WorkerHost> Drop for PartitionServer<H> {
    /// Stopping a partition server stops its workers.
    fn drop(&mut self) {
        for p in self.partitions.values() {
            if let Some(worker) = p.primary.as_ref().and_then(|p| p.worker) {
                self.host.stop(worker);
            }
        }
    }
}

impl<H: WorkerHost> PartitionServer<H> {
    /// Fails if any log has failed. A log whose sync failed, as it was created, in a
    /// move or at a sync's end, is never trusted again, even with nothing left to sync:
    /// the service stops.
    fn failed_log(&self) -> io::Result<()> {
        match self.partitions.iter().find(|(_, p)| p.log.failed()) {
            Some((id, _)) => Err(io::Error::other(format!(
                "partition {id}: a sync of its log failed"
            ))),
            None => Ok(()),
        }
    }
}

impl<H: WorkerHost> Service for PartitionServer<H> {
    /// Whether any log was written to since the last sync began.
    fn unsynced(&self) -> bool {
        self.partitions.values().any(|p| p.log.has_unsynced())
    }

    /// Begins a sync of every log written to since the last sync began. A replica's
    /// `Appended` and a vote both wait for the sync that covers them, and so does every
    /// `Append` a primary sends, so no member counts an entry before the primary has
    /// it on disk.
    fn begin_sync(&mut self) -> io::Result<Option<SyncJob>> {
        self.failed_log()?;
        let mut files = Vec::new();
        for (&id, partition) in &mut self.partitions {
            if let Some(handle) = partition.log.begin_sync() {
                self.syncing.push((id, partition.log.sync_id()));
                files.extend(handle.map(|handle| (id, handle)));
            }
        }
        if self.syncing.is_empty() {
            return Ok(None);
        }
        Ok(Some(SyncJob::files(files)))
    }

    /// Ends the sync in flight: moves each log's synced length up to the length noted
    /// when it began. Fails if any log's sync failed, this one or one made in a handler
    /// meanwhile, so that no message held for this sync leaves relying on it.
    fn end_sync(&mut self, done: SyncDone) -> io::Result<()> {
        let mut results: BTreeMap<u64, io::Result<()>> = done.into_results().into_iter().collect();
        let mut failed = Ok(());
        for (id, sync_id) in std::mem::take(&mut self.syncing) {
            // With syncing off the job names no file, and nothing can fail.
            let result = results.remove(&id).unwrap_or(Ok(()));
            if let Some(partition) = self.partitions.get_mut(&id)
                && partition.log.sync_id() == sync_id
                && let Err(err) = partition.log.end_sync(result)
                && failed.is_ok()
            {
                failed = Err(err);
            }
        }
        failed?;
        self.failed_log()
    }

    fn sync(&mut self) -> io::Result<()> {
        crate::service::sync_inline(self)
    }

    fn handle(&mut self, envelope: Envelope, now: Time, out: &mut Outbox) {
        self.note_start(now);
        let from = envelope.from;
        let from_lookup = from == self.lookup;
        let request_id = envelope.request_id;
        match envelope.message {
            Message::Ping { token } => out.send(from, request_id, Message::Pong { token }),
            // An answer to a registration this run sent.
            Message::PartitionServerRegistered if from_lookup && self.is_this_run(request_id) => {
                self.registered = true;
                self.last_heartbeat = Some(now);
            }
            Message::Reregister if from_lookup => {
                self.registered = false;
                self.last_register = None;
                self.tick(now, out);
            }
            Message::Promise {
                partition_id,
                epoch,
                meta,
            } if from_lookup => {
                if let Some(reply) = self.on_promise(partition_id, epoch, &meta, out) {
                    out.send(from, request_id, reply);
                }
            }
            Message::Appoint {
                partition_id,
                epoch,
                primary,
                members,
                meta,
            } if from_lookup => {
                let appointed =
                    self.on_appoint(partition_id, epoch, primary, members, &meta, now, out);
                if appointed {
                    out.send(
                        from,
                        request_id,
                        Message::Appointed {
                            partition_id,
                            epoch,
                        },
                    );
                }
            }
            Message::Append {
                partition_id,
                epoch,
                from: first,
                previous_epoch,
                commit,
                entries,
            } => {
                let reply = self.on_append(
                    partition_id,
                    epoch,
                    (first, previous_epoch),
                    commit,
                    &entries,
                    out,
                );
                if let Some(reply) = reply {
                    out.send(from, request_id, reply);
                }
            }
            Message::Appended {
                partition_id,
                epoch,
                length,
            } => self.on_appended(from, partition_id, epoch, length, now, out),
            Message::Mismatch {
                partition_id,
                epoch,
                length,
            } => self.on_mismatch(from, partition_id, epoch, length, now, out),
            Message::Stale {
                partition_id,
                promise,
            } => self.on_stale(partition_id, promise, out),
            Message::MoveLine {
                partition_id,
                epoch,
                line,
                cut,
            } if from == self.lookup => {
                let asked = Bounds { line, cut };
                self.on_move_line(from, request_id, (partition_id, epoch), asked, now, out);
            }
            Message::GetHead { partition_id } => {
                out.send(from, request_id, self.on_get_head(partition_id));
            }
            Message::GetEntry {
                partition_id,
                index,
            } => out.send(from, request_id, self.on_get_entry(partition_id, index)),
            Message::GetEntries {
                partition_id,
                from: first,
                most,
            } => {
                out.send(
                    from,
                    request_id,
                    self.on_get_entries(partition_id, first, most),
                );
            }
            Message::GetVersion { partition_id, time } => {
                out.send(from, request_id, self.on_get_version(partition_id, time));
            }
            Message::Commit {
                partition_id,
                epoch,
                commit_id,
                base_index,
                base_root,
                root,
                group,
                oldest,
            } => {
                let commit = Commit {
                    partition_id,
                    epoch,
                    client: from,
                    request_id,
                    commit_id,
                    base_index,
                    base_root,
                    root,
                    group,
                    oldest,
                };
                self.on_commit(commit, now, out);
            }
            Message::Verdict { job, outcome } => {
                // The job's request id is the job, and the worker belongs to one
                // partition.
                let partition = self
                    .partitions
                    .iter()
                    .find(|(_, p)| p.primary.as_ref().is_some_and(|p| p.worker == Some(from)))
                    .map(|(&id, _)| id);
                if let Some(partition_id) = partition {
                    self.on_verdict(from, partition_id, job, outcome, now, out);
                }
            }
            _ => {}
        }
    }

    fn tick(&mut self, now: Time, out: &mut Outbox) {
        self.note_start(now);
        let due = |last: Option<Time>| {
            last.is_none_or(|t| now >= t.after(self.config.heartbeat_interval))
        };
        if !self.registered {
            if due(self.last_register) {
                self.last_register = Some(now);
                let request = self.request_id();
                let partitions = self.held();
                out.send(
                    self.lookup,
                    request,
                    Message::RegisterPartitionServer { partitions },
                );
            }
        } else if due(self.last_heartbeat) {
            self.last_heartbeat = Some(now);
            let request = self.request_id();
            out.send(self.lookup, request, Message::Heartbeat);
        }
        let primaries: Vec<u64> = self
            .partitions
            .iter()
            .filter(|(_, p)| p.primary.is_some())
            .map(|(&id, _)| id)
            .collect();
        for partition_id in primaries {
            self.drive_replicas(partition_id, now, out);
            self.drive_worker(partition_id, now, out);
            self.drive_queue(partition_id, now, out);
            self.drive_searches(partition_id, now, out);
            if let Some(primary) = self
                .partitions
                .get_mut(&partition_id)
                .and_then(|p| p.primary.as_mut())
            {
                primary.forget(self.config.max_base_age, now);
            }
        }
        self.move_entries(now);
    }
}

impl<H: WorkerHost> std::fmt::Debug for PartitionServer<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PartitionServer")
            .field("me", &self.me)
            .field("dir", &self.dir)
            .field("partitions", &self.partitions.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}
