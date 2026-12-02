//! `DELETE` (`docs/sql-writes-plan.md`, sections 9 and 12), what the script files of
//! `sqltests/writes/` cannot hold: the plan's `Debug` form with its access, the rows
//! read through an index by id and by a walk, `create_plan` reading no row, large
//! values, `BuildWithRows` whatever the rows, a dropped and an added column, a table
//! created in the transaction, and parameters in the order of the text.

use super::support::{Sim, make_tables, model_err, query, run, setup_tables};
use crate::model::tables::{self, Column, Tx, Type, Value};
use crate::sql::exec::run_with;
use crate::sql::{self, Params};

fn ids(tx: &Tx<Sim>, name: &str) -> Vec<u64> {
    let table = tx.table(name).unwrap().unwrap();
    tx.rows(&table, 0).unwrap().map(|r| r.unwrap().0).collect()
}

/// A `DELETE` reads through an index exactly where the same `WHERE` in a query does,
/// and its plan shows the access; with no `WHERE` it is a scan.
#[test]
fn the_plan_of_a_delete() {
    let (_c, _magoi, db) = setup_tables("sql_delete_plan");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)").unwrap();
    let plan = |tx: &Tx<Sim>, text: &str| {
        let prepared = sql::prepare(text).unwrap();
        format!(
            "{:?}",
            sql::create_plan(tx, &prepared, &Params::new()).unwrap()
        )
    };
    assert_eq!(
        plan(&tx, "DELETE FROM t WHERE id = 5"),
        "Delete { table: Table(\"t\"), access: Index { index: \"t_pkey\", ranges: [Range { \
         from: Included([Integer(5)]), to: Included([Integer(5)]) }], ids: Any }, filter: \
         None, order: [], window: None, estimate: NONE }"
    );
    assert_eq!(
        plan(&tx, "DELETE FROM t"),
        "Delete { table: Table(\"t\"), access: Scan, filter: None, order: [], window: None, \
         estimate: NONE }"
    );
    let debug = plan(&tx, "DELETE FROM t WHERE id > 2 AND v = 'x'");
    assert!(
        debug.starts_with("Delete { table: Table(\"t\"), access: Index { index: \"t_pkey\"")
            && debug.contains("filter: Some(Compare { op: Eq, left: Column(1)"),
        "{debug}"
    );
    assert_eq!(
        plan(&tx, "DELETE FROM t WHERE v = 'x'"),
        "Delete { table: Table(\"t\"), access: Scan, filter: Some(Compare { op: Eq, left: \
         Column(1), right: Const(Text(\"x\")), by: Index(Some(\"binary\")), span: Span { \
         start: 20, end: 27 } }), order: [], window: None, estimate: NONE }"
    );
}

/// The rows an index gives are deleted whether they are read each by its id or by a
/// walk; `create_plan` reads no row and edits nothing.
#[test]
fn through_an_index_by_id_and_by_a_walk() {
    let (_c, _magoi, db) = setup_tables("sql_delete_reads");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
    )
    .unwrap();
    let values: Vec<String> = (1..=40).map(|i| format!("({i}, {})", i % 4)).collect();
    run(
        &mut tx,
        &format!("INSERT INTO t VALUES {}", values.join(", ")),
    )
    .unwrap();
    tx.commit().unwrap();
    for factor in [0, u64::MAX] {
        let mut tx = db.begin().unwrap();
        let prepared =
            sql::prepare("DELETE FROM t WHERE id IN (3, 30, 7) OR id BETWEEN 11 AND 13").unwrap();
        let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
        // An `OR` whose arms an index takes each: read through two parts
        // (`docs/sql-new-reads-plan.md`, section 11), their ids joined.
        assert!(format!("{plan:?}").contains("access: Merged("), "{plan:?}");
        assert_eq!(run_with(&mut tx, plan, factor).unwrap().rows_changed(), 6);
        let prepared = sql::prepare("DELETE FROM t WHERE id IN (20, 2, 21) AND v > 0").unwrap();
        let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
        assert!(
            format!("{plan:?}").contains("index: \"t_pkey\""),
            "{plan:?}"
        );
        assert_eq!(run_with(&mut tx, plan, factor).unwrap().rows_changed(), 2);
        let left = ids(&tx, "t");
        assert_eq!(left.len(), 32);
        for gone in [2, 3, 7, 11, 12, 13, 21, 30] {
            assert!(!left.contains(&gone), "{gone} with factor {factor}");
        }
        assert!(left.contains(&20));
    }
    let tx = db.begin().unwrap();
    let prepared = sql::prepare("DELETE FROM t WHERE 1 / (id - 1) > 0").unwrap();
    sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
}

/// A row with large values goes with its large values' records.
#[test]
fn large_values_go_with_their_rows() {
    let (_c, _magoi, db) = setup_tables("sql_delete_large");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (id INTEGER, b BLOB)").unwrap();
    let prepared = sql::prepare("INSERT INTO t VALUES (1, ?), (2, ?)").unwrap();
    let params = Params::positional([Value::blob(vec![1; 700]), Value::blob(vec![2; 900])]);
    sql::execute(&mut tx, &prepared, &params).unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    assert_eq!(
        run(&mut tx, "DELETE FROM t WHERE id = 1")
            .unwrap()
            .rows_changed(),
        1
    );
    let head = tx.commit().unwrap();
    let view = db.view_at(head.index).unwrap();
    let t = view.table("t").unwrap().unwrap();
    assert_eq!(view.large(&t, 1, "b").unwrap().len(), 0);
    assert_eq!(view.large(&t, 2, "b").unwrap().len(), 900);
    let mut tx = db.begin().unwrap();
    assert_eq!(query(&mut tx, "SELECT id FROM t"), [[Value::Integer(2)]]);
}

/// A transaction that built an index on a table of its base deletes no rows of it,
/// whatever its `WHERE` keeps, a row or none: the batch call is made with no rows too.
#[test]
fn build_with_rows_whatever_the_rows() {
    let (_c, _magoi, db) = setup_tables("sql_delete_built");
    make_tables(&db, &["t"]);
    let mut tx = db.begin().unwrap();
    run(&mut tx, "INSERT INTO t VALUES (1)").unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE INDEX t_a ON t (a)").unwrap();
    // `LIMIT 0` reads nothing, and still makes its empty batch call.
    for text in [
        "DELETE FROM t WHERE FALSE",
        "DELETE FROM t",
        "DELETE FROM t LIMIT 0",
        "UPDATE t SET a = 2 ORDER BY a LIMIT 0",
    ] {
        let err = model_err(run(&mut tx, text));
        assert!(
            matches!(&err, tables::Error::BuildWithRows(n) if n == "t"),
            "{err:?}"
        );
    }
    tx.commit().unwrap();
    // A `DELETE` that kept no row touched none, so an index can be built after it.
    let mut tx = db.begin().unwrap();
    run(&mut tx, "DELETE FROM t WHERE a = 99").unwrap();
    run(&mut tx, "CREATE INDEX t_b ON t (a)").unwrap();
    assert_eq!(query(&mut tx, "SELECT a FROM t"), [[Value::Integer(1)]]);
    tx.commit().unwrap();
}

/// A dropped column is no column a `WHERE` names, and an added one is, reading its fill
/// value; a table created in the transaction takes a `DELETE`; and parameters are
/// numbered in the order of the text.
#[test]
fn columns_a_created_table_and_parameters() {
    let (_c, _magoi, db) = setup_tables("sql_delete_columns");
    let mut tx = db.begin().unwrap();
    let base = tx.base();
    run(&mut tx, "CREATE TABLE t (a INTEGER, b TEXT, c INTEGER)").unwrap();
    run(
        &mut tx,
        "INSERT INTO t VALUES (1, 'x', 10), (2, 'y', 20), (3, 'z', 30)",
    )
    .unwrap();
    let table = tx.table("t").unwrap().unwrap();
    let table = tx.drop_column(&table, "b").unwrap();
    tx.add_column(&table, &Column::new("d", Type::Integer), &Value::Integer(7))
        .unwrap();
    run(&mut tx, "INSERT INTO t VALUES (4, 40, 8)").unwrap();
    super::support::assert_name(
        run(&mut tx, "DELETE FROM t WHERE b = 'x'"),
        crate::sql::NameError::NoColumn,
        "b",
        crate::sql::Span::new(20, 21),
    );
    assert_eq!(
        run(&mut tx, "DELETE FROM t WHERE d = 8")
            .unwrap()
            .rows_changed(),
        1
    );
    let prepared = sql::prepare("DELETE FROM t WHERE a = ? OR c = ?2 OR d = ?").unwrap();
    let params = Params::positional([Value::Integer(1), Value::Integer(30), Value::Integer(99)]);
    assert_eq!(
        sql::execute(&mut tx, &prepared, &params)
            .unwrap()
            .rows_changed(),
        2
    );
    assert_eq!(
        query(&mut tx, "SELECT * FROM t"),
        [[2, 20, 7].map(Value::Integer)]
    );
    // The table was created in this transaction: no lease, so the commit lands on the
    // head it began from.
    assert_eq!(tx.commit().unwrap().index, base.index + 1);
}

/// A tail on a `DELETE`: an index picked for the order alone, read whole; the window's
/// rows deleted and counted; a LIMIT alone through an index taking the rows of lowest
/// row id, by id and by a walk.
#[test]
fn a_delete_with_a_tail() {
    let (_c, _magoi, db) = setup_tables("sql_delete_tail");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)").unwrap();
    let values: Vec<String> = (1..=20).rev().map(|i| format!("({i}, 'v{i}')")).collect();
    run(
        &mut tx,
        &format!("INSERT INTO t VALUES {}", values.join(", ")),
    )
    .unwrap();
    tx.commit().unwrap();
    let prepared = sql::prepare("DELETE FROM t ORDER BY id LIMIT 2").unwrap();
    let tx = db.begin().unwrap();
    let debug = format!(
        "{:?}",
        sql::create_plan(&tx, &prepared, &Params::new()).unwrap()
    );
    assert!(
        debug.contains(
            "access: Index { index: \"t_pkey\", ranges: [Range { from: Unbounded, to: \
             Unbounded }], ids: InIndexOrder }"
        ),
        "{debug}"
    );
    drop(tx);
    let id =
        |rows: Vec<Vec<Value>>| -> Vec<Value> { rows.into_iter().map(|r| r[0].clone()).collect() };
    for factor in [0, u64::MAX] {
        let mut tx = db.begin().unwrap();
        let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
        assert_eq!(run_with(&mut tx, plan, factor).unwrap().rows_changed(), 2);
        let text = sql::prepare("DELETE FROM t WHERE id > 10 LIMIT 3").unwrap();
        let plan = sql::create_plan(&tx, &text, &Params::new()).unwrap();
        assert_eq!(run_with(&mut tx, plan, factor).unwrap().rows_changed(), 3);
        // Inserted from 20 down: the rows of lowest row id over 10 are 20, 19 and 18.
        let left = id(query(&mut tx, "SELECT id FROM t ORDER BY id"));
        let want: Vec<Value> = (3..=17).map(Value::Integer).collect();
        assert_eq!(left, want, "{factor}");
    }
}
