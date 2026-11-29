//! Row values (`docs/sql-row-values-plan.md`, sections 4 to 6, `rows`): the six
//! comparisons of two rows by hand over section 4's cases, `BETWEEN` and `IN` of a list;
//! the types and collations of a pair; the order of evaluation; a row `=` planned as the
//! `AND` of its pairs; the refusals, their texts, spans and order; each place an
//! expression stands, and each write. Subqueries of several columns: a row subquery,
//! `IN` of one and the quantified comparisons, against a reference written here and
//! against the same statements written with `EXISTS`; how often each is run.

use super::joins::without_spans;
use super::subqueries::assert_evaluation;
use super::support::{
    Sim, assert_invalid, assert_unsupported, at, first, query, run, setup_tables,
};
use crate::model::tables::{Tx, Type, Value};
use crate::sql::exec::note;
use crate::sql::{self, Error, Params};

/// The six operators, in the order of the cases' answers.
const OPS: [&str; 6] = ["=", "<>", "<", "<=", ">", ">="];

/// Two rows of `N` and their answer under each of [`OPS`].
type Case<const N: usize> = ([Option<i64>; N], [Option<i64>; N], &'static str);

/// Two rows of two and their answer under each of [`OPS`], by section 4's tables worked
/// by hand: `T`, `F` or `N` for NULL.
const TWO: [Case<2>; 10] = [
    // Every pair equal.
    ([Some(1), Some(2)], [Some(1), Some(2)], "TFFTFT"),
    // Decided at the second pair, then at the first, each way.
    ([Some(1), Some(2)], [Some(1), Some(3)], "FTTTFF"),
    ([Some(1), Some(2)], [Some(2), Some(0)], "FTTTFF"),
    ([Some(2), Some(0)], [Some(1), Some(5)], "FTFFTT"),
    // A NULL at the pair that decides the order; `=` is FALSE by its other pair.
    ([None, Some(1)], [Some(2), Some(0)], "FTNNNN"),
    // A NULL after the first pair, which is equal.
    ([Some(1), None], [Some(1), Some(3)], "NNNNNN"),
    // A NULL after the pair that decides.
    ([Some(1), None], [Some(2), Some(0)], "FTTTFF"),
    ([Some(2), None], [Some(1), Some(2)], "FTFFTT"),
    // NULLs alone, and a NULL on the right.
    ([None, None], [Some(1), Some(2)], "NNNNNN"),
    ([Some(1), Some(2)], [Some(1), None], "NNNNNN"),
];

/// Rows of three, as [`TWO`].
const THREE: [Case<3>; 6] = [
    (
        [Some(1), Some(2), None],
        [Some(1), Some(3), Some(0)],
        "FTTTFF",
    ),
    (
        [Some(1), Some(2), None],
        [Some(1), Some(2), Some(0)],
        "NNNNNN",
    ),
    (
        [Some(1), Some(2), Some(3)],
        [Some(1), Some(2), Some(3)],
        "TFFTFT",
    ),
    (
        [Some(1), Some(2), Some(3)],
        [Some(1), Some(2), Some(4)],
        "FTTTFF",
    ),
    (
        [Some(3), Some(2), Some(1)],
        [Some(3), Some(1), Some(9)],
        "FTFFTT",
    ),
    (
        [None, Some(1), Some(2)],
        [Some(5), Some(1), Some(3)],
        "FTNNNN",
    ),
];

fn answer(c: char) -> Value {
    match c {
        'T' => Value::Boolean(true),
        'F' => Value::Boolean(false),
        _ => Value::Null,
    }
}

fn literal(v: Option<i64>) -> String {
    v.map_or("NULL".to_string(), |i| i.to_string())
}

/// `(e1, e2, ...)`.
fn row(elements: &[String]) -> String {
    format!("({})", elements.join(", "))
}

#[track_caller]
fn exec(tx: &mut Tx<Sim>, text: &str) {
    if let Err(err) = run(tx, text) {
        panic!("{text}: {err:?}");
    }
}

/// The one value of the one row of `text`.
#[track_caller]
fn one(tx: &mut Tx<Sim>, text: &str) -> Value {
    let rows = query(tx, text);
    assert_eq!(rows.len(), 1, "{text}: {rows:?}");
    rows[0][0].clone()
}

/// `p (id, a, b, c, x, y, z)`, INTEGERs, and `one (id)` of one row; `f`, of each type,
/// TEXT of two collations; `t (a, b, c)` with an index on `(a, b)`, and `u` the same with
/// none.
fn setup(tx: &mut Tx<Sim>) {
    for text in [
        "CREATE TABLE p (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER, \
         x INTEGER, y INTEGER, z INTEGER)",
        "CREATE TABLE one (id INTEGER PRIMARY KEY)",
        "INSERT INTO one VALUES (1)",
        "CREATE TABLE f (id INTEGER PRIMARY KEY, i INTEGER, r REAL, s TEXT, \
         n TEXT COLLATE nocase, b BLOB, l BOOLEAN)",
        "INSERT INTO f VALUES (1, 1, 1.0, 'a', 'a', x'01', FALSE), \
         (2, 2, 2.5, 'A', 'A', x'02', TRUE), (3, NULL, NULL, NULL, NULL, NULL, NULL)",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER)",
        "CREATE INDEX t_ab ON t (a, b)",
        "INSERT INTO t VALUES (1, 1, 2, 10), (2, 1, NULL, 20), (3, 3, 4, 30), \
         (4, NULL, 2, 40), (5, 3, NULL, 50), (6, 0, NULL, 60), (7, 5, NULL, 70), \
         (8, 3, 5, 80), (9, NULL, NULL, 90)",
        "CREATE TABLE u (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER)",
        "INSERT INTO u SELECT * FROM t",
    ] {
        exec(tx, text);
    }
}

#[test]
fn the_six_comparisons_by_hand() {
    let (_c, _magoi, db) = setup_tables("sql_rows_compare");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // At a row: the values in the columns, so that nothing is folded.
    for (id, (l, r, _)) in TWO.iter().enumerate() {
        let values = [l[0], l[1], None, r[0], r[1], None].map(literal).join(", ");
        exec(&mut tx, &format!("INSERT INTO p VALUES ({id}, {values})"));
    }
    let items: Vec<String> = OPS.iter().map(|op| format!("(a, b) {op} (x, y)")).collect();
    let text = format!("SELECT {} FROM p ORDER BY id", items.join(", "));
    let got = query(&mut tx, &text);
    for (i, (l, r, want)) in TWO.iter().enumerate() {
        let want: Vec<Value> = want.chars().map(answer).collect();
        assert_eq!(got[i], want, "{l:?} against {r:?}");
        // Folded when the plan is made: the same answers.
        let (l, r) = (l.map(literal), r.map(literal));
        for (op, want) in OPS.iter().zip(&want) {
            let text = format!("SELECT {} {op} {} FROM one", row(&l), row(&r));
            assert_eq!(&one(&mut tx, &text), want, "{text}");
        }
    }
    exec(&mut tx, "DELETE FROM p");
    for (id, (l, r, _)) in THREE.iter().enumerate() {
        let values = [l[0], l[1], l[2], r[0], r[1], r[2]].map(literal).join(", ");
        exec(&mut tx, &format!("INSERT INTO p VALUES ({id}, {values})"));
    }
    let items: Vec<String> = OPS
        .iter()
        .map(|op| format!("(a, b, c) {op} (x, y, z)"))
        .collect();
    let text = format!("SELECT {} FROM p ORDER BY id", items.join(", "));
    let got = query(&mut tx, &text);
    for (i, (l, r, want)) in THREE.iter().enumerate() {
        let want: Vec<Value> = want.chars().map(answer).collect();
        assert_eq!(got[i], want, "{l:?} against {r:?}");
    }
    // The cases of section 4, written out, and `!=`.
    for (text, want) in [
        ("(1, 2, NULL) < (1, 3, 0)", Some(true)),
        ("(1, NULL) < (1, 3)", None),
        ("(1, NULL) >= (3, 0)", Some(false)),
        ("(NULL, 1) < (2, 0)", None),
        ("(1, 2, NULL) <= (1, 2, 0)", None),
        ("(2, NULL) > (1, 2)", Some(true)),
        ("(1, NULL) = (1, 2)", None),
        ("(1, NULL) = (2, 2)", Some(false)),
        ("(1, NULL) <> (2, 2)", Some(true)),
        ("(1, NULL) != (2, 2)", Some(true)),
        ("(1, 2) = (1, 2) = (TRUE)", Some(true)),
        ("((1, 2) = (1, 2), 3) = (TRUE, 3)", Some(true)),
    ] {
        let text = format!("SELECT {text} FROM one");
        assert_eq!(
            one(&mut tx, &text),
            want.map_or(Value::Null, Value::Boolean),
            "{text}"
        );
    }
}

#[test]
fn between_by_hand() {
    let (_c, _magoi, db) = setup_tables("sql_rows_between");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // `(a, b) BETWEEN (1, 9) AND (3, 0)`, and its `NOT`.
    let cases: [([Option<i64>; 2], Option<bool>); 9] = [
        ([Some(2), Some(5)], Some(true)),
        ([Some(1), Some(9)], Some(true)),
        ([Some(3), Some(0)], Some(true)),
        ([Some(3), Some(1)], Some(false)),
        ([Some(1), Some(8)], Some(false)),
        ([Some(1), None], None),
        ([Some(2), None], Some(true)),
        ([Some(3), None], None),
        ([None, Some(5)], None),
    ];
    for (id, (x, _)) in cases.iter().enumerate() {
        let values = [x[0], x[1]].map(literal).join(", ");
        exec(
            &mut tx,
            &format!("INSERT INTO p (id, a, b) VALUES ({id}, {values})"),
        );
    }
    let text = "SELECT (a, b) BETWEEN (1, 9) AND (3, 0), (a, b) NOT BETWEEN (1, 9) AND (3, 0) \
                FROM p ORDER BY id";
    let got = query(&mut tx, text);
    for (i, (x, want)) in cases.iter().enumerate() {
        let not = want.map(|b| !b);
        let want = [want, &not].map(|w| w.map_or(Value::Null, Value::Boolean));
        assert_eq!(got[i], want, "{x:?}");
    }
    // SQLite's rows over `t`: (1, 2) and (3, 4).
    let rows = query(
        &mut tx,
        "SELECT id FROM u WHERE (a, b) BETWEEN (1, 2) AND (3, 4) ORDER BY id",
    );
    assert_eq!(rows, [[Value::Integer(1)], [Value::Integer(3)]]);
    // Three elements, and constants folded.
    assert_eq!(
        one(
            &mut tx,
            "SELECT (1, 2, 3) BETWEEN (1, 2, 3) AND (1, 2, 4) FROM one"
        ),
        Value::Boolean(true)
    );
    assert_eq!(
        one(
            &mut tx,
            "SELECT (1, 2, 5) BETWEEN (1, 2, 3) AND (1, 2, 4) FROM one"
        ),
        Value::Boolean(false)
    );
}

#[test]
fn in_a_list_by_hand() {
    let (_c, _magoi, db) = setup_tables("sql_rows_in");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // Section 6's table, against the rows (1, 2) and (3, NULL).
    let cases: [([Option<i64>; 2], Option<bool>); 7] = [
        ([Some(1), Some(2)], Some(true)),
        ([Some(5), Some(6)], Some(false)),
        ([Some(3), Some(6)], None),
        ([Some(1), None], None),
        ([Some(5), None], Some(false)),
        ([None, Some(2)], None),
        ([None, None], None),
    ];
    for (id, (x, _)) in cases.iter().enumerate() {
        let values = [x[0], x[1]].map(literal).join(", ");
        exec(
            &mut tx,
            &format!("INSERT INTO p (id, a, b) VALUES ({id}, {values})"),
        );
    }
    let text = "SELECT (a, b) IN ((1, 2), (3, NULL)), (a, b) NOT IN ((1, 2), (3, NULL)), \
                (a, b) IN (), (a, b) NOT IN (), (a, b) IN ((5, 6)) FROM p ORDER BY id";
    let got = query(&mut tx, text);
    // `IN ((5, 6))`, of one row, for each case.
    let alone = [
        Some(false),
        Some(true),
        Some(false),
        Some(false),
        None,
        Some(false),
        None,
    ];
    for (i, (x, want)) in cases.iter().enumerate() {
        let not = want.map(|b| !b);
        let want: Vec<Value> = [*want, not, Some(false), Some(true), alone[i]]
            .iter()
            .map(|w| w.map_or(Value::Null, Value::Boolean))
            .collect();
        assert_eq!(got[i], want, "{x:?}");
    }
    // Rows of three, folded, and a list of one row.
    for (text, want) in [
        ("(1, 2, 3) IN ((1, 2, 4), (1, 2, 3))", Some(true)),
        ("(1, 2, 3) IN ((1, 2, 4), (1, NULL, 3))", None),
        ("(1, 2, 3) IN ((1, 2, 4), (2, NULL, 3))", Some(false)),
        ("(1, 2, 3) NOT IN ((1, 2, 4))", Some(true)),
        ("(NULL, NULL) IN ()", Some(false)),
        ("(NULL, NULL) NOT IN ()", Some(true)),
    ] {
        let text = format!("SELECT {text} FROM one");
        assert_eq!(
            one(&mut tx, &text),
            want.map_or(Value::Null, Value::Boolean),
            "{text}"
        );
    }
}

/// `count` rows of `p` where `filter` holds, and the same where `written`, its form
/// written out with `AND` and `OR`, holds: equal.
#[track_caller]
fn same_rows(tx: &mut Tx<Sim>, filter: &str, written: &str) {
    let a = query(tx, &format!("SELECT id FROM t WHERE {filter} ORDER BY id"));
    let b = query(tx, &format!("SELECT id FROM t WHERE {written} ORDER BY id"));
    assert_eq!(a, b, "{filter} against {written}");
    let a = query(tx, &format!("SELECT id FROM u WHERE {filter} ORDER BY id"));
    assert_eq!(a, b, "{filter} without an index");
}

#[test]
fn each_form_keeps_the_rows_of_its_form_written_out() {
    let (_c, _magoi, db) = setup_tables("sql_rows_written_out");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    for (filter, written) in [
        ("(a, b) = (1, 2)", "a = 1 AND b = 2"),
        ("(a, b) <> (1, 2)", "a <> 1 OR b <> 2"),
        ("(a, b) < (3, 4)", "a < 3 OR a = 3 AND b < 4"),
        ("(a, b) <= (3, 4)", "a < 3 OR a = 3 AND b <= 4"),
        ("(a, b) > (1, 2)", "a > 1 OR a = 1 AND b > 2"),
        ("(a, b) >= (1, 2)", "a > 1 OR a = 1 AND b >= 2"),
        ("(1, 2) < (a, b)", "a > 1 OR a = 1 AND b > 2"),
        (
            "(a, b) BETWEEN (1, 2) AND (3, 4)",
            "(a > 1 OR a = 1 AND b >= 2) AND (a < 3 OR a = 3 AND b <= 4)",
        ),
        (
            "(a, b) NOT BETWEEN (1, 2) AND (3, 4)",
            "NOT ((a > 1 OR a = 1 AND b >= 2) AND (a < 3 OR a = 3 AND b <= 4))",
        ),
        (
            "(a, b) IN ((1, 2), (3, 4))",
            "a = 1 AND b = 2 OR a = 3 AND b = 4",
        ),
        (
            "(a, b) NOT IN ((1, 2), (3, 4))",
            "NOT (a = 1 AND b = 2 OR a = 3 AND b = 4)",
        ),
        ("(a, b) >= (1, NULL)", "a > 1 OR a = 1 AND b >= NULL"),
        ("(a, b) > (NULL, 1)", "a > NULL OR a = NULL AND b > 1"),
        ("(a, b) <= (3, NULL)", "a < 3 OR a = 3 AND b <= NULL"),
        (
            "(a, b, c) < (3, 4, 31)",
            "a < 3 OR a = 3 AND (b < 4 OR b = 4 AND c < 31)",
        ),
    ] {
        same_rows(&mut tx, filter, written);
    }
    // SQLite's rows over the nine rows of `t`.
    let ids = |tx: &mut Tx<Sim>, filter: &str| -> Vec<i64> {
        query(tx, &format!("SELECT id FROM u WHERE {filter} ORDER BY id"))
            .iter()
            .map(|r| match r[0] {
                Value::Integer(i) => i,
                _ => unreachable!(),
            })
            .collect()
    };
    assert_eq!(ids(&mut tx, "(a, b) < (3, 4)"), [1, 2, 6]);
    assert_eq!(ids(&mut tx, "(a, b) > (1, 2)"), [3, 5, 7, 8]);
    assert_eq!(ids(&mut tx, "(a, b) >= (1, NULL)"), [3, 5, 7, 8]);
    assert_eq!(ids(&mut tx, "(a, b) > (1, NULL)"), [3, 5, 7, 8]);
    assert_eq!(ids(&mut tx, "(a, b) <= (3, NULL)"), [1, 2, 6]);
    assert!(ids(&mut tx, "(a, b) > (NULL, 1)").is_empty());
    assert!(
        ids(&mut tx, "((a, b) < (3, 4)) IS NULL").contains(&5),
        "(3, NULL) is NULL"
    );
}

#[test]
fn the_types_and_collations_of_a_pair() {
    let (_c, _magoi, db) = setup_tables("sql_rows_types");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let ids = |tx: &mut Tx<Sim>, filter: &str| -> Vec<Value> {
        query(tx, &format!("SELECT id FROM f WHERE {filter} ORDER BY id"))
            .into_iter()
            .map(|mut r| r.remove(0))
            .collect()
    };
    let id = |i: i64| Value::Integer(i);
    // An INTEGER against a REAL in one pair, as numbers.
    assert_eq!(ids(&mut tx, "(i, r) = (1, 1)"), [id(1)]);
    assert_eq!(ids(&mut tx, "(r, i) = (1, 1.0)"), [id(1)]);
    assert_eq!(ids(&mut tx, "(i, r) < (2, 2.5)"), [id(1)]);
    assert_eq!(ids(&mut tx, "(i, r) <= (2, 2.5)"), [id(1), id(2)]);
    assert_eq!(ids(&mut tx, "(r, i) IN ((2.5, 2), (1, 7))"), [id(2)]);
    // TEXT by each pair's collation: `n` under `nocase`, `s` under `binary`.
    assert_eq!(ids(&mut tx, "(n, s) = ('A', 'a')"), [id(1)]);
    assert_eq!(ids(&mut tx, "(n, s) = ('a', 'A')"), [id(2)]);
    assert_eq!(ids(&mut tx, "(s, n) = ('a', 'A')"), [id(1)]);
    assert_eq!(ids(&mut tx, "(n, s) > ('A', 'B')"), [id(1)]);
    assert_eq!(ids(&mut tx, "(n, s) < ('A', 'B')"), [id(2)]);
    // A collation written is its pair's: the second pair compares by `binary`.
    assert_eq!(ids(&mut tx, "(s COLLATE nocase, s) = ('A', 'A')"), [id(2)]);
    assert_eq!(
        ids(&mut tx, "(s COLLATE nocase, s COLLATE nocase) = ('A', 'A')"),
        [id(1), id(2)]
    );
    // SQLite's: `('a', 'B') = ('A', 'b' COLLATE nocase)` is FALSE, the first pair's.
    assert_eq!(
        one(
            &mut tx,
            "SELECT ('a', 'B') = ('A', 'b' COLLATE nocase) FROM one"
        ),
        Value::Boolean(false)
    );
    // BLOB, BOOLEAN, an untyped NULL.
    assert_eq!(ids(&mut tx, "(b, l) = (x'02', TRUE)"), [id(2)]);
    assert_eq!(ids(&mut tx, "(b, l) > (x'01', TRUE)"), [id(2)]);
    assert_eq!(
        ids(&mut tx, "(l, NULL) IN ((FALSE, NULL))"),
        Vec::<Value>::new()
    );
    // Two types that do not compare: the operator's own text, the pair's two types, at
    // the whole form.
    for (form, what, found) in [
        (
            "(i, s) = (1, 2)",
            "`=` takes two values of one type",
            [Some(Type::Text), Some(Type::Integer)],
        ),
        (
            "(i, s) < (1, 2)",
            "`<` takes two values of one type",
            [Some(Type::Text), Some(Type::Integer)],
        ),
        (
            "(1, 2) >= (i, l)",
            "`>=` takes two values of one type",
            [Some(Type::Integer), Some(Type::Boolean)],
        ),
        (
            "(i, s) BETWEEN (1, 'a') AND (2, x'00')",
            "`BETWEEN` takes values of one type",
            [Some(Type::Text), Some(Type::Blob)],
        ),
        (
            "(i, s) IN ((1, 'a'), (2, 3))",
            "`IN` takes values of one type",
            [Some(Type::Text), Some(Type::Integer)],
        ),
    ] {
        let text = format!("SELECT id FROM f WHERE {form}");
        match run(&mut tx, &text).unwrap_err() {
            Error::Type {
                what: w,
                found: f,
                span,
            } => assert_eq!(
                (w, f, span),
                (what, found.to_vec(), at(&text, form)),
                "{text}"
            ),
            err => panic!("{text}: {err:?}"),
        }
    }
    // Two columns of different collations in one pair: refused at the form.
    let text = "SELECT id FROM f WHERE (i, s) = (1, n)";
    assert_invalid(
        run(&mut tx, text),
        "two columns of different collations compared: write `COLLATE`",
        at(text, "(i, s) = (1, n)"),
    );
}

#[test]
fn the_order_of_evaluation() {
    let (_c, _magoi, db) = setup_tables("sql_rows_order");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let overflow = "abs(-9223372036854775808)";
    // A pair that decides stops the comparison before an element that fails.
    for (form, want) in [
        (format!("(1, {overflow}) = (2, 1)"), false),
        (format!("(1, {overflow}) < (2, 1)"), true),
        (format!("(1, {overflow}) <> (2, 1)"), true),
        (format!("(2, 1) IN ((1, {overflow}))"), false),
        (format!("(1, 2) IN ((1, 2), (1, {overflow}))"), true),
        (format!("(5, {overflow}) BETWEEN (6, 1) AND (7, 1)"), false),
    ] {
        let text = format!("SELECT {form} FROM one");
        assert_eq!(one(&mut tx, &text), Value::Boolean(want), "{text}");
    }
    // One that does not decide reaches it.
    for form in [
        format!("(1, {overflow}) = (1, 1)"),
        format!("(1, {overflow}) < (1, 1)"),
        format!("(1, 2) IN ((1, 3), (1, {overflow}))"),
        format!("(1, 2) IN ((1, {overflow}))"),
        format!("(1, {overflow}) IN ((2, 1))"),
        format!("(7, 1) BETWEEN (6, 1) AND (7, {overflow})"),
    ] {
        let text = format!("SELECT {form} FROM one");
        assert_evaluation(run(&mut tx, &text), "integer overflow", at(&text, overflow));
    }
    // An empty list evaluates nothing.
    let text = format!("SELECT (1, {overflow}) IN () FROM one");
    assert_eq!(one(&mut tx, &text), Value::Boolean(false));
}

#[test]
fn a_row_equals_is_planned_as_the_and_of_its_pairs() {
    let (_c, _magoi, db) = setup_tables("sql_rows_plans");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let plan = |tx: &mut Tx<Sim>, text: &str| {
        let prepared = sql::prepare(text).unwrap();
        sql::create_plan(tx, &prepared, &Params::new()).unwrap()
    };
    for table in ["t", "u"] {
        for (rows, written) in [
            ("(a, b) = (1, 2)", "a = 1 AND b = 2"),
            ("c = 3 AND (a, b) = (1, 2)", "c = 3 AND a = 1 AND b = 2"),
            ("(a, b) = (1, 2) AND c = 3", "a = 1 AND b = 2 AND c = 3"),
            ("c = 3 AND ((a, b) = (1, 2))", "c = 3 AND a = 1 AND b = 2"),
            ("(a, b) <> (1, 2)", "a <> 1 OR b <> 2"),
            ("c = 3 OR (a, b) <> (1, 2)", "c = 3 OR a <> 1 OR b <> 2"),
            ("(2, 1) = (b, a)", "2 = b AND 1 = a"),
        ] {
            let a = plan(&mut tx, &format!("SELECT * FROM {table} WHERE {rows}"));
            let b = plan(&mut tx, &format!("SELECT * FROM {table} WHERE {written}"));
            assert_eq!(without_spans(&a), without_spans(&b), "{rows}");
        }
    }
    // On the index `(a, b)`, one point and no filter.
    let shown = format!(
        "{:?}",
        plan(&mut tx, "SELECT * FROM t WHERE (a, b) = (1, 2)")
    );
    assert!(
        shown.contains("ranges: [Range { from: Included([Integer(1), Integer(2)]), to: Included([Integer(1), Integer(2)]) }]"),
        "{shown}"
    );
    assert!(shown.contains("filter: None"), "{shown}");
    // A row `BETWEEN` is one form, its operand held once: one conjunct of the `AND`.
    let shown = format!(
        "{:?}",
        plan(
            &mut tx,
            "SELECT * FROM u WHERE c > 0 AND (a, b) BETWEEN (1, 2) AND (3, 4)"
        )
    );
    assert_eq!(shown.matches("Row(Between").count(), 1, "{shown}");
    assert!(!shown.contains("Row(Compare"), "{shown}");
    assert!(!shown.contains("operands: [Logical"), "{shown}");
    // Nested through its operand, each level holds the one below once: the plan's form
    // grows by a few bytes a level, not twice over.
    let nested = |tx: &mut Tx<Sim>, k: usize| {
        let mut e = "(a, a) BETWEEN (1, 2) AND (3, 4)".to_string();
        for _ in 0..k {
            e = format!("(({e}), a) BETWEEN (FALSE, 1) AND (TRUE, 4)");
        }
        format!("{:?}", plan(tx, &format!("SELECT * FROM u WHERE {e}"))).len()
    };
    let (five, ten) = (nested(&mut tx, 5), nested(&mut tx, 10));
    assert!(ten < 3 * five, "{five} {ten}");
}

#[test]
fn the_refusals() {
    let (_c, _magoi, db) = setup_tables("sql_rows_refused");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    const STANDS: &str = "a row value where one value stands";
    const ONE_VALUE: &str = "a row value compared with one value";
    const LENGTHS: &str = "row values of different lengths";
    // Where no row may stand, at the row.
    for (text, row) in [
        ("SELECT (a, b) FROM t", "(a, b)"),
        ("SELECT a FROM t ORDER BY (a, b)", "(a, b)"),
        ("SELECT a FROM t GROUP BY (a, b)", "(a, b)"),
        ("SELECT abs((a, b)) FROM t", "(a, b)"),
        ("SELECT a FROM t WHERE (a, b) + 1 = 2", "(a, b)"),
        ("SELECT a FROM t WHERE NOT (a, b)", "(a, b)"),
        ("SELECT a FROM t WHERE (a, b) IS NULL", "(a, b)"),
        ("SELECT a FROM t WHERE (a, b) IS TRUE", "(a, b)"),
        ("SELECT a FROM t WHERE CAST((a, b) AS TEXT) = 'x'", "(a, b)"),
        ("SELECT a FROM t WHERE - (a, b) = 1", "(a, b)"),
        ("SELECT a FROM f WHERE (s, n) LIKE 'a'", "(s, n)"),
        ("SELECT a FROM t WHERE ((1, 2), 3) = (a, b)", "(1, 2)"),
        ("SELECT a FROM t WHERE 1 IN ((1, 2), 3)", "(1, 2)"),
        ("SELECT a FROM t WHERE a BETWEEN (1, 2) AND 3", "(1, 2)"),
        (
            "SELECT a FROM t WHERE a IN (SELECT (a, b) FROM u)",
            "(a, b)",
        ),
        ("SELECT a FROM t LIMIT (1, 2)", "(1, 2)"),
        ("INSERT INTO t (a) VALUES ((1, 2))", "(1, 2)"),
        ("UPDATE t SET a = (1, 2)", "(1, 2)"),
        ("DELETE FROM t WHERE (a, b)", "(a, b)"),
    ] {
        assert_invalid(run(&mut tx, text), STANDS, at(text, row));
    }
    // A row against one value, at the one value.
    for (text, value) in [
        ("SELECT a FROM t WHERE (a, b) = 1", "1"),
        ("SELECT a FROM t WHERE (a, b) = (1)", "(1)"),
        ("SELECT a FROM t WHERE 1 = (a, b)", "1"),
        ("SELECT a FROM t WHERE qq < (1, 2)", "qq"),
        ("SELECT a FROM t WHERE (a, b) BETWEEN 1 AND (2, 3)", "1"),
        ("SELECT a FROM t WHERE (a, b) BETWEEN (1, 2) AND qq", "qq"),
        ("SELECT a FROM t WHERE (a, b) IN (1, (2, 3))", "1"),
        ("SELECT a FROM t WHERE (a, b) IN ((1, 2), (3))", "(3)"),
        (
            "SELECT a FROM t WHERE (a, b) IN ((SELECT a, b FROM u), (2, 3))",
            "(SELECT a, b FROM u)",
        ),
        (
            "SELECT a FROM t WHERE (a, b) BETWEEN (SELECT a, b FROM u) AND (2, 3)",
            "(SELECT a, b FROM u)",
        ),
        (
            "SELECT a FROM f WHERE (s, n) = ('a', 'b') COLLATE nocase",
            "('a', 'b') COLLATE nocase",
        ),
        (
            "SELECT a FROM f WHERE (s, n) COLLATE nocase = ('a', 'b')",
            "(s, n) COLLATE nocase",
        ),
    ] {
        assert_invalid(run(&mut tx, text), ONE_VALUE, first(text, value));
    }
    // Two rows of different lengths, at the one that differs from the first.
    for (text, row) in [
        ("SELECT a FROM t WHERE (a, b) = (1, 2, 3)", "(1, 2, 3)"),
        ("SELECT a FROM t WHERE (a, b, c) < (1, 2)", "(1, 2)"),
        (
            "SELECT a FROM t WHERE (a, b) BETWEEN (1, 2) AND (3, 4, 5)",
            "(3, 4, 5)",
        ),
        (
            "SELECT a FROM t WHERE (a, b) IN ((1, 2), (3, 4, 5))",
            "(3, 4, 5)",
        ),
    ] {
        assert_invalid(run(&mut tx, text), LENGTHS, at(text, row));
    }
    // The order written: what is written first is refused first.
    let text = "SELECT a FROM t WHERE (a REGEXP b, c) = (1, 2, 3)";
    assert_unsupported(run(&mut tx, text), "REGEXP", Some(at(text, "a REGEXP b")));
    let text = "SELECT a FROM t WHERE (a, b) = (1, 2, 3 REGEXP 4)";
    assert_invalid(run(&mut tx, text), LENGTHS, at(text, "(1, 2, 3 REGEXP 4)"));
    let text = "SELECT a FROM t WHERE (a, b) = (1, 3 REGEXP 4)";
    assert_unsupported(run(&mut tx, text), "REGEXP", Some(at(text, "3 REGEXP 4")));
    let text = "SELECT a FROM t WHERE (a, (b, c)) = (1, 2, 3)";
    assert_invalid(run(&mut tx, text), STANDS, at(text, "(b, c)"));
    // An aggregate in an element is placed as in any operand.
    let text = "SELECT a FROM t WHERE (count(*), a) = (1, 2)";
    assert_invalid(
        run(&mut tx, text),
        "an aggregate function in `WHERE`",
        at(text, "count(*)"),
    );
    // The forms refused before a name is looked up.
    let text = "SELECT a FROM t WHERE (nope, b) = (1, 2, 3)";
    assert_invalid(run(&mut tx, text), LENGTHS, at(text, "(1, 2, 3)"));
}

#[test]
fn in_each_place_an_expression_stands() {
    let (_c, _magoi, db) = setup_tables("sql_rows_places");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let b = Value::Boolean;
    let i = Value::Integer;
    // A select item, a sort key, a key and a `HAVING`.
    assert_eq!(
        query(
            &mut tx,
            "SELECT id, (a, b) < (1, 9) FROM u WHERE id <= 3 ORDER BY (a, b) > (1, 2), id"
        ),
        [
            vec![i(2), Value::Null],
            vec![i(1), b(true)],
            vec![i(3), b(false)]
        ]
    );
    assert_eq!(
        query(
            &mut tx,
            "SELECT (a, c) > (2, 0), count(*) FROM u WHERE a IS NOT NULL \
             GROUP BY (a, c) > (2, 0) HAVING (count(*), 1) >= (3, 1) ORDER BY count(*)"
        ),
        [vec![b(false), i(3)], vec![b(true), i(4)]]
    );
    // An aggregate in an element of a `HAVING`.
    assert_eq!(
        query(
            &mut tx,
            "SELECT a FROM u GROUP BY a HAVING (count(*), max(c)) > (1, 65) ORDER BY a"
        ),
        [vec![Value::Null], vec![i(1)], vec![i(3)], vec![i(5)]]
    );
    // An `ON`, and the conjuncts of a join.
    assert_eq!(
        query(
            &mut tx,
            "SELECT t.id FROM t JOIN u ON (t.a, t.b) = (u.a, u.b) WHERE (t.c, 1) > (20, 0) \
             ORDER BY t.id"
        ),
        [vec![i(3)], vec![i(8)]]
    );
    // The writes: a `WHERE` of each, and an assignment's value.
    let changed = |result: Result<sql::ResultSet, Error>| result.unwrap().rows_changed();
    assert_eq!(
        changed(run(
            &mut tx,
            "UPDATE u SET c = c + 1 WHERE (a, b) >= (3, 4)"
        )),
        3
    );
    assert_eq!(
        changed(run(
            &mut tx,
            "UPDATE u SET c = 0 WHERE (a, b) IN ((1, 2), (5, 6))"
        )),
        1
    );
    assert_eq!(
        query(&mut tx, "SELECT c FROM u WHERE id IN (1, 3, 8) ORDER BY id"),
        [[i(0)], [i(31)], [i(81)]]
    );
    let result = run(&mut tx, "UPDATE u SET c = (a, b) = (1, 2) WHERE id = 1");
    assert!(matches!(result, Err(Error::Type { .. })), "{result:?}");
    assert_eq!(
        changed(run(
            &mut tx,
            "DELETE FROM u WHERE (a, b) BETWEEN (3, 0) AND (3, 4)"
        )),
        1
    );
    assert_eq!(
        changed(run(&mut tx, "DELETE FROM u WHERE (a, b) <> (1, 2)")),
        4
    );
    assert_eq!(
        query(&mut tx, "SELECT id FROM u ORDER BY id"),
        [[i(1)], [i(2)], [i(4)], [i(9)]]
    );
    assert_eq!(
        changed(run(
            &mut tx,
            "INSERT INTO u SELECT id + 100, a, b, c FROM t WHERE (a, b) > (3, 4)"
        )),
        2
    );
}

// Subqueries of several columns (`docs/sql-row-values-plan.md`, section 6).

/// `s (id, x, y)`: (1, 2) and (3, NULL); `e (x, y)`, empty; `w (id, k)`, a distinct `k`
/// for each row; `q (id, g, x, y)`, the groups of rows of [`GROUPS`]; `xg (id, g, a,
/// b)`, every operand of [`OPERANDS`] in every group.
fn setup_subqueries(tx: &mut Tx<Sim>) {
    setup(tx);
    for text in [
        "CREATE TABLE s (id INTEGER PRIMARY KEY, x INTEGER, y INTEGER)",
        "INSERT INTO s VALUES (1, 1, 2), (2, 3, NULL)",
        "CREATE TABLE m3 (x INTEGER, y INTEGER)",
        "INSERT INTO m3 VALUES (1, 1), (1, 2), (2, 1)",
        "CREATE TABLE e (x INTEGER, y INTEGER)",
        "CREATE TABLE w (id INTEGER PRIMARY KEY, k INTEGER)",
        "INSERT INTO w VALUES (1, 2), (2, 1), (3, 7), (4, 2)",
        "CREATE TABLE q (id INTEGER PRIMARY KEY, g INTEGER, x INTEGER, y INTEGER)",
        "CREATE TABLE xg (id INTEGER PRIMARY KEY, g INTEGER, a INTEGER, b INTEGER)",
    ] {
        exec(tx, text);
    }
    let mut id = 0;
    for (g, rows) in GROUPS.iter().enumerate() {
        for r in *rows {
            id += 1;
            let values = [r[0], r[1]].map(literal).join(", ");
            exec(tx, &format!("INSERT INTO q VALUES ({id}, {g}, {values})"));
        }
    }
    for g in 0..GROUPS.len() {
        for (i, x) in OPERANDS.iter().enumerate() {
            let values = [x[0], x[1]].map(literal).join(", ");
            let id = g * 100 + i;
            exec(tx, &format!("INSERT INTO xg VALUES ({id}, {g}, {values})"));
        }
    }
}

/// The operands of the quantified comparisons: complete and partial.
const OPERANDS: [[Option<i64>; 2]; 6] = [
    [Some(1), Some(2)],
    [Some(2), Some(0)],
    [Some(3), Some(3)],
    [Some(1), None],
    [None, Some(1)],
    [None, None],
];

/// The groups of a subquery's rows: none; two complete; one twice; one partial; a
/// complete and a partial; NULLs alone; complete rows about a partial one.
const GROUPS: [&[[Option<i64>; 2]]; 7] = [
    &[],
    &[[Some(1), Some(2)], [Some(2), Some(1)]],
    &[[Some(1), Some(2)], [Some(1), Some(2)]],
    &[[Some(1), None]],
    &[[Some(1), Some(2)], [None, Some(5)]],
    &[[None, None]],
    &[[Some(0), Some(9)], [Some(3), Some(0)], [Some(2), None]],
];

/// Two rows of INTEGERs compared by `op`, by section 4's tables: written here, apart
/// from the layer's.
fn reference_compare(op: &str, x: &[Option<i64>], r: &[Option<i64>]) -> Option<bool> {
    let pairs: Vec<Option<std::cmp::Ordering>> = (x.iter().zip(r))
        .map(|(a, b)| Some(a.as_ref()?.cmp(b.as_ref()?)))
        .collect();
    match op {
        "=" => {
            if pairs.iter().any(|p| p.is_some_and(|o| o.is_ne())) {
                Some(false)
            } else if pairs.iter().any(Option::is_none) {
                None
            } else {
                Some(true)
            }
        }
        "<>" => reference_compare("=", x, r).map(|b| !b),
        _ => {
            for p in pairs {
                match p? {
                    std::cmp::Ordering::Equal => {}
                    o => {
                        return Some(match op {
                            "<" | "<=" => o.is_lt(),
                            _ => o.is_gt(),
                        });
                    }
                }
            }
            Some(matches!(op, "<=" | ">="))
        }
    }
}

/// `x op ANY` or `x op ALL` of `rows`, folded over every row by the quantified plan's
/// first table.
fn reference_quantified(
    op: &str,
    all: bool,
    x: &[Option<i64>],
    rows: &[[Option<i64>; 2]],
) -> Option<bool> {
    let mut null = false;
    for r in rows {
        match reference_compare(op, x, r) {
            Some(b) if b != all => return Some(!all),
            Some(_) => {}
            None => null = true,
        }
    }
    (!null).then_some(all)
}

fn truth(v: Option<bool>) -> Value {
    v.map_or(Value::Null, Value::Boolean)
}

#[test]
fn a_row_subquery() {
    let (_c, _magoi, db) = setup_tables("sql_rows_row_subquery");
    let mut tx = db.begin().unwrap();
    setup_subqueries(&mut tx);
    let ids = |tx: &mut Tx<Sim>, text: &str| -> Vec<Value> {
        query(tx, text)
            .into_iter()
            .map(|mut r| r.remove(0))
            .collect()
    };
    let i = Value::Integer;
    // One row, on either side of the comparison.
    for text in [
        "SELECT id FROM u WHERE (a, b) = (SELECT x, y FROM s WHERE id = 1) ORDER BY id",
        "SELECT id FROM u WHERE (SELECT x, y FROM s WHERE id = 1) = (a, b) ORDER BY id",
        "SELECT id FROM u WHERE (a, b) <= (SELECT x, y FROM s WHERE id = 1) AND a >= 1 \
         ORDER BY id",
    ] {
        assert_eq!(ids(&mut tx, text), [i(1)], "{text}");
    }
    // `(3, NULL)`: `<` is NULL where the first pair is equal.
    assert_eq!(
        ids(
            &mut tx,
            "SELECT id FROM u WHERE (a, b) > (SELECT x, y FROM s WHERE id = 2) ORDER BY id"
        ),
        [i(7)]
    );
    // No row: a row of NULLs, so that every comparison with it is NULL.
    assert_eq!(
        ids(
            &mut tx,
            "SELECT id FROM u WHERE ((a, b) = (SELECT x, y FROM e)) IS NULL ORDER BY id"
        )
        .len(),
        9
    );
    assert_eq!(
        query(&mut tx, "SELECT (1, 2) <> (SELECT x, y FROM e) FROM one"),
        [[Value::Null]]
    );
    // A second row is an error, at the subquery.
    let text = "SELECT id FROM u WHERE (a, b) = (SELECT x, y FROM s)";
    assert_evaluation(
        run(&mut tx, text),
        "a subquery of more than one row where a row value stands",
        at(text, "(SELECT x, y FROM s)"),
    );
    // Not where no row reaches it.
    let text = "SELECT id FROM u WHERE id > 100 AND (a, b) = (SELECT x, y FROM s)";
    assert!(query(&mut tx, text).is_empty());
    // A collation is each column's item's, as a sort key of it takes it.
    assert_eq!(
        query(
            &mut tx,
            "SELECT id FROM f WHERE (s, n) = (SELECT 'A', n FROM f WHERE id = 2) ORDER BY id"
        ),
        [[i(2)]]
    );
    assert_eq!(
        query(
            &mut tx,
            "SELECT id FROM f WHERE (n, i) = (SELECT 'A', 1 FROM one) ORDER BY id"
        ),
        [[i(1)]]
    );
}

#[test]
fn how_often_a_row_subquery_is_run() {
    // How often a subquery is run is this plan's way (section 6), not a rule of results.
    let (_c, _magoi, db) = setup_tables("sql_rows_runs");
    let mut tx = db.begin().unwrap();
    setup_subqueries(&mut tx);
    let runs = |tx: &mut Tx<Sim>, text: &str| {
        note::runs();
        query(tx, text);
        note::runs()
    };
    // Uncorrelated: once a statement, however many columns and rows read it.
    let text = "SELECT (k, k) < (SELECT x, y FROM s WHERE id = 1), \
                (k, 0) <> (SELECT x, y FROM s WHERE id = 1) FROM w";
    assert_eq!(runs(&mut tx, text), 2);
    // Correlated: once for a row, however many of its columns are read: `w`'s four rows,
    // each with another `k` than the row before it.
    let text = "SELECT (k, k, k) = (SELECT x, x, y FROM s WHERE s.id = w.k) FROM w";
    assert_eq!(runs(&mut tx, text), 4);
    let text = "SELECT id FROM w WHERE (k, k) = (SELECT w.k, w.k FROM one)";
    assert_eq!(runs(&mut tx, text), 4);
    // The row kept is the last, with its captured values: a row with the same values
    // as the one before takes it from there.
    let text = "SELECT (k, 1) = (SELECT w.k, 1 FROM one) FROM w ORDER BY id";
    exec(&mut tx, "INSERT INTO w VALUES (5, 2), (6, 2)");
    assert_eq!(runs(&mut tx, text), 4);
    // An `IN` of a subquery, uncorrelated: once; correlated: once a row.
    let text = "SELECT (k, k) IN (SELECT x, y FROM s) FROM w";
    assert_eq!(runs(&mut tx, text), 1);
    let text = "SELECT (k, k) IN (SELECT x, y FROM s WHERE s.id <> w.id) FROM w";
    assert_eq!(runs(&mut tx, text), 6);
    // A row `BETWEEN` evaluates each element of its operand once, whichever bounds reach
    // it: a correlated scalar subquery there runs once a row of `w`, or once a value of
    // `k`, its answer kept by it (`docs/sql-subquery-joins-plan.md`, section 14): `w`'s six
    // rows hold three values, for each of the two subqueries.
    let text = "SELECT ((SELECT x FROM s WHERE s.id = w.k), k) BETWEEN (0, 0) AND (9, 9),                 ((SELECT x FROM s WHERE s.id = w.k), k) NOT BETWEEN (-9, 0) AND (0, 9) FROM w";
    assert_eq!(runs(&mut tx, text), 6);
    // A quantified comparison: the same.
    let text = "SELECT (k, k) > ALL (SELECT x, y FROM s) FROM w";
    assert_eq!(runs(&mut tx, text), 1);
    let text = "SELECT (k, k) < ANY (SELECT x, y FROM s WHERE s.id <> w.id) FROM w";
    assert_eq!(runs(&mut tx, text), 6);
}

#[test]
fn in_and_not_in_of_a_subquery() {
    let (_c, _magoi, db) = setup_tables("sql_rows_in_subquery");
    let mut tx = db.begin().unwrap();
    setup_subqueries(&mut tx);
    // Section 6's table, against the rows (1, 2) and (3, NULL), as SQLite gives it.
    let cases: [([Option<i64>; 2], Option<bool>); 7] = [
        ([Some(1), Some(2)], Some(true)),
        ([Some(5), Some(6)], Some(false)),
        ([Some(3), Some(6)], None),
        ([Some(1), None], None),
        ([Some(5), None], Some(false)),
        ([None, Some(2)], None),
        ([None, None], None),
    ];
    for (id, (x, _)) in cases.iter().enumerate() {
        let values = [x[0], x[1]].map(literal).join(", ");
        exec(
            &mut tx,
            &format!("INSERT INTO p (id, a, b) VALUES ({id}, {values})"),
        );
    }
    for subquery in [
        "SELECT x, y FROM s",
        "SELECT x, y FROM s WHERE s.id + 100 > p.id",
    ] {
        let text = format!(
            "SELECT (a, b) IN ({subquery}), (a, b) NOT IN ({subquery}),              (a, b) = ANY ({subquery}), (a, b) <> ALL ({subquery}),              (a, b) IN (({subquery})), (a, b) NOT IN (({subquery})) FROM p ORDER BY id"
        );
        let got = query(&mut tx, &text);
        for (k, (x, want)) in cases.iter().enumerate() {
            let not = truth(want.map(|b| !b));
            let want = truth(*want);
            assert_eq!(
                got[k],
                [
                    want.clone(),
                    not.clone(),
                    want.clone(),
                    not.clone(),
                    want,
                    not
                ],
                "{text}: {x:?}"
            );
        }
    }
    // Over no rows: FALSE, and `NOT IN` TRUE, whatever the row.
    let got = query(
        &mut tx,
        "SELECT (a, b) IN (SELECT x, y FROM e), (a, b) NOT IN (SELECT x, y FROM e) FROM p",
    );
    assert!(
        got.iter()
            .all(|r| r == &[truth(Some(false)), truth(Some(true))])
    );
    // Three columns, and a collation of each pair's.
    assert_eq!(
        query(
            &mut tx,
            "SELECT id FROM f WHERE (n, s, i) IN (SELECT 'A', s, 2 FROM f) ORDER BY id"
        ),
        [[Value::Integer(2)]]
    );
}

#[test]
fn the_quantified_comparisons_of_rows() {
    let (_c, _magoi, db) = setup_tables("sql_rows_quantified");
    let mut tx = db.begin().unwrap();
    setup_subqueries(&mut tx);
    let mut checked = 0;
    for op in ["=", "<>", "<", "<=", ">", ">="] {
        for (quantifier, all) in [("ANY", false), ("SOME", false), ("ALL", true)] {
            // Uncorrelated, a group at a time; and correlated, every group at once.
            for (g, rows) in GROUPS.iter().enumerate() {
                let text = format!(
                    "SELECT id, (a, b) {op} {quantifier} (SELECT x, y FROM q WHERE g = {g}) \
                     FROM xg WHERE g = {g} ORDER BY id"
                );
                let got = query(&mut tx, &text);
                for (k, x) in OPERANDS.iter().enumerate() {
                    let want = reference_quantified(op, all, x, rows);
                    assert_eq!(got[k][1], truth(want), "{text}: {x:?}");
                    checked += 1;
                }
            }
            let text = format!(
                "SELECT g, id, (a, b) {op} {quantifier} (SELECT x, y FROM q WHERE q.g = xg.g) \
                 FROM xg ORDER BY id"
            );
            for row in query(&mut tx, &text) {
                let (Value::Integer(g), Value::Integer(id)) = (&row[0], &row[1]) else {
                    unreachable!()
                };
                let x = OPERANDS[(*id as usize) % 100];
                let want = reference_quantified(op, all, &x, GROUPS[*g as usize]);
                assert_eq!(row[2], truth(want), "{text}: {x:?} over group {g}");
                checked += 1;
            }
        }
    }
    assert_eq!(checked, 6 * 3 * 2 * GROUPS.len() * OPERANDS.len());
    // The cases section 6 names: the first pair decides an `ALL` over a partial row, and
    // a partial operand needs a row in the middle.
    for (text, want) in [
        ("(2, 0) > ALL (SELECT 1, NULL FROM one)", Some(true)),
        ("(NULL, 1) <> ANY (SELECT x, y FROM m3)", Some(true)),
        ("(NULL, 1) <> ANY (SELECT x, y FROM m3 WHERE y <> 2)", None),
    ] {
        assert_eq!(
            query(&mut tx, &format!("SELECT {text} FROM one")),
            [[truth(want)]],
            "{text}"
        );
    }
}

#[test]
fn each_form_keeps_the_rows_of_exists() {
    let (_c, _magoi, db) = setup_tables("sql_rows_exists");
    let mut tx = db.begin().unwrap();
    setup_subqueries(&mut tx);
    for (filter, written) in [
        (
            "(a, b) IN (SELECT x, y FROM s)",
            "EXISTS (SELECT 1 FROM s WHERE s.x = u.a AND s.y = u.b)",
        ),
        (
            "(a, b) NOT IN (SELECT x, y FROM s)",
            "NOT EXISTS (SELECT 1 FROM s WHERE (s.x = u.a AND s.y = u.b) IS NOT FALSE)",
        ),
        (
            "(a, b) > ANY (SELECT x, y FROM s)",
            "EXISTS (SELECT 1 FROM s WHERE u.a > s.x OR u.a = s.x AND u.b > s.y)",
        ),
        (
            "(a, b) <= ALL (SELECT x, y FROM s)",
            "NOT EXISTS (SELECT 1 FROM s WHERE (u.a < s.x OR u.a = s.x AND u.b <= s.y) \
             IS NOT TRUE)",
        ),
        (
            "(a, b) <> ANY (SELECT x, y FROM s)",
            "EXISTS (SELECT 1 FROM s WHERE u.a <> s.x OR u.b <> s.y)",
        ),
        (
            "(a, b) = ALL (SELECT x, y FROM s WHERE id = 1)",
            "NOT EXISTS (SELECT 1 FROM s WHERE id = 1 AND (u.a = s.x AND u.b = s.y) \
             IS NOT TRUE)",
        ),
        (
            "(a, b) = (SELECT x, y FROM s WHERE id = 1)",
            "EXISTS (SELECT 1 FROM s WHERE id = 1 AND u.a = s.x AND u.b = s.y)",
        ),
        (
            "(a, b) < (SELECT x + 2, y FROM s WHERE id = 1)",
            "EXISTS (SELECT 1 FROM s WHERE id = 1 AND (u.a < s.x + 2 OR u.a = s.x + 2 \
             AND u.b < s.y))",
        ),
    ] {
        let a = query(
            &mut tx,
            &format!("SELECT id FROM u WHERE {filter} ORDER BY id"),
        );
        let b = query(
            &mut tx,
            &format!("SELECT id FROM u WHERE {written} ORDER BY id"),
        );
        assert_eq!(a, b, "{filter}");
        let c = query(
            &mut tx,
            &format!("SELECT id FROM t WHERE {filter} ORDER BY id"),
        );
        assert_eq!(c, b, "{filter} on t");
    }
}

#[test]
fn the_refusals_of_subqueries() {
    let (_c, _magoi, db) = setup_tables("sql_rows_refused_subqueries");
    let mut tx = db.begin().unwrap();
    setup_subqueries(&mut tx);
    const COLUMNS: &str = "a subquery of a different number of columns than the row value";
    for (text, form) in [
        (
            "SELECT id FROM u WHERE (a, b) = (SELECT x FROM s)",
            "(a, b) = (SELECT x FROM s)",
        ),
        (
            "SELECT id FROM u WHERE (SELECT x, y, id FROM s) < (a, b)",
            "(SELECT x, y, id FROM s) < (a, b)",
        ),
        (
            "SELECT id FROM u WHERE (a, b) IN (SELECT x FROM s)",
            "(a, b) IN (SELECT x FROM s)",
        ),
        (
            "SELECT id FROM u WHERE (a, b) NOT IN ((SELECT x, y, id FROM s))",
            "(a, b) NOT IN ((SELECT x, y, id FROM s))",
        ),
        (
            "SELECT id FROM u WHERE (a, b) > ALL (SELECT x FROM s)",
            "(a, b) > ALL (SELECT x FROM s)",
        ),
    ] {
        assert_invalid(run(&mut tx, text), COLUMNS, at(text, form));
    }
    // A subquery of several columns where one value stands: the refusals of before.
    let text = "SELECT id FROM u WHERE a IN (SELECT x, y FROM s)";
    assert_invalid(
        run(&mut tx, text),
        "a subquery of more than one column after IN",
        at(text, "a IN (SELECT x, y FROM s)"),
    );
    let text = "SELECT id FROM u WHERE (SELECT x, y FROM s) = (SELECT y, x FROM s)";
    assert_invalid(
        run(&mut tx, text),
        "a subquery of more than one column where a value stands",
        first(text, "(SELECT x, y FROM s)"),
    );
    // Two types that do not compare: the operator's text, at the form.
    let text = "SELECT id FROM f WHERE (i, s) IN (SELECT i, i FROM f)";
    match run(&mut tx, text).unwrap_err() {
        Error::Type { what, found, span } => assert_eq!(
            (what, found, span),
            (
                "`IN` takes values of one type",
                vec![Some(Type::Text), Some(Type::Integer)],
                at(text, "(i, s) IN (SELECT i, i FROM f)")
            )
        ),
        err => panic!("{err:?}"),
    }
    let text = "SELECT id FROM f WHERE (i, s) < (SELECT i, i FROM f)";
    match run(&mut tx, text).unwrap_err() {
        Error::Type { what, span, .. } => assert_eq!(
            (what, span),
            (
                "`<` takes two values of one type",
                at(text, "(i, s) < (SELECT i, i FROM f)")
            )
        ),
        err => panic!("{err:?}"),
    }
    // In a `LIMIT`: a subquery, as any.
    let text = "SELECT id FROM u LIMIT (1, 2) = (SELECT x, y FROM s)";
    assert_unsupported(
        run(&mut tx, text),
        "a subquery in LIMIT or OFFSET",
        Some(at(text, "(1, 2) = (SELECT x, y FROM s)")),
    );
}

/// The forms over rows with a compound (`docs/sql-union-plan.md`, section 7): a row
/// subquery of one row of a plain `UNION` of two equal rows, and the error of a `UNION
/// ALL` of them; `IN` and `NOT IN` of a compound of rows; a pair's types and collations
/// from the compound's columns.
#[test]
fn a_compound_of_rows() {
    let (_c, _magoi, db) = setup_tables("sql_rows_union");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE p (id INTEGER, a INTEGER, s TEXT COLLATE nocase)",
        "INSERT INTO p VALUES (1, 1, 'x'), (2, 2, 'Y'), (3, NULL, 'z')",
        "CREATE TABLE q (id INTEGER, a INTEGER, s TEXT COLLATE nocase)",
        "INSERT INTO q VALUES (1, 1, 'X'), (2, 5, 'y')",
    ] {
        run(&mut tx, text).unwrap();
    }
    let int = Value::Integer;
    let text = "SELECT id FROM p WHERE (a, s) = (SELECT a, s FROM q WHERE id = 1 \
        UNION SELECT a, s FROM p WHERE id = 1)";
    assert_eq!(query(&mut tx, text), [[int(1)]]);
    let sub = "(SELECT a, s FROM q WHERE id = 1 UNION ALL SELECT a, s FROM p WHERE id = 1)";
    let text = format!("SELECT id FROM p WHERE (a, s) = {sub}");
    match run(&mut tx, &text).unwrap_err() {
        crate::sql::Error::Evaluation { what, span } => assert_eq!(
            (what, span),
            (
                "a subquery of more than one row where a row value stands",
                at(&text, sub)
            )
        ),
        err => panic!("{err:?}"),
    }
    // `IN` by `nocase`, the columns' own: (1, 'X') and (5, 'y'), then (2, 'Y').
    let text = "SELECT id FROM p WHERE (a, s) IN (SELECT a, s FROM q \
        UNION SELECT 2, s FROM q WHERE id = 2) ORDER BY id";
    assert_eq!(query(&mut tx, text), [[int(1)], [int(2)]]);
    let text = "SELECT id FROM p WHERE (a, s) NOT IN (SELECT a, s FROM q \
        UNION ALL SELECT 7, 'w' FROM q) ORDER BY id";
    // (NULL, 'z') is FALSE against each row, its second pair FALSE: not among them.
    assert_eq!(query(&mut tx, text), [[int(2)], [int(3)]]);
    // A pair compared by a written collation of the compound's column.
    let text = "SELECT id FROM p WHERE (a, s) IN (SELECT a, s COLLATE binary FROM q \
        UNION SELECT 2, 'Y' FROM q) ORDER BY id";
    assert_eq!(query(&mut tx, text), [[int(2)]]);
}
