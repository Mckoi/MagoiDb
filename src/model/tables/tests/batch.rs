//! The batch calls (`docs/sql-writes-plan.md`, section 5): `insert_rows`,
//! `update_rows` and `delete_rows` against the single calls byte for byte; every
//! refusal, at the first row of a batch, the last and one between, changing nothing;
//! unique keys checked as the batch leaves the table (shifts, swaps, a cycle, a key
//! freed and taken, NULLs, both forms of slot and both collations); the cache of probed
//! rows across `update_rows`' stages; empty batches; ids; and batches merged off the
//! head.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use super::support::{Sim, model_err, reference_cmp, setup_tables};
use crate::engine::{self, EditKind, Head, Partition, RecordKey};
use crate::model::tables::handle::LogEntry;
use crate::model::tables::{
    self, Column, Db, Error, Index, Rejection, STAMP, Table, TableDef, Tx, Type, Value,
    sequence_key,
};
use crate::test_support::{Rng, client_partition};

type Rows = BTreeMap<u64, Vec<Value>>;

fn create(db: &Db<Sim>, name: &str, columns: &[Column], indexes: &[Index]) -> Table {
    let mut tx = db.begin().unwrap();
    let table = tx
        .create_table(&TableDef {
            name,
            columns,
            indexes,
        })
        .unwrap();
    tx.commit().unwrap();
    table
}

fn ids(iter: Result<tables::IndexRows<'_>, engine::Error>) -> Vec<u64> {
    iter.unwrap().map(Result::unwrap).collect()
}

/// The row ids of `index` in its order, from the model, by `reference_cmp`.
fn expected(table: &Table, index: &Index, rows: &Rows) -> Vec<u64> {
    let cols: Vec<(usize, bool)> = index
        .columns()
        .iter()
        .map(|name| {
            let i = table
                .columns()
                .iter()
                .position(|c| c.name() == name)
                .unwrap();
            (i, table.columns()[i].collation() == Some("nocase"))
        })
        .collect();
    let mut order: Vec<u64> = rows.keys().copied().collect();
    order.sort_by(|a, b| {
        cols.iter()
            .map(|&(i, nocase)| reference_cmp(nocase, &rows[a][i], &rows[b][i]))
            .find(|o| o.is_ne())
            .unwrap_or(Ordering::Equal)
            .then(a.cmp(b))
    });
    order
}

/// The table's rows and every index as `tx` reads them, against the model.
fn check(tx: &Tx<Sim>, table: &Table, rows: &Rows) {
    let read: Rows = tx.rows(table, 0).unwrap().map(Result::unwrap).collect();
    assert_eq!(&read, rows);
    for index in table.indexes() {
        assert_eq!(
            ids(tx.index_from(table, index.name(), &[])),
            expected(table, index, rows),
            "index {}",
            index.name()
        );
    }
}

/// The same through a view of `head`.
fn check_head(db: &Db<Sim>, head: Head, table: &Table, rows: &Rows) {
    let view = db.view_at(head.index).unwrap();
    let read: Rows = view.rows(table, 0).unwrap().map(Result::unwrap).collect();
    assert_eq!(&read, rows);
    for index in table.indexes() {
        assert_eq!(
            ids(view.index_from(table, index.name(), &[])),
            expected(table, index, rows),
            "index {} at the head",
            index.name()
        );
    }
}

/// Every record of the partition at `head`, but those of `skip`.
fn tree(partition: &Partition<Sim>, head: Head, skip: &[RecordKey]) -> Vec<(RecordKey, Vec<u8>)> {
    let view = partition.view_at(head.index).unwrap();
    view.keys(..)
        .map(Result::unwrap)
        .filter(|key| !skip.contains(key))
        .map(|key| (key, view.get(key).unwrap()))
        .collect()
}

fn shuffle<T>(rng: &mut Rng, items: &mut [T]) {
    for i in (1..items.len()).rev() {
        items.swap(i, rng.below(i as u64 + 1) as usize);
    }
}

/// Up to `n` of `ids`, each once, in a random order.
fn pick(rng: &mut Rng, ids: &[u64], n: u64) -> Vec<u64> {
    let mut picked = ids.to_vec();
    shuffle(rng, &mut picked);
    picked.truncate(rng.upto(n) as usize);
    picked
}

// The twins.

fn twin_columns() -> Vec<Column> {
    vec![
        Column::new("k", Type::Integer),
        Column::new("name", Type::Text).collate("nocase"),
        Column::new("data", Type::Blob),
        Column::new("n", Type::Integer).not_null(),
        Column::new("score", Type::Real),
    ]
}

/// Both forms of slot, an index that reads rows, and two unique ones.
fn twin_indexes() -> Vec<Index> {
    vec![
        Index::new("k", &["k"]).unique(),
        Index::new("k_np", &["k"]).without_prefix(),
        Index::new("name", &["name"]),
        Index::new("name_n", &["name", "n"]).with_prefix().unique(),
        Index::new("data", &["data"]).with_prefix(),
    ]
}

const TWIN_NAMES: [&str; 5] = ["k", "name", "data", "n", "score"];

/// Random values for the twins. `k` and `n` are fresh each time (or `k` NULL), so the
/// single calls never refuse a key, in any order.
struct Gen {
    rng: Rng,
    next: i64,
}

impl Gen {
    fn fresh(&mut self) -> i64 {
        self.next += 1;
        self.next
    }

    fn value(&mut self, column: usize) -> Value {
        match column {
            0 if self.rng.one_in(4) => Value::Null,
            0 | 3 => Value::Integer(self.fresh()),
            1 => match self.rng.below(5) {
                0 => Value::Null,
                i => Value::text(["a", "B", "b", "c"][i as usize - 1]),
            },
            2 => match self.rng.below(4) {
                0 => Value::Null,
                1 => Value::blob(vec![self.rng.next() as u8; 300]),
                _ => Value::blob(vec![self.rng.next() as u8; 3]),
            },
            _ if self.rng.one_in(4) => Value::Null,
            _ => Value::Real(self.rng.below(10) as f64 / 4.0),
        }
    }

    fn row(&mut self) -> Vec<Value> {
        (0..TWIN_NAMES.len()).map(|c| self.value(c)).collect()
    }
}

/// Random batches applied to one table by the batch calls and to its twin, in a
/// partition of its own, by the single calls in the same order: the same ids, the
/// same log entries, and every record the same, but the stamp and the row id
/// sequence (the batch leases more at a time).
#[test]
fn a_batch_writes_what_the_single_calls_write() {
    twins("tables_batch_twins", false);
}

#[test]
fn a_batch_writes_what_the_single_calls_write_with_the_cache_of_probed_rows() {
    twins("tables_batch_twins_cached", true);
}

fn twins(name: &str, cache: bool) {
    let (_c, engine, db) = setup_tables(name);
    let batch = db.with_lease_size(5).with_probe_cache(cache);
    let single = Db::new(&client_partition(&engine, "db2", tables::KIND))
        .unwrap()
        .with_lease_size(5)
        .with_probe_cache(cache);
    let (cols, idx) = (twin_columns(), twin_indexes());
    let tb = create(&batch, "t", &cols, &idx);
    let ts = create(&single, "t", &cols, &idx);
    assert_eq!(tb.id(), ts.id());
    let skip = [STAMP, sequence_key(tb.id())];
    let mut g = Gen {
        rng: Rng::new(if cache { 71 } else { 70 }),
        next: 0,
    };
    let mut model = Rows::new();
    let (mut sizes, mut large) = ([0usize; 3], 0);
    for _ in 0..14 {
        let mut txb = batch.begin().unwrap();
        let mut txs = single.begin().unwrap();
        for _ in 0..4 {
            let held: Vec<u64> = model.keys().copied().collect();
            match g.rng.below(3) {
                0 => {
                    let rows: Vec<Vec<Value>> = (0..g.rng.upto(6)).map(|_| g.row()).collect();
                    let a = txb.insert_rows(&tb, &rows).unwrap();
                    let b: Vec<u64> = rows.iter().map(|r| txs.insert(&ts, r).unwrap()).collect();
                    assert_eq!(a, b);
                    sizes[0] += rows.len();
                    model.extend(a.into_iter().zip(rows));
                }
                1 => {
                    let picked = pick(&mut g.rng, &held, 6);
                    let mut columns: Vec<usize> =
                        (0..TWIN_NAMES.len()).filter(|_| g.rng.one_in(2)).collect();
                    shuffle(&mut g.rng, &mut columns);
                    let names: Vec<&str> = columns.iter().map(|&c| TWIN_NAMES[c]).collect();
                    let rows: Vec<(u64, Vec<Value>)> = picked
                        .iter()
                        .map(|&id| (id, columns.iter().map(|&c| g.value(c)).collect()))
                        .collect();
                    txb.update_rows(&tb, &names, &rows).unwrap();
                    for (id, values) in &rows {
                        let changes: Vec<(&str, Value)> =
                            names.iter().copied().zip(values.iter().cloned()).collect();
                        txs.update(&ts, *id, &changes).unwrap();
                        let row = model.get_mut(id).unwrap();
                        for (&c, v) in columns.iter().zip(values) {
                            row[c] = v.clone();
                        }
                    }
                    sizes[1] += rows.len();
                }
                _ => {
                    let picked = pick(&mut g.rng, &held, 4);
                    txb.delete_rows(&tb, &picked).unwrap();
                    for id in &picked {
                        assert!(txs.delete(&ts, *id).unwrap());
                        model.remove(id);
                    }
                    sizes[2] += picked.len();
                }
            }
        }
        check(&txb, &tb, &model);
        assert_eq!(txb.entries(), txs.entries());
        large += txb
            .entries()
            .iter()
            .filter(|e| matches!(e, LogEntry::Large { .. }))
            .count();
        let hb = txb.commit().unwrap();
        let hs = txs.commit().unwrap();
        assert_eq!(
            tree(batch.partition(), hb, &skip),
            tree(single.partition(), hs, &skip)
        );
        check_head(&batch, hb, &tb, &model);
    }
    assert!(
        sizes.iter().all(|&n| n > 10) && large > 0 && model.len() > 10,
        "{sizes:?} rows in batches, {large} large entries, {} rows",
        model.len()
    );
}

// Refusals.

/// A transaction as far as a refusal could change it.
#[derive(Debug, PartialEq)]
struct State {
    pending: bool,
    edits: Vec<(RecordKey, EditKind)>,
    entries: Vec<LogEntry>,
    rows: Vec<(u64, Vec<Value>)>,
    indexes: Vec<Vec<u64>>,
    held: u64,
}

fn state(tx: &mut Tx<Sim>, table: &Table) -> State {
    let held = tx.db().cache().held(table.id());
    let rows = tx.rows(table, 0).unwrap().map(Result::unwrap).collect();
    let indexes = table
        .indexes()
        .map(|i| ids(tx.index_from(table, i.name(), &[])))
        .collect();
    let entries = tx.entries();
    let raw = tx.raw();
    State {
        pending: raw.has_pending(),
        edits: raw.edits().collect(),
        entries,
        rows,
        indexes,
        held,
    }
}

/// The model's error from `call`, which must leave the transaction as it was.
fn refused(
    tx: &mut Tx<Sim>,
    table: &Table,
    call: impl FnOnce(&mut Tx<Sim>) -> Result<(), engine::Error>,
) -> Error {
    let before = state(tx, table);
    let err = model_err(call(tx));
    assert_eq!(state(tx, table), before, "{err:?} changed the transaction");
    err
}

/// `k` unique, `name` unique under `nocase`, `n` NOT NULL, and a hundred INTEGER
/// columns, which a row too long fills.
fn refusal_columns() -> Vec<Column> {
    let mut cols = vec![
        Column::new("k", Type::Integer),
        Column::new("name", Type::Text).collate("nocase"),
        Column::new("n", Type::Integer).not_null(),
    ];
    cols.extend((0..100).map(|i| Column::new(format!("w{i}"), Type::Integer)));
    cols
}

fn good(k: i64, name: &str) -> Vec<Value> {
    let mut row = vec![Value::Integer(k), Value::text(name), Value::Integer(k)];
    row.extend((0..100).map(|_| Value::Null));
    row
}

fn too_long(k: i64, name: &str) -> Vec<Value> {
    let mut row = good(k, name);
    for v in &mut row[3..] {
        *v = Value::Integer(i64::MIN);
    }
    row
}

/// A table of five rows, `k` 1 to 5 and names `a` to `e`, created and filled in one
/// transaction, with eight ids reserved.
fn refusal_table(db: &Db<Sim>) -> (Table, Vec<u64>) {
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &refusal_columns(),
            indexes: &[
                Index::new("k", &["k"]).unique(),
                Index::new("name", &["name"]).unique(),
            ],
        })
        .unwrap();
    let rows: Vec<Vec<Value>> = ["a", "b", "c", "d", "e"]
        .iter()
        .enumerate()
        .map(|(i, name)| good(i as i64 + 1, name))
        .collect();
    let r = tx.insert_rows(&t, &rows).unwrap();
    tx.commit().unwrap();
    db.reserve_ids(&t, 8).unwrap();
    (t, r)
}

/// Every refusal of each call, its bad row at the first position of a batch of three,
/// the last and the one between, changes nothing: the transaction then has nothing
/// pending and commits as its base, and the id cache is as it was.
#[test]
fn every_refusal_of_a_batch_changes_nothing() {
    let (_c, _magoi, db) = setup_tables("tables_batch_refusals");
    let (t, r) = refusal_table(&db);
    let tr = &t;
    let mut tx = db.begin().unwrap();
    for at in 0..3 {
        let other = (at + 1) % 3;
        let (lo, hi) = (at.min(other), at.max(other));
        let batch = |bad: Vec<Value>| -> Vec<Vec<Value>> {
            (0..3)
                .map(|i| {
                    if i == at {
                        bad.clone()
                    } else {
                        good(100 + i as i64, &format!("x{i}"))
                    }
                })
                .collect()
        };
        let insert =
            |rows: Vec<Vec<Value>>| move |tx: &mut Tx<Sim>| tx.insert_rows(tr, &rows).map(drop);
        let mut short = good(200, "y");
        short.pop();
        let err = refused(&mut tx, &t, insert(batch(short)));
        assert!(
            matches!(
                err,
                Error::ColumnCount {
                    given: 102,
                    expected: 103
                }
            ),
            "{err:?}"
        );
        let mut wrong = good(200, "y");
        wrong[0] = Value::text("1");
        let err = refused(&mut tx, &t, insert(batch(wrong)));
        assert!(
            matches!(
                err,
                Error::WrongValue {
                    column: 1,
                    expected: Type::Integer
                }
            ),
            "{err:?}"
        );
        let mut null = good(200, "y");
        null[2] = Value::Null;
        let err = refused(&mut tx, &t, insert(batch(null)));
        assert!(matches!(&err, Error::NotNull(n) if n == "n"), "{err:?}");
        let err = refused(&mut tx, &t, insert(batch(too_long(200, "y"))));
        assert!(matches!(err, Error::RowTooLong { .. }), "{err:?}");
        let err = refused(&mut tx, &t, insert(batch(good(3, "y"))));
        assert!(
            matches!(&err, Error::Duplicate { index, row } if index == "k" && *row == r[2]),
            "{err:?}"
        );
        let err = refused(&mut tx, &t, insert(batch(good(200, "C"))));
        assert!(
            matches!(&err, Error::Duplicate { index, row } if index == "name" && *row == r[2]),
            "{err:?}"
        );
        let mut rows = batch(good(300, "y"));
        rows[other] = good(300, "z");
        let err = refused(&mut tx, &t, insert(rows));
        assert!(
            matches!(&err, Error::DuplicateRows { index, first, second }
                if index == "k" && (*first, *second) == (lo, hi)),
            "{err:?}"
        );
        let mut rows = batch(good(300, "Q"));
        rows[other] = good(301, "q");
        let err = refused(&mut tx, &t, insert(rows));
        assert!(
            matches!(&err, Error::DuplicateRows { index, first, second }
                if index == "name" && (*first, *second) == (lo, hi)),
            "{err:?}"
        );

        // `update_rows` of rows 1 to 3, each given a `k` and an `n`.
        let batch = |bad: (u64, Vec<Value>)| -> Vec<(u64, Vec<Value>)> {
            (0..3)
                .map(|i| {
                    if i == at {
                        bad.clone()
                    } else {
                        (r[i], vec![Value::Integer(10 + i as i64), Value::Integer(1)])
                    }
                })
                .collect()
        };
        let update = |columns: &'static [&'static str], rows: Vec<(u64, Vec<Value>)>| {
            move |tx: &mut Tx<Sim>| tx.update_rows(tr, columns, &rows)
        };
        let kn: &[&str] = &["k", "n"];
        let ints = |k: i64, n: i64| vec![Value::Integer(k), Value::Integer(n)];
        let err = refused(&mut tx, &t, update(kn, batch((999, ints(50, 1)))));
        assert!(matches!(err, Error::NoRow(999)), "{err:?}");
        let mut rows = batch((r[at], ints(50, 1)));
        rows[other].0 = r[at];
        let err = refused(&mut tx, &t, update(kn, rows));
        assert!(
            matches!(err, Error::RowTwice(row) if row == r[at]),
            "{err:?}"
        );
        let err = refused(
            &mut tx,
            &t,
            update(kn, batch((r[at], vec![Value::Integer(50)]))),
        );
        assert!(
            matches!(
                err,
                Error::ColumnCount {
                    given: 1,
                    expected: 2
                }
            ),
            "{err:?}"
        );
        let err = refused(
            &mut tx,
            &t,
            update(
                kn,
                batch((r[at], vec![Value::text("x"), Value::Integer(1)])),
            ),
        );
        assert!(
            matches!(err, Error::WrongValue { column: 1, .. }),
            "{err:?}"
        );
        let err = refused(
            &mut tx,
            &t,
            update(kn, batch((r[at], vec![Value::Integer(50), Value::Null]))),
        );
        assert!(matches!(&err, Error::NotNull(n) if n == "n"), "{err:?}");
        // Row 5 is not in the batch, and keeps its key.
        let err = refused(&mut tx, &t, update(kn, batch((r[at], ints(5, 1)))));
        assert!(
            matches!(&err, Error::Duplicate { index, row } if index == "k" && *row == r[4]),
            "{err:?}"
        );
        let mut rows = batch((r[at], ints(40, 1)));
        rows[other].1 = ints(40, 2);
        let err = refused(&mut tx, &t, update(kn, rows));
        assert!(
            matches!(&err, Error::DuplicateRows { index, first, second }
                if index == "k" && (*first, *second) == (lo, hi)),
            "{err:?}"
        );
        let wide: Vec<String> = (0..100).map(|i| format!("w{i}")).collect();
        let wide: Vec<&str> = wide.iter().map(String::as_str).collect();
        let rows: Vec<(u64, Vec<Value>)> = (0..3)
            .map(|i| {
                let v = if i == at { i64::MIN } else { 1 };
                (r[i], vec![Value::Integer(v); 100])
            })
            .collect();
        let err = refused(&mut tx, &t, |tx| tx.update_rows(&t, &wide, &rows));
        assert!(matches!(err, Error::RowTooLong { .. }), "{err:?}");

        // `delete_rows` of rows 1 to 3.
        let mut rows = vec![r[0], r[1], r[2]];
        rows[at] = 999;
        let err = refused(&mut tx, &t, |tx| tx.delete_rows(&t, &rows));
        assert!(matches!(err, Error::NoRow(999)), "{err:?}");
        let mut rows = vec![r[0], r[1], r[2]];
        rows[other] = rows[at];
        let err = refused(&mut tx, &t, |tx| tx.delete_rows(&t, &rows));
        assert!(
            matches!(err, Error::RowTwice(row) if row == r[at]),
            "{err:?}"
        );
    }
    let rows = vec![(r[0], vec![Value::Integer(1)])];
    let err = refused(&mut tx, &t, |tx| tx.update_rows(&t, &["k", "nope"], &[]));
    assert!(matches!(&err, Error::NoColumn(n) if n == "nope"), "{err:?}");
    let err = refused(&mut tx, &t, |tx| tx.update_rows(&t, &["k", "k"], &rows));
    assert!(
        matches!(&err, Error::DuplicateColumn(n) if n == "k"),
        "{err:?}"
    );
    // Nothing was edited, and no id taken.
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
    assert_eq!(db.cache().held(t.id()), 8);
}

/// A row at its last version, at each position of a batch.
#[test]
fn a_row_at_its_last_version_refuses_the_batch() {
    let (_c, _magoi, db) = setup_tables("tables_batch_last_version");
    let (t, r) = refusal_table(&db);
    for at in 0..3 {
        let mut tx = db.begin().unwrap();
        let shape = t.shape();
        let old = shape.get(&tx, r[at]).unwrap().unwrap();
        shape
            .put(tx.raw(), r[at], u32::MAX, &old.cells, Some(&old))
            .unwrap();
        let rows: Vec<(u64, Vec<Value>)> =
            (0..3).map(|i| (r[i], vec![Value::Integer(7)])).collect();
        let err = refused(&mut tx, &t, |tx| tx.update_rows(&t, &["n"], &rows));
        assert!(
            matches!(err, Error::LastVersion(row) if row == r[at]),
            "{err:?}"
        );
    }
}

/// A stale handle and a table built on are refused by each call, an empty batch
/// included, changing nothing.
#[test]
fn the_handle_and_a_build_are_checked_even_for_an_empty_batch() {
    let (_c, _magoi, db) = setup_tables("tables_batch_handle");
    let (t, r) = refusal_table(&db);
    type Call = Box<dyn Fn(&mut Tx<Sim>, &Table) -> Result<(), engine::Error>>;
    let calls = |rows: bool| -> Vec<Call> {
        let n = usize::from(rows);
        let first = r[0];
        vec![
            Box::new(move |tx: &mut Tx<Sim>, t: &Table| {
                let rows = vec![good(50, "z"); n];
                tx.insert_rows(t, &rows).map(drop)
            }),
            Box::new(move |tx: &mut Tx<Sim>, t: &Table| {
                let rows = vec![(first, vec![Value::Integer(9)]); n];
                tx.update_rows(t, &["n"], &rows)
            }),
            Box::new(move |tx: &mut Tx<Sim>, t: &Table| tx.delete_rows(t, &vec![first; n])),
        ]
    };
    for rows in [false, true] {
        for call in calls(rows) {
            let mut tx = db.begin().unwrap();
            let changed = tx
                .add_column(&t, &Column::new("extra", Type::Integer), &Value::Null)
                .unwrap();
            let err = refused(&mut tx, &changed, |tx| call(tx, &t));
            assert!(
                matches!(&err, Error::TableChanged(n) if n == "t"),
                "{err:?}"
            );
            drop(tx);
            let mut tx = db.begin().unwrap();
            let built = tx.create_index(&t, &Index::new("by_n", &["n"])).unwrap();
            let err = refused(&mut tx, &built, |tx| call(tx, &built));
            assert!(
                matches!(&err, Error::BuildWithRows(n) if n == "t"),
                "{err:?}"
            );
        }
    }
    // A table dropped in the transaction.
    for rows in [false, true] {
        for call in calls(rows) {
            let mut tx = db.begin().unwrap();
            tx.drop_table("t").unwrap();
            let edits: Vec<_> = tx.raw().edits().collect();
            let entries = tx.entries();
            let err = model_err(call(&mut tx, &t));
            assert!(matches!(&err, Error::NoTable(n) if n == "t"), "{err:?}");
            assert_eq!(tx.raw().edits().collect::<Vec<_>>(), edits);
            assert_eq!(tx.entries(), entries);
        }
    }
    // An empty batch on a good handle edits nothing.
    let mut tx = db.begin().unwrap();
    for call in calls(false) {
        call(&mut tx, &t).unwrap();
    }
    assert!(!tx.raw().has_pending());
    assert_eq!(tx.entries(), Vec::new());
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
}

// Unique keys as the batch leaves the table.

fn unique_columns() -> Vec<Column> {
    vec![
        Column::new("k", Type::Integer),
        Column::new("s", Type::Text).collate("nocase"),
        Column::new("b", Type::Blob),
    ]
}

/// Each column's key in both forms of slot, and a key of two columns.
fn unique_indexes() -> Vec<Index> {
    vec![
        Index::new("k", &["k"]).unique(),
        Index::new("k_np", &["k"]).without_prefix().unique(),
        Index::new("s", &["s"]).unique(),
        Index::new("s_p", &["s"]).with_prefix().unique(),
        Index::new("bk", &["b", "k"]).unique(),
    ]
}

/// Eight rows, `k` 1 to 8, `s` `a` to `h`, `b` one byte each, created and filled in
/// one transaction.
fn unique_table(db: &Db<Sim>) -> (Table, Vec<u64>, Rows) {
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "u",
            columns: &unique_columns(),
            indexes: &unique_indexes(),
        })
        .unwrap();
    let rows: Vec<Vec<Value>> = (0..8)
        .map(|i| {
            vec![
                Value::Integer(i + 1),
                Value::text(((b'a' + i as u8) as char).to_string()),
                Value::blob(vec![i as u8]),
            ]
        })
        .collect();
    let r = tx.insert_rows(&t, &rows).unwrap();
    tx.commit().unwrap();
    let model = r.iter().copied().zip(rows).collect();
    (t, r, model)
}

/// `update_rows` of `column` (by its position) on `rows`, applied to the model too.
fn set(
    tx: &mut Tx<Sim>,
    t: &Table,
    model: &mut Rows,
    column: usize,
    rows: &[(u64, Value)],
) -> Result<(), engine::Error> {
    let name = ["k", "s", "b"][column];
    let batch: Vec<(u64, Vec<Value>)> = rows.iter().map(|(id, v)| (*id, vec![v.clone()])).collect();
    tx.update_rows(t, &[name], &batch)?;
    for (id, v) in rows {
        model.get_mut(id).unwrap()[column] = v.clone();
    }
    check(tx, t, model);
    Ok(())
}

fn k(v: i64) -> Value {
    Value::Integer(v)
}

/// The model's error from [`set`], which must leave the transaction as it was.
fn refused_set(
    tx: &mut Tx<Sim>,
    t: &Table,
    model: &Rows,
    column: usize,
    rows: &[(u64, Value)],
) -> Error {
    let mut scratch = model.clone();
    refused(tx, t, |tx| set(tx, t, &mut scratch, column, rows))
}

/// Shifts up and down in both orders of the rows, a swap, a cycle of three, a key freed
/// and taken in one batch, NULLs, and a key that changes its case under `nocase`: each
/// runs whatever order the rows come in, and every index is in order after.
#[test]
fn keys_may_shift_swap_and_cycle_within_a_batch() {
    let (_c, _magoi, db) = setup_tables("tables_batch_shift");
    let (t, r, mut model) = unique_table(&db);
    let mut tx = db.begin().unwrap();
    for (step, ascending) in [(1, true), (1, false), (-1, false), (-1, true), (3, false)] {
        let mut order = r.clone();
        if !ascending {
            order.reverse();
        }
        let rows: Vec<(u64, Value)> = order
            .iter()
            .map(|id| match &model[id][0] {
                Value::Integer(v) => (*id, k(v + step)),
                v => panic!("{v:?}"),
            })
            .collect();
        set(&mut tx, &t, &mut model, 0, &rows).unwrap();
    }
    let key = |model: &Rows, id: u64, c: usize| model[&id][c].clone();
    // A swap, of each column.
    for c in [0, 1] {
        let rows = [(r[0], key(&model, r[1], c)), (r[1], key(&model, r[0], c))];
        set(&mut tx, &t, &mut model, c, &rows).unwrap();
    }
    // A cycle of three.
    let rows = [
        (r[2], key(&model, r[3], 0)),
        (r[3], key(&model, r[4], 0)),
        (r[4], key(&model, r[2], 0)),
    ];
    set(&mut tx, &t, &mut model, 0, &rows).unwrap();
    // Row 6 frees its key, which row 7 takes.
    let rows = [(r[6], key(&model, r[5], 0)), (r[5], k(1000))];
    set(&mut tx, &t, &mut model, 0, &rows).unwrap();
    // A swap under `nocase`, each value given in the other case; a value that changes
    // only its case is its own key.
    let upper = |v: Value| match v {
        Value::Text(s) => Value::text(s.to_uppercase()),
        v => v,
    };
    let rows = [
        (r[0], upper(key(&model, r[1], 1))),
        (r[1], upper(key(&model, r[0], 1))),
    ];
    set(&mut tx, &t, &mut model, 1, &rows).unwrap();
    let rows = [(r[2], upper(key(&model, r[2], 1)))];
    set(&mut tx, &t, &mut model, 1, &rows).unwrap();
    // NULLs equal no other: in `k`, and in the key of two columns.
    let rows = [
        (r[0], Value::Null),
        (r[1], Value::Null),
        (r[2], Value::Null),
    ];
    set(&mut tx, &t, &mut model, 0, &rows).unwrap();
    let rows = [(r[1], key(&model, r[0], 2)), (r[2], key(&model, r[0], 2))];
    set(&mut tx, &t, &mut model, 2, &rows).unwrap();
    let head = tx.commit().unwrap();
    check_head(&db, head, &t, &model);
}

/// The two refusals of a unique key, as the batch leaves the table: a key a row keeps
/// (outside the batch, or in it with its key unchanged), and a key two rows of the
/// batch take; through every form of index, both collations, and `insert_rows`.
#[test]
fn a_key_kept_or_taken_twice_refuses_the_batch() {
    let (_c, _magoi, db) = setup_tables("tables_batch_unique_refusals");
    let (t, r, mut model) = unique_table(&db);
    let mut tx = db.begin().unwrap();
    // Row 8 is not in the batch.
    let err = refused_set(&mut tx, &t, &model, 0, &[(r[0], k(20)), (r[1], k(8))]);
    assert!(
        matches!(&err, Error::Duplicate { index, row } if index == "k" && *row == r[7]),
        "{err:?}"
    );
    // Row 1 is in the batch, and keeps its key in `k`.
    let tr = &t;
    let both = |tx: &mut Tx<Sim>| {
        tx.update_rows(
            tr,
            &["k", "b"],
            &[
                (r[0], vec![k(1), Value::blob(vec![9])]),
                (r[1], vec![k(1), Value::blob(vec![10])]),
            ],
        )
    };
    let err = refused(&mut tx, &t, both);
    assert!(
        matches!(&err, Error::Duplicate { index, row } if index == "k" && *row == r[0]),
        "{err:?}"
    );
    let rows = [(r[0], k(70)), (r[1], k(71)), (r[2], k(71)), (r[3], k(70))];
    let err = refused_set(&mut tx, &t, &model, 0, &rows);
    assert!(
        matches!(&err, Error::DuplicateRows { index, first: 1, second: 2 } if index == "k"),
        "{err:?}"
    );
    let rows = [(r[0], Value::text("Q")), (r[1], Value::text("q"))];
    let err = refused_set(&mut tx, &t, &model, 1, &rows);
    assert!(
        matches!(&err, Error::DuplicateRows { index, first: 0, second: 1 } if index == "s"),
        "{err:?}"
    );
    let err = refused_set(&mut tx, &t, &model, 1, &[(r[1], Value::text("A"))]);
    assert!(
        matches!(&err, Error::Duplicate { index, row } if index == "s" && *row == r[0]),
        "{err:?}"
    );
    // Rows of a NULL `k` and one `b` are no duplicate in `bk`.
    let rows = [(r[0], Value::Null), (r[1], Value::Null)];
    set(&mut tx, &t, &mut model, 0, &rows).unwrap();
    let b = model[&r[0]][2].clone();
    set(&mut tx, &t, &mut model, 2, &[(r[1], b)]).unwrap();
    let insert =
        |rows: Vec<Vec<Value>>| move |tx: &mut Tx<Sim>| tx.insert_rows(tr, &rows).map(drop);
    let row = |k: Value, s: &str, b: u8| vec![k, Value::text(s), Value::blob(vec![b])];
    let err = refused(
        &mut tx,
        &t,
        insert(vec![row(k(900), "x", 1), row(k(900), "y", 2)]),
    );
    assert!(
        matches!(&err, Error::DuplicateRows { index, first: 0, second: 1 } if index == "k"),
        "{err:?}"
    );
    let err = refused(
        &mut tx,
        &t,
        insert(vec![row(k(900), "x", 1), row(k(3), "y", 2)]),
    );
    assert!(
        matches!(&err, Error::Duplicate { index, row } if index == "k" && *row == r[2]),
        "{err:?}"
    );
    let err = refused(
        &mut tx,
        &t,
        insert(vec![row(k(900), "Zz", 1), row(k(901), "zZ", 2)]),
    );
    assert!(
        matches!(&err, Error::DuplicateRows { index, first: 0, second: 1 } if index == "s"),
        "{err:?}"
    );
    let head = tx.commit().unwrap();
    check_head(&db, head, &t, &model);
}

/// The cache of probed rows across `update_rows`' stages: every row of a table moves
/// in an index whose searches read rows (TEXT without a prefix), by a permutation of
/// its values, so that the searches that take rows out cache old values of rows the
/// later searches meet again. With the cache forgotten between the stages, every index
/// stays in order.
#[test]
fn update_rows_reads_no_stale_row_from_the_cache_of_probed_rows() {
    let (_c, _magoi, db) = setup_tables("tables_batch_probe_cache");
    let db = db.with_probe_cache(true);
    let t = create(
        &db,
        "p",
        &[
            Column::new("s", Type::Text),
            Column::new("v", Type::Integer),
        ],
        &[Index::new("s", &["s"]), Index::new("s_u", &["s"]).unique()],
    );
    let rows: Vec<Vec<Value>> = (0..64)
        .map(|i| vec![Value::text(format!("{:03}", i * 7 % 64)), Value::Integer(i)])
        .collect();
    let mut tx = db.begin().unwrap();
    let r = tx.insert_rows(&t, &rows).unwrap();
    tx.commit().unwrap();
    let mut model: Rows = r.iter().copied().zip(rows).collect();
    let mut rng = Rng::new(17);
    let mut hits = 0;
    for _ in 0..6 {
        let mut tx = db.begin().unwrap();
        // Reads that fill the cache with every row.
        check(&tx, &t, &model);
        let mut values: Vec<Value> = model.values().map(|row| row[0].clone()).collect();
        shuffle(&mut rng, &mut values);
        let mut batch: Vec<(u64, Vec<Value>)> =
            r.iter().zip(values).map(|(id, v)| (*id, vec![v])).collect();
        shuffle(&mut rng, &mut batch);
        tx.update_rows(&t, &["s"], &batch).unwrap();
        for (id, values) in &batch {
            model.get_mut(id).unwrap()[0] = values[0].clone();
        }
        check(&tx, &t, &model);
        hits += tx.probes().unwrap().hits();
        let head = tx.commit().unwrap();
        check_head(&db, head, &t, &model);
    }
    assert!(hits > 0, "the cache answered no probe");
}

// Ids.

/// A batch larger than the cache makes one lease commit; a refused batch takes no id
/// and leases nothing; a table created in the transaction leases nothing.
#[test]
fn a_batch_makes_one_lease_commit_and_a_refused_one_none() {
    let (_c, _magoi, db) = setup_tables("tables_batch_ids");
    let db = db.with_lease_size(4);
    let t = create(
        &db,
        "t",
        &[Column::new("v", Type::Integer)],
        &[Index::new("v", &["v"]).unique()],
    );
    db.reserve_ids(&t, 2).unwrap();
    let rows = |from: i64, n: i64| -> Vec<Vec<Value>> {
        (from..from + n).map(|v| vec![Value::Integer(v)]).collect()
    };
    let mut tx = db.begin().unwrap();
    let base = tx.base();
    let head = || db.partition().view().unwrap().head().index;
    assert_eq!(
        tx.insert_rows(&t, &rows(0, 10)).unwrap(),
        (1..=10).collect::<Vec<u64>>()
    );
    assert_eq!(head(), base.index + 1, "one lease commit");
    assert_eq!(db.cache().held(t.id()), 0);
    // Refused with the cache empty: no lease.
    let err = model_err(tx.insert_rows(&t, &rows(9, 3)));
    assert!(matches!(err, Error::Duplicate { row: 10, .. }), "{err:?}");
    assert_eq!(head(), base.index + 1);
    let mut rows_twice = rows(20, 3);
    rows_twice.push(vec![Value::Integer(21)]);
    let err = model_err(tx.insert_rows(&t, &rows_twice));
    assert!(
        matches!(
            err,
            Error::DuplicateRows {
                first: 1,
                second: 3,
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(head(), base.index + 1);
    // Ids follow on from the lease, the larger of the lease size and what was lacking.
    assert_eq!(tx.insert_rows(&t, &rows(30, 2)).unwrap(), [11, 12]);
    assert_eq!(db.cache().held(t.id()), 2);
    tx.commit().unwrap();
    // A table created in the transaction takes ids from its own sequence.
    let mut tx = db.begin().unwrap();
    let base = tx.base();
    let c = tx
        .create_table(&TableDef {
            name: "c",
            columns: &[Column::new("v", Type::Integer)],
            indexes: &[],
        })
        .unwrap();
    assert_eq!(tx.insert_rows(&c, &rows(0, 6)).unwrap(), [1, 2, 3, 4, 5, 6]);
    assert_eq!(tx.commit().unwrap().index, base.index + 1);
}

/// A lease that fails part way through a batch's ids gives back the ids the batch took
/// from the cache: here the table is gone from the head, so the lease is `NoTable`.
#[test]
fn a_failed_lease_gives_back_the_ids_taken() {
    let (_c, _magoi, db) = setup_tables("tables_batch_failed_lease");
    let t = create(&db, "t", &[Column::new("v", Type::Integer)], &[]);
    db.reserve_ids(&t, 3).unwrap();
    let mut tx = db.begin().unwrap();
    let mut other = db.begin().unwrap();
    other.drop_table("t").unwrap();
    other.commit().unwrap();
    let rows: Vec<Vec<Value>> = (0..10).map(|v| vec![Value::Integer(v)]).collect();
    let err = model_err(tx.insert_rows(&t, &rows));
    assert!(matches!(&err, Error::NoTable(n) if n == "t"), "{err:?}");
    assert_eq!(db.cache().held(t.id()), 3);
    assert!(!tx.raw().has_pending());
    // They are the next taken, in order.
    assert_eq!(tx.insert_rows(&t, &rows[..2]).unwrap(), [1, 2]);
    assert_eq!(tx.insert(&t, &rows[2]).unwrap(), 3);
}

// Merges.

/// A batch's commit off the head, merged beside another commit's rows: a shift of a
/// unique key, a delete and an insert, on a head where another commit inserted rows and
/// changed one; a swap merged the same way; and a key another commit took meanwhile
/// is a constraint violation.
#[test]
fn batches_merge_off_the_head() {
    let (_c, _magoi, db) = setup_tables("tables_batch_merge");
    let (t, r, mut model) = unique_table(&db);
    db.reserve_ids(&t, 20).unwrap();
    let mut tx = db.begin().unwrap();
    let mut other = db.begin().unwrap();
    let row =
        |k: i64, s: &str, b: u8| vec![Value::Integer(k), Value::text(s), Value::blob(vec![b])];
    let added = other
        .insert_rows(&t, &[row(100, "x", 100), row(101, "y", 101)])
        .unwrap();
    other
        .update_rows(&t, &["b"], &[(r[7], vec![Value::blob(vec![200])])])
        .unwrap();
    other.commit().unwrap();
    // Row 7 goes; rows 1 to 6 shift their key up, in descending order, the last into
    // row 7's; two come.
    let shift: Vec<(u64, Vec<Value>)> = r[..6]
        .iter()
        .rev()
        .map(|id| {
            (
                *id,
                vec![k(match model[id][0] {
                    Value::Integer(v) => v + 1,
                    _ => unreachable!(),
                })],
            )
        })
        .collect();
    tx.delete_rows(&t, &[r[6]]).unwrap();
    tx.update_rows(&t, &["k"], &shift).unwrap();
    let new = tx
        .insert_rows(&t, &[row(50, "m", 50), row(51, "n", 51)])
        .unwrap();
    tx.commit().unwrap();
    for (id, v) in &shift {
        model.get_mut(id).unwrap()[0] = v[0].clone();
    }
    model.remove(&r[6]);
    model.extend(new.into_iter().zip([row(50, "m", 50), row(51, "n", 51)]));
    model.extend(
        added
            .into_iter()
            .zip([row(100, "x", 100), row(101, "y", 101)]),
    );
    model.get_mut(&r[7]).unwrap()[2] = Value::blob(vec![200]);
    let view = db.view().unwrap();
    let head = view.head();
    check_head(&db, head, &t, &model);

    // A swap of two rows' keys, merged beside an insert.
    let mut tx = db.begin().unwrap();
    let mut other = db.begin().unwrap();
    let added = other.insert_rows(&t, &[row(300, "z", 30)]).unwrap();
    other.commit().unwrap();
    let (a, b) = (model[&r[0]][1].clone(), model[&r[1]][1].clone());
    tx.update_rows(
        &t,
        &["s"],
        &[(r[0], vec![b.clone()]), (r[1], vec![a.clone()])],
    )
    .unwrap();
    let head = tx.commit().unwrap();
    model.get_mut(&r[0]).unwrap()[1] = b;
    model.get_mut(&r[1]).unwrap()[1] = a;
    model.insert(added[0], row(300, "z", 30));
    check_head(&db, head, &t, &model);

    // A key another commit took meanwhile.
    let mut tx = db.begin().unwrap();
    let mut other = db.begin().unwrap();
    let taken = other.insert_rows(&t, &[row(400, "w", 40)]).unwrap();
    other.commit().unwrap();
    tx.update_rows(&t, &["k"], &[(r[2], vec![k(400)]), (r[3], vec![k(401)])])
        .unwrap();
    let err = tx.commit().unwrap_err();
    // `k` is the table's first index, id 1.
    assert!(
        matches!(
            Rejection::of(&err),
            Some(Rejection::Constraint { table, index: 1, row }) if table == t.id() && row == r[2]
        ),
        "{err:?} (row {} took the key)",
        taken[0]
    );
}
