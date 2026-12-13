//! `DelimitedList`: the search against a linear scan of random records, a model test
//! against a sorted `Vec` of byte strings, the cost of a search, the limit, and the
//! malformed, empty and offset cases.

use std::cmp::Ordering;

use super::support::{Model, Sim, err, run, setup};
use crate::collections::codec::counter;
use crate::collections::*;
use crate::engine::{Edit, Snapshot, Store};
use crate::model::named;
use crate::test_support::{PLAIN, Rng, rk};

/// The entries are ordered by their first byte alone, the empty entry first, and equal
/// ones in the order they came: so an entry can be replaced by another with the same
/// first byte, and duplicates are common.
fn order(entry: &[u8]) -> Option<u8> {
    entry.first().copied()
}

fn by(target: Option<u8>) -> impl FnMut(&[u8]) -> Result<Ordering, Error> {
    move |entry| Ok(order(entry).cmp(&target))
}

/// A random entry: mostly short, sometimes empty, sometimes longer than the scan's
/// piece of 256 bytes. No byte is `0xFF`, and the first is one of a few.
fn entry(rng: &mut Rng) -> Vec<u8> {
    let len = match rng.below(10) {
        0 => 0,
        1 => 1,
        2 => 250 + rng.below(400),
        _ => rng.upto(12),
    };
    let mut entry: Vec<u8> = (0..len).map(|_| rng.below(0xFF) as u8).collect();
    if let Some(first) = entry.first_mut() {
        *first = rng.below(8) as u8 * 30;
    }
    entry
}

fn record(entries: &[Vec<u8>]) -> Vec<u8> {
    entries
        .iter()
        .flat_map(|e| e.iter().copied().chain([0xFF]))
        .collect()
}

fn offset_of(entries: &[Vec<u8>], i: usize) -> u64 {
    entries[..i].iter().map(|e| e.len() as u64 + 1).sum()
}

/// What `search_by` and `upper_bound_by` should give, by a linear scan.
fn scan(entries: &[Vec<u8>], target: Option<u8>) -> (EntrySearch, u64) {
    let lower = entries.partition_point(|e| order(e) < target);
    let upper = entries.partition_point(|e| order(e) <= target);
    let offset = offset_of(entries, lower);
    let search = match entries.get(lower) {
        Some(e) if order(e) == target => EntrySearch::Found {
            offset,
            entry: e.clone(),
        },
        _ => EntrySearch::Missing { offset },
    };
    (search, offset_of(entries, upper))
}

fn targets(rng: &mut Rng) -> Vec<Option<u8>> {
    let mut targets = vec![None, Some(0), Some(210), Some(255)];
    targets.extend((0..6).map(|_| Some(rng.below(256) as u8)));
    targets.extend((0..4).map(|_| Some(rng.below(8) as u8 * 30)));
    targets
}

#[test]
fn the_search_agrees_with_a_linear_scan() {
    let (_c, _magoi, db) = setup("coll_delimited_scan", PLAIN);
    let list = DelimitedList::at(rk(1));
    let mut rng = Rng::new(11);
    let mut tx = db.begin().unwrap();
    let mut shapes: Vec<Vec<Vec<u8>>> = vec![
        vec![],
        vec![vec![]],
        vec![vec![30]],
        vec![vec![], vec![], vec![]],
        (0..20).map(|i| vec![i * 12]).collect(),
        vec![vec![0; 600], vec![30], vec![60; 700]],
    ];
    for _ in 0..150 {
        let n = rng.upto(25) as usize;
        let mut entries: Vec<Vec<u8>> = (0..n).map(|_| entry(&mut rng)).collect();
        entries.sort_by_key(|e| order(e));
        shapes.push(entries);
    }
    for entries in &shapes {
        tx.put(rk(1), &record(entries)).unwrap();
        for target in targets(&mut rng) {
            let (want, want_upper) = scan(entries, target);
            assert_eq!(list.search_by(&tx, by(target)).unwrap(), want, "{target:?}");
            assert_eq!(list.upper_bound_by(&tx, by(target)).unwrap(), want_upper);
        }
    }
}

#[test]
fn a_search_lands_on_a_delimiter() {
    // Entries of one byte: half of the bytes are `0xFF`, and the middle is one.
    let (_c, _magoi, db) = setup("coll_delimited_mid", PLAIN);
    let list = DelimitedList::at(rk(1));
    let mut tx = db.begin().unwrap();
    for n in 1..12u8 {
        let entries: Vec<Vec<u8>> = (0..n).map(|i| vec![i]).collect();
        tx.put(rk(1), &record(&entries)).unwrap();
        for target in 0..=n {
            let place = list.search_by(&tx, |e| Ok(e[0].cmp(&target))).unwrap();
            assert_eq!(place.offset(), 2 * u64::from(target));
            assert_eq!(place.is_found(), target < n);
        }
    }
}

struct Delimited {
    list: DelimitedList,
    want: Vec<Vec<u8>>,
}

impl Model for Delimited {
    fn step(&mut self, tx: &mut impl Edit, rng: &mut Rng) {
        let n = self.want.len();
        match rng.below(6) {
            0 | 1 => {
                let e = entry(rng);
                let at = self.list.upper_bound_by(&*tx, by(order(&e))).unwrap();
                let i = self.want.partition_point(|w| order(w) <= order(&e));
                assert_eq!(at, offset_of(&self.want, i));
                self.list.insert_at(tx, at, &e).unwrap();
                self.want.insert(i, e);
            }
            2 => {
                let target = order(&entry(rng));
                let (want, _) = scan(&self.want, target);
                let place = self.list.search_by(&*tx, by(target)).unwrap();
                assert_eq!(place, want);
                if let EntrySearch::Found { offset, entry } = place {
                    assert_eq!(self.list.remove_at(tx, offset).unwrap(), entry);
                    let i = self.want.partition_point(|w| order(w) < target);
                    self.want.remove(i);
                }
            }
            3 if n > 0 => {
                // Another entry with the same first byte, so the order holds.
                let i = rng.below(n as u64) as usize;
                let mut e = entry(rng);
                match (self.want[i].first(), e.first_mut()) {
                    (Some(&first), Some(slot)) => *slot = first,
                    (Some(&first), None) => e.push(first),
                    (None, _) => e.clear(),
                }
                let offset = offset_of(&self.want, i);
                let old = self.list.replace_at(tx, offset, &e).unwrap();
                assert_eq!(old, std::mem::replace(&mut self.want[i], e));
            }
            4 if n > 0 => {
                let i = rng.below(n as u64) as usize;
                let offset = offset_of(&self.want, i);
                let got = self.list.get_at(&*tx, offset).unwrap();
                assert_eq!(got.as_ref(), Some(&self.want[i]));
                let from: Vec<_> = self
                    .list
                    .iter_from(&*tx, offset)
                    .unwrap()
                    .map(Result::unwrap)
                    .collect();
                let want: Vec<_> = (i..n)
                    .map(|j| (offset_of(&self.want, j), self.want[j].clone()))
                    .collect();
                assert_eq!(from, want);
            }
            _ => {
                let end = offset_of(&self.want, n);
                assert_eq!(self.list.get_at(&*tx, end).unwrap(), None);
                assert_eq!(self.list.iter_from(&*tx, end).unwrap().count(), 0);
                if let Some(i) = (0..n).find(|&i| !self.want[i].is_empty()) {
                    let inside = offset_of(&self.want, i) + 1;
                    let not = Error::NotAnEntry { offset: inside };
                    assert_eq!(err(self.list.get_at(&*tx, inside)), not);
                    assert_eq!(err(self.list.remove_at(tx, inside)), not);
                }
            }
        }
    }

    fn check<S: Snapshot<Store = Store<Sim>>>(&self, s: &S, _: &mut Rng) {
        let entries: Vec<Vec<u8>> = self
            .list
            .iter_from(s, 0)
            .unwrap()
            .map(|e| e.unwrap().1)
            .collect();
        assert_eq!(entries, self.want);
        assert_eq!(self.list.is_empty(s).unwrap(), self.want.is_empty());
    }
}

#[test]
fn a_delimited_list_matches_a_sorted_vec() {
    for (seed, kind) in [(1, PLAIN), (2, named::KIND)] {
        let mut model = Delimited {
            list: DelimitedList::at(rk(1)),
            want: Vec::new(),
        };
        run(
            &format!("coll_delimited_model_{seed}"),
            kind,
            seed,
            6,
            40,
            &mut model,
        );
        assert!(model.want.len() > 15, "{}", model.want.len());
    }
}

#[test]
fn a_search_reads_its_entries_and_two_pieces_a_turn() {
    let (_c, _magoi, db) = setup("coll_delimited_costs", PLAIN);
    let list = DelimitedList::at(rk(1));
    let mut rng = Rng::new(4);
    let mut tx = db.begin().unwrap();
    for _ in 0..40 {
        let n = rng.upto(300) as usize;
        let mut entries: Vec<Vec<u8>> = (0..n).map(|_| entry(&mut rng)).collect();
        entries.sort_by_key(|e| order(e));
        let bytes = record(&entries);
        let longest = entries.iter().map(Vec::len).max().unwrap_or(0) as u64;
        tx.put(rk(1), &bytes).unwrap();
        let b = bytes.len() as u64;
        for target in targets(&mut rng) {
            counter::take();
            let mut calls = 0;
            list.search_by(&tx, |e| {
                calls += 1;
                Ok(order(e).cmp(&target))
            })
            .unwrap();
            let read = counter::take();
            let turns = if b == 0 { 0 } else { u64::from(b.ilog2()) + 1 };
            assert!(calls <= turns, "{b} bytes: {calls} calls");
            assert_eq!(read.opens, 1);
            // The last byte, then each turn its entry and at most two pieces.
            assert!(read.bytes <= 1 + calls * (longest + 512), "{read:?}");
        }
    }
}

#[test]
fn the_limit_is_checked_on_insert_only() {
    let (_c, _magoi, db) = setup("coll_delimited_limit", PLAIN);
    let wide = DelimitedList::at(rk(1)).max_entry_len(10);
    let narrow = wide.max_entry_len(4);
    assert_eq!(DelimitedList::at(rk(1)).entry_limit(), 1024);
    let mut tx = db.begin().unwrap();
    narrow.insert_at(&mut tx, 0, b"abcd").unwrap();
    assert_eq!(
        err(narrow.insert_at(&mut tx, 0, b"abcde")),
        Error::EntryTooLong { len: 5, limit: 4 }
    );
    wide.insert_at(&mut tx, 5, b"wxyz-long").unwrap();
    assert_eq!(
        err(wide.insert_at(&mut tx, 0, b"a\xFFb")),
        Error::ReservedByte
    );
    assert_eq!(
        err(wide.replace_at(&mut tx, 0, b"a\xFF")),
        Error::ReservedByte
    );
    // Put in under the wider limit, found and read under the narrower one.
    let place = narrow
        .search_by(&tx, |e| Ok(e.cmp(b"wxyz-long".as_slice())))
        .unwrap();
    let want = EntrySearch::Found {
        offset: 5,
        entry: b"wxyz-long".to_vec(),
    };
    assert_eq!(place, want);
    assert_eq!(narrow.get_at(&tx, 5).unwrap().unwrap(), b"wxyz-long");
    assert_eq!(tx.get(rk(1)).unwrap(), b"abcd\xFFwxyz-long\xFF");
}

#[test]
fn malformed_and_empty_records() {
    let (_c, _magoi, db) = setup("coll_delimited_malformed", PLAIN);
    let list = DelimitedList::at(rk(1));
    let mut tx = db.begin().unwrap();
    // Empty: a missing record.
    assert!(list.is_empty(&tx).unwrap());
    assert_eq!(
        list.search_by(&tx, |_| unreachable!()).unwrap(),
        EntrySearch::Missing { offset: 0 }
    );
    assert_eq!(list.upper_bound_by(&tx, |_| unreachable!()).unwrap(), 0);
    assert_eq!(list.get_at(&tx, 0).unwrap(), None);
    assert_eq!(list.iter_from(&tx, 0).unwrap().count(), 0);
    assert_eq!(err(list.get_at(&tx, 1)), Error::NotAnEntry { offset: 1 });
    assert_eq!(
        err(list.remove_at(&mut tx, 0)),
        Error::NotAnEntry { offset: 0 }
    );
    // The empty entry is an entry.
    list.insert_at(&mut tx, 0, b"").unwrap();
    assert!(!list.is_empty(&tx).unwrap());
    assert_eq!(list.get_at(&tx, 0).unwrap(), Some(vec![]));
    assert_eq!(list.remove_at(&mut tx, 0).unwrap(), b"");
    assert_eq!(tx.len(rk(1)).unwrap(), 0, "the record is gone");

    // No final 0xFF.
    tx.put(rk(1), b"ab\xFFcd").unwrap();
    let malformed = |result: Result<(), Error>| match result {
        Err(Error::Malformed { key, .. }) => assert_eq!(key, rk(1)),
        other => panic!("not malformed: {other:?}"),
    };
    malformed(list.search_by(&tx, |_| Ok(Ordering::Less)).map(drop));
    malformed(list.upper_bound_by(&tx, |_| Ok(Ordering::Less)).map(drop));
    malformed(list.get_at(&tx, 3).map(drop));
    malformed(list.get_at(&tx, 5).map(drop));
    malformed(list.iter_from(&tx, 5).map(drop));
    malformed(
        list.iter_from(&tx, 0)
            .unwrap()
            .try_for_each(|e| e.map(drop)),
    );
    malformed(list.insert_at(&mut tx, 5, b"x"));
    malformed(list.remove_at(&mut tx, 3).map(drop));
    let first = list.iter_from(&tx, 0).unwrap().next().unwrap().unwrap();
    assert_eq!(first, (0, b"ab".to_vec()));
    assert_eq!(tx.get(rk(1)).unwrap(), b"ab\xFFcd", "nothing was changed");
}

#[test]
fn calls_by_offset_read_their_entry_and_one_piece_at_most() {
    let (_c, _magoi, db) = setup("coll_delimited_offset_costs", PLAIN);
    let list = DelimitedList::at(rk(1));
    // 2,000 short entries in byte order, one of them 606 bytes long.
    let mut entries: Vec<Vec<u8>> = (0..2000).map(|i| format!("e{i:05}").into_bytes()).collect();
    entries[1000].extend(std::iter::repeat_n(b'x', 600));
    let bytes = record(&entries);
    let b = bytes.len() as u64;
    let mut tx = db.begin().unwrap();
    tx.put(rk(1), &bytes).unwrap();
    let check = |opens, edits, most: u64| {
        let read = counter::take();
        assert_eq!((read.opens, read.edits), (opens, edits), "{read:?}");
        assert!(read.bytes <= most, "{read:?}, at most {most}");
    };
    let mut rng = Rng::new(15);
    for i in (0..30)
        .map(|_| rng.below(2000) as usize)
        .chain([0, 1000, 1999])
    {
        let (offset, e) = (offset_of(&entries, i), entries[i].clone());
        // The byte before the offset, then the entry and at most one piece past it.
        let most = 1 + e.len() as u64 + 256;
        counter::take();
        assert_eq!(list.get_at(&tx, offset).unwrap().as_ref(), Some(&e));
        check(1, 0, most);
        assert_eq!(list.replace_at(&mut tx, offset, &e).unwrap(), e);
        check(1, 2, most);
        assert_eq!(list.remove_at(&mut tx, offset).unwrap(), e);
        check(1, 1, most);
        list.insert_at(&mut tx, offset, &e).unwrap();
        check(1, 1, 1);
        // The first entry from here reads one piece at most.
        let first = list
            .iter_from(&tx, offset)
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(first, (offset, e.clone()));
        check(1, 0, 1 + 4096);
        let at = list
            .upper_bound_by(&tx, |entry| Ok(entry.cmp(e.as_slice())))
            .unwrap();
        assert_eq!(at, offset + e.len() as u64 + 1);
        check(1, 0, 1 + (u64::from(b.ilog2()) + 1) * (606 + 512));
    }
    // The whole record, in pieces of 4,096 bytes.
    counter::take();
    let read_back: Vec<Vec<u8>> = list
        .iter_from(&tx, 0)
        .unwrap()
        .map(|e| e.unwrap().1)
        .collect();
    assert_eq!(read_back, entries);
    let read = counter::take();
    assert_eq!((read.reads, read.bytes), (b.div_ceil(4096), b));
}
