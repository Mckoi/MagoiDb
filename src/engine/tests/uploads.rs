//! Bytes stored apart from any transaction, and adopted by one (`Partition::upload`,
//! `Tx::adopt`).

use super::support::{PLAIN, cluster, get, partition, put_all, rk, settings};
use crate::engine::upload::GATHERED;
use crate::engine::*;
use crate::test_support::SimConnector;
use crate::transport::sim::Crash;
use crate::wire::{Message, NodeId};

/// Bytes that show a piece lost, sent twice or out of its place.
fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i ^ (i >> 7) ^ 0x5A) as u8).collect()
}

fn upload(db: &Partition<SimConnector>, bytes: &[u8], piece: usize) -> Uploaded {
    let mut upload = db.upload();
    for piece in bytes.chunks(piece) {
        upload.append(piece).unwrap();
    }
    assert_eq!(upload.len(), bytes.len() as u64);
    upload.finish().unwrap()
}

/// One upload under two keys, one in place of a record there is, in two transactions, with other
/// commits before and between; one rolled back leaves nothing; and each is the same bytes.
#[test]
fn an_upload_is_adopted_by_any_transaction_of_its_partition() {
    let c = cluster("magoi_upload");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
    put_all(&db, &[(1, b"one"), (2, b"two"), (3, b"three")]);
    let bytes = pattern(5_000);
    let uploaded = upload(&db, &bytes, 333);
    assert_eq!((uploaded.len(), uploaded.is_empty()), (5_000, false));
    assert_eq!(db.head().unwrap().index, db.view().unwrap().head().index);
    put_all(&db, &[(4, b"four")]);
    for key in [2, 9] {
        let mut tx = db.begin().unwrap();
        tx.adopt(rk(key), &uploaded).unwrap();
        // It is the transaction's to read and to change.
        assert_eq!(tx.get(rk(key)).unwrap(), bytes);
        assert_eq!(
            tx.edits().collect::<Vec<_>>(),
            [(rk(key), EditKind::Changed)]
        );
        tx.commit().unwrap();
    }
    let mut dropped = db.begin().unwrap();
    dropped.adopt(rk(10), &uploaded).unwrap();
    drop(dropped);
    let mut changed = db.begin().unwrap();
    changed.adopt(rk(11), &uploaded).unwrap();
    changed.overwrite(rk(11), 0, b"other").unwrap();
    changed.commit().unwrap();
    for key in [2, 9] {
        assert_eq!(get(&db, key), bytes, "record {key}");
    }
    assert_eq!(get(&db, 11)[..5], *b"other");
    assert_eq!(get(&db, 11)[5..], bytes[5..]);
    assert_eq!(get(&db, 10), b"");
    for (key, there) in [(1, "one"), (3, "three"), (4, "four")] {
        assert_eq!(get(&db, key), there.as_bytes());
    }
}

/// Of no bytes, it makes the record one of no bytes, which is none.
#[test]
fn an_upload_of_nothing_removes_the_record() {
    let c = cluster("magoi_upload_empty");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
    put_all(&db, &[(1, b"one")]);
    let nothing = db.upload().finish().unwrap();
    assert!(nothing.is_empty());
    let mut tx = db.begin().unwrap();
    // Onto no record it changes nothing, and notes nothing.
    tx.adopt(rk(2), &nothing).unwrap();
    assert_eq!(tx.edits().count(), 0);
    tx.adopt(rk(1), &nothing).unwrap();
    assert_eq!(tx.edits().collect::<Vec<_>>(), [(rk(1), EditKind::Changed)]);
    tx.commit().unwrap();
    assert_eq!(get(&db, 1), b"");
}

/// What is gathered goes into the tree as whole leaves: the bytes are the same at and beside each
/// length where it does, however they come.
#[test]
fn an_upload_is_gathered_into_leaves() {
    let c = cluster("magoi_upload_gathered");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
    for len in [GATHERED - 1, GATHERED, GATHERED + 5, 2 * GATHERED] {
        let bytes = pattern(len);
        for piece in [len, GATHERED, 300] {
            let uploaded = upload(&db, &bytes, piece);
            let mut tx = db.begin().unwrap();
            tx.adopt(rk(1), &uploaded).unwrap();
            assert!(tx.get(rk(1)).unwrap() == bytes, "{len} by {piece}");
        }
    }
}

/// The blocks are of the caps of the partition it was made for.
#[test]
fn an_upload_of_another_partition_is_refused() {
    let c = cluster("magoi_upload_other");
    let engine = c.engine(settings());
    let (db, other) = (
        partition(&engine, "db", PLAIN),
        partition(&engine, "other", PLAIN),
    );
    let uploaded = upload(&other, &pattern(100), 100);
    let mut tx = db.begin().unwrap();
    let refused = tx.adopt(rk(1), &uploaded);
    assert!(matches!(
        refused,
        Err(Error::Partition(PartitionError::NotFound))
    ));
    // Nothing was edited.
    tx.put(rk(2), b"two").unwrap();
    tx.commit().unwrap();
    assert_eq!(get(&db, 2), b"two");
}

/// Dropped part way, an upload gives its clients back.
#[test]
fn an_upload_dropped_gives_its_clients_back() {
    let c = cluster("magoi_upload_dropped");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
    let idle = engine.idle_addresses();
    let mut dropped = db.upload();
    dropped.append(&pattern(3_000)).unwrap();
    drop(dropped);
    upload(&db, &pattern(3_000), 3_000);
    assert_eq!(engine.idle_addresses(), idle);
}

/// Finished, it is synced: every block server loses power before the transaction that adopts it
/// reads its branches, and again after the commit.
#[test]
fn an_upload_outlives_a_power_loss_before_its_commit_and_after_it() {
    let c = cluster("magoi_upload_power");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
    put_all(&db, &[(1, b"one")]);
    let bytes = pattern(4_000);
    let uploaded = upload(&db, &bytes, 1_000);
    let lose_power = || {
        for server in 1..=3 {
            let reads = |m: &Message| matches!(m, Message::Read { .. });
            c.network
                .crash_on_step(NodeId(server), Crash::PowerLoss, reads);
        }
    };
    // Clients that have cached nothing, so that each reads from the servers.
    let fresh = || c.engine(settings()).partition("db").unwrap();
    lose_power();
    let mut tx = fresh().begin().unwrap();
    tx.adopt(rk(5), &uploaded).unwrap();
    tx.commit().unwrap();
    assert_eq!(get(&db, 5), bytes);
    let before = c.network.stats().power_losses;
    assert!(before > 0);
    lose_power();
    assert_eq!(get(&fresh(), 5), bytes);
    assert!(c.network.stats().power_losses > before);
}
