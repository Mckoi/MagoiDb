//! The model test of the reference model's names: rounds of clients that create,
//! delete, open and append from one head at random, committed in a random order,
//! checked against a model in memory to which each accepted commit's calls are
//! applied in commit order. And each entry's stored log, replayed on the catalog of
//! the entry before, must give that entry's catalog.

use std::collections::{BTreeMap, BTreeSet};

use super::support::{cluster, decode_log, partition, rk, settings};
use crate::engine::*;
use crate::model::named::{self, LOG, Op, key_of};
use crate::test_support::{Rng, SimConnector};

/// A call a client made and the model applies if its commit is accepted.
#[derive(Debug, Clone)]
enum Call {
    Create(String),
    Delete(String),
    /// An append to a name's record, through `open`.
    Append(String, Vec<u8>),
    /// A record with no name replaced.
    Put(RecordKey, Vec<u8>),
}

#[derive(Debug, Default)]
struct Model {
    names: BTreeSet<String>,
    records: BTreeMap<RecordKey, Vec<u8>>,
}

impl Model {
    fn apply(&mut self, call: &Call) {
        match call {
            Call::Create(name) => {
                assert!(self.names.insert(name.clone()), "created twice: {name}");
            }
            Call::Delete(name) => {
                assert!(self.names.remove(name), "deleted twice: {name}");
                self.records.remove(&key_of(name));
            }
            Call::Append(name, bytes) => {
                assert!(self.names.contains(name), "appended without a name: {name}");
                self.records
                    .entry(key_of(name))
                    .or_default()
                    .extend_from_slice(bytes);
            }
            Call::Put(key, bytes) => {
                self.records.insert(*key, bytes.clone());
            }
        }
    }
}

const POOL: [&str; 5] = ["a", "b", "c", "d", "e"];

/// A client's transaction of one to three random calls, each one the client side
/// allowed.
fn calls(tx: &mut named::Tx<SimConnector>, rng: &mut Rng, tag: u8) -> Vec<Call> {
    let mut calls = Vec::new();
    for _ in 0..1 + rng.below(3) {
        let name = POOL[rng.below(POOL.len() as u64) as usize].to_string();
        let call = match rng.below(5) {
            0 => tx.create(&name).ok().map(|_| Call::Create(name)),
            1 => tx.delete_name(&name).ok().map(|()| Call::Delete(name)),
            2 | 3 => tx.open(&name).ok().map(|key| {
                tx.append(key, &[tag]).unwrap();
                Call::Append(name, vec![tag])
            }),
            _ => {
                let key = rk(u128::from(rng.below(3)));
                tx.put(key, &[tag; 2]).unwrap();
                Some(Call::Put(key, vec![tag; 2]))
            }
        };
        calls.extend(call);
    }
    calls
}

fn catalog_at(db: &Partition<SimConnector>, index: u64) -> BTreeSet<String> {
    named::view_at(db, index)
        .unwrap()
        .names("")
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn log_at(db: &Partition<SimConnector>, index: u64) -> Vec<Op> {
    decode_log(&named::view_at(db, index).unwrap().get(LOG).unwrap())
}

#[test]
fn clients_on_names_against_a_model() {
    let c = cluster("names_model");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", named::KIND);
    let mut rng = Rng::new(31);
    let mut model = Model::default();
    let (mut merged, mut rejected) = (0, 0);
    let mut checked = db.head().unwrap();
    let mut catalog = BTreeSet::new();
    for round in 0..40u8 {
        let clients = 2 + rng.below(3) as usize;
        let mut txs: Vec<_> = (0..clients)
            .map(|i| {
                let mut tx = named::begin(&db).unwrap();
                let calls = calls(
                    &mut tx,
                    &mut rng,
                    round.wrapping_mul(8).wrapping_add(i as u8),
                );
                (tx, calls)
            })
            .collect();
        while !txs.is_empty() {
            let (tx, calls) = txs.swap_remove(rng.below(txs.len() as u64) as usize);
            let base = tx.base();
            match tx.commit() {
                Ok(head) => {
                    // Committed past another commit: merged.
                    merged += usize::from(head.index > base.index + 1);
                    for call in &calls {
                        model.apply(call);
                    }
                }
                Err(Error::Rejected {
                    reason: CommitRejection::Conflict(_),
                    ..
                }) => rejected += 1,
                Err(err) => panic!("round {round}: {err:?}"),
            }
        }
        // The partition against the model.
        let view = named::view(&db).unwrap();
        let names: BTreeSet<String> = view.names("").unwrap().map(Result::unwrap).collect();
        assert_eq!(names, model.names, "round {round}");
        let keys: BTreeSet<RecordKey> = POOL
            .iter()
            .map(|n| key_of(n))
            .chain((0..3).map(rk))
            .collect();
        for key in keys {
            let want = model.records.get(&key).cloned().unwrap_or_default();
            assert_eq!(view.get(key).unwrap(), want, "round {round} {key}");
        }
        // Each entry's log, replayed on the catalog of the entry before, gives its
        // catalog. An entry that repeats the root before it (a no-op entry) is
        // skipped.
        let head = view.head();
        for index in checked.index + 1..=head.index {
            let at = named::view_at(&db, index).unwrap().head();
            if at.root == checked.root {
                continue;
            }
            for op in log_at(&db, index) {
                match op {
                    Op::Create(name) => assert!(catalog.insert(name), "entry {index}"),
                    Op::Delete(name) => assert!(catalog.remove(&name), "entry {index}"),
                    Op::Open(name) => assert!(catalog.contains(&name), "entry {index}"),
                }
            }
            assert_eq!(catalog, catalog_at(&db, index), "entry {index}");
            checked = at;
        }
        checked = head;
    }
    // The test is worth its time only if both happened often.
    assert!(merged > 10, "merged {merged}");
    assert!(rejected > 5, "rejected {rejected}");
}
