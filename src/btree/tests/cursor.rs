//! The read cursor: a scan reads each branch and leaf once, a move climbs only as high
//! as it must, a cursor on the working tree finds its place again after an edit, a
//! failed read leaves it usable, and holes are found without reading a leaf. Every check
//! of the model test also reads each record through a cursor (`assert_cursor_matches`).

use std::collections::{HashMap, HashSet};

use crate::block_store::BlockKey;
use crate::btree::{BTree, BTreeConfig, BTreeError, Cursor};

use super::support::{
    Dump, Model, Rng, Spec, TestStore, assert_cursor_matches, assert_holes, assert_walks, build,
    dump, expected_next, is_injected, open, rk, spans_of,
};

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(11).wrapping_add(seed) | 1)
        .collect()
}

fn leaf(key: u128, seed: u8) -> Spec {
    Spec::Leaf(key, pattern(8, seed))
}

fn branch(children: Vec<Spec>) -> Spec {
    Spec::Branch(children)
}

/// Record 1 over three bottom branches, the last shared with record 2, under two
/// branches, so that the ways to its start and to its end part at the root:
/// `[[B1, B2], [B3, B4]]`. Record 1 is 16 bytes in B1, 24 in B2 and 16 in B3.
fn spread() -> Spec {
    branch(vec![
        branch(vec![
            branch(vec![leaf(0, 1), leaf(1, 2), leaf(1, 3)]),
            branch(vec![leaf(1, 4), leaf(1, 5), leaf(1, 6)]),
        ]),
        branch(vec![
            branch(vec![leaf(1, 7), leaf(1, 8), leaf(2, 9)]),
            branch(vec![leaf(2, 10), leaf(3, 11), leaf(3, 12)]),
        ]),
    ])
}

/// Four levels of branches of three entries over 81 leaves of 8 bytes, records 1 to 9
/// of ten leaves each (the last of one), so records cross branches at every level.
fn deep() -> Spec {
    fn level(height: u8, n: &mut u8) -> Spec {
        branch(
            (0..3)
                .map(|_| {
                    if height > 0 {
                        return level(height - 1, n);
                    }
                    *n += 1;
                    leaf(u128::from(*n - 1) / 10 + 1, *n)
                })
                .collect(),
        )
    }
    level(3, &mut 0)
}

fn model_of(spec: &Spec, model: &mut Model) {
    match spec {
        Spec::Leaf(key, bytes) => model.records.entry(*key).or_default().extend(bytes),
        Spec::Hole(key, size) => {
            let record = model.records.entry(*key).or_default();
            record.resize(record.len() + *size as usize, 0);
        }
        Spec::Branch(children) => children.iter().for_each(|c| model_of(c, model)),
    }
}

/// A tree opened on `spec` with nothing in memory and its read log empty, its model, and
/// its stored shape.
fn cold(spec: &Spec) -> (BTree<TestStore>, Model, Dump) {
    let mut store = TestStore::new();
    let root = build(&mut store, spec);
    let shape = dump(&store, root);
    let tree = open(store, root, BTreeConfig::new(8, 4));
    tree.verify_at(tree.snapshot()).unwrap();
    let mut model = Model::default();
    model_of(spec, &mut model);
    tree.store().clear_read_log();
    (tree, model, shape)
}

/// Reads record `key` whole through a new cursor, in pieces of `piece` bytes.
fn scan(tree: &BTree<TestStore>, key: u128, piece: usize) -> Vec<u8> {
    let mut cursor = tree.cursor(rk(key)).unwrap();
    let mut out = Vec::new();
    let mut buf = vec![0; piece];
    loop {
        let n = cursor.read(tree, out.len() as u64, &mut buf).unwrap();
        if n == 0 {
            return out;
        }
        out.extend_from_slice(&buf[..n]);
    }
}

/// The leaves of record `key`, and the branches with some of it beneath them.
fn blocks_of(shape: &Dump, key: u128) -> (HashSet<BlockKey>, HashSet<BlockKey>) {
    fn walk(d: &Dump, key: u128, out: &mut (HashSet<BlockKey>, HashSet<BlockKey>)) -> bool {
        match d {
            Dump::Leaf { key: k, block, .. } => {
                if *k == key {
                    out.0.insert(*block);
                }
                *k == key
            }
            Dump::Hole { key: k, .. } => *k == key,
            Dump::Branch {
                block, children, ..
            } => {
                let mut holds = false;
                for child in children {
                    holds |= walk(child, key, out);
                }
                if holds {
                    out.1.insert(*block);
                }
                holds
            }
        }
    }
    let mut out = (HashSet::new(), HashSet::new());
    walk(shape, key, &mut out);
    out
}

/// The blocks read since the log was cleared, checking that none was read twice.
fn read_once(tree: &BTree<TestStore>) -> HashSet<BlockKey> {
    let mut seen = HashMap::new();
    for block in tree.store().read_log() {
        *seen.entry(block).or_insert(0) += 1;
    }
    let twice: Vec<_> = seen.iter().filter(|(_, n)| **n > 1).collect();
    assert!(twice.is_empty(), "blocks read more than once: {twice:?}");
    seen.into_keys().collect()
}

#[test]
fn a_scan_reads_each_branch_and_leaf_once() {
    let (tree, model, shape) = cold(&spread());
    let (leaves, branches) = blocks_of(&shape, 1);
    assert_eq!((leaves.len(), branches.len()), (7, 6));
    // In pieces of 3 bytes, so that each leaf is read by several calls. The ways to the
    // record's start and its end part at the root, and the scan reaches the end through
    // the branches the walk to the end read: so exactly the record's blocks, once each.
    assert_eq!(scan(&tree, 1, 3), model.get(1));
    assert_eq!(read_once(&tree), &leaves | &branches);

    for key in 1..=9 {
        let (tree, model, shape) = cold(&deep());
        let (leaves, branches) = blocks_of(&shape, key);
        assert_eq!(scan(&tree, key, 5), model.get(key), "record {key}");
        let read = read_once(&tree);
        assert!(
            read.is_superset(&leaves),
            "record {key}: a leaf was not read"
        );
        assert!(
            read.is_superset(&branches),
            "record {key}: a branch was not read"
        );
        // The walk to the end goes down into the subtree after the record along its
        // first branches, to find whether it begins with the record's tail. No other
        // block is read.
        let others = read.len() - leaves.len() - branches.len();
        let all_leaves: HashSet<BlockKey> = shape
            .bottom()
            .into_iter()
            .filter_map(|d| match d {
                Dump::Leaf { block, .. } => Some(*block),
                _ => None,
            })
            .collect();
        assert!(
            read.iter()
                .all(|b| leaves.contains(b) || !all_leaves.contains(b)),
            "record {key}: another record's leaf was read"
        );
        assert!(
            others <= 3,
            "record {key}: {others} branches beyond the record's"
        );
    }
}

/// The bounds walk goes down once, and parts only where the ways to a record's start and
/// end part, so `record_len` reads each branch over the record's ends once, and `read`
/// takes one more walk for the bytes.
#[test]
fn record_len_and_read_walk_once_to_the_bounds() {
    for (key, len, reads) in [
        // Under B1 alone: the root, the branch over B1, and B1.
        (0, 8, 3),
        // Over B3 and B4: the root and the branch over them, then each of the two.
        (2, 16, 4),
        // From B1 to B3: the root, then each way down two levels.
        (1, 56, 5),
        // Missing, above every key: the root alone.
        (9, 0, 1),
    ] {
        let (tree, model, _) = cold(&spread());
        let before = tree.store().read_count();
        assert_eq!(tree.record_len(rk(key)).unwrap(), len, "record {key}");
        assert_eq!(tree.store().read_count() - before, reads, "record {key}");
        assert_eq!(tree.memory_used(), 0, "record {key}: a read kept something");
        // A read of the first byte: the same walk, then one more from the root, which
        // a call reads once, down to the byte's leaf.
        if len > 0 {
            let before = tree.store().read_count();
            assert_eq!(tree.read(rk(key), 0, 1).unwrap(), model.get(key)[..1]);
            let read = tree.store().read_count() - before;
            assert_eq!(read, reads + 3, "record {key}: a read of its first byte");
        }
    }
}

#[test]
fn a_move_climbs_only_as_high_as_it_must() {
    let (tree, model, _) = cold(&spread());
    let want = model.get(1);
    let before = tree.store().read_count();
    let mut cursor = tree.cursor(rk(1)).unwrap();
    // Making the cursor reads the root, both branches under it, B1 on the way to the
    // record's start and B3 on the way to its end.
    assert_eq!(tree.store().read_count() - before, 5);
    let mut buf = [0; 1];
    for (offset, reads) in [
        // B1's second leaf.
        (0, 1),
        // B2 and its first leaf: the cursor climbs one level.
        (16, 2),
        // B1 again, which the cursor left for B2, and its third leaf.
        (8, 2),
        // The same leaf.
        (9, 0),
        // B3's first leaf: the walk to the end kept the branches over it.
        (40, 1),
        // The first branch under the root, B2 and its first leaf, all left before.
        (17, 3),
        // The second branch under the root, B3 and its second leaf, left just now.
        (55, 3),
    ] {
        let before = tree.store().read_count();
        assert_eq!(cursor.read(&tree, offset, &mut buf).unwrap(), 1);
        assert_eq!(buf[0], want[offset as usize], "offset {offset}");
        let read = tree.store().read_count() - before;
        assert_eq!(read, reads, "offset {offset}");
    }
}

#[test]
fn a_cursor_finds_its_place_again_after_an_edit() {
    let (mut tree, mut model, _) = cold(&spread());
    let original = model.clone();
    let first = tree.snapshot();
    let mut cursor = tree.cursor(rk(2)).unwrap();
    let mut old = tree.cursor_at(first, rk(2)).unwrap();
    let mut buf = [0; 16];
    assert_eq!(cursor.read(&tree, 0, &mut buf[..8]).unwrap(), 8);
    assert_eq!(&buf[..8], &model.get(2)[..8]);

    // An edit elsewhere changes the tree's state, but nothing on the cursor's way: it
    // finds its place again with the branches and the leaf it holds, reading nothing.
    // (It walks to the record's start again, so a branch it had left would be read.)
    tree.write(rk(0), 0, b"zz").unwrap();
    model.write(0, 0, b"zz");
    let reads = tree.store().read_count();
    assert_eq!(cursor.read(&tree, 0, &mut buf[..8]).unwrap(), 8);
    assert_eq!(&buf[..8], &model.get(2)[..8]);
    assert_eq!(tree.store().read_count(), reads, "the cursor read again");

    // Edits that move the record and change it.
    tree.write(rk(1), 56, b"abc").unwrap();
    model.write(1, 56, b"abc");
    tree.replace(rk(2), 4, 2, b"XYZ").unwrap();
    model.replace(2, 4, 2, b"XYZ");
    let want = model.get(2).to_vec();
    let mut got = vec![0; want.len() + 4];
    assert_eq!(cursor.read(&tree, 0, &mut got).unwrap(), want.len());
    assert_eq!(&got[..want.len()], want);
    assert_eq!(cursor.len(), want.len() as u64);

    // A flush, more edits, a discard and a reopen: the cursor sees each. Here the
    // cursor would find a stale path wrong anyway; the model test's kept cursors are
    // what need the flush to take a new state, and
    // `a_cursor_made_on_an_empty_tree_sees_a_root_reopened_under_it` the reopen.
    tree.flush().unwrap();
    assert_eq!(cursor.read(&tree, 2, &mut buf[..5]).unwrap(), 5);
    assert_eq!(&buf[..5], &want[2..7]);
    tree.shift(rk(2), 0, 3).unwrap();
    assert_eq!(cursor.read(&tree, 0, &mut buf[..4]).unwrap(), 4);
    assert_eq!(&buf[..4], &[0, 0, 0, want[0]]);
    assert_eq!(cursor.next_data(&tree, 0).unwrap(), Some(3));
    tree.discard();
    assert_eq!(cursor.read(&tree, 0, &mut buf[..4]).unwrap(), 4);
    assert_eq!(&buf[..4], &want[..4]);
    tree.reopen(first.root());
    assert_eq!(cursor.read(&tree, 0, &mut buf).unwrap(), 16);
    assert_eq!(&buf[..], original.get(2));
    assert_eq!(cursor.len(), 16);

    // A cursor on a flushed version reads that version, whatever the tree has done.
    assert_eq!(old.read(&tree, 0, &mut buf).unwrap(), 16);
    assert_eq!(&buf[..], original.get(2));
    assert_cursor_matches(&tree, Some(first), &original, 4, "the first version");
}

#[test]
fn a_cursor_reads_pending_changes_and_holes_in_memory() {
    let (mut tree, mut model, _) = cold(&spread());
    tree.write(rk(1), 20, &pattern(30, 40)).unwrap();
    model.write(1, 20, &pattern(30, 40));
    tree.shift(rk(1), 3, 25).unwrap();
    model.shift(1, 3, 25);
    tree.replace(rk(2), 0, 16, &[]).unwrap();
    model.replace(2, 0, 16, &[]);
    tree.shift(rk(5), 0, 9).unwrap();
    model.shift(5, 0, 9);
    tree.write(rk(5), 9, b"tail").unwrap();
    model.write(5, 9, b"tail");
    assert_cursor_matches(&tree, None, &model, 7, "pending");
    let snapshot = tree.flush().unwrap();
    assert_cursor_matches(&tree, None, &model, 7, "flushed");
    assert_cursor_matches(&tree, Some(snapshot), &model, 7, "the flushed version");
}

/// A cursor made on an empty tree has no path to compare with what the tree holds, so
/// only the tree's new state after `reopen` tells it to look again.
#[test]
fn a_cursor_made_on_an_empty_tree_sees_a_root_reopened_under_it() {
    let (mut tree, model, _) = cold(&spread());
    let root = tree.root();
    tree.reopen(None);
    let mut cursor = tree.cursor(rk(2)).unwrap();
    assert_eq!(cursor.len(), 0);
    tree.reopen(root);
    let mut buf = [0; 17];
    assert_eq!(cursor.read(&tree, 0, &mut buf).unwrap(), 16);
    assert_eq!(&buf[..16], model.get(2));
    assert_eq!(cursor.next_hole(&tree, 0).unwrap(), Some(16));
    // And back: a record removed and the removal thrown away.
    tree.replace(rk(2), 0, 16, &[]).unwrap();
    assert_eq!(cursor.read(&tree, 0, &mut buf).unwrap(), 0);
    tree.discard();
    assert_eq!(cursor.read(&tree, 0, &mut buf).unwrap(), 16);
}

/// A read whose store fails after some bytes returns those bytes, and the failure comes
/// at the next call; once the store is healed, the read goes on from there.
#[test]
fn a_read_that_fails_part_way_returns_what_it_read() {
    let (tree, model, _) = cold(&spread());
    let want = model.get(1);
    let mut cursor = tree.cursor(rk(1)).unwrap();
    // The cursor is at B1, so its first leaf is the one read that succeeds.
    tree.store().fail_reads_after(1);
    let mut buf = [0; 56];
    assert_eq!(cursor.read(&tree, 0, &mut buf).unwrap(), 8);
    assert_eq!(&buf[..8], &want[..8]);
    let err = cursor.read(&tree, 8, &mut buf).unwrap_err();
    assert!(is_injected(&err), "{err}");
    tree.store().heal();
    assert_eq!(cursor.read(&tree, 8, &mut buf).unwrap(), 48);
    assert_eq!(&buf[..48], &want[8..]);
}

/// An edit's walks keep in memory the record's ends and the place edited, so a read
/// beside the edit, after the cursor finds its place again, reads nothing from the store.
#[test]
fn a_read_beside_an_edit_reads_nothing_new() {
    let (mut tree, mut model, _) = cold(&spread());
    let mut cursor = tree.cursor(rk(1)).unwrap();
    let mut buf = [0; 2];
    assert_eq!(cursor.read(&tree, 20, &mut buf).unwrap(), 2);
    tree.replace(rk(1), 20, 2, b"xy").unwrap();
    model.replace(1, 20, 2, b"xy");
    let reads = tree.store().read_count();
    // The edited leaf, B2's first, holds offsets 16 to 24.
    for offset in [18, 20, 22] {
        assert_eq!(cursor.read(&tree, offset, &mut buf).unwrap(), 2);
        let at = offset as usize;
        assert_eq!(&buf[..], &model.get(1)[at..at + 2], "offset {offset}");
    }
    assert_eq!(
        tree.store().read_count(),
        reads,
        "a read beside the edit read the store"
    );
}

#[test]
fn a_failed_read_leaves_the_cursor_usable() {
    let (tree, model, _) = cold(&spread());
    let want = model.get(1).to_vec();
    let before = tree.store().read_count();
    scan(&tree, 1, 7);
    let clean = tree.store().read_count() - before;
    for n in 0..clean + 2 {
        // Every read from the nth on fails, until the store is healed.
        let (tree, _, _) = cold(&spread());
        tree.store().fail_reads_after(n);
        let mut failed = false;
        let mut cursor = match tree.cursor(rk(1)) {
            Ok(cursor) => cursor,
            Err(err) => {
                assert!(is_injected(&err), "n {n}: {err}");
                failed = true;
                tree.store().heal();
                tree.cursor(rk(1)).unwrap()
            }
        };
        let mut got = Vec::new();
        let mut buf = [0; 7];
        loop {
            match cursor.read(&tree, got.len() as u64, &mut buf) {
                Ok(0) => break,
                Ok(k) => got.extend_from_slice(&buf[..k]),
                Err(err) => {
                    assert!(is_injected(&err), "n {n}: {err}");
                    failed = true;
                    tree.store().heal();
                }
            }
        }
        assert_eq!(got, want, "n {n}");
        assert_eq!(failed, n < clean, "n {n}");
        // A search for holes that fails on the way back to the start.
        tree.store().fail_reads_after(1);
        let result = cursor.next_hole(&tree, 0);
        assert!(result.as_ref().is_err_and(is_injected), "n {n}: {result:?}");
        tree.store().heal();
        assert_eq!(cursor.next_hole(&tree, 0).unwrap(), Some(want.len() as u64));
        assert_eq!(cursor.next_data(&tree, 0).unwrap(), Some(0));
    }
}

#[test]
fn a_missing_record_reads_nothing() {
    let (mut tree, _, _) = cold(&spread());
    let empty = BTree::with_config(TestStore::new(), BTreeConfig::new(8, 4)).unwrap();
    // Records 0 and 2 removed, so that 0 is below every record and 2 between two.
    tree.replace(rk(0), 0, 8, &[]).unwrap();
    tree.replace(rk(2), 0, 16, &[]).unwrap();
    let mut cursors = Vec::new();
    for key in [0, 2, 7, u128::MAX] {
        cursors.push((&tree, tree.cursor(rk(key)).unwrap()));
    }
    for key in [7, u128::MAX] {
        cursors.push((&tree, tree.cursor_at(tree.snapshot(), rk(key)).unwrap()));
    }
    cursors.push((&empty, empty.cursor(rk(1)).unwrap()));
    cursors.push((&empty, empty.cursor_at(empty.snapshot(), rk(1)).unwrap()));
    let mut buf = [0; 4];
    for (tree, mut cursor) in cursors {
        let key = cursor.key();
        assert_eq!(cursor.len(), 0, "{key}");
        assert!(cursor.is_empty());
        assert_eq!(cursor.read(tree, 0, &mut buf).unwrap(), 0, "{key}");
        assert_eq!(cursor.next_data(tree, 0).unwrap(), None, "{key}");
        assert_eq!(cursor.next_hole(tree, 0).unwrap(), None, "{key}");
    }
    let mut cursor = tree.cursor(rk(3)).unwrap();
    assert_eq!(cursor.read(&tree, 0, &mut buf).unwrap(), 4);
    assert_eq!(buf[..], pattern(8, 11)[..4]);
}

/// Record 1: 8 bytes, a hole of 5, 3 bytes, a hole of 20, 8 bytes and a hole of 2, then a
/// hole of 6 beside it in the next bottom branch. Record 2 ends in a hole.
fn holes() -> Spec {
    branch(vec![
        branch(vec![
            Spec::Leaf(1, pattern(8, 1)),
            Spec::Hole(1, 5),
            Spec::Leaf(1, pattern(3, 2)),
        ]),
        branch(vec![
            Spec::Hole(1, 20),
            Spec::Leaf(1, pattern(8, 3)),
            Spec::Hole(1, 2),
        ]),
        branch(vec![
            Spec::Hole(1, 6),
            Spec::Leaf(2, pattern(8, 4)),
            Spec::Hole(2, 3),
        ]),
    ])
}

#[test]
fn holes_are_found_from_every_offset_without_reading_a_leaf() {
    let (tree, model, shape) = cold(&holes());
    let leaves: HashSet<BlockKey> = shape
        .bottom()
        .into_iter()
        .filter_map(|d| match d {
            Dump::Leaf { block, .. } => Some(*block),
            _ => None,
        })
        .collect();
    for key in [1u128, 2] {
        let spans = spans_of(&tree, None, key);
        let len = model.len(key);
        let mut cursor = tree.cursor(rk(key)).unwrap();
        // Every offset, forward and then back.
        for from in (0..=len + 1).chain((0..=len + 1).rev()) {
            for hole in [false, true] {
                let got = if hole {
                    cursor.next_hole(&tree, from)
                } else {
                    cursor.next_data(&tree, from)
                }
                .unwrap();
                let want = expected_next(&spans, from, hole);
                assert_eq!(got, want, "record {key} from {from}, hole {hole}");
            }
        }
        assert_holes(&tree, &mut cursor, &spans, &format!("record {key}"));
    }
    let log = tree.store().read_log();
    assert!(log.iter().all(|b| !leaves.contains(b)), "a leaf was read");

    // The neighbouring holes in two bottom branches are one hole to a search.
    let mut cursor = tree.cursor(rk(1)).unwrap();
    assert_eq!(cursor.len(), 52);
    assert_eq!(cursor.next_data(&tree, 44).unwrap(), None);
    assert_eq!(cursor.next_hole(&tree, 36).unwrap(), Some(44));
    assert_eq!(cursor.next_hole(&tree, 0).unwrap(), Some(8));
    assert_eq!(cursor.next_data(&tree, 8).unwrap(), Some(13));
    assert_eq!(cursor.next_hole(&tree, 13).unwrap(), Some(16));
    assert_eq!(cursor.next_data(&tree, 16).unwrap(), Some(36));
    // Holes read as zeros.
    let mut buf = [1; 20];
    assert_eq!(cursor.read(&tree, 16, &mut buf).unwrap(), 20);
    assert_eq!(buf, [0; 20]);
    // Record 2's last bytes are a hole.
    let mut cursor = tree.cursor(rk(2)).unwrap();
    assert_eq!(cursor.next_hole(&tree, 10).unwrap(), Some(10));
    assert_eq!(cursor.next_data(&tree, 8).unwrap(), None);
    assert_eq!(cursor.next_hole(&tree, 11).unwrap(), None);
}

/// Every block of a stored tree.
fn all_blocks(shape: &Dump) -> HashSet<BlockKey> {
    let mut out = HashSet::new();
    shape.blocks(&mut out);
    out
}

/// The record the cursor is on, read in pieces of 5 bytes.
fn whole(tree: &BTree<TestStore>, cursor: &mut Cursor) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0; 5];
    loop {
        let n = cursor.read(tree, out.len() as u64, &mut buf).unwrap();
        if n == 0 {
            return out;
        }
        out.extend_from_slice(&buf[..n]);
    }
}

#[test]
fn a_walk_through_every_record_reads_each_block_once() {
    for spec in [spread(), deep(), holes()] {
        let (tree, model, shape) = cold(&spec);
        let mut cursor = tree.cursor_from(rk(0)).unwrap().unwrap();
        for (i, (&key, want)) in model.records.iter().enumerate() {
            assert!(i == 0 || cursor.next_record(&tree).unwrap());
            assert_eq!(cursor.key(), rk(key));
            assert_eq!(&whole(&tree, &mut cursor), want, "record {key}");
        }
        assert!(!cursor.next_record(&tree).unwrap());
        assert_eq!(read_once(&tree), all_blocks(&shape));
    }
}

/// Moving on without reading a record passes over its leaves, and its branches but those
/// on the ways to its ends.
#[test]
fn a_walk_that_reads_no_record_reads_no_leaf() {
    let (tree, model, shape) = cold(&deep());
    let mut cursor = tree.cursor_from(rk(0)).unwrap().unwrap();
    let mut keys = vec![cursor.key().as_u128()];
    while cursor.next_record(&tree).unwrap() {
        keys.push(cursor.key().as_u128());
    }
    assert!(keys.iter().eq(model.records.keys()));
    let leaves: HashSet<BlockKey> = (shape.bottom().into_iter()).map(Dump::block).collect();
    let read = read_once(&tree);
    assert!(read.is_disjoint(&leaves), "a leaf was read");
    assert!(read.len() <= 27 + 9 + 3 + 1);
}

#[test]
fn a_cursor_from_a_key_is_one_walk() {
    for from in [0, 1, 2, 3, 5, 9] {
        let (tree, _, _) = cold(&deep());
        let found = tree.cursor_from(rk(from)).unwrap().unwrap();
        let reads = read_once(&tree).len();
        let (tree, _, _) = cold(&deep());
        let made = tree.cursor(found.key()).unwrap();
        assert_eq!((made.key(), made.len()), (found.key(), found.len()));
        assert_eq!(read_once(&tree).len(), reads, "from {from}");
    }
    // Above every key: the root alone.
    let (tree, _, _) = cold(&deep());
    assert!(tree.cursor_from(rk(10)).unwrap().is_none());
    assert_eq!(read_once(&tree).len(), 1);
    let empty = BTree::with_config(TestStore::new(), BTreeConfig::new(8, 4)).unwrap();
    assert!(empty.cursor_from(rk(0)).unwrap().is_none());
    let flushed = empty.snapshot();
    assert!(empty.cursor_from_at(flushed, rk(0)).unwrap().is_none());
    assert!(!empty.cursor(rk(0)).unwrap().next_record(&empty).unwrap());
}

#[test]
fn a_cursor_moves_on_from_a_missing_record_and_from_one_that_went() {
    let (mut tree, mut model, _) = cold(&spread());
    tree.write(rk(20), 0, b"twenty").unwrap();
    model.write(20, 0, b"twenty");
    tree.write(rk(u128::MAX), 0, b"last").unwrap();
    // Between two records, below them all once 0 goes, and above them all.
    let mut cursor = tree.cursor(rk(7)).unwrap();
    assert!(cursor.next_record(&tree).unwrap());
    assert_eq!(cursor.key(), rk(20));
    assert_eq!(whole(&tree, &mut cursor), b"twenty");
    assert!(cursor.next_record(&tree).unwrap());
    assert_eq!(cursor.key(), rk(u128::MAX));
    assert_eq!(whole(&tree, &mut cursor), b"last");
    assert!(!cursor.next_record(&tree).unwrap());
    tree.replace(rk(0), 0, 8, &[]).unwrap();
    let mut below = tree.cursor(rk(0)).unwrap();
    assert!(below.next_record(&tree).unwrap());
    assert_eq!(whole(&tree, &mut below), model.get(1));

    // The record under the cursor goes, and others come: before it, which a walk that has
    // passed them does not see, and straight after it.
    let mut cursor = tree.cursor_from(rk(2)).unwrap().unwrap();
    tree.replace(rk(2), 0, 16, &[]).unwrap();
    tree.write(rk(0), 0, b"a record of a few leaves").unwrap();
    tree.replace(rk(3), 0, 16, b"other").unwrap();
    assert!(cursor.next_record(&tree).unwrap());
    assert_eq!(cursor.key(), rk(3));
    assert_eq!(whole(&tree, &mut cursor), b"other");
    tree.write(rk(4), 0, b"new").unwrap();
    assert!(cursor.next_record(&tree).unwrap());
    assert_eq!(whole(&tree, &mut cursor), b"new");
    // And through a flush, which moves what was in memory to the store.
    tree.flush().unwrap();
    assert!(cursor.next_record(&tree).unwrap());
    assert_eq!(whole(&tree, &mut cursor), b"twenty");
}

/// The bound a handle has: a cursor does not go on to a record above it, and stays on its
/// own.
#[test]
fn a_cursor_stops_before_a_record_above_its_last() {
    let (tree, model, _) = cold(&spread());
    let mut cursor = tree.cursor_from(rk(1)).unwrap().unwrap();
    assert!(!cursor.next_record_to(&tree, rk(1)).unwrap());
    assert_eq!(whole(&tree, &mut cursor), model.get(1));
    assert!(cursor.next_record_to(&tree, rk(2)).unwrap());
    assert!(!cursor.next_record_to(&tree, rk(2)).unwrap());
    assert_eq!(cursor.key(), rk(2));
    assert_eq!(whole(&tree, &mut cursor), model.get(2));
    assert!(cursor.next_record(&tree).unwrap());
    assert_eq!(whole(&tree, &mut cursor), model.get(3));
}

/// Wherever a read fails, the cursor stays on the record it was on, and goes on from there
/// once the store is healed.
#[test]
fn a_failed_move_to_the_next_record_leaves_the_cursor_on_its_own() {
    // The branches of the tree: moving on reads no leaf.
    let (_, _, shape) = cold(&deep());
    let branches = all_blocks(&shape).len() - shape.bottom().len();
    let mut failures = 0;
    for n in 0.. {
        let (tree, model, _) = cold(&deep());
        tree.store().fail_reads_after(n);
        let mut failed = false;
        let mut heal = |err: &BTreeError| {
            assert!(is_injected(err), "n {n}: {err}");
            failed = true;
            tree.store().heal();
        };
        let mut cursor = match tree.cursor_from(rk(1)) {
            Ok(cursor) => cursor.unwrap(),
            Err(err) => {
                heal(&err);
                tree.cursor_from(rk(1)).unwrap().unwrap()
            }
        };
        for key in 1..=9 {
            assert_eq!(cursor.key(), rk(key), "n {n}");
            assert_eq!(cursor.len(), model.len(key), "n {n}");
            // Only the moves are made to fail here, so the records are read at the end.
            let more = match cursor.next_record(&tree) {
                Ok(more) => more,
                Err(err) => {
                    heal(&err);
                    assert_eq!(cursor.key(), rk(key), "n {n}");
                    assert_eq!(cursor.len(), model.len(key), "n {n}");
                    assert_eq!(whole(&tree, &mut cursor), model.get(key), "n {n}");
                    cursor.next_record(&tree).unwrap()
                }
            };
            assert_eq!(more, key < 9, "n {n}, record {key}");
        }
        if !failed {
            break;
        }
        failures += 1;
    }
    assert!(failures > branches / 2, "{failures} of {branches}");
}

/// Trees of many small records, some of one byte and some with holes, so that records end
/// at every place in the branches, in memory, stored, and part of each.
#[test]
fn walks_match_a_model_of_many_small_records() {
    for seed in 0..12 {
        let mut rng = Rng::new(seed);
        let mut config = BTreeConfig::new(8, 4 + seed as usize % 4);
        config.small_hole_cutoff = [0, 8][seed as usize % 2];
        let mut tree = BTree::with_config(TestStore::new(), config).unwrap();
        let mut model = Model::default();
        for step in 0..60 {
            for _ in 0..1 + rng.below(8) {
                let key = u128::from(rng.below(80));
                let len = model.len(key);
                match rng.below(6) {
                    0 => {
                        tree.replace(rk(key), 0, len, &[]).unwrap();
                        model.replace(key, 0, len, &[]);
                    }
                    1 => {
                        let (at, n) = (rng.upto(len), 1 + rng.below(30) as i64);
                        tree.shift(rk(key), at, n).unwrap();
                        model.shift(key, at, n);
                    }
                    2 => {
                        tree.replace(rk(key), 0, len, b"1").unwrap();
                        model.replace(key, 0, len, b"1");
                    }
                    _ => {
                        let (at, bytes) = (rng.upto(len), rng.bytes_upto(24));
                        tree.write(rk(key), at, &bytes).unwrap();
                        model.write(key, at, &bytes);
                    }
                }
            }
            let context = format!("seed {seed} step {step}");
            assert_walks(&tree, None, &model, 82, &context);
            if rng.below(4) == 0 {
                let at = tree.flush().unwrap();
                if rng.below(2) == 0 {
                    tree.drop_clean_nodes();
                }
                assert_walks(&tree, Some(at), &model, 82, &context);
            }
        }
    }
}
