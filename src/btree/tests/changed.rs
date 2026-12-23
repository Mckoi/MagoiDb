//! `changed_records_at`: the records of a range that two versions hold differently, against
//! the dumped versions, and what the walk reads.

use std::collections::HashSet;

use crate::block_store::BlockKey;
use crate::btree::{BTree, BTreeConfig, Snapshot};

use super::support::{Dump, Rng, Spec, TestStore, build, dump, is_injected, open, rk};

/// Record `key`'s leaves and holes in version `at`, as they are cut.
fn entries_of(bottom: &[(u128, Option<BlockKey>, u64)], key: u128) -> Vec<(Option<BlockKey>, u64)> {
    let of = bottom.iter().filter(|(k, _, _)| *k == key);
    of.map(|&(_, block, len)| (block, len)).collect()
}

/// The bottom-level entries of version `at`.
fn bottom(tree: &BTree<TestStore>, at: Snapshot) -> Vec<(u128, Option<BlockKey>, u64)> {
    let Some(root) = at.root() else {
        return Vec::new();
    };
    let shape = dump(tree.store(), root);
    let entries = shape.bottom().into_iter().map(|d| match *d {
        Dump::Leaf { key, block, len } => (key, Some(block), len),
        Dump::Hole { key, len } => (key, None, len),
        Dump::Branch { .. } => unreachable!(),
    });
    entries.collect()
}

/// The branches of version `at`.
pub(super) fn branches(tree: &BTree<TestStore>, at: Snapshot) -> HashSet<BlockKey> {
    let mut blocks = HashSet::new();
    if let Some(root) = at.root() {
        dump(tree.store(), root).blocks(&mut blocks);
    }
    for (_, block, _) in bottom(tree, at) {
        blocks.retain(|b| Some(*b) != block);
    }
    blocks
}

fn changed(
    tree: &BTree<TestStore>,
    (a, b): (Snapshot, Snapshot),
    range: (u128, u128),
    most: usize,
) -> Vec<u128> {
    let range = rk(range.0)..=rk(range.1);
    let keys = tree.changed_records_at(a, b, range, most).unwrap();
    keys.into_iter().map(|k| k.as_u128()).collect()
}

/// Versions of a tree of records `0..keys`, each made by a few random edits from an earlier
/// one, so that they share leaves and branches in many ways, the empty tree the first.
pub(super) fn random_versions(
    rng: &mut Rng,
    keys: u64,
    count: usize,
) -> (BTree<TestStore>, Vec<Snapshot>) {
    let mut config = BTreeConfig::new(8, 4 + rng.below(3) as usize);
    config.small_hole_cutoff = [0, 8][rng.below(2) as usize];
    let mut tree = BTree::with_config(TestStore::new(), config).unwrap();
    let mut versions = vec![tree.snapshot()];
    for key in 0..keys {
        tree.write(rk(key.into()), 0, &rng.bytes_upto(40)).unwrap();
    }
    versions.push(tree.flush().unwrap());
    while versions.len() < count {
        let from = versions[rng.below(versions.len() as u64) as usize];
        tree.reopen(from.root());
        for _ in 0..1 + rng.below(3) {
            let key = rk(rng.below(keys).into());
            let len = tree.record_len(key).unwrap();
            match rng.below(6) {
                0 => tree.replace(key, 0, len, &[]).unwrap(),
                1 => tree
                    .shift(key, rng.upto(len), 1 + rng.below(20) as i64)
                    .unwrap(),
                2 => {
                    let other = versions[rng.below(versions.len() as u64) as usize];
                    tree.clone_record(other, key).unwrap();
                }
                _ => tree.write(key, rng.upto(len), &rng.bytes_upto(20)).unwrap(),
            }
        }
        versions.push(tree.flush().unwrap());
    }
    (tree, versions)
}

#[test]
fn the_records_listed_are_those_the_dumped_versions_hold_differently() {
    for seed in 0..6 {
        let mut rng = Rng::new(seed);
        let keys = [5, 12, 40][seed as usize % 3];
        let (tree, versions) = random_versions(&mut rng, keys, 14);
        let bottoms: Vec<_> = versions.iter().map(|&v| bottom(&tree, v)).collect();
        for (i, &a) in versions.iter().enumerate() {
            for (j, &b) in versions.iter().enumerate() {
                let context = format!("seed {seed}, versions {i} and {j}");
                let differ: Vec<u128> = (0..u128::from(keys))
                    .filter(|&k| entries_of(&bottoms[i], k) != entries_of(&bottoms[j], k))
                    .collect();
                assert_eq!(
                    changed(&tree, (a, b), (0, u128::MAX), usize::MAX),
                    differ,
                    "{context}"
                );
                for k in (0..u128::from(keys)).filter(|k| !differ.contains(k)) {
                    assert!(tree.same_record_at(a, b, rk(k)).unwrap(), "{k}: {context}");
                }
                for _ in 0..4 {
                    let from = u128::from(rng.below(keys + 1));
                    let to = from + u128::from(rng.below(keys / 2 + 1));
                    let mut want: Vec<u128> = differ.clone();
                    want.retain(|k| (from..=to).contains(k));
                    let context = format!("{from} to {to}: {context}");
                    let all = changed(&tree, (a, b), (from, to), usize::MAX);
                    assert_eq!(all, want, "{context}");
                    for most in 0..3 {
                        want.truncate(most);
                        let some = changed(&tree, (a, b), (from, to), most);
                        assert_eq!(some, all[..most.min(all.len())], "{most} of {context}");
                    }
                }
            }
        }
    }
}

/// A stored tree of 200 records of 20 bytes, and the version after `edit`.
pub(super) fn two_versions(
    edit: impl FnOnce(&mut BTree<TestStore>),
) -> (BTree<TestStore>, Snapshot, Snapshot) {
    let mut tree = BTree::with_config(TestStore::new(), BTreeConfig::new(8, 6)).unwrap();
    for key in 0..200u8 {
        tree.write(rk(key.into()), 0, &[key; 20]).unwrap();
    }
    let a = tree.flush().unwrap();
    edit(&mut tree);
    let b = tree.flush().unwrap();
    tree.store().clear_read_log();
    (tree, a, b)
}

/// Where a leaf changed in place, the walk reads the branches over it in the two versions,
/// each once, and nothing they share.
#[test]
fn one_record_changed_of_many_reads_only_the_branches_that_differ() {
    let (tree, a, b) = two_versions(|t| t.replace(rk(120), 3, 2, b"xy").unwrap());
    assert_eq!(changed(&tree, (a, b), (0, 199), usize::MAX), [120]);
    let log = tree.store().read_log();
    let read: HashSet<BlockKey> = log.iter().copied().collect();
    assert_eq!(read.len(), log.len(), "a branch was read twice");
    let (of_a, of_b) = (branches(&tree, a), branches(&tree, b));
    let differ: HashSet<BlockKey> = of_a.symmetric_difference(&of_b).copied().collect();
    assert_eq!(read, differ);
    assert!(read.len() < 12 && of_a.len() > 100, "{}", read.len());

    // A range beside the change stops where the versions are the same below.
    tree.store().clear_read_log();
    assert_eq!(changed(&tree, (a, b), (150, 199), 1), []);
    assert!(tree.store().read_log().len() <= differ.len());
    // One version, a range of no key and none asked for: nothing is read.
    tree.store().clear_read_log();
    assert_eq!(changed(&tree, (a, a), (0, 199), usize::MAX), []);
    assert_eq!(changed(&tree, (a, b), (121, 120), usize::MAX), []);
    assert_eq!(changed(&tree, (a, b), (0, 199), 0), []);
    assert_eq!(tree.store().read_log(), []);
}

/// A record that comes or goes shifts what lies beside it, and costs a few branches more;
/// and the first of many is found without reading on to the rest.
#[test]
fn a_record_come_or_gone_reads_little_and_the_first_of_many_less() {
    let gone = |t: &mut BTree<TestStore>| t.replace(rk(60), 0, 20, &[]).unwrap();
    let come = |t: &mut BTree<TestStore>| t.write(rk(1000), 0, &[7; 20]).unwrap();
    for (edit, key) in [(&gone as &dyn Fn(&mut BTree<TestStore>), 60), (&come, 1000)] {
        let (tree, a, b) = two_versions(edit);
        for pair in [(a, b), (b, a)] {
            tree.store().clear_read_log();
            assert_eq!(changed(&tree, pair, (0, 2000), usize::MAX), [key]);
            let read = tree.store().read_log().len();
            let (of_a, of_b) = (branches(&tree, a), branches(&tree, b));
            let differ = of_a.symmetric_difference(&of_b).count();
            assert!(read <= differ + 8, "{read} read, {differ} differ");
        }
    }
    let (tree, a, b) = two_versions(|t| {
        for key in 100..200 {
            t.replace(rk(key), 0, 1, b"!").unwrap();
        }
    });
    assert_eq!(changed(&tree, (a, b), (0, 199), 1), [100]);
    let one = tree.store().read_log().len();
    tree.store().clear_read_log();
    let all: Vec<u128> = (100..200).collect();
    assert_eq!(changed(&tree, (a, b), (0, 199), usize::MAX), all);
    let every = tree.store().read_log();
    assert!(one * 5 < every.len(), "{one} of {}", every.len());
    let entries = [bottom(&tree, a), bottom(&tree, b)].concat();
    let leaves: HashSet<BlockKey> = entries.into_iter().filter_map(|e| e.1).collect();
    assert!(!every.iter().any(|b| leaves.contains(b)), "a leaf was read");
}

/// Two versions of different heights share the lower one's subtrees, which stand a level
/// further down in the higher one: they are found there, and not read.
#[test]
fn versions_of_different_heights_share_what_they_have_in_common() {
    let mut tree = BTree::with_config(TestStore::new(), BTreeConfig::new(8, 6)).unwrap();
    let level =
        |tree: &BTree<TestStore>, at: Snapshot| dump(tree.store(), at.root().unwrap()).level();
    let mut grown = 0;
    tree.write(rk(0), 0, &[0; 20]).unwrap();
    let mut a = tree.flush().unwrap();
    for key in 1..400 {
        tree.write(rk(key), 0, &[key as u8; 20]).unwrap();
        let b = tree.flush().unwrap();
        if level(&tree, b) > level(&tree, a) {
            for pair in [(a, b), (b, a)] {
                tree.store().clear_read_log();
                assert_eq!(changed(&tree, pair, (0, 400), usize::MAX), [key]);
                let read: HashSet<BlockKey> = tree.store().read_log().into_iter().collect();
                let (of_a, of_b) = (branches(&tree, a), branches(&tree, b));
                assert!(read.is_disjoint(&(&of_a & &of_b)), "at {key} records");
            }
            grown += 1;
        }
        a = b;
    }
    assert!(grown >= 3, "{grown}");
}

/// The same bytes with their hole cut into other pieces count as different, where
/// `same_record_at` finds them the same.
#[test]
fn a_hole_cut_otherwise_counts_as_different() {
    let version = |store: &mut TestStore, holes: &[u64]| {
        let mut entries = vec![Spec::Leaf(1, vec![1; 8])];
        entries.extend(holes.iter().map(|&n| Spec::Hole(2, n)));
        entries.push(Spec::Hole(3, 4));
        build(store, &Spec::Branch(entries))
    };
    let mut store = TestStore::new();
    // The two share no leaf, so record 1 differs, and record 3 is a hole of one size.
    let (one, two) = (version(&mut store, &[30]), version(&mut store, &[10, 20]));
    let tree = open(store, one, BTreeConfig::new(8, 6));
    let (a, b) = (Snapshot::at(Some(one)), Snapshot::at(Some(two)));
    assert!(tree.same_record_at(a, b, rk(2)).unwrap());
    assert_eq!(changed(&tree, (a, b), (0, 9), usize::MAX), [1, 2]);
}

#[test]
fn a_read_that_fails_anywhere_fails_the_walk() {
    let (tree, a, b) = two_versions(|t| {
        t.replace(rk(120), 3, 2, b"xy").unwrap();
        t.write(rk(300), 0, b"new").unwrap();
    });
    assert_eq!(changed(&tree, (a, b), (0, 400), usize::MAX), [120, 300]);
    for n in 0..tree.store().read_log().len() as u64 {
        tree.store().fail_reads_after(n);
        let err = tree
            .changed_records_at(a, b, rk(0)..=rk(400), usize::MAX)
            .unwrap_err();
        assert!(is_injected(&err), "n {n}: {err}");
        tree.store().heal();
    }
}
