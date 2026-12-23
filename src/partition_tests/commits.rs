//! The commit protocol: accepted and stale commits, repeats, late duplicates and
//! superseded commits.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::support::{
    Session, caps, cluster, cluster_setup, create, locate, raw_commit, replies_within, tell,
};
use crate::block_store::{BlockKey, BlockStore, Written};
use crate::btree::{BTree, BTreeError};
use crate::partition::{
    CommitError, CommitRejection, Decision, Head, HeadOnly, MergeFunction, PartitionClient,
    Proposal, TreeCaps, tree_config,
};
use crate::test_support::{ask, sim_partition_client_config};
use crate::transport::sim::SimConfig;
use crate::wire::{Message, NodeId};

/// The report of a client that works for the partition's group and wrote no block.
const WRITTEN: Written = Written {
    group: 1,
    oldest: None,
};

#[test]
fn the_default_caps_are_the_default_tree_shape() {
    let default = crate::btree::BTreeConfig::default();
    assert_eq!(tree_config(TreeCaps::DEFAULT), default);
    assert_eq!(crate::partition::caps_of(&default), Some(TreeCaps::DEFAULT));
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
    let first = client.commit("db", base, Some(BlockKey::from_u128(0x11)), WRITTEN);
    let Err(CommitError::InDoubt(pending)) = first else {
        panic!("unexpected answer {first:?}");
    };
    c.start_partition_server(0);
    c.network.run_for(Duration::from_secs(3));
    let base = client.head("db").unwrap();
    let head = client
        .commit("db", base, Some(BlockKey::from_u128(0x22)), WRITTEN)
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

/// A partition just created has no primary until its first epoch is decided. The
/// client's pauses start at 10 ms, so its head is read well within one pause of half
/// the `request_timeout` (100 ms here), the one pause there was before.
#[test]
fn a_partition_just_created_is_usable_within_a_few_pauses() {
    for members in [1, 3] {
        let mut c = cluster(&format!("partition_quick_start_{members}"), members);
        let mut client = c.partition_client();
        client.create("db", "head-only", caps()).unwrap();
        let started = c.network.now();
        let head = client.head("db").unwrap();
        let took = c.network.now().since(started);
        assert_eq!(head.index, 1, "the first epoch's no-op entry");
        let half = sim_partition_client_config().request_timeout / 2;
        assert!(took < half, "{members} members: {took:?}");
    }
}
