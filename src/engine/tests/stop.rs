//! Stopping a transaction or a view by a flag (`docs/sql-stop-plan.md`, section 5, "Other
//! data models"): what any model built on them has.

use std::io::{Read, Write};

use super::support::{PLAIN, cluster, get, partition, put_all, rk, settings};
use crate::engine::*;
use crate::test_support::SimConnector;

fn is_stopped<T: std::fmt::Debug>(result: Result<T, Error>) -> bool {
    matches!(result, Err(Error::Tree(BTreeError::Stopped)))
}

/// A record's bytes, read through a handle, which `flag` is set in the middle of.
fn scan<S: Snapshot>(s: &S, flag: &StopFlag) -> Result<Vec<u8>, Error> {
    let mut record = s.record(rk(1))?;
    let mut bytes = vec![0; 20];
    record.read_exact(&mut bytes)?;
    flag.stop(StopReason::TimedOut);
    record.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The keys, `flag` set after the first.
fn keys<S: Snapshot>(s: &S, flag: &StopFlag) -> Result<Vec<RecordKey>, Error> {
    let mut keys = s.keys(..);
    let first = keys.next().expect("a record")?;
    flag.stop(StopReason::TimedOut);
    let rest = keys.by_ref().collect::<Result<Vec<_>, _>>()?;
    assert!(keys.next().is_none());
    Ok([vec![first], rest].concat())
}

#[test]
fn a_transaction_is_stopped_over_committed_records_and_its_own() {
    let c = cluster("magoi_stop_tx");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
    for committed in [true, false] {
        let begin = || {
            let mut tx = db.begin().unwrap();
            if !committed {
                for key in 1..4 {
                    tx.put(rk(key), &[key as u8; 200]).unwrap();
                }
            }
            let flag = StopFlag::new();
            tx.set_stop(Some(flag.clone()));
            assert!(tx.stop_flag().is_some());
            (tx, flag)
        };
        if committed {
            put_all(&db, &[(1, &[1; 200]), (2, &[2; 200]), (3, &[3; 200])]);
        }
        let (tx, flag) = begin();
        tx.check_stop().unwrap();
        assert!(is_stopped(scan(&tx, &flag)));
        assert!(is_stopped(tx.check_stop()));
        let (tx, flag) = begin();
        assert!(is_stopped(keys(&tx, &flag)));
        assert!(is_stopped(tx.len(rk(1))));
        assert!(is_stopped(tx.get(rk(1))));
        // An edit: the transaction cannot commit, as after any failed edit.
        let (mut tx, flag) = begin();
        tx.put(rk(9), b"before").unwrap();
        flag.stop(StopReason::Cancelled);
        assert!(is_stopped(tx.put(rk(9), b"after")));
        tx.set_stop(None);
        assert_eq!(tx.get(rk(9)).unwrap(), b"before");
        assert!(is_stopped(tx.commit()));
        assert!(get(&db, 9).is_empty());
    }
}

/// Each way to edit a record is stopped, and fails the commit; a read stopped between two
/// edits does not, which is why a model ends its transaction itself.
#[test]
fn a_stopped_edit_fails_the_commit_and_a_stopped_read_does_not() {
    let c = cluster("magoi_stop_edits");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
    put_all(&db, &[(1, &[1; 200])]);
    // Each sets the flag just before its edit: a handle is opened by a read.
    type Edit = fn(&mut Tx<SimConnector>, &dyn Fn()) -> Result<(), Error>;
    let edits: &[(&str, Edit)] = &[
        ("insert", |tx, stop| {
            stop();
            tx.insert(rk(1), 3, b"more")
        }),
        ("delete", |tx, stop| {
            stop();
            tx.delete(rk(1), 3, 4)
        }),
        ("overwrite", |tx, stop| {
            stop();
            tx.overwrite(rk(1), 3, b"more")
        }),
        ("append", |tx, stop| {
            stop();
            tx.append(rk(1), b"more")
        }),
        ("compact", |tx, stop| {
            stop();
            tx.compact(rk(1)).map(drop)
        }),
        ("a record's write", |tx, stop| {
            let mut record = tx.record_mut(rk(1))?;
            record.write_all(b"more")?;
            stop();
            record.finish().map(drop)
        }),
        ("an appender's", |tx, stop| {
            let mut record = tx.appender(rk(1))?;
            record.write_all(b"more")?;
            stop();
            Ok(record.flush()?)
        }),
    ];
    for (name, edit) in edits {
        let mut tx = db.begin().unwrap();
        tx.put(rk(2), b"before").unwrap();
        let flag = StopFlag::new();
        tx.set_stop(Some(flag.clone()));
        let result = edit(&mut tx, &|| flag.stop(StopReason::Cancelled));
        assert!(is_stopped(result), "{name}");
        tx.set_stop(None);
        assert!(is_stopped(tx.commit()), "{name}");
    }
    assert!(get(&db, 2).is_empty());
    let mut tx = db.begin().unwrap();
    tx.put(rk(2), b"one").unwrap();
    let flag = StopFlag::new();
    flag.stop(StopReason::Cancelled);
    tx.set_stop(Some(flag));
    assert!(is_stopped(tx.get(rk(1))));
    tx.set_stop(None);
    tx.put(rk(3), b"two").unwrap();
    tx.commit().unwrap();
    assert_eq!(get(&db, 3), b"two");
}

#[test]
fn a_view_is_stopped_and_goes_on_once_its_flag_is_out() {
    let c = cluster("magoi_stop_view");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
    put_all(&db, &[(1, &[1; 200]), (2, &[2; 200])]);
    let mut view = db.view().unwrap();
    for listed in [false, true] {
        let flag = StopFlag::new();
        view.set_stop(Some(flag.clone()));
        view.check_stop().unwrap();
        assert!(match listed {
            true => is_stopped(keys(&view, &flag)),
            false => is_stopped(scan(&view, &flag)),
        });
        assert!(is_stopped(view.check_stop()));
        view.set_stop(None);
        assert_eq!(view.get(rk(1)).unwrap(), [1; 200]);
    }
}

/// No commit is stopped: one goes through with a set flag left in, though its flush reads the
/// neighbours of what the transaction removed.
#[test]
fn a_commit_is_not_stopped() {
    let c = cluster("magoi_stop_commit");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
    // Each leaves a branch too short, which the flush fills from one it has to read.
    for removed in [48, 112, 240] {
        put_all(&db, &[(1, &[1; 600]), (2, &[2; 600])]);
        let mut tx = db.begin().unwrap();
        tx.delete(rk(1), 16, removed).unwrap();
        let flag = StopFlag::new();
        flag.stop(StopReason::Closing);
        tx.set_stop(Some(flag));
        tx.commit().unwrap();
        assert_eq!(get(&db, 1).len() as u64, 600 - removed);
    }
    // One whose flag is in a transaction that changed nothing.
    let mut tx = db.begin().unwrap();
    let flag = StopFlag::new();
    flag.stop(StopReason::Closing);
    tx.set_stop(Some(flag));
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
}
