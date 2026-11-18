//! The partition client: creates and finds partitions through the lookup service,
//! and reads heads and commits through each partition's primary. It runs on the
//! caller's thread and blocks, like the block client, on its own endpoint.
//!
//! A transaction, from the application's side:
//!
//! ```text
//! head = partitions.head("users-db")
//! tree = BTree::open(store, head.root, tree_config(info.caps))
//! ... read and edit the tree, including the write set if the type has one ...
//! root = tree.flush()
//! new_head = partitions.commit("users-db", head, root)
//! tree.reopen(new_head.root)       // it may be a merged root, not the one sent
//! ```

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use crate::block_store::BlockKey;
use crate::btree::BTreeError;
use crate::transport::Endpoint;
use crate::wire::{CommitRejection, Message, NodeId, Time, TreeCaps, decode_frame, encode_frame};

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
}

/// A commit whose outcome is not known. [`resume`](PartitionClient::resume) sends it
/// again and gets the true answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCommit {
    name: String,
    commit_id: u64,
    base: Head,
    root: Option<BlockKey>,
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
        self.root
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
    /// No answer in time.
    Unavailable,
}

impl fmt::Display for PartitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PartitionError::NotFound => write!(f, "no such partition"),
            PartitionError::Exists => write!(f, "the partition exists with another type"),
            PartitionError::NoServers => write!(f, "too few partition servers"),
            PartitionError::InvalidName => write!(f, "a name must be 1 to 255 bytes"),
            PartitionError::InvalidCaps(why) => write!(f, "invalid caps: {why}"),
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
        match self.ask_primary(name, |id| Message::GetHead { partition_id: id })? {
            Message::Head { index, root, .. } => Ok(Head {
                index,
                root: root_of(root),
            }),
            _ => Err(PartitionError::Unavailable),
        }
    }

    /// The committed entry at `index`, to open an older version of the database.
    pub fn entry(&mut self, name: &str, index: u64) -> Result<Head, PartitionError> {
        let message = |id| Message::GetEntry {
            partition_id: id,
            index,
        };
        match self.ask_primary(name, message)? {
            Message::Entry { index, root } => Ok(Head {
                index,
                root: root_of(root),
            }),
            Message::NotFound => Err(PartitionError::NotFound),
            _ => Err(PartitionError::Unavailable),
        }
    }

    /// Asks for `root`, built on `base`, to be added, and returns the new head. Its
    /// root may be a merged one, not `root`: the caller continues from it.
    ///
    /// A `root` equal to the base's is answered at once with the base.
    pub fn commit(
        &mut self,
        name: &str,
        base: Head,
        root: Option<BlockKey>,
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
            base,
            root,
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
    /// since it may have failed long ago, and for two if it was just located.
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
                        t
                    }
                    Err(PartitionError::NotFound) => {
                        return Err(PartitionError::NotFound.into());
                    }
                    // No primary while an epoch is decided: ask again shortly.
                    _ => {
                        self.pause(self.config.request_timeout / 2);
                        continue;
                    }
                },
            };
            let message = Message::Commit {
                partition_id,
                epoch,
                commit_id: pending.commit_id,
                base_index: pending.base.index,
                base_root: wire_root(pending.base.root),
                root: wire_root(pending.root),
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
                epoch,
                primary,
                ..
            }) => {
                let located = Located {
                    info: PartitionInfo {
                        id: partition_id,
                        kind,
                        caps,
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
    /// `NotPrimary` or `NotReady` comes or `commit_timeout` passes.
    fn ask_primary(
        &mut self,
        name: &str,
        message: impl Fn(u64) -> Message,
    ) -> Result<Message, PartitionError> {
        let deadline = self.endpoint.now().after(self.config.commit_timeout);
        let mut fresh = false;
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
                self.pause(self.config.request_timeout / 2);
                fresh = true;
                continue;
            };
            let request = self.send(primary, &message(located.info.id));
            let until = self.endpoint.now().after(self.config.request_timeout);
            match self.wait(&[request], until) {
                Some(Message::NotPrimary) | None => fresh = true,
                Some(Message::NotReady) => {
                    self.pause(self.config.request_timeout / 2);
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
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::transport::sim::{SimConfig, SimEndpoint, SimNetwork};

    /// The next frame at `endpoint`: its sender, request id and message.
    fn next(endpoint: &SimEndpoint) -> (NodeId, u64, Message) {
        let (_, frame) = endpoint.recv(Duration::from_secs(10)).expect("a frame");
        let frame = decode_frame(&frame).unwrap();
        (frame.from, frame.request_id, frame.message)
    }

    fn reply(from: &SimEndpoint, to: NodeId, request_id: u64, message: &Message) {
        from.send(to, encode_frame(request_id, from.id(), message));
    }

    fn located(primary: NodeId, epoch: u64) -> Message {
        Message::PartitionLocated {
            partition_id: 1,
            kind: "head-only".to_string(),
            caps: TreeCaps {
                max_leaf_size: 64,
                max_branch_entries: 8,
                max_root_entries: 8,
            },
            epoch,
            primary: Some(primary),
            members: vec![NodeId(500), NodeId(501)],
        }
    }

    /// `resume` asks P0, which stays silent, then P1, the new primary, which adds the
    /// commit. P0's rejection, sent before it was replaced, arrives late and first. It
    /// is not taken: the answer is P1's.
    #[test]
    fn resume_takes_only_the_answers_of_the_primary_it_asks_now() {
        let network = SimNetwork::new(SimConfig::default());
        let lookup = network.endpoint(NodeId::LOOKUP);
        let old = network.endpoint(NodeId(500));
        let new = network.endpoint(NodeId(501));
        let config = PartitionClientConfig {
            request_timeout: Duration::from_millis(100),
            commit_timeout: Duration::from_secs(5),
        };
        let pending = PendingCommit {
            name: "db".to_string(),
            commit_id: (1 << 32) | 1,
            base: Head {
                index: 1,
                root: None,
            },
            root: Some(BlockKey::from_u128(5)),
        };
        let answer = Arc::new(Mutex::new(None));
        let out = answer.clone();
        network.start_thread(move |a, _| {
            let mut client = PartitionClient::new(a, NodeId::LOOKUP, config);
            *out.lock().unwrap() = Some(client.resume(pending));
        });
        // Located at P0, which gets the commit twice and says nothing.
        let (client, request, _) = next(&lookup);
        reply(&lookup, client, request, &located(old.id(), 1));
        let (_, first, _) = next(&old);
        next(&old);
        // Located again, at P1.
        let (_, request, _) = next(&lookup);
        reply(&lookup, client, request, &located(new.id(), 2));
        let (_, to_new, message) = next(&new);
        assert!(matches!(message, Message::Commit { epoch: 2, .. }));
        // P0's rejection arrives, then P1's answer.
        let rejected = Message::CommitRejected {
            reason: CommitRejection::BaseTooOld,
            head_index: 1,
            head_root: None,
        };
        reply(&old, client, first, &rejected);
        network.run_for(Duration::from_millis(20));
        let committed = Message::Committed {
            index: 2,
            root: Some(5),
        };
        reply(&new, client, to_new, &committed);
        network.run_for(Duration::from_millis(50));
        assert_eq!(
            *answer.lock().unwrap(),
            Some(Ok(Head {
                index: 2,
                root: Some(BlockKey::from_u128(5))
            }))
        );
        network.shutdown();
    }

    fn quick() -> PartitionClientConfig {
        PartitionClientConfig {
            request_timeout: Duration::from_millis(100),
            commit_timeout: Duration::from_secs(5),
        }
    }

    /// Starts a client on a hosted thread that registers and makes two commits to
    /// "db", each on the last's head, and returns where their answers will be.
    fn two_commits(network: &SimNetwork) -> Arc<Mutex<Vec<Result<Head, CommitError>>>> {
        let answers = Arc::new(Mutex::new(Vec::new()));
        let out = answers.clone();
        network.start_thread(move |a, _| {
            let mut client = PartitionClient::new(a, NodeId::LOOKUP, quick());
            let first = client.commit("db", Head::EMPTY, Some(BlockKey::from_u128(5)));
            let base = first.clone().unwrap_or(Head::EMPTY);
            out.lock().unwrap().push(first);
            let second = client.commit("db", base, Some(BlockKey::from_u128(6)));
            out.lock().unwrap().push(second);
        });
        answers
    }

    /// Answers the client's registration, then its `LocatePartition` with `primary`,
    /// and returns the client's address.
    fn register_and_locate(lookup: &SimEndpoint, primary: NodeId) -> NodeId {
        let (client, request, message) = next(lookup);
        assert_eq!(message, Message::RegisterClient);
        reply(
            lookup,
            client,
            request,
            &Message::ClientRegistered { client_id: 1 },
        );
        let (_, request, message) = next(lookup);
        assert!(
            matches!(message, Message::LocatePartition { .. }),
            "{message:?}"
        );
        reply(lookup, client, request, &located(primary, 1));
        client
    }

    /// Answers the next `Commit` at `primary` as added at `index`.
    fn commit_at(primary: &SimEndpoint, client: NodeId, epoch: u64, index: u64) {
        let (_, request, message) = next(primary);
        let Message::Commit {
            epoch: sent_epoch,
            root,
            ..
        } = message
        else {
            panic!("{message:?}");
        };
        assert_eq!(sent_epoch, epoch);
        reply(
            primary,
            client,
            request,
            &Message::Committed { index, root },
        );
    }

    fn finish(network: &SimNetwork, answers: &Mutex<Vec<Result<Head, CommitError>>>) {
        for _ in 0..100 {
            if answers.lock().unwrap().len() == 2 {
                return;
            }
            network.run_for(Duration::from_millis(10));
        }
        panic!("the commits did not finish: {:?}", answers.lock().unwrap());
    }

    /// The first commit locates the partition. The second goes straight to the primary
    /// the first found, and the lookup service hears nothing more.
    #[test]
    fn a_commit_starts_from_where_the_partition_was_last_located() {
        let network = SimNetwork::new(SimConfig::default());
        let lookup = network.endpoint(NodeId::LOOKUP);
        let primary = network.endpoint(NodeId(500));
        let answers = two_commits(&network);
        let client = register_and_locate(&lookup, primary.id());
        commit_at(&primary, client, 1, 2);
        commit_at(&primary, client, 1, 3);
        finish(&network, &answers);
        let answers = answers.lock().unwrap();
        assert!(
            matches!(answers[1], Ok(Head { index: 3, .. })),
            "{answers:?}"
        );
        assert!(lookup.recv(Duration::from_millis(500)).is_none());
        network.shutdown();
    }

    /// The primary in the cache has stopped. The commit asks it once, and after one
    /// silent window locates the partition again and is added by the new primary.
    #[test]
    fn a_silent_primary_from_the_cache_is_given_up_after_one_window() {
        let network = SimNetwork::new(SimConfig::default());
        let lookup = network.endpoint(NodeId::LOOKUP);
        let old = network.endpoint(NodeId(500));
        let new = network.endpoint(NodeId(501));
        let answers = two_commits(&network);
        let client = register_and_locate(&lookup, old.id());
        commit_at(&old, client, 1, 2);
        // The second commit reaches the old primary, which says nothing.
        let (_, _, message) = next(&old);
        assert!(matches!(message, Message::Commit { .. }), "{message:?}");
        let (_, request, message) = next(&lookup);
        assert!(
            matches!(message, Message::LocatePartition { .. }),
            "{message:?}"
        );
        reply(&lookup, client, request, &located(new.id(), 2));
        commit_at(&new, client, 2, 3);
        finish(&network, &answers);
        let answers = answers.lock().unwrap();
        assert!(
            matches!(answers[1], Ok(Head { index: 3, .. })),
            "{answers:?}"
        );
        // The old primary was asked once only.
        assert!(old.recv(Duration::from_millis(500)).is_none());
        network.shutdown();
    }

    /// The primary in the cache answers `Busy`. It is not silent, so the commit sends
    /// to it again once the window ends, without asking the lookup service, and is
    /// added there.
    #[test]
    fn a_cached_primary_that_answers_busy_is_kept() {
        let network = SimNetwork::new(SimConfig::default());
        let lookup = network.endpoint(NodeId::LOOKUP);
        let primary = network.endpoint(NodeId(500));
        let answers = two_commits(&network);
        let client = register_and_locate(&lookup, primary.id());
        commit_at(&primary, client, 1, 2);
        let (_, request, message) = next(&primary);
        assert!(matches!(message, Message::Commit { .. }), "{message:?}");
        let busy = Message::CommitRejected {
            reason: CommitRejection::Busy,
            head_index: 2,
            head_root: Some(5),
        };
        reply(&primary, client, request, &busy);
        commit_at(&primary, client, 1, 3);
        finish(&network, &answers);
        let answers = answers.lock().unwrap();
        assert!(
            matches!(answers[1], Ok(Head { index: 3, .. })),
            "{answers:?}"
        );
        assert!(lookup.recv(Duration::from_millis(500)).is_none());
        network.shutdown();
    }
}
