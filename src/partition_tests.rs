//! End-to-end tests of the partition service on a simulated network: the commit
//! protocol, merging, replication and failover, and the model test with faults.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::block_store::{BlockKey, BlockStore, ClusterBlockStore};
use crate::btree::{BTree, BTreeError, RecordKey, Snapshot};
use crate::lookup::LookupConfig;
use crate::partition::{
    CommitError, CommitRejection, Decision, Head, HeadOnly, MergeFunction, PartitionClient,
    Proposal, TreeCaps, merge, tree_config,
};
use crate::test_support::{
    SimCluster, ask, partition_server_id, sim_client_config, sim_lookup_config,
    sim_partition_client_config, tiny_server_config,
};
use crate::transport::Endpoint;
use crate::transport::sim::{SimConfig, SimEndpoint};
use crate::wire::{Message, NodeId, decode_frame, encode_frame};

mod by_hand;
mod model;

/// Leaves of 16 bytes and branches of 4 entries: every root fits a tiny allocation.
fn caps() -> TreeCaps {
    TreeCaps {
        max_leaf_size: 16,
        max_branch_entries: 4,
        max_root_entries: 4,
    }
}

fn rk(n: u128) -> RecordKey {
    RecordKey::from_u128(n)
}

/// Three block servers and `members` partition servers, each partition held by all
/// of them. `setup` runs before the partition servers start.
fn cluster_setup(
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

#[test]
fn the_default_caps_are_the_default_tree_shape() {
    let default = crate::btree::BTreeConfig::default();
    assert_eq!(tree_config(TreeCaps::DEFAULT), default);
    assert_eq!(crate::partition::caps_of(&default), Some(TreeCaps::DEFAULT));
}

fn cluster(name: &str, members: usize) -> SimCluster {
    cluster_setup(name, SimConfig::default(), members, |_| {})
}

/// A partition client and a tree on its own block client, for one partition.
struct Session {
    partitions: PartitionClient<SimEndpoint>,
    tree: BTree<ClusterBlockStore<SimEndpoint>>,
    name: String,
    head: Head,
}

impl Session {
    fn new(c: &mut SimCluster, name: &str) -> Self {
        let mut partitions = c.partition_client();
        let info = partitions.open(name).unwrap();
        let head = partitions.head(name).unwrap();
        let tree = BTree::open(
            c.client(sim_client_config()),
            head.root,
            tree_config(info.caps),
        )
        .unwrap();
        Self {
            partitions,
            tree,
            name: name.to_string(),
            head,
        }
    }

    /// Reads the head again and continues from it.
    fn refresh(&mut self) {
        self.head = self.partitions.head(&self.name).unwrap();
        self.tree.reopen(self.head.root);
    }

    /// Replaces each record with its bytes, records the write set, flushes and
    /// commits. On success, continues from the new head.
    fn commit(&mut self, records: &[(u128, &[u8])]) -> Result<Head, CommitError> {
        for (key, bytes) in records {
            let len = self.tree.record_len(rk(*key)).unwrap();
            self.tree.replace(rk(*key), 0, len, bytes).unwrap();
        }
        merge::write_write_set(&mut self.tree, &replaced(records)).unwrap();
        let root = self.tree.flush().unwrap().root();
        let result = self.partitions.commit(&self.name, self.head, root);
        match &result {
            Ok(head) => {
                self.head = *head;
                self.tree.reopen(head.root);
            }
            Err(_) => self.tree.reopen(self.head.root),
        }
        result
    }

    fn read(&self, key: u128) -> Vec<u8> {
        let len = self.tree.record_len(rk(key)).unwrap();
        self.tree.read(rk(key), 0, len).unwrap()
    }
}

/// A write set that declares each record replaced.
fn replaced(records: &[(u128, &[u8])]) -> Vec<(RecordKey, merge::Change)> {
    records
        .iter()
        .map(|(k, _)| (rk(*k), merge::Change::Replaced))
        .collect()
}

fn create(c: &mut SimCluster, name: &str, kind: &str) {
    let mut client = c.partition_client();
    client.create(name, kind, caps()).unwrap();
}

#[test]
fn an_accepted_commit_and_a_stale_one() {
    let mut c = cluster("partition_accepted", 1);
    create(&mut c, "db", "head-only");
    let mut a = Session::new(&mut c, "db");
    let mut b = Session::new(&mut c, "db");
    // A new partition's head is the first primary's no-op entry, on the empty tree.
    assert_eq!(
        a.head,
        Head {
            index: 1,
            root: None
        }
    );

    let head = a.commit(&[(1, b"users")]).unwrap();
    assert_eq!(head.index, 2);
    assert!(head.root.is_some());
    assert_eq!(a.partitions.head("db").unwrap(), head);

    let rejected = b.commit(&[(2, b"notes")]);
    assert_eq!(
        rejected,
        Err(CommitError::Rejected {
            reason: CommitRejection::Stale,
            head,
        })
    );
    b.refresh();
    assert_eq!(b.read(1), b"users");
    b.commit(&[(2, b"notes")]).unwrap();
    a.refresh();
    assert_eq!(a.read(2), b"notes");
    assert_eq!(a.partitions.entry("db", 2).unwrap(), head);
    assert_eq!(
        a.partitions.entry("db", 9),
        Err(crate::partition::PartitionError::NotFound)
    );
    // Invalid names and caps are refused before anything is sent.
    use crate::partition::PartitionError;
    let bad = TreeCaps {
        max_branch_entries: 3,
        ..caps()
    };
    assert!(matches!(
        a.partitions.create("other", "head-only", bad),
        Err(PartitionError::InvalidCaps(_))
    ));
    let long = "x".repeat(256);
    assert_eq!(
        a.partitions.create(&long, "head-only", caps()),
        Err(PartitionError::InvalidName)
    );
    assert_eq!(
        a.partitions.create("db", "records", caps()),
        Err(PartitionError::Exists)
    );
    assert_eq!(a.partitions.open("none"), Err(PartitionError::NotFound));
}

/// Flushes a session's pending edits, records the write set, and returns the root,
/// without committing.
fn propose(s: &mut Session, records: &[(u128, &[u8])]) -> Option<BlockKey> {
    for (key, bytes) in records {
        let len = s.tree.record_len(rk(*key)).unwrap();
        s.tree.replace(rk(*key), 0, len, bytes).unwrap();
    }
    merge::write_write_set(&mut s.tree, &replaced(records)).unwrap();
    s.tree.flush().unwrap().root()
}

/// The plan's example: two tables as two records. A changes `Users` and B changes
/// `Notes`, both from the same head. B's commit is merged, the head holds both, and
/// the worker wrote no leaf.
#[test]
fn records_merges_changes_to_different_records() {
    const USERS: u128 = 1;
    const NOTES: u128 = 2;
    let mut c = cluster("records_merge", 1);
    create(&mut c, "db", merge::RECORDS);
    let mut setup = Session::new(&mut c, "db");
    setup
        .commit(&[(USERS, b"ann, bob"), (NOTES, b"buy milk; call ann")])
        .unwrap();
    let mut a = Session::new(&mut c, "db");
    let mut b = Session::new(&mut c, "db");
    assert_eq!(a.head, b.head);
    let base = a.head;

    let a_root = propose(&mut a, &[(USERS, b"ann, bob, cy")]);
    let b_root = propose(&mut b, &[(NOTES, b"buy milk; call ann; feed cat")]);
    let a_head = a.partitions.commit("db", base, a_root).unwrap();
    assert_eq!(a_head.root, a_root, "built on the head: accepted as it is");
    let b_head = b.partitions.commit("db", base, b_root).unwrap();
    assert_eq!(b_head.index, a_head.index + 1);
    assert_ne!(b_head.root, b_root, "built on an older entry: merged");

    b.tree.reopen(b_head.root);
    assert_eq!(b.read(USERS), b"ann, bob, cy");
    assert_eq!(b.read(NOTES), b"buy milk; call ann; feed cat");
    let at = |root| Snapshot::at(root);
    // Every leaf of the merged tree was written by a client.
    let written: Vec<BlockKey> = [base.root, a_root, b_root]
        .into_iter()
        .flat_map(|root| b.tree.leaves_at(at(root)).unwrap())
        .collect();
    for leaf in b.tree.leaves_at(at(b_head.root)).unwrap() {
        assert!(written.contains(&leaf), "the worker wrote leaf {leaf}");
    }
    // The head's write set is B's.
    assert!(
        b.tree
            .same_record_at(at(b_root), at(b_head.root), merge::WRITE_SET)
            .unwrap()
    );
}

#[test]
fn records_rejects_two_changes_to_one_record_with_its_key() {
    let mut c = cluster("records_conflict", 1);
    create(&mut c, "db", merge::RECORDS);
    let mut a = Session::new(&mut c, "db");
    let mut b = Session::new(&mut c, "db");
    a.commit(&[(5, b"first")]).unwrap();
    let rejected = b.commit(&[(5, b"second"), (6, b"other")]);
    let Err(CommitError::Rejected { reason, head }) = rejected else {
        panic!("not rejected: {rejected:?}");
    };
    assert_eq!(
        reason,
        CommitRejection::Conflict(5u128.to_le_bytes().to_vec())
    );
    assert_eq!(head, a.head);
}

#[test]
fn records_rejects_a_commit_that_declares_a_system_key() {
    let mut c = cluster("records_system_key", 1);
    create(&mut c, "db", merge::RECORDS);
    let mut a = Session::new(&mut c, "db");
    let system = u128::MAX - 7;
    let rejected = a.commit(&[(1, b"data"), (system, b"not data")]);
    assert_eq!(
        rejected,
        Err(CommitError::Rejected {
            reason: CommitRejection::Conflict(system.to_le_bytes().to_vec()),
            head: a.head,
        })
    );
}

/// Appends `bytes` to record `key` in a session, declares the append from the
/// record's length in its base, flushes and returns the root, without committing.
fn propose_append(s: &mut Session, key: u128, bytes: &[u8]) -> Option<BlockKey> {
    let from = s.tree.record_len(rk(key)).unwrap();
    s.tree.append(rk(key), bytes).unwrap();
    let declared = [(rk(key), merge::Change::Appended { from })];
    merge::write_write_set(&mut s.tree, &declared).unwrap();
    s.tree.flush().unwrap().root()
}

/// The write set of the entry `head` names.
fn write_set_at(s: &Session, head: Head) -> Vec<(RecordKey, merge::Change)> {
    let at = Snapshot::at(head.root);
    let len = s.tree.record_len_at(at, merge::WRITE_SET).unwrap();
    let bytes = s.tree.read_at(at, merge::WRITE_SET, 0, len).unwrap();
    merge::decode_write_set(&bytes).unwrap()
}

/// Two clients append to one record from the same head. Both are committed, in commit
/// order, and the second entry's write set says where its bytes landed. Then an append
/// against a head that replaced the record is a conflict.
#[test]
fn records_merges_appends_to_one_record_in_commit_order() {
    const LOG: u128 = 7;
    let mut c = cluster("records_appends", 1);
    create(&mut c, "db", merge::RECORDS);
    let mut setup = Session::new(&mut c, "db");
    setup.commit(&[(LOG, b"log:"), (8, b"other")]).unwrap();
    let mut a = Session::new(&mut c, "db");
    let mut b = Session::new(&mut c, "db");
    let base = a.head;

    let a_root = propose_append(&mut a, LOG, b" one from a");
    let b_root = propose_append(&mut b, LOG, b" one from b");
    let a_head = a.partitions.commit("db", base, a_root).unwrap();
    assert_eq!(a_head.root, a_root, "built on the head: accepted as it is");
    let b_head = b.partitions.commit("db", base, b_root).unwrap();
    assert_ne!(b_head.root, b_root, "built on an older entry: merged");
    b.refresh();
    assert_eq!(b.read(LOG), b"log: one from a one from b");
    assert_eq!(b.read(8), b"other");
    let from = |from| vec![(rk(LOG), merge::Change::Appended { from })];
    assert_eq!(write_set_at(&b, a_head), from(4));
    assert_eq!(write_set_at(&b, b_head), from(15));

    // From b's new head, a appends while b replaces the record.
    a.refresh();
    let base = a.head;
    let a_root = propose_append(&mut a, LOG, b"!");
    b.commit(&[(LOG, b"replaced")]).unwrap();
    let rejected = a.partitions.commit("db", base, a_root);
    let Err(CommitError::Rejected { reason, .. }) = rejected else {
        panic!("not rejected: {rejected:?}");
    };
    assert_eq!(
        reason,
        CommitRejection::Conflict(LOG.to_le_bytes().to_vec())
    );
}

/// A write set in the format from before appends, bare 16-byte keys, does not decode:
/// a conflict with no detail.
#[test]
fn records_rejects_a_write_set_in_the_old_format() {
    let mut c = cluster("records_old_write_set", 1);
    create(&mut c, "db", merge::RECORDS);
    let mut a = Session::new(&mut c, "db");
    let mut b = Session::new(&mut c, "db");
    a.commit(&[(1, b"first")]).unwrap();
    b.tree.write(rk(2), 0, b"second").unwrap();
    b.tree
        .write(merge::WRITE_SET, 0, &2u128.to_le_bytes())
        .unwrap();
    let root = b.tree.flush().unwrap().root();
    let rejected = b.partitions.commit("db", b.head, root);
    let Err(CommitError::Rejected { reason, .. }) = rejected else {
        panic!("not rejected: {rejected:?}");
    };
    assert_eq!(reason, CommitRejection::Conflict(Vec::new()));
}

/// Where a partition is, asked straight from the lookup service.
fn locate(probe: &SimEndpoint, name: &str) -> (u64, u64, NodeId) {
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
fn raw_commit(target: (u64, u64), seq: u32, base: Head, root: Option<BlockKey>) -> Message {
    Message::Commit {
        partition_id: target.0,
        epoch: target.1,
        commit_id: (99 << 32) | u64::from(seq),
        base_index: base.index,
        base_root: base.root.map(BlockKey::as_u128),
        root: root.map(BlockKey::as_u128),
    }
}

/// Sends a frame that needs no reply now, with request id `request`.
fn tell(probe: &SimEndpoint, to: NodeId, request: u64, message: &Message) {
    probe.send(to, encode_frame(request, probe.id(), message));
}

/// Every reply that reaches `probe` within `d`, with its request id.
fn replies_within(probe: &SimEndpoint, d: Duration) -> Vec<(u64, Message)> {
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

#[test]
fn a_commit_sent_twice_or_again_after_its_reply_is_lost_is_one_entry() {
    let mut c = cluster("commit_twice", 1);
    create(&mut c, "db", "head-only");
    let probe = c.endpoint();
    let (pid, epoch, primary) = locate(&probe, "db");
    let a = Session::new(&mut c, "db");
    let target = (pid, epoch);
    let root = Some(BlockKey::from_u128(0x77));

    // Two copies at once: the second is ignored while the first is evaluated, and
    // the answer goes to the later request.
    let commit = raw_commit(target, 1, a.head, root);
    tell(&probe, primary, 1, &commit);
    tell(&probe, primary, 2, &commit);
    let replies = replies_within(&probe, Duration::from_millis(200));
    let committed = Message::Committed {
        index: a.head.index + 1,
        root: Some(0x77),
    };
    assert_eq!(replies, [(2, committed.clone())]);

    // Its answer lost, it is sent again: found in the log.
    tell(&probe, primary, 3, &commit);
    assert_eq!(
        replies_within(&probe, Duration::from_millis(100)),
        [(3, committed.clone())]
    );
    let mut b = c.partition_client();
    let head = b.head("db").unwrap();
    assert_eq!(head.index, a.head.index + 1, "one entry");
    // Through the client as well.
    let again = ask(&probe, primary, commit);
    assert_eq!(again, committed);
}

/// A merge function that counts its jobs, and otherwise is `HeadOnly`.
struct Counting(Arc<AtomicU64>);

impl<S: BlockStore> MergeFunction<S> for Counting {
    fn evaluate(&mut self, job: &Proposal, tree: &mut BTree<S>) -> Result<Decision, BTreeError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        HeadOnly.evaluate(job, tree)
    }
}

#[test]
fn a_late_duplicate_of_a_rejected_commit_is_not_evaluated_again() {
    let jobs = Arc::new(AtomicU64::new(0));
    let counter = jobs.clone();
    let mut c = cluster_setup("late_duplicate", SimConfig::default(), 1, move |c| {
        c.registry
            .register("counting", move || Box::new(Counting(counter.clone())));
    });
    create(&mut c, "db", "counting");
    let probe = c.endpoint();
    let (pid, epoch, primary) = locate(&probe, "db");
    let mut a = Session::new(&mut c, "db");
    let base = a.head;
    a.commit(&[(1, b"x")]).unwrap();
    assert_eq!(jobs.load(Ordering::Relaxed), 1);

    // Commit 1 of client 99, on a stale base: rejected.
    let stale = raw_commit((pid, epoch), 1, base, Some(BlockKey::from_u128(5)));
    let rejected = ask(&probe, primary, stale.clone());
    assert!(matches!(
        rejected,
        Message::CommitRejected {
            reason: CommitRejection::Stale,
            ..
        }
    ));
    assert_eq!(jobs.load(Ordering::Relaxed), 2);
    // A duplicate gets the same answer, from the table.
    assert_eq!(ask(&probe, primary, stale.clone()), rejected);
    assert_eq!(jobs.load(Ordering::Relaxed), 2);
    // After commit 2 is answered, a late copy of commit 1 is not evaluated: it is
    // superseded.
    let next = raw_commit((pid, epoch), 2, a.head, Some(BlockKey::from_u128(6)));
    assert!(matches!(
        ask(&probe, primary, next),
        Message::Committed { .. }
    ));
    assert_eq!(jobs.load(Ordering::Relaxed), 3);
    let late = ask(&probe, primary, stale);
    assert!(
        matches!(
            late,
            Message::CommitRejected {
                reason: CommitRejection::Superseded,
                ..
            }
        ),
        "{late:?}"
    );
    assert_eq!(jobs.load(Ordering::Relaxed), 3);
}

/// Commit 1 ends in doubt, and commit 2 is committed. Commit 1, resumed, was never
/// added, and the answer says so at once instead of ending in doubt again.
#[test]
fn resuming_a_commit_after_a_later_one_is_answered_superseded() {
    let mut c = cluster("resume_superseded", 1);
    create(&mut c, "db", "head-only");
    let mut config = sim_partition_client_config();
    config.commit_timeout = Duration::from_millis(600);
    let mut client = PartitionClient::new(c.endpoint(), NodeId::LOOKUP, config.clone());
    let base = client.head("db").unwrap();
    c.stop_partition_server(0);
    let first = client.commit("db", base, Some(BlockKey::from_u128(0x11)));
    let Err(CommitError::InDoubt(pending)) = first else {
        panic!("unexpected answer {first:?}");
    };
    c.start_partition_server(0);
    c.network.run_for(Duration::from_secs(3));
    let base = client.head("db").unwrap();
    let head = client
        .commit("db", base, Some(BlockKey::from_u128(0x22)))
        .unwrap();
    let started = c.network.now();
    assert_eq!(
        client.resume(pending),
        Err(CommitError::Rejected {
            reason: CommitRejection::Superseded,
            head
        })
    );
    assert!(c.network.now().since(started) < config.commit_timeout);
}

#[test]
fn unknown_bases_and_a_full_queue() {
    let mut c = cluster_setup("unknown_and_busy", SimConfig::default(), 1, |c| {
        c.partition_config.max_queue = 1;
    });
    create(&mut c, "db", "head-only");
    let probe = c.endpoint();
    let (pid, epoch, primary) = locate(&probe, "db");
    let target = (pid, epoch);
    let a = Session::new(&mut c, "db");
    let root = Some(BlockKey::from_u128(9));
    let unknown = |reply: Message| {
        matches!(
            reply,
            Message::CommitRejected {
                reason: CommitRejection::UnknownBase,
                ..
            }
        )
    };
    // Past the head, and an entry with another root.
    let past = Head {
        index: a.head.index + 1,
        root: None,
    };
    assert!(unknown(ask(
        &probe,
        primary,
        raw_commit(target, 1, past, root)
    )));
    let wrong = Head {
        index: a.head.index,
        root: Some(BlockKey::from_u128(1)),
    };
    assert!(unknown(ask(
        &probe,
        primary,
        raw_commit(target, 2, wrong, root)
    )));

    // Three at once: one is evaluated, one waits, and the third finds the queue full.
    for seq in 3..6 {
        let root = Some(BlockKey::from_u128(u128::from(seq)));
        tell(
            &probe,
            primary,
            u64::from(seq),
            &raw_commit(target, seq, a.head, root),
        );
    }
    let mut replies = replies_within(&probe, Duration::from_millis(300));
    replies.sort_by_key(|(r, _)| *r);
    let reasons: Vec<Option<CommitRejection>> = replies
        .iter()
        .map(|(_, m)| match m {
            Message::CommitRejected { reason, .. } => Some(reason.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        reasons,
        [
            None,
            Some(CommitRejection::Stale),
            Some(CommitRejection::Busy)
        ]
    );
    // Busy is not a final answer: sent again, it is evaluated.
    let again = ask(&probe, primary, raw_commit(target, 5, a.head, root));
    assert!(matches!(
        again,
        Message::CommitRejected {
            reason: CommitRejection::Stale,
            ..
        }
    ));
}

/// A base is limited by how long it has been out of date, not by how many commits
/// have passed it.
#[test]
fn bases_too_old_by_time_and_not_by_count() {
    let mut c = cluster("base_too_old", 1);
    create(&mut c, "db", merge::RECORDS);
    let mut a = Session::new(&mut c, "db");
    let mut b = Session::new(&mut c, "db");
    let first = a.head;
    // Many commits in a short time.
    for n in 0..20u8 {
        a.commit(&[(1, &[n + 1; 3])]).unwrap();
    }
    // B's base is twenty commits old, but not old in time.
    b.commit(&[(2, b"b")]).unwrap();
    assert_ne!(b.head.index, first.index);

    // An old head that nothing has passed is fine.
    c.network.run_for(Duration::from_secs(8));
    a.refresh();
    let base = a.head;
    a.commit(&[(3, b"c")]).unwrap();
    // A base passed long ago is not.
    c.network.run_for(Duration::from_secs(6));
    b.head = base;
    b.tree.reopen(base.root);
    let rejected = b.commit(&[(4, b"d")]);
    assert!(
        matches!(
            rejected,
            Err(CommitError::Rejected {
                reason: CommitRejection::BaseTooOld,
                ..
            })
        ),
        "{rejected:?}"
    );
}

/// After a change of primary, the new primary counts every earlier entry as
/// committed when it took over.
#[test]
fn a_base_from_before_a_change_of_primary_lives_until_max_base_age_after_it() {
    let mut c = cluster("base_age_failover", 3);
    create(&mut c, "db", merge::RECORDS);
    let probe = c.endpoint();
    let mut a = Session::new(&mut c, "db");
    let mut b = Session::new(&mut c, "db");
    let old = a.head;
    a.commit(&[(1, b"a")]).unwrap();
    // Four seconds out of date, then the primary stops.
    c.network.run_for(Duration::from_secs(4));
    let (_, _, primary) = locate(&probe, "db");
    let i = c
        .partition_servers
        .iter()
        .position(|&s| s == primary)
        .unwrap();
    c.stop_partition_server(i);
    c.network.run_for(Duration::from_secs(2));
    let (_, epoch, new_primary) = locate(&probe, "db");
    assert_eq!(epoch, 2);
    assert_ne!(new_primary, primary);
    // Six seconds out of date, and accepted.
    b.commit(&[(2, b"b")]).unwrap();
    // Until five seconds after the takeover.
    c.network.run_for(Duration::from_millis(5500));
    b.head = old;
    b.tree.reopen(old.root);
    let rejected = b.commit(&[(3, b"c")]);
    assert!(
        matches!(
            rejected,
            Err(CommitError::Rejected {
                reason: CommitRejection::BaseTooOld,
                ..
            })
        ),
        "{rejected:?}"
    );
}

#[test]
fn a_worker_that_cannot_reach_the_block_servers() {
    let mut c = cluster("worker_unavailable", 1);
    create(&mut c, "db", merge::RECORDS);
    let probe = c.endpoint();
    let (pid, epoch, primary) = locate(&probe, "db");
    let mut a = Session::new(&mut c, "db");
    let mut b = Session::new(&mut c, "db");
    a.commit(&[(1, b"a")]).unwrap();
    // B's proposal needs merging, and the worker must read it.
    let root = propose(&mut b, &[(2, b"b")]);
    for i in 0..3 {
        c.stop_server(i);
    }
    let commit = raw_commit((pid, epoch), 1, b.head, root);
    let reply = ask(&probe, primary, commit.clone());
    assert!(
        matches!(
            reply,
            Message::CommitRejected {
                reason: CommitRejection::Unavailable,
                ..
            }
        ),
        "{reply:?}"
    );
    for i in 0..3 {
        c.start_server(i);
    }
    c.network.run_for(Duration::from_secs(1));
    let reply = ask(&probe, primary, commit);
    assert!(matches!(reply, Message::Committed { .. }), "{reply:?}");
}

/// The whole system on real threads: a lookup service, three block servers, three
/// partition servers with their workers, and four clients committing at once.
#[test]
fn on_local_threads() {
    use crate::block_server::{BlockServer, BlockServerConfig};
    use crate::block_store::ClientConfig;
    use crate::lookup::LookupService;
    use crate::partition::{
        LocalHost, PartitionClientConfig, PartitionServer, PartitionServerConfig, Registry,
    };
    use crate::test_support::TempDir;
    use crate::transport::LocalNetwork;

    let dir = TempDir::new("partition_threads");
    let network = LocalNetwork::new();
    let tick = Duration::from_millis(10);
    let lookup_config = LookupConfig {
        heartbeat_timeout: Duration::from_secs(2),
        retry_interval: Duration::from_millis(50),
        sync_journal: false,
        ..LookupConfig::default()
    };
    let lookup = LookupService::open(dir.sub("lookup"), lookup_config).unwrap();
    let mut services = vec![network.spawn(NodeId::LOOKUP, lookup, tick)];
    let block_config = BlockServerConfig {
        sync_writes: false,
        heartbeat_interval: Duration::from_millis(50),
        retry_interval: Duration::from_millis(50),
        ..tiny_server_config()
    };
    // One host for every worker, so that each gets an address of its own.
    let host = LocalHost::new(network.clone());
    let mut blocks = Vec::new();
    for i in 1..=3 {
        let server = BlockServer::open(
            dir.sub(&format!("block-{i}")),
            block_config.clone(),
            NodeId::LOOKUP,
            host.clone(),
        )
        .unwrap();
        blocks.push(network.spawn(NodeId(i), server, tick));
    }
    let partition_config = PartitionServerConfig {
        heartbeat_interval: Duration::from_millis(50),
        retry_interval: Duration::from_millis(50),
        sync_log: false,
        worker_request_timeout: Duration::from_millis(500),
        ..PartitionServerConfig::default()
    };
    let mut partitions = Vec::new();
    for i in 0..3 {
        let id = NodeId(500 + i);
        let server = PartitionServer::open(
            dir.sub(&format!("partition-{i}")),
            partition_config.clone(),
            id,
            NodeId::LOOKUP,
            host.clone(),
            Registry::new(),
        )
        .unwrap();
        partitions.push(network.spawn(id, server, tick));
    }

    let client_config = PartitionClientConfig {
        request_timeout: Duration::from_millis(500),
        commit_timeout: Duration::from_secs(20),
    };
    let block_client = ClientConfig {
        request_timeout: Duration::from_millis(500),
        ..ClientConfig::default()
    };
    // Created once three partition servers have registered.
    let mut admin = PartitionClient::new(
        network.endpoint(NodeId(1000)),
        NodeId::LOOKUP,
        client_config.clone(),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while let Err(err) = admin.create("db", merge::RECORDS, caps()) {
        assert!(std::time::Instant::now() < deadline, "create: {err}");
        std::thread::sleep(Duration::from_millis(50));
    }

    let clients: Vec<_> = (0..4u64)
        .map(|n| {
            let partition = network.endpoint(NodeId(2000 + 2 * n));
            let store = ClusterBlockStore::new(
                network.endpoint(NodeId(2001 + 2 * n)),
                NodeId::LOOKUP,
                block_client.clone(),
            );
            let config = client_config.clone();
            std::thread::spawn(move || {
                let mut partitions = PartitionClient::new(partition, NodeId::LOOKUP, config);
                let info = partitions.open("db").unwrap();
                let mut head = partitions.head("db").unwrap();
                let mut tree = BTree::open(store, head.root, tree_config(info.caps)).unwrap();
                for k in 0..5u128 {
                    let key = rk(u128::from(n) * 100 + k);
                    loop {
                        tree.reopen(head.root);
                        tree.write(key, 0, format!("client {n} record {k}").as_bytes())
                            .unwrap();
                        merge::write_write_set(&mut tree, &[(key, merge::Change::Replaced)])
                            .unwrap();
                        let root = tree.flush().unwrap().root();
                        match partitions.commit("db", head, root) {
                            Ok(new_head) => {
                                head = new_head;
                                break;
                            }
                            Err(CommitError::Rejected { head: newer, .. }) => head = newer,
                            Err(err) => panic!("client {n}: {err}"),
                        }
                    }
                }
            })
        })
        .collect();
    for client in clients {
        client.join().unwrap();
    }

    // Every client's records are in the head.
    let head = admin.head("db").unwrap();
    let store =
        ClusterBlockStore::new(network.endpoint(NodeId(1001)), NodeId::LOOKUP, block_client);
    let tree = BTree::open(store, head.root, tree_config(caps())).unwrap();
    for n in 0..4u128 {
        for k in 0..5u128 {
            let key = rk(n * 100 + k);
            let len = tree.record_len(key).unwrap();
            assert_eq!(
                tree.read(key, 0, len).unwrap(),
                format!("client {n} record {k}").as_bytes()
            );
        }
    }
    assert!(head.index >= 21, "{head:?}");

    // Stopping the partition servers stops their workers.
    for i in 0..3 {
        network.close(NodeId(500 + i));
    }
    for server in partitions {
        server.join().unwrap().1.unwrap();
    }
    for i in 1..=3 {
        network.close(NodeId(i));
    }
    network.close(NodeId::LOOKUP);
    for service in blocks {
        service.join().unwrap().1.unwrap();
    }
    for service in services.drain(..) {
        service.join().unwrap().1.unwrap();
    }
}

/// A merge function with a bug.
struct Panicking;

impl<S: BlockStore> MergeFunction<S> for Panicking {
    fn evaluate(&mut self, _: &Proposal, _: &mut BTree<S>) -> Result<Decision, BTreeError> {
        panic!("a bug in a merge function");
    }
}

/// On the simulator, a worker's panic fails the test rather than hanging it.
#[test]
#[should_panic(expected = "a bug in a merge function")]
fn a_panic_in_a_merge_function_fails_the_test() {
    let mut c = cluster_setup("panicking_worker", SimConfig::default(), 1, |c| {
        c.registry.register("panicking", || Box::new(Panicking));
    });
    create(&mut c, "db", "panicking");
    let mut a = Session::new(&mut c, "db");
    let _ = a.commit(&[(1, b"x")]);
}

/// Three partitions held by the same three servers, all created with empty logs,
/// each get a different primary: between members whose logs are as advanced, the one
/// that is primary for the fewest partitions is chosen.
#[test]
fn partitions_held_by_the_same_servers_spread_their_primaries() {
    let mut c = cluster("partition_spread", 3);
    let names = ["a", "b", "c"];
    for name in names {
        create(&mut c, name, "head-only");
    }
    c.network.run_for(Duration::from_secs(1));
    let probe = c.endpoint();
    let primaries: std::collections::BTreeSet<NodeId> =
        names.iter().map(|name| locate(&probe, name).2).collect();
    assert_eq!(primaries.len(), 3, "{primaries:?}");
}

/// A partition server holds several partitions, primary for some and a replica for
/// others, each with its own worker. Stopping one that is primary for one partition
/// and a replica for the other leaves both committing.
#[test]
fn a_server_holds_several_partitions() {
    let lookup = LookupConfig {
        partition_replication: 3,
        ..sim_lookup_config()
    };
    let mut c = SimCluster::new(
        "several_partitions",
        SimConfig::default(),
        3,
        tiny_server_config(),
        lookup,
    );
    c.add_partition_servers(4);
    create(&mut c, "a", "head-only");
    create(&mut c, "b", merge::RECORDS);
    let probe = c.endpoint();
    let members = |name: &str| match ask(
        &probe,
        NodeId::LOOKUP,
        Message::LocatePartition {
            name: name.to_string(),
        },
    ) {
        Message::PartitionLocated {
            primary, members, ..
        } => (primary.unwrap(), members),
        other => panic!("unexpected reply {other:?}"),
    };
    let (a_primary, a_members) = members("a");
    let (b_primary, b_members) = members("b");
    assert_ne!(a_primary, b_primary);
    // The primary of b is a replica of a.
    assert!(a_members.contains(&b_primary), "{a_members:?} {b_primary}");
    assert_ne!(a_members, b_members);

    let mut a = Session::new(&mut c, "a");
    let mut b = Session::new(&mut c, "b");
    let mut b2 = Session::new(&mut c, "b");
    for n in 0..3u8 {
        a.commit(&[(1, &[n + 1; 4])]).unwrap();
        b.commit(&[(1, &[n + 1; 4])]).unwrap();
        // A merge on b while a commits: the right worker answers each.
        b2.commit(&[(2, &[n + 9; 4])]).unwrap();
    }
    let i = c
        .partition_servers
        .iter()
        .position(|&s| s == b_primary)
        .unwrap();
    c.stop_partition_server(i);
    for n in 3..6u8 {
        a.commit(&[(1, &[n + 1; 4])]).unwrap();
        b.commit(&[(1, &[n + 1; 4])]).unwrap();
    }
    assert_eq!(members("a").0, a_primary);
    assert_ne!(members("b").0, b_primary);
    a.refresh();
    b.refresh();
    assert_eq!(a.read(1), [6; 4]);
    assert_eq!(b.read(1), [6; 4]);
    assert_eq!(b.read(2), [11; 4]);
}

/// The only member of a partition loses power in the step that appends a commit's
/// entry, which for one member also commits it. With nothing synced, it has told the
/// client nothing: the client sends the commit again, and once a new epoch has started
/// it is added. With the hold rule broken, the client was told the commit was added,
/// and it is gone.
#[test]
fn a_member_losing_power_while_appending_has_told_no_client() {
    use crate::transport::sim::Crash;
    let mut c = cluster_setup("crash_commit_one_member", SimConfig::default(), 1, |_| {});
    create(&mut c, "db", merge::RECORDS);
    let mut a = Session::new(&mut c, "db");
    a.commit(&[(1, b"one")]).unwrap();
    let member = c.partition_servers[0];
    c.network.crash_on(member, Crash::PowerLoss, |m| {
        matches!(m, Message::Verdict { .. })
    });
    let head = a.commit(&[(2, b"two")]).unwrap();
    assert_eq!(c.network.planned_crashes(), 0);
    assert_eq!(c.network.stats().power_losses, 1);
    let b = Session::new(&mut c, "db");
    assert!(b.head.index >= head.index, "{:?} {head:?}", b.head);
    assert_eq!(b.read(1), b"one");
    assert_eq!(b.read(2), b"two");
}

/// A replica crashes in the step that appends an entry, keeping the unsynced tail,
/// while the other replica is stopped, so the commit needs its acknowledgement. Started
/// again, it answers the primary's resent `Append` from its log, writing nothing, and
/// the commit is added. Then the primary stops, and the replica loses power in the
/// step of its vote for the next primary. Its log was synced when it was opened, so
/// it still holds the entry, and the new primary has it. With the sync at open
/// skipped, the power loss takes the entry from the replica, and no member that can
/// be chosen holds it.
#[test]
fn a_replica_restarted_with_an_unsynced_tail_keeps_the_entries_it_then_acknowledges() {
    use crate::transport::sim::Crash;
    let mut c = cluster_setup("crash_replica_open", SimConfig::default(), 3, |_| {});
    create(&mut c, "db", merge::RECORDS);
    let mut a = Session::new(&mut c, "db");
    a.commit(&[(1, b"one")]).unwrap();
    let probe = c.endpoint();
    let (_, _, primary) = locate(&probe, "db");
    let p = (0..3).find(|&i| partition_server_id(i) == primary).unwrap();
    let replicas: Vec<usize> = (0..3).filter(|&i| i != p).collect();
    let (r, other) = (replicas[0], replicas[1]);

    c.stop_partition_server(other);
    c.network
        .crash_on(partition_server_id(r), Crash::Process, |m| {
            matches!(m, Message::Append { .. })
        });
    a.commit(&[(2, b"two")]).unwrap();
    assert_eq!(c.network.planned_crashes(), 0);
    assert_eq!(c.network.stats().process_crashes, 1);

    // Nothing is left to repair the replica: the primary stops before it loses power.
    c.stop_partition_server(p);
    c.network
        .crash_on(partition_server_id(r), Crash::PowerLoss, |m| {
            matches!(m, Message::Promise { .. })
        });
    c.start_partition_server(other);
    c.network.run_for(Duration::from_secs(3));
    assert_eq!(c.network.planned_crashes(), 0);
    assert_eq!(c.network.stats().power_losses, 1);
    let b = Session::new(&mut c, "db");
    assert_eq!(b.read(1), b"one");
    assert_eq!(b.read(2), b"two");
}
