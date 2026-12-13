//! The string collections: a model test of the four against a `Vec` and `BTreeMap`s,
//! duplicates under a collation, the limit, the malformed and empty cases, and the
//! 7-bit keys.

use std::collections::BTreeMap;

use super::support::{Model, Sim, all, err, run, setup};
use crate::collections::codec::{counter, decode_key, encode_key};
use crate::collections::*;
use crate::engine::{Edit, RecordKey, Snapshot, Store, Tx};
use crate::model::named;
use crate::test_support::{PLAIN, Rng, rk};

/// A short random string over a few letters of both cases and two that take more than
/// one byte, so that equal strings, and strings equal under a collation, are common.
fn word(rng: &mut Rng) -> String {
    const LETTERS: [&str; 7] = ["a", "A", "b", "B", "c", "é", "日"];
    (0..rng.upto(4))
        .map(|_| LETTERS[rng.below(LETTERS.len() as u64) as usize])
        .collect()
}

fn fold(s: &str) -> Vec<u8> {
    s.bytes().map(|b| b.to_ascii_lowercase()).collect()
}

fn key64(rng: &mut Rng) -> u64 {
    match rng.below(4) {
        0 => rng.below(20),
        1 => u64::MAX - rng.below(20),
        2 => 1 << rng.below(64),
        _ => rng.next(),
    }
}

struct Strings {
    set: CollatedStringSet<AsciiCaseInsensitive>,
    /// In the set's order; of strings equal under it, the first inserted.
    want_set: Vec<String>,
    list: CollatedStringList<Bytewise>,
    want_list: Vec<String>,
    map: StringStringMap,
    want_map: BTreeMap<String, String>,
    keyed: FixedKeyStringMap<u64>,
    want_keyed: BTreeMap<u64, String>,
}

impl Model for Strings {
    fn step(&mut self, tx: &mut impl Edit, rng: &mut Rng) {
        let w = word(rng);
        match rng.below(12) {
            0 | 1 => {
                let at = self.want_set.partition_point(|e| fold(e) < fold(&w));
                let new = self.want_set.get(at).is_none_or(|e| fold(e) != fold(&w));
                assert_eq!(self.set.insert(tx, &w).unwrap(), new);
                if new {
                    self.want_set.insert(at, w);
                }
            }
            2 => {
                let at = self.want_set.partition_point(|e| fold(e) < fold(&w));
                let there = self.want_set.get(at).is_some_and(|e| fold(e) == fold(&w));
                assert_eq!(self.set.contains(&*tx, &w).unwrap(), there);
                if rng.one_in(2) {
                    assert_eq!(self.set.remove(tx, &w).unwrap(), there);
                    if there {
                        self.want_set.remove(at);
                    }
                }
            }
            3 | 4 => {
                self.list.insert(tx, &w).unwrap();
                let at = self.want_list.partition_point(|e| *e <= w);
                self.want_list.insert(at, w);
            }
            5 => {
                let at = self.want_list.partition_point(|e| *e < w);
                let there = self.want_list.get(at) == Some(&w);
                assert_eq!(self.list.contains(&*tx, &w).unwrap(), there);
                assert_eq!(self.list.remove(tx, &w).unwrap(), there);
                if there {
                    self.want_list.remove(at);
                }
            }
            6 | 7 => {
                let v = word(rng);
                let old = self.map.insert(tx, &w, &v).unwrap();
                assert_eq!(old, self.want_map.insert(w, v));
            }
            8 => {
                assert_eq!(
                    self.map.get(&*tx, &w).unwrap(),
                    self.want_map.get(&w).cloned()
                );
                if rng.one_in(3) {
                    assert_eq!(self.map.remove(tx, &w).unwrap(), self.want_map.remove(&w));
                }
            }
            9 | 10 => {
                let k = key64(rng);
                let old = self.keyed.insert(tx, k, &w).unwrap();
                assert_eq!(old, self.want_keyed.insert(k, w));
            }
            _ => {
                let k = match self.want_keyed.keys().nth(rng.upto(5) as usize) {
                    Some(&k) if rng.one_in(2) => k,
                    _ => key64(rng),
                };
                assert_eq!(
                    self.keyed.get(&*tx, k).unwrap(),
                    self.want_keyed.get(&k).cloned()
                );
                if rng.one_in(3) {
                    assert_eq!(
                        self.keyed.remove(tx, k).unwrap(),
                        self.want_keyed.remove(&k)
                    );
                }
            }
        }
    }

    fn check<S: Snapshot<Store = Store<Sim>>>(&self, s: &S, rng: &mut Rng) {
        let from = word(rng);
        assert_eq!(all(self.set.iter(s)), self.want_set);
        let want: Vec<_> = self
            .want_set
            .iter()
            .filter(|e| fold(e) >= fold(&from))
            .cloned()
            .collect();
        assert_eq!(all(self.set.iter_from(s, &from)), want, "from {from:?}");
        assert_eq!(self.set.is_empty(s).unwrap(), self.want_set.is_empty());

        assert_eq!(all(self.list.iter(s)), self.want_list);
        let want: Vec<_> = self
            .want_list
            .iter()
            .filter(|e| **e >= from)
            .cloned()
            .collect();
        assert_eq!(all(self.list.iter_from(s, &from)), want);
        assert_eq!(self.list.is_empty(s).unwrap(), self.want_list.is_empty());

        let pairs = |m: &BTreeMap<String, String>| -> Vec<(String, String)> {
            m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        };
        assert_eq!(all(self.map.iter(s)), pairs(&self.want_map));
        let want: Vec<_> = self
            .want_map
            .range(from.clone()..)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(all(self.map.iter_from(s, &from)), want);
        assert_eq!(self.map.is_empty(s).unwrap(), self.want_map.is_empty());

        let want: Vec<_> = self
            .want_keyed
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        assert_eq!(all(self.keyed.iter(s)), want);
        let k = key64(rng);
        let want: Vec<_> = self
            .want_keyed
            .range(k..)
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        assert_eq!(all(self.keyed.iter_from(s, k)), want);
        assert_eq!(self.keyed.is_empty(s).unwrap(), self.want_keyed.is_empty());
    }
}

#[test]
fn the_string_collections_match_the_standard_ones() {
    for (seed, kind) in [(1, PLAIN), (2, named::KIND)] {
        let mut model = Strings {
            set: CollatedStringSet::at(rk(1), AsciiCaseInsensitive),
            want_set: Vec::new(),
            list: CollatedStringList::at(rk(2), Bytewise),
            want_list: Vec::new(),
            map: StringStringMap::at(rk(3)),
            want_map: BTreeMap::new(),
            keyed: FixedKeyStringMap::at(rk(4)),
            want_keyed: BTreeMap::new(),
        };
        run(
            &format!("coll_strings_model_{seed}"),
            kind,
            seed,
            6,
            50,
            &mut model,
        );
        let sizes = [
            model.want_set.len(),
            model.want_list.len(),
            model.want_map.len(),
            model.want_keyed.len(),
        ];
        assert!(sizes.iter().all(|&n| n > 10), "{sizes:?}");
    }
}

#[test]
fn duplicates_under_a_collation() {
    let (_c, _magoi, db) = setup("coll_strings_duplicates", PLAIN);
    let set = CollatedStringSet::at(rk(1), AsciiCaseInsensitive);
    let list = CollatedStringList::at(rk(2), AsciiCaseInsensitive);
    let mut tx = db.begin().unwrap();
    assert!(set.insert(&mut tx, "a").unwrap());
    assert!(!set.insert(&mut tx, "A").unwrap());
    assert_eq!(all(set.iter(&tx)), ["a"]);
    assert!(set.contains(&tx, "A").unwrap());
    // A list keeps equal strings in the order they came, and removes the first.
    for s in ["B", "a", "b", "A", "B"] {
        list.insert(&mut tx, s).unwrap();
    }
    assert_eq!(all(list.iter(&tx)), ["a", "A", "B", "b", "B"]);
    assert!(list.remove(&mut tx, "b").unwrap());
    assert_eq!(all(list.iter(&tx)), ["a", "A", "b", "B"]);
    assert_eq!(all(list.iter_from(&tx, "B")), ["b", "B"]);
    // A collation of one's own: a closure, here by length and then as bytes.
    let by_len = |a: &str, b: &str| a.len().cmp(&b.len()).then(a.cmp(b));
    let lengths = CollatedStringSet::at(rk(3), by_len);
    for s in ["ccc", "a", "bb", "a"] {
        lengths.insert(&mut tx, s).unwrap();
    }
    assert_eq!(all(lengths.iter(&tx)), ["a", "bb", "ccc"]);
    assert!(set.remove(&mut tx, "A").unwrap());
    assert!(set.is_empty(&tx).unwrap());
    assert_eq!(tx.len(rk(1)).unwrap(), 0, "the record is gone");
}

#[test]
fn the_limit_counts_the_whole_entry() {
    let (_c, _magoi, db) = setup("coll_strings_limit", PLAIN);
    let set = CollatedStringSet::at(rk(1), Bytewise).max_entry_len(3);
    let map = StringStringMap::at(rk(2)).max_entry_len(4);
    let keyed: FixedKeyStringMap<u32> = FixedKeyStringMap::at(rk(3)).max_entry_len(6);
    let mut tx = db.begin().unwrap();
    assert!(set.insert(&mut tx, "abc").unwrap());
    assert_eq!(
        err(set.insert(&mut tx, "abcd")),
        Error::EntryTooLong { len: 4, limit: 3 }
    );
    assert_eq!(
        err(set.insert(&mut tx, "日日")),
        Error::EntryTooLong { len: 6, limit: 3 }
    );
    assert_eq!(map.insert(&mut tx, "ab", "c").unwrap(), None);
    assert_eq!(
        err(map.insert(&mut tx, "ab", "cd")),
        Error::EntryTooLong { len: 5, limit: 4 }
    );
    assert_eq!(
        map.get(&tx, "ab").unwrap().unwrap(),
        "c",
        "a refused value changes nothing"
    );
    assert_eq!(keyed.insert(&mut tx, 7, "x").unwrap(), None);
    assert_eq!(
        err(keyed.insert(&mut tx, 7, "xy")),
        Error::EntryTooLong { len: 7, limit: 6 }
    );
    // Put in under a larger limit, read under the smaller one.
    StringStringMap::at(rk(2))
        .insert(&mut tx, "long key", "long value")
        .unwrap();
    assert_eq!(map.get(&tx, "long key").unwrap().unwrap(), "long value");
    assert_eq!(
        map.remove(&mut tx, "long key").unwrap().unwrap(),
        "long value"
    );
}

#[test]
fn malformed_entries() {
    let (_c, _magoi, db) = setup("coll_strings_malformed", PLAIN);
    let mut tx = db.begin().unwrap();
    let malformed = |result: Result<(), Error>, key| match result {
        Err(Error::Malformed { key: k, .. }) => assert_eq!(k, rk(key)),
        other => panic!("not malformed: {other:?}"),
    };
    // Not UTF-8.
    tx.put(rk(1), b"a\xFF\x80\xFF").unwrap();
    let set = CollatedStringSet::at(rk(1), Bytewise);
    malformed(set.contains(&tx, "b").map(drop), 1);
    malformed(set.iter(&tx).unwrap().try_for_each(|e| e.map(drop)), 1);
    let first = set.iter(&tx).unwrap().next().unwrap().unwrap();
    assert_eq!(first, "a");
    // A key and value with no 0xFE.
    tx.put(rk(2), b"key\xFF").unwrap();
    let map = StringStringMap::at(rk(2));
    malformed(map.get(&tx, "key").map(drop), 2);
    malformed(map.insert(&mut tx, "key", "v").map(drop), 2);
    malformed(map.iter(&tx).unwrap().try_for_each(|e| e.map(drop)), 2);
    // An entry shorter than its key, and one with a key byte of 0x80.
    let keyed: FixedKeyStringMap<u64> = FixedKeyStringMap::at(rk(3));
    tx.put(rk(3), b"\x01\x02\xFF").unwrap();
    malformed(keyed.get(&tx, 5).map(drop), 3);
    let mut entry = vec![0; 10];
    entry[3] = 0x80;
    entry.push(0xFF);
    tx.put(rk(3), &entry).unwrap();
    malformed(keyed.get(&tx, 5).map(drop), 3);
    malformed(keyed.iter(&tx).unwrap().try_for_each(|e| e.map(drop)), 3);
    assert_eq!(tx.get(rk(2)).unwrap(), b"key\xFF", "nothing was changed");
}

#[test]
fn empty_string_collections_are_missing_records() {
    let (_c, _magoi, db) = setup("coll_strings_empty", PLAIN);
    let set = CollatedStringSet::at(rk(1), Bytewise);
    let list = CollatedStringList::at(rk(1), Bytewise);
    let map = StringStringMap::at(rk(1));
    let keyed: FixedKeyStringMap<RecordKey> = FixedKeyStringMap::at(rk(1));
    let mut tx = db.begin().unwrap();
    assert!(set.is_empty(&tx).unwrap() && list.is_empty(&tx).unwrap());
    assert!(map.is_empty(&tx).unwrap() && keyed.is_empty(&tx).unwrap());
    assert!(!set.contains(&tx, "").unwrap() && !list.contains(&tx, "").unwrap());
    assert!(all(set.iter(&tx)).is_empty() && all(list.iter_from(&tx, "")).is_empty());
    assert!(all(map.iter(&tx)).is_empty() && all(keyed.iter(&tx)).is_empty());
    assert_eq!(map.get(&tx, "").unwrap(), None);
    assert_eq!(keyed.get(&tx, rk(5)).unwrap(), None);
    assert!(!set.remove(&mut tx, "").unwrap() && !list.remove(&mut tx, "").unwrap());
    assert_eq!(map.remove(&mut tx, "").unwrap(), None);
    // The empty string is an element; the empty key a key.
    assert!(set.insert(&mut tx, "").unwrap());
    assert_eq!(all(set.iter(&tx)), [""]);
    assert!(set.remove(&mut tx, "").unwrap());
    assert_eq!(map.insert(&mut tx, "", "").unwrap(), None);
    assert_eq!(map.get(&tx, "").unwrap().unwrap(), "");
    assert_eq!(map.remove(&mut tx, "").unwrap().unwrap(), "");
    assert_eq!(keyed.insert(&mut tx, rk(u128::MAX), "max").unwrap(), None);
    assert_eq!(
        all(keyed.iter_from(&tx, rk(0))),
        [(rk(u128::MAX), "max".to_string())]
    );
    assert_eq!(
        keyed.remove(&mut tx, rk(u128::MAX)).unwrap().unwrap(),
        "max"
    );
    assert_eq!(tx.len(rk(1)).unwrap(), 0, "the record is gone");
}

/// Each 7-bit width at its lowest, highest and middle values: read back, in numeric
/// order, every byte below 0x80.
fn check_seven<K: SevenBitKey + std::fmt::Debug>(mut keys: Vec<K>, width: usize) {
    assert_eq!(K::WIDTH, width);
    for &k in &keys {
        let mut bytes = Vec::new();
        encode_key(k, &mut bytes);
        assert_eq!(bytes.len(), width);
        assert!(bytes.iter().all(|&b| b < 0x80));
        assert_eq!(decode_key::<K>(&bytes), Some(k));
        assert_eq!(decode_key::<K>(&bytes[..width - 1]), None, "too short");
        let mut high = bytes.clone();
        high[width - 1] |= 0x80;
        assert_eq!(decode_key::<K>(&high), None, "a byte of 0x80 or more");
    }
    let mut by_bytes = keys.clone();
    by_bytes.sort_by_key(|&k| {
        let mut bytes = Vec::new();
        encode_key(k, &mut bytes);
        bytes
    });
    keys.sort();
    assert_eq!(by_bytes, keys);
}

#[test]
fn seven_bit_keys_read_back_in_numeric_order() {
    let mut rng = Rng::new(8);
    let mut keys32 = vec![
        0,
        1,
        u32::MAX,
        u32::MAX - 1,
        u32::MAX / 2,
        1 << 28,
        (1 << 28) - 1,
    ];
    keys32.extend((0..50).map(|_| rng.next() as u32));
    check_seven(keys32, 5);
    let mut keys64 = vec![0, 1, u64::MAX, u64::MAX - 1, u64::MAX / 2, 1 << 63];
    keys64.extend((0..50).map(|_| rng.next()));
    check_seven(keys64, 10);
    let mut keys128 = vec![0, 1, u128::MAX, u128::MAX - 1, u128::MAX / 2, 1 << 127];
    keys128.extend((0..50).map(|_| u128::from(rng.next()) << 64 | u128::from(rng.next())));
    check_seven(keys128.clone(), 19);
    check_seven(keys128.into_iter().map(RecordKey::from_u128).collect(), 19);
    // A number with more bits than the type has.
    assert_eq!(decode_key::<u32>(&[0x10, 0, 0, 0, 0]), None);
    assert_eq!(
        decode_key::<u32>(&[0x0F, 0x7F, 0x7F, 0x7F, 0x7F]),
        Some(u32::MAX)
    );
    assert_eq!(decode_key::<u128>(&[0x04; 19]), None);
    let mut bytes = Vec::new();
    encode_key(300u32, &mut bytes);
    assert_eq!(bytes, [0, 0, 0, 2, 44]);
}

/// Records of `n` entries: the even numbers from 0, so odd ones are missing.
fn cost_records(n: u64) -> [Vec<u8>; 3] {
    let mut pairs = Vec::new();
    let mut keyed = Vec::new();
    let mut words = Vec::new();
    for i in (0..n).map(|i| 2 * i) {
        pairs.extend_from_slice(format!("k{i:04}").as_bytes());
        pairs.push(0xFE);
        pairs.extend_from_slice(format!("v{i}").as_bytes());
        pairs.push(0xFF);
        encode_key(i, &mut keyed);
        keyed.extend_from_slice(b"value");
        keyed.push(0xFF);
        words.extend_from_slice(format!("w{i:04}").as_bytes());
        words.push(0xFF);
    }
    [pairs, keyed, words]
}

#[test]
fn each_string_call_reads_no_more_than_its_search() {
    let (_c, _magoi, db) = setup("coll_strings_costs", PLAIN);
    // Records of 18 to 48 KB, well over what one search may read.
    let n = 3000;
    let mut tx = db.begin().unwrap();
    for (key, bytes) in (1..).zip(cost_records(n)) {
        tx.put(rk(key), &bytes).unwrap();
    }
    let map = StringStringMap::at(rk(1));
    let keyed: FixedKeyStringMap<u64> = FixedKeyStringMap::at(rk(2));
    let set = CollatedStringSet::at(rk(3), Bytewise);
    let list = CollatedStringList::at(rk(3), Bytewise);
    let mut rng = Rng::new(12);
    let mut gone = std::collections::BTreeSet::new();
    // The length of record `key` before a call, for its bound.
    let len = |tx: &Tx<Sim>, key: u128| {
        counter::take();
        tx.len(rk(key)).unwrap()
    };
    // One open, `edits` edits, and no more bytes than one search of a record of `b`
    // bytes reads: its last byte, then each turn its entry (under 32 bytes here) and
    // two pieces.
    let check = |b: u64, edits: u64| {
        let read = counter::take();
        let turns = u64::from(b.ilog2()) + 1;
        assert_eq!((read.opens, read.edits), (1, edits), "{read:?}");
        assert!(read.bytes <= 1 + turns * (32 + 512), "{b} bytes: {read:?}");
    };
    for _ in 0..30 {
        let i = rng.below(2 * n);
        let (k, w) = (format!("k{i:04}"), format!("w{i:04}"));
        // Each round ends by removing the key.
        let there = i.is_multiple_of(2) && gone.insert(i);
        let b = len(&tx, 1);
        assert_eq!(map.get(&tx, &k).unwrap().is_some(), there);
        check(b, 0);
        let old = map.insert(&mut tx, &k, "new").unwrap();
        check(b, if old.is_some() { 2 } else { 1 });
        let b = len(&tx, 1);
        assert_eq!(map.remove(&mut tx, &k).unwrap().as_deref(), Some("new"));
        check(b, 1);

        let b = len(&tx, 2);
        assert_eq!(keyed.get(&tx, i).unwrap().is_some(), there);
        check(b, 0);
        let old = keyed.insert(&mut tx, i, "new").unwrap();
        check(b, if old.is_some() { 2 } else { 1 });
        let b = len(&tx, 2);
        assert_eq!(keyed.remove(&mut tx, i).unwrap().as_deref(), Some("new"));
        check(b, 1);

        let b = len(&tx, 3);
        assert_eq!(set.contains(&tx, &w).unwrap(), there);
        check(b, 0);
        assert_eq!(set.insert(&mut tx, &w).unwrap(), !there);
        check(b, u64::from(!there));
        let b = len(&tx, 3);
        assert!(set.remove(&mut tx, &w).unwrap());
        check(b, 1);
        let b = len(&tx, 3);
        list.insert(&mut tx, &w).unwrap();
        check(b, 1);
        let b = len(&tx, 3);
        assert!(list.remove(&mut tx, &w).unwrap());
        check(b, 1);
    }
}
