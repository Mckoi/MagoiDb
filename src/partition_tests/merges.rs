//! The reference model's merges and rejections (the type `named`, with write sets
//! built by hand), and a panicking merge function.

use super::support::{Session, cluster, cluster_setup, create, propose, rk};
use crate::block_store::{BlockKey, BlockStore};
use crate::btree::{BTree, BTreeError, RecordKey, Snapshot};
use crate::model::{self, named};
use crate::partition::{CommitError, CommitRejection, Decision, Head, MergeFunction, Proposal};
use crate::transport::sim::SimConfig;

/// The plan's example: two tables as two records. A changes `Users` and B changes
/// `Notes`, both from the same head. B's commit is merged, the head holds both, and
/// the worker wrote no leaf.
#[test]
fn records_merges_changes_to_different_records() {
    const USERS: u128 = 1;
    const NOTES: u128 = 2;
    let mut c = cluster("records_merge", 1);
    create(&mut c, "db", named::KIND);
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
    let a_head = a
        .partitions
        .commit("db", base, a_root, a.written())
        .unwrap();
    assert_eq!(a_head.root, a_root, "built on the head: accepted as it is");
    let b_head = b
        .partitions
        .commit("db", base, b_root, b.written())
        .unwrap();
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
            .same_record_at(at(b_root), at(b_head.root), named::WRITE_SET)
            .unwrap()
    );
}

#[test]
fn records_rejects_two_changes_to_one_record_with_its_key() {
    let mut c = cluster("records_conflict", 1);
    create(&mut c, "db", named::KIND);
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
    create(&mut c, "db", named::KIND);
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
    let declared = [(rk(key), model::Change::Appended { from })];
    named::write_metadata(&mut s.tree, s.head.index, &declared).unwrap();
    s.tree.flush().unwrap().root()
}

/// The write set of the entry `head` names.
fn write_set_at(s: &Session, head: Head) -> Vec<(RecordKey, model::Change)> {
    let at = Snapshot::at(head.root);
    let len = s.tree.record_len_at(at, named::WRITE_SET).unwrap();
    let bytes = s.tree.read_at(at, named::WRITE_SET, 0, len).unwrap();
    model::decode_write_set(&bytes).unwrap()
}

/// Two clients append to one record from the same head. Both are committed, in commit
/// order, and the second entry's write set says where its bytes landed. Then an append
/// against a head that replaced the record is a conflict.
#[test]
fn records_merges_appends_to_one_record_in_commit_order() {
    const LOG: u128 = 7;
    let mut c = cluster("records_appends", 1);
    create(&mut c, "db", named::KIND);
    let mut setup = Session::new(&mut c, "db");
    setup.commit(&[(LOG, b"log:"), (8, b"other")]).unwrap();
    let mut a = Session::new(&mut c, "db");
    let mut b = Session::new(&mut c, "db");
    let base = a.head;

    let a_root = propose_append(&mut a, LOG, b" one from a");
    let b_root = propose_append(&mut b, LOG, b" one from b");
    let a_head = a
        .partitions
        .commit("db", base, a_root, a.written())
        .unwrap();
    assert_eq!(a_head.root, a_root, "built on the head: accepted as it is");
    let b_head = b
        .partitions
        .commit("db", base, b_root, b.written())
        .unwrap();
    assert_ne!(b_head.root, b_root, "built on an older entry: merged");
    b.refresh();
    assert_eq!(b.read(LOG), b"log: one from a one from b");
    assert_eq!(b.read(8), b"other");
    let from = |from| vec![(rk(LOG), model::Change::Appended { from })];
    assert_eq!(write_set_at(&b, a_head), from(4));
    assert_eq!(write_set_at(&b, b_head), from(15));

    // From b's new head, a appends while b replaces the record.
    a.refresh();
    let base = a.head;
    let a_root = propose_append(&mut a, LOG, b"!");
    b.commit(&[(LOG, b"replaced")]).unwrap();
    let rejected = a.partitions.commit("db", base, a_root, a.written());
    let Err(CommitError::Rejected { reason, .. }) = rejected else {
        panic!("not rejected: {rejected:?}");
    };
    assert_eq!(
        reason,
        CommitRejection::Conflict(LOG.to_le_bytes().to_vec())
    );
}

/// A write set that does not decode, here one that is not whole entries, is a
/// conflict with no detail.
#[test]
fn records_rejects_a_write_set_that_does_not_decode() {
    let mut c = cluster("records_bad_write_set", 1);
    create(&mut c, "db", named::KIND);
    let mut a = Session::new(&mut c, "db");
    let mut b = Session::new(&mut c, "db");
    a.commit(&[(1, b"first")]).unwrap();
    b.tree.write(rk(2), 0, b"second").unwrap();
    b.tree
        .write(named::WRITE_SET, 0, &2u128.to_le_bytes())
        .unwrap();
    let root = b.tree.flush().unwrap().root();
    let rejected = b.partitions.commit("db", b.head, root, b.written());
    let Err(CommitError::Rejected { reason, .. }) = rejected else {
        panic!("not rejected: {rejected:?}");
    };
    assert_eq!(reason, CommitRejection::Conflict(Vec::new()));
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
