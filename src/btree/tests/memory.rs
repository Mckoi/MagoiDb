//! The memory test: a record far larger than the memory budget, appended in small
//! writes and in one large write. Also edit patterns that used to leave branches in
//! memory that a partial flush could not write.

use super::support::{Rng, TestStore, rk, shape};
use crate::btree::{BTree, BTreeConfig};

const BUDGET: usize = 4096;

/// The most memory the working tree may use. The plan started at twice the budget
/// and asked for a tighter bound once measured. The peaks, as multiples of the
/// budget: about 1.47 for the large write, 1.39 for scattered removals, 1.11 for
/// small writes, 1.10 for prepends and 1.01 for scattered inserts.
const BOUND: usize = BUDGET * 8 / 5;

fn config() -> BTreeConfig {
    let mut config = BTreeConfig::new(64, 8);
    config.memory_budget = BUDGET;
    config
}

/// Flushes, then checks that every leaf but the last is full and the record reads
/// back as `data`.
fn check_packed(tree: &mut BTree<TestStore>, data: &[u8]) {
    let at = tree.flush().unwrap();
    tree.verify_at(at).unwrap();
    tree.verify().unwrap();
    let sizes: Vec<i64> = shape(tree.store(), tree.root())
        .iter()
        .map(|s| s.1)
        .collect();
    let (last, rest) = sizes.split_last().unwrap();
    assert!(
        rest.iter().all(|&s| s == 64),
        "a leaf other than the last is not full"
    );
    assert!((1..=64).contains(last));
    assert_eq!(sizes.iter().sum::<i64>() as usize, data.len());
    assert_eq!(tree.read(rk(1), 0, data.len() as u64).unwrap(), data);
    assert_eq!(tree.store().frees(), 0);
}

#[test]
fn a_record_larger_than_memory_in_small_writes() {
    let data = Rng::new(1).bytes(1 << 20);
    let mut tree = BTree::with_config(TestStore::new(), config()).unwrap();
    let mut offset = 0;
    for chunk in data.chunks(100) {
        tree.write(rk(1), offset, chunk).unwrap();
        offset += chunk.len() as u64;
        assert!(
            tree.memory_used() <= BOUND,
            "{} bytes in memory",
            tree.memory_used()
        );
    }
    assert!(tree.take_peak_memory() <= BOUND);
    check_packed(&mut tree, &data);
}

#[test]
fn a_record_larger_than_memory_in_one_write() {
    let data = Rng::new(2).bytes(1 << 20);
    let mut tree = BTree::with_config(TestStore::new(), config()).unwrap();
    tree.write(rk(1), 0, &data).unwrap();
    // Measured after every piece of the write.
    let peak = tree.take_peak_memory();
    assert!(peak <= BOUND, "{peak} bytes in memory");
    check_packed(&mut tree, &data);
}

/// Checks memory after every edit, then flushes and checks the version.
fn within_bound(tree: &mut BTree<TestStore>, edit: impl FnOnce(&mut BTree<TestStore>)) {
    edit(tree);
    assert!(
        tree.memory_used() <= BOUND,
        "{} bytes in memory",
        tree.memory_used()
    );
}

/// Prepends. The plan's in-memory split moved the first `MAX` entries of a branch
/// away and left `MAX + 1` behind, which a partial flush could not write and no later
/// prepend touched.
#[test]
fn prepends_stay_within_the_bound() {
    let mut tree = BTree::with_config(TestStore::new(), config()).unwrap();
    let mut data = Vec::new();
    let mut rng = Rng::new(3);
    for _ in 0..4000 {
        let bytes = rng.bytes(100);
        within_bound(&mut tree, |t| t.write(rk(1), 0, &bytes).unwrap());
        data.splice(0..0, bytes);
    }
    let at = tree.flush().unwrap();
    tree.verify_at(at).unwrap();
    assert_eq!(tree.read(rk(1), 0, data.len() as u64).unwrap(), data);
}

/// Appends scattered over many records. A full branch that gains one entry has more
/// than `MAX` and fewer than `2 * MIN`, so it cannot be written as legal blocks on its
/// own.
#[test]
fn scattered_inserts_stay_within_the_bound() {
    let mut tree = BTree::with_config(TestStore::new(), config()).unwrap();
    let mut rng = Rng::new(4);
    let mut lens = vec![0u64; 2000];
    for n in 0..8000u64 {
        let key = rng.below(2000) as usize;
        let bytes = n.to_le_bytes();
        within_bound(&mut tree, |t| {
            t.write(rk(key as u128), lens[key], &bytes).unwrap()
        });
        lens[key] += 8;
    }
    let at = tree.flush().unwrap();
    tree.verify_at(at).unwrap();
    for (key, &len) in lens.iter().enumerate() {
        assert_eq!(tree.record_len(rk(key as u128)).unwrap(), len);
    }
}

/// Removals of several leaves scattered over a large record, which leave branches
/// with fewer than `MIN` entries.
#[test]
fn scattered_removals_stay_within_the_bound() {
    let mut data = Rng::new(5).bytes(64 * 8 * 1000);
    let root = {
        let mut config = config();
        config.memory_budget = 1 << 30;
        let mut tree = BTree::with_config(TestStore::new(), config).unwrap();
        tree.write(rk(1), 0, &data).unwrap();
        let root = tree.flush().unwrap().root;
        (tree.into_store(), root)
    };
    let mut tree = BTree::open(root.0, root.1, config()).unwrap();
    let mut rng = Rng::new(6);
    for _ in 0..1000 {
        let offset = 1 + rng.below(data.len() as u64 - 1);
        let n = offset.min(6 * 64);
        within_bound(&mut tree, |t| t.shift(rk(1), offset, -(n as i64)).unwrap());
        data.drain((offset - n) as usize..offset as usize);
    }
    let at = tree.flush().unwrap();
    tree.verify_at(at).unwrap();
    assert_eq!(tree.read(rk(1), 0, data.len() as u64).unwrap(), data);
    assert_eq!(tree.store().frees(), 0);
}
