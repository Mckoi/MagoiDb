//! Appends through the reference model's handle: which edits are explicit appends,
//! what each key's write set entry says, and that appends keep the leaves already
//! stored and merge with other transactions' appends. And compactions, which merge
//! with them too. Moved from the client API's tests in build step 4, when the write
//! set became the model's.

use std::io::{self, BufWriter, Seek, SeekFrom, Write};

use super::support::{caps, cluster, get, partition, put_all, rk, settings};
use crate::btree::{BTree, Snapshot};
use crate::engine::{CommitRejection, Connector, Engine, Error, Head, Partition, RecordKey};
use crate::model::named::{self, Tx, WRITE_SET};
use crate::model::{self, Change};
use crate::partition::tree_config;
use crate::test_support::{Rng, SimCluster, SimConnector, sim_client_config, transact};

/// An edit that a test makes to record 1 with some bytes.
type Edit = fn(&mut Tx<SimConnector>, &[u8]);

/// The write set of the entry at `head`.
fn write_set_at<C: Connector>(db: &Partition<C>, head: Head) -> Vec<(RecordKey, Change)> {
    let written = db.view_at(head.index).unwrap().get(WRITE_SET).unwrap();
    model::decode_write_set(&written).unwrap()
}

fn appended(key: u128, from: u64) -> (RecordKey, Change) {
    (rk(key), Change::Appended { from })
}

fn replaced(key: u128) -> (RecordKey, Change) {
    (rk(key), Change::Replaced)
}

/// Whether the first `len` bytes of record `key` are stored as the same leaves and
/// holes at two heads: whether the edit between them left those leaves alone.
fn kept(c: &mut SimCluster, a: Head, b: Head, key: u128, len: u64) -> bool {
    let tree = BTree::open(c.client(sim_client_config()), None, tree_config(caps())).unwrap();
    let (a, b) = (Snapshot::at(a.root), Snapshot::at(b.root));
    tree.same_prefix_at(a, b, rk(key), len).unwrap()
}

/// Record 1 is three bytes, a leaf well short of the 16-byte cap, which an ordinary
/// write at the end joins and so writes again.
fn short_record(
    name: &str,
) -> (
    SimCluster,
    Engine<SimConnector>,
    Partition<SimConnector>,
    Head,
) {
    let c = cluster(name);
    let engine = c.engine(settings());
    let db = partition(&engine, "db", named::KIND);
    let head = put_all(&db, &[(1, b"abc")]);
    (c, engine, db, head)
}

#[test]
fn writes_at_the_end_are_ordinary_changes_and_join_the_last_leaf() {
    let (mut c, _magoi, db, mut head) = short_record("magoi_end_writes");
    let mut want = b"abc".to_vec();
    // `Tx::insert` at the length, a `Write` at the end, and `RecordMut::insert` there.
    let edits: [Edit; 3] = [
        |tx, bytes| {
            let len = tx.len(rk(1)).unwrap();
            tx.insert(rk(1), len, bytes).unwrap();
        },
        |tx, bytes| {
            let mut handle = tx.record_mut(rk(1)).unwrap();
            handle.seek(SeekFrom::End(0)).unwrap();
            handle.write_all(bytes).unwrap();
            handle.finish().unwrap();
        },
        |tx, bytes| {
            let mut handle = tx.record_mut(rk(1)).unwrap();
            handle.seek(SeekFrom::End(0)).unwrap();
            handle.insert(bytes).unwrap();
            handle.finish().unwrap();
        },
    ];
    for (i, edit) in edits.into_iter().enumerate() {
        let before = want.len() as u64;
        let mut tx = named::begin(&db).unwrap();
        edit(&mut tx, b"xy");
        let next = tx.commit().unwrap();
        want.extend_from_slice(b"xy");
        assert_eq!(get(&db, 1), want, "edit {i}");
        assert_eq!(write_set_at(&db, next), [replaced(1)], "edit {i}");
        assert!(!kept(&mut c, head, next, 1, before), "edit {i}");
        head = next;
    }

    // Two transactions that each create a record by writing it conflict.
    let mut a = named::begin(&db).unwrap();
    let mut b = named::begin(&db).unwrap();
    a.record_mut(rk(5)).unwrap().write_all(b"from a").unwrap();
    b.record_mut(rk(5)).unwrap().write_all(b"from b").unwrap();
    a.commit().unwrap();
    assert!(matches!(
        b.commit(),
        Err(Error::Rejected {
            reason: CommitRejection::Conflict(_),
            ..
        })
    ));
    assert_eq!(get(&db, 5), b"from a");
}

#[test]
fn explicit_appends_are_appended_and_keep_the_leaves_before() {
    let (mut c, _magoi, db, mut head) = short_record("magoi_appends");
    let mut want = b"abc".to_vec();
    let more: Vec<u8> = Rng::new(5).bytes(150);
    // `Tx::append`, `RecordMut::append`, and `Tx::appender` through `io::copy` and
    // through a `BufWriter`, with more bytes than the 64-byte write buffer.
    let edits: [Edit; 4] = [
        |tx, bytes| tx.append(rk(1), bytes).unwrap(),
        |tx, bytes| {
            let mut handle = tx.record_mut(rk(1)).unwrap();
            for piece in bytes.chunks(7) {
                handle.append(piece).unwrap();
            }
            assert_eq!(handle.stream_position().unwrap(), handle.len());
            handle.finish().unwrap();
        },
        |tx, bytes| {
            let mut appender = tx.appender(rk(1)).unwrap();
            io::copy(&mut &bytes[..], &mut appender).unwrap();
            appender.finish().unwrap();
        },
        |tx, bytes| {
            let mut writer = BufWriter::with_capacity(10, tx.appender(rk(1)).unwrap());
            writer.write_all(bytes).unwrap();
            writer.into_inner().unwrap().finish().unwrap();
        },
    ];
    for (i, edit) in edits.into_iter().enumerate() {
        let before = want.len() as u64;
        let mut tx = named::begin(&db).unwrap();
        edit(&mut tx, &more);
        let next = tx.commit().unwrap();
        want.extend_from_slice(&more);
        assert_eq!(get(&db, 1), want, "edit {i}");
        assert_eq!(write_set_at(&db, next), [appended(1, before)], "edit {i}");
        assert!(kept(&mut c, head, next, 1, before), "edit {i}");
        head = next;
    }
}

#[test]
fn appends_from_two_transactions_on_one_base_both_land() {
    let (_c, _magoi, db, _) = short_record("magoi_append_merge");
    let mut a = named::begin(&db).unwrap();
    let mut b = named::begin(&db).unwrap();
    a.append(rk(1), b" one").unwrap();
    b.append(rk(1), b" two").unwrap();
    // And a record each creates by appending.
    a.append(rk(2), b"a").unwrap();
    b.append(rk(2), b"b").unwrap();
    a.commit().unwrap();
    let head = b.commit().unwrap();
    assert_eq!(get(&db, 1), b"abc one two");
    assert_eq!(get(&db, 2), b"ab");
    // The write set says where the second transaction's bytes landed.
    assert_eq!(write_set_at(&db, head), [appended(1, 7), appended(2, 1)]);

    // Through the tests' commit loop too. (Nothing competes here, so it neither retries nor
    // merges.)
    transact(&db, |tx| tx.append(rk(1), b" three")).unwrap();
    assert_eq!(get(&db, 1), b"abc one two three");
}

#[test]
fn mixing_writes_and_appends_makes_an_ordinary_change() {
    let (_c, _magoi, db, _) = short_record("magoi_mixed");
    let edits: [fn(&mut Tx<SimConnector>); 4] = [
        // A gathered write at the end, then an append: the write is applied first.
        |tx| {
            let mut handle = tx.record_mut(rk(1)).unwrap();
            handle.seek(SeekFrom::End(0)).unwrap();
            handle.write_all(b"w").unwrap();
            handle.append(b"a").unwrap();
            assert_eq!(handle.len(), 5);
            handle.finish().unwrap();
        },
        // An append, then a write where it left the position.
        |tx| {
            let mut handle = tx.record_mut(rk(1)).unwrap();
            handle.append(b"a").unwrap();
            assert_eq!(handle.stream_position().unwrap(), 6);
            handle.write_all(b"w").unwrap();
            handle.finish().unwrap();
        },
        // An append and an insert of the transaction's own.
        |tx| {
            tx.append(rk(1), b"a").unwrap();
            let len = tx.len(rk(1)).unwrap();
            tx.insert(rk(1), len, b"w").unwrap();
        },
        // An append and a removal of what was there.
        |tx| {
            tx.append(rk(1), b"a").unwrap();
            tx.delete(rk(1), 0, 1).unwrap();
        },
    ];
    for (i, edit) in edits.into_iter().enumerate() {
        let mut tx = named::begin(&db).unwrap();
        edit(&mut tx);
        let head = tx.commit().unwrap();
        assert_eq!(write_set_at(&db, head), [replaced(1)], "edit {i}");
    }
    // Edit 0 added "wa", edits 1 and 2 "aw", and edit 3 an "a" with the first byte gone.
    assert_eq!(get(&db, 1), b"bcwaawawa");

    // Appends in two ways, in one transaction, are still an append.
    let before = get(&db, 1).len() as u64;
    let mut tx = named::begin(&db).unwrap();
    tx.append(rk(1), b"1").unwrap();
    let mut handle = tx.record_mut(rk(1)).unwrap();
    handle.append(b"2").unwrap();
    handle.finish().unwrap();
    tx.appender(rk(1)).unwrap().write_all(b"3").unwrap();
    let head = tx.commit().unwrap();
    assert_eq!(write_set_at(&db, head), [appended(1, before)]);
    assert!(get(&db, 1).ends_with(b"123"));
}

/// Record 1 built by `n` appends committed one at a time: many small leaves.
fn appended_record(name: &str, n: usize) -> (SimCluster, Partition<SimConnector>, Head) {
    let c = cluster(name);
    let engine = c.engine(settings());
    let db = partition(&engine, "db", named::KIND);
    let mut head = put_all(&db, &[(2, b"other")]);
    for i in 0..n {
        let mut tx = named::begin(&db).unwrap();
        tx.append(rk(1), format!("<{i}>").as_bytes()).unwrap();
        head = tx.commit().unwrap();
    }
    (c, db, head)
}

#[test]
fn a_compaction_is_declared_compacted_and_merges_with_an_append() {
    let (mut c, db, _) = appended_record("magoi_compact", 12);
    let bytes = get(&db, 1);
    let len = bytes.len() as u64;
    // A compaction and an append, from the same base.
    let mut compacting = named::begin(&db).unwrap();
    let mut appending = named::begin(&db).unwrap();
    assert!(compacting.compact(rk(1)).unwrap());
    assert_eq!(compacting.get(rk(1)).unwrap(), bytes);
    appending.append(rk(1), b"<late>").unwrap();
    let after_append = appending.commit().unwrap();
    let head = compacting.commit().unwrap();
    let mut want = bytes.clone();
    want.extend_from_slice(b"<late>");
    assert_eq!(get(&db, 1), want);
    assert_eq!(
        write_set_at(&db, head),
        [(rk(1), Change::Compacted { upto: len })]
    );
    assert!(!kept(&mut c, after_append, head, 1, len));
    assert_eq!(get(&db, 2), b"other");

    // The compacted run's short last leaf is followed by the appended one now, so a
    // compaction has that much to do. After it, it has nothing: it changes nothing,
    // notes nothing and sends nothing.
    transact(&db, |tx| tx.compact(rk(1)).map(|changed| assert!(changed))).unwrap();
    let head = db.head().unwrap();
    assert_eq!(get(&db, 1), want);
    let mut tx = named::begin(&db).unwrap();
    assert!(!tx.compact(rk(1)).unwrap());
    assert!(!tx.compact(rk(9)).unwrap());
    assert_eq!(tx.commit().unwrap(), head);
    // And a system key is refused.
    let mut tx = named::begin(&db).unwrap();
    let err = tx.compact(WRITE_SET).unwrap_err();
    assert!(matches!(
        named::Error::of(&err),
        Some(named::Error::SystemKey(key)) if *key == WRITE_SET
    ));
}

#[test]
fn a_compaction_and_another_edit_of_the_record_make_an_ordinary_change() {
    let (_c, db, _) = appended_record("magoi_compact_mixed", 6);
    let edits: [fn(&mut Tx<SimConnector>); 2] = [
        |tx| {
            tx.append(rk(1), b"!").unwrap();
            assert!(tx.compact(rk(1)).unwrap());
        },
        |tx| {
            assert!(tx.compact(rk(1)).unwrap());
            tx.append(rk(1), b"!").unwrap();
        },
    ];
    for (i, edit) in edits.into_iter().enumerate() {
        // Each time from a record with small leaves again.
        for _ in 0..3 {
            transact(&db, |tx| tx.append(rk(1), b"..")).unwrap();
        }
        let mut tx = named::begin(&db).unwrap();
        edit(&mut tx);
        let head = tx.commit().unwrap();
        assert_eq!(write_set_at(&db, head), [replaced(1)], "edit {i}");
    }
}
