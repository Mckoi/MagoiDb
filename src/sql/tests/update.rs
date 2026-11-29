//! `UPDATE` (`docs/sql-writes-plan.md`, sections 8 and 12), what the script files of
//! `sqltests/writes/` cannot hold: the plan's `Debug` form with its access,
//! `create_plan` reading no row and editing nothing, versions and the log, large values
//! kept and replaced, a dropped and an added column, a table created in the
//! transaction, `BuildWithRows` both ways, and a tail (`docs/sql-order-limit-plan.md`,
//! section 12): its plan, its rows and `rows_changed`.

use super::support::{Sim, make_tables, model_err, query, run, setup_tables};
use crate::model::tables::{self, Column, Tx, Type, Value};
use crate::sql::{self, Params};

fn plan(tx: &Tx<Sim>, text: &str) -> String {
    let prepared = sql::prepare(text).unwrap();
    format!(
        "{:?}",
        sql::create_plan(tx, &prepared, &Params::new()).unwrap()
    )
}

/// `UPDATE t SET id = id + 1` runs by a scan, and with `WHERE id > 0` through the key's
/// index; the plan shows the access, each assignment's stored name and bound value.
#[test]
fn the_plan_of_an_update() {
    let (_c, _magoi, db) = setup_tables("sql_update_plan");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)").unwrap();
    run(&mut tx, "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')").unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    assert_eq!(
        plan(&tx, "UPDATE t SET ID = id + 1"),
        "Update { table: Table(\"t\"), access: Scan, filter: None, set: [(\"id\", Arithmetic \
         { op: Add, left: Column(0), right: Const(Integer(1)), span: Span { start: 18, end: \
         24 } })], order: [], window: None, estimate: NONE }"
    );
    assert_eq!(
        plan(&tx, "UPDATE t SET id = id + 1 WHERE id > 0"),
        "Update { table: Table(\"t\"), access: Index { index: \"t_pkey\", ranges: [Range { \
         from: Excluded([Integer(0)]), to: Unbounded }], ids: Any }, filter: None, set: \
         [(\"id\", Arithmetic { op: Add, left: Column(0), right: Const(Integer(1)), span: \
         Span { start: 18, end: 24 } })], order: [], window: None, estimate: NONE }"
    );
    assert_eq!(
        run(&mut tx, "UPDATE t SET id = id + 1")
            .unwrap()
            .rows_changed(),
        3
    );
    assert_eq!(
        run(&mut tx, "UPDATE t SET id = id + 1 WHERE id > 0")
            .unwrap()
            .rows_changed(),
        3
    );
    assert_eq!(
        query(&mut tx, "SELECT id, v FROM t"),
        [
            vec![Value::Integer(3), Value::text("a")],
            vec![Value::Integer(4), Value::text("b")],
            vec![Value::Integer(5), Value::text("c")],
        ]
    );
    tx.commit().unwrap();
}

/// `create_plan` reads no row and edits nothing: an `UPDATE` that fails on a row is
/// planned, and the transaction commits as its base.
#[test]
fn create_plan_reads_no_row_and_edits_nothing() {
    let (_c, _magoi, db) = setup_tables("sql_update_create_plan");
    make_tables(&db, &["t"]);
    let mut tx = db.begin().unwrap();
    run(&mut tx, "INSERT INTO t VALUES (0)").unwrap();
    tx.commit().unwrap();
    let tx = db.begin().unwrap();
    let prepared = sql::prepare("UPDATE t SET a = 1 / a").unwrap();
    sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
}

/// Each row the `WHERE` keeps is written, whether or not its values changed, and is in
/// the commit's log with the version it read; a row the `WHERE` drops is not written.
/// (That a row's version goes up once a transaction is the table model's, tested
/// there.)
#[test]
fn rows_written_and_the_log() {
    let (_c, _magoi, db) = setup_tables("sql_update_log");
    make_tables(&db, &["t"]);
    let mut tx = db.begin().unwrap();
    run(&mut tx, "INSERT INTO t VALUES (1), (2), (3)").unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    assert_eq!(
        run(&mut tx, "UPDATE t SET a = a WHERE a >= 2")
            .unwrap()
            .rows_changed(),
        2
    );
    run(&mut tx, "UPDATE t SET a = a + 10 WHERE a = 3").unwrap();
    let table = tx.table("t").unwrap().unwrap().id();
    let log = format!("{:?}", tx.entries());
    assert_eq!(
        log,
        format!(
            "[Table {{ table: {table} }}, Row {{ table: {table}, row: 2, seen: Some(1) }}, \
             Row {{ table: {table}, row: 3, seen: Some(1) }}]"
        )
    );
    tx.commit().unwrap();
}

/// A large value the statement does not assign stays where it is, read but not written
/// again; one it assigns is replaced, its record written.
#[test]
fn large_values_kept_and_replaced() {
    let (_c, _magoi, db) = setup_tables("sql_update_large");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (id INTEGER, a BLOB, b BLOB)").unwrap();
    let prepared = sql::prepare("INSERT INTO t VALUES (1, ?, ?)").unwrap();
    let params = Params::positional([Value::blob(vec![1; 600]), Value::blob(vec![2; 700])]);
    sql::execute(&mut tx, &prepared, &params).unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let prepared = sql::prepare("UPDATE t SET b = ?, id = id + 1").unwrap();
    let params = Params::positional([Value::blob(vec![3; 800])]);
    sql::execute(&mut tx, &prepared, &params).unwrap();
    let table = tx.table("t").unwrap().unwrap();
    let b = table.column_id("b").unwrap();
    let log = format!("{:?}", tx.entries());
    assert!(
        log.ends_with(&format!(
            "Large {{ table: {}, column: {b}, row: 1 }}]",
            table.id()
        )) && log.matches("Large").count() == 1,
        "{log}"
    );
    let head = tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    assert_eq!(
        query(&mut tx, "SELECT id, a, b FROM t"),
        [[
            Value::Integer(2),
            Value::blob(vec![1; 600]),
            Value::blob(vec![3; 800])
        ]]
    );
    let view = db.view_at(head.index).unwrap();
    assert_eq!(view.large(&table, 1, "b").unwrap().len(), 800);
}

/// A dropped column is no column an assignment names; an added one is, and reads its
/// fill value until it is assigned.
#[test]
fn a_dropped_and_an_added_column() {
    let (_c, _magoi, db) = setup_tables("sql_update_columns");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (a INTEGER, b TEXT, c INTEGER)").unwrap();
    run(&mut tx, "INSERT INTO t VALUES (1, 'x', 10), (2, 'y', 20)").unwrap();
    let table = tx.table("t").unwrap().unwrap();
    let table = tx.drop_column(&table, "b").unwrap();
    tx.add_column(&table, &Column::new("d", Type::Integer), &Value::Integer(7))
        .unwrap();
    super::support::assert_name(
        run(&mut tx, "UPDATE t SET b = 'z'"),
        crate::sql::NameError::NoColumn,
        "b",
        crate::sql::Span::new(13, 14),
    );
    run(&mut tx, "UPDATE t SET d = d + c WHERE a = 2").unwrap();
    assert_eq!(
        query(&mut tx, "SELECT * FROM t"),
        [
            [1, 10, 7].map(Value::Integer),
            [2, 20, 27].map(Value::Integer)
        ]
    );
    tx.commit().unwrap();
}

/// A table created in the transaction takes an `UPDATE` with no lease and no build
/// rule.
#[test]
fn a_table_created_in_the_transaction() {
    let (_c, _magoi, db) = setup_tables("sql_update_created");
    let mut tx = db.begin().unwrap();
    let base = tx.base();
    run(
        &mut tx,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
    )
    .unwrap();
    run(&mut tx, "INSERT INTO t VALUES (1, 1), (2, 2)").unwrap();
    run(&mut tx, "CREATE INDEX t_v ON t (v)").unwrap();
    run(&mut tx, "UPDATE t SET v = 3 - v, id = 3 - id").unwrap();
    assert_eq!(
        query(&mut tx, "SELECT id, v FROM t WHERE v = 1"),
        [[Value::Integer(1), Value::Integer(1)]]
    );
    assert_eq!(tx.commit().unwrap().index, base.index + 1);
}

/// A transaction that built an index on a table of its base updates no rows of it,
/// whatever its `WHERE` keeps; one that updated a row of it builds no index, but one
/// whose `UPDATE` kept no row does.
#[test]
fn build_with_rows_both_ways() {
    let (_c, _magoi, db) = setup_tables("sql_update_built");
    make_tables(&db, &["t"]);
    let mut tx = db.begin().unwrap();
    run(&mut tx, "INSERT INTO t VALUES (1)").unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE INDEX t_a ON t (a)").unwrap();
    for text in ["UPDATE t SET a = 2 WHERE FALSE", "UPDATE t SET a = 2"] {
        let err = model_err(run(&mut tx, text));
        assert!(
            matches!(&err, tables::Error::BuildWithRows(n) if n == "t"),
            "{err:?}"
        );
    }
    drop(tx);
    let mut tx = db.begin().unwrap();
    run(&mut tx, "UPDATE t SET a = 2 WHERE a = 99").unwrap();
    run(&mut tx, "CREATE INDEX t_a ON t (a)").unwrap();
    drop(tx);
    let mut tx = db.begin().unwrap();
    run(&mut tx, "UPDATE t SET a = 2").unwrap();
    let err = model_err(run(&mut tx, "CREATE INDEX t_a ON t (a)"));
    assert!(
        matches!(&err, tables::Error::BuildWithRows(n) if n == "t"),
        "{err:?}"
    );
}

/// A tail on an `UPDATE`: the keys and the window in the plan, the ids the access asks
/// for, the window's rows written and counted, and `LIMIT 0` writing nothing.
#[test]
fn an_update_with_a_tail() {
    let (_c, _magoi, db) = setup_tables("sql_update_tail");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)").unwrap();
    run(
        &mut tx,
        "INSERT INTO t VALUES (3, 'c'), (1, 'a'), (2, 'b'), (4, 'd')",
    )
    .unwrap();
    let debug = plan(
        &tx,
        "UPDATE t SET v = 'x' WHERE id > 0 ORDER BY id DESC LIMIT 2",
    );
    assert!(
        debug.contains("ids: InReverseOrder")
            && debug.ends_with(
                "order: [Key { value: Column(0), collation: None, descending: true }], \
                 window: Some(Window { offset: 0, count: 2 }), estimate: NONE }"
            ),
        "{debug}"
    );
    let debug = plan(&tx, "UPDATE t SET v = 'x' WHERE id > 0 LIMIT 2");
    assert!(
        debug.contains("ids: Sorted") && debug.contains("order: []"),
        "{debug}"
    );
    let changed = |tx: &mut Tx<Sim>, text: &str| run(tx, text).unwrap().rows_changed();
    assert_eq!(
        changed(
            &mut tx,
            "UPDATE t SET v = 'x' WHERE id > 0 ORDER BY id DESC LIMIT 2"
        ),
        2
    );
    // A LIMIT alone: the rows of lowest row id, the first inserted.
    assert_eq!(
        changed(
            &mut tx,
            "UPDATE t SET v = 'y' WHERE id > 0 LIMIT 1 OFFSET 1"
        ),
        1
    );
    assert_eq!(
        changed(&mut tx, "UPDATE t SET v = 'z' ORDER BY v LIMIT 0"),
        0
    );
    assert_eq!(
        changed(&mut tx, "UPDATE t SET v = 'z' ORDER BY v LIMIT 9 OFFSET 4"),
        0
    );
    let rows = query(&mut tx, "SELECT id, v FROM t ORDER BY id");
    let want = [(1, "y"), (2, "b"), (3, "x"), (4, "x")]
        .map(|(id, v)| vec![Value::Integer(id), Value::text(v)]);
    assert_eq!(rows, want);
}

/// An assignment to several columns (`docs/sql-row-values-plan.md`, section 11): one
/// entry of the plan's `set` for each column, in the order written, its value a row's
/// element or a column of a row subquery; `(a) = 1` is `a = 1`; the refusals, at the
/// value, and a column named twice, in one list or across assignments.
#[test]
fn an_assignment_to_several_columns() {
    let (_c, _magoi, db) = setup_tables("sql_update_several");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b TEXT, c INTEGER)",
    )
    .unwrap();
    run(
        &mut tx,
        "CREATE TABLE s (id INTEGER PRIMARY KEY, x INTEGER, y TEXT)",
    )
    .unwrap();
    run(
        &mut tx,
        "INSERT INTO t VALUES (1, 1, 'a', 10), (2, 2, 'b', 20)",
    )
    .unwrap();
    run(&mut tx, "INSERT INTO s VALUES (1, 100, 'x'), (2, 200, 'y')").unwrap();
    // The plan: `set` in the order written, as for the assignments written apart.
    let rows = plan(&tx, "UPDATE t SET (c, a) = (a + 1, 5), b = 'z'");
    let apart = plan(&tx, "UPDATE t SET c       = a + 1, a = 5, b = 'z'");
    assert_eq!(rows, apart);
    assert!(
        rows.contains("set: [(\"c\", Arithmetic") && rows.contains("(\"a\", Const(Integer(5)))"),
        "{rows}"
    );
    assert_eq!(
        plan(&tx, "UPDATE t SET (a) = 1"),
        plan(&tx, "UPDATE t SET  a  = 1")
    );
    // A row subquery: an element of its one subquery for each column.
    let shown = plan(
        &tx,
        "UPDATE t SET (a, b) = (SELECT x, y FROM s WHERE s.id = t.id)",
    );
    assert!(
        shown.contains("set: [(\"a\", Row(Element(RowColumn { subquery: Subquery {"),
        "{shown}"
    );
    assert_eq!(shown.matches("Row(Element").count(), 2, "{shown}");
    assert!(
        shown.contains("RowColumn { subquery: #0, column: 1 }"),
        "{shown}"
    );
    // They run: the values against the row as read, each column its own.
    let changed = |tx: &mut Tx<Sim>, text: &str| run(tx, text).unwrap().rows_changed();
    assert_eq!(
        changed(&mut tx, "UPDATE t SET (a, c) = (c, a) WHERE id = 1"),
        1
    );
    assert_eq!(
        changed(
            &mut tx,
            "UPDATE t SET (a, b) = (SELECT x, y FROM s WHERE s.id = t.id)"
        ),
        2
    );
    assert_eq!(
        query(&mut tx, "SELECT id, a, b, c FROM t ORDER BY id"),
        [
            vec![int(1), int(100), Value::text("x"), int(1)],
            vec![int(2), int(200), Value::text("y"), int(20)],
        ]
    );
    // No row: NULLs.
    assert_eq!(
        changed(
            &mut tx,
            "UPDATE t SET (a, b) = (SELECT x, y FROM s WHERE s.id = 9) WHERE id = 2"
        ),
        1
    );
    assert_eq!(
        query(&mut tx, "SELECT a, b FROM t WHERE id = 2"),
        [[Value::Null, Value::Null]]
    );
    // The refusals.
    let refused = |tx: &mut Tx<Sim>, text: &str| run(tx, text).unwrap_err();
    for (text, what, at) in [
        (
            "UPDATE t SET (a, c) = 1",
            "several columns assigned one value",
            "1",
        ),
        (
            "UPDATE t SET (a, c) = a + 1",
            "several columns assigned one value",
            "a + 1",
        ),
        (
            "UPDATE t SET (a, c) = (1, 2, 3)",
            "columns assigned a row value of a different length",
            "(1, 2, 3)",
        ),
        (
            "UPDATE t SET (a, c) = (SELECT x FROM s)",
            "columns assigned a subquery of a different number of columns",
            "(SELECT x FROM s)",
        ),
        (
            "UPDATE t SET a = (1, 2)",
            "a row value where one value stands",
            "(1, 2)",
        ),
        (
            "UPDATE t SET (a, c) = ((1, 2), 3)",
            "a row value where one value stands",
            "(1, 2)",
        ),
    ] {
        match refused(&mut tx, text) {
            sql::Error::Invalid { what: w, span } => {
                let start = text.find(at).unwrap();
                assert_eq!(
                    (w, span),
                    (what, sql::Span::new(start, start + at.len())),
                    "{text}"
                );
            }
            err => panic!("{text}: {err:?}"),
        }
    }
    // A column named twice, in one list and across assignments, at the second.
    for text in [
        "UPDATE t SET (a, A) = (1, 2)",
        "UPDATE t SET a = 1, (c, A) = (2, 3)",
        "UPDATE t SET (c, a) = (2, 3), A = 1",
    ] {
        match refused(&mut tx, text) {
            sql::Error::Name { kind, name, span } => {
                let start = text.rfind('A').unwrap();
                assert_eq!(
                    (kind, name.as_str(), span),
                    (
                        sql::NameError::DuplicateColumn,
                        "A",
                        sql::Span::new(start, start + 1)
                    ),
                    "{text}"
                );
            }
            err => panic!("{text}: {err:?}"),
        }
    }
    // A value of the wrong type: at its element, or at the subquery.
    for (text, at) in [
        ("UPDATE t SET (a, b) = (1, 2)", "2"),
        (
            "UPDATE t SET (a, b) = (SELECT y, x FROM s)",
            "(SELECT y, x FROM s)",
        ),
    ] {
        match refused(&mut tx, text) {
            sql::Error::Type { what, span, .. } => {
                let start = text.rfind(at).unwrap();
                assert_eq!(
                    span,
                    sql::Span::new(start, start + at.len()),
                    "{text}: {what}"
                );
            }
            err => panic!("{text}: {err:?}"),
        }
    }
    // A subquery of two rows, at the subquery, when a row reaches it.
    let text = "UPDATE t SET (a, b) = (SELECT x, y FROM s)";
    match refused(&mut tx, text) {
        sql::Error::Evaluation { what, span } => assert_eq!(
            (what, span),
            (
                "a subquery of more than one row where a row value stands",
                sql::Span::new(22, text.len())
            )
        ),
        err => panic!("{err:?}"),
    }
}

/// A correlated row subquery of an assignment to several columns is run once for each row
/// of the target, however many columns it gives (`docs/sql-row-values-plan.md`, section
/// 6), by the runs counted: this plan's way, not a rule of the results.
#[test]
fn a_row_subquery_is_run_once_a_row() {
    let (_c, _magoi, db) = setup_tables("sql_update_several_runs");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER)",
    )
    .unwrap();
    run(
        &mut tx,
        "CREATE TABLE s (id INTEGER PRIMARY KEY, x INTEGER, y INTEGER)",
    )
    .unwrap();
    run(
        &mut tx,
        "INSERT INTO t VALUES (1, 0, 0), (2, 0, 0), (3, 0, 0), (4, 0, 0)",
    )
    .unwrap();
    run(
        &mut tx,
        "INSERT INTO s VALUES (1, 10, 11), (2, 20, 21), (3, 30, 31)",
    )
    .unwrap();
    crate::sql::exec::note::runs();
    let text = "UPDATE t SET (a, b) = (SELECT x, y FROM s WHERE s.id = t.id)";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 4);
    assert_eq!(crate::sql::exec::note::runs(), 4);
    assert_eq!(
        query(&mut tx, "SELECT a, b FROM t ORDER BY id"),
        [
            [int(10), int(11)],
            [int(20), int(21)],
            [int(30), int(31)],
            [Value::Null, Value::Null]
        ]
    );
    // Uncorrelated: once a statement.
    let text = "UPDATE t SET (b, a) = (SELECT x, y FROM s WHERE id = 1)";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 4);
    assert_eq!(crate::sql::exec::note::runs(), 1);
}

fn int(i: i64) -> Value {
    Value::Integer(i)
}
