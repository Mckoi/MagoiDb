//! The commit, and the merge's first checks: the stored log and stamp, the log's
//! entries, coverage and `Uncovered`, a call that fails part way, a bare tree
//! transaction refused on the head, and two writers of one table refused off the head
//! as a serialization failure by the type's own function, from the crate's registry.

use super::support::{conflict, model_err, serialization, setup_tables};
use crate::engine::CommitRejection;
use crate::model::tables::handle::LogEntry;
use crate::model::tables::{
    Column, Error, Index, LOG, STAMP, TableDef, Type, Value, index_key, rows_keys,
};
use crate::model::{self, Entry};
use crate::test_support::rk;

/// The entries of a stored log: each `[len u32 little-endian][bytes]`.
fn decode_log(bytes: &[u8]) -> Vec<LogEntry> {
    let mut entries = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        entries.push(LogEntry::decode(&bytes[at + 4..at + 4 + len]).unwrap());
        at += 4 + len;
    }
    entries
}

fn columns() -> Vec<Column> {
    vec![
        Column::new("k", Type::Integer),
        Column::new("data", Type::Blob),
    ]
}

#[test]
fn log_entries_round_trip_and_others_do_not_decode() {
    let entries = [
        LogEntry::Lease { table: 7, n: 256 },
        LogEntry::Create {
            table: 1,
            name: "é".into(),
        },
        LogEntry::Drop {
            table: u32::MAX - 1,
            name: "t".into(),
        },
        LogEntry::Table { table: 3 },
        LogEntry::Row {
            table: 3,
            row: u64::MAX,
            seen: None,
        },
        LogEntry::Row {
            table: 3,
            row: 9,
            seen: Some(u32::MAX),
        },
        LogEntry::Large {
            table: 3,
            column: 2,
            row: 9,
        },
        LogEntry::Alter { table: 3 },
        LogEntry::Stats { table: 3 },
    ];
    for entry in &entries {
        let mut bytes = Vec::new();
        entry.encode(&mut bytes);
        assert_eq!(LogEntry::decode(&bytes).as_ref(), Some(entry));
        if !matches!(entry, LogEntry::Create { .. } | LogEntry::Drop { .. }) {
            bytes.push(0);
            assert_eq!(LogEntry::decode(&bytes), None, "{entry:?} with a byte more");
        }
    }
    assert_eq!(LogEntry::decode(&[]), None);
    assert_eq!(LogEntry::decode(&[8, 0, 0, 0, 1]), None);
    assert_eq!(LogEntry::decode(&[1, 0, 0, 0, 1, 0xC0]), None);
    assert_eq!(LogEntry::decode(&[4, 0, 0, 0, 1]), None);
}

#[test]
fn the_log_and_the_stamp_are_stored_as_the_plan_says() {
    let (_c, _magoi, db) = setup_tables("tables_merge_log");
    let cols = columns();
    let mut tx = db.begin().unwrap();
    let a = tx
        .create_table(&TableDef {
            name: "a",
            columns: &cols,
            indexes: &[],
        })
        .unwrap();
    let b = tx
        .create_table(&TableDef {
            name: "b",
            columns: &cols,
            indexes: &[],
        })
        .unwrap();
    tx.insert(&a, &[Value::Integer(1), Value::Null]).unwrap();
    tx.commit().unwrap();
    db.reserve_ids(&a, 8).unwrap();
    db.reserve_ids(&b, 8).unwrap();

    let mut tx = db.begin().unwrap();
    let base = tx.base();
    let c = tx
        .create_table(&TableDef {
            name: "c",
            columns: &cols,
            indexes: &[],
        })
        .unwrap();
    tx.drop_table("b").unwrap();
    let big = Value::blob(vec![9; 400]);
    let r = tx.insert(&a, &[Value::Integer(2), big.clone()]).unwrap();
    tx.update(&a, 1, &[("k", Value::Integer(5))]).unwrap();
    tx.update(&a, 1, &[("k", Value::Integer(6))]).unwrap();
    // Inserted and deleted: its entry stays, so that its edits are covered.
    let gone = tx.insert(&a, &[Value::Integer(3), big]).unwrap();
    assert!(tx.delete(&a, gone).unwrap());
    let in_c = tx.insert(&c, &[Value::Null, Value::Null]).unwrap();
    let head = tx.commit().unwrap();
    let raw = db.partition().view_at(head.index).unwrap();
    assert_eq!(raw.get(STAMP).unwrap(), base.index.to_le_bytes());
    assert_eq!(
        decode_log(&raw.get(LOG).unwrap()),
        [
            LogEntry::Create {
                table: c.id(),
                name: "c".into()
            },
            LogEntry::Drop {
                table: b.id(),
                name: "b".into()
            },
            LogEntry::Table { table: a.id() },
            LogEntry::Row {
                table: a.id(),
                row: 1,
                seen: Some(1)
            },
            LogEntry::Row {
                table: a.id(),
                row: r,
                seen: None
            },
            LogEntry::Row {
                table: a.id(),
                row: gone,
                seen: None
            },
            LogEntry::Large {
                table: a.id(),
                column: 2,
                row: r
            },
            LogEntry::Large {
                table: a.id(),
                column: 2,
                row: gone
            },
            LogEntry::Table { table: c.id() },
            LogEntry::Row {
                table: c.id(),
                row: in_c,
                seen: None
            },
        ]
    );
    // A transaction that changes nothing writes no log.
    let tx = db.begin().unwrap();
    assert_eq!(tx.commit().unwrap(), head);
}

#[test]
fn a_key_the_log_does_not_cover_is_refused() {
    let (_c, _magoi, db) = setup_tables("tables_merge_uncovered");
    let cols = columns();
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &cols,
            indexes: &[],
        })
        .unwrap();
    tx.commit().unwrap();
    db.reserve_ids(&t, 8).unwrap();

    // A row whose entry the log leaves out, as a bug would.
    let mut tx = db.begin().unwrap();
    let row = tx.insert(&t, &[Value::Integer(1), Value::Null]).unwrap();
    tx.forget_row(&t, row);
    assert!(matches!(
        model_err(tx.commit()),
        Error::Uncovered(key) if rows_keys(t.id()).contains(&key)
    ));
    // A large value whose row's entry is left out is uncovered too: its `Large` entry
    // stays, so the large key is covered and the row's chunk is not.
    let mut tx = db.begin().unwrap();
    let row = tx
        .insert(&t, &[Value::Integer(1), Value::blob(vec![1; 300])])
        .unwrap();
    tx.forget_row(&t, row);
    let err = model_err(tx.commit());
    assert!(
        matches!(err, Error::Uncovered(key) if rows_keys(t.id()).contains(&key)),
        "{err:?}"
    );
    // An edit past the handle.
    let mut tx = db.begin().unwrap();
    tx.raw().put(rk(5), b"x").unwrap();
    assert!(matches!(model_err(tx.commit()), Error::Uncovered(key) if key == rk(5)));
}

#[test]
fn a_call_that_fails_part_way_ends_its_transaction() {
    let (_c, _magoi, db) = setup_tables("tables_merge_interrupted");
    let cols = columns();
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &cols,
            indexes: &[Index::new("by_k", &["k"])],
        })
        .unwrap();
    tx.insert(&t, &[Value::Integer(1), Value::Null]).unwrap();
    // An index record that does not read: the insert writes the row, then fails
    // putting it in the index.
    tx.raw().put(index_key(t.id(), 1), &[1, 2, 3]).unwrap();
    assert!(matches!(
        model_err(tx.insert(&t, &[Value::Integer(2), Value::Null])),
        Error::Stored(_)
    ));
    // The row may be there without its index's entry: not even a read goes on.
    assert!(matches!(model_err(tx.get(&t, 2)), Error::Interrupted));
    assert!(matches!(model_err(tx.commit()), Error::Interrupted));
}

#[test]
fn a_bare_tree_transaction_is_refused_on_the_head() {
    let (_c, _magoi, db) = setup_tables("tables_merge_bare");
    let mut tx = db.partition().begin().unwrap();
    tx.put(rk(5), b"x").unwrap();
    assert_eq!(conflict(tx.commit()), Vec::<u8>::new());
    // With the stamp of its base, it would be taken as the handle's.
    let mut tx = db.partition().begin().unwrap();
    let base = tx.base().index;
    tx.put(STAMP, &base.to_le_bytes()).unwrap();
    tx.commit().unwrap();
}

#[test]
fn two_writers_of_one_row_are_a_serialization_failure_of_the_row() {
    let (_c, _magoi, db) = setup_tables("tables_merge_off_head");
    let cols = columns();
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &cols,
            indexes: &[],
        })
        .unwrap();
    for k in 0..2 {
        tx.insert(&t, &[Value::Integer(k), Value::Null]).unwrap();
    }
    tx.commit().unwrap();
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.update(&t, 1, &[("k", Value::Integer(10))]).unwrap();
    b.update(&t, 1, &[("data", Value::blob(vec![1]))]).unwrap();
    a.commit().unwrap();
    // The type's own function answered, from the crate's registry: the default one
    // answers `Stale`.
    let detail = conflict(b.commit());
    assert_eq!(detail, serialization(t.id(), 1));
    assert!(model::worth_another_attempt(&CommitRejection::Conflict(
        detail
    )));
}

#[test]
fn a_large_value_the_log_leaves_out_is_refused() {
    let (_c, _magoi, db) = setup_tables("tables_merge_uncovered_large");
    let cols = columns();
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &cols,
            indexes: &[],
        })
        .unwrap();
    tx.commit().unwrap();
    db.reserve_ids(&t, 8).unwrap();
    let mut tx = db.begin().unwrap();
    let row = tx
        .insert(&t, &[Value::Integer(1), Value::blob(vec![1; 300])])
        .unwrap();
    tx.forget_large();
    assert!(matches!(
        model_err(tx.commit()),
        Error::Uncovered(key) if key == crate::model::tables::large_key(t.id(), 2, row)
    ));
}
