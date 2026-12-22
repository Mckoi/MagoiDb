//! The reference model's handle: its key rule, its keys, the type it takes, and the
//! write set its commit stores, which the merge reads.

use std::io::Write;
use std::ops::{Bound, RangeBounds};

use super::support::{PLAIN, cluster, get, partition, put_all, rk, settings};
use crate::engine::*;
use crate::model::named::{self, WRITE_SET};
use crate::model::{self, Change, SYSTEM_KEYS};
use crate::test_support::Rng;

fn refused<T: std::fmt::Debug>(result: Result<T, Error>, key: RecordKey) -> bool {
    match result {
        Err(err) => matches!(named::Error::of(&err), Some(named::Error::SystemKey(k)) if *k == key),
        Ok(value) => panic!("not refused: {value:?}"),
    }
}

/// The write set of the entry at `head`.
fn write_set_at<C: Connector>(db: &Partition<C>, head: Head) -> Vec<(RecordKey, Change)> {
    let written = named::view_at(db, head.index)
        .unwrap()
        .get(WRITE_SET)
        .unwrap();
    model::decode_write_set(&written).unwrap()
}

fn conflict_on(result: Result<Head, Error>, key: u128) {
    match result {
        Err(Error::Rejected {
            reason: CommitRejection::Conflict(detail),
            ..
        }) => assert_eq!(detail, key.to_le_bytes()),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn system_keys_are_refused_by_every_edit_and_can_be_read() {
    let c = cluster("named_system_keys");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", named::KIND);
    put_all(&db, &[(1, b"one")]);
    let mut tx = named::begin(&db).unwrap();
    for key in [rk(*SYSTEM_KEYS.start()), WRITE_SET] {
        assert!(refused(tx.put(key, b"x"), key));
        assert!(refused(tx.remove(key), key));
        assert!(refused(tx.insert(key, 0, b"x"), key));
        assert!(refused(tx.delete(key, 0, 0), key));
        assert!(refused(tx.overwrite(key, 0, b""), key));
        assert!(refused(tx.append(key, b"x"), key));
        assert!(refused(tx.compact(key), key));
        assert!(refused(tx.record_mut(key), key));
        assert!(refused(tx.appender(key), key));
        // Through the shared interface too, as collections edit.
        assert!(refused(Edit::put(&mut tx, key, b"x"), key));
    }
    // The write set of the commit before, one entry, can be read.
    assert_eq!(
        tx.record(WRITE_SET).unwrap().len(),
        model::WRITE_SET_ENTRY_BYTES as u64
    );
    assert_eq!(tx.len(WRITE_SET).unwrap(), 25);
    // The key below the system keys is an ordinary one.
    let below = rk(SYSTEM_KEYS.start() - 1);
    tx.put(below, b"mine").unwrap();
    tx.commit().unwrap();
    assert_eq!(get(&db, SYSTEM_KEYS.start() - 1), b"mine");
}

#[test]
fn begin_and_view_refuse_another_type() {
    let c = cluster("named_wrong_type");
    let engine = c.engine(settings());
    let plain = partition(&engine, "plain", PLAIN);
    let wrong = |err: Error| matches!(named::Error::of(&err), Some(named::Error::WrongType(kind)) if kind == PLAIN);
    assert!(wrong(named::begin(&plain).unwrap_err()));
    assert!(wrong(named::view(&plain).unwrap_err()));
    assert!(wrong(named::view_at(&plain, 0).unwrap_err()));
}

#[test]
fn keys_end_before_the_system_keys() {
    let c = cluster("named_keys");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", named::KIND);
    let below_system = *SYSTEM_KEYS.start() - 1;
    let present = [0, 1, 5, 9, 100, below_system];
    let records: Vec<(u128, &[u8])> = present.iter().map(|&k| (k, &b"x"[..])).collect();
    put_all(&db, &records);
    // A record at the first system key, which the handle refuses to write: a bare
    // transaction, on the head and with the stamp the merge asks for, writes it, so
    // that `keys` has it to leave out.
    let first_system = rk(*SYSTEM_KEYS.start());
    let mut bare = db.begin().unwrap();
    bare.put(first_system, b"system").unwrap();
    let base = bare.base().index;
    bare.put(named::STAMP, &base.to_le_bytes()).unwrap();
    bare.commit().unwrap();
    let view = named::view(&db).unwrap();
    // The write set and the system record are there, and are not yielded.
    assert!(view.len(WRITE_SET).unwrap() > 0);
    assert_eq!(view.get(first_system).unwrap(), b"system");
    let tx = named::begin(&db).unwrap();
    use Bound::{Excluded, Included, Unbounded};
    let mut rng = Rng::new(5);
    let mut edges = vec![
        0,
        1,
        5,
        100,
        below_system,
        below_system + 1,
        u128::MAX - 1,
        u128::MAX,
    ];
    edges.extend((0..6).map(|_| u128::from(rng.below(120))));
    for &a in &edges {
        for &b in &edges {
            for range in [
                (Included(a), Included(b)),
                (Included(a), Excluded(b)),
                (Excluded(a), Included(b)),
                (Excluded(a), Excluded(b)),
                (Included(a), Unbounded),
                (Excluded(a), Unbounded),
                (Unbounded, Included(b)),
                (Unbounded, Excluded(b)),
            ] {
                let want: Vec<u128> = present
                    .iter()
                    .copied()
                    .filter(|k| range.contains(k))
                    .collect();
                let range = (range.0.map(rk), range.1.map(rk));
                let from_view: Vec<u128> = view.keys(range).map(|k| k.unwrap().as_u128()).collect();
                let from_tx: Vec<u128> = tx.keys(range).map(|k| k.unwrap().as_u128()).collect();
                assert_eq!(from_view, want, "{range:?}");
                assert_eq!(from_tx, want, "{range:?}");
            }
        }
    }
    let all: Vec<u128> = view
        .keys(..=rk(u128::MAX))
        .map(|k| k.unwrap().as_u128())
        .collect();
    assert_eq!(all, present);
    // Through the shared interface too.
    let all: Vec<u128> = Snapshot::keys(&view, ..)
        .map(|k| k.unwrap().as_u128())
        .collect();
    assert_eq!(all, present);
    // A handle found by its key, and one that goes on, end there as well: one opened by the
    // last key and one on a system key too, which can be read.
    let walk = |record: Option<Record<'_, _>>| -> Vec<u128> {
        let mut keys = Vec::new();
        let Some(mut record) = record else {
            return keys;
        };
        loop {
            keys.push(record.key().as_u128());
            if !record.next_record().unwrap() {
                return keys;
            }
        }
    };
    for from in [0, 5, 6, below_system] {
        let want: Vec<u128> = present.into_iter().filter(|k| *k >= from).collect();
        assert_eq!(walk(view.record_from(rk(from)).unwrap()), want);
        assert_eq!(walk(tx.record_from(rk(from)).unwrap()), want);
        assert_eq!(walk(Snapshot::record_from(&view, rk(from)).unwrap()), want);
        assert_eq!(walk(Snapshot::record_from(&tx, rk(from)).unwrap()), want);
    }
    for key in [first_system, WRITE_SET, rk(u128::MAX)] {
        assert!(view.record_from(key).unwrap().is_none());
        assert!(tx.record_from(key).unwrap().is_none());
    }
    for key in [rk(below_system), first_system] {
        assert_eq!(walk(Some(view.record(key).unwrap())), [key.as_u128()]);
        assert_eq!(walk(Some(tx.record(key).unwrap())), [key.as_u128()]);
    }
}

#[test]
fn the_write_set_holds_exactly_the_keys_edited() {
    let c = cluster("named_write_set");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", named::KIND);
    put_all(&db, &[(3, b"three"), (9, b"nine")]);
    let mut tx = named::begin(&db).unwrap();
    tx.put(rk(5), b"five").unwrap();
    tx.insert(rk(1), 0, b"one").unwrap();
    tx.delete(rk(3), 0, 2).unwrap();
    tx.append(rk(9), b"!").unwrap();
    tx.append(rk(2), b"two").unwrap();
    tx.append(rk(3), b"!").unwrap();
    tx.append(rk(5), b"!").unwrap();
    tx.overwrite(rk(9), 0, b"").unwrap();
    // Through the handles, with bytes.
    let mut handle = tx.record_mut(rk(11)).unwrap();
    handle.write_all(b"x").unwrap();
    handle.finish().unwrap();
    let mut appender = tx.appender(rk(12)).unwrap();
    appender.write_all(b"y").unwrap();
    appender.finish().unwrap();
    // An edit of no bytes is not declared.
    tx.remove(rk(6)).unwrap();
    let head = tx.commit().unwrap();
    let replaced = |k| (rk(k), Change::Replaced);
    let appended = |k, from| (rk(k), Change::Appended { from });
    assert_eq!(
        write_set_at(&db, head),
        [
            replaced(1),
            appended(2, 0),
            replaced(3),
            replaced(5),
            appended(9, 4),
            replaced(11),
            appended(12, 0),
        ]
    );
    // A failed edit fails the commit, which sends nothing.
    let mut tx = named::begin(&db).unwrap();
    tx.put(rk(7), b"seven").unwrap();
    assert!(tx.delete(rk(8), 0, 1).is_err());
    assert!(tx.commit().is_err());
    assert_eq!(db.head().unwrap(), head);
}

/// An edit made only through a record handle is declared: the merge sees it, and it
/// conflicts with another client's change to the record. Two clients' handles on two
/// records merge.
#[test]
fn an_edit_through_a_handle_is_declared_and_merged() {
    let c = cluster("named_handle_edits");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", named::KIND);
    put_all(&db, &[(1, b"abc"), (2, b"def")]);

    let mut a = named::begin(&db).unwrap();
    let mut b = named::begin(&db).unwrap();
    a.put(rk(1), b"A").unwrap();
    let mut handle = b.record_mut(rk(1)).unwrap();
    handle.write_all(b"x").unwrap();
    handle.finish().unwrap();
    a.commit().unwrap();
    conflict_on(b.commit(), 1);
    assert_eq!(get(&db, 1), b"A");

    let mut a = named::begin(&db).unwrap();
    let mut b = named::begin(&db).unwrap();
    let mut handle = a.record_mut(rk(1)).unwrap();
    handle.write_all(b"one").unwrap();
    handle.finish().unwrap();
    let mut handle = b.record_mut(rk(2)).unwrap();
    handle.write_all(b"two").unwrap();
    handle.finish().unwrap();
    a.commit().unwrap();
    b.commit().unwrap();
    assert_eq!(get(&db, 1), b"one");
    assert_eq!(get(&db, 2), b"two");
}

#[test]
fn a_transaction_that_changed_nothing_sends_nothing() {
    let c = cluster("named_nothing");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", named::KIND);
    let head = put_all(&db, &[(1, b"one")]);
    let mut tx = named::begin(&db).unwrap();
    tx.get(rk(1)).unwrap();
    tx.remove(rk(2)).unwrap();
    let sent = c.network.stats().sent;
    assert_eq!(tx.commit().unwrap(), head);
    assert_eq!(c.network.stats().sent, sent);
}

#[test]
fn two_transactions_on_one_base_merge_or_are_rejected_as_the_type_says() {
    let c = cluster("magoi_two");
    let engine = c.engine(settings());
    let records = partition(&engine, "records", named::KIND);
    let plain = partition(&engine, "plain", PLAIN);

    // Different records merge.
    let mut a = named::begin(&records).unwrap();
    let mut b = named::begin(&records).unwrap();
    a.put(rk(1), b"one").unwrap();
    b.put(rk(2), b"two").unwrap();
    let ha = a.commit().unwrap();
    let hb = b.commit().unwrap();
    assert_eq!(hb.index, ha.index + 1);
    assert_eq!(get(&records, 1), b"one");
    assert_eq!(get(&records, 2), b"two");

    // The same record conflicts, with its key as the detail.
    let mut a = named::begin(&records).unwrap();
    let mut b = named::begin(&records).unwrap();
    a.put(rk(1), b"a").unwrap();
    b.put(rk(1), b"b").unwrap();
    let ha = a.commit().unwrap();
    match b.commit() {
        Err(Error::Rejected {
            reason: CommitRejection::Conflict(detail),
            head,
        }) => {
            assert_eq!(detail, 1u128.to_le_bytes());
            assert_eq!(head, ha);
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(get(&records, 1), b"a");

    // A type that does not merge takes only the first.
    let mut a = plain.begin().unwrap();
    let mut b = plain.begin().unwrap();
    a.put(rk(1), b"a").unwrap();
    b.put(rk(2), b"b").unwrap();
    a.commit().unwrap();
    assert!(matches!(
        b.commit(),
        Err(Error::Rejected {
            reason: CommitRejection::Stale,
            ..
        })
    ));
    assert_eq!(plain.view().unwrap().get(rk(2)).unwrap(), b"");
}
