//! Parameters (`docs/sql-expressions-plan.md`, section 10), what the script files of
//! `sqltests/params/` cannot hold: one `Prepared` run with two sets of values, and a
//! plan holding the values it was made with.

use super::support::{query_with, setup_tables};
use crate::model::tables::Value;
use crate::sql::{self, Error, ParameterError, Params};

#[test]
fn one_statement_with_two_sets_of_values() {
    let (_c, _magoi, db) = setup_tables("sql_params_two");
    let mut tx = db.begin().unwrap();
    sql::execute(
        &mut tx,
        &sql::prepare("CREATE TABLE t (a INTEGER, b TEXT)").unwrap(),
        &Params::new(),
    )
    .unwrap();
    let table = tx.table("t").unwrap().unwrap();
    for (a, b) in [(1, "x"), (2, "y"), (3, "x")] {
        tx.insert(&table, &[Value::Integer(a), Value::text(b)])
            .unwrap();
    }
    let prepared = sql::prepare("SELECT a FROM t WHERE b = :b AND a > ?").unwrap();
    let first = Params::positional([Value::Integer(0)]).named(":b", Value::text("x"));
    let second = Params::positional([Value::Integer(1)]).named(":b", Value::text("y"));
    let rows = |tx: &mut _, p: &Params| {
        let result = sql::execute(tx, &prepared, p).unwrap();
        result.rows().to_vec()
    };
    assert_eq!(
        rows(&mut tx, &first),
        [[Value::Integer(1)], [Value::Integer(3)]]
    );
    assert_eq!(rows(&mut tx, &second), [[Value::Integer(2)]]);
    // The plan holds the values it was made with.
    let plan = sql::create_plan(&tx, &prepared, &second).unwrap();
    let debug = format!("{plan:?}");
    assert!(debug.contains(r#"Const(Text("y"))"#), "{debug}");
    assert!(debug.contains("Const(Integer(1))"), "{debug}");
    // With a third set, one of the wrong type, and one short.
    let wrong = Params::positional([Value::text("1")]).named(":b", Value::text("y"));
    assert!(matches!(
        sql::execute(&mut tx, &prepared, &wrong),
        Err(Error::Type { .. })
    ));
    let short = Params::new().named(":b", Value::text("y"));
    match sql::execute(&mut tx, &prepared, &short) {
        Err(Error::Parameter {
            kind: ParameterError::NoValue,
            name,
            span: Some(span),
        }) => assert_eq!((name.as_str(), span.start), ("?1", 37)),
        other => panic!("{other:?}"),
    }
    // A value given as `Value::Null` is an untyped NULL.
    let nulls = Params::positional([Value::Null]).named(":b", Value::Null);
    assert!(query_with(&mut tx, "SELECT a FROM t WHERE b = :b OR a > ?", &nulls).is_empty());
}
