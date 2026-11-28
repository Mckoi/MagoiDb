//! Subqueries of an expression, uncorrelated (`docs/sql-subqueries-plan.md`, sections 3,
//! 4 and 7): each form by hand, its values and NULLs, its types and collations, a
//! subquery in each place an expression stands, how often one is run (by
//! `exec::note::runs`, one run for each statement and none where nothing reaches it: this
//! plan's way, which a rewrite into joins would change), the refusals and their order,
//! and nesting.

use super::joins::{abc, rows_of};
use super::support::{
    Sim, assert_invalid, assert_name, assert_unsupported, at, first, query, run, setup_tables,
};
use crate::model::tables::{Tx, Type, Value};
use crate::sql::exec::note;
use crate::sql::expr::Bound;
use crate::sql::{Error, NameError, Span};

/// `abc`'s tables, `e (id, v)` empty, and `t (i, r, s, n)` of TEXT columns of the two
/// collations.
pub(super) fn setup(tx: &mut Tx<Sim>) {
    abc(tx);
    for text in [
        "CREATE TABLE e (id INTEGER PRIMARY KEY, v INTEGER)",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, i INTEGER, r REAL, s TEXT, n TEXT COLLATE nocase)",
        "INSERT INTO t VALUES (1, 1, 1.0, 'ann', 'ann'), (2, 2, 2.5, 'Bob', 'Bob'), (3, NULL, NULL, NULL, NULL)",
    ] {
        run(tx, text).unwrap();
    }
}

/// Asserts that `result` is [`Error::Evaluation`] for `what`, at `span`.
#[track_caller]
pub(super) fn assert_evaluation<T: std::fmt::Debug>(
    result: Result<T, Error>,
    what: &str,
    span: Span,
) {
    match result.unwrap_err() {
        Error::Evaluation { what: w, span: s } => assert_eq!((w, s), (what, span)),
        err => panic!("not an evaluation error: {err:?}"),
    }
}

fn int(i: i64) -> Value {
    Value::Integer(i)
}

fn boolean(b: Option<bool>) -> Value {
    b.map_or(Value::Null, Value::Boolean)
}

/// The one value of the one row of `text`.
#[track_caller]
fn one(tx: &mut Tx<Sim>, text: &str) -> Value {
    let rows = query(tx, text);
    assert_eq!(rows.len(), 1, "{text}: {rows:?}");
    rows[0][0].clone()
}

#[test]
fn bound_stays_64_bytes() {
    assert_eq!(std::mem::size_of::<Bound>(), 64);
}

#[test]
fn a_scalar_subquery() {
    let (_c, _magoi, db) = setup_tables("sql_sub_scalar");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // One row: its value, for every row of the query around it.
    let text = "SELECT id, (SELECT max(y) FROM b) FROM a";
    assert_eq!(
        query(&mut tx, text),
        rows_of(&[&[1, 400], &[2, 400], &[3, 400]])
    );
    assert_eq!(
        one(
            &mut tx,
            "SELECT (SELECT y FROM b WHERE id = 2) FROM a WHERE id = 1"
        ),
        int(200)
    );
    // No row: NULL.
    assert_eq!(
        one(
            &mut tx,
            "SELECT (SELECT y FROM b WHERE id = 9) FROM a WHERE id = 1"
        ),
        Value::Null
    );
    // Two rows: an error at the subquery, when it is run.
    let text = "SELECT (SELECT y FROM b) FROM a";
    assert_evaluation(
        run(&mut tx, text),
        "a subquery of more than one row where a value stands",
        at(text, "(SELECT y FROM b)"),
    );
    // `LIMIT 1`, with an `ORDER BY` that says which row.
    let text = "SELECT (SELECT y FROM b ORDER BY y DESC LIMIT 1) FROM a WHERE id = 1";
    assert_eq!(one(&mut tx, text), int(400));
    // Its type is its column's, and a select item of it is named by its text.
    let text = "SELECT (SELECT y FROM b WHERE id = 1), (SELECT CAST(y AS REAL) FROM b WHERE id = 1) FROM a WHERE id = 1";
    let result = run(&mut tx, text).unwrap();
    assert_eq!(
        result.columns(),
        [
            "(SELECT y FROM b WHERE id = 1)",
            "(SELECT CAST(y AS REAL) FROM b WHERE id = 1)"
        ]
    );
    assert_eq!(result.types(), [Some(Type::Integer), Some(Type::Real)]);
    // An untyped NULL's type is none.
    let result = run(
        &mut tx,
        "SELECT (SELECT NULL FROM b WHERE id = 1) FROM a WHERE id = 1",
    )
    .unwrap();
    assert_eq!(result.types(), [None]);
    // More than one column, `*` counted as the columns it gives.
    for text in [
        "SELECT (SELECT id, y FROM b) FROM a",
        "SELECT (SELECT * FROM e) FROM a",
    ] {
        let span = first(text, "(SELECT");
        let end = text.find(") FROM a").unwrap() + 1;
        assert_invalid(
            run(&mut tx, text),
            "a subquery of more than one column where a value stands",
            Span::new(span.start, end),
        );
    }
    // A scalar subquery has no collation: a comparison takes the other operand's.
    let text = "SELECT (SELECT n FROM t WHERE id = 1) = 'ANN' FROM a WHERE id = 1";
    assert_eq!(one(&mut tx, text), Value::Boolean(false));
    let text = "SELECT n = (SELECT 'ANN' FROM a WHERE id = 1) FROM t WHERE id = 1";
    assert_eq!(one(&mut tx, text), Value::Boolean(true));
}

#[test]
fn exists() {
    let (_c, _magoi, db) = setup_tables("sql_sub_exists");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let all = rows_of(&[&[1], &[2], &[3]]);
    assert_eq!(
        query(&mut tx, "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b)"),
        all
    );
    assert!(query(&mut tx, "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM e)").is_empty());
    assert_eq!(
        query(
            &mut tx,
            "SELECT id FROM a WHERE NOT EXISTS (SELECT 1 FROM e)"
        ),
        all
    );
    let value = |tx: &mut Tx<Sim>, sub: &str| {
        one(tx, &format!("SELECT EXISTS ({sub}) FROM a WHERE id = 1"))
    };
    // TRUE or FALSE, never NULL: a row of NULL is a row.
    assert_eq!(value(&mut tx, "SELECT NULL FROM b"), Value::Boolean(true));
    assert_eq!(value(&mut tx, "SELECT v FROM e"), Value::Boolean(false));
    // The window as written.
    assert_eq!(
        value(&mut tx, "SELECT 1 FROM b LIMIT 0"),
        Value::Boolean(false)
    );
    assert_eq!(
        value(&mut tx, "SELECT 1 FROM b LIMIT 1 OFFSET 3"),
        Value::Boolean(true)
    );
    assert_eq!(
        value(&mut tx, "SELECT 1 FROM b LIMIT 1 OFFSET 4"),
        Value::Boolean(false)
    );
    // A grouping and a `HAVING` as written.
    assert_eq!(
        value(&mut tx, "SELECT count(*) FROM e"),
        Value::Boolean(true)
    );
    assert_eq!(
        value(
            &mut tx,
            "SELECT a_id FROM b GROUP BY a_id HAVING count(*) > 2"
        ),
        Value::Boolean(false)
    );
    assert_eq!(
        value(&mut tx, "SELECT DISTINCT a_id FROM b LIMIT 1 OFFSET 2"),
        Value::Boolean(true)
    );
    assert_eq!(
        value(&mut tx, "SELECT DISTINCT a_id FROM b LIMIT 1 OFFSET 3"),
        Value::Boolean(false)
    );
    // Its select items and sort keys are not evaluated, though the same in a scalar
    // subquery fail.
    let overflow = "SELECT abs(-9223372036854775807 - 1) FROM b";
    assert_eq!(value(&mut tx, overflow), Value::Boolean(true));
    let text = format!("SELECT ({overflow} WHERE id = 1) FROM a WHERE id = 1");
    assert_evaluation(
        run(&mut tx, &text),
        "integer overflow",
        at(&text, "abs(-9223372036854775807 - 1)"),
    );
    let sort = "SELECT y FROM b ORDER BY y / 0 LIMIT 1";
    assert_eq!(value(&mut tx, sort), Value::Boolean(true));
    let text = format!("SELECT ({sort}) FROM a WHERE id = 1");
    assert_evaluation(run(&mut tx, &text), "division by zero", at(&text, "y / 0"));
    // They are bound all the same.
    let text = "SELECT EXISTS (SELECT nope FROM b) FROM a";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "nope",
        at(text, "nope"),
    );
}

#[test]
fn in_a_subquery() {
    let (_c, _magoi, db) = setup_tables("sql_sub_in");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // `b.a_id` is 1, 1, 2 and NULL.
    let column = |tx: &mut Tx<Sim>, form: &str| -> Vec<Value> {
        query(tx, &format!("SELECT {form} FROM a ORDER BY id"))
            .into_iter()
            .map(|mut row| row.remove(0))
            .collect()
    };
    let (t, f, n) = (boolean(Some(true)), boolean(Some(false)), Value::Null);
    // Found, and not found beside a NULL.
    assert_eq!(
        column(&mut tx, "id IN (SELECT a_id FROM b)"),
        [t.clone(), t.clone(), n.clone()]
    );
    assert_eq!(
        column(&mut tx, "id NOT IN (SELECT a_id FROM b)"),
        [f.clone(), f.clone(), n.clone()]
    );
    // With no NULL among them, FALSE.
    let form = "id IN (SELECT a_id FROM b WHERE a_id IS NOT NULL)";
    assert_eq!(column(&mut tx, form), [t.clone(), t.clone(), f.clone()]);
    // A NULL operand: NULL, but over no rows FALSE, and `NOT IN` TRUE.
    assert_eq!(
        column(&mut tx, "NULL IN (SELECT a_id FROM b)"),
        [n.clone(), n.clone(), n.clone()]
    );
    assert_eq!(
        column(&mut tx, "NULL IN (SELECT v FROM e)"),
        [f.clone(), f.clone(), f.clone()]
    );
    assert_eq!(
        column(&mut tx, "NULL NOT IN (SELECT v FROM e)"),
        [t.clone(), t.clone(), t.clone()]
    );
    assert_eq!(
        column(&mut tx, "id IN (SELECT v FROM e)"),
        [f.clone(), f.clone(), f.clone()]
    );
    // An INTEGER against REALs and a REAL against INTEGERs, exactly.
    assert_eq!(
        column(&mut tx, "id IN (SELECT r FROM t WHERE r IS NOT NULL)"),
        [t.clone(), f.clone(), f.clone()]
    );
    assert_eq!(
        column(&mut tx, "CAST(id AS REAL) + 0.5 IN (SELECT r FROM t)"),
        [n.clone(), t.clone(), n.clone()]
    );
    assert_eq!(
        column(
            &mut tx,
            "CAST(id AS REAL) IN (SELECT a_id FROM b WHERE a_id IS NOT NULL)"
        ),
        [t.clone(), t.clone(), f.clone()]
    );
    // Each collation: the item's, as a sort key of it takes it; two columns of
    // different collations as `=` refuses them.
    let text = "SELECT 'ANN' IN (SELECT n FROM t), 'ANN' IN (SELECT s FROM t), 'ANN' COLLATE nocase IN (SELECT s FROM t) FROM a WHERE id = 1";
    assert_eq!(query(&mut tx, text), [[t.clone(), n.clone(), t.clone()]]);
    let text = "SELECT s FROM t WHERE s IN (SELECT n FROM t)";
    assert_invalid(
        run(&mut tx, text),
        "two columns of different collations compared: write `COLLATE`",
        at(text, "s IN (SELECT n FROM t)"),
    );
    let text = "SELECT id FROM t WHERE s COLLATE nocase IN (SELECT n FROM t) ORDER BY id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1], &[2]]));
    // The types by the rule of `=`, at the whole form.
    let text = "SELECT 'x' IN (SELECT a_id FROM b) FROM a";
    match run(&mut tx, text).unwrap_err() {
        Error::Type { what, found, span } => {
            assert_eq!(what, "`IN` takes values of one type");
            assert_eq!(found, [Some(Type::Text), Some(Type::Integer)]);
            assert_eq!(span, at(text, "'x' IN (SELECT a_id FROM b)"));
        }
        err => panic!("{err:?}"),
    }
    // One column.
    let text = "SELECT id IN (SELECT id, y FROM b) FROM a";
    assert_invalid(
        run(&mut tx, text),
        "a subquery of more than one column after IN",
        at(text, "id IN (SELECT id, y FROM b)"),
    );
}

#[test]
fn a_subquery_in_each_place() {
    let (_c, _magoi, db) = setup_tables("sql_sub_places");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let max_x = "(SELECT max(x) FROM a)";
    let cases: Vec<(String, Vec<Vec<Value>>)> = vec![
        (
            format!("SELECT {max_x} FROM a WHERE id = 1"),
            rows_of(&[&[30]]),
        ),
        (
            format!("SELECT id FROM a WHERE x = {max_x}"),
            rows_of(&[&[3]]),
        ),
        (
            format!(
                "SELECT a.id, b.id FROM a JOIN b ON b.a_id = a.id AND a.x < {max_x} ORDER BY b.id"
            ),
            rows_of(&[&[1, 1], &[1, 2], &[2, 3]]),
        ),
        (
            format!("SELECT count(*) FROM b GROUP BY y < {max_x} * 5 ORDER BY count(*)"),
            rows_of(&[&[1], &[3]]),
        ),
        (
            format!("SELECT a_id FROM b GROUP BY a_id HAVING count(*) * 20 > {max_x}"),
            rows_of(&[&[1]]),
        ),
        (
            format!("SELECT id FROM a ORDER BY abs(x - {max_x} + 2), id LIMIT 1"),
            rows_of(&[&[3]]),
        ),
        (
            format!("SELECT abs(-{max_x}) FROM a WHERE id = 1"),
            rows_of(&[&[30]]),
        ),
        (
            format!("SELECT sum(x + {max_x}) FROM a"),
            rows_of(&[&[150]]),
        ),
        (
            format!("SELECT id FROM a WHERE x BETWEEN {max_x} - 10 AND {max_x}"),
            rows_of(&[&[2], &[3]]),
        ),
        (
            format!("SELECT id FROM a WHERE x IN (10, {max_x}) ORDER BY id"),
            rows_of(&[&[1], &[3]]),
        ),
        (
            format!("SELECT coalesce(NULL, {max_x}) FROM a WHERE id = 1"),
            rows_of(&[&[30]]),
        ),
        (
            "SELECT (SELECT (SELECT max(z) FROM c) FROM b WHERE id = 1) FROM a WHERE id = 1".into(),
            rows_of(&[&[9]]),
        ),
    ];
    for (text, want) in cases {
        let got = query(&mut tx, &text);
        assert_eq!(got, want, "{text}");
    }
}

#[test]
fn how_often_a_subquery_is_run() {
    // How often a subquery is run is this plan's way (section 7), not a rule of the
    // results: a rewrite into joins changes these counts and nothing else.
    let (_c, _magoi, db) = setup_tables("sql_sub_runs");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let runs = |tx: &mut Tx<Sim>, text: &str| {
        note::runs();
        query(tx, text);
        note::runs()
    };
    // Once a statement, wherever it stands and however often it is reached.
    assert_eq!(runs(&mut tx, "SELECT (SELECT max(y) FROM b) FROM a"), 1);
    assert_eq!(
        runs(
            &mut tx,
            "SELECT id FROM a WHERE x IN (SELECT y / 10 FROM b)"
        ),
        1
    );
    assert_eq!(
        runs(&mut tx, "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b)"),
        1
    );
    // An alias copied keeps its subquery: one run.
    let text = "SELECT (SELECT max(y) FROM b) AS m FROM a WHERE m > 0 ORDER BY m";
    assert_eq!(runs(&mut tx, text), 1);
    // Inside one that runs for each row, still once.
    let text = "SELECT (SELECT b.y + (SELECT max(z) FROM c) FROM b WHERE b.id = a.id) FROM a";
    assert_eq!(runs(&mut tx, text), 4);
    // Not at all where nothing reaches it.
    for text in [
        "SELECT id FROM a WHERE FALSE AND x = (SELECT max(y) FROM b)",
        "SELECT id FROM a WHERE TRUE OR x = (SELECT max(y) FROM b)",
        "SELECT coalesce(1, (SELECT max(y) FROM b)) FROM a",
        "SELECT (SELECT max(y) FROM b) FROM e",
        "SELECT id FROM a WHERE x > 100 AND x = (SELECT y FROM b)",
    ] {
        assert_eq!(runs(&mut tx, text), 0, "{text}");
    }
    // A subquery that would fail does not where nothing reaches it.
    let text = "SELECT id FROM a WHERE x > 100 AND x = (SELECT y FROM b)";
    assert!(query(&mut tx, text).is_empty());
}

#[test]
fn the_refusals_and_their_order() {
    let (_c, _magoi, db) = setup_tables("sql_sub_refusals");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // A subquery in a `LIMIT` or an `OFFSET`, at the subquery.
    for text in [
        "SELECT id FROM a LIMIT (SELECT 1 FROM b)",
        "SELECT id FROM a LIMIT 1 OFFSET (SELECT 1 FROM b)",
        "SELECT id FROM a LIMIT 1 + (SELECT 1 FROM b)",
        "SELECT (SELECT id FROM b LIMIT (SELECT 1 FROM c)) FROM a",
        "DELETE FROM a LIMIT (SELECT 1 FROM b)",
    ] {
        let span = match text.find("(SELECT 1 FROM") {
            Some(i) => Span::new(i, i + "(SELECT 1 FROM b)".len()),
            None => unreachable!(),
        };
        assert_unsupported(
            run(&mut tx, text),
            "a subquery in LIMIT or OFFSET",
            Some(span),
        );
    }
    let text = "SELECT id FROM a LIMIT EXISTS (SELECT 1 FROM b)";
    assert_unsupported(
        run(&mut tx, text),
        "a subquery in LIMIT or OFFSET",
        Some(at(text, "EXISTS (SELECT 1 FROM b)")),
    );
    // A form inside a subquery is refused where the walk meets the subquery, before the
    // forms written after it and before any name.
    let text = "SELECT (SELECT 1 FROM b FULL JOIN c ON TRUE) FROM nope WHERE x REGEXP 'y'";
    assert_unsupported(
        run(&mut tx, text),
        "FULL JOIN",
        Some(at(text, "c ON")).map(|s| Span::new(s.start, s.start + 1)),
    );
    let text = "SELECT x REGEXP 'y', (SELECT 1 FROM b FULL JOIN c ON TRUE) FROM a";
    assert_unsupported(run(&mut tx, text), "REGEXP", Some(at(text, "x REGEXP 'y'")));
    // A `UNION` runs as a subquery (`docs/sql-union-plan.md`): the set 1, 2, 3, 9 and a
    // NULL.
    let text = "SELECT id FROM a WHERE id IN (SELECT a_id FROM b UNION SELECT b_id FROM c)";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1], &[2], &[3]]));
    // Names after forms: a table not there in a subquery of the `WHERE` after a column
    // not there in a select item.
    let text = "SELECT nope FROM a WHERE EXISTS (SELECT 1 FROM nothere)";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "nope",
        at(text, "nope"),
    );
    let text = "SELECT x FROM a WHERE EXISTS (SELECT 1 FROM nothere)";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "nothere",
        at(text, "nothere"),
    );
    // An aggregate is placed a query at a time: the subquery's own `WHERE` refuses one,
    // and one in a subquery does not make the query around it an aggregate query.
    let text = "SELECT (SELECT 1 FROM b WHERE count(*) > 1) FROM a";
    assert_invalid(
        run(&mut tx, text),
        "an aggregate function in `WHERE`",
        at(text, "count(*)"),
    );
    let text = "SELECT id, (SELECT count(*) FROM b) FROM a ORDER BY id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1, 4], &[2, 4], &[3, 4]]));
    // Inside an aggregate's argument, a subquery's own aggregate is its own.
    let text = "SELECT sum((SELECT count(*) FROM b)) FROM a";
    assert_eq!(query(&mut tx, text), rows_of(&[&[12]]));
}

#[test]
fn nested_three_deep() {
    let (_c, _magoi, db) = setup_tables("sql_sub_nested");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let text = "SELECT id FROM a WHERE x * 10 IN (SELECT y FROM b WHERE y > (SELECT min(z) * (SELECT count(*) FROM e) FROM c)) ORDER BY id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1], &[2], &[3]]));
    let text = "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b WHERE y = (SELECT max(z) * 100 FROM c WHERE z < (SELECT max(id) * 3 FROM a)))";
    assert!(query(&mut tx, text).is_empty());
}

/// A compound as each form of subquery (`docs/sql-union-plan.md`, section 7): a scalar,
/// one row of a plain `UNION` of two equal rows and the error of a `UNION ALL` of them;
/// `EXISTS`, whose arms' items are left out under `UNION ALL` alone and kept where rows
/// are compared; `IN` and `NOT IN`, a NULL among the values; the quantified comparisons;
/// a row; and an uncorrelated one run once a statement.
#[test]
fn a_compound_as_each_form() {
    let (_c, _magoi, db) = setup_tables("sql_sub_union");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let text = "SELECT (SELECT a_id FROM b WHERE id = 1 UNION SELECT a_id FROM b WHERE id = 2) \
        FROM a WHERE id = 1";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1]]));
    let sub = "(SELECT a_id FROM b WHERE id = 1 UNION ALL SELECT a_id FROM b WHERE id = 2)";
    let text = format!("SELECT {sub} FROM a WHERE id = 1");
    assert_evaluation(
        run(&mut tx, &text),
        "a subquery of more than one row where a value stands",
        at(&text, sub),
    );
    let text = "SELECT (SELECT y FROM b WHERE id > 9 UNION SELECT z FROM c WHERE id > 9) \
        FROM a WHERE id = 1";
    assert_eq!(query(&mut tx, text), [[Value::Null]]);
    // `EXISTS`: an item that would fail is not met where no row is compared; under a
    // plain `UNION` neither, since the `UNION` goes (`docs/sql-proofs-plan.md`, section
    // 9), and stage 1's plan alone meets it.
    for text in [
        "SELECT id FROM a WHERE EXISTS (SELECT 1 / 0 FROM b UNION ALL SELECT y FROM b)",
        "SELECT id FROM a WHERE EXISTS (SELECT y FROM b WHERE y > 999 \
         UNION ALL SELECT 1 / 0 FROM c)",
        "SELECT id FROM a WHERE EXISTS (SELECT 1 / 0 FROM b UNION SELECT y FROM b)",
    ] {
        assert_eq!(query(&mut tx, text), rows_of(&[&[1], &[2], &[3]]), "{text}");
    }
    let text = "SELECT id FROM a WHERE EXISTS (SELECT 1 / 0 FROM b UNION SELECT y FROM b)";
    let stage_1 = crate::sql::plan::Choices {
        rewrites: crate::sql::plan::Rewrites::Conditions,
        ..crate::sql::plan::Choices::default()
    };
    assert_evaluation(
        super::support::rows_with(&mut tx, text, &stage_1, 0, u64::MAX),
        "division by zero",
        at(text, "1 / 0"),
    );
    let text = "SELECT id FROM a WHERE NOT EXISTS (SELECT y FROM b WHERE y > 999 \
        UNION SELECT z FROM c WHERE z > 999)";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1], &[2], &[3]]));
    // `IN` and `NOT IN`: 1, 1, 2 and a NULL, then 9.
    let text = "SELECT id FROM a WHERE id NOT IN (SELECT a_id FROM b \
        UNION ALL SELECT b_id FROM c WHERE b_id > 5)";
    assert!(query(&mut tx, text).is_empty());
    let text = "SELECT id FROM a WHERE id NOT IN (SELECT a_id FROM b WHERE a_id IS NOT NULL \
        UNION ALL SELECT b_id FROM c WHERE b_id > 5)";
    assert_eq!(query(&mut tx, text), rows_of(&[&[3]]));
    // The quantified comparisons: 10, 20, 7, 8 and 6; then 20 and 30.
    let text = "SELECT id FROM a WHERE x > ALL (SELECT y / 10 FROM b WHERE y < 300 \
        UNION SELECT z FROM c WHERE z < 9)";
    assert_eq!(query(&mut tx, text), rows_of(&[&[3]]));
    let text = "SELECT id FROM a WHERE x = ANY (SELECT y / 10 FROM b WHERE id = 2 \
        UNION ALL SELECT z + 23 FROM c WHERE id = 1) ORDER BY id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[2], &[3]]));
    // Rows: `b`'s (1, 10), (1, 20), (2, 30) and (NULL, 40), then `c`'s ids with 30.
    let text = "SELECT id FROM a WHERE (id, x) IN (SELECT a_id, y / 10 FROM b \
        UNION SELECT id, 30 FROM c) ORDER BY id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1], &[3]]));
    let text = "SELECT id FROM a WHERE (id, x) = (SELECT a_id, y / 10 FROM b WHERE id = 1 \
        UNION SELECT a_id, y / 10 FROM b WHERE id = 1)";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1]]));
    // An uncorrelated compound is run once a statement, for every row it is reached for.
    note::runs();
    let text = "SELECT id FROM a WHERE id IN (SELECT a_id FROM b UNION SELECT b_id FROM c) \
        AND x > 0";
    assert_eq!(query(&mut tx, text).len(), 3);
    assert_eq!(note::runs(), 1);
}
