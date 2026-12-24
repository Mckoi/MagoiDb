//! The partition client: creates and finds partitions through the lookup service,
//! and reads heads and commits through each partition's primary. It runs on the
//! caller's thread and blocks, like the block client, on its own endpoint.
//!
//! A transaction, from the application's side:
//!
//! ```text
//! head = partitions.head("users-db")
//! store.begin_work(info.group)
//! tree = BTree::open(store, head.root, tree_config(info.caps))
//! ... read and edit the tree, including the write set if the type has one ...
//! root = tree.flush()
//! new_head = partitions.commit("users-db", head, root, tree.store().written())
//! tree.reopen(new_head.root)       // it may be a merged root, not the one sent
//! ```

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use crate::block_store::{BlockKey, Written};
use crate::btree::BTreeError;
use crate::transport::Endpoint;
use crate::wire::{
    Bounds, CommitRejection, Keep, KeptSnapshot, LogEntry, Message, NodeId, Retention, Time,
    TreeCaps, decode_frame, encode_frame,
};

/// The first pause while a partition has no primary: it doubles after each, up to half
/// the `request_timeout`.
const FIRST_PAUSE: Duration = Duration::from_millis(10);

/// The pauses while a partition has no primary or its primary is not ready: from
/// [`FIRST_PAUSE`], doubling up to `most`, and from the first again once a primary
/// answers.
#[derive(Debug, Clone, Copy)]
struct Backoff {
    next: Duration,
    most: Duration,
}

impl Backoff {
    fn new(config: &PartitionClientConfig) -> Self {
        let most = config.request_timeout / 2;
        Self {
            next: FIRST_PAUSE.min(most),
            most,
        }
    }

    /// The pause to make now; the next one is twice as long, within the bound.
    fn take(&mut self) -> Duration {
        let pause = self.next;
        self.next = (self.next * 2).min(self.most);
        pause
    }

    fn reset(&mut self) {
        self.next = FIRST_PAUSE.min(self.most);
    }
}

/// Settings of a partition client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionClientConfig {
    /// How long to wait for a reply before sending a request again.
    pub request_timeout: Duration,
    /// How long a commit, or a read of the head, may take in all.
    pub commit_timeout: Duration,
}

impl Default for PartitionClientConfig {
    /// A 5-second request timeout and a 60-second commit timeout.
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(5),
            commit_timeout: Duration::from_secs(60),
        }
    }
}

/// An entry of a partition's log, as a client sees it: its index and its tree's root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Head {
    pub index: u64,
    pub root: Option<BlockKey>,
}

impl Head {
    /// Index 0 and the empty tree: the base of a log with no entries yet. A new
    /// partition's head is the no-op entry of its first epoch, at index 1, once a
    /// primary has been appointed; that entry also holds the empty tree.
    pub const EMPTY: Head = Head {
        index: 0,
        root: None,
    };
}

/// What the lookup service holds about a partition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionInfo {
    pub id: u64,
    pub kind: String,
    pub caps: TreeCaps,
    /// The group the partition belongs to. Its trees are written to blocks of that group.
    pub group: u32,
}

/// A commit whose outcome is not known. [`resume`](PartitionClient::resume) sends it
/// again and gets the true answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCommit {
    name: String,
    commit_id: u64,
    /// Boxed to keep the errors that hold a `PendingCommit` small.
    proposed: Box<Proposed>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Proposed {
    base: Head,
    root: Option<BlockKey>,
    written: Written,
}

impl PendingCommit {
    pub fn commit_id(&self) -> u64 {
        self.commit_id
    }

    /// The name of the partition the commit is for.
    pub fn partition(&self) -> &str {
        &self.name
    }

    /// The root the commit proposed.
    pub fn root(&self) -> Option<BlockKey> {
        self.proposed.root
    }
}

/// Why a partition operation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartitionError {
    /// No partition has that name.
    NotFound,
    /// A partition of that name exists with another type or other caps.
    Exists,
    /// Too few partition servers are alive to create the partition.
    NoServers,
    /// A name or type outside 1 to 255 bytes.
    InvalidName,
    /// Caps that make no valid tree.
    InvalidCaps(&'static str),
    /// The version asked for, or being read, is not kept any more
    /// ([`Retention`](crate::wire::Retention)). What a transaction reads fails so too if the
    /// transaction is too old to commit, since what it has written may be gone.
    Reclaimed,
    /// A window shorter than the system takes, which is this long.
    WindowTooShort(Duration),
    /// A retention's snapshots must be this far apart at least.
    SnapshotsTooClose(Duration),
    /// No answer in time.
    Unavailable,
}

/// Entries of a partition's log, and what its last committed entry holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entries {
    pub entries: Vec<LogEntry>,
    /// The index of the last committed entry.
    pub head: u64,
    /// The oldest version kept.
    pub cut: u64,
}

impl fmt::Display for PartitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PartitionError::NotFound => write!(f, "no such partition"),
            PartitionError::Exists => write!(f, "the partition exists with another type"),
            PartitionError::NoServers => write!(f, "too few partition servers"),
            PartitionError::InvalidName => write!(f, "a name must be 1 to 255 bytes"),
            PartitionError::InvalidCaps(why) => write!(f, "invalid caps: {why}"),
            PartitionError::Reclaimed => write!(f, "the version is not kept any more"),
            PartitionError::SnapshotsTooClose(least) => {
                write!(f, "snapshots must be {} apart at least", Keep::For(*least))
            }
            PartitionError::WindowTooShort(least) => {
                write!(
                    f,
                    "versions must be kept for {} at least",
                    Keep::For(*least)
                )
            }
            PartitionError::Unavailable => write!(f, "the partition is unavailable"),
        }
    }
}

impl std::error::Error for PartitionError {}

/// Why a commit was not added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitError {
    /// The commit was rejected. Its changes are lost: start again from `head`.
    Rejected {
        reason: CommitRejection,
        head: Head,
    },
    /// No answer before `commit_timeout`. The commit may or may not have been added.
    InDoubt(PendingCommit),
    Partition(PartitionError),
}

impl fmt::Display for CommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommitError::Rejected { reason, head } => {
                write!(f, "commit rejected ({reason:?}), head {}", head.index)
            }
            CommitError::InDoubt(_) => write!(f, "the commit's outcome is not known"),
            CommitError::Partition(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for CommitError {}

impl From<PartitionError> for CommitError {
    fn from(err: PartitionError) -> Self {
        CommitError::Partition(err)
    }
}

/// Where a partition is, as last located.
#[derive(Debug, Clone)]
struct Located {
    info: PartitionInfo,
    epoch: u64,
    primary: Option<NodeId>,
}

/// A client of the partition service, reached through an [`Endpoint`].
pub struct PartitionClient<E: Endpoint> {
    endpoint: E,
    lookup: NodeId,
    config: PartitionClientConfig,
    client_id: Option<u32>,
    /// The seq of the next commit.
    next_seq: u32,
    next_request: u64,
    located: HashMap<String, Located>,
}

impl<E: Endpoint> fmt::Debug for PartitionClient<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PartitionClient")
            .field("node", &self.endpoint.id())
            .field("client_id", &self.client_id)
            .finish_non_exhaustive()
    }
}

fn root_of(root: Option<u128>) -> Option<BlockKey> {
    root.map(BlockKey::from_u128)
}

fn wire_root(root: Option<BlockKey>) -> Option<u128> {
    root.map(BlockKey::as_u128)
}

fn valid_name(name: &str) -> bool {
    (1..=crate::wire::partition::MAX_NAME).contains(&name.len())
}

impl<E: Endpoint> PartitionClient<E> {
    /// A client that finds partitions through the lookup service at `lookup`. It
    /// registers, and so gets its `client_id`, on its first commit.
    pub fn new(endpoint: E, lookup: NodeId, config: PartitionClientConfig) -> Self {
        Self {
            endpoint,
            lookup,
            config,
            client_id: None,
            next_seq: 1,
            next_request: 0,
            located: HashMap::new(),
        }
    }

    /// This client's id, once it has registered.
    pub fn client_id(&self) -> Option<u32> {
        self.client_id
    }

    /// The `commit_id` the next commit will carry, registering first if need be. An
    /// application can note it, with what the commit changes, before committing.
    pub fn next_commit_id(&mut self) -> Result<u64, PartitionError> {
        let client_id = self.register()?;
        Ok((u64::from(client_id) << 32) | u64::from(self.next_seq))
    }

    /// Creates a partition. Creating one that exists with the same type and caps
    /// succeeds.
    pub fn create(&mut self, name: &str, kind: &str, caps: TreeCaps) -> Result<(), PartitionError> {
        if !valid_name(name) || !valid_name(kind) {
            return Err(PartitionError::InvalidName);
        }
        match super::tree_config(caps).validate() {
            Err(BTreeError::InvalidConfig(why)) => return Err(PartitionError::InvalidCaps(why)),
            Err(_) => return Err(PartitionError::InvalidCaps("caps make no valid tree")),
            Ok(()) => {}
        }
        let message = Message::CreatePartition {
            name: name.to_string(),
            kind: kind.to_string(),
            caps,
        };
        match self.call(self.lookup, &message) {
            Some(Message::PartitionCreated { .. }) => Ok(()),
            Some(Message::PartitionExists) => Err(PartitionError::Exists),
            Some(Message::NoServers) => Err(PartitionError::NoServers),
            _ => Err(PartitionError::Unavailable),
        }
    }

    /// Finds a partition: its id, type and caps.
    pub fn open(&mut self, name: &str) -> Result<PartitionInfo, PartitionError> {
        Ok(self.locate(name)?.info)
    }

    /// The partition's head: its last committed entry.
    pub fn head(&mut self, name: &str) -> Result<Head, PartitionError> {
        Ok(self.head_and_bounds(name)?.0)
    }

    /// The partition's head, its *line* and its *cut*. The line is a block id. Blocks below
    /// it may be deleted, so a commit that wrote to one is refused
    /// ([`Expired`](CommitRejection::Expired)). The cut is the oldest version kept.
    pub fn head_and_bounds(&mut self, name: &str) -> Result<(Head, Bounds), PartitionError> {
        match self.ask_primary(name, |id| Message::GetHead { partition_id: id })? {
            Message::Head {
                index,
                root,
                line,
                cut,
                ..
            } => {
                let root = root_of(root);
                Ok((Head { index, root }, Bounds { line, cut }))
            }
            _ => Err(PartitionError::Unavailable),
        }
    }

    /// The committed entry at `index`, to open an older version of the database. Fails with
    /// `Reclaimed` if that version is not kept any more, and is no snapshot either.
    pub fn entry(&mut self, name: &str, index: u64) -> Result<Head, PartitionError> {
        let message = |id| Message::GetEntry {
            partition_id: id,
            index,
        };
        self.ask_entry(name, message)
    }

    /// The version that was the newest at `time`, which is the last committed entry added at
    /// that time or before. Fails with `NotFound` if there was none, and with `Reclaimed` if it
    /// is not kept any more.
    pub fn version_at(&mut self, name: &str, time: Time) -> Result<Head, PartitionError> {
        self.ask_entry(name, |id| Message::GetVersion {
            partition_id: id,
            time,
        })
    }

    /// The committed entries from the index `from` on, as many as one reply holds. Entries
    /// before the cut are given too, though the blocks of their versions may be gone.
    pub fn entries(&mut self, name: &str, from: u64) -> Result<Entries, PartitionError> {
        self.some_entries(name, from, u64::MAX)
    }

    /// The same, but `most` entries at the most.
    pub fn some_entries(
        &mut self,
        name: &str,
        from: u64,
        most: u64,
    ) -> Result<Entries, PartitionError> {
        let message = |id| Message::GetEntries {
            partition_id: id,
            from,
            most,
        };
        match self.ask_primary(name, message)? {
            Message::Entries { head, cut, entries } => Ok(Entries { entries, head, cut }),
            _ => Err(PartitionError::Unavailable),
        }
    }

    /// Sets how long the partition `name` keeps its old versions, or, with no name, how long
    /// each partition made later does. Fails with `WindowTooShort` for a window that a
    /// transaction could outlast, and with `SnapshotsTooClose` for snapshots closer together
    /// than the lookup service allows.
    pub fn set_retention(
        &mut self,
        name: Option<&str>,
        retention: Retention,
    ) -> Result<(), PartitionError> {
        self.send_retention(name, retention, false)
    }

    /// Fails as [`set_retention`](Self::set_retention) would, and sets nothing.
    pub fn check_retention(
        &mut self,
        name: Option<&str>,
        retention: Retention,
    ) -> Result<(), PartitionError> {
        self.send_retention(name, retention, true)
    }

    fn send_retention(
        &mut self,
        name: Option<&str>,
        retention: Retention,
        only_check: bool,
    ) -> Result<(), PartitionError> {
        self.ask_retention(name, |name| Message::SetRetention {
            name,
            retention,
            only_check,
        })?;
        Ok(())
    }

    /// How long the partition `name` keeps its old versions, or each partition made later.
    pub fn retention(&mut self, name: Option<&str>) -> Result<Retention, PartitionError> {
        self.ask_retention(name, |name| Message::GetRetention { name })
    }

    fn ask_retention(
        &mut self,
        name: Option<&str>,
        message: impl FnOnce(Option<String>) -> Message,
    ) -> Result<Retention, PartitionError> {
        if name.is_some_and(|name| !valid_name(name)) {
            return Err(PartitionError::InvalidName);
        }
        let message = message(name.map(str::to_string));
        match self.call(self.lookup, &message) {
            Some(Message::RetentionIs { retention }) => Ok(retention),
            Some(Message::NotFound) => Err(PartitionError::NotFound),
            Some(Message::RetentionTooShort { least }) => {
                let least = Duration::from_millis(least);
                Err(PartitionError::WindowTooShort(least))
            }
            Some(Message::SnapshotsTooClose { least }) => {
                let least = Duration::from_millis(least);
                Err(PartitionError::SnapshotsTooClose(least))
            }
            _ => Err(PartitionError::Unavailable),
        }
    }

    /// The versions of the partition `name` that are kept as snapshots, in order, and the last
    /// cut that was taken for it. They are complete up to that cut, which the partition's log
    /// may not hold yet.
    pub fn snapshots(&mut self, name: &str) -> Result<(u64, Vec<KeptSnapshot>), PartitionError> {
        if !valid_name(name) {
            return Err(PartitionError::InvalidName);
        }
        let name = name.to_string();
        match self.call(self.lookup, &Message::GetSnapshots { name }) {
            Some(Message::SnapshotsAre { cut, snapshots }) => Ok((cut, snapshots)),
            Some(Message::NotFound) => Err(PartitionError::NotFound),
            _ => Err(PartitionError::Unavailable),
        }
    }

    /// Whether the version `head` of the partition `name` is not kept any more. One before the
    /// cut is still kept if a snapshot has its root, whatever the index it was read by: an
    /// entry can repeat the root of the one before it.
    pub(crate) fn is_reclaimed(&mut self, name: &str, head: Head) -> Result<bool, PartitionError> {
        let (_, bounds) = self.head_and_bounds(name)?;
        Ok(head.index < bounds.cut && !self.is_snapshot(name, head.root)?)
    }

    fn is_snapshot(&mut self, name: &str, root: Option<BlockKey>) -> Result<bool, PartitionError> {
        let root = root.map(|key| key.as_u128());
        Ok(self.snapshots(name)?.1.iter().any(|s| s.root == root))
    }

    fn ask_entry(
        &mut self,
        name: &str,
        message: impl Fn(u64) -> Message,
    ) -> Result<Head, PartitionError> {
        match self.ask_primary(name, message)? {
            Message::Entry { index, root } => Ok(Head {
                index,
                root: root_of(root),
            }),
            Message::NotFound => Err(PartitionError::NotFound),
            Message::Reclaimed { index, root } => {
                let root = root_of(root);
                match self.is_snapshot(name, root)? {
                    true => Ok(Head { index, root }),
                    false => Err(PartitionError::Reclaimed),
                }
            }
            _ => Err(PartitionError::Unavailable),
        }
    }

    /// Asks for `root`, built on `base`, to be added, and returns the new head. Its
    /// root may be a merged one, not `root`: the caller continues from it.
    ///
    /// `written` says what the block client wrote for the commit since its work began. The
    /// primary refuses the commit if that was for another group than the partition's, or to
    /// a block below the partition's line.
    ///
    /// A `root` equal to the base's is answered at once with the base.
    pub fn commit(
        &mut self,
        name: &str,
        base: Head,
        root: Option<BlockKey>,
        written: Written,
    ) -> Result<Head, CommitError> {
        if root == base.root {
            return Ok(base);
        }
        let client_id = self.register()?;
        let seq = self.next_seq;
        self.next_seq = self
            .next_seq
            .checked_add(1)
            .ok_or(PartitionError::Unavailable)?;
        let pending = PendingCommit {
            name: name.to_string(),
            commit_id: (u64::from(client_id) << 32) | u64::from(seq),
            proposed: Box::new(Proposed {
                base,
                root,
                written,
            }),
        };
        self.resume(pending)
    }

    /// Sends a commit that ended in doubt again, with the same `commit_id`, and returns
    /// its true answer: the head if it was added, before or now. If it was not added and
    /// a later commit of this client has been answered or queued since, it is rejected
    /// as [`Superseded`](CommitRejection::Superseded).
    ///
    /// Only an answer from the primary asked now counts. A late rejection from an
    /// earlier primary can be about a commit the new one has added since.
    ///
    /// It starts from where the partition was last located, if it has been, and asks
    /// the lookup service only when it has not, when the primary says it is not one,
    /// or when the primary is silent: for one window if it came from that cache,
    /// since it may have failed long ago, and for two if it was just located. While
    /// the partition has no primary it pauses between asking: 10 ms at first, doubling
    /// up to half the `request_timeout`, and 10 ms again once a primary is found.
    pub fn resume(&mut self, pending: PendingCommit) -> Result<Head, CommitError> {
        let deadline = self.endpoint.now().after(self.config.commit_timeout);
        // The requests sent to `sent_to`, the primary and epoch asked now.
        let mut sent: Vec<u64> = Vec::new();
        let mut sent_to: Option<(NodeId, u64)> = None;
        let mut target: Option<(NodeId, u64, u64)> = self
            .located
            .get(&pending.name)
            .and_then(|l| l.primary.map(|primary| (primary, l.epoch, l.info.id)));
        // Whether `target` came from the cache.
        let mut cached = target.is_some();
        let mut silent = 0;
        let mut backoff = Backoff::new(&self.config);
        loop {
            let now = self.endpoint.now();
            if now >= deadline || self.endpoint.is_closed() {
                return Err(CommitError::InDoubt(pending));
            }
            let (primary, epoch, partition_id) = match target {
                Some(t) => t,
                None => match self.locate(&pending.name) {
                    Ok(Located {
                        primary: Some(primary),
                        epoch,
                        info,
                    }) => {
                        let t = (primary, epoch, info.id);
                        target = Some(t);
                        backoff.reset();
                        t
                    }
                    Err(PartitionError::NotFound) => {
                        return Err(PartitionError::NotFound.into());
                    }
                    // No primary while an epoch is decided: ask again shortly.
                    _ => {
                        self.pause_until(backoff.take(), deadline);
                        continue;
                    }
                },
            };
            let proposed = &pending.proposed;
            let message = Message::Commit {
                partition_id,
                epoch,
                commit_id: pending.commit_id,
                base_index: proposed.base.index,
                base_root: wire_root(proposed.base.root),
                root: wire_root(proposed.root),
                group: proposed.written.group,
                oldest: proposed.written.oldest,
            };
            if sent_to != Some((primary, epoch)) {
                sent.clear();
                sent_to = Some((primary, epoch));
            }
            sent.push(self.send(primary, &message));
            let window = now.after(self.config.request_timeout).min(deadline);
            // Waits out the window, unless a final answer comes.
            loop {
                match self.wait(&sent, window) {
                    Some(Message::Committed { index, root }) => {
                        return Ok(Head {
                            index,
                            root: root_of(root),
                        });
                    }
                    Some(Message::CommitRejected {
                        reason,
                        head_index,
                        head_root,
                    }) if !reason.is_retryable() => {
                        let head = Head {
                            index: head_index,
                            root: root_of(head_root),
                        };
                        return Err(CommitError::Rejected { reason, head });
                    }
                    Some(Message::NotPrimary) => {
                        target = None;
                        cached = false;
                        silent = 0;
                        break;
                    }
                    // Busy, unavailable or not ready: sent again once the window ends.
                    // The primary answered, so it is kept as if just located.
                    Some(_) => {
                        silent = 0;
                        cached = false;
                    }
                    None => {
                        silent += 1;
                        // A silent primary may have failed: ask where it is now.
                        if silent >= 2 || cached {
                            target = None;
                            cached = false;
                            silent = 0;
                        }
                        break;
                    }
                }
            }
        }
    }

    /// Registers with the lookup service if this client has not yet.
    fn register(&mut self) -> Result<u32, PartitionError> {
        if let Some(id) = self.client_id {
            return Ok(id);
        }
        match self.call(self.lookup, &Message::RegisterClient) {
            Some(Message::ClientRegistered { client_id }) => {
                self.client_id = Some(client_id);
                Ok(client_id)
            }
            _ => Err(PartitionError::Unavailable),
        }
    }

    /// Asks the lookup service where a partition is now.
    fn locate(&mut self, name: &str) -> Result<Located, PartitionError> {
        if !valid_name(name) {
            return Err(PartitionError::InvalidName);
        }
        let message = Message::LocatePartition {
            name: name.to_string(),
        };
        match self.call(self.lookup, &message) {
            Some(Message::PartitionLocated {
                partition_id,
                kind,
                caps,
                group,
                epoch,
                primary,
                ..
            }) => {
                let located = Located {
                    info: PartitionInfo {
                        id: partition_id,
                        kind,
                        caps,
                        group,
                    },
                    epoch,
                    primary,
                };
                self.located.insert(name.to_string(), located.clone());
                Ok(located)
            }
            Some(Message::NotFound) => Err(PartitionError::NotFound),
            _ => Err(PartitionError::Unavailable),
        }
    }

    /// Sends a request made by `message` to the partition's primary, finding the
    /// primary again when it is silent or says it is not one, until a reply other than
    /// `NotPrimary` or `NotReady` comes or `commit_timeout` passes. While the partition
    /// has no primary, or its primary is not ready, it pauses between tries: 10 ms at
    /// first, doubling up to half the `request_timeout`, and 10 ms again for a primary
    /// it has not found before.
    fn ask_primary(
        &mut self,
        name: &str,
        message: impl Fn(u64) -> Message,
    ) -> Result<Message, PartitionError> {
        let deadline = self.endpoint.now().after(self.config.commit_timeout);
        let mut fresh = false;
        let mut backoff = Backoff::new(&self.config);
        // The primary last found: the pauses start again from the first for a new one.
        let mut found: Option<NodeId> = None;
        loop {
            if self.endpoint.now() >= deadline || self.endpoint.is_closed() {
                return Err(PartitionError::Unavailable);
            }
            let located = match self.located.get(name) {
                Some(located) if !fresh => located.clone(),
                _ => match self.locate(name) {
                    Ok(located) => located,
                    Err(PartitionError::Unavailable) => continue,
                    Err(err) => return Err(err),
                },
            };
            let Some(primary) = located.primary else {
                self.pause_until(backoff.take(), deadline);
                fresh = true;
                continue;
            };
            if found != Some(primary) {
                found = Some(primary);
                backoff.reset();
            }
            let request = self.send(primary, &message(located.info.id));
            let until = self.endpoint.now().after(self.config.request_timeout);
            match self.wait(&[request], until) {
                Some(Message::NotPrimary) | None => fresh = true,
                Some(Message::NotReady) => {
                    self.pause_until(backoff.take(), deadline);
                }
                Some(reply) => return Ok(reply),
            }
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

    /// Waits until `until` for a reply to one of the requests in `sent`. Other frames
    /// are dropped.
    fn wait(&mut self, sent: &[u64], until: Time) -> Option<Message> {
        loop {
            let now = self.endpoint.now();
            if now >= until {
                return None;
            }
            let (sender, frame) = self.endpoint.recv(until.since(now))?;
            let Ok(frame) = decode_frame(&frame) else {
                continue;
            };
            if frame.from == sender && sent.contains(&frame.request_id) {
                return Some(frame.message);
            }
        }
    }

    /// Waits for `d` on this client's endpoint, dropping whatever arrives, so that a
    /// simulated network's clock moves while it waits. It returns early if the
    /// endpoint is closed.
    pub fn pause(&mut self, d: Duration) {
        let until = self.endpoint.now().after(d);
        while self.endpoint.now() < until {
            if self.wait(&[], until).is_none() && self.endpoint.is_closed() {
                return;
            }
        }
    }

    /// Pauses for `d`, or until `deadline` if that comes first.
    fn pause_until(&mut self, d: Duration, deadline: Time) {
        let now = self.endpoint.now();
        self.pause(d.min(deadline.since(now)));
    }

    /// Sends `message` up to three times, `request_timeout` apart, and returns the
    /// first reply to any of them.
    fn call(&mut self, to: NodeId, message: &Message) -> Option<Message> {
        let mut sent = Vec::new();
        for _ in 0..3 {
            sent.push(self.send(to, message));
            let until = self.endpoint.now().after(self.config.request_timeout);
            if let Some(reply) = self.wait(&sent, until) {
                return Some(reply);
            }
            if self.endpoint.is_closed() {
                return None;
            }
        }
        None
    }
}

#[cfg(test)]
mod tests;
