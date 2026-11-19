//! Edits against a model, system keys, and the write set a commit sends.

use std::collections::BTreeMap;
use std::io;

use super::support::{PLAIN, cluster, cluster_with, get, partition, put_all, rk, settings};
use crate::block_store::BlockStore;
use crate::btree::{BTree, BTreeError};
use crate::magoi::*;
use crate::partition::merge::{self, Decision, MergeFunction, Proposal};
use crate::test_support::Rng;

#[test]
fn edits_by_offset_against_a_model() {
    let c = cluster("magoi_model");
    let magoi = c.magoi(settings());
    for (kind, seed) in [(RECORDS, 7), (PLAIN, 7), (RECORDS, 13), (PLAIN, 13)] {
        let db = partition(&magoi, &format!("{kind}-{seed}"), kind);
        let mut rng = Rng::new(seed);
        let mut model: BTreeMap<u128, Vec<u8>> = BTreeMap::new();
        let mut head = db.head().unwrap();
        for round in 0..40 {
            let context = format!("{kind} seed {seed} round {round}");
            let mut tx = db.begin().unwrap();
            assert_eq!(tx.base(), head, "{context}");
            let mut changed = model.clone();
            // Whether an edit changed the tree. One of no bytes changes nothing, but
            // edits that cancel each other out still leave changes pending.
            let mut pending = false;
            for _ in 0..rng.upto(4) {
                let key = u128::from(rng.below(6));
                let record = changed.entry(key).or_default();
                let len = record.len() as u64;
                match rng.below(5) {
                    0 => {
                        let bytes = rng.bytes_upto(40);
                        tx.put(rk(key), &bytes).unwrap();
                        pending |= len > 0 || !bytes.is_empty();
                        *record = bytes;
                    }
                    1 => {
                        tx.remove(rk(key)).unwrap();
                        pending |= len > 0;
                        record.clear();
                    }
                    2 => {
                        let offset = rng.upto(len);
                        let bytes = rng.bytes_upto(20);
                        tx.insert(rk(key), offset, &bytes).unwrap();
                        pending |= !bytes.is_empty();
                        let at = offset as usize;
                        record.splice(at..at, bytes);
                    }
                    3 => {
                        let offset = rng.upto(len);
                        let n = rng.upto(len - offset);
                        tx.delete(rk(key), offset, n).unwrap();
                        pending |= n > 0;
                        record.drain(offset as usize..(offset + n) as usize);
                    }
                    _ => {
                        // Past the end is out of bounds, and changes nothing.
                        let err = tx.delete(rk(key), len, 1).unwrap_err();
                        assert!(matches!(err, Error::Tree(BTreeError::OutOfBounds { .. })));
                    }
                }
                if record.is_empty() {
                    changed.remove(&key);
                }
            }
            for key in 0..6 {
                let want = changed.get(&key).cloned().unwrap_or_default();
                assert_eq!(tx.get(rk(key)).unwrap(), want, "{context}");
                assert_eq!(tx.len(rk(key)).unwrap(), want.len() as u64);
            }
            if rng.one_in(5) {
                // Dropped: nothing is sent and nothing changes.
                drop(tx);
                assert_eq!(db.head().unwrap(), head, "{context}");
                continue;
            }
            let new = tx.commit().unwrap();
            if pending {
                assert_eq!(new.index, head.index + 1, "{context}");
            } else {
                assert_eq!(new, head, "{context}");
            }
            head = new;
            model = changed;
        }
        for key in 0..6 {
            assert_eq!(get(&db, key), model.get(&key).cloned().unwrap_or_default());
        }
    }
}

#[test]
fn system_keys_are_refused_by_every_edit() {
    let c = cluster("magoi_system_keys");
    let magoi = c.magoi(settings());
    let first_system_key = rk(*SYSTEM_KEYS.start());
    for kind in [RECORDS, PLAIN] {
        let db = partition(&magoi, kind, kind);
        let mut tx = db.begin().unwrap();
        for key in [first_system_key, WRITE_SET] {
            let refused = |r: Result<(), Error>| matches!(r, Err(Error::SystemKey(k)) if k == key);
            assert!(refused(tx.put(key, b"x")), "{kind}");
            assert!(refused(tx.remove(key)), "{kind}");
            assert!(refused(tx.insert(key, 0, b"x")), "{kind}");
            assert!(refused(tx.delete(key, 0, 0)), "{kind}");
        }
        // `put_system` refuses a key that is not a system key, and every key in a
        // `records` partition.
        let refused = |r: Result<(), Error>| matches!(r, Err(Error::SystemKey(_)));
        assert!(refused(tx.put_system(rk(1), b"x")), "{kind}");
        assert_eq!(
            refused(tx.put_system(first_system_key, b"x")),
            kind == RECORDS,
            "{kind}"
        );
        // Reads of system keys are allowed.
        assert_eq!(tx.len(WRITE_SET).unwrap(), 0);
    }
}

/// The system key a [`Gated`] commit names its gate in.
const GATE: RecordKey = RecordKey::from_u128(u128::MAX - 1);

/// A type of the test's own: takes a proposal whose system record at [`GATE`] says
/// `open`, and rejects any other with the record's bytes as the detail.
struct Gated;

impl<S: BlockStore> MergeFunction<S> for Gated {
    fn evaluate(&mut self, job: &Proposal, tree: &mut BTree<S>) -> Result<Decision, BTreeError> {
        let len = tree.record_len_at(job.proposal, GATE)?;
        let gate = tree.read_at(job.proposal, GATE, 0, len)?;
        Ok(if gate == b"open" && job.base_is_head() {
            Decision::Accept
        } else {
            Decision::Reject(CommitRejection::Conflict(gate))
        })
    }
}

#[test]
fn put_system_writes_what_a_type_of_the_applications_own_reads() {
    let c = cluster_with("magoi_put_system", |c| {
        c.registry.register("gated", || Box::new(Gated));
    });
    let magoi = c.magoi(settings());
    let db = partition(&magoi, "db", "gated");
    let mut tx = db.begin().unwrap();
    tx.put(rk(1), b"one").unwrap();
    tx.put_system(GATE, b"shut").unwrap();
    match tx.commit() {
        Err(Error::Rejected {
            reason: CommitRejection::Conflict(detail),
            ..
        }) => assert_eq!(detail, b"shut"),
        other => panic!("unexpected {other:?}"),
    }
    let mut tx = db.begin().unwrap();
    tx.put(rk(1), b"one").unwrap();
    tx.put_system(GATE, b"open").unwrap();
    tx.commit().unwrap();
    let tx = db.begin().unwrap();
    assert_eq!(tx.get(rk(1)).unwrap(), b"one");
    assert_eq!(tx.get(GATE).unwrap(), b"open");
    // The transaction wrote no write set for this type.
    assert_eq!(tx.len(WRITE_SET).unwrap(), 0);
}

#[test]
fn the_write_set_holds_exactly_the_keys_edited() {
    let c = cluster("magoi_write_set");
    let magoi = c.magoi(settings());
    let db = partition(&magoi, "db", RECORDS);
    put_all(&db, &[(3, b"three"), (9, b"nine")]);
    let mut tx = db.begin().unwrap();
    tx.put(rk(5), b"five").unwrap();
    tx.insert(rk(1), 0, b"one").unwrap();
    tx.delete(rk(3), 0, 2).unwrap();
    // An append alone is an append, from the base's length; after another edit of the
    // record it is an ordinary change (`tests/appends.rs` has the other order too).
    tx.append(rk(9), b"!").unwrap();
    tx.append(rk(2), b"two").unwrap();
    tx.append(rk(3), b"!").unwrap();
    tx.append(rk(5), b"!").unwrap();
    // Reads note nothing. An edit that fails is still noted: keys are noted before
    // their edits are applied, and an edit applied in pieces can fail part way.
    tx.get(rk(9)).unwrap();
    tx.len(rk(7)).unwrap();
    assert!(tx.delete(rk(8), 0, 1).is_err());
    // An edit of no bytes notes nothing, through `Tx` or a handle, and so does not
    // make an append an ordinary change.
    tx.insert(rk(9), 0, b"").unwrap();
    tx.delete(rk(9), 1, 0).unwrap();
    tx.remove(rk(6)).unwrap();
    tx.append(rk(6), b"").unwrap();
    assert!(tx.insert(rk(6), 1, b"").is_err());
    let mut handle = tx.record_mut(rk(9)).unwrap();
    handle.insert(b"").unwrap();
    handle.delete(0).unwrap();
    io::Write::write_all(&mut handle, b"").unwrap();
    handle.append(b"").unwrap();
    handle.finish().unwrap();
    assert_eq!(
        tx.noted().unwrap(),
        [rk(1), rk(2), rk(3), rk(5), rk(8), rk(9)]
    );
    tx.commit().unwrap();
    let written = db.begin().unwrap().get(WRITE_SET).unwrap();
    let changes = merge::decode_write_set(&written).unwrap();
    let replaced = |k| (rk(k), merge::Change::Replaced);
    let appended = |k, from| (rk(k), merge::Change::Appended { from });
    assert_eq!(
        changes,
        [
            replaced(1),
            appended(2, 0),
            replaced(3),
            replaced(5),
            replaced(8),
            appended(9, 4)
        ]
    );
}

#[test]
fn a_transaction_that_changed_nothing_sends_nothing() {
    let c = cluster("magoi_nothing");
    let magoi = c.magoi(settings());
    for kind in [RECORDS, PLAIN] {
        let db = partition(&magoi, kind, kind);
        let head = put_all(&db, &[(1, b"one")]);
        let mut tx = db.begin().unwrap();
        tx.get(rk(1)).unwrap();
        // An edit that changes nothing: a missing record stays missing.
        tx.remove(rk(2)).unwrap();
        let sent = c.network.stats().sent;
        assert_eq!(tx.commit().unwrap(), head, "{kind}");
        assert_eq!(c.network.stats().sent, sent, "{kind}");
        assert_eq!(db.head().unwrap(), head, "{kind}");
    }
}
