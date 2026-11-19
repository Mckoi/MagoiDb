//! `append`: adding bytes at a record's end without touching the leaves already
//! stored for it, and the flush leaving those entries alone. And `compact`, which
//! packs the small leaves that appends leave.

use std::collections::HashSet;

use crate::block_store::BlockKey;
use crate::btree::{BTree, BTreeConfig, Snapshot};

use super::support::{
    Bottom, Dump, Model, Rng, Spec, TestStore, assert_matches, assert_snapshot_matches, bottom_of,
    build, dump, is_injected, open, rk,
};

/// Leaves of 8 bytes and branches of 4 entries, with the flush's tidying turned up:
/// every dirty leaf below the cap merges into an untouched neighbour it fits in, and
/// every hole under three leaves next to a dirty leaf becomes zeros.
fn eager_tidy() -> BTreeConfig {
    let mut config = BTreeConfig::new(8, 4);
    config.leaf_merge_threshold = 8;
    config.small_hole_cutoff = 24;
    config
}

fn tree(config: BTreeConfig) -> BTree<TestStore> {
    BTree::with_config(TestStore::new(), config).unwrap()
}

/// The shape of record `key` in version `at`: leaf sizes, with holes negative.
fn shape_of(tree: &BTree<TestStore>, at: Snapshot, key: u128) -> Vec<i64> {
    bottom_of(tree, at, key)
        .into_iter()
        .map(|(block, size)| {
            if block.is_some() {
                size as i64
            } else {
                -(size as i64)
            }
        })
        .collect()
}

/// Every leaf block of version `at`.
fn all_leaves(tree: &BTree<TestStore>, at: Snapshot) -> HashSet<BlockKey> {
    let Some(root) = at.root() else {
        return HashSet::new();
    };
    dump(tree.store(), root)
        .bottom()
        .into_iter()
        .filter(|d| matches!(d, Dump::Leaf { .. }))
        .map(Dump::block)
        .collect()
}

/// Builds record 2 from `parts` (bytes, or a hole when the length is negative),
/// between records 1 and 3, and flushes. Each part is its own edit, an append or a
/// hole opened at the end, and a flush comes after each, so that every part is its
/// own entry.
fn base(tree: &mut BTree<TestStore>, model: &mut Model, parts: &[i64]) -> Snapshot {
    let mut rng = Rng::new(31);
    for key in [1, 3] {
        let bytes = rng.bytes(5);
        tree.write(rk(key), 0, &bytes).unwrap();
        model.write(key, 0, &bytes);
    }
    for &part in parts {
        let len = model.len(2);
        if part < 0 {
            tree.shift(rk(2), len, -part).unwrap();
            model.shift(2, len, -part);
        } else {
            let bytes = rng.bytes(part as usize);
            tree.append(rk(2), &bytes).unwrap();
            model.write(2, len, &bytes);
        }
        tree.flush().unwrap();
    }
    let snapshot = tree.flush().unwrap();
    let want: Vec<i64> = parts.to_vec();
    assert_eq!(shape_of(tree, snapshot, 2), want, "the base");
    snapshot
}

fn append(tree: &mut BTree<TestStore>, model: &mut Model, key: u128, bytes: &[u8]) {
    tree.append(rk(key), bytes).unwrap();
    let len = model.len(key);
    model.write(key, len, bytes);
}

#[test]
fn an_append_reads_no_leaf_and_goes_beside_a_stored_one() {
    let mut tree = tree(BTreeConfig::new(8, 4));
    let mut model = Model::default();
    let first = base(&mut tree, &mut model, &[8, 3]);
    tree.drop_clean_nodes();
    let leaves = all_leaves(&tree, first);
    tree.store().clear_read_log();

    append(&mut tree, &mut model, 2, b"abc");
    // A second append in the same transaction joins the dirty leaf the first made.
    append(&mut tree, &mut model, 2, b"defgh");
    let second = tree.flush().unwrap();
    assert!(
        leaves.iter().all(|l| !tree.store().was_read(*l)),
        "a leaf was read"
    );
    assert_matches(&tree, &model, 4, "after the flush");
    assert_snapshot_matches(&tree, second, &model, 4, "after the flush");
    assert_eq!(shape_of(&tree, second, 2), [8, 3, 8]);
    assert!(tree.same_prefix_at(first, second, rk(2), 11).unwrap());

    // An append in the next transaction goes beside the leaf the last one wrote.
    append(&mut tree, &mut model, 2, b"ij");
    let third = tree.flush().unwrap();
    assert_snapshot_matches(&tree, third, &model, 4, "the third");
    assert_eq!(shape_of(&tree, third, 2), [8, 3, 8, 2]);
    assert!(tree.same_prefix_at(second, third, rk(2), 19).unwrap());

    // A write at the end is an ordinary insert: it joins the short last leaf, reading
    // it, as it always has.
    tree.drop_clean_nodes();
    tree.store().clear_read_log();
    let len = model.len(2);
    tree.write(rk(2), len, b"kl").unwrap();
    model.write(2, len, b"kl");
    let fourth = tree.flush().unwrap();
    assert_snapshot_matches(&tree, fourth, &model, 4, "the write at the end");
    assert_eq!(shape_of(&tree, fourth, 2), [8, 3, 8, 4]);
    assert!(!tree.same_prefix_at(third, fourth, rk(2), 21).unwrap());
}

#[test]
fn appends_create_records_anywhere_in_the_tree() {
    let mut tree = tree(BTreeConfig::new(8, 4));
    let mut model = Model::default();
    // Into an empty tree, then before, between and after the others.
    for key in [5, 1, 3, 9, 3, 5] {
        let bytes = Rng::new(key as u64).bytes(13);
        append(&mut tree, &mut model, key, &bytes);
        tree.verify().unwrap();
        assert_matches(&tree, &model, 10, &format!("append to {key}"));
    }
    let snapshot = tree.flush().unwrap();
    assert_snapshot_matches(&tree, snapshot, &model, 10, "after the flush");
    // An append of nothing changes nothing.
    tree.append(rk(4), b"").unwrap();
    assert!(!tree.has_pending());
}

#[test]
fn the_flush_leaves_the_entries_before_an_appended_leaf_alone() {
    // A short last leaf, which an ordinary small write would merge into...
    let mut tree = tree(eager_tidy());
    let mut model = Model::default();
    let first = base(&mut tree, &mut model, &[8, 3]);
    append(&mut tree, &mut model, 2, b"xy");
    let second = tree.flush().unwrap();
    assert_snapshot_matches(&tree, second, &model, 4, "after a short leaf");
    assert_eq!(shape_of(&tree, second, 2), [8, 3, 2]);
    assert!(tree.same_prefix_at(first, second, rk(2), 11).unwrap());

    // ... and a short last hole, which an ordinary write would fill with zeros.
    let mut tree = self::tree(eager_tidy());
    let mut model = Model::default();
    let first = base(&mut tree, &mut model, &[8, -10]);
    append(&mut tree, &mut model, 2, b"xy");
    let second = tree.flush().unwrap();
    assert_snapshot_matches(&tree, second, &model, 4, "after a short hole");
    assert_eq!(shape_of(&tree, second, 2), [8, -10, 2]);
    assert!(tree.same_prefix_at(first, second, rk(2), 18).unwrap());

    // The same edits made with `write` are tidied as before.
    let mut tree = self::tree(eager_tidy());
    let mut model = Model::default();
    base(&mut tree, &mut model, &[8, 3]);
    tree.write(rk(2), 11, b"xy").unwrap();
    let merged = tree.flush().unwrap();
    assert_eq!(shape_of(&tree, merged, 2), [8, 5]);
    let mut tree = self::tree(eager_tidy());
    let mut model = Model::default();
    base(&mut tree, &mut model, &[8, -10]);
    tree.write(rk(2), 18, b"xy").unwrap();
    let filled = tree.flush().unwrap();
    assert_eq!(shape_of(&tree, filled, 2), [8, 8, 4]);
}

/// The mark survives the places that build a leaf from an appended one: a dirty
/// buffer cut once it grows past twice the leaf cap, and the cut into full leaves at
/// the flush. It is cleared once the leaf is written.
#[test]
fn the_mark_survives_a_buffer_cut_and_is_cleared_once_written() {
    let mut tree = tree(eager_tidy());
    let mut model = Model::default();
    let first = base(&mut tree, &mut model, &[8, -5]);
    append(&mut tree, &mut model, 2, &[7; 10]);
    // 20 bytes are over twice the cap, so the buffer is cut into 8, 8 and 4.
    append(&mut tree, &mut model, 2, &[9; 10]);
    assert_eq!(tree.appended_leaves(), (3, 0));
    let second = tree.flush().unwrap();
    assert_snapshot_matches(&tree, second, &model, 4, "after the flush");
    assert_eq!(shape_of(&tree, second, 2), [8, -5, 8, 8, 4]);
    assert!(tree.same_prefix_at(first, second, rk(2), 13).unwrap());
    // The written leaves stay in memory, clean and unmarked.
    assert_eq!(tree.appended_leaves(), (0, 0));

    // One small append is a run of one leaf at the flush, cut and rebuilt there.
    let mut tree = self::tree(eager_tidy());
    let mut model = Model::default();
    let first = base(&mut tree, &mut model, &[8, 3]);
    append(&mut tree, &mut model, 2, b"z");
    let second = tree.flush().unwrap();
    assert_eq!(shape_of(&tree, second, 2), [8, 3, 1]);
    assert!(tree.same_prefix_at(first, second, rk(2), 11).unwrap());
}

/// An appended leaf that a failed partial flush puts back keeps its mark, so the
/// flush after still leaves the short hole before it.
#[test]
fn an_appended_leaf_put_back_by_a_failed_partial_flush_keeps_its_mark() {
    let mut config = eager_tidy();
    config.memory_budget = 32;
    let mut tree = tree(config);
    let mut model = Model::default();
    let first = base(&mut tree, &mut model, &[8, -5]);
    append(&mut tree, &mut model, 2, &[7; 12]);
    // The next edit's partial flush writes the appended leaf, as two pieces, and both
    // writes fail, so it goes back as one dirty leaf.
    tree.store().fail_writes_after(0);
    let result = tree.append(rk(2), &[9; 4]);
    tree.store().heal();
    let err = result.unwrap_err();
    assert!(is_injected(&err), "{err}");
    assert_matches(&tree, &model, 4, "after the failed partial flush");
    assert_eq!(tree.appended_leaves(), (1, 0));
    let second = tree.flush().unwrap();
    assert_snapshot_matches(&tree, second, &model, 4, "after the flush");
    assert_eq!(shape_of(&tree, second, 2), [8, -5, 8, 4]);
    assert!(tree.same_prefix_at(first, second, rk(2), 13).unwrap());
}

/// Distinct bytes for a fixture leaf.
fn leaf(key: u128, len: usize, seed: u64) -> Spec {
    Spec::Leaf(key, Rng::new(seed).bytes(len))
}

/// A tree of height 3 whose second-level split falls where record `left` ends and
/// record `right` begins:
///
/// ```text
/// root: [ A: [ [left left]  [left left] ],  B: [ [right right] [right 9] ] ]
/// ```
///
/// with record 0 in front of all of it.
fn boundary_fixture(left: u128, right: u128, budget: usize) -> (BTree<TestStore>, Model) {
    let spec = Spec::Branch(vec![
        Spec::Branch(vec![
            Spec::Branch(vec![leaf(0, 8, 1), leaf(left, 8, 2)]),
            Spec::Branch(vec![leaf(left, 8, 3), leaf(left, 8, 4)]),
        ]),
        Spec::Branch(vec![
            Spec::Branch(vec![leaf(right, 8, 5), leaf(right, 8, 6)]),
            Spec::Branch(vec![leaf(right, 8, 7), leaf(9, 8, 8)]),
        ]),
    ]);
    let mut store = TestStore::new();
    let root = build(&mut store, &spec);
    let mut config = BTreeConfig::new(8, 4);
    config.memory_budget = budget;
    let tree = open(store, root, config);
    tree.verify_at(tree.snapshot()).unwrap();
    let mut model = Model::default();
    for key in [0, left, right, 9] {
        let len = tree.record_len(rk(key)).unwrap();
        let bytes = tree.read(rk(key), 0, len).unwrap();
        model.records.insert(key, bytes);
    }
    (tree, model)
}

/// Where the record ends at a boundary between two children of the root, the end
/// walk goes into the next child and two levels down it, where the first entry of
/// the first child decides nothing: whether the record has bytes before the end comes
/// from the root. A wrong answer would make the splice step into a branch it had not
/// loaded. With a tiny budget, the branches the end walk kept are dropped before the
/// splice, so the splice loads only the path its flag names: a wrong flag panics for
/// a missing record too.
#[test]
fn an_end_at_a_boundary_two_levels_deep() {
    for budget in [1 << 20, 32] {
        // Record 2 ends where A does.
        let (mut tree, mut model) = boundary_fixture(2, 3, budget);
        let before = tree.snapshot();
        append(&mut tree, &mut model, 2, b"tail");
        tree.verify().unwrap();
        assert_matches(&tree, &model, 10, "after the append");
        let after = tree.flush().unwrap();
        assert_snapshot_matches(&tree, after, &model, 10, "after the flush");
        assert!(tree.same_prefix_at(before, after, rk(2), 24).unwrap());
        assert!(tree.same_record_at(before, after, rk(3)).unwrap());

        // A missing record 3, between records 2 and 4 at the same boundary.
        let (mut tree, mut model) = boundary_fixture(2, 4, budget);
        append(&mut tree, &mut model, 3, b"new");
        tree.verify().unwrap();
        assert_matches(&tree, &model, 10, "a missing record");
        let after = tree.flush().unwrap();
        assert_snapshot_matches(&tree, after, &model, 10, "a missing record, flushed");
        let bottom: Bottom = bottom_of(&tree, after, 3);
        assert_eq!(bottom.len(), 1);

        // And past every record.
        let (mut tree, mut model) = boundary_fixture(2, 4, budget);
        append(&mut tree, &mut model, 12, b"last");
        let after = tree.flush().unwrap();
        assert_snapshot_matches(&tree, after, &model, 13, "past every record");
    }
}

/// Large appends are applied in pieces, and partial flushes run between them, with
/// the base's leaves left as they were.
#[test]
fn a_large_append_under_a_tiny_budget() {
    let mut config = eager_tidy();
    config.memory_budget = 64;
    let mut tree = tree(config);
    let mut model = Model::default();
    let first = base(&mut tree, &mut model, &[8, 3, -7]);
    let bytes = Rng::new(32).bytes(300);
    append(&mut tree, &mut model, 2, &bytes);
    tree.verify().unwrap();
    assert_matches(&tree, &model, 4, "before the flush");
    let second = tree.flush().unwrap();
    assert_snapshot_matches(&tree, second, &model, 4, "after the flush");
    assert!(tree.same_prefix_at(first, second, rk(2), 18).unwrap());
    assert_eq!(&shape_of(&tree, second, 2)[..3], [8, 3, -7]);
}

// Compaction.

/// Record 2 built by appends committed one at a time, after `head` written whole: a
/// full first leaf or two, then many small leaves.
fn fragmented(
    tree: &mut BTree<TestStore>,
    model: &mut Model,
    head: &[i64],
    appends: usize,
    seed: u64,
) -> Snapshot {
    base(tree, model, head);
    let mut rng = Rng::new(seed);
    for _ in 0..appends {
        let n = 1 + rng.below(6) as usize;
        let bytes = rng.bytes(n);
        append(tree, model, 2, &bytes);
        tree.flush().unwrap();
    }
    tree.flush().unwrap()
}

/// Whether record 2 is packed: every leaf of each run between holes is full but the
/// run's last.
fn packed(tree: &BTree<TestStore>, at: Snapshot, cap: i64) -> bool {
    let shape = shape_of(tree, at, 2);
    shape
        .windows(2)
        .all(|w| w[0] < 0 || w[1] < 0 || w[0] == cap)
}

#[test]
fn a_compaction_packs_the_fragmented_tail_and_leaves_the_rest() {
    let mut tree = tree(BTreeConfig::new(8, 4));
    let mut model = Model::default();
    let before = fragmented(&mut tree, &mut model, &[8, 8], 40, 41);
    assert!(!packed(&tree, before, 8));
    let shape = shape_of(&tree, before, 2);
    let tail: HashSet<BlockKey> = bottom_of(&tree, before, 2)[2..]
        .iter()
        .filter_map(|&(block, _)| block)
        .collect();
    let leaves = all_leaves(&tree, before);
    tree.drop_clean_nodes();
    tree.store().clear_read_log();

    assert!(tree.compact(rk(2)).unwrap());
    // Only the leaves it writes again are read.
    for leaf in &leaves {
        assert!(
            tail.contains(leaf) || !tree.store().was_read(*leaf),
            "read a leaf it keeps"
        );
    }
    let after = tree.flush().unwrap();
    assert_snapshot_matches(&tree, after, &model, 4, "after the compaction");
    assert!(packed(&tree, after, 8), "{:?}", shape_of(&tree, after, 2));
    assert!(shape_of(&tree, after, 2).len() < shape.len());
    // The leading full leaves are the same blocks.
    assert!(tree.same_prefix_at(before, after, rk(2), 16).unwrap());
    // The other records are as they were.
    for key in [1, 3] {
        assert!(tree.same_record_at(before, after, rk(key)).unwrap());
    }

    // A second compaction finds nothing to do, and reads no leaf.
    tree.drop_clean_nodes();
    tree.store().clear_read_log();
    assert!(!tree.compact(rk(2)).unwrap());
    assert!(!tree.has_pending());
    assert!(
        all_leaves(&tree, after)
            .iter()
            .all(|l| !tree.store().was_read(*l))
    );
    // Nor does one of a record with no fragment, or a missing one.
    assert!(!tree.compact(rk(1)).unwrap());
    assert!(!tree.compact(rk(7)).unwrap());
    assert!(!tree.has_pending());
}

/// Holes of at least `small_hole_cutoff` stay holes and end a run. A shorter one next
/// to a rewritten run is written as zeros, the one just before the first fragment
/// included, which also takes in a short leaf before it.
#[test]
fn a_compaction_keeps_long_holes_and_fills_short_ones() {
    let cases: [(&[i64], Vec<i64>); 4] = [
        // A long hole ends a run, a short one inside a run becomes zeros.
        (&[8, 3, -20, 2, 4, -3, 5], vec![8, 3, -20, 8, 6]),
        // A short hole before the first fragment becomes zeros too.
        (&[8, -3, 3, 4], vec![8, 8, 2]),
        // And the short leaf before that hole is written again with it.
        (&[8, 5, -2, 3, 4], vec![8, 8, 6]),
        // Two runs, each packed.
        (&[2, 3, -9, 7, 7, 1], vec![5, -9, 8, 7]),
    ];
    for (i, (parts, want)) in cases.into_iter().enumerate() {
        let mut tree = tree(BTreeConfig::new(8, 4));
        let mut model = Model::default();
        let before = base(&mut tree, &mut model, parts);
        assert!(tree.compact(rk(2)).unwrap(), "case {i}");
        let after = tree.flush().unwrap();
        assert_snapshot_matches(&tree, after, &model, 4, &format!("case {i}"));
        assert_eq!(shape_of(&tree, after, 2), want, "case {i}");
        assert!(!tree.compact(rk(2)).unwrap(), "case {i}, again");
        assert!(!tree.same_record_at(before, after, rk(2)).unwrap());
    }
}

/// Leaves that straddle boundaries between bottom branches, and between their parents,
/// are packed as well: tidying alone would join dirty leaves only within one pool.
#[test]
fn a_compaction_packs_across_branch_boundaries_and_under_a_tiny_budget() {
    for budget in [1 << 20, 64] {
        let mut config = BTreeConfig::new(8, 4);
        config.memory_budget = budget;
        let mut tree = tree(config);
        let mut model = Model::default();
        let before = fragmented(&mut tree, &mut model, &[8], 120, 42);
        let height = |at: Snapshot| dump(tree.store(), at.root().unwrap()).level();
        assert!(height(before) >= 2, "budget {budget}");
        assert!(tree.compact(rk(2)).unwrap());
        tree.verify().unwrap();
        assert_matches(&tree, &model, 4, &format!("budget {budget}"));
        let after = tree.flush().unwrap();
        assert_snapshot_matches(&tree, after, &model, 4, &format!("budget {budget}"));
        assert!(packed(&tree, after, 8), "budget {budget}");
        assert!(!tree.compact(rk(2)).unwrap(), "budget {budget}, again");
    }
}

/// Pending edits, including a dirty leaf over the cap, are compacted with the rest,
/// and a read that fails at any point leaves the record's bytes as they were.
#[test]
fn a_compaction_of_pending_edits_and_a_read_failure_at_every_point() {
    let mut tree = tree(BTreeConfig::new(8, 4));
    let mut model = Model::default();
    let before = fragmented(&mut tree, &mut model, &[8], 30, 43);
    // A 12-byte dirty leaf in the middle of the record, then more small leaves.
    tree.write(rk(2), 8, &[5; 12]).unwrap();
    model.write(2, 8, &[5; 12]);
    let mut failures = 0;
    for n in 0.. {
        tree.drop_clean_nodes();
        tree.store().fail_reads_after(n);
        let result = tree.compact(rk(2));
        tree.store().heal();
        assert_matches(&tree, &model, 4, &format!("failure {n}"));
        match result {
            Ok(changed) => {
                assert!(changed);
                break;
            }
            Err(err) => {
                assert!(is_injected(&err), "{err}");
                failures += 1;
                tree.verify().unwrap();
            }
        }
    }
    assert!(failures > 2, "{failures} failures");
    let after = tree.flush().unwrap();
    assert_snapshot_matches(&tree, after, &model, 4, "after the compaction");
    assert!(packed(&tree, after, 8));
    assert!(tree.same_prefix_at(before, after, rk(2), 8).unwrap());
}

/// A dirty leaf over the cap, which the flush would cut into a full leaf and a short
/// one, is a fragment when a leaf follows it, though no stored leaf is short.
#[test]
fn a_dirty_leaf_over_the_cap_is_a_fragment() {
    let mut tree = tree(BTreeConfig::new(8, 4));
    let mut model = Model::default();
    base(&mut tree, &mut model, &[8, 8, 8]);
    tree.write(rk(2), 8, &[5; 12]).unwrap();
    model.write(2, 8, &[5; 12]);
    assert!(tree.compact(rk(2)).unwrap());
    let after = tree.flush().unwrap();
    assert_snapshot_matches(&tree, after, &model, 4, "after the compaction");
    assert_eq!(shape_of(&tree, after, 2), [8, 8, 8, 8, 4]);
}

/// Short leaves and short holes before the first fragment, in one bottom branch with
/// it or not, are rewritten with it, back to the record's start here: otherwise the
/// first piece would join the short leaf before it, the flush would then fill the short
/// hole before that leaf, and the leaf before that hole would be left short with a leaf
/// after it. Packed after the flush, not only in the working tree.
#[test]
fn short_leaves_and_holes_before_the_first_fragment_are_rewritten_with_it() {
    let leaf = |key: u128, len: usize, seed: u64| Spec::Leaf(key, Rng::new(seed).bytes(len));
    let spec = Spec::Branch(vec![
        Spec::Branch(vec![leaf(2, 3, 1), Spec::Hole(2, 2), leaf(2, 5, 2)]),
        Spec::Branch(vec![
            Spec::Hole(2, 2),
            leaf(2, 3, 3),
            leaf(2, 4, 4),
            leaf(3, 4, 5),
        ]),
    ]);
    let mut store = TestStore::new();
    let root = build(&mut store, &spec);
    let mut tree = open(store, root, BTreeConfig::new(8, 4));
    let before = tree.snapshot();
    tree.verify_at(before).unwrap();
    let bytes = tree.read(rk(2), 0, 19).unwrap();
    assert!(tree.compact(rk(2)).unwrap());
    let after = tree.flush().unwrap();
    assert_eq!(tree.read_at(after, rk(2), 0, 19).unwrap(), bytes);
    assert_eq!(shape_of(&tree, after, 2), [8, 8, 3]);
    assert!(!tree.compact(rk(2)).unwrap());
    assert!(tree.same_record_at(before, after, rk(3)).unwrap());
}

/// A hole of at least `small_hole_cutoff` split across two parents' bottom branches,
/// between two runs a compaction rewrites, stays a hole once flushed, though the flush
/// tidies each parent's branches apart and each piece is below the cutoff.
#[test]
fn a_long_hole_split_across_parents_stays_a_hole() {
    let leaf = |key: u128, len: usize, seed: u64| Spec::Leaf(key, Rng::new(seed).bytes(len));
    let spec = Spec::Branch(vec![
        Spec::Branch(vec![
            Spec::Branch(vec![leaf(1, 4, 1), leaf(2, 3, 2)]),
            Spec::Branch(vec![leaf(2, 4, 3), Spec::Hole(2, 5)]),
        ]),
        Spec::Branch(vec![
            Spec::Branch(vec![Spec::Hole(2, 5), leaf(2, 3, 4)]),
            Spec::Branch(vec![leaf(2, 4, 5), leaf(3, 4, 6)]),
        ]),
    ]);
    let mut store = TestStore::new();
    let root = build(&mut store, &spec);
    let mut tree = open(store, root, BTreeConfig::new(8, 4));
    tree.verify_at(tree.snapshot()).unwrap();
    let bytes = tree.read(rk(2), 0, 24).unwrap();
    assert!(tree.compact(rk(2)).unwrap());
    let after = tree.flush().unwrap();
    assert_eq!(tree.read_at(after, rk(2), 0, 24).unwrap(), bytes);
    assert_eq!(shape_of(&tree, after, 2), [7, -10, 7]);
    assert!(!tree.compact(rk(2)).unwrap());

    // And one just before the first fragment, where the rewrite starts.
    let spec = Spec::Branch(vec![
        Spec::Branch(vec![
            Spec::Branch(vec![leaf(1, 4, 1), leaf(2, 8, 2)]),
            Spec::Branch(vec![leaf(2, 8, 3), Spec::Hole(2, 5)]),
        ]),
        Spec::Branch(vec![
            Spec::Branch(vec![Spec::Hole(2, 5), leaf(2, 3, 4)]),
            Spec::Branch(vec![leaf(2, 4, 5), leaf(3, 4, 6)]),
        ]),
    ]);
    let mut store = TestStore::new();
    let root = build(&mut store, &spec);
    let mut tree = open(store, root, BTreeConfig::new(8, 4));
    let before = tree.snapshot();
    let bytes = tree.read(rk(2), 0, 33).unwrap();
    assert!(tree.compact(rk(2)).unwrap());
    let after = tree.flush().unwrap();
    assert_eq!(tree.read_at(after, rk(2), 0, 33).unwrap(), bytes);
    assert_eq!(shape_of(&tree, after, 2), [8, 8, -10, 7]);
    assert!(tree.same_prefix_at(before, after, rk(2), 16).unwrap());
    assert!(!tree.compact(rk(2)).unwrap());
}
