//! Shared helpers: clusters, sessions on a partition, and raw commits.

use std::time::Duration;

use crate::block_store::{BlockKey, ClusterBlockStore, Written};
use crate::btree::{BTree, RecordKey};
use crate::lookup::LookupConfig;
use crate::model::{self, named};
use crate::partition::{CommitError, Head, PartitionClient, TreeCaps, tree_config};
use crate::test_support::{
    SimCluster, ask, sim_client_config, sim_lookup_config, tiny_server_config,
};
use crate::transport::Endpoint;
use crate::transport::sim::{SimConfig, SimEndpoint};
use crate::wire::{Message, NodeId, decode_frame, encode_frame};

/// Leaves of 16 bytes and branches of 4 entries: every root fits a tiny allocation.
pub(super) fn caps() -> TreeCaps {
    TreeCaps {
        max_leaf_size: 16,
        max_branch_entries: 4,
        max_root_entries: 4,
    }
}

pub(super) fn rk(n: u128) -> RecordKey {
    RecordKey::from_u128(n)
}

/// Three block servers and `members` partition servers, each partition held by all
/// of them. `setup` runs before the partition servers start.
pub(super) fn cluster_setup(
    name: &str,
    sim: SimConfig,
    members: usize,
    setup: impl FnOnce(&mut SimCluster),
) -> SimCluster {
    let lookup = LookupConfig {
        partition_replication: members,
        ..sim_lookup_config()
    };
    let mut c = SimCluster::new(name, sim, 3, tiny_server_config(), lookup);
    setup(&mut c);
    c.add_partition_servers(members);
    c
}

pub(super) fn cluster(name: &str, members: usize) -> SimCluster {
    cluster_setup(name, SimConfig::default(), members, |_| {})
}

/// A partition client and a tree on its own block client, for one partition.
pub(super) struct Session {
    pub(super) partitions: PartitionClient<SimEndpoint>,
    pub(super) tree: BTree<ClusterBlockStore<SimEndpoint>>,
    name: String,
    group: u32,
    pub(super) head: Head,
}

impl Session {
    pub(super) fn new(c: &mut SimCluster, name: &str) -> Self {
        let mut partitions = c.partition_client();
        let info = partitions.open(name).unwrap();
        let head = partitions.head(name).unwrap();
        let store = c.client(sim_client_config());
        let tree = BTree::open(store, head.root, tree_config(info.caps)).unwrap();
        let session = Self {
            partitions,
            tree,
            name: name.to_string(),
            group: info.group,
            head,
        };
        session.begin_work();
        session
    }

    /// Starts a commit's work. What earlier ones wrote no longer counts as written.
    fn begin_work(&self) {
        self.tree.store().begin_work(self.group);
    }

    /// Reads the head again and continues from it.
    pub(super) fn refresh(&mut self) {
        self.head = self.partitions.head(&self.name).unwrap();
        self.tree.reopen(self.head.root);
        self.begin_work();
    }

    /// Replaces each record with its bytes, records the write set, flushes and
    /// commits. On success, continues from the new head.
    pub(super) fn commit(&mut self, records: &[(u128, &[u8])]) -> Result<Head, CommitError> {
        for (key, bytes) in records {
            let len = self.tree.record_len(rk(*key)).unwrap();
            self.tree.replace(rk(*key), 0, len, bytes).unwrap();
        }
        named::write_metadata(&mut self.tree, self.head.index, &replaced(records)).unwrap();
        let root = self.tree.flush().unwrap().root();
        let result = self
            .partitions
            .commit(&self.name, self.head, root, self.written());
        match &result {
            Ok(head) => {
                self.head = *head;
                self.tree.reopen(head.root);
            }
            Err(_) => self.tree.reopen(self.head.root),
        }
        self.begin_work();
        result
    }

    /// What the session has written since its last commit or refresh.
    pub(super) fn written(&self) -> Written {
        self.tree.store().written()
    }

    pub(super) fn read(&self, key: u128) -> Vec<u8> {
        let len = self.tree.record_len(rk(key)).unwrap();
        self.tree.read(rk(key), 0, len).unwrap()
    }
}

/// A write set that declares each record replaced.
pub(super) fn replaced(records: &[(u128, &[u8])]) -> Vec<(RecordKey, model::Change)> {
    records
        .iter()
        .map(|(k, _)| (rk(*k), model::Change::Replaced))
        .collect()
}

pub(super) fn create(c: &mut SimCluster, name: &str, kind: &str) {
    let mut client = c.partition_client();
    client.create(name, kind, caps()).unwrap();
}

/// Flushes a session's pending edits, records the write set, and returns the root,
/// without committing.
pub(super) fn propose(s: &mut Session, records: &[(u128, &[u8])]) -> Option<BlockKey> {
    for (key, bytes) in records {
        let len = s.tree.record_len(rk(*key)).unwrap();
        s.tree.replace(rk(*key), 0, len, bytes).unwrap();
    }
    named::write_metadata(&mut s.tree, s.head.index, &replaced(records)).unwrap();
    s.tree.flush().unwrap().root()
}

/// Where a partition is, asked straight from the lookup service.
pub(super) fn locate(probe: &SimEndpoint, name: &str) -> (u64, u64, NodeId) {
    let message = Message::LocatePartition {
        name: name.to_string(),
    };
    match ask(probe, NodeId::LOOKUP, message) {
        Message::PartitionLocated {
            partition_id,
            epoch,
            primary: Some(primary),
            ..
        } => (partition_id, epoch, primary),
        other => panic!("unexpected reply {other:?}"),
    }
}

/// A `Commit` of client 99's commit `seq`.
pub(super) fn raw_commit(
    target: (u64, u64),
    seq: u32,
    base: Head,
    root: Option<BlockKey>,
) -> Message {
    Message::Commit {
        partition_id: target.0,
        epoch: target.1,
        commit_id: (99 << 32) | u64::from(seq),
        base_index: base.index,
        base_root: base.root.map(BlockKey::as_u128),
        root: root.map(BlockKey::as_u128),
        group: 1,
        oldest: None,
    }
}

/// Sends a frame that needs no reply now, with request id `request`.
pub(super) fn tell(probe: &SimEndpoint, to: NodeId, request: u64, message: &Message) {
    probe.send(to, encode_frame(request, probe.id(), message));
}

/// Every reply that reaches `probe` within `d`, with its request id.
pub(super) fn replies_within(probe: &SimEndpoint, d: Duration) -> Vec<(u64, Message)> {
    let until = probe.now().after(d);
    let mut out = Vec::new();
    while probe.now() < until {
        if let Some((_, frame)) = probe.recv(until.since(probe.now())) {
            let frame = decode_frame(&frame).unwrap();
            out.push((frame.request_id, frame.message));
        }
    }
    out
}
