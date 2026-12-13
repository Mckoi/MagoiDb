//! `SortedList`, `SortedSet` and `SortedMap`: a model test against a sorted `Vec`, a
//! `BTreeSet` and a `BTreeMap`, and what their calls read.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use super::support::{Model, Sim, all, probes, run, setup};
use crate::collections::codec::counter;
use crate::collections::*;
use crate::engine::{Edit, Snapshot, Store, Tx};
use crate::model::named;
use crate::test_support::{PLAIN, Rng, rk};

struct Sorted {
    list: SortedList<u16>,
    want_list: Vec<u16>,
    set: SortedSet<u32>,
    want_set: BTreeSet<u32>,
    map: SortedMap<u32, i64>,
    want_map: BTreeMap<u32, i64>,
}

fn random_bound(rng: &mut Rng, max: u64) -> Bound<u32> {
    let key = rng.upto(max) as u32;
    match rng.below(3) {
        0 => Bound::Included(key),
        1 => Bound::Excluded(key),
        _ => Bound::Unbounded,
    }
}

fn within(key: u32, (start, end): (Bound<u32>, Bound<u32>)) -> bool {
    let above = match start {
        Bound::Included(s) => key >= s,
        Bound::Excluded(s) => key > s,
        Bound::Unbounded => true,
    };
    let below = match end {
        Bound::Included(e) => key <= e,
        Bound::Excluded(e) => key < e,
        Bound::Unbounded => true,
    };
    above && below
}

impl Model for Sorted {
    fn step(&mut self, tx: &mut impl Edit, rng: &mut Rng) {
        match rng.below(11) {
            0 | 1 => {
                let v = rng.below(30) as u16;
                self.list.insert(tx, &v).unwrap();
                let at = self.want_list.partition_point(|e| *e <= v);
                self.want_list.insert(at, v);
            }
            2 => {
                let v = rng.below(30) as u16;
                let at = self.want_list.partition_point(|e| *e < v);
                let there = self.want_list.get(at) == Some(&v);
                assert_eq!(self.list.remove(tx, &v).unwrap(), there);
                if there {
                    self.want_list.remove(at);
                }
            }
            3 => {
                let v = rng.below(30) as u16;
                let at = self.want_list.partition_point(|e| *e < v);
                let there = self.want_list.get(at) == Some(&v);
                assert_eq!(self.list.contains(&*tx, &v).unwrap(), there);
                let want = there.then_some(at as u64);
                assert_eq!(self.list.index_of(&*tx, &v).unwrap(), want);
            }
            4 | 5 => {
                let v = rng.below(60) as u32;
                assert_eq!(self.set.insert(tx, &v).unwrap(), self.want_set.insert(v));
            }
            6 => {
                let v = rng.below(60) as u32;
                assert_eq!(self.set.remove(tx, &v).unwrap(), self.want_set.remove(&v));
            }
            7 => {
                let v = rng.below(60) as u32;
                let there = self.want_set.contains(&v);
                assert_eq!(self.set.contains(&*tx, &v).unwrap(), there);
                let below = self.want_set.range(..v).count() as u64;
                assert_eq!(self.set.index_of(&*tx, &v).unwrap(), there.then_some(below));
            }
            8 | 10 => {
                let (k, v) = (rng.below(50) as u32, rng.next() as i64);
                assert_eq!(
                    self.map.insert(tx, &k, &v).unwrap(),
                    self.want_map.insert(k, v)
                );
            }
            _ => {
                let k = rng.below(50) as u32;
                assert_eq!(
                    self.map.get(&*tx, &k).unwrap(),
                    self.want_map.get(&k).copied()
                );
                if rng.one_in(4) {
                    assert_eq!(self.map.remove(tx, &k).unwrap(), self.want_map.remove(&k));
                }
            }
        }
    }

    fn check<S: Snapshot<Store = Store<Sim>>>(&self, s: &S, rng: &mut Rng) {
        assert_eq!(all(self.list.iter(s)), self.want_list);
        assert_eq!(self.list.len(s).unwrap(), self.want_list.len() as u64);
        assert_eq!(self.list.is_empty(s).unwrap(), self.want_list.is_empty());
        let i = rng.upto(self.want_list.len() as u64);
        assert_eq!(
            self.list.get(s, i).unwrap(),
            self.want_list.get(i as usize).copied()
        );

        let want_set: Vec<u32> = self.want_set.iter().copied().collect();
        assert_eq!(all(self.set.iter(s)), want_set);
        assert_eq!(self.set.len(s).unwrap(), want_set.len() as u64);
        assert_eq!(self.set.is_empty(s).unwrap(), want_set.is_empty());

        let want_map: Vec<(u32, i64)> = self.want_map.iter().map(|(k, v)| (*k, *v)).collect();
        assert_eq!(all(self.map.iter(s)), want_map);
        assert_eq!(self.map.len(s).unwrap(), want_map.len() as u64);
        assert_eq!(self.map.is_empty(s).unwrap(), want_map.is_empty());
        let i = rng.upto(want_map.len() as u64);
        assert_eq!(
            self.map.get_at(s, i).unwrap(),
            want_map.get(i as usize).copied()
        );
        let bounds = (random_bound(rng, 50), random_bound(rng, 50));
        let want: Vec<_> = want_map
            .iter()
            .filter(|(k, _)| within(*k, bounds))
            .copied()
            .collect();
        assert_eq!(all(self.map.range(s, bounds)), want, "{bounds:?}");
    }
}

#[test]
fn the_sorted_wrappers_match_the_standard_collections() {
    for (seed, kind) in [(1, PLAIN), (2, named::KIND)] {
        let mut model = Sorted {
            list: SortedList::at(rk(1)),
            want_list: Vec::new(),
            set: SortedSet::at(rk(2)),
            want_set: BTreeSet::new(),
            map: SortedMap::at(rk(3)),
            want_map: BTreeMap::new(),
        };
        run(
            &format!("coll_sorted_model_{seed}"),
            kind,
            seed,
            6,
            40,
            &mut model,
        );
        assert!(model.want_list.len() > 15, "the list grew");
        let sizes = (model.want_set.len(), model.want_map.len());
        assert!(sizes.0 > 10 && sizes.1 > 10, "{sizes:?}");
    }
}

#[test]
fn each_call_reads_no_more_than_its_search() {
    let (_c, _magoi, db) = setup("coll_sorted_costs", PLAIN);
    let n = 1000u64;
    // Keys 0, 2, 4, ...: odd keys are missing.
    let mut tx = db.begin().unwrap();
    let pairs: Vec<u8> = (0..n)
        .flat_map(|i| [(2 * i).to_be_bytes(), i.to_be_bytes()])
        .flatten()
        .collect();
    tx.put(rk(1), &pairs).unwrap();
    let keys: Vec<u8> = (0..n).flat_map(|i| (2 * i).to_be_bytes()).collect();
    tx.put(rk(2), &keys).unwrap();
    tx.commit().unwrap();

    let map: SortedMap<u64, u64> = SortedMap::at(rk(1));
    let list: SortedList<u64> = SortedList::at(rk(2));
    let set: SortedSet<u64> = SortedSet::at(rk(2));
    let mut tx = db.begin().unwrap();
    let mut rng = Rng::new(9);
    let fits = |read: counter::Counts, width: u64, n: u64| {
        assert!(read.bytes <= probes(n + 1) * width + 4096, "{read:?}");
    };
    // Keys the loop has removed: each round ends by removing its key.
    let mut gone = BTreeSet::new();
    for _ in 0..30 {
        let key = rng.upto(2 * n);
        counter::take();
        let _ = map.get(&tx, &key).unwrap();
        let read = counter::take();
        assert_eq!((read.opens, read.edits), (1, 0));
        fits(read, 16, n);

        map.insert(&mut tx, &key, &7).unwrap();
        let read = counter::take();
        // A key that is there has its value overwritten: one edit, as an insert is.
        assert_eq!(read.opens, 1);
        assert_eq!(read.edits, 1);
        fits(read, 16, n);
        assert_eq!(map.remove(&mut tx, &key).unwrap(), Some(7));
        gone.insert(key);
        let read = counter::take();
        assert_eq!((read.opens, read.edits), (1, 1));
        fits(read, 16, n);

        list.insert(&mut tx, &key).unwrap();
        let read = counter::take();
        assert_eq!((read.opens, read.edits), (1, 1));
        fits(read, 8, n);
        assert!(set.contains(&tx, &key).unwrap());
        let read = counter::take();
        assert_eq!((read.opens, read.edits), (1, 0));
        fits(read, 8, n);
        assert!(list.remove(&mut tx, &key).unwrap());
        let read = counter::take();
        assert_eq!((read.opens, read.edits), (1, 1));
        fits(read, 8, n);

        // A range of keys: two searches before the first element is read.
        let (a, b) = (rng.upto(2 * n), rng.upto(2 * n));
        let range = map.range(&tx, a..b).unwrap();
        let read = counter::take();
        assert_eq!((read.opens, read.edits), (1, 0));
        assert!(read.bytes <= 2 * (probes(n + 1) * 16 + 4096), "{read:?}");
        let want = (a.div_ceil(2)..b.div_ceil(2).max(a.div_ceil(2)))
            .map(|i| (2 * i, i))
            .filter(|(k, _)| !gone.contains(k));
        assert_eq!(
            range.map(Result::unwrap).collect::<Vec<_>>(),
            want.collect::<Vec<_>>()
        );
    }
}

#[test]
fn empty_sorted_collections_are_missing_records() {
    let (_c, _magoi, db) = setup("coll_sorted_empty", PLAIN);
    let list: SortedList<u32> = SortedList::at(rk(1));
    let set: SortedSet<u32> = SortedSet::at(rk(2));
    let map: SortedMap<u32, u32> = SortedMap::at(rk(3));
    let mut tx = db.begin().unwrap();
    assert_eq!(
        (
            list.len(&tx).unwrap(),
            set.len(&tx).unwrap(),
            map.len(&tx).unwrap()
        ),
        (0, 0, 0)
    );
    assert!(
        list.is_empty(&tx).unwrap() && set.is_empty(&tx).unwrap() && map.is_empty(&tx).unwrap()
    );
    assert_eq!(
        (list.get(&tx, 0).unwrap(), set.get(&tx, 0).unwrap()),
        (None, None)
    );
    assert!(!list.contains(&tx, &3).unwrap() && !set.contains(&tx, &3).unwrap());
    assert_eq!(
        (
            list.index_of(&tx, &3).unwrap(),
            set.index_of(&tx, &3).unwrap()
        ),
        (None, None)
    );
    assert!(!list.remove(&mut tx, &3).unwrap() && !set.remove(&mut tx, &3).unwrap());
    assert!(all(list.iter(&tx)).is_empty() && all(set.range(&tx, 0..0)).is_empty());
    assert_eq!(
        (map.get(&tx, &3).unwrap(), map.get_at(&tx, 0).unwrap()),
        (None, None)
    );
    assert_eq!(map.remove(&mut tx, &3).unwrap(), None);
    assert!(all(map.iter(&tx)).is_empty() && all(map.range(&tx, 5..)).is_empty());
    list.insert(&mut tx, &3).unwrap();
    assert!(set.insert(&mut tx, &3).unwrap());
    assert_eq!(map.insert(&mut tx, &3, &4).unwrap(), None);
    assert!(list.remove(&mut tx, &3).unwrap() && set.remove(&mut tx, &3).unwrap());
    assert_eq!(map.remove(&mut tx, &3).unwrap(), Some(4));
    for key in 1..=3 {
        assert_eq!(tx.len(rk(key)).unwrap(), 0, "record {key} is gone");
    }
}

/// A value whose order looks at its key alone, so that equal values can differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Tagged {
    key: u8,
    tag: u8,
}

impl Ord for Tagged {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key.cmp(&other.key)
    }
}

impl PartialOrd for Tagged {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl FixedWidth for Tagged {
    const WIDTH: usize = 2;

    fn encode(&self, out: &mut [u8]) {
        out.copy_from_slice(&[self.key, self.tag]);
    }

    fn decode(bytes: &[u8]) -> Self {
        Tagged {
            key: bytes[0],
            tag: bytes[1],
        }
    }
}

#[test]
fn equal_values_stay_in_the_order_they_came() {
    let (_c, _magoi, db) = setup("coll_sorted_equal", PLAIN);
    let list: SortedList<Tagged> = SortedList::at(rk(1));
    let set: SortedSet<Tagged> = SortedSet::at(rk(2));
    let t = |key, tag| Tagged { key, tag };
    let mut tx = db.begin().unwrap();
    for v in [t(1, 1), t(1, 2), t(0, 3), t(1, 3), t(2, 4)] {
        list.insert(&mut tx, &v).unwrap();
        set.insert(&mut tx, &v).unwrap();
    }
    let tags = |s: &Tx<Sim>, list: SortedList<Tagged>| -> Vec<u8> {
        all(list.iter(s)).iter().map(|v| v.tag).collect()
    };
    assert_eq!(tags(&tx, list), [3, 1, 2, 3, 4]);
    assert_eq!(list.index_of(&tx, &t(1, 0)).unwrap(), Some(1));
    // The first equal one goes; in a set, the first inserted stays.
    assert!(list.remove(&mut tx, &t(1, 0)).unwrap());
    assert_eq!(tags(&tx, list), [3, 2, 3, 4]);
    let set_tags: Vec<u8> = all(set.iter(&tx)).iter().map(|v| v.tag).collect();
    assert_eq!(set_tags, [3, 1, 4]);
}
