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
    // Under `EXPLAIN` the statement takes its values, and its text shows them
    // (`docs/sql-explain-plan.md`, assumption 11); one short is refused as without it.
    let explained = sql::prepare("EXPLAIN SELECT a FROM t WHERE b = :b AND a > ?").unwrap();
    let lines: Vec<Value> = (sql::execute(&mut tx, &explained, &second).unwrap().rows())
        .iter()
        .map(|row| row[0].clone())
        .collect();
    assert_eq!(
        lines,
        [
            Value::text("scan t"),
            Value::text("  filter: b COLLATE binary = 'y' AND a > 1"),
            Value::text("output: a INTEGER = a"),
        ]
    );
    match sql::execute(&mut tx, &explained, &short) {
        Err(Error::Parameter {
            kind: ParameterError::NoValue,
            name,
            span: Some(span),
        }) => assert_eq!((name.as_str(), span.start), ("?1", 45)),
        other => panic!("{other:?}"),
    }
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

/// A parameter in an aliased item named in the `WHERE` is bound once, where the item
/// is (`docs/sql-subqueries-plan.md`, section 5): the second `?` is 2, and both are used.
#[test]
fn a_parameter_in_an_alias_named_in_the_where() {
    let (_c, _magoi, db) = setup_tables("sql_params_alias_where");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER)",
        "INSERT INTO a VALUES (1, 10), (2, 20), (3, 30)",
    ] {
        sql::execute(&mut tx, &sql::prepare(text).unwrap(), &Params::new()).unwrap();
    }
    let params = Params::positional([Value::Integer(5), Value::Integer(20)]);
    let rows = query_with(
        &mut tx,
        "SELECT x + ? AS k FROM a WHERE k > ? ORDER BY k",
        &params,
    );
    assert_eq!(rows, [[Value::Integer(25)], [Value::Integer(35)]]);
}

/// A parameter in a subquery of each kind, one `Prepared` with two sets of values
/// (`docs/sql-subqueries-plan.md`, section 3): each bound once, when the subquery is
/// planned, numbered by where it stands in the text.
#[test]
fn parameters_in_subqueries() {
    let (_c, _magoi, db) = setup_tables("sql_params_subqueries");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER)",
        "CREATE TABLE b (id INTEGER PRIMARY KEY, a_id INTEGER, y INTEGER)",
        "INSERT INTO a VALUES (1, 10), (2, 20), (3, 30)",
        "INSERT INTO b VALUES (1, 1, 100), (2, 1, 200), (3, 2, 300)",
    ] {
        sql::execute(&mut tx, &sql::prepare(text).unwrap(), &Params::new()).unwrap();
    }
    let prepared = sql::prepare(
        "SELECT id, (SELECT max(y) FROM b WHERE y < ?) FROM a             WHERE id IN (SELECT a_id FROM b WHERE y > ?)             AND EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id AND y <> :n) ORDER BY id",
    )
    .unwrap();
    let rows = |tx: &mut _, p: &Params| sql::execute(tx, &prepared, p).unwrap().rows().to_vec();
    let int = Value::Integer;
    let first = Params::positional([int(250), int(150)]).named(":n", int(0));
    assert_eq!(
        rows(&mut tx, &first),
        [[int(1), int(200)], [int(2), int(200)]]
    );
    let second = Params::positional([int(150), int(250)]).named(":n", int(300));
    assert_eq!(rows(&mut tx, &second), Vec::<Vec<Value>>::new());
    let third = Params::positional([int(1000), int(0)]).named(":n", int(300));
    assert_eq!(rows(&mut tx, &third), [[int(1), int(300)]]);
}

/// A parameter in a quantified comparison's operand and in its subquery
/// (`docs/sql-quantified-plan.md`, section 2), numbered by the text, each bound once.
#[test]
fn parameters_in_a_quantified_comparison() {
    let (_c, _magoi, db) = setup_tables("sql_params_quantified");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER)",
        "CREATE TABLE b (id INTEGER PRIMARY KEY, a_id INTEGER, y INTEGER)",
        "INSERT INTO a VALUES (1, 10), (2, 20), (3, 30)",
        "INSERT INTO b VALUES (1, 1, 100), (2, 1, 200), (3, 2, 300)",
    ] {
        sql::execute(&mut tx, &sql::prepare(text).unwrap(), &Params::new()).unwrap();
    }
    let prepared = sql::prepare(
        "SELECT id FROM a WHERE x * ? > ALL (SELECT y FROM b WHERE y < ?) AND ?3 <= ANY (SELECT y FROM b WHERE b.a_id = a.id) ORDER BY id",
    )
    .unwrap();
    let rows = |tx: &mut _, p: &Params| sql::execute(tx, &prepared, p).unwrap().rows().to_vec();
    let int = Value::Integer;
    // `x * 15 > ALL` of 100 and 200: 20 and 30; with a `b` above 150: 1 and 2.
    let first = Params::positional([int(15), int(250), int(150)]);
    assert_eq!(rows(&mut tx, &first), [[int(2)]]);
    // `x * 5 > ALL` of nothing: every row; with a `b` above 250: 2.
    let second = Params::positional([int(5), int(0), int(250)]);
    assert_eq!(rows(&mut tx, &second), [[int(2)]]);
    let third = Params::positional([int(5), int(0), int(0)]);
    assert_eq!(rows(&mut tx, &third), [[int(1)], [int(2)]]);
    // A bare `?` after the subquery's takes the number after it, by the text: here 3.
    let prepared = sql::prepare(
        "SELECT id FROM a WHERE ? < ALL (SELECT y FROM b WHERE y > ?) AND x = ? ORDER BY id",
    )
    .unwrap();
    let params = Params::positional([int(150), int(250), int(10)]);
    assert_eq!(
        sql::execute(&mut tx, &prepared, &params).unwrap().rows(),
        [[int(1)]]
    );
}

/// A parameter in a row's elements, on each side, in a list's rows and in a `BETWEEN`'s
/// bounds (`docs/sql-row-values-plan.md`, section 2), numbered by the text, each bound
/// once, a row `BETWEEN`'s operand among them.
#[test]
fn parameters_in_rows() {
    let (_c, _magoi, db) = setup_tables("sql_params_rows");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER, y INTEGER)",
        "INSERT INTO a VALUES (1, 10, 1), (2, 10, 2), (3, 20, 1)",
    ] {
        sql::execute(&mut tx, &sql::prepare(text).unwrap(), &Params::new()).unwrap();
    }
    let int = Value::Integer;
    let rows = |tx: &mut _, text: &str, p: &Params| {
        let prepared = sql::prepare(text).unwrap();
        sql::execute(tx, &prepared, p).unwrap().rows().to_vec()
    };
    let text = "SELECT id FROM a WHERE (x, y) > (?, ?) ORDER BY id";
    assert_eq!(
        rows(&mut tx, text, &Params::positional([int(10), int(1)])),
        [[int(2)], [int(3)]]
    );
    let text = "SELECT id FROM a WHERE (?, ?2) = (x, y) ORDER BY id";
    assert_eq!(
        rows(&mut tx, text, &Params::positional([int(20), int(1)])),
        [[int(3)]]
    );
    let text = "SELECT id FROM a WHERE (x, y) IN ((?, 1), (:x, ?)) ORDER BY id";
    let params = Params::positional([int(20), int(2)]).named(":x", int(10));
    assert_eq!(rows(&mut tx, text, &params), [[int(2)], [int(3)]]);
    // The operand of a row `BETWEEN` is bound once: `?` there is 1, and the bounds take
    // 2 to 5.
    let text = "SELECT id FROM a WHERE (x, y + ?) BETWEEN (?, ?) AND (?, ?) ORDER BY id";
    let params = Params::positional([int(0), int(10), int(2), int(20), int(0)]);
    assert_eq!(rows(&mut tx, text, &params), [[int(2)]]);
    let params = Params::positional([int(1), int(10), int(2), int(20), int(0)]);
    assert_eq!(rows(&mut tx, text, &params), [[int(1)], [int(2)]]);
    // Numbered by the text, not in the order bound: the select item's row is bound after
    // the subquery in `FROM` written after it, and its bare `?`s are 1 and 2 all the same.
    let text = "SELECT s.x FROM a, (SELECT ? AS x FROM a WHERE id = 1) s WHERE (a.x, a.y) = (?, ?) ORDER BY a.id";
    let params = Params::positional([int(7), int(10), int(2)]);
    assert_eq!(rows(&mut tx, text, &params), [[int(7)]]);
    let text = "SELECT (?, ?) < (s.x, 1) FROM (SELECT ? AS x FROM a WHERE id = 1) s";
    let params = Params::positional([int(1), int(2), int(3)]);
    assert_eq!(rows(&mut tx, text, &params), [[Value::Boolean(true)]]);
    // In row subqueries and an assignment to several columns, numbered by the text: any
    // other numbering finds no row.
    let text = "SELECT id FROM a WHERE (x, y) = (SELECT ?, ? FROM a WHERE id = ?)";
    let params = Params::positional([int(10), int(2), int(1)]);
    assert_eq!(rows(&mut tx, text, &params), [[int(2)]]);
    let text = "SELECT id FROM a WHERE (x, ?) IN (SELECT x, ? + 1 FROM a WHERE id = ?) ORDER BY id";
    let params = Params::positional([int(8), int(7), int(2)]);
    assert_eq!(rows(&mut tx, text, &params), [[int(1)], [int(2)]]);
    let text = "UPDATE a SET (x, y) = (?, ?) WHERE id = ?";
    let params = Params::positional([int(30), int(5), int(3)]);
    let prepared = sql::prepare(text).unwrap();
    let changed = sql::execute(&mut tx, &prepared, &params)
        .unwrap()
        .rows_changed();
    assert_eq!(changed, 1);
    let text = "SELECT x, y FROM a WHERE id = 3";
    assert_eq!(rows(&mut tx, text, &Params::new()), [[int(30), int(5)]]);
    let text = "UPDATE a SET (x, y) = (SELECT ?, y FROM a WHERE id = ?) WHERE id = ?";
    let params = Params::positional([int(40), int(1), int(2)]);
    let prepared = sql::prepare(text).unwrap();
    let changed = sql::execute(&mut tx, &prepared, &params)
        .unwrap()
        .rows_changed();
    assert_eq!(changed, 1);
    let text = "SELECT x, y FROM a WHERE id = 2";
    assert_eq!(rows(&mut tx, text, &Params::new()), [[int(40), int(1)]]);
    // A value no parameter of a row uses is refused.
    let prepared = sql::prepare("SELECT id FROM a WHERE (x, y) = (?, ?)").unwrap();
    let err = sql::execute(
        &mut tx,
        &prepared,
        &Params::positional([int(1), int(2), int(3)]),
    );
    assert!(
        matches!(err, Err(crate::sql::Error::Parameter { .. })),
        "{err:?}"
    );
}

/// Parameters across the arms of a compound and in its tail (`docs/sql-union-plan.md`,
/// section 11), numbered by the text, each bound once: with two sets of values.
#[test]
fn parameters_across_the_arms_of_a_compound() {
    let (_c, _magoi, db) = setup_tables("sql_params_union");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER)",
        "CREATE TABLE b (id INTEGER PRIMARY KEY, y INTEGER)",
        "INSERT INTO a VALUES (1, 10), (2, 20), (3, 30)",
        "INSERT INTO b VALUES (1, 100), (2, 200), (3, 300)",
    ] {
        sql::execute(&mut tx, &sql::prepare(text).unwrap(), &Params::new()).unwrap();
    }
    let prepared = sql::prepare(
        "SELECT x + ? AS v FROM a WHERE id <= ? UNION SELECT y FROM b WHERE y > ? \
         UNION ALL SELECT :n FROM a WHERE id = 1 ORDER BY v DESC LIMIT ? OFFSET ?",
    )
    .unwrap();
    let rows = |tx: &mut _, p: &Params| sql::execute(tx, &prepared, p).unwrap().rows().to_vec();
    let int = Value::Integer;
    let first = Params::positional([int(0), int(2), int(150), int(3), int(1)]).named(":n", int(5));
    assert_eq!(rows(&mut tx, &first), [[int(200)], [int(20)], [int(10)]]);
    let second =
        Params::positional([int(1), int(1), int(250), int(9), int(0)]).named(":n", int(400));
    assert_eq!(rows(&mut tx, &second), [[int(400)], [int(300)], [int(11)]]);
    // A value no arm uses is refused, as for any statement.
    let text = "SELECT x FROM a UNION SELECT y FROM b WHERE y = ?";
    let params = Params::positional([int(1), int(2)]);
    let err = sql::execute(&mut tx, &sql::prepare(text).unwrap(), &params).unwrap_err();
    assert!(
        matches!(
            err,
            Error::Parameter {
                kind: ParameterError::Unused,
                ..
            }
        ),
        "{err:?}"
    );
}
