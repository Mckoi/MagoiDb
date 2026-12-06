//! A block's conditions rewritten (`docs/sql-conditions-plan.md`), by hand: the test of
//! sameness (section 4), each form and what it is the same as; an `OR`'s common factors
//! and an `OR` of one column (section 5), each shape against the shape it becomes, and
//! the factor rule's rows; a column's points met (section 6) and a BOOLEAN column read
//! through an index (section 7), by the plan and by the rows read; conditions inferred
//! through an equality on one table (section 8), each form, what is not inferred, and an
//! inferred condition never in a filter; and in a join, each scope, nothing carried
//! between them, and an inferred condition applied at its table where the estimate counts
//! it ("After the review"); a `HAVING` on a key moved to the `WHERE` (section 10), each
//! of its four conditions and what does not move.

use super::model::{self, Gen};
use super::support::{Sim, plan_with, run, setup_tables};
use crate::model::tables::{Db, Tx, Value};
use crate::sql::exec::{self, note};
use crate::sql::expr::eval::{Env, eval};
use crate::sql::expr::{Bound, By};
use crate::sql::plan::conditions::{Kind, inferred};
use crate::sql::plan::index::conjuncts;
use crate::sql::plan::{Access, Choices, LoopOrder, Node, Reads, Rewrites};
use crate::test_support::Rng;
use std::ops::Bound as Edge;

/// The reference's choices: every table scanned, nothing rewritten, so that a plan holds
/// what was written.
fn held() -> Choices {
    Choices {
        reads: Reads::Held,
        ..Choices::default()
    }
}

fn make(db: &Db<Sim>, statements: &[&str]) {
    let mut tx = db.begin().unwrap();
    for text in statements {
        run(&mut tx, text).unwrap();
    }
    tx.commit().unwrap();
}

/// The bound values of the select items of `SELECT <items> FROM <table>`, planned as
/// written.
#[track_caller]
fn items(tx: &Tx<Sim>, table: &str, items: &[&str]) -> Vec<Bound> {
    let text = format!("SELECT {} FROM {table}", items.join(", "));
    let Node::Query { output, .. } = plan_with(tx, &text, &held()).0 else {
        panic!("{text}: not a query of one source");
    };
    output.into_iter().map(|o| o.value).collect()
}

/// The switch (section 14): on by default and for the reads chosen and given, off for the
/// reference, and passed on to a subquery's choices.
#[test]
fn the_rewrites_are_on_but_in_the_reference() {
    let off = Choices {
        rewrites: Rewrites::Off,
        ..Choices::default()
    };
    let lookups = Choices {
        reads: Reads::Lookups,
        order: LoopOrder::Given(vec![1, 0]),
        ..Choices::default()
    };
    assert!(Choices::default().rewrites());
    assert!(lookups.rewrites() && lookups.for_subqueries().rewrites());
    assert!(!off.rewrites() && !off.for_subqueries().rewrites());
    assert!(!held().rewrites() && !held().for_subqueries().rewrites());
}

/// `debug` with every span cut out, so that two forms written in two places read alike.
fn without_spans(debug: &str) -> String {
    let mut out = String::with_capacity(debug.len());
    let mut rest = debug;
    while let Some(i) = rest.find("Span { start: ") {
        out.push_str(&rest[..i]);
        let end = i + rest[i..].find(" }").expect("a span ends");
        out.push_str("Span");
        rest = &rest[end + 2..];
    }
    out.push_str(rest);
    out
}

/// Asserts what `same` says of `a` and `b`, both ways round; and that where it says
/// they are the same, their `Debug` forms but for spans are equal.
#[track_caller]
fn assert_same(a: &Bound, b: &Bound, same: bool, what: &str) {
    assert_eq!(a.same(b), same, "{what}: {a:?} against {b:?}");
    assert_eq!(b.same(a), same, "{what}, the other way round");
    if same {
        assert_eq!(
            without_spans(&format!("{a:?}")),
            without_spans(&format!("{b:?}")),
            "{what}"
        );
    }
}

const SCHEMA: &str = "CREATE TABLE t (a INTEGER, b INTEGER, c INTEGER, r REAL, s TEXT, \
     n TEXT COLLATE nocase, o BOOLEAN)";

/// Each form, written twice, in two places: the same, spans apart.
#[test]
fn each_form_is_the_same_as_itself_written_again() {
    let (_c, _magoi, db) = setup_tables("sql_conditions_same");
    make(&db, &[SCHEMA]);
    let tx = db.begin().unwrap();
    let forms = [
        "a + 1 = 2",
        "a * b - c / 2",
        "a BETWEEN 1 AND 3",
        "a NOT BETWEEN b AND 3",
        "a IN (1, 2, NULL)",
        "a NOT IN (b, c)",
        "s IS NULL",
        "s IS NOT NULL",
        "o IS NOT TRUE",
        "o IS FALSE",
        "NOT o",
        "-a",
        "CAST(a AS REAL)",
        "abs(a)",
        "coalesce(a, b, 1)",
        "nullif(s, 'x')",
        "s LIKE 'a%'",
        "n NOT LIKE 'a!%' ESCAPE '!'",
        "a = 1 OR b = 2",
        "a = 1 AND b = 2",
        "(a, b) < (1, 2)",
        "(a, b) BETWEEN (1, 2) AND (3, 4)",
        "(a, b) IN ((1, 2), (3, 4))",
        "(a, b) = (1, 2)",
        "r = 0.5",
        "r = -0.0",
        "a = r",
        "s = 'x' COLLATE nocase",
        "n < s COLLATE binary",
        "a",
        "1.5",
        "NULL",
        "'x'",
    ];
    for form in forms {
        let bound = items(&tx, "t", &[form, form]);
        assert_same(&bound[0], &bound[1], true, form);
        assert_same(&bound[0], &bound[0].clone(), true, form);
    }
}

/// Two forms that differ in anything but spans are not the same; nor is anything that
/// holds a subquery, nor a `LIKE` whose pattern is read for each row.
#[test]
fn forms_that_differ_are_not_the_same() {
    let (_c, _magoi, db) = setup_tables("sql_conditions_differ");
    make(&db, &[SCHEMA]);
    let tx = db.begin().unwrap();
    let pairs = [
        // The operands the other way round.
        ("a = b", "b = a"),
        ("a = 1 AND b = 2", "b = 2 AND a = 1"),
        ("a = 1 OR b = 2", "b = 2 OR a = 1"),
        ("a - b", "b - a"),
        // A constant, an operator, a column.
        ("a = 1", "a = 2"),
        ("a = 1", "b = 1"),
        ("a < 1", "a <= 1"),
        ("a + 1", "a - 1"),
        ("r = 0.0", "r = -0.0"),
        ("a = 1", "a = 1.0"),
        ("s = 'x'", "s = 'X'"),
        // A collation, `negated`, a type, a function.
        ("s = 'x'", "s = 'x' COLLATE nocase"),
        ("s LIKE 'a%'", "s LIKE 'a%' COLLATE nocase"),
        ("a BETWEEN 1 AND 3", "a NOT BETWEEN 1 AND 3"),
        ("a IN (1, 2)", "a NOT IN (1, 2)"),
        ("s IS NULL", "s IS NOT NULL"),
        ("o IS TRUE", "o IS FALSE"),
        ("o IS TRUE", "o IS NOT TRUE"),
        ("s LIKE 'a%'", "s NOT LIKE 'a%'"),
        ("s LIKE 'a%'", "s LIKE 'b%'"),
        ("CAST(a AS REAL)", "CAST(a AS TEXT)"),
        ("abs(a)", "-a"),
        ("upper(s)", "lower(s)"),
        ("nullif(s, 'x')", "nullif(s COLLATE nocase, 'x')"),
        // Lists of other lengths, each way round.
        ("a IN (1, 2)", "a IN (1, 2, 3)"),
        ("a IN (1, 2)", "a IN (1, 3)"),
        ("a = 1 OR b = 2", "a = 1 OR b = 2 OR c = 3"),
        ("coalesce(a, 1)", "coalesce(a, 1, 2)"),
        ("(a, b) < (1, 2)", "(a, b) < (1, 3)"),
        ("(a, b) < (1, 2)", "(a, b) <= (1, 2)"),
        ("(a, b) IN ((1, 2))", "(a, b) IN ((1, 2), (3, 4))"),
        (
            "(a, b) IN ((1, 2), (3, 4))",
            "(a, b) NOT IN ((1, 2), (3, 4))",
        ),
        (
            "(a, b) BETWEEN (1, 2) AND (3, 4)",
            "(a, b) BETWEEN (1, 2) AND (3, 5)",
        ),
        (
            "(a, b) BETWEEN (1, 2) AND (3, 4)",
            "(a, b) NOT BETWEEN (1, 2) AND (3, 4)",
        ),
        // The collation of one comparison of several.
        (
            "s BETWEEN 'a' AND 'b'",
            "s BETWEEN 'a' COLLATE nocase AND 'b'",
        ),
        (
            "s BETWEEN 'a' AND 'b'",
            "s BETWEEN 'a' AND 'b' COLLATE nocase",
        ),
        ("s IN ('a', 'b')", "s IN ('a', 'b' COLLATE nocase)"),
        ("(a, s) < (1, 'x')", "(a, s) < (1, 'x' COLLATE nocase)"),
        (
            "(a, s) BETWEEN (1, 'x') AND (2, 'y')",
            "(a, s) BETWEEN (1, 'x') AND (2, 'y' COLLATE nocase)",
        ),
        (
            "(a, s) IN ((1, 'x'), (2, 'y'))",
            "(a, s) IN ((1, 'x'), (2, 'y' COLLATE nocase))",
        ),
        // Rows of another length.
        ("(a, b) < (1, 2)", "(a, b, c) < (1, 2, 3)"),
        (
            "(a, b) BETWEEN (1, 2) AND (3, 4)",
            "(a, b, c) BETWEEN (1, 2, 3) AND (3, 4, 5)",
        ),
        ("(a, b) IN ((1, 2))", "(a, b, c) IN ((1, 2, 3))"),
        // Two forms.
        ("a IN (1)", "a = 1"),
        ("NOT o", "o IS FALSE"),
        ("a", "b"),
    ];
    for (a, b) in pairs {
        let bound = items(&tx, "t", &[a, b]);
        assert_same(&bound[0], &bound[1], false, &format!("{a} against {b}"));
    }
    // Never the same, written twice: a subquery of each kind, and a pattern of a column.
    let never = [
        "a = (SELECT b FROM t)",
        "(SELECT a FROM t)",
        "EXISTS (SELECT 1 FROM t)",
        "a IN (SELECT a FROM t)",
        "a > ANY (SELECT a FROM t)",
        "a <= ALL (SELECT b FROM t)",
        "(a, b) IN (SELECT a, b FROM t)",
        "(a, b) < ANY (SELECT a, b FROM t)",
        "(a, b) = (SELECT a, b FROM t)",
        "s LIKE s",
        "s LIKE 'a%' ESCAPE s",
    ];
    for form in never {
        let bound = items(&tx, "t", &[form, form]);
        assert_same(&bound[0], &bound[1], false, form);
        assert_same(&bound[0], &bound[0].clone(), false, form);
    }
}

/// `model`'s random expressions: each written twice is the same, but where it holds a
/// pattern read for each row; and of two written apart, where `same` says they are the
/// same, their `Debug` forms but for spans are equal.
#[test]
fn random_expressions_are_the_same_as_themselves() {
    let (_c, _magoi, db) = setup_tables("sql_conditions_same_random");
    let mut tx = db.begin().unwrap();
    model::setup(&mut tx, &[]);
    let mut rng = Rng::new(401);
    let (mut same, mut unread) = (0, 0);
    let mut last: Option<Bound> = None;
    for _ in 0..600 {
        let mut g = Gen { rng: &mut rng };
        let ty = g.any_type();
        let mut x = g.of(ty, 4);
        let mut text = String::new();
        model::write(&mut x, &mut text);
        let bound = items(&tx, "m", &[&text, &text]);
        let unread_pattern = format!("{:?}", bound[0]).contains("Operands {");
        assert_eq!(bound[0].same(&bound[1]), !unread_pattern, "{text}");
        if unread_pattern {
            unread += 1;
        } else {
            same += 1;
        }
        if let Some(last) = &last
            && last.same(&bound[0])
        {
            assert_eq!(
                without_spans(&format!("{last:?}")),
                without_spans(&format!("{:?}", bound[0])),
                "{text}"
            );
        }
        last = Some(bound[0].clone());
    }
    assert!(same > 400 && unread > 0, "{same} the same, {unread} unread");
}

/// What `text` gives in `tx`, planned by `choices` and run reading every row of an
/// index's ranges by its id (a factor of 0): its rows, in the order given, and the rows
/// read by id and walked.
#[track_caller]
fn read(tx: &mut Tx<Sim>, text: &str, choices: &Choices) -> (Vec<Vec<Value>>, (u64, u64)) {
    let plan = plan_with(tx, text, choices);
    note::take();
    let rows = match exec::run_with(tx, plan, 0) {
        Ok(result) => result.rows().to_vec(),
        Err(err) => panic!("{text}: {err:?}"),
    };
    (rows, note::take())
}

/// The access and the filter of a query of one source, as their `Debug` forms show them.
#[track_caller]
fn access_and_filter(tx: &Tx<Sim>, text: &str) -> (Access, Option<Bound>) {
    match plan_with(tx, text, &Choices::default()).0 {
        Node::Query { access, filter, .. } => (access, filter),
        other => panic!("{text}: {other:?}"),
    }
}

/// `rows` sorted by their first value, an id.
#[track_caller]
fn sorted(mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    rows.sort_by_key(|r| match r[0] {
        Value::Integer(id) => id,
        _ => unreachable!("an id"),
    });
    rows
}

/// Section 6: a column's points are those every conjunct of points on it has, cut by its
/// bounds that leave the filter, each of them answered; no point left reads nothing; the
/// 64 is counted after. Each by the plan, the rows read by id, and the reference's rows.
#[test]
fn conditions_on_one_column_are_met() {
    let (_c, _magoi, db) = setup_tables("sql_conditions_met");
    make(
        &db,
        &[
            "CREATE TABLE m3 (id INTEGER PRIMARY KEY, c INTEGER, s TEXT, d INTEGER)",
            "CREATE INDEX m3_c ON m3 (c)",
            "CREATE INDEX m3_s ON m3 (s)",
            "INSERT INTO m3 VALUES (1, 1, 'ab', 1), (2, 2, 'b', 2), (3, 3, 'abc', 3), \r
             (4, NULL, NULL, 4), (5, 2, 'ac', 5), (6, 5, 'b', 6)",
        ],
    );
    let mut tx = db.begin().unwrap();
    let list = |n: i64| {
        (1..=n)
            .map(|k| k.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let sixty_five = format!("c IN ({}) AND c IN (2, 3)", list(65));
    // The `WHERE`, the index read, its points, whether a filter is left, the rows the
    // ranges hold, each read by id, and the ids kept.
    type Case<'a> = (&'a str, &'a str, Vec<Value>, bool, u64, Vec<i64>);
    let cases: Vec<Case<'_>> = vec![
        ("id = 1 AND id = 2", "m3_pkey", vec![], false, 0, vec![]),
        ("id = 1 AND id > 5", "m3_pkey", vec![], false, 0, vec![]),
        (
            "id IN (1, 2, 3) AND id IN (2, 3, 4)",
            "m3_pkey",
            ints(&[2, 3]),
            false,
            2,
            vec![2, 3],
        ),
        (
            "id IN (1, 2, 3, 4, 5) AND id >= 2 AND id < 4",
            "m3_pkey",
            ints(&[2, 3]),
            false,
            2,
            vec![2, 3],
        ),
        (
            "c = 2 AND c BETWEEN 1 AND 2",
            "m3_c",
            ints(&[2]),
            false,
            2,
            vec![2, 5],
        ),
        ("c IS NULL AND c > 0", "m3_c", vec![], false, 0, vec![]),
        (
            "c IS NULL AND c IS NOT NULL",
            "m3_c",
            vec![],
            false,
            0,
            vec![],
        ),
        (
            "c IN (1, NULL, 2) AND c IS NOT NULL",
            "m3_c",
            ints(&[1, 2]),
            false,
            3,
            vec![1, 2, 5],
        ),
        (
            "c IS NULL AND d = 4",
            "m3_c",
            vec![Value::Null],
            true,
            1,
            vec![4],
        ),
        // A `LIKE`'s bound cuts nothing, and stays.
        (
            "s IN ('ab', 'b') AND s LIKE 'a%'",
            "m3_s",
            texts(&["ab", "b"]),
            true,
            3,
            vec![1],
        ),
        // Past 64 alone, cut to two by the second `IN`.
        (&sixty_five, "m3_c", ints(&[2, 3]), false, 3, vec![2, 3, 5]),
    ];
    for (w, index, points, filtered, in_ranges, want) in cases {
        let text = format!("SELECT id FROM m3 WHERE {w}");
        let (access, filter) = access_and_filter(&tx, &text);
        let Access::Index {
            index: read_by,
            ranges,
            ..
        } = &access
        else {
            panic!("{w}: {access:?}");
        };
        assert_eq!(read_by, index, "{w}");
        let at: Vec<Value> = (ranges.iter())
            .map(|r| match (&r.from, &r.to) {
                (Edge::Included(a), Edge::Included(b)) if a == b && a.len() == 1 => a[0].clone(),
                other => panic!("{w}: not a point: {other:?}"),
            })
            .collect();
        assert_eq!(at, points, "{w}");
        assert_eq!(filter.is_some(), filtered, "{w}: {filter:?}");
        note::entries();
        let (rows, reads) = read(&mut tx, &text, &Choices::default());
        let want: Vec<Vec<Value>> = want
            .into_iter()
            .map(|id| vec![Value::Integer(id)])
            .collect();
        assert_eq!(sorted(rows), want, "{w}");
        // Each id the ranges hold read once: its row by id, or, through the key, which gives
        // `id`, its entry alone (`docs/sql-new-reads-plan.md`, section 14).
        let alone = note::entries();
        let want_reads = match index == "m3_pkey" {
            true => ((0, 0), in_ranges),
            false => ((in_ranges, 0), 0),
        };
        assert_eq!((reads, alone), want_reads, "{w}");
        let (reference, _) = read(&mut tx, &text, &held());
        assert_eq!(sorted(reference), want, "{w}");
    }
    // No row read, so nothing fails (section 12); the reference reads every row, and
    // fails at the row of `d = 4` with its conjuncts in the order written; those that
    // cannot fail first, it fails at none (`docs/sql-filter-order-plan.md`).
    let text = "SELECT id FROM m3 WHERE 1 / (d - 4) = 1 AND id = 1 AND id = 2";
    let (rows, reads) = read(&mut tx, text, &Choices::default());
    assert_eq!((rows, reads), (vec![], (0, 0)));
    let plan = plan_with(&tx, text, &held());
    assert!(exec::run_with(&mut tx, plan, 0).unwrap().is_empty());
    let plan = plan_with(&tx, text, &super::support::written(&held()));
    assert!(exec::run_with(&mut tx, plan, 0).is_err());
}

fn ints(values: &[i64]) -> Vec<Value> {
    values.iter().map(|&v| Value::Integer(v)).collect()
}

fn texts(values: &[&str]) -> Vec<Value> {
    values.iter().map(|&v| Value::text(v)).collect()
}

/// Section 7's table: each form of a BOOLEAN column read as its points, through the
/// index, leaving the filter, reading by id the rows it keeps and no other; its rows the
/// reference's. A form that is not over the bare column is not.
#[test]
fn a_boolean_column_is_a_point() {
    let (_c, _magoi, db) = setup_tables("sql_conditions_boolean");
    let mut statements = vec![
        "CREATE TABLE b (id INTEGER PRIMARY KEY, o BOOLEAN)".to_string(),
        "CREATE INDEX b_o ON b (o)".to_string(),
    ];
    // Three TRUE, two FALSE and four NULL.
    let values = [
        "TRUE", "NULL", "FALSE", "TRUE", "NULL", "NULL", "FALSE", "TRUE", "NULL",
    ];
    for (i, v) in values.iter().enumerate() {
        statements.push(format!("INSERT INTO b VALUES ({}, {v})", i + 1));
    }
    let statements: Vec<&str> = statements.iter().map(String::as_str).collect();
    make(&db, &statements);
    let mut tx = db.begin().unwrap();
    let ids = |want: &[&str]| -> Vec<Vec<Value>> {
        (values.iter().enumerate())
            .filter(|(_, v)| want.contains(v))
            .map(|(i, _)| vec![Value::Integer(i as i64 + 1)])
            .collect()
    };
    let cases: [(&str, &[&str]); 6] = [
        ("o", &["TRUE"]),
        ("NOT o", &["FALSE"]),
        ("o IS TRUE", &["TRUE"]),
        ("o IS FALSE", &["FALSE"]),
        ("o IS NOT TRUE", &["FALSE", "NULL"]),
        ("o IS NOT FALSE", &["TRUE", "NULL"]),
    ];
    for (form, want) in cases {
        let text = format!("SELECT id FROM b WHERE {form}");
        let (access, filter) = access_and_filter(&tx, &text);
        assert!(
            matches!(&access, Access::Index { index, ranges, .. } if index == "b_o" && ranges.len() == want.len()),
            "{form}: {access:?}"
        );
        assert_eq!(filter, None, "{form}");
        // Read by id in the index's order, NULLs first: in row id order once sorted.
        let (mut rows, (by_id, walked)) = read(&mut tx, &text, &Choices::default());
        rows.sort_by_key(|r| match r[0] {
            Value::Integer(id) => id,
            _ => unreachable!("an id"),
        });
        let want = ids(want);
        assert_eq!(rows, want, "{form}");
        assert_eq!((by_id, walked), (want.len() as u64, 0), "{form}");
        let (reference, _) = read(&mut tx, &text, &held());
        assert_eq!(rows, reference, "{form}");
    }
    // Not over the bare column: scanned, the whole filter kept.
    for form in [
        "NOT (o IS TRUE)",
        "(o IS TRUE) IS TRUE",
        "o = (id = 1)",
        "NOT NOT o",
    ] {
        let text = format!("SELECT id FROM b WHERE {form}");
        let (access, filter) = access_and_filter(&tx, &text);
        assert_eq!(access, Access::Scan, "{form}");
        assert!(filter.is_some(), "{form}");
    }
}

/// The conjuncts of the `WHERE` of `SELECT * FROM <table> WHERE <where_text>`, planned by
/// `choices`, the table scanned: what the rewrite left, or, for the reference, what was
/// written.
#[track_caller]
fn filter_of(tx: &Tx<Sim>, table: &str, where_text: &str, choices: &Choices) -> Vec<Bound> {
    let text = format!("SELECT * FROM {table} WHERE {where_text}");
    match plan_with(tx, &text, choices).0 {
        Node::Query {
            access: Access::Scan,
            filter: Some(filter),
            ..
        } => conjuncts(filter),
        other => panic!("{text}: not a scan with a filter: {other:?}"),
    }
}

/// Asserts that `written` is rewritten as `becomes` is written: conjunct by conjunct, the
/// same (section 4).
#[track_caller]
fn assert_becomes(tx: &Tx<Sim>, written: &str, becomes: &str) {
    let got = filter_of(tx, "w", written, &Choices::default());
    let want = filter_of(tx, "w", becomes, &held());
    assert!(
        got.len() == want.len() && got.iter().zip(&want).all(|(a, b)| a.same(b)),
        "{written}\n  became {got:?}\n  not {becomes}: {want:?}"
    );
}

const W: &str = "CREATE TABLE w (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER, \
     r REAL, s TEXT, o BOOLEAN, p BOOLEAN, q BOOLEAN)";

/// Section 5, each form: a common factor taken out where it cannot fail, or stands first
/// in every arm of one source's `OR`; an `OR` of one column an `IN`; and each shape that
/// is not taken, left as written.
#[test]
fn each_form_of_an_or() {
    let (_c, _magoi, db) = setup_tables("sql_conditions_or");
    make(&db, &[W]);
    let tx = db.begin().unwrap();
    let cases = [
        // A factor, and then an `OR` of one column.
        (
            "(a = 1 AND b = 2) OR (a = 1 AND b = 3)",
            "a = 1 AND b IN (2, 3)",
        ),
        // A factor that cannot fail, from any place, in the first arm's order.
        (
            "(a = 1 AND b = 2) OR (b = 2 AND c = 3)",
            "b = 2 AND (a = 1 OR c = 3)",
        ),
        (
            "(o AND a < 1 AND p) OR (p AND q AND o) OR (s IS NULL AND o AND p)",
            "o AND p AND (a < 1 OR q OR s IS NULL)",
        ),
        // An arm left with nothing: the `OR` dropped.
        ("o OR (o AND p)", "o"),
        ("(o AND p) OR (p AND o)", "o AND p"),
        ("(a = 1 AND b = 2) OR a = 1", "a = 1"),
        // A factor that can fail, first in every arm, on one source.
        (
            "(a / b = 1 AND c = 1) OR (a / b = 1 AND c = 2)",
            "a / b = 1 AND c IN (1, 2)",
        ),
        (
            "(a / b = 1 AND c / b = 2 AND o) OR (a / b = 1 AND c / b = 2 AND p)",
            "a / b = 1 AND c / b = 2 AND (o OR p)",
        ),
        // An `OR` of one column.
        ("a = 1 OR a IN (2, 3)", "a IN (1, 2, 3)"),
        ("1 = a OR a = 2 OR 3 = a", "a IN (1, 2, 3)"),
        ("a = 1 OR a = NULL", "a IN (1, NULL)"),
        ("a = 1 OR a = 1.5", "a IN (1, 1.5)"),
        ("a IN () OR a = 2", "a IN (2)"),
        (
            "s = 'x' OR s = 'y' COLLATE nocase",
            "s IN ('x', 'y' COLLATE nocase)",
        ),
        ("r = 1 OR r = 2.5", "r IN (1, 2.5)"),
        ("o = TRUE OR o = FALSE", "o IN (TRUE, FALSE)"),
        // Not taken: each stays as it was written.
        ("a = 1 OR b = 2", "a = 1 OR b = 2"),
        ("a < 5 OR a > 10", "a < 5 OR a > 10"),
        ("a = 1 OR (a = 2 AND b = 1)", "a = 1 OR (a = 2 AND b = 1)"),
        ("a = b OR a = 1", "a = b OR a = 1"),
        ("a IN (1, b) OR a = 2", "a IN (1, b) OR a = 2"),
        ("a NOT IN (1) OR a = 2", "a NOT IN (1) OR a = 2"),
        ("a = 1 OR a + 0 = 2", "a = 1 OR a + 0 = 2"),
        ("a <> 1 OR a = 2", "a <> 1 OR a = 2"),
        ("a IS NULL OR a = 1", "a IS NULL OR a = 1"),
        // A factor that can fail, not first in every arm.
        (
            "(c = 1 AND a / b = 1) OR (c = 2 AND a / b = 1)",
            "(c = 1 AND a / b = 1) OR (c = 2 AND a / b = 1)",
        ),
        (
            "(a / b = 1 AND c = 1) OR (c = 2 AND a / b = 1)",
            "(a / b = 1 AND c = 1) OR (c = 2 AND a / b = 1)",
        ),
        // Not first in one arm of three.
        (
            "(a / b = 1 AND o) OR (a / b = 1 AND p) OR (q AND a / b = 1)",
            "(a / b = 1 AND o) OR (a / b = 1 AND p) OR (q AND a / b = 1)",
        ),
        // An operand written twice in one arm and once in another is a factor once; twice in
        // each, twice.
        (
            "(a = 1 AND a = 1 AND o) OR (a = 1 AND p)",
            "a = 1 AND ((a = 1 AND o) OR p)",
        ),
        (
            "(a = 1 AND a = 1 AND o) OR (a = 1 AND a = 1 AND p)",
            "a = 1 AND a = 1 AND (o OR p)",
        ),
        // The same factor in one collation, and not in two.
        (
            "(s = 'x' COLLATE nocase AND o) OR (s = 'x' COLLATE nocase AND p)",
            "s = 'x' COLLATE nocase AND (o OR p)",
        ),
        (
            "(s = 'x' COLLATE nocase AND o) OR (s = 'x' AND p)",
            "(s = 'x' COLLATE nocase AND o) OR (s = 'x' AND p)",
        ),
        // The same form written the other way round is not the same.
        (
            "(a = b AND c = 1) OR (b = a AND c = 2)",
            "(a = b AND c = 1) OR (b = a AND c = 2)",
        ),
    ];
    for (written, becomes) in cases {
        assert_becomes(&tx, written, becomes);
    }
    // An arm that holds an `OR`: no operand of it is a factor, and it stays whole, where the
    // text of the same form parses as one `OR` of three.
    let nested = "(o AND a = 1) OR (o AND (b = 2 OR o))";
    let got = filter_of(&tx, "w", nested, &Choices::default());
    let [Bound::Column(6), Bound::Logical { operands, .. }] = got.as_slice() else {
        panic!("{got:?}");
    };
    assert!(
        matches!(operands.as_slice(), [Bound::Compare { .. }, Bound::Logical { operands, .. }]
            if operands.len() == 2),
        "{got:?}"
    );
    // A subquery is never the same as anything: no factor, and the `OR` left whole.
    let subquery = "(a = (SELECT b FROM w WHERE id = 1) AND c = 1) \
                    OR (a = (SELECT b FROM w WHERE id = 1) AND c = 2)";
    let got = filter_of(&tx, "w", subquery, &Choices::default());
    assert!(
        matches!(got.as_slice(), [Bound::Logical { operands, .. }] if operands.len() == 2),
        "{got:?}"
    );
    // The reference, and the rewrites turned off with the reads chosen, as written.
    let written = "(a = 1 AND b = 2) OR (a = 1 AND b = 3)";
    let off = Choices {
        rewrites: Rewrites::Off,
        ..Choices::default()
    };
    for choices in [held(), off] {
        let got = filter_of(&tx, "w", written, &choices);
        assert!(matches!(got.as_slice(), [Bound::Logical { .. }]), "{got:?}");
    }
}

/// Section 5's two equivalences, each row evaluated both ways from three BOOLEAN columns:
/// `(o AND p) OR (o AND q)` and `o AND (p OR q)` over the 27 rows of TRUE, FALSE and NULL,
/// and `o OR (o AND p)` and `o` over the 9; the rewritten form evaluated as the plan has
/// it, the written one as the reference does.
#[test]
fn the_factor_rule_holds_its_rows() {
    let (_c, _magoi, db) = setup_tables("sql_conditions_factor_rows");
    make(&db, &[W]);
    let tx = db.begin().unwrap();
    let collations = tx.db().collations().clone();
    let env = Env::plain(&collations);
    let truths = [Value::Boolean(true), Value::Boolean(false), Value::Null];
    let row = |o: &Value, p: &Value, q: &Value| {
        let mut row = vec![Value::Null; 9];
        row[0] = Value::Integer(1);
        (row[6], row[7], row[8]) = (o.clone(), p.clone(), q.clone());
        row
    };
    let value = |conjuncts: &[Bound], row: &[Value]| {
        // The conjuncts' `AND`, as the filter evaluates them.
        let all = match conjuncts {
            [one] => one.clone(),
            many => Bound::Logical {
                op: sqlparse::ast::LogicalOp::And,
                operands: many.to_vec(),
            },
        };
        eval(&all, row, &env).unwrap().into_owned()
    };
    let shapes = [
        ("(o AND p) OR (o AND q)", "o AND (p OR q)", 27),
        ("o OR (o AND p)", "o", 9),
    ];
    for (written, becomes, n) in shapes {
        assert_becomes(&tx, written, becomes);
        let rewritten = filter_of(&tx, "w", written, &Choices::default());
        let reference = filter_of(&tx, "w", written, &held());
        let mut rows = 0;
        for o in &truths {
            for p in &truths {
                let qs: &[Value] = if n == 27 { &truths } else { &truths[..1] };
                for q in qs {
                    let row = row(o, p, q);
                    assert_eq!(
                        value(&rewritten, &row),
                        value(&reference, &row),
                        "{written} at {o:?}, {p:?}, {q:?}"
                    );
                    rows += 1;
                }
            }
        }
        assert_eq!(rows, n);
    }
}

/// A factor that can fail: taken from the first place on one source, and the statement
/// gives the reference's rows; never from the second, nor in a join, nor put after its
/// `OR`, each of which would fail where the reference runs.
#[test]
fn a_factor_that_can_fail() {
    let (_c, _magoi, db) = setup_tables("sql_conditions_factor_fails");
    make(
        &db,
        &[
            W,
            "CREATE TABLE v (id INTEGER PRIMARY KEY, a INTEGER)",
            "INSERT INTO w VALUES (1, 0, 0, 3, 0.0, 'x', FALSE, FALSE, TRUE), \
             (2, 1, 1, 1, 1.0, 'y', TRUE, TRUE, FALSE), (3, 2, 1, 2, 2.0, NULL, TRUE, FALSE, NULL)",
        ],
    );
    let mut tx = db.begin().unwrap();
    let both = |tx: &mut Tx<Sim>, text: &str, choices: &Choices| {
        let rows = |tx: &mut Tx<Sim>, choices: &Choices| {
            let plan = plan_with(tx, text, choices);
            exec::run_with(tx, plan, 0).map(|r| sorted(r.rows().to_vec()))
        };
        let reference = rows(tx, &held()).unwrap_or_else(|e| panic!("{text}: {e:?}"));
        let got = rows(tx, choices).unwrap_or_else(|e| panic!("{text}: {e:?}"));
        assert_eq!(got, reference, "{text}");
        got
    };
    // First in every arm: taken, and the rows are the reference's.
    let first = "SELECT id FROM w WHERE (a / c = 1 AND b = 1) OR (a / c = 1 AND b = 2)";
    assert_becomes(
        &tx,
        "(a / c = 1 AND b = 1) OR (a / c = 1 AND b = 2)",
        "a / c = 1 AND b IN (1, 2)",
    );
    assert_eq!(
        both(&mut tx, first, &Choices::default()),
        [[Value::Integer(2)], [Value::Integer(3)]]
    );
    // Second: the row of `b = 0` and `c = 3` never reaches it in the `OR`.
    let second = "SELECT id FROM w WHERE (c = 1 AND a / b = 1) OR (c = 2 AND a / b = 1)";
    assert_becomes(
        &tx,
        "(c = 1 AND a / b = 1) OR (c = 2 AND a / b = 1)",
        "(c = 1 AND a / b = 1) OR (c = 2 AND a / b = 1)",
    );
    assert_eq!(
        both(&mut tx, second, &Choices::default()),
        [[Value::Integer(2)]]
    );
    // A factor that cannot fail, before its `OR`: the row it refuses never reaches the
    // `OR`, whose arms would fail there.
    let before = "SELECT id FROM w WHERE (o AND a / b = 1) OR (o AND a / b = 2)";
    assert_becomes(
        &tx,
        "(o AND a / b = 1) OR (o AND a / b = 2)",
        "o AND (a / b = 1 OR a / b = 2)",
    );
    assert_eq!(
        both(&mut tx, before, &Choices::default()),
        [[Value::Integer(2)], [Value::Integer(3)]]
    );
    // In a join, first in every arm: `v` has no row, so the `OR`, which reads both, is
    // never reached, and no factor of `w` alone that can fail is taken.
    let joined =
        "SELECT w.id FROM w, v WHERE (1 / w.b = 1 AND v.a = 1) OR (1 / w.b = 1 AND v.a = 2)";
    let written = Choices {
        order: LoopOrder::Written,
        ..Choices::default()
    };
    assert_eq!(both(&mut tx, joined, &written), Vec::<Vec<Value>>::new());
    // One that cannot fail is taken there, and placed at `w`.
    let taken = "SELECT w.id FROM w, v WHERE (w.o AND v.a = 1) OR (w.o AND v.a = 2)";
    let Node::Join { steps, .. } = plan_with(&tx, taken, &written).0 else {
        panic!("{taken}: not a join");
    };
    assert!(
        matches!(
            &steps[0].read,
            crate::sql::plan::Reading::Held {
                filter: Some(Bound::Column(6)),
                ..
            }
        ),
        "{steps:?}"
    );
}

/// `Bound::fails`: never for the forms section 5 lists, over operands that cannot fail;
/// for every other form, and for a listed one over one that can.
#[test]
fn which_forms_can_fail() {
    let (_c, _magoi, db) = setup_tables("sql_conditions_fails");
    make(&db, &[W]);
    let tx = db.begin().unwrap();
    let never = [
        "a",
        "1",
        "NULL",
        "NOT o",
        "o AND p OR q",
        "a = 1",
        "s < 'x' COLLATE nocase",
        "a = r",
        "(a, b) = (1, 2)",
        "a BETWEEN b AND 3",
        "a NOT BETWEEN 1 AND r",
        "a IN (1, b, NULL)",
        "a NOT IN (r)",
        "s IS NULL",
        "o IS NOT TRUE",
        "(a = 1) IS FALSE",
    ];
    for form in never {
        let bound = items(&tx, "w", &[form]);
        assert!(!bound[0].fails(), "{form}");
    }
    let can = [
        "-a",
        "a + 1",
        "a / b = 1",
        "CAST(s AS INTEGER) = 1",
        "abs(a) = 1",
        "s LIKE 'x%'",
        "s LIKE s",
        "a = (SELECT b FROM w WHERE id = 1)",
        "EXISTS (SELECT 1 FROM w)",
        "a IN (SELECT b FROM w)",
        "a > ANY (SELECT b FROM w)",
        "(a, b) < (1, 2)",
        "(a, b) IN ((1, 2))",
        "(a, b) BETWEEN (1, 2) AND (3, 4)",
        "(a / b = 1) IS TRUE",
        // It evaluates nothing, and is not told apart.
        "(a / b) IN ()",
        "NOT (a + 1 = 2)",
        "o AND a / b = 1",
        "a IN (1, b + 1)",
        "a BETWEEN 1 AND b * 2",
        "(a / b) IS NULL",
    ];
    for form in can {
        let bound = items(&tx, "w", &[form]);
        assert!(bound[0].fails(), "{form}");
    }
    // A captured value cannot fail: an inner `WHERE` as its subquery holds it.
    for (form, fails) in [("x.a = w.b", false), ("x.a = w.b + 1", true)] {
        let text = format!("SELECT (SELECT x.b FROM w x WHERE {form} LIMIT 1) FROM w");
        let Node::Query { output, .. } = plan_with(&tx, &text, &held()).0 else {
            panic!("{text}: not a query of one source");
        };
        let Node::Query {
            filter: Some(filter),
            ..
        } = &super::support::subquery_of(&output[0].value).node
        else {
            panic!("{text}: a subquery with a filter");
        };
        assert!(format!("{filter:?}").contains("Outer("), "{filter:?}");
        assert_eq!(filter.fails(), fails, "{form}");
    }
}

/// The conditions `inferred` makes of the `WHERE` written `where_text` on `w`, as bound,
/// and the class of each of its conjuncts.
#[track_caller]
fn infer(tx: &Tx<Sim>, where_text: &str) -> (Vec<(Bound, Kind)>, Vec<Option<usize>>) {
    let written = filter_of(tx, "w", where_text, &held());
    let scope: Vec<&Bound> = written.iter().collect();
    let made = inferred(&scope);
    let list = made
        .inferred
        .into_iter()
        .map(|i| (i.bound, i.kind))
        .collect();
    (list, made.classes)
}

/// Asserts that the conditions inferred from `where_text` are, in order, the same as the
/// conjuncts of `want` (`""` for none).
#[track_caller]
fn assert_infers(tx: &Tx<Sim>, where_text: &str, want: &str) {
    let (got, _) = infer(tx, where_text);
    let want = if want.is_empty() {
        Vec::new()
    } else {
        filter_of(tx, "w", want, &held())
    };
    assert!(
        got.len() == want.len() && got.iter().zip(&want).all(|((a, _), b)| a.same(b)),
        "{where_text}\n  inferred {got:?}\n  not {want:?}"
    );
}

/// Section 8, by `inferred` over a `WHERE` as bound: a copy of each form of a condition of
/// constants, a captured value's among them; the classes and the equalities between their
/// members; none in another collation, from an INTEGER to a REAL, of a subquery, or one
/// the scope holds.
#[test]
fn what_an_equality_carries() {
    let (_c, _magoi, db) = setup_tables("sql_conditions_inferred");
    make(
        &db,
        &[
            W,
            "CREATE TABLE x2 (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, s TEXT, s2 TEXT, n TEXT COLLATE nocase)",
        ],
    );
    let tx = db.begin().unwrap();
    let cases = [
        // Each form, copied to the other member.
        ("a = b AND a = 5", "b = 5"),
        ("a = b AND 5 = a", "5 = b"),
        ("a = b AND a < 5", "b < 5"),
        ("a = b AND a <= 5", "b <= 5"),
        ("a = b AND 5 > a", "5 > b"),
        ("a = b AND a >= 5", "b >= 5"),
        ("a = b AND a BETWEEN 1 AND 5", "b BETWEEN 1 AND 5"),
        ("a = b AND a IN (1, 2, NULL)", "b IN (1, 2, NULL)"),
        ("a = b AND b = 1.5", "a = 1.5"),
        ("b = a AND a = 5", "b = 5"),
        // A class of three, a condition on each member copied to the other two, and
        // the equality no one wrote.
        (
            "a = b AND b = c AND a = 5 AND c IN (1, 2)",
            "b = 5 AND c = 5 AND a IN (1, 2) AND b IN (1, 2) AND a = c",
        ),
        // Two classes of one type are two.
        ("a = b AND c = id AND a = 1", "b = 1"),
        // In a TEXT class, only a condition in the class's collation.
        ("s = s COLLATE nocase", ""),
        ("o = p AND o", ""),
        // Not carried: none the scope holds, nor of a column a comparison of another type.
        ("a = b AND a = 5 AND b = 5", ""),
        ("a = r AND a = 1", ""),
        ("a = b AND a <> 5", ""),
        ("a = b AND a NOT IN (1, 2)", ""),
        ("a = b AND a NOT BETWEEN 1 AND 2", ""),
        ("a = b AND a + 0 = 5", ""),
        ("a = b AND a IS NULL", ""),
        ("a = b AND a = (SELECT b FROM w WHERE id = 1)", ""),
        ("a = b AND a IN (SELECT b FROM w)", ""),
        ("a = b AND a BETWEEN c AND 5", ""),
        ("a = b + 1 AND a = 5", ""),
        ("a = a AND a = 5", ""),
        ("a = b OR a = 5", ""),
    ];
    for (written, want) in cases {
        assert_infers(&tx, written, want);
    }
    // Two collations: an equality in `nocase` carries a `nocase` condition, not a binary
    // one; one in binary carries a binary one.
    let collated = |w: &str| {
        let text = format!("SELECT * FROM x2 WHERE {w}");
        let Node::Query { filter, .. } = plan_with(&tx, &text, &held()).0 else {
            panic!("{text}");
        };
        let written = conjuncts(filter.unwrap());
        let scope: Vec<&Bound> = written.iter().collect();
        let got: Vec<Bound> = inferred(&scope)
            .inferred
            .into_iter()
            .map(|i| i.bound)
            .collect();
        (got, written)
    };
    let (got, _) = collated("s = s2 COLLATE nocase AND s = 'x'");
    assert!(got.is_empty(), "{got:?}");
    let (got, _) = collated("s = s2 COLLATE nocase AND s = 'x' COLLATE nocase");
    assert!(
        matches!(got.as_slice(), [Bound::Compare { left, by: By::Index(Some(c)), .. }]
            if **left == Bound::Column(4) && c == "nocase"),
        "{got:?}"
    );
    let (got, _) = collated("s = s2 AND s = 'x'");
    assert_eq!(got.len(), 1, "{got:?}");
    // A condition of several comparisons is carried where every one is in the collation.
    for (written, carried) in [
        ("s = s2 AND s IN ('x', 'y')", 1),
        ("s = s2 AND s IN ('x', 'y' COLLATE nocase)", 0),
        ("s = s2 AND s BETWEEN 'a' AND 'b'", 1),
        ("s = s2 AND s BETWEEN 'a' AND 'b' COLLATE nocase", 0),
        ("s = s2 AND s BETWEEN 'a' COLLATE nocase AND 'b'", 0),
        (
            "s = s2 COLLATE nocase AND s IN ('x' COLLATE nocase, 'y' COLLATE nocase)",
            1,
        ),
        (
            "s = s2 COLLATE nocase AND s IN ('x' COLLATE nocase, 'y')",
            0,
        ),
    ] {
        let (got, _) = collated(written);
        assert_eq!(got.len(), carried, "{written}: {got:?}");
    }
    let (got, _) = collated("s = n COLLATE binary AND n = 'x'");
    assert!(
        got.is_empty(),
        "a nocase condition through a binary equality: {got:?}"
    );
    // The classes, and what each inferred condition came from.
    let (got, classes) = infer(&tx, "a = b AND c = id AND b = c AND a = 5 AND o = p");
    assert_eq!(classes, [Some(0), Some(0), Some(0), None, Some(1)]);
    let kinds: Vec<Kind> = got.iter().map(|(_, k)| *k).collect();
    assert_eq!(
        kinds,
        [
            Kind::Copy { of: 3, class: 0 },
            Kind::Copy { of: 3, class: 0 },
            Kind::Copy { of: 3, class: 0 },
            Kind::Equality { class: 0 },
            Kind::Equality { class: 0 },
            Kind::Equality { class: 0 },
        ]
    );
}

/// Section 8 through the planner, on one table: the opening's example, a read an inferred
/// condition opens, a captured value copied into a made read, and an inferred condition
/// no index answers absent from the plan; every written conjunct the read does not answer
/// still in the filter; the rows the reference's.
#[test]
fn inferred_conditions_on_one_table() {
    let (_c, _magoi, db) = setup_tables("sql_conditions_inferred_plans");
    make(
        &db,
        &[
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, age INTEGER, boss INTEGER)",
            "CREATE INDEX users_boss ON users (boss)",
            "CREATE TABLE f (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER)",
            "CREATE INDEX f_a ON f (a)",
            "INSERT INTO users VALUES (1, 'ann', 30, 2), (2, 'bob', 40, 2), (3, 'cy', 50, 1)",
            "INSERT INTO f VALUES (1, 1, 1, 9), (2, 2, 2, 9), (3, 3, 2, 9), (4, 2, 2, 8)",
        ],
    );
    let mut tx = db.begin().unwrap();
    // The opening's second example: the primary key read at the inferred point, the
    // written conditions it stood for kept.
    let text = "SELECT id FROM users WHERE id = boss AND boss = 2";
    let (access, filter) = access_and_filter(&tx, text);
    assert!(
        matches!(&access, Access::Index { index, ranges, .. } if index == "users_pkey" && ranges.len() == 1),
        "{access:?}"
    );
    let want = filter_of(&tx, "users", "id = boss AND boss = 2", &held());
    let kept = conjuncts(filter.unwrap());
    assert!(
        kept.len() == 2 && kept.iter().zip(&want).all(|(a, b)| a.same(b)),
        "{kept:?}"
    );
    let (rows, reads) = read(&mut tx, text, &Choices::default());
    assert_eq!((rows, reads), (vec![vec![Value::Integer(2)]], (1, 0)));
    // A copy that no index answers is not in the plan: `c = 9` from `c = b AND b = 9`.
    for text in [
        "SELECT id FROM f WHERE c = b AND b = 2",
        "SELECT id FROM f WHERE b = 2 AND c = b",
    ] {
        let (access, filter) = access_and_filter(&tx, text);
        assert_eq!(access, Access::Scan, "{text}");
        assert_eq!(conjuncts(filter.unwrap()).len(), 2, "{text}");
    }
    // A copy an index answers: `a = 2` from `a = b AND b = 2`, read through `f_a`, the
    // written ones kept.
    let text = "SELECT id FROM f WHERE a = b AND b = 2";
    let (access, filter) = access_and_filter(&tx, text);
    assert!(
        matches!(&access, Access::Index { index, .. } if index == "f_a"),
        "{access:?}"
    );
    assert_eq!(conjuncts(filter.unwrap()).len(), 2);
    let (rows, reads) = read(&mut tx, text, &Choices::default());
    assert_eq!(
        (sorted(rows), reads),
        (
            vec![vec![Value::Integer(2)], vec![Value::Integer(4)]],
            (2, 0)
        )
    );
    let (reference, _) = read(&mut tx, text, &held());
    assert_eq!(
        sorted(reference),
        [[Value::Integer(2)], [Value::Integer(4)]]
    );
    // A copy the read does not answer, beside a written condition that picks the index
    // (`h_b` before `h_a`, the first of equal ones): not in the filter.
    make(
        &db,
        &[
            "CREATE TABLE h (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER)",
            "CREATE INDEX h_b ON h (b)",
            "CREATE INDEX h_a ON h (a)",
            "INSERT INTO h VALUES (1, 2, 2), (2, 1, 2), (3, 2, 1)",
        ],
    );
    let mut tx = db.begin().unwrap();
    let text = "SELECT id FROM h WHERE a = b AND b = 2";
    let (access, filter) = access_and_filter(&tx, text);
    assert!(
        matches!(&access, Access::Index { index, .. } if index == "h_b"),
        "{access:?}"
    );
    let want = filter_of(&tx, "h", "a = b", &held());
    let kept = conjuncts(filter.unwrap());
    assert!(kept.len() == 1 && kept[0].same(&want[0]), "{kept:?}");
    assert_eq!(
        read(&mut tx, text, &Choices::default()).0,
        [[Value::Integer(1)]]
    );
    // A captured value copies as a constant does, into a made read's template.
    let text = "SELECT x.id FROM f x WHERE EXISTS (SELECT 1 FROM f WHERE f.a = f.b AND f.b = x.id)";
    let plan = plan_with(&tx, text, &Choices::default());
    let shown = format!("{plan:?}");
    assert!(shown.contains("Made { index: \"f_a\""), "{shown}");
    let rows = |tx: &mut Tx<Sim>, choices: &Choices| {
        let plan = plan_with(tx, text, choices);
        sorted(exec::run_with(tx, plan, 0).unwrap().rows().to_vec())
    };
    assert_eq!(rows(&mut tx, &Choices::default()), rows(&mut tx, &held()));
    assert_eq!(
        rows(&mut tx, &Choices::default()),
        [[Value::Integer(1)], [Value::Integer(2)]]
    );
    // A bound of a captured value as a point of one: `f.a < x.id`.
    let text = "SELECT x.id, (SELECT count(*) FROM f WHERE f.a = f.b AND f.b < x.id) FROM f x";
    let shown = format!("{:?}", plan_with(&tx, text, &Choices::default()));
    assert!(shown.contains("Made { index: \"f_a\""), "{shown}");
    let rows = |tx: &mut Tx<Sim>, choices: &Choices| {
        let plan = plan_with(tx, text, choices);
        sorted(exec::run_with(tx, plan, 0).unwrap().rows().to_vec())
    };
    let pair = |id: i64, n: i64| vec![Value::Integer(id), Value::Integer(n)];
    assert_eq!(rows(&mut tx, &Choices::default()), rows(&mut tx, &held()));
    assert_eq!(
        rows(&mut tx, &Choices::default()),
        [pair(1, 0), pair(2, 1), pair(3, 3), pair(4, 3)]
    );
    // Off, the reads chosen: no inference, `f` scanned.
    let off = Choices {
        rewrites: Rewrites::Off,
        ..Choices::default()
    };
    let plan = plan_with(&tx, "SELECT id FROM f WHERE a = b AND b = 2", &off);
    assert!(
        matches!(
            plan.0,
            Node::Query {
                access: Access::Scan,
                ..
            }
        ),
        "{plan:?}"
    );
}

/// Two TEXT columns of one collation, equal in another: a condition in their own is not
/// carried, so a read through the other's index loses no row that the equality keeps.
#[test]
fn no_copy_across_two_collations() {
    let (_c, _magoi, db) = setup_tables("sql_conditions_collations");
    make(
        &db,
        &[
            "CREATE TABLE y (id INTEGER PRIMARY KEY, s TEXT, s2 TEXT)",
            "CREATE INDEX y_s2 ON y (s2)",
            "INSERT INTO y VALUES (1, 'x', 'X'), (2, 'x', 'x'), (3, 'y', 'x')",
        ],
    );
    let mut tx = db.begin().unwrap();
    let text = "SELECT id FROM y WHERE s = s2 COLLATE nocase AND s = 'x'";
    let (access, _) = access_and_filter(&tx, text);
    assert_eq!(access, Access::Scan, "{access:?}");
    let (rows, _) = read(&mut tx, text, &Choices::default());
    assert_eq!(sorted(rows), [[Value::Integer(1)], [Value::Integer(2)]]);
    // In its own collation the equality carries it, and the index reads it.
    let text = "SELECT id FROM y WHERE s = s2 AND s = 'x'";
    let (access, _) = access_and_filter(&tx, text);
    assert!(
        matches!(&access, Access::Index { index, .. } if index == "y_s2"),
        "{access:?}"
    );
    let (rows, _) = read(&mut tx, text, &Choices::default());
    assert_eq!(sorted(rows), [[Value::Integer(2)]]);
}

/// Section 8's scopes, by the text of each plan (the order given, the reads chosen): an
/// inner join's `ON` and the `WHERE` are one scope; a `LEFT` join's `ON` is one alone, its
/// copy onto its own table read there and its copy onto the table before it never read;
/// the `WHERE` is carried into no `ON`, nor an `ON` into the `WHERE`; a `RIGHT` join's
/// `ON` alone, and with the inner join's before it, one scope, its copy onto the table it
/// keeps never read. Their rows are `outer`'s, against SQLite.
#[test]
fn each_scope_of_a_join() {
    let (_c, _magoi, db) = setup_tables("sql_conditions_scopes");
    let mut tx = db.begin().unwrap();
    super::joins::abc(&mut tx);
    run(&mut tx, "CREATE INDEX b_a ON b (a_id)").unwrap();
    run(&mut tx, "CREATE INDEX c_b ON c (b_id)").unwrap();
    let cases: [(&str, &[usize], &[&str]); 7] = [
        // The `LEFT` join's scope: `a.id = 1` copied onto `a` waits before the group, and
        // is never read; `a` is scanned.
        (
            "SELECT a.id, b.id FROM a LEFT JOIN b ON b.a_id = a.id AND b.a_id = 1",
            &[0, 1],
            &[
                "join",
                "  scan a",
                "  fill with NULLs",
                "    hold b",
                "      index b_a: a_id = 1",
                "      joining: b.a_id = a.id",
                "output: id INTEGER = a.id, id INTEGER = b.id",
            ],
        ),
        // `b.id = 2`, copied inside the group, read there.
        (
            "SELECT a.id, b.id FROM a LEFT JOIN b ON b.id = a.id AND a.id = 2",
            &[0, 1],
            &[
                "join",
                "  scan a",
                "  fill with NULLs",
                "    before: a.id = 2",
                "    hold b",
                "      index b_pkey: id = 2",
                "      joining: b.id = a.id",
                "output: id INTEGER = a.id, id INTEGER = b.id",
            ],
        ),
        // The `WHERE`'s `a.id = 2` carried into no `ON`: `b` read whole.
        (
            "SELECT a.id, b.id FROM a LEFT JOIN b ON b.id = a.id WHERE a.id = 2",
            &[0, 1],
            &[
                "join",
                "  search a",
                "    index a_pkey: id = 2",
                "    ids: sorted",
                "  fill with NULLs",
                "    hold b",
                "      joining: b.id = a.id",
                "output: id INTEGER = a.id, id INTEGER = b.id",
            ],
        ),
        // Nor an `ON`'s `b.a_id = a.id` into the `WHERE`: nothing inferred.
        (
            "SELECT a.id, b.id FROM a LEFT JOIN b ON b.a_id = a.id WHERE b.a_id = 1",
            &[0, 1],
            &[
                "join",
                "  scan a",
                "  fill with NULLs",
                "    hold b",
                "      joining: b.a_id = a.id",
                "    after: b.a_id = 1",
                "output: id INTEGER = a.id, id INTEGER = b.id",
            ],
        ),
        // An inner join's `ON` and the `WHERE`, one scope: `b.id = 2`, read first.
        (
            "SELECT a.id, b.id FROM a JOIN b ON b.id = a.id WHERE a.id = 2",
            &[1, 0],
            &[
                "join",
                "  search b",
                "    index b_pkey: id = 2",
                "    ids: sorted",
                "  lookup a",
                "    index a_pkey, for each outer row: id = b.id",
                "    filter: a.id = 2",
                "output: id INTEGER = a.id, id INTEGER = b.id",
            ],
        ),
        // A `RIGHT` join's scope: `a.id = 3` read in the group, `b.id = 3` before it.
        (
            "SELECT a.id, b.id FROM a RIGHT JOIN b ON b.id = a.id AND b.id = 3",
            &[1, 0],
            &[
                "join",
                "  scan b",
                "  fill with NULLs",
                "    before: b.id = 3",
                "    hold a",
                "      index a_pkey: id = 3",
                "      joining: b.id = a.id",
                "output: id INTEGER = a.id, id INTEGER = b.id",
            ],
        ),
        // A `RIGHT` join after an inner one, their `ON`s one scope: `c.b_id = 1`, copied
        // onto the table kept, never read; `c` is scanned.
        (
            "SELECT a.id, b.id, c.id FROM a JOIN b ON b.a_id = a.id \
             RIGHT JOIN c ON c.b_id = b.id AND b.id = 1",
            &[2, 0, 1],
            &[
                "join",
                "  scan c",
                "  fill with NULLs",
                "    hold a",
                "    hold b",
                "      index b_pkey: id = 1",
                "      joining: b.a_id = a.id AND c.b_id = b.id",
                "output: id INTEGER = a.id, id INTEGER = b.id, id INTEGER = c.id",
            ],
        ),
    ];
    // Stage 1's scopes alone: the proofs lend the `WHERE` to an `ON` and make an outer
    // join the `WHERE` refuses the NULLs of an inner one (`docs/sql-proofs-plan.md`,
    // sections 13 and 14).
    for (text, order, lines) in cases {
        let choices = Choices {
            rewrites: Rewrites::Conditions,
            ..super::joins::given(order, Reads::Chosen)
        };
        let plan = plan_with(&tx, text, &choices);
        assert_eq!(
            super::support::check_text(&plan),
            lines.join("\n"),
            "\n{text}"
        );
    }
}

/// "After the review" of the plan: in a join an inferred condition at a table is applied
/// there, by a read or as a conjunct of the table's `filter` or `joining`, where nothing
/// applied before implies it, so that the rows the estimate counts on it keeping are
/// kept; where another of its family, or of its class, is applied first, it is left out.
/// On columns with no index, so that no read takes one: a copy filters the table read
/// first, and is left out of a later table; an inferred equality joins a table held
/// between the two it was inferred from, which would else be a product, and is left out
/// where a written one joins the table. Each statement's rows are the reference's.
#[test]
fn an_inferred_condition_is_applied_where_it_counts() {
    let (_c, _magoi, db) = setup_tables("sql_conditions_applied");
    let mut tx = db.begin().unwrap();
    super::joins::abc(&mut tx);
    run(&mut tx, "INSERT INTO b VALUES (5, 3, 10), (6, 3, 20)").unwrap();
    run(
        &mut tx,
        "INSERT INTO c VALUES (5, 5, 10), (6, 5, 10), (7, 6, 30)",
    )
    .unwrap();
    let copy = "SELECT a.id, b.id FROM a JOIN b ON b.y = a.x WHERE b.y = 10";
    let chain = "SELECT a.id, b.id, c.id FROM a, c, b WHERE a.x = b.y AND b.y = c.z";
    let cases: [(&str, &[usize], &[&str]); 4] = [
        // `a.x = 10`, copied, filters `a`, read first.
        (
            copy,
            &[0, 1],
            &[
                "join",
                "  scan a",
                "    filter: a.x = 10",
                "  hold b",
                "    filter: b.y = 10",
                "    joining: b.y = a.x",
                "output: id INTEGER = a.id, id INTEGER = b.id",
            ],
        ),
        // Read after `b`, which the written condition filters, `a` is joined to it, and
        // the copy says nothing more.
        (
            copy,
            &[1, 0],
            &[
                "join",
                "  scan b",
                "    filter: b.y = 10",
                "  hold a",
                "    joining: b.y = a.x",
                "output: id INTEGER = a.id, id INTEGER = b.id",
            ],
        ),
        // `a.x = c.z`, inferred, joins `c` to `a` where `b` is read after them.
        (
            chain,
            &[0, 1, 2],
            &[
                "join",
                "  scan a",
                "  hold c",
                "    joining: a.x = c.z",
                "  hold b",
                "    joining: a.x = b.y AND b.y = c.z",
                "output: id INTEGER = a.id, id INTEGER = b.id, id INTEGER = c.id",
            ],
        ),
        // Read last, `c` is joined by the written equality, and the inferred one is left
        // out.
        (
            chain,
            &[0, 2, 1],
            &[
                "join",
                "  scan a",
                "  hold b",
                "    joining: a.x = b.y",
                "  hold c",
                "    joining: b.y = c.z",
                "output: id INTEGER = a.id, id INTEGER = b.id, id INTEGER = c.id",
            ],
        ),
    ];
    for (text, order, lines) in cases {
        let choices = super::joins::given(order, Reads::Chosen);
        let plan = plan_with(&tx, text, &choices);
        assert_eq!(
            super::support::check_text(&plan),
            lines.join(
                "
"
            ),
            "
{text} {order:?}"
        );
        let mut rows_by = |choices: &Choices| {
            let rows = super::support::rows_with(&mut tx, text, choices, 16, u64::MAX);
            super::joins::sorted(rows.unwrap())
        };
        let rows = rows_by(&choices);
        let reference = rows_by(&held());
        assert!(!rows.is_empty(), "{text}");
        assert_eq!(rows, reference, "{text} {order:?}");
    }
}

/// The `HAVING` and the filter of a grouped query's plan, and its access.
#[track_caller]
fn grouped(tx: &Tx<Sim>, text: &str, choices: &Choices) -> (Access, Option<Bound>, Option<Bound>) {
    match plan_with(tx, text, choices).0 {
        Node::Query {
            access,
            filter,
            group: Some(group),
            ..
        } => (access, filter, group.having),
        other => panic!("{text}: not a grouped query: {other:?}"),
    }
}

/// Section 10: a conjunct of a `HAVING` that reads one key's column bare, and constants,
/// by a comparison, a `BETWEEN`, an `IN` or an `IS NULL`, negated or not, for TEXT in the
/// key's collation, moves to the `WHERE`, where an index answers it; the rest stay. Each
/// statement's rows are the reference's. A group of `'A'` and `'a'` under `nocase`,
/// compared in `binary`, must not move: the group shows `'A'`, and `'a'` alone would be
/// kept. With no `GROUP BY`, the one group, nothing moves.
#[test]
fn a_having_on_a_key() {
    let (_c, _magoi, db) = setup_tables("sql_conditions_having");
    make(
        &db,
        &[
            "CREATE TABLE g (id INTEGER PRIMARY KEY, k INTEGER, s TEXT COLLATE nocase, \
             v INTEGER, o BOOLEAN)",
            "CREATE INDEX g_k ON g (k)",
            "CREATE INDEX g_s ON g (s)",
            "INSERT INTO g VALUES (1, 1, 'A', 10, TRUE), (2, 1, 'a', 20, FALSE), \
             (3, 2, 'b', 30, NULL), (4, NULL, 'B', 40, TRUE), (5, 2, NULL, 50, FALSE)",
        ],
    );
    let mut tx = db.begin().unwrap();
    // Moved: the `HAVING` left, and the read through the key's index.
    let moves: [(&str, Option<&str>, &str); 9] = [
        // Negated, and through an alias of the bare column.
        (
            "SELECT k, count(*) FROM g GROUP BY k HAVING k NOT BETWEEN 2 AND 5",
            None,
            "scan",
        ),
        (
            "SELECT k AS key, count(*) FROM g GROUP BY key HAVING key = 1",
            None,
            "g_k",
        ),
        (
            "SELECT k, count(*) FROM g GROUP BY k HAVING k = 1",
            None,
            "g_k",
        ),
        (
            "SELECT k, count(*) FROM g GROUP BY k HAVING 1 = k",
            None,
            "g_k",
        ),
        (
            "SELECT k, count(*) FROM g GROUP BY k HAVING k IS NULL",
            None,
            "g_k",
        ),
        (
            "SELECT k, count(*) FROM g GROUP BY k HAVING k BETWEEN 1 AND 1 AND count(*) > 1",
            Some("count(*) > 1"),
            "g_k",
        ),
        (
            "SELECT k, count(*) FROM g GROUP BY k HAVING k NOT IN (2)",
            None,
            "scan",
        ),
        (
            "SELECT s, count(*) FROM g GROUP BY s HAVING s = 'a'",
            None,
            "g_s",
        ),
        (
            "SELECT k, s, sum(v) FROM g GROUP BY k, s HAVING s IS NOT NULL AND k > 1",
            None,
            "g_k",
        ),
    ];
    for (text, left, index) in moves {
        let (access, filter, having) = grouped(&tx, text, &Choices::default());
        assert_eq!(having.is_some(), left.is_some(), "{text}: {having:?}");
        match (&access, index) {
            // No index answers `k NOT IN (2)`: the `WHERE` holds it.
            (Access::Scan, "scan") => assert!(filter.is_some(), "{text}"),
            (Access::Index { index: read, .. }, want) => assert_eq!(read, want, "{text}"),
            other => panic!("{text}: {other:?}"),
        }
        let (rows, _) = read(&mut tx, text, &Choices::default());
        let (reference, _) = read(&mut tx, text, &held());
        assert_eq!(rows, reference, "{text}");
    }
    // Not moved: an aggregate, an expression, a column that is no key, a subquery, a
    // comparison of a TEXT key in another collation, and anything with no `GROUP BY`.
    let stays = [
        "SELECT k, count(*) FROM g GROUP BY k HAVING count(*) > 1",
        "SELECT k, count(*) FROM g GROUP BY k HAVING k + 0 = 1",
        "SELECT k, count(*) FROM g GROUP BY k HAVING v = 10",
        "SELECT k, count(*) FROM g GROUP BY k HAVING k = (SELECT k FROM g WHERE id = 1)",
        "SELECT k, count(*) FROM g GROUP BY k HAVING k IN (SELECT k FROM g)",
        "SELECT k, count(*) FROM g GROUP BY k HAVING max(v) = 20",
        "SELECT s, count(*) FROM g GROUP BY s HAVING s = 'a' COLLATE binary",
        "SELECT s, count(*) FROM g GROUP BY s COLLATE binary HAVING s = 'a'",
        "SELECT count(*) FROM g HAVING k IS NULL",
        // An alias of an expression; one comparison of several in another collation than the
        // key's; a BOOLEAN key bare.
        "SELECT k + 0 AS e, count(*) FROM g GROUP BY k HAVING e = 1",
        "SELECT s, count(*) FROM g GROUP BY s HAVING s IN ('a', 'b' COLLATE binary)",
        "SELECT s, count(*) FROM g GROUP BY s HAVING s BETWEEN 'a' AND 'b' COLLATE binary",
        "SELECT o, count(*) FROM g GROUP BY o HAVING o",
    ];
    for text in stays {
        let (access, filter, having) = grouped(&tx, text, &Choices::default());
        assert!(having.is_some() && filter.is_none(), "{text}");
        assert_eq!(access, Access::Scan, "{text}");
        let (rows, _) = read(&mut tx, text, &Choices::default());
        let (reference, _) = read(&mut tx, text, &held());
        assert_eq!(rows, reference, "{text}");
    }
    // The `nocase` group of `'A'` and `'a'` shows `'A'`, which `'a'` in `binary` is not:
    // no row; moved, `'a'` alone would be kept and shown.
    let text = "SELECT s, count(*) FROM g GROUP BY s HAVING s = 'a' COLLATE binary";
    assert_eq!(
        read(&mut tx, text, &Choices::default()).0,
        Vec::<Vec<Value>>::new()
    );
    let text = "SELECT s, count(*) FROM g WHERE s = 'a' COLLATE binary GROUP BY s";
    assert_eq!(
        read(&mut tx, text, &Choices::default()).0,
        [[Value::text("a"), Value::Integer(1)]]
    );
    // With no `GROUP BY`: the one group shows its first row, whose `k` is 1.
    let text = "SELECT count(*) FROM g HAVING k IS NULL";
    assert_eq!(
        read(&mut tx, text, &Choices::default()).0,
        Vec::<Vec<Value>>::new()
    );
    // Its rows: the key's entries alone (`docs/sql-new-reads-plan.md`, section 14), no row read,
    // the rows it refuses never reached.
    let text = "SELECT k, count(*) FROM g GROUP BY k HAVING k = 2";
    let (rows, reads) = read(&mut tx, text, &Choices::default());
    assert_eq!(
        (rows, reads),
        (vec![vec![Value::Integer(2), Value::Integer(2)]], (0, 0))
    );
}

/// A `HAVING` on a key compared with a captured value, in a subquery run for each row, moves as
/// one of constants does: the subquery's read is made from the value. One of a list that holds
/// the captured value, and one between it and a constant, too.
#[test]
fn a_having_on_a_key_of_a_captured_value() {
    let (_c, _magoi, db) = setup_tables("sql_conditions_having_captured");
    make(
        &db,
        &[
            "CREATE TABLE u (id INTEGER PRIMARY KEY)",
            "INSERT INTO u VALUES (1), (2), (3)",
            "CREATE TABLE o (id INTEGER PRIMARY KEY, user_id INTEGER, v INTEGER)",
            "CREATE INDEX o_user ON o (user_id)",
            "INSERT INTO o VALUES (1, 1, 5), (2, 1, 6), (3, 2, 7), (4, NULL, 8)",
        ],
    );
    let mut tx = db.begin().unwrap();
    for (having, counts) in [
        ("o.user_id = u.id", [Some(2), Some(1), None]),
        ("u.id = o.user_id AND count(*) > 1", [Some(2), None, None]),
        ("o.user_id BETWEEN u.id AND u.id", [Some(2), Some(1), None]),
        ("o.user_id IN (u.id, 9)", [Some(2), Some(1), None]),
    ] {
        let text = format!(
            "SELECT u.id, (SELECT count(*) FROM o GROUP BY o.user_id HAVING {having}) FROM u"
        );
        // Run for each row: the subquery no join.
        let merges = Choices {
            rewrites: Rewrites::Merges,
            ..Choices::default()
        };
        let plan = plan_with(&tx, &format!("EXPLAIN {text}"), &merges).to_string();
        assert!(
            plan.contains("index o_user, made when the read opens"),
            "{plan}"
        );
        let want: Vec<Vec<Value>> = (1..=3)
            .zip(counts)
            .map(|(id, n)| vec![Value::Integer(id), n.map_or(Value::Null, Value::Integer)])
            .collect();
        for choices in [merges, Choices::default(), held()] {
            assert_eq!(read(&mut tx, &text, &choices).0, want, "{text}");
        }
    }
}
