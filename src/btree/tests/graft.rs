//! `clone_record` and `same_record_at`: grafting a record from another version, and
//! telling whether a record differs between two versions without reading it. Also
//! their forms for part of a record, `clone_suffix` and `same_prefix_at`.

use std::collections::HashSet;

use crate::block_store::BlockKey;
use crate::btree::{BTree, BTreeConfig, BTreeError, Snapshot};

use super::support::{
    Bottom, Dump, Model, Rng, Spec, TestStore, assert_matches, assert_snapshot_matches, bottom_of,
    build, dump, is_injected, open, push_entry, rk,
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

/// A record cloned under other keys, from a version built apart: no leaf is read or written, and
/// the leaves under each key are the source's.
#[test]
fn a_record_cloned_under_another_key() {
    let mut tree = tree(small());
    let mut model = Model::default();
    let base = five_records(&mut tree, &mut model, 3);
    // A tree of one record, in the same store.
    tree.reopen(None);
    let bytes = Rng::new(9).bytes(400);
    tree.append(rk(0), &bytes).unwrap();
    let apart = tree.flush().unwrap();
    tree.reopen(base.root());
    // In place of a record there is, as a new one, and as the last.
    for key in [2, 7, 9] {
        tree.clone_record_as(apart, rk(0), rk(key)).unwrap();
        let len = model.len(key);
        model.replace(key, 0, len, &bytes);
    }
    // A missing source removes the record.
    tree.clone_record_as(apart, rk(5), rk(1)).unwrap();
    let len = model.len(1);
    model.replace(1, 0, len, &[]);
    assert_matches(&tree, &model, 10, "cloned");
    let at = tree.flush().unwrap();
    assert_snapshot_matches(&tree, at, &model, 10, "cloned");
    let source = leaves_of(&tree, apart, 0);
    assert!(source.len() >= 50);
    for key in [2, 7, 9] {
        assert_eq!(leaves_of(&tree, at, key), source, "record {key}");
    }
    tree.verify_at(at).unwrap();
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

// Prefixes and suffixes: `same_prefix_at` and `clone_suffix`.

/// `b` after `a`, a hole at the end of `a` joined with one at the start of `b`.
fn joined(a: &Bottom, b: &Bottom) -> Bottom {
    let mut out = a.clone();
    for &(block, size) in b {
        push_entry(&mut out, block, size);
    }
    out
}

/// What `same_prefix_at` compares of the first `len` bytes: the entries that hold
/// them, a hole that `len` falls inside cut at it, a leaf kept whole. `None` if the
/// record is shorter.
fn prefix_of(bottom: &Bottom, len: u64) -> Option<Bottom> {
    let mut out = Vec::new();
    let mut pos = 0;
    for &(block, size) in bottom {
        if pos >= len {
            break;
        }
        let kept = if block.is_none() {
            size.min(len - pos)
        } else {
            size
        };
        out.push((block, kept));
        pos += size;
    }
    (pos >= len).then_some(out)
}

/// What `clone_suffix` grafts from `offset`: the entries from there on, a hole that it
/// falls inside cut. `None` if it falls inside a leaf.
fn suffix_of(bottom: &Bottom, offset: u64) -> Option<Bottom> {
    let mut out = Vec::new();
    let mut pos = 0;
    for &(block, size) in bottom {
        let end = pos + size;
        if end > offset {
            if pos >= offset {
                out.push((block, size));
            } else if block.is_none() {
                out.push((None, end - offset));
            } else {
                return None;
            }
        }
        pos = end;
    }
    Some(out)
}

/// Every branch block of version `at`, with the absolute positions it covers.
fn branch_spans(tree: &BTree<TestStore>, at: Snapshot) -> Vec<(BlockKey, u64, u64)> {
    fn walk(d: &Dump, start: u64, out: &mut Vec<(BlockKey, u64, u64)>) -> u64 {
        match d {
            Dump::Branch {
                block, children, ..
            } => {
                let end = children.iter().fold(start, |pos, c| walk(c, pos, out));
                out.push((*block, start, end));
                end
            }
            Dump::Leaf { len, .. } | Dump::Hole { len, .. } => start + len,
        }
    }
    let mut out = Vec::new();
    if let Some(root) = at.root() {
        walk(&dump(tree.store(), root), 0, &mut out);
    }
    out
}

/// The absolute position of record `key`'s first byte in version `at`.
fn start_of(tree: &BTree<TestStore>, at: Snapshot, key: u128) -> u64 {
    let Some(root) = at.root() else {
        return 0;
    };
    dump(tree.store(), root)
        .bottom()
        .into_iter()
        .map(|d| match *d {
            Dump::Leaf { key: k, len, .. } | Dump::Hole { key: k, len } if k < key => len,
            _ => 0,
        })
        .sum()
}

/// [`small`] with no leaf merged into a neighbour at a flush, so that the leaves of a
/// fixture stay as they were written.
fn no_merge() -> BTreeConfig {
    let mut config = small();
    config.leaf_merge_threshold = 0;
    config
}

/// Writes record 2 as `[8][8][8][hole 20][8][8]`, between records 1 and 3, and flushes.
fn holed_record(tree: &mut BTree<TestStore>, model: &mut Model) -> Snapshot {
    let mut rng = Rng::new(21);
    set(tree, model, 1, b"before");
    set(tree, model, 3, b"after");
    let front = rng.bytes(24);
    tree.write(rk(2), 0, &front).unwrap();
    model.write(2, 0, &front);
    tree.shift(rk(2), 24, 20).unwrap();
    model.shift(2, 24, 20);
    let tail = rng.bytes(16);
    tree.write(rk(2), 44, &tail).unwrap();
    model.write(2, 44, &tail);
    let base = tree.flush().unwrap();
    let shape: Vec<(bool, u64)> = bottom_of(tree, base, 2)
        .into_iter()
        .map(|(block, size)| (block.is_some(), size))
        .collect();
    assert_eq!(
        shape,
        [
            (true, 8),
            (true, 8),
            (true, 8),
            (false, 20),
            (true, 8),
            (true, 8)
        ]
    );
    base
}

#[test]
fn a_prefix_compared_at_every_kind_of_length() {
    let mut tree = tree(no_merge());
    let mut model = Model::default();
    let empty = tree.snapshot();
    let base = holed_record(&mut tree, &mut model);
    // The last leaf changed: [8][8][8][hole 20][8][8'].
    tree.replace(rk(2), 53, 1, b"!").unwrap();
    let last = tree.flush().unwrap();
    // Then the hole cut to 10: [8][8][8][hole 10][8][8'].
    tree.shift(rk(2), 34, -10).unwrap();
    let shorter_hole = tree.flush().unwrap();
    // From the base, the second leaf changed: [8][8'][8][hole 20][8][8].
    tree.reopen(base.root());
    tree.replace(rk(2), 12, 1, b"!").unwrap();
    let second = tree.flush().unwrap();

    let cases = [
        (base, last, 0, true),
        (base, last, 24, true), // an entry boundary
        (base, last, 30, true), // inside the hole
        (base, last, 48, true), // inside a leaf both have
        (base, last, 52, true),
        (base, last, 53, false), // inside the leaf that differs
        (base, last, 60, false), // the record's length
        (base, last, 61, false), // past it
        // A hole counts up to `len` in each.
        (base, shorter_hole, 30, true),
        (base, shorter_hole, 34, true),
        (base, shorter_hole, 35, false),
        (base, second, 8, true),
        (base, second, 9, false),
        (base, base, 60, true),
        (base, base, 61, false),
        (empty, base, 0, true),
        (empty, base, 1, false),
    ];
    for (i, (a, b, len, same)) in cases.into_iter().enumerate() {
        assert_eq!(
            tree.same_prefix_at(a, b, rk(2), len).unwrap(),
            same,
            "case {i}"
        );
        assert_eq!(
            tree.same_prefix_at(b, a, rk(2), len).unwrap(),
            same,
            "case {i}, the other way"
        );
    }
    // A record missing from both.
    assert!(tree.same_prefix_at(base, last, rk(9), 0).unwrap());
    assert!(!tree.same_prefix_at(base, last, rk(9), 1).unwrap());
}

/// A prefix compare reads no leaf and no branch past `len`, and skips the subtrees the
/// two versions share.
#[test]
fn a_prefix_compare_reads_no_branch_past_its_length() {
    let mut tree = tree(small());
    let mut model = Model::default();
    let mut rng = Rng::new(22);
    set(&mut tree, &mut model, 1, &rng.bytes(16));
    set(&mut tree, &mut model, 2, &rng.bytes(2000));
    set(&mut tree, &mut model, 3, &rng.bytes(16));
    let first = tree.flush().unwrap();
    // Changes the leaf of record 2 that holds bytes 1984 to 1992.
    tree.replace(rk(2), 1990, 1, b"!").unwrap();
    let second = tree.flush().unwrap();

    // Taken before the compares: dumping reads every block.
    let start = start_of(&tree, first, 2);
    let spans: Vec<(BlockKey, u64, u64)> = branch_spans(&tree, first)
        .into_iter()
        .chain(branch_spans(&tree, second))
        .collect();
    let all_leaves: HashSet<BlockKey> = leaves(&tree, first)
        .into_iter()
        .chain(leaves(&tree, second))
        .collect();
    for (a, b, len, same) in [
        (first, second, 100, true),
        (first, first, 100, true),
        (first, second, 1984, true),
        (first, second, 1985, false),
    ] {
        tree.store().clear_read_log();
        let reads = tree.store().read_count();
        assert_eq!(
            tree.same_prefix_at(a, b, rk(2), len).unwrap(),
            same,
            "len {len}"
        );
        let read = tree.store().read_count() - reads;
        assert!(read < 40, "len {len}: {read} reads");
        assert!(
            all_leaves.iter().all(|l| !tree.store().was_read(*l)),
            "len {len}: a leaf was read"
        );
        let past: Vec<_> = spans
            .iter()
            .filter(|(_, from, _)| *from >= start + len)
            .collect();
        if len == 100 {
            assert!(past.len() > 40, "{} branches past", past.len());
        }
        for (block, from, to) in past {
            assert!(
                !tree.store().was_read(*block),
                "len {len}: read the branch over {from}..{to}"
            );
        }
    }
}

/// Versions of record 2, each made by one random edit from an earlier one, so that
/// they share leaves and branches in many ways.
fn random_versions(tree: &mut BTree<TestStore>, seed: u64, count: usize) -> Vec<Snapshot> {
    let mut model = Model::default();
    let mut versions = vec![five_records(tree, &mut model, seed)];
    let mut rng = Rng::new(seed + 1);
    while versions.len() < count {
        let from = versions[rng.below(versions.len() as u64) as usize];
        tree.reopen(from.root());
        let len = tree.record_len(rk(2)).unwrap();
        match rng.below(6) {
            0 | 1 => tree.write(rk(2), len, &rng.bytes_upto(20)).unwrap(),
            2 => {
                let offset = rng.upto(len);
                tree.write(rk(2), offset, &rng.bytes_upto(12)).unwrap();
            }
            3 => tree
                .shift(rk(2), rng.upto(len), 1 + rng.below(20) as i64)
                .unwrap(),
            4 => {
                let offset = rng.upto(len);
                let n = rng.upto(offset.min(10));
                tree.shift(rk(2), offset, -(n as i64)).unwrap();
            }
            _ => {
                let key = [1, 3][rng.below(2) as usize];
                let at = rng.upto(tree.record_len(rk(key)).unwrap());
                tree.write(rk(key), at, &rng.bytes_upto(30)).unwrap();
            }
        }
        versions.push(tree.flush().unwrap());
    }
    versions
}

/// Lengths worth trying in a record: 0, each entry boundary and the bytes either side,
/// and past the end.
fn lengths_in(bottom: &Bottom) -> Vec<u64> {
    let mut lens = vec![0];
    let mut pos = 0;
    for &(_, size) in bottom {
        pos += size;
        lens.extend([pos - 1, pos, pos + 1]);
    }
    lens.push(pos + 5);
    lens
}

/// `same_prefix_at` against a reading of the dumped versions, for every pair.
#[test]
fn prefix_compares_match_the_dumped_versions() {
    let mut tree = tree(small());
    let versions = random_versions(&mut tree, 23, 16);
    let bottoms: Vec<Bottom> = versions.iter().map(|&v| bottom_of(&tree, v, 2)).collect();
    for (i, &a) in versions.iter().enumerate() {
        for (j, &b) in versions.iter().enumerate() {
            for len in lengths_in(&bottoms[i]) {
                let want = match (prefix_of(&bottoms[i], len), prefix_of(&bottoms[j], len)) {
                    (Some(x), Some(y)) => x == y,
                    _ => false,
                };
                assert_eq!(
                    tree.same_prefix_at(a, b, rk(2), len).unwrap(),
                    want,
                    "versions {i} and {j}, len {len}"
                );
            }
        }
    }
}

/// A leaf of `len` distinct bytes for a fixture.
fn leaf_spec(key: u128, len: usize, seed: u64) -> Spec {
    Spec::Leaf(key, Rng::new(seed).bytes(len))
}

#[test]
fn a_suffix_grafted_from_each_kind_of_offset() {
    // Record 2 is [8][hole 20][8][5] in the source, and [8][hole 9] in the target.
    let source_spec = Spec::Branch(vec![
        Spec::Branch(vec![
            leaf_spec(1, 6, 1),
            leaf_spec(2, 8, 2),
            Spec::Hole(2, 20),
        ]),
        Spec::Branch(vec![
            leaf_spec(2, 8, 3),
            leaf_spec(2, 5, 4),
            leaf_spec(3, 4, 5),
        ]),
    ]);
    let target_spec = Spec::Branch(vec![
        Spec::Branch(vec![leaf_spec(1, 6, 6), leaf_spec(2, 8, 7)]),
        Spec::Branch(vec![Spec::Hole(2, 9), leaf_spec(3, 4, 8)]),
    ]);
    let mut store = TestStore::new();
    let source = Snapshot::at(Some(build(&mut store, &source_spec)));
    let target = Snapshot::at(Some(build(&mut store, &target_spec)));
    let mut tree = open(store, target.root().unwrap(), no_merge());
    tree.verify_at(source).unwrap();
    tree.verify_at(target).unwrap();
    let source_bytes = tree.read_at(source, rk(2), 0, 41).unwrap();
    let target_bytes = tree.read_at(target, rk(2), 0, 17).unwrap();
    let source_bottom = bottom_of(&tree, source, 2);
    let target_bottom = bottom_of(&tree, target, 2);
    let s = |i: usize| source_bottom[i].0;

    // (offset, what is grafted after the target's [8][hole 9])
    let cases: [(u64, Bottom); 5] = [
        (0, vec![(s(0), 8), (None, 20), (s(2), 8), (s(3), 5)]),
        (8, vec![(None, 20), (s(2), 8), (s(3), 5)]), // aligned, at a hole
        (12, vec![(None, 16), (s(2), 8), (s(3), 5)]), // inside the hole
        (28, vec![(s(2), 8), (s(3), 5)]),            // aligned, at a leaf
        (36, vec![(s(3), 5)]),
    ];
    for (offset, grafts) in cases {
        assert!(
            tree.clone_suffix(source, rk(2), offset).unwrap(),
            "{offset}"
        );
        let mut want = target_bytes.clone();
        want.extend_from_slice(&source_bytes[offset as usize..]);
        assert_eq!(tree.read(rk(2), 0, want.len() as u64).unwrap(), want);
        tree.verify().unwrap();
        let merged = tree.flush().unwrap();
        tree.verify_at(merged).unwrap();
        assert_eq!(
            tree.read_at(merged, rk(2), 0, want.len() as u64).unwrap(),
            want
        );
        assert_eq!(
            tree.record_len_at(merged, rk(2)).unwrap(),
            want.len() as u64
        );
        assert_eq!(
            bottom_of(&tree, merged, 2),
            joined(&target_bottom, &grafts),
            "offset {offset}"
        );
        for key in [1, 3] {
            assert!(tree.same_record_at(target, merged, rk(key)).unwrap());
        }
        tree.reopen(target.root());
    }

    // Inside a leaf: nothing changes.
    for offset in [1, 7, 29, 40] {
        assert!(
            !tree.clone_suffix(source, rk(2), offset).unwrap(),
            "{offset}"
        );
        assert!(!tree.has_pending());
    }
    // At the record's end: nothing to graft. Past it: out of bounds.
    assert!(tree.clone_suffix(source, rk(2), 41).unwrap());
    assert!(!tree.has_pending());
    assert_eq!(
        tree.clone_suffix(source, rk(2), 42),
        Err(BTreeError::OutOfBounds {
            key: rk(2),
            offset: 42,
            length: 0,
            record_len: 41
        })
    );
    // A record missing from the source.
    assert!(tree.clone_suffix(source, rk(9), 0).unwrap());
    assert!(!tree.has_pending());
    assert_eq!(
        tree.clone_suffix(source, rk(9), 1),
        Err(BTreeError::OutOfBounds {
            key: rk(9),
            offset: 1,
            length: 0,
            record_len: 0
        })
    );
    assert!(tree.clone_suffix(Snapshot::at(None), rk(2), 0).unwrap());
    assert!(!tree.has_pending());

    // A record missing from the target is created.
    tree.replace(rk(2), 0, 17, &[]).unwrap();
    assert!(tree.clone_suffix(source, rk(2), 12).unwrap());
    let merged = tree.flush().unwrap();
    tree.verify_at(merged).unwrap();
    assert_eq!(
        tree.read_at(merged, rk(2), 0, 29).unwrap(),
        &source_bytes[12..]
    );
    assert_eq!(
        bottom_of(&tree, merged, 2),
        vec![(None, 16), (s(2), 8), (s(3), 5)]
    );
}

/// `clone_suffix` against a reading of the dumped versions: for pairs of versions and
/// offsets on and off the source's entry boundaries, what it grafts, the bytes after
/// it, and the entries once flushed.
#[test]
fn suffix_grafts_match_the_dumped_versions() {
    let mut tree = tree(small());
    let versions = random_versions(&mut tree, 26, 12);
    let bottoms: Vec<Bottom> = versions.iter().map(|&v| bottom_of(&tree, v, 2)).collect();
    let mut rng = Rng::new(27);
    let mut grafted = 0;
    let mut inside_leaves = 0;
    for _ in 0..30 {
        let i = rng.below(versions.len() as u64) as usize;
        let j = rng.below(versions.len() as u64) as usize;
        let (from, target) = (versions[i], versions[j]);
        let from_len = tree.record_len_at(from, rk(2)).unwrap();
        let target_len = tree.record_len_at(target, rk(2)).unwrap();
        let from_bytes = tree.read_at(from, rk(2), 0, from_len).unwrap();
        let target_bytes = tree.read_at(target, rk(2), 0, target_len).unwrap();
        for offset in lengths_in(&bottoms[i]) {
            tree.reopen(target.root());
            let result = tree.clone_suffix(from, rk(2), offset);
            let context = format!("from {i} into {j} at {offset}");
            if offset > from_len {
                assert!(
                    matches!(result, Err(BTreeError::OutOfBounds { record_len, .. }) if record_len == from_len),
                    "{context}: {result:?}"
                );
                assert!(!tree.has_pending());
                continue;
            }
            let Some(grafts) = suffix_of(&bottoms[i], offset) else {
                assert_eq!(result, Ok(false), "{context}");
                assert!(!tree.has_pending());
                inside_leaves += 1;
                continue;
            };
            assert_eq!(result, Ok(true), "{context}");
            assert_eq!(tree.has_pending(), !grafts.is_empty(), "{context}");
            let merged = tree.flush().unwrap();
            tree.verify_at(merged).unwrap();
            let mut want = target_bytes.clone();
            want.extend_from_slice(&from_bytes[offset as usize..]);
            assert_eq!(
                tree.read_at(merged, rk(2), 0, want.len() as u64).unwrap(),
                want,
                "{context}"
            );
            assert_eq!(
                bottom_of(&tree, merged, 2),
                joined(&bottoms[j], &grafts),
                "{context}"
            );
            for key in [0, 1, 3, 4] {
                assert!(tree.same_record_at(target, merged, rk(key)).unwrap());
            }
            grafted += 1;
        }
    }
    assert!(
        grafted > 100 && inside_leaves > 50,
        "{grafted}, {inside_leaves}"
    );
}

/// Section 7 of the append plan by hand: a head and a proposal each add to record 2
/// after its base, and the proposal's suffix is grafted onto the head.
#[test]
fn two_additions_from_one_base_merge_by_their_suffix() {
    let mut tree = tree(no_merge());
    let mut model = Model::default();
    // The base's record 2 ends in a hole, so that the additions go beside it.
    holed_record(&mut tree, &mut model);
    tree.shift(rk(2), 60, 12).unwrap();
    model.shift(2, 60, 12);
    let base = tree.flush().unwrap();
    let len = model.len(2);
    tree.write(rk(2), len, b"head's").unwrap();
    let head = tree.flush().unwrap();
    tree.reopen(base.root());
    tree.write(rk(2), len, b"the proposal's").unwrap();
    let proposal = tree.flush().unwrap();
    for other in [head, proposal] {
        assert!(tree.same_prefix_at(base, other, rk(2), len).unwrap());
        assert!(!tree.same_prefix_at(base, other, rk(2), len + 1).unwrap());
        assert!(!tree.same_record_at(base, other, rk(2)).unwrap());
    }

    tree.reopen(head.root());
    tree.drop_clean_nodes();
    let all_leaves: HashSet<BlockKey> = leaves(&tree, head)
        .into_iter()
        .chain(leaves(&tree, proposal))
        .collect();
    tree.store().clear_read_log();
    assert!(tree.clone_suffix(proposal, rk(2), len).unwrap());
    let merged = tree.flush().unwrap();
    assert!(all_leaves.iter().all(|l| !tree.store().was_read(*l)));
    model.write(2, len, b"head's");
    let head_len = model.len(2);
    model.write(2, head_len, b"the proposal's");
    assert_snapshot_matches(&tree, merged, &model, 5, "merged");
    assert!(tree.same_prefix_at(head, merged, rk(2), head_len).unwrap());
    assert!(tree.same_prefix_at(base, merged, rk(2), len).unwrap());
    let mut want = leaves_of(&tree, head, 2);
    want.extend(&leaves_of(&tree, proposal, 2)[leaves_of(&tree, base, 2).len()..]);
    assert_eq!(leaves_of(&tree, merged, 2), want);
}

/// No leaf is read or written while a suffix is grafted and flushed, and of the source
/// only the branches on the way to the record's start and over the suffix are read. A
/// tiny budget grafts one entry at a time, with partial flushes between the runs.
#[test]
fn a_suffix_graft_reads_only_the_branches_over_the_suffix() {
    for budget in [32, 1 << 20] {
        let mut config = small();
        config.memory_budget = budget;
        let mut tree = tree(config);
        let mut model = Model::default();
        let mut rng = Rng::new(28);
        set(&mut tree, &mut model, 1, &rng.bytes(30));
        set(&mut tree, &mut model, 2, &rng.bytes(800));
        set(&mut tree, &mut model, 3, &rng.bytes(30));
        let base = tree.flush().unwrap();
        // 800 bytes are 100 full leaves, so what is written after them goes beside.
        let added = rng.bytes(200);
        tree.write(rk(2), 800, &added).unwrap();
        let proposal = tree.flush().unwrap();
        tree.reopen(base.root());
        let head_added = rng.bytes(40);
        tree.write(rk(2), 800, &head_added).unwrap();
        model.write(2, 800, &head_added);
        let head = tree.flush().unwrap();
        tree.drop_clean_nodes();

        // Taken before the graft: dumping reads every block.
        let start = start_of(&tree, proposal, 2);
        let prefix_branches: Vec<(BlockKey, u64, u64)> = branch_spans(&tree, proposal)
            .into_iter()
            .filter(|&(_, from, to)| from > start && to <= start + 800)
            .collect();
        let all_leaves: HashSet<BlockKey> = leaves(&tree, proposal)
            .into_iter()
            .chain(leaves(&tree, head))
            .collect();
        tree.store().clear_read_log();
        assert!(tree.clone_suffix(proposal, rk(2), 800).unwrap());
        let context = format!("budget {budget}");
        // With the tiny budget, the partial flushes between runs may read the working
        // tree's untouched neighbours, which it shares with the source; and so may the
        // flush's settling. So the branches are checked once, before any of that.
        if budget > 32 {
            assert!(prefix_branches.len() > 20, "{context}");
            for (block, from, to) in prefix_branches {
                assert!(
                    !tree.store().was_read(block),
                    "{context}: read the branch over {from}..{to}"
                );
            }
        }
        let merged = tree.flush().unwrap();
        assert!(
            all_leaves.iter().all(|l| !tree.store().was_read(*l)),
            "{context}: a leaf was read"
        );
        let new_leaves: HashSet<BlockKey> = leaves(&tree, merged).into_iter().collect();
        assert!(
            new_leaves.is_subset(&all_leaves),
            "{context}: a leaf was written"
        );
        model.write(2, 840, &added);
        assert_snapshot_matches(&tree, merged, &model, 4, &context);
        let mut want = leaves_of(&tree, head, 2);
        want.extend(&leaves_of(&tree, proposal, 2)[100..]);
        assert_eq!(leaves_of(&tree, merged, 2), want, "{context}");
    }
}

/// A read that fails at any point of a suffix graft leaves the working tree as it was.
#[test]
fn a_read_failure_at_every_point_of_a_suffix_graft() {
    let mut tree = tree(small());
    let mut model = Model::default();
    let source = five_records(&mut tree, &mut model, 29);
    let source_model = model.clone();
    set(&mut tree, &mut model, 2, b"short");
    set(&mut tree, &mut model, 3, b"also changed");
    tree.flush().unwrap();
    let flushed = model.clone();
    let mut failures = 0;
    for n in 0.. {
        tree.drop_clean_nodes();
        tree.store().fail_reads_after(n);
        let result = tree.clone_suffix(source, rk(2), 64);
        tree.store().heal();
        match result {
            Ok(grafted) => {
                assert!(grafted);
                break;
            }
            Err(err) => {
                assert!(is_injected(&err), "{err}");
                failures += 1;
                tree.verify().unwrap();
                assert_matches(&tree, &flushed, 5, &format!("failure {n}"));
            }
        }
    }
    assert!(failures > 2, "{failures} failures");
    model = flushed;
    model.write(2, 5, &source_model.get(2)[64..]);
    let snapshot = tree.flush().unwrap();
    assert_snapshot_matches(&tree, snapshot, &model, 5, "after the graft");
}
