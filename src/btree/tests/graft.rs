//! `clone_record` and `same_record_at`: grafting a record from another version, and
//! telling whether a record differs between two versions without reading it.

use std::collections::HashSet;

use crate::block_store::BlockKey;
use crate::btree::{BTree, BTreeConfig, Snapshot};

use super::support::{
    Dump, Model, Rng, TestStore, assert_matches, assert_snapshot_matches, dump, is_injected, rk,
};

/// Leaves of 8 bytes and branches of 4 entries, so that small records span several
/// branches.
fn small() -> BTreeConfig {
    BTreeConfig::new(8, 4)
}

fn tree(config: BTreeConfig) -> BTree<TestStore> {
    BTree::with_config(TestStore::new(), config).unwrap()
}

/// Writes `bytes` as the whole of record `key`, in the tree and in the model.
fn set(tree: &mut BTree<TestStore>, model: &mut Model, key: u128, bytes: &[u8]) {
    let len = model.len(key);
    tree.replace(rk(key), 0, len, bytes).unwrap();
    model.replace(key, 0, len, bytes);
}

/// The leaf blocks of a version, in order.
fn leaves(tree: &BTree<TestStore>, at: Snapshot) -> Vec<BlockKey> {
    let Some(root) = at.root() else {
        return Vec::new();
    };
    dump(tree.store(), root)
        .bottom()
        .into_iter()
        .filter(|d| matches!(d, Dump::Leaf { .. }))
        .map(Dump::block)
        .collect()
}

/// The leaf blocks of a version that belong to record `key`.
fn leaves_of(tree: &BTree<TestStore>, at: Snapshot, key: u128) -> Vec<BlockKey> {
    let Some(root) = at.root() else {
        return Vec::new();
    };
    dump(tree.store(), root)
        .bottom()
        .into_iter()
        .filter(|d| matches!(d, Dump::Leaf { key: k, .. } if *k == key))
        .map(Dump::block)
        .collect()
}

/// Every branch block of a version.
fn branches(tree: &BTree<TestStore>, at: Snapshot) -> HashSet<BlockKey> {
    let mut all = HashSet::new();
    if let Some(root) = at.root() {
        dump(tree.store(), root).blocks(&mut all);
    }
    let leaves: HashSet<BlockKey> = leaves(tree, at).into_iter().collect();
    all.difference(&leaves).copied().collect()
}

/// Five records with record 2 the largest, flushed.
fn five_records(tree: &mut BTree<TestStore>, model: &mut Model, seed: u64) -> Snapshot {
    let mut rng = Rng::new(seed);
    for key in 0..5 {
        let len = if key == 2 {
            120
        } else {
            20 + rng.below(30) as usize
        };
        let bytes = rng.bytes(len);
        set(tree, model, key, &bytes);
    }
    tree.flush().unwrap()
}

#[test]
fn a_record_absent_from_the_source_is_removed() {
    let mut tree = tree(small());
    let mut model = Model::default();
    set(&mut tree, &mut model, 1, b"one one one one");
    set(&mut tree, &mut model, 3, b"three three three");
    let without = tree.flush().unwrap();
    set(&mut tree, &mut model, 2, b"two two two two two two");
    tree.flush().unwrap();

    tree.clone_record(without, rk(2)).unwrap();
    model.records.remove(&2);
    assert_matches(&tree, &model, 4, "after the clone");
    let snapshot = tree.flush().unwrap();
    assert_snapshot_matches(&tree, snapshot, &model, 4, "after the flush");
    assert_eq!(tree.record_len(rk(2)).unwrap(), 0);

    // Cloning a record absent from both changes nothing.
    tree.clone_record(without, rk(7)).unwrap();
    assert!(!tree.has_pending());
}

#[test]
fn a_record_with_holes() {
    let mut tree = tree(small());
    let mut model = Model::default();
    set(&mut tree, &mut model, 1, b"before");
    set(&mut tree, &mut model, 2, b"abcdefghijklmnop");
    for (offset, amount) in [(3, 100), (0, 50), (166, 9)] {
        tree.shift(rk(2), offset, amount).unwrap();
        model.shift(2, offset, amount);
    }
    set(&mut tree, &mut model, 3, b"after");
    let source = tree.flush().unwrap();
    let source_model = model.clone();

    set(&mut tree, &mut model, 2, b"something else entirely");
    tree.flush().unwrap();
    tree.clone_record(source, rk(2)).unwrap();
    model = source_model;
    assert_matches(&tree, &model, 4, "after the clone");
    let snapshot = tree.flush().unwrap();
    assert_snapshot_matches(&tree, snapshot, &model, 4, "after the flush");
    assert!(tree.same_record_at(source, snapshot, rk(2)).unwrap());
    assert_eq!(leaves_of(&tree, source, 2), leaves_of(&tree, snapshot, 2));
}

/// No leaf is read or written while a clone is applied and flushed. A tiny budget
/// grafts one entry at a time, with partial flushes between the runs.
#[test]
fn a_record_of_many_leaves_under_a_tiny_budget() {
    for budget in [32, 1 << 20] {
        let mut config = small();
        config.memory_budget = budget;
        let mut tree = tree(config);
        let mut model = Model::default();
        let mut rng = Rng::new(9);
        set(&mut tree, &mut model, 1, &rng.bytes(30));
        set(&mut tree, &mut model, 2, &rng.bytes(800));
        set(&mut tree, &mut model, 3, &rng.bytes(30));
        let source = tree.flush().unwrap();
        let source_model = model.clone();
        set(&mut tree, &mut model, 2, &rng.bytes(300));
        let before = tree.flush().unwrap();
        tree.drop_clean_nodes();

        let all_leaves: HashSet<BlockKey> = leaves(&tree, source)
            .into_iter()
            .chain(leaves(&tree, before))
            .collect();
        tree.store().clear_read_log();
        tree.clone_record(source, rk(2)).unwrap();
        model = source_model.clone();
        let snapshot = tree.flush().unwrap();
        for block in &all_leaves {
            assert!(
                !tree.store().was_read(*block),
                "budget {budget}: a leaf was read"
            );
        }
        let new_leaves: HashSet<BlockKey> = leaves(&tree, snapshot).into_iter().collect();
        assert!(
            new_leaves.is_subset(&all_leaves),
            "budget {budget}: a leaf was written"
        );
        assert_snapshot_matches(&tree, snapshot, &model, 4, &format!("budget {budget}"));
        assert_eq!(leaves_of(&tree, source, 2), leaves_of(&tree, snapshot, 2));
        assert_eq!(leaves_of(&tree, source, 2).len(), 100);
    }
}

#[test]
fn the_first_and_the_last_record_of_a_tree() {
    let mut tree = tree(small());
    let mut model = Model::default();
    let source = five_records(&mut tree, &mut model, 3);
    let source_model = model.clone();
    let mut rng = Rng::new(4);
    for key in [0, 4] {
        set(&mut tree, &mut model, key, &rng.bytes(57));
    }
    tree.flush().unwrap();
    for key in [0, 4] {
        tree.clone_record(source, rk(key)).unwrap();
    }
    assert_matches(&tree, &source_model, 5, "after the clones");
    let snapshot = tree.flush().unwrap();
    assert_snapshot_matches(&tree, snapshot, &source_model, 5, "after the flush");
    for key in 0..5 {
        assert!(tree.same_record_at(source, snapshot, rk(key)).unwrap());
    }
}

#[test]
fn a_clone_then_an_edit_and_an_edit_then_a_clone() {
    let mut tree = tree(small());
    let mut model = Model::default();
    let source = five_records(&mut tree, &mut model, 5);
    let source_model = model.clone();
    set(&mut tree, &mut model, 2, b"replaced");
    tree.flush().unwrap();

    // Clone, then edit the same record before the flush.
    tree.clone_record(source, rk(2)).unwrap();
    model = source_model.clone();
    tree.write(rk(2), 60, b"inserted").unwrap();
    model.write(2, 60, b"inserted");
    tree.shift(rk(2), 10, -4).unwrap();
    model.shift(2, 10, -4);
    assert_matches(&tree, &model, 5, "clone then edit");
    let edited = tree.flush().unwrap();
    assert_snapshot_matches(&tree, edited, &model, 5, "clone then edit, flushed");
    assert!(!tree.same_record_at(source, edited, rk(2)).unwrap());

    // Edit, then clone over the edit.
    tree.write(rk(2), 0, b"gone soon").unwrap();
    tree.clone_record(source, rk(2)).unwrap();
    assert_matches(&tree, &source_model, 5, "edit then clone");
    let cloned = tree.flush().unwrap();
    assert_snapshot_matches(&tree, cloned, &source_model, 5, "edit then clone, flushed");
    assert!(tree.same_record_at(source, cloned, rk(2)).unwrap());
}

/// A read that fails at any point leaves the working tree as it was, when the clone
/// is one run. With runs of one entry, a failure after the first leaves earlier runs
/// pending, and `discard` returns to the last flush.
#[test]
fn a_read_failure_at_every_point() {
    for budget in [1 << 20, 32] {
        let mut config = small();
        config.memory_budget = budget;
        let mut tree = tree(config);
        let mut model = Model::default();
        let source = five_records(&mut tree, &mut model, 6);
        let source_model = model.clone();
        set(&mut tree, &mut model, 2, b"short");
        set(&mut tree, &mut model, 3, b"also changed");
        tree.flush().unwrap();
        let flushed = model.clone();
        let mut failures = 0;
        for n in 0.. {
            tree.drop_clean_nodes();
            tree.store().fail_reads_after(n);
            let result = tree.clone_record(source, rk(2));
            tree.store().heal();
            match result {
                Ok(()) => break,
                Err(err) => {
                    assert!(is_injected(&err), "{err}");
                    failures += 1;
                    tree.verify().unwrap();
                    if budget > 32 {
                        assert_matches(&tree, &flushed, 5, &format!("failure {n}"));
                    }
                    tree.discard();
                    assert_matches(&tree, &flushed, 5, &format!("failure {n}, discarded"));
                }
            }
        }
        assert!(failures > 2, "budget {budget}: {failures} failures");
        model = flushed;
        model.records.insert(2, source_model.get(2).to_vec());
        let snapshot = tree.flush().unwrap();
        assert_snapshot_matches(&tree, snapshot, &model, 5, &format!("budget {budget}"));
    }
}

#[test]
fn a_record_untouched_while_its_neighbours_change_stays_the_same() {
    let mut tree = tree(small());
    let mut model = Model::default();
    let first = five_records(&mut tree, &mut model, 7);
    let mut rng = Rng::new(8);
    for round in 0..40 {
        for key in [1, 3] {
            let len = model.len(key);
            if rng.below(2) == 0 || len < 10 {
                let offset = rng.upto(len);
                let bytes = rng.bytes_upto(30);
                tree.write(rk(key), offset, &bytes).unwrap();
                model.write(key, offset, &bytes);
            } else {
                let offset = rng.upto(len);
                let n = rng.upto(offset.min(20));
                tree.shift(rk(key), offset, -(n as i64)).unwrap();
                model.shift(key, offset, -(n as i64));
            }
        }
        let snapshot = tree.flush().unwrap();
        assert!(
            tree.same_record_at(first, snapshot, rk(2)).unwrap(),
            "round {round}"
        );
        assert_eq!(leaves_of(&tree, first, 2), leaves_of(&tree, snapshot, 2));
        assert_snapshot_matches(&tree, snapshot, &model, 5, &format!("round {round}"));
    }
}

#[test]
fn a_record_edited_and_edited_back_counts_as_changed() {
    let mut tree = tree(small());
    let mut model = Model::default();
    let first = five_records(&mut tree, &mut model, 9);
    let byte = model.get(2)[40];
    tree.replace(rk(2), 40, 1, b"!").unwrap();
    tree.flush().unwrap();
    tree.replace(rk(2), 40, 1, &[byte]).unwrap();
    let back = tree.flush().unwrap();
    assert_snapshot_matches(&tree, back, &model, 5, "edited back");
    assert!(!tree.same_record_at(first, back, rk(2)).unwrap());
    for key in [0, 1, 3, 4] {
        assert!(tree.same_record_at(first, back, rk(key)).unwrap());
    }
}

#[test]
fn a_record_absent_from_both_or_from_one() {
    let mut tree = tree(small());
    let empty = tree.snapshot();
    let mut model = Model::default();
    let first = five_records(&mut tree, &mut model, 10);
    let mut second = first;
    for key in [9, 2] {
        tree.replace(rk(key), 0, model.len(key), &[]).unwrap();
        second = tree.flush().unwrap();
    }
    assert!(tree.same_record_at(first, second, rk(9)).unwrap());
    assert!(tree.same_record_at(empty, first, rk(9)).unwrap());
    assert!(tree.same_record_at(empty, empty, rk(2)).unwrap());
    assert!(!tree.same_record_at(first, second, rk(2)).unwrap());
    assert!(!tree.same_record_at(second, first, rk(2)).unwrap());
    assert!(!tree.same_record_at(empty, first, rk(0)).unwrap());
}

/// A comparison reads branches only, and skips subtrees the two versions share.
#[test]
fn a_comparison_reads_no_leaf_and_skips_shared_subtrees() {
    let mut tree = tree(small());
    let mut model = Model::default();
    let mut rng = Rng::new(11);
    set(&mut tree, &mut model, 1, &rng.bytes(16));
    set(&mut tree, &mut model, 2, &rng.bytes(2000));
    set(&mut tree, &mut model, 3, &rng.bytes(16));
    let first = tree.flush().unwrap();
    // Change one leaf near the end of record 2.
    tree.replace(rk(2), 1990, 1, b"!").unwrap();
    let second = tree.flush().unwrap();

    let first_branches = branches(&tree, first);
    let second_branches = branches(&tree, second);
    let shared: HashSet<BlockKey> = first_branches
        .intersection(&second_branches)
        .copied()
        .collect();
    assert!(!shared.is_empty());

    // Taken before the comparison: dumping reads every block.
    let all_leaves: HashSet<BlockKey> = leaves(&tree, first)
        .into_iter()
        .chain(leaves(&tree, second))
        .collect();
    for (a, b, want) in [(first, second, false), (first, first, true)] {
        tree.store().clear_read_log();
        let reads = tree.store().read_count();
        assert_eq!(tree.same_record_at(a, b, rk(2)).unwrap(), want);
        let read = tree.store().read_count() - reads;
        assert!(all_leaves.iter().all(|l| !tree.store().was_read(*l)));
        let skipped = shared
            .iter()
            .filter(|b| !tree.store().was_read(**b))
            .count();
        // Record 2 spans 250 leaves, under some 90 branches in each version. The
        // walk reads the two paths that differ and the record's two ends.
        assert!(read < 40, "{read} reads");
        assert!(skipped > 40, "{skipped} shared branches skipped");
    }

    // The other records are the same, and reading them costs a walk each.
    for key in [1, 3] {
        assert!(tree.same_record_at(first, second, rk(key)).unwrap());
    }
}

#[test]
fn a_cloned_record_is_the_same_as_its_source() {
    let mut tree = tree(small());
    let mut model = Model::default();
    let source = five_records(&mut tree, &mut model, 12);
    let mut rng = Rng::new(13);
    for key in 0..5 {
        set(&mut tree, &mut model, key, &rng.bytes_upto(90));
    }
    tree.flush().unwrap();
    for key in [1, 2, 3] {
        tree.clone_record(source, rk(key)).unwrap();
    }
    let snapshot = tree.flush().unwrap();
    for key in [1, 2, 3] {
        assert!(tree.same_record_at(source, snapshot, rk(key)).unwrap());
        assert!(tree.same_record_at(snapshot, source, rk(key)).unwrap());
    }
}

#[test]
fn reopen_continues_from_another_root() {
    let mut tree = tree(small());
    let mut model = Model::default();
    let first = five_records(&mut tree, &mut model, 14);
    let first_model = model.clone();
    set(&mut tree, &mut model, 2, b"later");
    let second = tree.flush().unwrap();
    tree.write(rk(1), 0, b"pending").unwrap();

    tree.reopen(first.root());
    assert!(!tree.has_pending());
    assert_eq!(tree.snapshot(), first);
    assert_eq!(Snapshot::at(first.root()), first);
    assert_matches(&tree, &first_model, 5, "reopened at the first");
    tree.reopen(second.root());
    assert_matches(&tree, &model, 5, "reopened at the second");
    tree.reopen(None);
    assert_eq!(tree.total_len().unwrap(), 0);
}
