//! `links_at`: the blocks one version uses and an older one does not, against the dumped
//! versions, and what the walk reads.

use std::collections::{HashMap, HashSet};

use crate::block_store::{BlockKey, BlockStore};
use crate::btree::{BTree, Snapshot};

use super::changed::{branches, random_versions, two_versions};
use super::support::{Rng, TestStore, dump, is_injected, rk};

/// Every block that version `at` uses.
fn reach(tree: &BTree<TestStore>, at: Snapshot) -> HashSet<BlockKey> {
    let mut blocks = HashSet::new();
    if let Some(root) = at.root() {
        dump(tree.store(), root).blocks(&mut blocks);
    }
    blocks
}

fn links(tree: &BTree<TestStore>, old: Snapshot, new: Snapshot) -> Vec<(BlockKey, u64)> {
    let mut found = Vec::new();
    tree.links_at(old, new, |block, len| found.push((block, len)))
        .unwrap();
    found
}

/// The rule the clean-up rests on. What a version uses is used by an older version, or is a
/// link of one of the versions after that one. The versions are made from any earlier one,
/// so a block goes out of use and comes back into use many times.
#[test]
fn a_version_uses_nothing_but_what_an_older_one_used_and_the_links_since() {
    for seed in 0..12 {
        let mut rng = Rng::new(seed);
        let keys = [3, 12, 40][seed as usize % 3];
        let (tree, versions) = random_versions(&mut rng, keys, 16);
        let used: Vec<_> = versions.iter().map(|&v| reach(&tree, v)).collect();
        let mut lengths = HashMap::new();
        for &block in used.iter().flatten() {
            let len = tree.store().read(block).unwrap().len() as u64;
            lengths.insert(block, len);
        }
        for (i, &old) in versions.iter().enumerate() {
            for (j, &new) in versions.iter().enumerate() {
                let context = format!("seed {seed}, versions {i} and {j}");
                let found = links(&tree, old, new);
                let blocks: HashSet<BlockKey> = found.iter().map(|l| l.0).collect();
                let added: HashSet<BlockKey> = &used[j] - &used[i];
                assert!(added.is_subset(&blocks), "a link is missing: {context}");
                assert!(blocks.is_subset(&used[j]), "{context}");
                for (block, len) in found {
                    assert_eq!(len, lengths[&block], "{context}");
                }
            }
            let mut held = used[i].clone();
            for j in i + 1..versions.len() {
                held.extend(
                    links(&tree, versions[j - 1], versions[j])
                        .iter()
                        .map(|l| l.0),
                );
                assert!(used[j].is_subset(&held), "seed {seed}, from {i} to {j}");
            }
        }
    }
}

/// After an edit in place, the walk notes the new blocks once each. It reads the branches
/// that differ, once each, and no leaf.
#[test]
fn an_edit_costs_the_branches_that_differ() {
    let (tree, a, b) = two_versions(|t| t.replace(rk(120), 3, 2, b"xy").unwrap());
    let found = links(&tree, a, b);
    let log = tree.store().read_log();
    let read: HashSet<BlockKey> = log.iter().copied().collect();
    assert_eq!(read.len(), log.len(), "a branch was read twice");
    let (of_a, of_b) = (branches(&tree, a), branches(&tree, b));
    let differ: HashSet<BlockKey> = of_a.symmetric_difference(&of_b).copied().collect();
    assert_eq!(read, differ);

    let blocks: HashSet<BlockKey> = found.iter().map(|l| l.0).collect();
    assert_eq!(blocks, &reach(&tree, b) - &reach(&tree, a));
    assert_eq!(blocks.len(), found.len(), "a block was noted twice");

    tree.store().clear_read_log();
    assert_eq!(links(&tree, a, a), []);
    assert_eq!(links(&tree, a, Snapshot::at(None)), []);
    assert_eq!(tree.store().read_log(), []);
}

/// Against the empty version, every block of the version is a link, and each branch is read
/// once. So it is where records are added past the end: what the older version has is left
/// unread but for its edge.
#[test]
fn new_records_are_walked_whole_and_old_ones_are_not_read() {
    let (tree, a, b) = two_versions(|t| {
        for key in 1000..1200 {
            t.write(rk(key), 0, &[7; 20]).unwrap();
        }
    });
    let found = links(&tree, Snapshot::at(None), b);
    let read = tree.store().read_log().len();
    let blocks: HashSet<BlockKey> = found.iter().map(|l| l.0).collect();
    assert_eq!((blocks.len(), blocks), (found.len(), reach(&tree, b)));
    assert_eq!(read, branches(&tree, b).len());

    tree.store().clear_read_log();
    links(&tree, a, b);
    let old = tree.store().read_log();
    let of_a = branches(&tree, a);
    let old = old.iter().filter(|b| of_a.contains(b)).count();
    assert!(old <= 8 && of_a.len() > 100, "{old} of {}", of_a.len());
}

#[test]
fn a_read_that_fails_anywhere_fails_the_walk() {
    let (tree, a, b) = two_versions(|t| {
        t.replace(rk(120), 3, 2, b"xy").unwrap();
        t.write(rk(300), 0, b"new").unwrap();
    });
    links(&tree, a, b);
    for n in 0..tree.store().read_log().len() as u64 {
        tree.store().fail_reads_after(n);
        let err = tree.links_at(a, b, |_, _| {}).unwrap_err();
        assert!(is_injected(&err), "n {n}: {err}");
        tree.store().heal();
    }
}
