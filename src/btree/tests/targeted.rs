//! Targeted cases: the worked example, the flush examples, and each edit, hole and
//! error case on its own.

use crate::block_store::{BlockKey, BlockStore, MemoryBlockStore};
use crate::btree::node::{Child, Entry, encode_branch};
use crate::btree::{BTree, BTreeConfig, BTreeError, RecordKey};

use super::support::{
    Dump, Model, Spec, TestStore, assert_matches, assert_snapshot_matches, build, dump, open, rk,
    shape,
};

/// Distinct, never-zero bytes, so misplaced bytes and stray zeros show up.
fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(7).wrapping_add(seed) | 1)
        .collect()
}

fn leaf(key: u128, len: usize, seed: u8) -> Spec {
    Spec::Leaf(key, pattern(len, seed))
}

fn branch(children: Vec<Spec>) -> Spec {
    Spec::Branch(children)
}

/// A bottom branch of `count` full leaves of record `key`.
fn full_leaves(key: u128, count: usize, len: usize, seed: &mut u8) -> Spec {
    branch(
        (0..count)
            .map(|_| {
                *seed = seed.wrapping_add(13);
                leaf(key, len, *seed)
            })
            .collect(),
    )
}

/// The records a fixture holds.
fn model_of(spec: &Spec) -> Model {
    fn walk(spec: &Spec, model: &mut Model) {
        match spec {
            Spec::Leaf(key, bytes) => model.records.entry(*key).or_default().extend(bytes),
            Spec::Hole(key, size) => {
                let record = model.records.entry(*key).or_default();
                record.resize(record.len() + *size as usize, 0);
            }
            Spec::Branch(children) => children.iter().for_each(|c| walk(c, model)),
        }
    }
    let mut model = Model::default();
    walk(spec, &mut model);
    model
}

/// Builds a fixture and opens a tree over it with nothing in memory.
fn fixture(spec: &Spec, config: BTreeConfig) -> (BTree<TestStore>, Model) {
    let mut store = TestStore::new();
    let root = build(&mut store, spec);
    let tree = open(store, root, config);
    tree.verify_at(tree.snapshot()).unwrap();
    (tree, model_of(spec))
}

/// Checks the working tree against the model, flushes, and checks the new version.
fn check_and_flush(tree: &mut BTree<TestStore>, model: &Model, keys: u128) {
    tree.verify().unwrap();
    assert_matches(tree, model, keys, "before the flush");
    let snapshot = tree.flush().unwrap();
    assert_snapshot_matches(tree, snapshot, model, keys, "after the flush");
    tree.verify().unwrap();
}

fn root_dump(tree: &BTree<TestStore>) -> Dump {
    dump(tree.store(), tree.root().unwrap())
}

/// The block keys of the leaves under a dump, in order.
fn leaf_blocks(d: &Dump) -> Vec<BlockKey> {
    d.bottom()
        .into_iter()
        .filter(|b| matches!(b, Dump::Leaf { .. }))
        .map(Dump::block)
        .collect()
}

/// The worked example of the plan: record 10 spans two bottom branches.
fn worked_example() -> (Spec, BTreeConfig) {
    let spec = branch(vec![
        branch(vec![leaf(5, 500, 1), leaf(10, 4096, 2), leaf(10, 4096, 3)]),
        branch(vec![
            leaf(10, 1000, 4),
            leaf(20, 300, 5),
            leaf(30, 4096, 6),
            leaf(30, 1200, 7),
        ]),
    ]);
    (spec, BTreeConfig::new(4096, 4))
}

#[test]
fn worked_example_walks() {
    let (spec, config) = worked_example();
    let (tree, model) = fixture(&spec, config);
    let at = tree.snapshot();
    for (key, len) in [
        (5, 500),
        (10, 9192),
        (20, 300),
        (30, 5296),
        (0, 0),
        (7, 0),
        (15, 0),
        (40, 0),
    ] {
        assert_eq!(tree.record_len(rk(key)).unwrap(), len, "record {key}");
        assert_eq!(
            tree.record_len_at(at, rk(key)).unwrap(),
            len,
            "record {key}"
        );
    }
    assert_eq!(tree.total_len().unwrap(), 15288);
    assert_eq!(tree.total_len_at(at).unwrap(), 15288);
    // Bytes 308 to 408 of L4.
    assert_eq!(
        tree.read(rk(10), 8500, 100).unwrap(),
        pattern(1000, 4)[308..408]
    );
    // Across the boundary between the two bottom branches.
    let mut across = pattern(4096, 3)[4004..].to_vec();
    across.extend_from_slice(&pattern(1000, 4)[..708]);
    assert_eq!(tree.read(rk(10), 8100, 800).unwrap(), across);
    assert_eq!(tree.read_at(at, rk(10), 8100, 800).unwrap(), across);
    assert_matches(&tree, &model, 40, "worked example");
    // Reading keeps nothing in memory.
    assert_eq!(tree.memory_used(), 0);
}

#[test]
fn next_key_walks() {
    let (spec, config) = worked_example();
    let (mut tree, mut model) = fixture(&spec, config);
    let at = tree.snapshot();
    let next = |tree: &BTree<TestStore>, after: Option<u128>| {
        tree.next_key_after(after.map(rk))
            .unwrap()
            .map(RecordKey::as_u128)
    };
    // Record 10 spans both bottom branches: the next after it is in the second.
    for (after, want) in [
        (None, Some(5)),
        (Some(0), Some(5)),
        (Some(5), Some(10)),
        (Some(7), Some(10)),
        (Some(10), Some(20)),
        (Some(20), Some(30)),
        (Some(30), None),
        (Some(u128::MAX), None),
    ] {
        assert_eq!(next(&tree, after), want, "after {after:?}");
    }
    // One walk: the root and one bottom branch, and nothing kept.
    let reads = tree.store().read_count();
    assert_eq!(next(&tree, Some(10)), Some(20));
    assert_eq!(tree.store().read_count() - reads, 2);
    assert_eq!(tree.memory_used(), 0);

    // Pending changes count: record 20 gone, and a record made of a hole alone.
    tree.replace(rk(20), 0, 300, &[]).unwrap();
    model.replace(20, 0, 300, &[]);
    tree.shift(rk(25), 0, 100).unwrap();
    model.shift(25, 0, 100);
    assert_eq!(next(&tree, Some(10)), Some(25));
    assert_eq!(next(&tree, Some(25)), Some(30));
    assert_matches(&tree, &model, 40, "after the edits");
    // The version before them still has record 20.
    let before = tree.next_key_after_at(at, Some(rk(10))).unwrap();
    assert_eq!(before, Some(rk(20)));
    check_and_flush(&mut tree, &model, 40);

    // An empty tree has no keys.
    let empty = BTree::with_config(TestStore::new(), BTreeConfig::new(16, 4)).unwrap();
    assert_eq!(empty.next_key_after(None).unwrap(), None);
    assert_eq!(
        empty.next_key_after_at(empty.snapshot(), None).unwrap(),
        None
    );
}

#[test]
fn walks_over_holes() {
    let spec = branch(vec![
        branch(vec![leaf(1, 10, 1), Spec::Hole(1, 1000), leaf(1, 5, 2)]),
        branch(vec![leaf(2, 3, 3), Spec::Hole(2, 7), leaf(3, 16, 4)]),
    ]);
    let (tree, model) = fixture(&spec, BTreeConfig::new(16, 4));
    assert_eq!(tree.record_len(rk(1)).unwrap(), 1015);
    let mut want = pattern(10, 1)[5..].to_vec();
    want.extend_from_slice(&[0; 15]);
    assert_eq!(tree.read(rk(1), 5, 20).unwrap(), want);
    let mut two = pattern(3, 3);
    two.extend_from_slice(&[0; 7]);
    assert_eq!(tree.read(rk(2), 0, 10).unwrap(), two);
    assert_matches(&tree, &model, 4, "holes");
}

#[test]
fn verify_at_rejects_broken_trees() {
    let config = BTreeConfig::new(8, 4);
    let broken = [
        // Two holes of one record side by side.
        branch(vec![leaf(1, 8, 1), Spec::Hole(1, 3), Spec::Hole(1, 4)]),
        // A leaf over the leaf cap.
        branch(vec![leaf(1, 9, 1)]),
        // A branch below MIN.
        branch(vec![
            branch(vec![leaf(1, 8, 1), leaf(1, 8, 2)]),
            branch(vec![leaf(1, 8, 3)]),
        ]),
        // A branch above MAX.
        branch(vec![
            branch((0..5).map(|n| leaf(1, 8, n)).collect()),
            branch(vec![leaf(1, 8, 1), leaf(1, 8, 2)]),
        ]),
        // A root over the root cap.
        branch((0..5).map(|n| leaf(1, 8, n)).collect()),
        // Keys out of order.
        branch(vec![leaf(2, 8, 1), leaf(1, 8, 2)]),
        // A level root with one child.
        branch(vec![branch(vec![leaf(1, 8, 1), leaf(1, 8, 2)])]),
        // Leaves at different depths.
        branch(vec![
            branch(vec![leaf(1, 8, 1), leaf(1, 8, 2)]),
            leaf(1, 8, 3),
        ]),
    ];
    for (n, spec) in broken.iter().enumerate() {
        let mut store = TestStore::new();
        let root = build(&mut store, spec);
        let tree = open(store, root, config.clone());
        assert!(
            matches!(tree.verify_at(tree.snapshot()), Err(BTreeError::Corrupt(_))),
            "case {n}"
        );
    }

    // An entry whose size does not match its child.
    let mut store = TestStore::new();
    let leaf_block = store.write(&[1; 8]).unwrap();
    let wrong = [Entry::stored(leaf_block, 7, 1)];
    let root = store.write(&encode_branch(0, &wrong)).unwrap();
    let tree = open(store, root, config);
    assert!(matches!(
        tree.verify_at(tree.snapshot()),
        Err(BTreeError::Corrupt(_))
    ));
    assert!(matches!(
        tree.read(rk(1), 0, 7),
        Err(BTreeError::Corrupt(_))
    ));
}

#[test]
fn inserts_at_the_start_middle_and_end_and_into_a_full_leaf() {
    let (spec, config) = worked_example();
    let (mut tree, mut model) = fixture(&spec, config);
    let ops: [(u128, u64, usize); 6] = [
        (10, 0, 50),      // start of a record that follows another
        (10, 4500, 20),   // middle of a full leaf
        (10, 9262, 30),   // end of the record
        (5, 0, 7),        // start of the tree
        (30, 5296, 9000), // end of the tree, over two leaves
        (20, 150, 1),     // middle of a small leaf
    ];
    for (n, (key, offset, len)) in ops.into_iter().enumerate() {
        let bytes = pattern(len, 100 + n as u8);
        tree.write(rk(key), offset, &bytes).unwrap();
        model.write(key, offset, &bytes);
        tree.verify().unwrap();
        assert_matches(&tree, &model, 40, &format!("insert {n}"));
    }
    check_and_flush(&mut tree, &model, 40);
}

#[test]
fn repeated_appends_pack_leaves() {
    for flush_every in [0, 7] {
        let mut tree = BTree::with_config(TestStore::new(), BTreeConfig::new(8, 4)).unwrap();
        let mut model = Model::default();
        for n in 0..200u64 {
            let bytes = pattern(1 + (n % 5) as usize, n as u8);
            let len = model.len(1);
            tree.write(rk(1), len, &bytes).unwrap();
            model.write(1, len, &bytes);
            if flush_every > 0 && n % flush_every == 0 {
                tree.flush().unwrap();
            }
        }
        check_and_flush(&mut tree, &model, 2);
        let sizes: Vec<i64> = shape(tree.store(), tree.root())
            .iter()
            .map(|s| s.1)
            .collect();
        let (last, rest) = sizes.split_last().unwrap();
        assert!(rest.iter().all(|&s| s == 8), "{sizes:?}");
        assert!((1..=8).contains(last));
    }
}

#[test]
fn records_with_adjacent_keys_stay_apart() {
    let mut tree = BTree::with_config(TestStore::new(), BTreeConfig::new(8, 4)).unwrap();
    let mut model = Model::default();
    for n in 0..120u64 {
        let key = (n % 3) as u128 + 1;
        let bytes = pattern(1 + (n % 11) as usize, n as u8);
        // Alternate between the start and the end of each record, which are next to
        // the end and start of its neighbours.
        let offset = if n % 2 == 0 { 0 } else { model.len(key) };
        tree.write(rk(key), offset, &bytes).unwrap();
        model.write(key, offset, &bytes);
        if n % 10 == 9 {
            tree.flush().unwrap();
        }
    }
    check_and_flush(&mut tree, &model, 5);
    for (key, len) in shape(tree.store(), tree.root()) {
        assert!((1..=3).contains(&key) && len > 0);
    }
}

#[test]
fn one_write_far_larger_than_a_bottom_branch() {
    let mut tree = BTree::with_config(TestStore::new(), BTreeConfig::new(8, 4)).unwrap();
    let mut model = Model::default();
    let big = pattern(1000, 9);
    tree.write(rk(1), 0, &big).unwrap();
    model.write(1, 0, &big);
    tree.verify().unwrap();
    check_and_flush(&mut tree, &model, 2);
    assert!(root_dump(&tree).level() >= 3);
    // And into the middle of the record.
    let more = pattern(700, 3);
    tree.write(rk(1), 333, &more).unwrap();
    model.write(1, 333, &more);
    check_and_flush(&mut tree, &model, 2);
}

#[test]
fn reads_of_pending_and_stored_bytes() {
    let (spec, config) = worked_example();
    let (mut tree, mut model) = fixture(&spec, config);
    let bytes = pattern(100, 50);
    tree.replace(rk(10), 8200, 100, &bytes).unwrap();
    model.replace(10, 8200, 100, &bytes);
    // Pending only, stored only, and a range covering both.
    for (offset, length) in [(8200, 100), (4000, 100), (8000, 400), (0, 9192)] {
        let want = &model.get(10)[offset as usize..(offset + length) as usize];
        assert_eq!(tree.read(rk(10), offset, length).unwrap(), want);
    }
    // The flushed version does not see the change.
    let before = tree.read_at(tree.snapshot(), rk(10), 8200, 100).unwrap();
    assert_eq!(before, pattern(1000, 4)[8..108]);
    check_and_flush(&mut tree, &model, 40);
}

#[test]
fn replace_within_and_across_leaves_and_branches() {
    // (offset, length, new length) in record 10 of the worked example.
    let cases = [
        (100, 50, 50),     // equal length inside one leaf
        (4000, 200, 200),  // equal length across two leaves
        (8000, 500, 500),  // equal length across two bottom branches
        (4000, 200, 700),  // longer, across two leaves
        (8000, 500, 20),   // shorter, across two bottom branches
        (8000, 500, 6000), // longer, across two bottom branches
    ];
    for (n, (offset, length, new)) in cases.into_iter().enumerate() {
        let (spec, config) = worked_example();
        let (mut tree, mut model) = fixture(&spec, config);
        let bytes = pattern(new, n as u8);
        tree.replace(rk(10), offset, length, &bytes).unwrap();
        model.replace(10, offset, length, &bytes);
        check_and_flush(&mut tree, &model, 40);
    }
}

#[test]
fn replacing_a_whole_record_with_nothing_removes_it() {
    let (spec, config) = worked_example();
    let (mut tree, mut model) = fixture(&spec, config);
    tree.replace(rk(10), 0, 9192, &[]).unwrap();
    model.replace(10, 0, 9192, &[]);
    assert_eq!(tree.record_len(rk(10)).unwrap(), 0);
    check_and_flush(&mut tree, &model, 40);
    assert!(
        shape(tree.store(), tree.root())
            .iter()
            .all(|&(key, _)| key != 10)
    );
    // Writing at 0 creates it again.
    tree.write(rk(10), 0, b"back").unwrap();
    model.write(10, 0, b"back");
    check_and_flush(&mut tree, &model, 40);
}

#[test]
fn write_and_shift_are_forms_of_replace() {
    let (spec, config) = worked_example();
    let bytes = pattern(300, 1);
    let (mut a, _) = fixture(&spec, config.clone());
    let (mut b, _) = fixture(&spec, config.clone());
    a.write(rk(10), 5000, &bytes).unwrap();
    b.replace(rk(10), 5000, 0, &bytes).unwrap();
    a.shift(rk(30), 3000, -2500).unwrap();
    b.replace(rk(30), 500, 2500, &[]).unwrap();
    let (sa, sb) = (a.flush().unwrap(), b.flush().unwrap());
    assert_eq!(shape(a.store(), sa.root), shape(b.store(), sb.root));
    for key in [5, 10, 20, 30] {
        let len = a.record_len(rk(key)).unwrap();
        assert_eq!(
            a.read(rk(key), 0, len).unwrap(),
            b.read(rk(key), 0, len).unwrap()
        );
    }
}

/// Record 1: four levels of three, 108 full leaves of 8 bytes.
fn deep_tree() -> (Spec, BTreeConfig) {
    let mut seed = 0;
    let spec = branch(
        (0..4)
            .map(|_| {
                branch(
                    (0..3)
                        .map(|_| branch((0..3).map(|_| full_leaves(1, 3, 8, &mut seed)).collect()))
                        .collect(),
                )
            })
            .collect(),
    );
    (spec, BTreeConfig::new(8, 4))
}

#[test]
fn backward_shifts_remove_parts_leaves_branches_and_records() {
    // (offset, amount) in record 1 of the deep tree, 864 bytes.
    let cases = [
        (12, -3),    // part of a leaf
        (40, -16),   // whole leaves
        (300, -216), // whole bottom branches and more
        (864, -864), // the whole record
    ];
    for (offset, amount) in cases {
        let (spec, config) = deep_tree();
        let (mut tree, mut model) = fixture(&spec, config);
        tree.shift(rk(1), offset, amount).unwrap();
        model.shift(1, offset, amount);
        check_and_flush(&mut tree, &model, 2);
    }
}

/// Calls `visit` with the range of every node under `d`, which starts at `start`.
fn ranges(d: &Dump, start: u64, visit: &mut impl FnMut(&Dump, u64, u64)) -> u64 {
    let end = match d {
        Dump::Branch { children, .. } => {
            let mut at = start;
            for child in children {
                at = ranges(child, at, visit);
            }
            at
        }
        Dump::Leaf { len, .. } | Dump::Hole { len, .. } => start + len,
    };
    visit(d, start, end);
    end
}

#[test]
fn a_removal_never_reads_what_it_drops() {
    let (spec, config) = deep_tree();
    let (mut tree, mut model) = fixture(&spec, config);
    let before = root_dump(&tree);
    tree.store().clear_read_log();
    tree.shift(rk(1), 840, -820).unwrap();
    model.shift(1, 840, -820);
    check_and_flush(&mut tree, &model, 2);
    let mut dropped = 0;
    ranges(&before, 0, &mut |d, start, end| {
        if start >= 20 && end <= 840 && !matches!(d, Dump::Hole { .. }) {
            dropped += 1;
            assert!(
                !tree.store().was_read(d.block()),
                "read a dropped node at {start}..{end}"
            );
        }
    });
    assert!(dropped > 100);
}

#[test]
fn flush_example_removal_across_branches() {
    let mut seed = 0;
    let mut b = || full_leaves(7, 2, 8, &mut seed);
    let spec = branch(vec![
        branch(vec![b(), b()]),
        branch(vec![b(), b(), b()]),
        branch(vec![b(), b()]),
    ]);
    let (mut tree, mut model) = fixture(&spec, BTreeConfig::new(8, 4));
    let before = root_dump(&tree);
    let bottoms = before.branches_at(0);
    tree.store().clear_read_log();
    tree.shift(rk(7), 100, -64).unwrap();
    model.shift(7, 100, -64);
    let writes = tree.store().writes();
    check_and_flush(&mut tree, &model, 8);
    assert_eq!(
        tree.store().writes() - writes,
        3,
        "the joined leaf, B37 and the root"
    );
    for dropped in &bottoms[3..6] {
        assert!(!tree.store().was_read(dropped.block()));
    }
    let after = root_dump(&tree);
    assert_eq!(after.level(), 1);
    assert_eq!(tree.total_len().unwrap(), 48);
    let children = after.children();
    assert_eq!(children.len(), 3);
    assert_eq!(children[0].block(), bottoms[0].block());
    assert_eq!(children[1].block(), bottoms[1].block());
    // B37: one full leaf joined from the two trimmed ones, then B7's untouched leaf.
    let b37 = &children[2];
    assert_eq!(leaf_blocks(b37)[1], leaf_blocks(bottoms[6])[1]);
    assert!(matches!(b37.children()[0], Dump::Leaf { len: 8, .. }));
}

#[test]
fn flush_example_carried_up_through_two_levels() {
    let mut seed = 0;
    let mut b = || full_leaves(7, 2, 8, &mut seed);
    let mut p = || branch(vec![b(), b()]);
    let spec = branch(vec![branch(vec![p(), p()]), branch(vec![p(), p()])]);
    let (mut tree, mut model) = fixture(&spec, BTreeConfig::new(8, 4));
    let before = root_dump(&tree);
    tree.shift(rk(7), 64, -56).unwrap();
    model.shift(7, 64, -56);
    let writes = tree.store().writes();
    check_and_flush(&mut tree, &model, 8);
    assert_eq!(tree.store().writes() - writes, 3, "B15, P13 and the root");
    let after = root_dump(&tree);
    assert_eq!(after.level(), 2, "one level shorter");
    // The root is G1 and G2 joined: P13 and P4.
    let (old_p, old_b) = (before.branches_at(1), before.branches_at(0));
    assert_eq!(after.children().len(), 2);
    assert_eq!(after.children()[1].block(), old_p[3].block());
    let p13 = &after.children()[0];
    assert_eq!(p13.children().len(), 2);
    assert_eq!(p13.children()[1].block(), old_b[5].block());
    // B15: B1's remaining leaf and B5's two leaves, all untouched.
    let b15 = &p13.children()[0];
    let mut want = vec![leaf_blocks(old_b[0])[0]];
    want.extend(leaf_blocks(old_b[4]));
    assert_eq!(leaf_blocks(b15), want);
}

#[test]
fn flush_example_pool_between_max_and_two_min() {
    // Default branch caps: MAX 102, MIN 68, root cap 136. Small leaves keep it quick.
    let config = BTreeConfig::new(8, 102);
    let mut seed = 0;
    let n = branch((0..69).map(|_| full_leaves(1, 102, 8, &mut seed)).collect());
    let m = branch((0..68).map(|_| full_leaves(1, 90, 8, &mut seed)).collect());
    let spec = branch(vec![n, m]);
    let (mut tree, mut model) = fixture(&spec, config);
    let before = root_dump(&tree);
    // Leave A with 80 leaves and B with 40: remove from A's leaf 80 to B's leaf 62.
    let (from, to) = (80 * 8, 68 * 816 + 62 * 8);
    tree.shift(rk(1), to, -((to - from) as i64)).unwrap();
    model.shift(1, to, -((to - from) as i64));
    let writes = tree.store().writes();
    check_and_flush(&mut tree, &model, 2);
    assert_eq!(
        tree.store().writes() - writes,
        4,
        "three new bottom branches and the root"
    );
    let after = root_dump(&tree);
    assert_eq!(after.level(), 1);
    let children = after.children();
    assert_eq!(children.len(), 70);
    for child in &children[..3] {
        assert_eq!(child.children().len(), 70);
    }
    let old_m = &before.children()[1];
    for (new, old) in children[3..].iter().zip(&old_m.children()[1..]) {
        assert_eq!(new.block(), old.block());
    }
}

/// Record 1 in two bottom branches of three 16-byte leaves, with leaf 2 replaced by
/// one of `third` bytes.
fn six_leaves(third: usize) -> (Spec, BTreeConfig) {
    let spec = branch(vec![
        branch(vec![leaf(1, 16, 1), leaf(1, 16, 2), leaf(1, third, 3)]),
        branch(vec![leaf(1, 16, 4), leaf(1, 16, 5), leaf(1, 16, 6)]),
    ]);
    (spec, BTreeConfig::new(16, 4))
}

#[test]
fn trimming_a_leaf_above_the_merge_threshold_rewrites_only_it() {
    let (spec, config) = six_leaves(16);
    let (mut tree, mut model) = fixture(&spec, config);
    let before = leaf_blocks(&root_dump(&tree));
    tree.shift(rk(1), 32, -6).unwrap();
    model.shift(1, 32, -6);
    let writes = tree.store().writes();
    check_and_flush(&mut tree, &model, 2);
    assert_eq!(
        tree.store().writes() - writes,
        3,
        "the leaf, its branch and the root"
    );
    let after = leaf_blocks(&root_dump(&tree));
    assert_eq!(after.len(), 6);
    for i in [0, 2, 3, 4, 5] {
        assert_eq!(after[i], before[i], "leaf {i} kept its block");
    }
    assert_ne!(after[1], before[1]);
}

#[test]
fn trimming_a_leaf_below_the_merge_threshold() {
    // A neighbour it fits into: 3 + 10 bytes.
    let (spec, config) = six_leaves(10);
    let (mut tree, mut model) = fixture(&spec, config);
    tree.shift(rk(1), 32, -13).unwrap();
    model.shift(1, 32, -13);
    check_and_flush(&mut tree, &model, 2);
    let sizes: Vec<i64> = shape(tree.store(), tree.root())
        .iter()
        .map(|s| s.1)
        .collect();
    assert_eq!(sizes, [16, 13, 16, 16, 16]);

    // No neighbour it fits into: it stays small.
    let (spec, config) = six_leaves(16);
    let (mut tree, mut model) = fixture(&spec, config);
    tree.shift(rk(1), 32, -13).unwrap();
    model.shift(1, 32, -13);
    check_and_flush(&mut tree, &model, 2);
    let sizes: Vec<i64> = shape(tree.store(), tree.root())
        .iter()
        .map(|s| s.1)
        .collect();
    assert_eq!(sizes, [16, 3, 16, 16, 16, 16]);
}

/// Record 1 in two bottom branches of two 8-byte leaves.
fn four_leaves() -> (Spec, BTreeConfig) {
    let spec = branch(vec![
        branch(vec![leaf(1, 8, 1), leaf(1, 8, 2)]),
        branch(vec![leaf(1, 8, 3), leaf(1, 8, 4)]),
    ]);
    (spec, BTreeConfig::new(8, 4))
}

#[test]
fn a_forward_shift_at_a_leaf_boundary_writes_no_leaf() {
    let (spec, config) = four_leaves();
    let (mut tree, mut model) = fixture(&spec, config);
    let before = leaf_blocks(&root_dump(&tree));
    tree.shift(rk(1), 8, 3).unwrap();
    model.shift(1, 8, 3);
    let writes = tree.store().writes();
    check_and_flush(&mut tree, &model, 2);
    assert_eq!(
        tree.store().writes() - writes,
        2,
        "a bottom branch and the root"
    );
    assert_eq!(leaf_blocks(&root_dump(&tree)), before);
    assert_eq!(shape(tree.store(), tree.root())[1], (1, -3));
    let mut want = pattern(8, 1)[6..].to_vec();
    want.extend_from_slice(&[0, 0, 0]);
    want.extend_from_slice(&pattern(8, 2)[..2]);
    assert_eq!(tree.read(rk(1), 6, 7).unwrap(), want);
}

#[test]
fn a_forward_shift_inside_a_leaf() {
    // Shorter than the cutoff: stored as zero bytes.
    let (spec, config) = four_leaves();
    let (mut tree, mut model) = fixture(&spec, config);
    tree.shift(rk(1), 4, 3).unwrap();
    model.shift(1, 4, 3);
    check_and_flush(&mut tree, &model, 2);
    let s = shape(tree.store(), tree.root());
    assert!(s.iter().all(|&(_, len)| len > 0), "{s:?}");

    // Longer: two leaves with a hole between.
    let (spec, config) = four_leaves();
    let (mut tree, mut model) = fixture(&spec, config);
    tree.shift(rk(1), 4, 20).unwrap();
    model.shift(1, 4, 20);
    check_and_flush(&mut tree, &model, 2);
    assert_eq!(
        &shape(tree.store(), tree.root())[..3],
        &[(1, 4), (1, -20), (1, 4)]
    );
}

#[test]
fn forward_shifts_side_by_side_make_one_hole() {
    let (spec, config) = four_leaves();
    let (mut tree, mut model) = fixture(&spec, config);
    for (offset, amount) in [(8, 20), (28, 30), (8, 5)] {
        tree.shift(rk(1), offset, amount).unwrap();
        model.shift(1, offset, amount);
    }
    check_and_flush(&mut tree, &model, 2);
    let holes: Vec<i64> = shape(tree.store(), tree.root())
        .iter()
        .filter(|s| s.1 < 0)
        .map(|s| s.1)
        .collect();
    assert_eq!(holes, [-55]);
}

#[test]
fn writes_and_replaces_into_a_hole() {
    let spec = branch(vec![Spec::Hole(1, 100)]);
    let (mut tree, mut model) = fixture(&spec, BTreeConfig::new(8, 4));
    tree.write(rk(1), 50, b"abcd").unwrap();
    model.write(1, 50, b"abcd");
    tree.replace(rk(1), 10, 5, b"vwxyz").unwrap();
    model.replace(1, 10, 5, b"vwxyz");
    check_and_flush(&mut tree, &model, 2);
    assert_eq!(
        shape(tree.store(), tree.root()),
        [(1, -10), (1, 5), (1, -35), (1, 4), (1, -50)]
    );
}

#[test]
fn backward_shifts_over_holes() {
    let spec = branch(vec![leaf(1, 8, 1), Spec::Hole(1, 20), leaf(1, 8, 2)]);
    let (mut tree, mut model) = fixture(&spec, BTreeConfig::new(8, 4));
    // Part of the hole, then all of it.
    for (offset, amount) in [(18, -5), (23, -15)] {
        tree.shift(rk(1), offset, amount).unwrap();
        model.shift(1, offset, amount);
        check_and_flush(&mut tree, &model, 2);
    }
    assert_eq!(shape(tree.store(), tree.root()), [(1, 8), (1, 8)]);
}

#[test]
fn a_terabyte_hole() {
    let mut tree = BTree::with_config(TestStore::new(), BTreeConfig::new(8, 4)).unwrap();
    let tera = 1u64 << 40;
    tree.shift(rk(1), 0, tera as i64).unwrap();
    tree.write(rk(1), tera / 2, b"abc").unwrap();
    tree.write(rk(1), 0, b"<").unwrap();
    tree.write(rk(1), tera + 4, b">").unwrap();
    tree.verify().unwrap();
    let at = tree.flush().unwrap();
    tree.verify_at(at).unwrap();
    assert_eq!(tree.record_len(rk(1)).unwrap(), tera + 5);
    assert_eq!(tree.read(rk(1), tera / 2 - 1, 6).unwrap(), b"\0\0abc\0");
    assert_eq!(tree.read_at(at, rk(1), 0, 3).unwrap(), b"<\0\0");
    assert_eq!(tree.read(rk(1), tera + 3, 2).unwrap(), b"\0>");
    assert_eq!(shape(tree.store(), tree.root()).len(), 5);
}

#[test]
fn growth_to_two_to_the_63_is_too_large() {
    let mut tree = BTree::with_config(TestStore::new(), BTreeConfig::new(8, 4)).unwrap();
    tree.shift(rk(1), 0, i64::MAX).unwrap();
    assert_eq!(tree.shift(rk(2), 0, 1), Err(BTreeError::TooLarge));
    assert_eq!(tree.write(rk(1), 0, b"x"), Err(BTreeError::TooLarge));
    assert_eq!(tree.replace(rk(1), 0, 1, b"xy"), Err(BTreeError::TooLarge));
    tree.replace(rk(1), 0, 1, b"y").unwrap();
    tree.verify().unwrap();
    let at = tree.flush().unwrap();
    tree.verify_at(at).unwrap();
    assert_eq!(tree.total_len().unwrap(), i64::MAX as u64);
    assert_eq!(tree.read(rk(1), 0, 2).unwrap(), b"y\0");
    assert_eq!(tree.read(rk(1), i64::MAX as u64 - 2, 2).unwrap(), b"\0\0");
}

#[test]
fn reading_a_huge_hole_reports_too_large_instead_of_aborting() {
    let mut tree = BTree::with_config(TestStore::new(), BTreeConfig::new(8, 4)).unwrap();
    tree.shift(rk(1), 0, i64::MAX).unwrap();
    assert_eq!(
        tree.read(rk(1), 0, i64::MAX as u64),
        Err(BTreeError::TooLarge)
    );
}

/// The block key of the first stored leaf of the working tree's root, a bottom branch.
fn first_stored_leaf(tree: &BTree<TestStore>) -> Option<BlockKey> {
    match &tree.root {
        Some(Child::Branch(root)) => match root.entries[0].child {
            Child::Stored(block) => Some(block),
            _ => None,
        },
        _ => None,
    }
}

#[test]
fn a_leaf_written_early_and_then_edited() {
    let mut config = BTreeConfig::new(8, 4);
    config.memory_budget = 64;
    let mut tree = BTree::with_config(TestStore::new(), config).unwrap();
    let mut model = Model::default();
    // Applied in pieces of a quarter of the budget, and the last piece starts over
    // the budget, so the leaves before it are written first.
    let bytes = pattern(40, 1);
    tree.write(rk(1), 0, &bytes).unwrap();
    model.write(1, 0, &bytes);
    assert!(tree.store().writes() >= 4);
    let early = first_stored_leaf(&tree).expect("the first leaf was written early");
    tree.write(rk(1), 3, b"zz").unwrap();
    model.write(1, 3, b"zz");
    check_and_flush(&mut tree, &model, 3);
    assert!(tree.store().contains(early), "the early block is not freed");
    let mut reachable = std::collections::HashSet::new();
    root_dump(&tree).blocks(&mut reachable);
    assert!(!reachable.contains(&early));
    assert_eq!(tree.store().frees(), 0);
}

#[test]
fn discard_returns_to_the_last_flush() {
    let (spec, config) = worked_example();
    let (mut tree, model) = fixture(&spec, config);
    tree.write(rk(10), 5, b"xyz").unwrap();
    tree.shift(rk(30), 100, -50).unwrap();
    tree.shift(rk(1), 0, 9).unwrap();
    assert!(tree.has_pending());
    tree.discard();
    assert!(!tree.has_pending());
    assert_eq!(tree.memory_used(), 0);
    assert_matches(&tree, &model, 40, "after discard");

    // After a partial flush as well.
    let mut config = BTreeConfig::new(8, 4);
    config.memory_budget = 64;
    let mut tree = BTree::with_config(TestStore::new(), config).unwrap();
    let mut model = Model::default();
    tree.write(rk(1), 0, &pattern(30, 1)).unwrap();
    model.write(1, 0, &pattern(30, 1));
    tree.flush().unwrap();
    let flushed = model.clone();
    let writes = tree.store().writes();
    for n in 0..20u64 {
        tree.write(rk(1), n, &pattern(9, n as u8)).unwrap();
    }
    assert!(tree.store().writes() > writes, "partial flushes ran");
    tree.discard();
    assert_matches(&tree, &flushed, 2, "after discard");
    tree.verify().unwrap();
}

#[test]
fn the_tree_grows_and_shrinks_by_levels() {
    let mut tree = BTree::with_config(TestStore::new(), BTreeConfig::new(8, 4)).unwrap();
    let mut model = Model::default();
    let mut levels = Vec::new();
    while levels.last() != Some(&3) {
        let len = model.len(1);
        tree.write(rk(1), len, &pattern(8, len as u8)).unwrap();
        model.write(1, len, &pattern(8, len as u8));
        tree.flush().unwrap();
        levels.push(root_dump(&tree).level());
    }
    assert!(levels.windows(2).all(|w| w[1] == w[0] || w[1] == w[0] + 1));
    let mut levels = Vec::new();
    while model.len(1) > 0 {
        let len = model.len(1);
        let n = len.min(16);
        tree.shift(rk(1), len, -(n as i64)).unwrap();
        model.shift(1, len, -(n as i64));
        let at = tree.flush().unwrap();
        assert_snapshot_matches(&tree, at, &model, 2, "shrinking");
        levels.push(tree.root().map(|r| dump(tree.store(), r).level()));
    }
    assert_eq!(levels.last(), Some(&None));
    assert!(levels.contains(&Some(0)));
    assert!(levels.windows(2).all(|w| w[1] <= w[0]));
}

#[test]
fn a_root_split_at_root_max_plus_one() {
    for (branch_cap, want) in [(4usize, vec![3, 2]), (102, vec![69, 68])] {
        let config = BTreeConfig::new(8, branch_cap);
        let count = config.max_root_entries;
        let spec = branch((0..count).map(|n| leaf(1, 8, n as u8)).collect());
        let (mut tree, mut model) = fixture(&spec, config.clone());
        let len = model.len(1);
        tree.write(rk(1), len, &pattern(8, 0)).unwrap();
        model.write(1, len, &pattern(8, 0));
        check_and_flush(&mut tree, &model, 2);
        let after = root_dump(&tree);
        assert_eq!(after.level(), 1);
        let counts: Vec<usize> = after
            .children()
            .iter()
            .map(|c| c.children().len())
            .collect();
        assert_eq!(counts, want);
        assert!(counts.iter().all(|&c| c >= config.min_branch_entries()));
    }
}

#[test]
fn each_rejected_config() {
    let good = BTreeConfig::new(8, 4);
    assert!(BTree::with_config(TestStore::new(), good.clone()).is_ok());
    let cases = [
        // No room for a byte.
        BTreeConfig {
            max_leaf_size: 0,
            leaf_merge_threshold: 0,
            ..good.clone()
        },
        // A merge threshold above the leaf cap.
        BTreeConfig {
            leaf_merge_threshold: 9,
            ..good.clone()
        },
        // A branch cap below 4.
        BTreeConfig::new(8, 3),
        // A root cap below 2 * MIN, and one too large for the count field.
        BTreeConfig {
            max_root_entries: 3,
            ..good.clone()
        },
        BTreeConfig {
            max_root_entries: 65536,
            ..good.clone()
        },
        // A budget below four leaves, and a leaf cap whose four leaves overflow.
        BTreeConfig {
            memory_budget: 31,
            ..good.clone()
        },
        BTreeConfig::new(usize::MAX, 4),
        // A small-hole cutoff above the budget, which would put that many zero bytes
        // in memory at a flush.
        BTreeConfig {
            small_hole_cutoff: good.memory_budget + 1,
            ..good.clone()
        },
    ];
    for config in cases {
        assert!(
            matches!(
                BTree::with_config(TestStore::new(), config.clone()),
                Err(BTreeError::InvalidConfig(_))
            ),
            "{config:?}"
        );
        assert!(matches!(
            BTree::open(TestStore::new(), None, config),
            Err(BTreeError::InvalidConfig(_))
        ));
    }
    // The tuning settings have no limits beyond these.
    let tuned = BTreeConfig {
        small_hole_cutoff: good.memory_budget,
        leaf_merge_threshold: 8,
        ..good
    };
    assert!(BTree::with_config(TestStore::new(), tuned).is_ok());
}

#[test]
fn each_out_of_bounds_error() {
    let (spec, config) = worked_example();
    let (mut tree, model) = fixture(&spec, config);
    let oob = |key: u128, offset, length, record_len| BTreeError::OutOfBounds {
        key: RecordKey::from_u128(key),
        offset,
        length,
        record_len,
    };
    assert_eq!(tree.write(rk(20), 301, b"x"), Err(oob(20, 301, 0, 300)));
    assert_eq!(tree.write(rk(21), 1, b"x"), Err(oob(21, 1, 0, 0)));
    assert_eq!(
        tree.replace(rk(20), 200, 101, b""),
        Err(oob(20, 200, 101, 300))
    );
    assert_eq!(
        tree.replace(rk(20), 1, u64::MAX, b""),
        Err(oob(20, 1, u64::MAX, 300))
    );
    assert_eq!(tree.shift(rk(20), 3, -4), Err(oob(20, 3, 4, 300)));
    assert_eq!(tree.shift(rk(20), 301, 4), Err(oob(20, 301, 0, 300)));
    assert_eq!(tree.shift(rk(20), 301, -1), Err(oob(20, 301, 1, 300)));
    assert_eq!(tree.read(rk(20), 299, 2), Err(oob(20, 299, 2, 300)));
    assert_eq!(tree.read(rk(21), 0, 1), Err(oob(21, 0, 1, 0)));
    assert_eq!(
        tree.read_at(tree.snapshot(), rk(20), 301, 0),
        Err(oob(20, 301, 0, 300))
    );
    assert!(!tree.has_pending());
    assert_matches(&tree, &model, 40, "after errors");
}

#[test]
fn zero_length_calls_do_nothing() {
    let (spec, config) = worked_example();
    let (mut tree, _) = fixture(&spec, config);
    let (writes, at) = (tree.store().writes(), tree.snapshot());
    tree.write(rk(20), 300, b"").unwrap();
    tree.replace(rk(20), 10, 0, b"").unwrap();
    tree.shift(rk(20), 300, 0).unwrap();
    assert_eq!(tree.read(rk(20), 300, 0).unwrap(), b"");
    assert_eq!(tree.read(rk(99), 0, 0).unwrap(), b"");
    assert!(!tree.has_pending());
    assert_eq!(tree.flush().unwrap(), at);
    assert_eq!(tree.store().writes(), writes);
    // The offset is still checked.
    assert!(tree.write(rk(20), 301, b"").is_err());
    assert!(tree.shift(rk(20), 301, 0).is_err());
}

#[test]
fn edits_below_the_budget_write_nothing() {
    let (spec, config) = deep_tree();
    let (mut tree, _) = fixture(&spec, config);
    let writes = tree.store().writes();
    tree.write(rk(1), 100, &pattern(50, 1)).unwrap();
    tree.replace(rk(1), 300, 40, b"abc").unwrap();
    tree.shift(rk(1), 500, -100).unwrap();
    tree.shift(rk(1), 600, 77).unwrap();
    assert_eq!(tree.store().writes(), writes);
}

#[test]
fn many_edits_to_one_leaf_write_one_leaf_and_one_branch_per_level() {
    let (spec, config) = deep_tree();
    let (mut tree, mut model) = fixture(&spec, config);
    let writes = tree.store().writes();
    for n in 0..50u64 {
        let bytes = pattern(3, n as u8);
        tree.replace(rk(1), 401 + n % 5, 3, &bytes).unwrap();
        model.replace(1, 401 + n % 5, 3, &bytes);
    }
    check_and_flush(&mut tree, &model, 2);
    assert_eq!(tree.store().writes() - writes, 1 + 4);
}

#[test]
fn snapshots_survive_later_flushes_and_reopening() {
    let config = BTreeConfig::new(8, 4);
    let mut tree = BTree::with_config(TestStore::new(), config.clone()).unwrap();
    let mut model = Model::default();
    let mut versions = Vec::new();
    for n in 0..12u64 {
        let key = (n % 3) as u128;
        let len = model.len(key);
        tree.write(rk(key), len / 2, &pattern(13, n as u8)).unwrap();
        model.write(key, len / 2, &pattern(13, n as u8));
        if n % 3 == 2 {
            tree.shift(rk(key), len / 3, -((len / 4) as i64)).unwrap();
            model.shift(key, len / 3, -((len / 4) as i64));
        }
        versions.push((tree.flush().unwrap(), model.clone()));
    }
    for (at, model) in &versions {
        assert_snapshot_matches(&tree, *at, model, 3, "later");
    }
    let (old, old_model) = versions[4].clone();
    let store = tree.into_store();
    let reopened = BTree::open(store, old.root, config).unwrap();
    assert_eq!(reopened.snapshot(), old);
    assert_matches(&reopened, &old_model, 3, "reopened");
}

#[test]
fn the_default_config_with_a_memory_store() {
    let mut tree = BTree::new(MemoryBlockStore::new());
    let data = pattern(100_000, 3);
    tree.write(rk(1), 0, &data).unwrap();
    tree.write(rk(0), 0, b"first").unwrap();
    tree.write(rk(2), 0, b"last").unwrap();
    assert_eq!(tree.read(rk(1), 0, 100_000).unwrap(), data);
    let at = tree.flush().unwrap();
    tree.verify_at(at).unwrap();
    tree.verify().unwrap();
    assert_eq!(tree.total_len().unwrap(), 100_009);
    tree.shift(rk(1), 50_000, -40_000).unwrap();
    assert_eq!(
        tree.read(rk(1), 9_998, 4).unwrap(),
        [&data[9_998..10_000], &data[50_000..50_002]].concat()
    );
    tree.flush().unwrap();
    assert_eq!(tree.read_at(at, rk(1), 0, 100_000).unwrap(), data);
}

#[test]
fn editing_the_same_place_twice_reads_nothing_the_second_time() {
    // Record 1 starts the deep tree. Record 30 of the worked example starts in its
    // second bottom branch.
    let cases = [
        (deep_tree(), 1, [401, 700]),
        (worked_example(), 30, [10, 5000]),
    ];
    for ((spec, config), key, offsets) in cases {
        let (mut tree, mut model) = fixture(&spec, config);
        for round in 0..2u8 {
            let reads = tree.store().read_count();
            for offset in offsets {
                let bytes = pattern(3, round);
                tree.replace(rk(key), offset, 3, &bytes).unwrap();
                model.replace(key, offset, 3, &bytes);
            }
            let read = tree.store().read_count() - reads;
            if round == 0 {
                assert!(read > 0);
            } else {
                assert_eq!(read, 0, "record {key}: the second edits read {read} blocks");
            }
        }
        check_and_flush(&mut tree, &model, 40);
    }
}

#[test]
fn the_verifiers_check_key_order_across_sibling_branches() {
    let l = |key: u128| leaf(key, 8, key as u8);
    // Keys 5 and 10, then 7 and 30: record 7 sits after record 10.
    let bottom = branch(vec![branch(vec![l(5), l(10)]), branch(vec![l(7), l(30)])]);
    // Two levels up: the second child of the root starts at key 5, below 10. Its own
    // entries' keys, 20 and 22, are in order.
    let deeper = branch(vec![
        branch(vec![branch(vec![l(1), l(2)]), branch(vec![l(3), l(10)])]),
        branch(vec![branch(vec![l(5), l(20)]), branch(vec![l(21), l(22)])]),
    ]);
    for (n, spec) in [bottom, deeper].iter().enumerate() {
        let mut store = TestStore::new();
        let root = build(&mut store, spec);
        let mut tree = open(store, root, BTreeConfig::new(8, 4));
        let corrupt = |r: Result<(), BTreeError>| matches!(r, Err(BTreeError::Corrupt(_)));
        assert!(
            corrupt(tree.verify_at(tree.snapshot())),
            "case {n}: verify_at"
        );
        assert!(
            corrupt(tree.verify()),
            "case {n}: verify with a stored root"
        );
        // An edit's walks load the root and keep it.
        tree.write(rk(0), 0, b"").unwrap();
        assert!(tree.memory_used() > 0);
        assert!(
            corrupt(tree.verify()),
            "case {n}: verify with the root in memory"
        );
    }
}
