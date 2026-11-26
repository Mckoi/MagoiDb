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

/// One `Prepared` aggregate query with two sets of values, in a key, an aggregate's
/// argument and a `HAVING`, bound in the order of the text.
#[test]
fn an_aggregate_query_with_two_sets_of_values() {
    let (_c, _magoi, db) = setup_tables("sql_params_aggregate");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE t (a INTEGER, b TEXT)",
        "INSERT INTO t VALUES (1, 'x'), (2, 'y'), (3, 'x'), (4, 'y')",
    ] {
        sql::execute(&mut tx, &sql::prepare(text).unwrap(), &Params::new()).unwrap();
    }
    let prepared =
        sql::prepare("SELECT a / ?, sum(a * ?) FROM t GROUP BY a / ? HAVING count(*) >= ?")
            .unwrap();
    let rows = |tx: &mut _, p: &Params| sql::execute(tx, &prepared, p).unwrap().rows().to_vec();
    let int = Value::Integer;
    let first = Params::positional([int(2), int(1), int(2), int(1)]);
    assert_eq!(
        rows(&mut tx, &first),
        vec![
            vec![int(0), int(1)],
            vec![int(1), int(5)],
            vec![int(2), int(4)]
        ]
    );
    let second = Params::positional([int(10), int(10), int(1), int(2)]);
    assert_eq!(rows(&mut tx, &second), Vec::<Vec<Value>>::new());
    let third = Params::positional([int(10), int(10), int(5), int(2)]);
    assert_eq!(rows(&mut tx, &third), vec![vec![int(0), int(100)]]);
}

/// One prepared join with two sets of values, a parameter in an `ON`
/// (`docs/sql-joins-plan.md`, section 5): numbered in the order of the text.
#[test]
fn a_join_with_two_sets_of_values() {
    let (_c, _magoi, db) = setup_tables("sql_params_join");
    let mut tx = db.begin().unwrap();
    super::joins::abc(&mut tx);
    let text = "SELECT a.id, b.id FROM a JOIN b ON b.a_id = a.id AND b.y > ? WHERE a.x < ? \
        ORDER BY b.id";
    let int = Value::Integer;
    let first = Params::positional([int(150), int(15)]);
    assert_eq!(query_with(&mut tx, text, &first), [[int(1), int(2)]]);
    let second = Params::positional([int(0), int(25)]);
    assert_eq!(
        query_with(&mut tx, text, &second),
        [[int(1), int(1)], [int(1), int(2)], [int(2), int(3)]]
    );
}
