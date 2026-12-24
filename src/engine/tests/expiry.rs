//! Work that has become too old to commit: a transaction, a commit in doubt and an upload
//! whose blocks are from below the partition's line.

use super::support::{PLAIN, get, partition, put_all, rk, settings};
use crate::engine::*;
use crate::model::worth_another_attempt;
use crate::partition::CommitRejection;
use crate::test_support::{SimConnector, client_cluster_with_lines, outlive_the_line};

fn is_expired(result: &Result<Head, Error>) -> bool {
    let expired = CommitRejection::Expired;
    matches!(result, Err(Error::Rejected { reason, .. }) if *reason == expired)
}

fn upload(db: &Partition<SimConnector>, bytes: &[u8]) -> Uploaded {
    let mut upload = db.upload();
    upload.append(bytes).unwrap();
    upload.finish().unwrap()
}

/// A transaction writes some of its changes early, because it has little memory, and more
/// of them long after. Its commit names the oldest block it wrote to, so it is refused. Run
/// again, it is committed. A transaction as old that has written nothing yet is committed.
#[test]
fn a_transaction_that_wrote_long_ago_is_run_again() {
    let c = client_cluster_with_lines("magoi_expired_tx");
    let engine = c.engine(Settings {
        tree_memory_budget: 64,
        ..settings()
    });
    let db = partition(&engine, "db", PLAIN);
    let run = |tx: &mut Tx<SimConnector>, keys: std::ops::Range<u128>| {
        for key in keys {
            tx.put(rk(key), &[key as u8; 60]).unwrap();
        }
    };
    let mut tx = db.begin().unwrap();
    run(&mut tx, 0..8);
    let early = tx.tree().store().written().oldest.expect("an early write");
    outlive_the_line(&c);
    run(&mut tx, 8..16);
    assert_eq!(tx.tree().store().written().oldest, Some(early));
    let result = tx.commit();
    assert!(is_expired(&result), "{result:?}");
    assert!(worth_another_attempt(&CommitRejection::Expired));

    let mut tx = db.begin().unwrap();
    run(&mut tx, 0..16);
    tx.commit().unwrap();
    for key in 0..16 {
        assert_eq!(get(&db, key), [key as u8; 60]);
    }

    let mut idle = c
        .engine(settings())
        .partition("db")
        .unwrap()
        .begin()
        .unwrap();
    outlive_the_line(&c);
    idle.put(rk(1), b"late").unwrap();
    idle.commit().unwrap();
    assert_eq!(get(&db, 1), b"late");
}

/// A commit that ended in doubt before it was added is refused when it is resumed long
/// after. One that was added is answered with its entry, however old it is.
#[test]
fn a_commit_resumed_long_after_gets_its_true_answer() {
    let c = client_cluster_with_lines("magoi_expired_doubt");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
    put_all(&db, &[(1, b"one")]);
    let mut tx = db.begin().unwrap();
    tx.put(rk(1), b"two").unwrap();
    for i in 0..3 {
        c.stop_partition_server(i);
    }
    let Err(Error::InDoubt(pending)) = tx.commit() else {
        panic!("in doubt");
    };
    outlive_the_line(&c);
    for i in 0..3 {
        c.start_partition_server(i);
    }
    outlive_the_line(&c);
    let result = db.resume(pending);
    assert!(is_expired(&result), "{result:?}");
    assert_eq!(get(&db, 1), b"one");
}

/// An upload expires while a transaction that adopted it is open, so its commit is refused
/// and is worth another attempt. That attempt is refused by `adopt` itself, with an error
/// that says to upload the bytes again.
#[test]
fn an_upload_that_expired_is_refused_once() {
    let c = client_cluster_with_lines("magoi_expired_upload");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
    let bytes = [7; 200];
    let old = upload(&db, &bytes);
    let mut tx = db.begin().unwrap();
    outlive_the_line(&c);
    // The transaction began before the line moved, so it does not know yet.
    tx.adopt(rk(1), &old).unwrap();
    let result = tx.commit();
    assert!(is_expired(&result), "{result:?}");

    // Asked first, the transaction is still good.
    let mut tx = db.begin().unwrap();
    let refused = tx.check_upload(&old);
    assert!(matches!(refused, Err(Error::UploadExpired)));
    tx.put(rk(2), b"two").unwrap();
    tx.commit().unwrap();
    // Refused by `adopt`, it cannot be committed without the record.
    let mut tx = db.begin().unwrap();
    tx.put(rk(3), b"three").unwrap();
    assert!(matches!(tx.adopt(rk(1), &old), Err(Error::UploadExpired)));
    assert!(matches!(tx.commit(), Err(Error::UploadExpired)));
    assert_eq!((get(&db, 1), get(&db, 3)), (vec![], vec![]));

    let mut tx = db.begin().unwrap();
    tx.adopt(rk(1), &upload(&db, &bytes)).unwrap();
    tx.commit().unwrap();
    assert_eq!(get(&db, 1), bytes);
}
