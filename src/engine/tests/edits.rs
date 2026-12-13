//! Edits against a model, system keys, and the write set a commit sends.

use std::collections::BTreeMap;
use std::io;

use super::support::{PLAIN, cluster, cluster_with, get, partition, put_all, rk, settings};
use crate::block_store::BlockStore;
use crate::btree::{BTree, BTreeError};
use crate::engine::*;
use crate::model::named;
use crate::partition::merge::{Decision, MergeFunction, Proposal};
use crate::test_support::Rng;

#[test]
fn edits_by_offset_against_a_model() {
    let c = cluster("magoi_model");
    let engine = c.engine(settings());
    for (kind, seed) in [(PLAIN, 7), (PLAIN, 13)] {
        let db = partition(&engine, &format!("{kind}-{seed}"), kind);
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
            // Whether an edit was refused, which fails the commit.
            let mut refused = false;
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
                        refused = true;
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
            if refused {
                // A failed edit fails the commit, even one that changed nothing: it
                // returns the edit's error and sends nothing.
                let err = tx.commit().unwrap_err();
                assert!(
                    matches!(err, Error::Tree(BTreeError::OutOfBounds { .. })),
                    "{context}: {err:?}"
                );
                assert_eq!(db.head().unwrap(), head, "{context}");
                continue;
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
fn any_key_can_be_edited() {
    let c = cluster("magoi_any_key");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
    let (first, last) = (rk(u128::MAX - 0xFFFF), rk(u128::MAX));
    let mut tx = db.begin().unwrap();
    for key in [first, last] {
        tx.put(key, b"abc").unwrap();
        tx.insert(key, 3, b"de").unwrap();
        tx.overwrite(key, 0, b"A").unwrap();
        tx.delete(key, 1, 1).unwrap();
        tx.append(key, b"!").unwrap();
        tx.compact(key).unwrap();
        let mut handle = tx.record_mut(key).unwrap();
        handle.append(b"?").unwrap();
        handle.finish().unwrap();
    }
    tx.commit().unwrap();
    let view = db.view().unwrap();
    for key in [first, last] {
        assert_eq!(view.get(key).unwrap(), b"Acde!?");
    }
    // And `keys` yields them, the top 65,536 included.
    let keys: Vec<_> = view.keys(..).collect::<Result<_, _>>().unwrap();
    assert_eq!(keys, [first, last]);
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
fn a_type_of_the_applications_own_reads_a_key_the_client_put() {
    let c = cluster_with("magoi_put_system", |c| {
        c.registry.register("gated", || Box::new(Gated));
    });
    let engine = c.engine(settings());
    let db = partition(&engine, "db", "gated");
    let mut tx = db.begin().unwrap();
    tx.put(rk(1), b"one").unwrap();
    tx.put(GATE, b"shut").unwrap();
    match tx.commit() {
        Err(Error::Rejected {
            reason: CommitRejection::Conflict(detail),
            ..
        }) => assert_eq!(detail, b"shut"),
        other => panic!("unexpected {other:?}"),
    }
    let mut tx = db.begin().unwrap();
    tx.put(rk(1), b"one").unwrap();
    tx.put(GATE, b"open").unwrap();
    tx.commit().unwrap();
    let tx = db.begin().unwrap();
    assert_eq!(tx.get(rk(1)).unwrap(), b"one");
    assert_eq!(tx.get(GATE).unwrap(), b"open");
    // The transaction wrote no write set: that is a model's.
    assert_eq!(tx.len(named::WRITE_SET).unwrap(), 0);
}

#[test]
fn the_edit_log_holds_exactly_the_keys_edited_with_their_kinds() {
    use EditKind::{Appended, Changed};
    let c = cluster("magoi_edit_log");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
    put_all(&db, &[(3, b"three"), (9, b"nine")]);
    let mut tx = db.begin().unwrap();
    assert!(!tx.has_pending());
    tx.put(rk(5), b"five").unwrap();
    tx.insert(rk(1), 0, b"one").unwrap();
    tx.delete(rk(3), 0, 2).unwrap();
    // An append alone is an append; after another edit of the record it is an
    // ordinary change, and so is one before it (`model/tests/appends.rs`).
    tx.append(rk(9), b"!").unwrap();
    tx.append(rk(2), b"two").unwrap();
    tx.append(rk(3), b"!").unwrap();
    tx.append(rk(5), b"!").unwrap();
    // Through the handles, with bytes: a write is a change, an append an append.
    let mut handle = tx.record_mut(rk(11)).unwrap();
    io::Write::write_all(&mut handle, b"x").unwrap();
    handle.finish().unwrap();
    let mut appender = tx.appender(rk(12)).unwrap();
    io::Write::write_all(&mut appender, b"y").unwrap();
    appender.finish().unwrap();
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
    let edits: Vec<_> = tx.edits().collect();
    assert_eq!(
        edits,
        [
            (rk(1), Changed),
            (rk(2), Appended),
            (rk(3), Changed),
            (rk(5), Changed),
            (rk(8), Changed),
            (rk(9), Appended),
            (rk(11), Changed),
            (rk(12), Appended),
        ]
    );
    assert!(tx.has_pending());
    // The base's lengths, which an append's write set entry needs.
    assert_eq!(tx.base_len(rk(9)).unwrap(), 4);
    assert_eq!(tx.base_len(rk(2)).unwrap(), 0);
    assert_eq!(tx.len(rk(9)).unwrap(), 5);
}

/// An overwrite is an ordinary change: after an append it makes the record changed,
/// one of no bytes notes nothing, and one that fails, past the end, is still noted.
#[test]
fn an_overwrite_is_an_ordinary_change() {
    let c = cluster("magoi_overwrite_noted");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
    put_all(&db, &[(4, b"four"), (7, b"seven"), (9, b"nine")]);
    let mut tx = db.begin().unwrap();
    tx.append(rk(4), b"!").unwrap();
    assert_eq!(tx.edits().next(), Some((rk(4), EditKind::Appended)));
    tx.overwrite(rk(4), 0, b"F").unwrap();
    tx.overwrite(rk(9), 2, b"").unwrap();
    assert_eq!(tx.edits().collect::<Vec<_>>(), [(rk(4), EditKind::Changed)]);
    tx.commit().unwrap();
    // One past the end is refused, and noted, and fails the commit.
    let mut tx = db.begin().unwrap();
    let past = tx.overwrite(rk(7), 4, b"xy");
    assert!(
        matches!(past, Err(Error::Tree(BTreeError::OutOfBounds { .. }))),
        "{past:?}"
    );
    assert_eq!(tx.edits().collect::<Vec<_>>(), [(rk(7), EditKind::Changed)]);
    assert!(matches!(
        tx.commit(),
        Err(Error::Tree(BTreeError::OutOfBounds { .. }))
    ));
    let tx = db.begin().unwrap();
    assert_eq!(tx.get(rk(4)).unwrap(), b"Four!");
    assert_eq!(tx.get(rk(7)).unwrap(), b"seven");
}

#[test]
fn a_transaction_that_changed_nothing_sends_nothing() {
    let c = cluster("magoi_nothing");
    let engine = c.engine(settings());
    {
        let kind = PLAIN;
        let db = partition(&engine, kind, kind);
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

/// Each edit through a record handle is in the edit log with its kind, a run applied
/// when the handle is dropped included.
#[test]
fn every_handle_edit_is_in_the_edit_log() {
    use EditKind::{Appended, Changed};
    let c = cluster("magoi_handle_edits");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
    let records: Vec<(u128, &[u8])> = (1..=7).map(|k| (k, &b"abcdef"[..])).collect();
    put_all(&db, &records);
    let mut tx = db.begin().unwrap();
    let mut h = tx.record_mut(rk(1)).unwrap();
    h.insert(b"x").unwrap();
    h.finish().unwrap();
    let mut h = tx.record_mut(rk(2)).unwrap();
    h.delete(2).unwrap();
    h.finish().unwrap();
    let mut h = tx.record_mut(rk(3)).unwrap();
    h.insert_zeros(4).unwrap();
    h.finish().unwrap();
    let mut h = tx.record_mut(rk(4)).unwrap();
    h.truncate(2).unwrap();
    h.finish().unwrap();
    let mut h = tx.record_mut(rk(5)).unwrap();
    h.append(b"!").unwrap();
    h.finish().unwrap();
    let mut h = tx.record_mut(rk(6)).unwrap();
    h.truncate(9).unwrap();
    h.finish().unwrap();
    // Gathered bytes, applied when the handle is dropped.
    let mut h = tx.record_mut(rk(7)).unwrap();
    io::Write::write_all(&mut h, b"zz").unwrap();
    drop(h);
    let edits: Vec<_> = tx.edits().collect();
    assert_eq!(
        edits,
        [
            (rk(1), Changed),
            (rk(2), Changed),
            (rk(3), Changed),
            (rk(4), Changed),
            (rk(5), Appended),
            (rk(6), Changed),
            (rk(7), Changed),
        ]
    );
    tx.commit().unwrap();
    assert_eq!(get(&db, 7), b"zzcdef");
}
