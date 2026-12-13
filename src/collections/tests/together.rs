//! Collections together: several in one transaction, the composed index of the plan's
//! section 10 against a model, a batch of edits in one commit, two clients in a
//! `named` partition, and a view at an old head.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Instant;

use super::shapes::composed_index;
use super::support::{Model, Sim, all, run, setup};
use crate::collections::codec::counter;
use crate::collections::*;
use crate::engine::{self, CommitRejection, Edit, Snapshot, Store};
use crate::model::named;
use crate::test_support::{PLAIN, Rng, rk, transact};

#[test]
fn several_collections_in_one_transaction() {
    let (_c, _magoi, db) = setup("coll_together_several", named::KIND);
    let ids = Sequence::at(rk(1));
    let names = CollatedStringSet::at(rk(2), Bytewise);
    let ages: SortedMap<u64, u32> = SortedMap::at(rk(3));
    let log: AppendLog<u64> = AppendLog::at(rk(4));
    let ((), head) = transact(&db, |tx| {
        for (name, age) in [("cy", 40), ("ann", 31), ("bob", 27)] {
            let id = ids.next(tx)?;
            names.insert(tx, name)?;
            ages.insert(tx, &id, &age)?;
            log.append(tx, &id)?;
        }
        Ok::<_, Error>(())
    })
    .unwrap();
    let view = db.view_at(head.index).unwrap();
    assert_eq!(ids.current(&view).unwrap(), 3);
    assert_eq!(all(names.iter(&view)), ["ann", "bob", "cy"]);
    assert_eq!(all(ages.iter(&view)), [(1, 40), (2, 31), (3, 27)]);
    assert_eq!(all(log.iter(&view)), [1, 2, 3]);
}

#[test]
fn the_plan_example_runs() {
    let (_c, _magoi, db) = setup("coll_together_example", named::KIND);
    composed_index(&db, rk(1), rk(2)).unwrap();
    let view = db.view().unwrap();
    let rows: FixedKeyStringMap<u64> = FixedKeyStringMap::at(rk(1));
    assert_eq!(all(rows.iter(&view)), [(8, "bee".to_string())]);
    assert_eq!(all(FixedList::<u64>::at(rk(2)).iter(&view)), [8]);
}

/// Rows of strings, some shared, and an index of their ids in the order of the rows'
/// strings and then of the ids.
struct Index {
    ids: Sequence,
    rows: FixedKeyStringMap<u64>,
    by_name: FixedList<u64>,
    want: BTreeMap<u64, String>,
}

const NAMES: [&str; 4] = ["ant", "bee", "cat", "dog"];

impl Index {
    /// Where the row `id` with string `name` is or belongs in the index: the comparator
    /// reads the row of every id it probes.
    fn place<S: Snapshot>(&self, s: &S, name: &str, id: u64) -> Search {
        self.by_name
            .search_by(s, |&other| {
                let other_name = self.rows.get(s, other)?.expect("an indexed row exists");
                Ok(other_name.as_str().cmp(name).then(other.cmp(&id)))
            })
            .unwrap()
    }

    fn ordered(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self.want.keys().copied().collect();
        ids.sort_by(|a, b| self.want[a].cmp(&self.want[b]).then(a.cmp(b)));
        ids
    }

    fn some_row(&self, rng: &mut Rng) -> Option<(u64, String)> {
        let i = rng.below(self.want.len().max(1) as u64) as usize;
        self.want
            .iter()
            .nth(i)
            .map(|(id, name)| (*id, name.clone()))
    }

    /// Takes the row's id out of the index.
    fn unindex(&self, tx: &mut impl Edit, id: u64, name: &str) {
        let Search::Found(i) = self.place(&*tx, name, id) else {
            panic!("row {id} is indexed");
        };
        assert_eq!(self.by_name.remove_at(tx, i).unwrap(), id);
    }

    /// Puts the row's id in the index: its row is in the map already.
    fn index(&self, tx: &mut impl Edit, id: u64, name: &str) {
        let place = self.place(&*tx, name, id);
        assert!(!place.is_found());
        self.by_name.insert_at(tx, place.index(), &id).unwrap();
    }
}

impl Model for Index {
    fn step(&mut self, tx: &mut impl Edit, rng: &mut Rng) {
        let name = NAMES[rng.below(4) as usize];
        match (rng.below(5), self.some_row(rng)) {
            (0 | 1, _) | (_, None) => {
                let id = self.ids.next(tx).unwrap();
                assert_eq!(self.rows.insert(tx, id, name).unwrap(), None);
                self.index(tx, id, name);
                self.want.insert(id, name.to_string());
            }
            (2, Some((id, old))) => {
                // A row leaves the index while it is still in the map.
                self.unindex(tx, id, &old);
                assert_eq!(self.rows.remove(tx, id).unwrap(), Some(old));
                self.want.remove(&id);
            }
            (3, Some((id, old))) => {
                // A new string: out of the index, changed, and back in.
                self.unindex(tx, id, &old);
                assert_eq!(self.rows.insert(tx, id, name).unwrap(), Some(old));
                self.index(tx, id, name);
                self.want.insert(id, name.to_string());
            }
            (_, Some((id, name))) => {
                let position = self.ordered().iter().position(|&o| o == id).unwrap();
                assert_eq!(self.place(&*tx, &name, id), Search::Found(position as u64));
            }
        }
    }

    fn check<S: Snapshot<Store = Store<Sim>>>(&self, s: &S, rng: &mut Rng) {
        let ordered = self.ordered();
        assert_eq!(all(self.by_name.iter(s)), ordered);
        assert_eq!(self.by_name.len(s).unwrap(), ordered.len() as u64);
        let i = rng.upto(ordered.len() as u64);
        assert_eq!(
            self.by_name.get(s, i).unwrap(),
            ordered.get(i as usize).copied()
        );
        let rows: Vec<_> = self.want.iter().map(|(k, v)| (*k, v.clone())).collect();
        assert_eq!(all(self.rows.iter(s)), rows);
    }
}

#[test]
fn the_composed_index_matches_a_model() {
    for (seed, kind) in [(1, PLAIN), (2, named::KIND)] {
        let mut model = Index {
            ids: Sequence::at(rk(1)),
            rows: FixedKeyStringMap::at(rk(2)),
            by_name: FixedList::at(rk(3)),
            want: BTreeMap::new(),
        };
        run(
            &format!("coll_together_index_{seed}"),
            kind,
            seed,
            6,
            30,
            &mut model,
        );
        assert!(model.want.len() > 15, "{}", model.want.len());
    }
}

/// The calls of the batch, set so that the test takes about a second on the development
/// PC, almost all of it the commit.
const BATCH: usize = 1000;

/// The read-only calls made on the stored collections after the batch's commit.
const READS: usize = 500;

#[test]
fn a_batch_of_edits_in_one_commit() {
    let (_c, _magoi, db) = setup("coll_together_batch", named::KIND);
    let set: SortedSet<u64> = SortedSet::at(rk(1));
    let map: SortedMap<u32, u64> = SortedMap::at(rk(2));
    let words = CollatedStringSet::at(rk(3), Bytewise);
    let keyed: FixedKeyStringMap<u64> = FixedKeyStringMap::at(rk(4));
    let queue: Queue<u32> = Queue::at(rk(5));
    let (mut want_set, mut want_map) = (BTreeSet::new(), BTreeMap::new());
    let (mut want_words, mut want_keyed) = (BTreeSet::new(), BTreeMap::new());
    let mut want_queue = VecDeque::new();
    let mut rng = Rng::new(21);

    let start = Instant::now();
    counter::take();
    let mut tx = named::begin(&db).unwrap();
    for _ in 0..BATCH {
        let n = rng.next();
        match rng.below(6) {
            0 => assert_eq!(
                set.insert(&mut tx, &(n % 5000)).unwrap(),
                want_set.insert(n % 5000)
            ),
            1 => {
                let (k, v) = ((n % 2000) as u32, n);
                assert_eq!(map.insert(&mut tx, &k, &v).unwrap(), want_map.insert(k, v));
            }
            2 => {
                let w = format!("word {}", n % 3000);
                assert_eq!(words.insert(&mut tx, &w).unwrap(), want_words.insert(w));
            }
            3 => {
                let (k, v) = (n % 2000, format!("value {n}"));
                assert_eq!(
                    keyed.insert(&mut tx, k, &v).unwrap(),
                    want_keyed.insert(k, v)
                );
            }
            4 => {
                queue.push(&mut tx, &(n as u32)).unwrap();
                want_queue.push_back(n as u32);
            }
            _ => assert_eq!(queue.pop(&mut tx).unwrap(), want_queue.pop_front()),
        }
    }
    let edits_done = start.elapsed();
    let head = tx.commit().unwrap();
    let elapsed = start.elapsed();
    let read = counter::take();
    println!(
        "batch: {BATCH} calls in {elapsed:?} ({edits_done:?} before the commit), \
         {} opens, {} reads, {} bytes read, {} edits",
        read.opens, read.reads, read.bytes, read.edits
    );

    // Reads of the collections as stored, from a view of the new head: each call opens
    // its record by walking stored branches.
    let view = db.view_at(head.index).unwrap();
    let start = Instant::now();
    for _ in 0..READS {
        let n = rng.next();
        match rng.below(4) {
            0 => assert_eq!(
                set.contains(&view, &(n % 5000)).unwrap(),
                want_set.contains(&(n % 5000))
            ),
            1 => {
                let k = (n % 2000) as u32;
                assert_eq!(map.get(&view, &k).unwrap(), want_map.get(&k).copied());
            }
            2 => {
                let w = format!("word {}", n % 3000);
                assert_eq!(words.contains(&view, &w).unwrap(), want_words.contains(&w));
            }
            _ => {
                let k = n % 2000;
                assert_eq!(keyed.get(&view, k).unwrap(), want_keyed.get(&k).cloned());
            }
        }
    }
    let elapsed = start.elapsed();
    let read = counter::take();
    println!(
        "batch: {READS} reads of the stored collections in {elapsed:?}, \
         {} opens, {} reads, {} bytes read",
        read.opens, read.reads, read.bytes
    );
    // Opens alone: `is_empty` opens its record and reads nothing.
    let start = Instant::now();
    for i in 0..READS {
        let empty = match i % 4 {
            0 => set.is_empty(&view),
            1 => map.is_empty(&view),
            2 => words.is_empty(&view),
            _ => keyed.is_empty(&view),
        };
        assert!(!empty.unwrap());
    }
    let elapsed = start.elapsed();
    let read = counter::take();
    assert_eq!((read.opens, read.bytes), (READS as u64, 0));
    println!("batch: {READS} opens of the stored collections alone in {elapsed:?}");

    assert_eq!(
        all(set.iter(&view)),
        want_set.into_iter().collect::<Vec<_>>()
    );
    assert_eq!(
        all(map.iter(&view)),
        want_map.into_iter().collect::<Vec<_>>()
    );
    assert_eq!(
        all(words.iter(&view)),
        want_words.into_iter().collect::<Vec<_>>()
    );
    assert_eq!(
        all(keyed.iter(&view)),
        want_keyed.into_iter().collect::<Vec<_>>()
    );
    let whole: FixedList<u32> = FixedList::at(queue.key());
    assert_eq!(all(whole.iter(&view)), Vec::from(want_queue));
}

fn conflict<T: std::fmt::Debug>(result: Result<T, engine::Error>) {
    match result {
        Err(engine::Error::Rejected {
            reason: CommitRejection::Conflict(_),
            ..
        }) => {}
        other => panic!("not a conflict: {other:?}"),
    }
}

#[test]
fn two_clients_in_a_named_partition() {
    let (_c, _magoi, db) = setup("coll_together_named", named::KIND);
    let set: SortedSet<u32> = SortedSet::at(rk(1));
    let other: SortedSet<u32> = SortedSet::at(rk(2));
    let log: AppendLog<u32> = AppendLog::at(rk(3));
    let mut tx = named::begin(&db).unwrap();
    set.insert(&mut tx, &10).unwrap();
    other.insert(&mut tx, &10).unwrap();
    log.append(&mut tx, &0).unwrap();
    tx.commit().unwrap();

    // One collection: the second commit is a conflict.
    let (mut a, mut b) = (named::begin(&db).unwrap(), named::begin(&db).unwrap());
    set.insert(&mut a, &1).unwrap();
    set.insert(&mut b, &2).unwrap();
    a.commit().unwrap();
    conflict(b.commit());

    // Two collections: both are merged.
    let (mut a, mut b) = (named::begin(&db).unwrap(), named::begin(&db).unwrap());
    set.insert(&mut a, &3).unwrap();
    other.insert(&mut b, &4).unwrap();
    a.commit().unwrap();
    b.commit().unwrap();

    // Appends to one log: merged, in commit order, not in the order they began.
    let (mut a, mut b) = (named::begin(&db).unwrap(), named::begin(&db).unwrap());
    log.append(&mut a, &1).unwrap();
    log.append(&mut a, &2).unwrap();
    log.append(&mut b, &3).unwrap();
    b.commit().unwrap();
    a.commit().unwrap();

    let view = db.view().unwrap();
    assert_eq!(all(set.iter(&view)), [1, 3, 10]);
    assert_eq!(all(other.iter(&view)), [4, 10]);
    assert_eq!(all(log.iter(&view)), [0, 3, 1, 2]);
}

#[test]
fn a_closure_run_twice_gives_what_one_run_gives() {
    let (_c, _magoi, db) = setup("coll_together_transact", named::KIND);
    let ids = Sequence::at(rk(1));
    let names: FixedKeyStringMap<u64> = FixedKeyStringMap::at(rk(2));
    let mut attempts = 0;
    let (id, head) = transact(&db, |tx| {
        attempts += 1;
        if attempts == 1 {
            // Another client takes a number meanwhile, so this commit conflicts.
            transact(&db, |other| {
                let id = ids.next(other)?;
                names.insert(other, id, "other")?;
                Ok::<_, Error>(())
            })?;
        }
        let id = ids.next(tx)?;
        names.insert(tx, id, "mine")?;
        Ok::<_, Error>(id)
    })
    .unwrap();
    assert_eq!((attempts, id), (2, 2));
    let view = db.view_at(head.index).unwrap();
    assert_eq!(ids.current(&view).unwrap(), 2);
    let want = [(1, "other".to_string()), (2, "mine".to_string())];
    assert_eq!(all(names.iter(&view)), want);
}

#[test]
fn a_view_at_an_old_head_reads_the_collection_as_it_was() {
    let (_c, _magoi, db) = setup("coll_together_old_head", PLAIN);
    let list: SortedList<u32> = SortedList::at(rk(1));
    let map = StringStringMap::at(rk(2));
    let mut rng = Rng::new(6);
    let (mut want_list, mut want_map) = (Vec::new(), BTreeMap::new());
    let mut versions = Vec::new();
    for _ in 0..5 {
        let mut tx = db.begin().unwrap();
        for _ in 0..20 {
            let v = rng.below(100) as u32;
            list.insert(&mut tx, &v).unwrap();
            want_list.insert(want_list.partition_point(|e| *e <= v), v);
            let (k, v) = (format!("k{}", rng.below(10)), format!("v{}", rng.next()));
            map.insert(&mut tx, &k, &v).unwrap();
            want_map.insert(k, v);
        }
        let head = tx.commit().unwrap();
        versions.push((head, want_list.clone(), want_map.clone()));
    }
    for (head, want_list, want_map) in versions {
        let view = db.view_at(head.index).unwrap();
        assert_eq!(all(list.iter(&view)), want_list);
        assert_eq!(
            all(map.iter(&view)),
            want_map.into_iter().collect::<Vec<_>>()
        );
    }
}
