//! Stopping a call of the table model (`docs/sql-stop-plan.md`, section 5): stopped at any
//! look at its flag, it changed nothing, or its transaction is over.

use std::ops::Bound;

use super::support::{Sim, model_err, setup_tables};
use crate::engine::{self, BTreeError, Snapshot, StopFlag, StopReason};
use crate::model::tables::{Column, Db, Error, Index, Table, TableDef, Tx, Type, Value, index_key};
use crate::test_support::rk;

const ALL: (Bound<&[Value]>, Bound<&[Value]>) = (Bound::Unbounded, Bound::Unbounded);

fn columns() -> [Column; 3] {
    [
        Column::new("id", Type::Integer).not_null(),
        Column::new("name", Type::Text),
        Column::new("data", Type::Blob),
    ]
}

/// Row `i`: every fourth one with a large value.
fn row(i: i64) -> Vec<Value> {
    let data = match i % 4 {
        0 => Value::blob(vec![i as u8; 300]),
        _ => Value::Null,
    };
    vec![Value::Integer(i), Value::text(format!("n{}", i % 3)), data]
}

/// Two tables committed, `t` of eight rows and two indexes, `u` of three rows and one.
fn made(db: &Db<Sim>) {
    let mut tx = db.begin().unwrap();
    for (name, rows) in [("t", 8), ("u", 3)] {
        let indexes = [
            Index::primary(format!("{name}_pk"), &["id"]),
            Index::new(format!("{name}_name"), &["name"]),
        ];
        let t = tx
            .create_table(&TableDef {
                name,
                columns: &columns(),
                indexes: &indexes[..if name == "t" { 2 } else { 1 }],
            })
            .unwrap();
        tx.insert_rows(&t, &(0..rows).map(row).collect::<Vec<_>>())
            .unwrap();
    }
    tx.commit().unwrap();
}

/// Everything the transaction's tables hold: names, rows, indexes' orders and statistics.
fn all(tx: &Tx<Sim>) -> Vec<String> {
    let mut out = vec![format!("{:?}", tx.index_names().unwrap())];
    for name in tx.tables().unwrap() {
        let t = tx.table(&name).unwrap().unwrap();
        let rows: Vec<_> = tx.rows(&t, 0).unwrap().map(Result::unwrap).collect();
        out.push(format!("{t:?} {rows:?} {:?}", tx.statistics(&t).unwrap()));
        for index in t.indexes() {
            let ids = tx.index_range(&t, index.name(), ALL.0, ALL.1).unwrap();
            let ids: Vec<u64> = ids.map(Result::unwrap).collect();
            out.push(format!("{} {ids:?}", index.name()));
        }
    }
    out
}

fn interrupted<T>(result: Result<T, engine::Error>) {
    let err = model_err(result.map(drop));
    assert!(matches!(err, Error::Interrupted), "{err:?}");
}

/// Every call of a transaction that has ended is refused, its commit the last.
fn refuses_everything(mut tx: Tx<Sim>, t: &Table) {
    assert!(tx.is_ended());
    let def = TableDef {
        name: "new",
        columns: &columns(),
        indexes: &[],
    };
    interrupted(tx.create_table(&def));
    interrupted(tx.load_table(&def, [row(1)]));
    interrupted(tx.drop_table("t"));
    interrupted(tx.add_column(t, &Column::new("x", Type::Integer), &Value::Null));
    interrupted(tx.drop_column(t, "data"));
    interrupted(tx.create_index(t, &Index::new("by_x", &["name"])));
    interrupted(tx.drop_index(t, "t_name"));
    interrupted(tx.analyze(t));
    interrupted(tx.analyze_all(std::slice::from_ref(t)));
    interrupted(tx.analyze_all(&[]));
    interrupted(tx.statistics(t));
    interrupted(tx.table("t"));
    interrupted(tx.tables());
    interrupted(tx.index_table("t_name"));
    interrupted(tx.index_names());
    interrupted(tx.insert(t, &row(50)));
    interrupted(tx.insert_rows(t, &[row(50)]));
    interrupted(tx.insert_rows(t, &[]));
    interrupted(tx.update(t, 1, &[("name", Value::Null)]));
    interrupted(tx.update_rows(t, &["name"], &[(1, vec![Value::Null])]));
    interrupted(tx.delete(t, 1));
    interrupted(tx.delete_rows(t, &[1]));
    interrupted(tx.index_from(t, "t_name", &[]));
    interrupted(tx.index_range(t, "t_name", ALL.0, ALL.1));
    interrupted(tx.index_range_rev(t, "t_name", ALL.0, ALL.1));
    interrupted(tx.index_entries(t, "t_name", ALL.0, ALL.1));
    interrupted(tx.index_entries_rev(t, "t_name", ALL.0, ALL.1));
    interrupted(tx.index_count(t, "t_name", ALL.0, ALL.1));
    interrupted(tx.index_len(t, "t_name"));
    interrupted(tx.index_at(t, "t_name", 0));
    interrupted(tx.get(t, 1));
    interrupted(tx.rows(t, 0));
    let chosen = t.choose(&["id"]).unwrap();
    interrupted(tx.get_of(t, &chosen, 1));
    interrupted(tx.rows_of(t, &chosen, 0));
    interrupted(tx.large(t, 1, "data"));
    interrupted(tx.record(rk(1)));
    interrupted(Snapshot::len(&tx, rk(1)));
    interrupted(tx.record_from(rk(1)));
    let mut keys = Snapshot::keys(&tx, ..);
    interrupted(keys.next().unwrap());
    assert!(keys.next().is_none());
    interrupted(tx.commit());
}

/// A call that writes, giving the row ids it took.
type Call = fn(&mut Tx<Sim>, &Table) -> Result<Vec<u64>, engine::Error>;

const CALLS: &[(&str, Call)] = &[
    ("insert_rows", |tx, t| {
        tx.insert_rows(t, &[row(20), row(21)])
    }),
    ("update_rows", |tx, t| {
        let rows: Vec<(u64, Vec<Value>)> = (1..4)
            .map(|id| (id, vec![Value::Integer(30 + id as i64), Value::text("x")]))
            .collect();
        tx.update_rows(t, &["id", "name"], &rows)
            .map(|()| Vec::new())
    }),
    ("delete_rows", |tx, t| {
        tx.delete_rows(t, &[1, 5]).map(|()| Vec::new())
    }),
    ("create_table", |tx, _| {
        let def = TableDef {
            name: "new",
            columns: &columns(),
            indexes: &[Index::new("new_name", &["name"])],
        };
        tx.create_table(&def).map(|_| Vec::new())
    }),
    ("load_table", |tx, _| {
        let def = TableDef {
            name: "new",
            columns: &columns(),
            indexes: &[Index::new("new_name", &["name"])],
        };
        tx.load_table(&def, (0..4).map(row)).map(|_| Vec::new())
    }),
    ("drop_table", |tx, _| {
        tx.drop_table("t").map(|()| Vec::new())
    }),
    ("add_column", |tx, t| {
        tx.add_column(t, &Column::new("x", Type::Integer), &Value::Integer(1))
            .map(|_| Vec::new())
    }),
    ("drop_column", |tx, t| {
        tx.drop_column(t, "data").map(|_| Vec::new())
    }),
    ("create_index", |tx, t| {
        tx.create_index(t, &Index::new("by_two", &["name", "id"]))
            .map(|_| Vec::new())
    }),
    ("drop_index", |tx, t| {
        tx.drop_index(t, "t_name").map(|_| Vec::new())
    }),
    ("analyze_all", |tx, t| {
        let u = tx.table("u")?.expect("made");
        tx.analyze_all(&[t.clone(), u]).map(|_| Vec::new())
    }),
];

#[test]
fn a_call_stopped_at_any_look_changed_nothing_or_its_transaction_is_over() {
    let (_c, _magoi, db) = setup_tables("tables_stop_every");
    // Leases small enough that one falls inside a batch of two.
    let db = db.with_lease_size(3);
    made(&db);
    let before = all(&db.begin().unwrap());
    // Each insert takes the next two ids, whether its transaction was stopped after its
    // first edit, or stopped before it and ran the insert again: none is lost, and none
    // given twice.
    let mut next = 9;
    for &(name, call) in CALLS {
        let (mut went_on, mut ended) = (0, 0);
        for n in 1.. {
            let mut tx = db.begin().unwrap();
            let t = tx.table("t").unwrap().unwrap();
            let result = tx.stoppable(&StopFlag::after(n), |tx| call(tx, &t));
            assert!(tx.stop_flag().is_none());
            if let Ok(ids) = &result {
                assert!(!tx.is_ended(), "{name} {n}");
                assert!(ids.is_empty() || *ids == [next, next + 1], "{name} {n}");
                break;
            }
            let stopped = matches!(result, Err(engine::Error::Tree(BTreeError::Stopped)));
            assert!(stopped, "{name} {n}: {result:?}");
            if tx.is_ended() {
                ended += 1;
                next += if name == "insert_rows" { 2 } else { 0 };
                refuses_everything(tx, &t);
                continue;
            }
            went_on += 1;
            assert_eq!(all(&tx), before, "{name} {n}");
            assert!(!tx.raw().has_pending(), "{name} {n}");
            if n % 2 == 0 {
                // Nothing to send.
                let base = tx.base();
                assert_eq!(tx.commit().unwrap(), base);
                continue;
            }
            let ids = call(&mut tx, &t).unwrap();
            assert!(
                ids.is_empty() || ids == [next, next + 1],
                "{name} {n}: {ids:?}"
            );
            next += ids.len() as u64;
        }
        println!("{name}: {went_on} went on, {ended} ended");
        assert!(went_on > 3 && ended > 0, "{name}: {went_on}, {ended}");
        // Nothing was committed but leases.
        assert_eq!(all(&db.begin().unwrap()), before);
        if name == "insert_rows" {
            next += 2;
        }
    }
}

/// A stop that comes during long work in memory, after the last read and before the first
/// edit: nothing is written, so the transaction goes on.
#[test]
fn a_stop_before_the_first_edit_does_not_end_the_transaction() {
    let (_c, _magoi, db) = setup_tables("tables_stop_first_edit");
    made(&db);
    let mut tx = db.begin().unwrap();
    let before = all(&tx);
    let def = TableDef {
        name: "new",
        columns: &columns(),
        indexes: &[Index::new("new_name", &["name"])],
    };
    let flag = StopFlag::new();
    let rows = (0..4).map(|i| {
        // The rows are taken once everything is read, and sorted before anything is written.
        flag.stop(StopReason::TimedOut);
        row(i)
    });
    let result = tx.stoppable(&flag, |tx| tx.load_table(&def, rows));
    assert!(matches!(
        result,
        Err(engine::Error::Tree(BTreeError::Stopped))
    ));
    assert!(!tx.is_ended());
    assert_eq!(all(&tx), before);
    tx.load_table(&def, (0..4).map(row)).unwrap();
    tx.commit().unwrap();
}

/// A lease is a commit of its own, which a stopped insert has no use for: none is made, though
/// nothing before it reads a block or looks at the flag.
#[test]
fn a_stopped_insert_leases_no_row_ids() {
    let (_c, _magoi, db) = setup_tables("tables_stop_lease");
    let mut tx = db.begin().unwrap();
    let def = TableDef {
        name: "t",
        columns: &columns(),
        indexes: &[],
    };
    tx.create_table(&def).unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let t = tx.table("t").unwrap().unwrap();
    assert!(tx.get(&t, 1).unwrap().is_none());
    let flag = StopFlag::new();
    flag.stop(StopReason::Cancelled);
    let result = tx.stoppable(&flag, |tx| tx.insert(&t, &row(1)));
    assert!(matches!(
        result,
        Err(engine::Error::Tree(BTreeError::Stopped))
    ));
    assert_eq!(db.begin().unwrap().base(), tx.base());
    tx.insert(&t, &row(1)).unwrap();
    assert_ne!(db.begin().unwrap().base(), tx.base(), "a lease");
}

#[test]
fn a_damaged_record_ends_a_transaction_as_a_stop_does() {
    let (_c, _magoi, db) = setup_tables("tables_stop_damaged");
    made(&db);
    let mut tx = db.begin().unwrap();
    let t = tx.table("t").unwrap().unwrap();
    // An index record that does not read: the insert writes the row, then fails putting it
    // in the index.
    tx.raw().put(index_key(t.id(), 2), &[1, 2, 3]).unwrap();
    assert!(!tx.is_ended());
    let err = model_err(tx.insert(&t, &row(20)));
    assert!(matches!(err, Error::Stored(_)), "{err:?}");
    refuses_everything(tx, &t);
}

#[test]
fn a_flag_stops_what_runs_under_it_and_nothing_else() {
    let (_c, _magoi, db) = setup_tables("tables_stop_flag");
    made(&db);
    let mut tx = db.begin().unwrap();
    let t = tx.table("t").unwrap().unwrap();
    let is_stopped = |r: Result<Option<Vec<Value>>, engine::Error>| {
        matches!(r, Err(engine::Error::Tree(BTreeError::Stopped)))
    };
    // Set before: the first read.
    let set = StopFlag::new();
    set.stop(StopReason::Cancelled);
    assert!(is_stopped(tx.stoppable(&set, |tx| tx.get(&t, 1))));
    assert!(tx.get(&t, 1).unwrap().is_some());
    // One inside another: the inner's for what runs under it, then the outer's again.
    let outer = StopFlag::new();
    let after = tx.stoppable(&outer, |tx| {
        assert!(is_stopped(tx.stoppable(&set, |tx| tx.get(&t, 1))));
        assert!(tx.get(&t, 1).unwrap().is_some());
        outer.stop(StopReason::TimedOut);
        tx.get(&t, 1)
    });
    assert!(is_stopped(after));
    assert!(!tx.is_ended());
    // A commit is not stopped, even one whose log is written under the flag.
    tx.insert(&t, &row(20)).unwrap();
    tx.raw().set_stop(Some(set));
    tx.commit().unwrap();
    let view = db.view().unwrap();
    assert_eq!(view.index_len(&t, "t_pk").unwrap(), 9);
}
