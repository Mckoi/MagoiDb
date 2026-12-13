//! `Queue`, `AppendLog` and `Sequence`: a model test against a `VecDeque`, a `Vec` and a
//! counter, and a sequence at its last number or malformed.

use std::collections::VecDeque;

use super::support::{Model, Sim, all, err, run, setup};
use crate::collections::codec::counter;
use crate::collections::*;
use crate::engine::{Edit, Snapshot, Store};
use crate::model::named;
use crate::test_support::{PLAIN, Rng, rk};

struct Arrivals {
    queue: Queue<u64>,
    want_queue: VecDeque<u64>,
    log: AppendLog<u32>,
    want_log: Vec<u32>,
    seq: Sequence,
    want_seq: u64,
}

impl Model for Arrivals {
    fn step(&mut self, tx: &mut impl Edit, rng: &mut Rng) {
        match rng.below(8) {
            0 | 1 => {
                let v = rng.next();
                self.queue.push(tx, &v).unwrap();
                self.want_queue.push_back(v);
            }
            2 => assert_eq!(self.queue.pop(tx).unwrap(), self.want_queue.pop_front()),
            3 => assert_eq!(
                self.queue.peek(&*tx).unwrap(),
                self.want_queue.front().copied()
            ),
            4 | 5 => {
                let v = rng.next() as u32;
                self.log.append(tx, &v).unwrap();
                self.want_log.push(v);
            }
            6 => {
                let i = rng.upto(self.want_log.len() as u64);
                let want = self.want_log.get(i as usize).copied();
                assert_eq!(self.log.get(&*tx, i).unwrap(), want);
            }
            _ => {
                self.want_seq += 1;
                assert_eq!(self.seq.next(tx).unwrap(), self.want_seq);
            }
        }
    }

    fn check<S: Snapshot<Store = Store<Sim>>>(&self, s: &S, rng: &mut Rng) {
        // A queue has no `iter`: its record read as the list it is.
        let whole: FixedList<u64> = FixedList::at(self.queue.key());
        assert_eq!(all(whole.iter(s)), Vec::from(self.want_queue.clone()));
        assert_eq!(self.queue.len(s).unwrap(), self.want_queue.len() as u64);
        assert_eq!(self.queue.is_empty(s).unwrap(), self.want_queue.is_empty());
        assert_eq!(
            self.queue.peek(s).unwrap(),
            self.want_queue.front().copied()
        );

        assert_eq!(all(self.log.iter(s)), self.want_log);
        assert_eq!(self.log.len(s).unwrap(), self.want_log.len() as u64);
        assert_eq!(self.log.is_empty(s).unwrap(), self.want_log.is_empty());
        let a = rng.upto(self.want_log.len() as u64);
        let b = a + rng.upto(self.want_log.len() as u64 - a);
        assert_eq!(
            all(self.log.range(s, a..b)),
            &self.want_log[a as usize..b as usize]
        );

        assert_eq!(self.seq.current(s).unwrap(), self.want_seq);
    }
}

#[test]
fn the_arrival_classes_match_the_standard_collections() {
    for (seed, kind) in [(1, PLAIN), (2, named::KIND)] {
        let mut model = Arrivals {
            queue: Queue::at(rk(1)),
            want_queue: VecDeque::new(),
            log: AppendLog::at(rk(2)),
            want_log: Vec::new(),
            seq: Sequence::at(rk(3)),
            want_seq: 0,
        };
        run(
            &format!("coll_queue_model_{seed}"),
            kind,
            seed,
            6,
            40,
            &mut model,
        );
        assert!(model.want_queue.len() > 10 && model.want_log.len() > 40);
    }
}

#[test]
fn a_sequence_counts_from_one_and_stops_at_its_last_number() {
    let (_c, _magoi, db) = setup("coll_sequence", PLAIN);
    let seq = Sequence::at(rk(1));
    let mut tx = db.begin().unwrap();
    assert_eq!(seq.current(&tx).unwrap(), 0);
    assert_eq!(seq.next(&mut tx).unwrap(), 1);
    assert_eq!(tx.get(rk(1)).unwrap(), 1u64.to_be_bytes());
    tx.put(rk(1), &(u64::MAX - 1).to_be_bytes()).unwrap();
    assert_eq!(seq.next(&mut tx).unwrap(), u64::MAX);
    assert_eq!(err(seq.next(&mut tx)), Error::Overflow);
    assert_eq!(seq.current(&tx).unwrap(), u64::MAX);
    tx.put(rk(1), &[1, 2, 3]).unwrap();
    for result in [seq.current(&tx), seq.next(&mut tx)] {
        assert!(matches!(result, Err(Error::Malformed { key, .. }) if key == rk(1)));
    }
}

#[test]
fn queue_and_log_calls_read_one_slot_at_most() {
    let (_c, _magoi, db) = setup("coll_queue_costs", PLAIN);
    let queue: Queue<u64> = Queue::at(rk(1));
    let log: AppendLog<u64> = AppendLog::at(rk(2));
    let bytes: Vec<u8> = (0..2000u64).flat_map(|i| i.to_be_bytes()).collect();
    let mut tx = db.begin().unwrap();
    tx.put(rk(1), &bytes).unwrap();
    tx.put(rk(2), &bytes).unwrap();
    let counts = |opens, bytes, edits| {
        let read = counter::take();
        assert_eq!(
            (read.opens, read.bytes, read.edits),
            (opens, bytes, edits),
            "{read:?}"
        );
    };
    counter::take();
    assert_eq!(queue.pop(&mut tx).unwrap(), Some(0));
    counts(1, 8, 1);
    assert_eq!(queue.peek(&tx).unwrap(), Some(1));
    counts(1, 8, 0);
    queue.push(&mut tx, &5).unwrap();
    counts(1, 0, 1);
    assert_eq!(queue.len(&tx).unwrap(), 2000);
    counts(1, 0, 0);
    // An explicit append reads nothing, not even the length.
    log.append(&mut tx, &5).unwrap();
    counts(0, 0, 1);
    assert_eq!(log.get(&tx, 1500).unwrap(), Some(1500));
    counts(1, 8, 0);
}

#[test]
fn an_empty_queue_or_log_is_a_missing_record() {
    let (_c, _magoi, db) = setup("coll_queue_empty", PLAIN);
    let queue: Queue<u32> = Queue::at(rk(1));
    let log: AppendLog<u32> = AppendLog::at(rk(2));
    let mut tx = db.begin().unwrap();
    assert_eq!(queue.len(&tx).unwrap(), 0);
    assert!(queue.is_empty(&tx).unwrap());
    assert_eq!(queue.peek(&tx).unwrap(), None);
    assert_eq!(queue.pop(&mut tx).unwrap(), None);
    assert_eq!(log.len(&tx).unwrap(), 0);
    assert!(log.is_empty(&tx).unwrap());
    assert_eq!(log.get(&tx, 0).unwrap(), None);
    assert!(all(log.iter(&tx)).is_empty() && all(log.range(&tx, 0..0)).is_empty());
    assert_eq!(
        err(log.range(&tx, 0..1)),
        Error::OutOfRange { index: 1, len: 0 }
    );
    queue.push(&mut tx, &1).unwrap();
    assert_eq!(queue.pop(&mut tx).unwrap(), Some(1));
    assert_eq!(tx.len(rk(1)).unwrap(), 0, "the record is gone");
    log.append(&mut tx, &5).unwrap();
    assert_eq!(all(log.iter(&tx)), [5]);
    tx.commit().unwrap();
    assert_eq!(
        db.view().unwrap().keys(..).count(),
        1,
        "only the log's record"
    );
}
