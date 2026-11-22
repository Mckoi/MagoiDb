//! Tests of the merge functions this layer has, on trees built by hand.

use super::*;
use crate::block_store::MemoryBlockStore;
use crate::btree::{BTreeConfig, RecordKey};

fn rk(n: u128) -> RecordKey {
    RecordKey::from_u128(n)
}

/// A tree with records 1 and 2, then a head that changed record 1 and a proposal
/// that changed record 2 from the same base.
fn three_trees() -> (BTree<MemoryBlockStore>, Proposal) {
    let mut tree = BTree::with_config(MemoryBlockStore::new(), BTreeConfig::new(8, 4)).unwrap();
    tree.write(rk(1), 0, b"users users").unwrap();
    tree.write(rk(2), 0, b"notes notes notes").unwrap();
    let base = tree.flush().unwrap();
    tree.write(rk(1), 0, b"more ").unwrap();
    let head = tree.flush().unwrap();
    tree.reopen(base.root());
    tree.write(rk(2), 0, b"theirs ").unwrap();
    let proposal = tree.flush().unwrap();
    tree.reopen(head.root());
    let job = Proposal {
        base: (1, base),
        head: (2, head),
        proposal,
        between: None,
    };
    (tree, job)
}

#[test]
fn head_only_accepts_only_a_proposal_built_on_the_head() {
    let (mut tree, job) = three_trees();
    assert_eq!(
        HeadOnly.evaluate(&job, &mut tree),
        Ok(Decision::Reject(CommitRejection::Stale))
    );
    let on_head = Proposal {
        base: job.head,
        ..job
    };
    assert_eq!(HeadOnly.evaluate(&on_head, &mut tree), Ok(Decision::Accept));
}

#[test]
fn a_new_registry_knows_no_type() {
    let registry: Registry<MemoryBlockStore> = Registry::new();
    let (mut tree, job) = three_trees();
    let mut function = registry.factory("named")();
    assert_eq!(
        function.evaluate(&job, &mut tree),
        Ok(Decision::Reject(CommitRejection::Stale))
    );
}
