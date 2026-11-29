//! Queries (`docs/sql-expressions-plan.md`, sections 2, 3, 11 and 12), what the script
//! files of `sqltests/select/` cannot hold: columns made through the Rust API that
//! differ only in case, a dropped column and an added one, large values, the plan's
//! `Debug` form, and `create_plan` reading no row and editing nothing.

use super::support::{assert_name, at, make_tables, query, run, setup_tables};
use crate::model::tables::{Column, Index, TableDef, Type, Value};
use crate::sql::{self, Error, NameError, Params, Span};

/// Columns that differ only in ASCII case, which only the Rust API can make: a name
/// spelled exactly as one is that one, and an unquoted name matching several and none
/// exactly is `Ambiguous`.
#[test]
fn columns_that_differ_only_in_case() {
    let (_c, _magoi, db) = setup_tables("sql_select_case");
    let mut tx = db.begin().unwrap();
    let columns = [
        Column::new("ab", Type::Integer),
        Column::new("aB", Type::Integer),
        Column::new("AB", Type::Integer),
    ];
    let table = tx
        .create_table(&TableDef {
            name: "t",
            columns: &columns,
            indexes: &[] as &[Index],
        })
        .unwrap();
    tx.insert(&table, &[1, 2, 3].map(Value::Integer)).unwrap();
    assert_eq!(
        query(&mut tx, "SELECT AB, ab, aB FROM t"),
        [[3, 1, 2].map(Value::Integer)]
    );
    assert_eq!(
        query(&mut tx, r#"SELECT "aB" FROM t"#),
        [[Value::Integer(2)]]
    );
    let text = "SELECT Ab FROM t";
    assert_name(
        run(&mut tx, text),
        NameError::Ambiguous,
        "Ab",
        at(text, "Ab"),
    );
    let text = "SELECT a FROM t WHERE Ab = 1";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "a",
        Span::new(7, 8),
    );
    let text = r#"SELECT "Ab" FROM t"#;
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "Ab",
        at(text, r#""Ab""#),
    );
    let result = sql::execute(
        &mut tx,
        &sql::prepare("SELECT ab AS x, AB FROM t").unwrap(),
        &Params::new(),
    )
    .unwrap();
    assert_eq!(result.columns(), ["x", "AB"]);
}

/// A dropped column is gone from `*` and from the names, and an added one reads its
/// fill value in the rows written before it.
#[test]
fn a_dropped_column_and_an_added_one() {
    let (_c, _magoi, db) = setup_tables("sql_select_alter");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (a INTEGER, b TEXT, c INTEGER)").unwrap();
    let table = tx.table("t").unwrap().unwrap();
    tx.insert(
        &table,
        &[Value::Integer(1), Value::text("x"), Value::Integer(10)],
    )
    .unwrap();
    tx.insert(
        &table,
        &[Value::Integer(2), Value::text("y"), Value::Integer(20)],
    )
    .unwrap();
    let table = tx.drop_column(&table, "b").unwrap();
    let table = tx
        .add_column(&table, &Column::new("d", Type::Integer), &Value::Integer(7))
        .unwrap();
    tx.insert(&table, &[3, 30, 8].map(Value::Integer)).unwrap();
    let prepared = sql::prepare("SELECT * FROM t").unwrap();
    let result = sql::execute(&mut tx, &prepared, &Params::new()).unwrap();
    assert_eq!(result.columns(), ["a", "c", "d"]);
    assert_eq!(result.types(), [Some(Type::Integer); 3]);
    let rows = [[1, 10, 7], [2, 20, 7], [3, 30, 8]].map(|r| r.map(Value::Integer));
    assert_eq!(result.rows(), rows);
    assert_eq!(
        query(&mut tx, "SELECT a FROM t WHERE d = 7"),
        [[Value::Integer(1)], [Value::Integer(2)]]
    );
    let text = "SELECT b FROM t";
    assert_name(run(&mut tx, text), NameError::NoColumn, "b", at(text, "b"));
    tx.commit().unwrap();
}

/// A large value is read whole, compared and given back, through a query.
#[test]
fn large_values() {
    let (_c, _magoi, db) = setup_tables("sql_select_large");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (a INTEGER, s TEXT, x BLOB)").unwrap();
    let table = tx.table("t").unwrap().unwrap();
    let long = "z".repeat(2000);
    let bytes: Vec<u8> = (0..3000).map(|i| (i % 251) as u8).collect();
    tx.insert(
        &table,
        &[
            Value::Integer(1),
            Value::text(long.as_str()),
            Value::blob(bytes.as_slice()),
        ],
    )
    .unwrap();
    tx.insert(
        &table,
        &[Value::Integer(2), Value::text("short"), Value::Null],
    )
    .unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    assert_eq!(
        query(&mut tx, "SELECT s, x FROM t WHERE a = 1"),
        [[Value::text(long.as_str()), Value::blob(bytes.as_slice())]]
    );
    let text = format!("SELECT a FROM t WHERE s = '{long}'");
    assert_eq!(query(&mut tx, &text), [[Value::Integer(1)]]);
    assert_eq!(
        query(&mut tx, "SELECT a FROM t WHERE s > 'y'"),
        [[Value::Integer(1)]]
    );
}

/// The plan's `Debug` form shows the source, the access, the filter and the outputs,
/// with each name and type settled and each parameter its value; constants are folded.
#[test]
fn the_plans_debug_form() {
    let (_c, _magoi, db) = setup_tables("sql_select_debug");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (a INTEGER, b INTEGER)").unwrap();
    let prepared = sql::prepare("SELECT a, b + 1 FROM t WHERE a = ? AND 2 * 3 > b").unwrap();
    let params = Params::positional([Value::Integer(5)]);
    let plan = sql::create_plan(&tx, &prepared, &params).unwrap();
    let want = "Query { source: Table(\"t\"), access: Scan, filter: Some(Logical { op: And, operands: [\
        Compare { op: Eq, left: Column(0), right: Const(Integer(5)), by: Index(None), \
        span: Span { start: 29, end: 34 } }, \
        Compare { op: Gt, left: Const(Integer(6)), right: Column(1), by: Index(None), \
        span: Span { start: 39, end: 48 } }] }), \
        output: [Output { name: \"a\", ty: Some(Integer), value: Column(0) }, \
        Output { name: \"b + 1\", ty: Some(Integer), value: Arithmetic { op: Add, \
        left: Column(1), right: Const(Integer(1)), span: Span { start: 10, end: 15 } } }], \
        order: [], window: None, group: None, distinct: None, estimate: NONE }";
    assert_eq!(format!("{plan:?}"), want);
    assert!(format!("{plan:#?}").contains("source: Table(\n        \"t\",\n    ),"));
    let prepared =
        sql::prepare("SELECT * FROM system.tables WHERE name = 'x' COLLATE nocase").unwrap();
    let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
    let debug = format!("{plan:?}");
    assert!(
        debug.starts_with("Query { source: System(\"tables\"), access: Scan, "),
        "{debug}"
    );
    assert!(debug.contains(r#"by: Index(Some("nocase"))"#), "{debug}");
    // A table with a key: the index, its ranges, and the filter left, none here.
    run(&mut tx, "CREATE TABLE k (id INTEGER PRIMARY KEY, v TEXT)").unwrap();
    let prepared = sql::prepare("SELECT * FROM k WHERE id = 5").unwrap();
    let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
    let want = "Query { source: Table(\"k\"), access: Index { index: \"k_pkey\", ranges: [\
        Range { from: Included([Integer(5)]), to: Included([Integer(5)]) }], ids: Any }, \
        filter: None, output: [Output { name: \"id\", ty: Some(Integer), value: Column(0) }, \
        Output { name: \"v\", ty: Some(Text), value: Column(1) }], order: [], window: None, group: None, distinct: None, estimate: NONE }";
    assert_eq!(format!("{plan:?}"), want);
    assert_eq!(
        Span::new(39, 48),
        at(
            "SELECT a, b + 1 FROM t WHERE a = ? AND 2 * 3 > b",
            "2 * 3 > b"
        )
    );
}

/// `create_plan` reads no row and edits nothing: a query that fails on a row is
/// planned, and the transaction commits as one that changed nothing; `execute` then
/// fails on the row.
#[test]
fn create_plan_reads_no_row_and_edits_nothing() {
    let (_c, _magoi, db) = setup_tables("sql_select_plan");
    make_tables(&db, &["t"]);
    let mut tx = db.begin().unwrap();
    let table = tx.table("t").unwrap().unwrap();
    tx.insert(&table, &[Value::Integer(0)]).unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let prepared = sql::prepare("SELECT 1 / a FROM t WHERE a = 0").unwrap();
    sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
    match sql::execute(&mut tx, &prepared, &Params::new()) {
        Err(Error::Evaluation { what, span }) => {
            assert_eq!((what, span), ("division by zero", Span::new(7, 12)))
        }
        other => panic!("{other:?}"),
    }
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
}
