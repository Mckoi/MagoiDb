//! `FixedList`: a model test against a `Vec`, the cost of a search, and the
//! malformed, empty and out-of-range cases.

use std::cmp::Ordering;
use std::ops::Bound;

use super::support::{Sim, all, err, probes, setup};
use crate::collections::codec::counter;
use crate::collections::*;
use crate::engine::{Edit, Snapshot, Tx};
use crate::test_support::{PLAIN, Rng, rk};

/// Checks both lists against their models, whole and in a random range.
fn check(
    s: &impl Snapshot,
    rng: &mut Rng,
    list: FixedList<u32>,
    want: &[u32],
    sorted: FixedList<u16>,
    want_sorted: &[u16],
) {
    assert_eq!(all(list.iter(s)), want);
    assert_eq!(list.len(s).unwrap(), want.len() as u64);
    assert_eq!(list.is_empty(s).unwrap(), want.is_empty());
    assert_eq!(all(sorted.iter(s)), want_sorted);
    let a = rng.upto(want.len() as u64);
    let b = a + rng.upto(want.len() as u64 - a);
    let (from, to) = (a as usize, b as usize);
    assert_eq!(all(list.range(s, a..b)), &want[from..to]);
    let reversed = |slice: &[u32]| slice.iter().rev().copied().collect::<Vec<_>>();
    assert_eq!(all(list.range_rev(s, a..b)), reversed(&want[from..to]));
    if a < b {
        let bounds = (Bound::Excluded(a), Bound::Included(b - 1));
        assert_eq!(all(list.range(s, bounds)), &want[from + 1..to]);
        assert_eq!(
            all(list.range_rev(s, bounds)),
            reversed(&want[from + 1..to])
        );
    }
}

/// One random call on the lists and their models.
fn step(
    tx: &mut impl Edit,
    rng: &mut Rng,
    list: FixedList<u32>,
    want: &mut Vec<u32>,
    sorted: FixedList<u16>,
    want_sorted: &mut Vec<u16>,
) {
    let n = want.len() as u64;
    match rng.below(8) {
        0 => {
            let v = rng.next() as u32;
            list.push(tx, &v).unwrap();
            want.push(v);
        }
        1 => {
            let (i, v) = (rng.upto(n), rng.next() as u32);
            list.insert_at(tx, i, &v).unwrap();
            want.insert(i as usize, v);
        }
        2 if n > 0 => {
            let i = rng.below(n);
            assert_eq!(list.remove_at(tx, i).unwrap(), want.remove(i as usize));
        }
        3 if n > 0 => {
            let (i, v) = (rng.below(n), rng.next() as u32);
            list.set(tx, i, &v).unwrap();
            want[i as usize] = v;
        }
        4 => {
            let i = rng.upto(n);
            assert_eq!(list.get(&*tx, i).unwrap(), want.get(i as usize).copied());
        }
        5 => {
            // Duplicates are likely: a lower and an upper bound, and an insert after
            // the equal ones.
            let v = rng.below(40) as u16;
            let lower = want_sorted.partition_point(|e| *e < v);
            let upper = want_sorted.partition_point(|e| *e <= v);
            let found = sorted.search_by(&*tx, |e| Ok(e.cmp(&v))).unwrap();
            let want_found = if lower < upper {
                Search::Found(lower as u64)
            } else {
                Search::Missing(lower as u64)
            };
            assert_eq!(found, want_found);
            let at = sorted.upper_bound_by(&*tx, |e| Ok(e.cmp(&v))).unwrap();
            assert_eq!(at, upper as u64);
            sorted.insert_at(tx, at, &v).unwrap();
            want_sorted.insert(upper, v);
        }
        6 => {
            let v = rng.below(40) as u16;
            if let Search::Found(i) = sorted.search_by(&*tx, |e| Ok(e.cmp(&v))).unwrap() {
                assert_eq!(sorted.remove_at(tx, i).unwrap(), v);
                want_sorted.remove(i as usize);
            }
        }
        _ => {
            let out = |index| Error::OutOfRange { index, len: n };
            let v = 0;
            assert_eq!(err(list.insert_at(tx, n + 1, &v)), out(n + 1));
            assert_eq!(err(list.remove_at(tx, n)), out(n));
            assert_eq!(err(list.set(tx, n, &v)), out(n));
            assert_eq!(err(list.range(&*tx, ..=n)), out(n));
            assert_eq!(err(list.range(&*tx, ..n + 1)), out(n + 1));
        }
    }
}

#[test]
fn a_fixed_list_matches_a_vec() {
    for seed in [1, 2, 3] {
        let (_c, _magoi, db) = setup(&format!("coll_fixed_model_{seed}"), PLAIN);
        let mut rng = Rng::new(seed);
        let list: FixedList<u32> = FixedList::at(rk(1));
        let sorted: FixedList<u16> = FixedList::at(rk(2));
        let (mut want, mut want_sorted) = (Vec::new(), Vec::new());
        for _ in 0..6 {
            let mut tx = db.begin().unwrap();
            for _ in 0..40 {
                step(&mut tx, &mut rng, list, &mut want, sorted, &mut want_sorted);
                check(&tx, &mut rng, list, &want, sorted, &want_sorted);
            }
            let head = tx.commit().unwrap();
            let view = db.view_at(head.index).unwrap();
            check(&view, &mut rng, list, &want, sorted, &want_sorted);
        }
        assert!(want.len() > 15 && want_sorted.len() > 15, "the lists grew");
    }
}

#[test]
fn a_search_reads_its_probes_and_at_most_one_piece() {
    let (_c, _magoi, db) = setup("coll_fixed_costs", PLAIN);
    let sizes = [0u64, 1, 2, 3, 7, 8, 100, 511, 512, 513, 2000];
    // Slots hold 0, 2, 4, ...: odd numbers are missing.
    let mut tx = db.begin().unwrap();
    for (k, &n) in sizes.iter().enumerate() {
        let bytes: Vec<u8> = (0..n).flat_map(|i| (2 * i).to_be_bytes()).collect();
        tx.put(rk(k as u128 + 1), &bytes).unwrap();
    }
    tx.commit().unwrap();
    let view = db.view().unwrap();
    let mut rng = Rng::new(5);
    for (k, &n) in sizes.iter().enumerate() {
        let list: FixedList<u64> = FixedList::at(rk(k as u128 + 1));
        let mut targets = vec![0, 1, 2 * n, 2 * n + 1, n, n + 1];
        targets.extend((0..20).map(|_| rng.upto(2 * n + 1)));
        for target in targets {
            for upper in [false, true] {
                counter::take();
                let mut calls = 0;
                let cmp = |e: &u64| {
                    calls += 1;
                    Ok(e.cmp(&target))
                };
                let (index, found) = if upper {
                    (list.upper_bound_by(&view, cmp).unwrap(), false)
                } else {
                    let place = list.search_by(&view, cmp).unwrap();
                    (place.index(), place.is_found())
                };
                let read = counter::take();
                let want = if upper {
                    target / 2 + 1
                } else {
                    target.div_ceil(2)
                };
                assert_eq!(index, want.min(n), "n {n}, target {target}, upper {upper}");
                assert_eq!(found, !upper && target % 2 == 0 && target < 2 * n);
                assert!(calls <= probes(n), "n {n}: {calls} calls");
                assert_eq!(read.opens, 1);
                assert!(read.bytes <= calls * 8 + 4096, "n {n}: {read:?}");
                if n > 1000 {
                    // Well over a piece: most probes read one slot each.
                    assert!(read.reads > 2, "n {n}: {read:?}");
                }
            }
        }
        counter::take();
        assert_eq!(list.len(&view).unwrap(), n);
        assert_eq!(
            list.get(&view, n / 2).unwrap(),
            (n > 0).then_some(n / 2 * 2)
        );
        let read = counter::take();
        assert_eq!((read.opens, read.bytes), (2, if n > 0 { 8 } else { 0 }));
    }
}

#[test]
fn a_record_not_a_whole_number_of_slots_is_malformed() {
    let (_c, _magoi, db) = setup("coll_fixed_malformed", PLAIN);
    let list: FixedList<u64> = FixedList::at(rk(1));
    let mut tx = db.begin().unwrap();
    tx.put(rk(1), &[7; 17]).unwrap();
    let malformed = |result: Result<(), Error>| match result {
        Err(Error::Malformed { key, .. }) => assert_eq!(key, rk(1)),
        other => panic!("not malformed: {other:?}"),
    };
    malformed(list.len(&tx).map(drop));
    malformed(list.is_empty(&tx).map(drop));
    malformed(list.get(&tx, 0).map(drop));
    malformed(list.iter(&tx).map(drop));
    malformed(list.range(&tx, 0..1).map(drop));
    malformed(list.search_by(&tx, |_| Ok(Ordering::Less)).map(drop));
    malformed(list.upper_bound_by(&tx, |_| Ok(Ordering::Less)).map(drop));
    malformed(list.insert_at(&mut tx, 0, &1));
    malformed(list.push(&mut tx, &1));
    malformed(list.set(&mut tx, 0, &1));
    malformed(list.remove_at(&mut tx, 0).map(drop));
    assert_eq!(tx.len(rk(1)).unwrap(), 17, "nothing was changed");
}

#[test]
fn an_empty_list_is_a_missing_record() {
    let (_c, _magoi, db) = setup("coll_fixed_empty", PLAIN);
    let list: FixedList<u32> = FixedList::at(rk(1));
    let mut tx = db.begin().unwrap();
    assert_eq!(list.len(&tx).unwrap(), 0);
    assert!(list.is_empty(&tx).unwrap());
    assert_eq!(list.get(&tx, 0).unwrap(), None);
    assert!(all(list.iter(&tx)).is_empty());
    assert!(all(list.range(&tx, 0..0)).is_empty());
    assert_eq!(
        list.search_by(&tx, |_| unreachable!()).unwrap(),
        Search::Missing(0)
    );
    assert_eq!(list.upper_bound_by(&tx, |_| unreachable!()).unwrap(), 0);
    assert_eq!(
        err(list.remove_at(&mut tx, 0)),
        Error::OutOfRange { index: 0, len: 0 }
    );
    assert_eq!(
        err(list.insert_at(&mut tx, 1, &5)),
        Error::OutOfRange { index: 1, len: 0 }
    );
    // A range that starts past its end is empty, not an error.
    list.push(&mut tx, &5).unwrap();
    list.push(&mut tx, &6).unwrap();
    #[allow(clippy::reversed_empty_ranges)]
    let backwards = 2..1;
    assert!(all(list.range(&tx, backwards)).is_empty());
    assert_eq!(list.remove_at(&mut tx, 0).unwrap(), 5);
    assert_eq!(list.remove_at(&mut tx, 0).unwrap(), 6);
    assert_eq!(tx.len(rk(1)).unwrap(), 0);
    tx.commit().unwrap();
    let view = db.view().unwrap();
    assert_eq!(view.keys(..).count(), 0, "the record is gone");
    assert!(list.is_empty(&view).unwrap());
}

/// `n` slots of `u64` from 0, and the same numbers in slots of three bytes, which do
/// not divide a piece of 4,096 bytes.
fn put_pieces(tx: &mut Tx<Sim>, n: u64) -> Vec<[u8; 3]> {
    let bytes: Vec<u8> = (0..n).flat_map(|i| i.to_be_bytes()).collect();
    tx.put(rk(1), &bytes).unwrap();
    let narrow: Vec<[u8; 3]> = (0..n)
        .map(|i| {
            let b = (i as u32).to_be_bytes();
            [b[1], b[2], b[3]]
        })
        .collect();
    tx.put(rk(2), narrow.as_flattened()).unwrap();
    narrow
}

#[test]
fn iterators_read_forward_in_pieces_of_at_most_4096_bytes() {
    let (_c, _magoi, db) = setup("coll_fixed_pieces", PLAIN);
    let list: FixedList<u64> = FixedList::at(rk(1));
    let narrow: FixedList<[u8; 3]> = FixedList::at(rk(2));
    let n = 2000;
    let mut tx = db.begin().unwrap();
    let want_narrow = put_pieces(&mut tx, n);
    tx.commit().unwrap();
    let view = db.view().unwrap();

    // 16,000 bytes: pieces of 512 slots.
    counter::take();
    assert_eq!(all(list.iter(&view)), (0..n).collect::<Vec<_>>());
    let read = counter::take();
    assert_eq!((read.opens, read.reads, read.bytes), (1, 4, n * 8));
    // The first element alone reads one piece.
    let mut iter = list.iter(&view).unwrap();
    assert_eq!(iter.next().unwrap().unwrap(), 0);
    drop(iter);
    let read = counter::take();
    assert_eq!((read.reads, read.bytes), (1, 4096));
    // A range that starts and ends inside pieces: 1,200 slots.
    assert_eq!(
        all(list.range(&view, 700..1900)),
        (700..1900).collect::<Vec<_>>()
    );
    let read = counter::take();
    assert_eq!((read.reads, read.bytes), (3, 1200 * 8));
    // Pieces of 1,365 slots of three bytes, 4,095 bytes.
    assert_eq!(all(narrow.iter(&view)), want_narrow);
    let read = counter::take();
    assert_eq!((read.reads, read.bytes), (2, n * 3));
    assert_eq!(
        all(narrow.range(&view, 1364..1367)),
        &want_narrow[1364..1367]
    );
}

/// `range_rev` gives what `range` gives, reversed, reading backward in the same
/// pieces: from the range's end, each piece the one that ends where the last began.
#[test]
fn range_rev_reads_backward_in_the_same_pieces() {
    let (_c, _magoi, db) = setup("coll_fixed_pieces_rev", PLAIN);
    let list: FixedList<u64> = FixedList::at(rk(1));
    let narrow: FixedList<[u8; 3]> = FixedList::at(rk(2));
    let n = 2000;
    let mut tx = db.begin().unwrap();
    let want_narrow = put_pieces(&mut tx, n);
    tx.commit().unwrap();
    let view = db.view().unwrap();
    counter::take();
    assert_eq!(
        all(list.range_rev(&view, ..)),
        (0..n).rev().collect::<Vec<_>>()
    );
    let read = counter::take();
    assert_eq!((read.opens, read.reads, read.bytes), (1, 4, n * 8));
    // The last element alone reads one piece, the one that ends at it.
    let mut iter = list.range_rev(&view, ..1500).unwrap();
    assert_eq!(iter.next().unwrap().unwrap(), 1499);
    drop(iter);
    let read = counter::take();
    assert_eq!((read.reads, read.bytes), (1, 4096));
    // Across a piece's edge, one slot either side of it, and at both ends.
    for (from, to) in [
        (700, 1900),
        (0, 512),
        (0, 513),
        (1, 513),
        (1487, 2000),
        (1999, 2000),
        (5, 5),
    ] {
        let want: Vec<u64> = (from..to).rev().collect();
        assert_eq!(all(list.range_rev(&view, from..to)), want, "{from}..{to}");
        let read = counter::take();
        let pieces = (to - from).div_ceil(512);
        assert_eq!(
            (read.reads, read.bytes),
            (pieces, (to - from) * 8),
            "{from}..{to}"
        );
    }
    // Slots that do not divide a piece: 1,365 of three bytes.
    let mut want: Vec<[u8; 3]> = want_narrow.clone();
    want.reverse();
    assert_eq!(all(narrow.range_rev(&view, ..)), want);
    let read = counter::take();
    assert_eq!((read.reads, read.bytes), (2, n * 3));
    for (from, to) in [(0, 1366), (634, 2000), (633, 1999), (1364, 1367)] {
        let want: Vec<[u8; 3]> = want_narrow[from..to].iter().rev().copied().collect();
        assert_eq!(
            all(narrow.range_rev(&view, from as u64..to as u64)),
            want,
            "{from}..{to}"
        );
    }
    // A range refused as `range` refuses it, and one that starts past its end empty.
    assert_eq!(
        err(list.range_rev(&view, ..=n)),
        Error::OutOfRange { index: n, len: n }
    );
    #[allow(clippy::reversed_empty_ranges)]
    let backwards = 9..3;
    assert!(all(list.range_rev(&view, backwards)).is_empty());
}

#[test]
fn edits_by_index_read_one_slot_at_most() {
    let (_c, _magoi, db) = setup("coll_fixed_edit_costs", PLAIN);
    let list: FixedList<u64> = FixedList::at(rk(1));
    let mut tx = db.begin().unwrap();
    put_pieces(&mut tx, 2000);
    let counts = |opens, bytes, edits| {
        let read = counter::take();
        assert_eq!(
            (read.opens, read.bytes, read.edits),
            (opens, bytes, edits),
            "{read:?}"
        );
    };
    counter::take();
    // A length, then an overwrite: one walk and one edit.
    list.set(&mut tx, 1000, &7).unwrap();
    counts(1, 0, 1);
    assert_eq!(list.remove_at(&mut tx, 1000).unwrap(), 7);
    counts(1, 8, 1);
    list.insert_at(&mut tx, 5, &9).unwrap();
    counts(1, 0, 1);
    list.push(&mut tx, &10).unwrap();
    counts(1, 0, 1);
    assert_eq!(list.get(&tx, 5).unwrap(), Some(9));
    counts(1, 8, 0);
    assert_eq!(list.len(&tx).unwrap(), 2001);
    counts(1, 0, 0);
}
