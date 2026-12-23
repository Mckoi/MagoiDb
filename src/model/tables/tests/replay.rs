//! The merge's replay of the log (build step 5), and the whole-table path: two clients begin from the same head, A
//! commits first and B second, as in section 10's table of the plan; the whole-table
//! path, the replay of creates, drops and leases, the merged log, and a log that does
//! not read.

use std::io::Read;

use super::support::{Sim, conflict, model_err, serialization, setup_counting, setup_tables};
use crate::collections::Sequence;
use crate::engine::Head;
use crate::model::Entry;
use crate::model::tables::handle::LogEntry;
use crate::model::tables::lease::{finish, prepare};
use crate::model::tables::{
    Column, Db, Error, Index, LOG, STAMP, Table, TableDef, Type, Value, index_key, large_key,
    rows_keys, sequence_key, table_keys,
};

fn columns() -> Vec<Column> {
    vec![
        Column::new("k", Type::Integer).not_null(),
        Column::new("data", Type::Blob),
    ]
}

/// Tables `t` and `u`, each with a unique index on `k` (`k` on `t`, `u_k` on `u`: an
/// index's name is unique in the partition), and ids reserved for both.
fn two_tables(db: &Db<Sim>) -> (Table, Table) {
    let cols = columns();
    let mut tx = db.begin().unwrap();
    let mut make = |name, index: &str| {
        tx.create_table(&TableDef {
            name,
            columns: &cols,
            indexes: &[Index::new(index, &["k"]).unique()],
        })
        .unwrap()
    };
    let (t, u) = (make("t", "k"), make("u", "u_k"));
    tx.commit().unwrap();
    db.reserve_ids(&t, 16).unwrap();
    db.reserve_ids(&u, 16).unwrap();
    (t, u)
}

fn row(k: i64, data: Value) -> Vec<Value> {
    vec![Value::Integer(k), data]
}

/// The row ids of the table's index on `k`, in its order, at `head`.
fn by_k(db: &Db<Sim>, head: Head, table: &Table) -> Vec<u64> {
    let index = table.indexes().next().expect("the index on k").name();
    db.view_at(head.index)
        .unwrap()
        .index_from(table, index, &[])
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn inserts_into_different_tables_merge_by_the_whole_table_path() {
    let (_c, _magoi, db, paths) = setup_counting("tables_replay_two_tables");
    let (t, u) = two_tables(&db);
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    let ra = a.insert(&t, &row(1, Value::Null)).unwrap();
    let big = vec![7; 600];
    let rb = b.insert(&u, &row(2, Value::blob(big.clone()))).unwrap();
    let rb2 = b.insert(&u, &row(1, Value::Null)).unwrap();
    let ha = a.commit().unwrap();
    let hb = b.commit().unwrap();
    assert_eq!(hb.index, ha.index + 1);
    assert_eq!((paths.whole(), paths.passes()), (1, 0), "u taken whole");
    let view = db.view_at(hb.index).unwrap();
    assert_eq!(view.get(&t, ra).unwrap(), Some(row(1, Value::Null)));
    assert_eq!(
        view.get(&u, rb).unwrap(),
        Some(row(2, Value::blob(big.clone())))
    );
    let mut bytes = Vec::new();
    view.large(&u, rb, "data")
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    assert_eq!(bytes, big);
    assert_eq!(by_k(&db, hb, &t), [ra]);
    assert_eq!(by_k(&db, hb, &u), [rb2, rb]);
    // The merged entry keeps B's log, which says which rows B wrote.
    let raw = db.partition().view_at(hb.index).unwrap();
    let log = raw.get(LOG).unwrap();
    let mut entries = Vec::new();
    let mut at = 0;
    while at < log.len() {
        let len = u32::from_le_bytes(log[at..at + 4].try_into().unwrap()) as usize;
        entries.push(LogEntry::decode(&log[at + 4..at + 4 + len]).unwrap());
        at += 4 + len;
    }
    assert_eq!(
        entries,
        [
            LogEntry::Table { table: u.id() },
            LogEntry::Row {
                table: u.id(),
                row: rb,
                seen: None
            },
            LogEntry::Row {
                table: u.id(),
                row: rb2,
                seen: None
            },
            LogEntry::Large {
                table: u.id(),
                column: 2,
                row: rb
            },
        ]
    );
    assert_eq!(
        raw.get(STAMP).unwrap(),
        (ha.index - 1).to_le_bytes(),
        "B's stamp, its base's index"
    );
}

#[test]
fn inserts_into_one_table_merge_by_the_four_passes() {
    let (_c, _magoi, db) = setup_tables("tables_replay_one_table");
    let (t, _) = two_tables(&db);
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    let ra = a.insert(&t, &row(2, Value::Null)).unwrap();
    let rb = b.insert(&t, &row(1, Value::Null)).unwrap();
    a.commit().unwrap();
    let head = b.commit().unwrap();
    assert_eq!(by_k(&db, head, &t), [rb, ra]);
}

#[test]
fn creates_at_once_conflict_and_go_through_when_run_again() {
    let (_c, _magoi, db) = setup_tables("tables_replay_creates");
    let cols = columns();
    let def = |name| TableDef {
        name,
        columns: &cols,
        indexes: &[],
    };
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    let x = a.create_table(&def("x")).unwrap();
    let y = b.create_table(&def("y")).unwrap();
    assert_eq!(x.id(), y.id(), "both took the same id from their base");
    a.commit().unwrap();
    assert_eq!(conflict(b.commit()), serialization(0, 0));
    let mut b = db.begin().unwrap();
    let y = b.create_table(&def("y")).unwrap();
    let head = b.commit().unwrap();
    assert_ne!(x.id(), y.id());
    assert_eq!(
        db.view_at(head.index).unwrap().tables().unwrap(),
        ["x", "y"]
    );
}

#[test]
fn a_create_merges_beside_inserts_in_either_order() {
    let (_c, _magoi, db) = setup_tables("tables_replay_create_insert");
    let (t, _) = two_tables(&db);
    let cols = columns();
    let def = |name| TableDef {
        name,
        columns: &cols,
        indexes: &[],
    };
    // A creates x; B inserts into t.
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    let x = a.create_table(&def("x")).unwrap();
    let rb = b.insert(&t, &row(1, Value::Null)).unwrap();
    a.commit().unwrap();
    let head = b.commit().unwrap();
    let view = db.view_at(head.index).unwrap();
    assert_eq!(view.table("x").unwrap(), Some(x));
    assert_eq!(view.get(&t, rb).unwrap(), Some(row(1, Value::Null)));

    // A inserts into t; B creates z and fills it, its ids from z's own sequence.
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    let ra = a.insert(&t, &row(2, Value::Null)).unwrap();
    let z = b.create_table(&def("z")).unwrap();
    let ids: Vec<u64> = (0..3)
        .map(|k| b.insert(&z, &row(k, Value::blob(vec![1; 300]))).unwrap())
        .collect();
    assert_eq!(ids, [1, 2, 3]);
    a.commit().unwrap();
    let head = b.commit().unwrap();
    let view = db.view_at(head.index).unwrap();
    assert_eq!(view.get(&t, ra).unwrap(), Some(row(2, Value::Null)));
    let rows: Vec<u64> = view.rows(&z, 0).unwrap().map(|r| r.unwrap().0).collect();
    assert_eq!(rows, ids);
    // The next client's lease starts after the ids the creating commit used.
    db.reserve_ids(&z, 2).unwrap();
    let mut tx = db.begin().unwrap();
    assert_eq!(tx.insert(&z, &row(9, Value::Null)).unwrap(), 4);
    tx.commit().unwrap();
}

#[test]
fn drops_conflict_with_writes_to_their_table_and_with_each_other() {
    let (_c, _magoi, db) = setup_tables("tables_replay_drops");
    let (t, u) = two_tables(&db);
    // A drops t; B inserts into t.
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.drop_table("t").unwrap();
    b.insert(&t, &row(1, Value::Null)).unwrap();
    a.commit().unwrap();
    assert_eq!(conflict(b.commit()), serialization(t.id(), 0));

    // A inserts into u; B drops u.
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.insert(&u, &row(1, Value::Null)).unwrap();
    b.drop_table("u").unwrap();
    a.commit().unwrap();
    assert_eq!(conflict(b.commit()), serialization(u.id(), 0));
}

#[test]
fn two_drops_conflict_and_a_drop_merges_beside_other_tables_writes() {
    let (_c, _magoi, db) = setup_tables("tables_replay_drop_drop");
    let (t, u) = two_tables(&db);
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.drop_table("t").unwrap();
    b.drop_table("u").unwrap();
    a.commit().unwrap();
    assert_eq!(conflict(b.commit()), serialization(0, 0));

    // A writes u; B drops a table A did not touch.
    let cols = columns();
    let mut tx = db.begin().unwrap();
    let v = tx
        .load_table(
            &TableDef {
                name: "v",
                columns: &cols,
                indexes: &[Index::new("v_k", &["k"])],
            },
            (0..5).map(|k| row(k, Value::blob(vec![2; 400]))),
        )
        .unwrap();
    tx.commit().unwrap();
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    let ra = a.insert(&u, &row(3, Value::Null)).unwrap();
    b.drop_table("v").unwrap();
    a.commit().unwrap();
    let head = b.commit().unwrap();
    let view = db.view_at(head.index).unwrap();
    assert_eq!(view.tables().unwrap(), ["u"]);
    assert_eq!(view.get(&u, ra).unwrap(), Some(row(3, Value::Null)));
    let raw = db.partition().view_at(head.index).unwrap();
    assert_eq!(
        raw.keys(table_keys(v.id())).count(),
        0,
        "every key of v removed"
    );
    assert_eq!(view.table("t").unwrap(), None);
    assert!(t.id() < v.id());
}

#[test]
fn a_lease_for_a_table_dropped_meanwhile_is_refused() {
    let (_c, _magoi, db) = setup_tables("tables_replay_lease_dropped");
    let (t, _) = two_tables(&db);
    let lease = prepare(db.partition(), &t, 4).unwrap();
    let mut a = db.begin().unwrap();
    a.drop_table("t").unwrap();
    a.commit().unwrap();
    assert_eq!(conflict(finish(lease)), serialization(t.id(), 0));
}

#[test]
fn leases_merge_beside_a_transaction_on_their_table() {
    let (_c, _magoi, db) = setup_tables("tables_replay_lease_beside");
    let (t, _) = two_tables(&db);
    let before = Sequence::at(sequence_key(t.id()))
        .current(&db.partition().view().unwrap())
        .unwrap();
    // A writes t with ids it holds; another client leases ids of t meanwhile.
    let mut a = db.begin().unwrap();
    let ra = a.insert(&t, &row(5, Value::Null)).unwrap();
    let lease = prepare(db.partition(), &t, 10).unwrap();
    a.commit().unwrap();
    assert_eq!(finish(lease).unwrap(), (before + 1, before + 10));
    // And the other way round: the lease first, then A, off the head.
    let lease = prepare(db.partition(), &t, 10).unwrap();
    let mut a = db.begin().unwrap();
    let ra2 = a.insert(&t, &row(6, Value::Null)).unwrap();
    finish(lease).unwrap();
    let head = a.commit().unwrap();
    assert_eq!(by_k(&db, head, &t), [ra, ra2]);
}

#[test]
fn a_log_that_does_not_read_is_a_violation_with_no_detail() {
    let (_c, _magoi, db) = setup_tables("tables_replay_bad_log");
    let (t, _) = two_tables(&db);
    let mut bare = db.partition().begin().unwrap();
    let base = bare.base().index;
    // Move the head, so that the bare commit is merged.
    let mut a = db.begin().unwrap();
    a.insert(&t, &row(1, Value::Null)).unwrap();
    a.commit().unwrap();
    // A `Row` entry with no `Table` entry before it.
    let mut entry = Vec::new();
    LogEntry::Row {
        table: t.id(),
        row: 9,
        seen: None,
    }
    .encode(&mut entry);
    let mut log = (entry.len() as u32).to_le_bytes().to_vec();
    log.extend_from_slice(&entry);
    bare.put(LOG, &log).unwrap();
    bare.put(STAMP, &base.to_le_bytes()).unwrap();
    assert_eq!(conflict(bare.commit()), Vec::<u8>::new());
}

/// The whole-table path takes records the proposal removed: an index slot moved, a
/// large value made short, and every row deleted, beside another table's write.
#[test]
fn the_whole_table_path_takes_what_the_proposal_removed() {
    let (_c, _magoi, db) = setup_tables("tables_replay_removed");
    let (t, u) = two_tables(&db);
    let mut tx = db.begin().unwrap();
    let r1 = tx.insert(&t, &row(1, Value::blob(vec![3; 500]))).unwrap();
    let r2 = tx.insert(&t, &row(2, Value::Null)).unwrap();
    tx.commit().unwrap();
    let large_keys = |head: Head| -> usize {
        let raw = db.partition().view_at(head.index).unwrap();
        raw.keys(large_key(t.id(), 0, 0)..=large_key(t.id(), u16::MAX, u64::MAX))
            .count()
    };
    // B moves r1's index slot, makes its large value short and deletes r2.
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.insert(&u, &row(1, Value::Null)).unwrap();
    b.update(
        &t,
        r1,
        &[("k", Value::Integer(5)), ("data", Value::blob(vec![1]))],
    )
    .unwrap();
    let r3 = b.insert(&t, &row(3, Value::Null)).unwrap();
    assert!(b.delete(&t, r2).unwrap());
    a.commit().unwrap();
    let head = b.commit().unwrap();
    let view = db.view_at(head.index).unwrap();
    assert_eq!(
        view.get(&t, r1).unwrap(),
        Some(row(5, Value::blob(vec![1])))
    );
    assert_eq!(view.get(&t, r2).unwrap(), None);
    assert_eq!(by_k(&db, head, &t), [r3, r1]);
    assert_eq!(large_keys(head), 0, "the large value's record is gone");
    let raw = db.partition().view_at(head.index).unwrap();
    let log = raw.get(LOG).unwrap();
    let mut large = LogEntry::Large {
        table: t.id(),
        column: 2,
        row: r1,
    };
    let mut bytes = Vec::new();
    large.encode(&mut bytes);
    assert!(
        log.windows(bytes.len()).any(|w| w == bytes),
        "the log lists it"
    );
    large = LogEntry::Table { table: t.id() };
    bytes.clear();
    large.encode(&mut bytes);
    assert!(log.windows(bytes.len()).any(|w| w == bytes));

    // B deletes every row: the chunks of the rows and the index go.
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.insert(&u, &row(2, Value::Null)).unwrap();
    assert!(b.delete(&t, r1).unwrap());
    assert!(b.delete(&t, r3).unwrap());
    a.commit().unwrap();
    let head = b.commit().unwrap();
    let raw = db.partition().view_at(head.index).unwrap();
    assert_eq!(raw.keys(rows_keys(t.id())).count(), 0);
    assert_eq!(raw.len(index_key(t.id(), 1)).unwrap(), 0);
    assert_eq!(by_k(&db, head, &u).len(), 2);
}

/// A transaction that inserts more rows than a lease gives into a table that exists
/// leases several times part way, and commits the first time, merged after its own
/// leases (until build step 5 it could not commit without `reserve_ids`).
#[test]
fn a_transaction_that_leases_many_times_commits_the_first_time() {
    let (_c, _magoi, db) = setup_tables("tables_replay_many_leases");
    let (t, _) = two_tables(&db);
    let db = db.with_lease_size(3);
    let mut tx = db.begin().unwrap();
    let base = tx.base();
    // 16 ids were reserved for `t` already; 10 more rows than that need 4 leases.
    let ids: Vec<u64> = (0..26)
        .map(|k| tx.insert(&t, &row(k, Value::Null)).unwrap())
        .collect();
    let head = tx.commit().unwrap();
    assert_eq!(head.index, base.index + 4 + 1);
    assert_eq!(by_k(&db, head, &t), ids);
}

/// A table dropped and created again under its name in one transaction, committed off
/// the head: `Create` of the new table, `Drop` of the old, then the new table's rows.
#[test]
fn a_drop_and_a_create_of_one_name_merge_off_the_head() {
    let (_c, _magoi, db) = setup_tables("tables_replay_recreate");
    let (t, u) = two_tables(&db);
    let cols = columns();
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.insert(&u, &row(1, Value::Null)).unwrap();
    b.drop_table("t").unwrap();
    let t2 = b
        .create_table(&TableDef {
            name: "t",
            columns: &cols,
            indexes: &[],
        })
        .unwrap();
    let r = b.insert(&t2, &row(4, Value::Null)).unwrap();
    a.commit().unwrap();
    let head = b.commit().unwrap();
    let view = db.view_at(head.index).unwrap();
    let found = view.table("t").unwrap().unwrap();
    assert_eq!(found, t2);
    assert_ne!(found.id(), t.id());
    assert_eq!(view.get(&t2, r).unwrap(), Some(row(4, Value::Null)));
    assert!(matches!(model_err(view.rows(&t, 0)), Error::NoTable(_)));
}
