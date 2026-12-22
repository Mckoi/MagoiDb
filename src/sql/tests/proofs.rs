//! The pass's proofs (`docs/sql-proofs-plan.md`), by hand: the switch (section 3); the two
//! tests of an expression (section 4), `alike` over each form, mirrored and not, and over
//! subqueries and blocks, against `same`, and `refuses`, each line of its table against
//! the evaluator on a row of NULLs and over `model`'s random expressions.

use super::model::{self, Gen};
use super::support::{Sim, check_text, plan_with, query as query_rows, run, setup_tables};
use crate::model::tables::{Db, Tx, Value};
use crate::sql::exec::note::{self, RULES, Rule};
use crate::sql::exec::{self, WALK_FACTOR};
use crate::sql::expr::Bound;
use crate::sql::expr::eval::{Env, eval};
use crate::sql::plan::block::Blocks;
use crate::sql::plan::{Choices, LoopOrder, Node, Reads, Rewrites};
use crate::sql::{self, plan};
use crate::test_support::{Rng, SimCluster};

/// The reference's choices: every table scanned and held, nothing rewritten.
fn held() -> Choices {
    Choices {
        reads: Reads::Held,
        ..Choices::default()
    }
}

/// Stage 1's rewrites alone, a plan as it was before the proofs.
fn conditions() -> Choices {
    Choices {
        rewrites: Rewrites::Conditions,
        ..Choices::default()
    }
}

/// Stages 1 and 3 alone, a plan as it was before the merges
/// (`docs/sql-from-merge-plan.md`): a subquery in `FROM` stays a source of its own.
fn unmerged() -> Choices {
    Choices {
        rewrites: Rewrites::Proofs,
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

/// The select items of `SELECT <items> FROM <table>` bound, their subqueries still bound.
#[track_caller]
fn bound_items(tx: &Tx<Sim>, table: &str, items: &[&str]) -> Vec<Bound> {
    let text = format!("SELECT {} FROM {table}", items.join(", "));
    let prepared = sql::prepare(&text).unwrap();
    let planned = plan::bound_of(tx, &prepared).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    let Blocks::One(block) = planned.blocks else {
        panic!("{text}: one block");
    };
    block.output.into_iter().map(|o| o.value).collect()
}

/// The query `text` bound.
#[track_caller]
fn blocks_of(tx: &Tx<Sim>, text: &str) -> Blocks {
    let prepared = sql::prepare(text).unwrap();
    plan::bound_of(tx, &prepared)
        .unwrap_or_else(|e| panic!("{text}: {e:?}"))
        .blocks
}

const SCHEMA: &str = "CREATE TABLE t (a INTEGER, b INTEGER, c INTEGER, r REAL, s TEXT, \
     n TEXT COLLATE nocase, o BOOLEAN)";

/// The switch (section 3): the proofs on by default and for the reads chosen and given,
/// off for the reference and under `Rewrites::Conditions`, which keeps stage 1's rewrites;
/// passed on to a subquery's choices.
#[test]
fn the_proofs_are_on_but_in_the_reference_and_under_conditions() {
    let lookups = Choices {
        reads: Reads::Lookups,
        order: LoopOrder::Given(vec![1, 0]),
        ..Choices::default()
    };
    let off = Choices {
        rewrites: Rewrites::Off,
        ..Choices::default()
    };
    assert!(Choices::default().proofs() && Choices::default().rewrites());
    assert!(lookups.proofs() && lookups.for_subqueries().proofs());
    let stage_1 = conditions();
    assert!(stage_1.rewrites() && !stage_1.proofs());
    assert!(stage_1.for_subqueries().rewrites() && !stage_1.for_subqueries().proofs());
    assert!(!off.rewrites() && !off.proofs());
    assert!(!held().rewrites() && !held().proofs());
}

/// Asserts what `alike` says of `a` and `b`, both ways round, and that where `same` says
/// they are the same, `alike` does too.
#[track_caller]
fn assert_alike(a: &Bound, b: &Bound, alike: bool, what: &str) {
    assert_eq!(a.alike(b), alike, "{what}: {a:?} against {b:?}");
    assert_eq!(b.alike(a), alike, "{what}, the other way round");
    if a.same(b) {
        assert!(alike, "{what}: the same, and not alike");
    }
}

/// Each form written twice is alike; a comparison alike its mirror by the same `By`, by
/// one pairing of its operands; nothing else commutes.
#[test]
fn a_comparison_is_alike_its_mirror() {
    let (_c, _magoi, db) = setup_tables("sql_proofs_alike");
    make(&db, &[SCHEMA]);
    let tx = db.begin().unwrap();
    for form in [
        "a + 1 = 2",
        "a BETWEEN 1 AND 3",
        "a NOT IN (b, c)",
        "s IS NOT NULL",
        "o IS FALSE",
        "NOT o",
        "-a",
        "CAST(a AS TEXT)",
        "length(s)",
        "s LIKE 'a%'",
        "o AND a = 1",
        "a < b OR b < c",
        "(a, b) < (1, 2)",
    ] {
        let bound = items(&tx, "t", &[form, form]);
        assert_alike(&bound[0], &bound[1], true, form);
    }
    for (a, b, alike) in [
        ("a = b", "b = a", true),
        ("a <> b", "b <> a", true),
        ("a < b", "b > a", true),
        ("a <= b", "b >= a", true),
        ("a > 1", "1 < a", true),
        ("1 = a", "a = 1", true),
        ("a + 1 = b", "b = a + 1", true),
        ("s = 'x'", "'x' = s", true),
        // Another `By`: `nocase` against the column's own.
        ("s = 'x'", "'x' = s COLLATE nocase", false),
        // An operator that is not the mirror, or the same with its operands swapped.
        ("a < b", "b < a", false),
        ("a < b", "a > b", false),
        ("a <= b", "b > a", false),
        ("a = b", "a = c", false),
        // Both left operands of one form: paired straight, so the crossed pairs are not
        // tried; it may say two that are the same are not.
        ("a + 1 = b + 1", "b + 1 = a + 1", false),
        // `AND` stops when decided: its operands stay in the order written.
        ("o AND a = 1", "a = 1 AND o", false),
        ("o OR a = 1", "a = 1 OR o", false),
        // A mirror inside another form.
        ("NOT (a < b)", "NOT (b > a)", true),
        ("o AND a = b", "o AND b = a", true),
    ] {
        let bound = items(&tx, "t", &[a, b]);
        assert_alike(&bound[0], &bound[1], alike, &format!("{a} against {b}"));
        // Stage 1's test is not widened: a mirror is not the same.
        if a != b && alike {
            assert!(!bound[0].same(&bound[1]), "{a} the same as {b}");
        }
    }
}

/// Two subqueries alike in the same form, with the same `By`, operator, quantifier and
/// captures, their blocks alike; never `same`.
#[test]
fn two_subqueries_are_alike_by_their_blocks() {
    let (_c, _magoi, db) = setup_tables("sql_proofs_alike_subqueries");
    make(
        &db,
        &[SCHEMA, "CREATE TABLE u (x INTEGER PRIMARY KEY, y TEXT)"],
    );
    let tx = db.begin().unwrap();
    for (a, b, alike) in [
        ("(SELECT max(x) FROM u)", "(SELECT max(x) FROM u)", true),
        ("(SELECT max(x) FROM u)", "(SELECT min(x) FROM u)", false),
        ("(SELECT max(x) FROM u)", "(SELECT max(x) FROM u v)", false),
        ("EXISTS (SELECT 1 FROM u)", "EXISTS (SELECT 1 FROM u)", true),
        (
            "EXISTS (SELECT 1 FROM u)",
            "(SELECT 1 FROM u) IS NOT NULL",
            false,
        ),
        ("a IN (SELECT x FROM u)", "a IN (SELECT x FROM u)", true),
        (
            "a IN (SELECT x FROM u)",
            "a NOT IN (SELECT x FROM u)",
            false,
        ),
        ("a IN (SELECT x FROM u)", "b IN (SELECT x FROM u)", false),
        (
            "s IN (SELECT y FROM u)",
            "s IN (SELECT y COLLATE nocase FROM u)",
            false,
        ),
        (
            "a > ANY (SELECT x FROM u)",
            "a > ANY (SELECT x FROM u)",
            true,
        ),
        (
            "a > ANY (SELECT x FROM u)",
            "a > ALL (SELECT x FROM u)",
            false,
        ),
        (
            "a > ANY (SELECT x FROM u)",
            "a < ANY (SELECT x FROM u)",
            false,
        ),
        (
            "(a, b) IN (SELECT x, x FROM u)",
            "(a, b) IN (SELECT x, x FROM u)",
            true,
        ),
        (
            "(a, b) > ANY (SELECT x, x FROM u)",
            "(a, b) > ANY (SELECT x, x FROM u)",
            true,
        ),
        // Rows that differ in `negated`, in the operator, the quantifier or a collation, or
        // in their length; and one value by its collation.
        (
            "(a, b) IN (SELECT x, x FROM u)",
            "(a, b) NOT IN (SELECT x, x FROM u)",
            false,
        ),
        (
            "(a, b) IN (SELECT x, x FROM u)",
            "(a, b, c) IN (SELECT x, x, x FROM u)",
            false,
        ),
        (
            "(a, s) IN (SELECT x, y FROM u)",
            "(a, s) IN (SELECT x, y COLLATE nocase FROM u)",
            false,
        ),
        (
            "(a, b) > ANY (SELECT x, x FROM u)",
            "(a, b) > ALL (SELECT x, x FROM u)",
            false,
        ),
        (
            "(a, b) > ANY (SELECT x, x FROM u)",
            "(a, b) >= ANY (SELECT x, x FROM u)",
            false,
        ),
        (
            "(a, b) > ANY (SELECT x, x FROM u)",
            "(a, b, c) > ANY (SELECT x, x, x FROM u)",
            false,
        ),
        (
            "(a, s) > ANY (SELECT x, y FROM u)",
            "(a, s) > ANY (SELECT x, y COLLATE nocase FROM u)",
            false,
        ),
        (
            "s > ANY (SELECT y FROM u)",
            "s > ANY (SELECT y COLLATE nocase FROM u)",
            false,
        ),
        // Correlated: by the same captures.
        (
            "(SELECT max(x) FROM u WHERE x = t.a)",
            "(SELECT max(x) FROM u WHERE x = t.a)",
            true,
        ),
        (
            "(SELECT max(x) FROM u WHERE x = t.a)",
            "(SELECT max(x) FROM u WHERE x = t.b)",
            false,
        ),
        (
            "(SELECT max(x) FROM u WHERE x = t.a)",
            "(SELECT max(x) FROM u WHERE t.a = x)",
            true,
        ),
        // Every part of a block.
        (
            "(SELECT y FROM u WHERE x > 1 GROUP BY y HAVING count(*) > 1 ORDER BY y LIMIT 1)",
            "(SELECT y FROM u WHERE x > 1 GROUP BY y HAVING count(*) > 1 ORDER BY y LIMIT 1)",
            true,
        ),
        (
            "(SELECT y FROM u GROUP BY y ORDER BY y LIMIT 1)",
            "(SELECT y FROM u GROUP BY y ORDER BY y LIMIT 2)",
            false,
        ),
        (
            "(SELECT y FROM u GROUP BY y ORDER BY y LIMIT 1)",
            "(SELECT y FROM u GROUP BY y ORDER BY y DESC LIMIT 1)",
            false,
        ),
        (
            "(SELECT DISTINCT y FROM u LIMIT 1)",
            "(SELECT y FROM u LIMIT 1)",
            false,
        ),
        (
            "(SELECT u.y FROM u JOIN u v ON v.x = u.x LIMIT 1)",
            "(SELECT u.y FROM u JOIN u v ON v.x = u.x LIMIT 1)",
            true,
        ),
        (
            "(SELECT u.y FROM u JOIN u v ON v.x = u.x LIMIT 1)",
            "(SELECT u.y FROM u LEFT JOIN u v ON v.x = u.x LIMIT 1)",
            false,
        ),
        // A subquery in `FROM` is alike nothing.
        (
            "(SELECT max(d.x) FROM (SELECT x FROM u) d)",
            "(SELECT max(d.x) FROM (SELECT x FROM u) d)",
            false,
        ),
        // A compound: its arms, `once` and `by`.
        (
            "(SELECT x FROM u UNION SELECT a FROM t LIMIT 1)",
            "(SELECT x FROM u UNION SELECT a FROM t LIMIT 1)",
            true,
        ),
        (
            "(SELECT x FROM u UNION SELECT a FROM t LIMIT 1)",
            "(SELECT x FROM u UNION ALL SELECT a FROM t LIMIT 1)",
            false,
        ),
        // A subquery inside a subquery's block.
        (
            "(SELECT max(x) FROM u WHERE x > (SELECT min(a) FROM t))",
            "(SELECT max(x) FROM u WHERE x > (SELECT min(a) FROM t))",
            true,
        ),
        (
            "(SELECT max(x) FROM u WHERE x > (SELECT min(a) FROM t))",
            "(SELECT max(x) FROM u WHERE x > (SELECT min(b) FROM t))",
            false,
        ),
    ] {
        let bound = bound_items(&tx, "t", &[a, b]);
        assert_alike(&bound[0], &bound[1], alike, &format!("{a} against {b}"));
        assert!(
            !bound[0].same(&bound[1]),
            "{a}: a subquery is never the same"
        );
    }
    // Two blocks alike, and not: a statement's, bound.
    let a = blocks_of(&tx, "SELECT a FROM t WHERE b = c ORDER BY a");
    assert!(a.alike(&blocks_of(&tx, "SELECT a FROM t WHERE c = b ORDER BY a")));
    assert!(!a.alike(&blocks_of(
        &tx,
        "SELECT a FROM t WHERE c = b ORDER BY a DESC"
    )));
    assert!(!a.alike(&blocks_of(
        &tx,
        "SELECT a AS z FROM t x WHERE c = b ORDER BY a"
    )));
    let Blocks::One(one) = &a else {
        panic!("one block");
    };
    assert!(one.alike(one));
}

/// Whether `bound` holds a subquery.
fn holds_a_subquery(bound: &Bound) -> bool {
    let mut stack = vec![bound];
    while let Some(b) = stack.pop() {
        if b.parts(&mut stack).is_some() {
            return true;
        }
    }
    false
}

/// What `bound` gives for `row`, as `Some(true)` for TRUE, `Some(false)` for anything else
/// and `None` for an error.
fn is_true(tx: &Tx<Sim>, bound: &Bound, row: &[Value]) -> Option<bool> {
    let collations = tx.db().collations();
    match eval(bound, row, &Env::plain(collations)) {
        Ok(v) => Some(*v == Value::Boolean(true)),
        Err(_) => None,
    }
}

/// `refuses`, each line of its table (section 4): for the columns named, whether it says
/// the form is never TRUE where they are NULL; and where it says so, the evaluator on a
/// row of NULLs in those columns, the others of several values, gives no TRUE.
#[test]
fn each_line_of_the_table_of_refusals() {
    let (_c, _magoi, db) = setup_tables("sql_proofs_refuses");
    make(&db, &[SCHEMA]);
    let tx = db.begin().unwrap();
    // `t`'s columns: a 0, b 1, c 2, r 3, s 4, n 5, o 6.
    fn a(p: usize) -> bool {
        p == 0
    }
    fn a_b(p: usize) -> bool {
        p <= 1
    }
    fn o(p: usize) -> bool {
        p == 6
    }
    fn s(p: usize) -> bool {
        p == 4
    }
    type Null = &'static dyn Fn(usize) -> bool;
    let lines: Vec<(&str, Null, bool)> = vec![
        ("a = 1", &a, true),
        ("1 < a", &a, true),
        ("a = b", &a, true),
        ("-a = 1", &a, true),
        ("a + b > 0", &a, true),
        ("a / b > 0", &a, true),
        ("CAST(a AS TEXT) = '1'", &a, true),
        ("abs(a) = 1", &a, true),
        ("coalesce(a, 1) = 1", &a, false),
        ("nullif(a, 1) IS NULL", &a, false),
        ("a BETWEEN 1 AND 3", &a, true),
        ("a NOT BETWEEN 1 AND 3", &a, true),
        ("b BETWEEN a AND 3", &a, true),
        ("b BETWEEN 1 AND a", &a, true),
        ("b NOT BETWEEN a AND 3", &a, false),
        ("a IN (1, 2)", &a, true),
        ("a NOT IN (1, 2)", &a, true),
        ("b IN (a, 2)", &a, false),
        ("s LIKE 'x%'", &s, true),
        ("s NOT LIKE 'x%'", &s, true),
        ("'x' LIKE s", &s, true),
        ("a IS NOT NULL", &a, true),
        ("a IS NULL", &a, false),
        ("o IS TRUE", &o, true),
        ("o IS FALSE", &o, true),
        ("o IS NOT TRUE", &o, false),
        ("o IS NOT FALSE", &o, false),
        ("(a = 1) IS TRUE", &a, true),
        ("(a = 1 AND b = 2) IS TRUE", &a, true),
        ("(a = 1 OR b = 2) IS FALSE", &a, false),
        ("NOT (a = 1)", &a, true),
        ("NOT (a IS NULL)", &a, false),
        ("NOT o", &o, true),
        ("o", &o, true),
        ("b = 2 AND a = 1", &a, true),
        ("b = 2 OR a = 1", &a, false),
        ("b = 2 OR a = 1", &a_b, true),
        ("a = 1 OR a > 4", &a, true),
        ("a + b = 1 OR b > 4", &a_b, true),
        ("a IN (SELECT b FROM t x)", &a, true),
        ("a NOT IN (SELECT b FROM t x)", &a, false),
        ("a > ANY (SELECT b FROM t x)", &a, true),
        ("a > ALL (SELECT b FROM t x)", &a, false),
        ("(SELECT t.a FROM t x LIMIT 1) = 1", &a, false),
        ("EXISTS (SELECT 1 FROM t x WHERE t.a = 1)", &a, false),
        ("(a, b) = (1, 2)", &a, true),
        ("(a, b) < (1, 2)", &a, false),
        ("TRUE", &a, false),
        ("b = 1", &a, false),
        // An escape read for each row is NULL where its column is; one that is not named
        // tells nothing.
        ("'x' LIKE 'x' ESCAPE s", &s, true),
        ("'x' LIKE 'x' ESCAPE n", &s, false),
        // Not TRUE is less than NULL: it can be FALSE, whose `NOT` and whose `IS FALSE` are
        // TRUE.
        ("a IN ()", &a, true),
        ("NOT (a IN ())", &a, false),
        ("NOT (b BETWEEN a AND 3)", &a, false),
        ("NOT (a = 1 AND b = 3)", &a, false),
        ("(a = 1 AND b = 3) IS FALSE", &a, false),
        ("(b BETWEEN a AND 3) IS FALSE", &a, false),
        ("NOT (a IS NOT NULL)", &a, false),
        ("(a IS NOT NULL) IS FALSE", &a, false),
        ("NOT (a IN (SELECT b FROM t x))", &a, false),
        ("NOT (a > ANY (SELECT b FROM t x))", &a, false),
        // NULL is enough for both.
        ("NOT (a BETWEEN 1 AND 3)", &a, true),
        ("(a = 1) IS FALSE", &a, true),
        ("(a IN (1, 2)) IS FALSE", &a, true),
    ];
    let texts: Vec<&str> = lines.iter().map(|(t, _, _)| *t).collect();
    let bounds = items(&tx, "t", &texts);
    let values = [
        vec![Value::Integer(1), Value::Integer(2), Value::Integer(0)],
        vec![Value::Integer(-3), Value::Null, Value::Integer(1)],
    ];
    for ((text, null, refuses), bound) in lines.iter().zip(&bounds) {
        assert_eq!(bound.refuses(*null), *refuses, "{text}: {bound:?}");
        if !refuses || holds_a_subquery(bound) {
            continue;
        }
        for v in &values {
            let mut row = vec![
                v[0].clone(),
                v[1].clone(),
                v[2].clone(),
                Value::Real(1.5),
                Value::text("xy"),
                Value::text("X"),
                Value::Boolean(true),
            ];
            for (p, value) in row.iter_mut().enumerate() {
                if null(p) {
                    *value = Value::Null;
                }
            }
            assert_ne!(is_true(&tx, bound, &row), Some(true), "{text}: {row:?}");
        }
    }
    // `NOT IN ()` is TRUE whatever the operand: no refusal; `IN ()` FALSE whatever it is.
    let empty = |list: &str| -> Bound {
        let text = format!("SELECT a FROM t WHERE {list}");
        let Node::Query {
            filter: Some(filter),
            ..
        } = plan_with(&tx, &text, &held()).0
        else {
            panic!("{text}: a filter");
        };
        filter
    };
    let not_in = empty("a NOT IN ()");
    assert!(!not_in.refuses(&a), "{not_in:?}");
}

/// `model`'s random BOOLEAN expressions: where `refuses` says one is never TRUE for a row
/// NULL in a random set of columns, the evaluator gives no TRUE for `model`'s rows with
/// those columns NULL.
#[test]
fn random_expressions_refuse_as_they_evaluate() {
    let (_c, _magoi, db) = setup_tables("sql_proofs_refuses_random");
    let mut tx = db.begin().unwrap();
    model::setup(&mut tx, &[]);
    let mut rng = Rng::new(1_231);
    let rows = model::rows(&mut rng, 30);
    let (mut refused, mut checked) = (0, 0);
    for _ in 0..1_500 {
        let mut g = Gen { rng: &mut rng };
        let mut x = g.of(crate::model::tables::Type::Boolean, 4);
        let mut text = String::new();
        model::write(&mut x, &mut text);
        let bound = &items(&tx, "m", &[&text])[0];
        let columns = model::COLUMNS.len();
        let mask = g.rng.below(1 << columns);
        let null = |p: usize| mask & (1 << p) != 0;
        if !bound.refuses(&null) {
            continue;
        }
        refused += 1;
        if holds_a_subquery(bound) {
            continue;
        }
        for row in &rows {
            let mut row = row.clone();
            for (p, value) in row.iter_mut().enumerate() {
                if null(p) {
                    *value = Value::Null;
                }
            }
            checked += 1;
            assert_ne!(is_true(&tx, bound, &row), Some(true), "{text}: {row:?}");
        }
    }
    assert!(
        refused > 200 && checked > 5_000,
        "{refused} refused, {checked} rows"
    );
}

// A block's tail (sections 6 to 8).

/// The tables of the plan's runs (section 23): `users` with a unique `nocase` name and an
/// index on `(age, boss)`, `orders` with one on `(user_id, at)`, `profiles` whose key is a
/// user's.
const SHOP: &[&str] = &[
    "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL COLLATE nocase, \
     age INTEGER, boss INTEGER, UNIQUE (name))",
    "CREATE INDEX users_age ON users (age, boss)",
    "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, total INTEGER, \
     at INTEGER)",
    "CREATE INDEX orders_user ON orders (user_id, at)",
    "CREATE TABLE profiles (user_id INTEGER PRIMARY KEY, bio TEXT)",
    "INSERT INTO users VALUES (1, 'ann', 30, 5), (2, 'Bob', 30, 1), (3, 'cat', 40, 1), \
     (4, 'dan', 25, 1), (5, 'Eve', NULL, 3)",
    "INSERT INTO orders VALUES (1, 1, 10, 100), (2, 1, 20, 200), (3, 2, 30, 100), \
     (4, 3, 5, 300), (5, 9, 25, 100)",
    "INSERT INTO profiles VALUES (1, 'a'), (3, NULL), (7, 'x')",
];

fn shop(name: &str) -> (SimCluster, crate::engine::Engine<Sim>, Db<Sim>) {
    let (c, engine, db) = setup_tables(name);
    make(&db, SHOP);
    (c, engine, db)
}

/// The text of `text`'s plan by `choices`, and how often each rule fired planning it.
#[track_caller]
fn planned(tx: &Tx<Sim>, text: &str, choices: &Choices) -> (String, [u64; RULES]) {
    note::rules();
    let plan = plan_with(tx, text, choices);
    let fired = note::rules();
    (check_text(&plan), fired)
}

/// What `text` gives by `choices`, run at `factor`, and the rows it read by id and walked.
#[track_caller]
fn rows_at(
    tx: &mut Tx<Sim>,
    text: &str,
    choices: &Choices,
    factor: u64,
) -> (Vec<Vec<Value>>, (u64, u64)) {
    let plan = plan_with(tx, text, choices);
    note::take();
    let rows = exec::run_with(tx, plan, factor)
        .unwrap_or_else(|e| panic!("{text}: {e:?}"))
        .rows()
        .to_vec();
    (rows, note::take())
}

/// Asserts that `rule` fired planning `text` with the proofs and its text is `lines`, and
/// that it gives the rows stage 1 alone gives, in their order where `same_order`, at each
/// factor.
#[track_caller]
fn assert_proved(tx: &mut Tx<Sim>, text: &str, rule: Rule, lines: &[&str], same_order: bool) {
    let (got, fired) = planned(tx, text, &Choices::default());
    assert!(
        fired[rule as usize] > 0,
        "{text}: {rule:?} fired none: {fired:?}"
    );
    assert_eq!(got, lines.join("\n"), "\n{text}");
    let (before, _) = planned(tx, text, &conditions());
    assert_ne!(got, before, "{text}: the plan did not change");
    for factor in [0, WALK_FACTOR, u64::MAX] {
        let (mut a, _) = rows_at(tx, text, &Choices::default(), factor);
        let (mut b, _) = rows_at(tx, text, &conditions(), factor);
        if !same_order {
            a.sort_by_key(|r| format!("{r:?}"));
            b.sort_by_key(|r| format!("{r:?}"));
        }
        assert_eq!(a, b, "{text} at {factor}");
    }
}

/// Asserts that `rule` did not fire planning `text`, and the plan is stage 1's.
#[track_caller]
fn assert_not_proved(tx: &Tx<Sim>, text: &str, rule: Rule) {
    let (got, fired) = planned(tx, text, &Choices::default());
    assert_eq!(fired[rule as usize], 0, "{text}: {rule:?} fired");
    let (before, _) = planned(tx, text, &conditions());
    assert_eq!(got, before, "{text}");
}

/// Section 6: aggregates of one function, `DISTINCT` and collation, of arguments alike,
/// computed once; the row a group shows as the aggregates written decide it.
#[test]
fn an_aggregate_written_twice_is_computed_once() {
    let (_c, _magoi, db) = shop("sql_proofs_merged");
    let mut tx = db.begin().unwrap();
    assert_proved(
        &mut tx,
        "SELECT age, count(*), count(*) FROM users GROUP BY age HAVING count(*) > 1",
        Rule::Merged,
        &[
            "having count(*) > 1",
            "  group by age",
            "    aggregates: count(*)",
            "    scan users",
            "      columns: age",
            r#"output: age INTEGER = age, "count(*)" INTEGER = count(*), "count(*)" INTEGER = count(*)"#,
        ],
        true,
    );
    // Two `min` written: each group shows its first row, not the row of the least `age`.
    let text = "SELECT min(age), min(age), name FROM users GROUP BY boss ORDER BY name";
    let (rows, _) = rows_at(&mut tx, text, &Choices::default(), 0);
    assert_eq!(
        rows,
        [
            vec![Value::Integer(30), Value::Integer(30), Value::text("ann")],
            vec![Value::Integer(25), Value::Integer(25), Value::text("Bob")],
            vec![Value::Null, Value::Null, Value::text("Eve")],
        ]
    );
    assert_proved(
        &mut tx,
        text,
        Rule::Merged,
        &[
            "sort name COLLATE nocase",
            "  group by boss",
            "    aggregates: min(age)",
            "    scan users",
            "      columns: name, age, boss",
            r#"output: "min(age)" INTEGER = min(age), "min(age)" INTEGER = min(age), name TEXT = name"#,
        ],
        true,
    );
    // One `max` written: its row; merged beside another, its place moved.
    let text = "SELECT count(*), max(age), name, count(*) FROM users GROUP BY boss ORDER BY name";
    let (rows, _) = rows_at(&mut tx, text, &Choices::default(), 0);
    assert_eq!(rows[1][2], Value::text("cat"));
    assert_proved(
        &mut tx,
        text,
        Rule::Merged,
        &[
            "sort name COLLATE nocase",
            "  group by boss",
            "    aggregates: count(*), max(age)",
            "    shows: the row of max(age)",
            "    scan users",
            "      columns: name, age, boss",
            r#"output: "count(*)" INTEGER = count(*), "max(age)" INTEGER = max(age), name TEXT = name, "count(*)" INTEGER = count(*)"#,
        ],
        true,
    );
    // Not one: another `DISTINCT`, another collation, other arguments.
    for text in [
        "SELECT count(age), count(DISTINCT age) FROM users",
        "SELECT min(name), min(name COLLATE binary) FROM users",
        "SELECT sum(age), sum(boss) FROM users",
    ] {
        assert_not_proved(&tx, text, Rule::Merged);
    }
}

/// Section 7: a `DISTINCT` proved away where the items that are bare columns are a key of
/// the rows, or one row reaches it, or its grouping's keys are its items; then a plain
/// query, its rows read as one's.
#[test]
fn a_distinct_proved_away() {
    let (_c, _magoi, db) = shop("sql_proofs_distinct");
    let mut tx = db.begin().unwrap();
    // The opening's first statement: the plain query reads the key's index in its order.
    let text = "SELECT DISTINCT id, name FROM users ORDER BY id, name LIMIT 2";
    assert_proved(
        &mut tx,
        text,
        Rule::Distinct,
        &[
            "limit 2",
            "  sort id",
            "    search users",
            "      index users_pkey: all",
            "      ids: index order",
            "      columns: id, name",
            "output: id INTEGER = id, name TEXT = name",
        ],
        true,
    );
    let (_, (by_id, walked)) = rows_at(&mut tx, text, &Choices::default(), 0);
    assert_eq!(
        (by_id, walked),
        (2, 0),
        "{text}: the read stops at the window"
    );
    // The rows of a plain query, in the read's order, not the result's columns'.
    assert_proved(
        &mut tx,
        "SELECT DISTINCT name, age FROM users WHERE age > 20",
        Rule::Distinct,
        &[
            "search users",
            "  index users_age: age > 20",
            "  columns: name, age",
            "output: name TEXT = name, age INTEGER = age",
        ],
        false,
    );
    // One row; a grouping by its items; a grouping of no `GROUP BY`.
    for (text, lines) in [
        (
            "SELECT DISTINCT boss FROM users WHERE id = 3",
            &[
                "search users",
                "  index users_pkey: id = 3",
                "  columns: boss",
                "output: boss INTEGER = boss",
            ][..],
        ),
        (
            "SELECT DISTINCT boss, count(*) FROM users GROUP BY boss",
            &[
                "group by boss",
                "  aggregates: count(*)",
                "  scan users",
                "    columns: boss",
                r#"output: boss INTEGER = boss, "count(*)" INTEGER = count(*)"#,
            ][..],
        ),
        (
            "SELECT DISTINCT count(*) FROM users",
            &[
                "group",
                "  aggregates: count(*)",
                "  count(*) from: the length of index users_pkey",
                r#"output: "count(*)" INTEGER = count(*)"#,
            ][..],
        ),
    ] {
        assert_proved(&mut tx, text, Rule::Distinct, lines, false);
    }
    // Not proved: another collation than the key's; a column of no key; a `LIMIT 1`'s one
    // row, which says nothing of the rows that reach the `DISTINCT`; a grouping's key that
    // is no item.
    for text in [
        "SELECT DISTINCT name COLLATE binary FROM users",
        "SELECT DISTINCT age, boss FROM users",
        "SELECT DISTINCT boss FROM users LIMIT 1",
        "SELECT DISTINCT count(*) FROM users GROUP BY boss",
    ] {
        assert_not_proved(&tx, text, Rule::Distinct);
    }
    // The `LIMIT 1` takes the least `boss`, the first of the result's columns' order, not
    // the first row's.
    let (rows, _) = rows_at(
        &mut tx,
        "SELECT DISTINCT boss FROM users LIMIT 1",
        &Choices::default(),
        0,
    );
    assert_eq!(rows, [vec![Value::Integer(1)]]);
}

/// Section 8: sort keys that order nothing, each rule, and beside it the key that stays.
#[test]
fn sort_keys_that_order_nothing() {
    let (_c, _magoi, db) = shop("sql_proofs_keys");
    let mut tx = db.begin().unwrap();
    for (text, lines) in [
        // One row; a grouping of no `GROUP BY`.
        (
            "SELECT id FROM users WHERE id = 3 ORDER BY age, name",
            &[
                "search users",
                "  index users_pkey: id = 3",
                "  ids: sorted",
                "  rows: id from the index",
                "output: id INTEGER = id",
            ][..],
        ),
        (
            "SELECT count(*) FROM users ORDER BY count(*)",
            &[
                "group",
                "  aggregates: count(*)",
                "  count(*) from: the length of index users_pkey",
                r#"output: "count(*)" INTEGER = count(*)"#,
            ][..],
        ),
        // A fixed column.
        (
            "SELECT name FROM users WHERE age = 30 ORDER BY age, name LIMIT 1",
            &[
                "limit 1",
                "  sort name COLLATE nocase",
                "    search users",
                "      index users_age: age = 30",
                "      ids: sorted",
                "      columns: name",
                "output: name TEXT = name",
            ][..],
        ),
        // A key again; a key of an earlier key's class.
        (
            "SELECT id FROM users ORDER BY age, boss, age DESC",
            &[
                "sort age, boss",
                "  scan users",
                "    columns: id, age, boss",
                "output: id INTEGER = id",
            ][..],
        ),
        (
            "SELECT age FROM users WHERE age = boss ORDER BY age, boss",
            &[
                "sort age",
                "  scan users",
                "    columns: age, boss",
                "    filter: age = boss",
                "output: age INTEGER = age",
            ][..],
        ),
        // Past a key.
        (
            "SELECT id, name FROM users ORDER BY id, name",
            &[
                "sort id",
                "  scan users",
                "    columns: id, name",
                "output: id INTEGER = id, name TEXT = name",
            ][..],
        ),
        // A grouping's keys: past them, and the rows come in their order.
        (
            "SELECT age, boss, count(*) FROM users GROUP BY age, boss ORDER BY age, boss, count(*)",
            &[
                "group by age, boss",
                "  aggregates: count(*)",
                "  scan users",
                "    columns: age, boss",
                r#"output: age INTEGER = age, boss INTEGER = boss, "count(*)" INTEGER = count(*)"#,
            ][..],
        ),
        (
            "SELECT age, count(*) FROM users GROUP BY age ORDER BY age",
            &[
                "group by age",
                "  aggregates: count(*)",
                "  scan users",
                "    columns: age",
                r#"output: age INTEGER = age, "count(*)" INTEGER = count(*)"#,
            ][..],
        ),
        // Every key of a grouping, all descending: the groups read backwards
        // (`docs/sql-ordered-reads-plan.md`, section 12).
        (
            "SELECT age, count(*) FROM users GROUP BY age ORDER BY age DESC",
            &[
                "group by age, last first",
                "  aggregates: count(*)",
                "  scan users",
                "    columns: age",
                r#"output: age INTEGER = age, "count(*)" INTEGER = count(*)"#,
            ][..],
        ),
        // A `SELECT DISTINCT`'s first items.
        (
            "SELECT DISTINCT age, boss FROM users ORDER BY age",
            &[
                "distinct",
                "  scan users",
                "    columns: age, boss",
                "output: age INTEGER = age, boss INTEGER = boss",
            ][..],
        ),
    ] {
        assert_proved(&mut tx, text, Rule::Keys, lines, true);
    }
    for text in [
        // A grouping's second key, its first key alone descending, an aggregate first.
        "SELECT age, boss, count(*) FROM users GROUP BY age, boss ORDER BY boss",
        "SELECT age, boss, count(*) FROM users GROUP BY age, boss ORDER BY age DESC",
        "SELECT age FROM users GROUP BY age ORDER BY count(*), age",
        // A `DISTINCT`'s second item first.
        "SELECT DISTINCT age, boss FROM users ORDER BY boss",
        // A column fixed in another collation than the key's.
        "SELECT user_id FROM profiles WHERE bio = 'A' COLLATE nocase ORDER BY bio, user_id",
        // A column of no key.
        "SELECT id FROM users ORDER BY boss, id",
    ] {
        assert_not_proved(&tx, text, Rule::Keys);
    }
}

/// A block of one source whose keys all went reads in row id order: the order the sort
/// read its rows in and left its ties in, read by id (a factor of 0) through an index
/// whose order is not the ids'.
#[test]
fn a_block_whose_keys_went_reads_in_row_id_order() {
    let (_c, _magoi, db) = shop("sql_proofs_by_row_id");
    let mut tx = db.begin().unwrap();
    // `users_age` holds `(30, 1)` for id 2 before `(30, 5)` for id 1.
    let text = "SELECT id FROM users WHERE age = 30 ORDER BY age";
    assert_proved(
        &mut tx,
        text,
        Rule::Keys,
        &[
            "search users",
            "  index users_age: age = 30",
            "  ids: sorted",
            "  columns: id",
            "output: id INTEGER = id",
        ],
        true,
    );
    let (rows, _) = rows_at(&mut tx, text, &Choices::default(), 0);
    assert_eq!(rows, [vec![Value::Integer(1)], vec![Value::Integer(2)]]);
}

// Subqueries (sections 9 and 10).

/// Section 9: what each holder does not read, left out before the read; and beside each,
/// what stays: an `EXISTS`'s `DISTINCT` beside an offset, an `IN`'s keys beside a
/// `LIMIT`, a scalar subquery's `DISTINCT`, a subquery in `FROM` the block reads in its
/// order.
#[test]
fn what_a_subquerys_holder_does_not_read() {
    let (_c, _magoi, db) = shop("sql_proofs_holders");
    make(
        &db,
        &[
            "CREATE TABLE notes (id INTEGER PRIMARY KEY, user_id INTEGER, bio TEXT COLLATE nocase)",
            "INSERT INTO notes VALUES (1, 1, 'x'), (2, 3, 'X')",
        ],
    );
    let mut tx = db.begin().unwrap();
    for (text, lines) in [
        (
            "SELECT id FROM users u WHERE EXISTS (SELECT DISTINCT o.total FROM orders o \
             WHERE o.user_id = u.id ORDER BY o.total)",
            &[
                "scan users AS u",
                "  columns: id",
                "  filter: EXISTS (subquery 0)",
                "    subquery 0, run for each row",
                "      search orders AS o",
                "        index orders_user, made when the read opens: user_id = outer(id)",
                "        columns: total",
                "output: id INTEGER = id",
            ][..],
        ),
        (
            "SELECT id FROM users u WHERE EXISTS (SELECT name FROM users \
             UNION SELECT bio FROM notes n WHERE n.user_id = u.id)",
            &[
                "scan users AS u",
                "  columns: id",
                "  filter: EXISTS (subquery 0)",
                "    subquery 0, run for each row",
                "      union all",
                "        arm 1",
                "          scan users",
                "            columns: name",
                "        arm 2",
                "          scan notes AS n",
                "            columns: user_id, bio",
                "            filter: user_id = outer(id)",
                "output: id INTEGER = id",
            ][..],
        ),
        (
            "SELECT id FROM users WHERE id IN (SELECT user_id FROM orders ORDER BY at)",
            &[
                "search users",
                "  index users_pkey, made when the read opens: id IN (subquery 0)",
                "    subquery 0, run at most once",
                "      scan orders",
                "        columns: user_id",
                "      output: user_id INTEGER = user_id",
                "  rows: id from the index",
                "  filter: id IN (subquery 0)",
                "output: id INTEGER = id",
            ][..],
        ),
        (
            "SELECT id FROM users WHERE age > ALL (SELECT DISTINCT total FROM orders \
             WHERE total < 20 ORDER BY total)",
            &[
                "search users",
                "  index users_age, made when the read opens: age > ALL (subquery 0)",
                "    subquery 0, run at most once",
                "      scan orders",
                "        columns: total",
                "        filter: total < 20",
                "      output: total INTEGER = total",
                "  columns: id",
                "output: id INTEGER = id",
            ][..],
        ),
        (
            "SELECT (SELECT DISTINCT total FROM orders WHERE user_id = 2 ORDER BY at) \
             FROM users WHERE id = 1",
            &[
                "search users",
                "  index users_pkey: id = 1",
                "  rows: none read",
                "output: \"(SELECT DISTINCT total FROM orders WHERE user_id = 2 ORDER BY at)\" \
                 INTEGER = (subquery 0)",
                "  subquery 0, run at most once",
                "    distinct",
                "      search orders",
                "        index orders_user: user_id = 2",
                "        ids: sorted",
                "        columns: total",
                "    output: total INTEGER = total",
            ][..],
        ),
        (
            "SELECT t.user_id, u.name FROM (SELECT * FROM orders ORDER BY at) t \
             JOIN users u ON u.id = t.user_id",
            &[
                "join",
                "  scan (subquery 0) AS t",
                "    subquery 0, in FROM, run once, its rows read as they are made",
                "      scan orders",
                "      output: id INTEGER = id, user_id INTEGER = user_id, \
                 total INTEGER = total, at INTEGER = at",
                "  hold users AS u",
                "    columns: id, name",
                "    keyed by: u.id = t.user_id",
                "    joining: u.id = t.user_id",
                "output: user_id INTEGER = t.user_id, name TEXT = u.name",
            ][..],
        ),
    ] {
        // Without the merges, which would take the subquery in `FROM` into its block.
        let (got, fired) = planned(&tx, text, &unmerged());
        assert!(fired[Rule::Holder as usize] > 0, "{text}: {fired:?}");
        assert_eq!(got, lines.join("\n"), "\n{text}");
        for factor in [0, WALK_FACTOR, u64::MAX] {
            let (mut a, _) = rows_at(&mut tx, text, &unmerged(), factor);
            let (mut b, _) = rows_at(&mut tx, text, &conditions(), factor);
            a.sort_by_key(|r| format!("{r:?}"));
            b.sort_by_key(|r| format!("{r:?}"));
            assert_eq!(a, b, "{text} at {factor}");
        }
    }
    // An `EXISTS` of a `DISTINCT` stops at its first row: one row read for `u.id = 1`.
    let text = "SELECT id FROM users u WHERE u.id = 1 AND EXISTS (SELECT DISTINCT o.total \
                FROM orders o WHERE o.user_id = u.id)";
    let (rows, (by_id, walked)) = rows_at(&mut tx, text, &Choices::default(), 0);
    assert_eq!(rows, [vec![Value::Integer(1)]]);
    // The user's key read alone (`docs/sql-new-reads-plan.md`, section 14): no row of it.
    assert_eq!(by_id + walked, 1, "{text}: one order");
    // What stays: the `DISTINCT` beside an offset (the keys go), the keys beside a
    // `LIMIT`, a scalar subquery's `DISTINCT`, a subquery in `FROM` the block reads in its
    // order.
    for (text, stays) in [
        (
            "SELECT id FROM users u WHERE EXISTS (SELECT DISTINCT o.total FROM orders o \
             WHERE o.user_id = u.id ORDER BY o.total LIMIT 1 OFFSET 1)",
            "distinct",
        ),
        (
            "SELECT id FROM users WHERE id IN (SELECT user_id FROM orders ORDER BY at LIMIT 2)",
            "sort at",
        ),
        (
            "SELECT (SELECT DISTINCT total FROM orders WHERE user_id = 1) FROM users",
            "distinct",
        ),
        (
            "SELECT t.user_id FROM (SELECT * FROM orders ORDER BY at) t",
            "sort at",
        ),
        (
            "SELECT t.user_id, count(*) FROM (SELECT * FROM orders ORDER BY at) t, users \
             GROUP BY t.user_id",
            "sort at",
        ),
    ] {
        let (got, _) = planned(&tx, text, &Choices::default());
        assert!(got.contains(stays), "{text}: {got}");
    }
    // A scalar subquery of two rows that are equal is still an error.
    let text = "SELECT (SELECT DISTINCT user_id FROM orders WHERE id < 3) FROM users WHERE id = 1";
    assert_eq!(query_rows(&mut tx, text), [vec![Value::Integer(1)]]);
    let text =
        "SELECT (SELECT user_id FROM orders WHERE id < 3 ORDER BY at) FROM users WHERE id = 1";
    assert!(run(&mut tx, text).is_err(), "{text}");
}

/// The review: where the order of a block's rows reaches a value of what holds it (a
/// group's shown row, the row a plain `UNION` keeps of rows equal in its collations), its
/// `DISTINCT` is not proved away and a subquery in its `FROM` keeps its sort, through any
/// number of blocks that pass the order on; beside each, the shape where the rule still
/// fires.
#[test]
fn an_order_that_reaches_a_value_is_kept() {
    let (_c, _magoi, db) = setup_tables("sql_proofs_ordered");
    make(
        &db,
        &[
            "CREATE TABLE t (id INTEGER PRIMARY KEY, code INTEGER NOT NULL, g INTEGER, \
             name TEXT, UNIQUE (code))",
            "INSERT INTO t VALUES (1, 30, 1, 'a'), (2, 20, 1, 'b'), (3, 10, 1, 'c')",
            "CREATE TABLE w (id INTEGER PRIMARY KEY, s TEXT NOT NULL, UNIQUE (s))",
            "INSERT INTO w VALUES (1, 'b'), (2, 'B')",
            "CREATE TABLE e (s TEXT)",
        ],
    );
    let mut tx = db.begin().unwrap();
    let c_row = vec![vec![Value::Integer(1), Value::text("c")]];
    let upper = vec![vec![Value::text("B")]];
    for (text, rule, want) in [
        // A group's shown row: the `DISTINCT`'s first row, in the order of `code`.
        (
            "SELECT g, name FROM (SELECT DISTINCT code, g, name FROM t) s GROUP BY g",
            Rule::Distinct,
            &c_row,
        ),
        // The inner sort leaves its ties in `code`'s order; the middle sort by `g` keeps
        // them, and the group shows the first.
        (
            "SELECT g, name FROM (SELECT * FROM (SELECT * FROM t ORDER BY code) s \
             ORDER BY s.g) q GROUP BY g",
            Rule::Holder,
            &c_row,
        ),
        // A plain `UNION` in `nocase` keeps the first of `b` and `B`: `B`, first in the
        // `DISTINCT`'s `binary` order, where the rows of `w` come `b` first.
        (
            "SELECT DISTINCT s FROM w UNION SELECT s COLLATE nocase FROM e",
            Rule::Distinct,
            &upper,
        ),
        (
            "SELECT s FROM (SELECT DISTINCT s FROM w) q UNION SELECT s COLLATE nocase FROM e",
            Rule::Distinct,
            &upper,
        ),
        // And through a compound in `FROM` under a grouping.
        (
            "SELECT g, name FROM (SELECT DISTINCT code, g, name FROM t \
             UNION ALL SELECT 0, 2, 'z' FROM w WHERE id = 1) s GROUP BY g",
            Rule::Distinct,
            &vec![
                vec![Value::Integer(1), Value::text("c")],
                vec![Value::Integer(2), Value::text("z")],
            ],
        ),
    ] {
        assert_not_proved(&tx, text, rule);
        for factor in [0, WALK_FACTOR, u64::MAX] {
            for choices in [Choices::default(), held()] {
                let (rows, _) = rows_at(&mut tx, text, &choices, factor);
                assert_eq!(rows, *want, "{text} at {factor}");
            }
        }
    }
    // Where no order reaches a value, each rule still fires: a plain `UNION` in the
    // `DISTINCT`'s own collation, whose rows differ in it; the middle block read alone.
    for (text, rule) in [
        (
            "SELECT DISTINCT s FROM w UNION SELECT s FROM e",
            Rule::Distinct,
        ),
        (
            "SELECT * FROM (SELECT * FROM (SELECT * FROM t ORDER BY code) s ORDER BY s.g) q",
            Rule::Holder,
        ),
        (
            "SELECT g FROM (SELECT DISTINCT code, g FROM t) s",
            Rule::Distinct,
        ),
    ] {
        let (_, fired) = planned(&tx, text, &Choices::default());
        assert!(fired[rule as usize] > 0, "{text}: {rule:?} fired none");
    }
}

/// Section 10: two uncorrelated subqueries alike, of one kind and `By`, share the first's
/// number and run once; correlated ones, and ones of another `By`, do not.
#[test]
fn a_subquery_written_twice_runs_once() {
    let (_c, _magoi, db) = shop("sql_proofs_shared");
    let mut tx = db.begin().unwrap();
    let text = "SELECT id FROM users WHERE age > (SELECT min(total) FROM orders) \
                AND boss < (SELECT min(total) FROM orders)";
    let (got, fired) = planned(&tx, text, &Choices::default());
    assert!(fired[Rule::Shared as usize] > 0, "{fired:?}");
    assert_eq!(
        got,
        [
            "search users",
            "  index users_age, made when the read opens: age > (subquery 0)",
            "    subquery 0, run at most once",
            "      group",
            "        aggregates: min(total)",
            "        shows: the row of min(total)",
            "        scan orders",
            "          columns: total",
            "      output: \"min(total)\" INTEGER = min(total)",
            "  columns: id, boss",
            "  filter: boss < (subquery 0)",
            "output: id INTEGER = id",
        ]
        .join("\n")
    );
    let runs = |tx: &mut Tx<Sim>, choices: &Choices| {
        let (rows, _) = rows_at(tx, text, choices, 0);
        (rows, note::runs())
    };
    note::runs();
    let (rows, once) = runs(&mut tx, &Choices::default());
    let (before, twice) = runs(&mut tx, &conditions());
    assert_eq!((rows, once, twice), (before, 1, 2));
    // An `IN` and a `NOT IN` of one subquery: one set.
    let text = "SELECT id FROM users WHERE id IN (SELECT user_id FROM orders) \
                AND boss NOT IN (SELECT user_id FROM orders)";
    let (_, fired) = planned(&tx, text, &Choices::default());
    assert!(fired[Rule::Shared as usize] > 0, "{text}");
    // Each other kind, and one written again inside an alias that a correlated subquery names:
    // run once, where it ran as often as it is written.
    for (text, once, written) in [
        (
            "SELECT id FROM users WHERE id + 25 > ALL (SELECT total FROM orders) \
             OR boss + 25 > ALL (SELECT total FROM orders)",
            1,
            2,
        ),
        (
            "SELECT id FROM users WHERE (id, 10) IN (SELECT user_id, total FROM orders) \
             OR (boss, 10) IN (SELECT user_id, total FROM orders)",
            1,
            2,
        ),
        (
            "SELECT id FROM users WHERE (id, 10) > ALL (SELECT user_id, total FROM orders) \
             OR (boss, 10) > ALL (SELECT user_id, total FROM orders)",
            1,
            2,
        ),
        (
            "SELECT id FROM users WHERE EXISTS (SELECT 1 FROM orders WHERE total > 99) \
             OR EXISTS (SELECT 1 FROM orders WHERE total > 99)",
            1,
            2,
        ),
    ] {
        let (_, fired) = planned(&tx, text, &Choices::default());
        assert!(fired[Rule::Shared as usize] > 0, "{text}");
        note::runs();
        let (rows, _) = rows_at(&mut tx, text, &Choices::default(), 0);
        assert_eq!(note::runs(), once, "{text}");
        let (before, _) = rows_at(&mut tx, text, &conditions(), 0);
        assert_eq!((rows, note::runs()), (before, written), "{text}");
    }
    // The second `min` takes the first's number, and so does its copy in the alias: one run, and
    // one of the `count` for each of the five users.
    let text = "SELECT (SELECT min(total) FROM orders), id + (SELECT min(total) FROM orders) AS k \
                FROM users WHERE (SELECT count(*) FROM orders o WHERE o.total < k) = 1";
    let (_, fired) = planned(&tx, text, &Choices::default());
    assert!(fired[Rule::Shared as usize] > 0, "{text}");
    note::runs();
    let (rows, _) = rows_at(&mut tx, text, &Choices::default(), 0);
    assert_eq!(note::runs(), 1 + 5, "{text}");
    let want: Vec<Vec<Value>> = (6..=10)
        .map(|k| vec![Value::Integer(5), Value::Integer(k)])
        .collect();
    assert_eq!(rows, want, "{text}");
    // Not shared: correlated; of another `By`; of another form; blocks not alike.
    for text in [
        "SELECT id FROM users u WHERE age >= (SELECT min(total) FROM orders o \
         WHERE o.user_id = u.id) AND id >= (SELECT min(total) FROM orders o \
         WHERE o.user_id = u.id)",
        "SELECT user_id FROM profiles WHERE bio IN (SELECT bio FROM profiles) \
         AND bio COLLATE nocase IN (SELECT bio FROM profiles)",
        "SELECT id FROM users WHERE id IN (SELECT user_id FROM orders) \
         AND EXISTS (SELECT user_id FROM orders)",
        "SELECT id FROM users WHERE age > (SELECT min(total) FROM orders) \
         AND id > (SELECT max(total) FROM orders)",
    ] {
        assert_not_proved(&tx, text, Rule::Shared);
    }
}

// Compounds (section 11).

/// Section 11: a `UNION` whose arms' rows differ and meet in no column is a `UNION ALL`,
/// counting back from the last arm given once; arms that meet in one value, or whose own
/// rows repeat, or whose conditions are in another collation than the compound's, stay.
#[test]
fn a_union_proved_a_union_all() {
    let (_c, _magoi, db) = shop("sql_proofs_union");
    let mut tx = db.begin().unwrap();
    for (text, lines) in [
        (
            "SELECT 'u', id FROM users UNION SELECT 'o', id FROM orders",
            &[
                "union all",
                "  arm 1",
                "    scan users",
                "      columns: id",
                "    output: \"'u'\" TEXT = 'u', id INTEGER = id",
                "  arm 2",
                "    scan orders",
                "      columns: id",
                "    output: \"'o'\" TEXT = 'o', id INTEGER = id",
                "output: \"'u'\" TEXT, id INTEGER",
            ][..],
        ),
        (
            "SELECT id FROM users WHERE id IN (1, 2) UNION SELECT id FROM users \
             WHERE id BETWEEN 3 AND 4",
            &[
                "union all",
                "  arm 1",
                "    search users",
                "      index users_pkey: id = 1 OR id = 2",
                "      ids: sorted",
                "      rows: id from the index",
                "    output: id INTEGER = id",
                "  arm 2",
                "    search users",
                "      index users_pkey: id >= 3 AND id <= 4",
                "      ids: sorted",
                "      rows: id from the index",
                "    output: id INTEGER = id",
                "output: id INTEGER",
            ][..],
        ),
        (
            "SELECT name FROM users WHERE name < 'c' UNION SELECT name FROM users \
             WHERE name > 'd'",
            &[
                "union all",
                "  arm 1",
                "    search users",
                "      index users_name_key: name > NULL AND name < 'c'",
                "      ids: sorted",
                "      columns: name",
                "    output: name TEXT = name",
                "  arm 2",
                "    search users",
                "      index users_name_key: name > 'd'",
                "      ids: sorted",
                "      columns: name",
                "    output: name TEXT = name",
                "output: name TEXT",
            ][..],
        ),
        // The last arm leaves the set; the second meets the first in every column.
        (
            "SELECT 1, id FROM users UNION SELECT 1, id FROM users WHERE id > 3 \
             UNION SELECT 2, id FROM orders",
            &[
                "union, arms 1 to 2 given once",
                "  arm 1",
                "    scan users",
                "      columns: id",
                "    output: \"1\" INTEGER = 1, id INTEGER = id",
                "  arm 2",
                "    search users",
                "      index users_pkey: id > 3",
                "      ids: sorted",
                "      rows: id from the index",
                "    output: \"1\" INTEGER = 1, id INTEGER = id",
                "  arm 3",
                "    scan orders",
                "      columns: id",
                "    output: \"2\" INTEGER = 2, id INTEGER = id",
                "output: \"1\" INTEGER, id INTEGER",
            ][..],
        ),
    ] {
        assert_proved(&mut tx, text, Rule::UnionAll, lines, true);
    }
    for text in [
        // Arms that meet in one value.
        "SELECT id FROM users WHERE id <= 2 UNION SELECT id FROM users WHERE id >= 2",
        // An arm whose own rows repeat.
        "SELECT age FROM users WHERE age < 30 UNION SELECT age FROM users WHERE age > 30",
        // Conditions in `nocase`, the compound comparing in `binary`.
        "SELECT name COLLATE binary FROM users WHERE name < 'c' UNION SELECT name \
         FROM users WHERE name > 'd'",
        // One group of no rows in each arm, equal though the arms' conditions meet in nothing.
        "SELECT id, count(*) FROM users WHERE id = 91 UNION SELECT id, count(*) FROM users \
         WHERE id = 92",
        // Outer joins whose `ON`s meet in nothing: each gives a row of NULLs.
        "SELECT o.id FROM users u LEFT JOIN orders o ON o.user_id = u.id AND o.id < 3 \
         UNION SELECT o.id FROM users u LEFT JOIN orders o ON o.user_id = u.id AND o.id >= 3",
        // A NULL is equal to a NULL here.
        "SELECT NULL FROM users WHERE id = 1 UNION SELECT NULL FROM users WHERE id = 2",
        // The last arm given once repeats; the arm before it is not looked at.
        "SELECT 1, id FROM users UNION SELECT 2, id FROM users UNION SELECT 2, user_id \
         FROM orders",
    ] {
        assert_not_proved(&tx, text, Rule::UnionAll);
    }
    let rows = |tx: &mut Tx<Sim>, text: &str| rows_at(tx, text, &Choices::default(), 0).0.len();
    for (text, n) in [
        (
            "SELECT id, count(*) FROM users WHERE id = 91 UNION SELECT id, count(*) FROM users \
             WHERE id = 92",
            1,
        ),
        (
            "SELECT NULL FROM users WHERE id = 1 UNION SELECT NULL FROM users WHERE id = 2",
            1,
        ),
        // Orders 1 to 4, and one NULL for the users with none in either arm.
        (
            "SELECT o.id FROM users u LEFT JOIN orders o ON o.user_id = u.id AND o.id < 3 \
             UNION SELECT o.id FROM users u LEFT JOIN orders o ON o.user_id = u.id AND o.id >= 3",
            5,
        ),
        // Two conditions on one column meet in 2 alone, which the other arm is without.
        (
            "SELECT id FROM users WHERE id IN (1, 2) AND id IN (2, 3) UNION \
             SELECT id FROM users WHERE id = 1",
            2,
        ),
    ] {
        assert_eq!(rows(&mut tx, text), n, "{text}");
    }
    let text = "SELECT id FROM users WHERE id IN (1, 2) AND id IN (2, 3) UNION \
                SELECT id FROM users WHERE id = 1";
    assert!(
        planned(&tx, text, &Choices::default()).1[Rule::UnionAll as usize] > 0,
        "{text}"
    );
}

// Outer joins (sections 12 to 14).

/// `text`'s rows by the proofs and by stage 1 alone, as sets, at each factor, and the
/// loops as written and as chosen; and the rules fired planning it with the proofs.
#[track_caller]
fn assert_same_rows(tx: &mut Tx<Sim>, text: &str) -> [u64; RULES] {
    let (_, fired) = planned(tx, text, &Choices::default());
    for order in [LoopOrder::Written, LoopOrder::Chosen] {
        let with = |rewrites| Choices {
            order: order.clone(),
            rewrites,
            ..Choices::default()
        };
        for factor in [0, WALK_FACTOR, u64::MAX] {
            let (mut a, _) = rows_at(tx, text, &with(Rewrites::On), factor);
            let (mut b, _) = rows_at(tx, text, &with(Rewrites::Conditions), factor);
            a.sort_by_key(|r| format!("{r:?}"));
            b.sort_by_key(|r| format!("{r:?}"));
            assert_eq!(a, b, "{text} at {factor}, {order:?}");
        }
    }
    fired
}

/// Section 12: a `LEFT` join whose table nothing reads and whose `ON` pins it is dropped,
/// at each place among three, its positions moved under a grouping and in a subquery that
/// captures a later source; a subquery in `FROM` among them, never run; and beside each,
/// the join that stays.
#[test]
fn a_left_join_whose_table_gives_nothing() {
    let (_c, _magoi, db) = shop("sql_proofs_dropped");
    // Half of a key of two columns pins nothing.
    make(
        &db,
        &[
            "CREATE TABLE pairs (a INTEGER NOT NULL, b INTEGER NOT NULL, UNIQUE (a, b))",
            "INSERT INTO pairs VALUES (1, 1), (1, 2), (2, 1)",
            "CREATE TABLE codes (code INTEGER UNIQUE, tag TEXT NOT NULL UNIQUE)",
            "INSERT INTO codes VALUES (1, 'ann'), (NULL, 'ANN'), (NULL, 'bob')",
        ],
    );
    let mut tx = db.begin().unwrap();
    // The opening's second statement: a query of one source, read in row id order.
    let text = "SELECT u.name FROM users u LEFT JOIN profiles p ON p.user_id = u.id";
    let (got, fired) = planned(&tx, text, &Choices::default());
    assert!(fired[Rule::Dropped as usize] > 0);
    assert_eq!(
        got,
        "scan users AS u\n  columns: name\noutput: name TEXT = name"
    );
    assert_same_rows(&mut tx, text);
    for (text, lines) in [
        // Last of three, under a grouping: the aggregate's place moved.
        (
            "SELECT o.id, u.name, count(*) FROM orders o JOIN users u ON u.id = o.user_id \
             LEFT JOIN profiles p ON p.user_id = u.id GROUP BY o.id, u.name HAVING count(*) > 0",
            &[
                "having count(*) > 0",
                "  group by o.id, u.name COLLATE nocase",
                "    aggregates: count(*)",
                "    join",
                "      scan orders AS o",
                "        columns: id, user_id",
                "      hold users AS u",
                "        columns: id, name",
                "        keyed by: u.id = o.user_id",
                "        joining: u.id = o.user_id",
                "output: id INTEGER = o.id, name TEXT = u.name, \"count(*)\" INTEGER = count(*)",
            ][..],
        ),
        // In the middle, a subquery capturing the source after it.
        (
            "SELECT u.id, (SELECT max(total) FROM orders x WHERE x.user_id = o.user_id) \
             FROM users u LEFT JOIN profiles p ON p.user_id = u.id JOIN orders o \
             ON o.user_id = u.id",
            &[
                "join",
                "  scan users AS u",
                "    columns: id",
                "  hold orders AS o",
                "    columns: user_id",
                "    keyed by: o.user_id = u.id",
                "    joining: o.user_id = u.id",
                "output: id INTEGER = u.id, \"(SELECT max(total) FROM orders x WHERE x.user_id = \
                 o.user_id)\" INTEGER = (subquery 0)",
                "  subquery 0, run for each row",
                "    group",
                "      aggregates: max(total)",
                "      shows: the row of max(total)",
                "      search orders AS x",
                "        index orders_user, made when the read opens: user_id = outer(o.user_id)",
                "        ids: sorted",
                "        columns: total",
                "    output: \"max(total)\" INTEGER = max(total)",
            ][..],
        ),
        // A subquery in `FROM`, pinned by its grouping's key.
        (
            "SELECT u.id FROM users u LEFT JOIN (SELECT user_id, count(*) AS n FROM orders \
             GROUP BY user_id) c ON c.user_id = u.id",
            &[
                "scan users AS u",
                "  columns: id",
                "output: id INTEGER = id",
            ][..],
        ),
    ] {
        let (got, fired) = planned(&tx, text, &Choices::default());
        assert!(fired[Rule::Dropped as usize] > 0, "{text}");
        assert_eq!(got, lines.join("\n"), "\n{text}");
        assert_same_rows(&mut tx, text);
    }
    // One read by the next alone goes after it, a round each.
    let text = "SELECT u.name FROM users u LEFT JOIN profiles p ON p.user_id = u.id \
                LEFT JOIN profiles q ON q.user_id = p.user_id LEFT JOIN users v ON v.id = q.user_id";
    assert!(assert_same_rows(&mut tx, text)[Rule::Dropped as usize] > 0);
    let (got, _) = planned(&tx, text, &Choices::default());
    assert_eq!(
        got,
        "scan users AS u\n  columns: name\noutput: name TEXT = name"
    );
    // The subquery in `FROM` never runs.
    let text = "SELECT u.id FROM users u LEFT JOIN (SELECT user_id, count(*) AS n FROM orders \
                GROUP BY user_id) c ON c.user_id = u.id";
    note::runs();
    rows_at(&mut tx, text, &Choices::default(), 0);
    assert_eq!(note::runs(), 0, "{text}");
    // Not dropped: half a key, or none; a table a sort key or the `WHERE` reads; a
    // `RIGHT` join's group; a test's order.
    for text in [
        "SELECT u.name FROM users u LEFT JOIN orders o ON o.user_id = u.id",
        "SELECT u.name FROM users u LEFT JOIN users v ON v.age = u.age",
        "SELECT u.name FROM users u LEFT JOIN pairs x ON x.a = u.id",
        "SELECT u.name FROM users u LEFT JOIN profiles p ON p.user_id = u.id ORDER BY p.bio",
        "SELECT u.name FROM users u LEFT JOIN profiles p ON p.user_id = u.id \
         WHERE p.bio IS NULL",
        "SELECT o.id FROM users u LEFT JOIN profiles p ON p.user_id = u.id \
         RIGHT JOIN orders o ON o.user_id = u.id",
        // A unique column that can be NULL; one compared in another collation than its
        // index's, which tells `'ann'` from `'ANN'`; the table's own column.
        "SELECT u.name FROM users u LEFT JOIN codes c ON c.code = u.id",
        "SELECT u.name FROM users u LEFT JOIN codes c ON c.tag = u.name COLLATE nocase",
        "SELECT u.name FROM users u LEFT JOIN profiles p ON p.user_id = p.user_id",
        // Read by an aggregate, a `HAVING` or a subquery alone.
        "SELECT u.age, count(p.bio) FROM users u LEFT JOIN profiles p ON p.user_id = u.id \
         GROUP BY u.age",
        "SELECT u.age FROM users u LEFT JOIN profiles p ON p.user_id = u.id GROUP BY u.age \
         HAVING max(p.user_id) > 0",
        "SELECT u.name, (SELECT count(*) FROM orders o WHERE o.user_id = p.user_id) \
         FROM users u LEFT JOIN profiles p ON p.user_id = u.id",
    ] {
        let (_, fired) = planned(&tx, text, &Choices::default());
        assert_eq!(fired[Rule::Dropped as usize], 0, "{text}");
        assert_same_rows(&mut tx, text);
    }
    let text = "SELECT u.name FROM users u LEFT JOIN profiles p ON p.user_id = u.id";
    let (_, fired) = planned(&tx, text, &super::joins::given(&[0, 1], Reads::Chosen));
    assert_eq!(
        fired[Rule::Dropped as usize],
        0,
        "{text}: under a test's order"
    );
    // Dropped once a sort key that read it went, after a later join was made inner and a
    // division given `waits` that name the places after it: they move down too.
    let text = "SELECT u.id FROM users u LEFT JOIN profiles p ON p.user_id = u.id \
                LEFT JOIN profiles q ON q.user_id = u.boss WHERE 10 / q.user_id > 0 \
                ORDER BY u.id, p.bio";
    let fired = assert_same_rows(&mut tx, text);
    for rule in [Rule::Dropped, Rule::Inner, Rule::Keys] {
        assert!(fired[rule as usize] > 0, "{text}: {rule:?}");
    }
    let (got, _) = planned(&tx, text, &Choices::default());
    assert!(!got.contains("profiles AS p"), "{got}");
}

/// Section 13: an outer join whose NULLs the `WHERE` refuses is an inner one, its table
/// then its own filter; a chain of them; a `RIGHT` join; and a conjunct that can fail
/// waits for the `ON` that refuses the rows it fails on. Beside them, conjuncts that keep
/// a filled row, and one inside another group.
#[test]
fn an_outer_join_made_an_inner_one() {
    let (_c, _magoi, db) = shop("sql_proofs_inner");
    let mut tx = db.begin().unwrap();
    let text = "SELECT * FROM users u LEFT JOIN orders o ON o.user_id = u.id WHERE o.total > 15";
    let (got, fired) = planned(&tx, text, &super::joins::given(&[0, 1], Reads::Chosen));
    assert!(fired[Rule::Inner as usize] > 0);
    assert_eq!(
        got,
        [
            "join",
            "  scan users AS u",
            "  hold orders AS o",
            "    filter: o.total > 15",
            "    joining: o.user_id = u.id",
            "output: id INTEGER = u.id, name TEXT = u.name, age INTEGER = u.age, \
             boss INTEGER = u.boss, id INTEGER = o.id, user_id INTEGER = o.user_id, \
             total INTEGER = o.total, at INTEGER = o.at",
        ]
        .join("\n")
    );
    // `orders` may now be read first.
    let (got, _) = planned(&tx, text, &super::joins::given(&[1, 0], Reads::Chosen));
    assert!(got.starts_with("join\n  scan orders AS o"), "{got}");
    for text in [
        text,
        "SELECT u.id, p.bio, o.id FROM users u LEFT JOIN profiles p ON p.user_id = u.id \
         LEFT JOIN orders o ON o.user_id = p.user_id WHERE o.total = 10",
        "SELECT u.id, o.id FROM orders o RIGHT JOIN users u ON o.user_id = u.id \
         WHERE o.total > 15",
        // Both arms of an `OR` refuse the NULLs.
        "SELECT u.id, o.id FROM users u LEFT JOIN orders o ON o.user_id = u.id \
         WHERE o.total > 25 OR o.id = 1",
        // A conjunct of the `ON` that reads the table before alone, and can fail: for the user
        // of `boss` 5, whom the `WHERE` refuses.
        "SELECT u.id, o.id FROM users u LEFT JOIN orders o ON o.user_id = u.id \
         AND 10 / (u.boss - 5) <> 99 WHERE o.total > 5 AND u.id > 1",
        // A `LEFT` join inside a `RIGHT` one, both made inner by one conjunct.
        "SELECT u.id, o.id, p.bio FROM users u LEFT JOIN orders o ON o.user_id = u.id \
         RIGHT JOIN profiles p ON p.user_id = u.id WHERE o.total = 10",
    ] {
        let fired = assert_same_rows(&mut tx, text);
        assert!(fired[Rule::Inner as usize] > 0, "{text}");
        let (got, _) = planned(&tx, text, &Choices::default());
        assert!(!got.contains("fill with NULLs"), "{text}: {got}");
    }
    // The outer form's order of the loops, given, is one the inner form allows too.
    let text = "SELECT u.id, o.id, p.bio FROM users u LEFT JOIN orders o ON o.user_id = u.id \
                RIGHT JOIN profiles p ON p.user_id = u.id WHERE u.age = 30";
    let want = [
        vec![Value::Integer(1), Value::Integer(1), Value::text("a")],
        vec![Value::Integer(1), Value::Integer(2), Value::text("a")],
    ];
    for reads in [Reads::Chosen, Reads::Lookups, Reads::Held] {
        let given = super::joins::given(&[2, 0, 1], reads);
        let (_, fired) = planned(&tx, text, &given);
        // Every table held is the reference, which proves nothing.
        let proved = !matches!(reads, Reads::Held);
        assert_eq!(fired[Rule::Inner as usize] > 0, proved, "{text}: {reads:?}");
        assert_eq!(rows_at(&mut tx, text, &given, 0).0, want, "{reads:?}");
    }
    // `o.at - 100` is 0 for the orders the `ON` refuses: the division waits for it, at
    // either order of the loops and by every read.
    let text = "SELECT u.id, o.id FROM users u LEFT JOIN orders o ON o.user_id = u.id \
                AND o.at - 100 <> u.boss * 0 WHERE 100 / (o.at - 100) > 0";
    let fired = assert_same_rows(&mut tx, text);
    assert!(fired[Rule::Inner as usize] > 0, "{text}");
    for order in [[0, 1], [1, 0]] {
        for reads in [Reads::Chosen, Reads::Lookups] {
            for factor in [0, WALK_FACTOR, u64::MAX] {
                let (rows, _) = rows_at(&mut tx, text, &super::joins::given(&order, reads), factor);
                assert_eq!(
                    rows,
                    [vec![Value::Integer(1), Value::Integer(2)]],
                    "{text}: {order:?} {reads:?} {factor}"
                );
            }
        }
    }
    // Not made inner: a conjunct that keeps a filled row; one inside another group.
    for text in [
        "SELECT u.id, o.id FROM users u LEFT JOIN orders o ON o.user_id = u.id \
         WHERE o.total IS NULL",
        "SELECT u.id, o.id FROM users u LEFT JOIN orders o ON o.user_id = u.id \
         WHERE coalesce(o.total, 0) = 0",
        // An `OR` one arm of which a filled row can make TRUE.
        "SELECT u.id, o.id FROM users u LEFT JOIN orders o ON o.user_id = u.id \
         WHERE o.total > 25 OR u.age = 25",
        "SELECT u.id, p.bio, o.id FROM users u LEFT JOIN profiles p ON p.user_id = u.id \
         RIGHT JOIN orders o ON o.user_id = u.id AND p.bio = 'a'",
    ] {
        let (_, fired) = planned(&tx, text, &Choices::default());
        assert_eq!(fired[Rule::Inner as usize], 0, "{text}");
        assert_same_rows(&mut tx, text);
    }
    // A conjunct of the `ON` on its table alone is the table's filter, as it was; the
    // `WHERE` now reads the table through an index of its own, and the division meets an
    // order no user matches: it fails, as the reference does, which evaluates it on every
    // row of `orders` (the review; `docs/client/sql.md`, section 4).
    run(&mut tx, "INSERT INTO orders VALUES (6, 9, 0, 100)").unwrap();
    let text = "SELECT u.id FROM users u LEFT JOIN orders o ON o.id = u.id \
                AND 10 / o.total > 0 WHERE o.user_id = 9";
    let (got, fired) = planned(&tx, text, &Choices::default());
    assert!(fired[Rule::Inner as usize] > 0, "{text}");
    assert!(got.contains("index orders_user"), "{got}");
    for choices in [Choices::default(), held()] {
        let plan = plan_with(&tx, text, &choices);
        let result = exec::run_with(&mut tx, plan, 0);
        assert!(
            matches!(result, Err(sql::Error::Evaluation { .. })),
            "{text}: {:?}",
            result.map(|r| r.rows().to_vec())
        );
    }
}

/// Section 14: a condition of constants of the `WHERE`, on a table read before the group,
/// lent to the group's `ON`, read there; and not lent: to an `ON` inside two groups, a
/// condition that is no condition of constants, nor under stage 1 alone.
#[test]
fn the_where_lent_to_an_outer_joins_on() {
    let (_c, _magoi, db) = shop("sql_proofs_lent");
    let mut tx = db.begin().unwrap();
    let text = "SELECT * FROM users u LEFT JOIN orders o ON o.user_id = u.id WHERE u.id = 2";
    // Lengths under which `orders` is held, not looked up for each user.
    let lengths = Some(vec![100_000, 3]);
    let (got, fired) = planned(
        &tx,
        text,
        &Choices {
            lengths: lengths.clone(),
            ..super::joins::given(&[0, 1], Reads::Chosen)
        },
    );
    assert!(fired[Rule::Lent as usize] > 0);
    assert_eq!(
        got,
        [
            "join",
            "  search users AS u",
            "    index users_pkey: id = 2",
            "    ids: sorted",
            "  fill with NULLs",
            "    lookup orders AS o",
            "      index orders_user, for each outer row: user_id = u.id",
            "output: id INTEGER = u.id, name TEXT = u.name, age INTEGER = u.age, \
             boss INTEGER = u.boss, id INTEGER = o.id, user_id INTEGER = o.user_id, \
             total INTEGER = o.total, at INTEGER = o.at",
        ]
        .join("\n")
    );
    let (before, _) = planned(&tx, text, &{
        let mut c = super::joins::given(&[0, 1], Reads::Chosen);
        c.lengths = lengths;
        c.rewrites = Rewrites::Conditions;
        c
    });
    // Stage 1 alone holds `orders` whole: the copy of `u.id = 2`, `o.user_id = 2`, is
    // what makes one user's lookup cheaper than reading every order once.
    assert!(before.contains("hold orders AS o"), "{before}");
    let fired = assert_same_rows(&mut tx, text);
    assert!(fired[Rule::Lent as usize] > 0);
    // A `RIGHT` join's table, read first, lends to its group's `ON`, which holds one group;
    // the `LEFT` join's `ON` inside it holds two, and is lent nothing.
    let text = "SELECT u.id, o.id, p.bio FROM users u LEFT JOIN orders o ON o.user_id = u.id \
                RIGHT JOIN profiles p ON p.user_id = u.id WHERE p.user_id = 1";
    let fired = assert_same_rows(&mut tx, text);
    assert!(fired[Rule::Lent as usize] > 0, "{text}");
    let (got, _) = planned(&tx, text, &Choices::default());
    assert!(!got.contains("o.user_id = 1") && !got.contains("index orders_user: user_id = 1"));
    for text in [
        "SELECT u.id, o.id FROM users u LEFT JOIN orders o ON o.user_id = u.id \
         WHERE u.id = u.boss",
        "SELECT u.id, o.id FROM users u LEFT JOIN orders o ON o.user_id = u.id \
         WHERE u.id <> 2",
    ] {
        let (_, fired) = planned(&tx, text, &Choices::default());
        assert_eq!(fired[Rule::Lent as usize], 0, "{text}");
        assert_same_rows(&mut tx, text);
    }
}

// A table moved across a `LEFT` join (section 15).

/// Section 15: a table joined by `JOIN` after a `LEFT` join, whose `ON` reads nothing of
/// the `LEFT` join's table, read before it where the estimate says so (by
/// `note::estimates`); kept after it where the two cost the same, where its
/// `ON` reads the table, for a `CROSS JOIN` and beside a `RIGHT` join; and an order given
/// that the second layout alone allows, held by the reference too.
#[test]
fn a_table_moved_across_a_left_join() {
    let (_c, _magoi, db) = shop("sql_proofs_crossed");
    let mut tx = db.begin().unwrap();
    let text = "SELECT u.id, p.bio, o.id FROM users u LEFT JOIN profiles p ON p.user_id = u.id \
                JOIN orders o ON o.user_id = u.id WHERE o.total = 30";
    let lengths = |l: &[u64]| Choices {
        lengths: Some(l.to_vec()),
        ..Choices::default()
    };
    let stage_1 = |l: &[u64]| Choices {
        rewrites: Rewrites::Conditions,
        ..lengths(l)
    };
    note::estimates();
    let (got, fired) = planned(&tx, text, &lengths(&[100_000, 100_000, 1]));
    let crossed = note::estimates();
    assert!(fired[Rule::Crossed as usize] > 0, "{got}");
    assert!(got.starts_with("join\n  scan orders AS o"), "{got}");
    let (before, _) = planned(&tx, text, &stage_1(&[100_000, 100_000, 1]));
    let written = note::estimates();
    assert!(before.starts_with("join\n  scan users AS u"), "{before}");
    assert!(crossed[0] < written[0], "{crossed:?} against {written:?}");
    for choices in [lengths(&[100_000, 100_000, 1]), Choices::default()] {
        for factor in [0, WALK_FACTOR, u64::MAX] {
            let (mut a, _) = rows_at(&mut tx, text, &choices, factor);
            let (mut b, _) = rows_at(&mut tx, text, &conditions(), factor);
            a.sort_by_key(|r| format!("{r:?}"));
            b.sort_by_key(|r| format!("{r:?}"));
            assert_eq!(a, b, "{text} at {factor}");
        }
    }
    // Of equal costs, the written layout: one row each.
    let (_, fired) = planned(&tx, text, &lengths(&[1, 1, 1]));
    assert_eq!(fired[Rule::Crossed as usize], 0);
    // No second layout: the `ON` reads the `LEFT` join's table; a `CROSS JOIN`; a `RIGHT`
    // join written.
    // (An `ON` that reads the `LEFT` join's table through `coalesce`, which refuses no
    // NULL of it, so that the join stays outer.)
    for (text, l) in [
        (
            "SELECT u.id, p.bio, o.id FROM users u LEFT JOIN profiles p ON p.user_id = u.id \
             JOIN orders o ON o.user_id = coalesce(p.user_id, u.id) WHERE o.total = 30",
            &[100_000, 100_000, 1][..],
        ),
        (
            "SELECT u.id, p.bio, o.id FROM users u LEFT JOIN profiles p ON p.user_id = u.id \
             CROSS JOIN orders o WHERE o.total = 30",
            &[100_000, 100_000, 1][..],
        ),
        (
            "SELECT u.id, p.bio, o.id FROM users u LEFT JOIN profiles p ON p.user_id = u.id \
             JOIN orders o ON o.user_id = u.id RIGHT JOIN users v ON v.id = u.id \
             WHERE v.id > 0",
            &[100_000, 100_000, 1, 100_000][..],
        ),
    ] {
        let (_, fired) = planned(&tx, text, &lengths(l));
        assert_eq!(fired[Rule::Crossed as usize], 0, "{text}");
    }
    // An order given that only the second layout allows: `orders`, then `users`, then
    // `profiles`, the reference's rows and the proofs' alike.
    let given = |reads| super::joins::given(&[2, 0, 1], reads);
    let (want, _) = rows_at(&mut tx, text, &given(Reads::Held), 0);
    for reads in [Reads::Chosen, Reads::Lookups] {
        let (got, _) = rows_at(&mut tx, text, &given(reads), 0);
        assert_eq!(got, want, "{text}: {reads:?}");
    }
    assert_eq!(
        want,
        [vec![Value::Integer(2), Value::Null, Value::Integer(3)]]
    );
}
