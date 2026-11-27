//! A refused statement changes nothing (`docs/sql-writes-plan.md`, sections 3 and 4),
//! however many rows it writes: for each way a write can be refused, or fail in its
//! gather, at its last row, the table read back unchanged by a scan and through every
//! index, and the transaction committed after with what it did before.

use super::support::{Sim, model_err, run, setup_tables};
use crate::model::tables::{self, Tx, Value};
use crate::sql::{self, Error, Params};

/// A table's rows by a scan, with their ids, and each index's row ids in its order.
type Read = (Vec<(u64, Vec<Value>)>, Vec<Vec<u64>>);

/// The table's rows by a scan, and each index's row ids in its order.
fn read(tx: &Tx<Sim>, name: &str) -> Read {
    let table = tx.table(name).unwrap().unwrap();
    let rows = tx.rows(&table, 0).unwrap().map(Result::unwrap).collect();
    let indexes = table
        .indexes()
        .map(|i| {
            tx.index_range(
                &table,
                i.name(),
                std::ops::Bound::Unbounded,
                std::ops::Bound::Unbounded,
            )
            .unwrap()
            .map(Result::unwrap)
            .collect()
        })
        .collect();
    (rows, indexes)
}

/// Runs `text` with `params`, which must fail, and leave `t` and the edit log as
/// they were. Returns the error.
#[track_caller]
fn refused(tx: &mut Tx<Sim>, text: &str, params: &Params) -> Error {
    let before = read(tx, "t");
    let prepared = sql::prepare(text).unwrap();
    let err = sql::execute(tx, &prepared, params).unwrap_err();
    assert_eq!(read(tx, "t"), before, "{text}: {err:?} changed the table");
    err
}

/// A table of two unique keys, a large value and a hundred INTEGER columns a row too
/// long fills, with three rows.
fn setup(tx: &mut Tx<Sim>) {
    let wide: Vec<String> = (0..100).map(|i| format!("w{i} INTEGER")).collect();
    run(
        tx,
        &format!(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, k TEXT COLLATE nocase NOT NULL, \
             big TEXT, {}, UNIQUE (k))",
            wide.join(", ")
        ),
    )
    .unwrap();
    run(tx, "CREATE INDEX t_big ON t (big)").unwrap();
    run(
        tx,
        "INSERT INTO t (id, k, big) VALUES (1, 'a', NULL), (2, 'b', NULL), (3, 'c', NULL)",
    )
    .unwrap();
}

#[test]
fn a_refused_insert_changes_nothing() {
    let (_c, _magoi, db) = setup_tables("sql_atomic_insert");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let long = "x".repeat(600);
    let ok = |id: i64| format!("({id}, 'k{id}', '{long}')");
    let values = |last: &str| {
        format!(
            "INSERT INTO t (id, k, big) VALUES {}, {}, {last}",
            ok(4),
            ok(5)
        )
    };
    // A key the table holds, and one an earlier row of the statement takes.
    let err = model_err(Err::<(), _>(refused(
        &mut tx,
        &values("(1, 'z', NULL)"),
        &Params::new(),
    )));
    assert!(
        matches!(err, tables::Error::Duplicate { row: 1, .. }),
        "{err:?}"
    );
    let err = model_err(Err::<(), _>(refused(
        &mut tx,
        &values("(6, 'K4', NULL)"),
        &Params::new(),
    )));
    assert!(
        matches!(&err, tables::Error::DuplicateRows { index, first: 0, second: 2 } if index == "t_k_key"),
        "{err:?}"
    );
    // A NULL for a NOT NULL column.
    let err = model_err(Err::<(), _>(refused(
        &mut tx,
        &values("(6, NULL, NULL)"),
        &Params::new(),
    )));
    assert!(
        matches!(&err, tables::Error::NotNull(n) if n == "k"),
        "{err:?}"
    );
    // A row too long.
    let wide: Vec<String> = (0..100).map(|i| format!("w{i}")).collect();
    let marks: Vec<&str> = (0..100).map(|_| "?").collect();
    let text = format!(
        "INSERT INTO t (id, k, {}) VALUES (7, 'q', {}), (8, 'r', {})",
        wide.join(", "),
        marks.join(", "),
        marks.join(", ")
    );
    let mut values: Vec<Value> = vec![Value::Integer(1); 100];
    values.extend(vec![Value::Integer(i64::MIN); 100]);
    let err = model_err(Err::<(), _>(refused(
        &mut tx,
        &text,
        &Params::positional(values),
    )));
    assert!(matches!(err, tables::Error::RowTooLong { .. }), "{err:?}");
    // A value that cannot be computed, at the last row.
    match refused(&mut tx, &values_text("(1 / 0, 'z', NULL)"), &Params::new()) {
        Error::Evaluation { what, .. } => assert_eq!(what, "division by zero"),
        err => panic!("{err:?}"),
    }
    // Nothing was written: the transaction commits as its base.
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
}

/// Each way an `UPDATE` can be refused, or fail in its gather, at the last row it
/// reads, by a scan in row id order: every row before it read and evaluated, none
/// written.
#[test]
fn a_refused_update_changes_nothing() {
    let (_c, _magoi, db) = setup_tables("sql_atomic_update");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    run(&mut tx, "UPDATE t SET big = CAST(id AS TEXT) WHERE id < 3").unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let none = Params::new();
    let db_err = |err: Error| model_err(Err::<(), _>(err));
    match refused(&mut tx, "UPDATE t SET big = 'v', id = 6 / (3 - id)", &none) {
        Error::Evaluation { what, .. } => assert_eq!(what, "division by zero"),
        err => panic!("{err:?}"),
    }
    // Row 2 leaves its key to row 1, and takes row 3's, which row 3 keeps.
    let err = db_err(refused(
        &mut tx,
        "UPDATE t SET id = id + 1 WHERE id < 3",
        &none,
    ));
    assert!(
        matches!(&err, tables::Error::Duplicate { index, row: 3 } if index == "t_pkey"),
        "{err:?}"
    );
    let err = db_err(refused(
        &mut tx,
        "UPDATE t SET k = 'same' WHERE id >= 2",
        &none,
    ));
    assert!(
        matches!(
            &err,
            tables::Error::DuplicateRows {
                first: 0,
                second: 1,
                ..
            }
        ),
        "{err:?}"
    );
    // A sort key that fails at the last row: the gather fails, and nothing is written.
    match refused(
        &mut tx,
        "UPDATE t SET big = 'v' ORDER BY 6 / (3 - id) LIMIT 1",
        &none,
    ) {
        Error::Evaluation { what, .. } => assert_eq!(what, "division by zero"),
        err => panic!("{err:?}"),
    }
    match refused(
        &mut tx,
        "DELETE FROM t WHERE id > 0 ORDER BY 6 / (3 - id) LIMIT 1",
        &none,
    ) {
        Error::Evaluation { what, .. } => assert_eq!(what, "division by zero"),
        err => panic!("{err:?}"),
    }
    // A `WHERE` the rewrite changes (`docs/sql-conditions-plan.md`, section 11): the same
    // rows, the same refusal, and nothing written.
    let err = db_err(refused(
        &mut tx,
        "UPDATE t SET id = id + 1 WHERE id = 1 OR id = 2",
        &none,
    ));
    assert!(
        matches!(&err, tables::Error::Duplicate { index, row: 3 } if index == "t_pkey"),
        "{err:?}"
    );
    let err = db_err(refused(
        &mut tx,
        "UPDATE t SET k = 'same' WHERE id IN (1, 2, 3) AND id IN (2, 3, 4)",
        &none,
    ));
    assert!(
        matches!(
            &err,
            tables::Error::DuplicateRows {
                first: 0,
                second: 1,
                ..
            }
        ),
        "{err:?}"
    );
    match refused(
        &mut tx,
        "DELETE FROM t WHERE (id > 0 AND k <> 'z') OR (id > 0 AND big IS NULL) \
         ORDER BY 6 / (3 - id) LIMIT 1",
        &none,
    ) {
        Error::Evaluation { what, .. } => assert_eq!(what, "division by zero"),
        err => panic!("{err:?}"),
    }
    let err = db_err(refused(&mut tx, "UPDATE t SET k = big", &none));
    assert!(
        matches!(&err, tables::Error::NotNull(n) if n == "k"),
        "{err:?}"
    );
    // Rows 1 and 2 fit with every INTEGER of nine bytes; row 3's are of ten.
    let set: Vec<String> = (0..100)
        .map(|i| format!("w{i} = id * -2000000000000000000"))
        .collect();
    let text = format!("UPDATE t SET {}", set.join(", "));
    let err = db_err(refused(&mut tx, &text, &none));
    assert!(matches!(err, tables::Error::RowTooLong { .. }), "{err:?}");
    let ok = format!("UPDATE t SET {} WHERE id < 3", set.join(", "));
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
    // And the rows before the last do fit.
    let mut tx = db.begin().unwrap();
    assert_eq!(run(&mut tx, &ok).unwrap().rows_changed(), 2);
}

fn values_text(last: &str) -> String {
    format!("INSERT INTO t (id, k, big) VALUES (4, 'k4', NULL), {last}")
}

/// A subquery that fails at the last row of an `UPDATE` fails the gather, and the batch
/// call is never made (`docs/sql-subqueries-plan.md`, section 12).
#[test]
fn a_subquery_that_fails_at_the_last_row_changes_nothing() {
    let (_c, _magoi, db) = setup_tables("sql_atomic_subquery");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    // At the third row, the last, the scalar subquery has two rows.
    let text = "UPDATE t SET w0 = (SELECT u.id FROM t u WHERE u.id < t.id AND t.id = 3)";
    match refused(&mut tx, text, &Params::new()) {
        Error::Evaluation { what, .. } => {
            assert_eq!(what, "a subquery of more than one row where a value stands")
        }
        err => panic!("{err:?}"),
    }
    let text = "DELETE FROM t WHERE k = (SELECT k FROM t u WHERE t.id = 3 AND u.id < 3)";
    assert!(matches!(
        refused(&mut tx, text, &Params::new()),
        Error::Evaluation { .. }
    ));
    // A quantified comparison whose correlated subquery fails at the last row
    // (`docs/sql-quantified-plan.md`, section 6): every row before it was decided.
    let text =
        "UPDATE t SET w0 = 1 WHERE id > ALL (SELECT 10 / (3 - t.id) FROM t u WHERE u.id = 1)";
    match refused(&mut tx, text, &Params::new()) {
        Error::Evaluation { what, .. } => assert_eq!(what, "division by zero"),
        err => panic!("{err:?}"),
    }
    let text = "DELETE FROM t WHERE id < ANY (SELECT (SELECT id FROM t) FROM t u WHERE t.id = 3)";
    assert!(matches!(
        refused(&mut tx, text, &Params::new()),
        Error::Evaluation { .. }
    ));
    tx.commit().unwrap();
}

/// A row subquery of an assignment to several columns that gives two rows at the last
/// row fails the gather, and nothing is written (`docs/sql-row-values-plan.md`, section
/// 6).
#[test]
fn a_row_subquery_that_fails_at_the_last_row_changes_nothing() {
    let (_c, _magoi, db) = setup_tables("sql_atomic_row_subquery");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let text =
        "UPDATE t SET (w0, w1) = (SELECT u.id, u.id FROM t u WHERE u.id < t.id AND t.id = 3)";
    match refused(&mut tx, text, &Params::new()) {
        Error::Evaluation { what, .. } => {
            assert_eq!(
                what,
                "a subquery of more than one row where a row value stands"
            )
        }
        err => panic!("{err:?}"),
    }
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
}

/// An arm of a compound that fails at the last row changes nothing
/// (`docs/sql-union-plan.md`, section 6): an `INSERT` from one, and an `UPDATE` through
/// one in its `WHERE`.
#[test]
fn a_compound_that_fails_at_its_last_row_changes_nothing() {
    let (_c, _magoi, db) = setup_tables("sql_atomic_union");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let text = "INSERT INTO t (id, k) SELECT id + 10, concat(k, 'x') FROM t \
        UNION ALL SELECT id + 20, concat(k, 'y') FROM t WHERE 1 / (3 - id) >= 0";
    match refused(&mut tx, text, &Params::new()) {
        Error::Evaluation { what, .. } => assert_eq!(what, "division by zero"),
        err => panic!("{err:?}"),
    }
    let text = "UPDATE t SET w0 = 1 WHERE id IN (SELECT id FROM t u WHERE u.id = 1 \
        UNION SELECT 10 / (3 - t.id) FROM t u WHERE u.id = 2)";
    match refused(&mut tx, text, &Params::new()) {
        Error::Evaluation { what, .. } => assert_eq!(what, "division by zero"),
        err => panic!("{err:?}"),
    }
    tx.commit().unwrap();
}
