//! A subquery in `FROM` merged into the block around it, or carried into
//! (`docs/sql-from-merge-plan.md`), by hand: the switch (section 3); the walk that puts a
//! subquery's item where its column is named and its three measures (section 4), against
//! the evaluator over `model`'s random expressions and over each kind of capture.

use std::sync::Arc;

use super::model::{self, COLUMNS, Gen, write};
use super::support::{Sim, check_text, plan_with, query, run, setup_tables, subquery_of};
use crate::engine::Engine;
use crate::model::tables::{Db, Tx, Value};
use crate::sql::exec::note::{self, RULES, Rule};
use crate::sql::exec::{self, WALK_FACTOR};
use crate::sql::expr::eval::{Env, eval};
use crate::sql::expr::{Bound, Capture, Placed, RowForm};
use crate::sql::plan::block::Blocks;
use crate::sql::plan::{self, Choices, LoopOrder, Node, Reads, Rewrites};
use crate::sql::{self, Error, Params};
use crate::test_support::{Rng, SimCluster};

/// A value, or an evaluation error's `what` and span.
type Got = Result<Value, (&'static str, (usize, usize))>;

/// `bound` evaluated on `row`.
fn evaluated(tx: &Tx<Sim>, bound: &Bound, row: &[Value]) -> Got {
    match eval(bound, row, &Env::plain(tx.db().collations())) {
        Ok(value) => Ok(value.into_owned()),
        Err(err) => match *err {
            Error::Evaluation { what, span } => Err((what, (span.start, span.end))),
            other => panic!("{other:?}"),
        },
    }
}

/// The select items of `text`'s plan, a query of one source planned as written.
#[track_caller]
fn items(tx: &Tx<Sim>, text: &str) -> Vec<Bound> {
    let prepared = sql::prepare(text).unwrap_or_else(|err| panic!("{text}: {err}"));
    match sql::create_plan(tx, &prepared, &Params::new()) {
        Ok(plan) => match plan.0 {
            Node::Query { output, .. } => output.into_iter().map(|o| o.value).collect(),
            other => panic!("{other:?}"),
        },
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// The block of `text`, bound alone.
#[track_caller]
fn block_of(tx: &Tx<Sim>, text: &str) -> Box<crate::sql::plan::block::Block> {
    let prepared = sql::prepare(text).unwrap();
    let planned = plan::bound_of(tx, &prepared).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    let Blocks::One(block) = planned.blocks else {
        panic!("{text}: one block");
    };
    block
}

/// The seed and the count of the random checks (`FROM_SEED`, `FROM_N`).
fn seed_and_count(default_n: usize) -> (u64, usize) {
    let seed = std::env::var("FROM_SEED")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(20_261_128);
    let n = std::env::var("FROM_N")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(default_n);
    (seed, n)
}

/// The switch (section 3): the merges on by default and for the reads chosen and given,
/// off for the reference and under `Rewrites::Proofs`, which keeps stages 1 and 3, and
/// under `Rewrites::Conditions`; passed on to a subquery's choices.
#[test]
fn the_merges_are_on_but_in_the_reference_and_under_proofs() {
    let proofs = Choices {
        rewrites: Rewrites::Proofs,
        ..Choices::default()
    };
    let held = Choices {
        reads: Reads::Held,
        ..Choices::default()
    };
    let lookups = Choices {
        reads: Reads::Lookups,
        ..Choices::default()
    };
    assert!(Choices::default().merges() && Choices::default().proofs());
    assert!(lookups.merges() && lookups.for_subqueries().merges());
    assert!(!proofs.merges() && proofs.proofs() && proofs.rewrites());
    assert!(!proofs.for_subqueries().merges() && proofs.for_subqueries().proofs());
    for rewrites in [Rewrites::Conditions, Rewrites::Off] {
        let choices = Choices {
            rewrites,
            ..Choices::default()
        };
        assert!(!choices.merges() && !choices.proofs(), "{rewrites:?}");
    }
    assert!(!held.merges() && !held.proofs() && !held.rewrites());
}

/// `placed` (section 4) against the evaluator: `model`'s random expressions over its
/// table's row, each column given a random expression of its type (a bare column, a
/// constant, or a tree), give, on each row where every item evaluates, what they give on
/// the row of the items' values: the same value, or the same error at the same span.
/// Folded where a constant went in, they give it still.
#[test]
fn placed_against_the_evaluator() {
    let (_c, _magoi, db) = setup_tables("sql_from_placed");
    let (seed, n) = seed_and_count(1_500);
    let mut rng = Rng::new(seed);
    let rows = model::rows(&mut rng, 12);
    let mut tx = db.begin().unwrap();
    model::setup(&mut tx, &rows);
    let width = COLUMNS.len();
    let (mut compared, mut constants, mut folded, mut failed) = (0, 0, 0, 0);
    for _ in 0..n {
        let mut g = Gen { rng: &mut rng };
        let ty = g.any_type();
        let mut x = g.of(ty, 4);
        let mut text = String::from("SELECT ");
        write(&mut x, &mut text);
        // Each column's item, of its type, written after the expression.
        for (name, ty, _) in COLUMNS.iter() {
            let item = match g.rng.below(4) {
                0 => name.to_string(),
                1 => match g.literal(*ty) {
                    Value::Null => name.to_string(),
                    _ => {
                        let mut e = model::e(model::K::Lit(g.literal(*ty)));
                        let mut out = String::new();
                        write(&mut e, &mut out);
                        out
                    }
                },
                _ => {
                    let mut e = g.of(*ty, 2);
                    let mut out = String::new();
                    write(&mut e, &mut out);
                    out
                }
            };
            text.push_str(", ");
            text.push_str(&item);
        }
        text.push_str(" FROM m");
        let mut bound = items(&tx, &text);
        let given = bound.split_off(1);
        let x = bound.pop().unwrap();
        // The columns of the given items' tables: their values are over the row as it is.
        let column = |p: usize| match &given[p] {
            Bound::Column(q) => Placed::Column(*q),
            value => Placed::Value(value),
        };
        let mut put = x.clone();
        let constant = put.placed(&column);
        constants += usize::from(constant);
        let mut fold = put.clone();
        fold.folded(tx.db().collations());
        folded += usize::from(fold != put);
        for row in &rows {
            let values: Vec<Got> = given.iter().map(|g| evaluated(&tx, g, row)).collect();
            if values.iter().any(|v| v.is_err()) {
                continue;
            }
            let values: Vec<Value> = values.into_iter().map(Result::unwrap).collect();
            assert_eq!(values.len(), width);
            let want = evaluated(&tx, &x, &values);
            failed += usize::from(want.is_err());
            compared += 1;
            assert_eq!(evaluated(&tx, &put, row), want, "{text}");
            assert_eq!(evaluated(&tx, &fold, row), want, "{text}: folded");
        }
    }
    eprintln!(
        "placed: {n} expressions, {compared} rows compared, {constants} with a constant put \
         in, {folded} folded, {failed} errors"
    );
    assert!(
        compared > n && constants > n / 4 && folded > n / 20 && failed > 0,
        "{compared}, {constants}, {folded}, {failed}"
    );
}

/// A constant put in place folds each form left with constants alone, up to the first
/// that has another operand (section 4); a form that fails when folded is left, to fail
/// at a row as the binder leaves it.
#[test]
fn a_constant_put_in_place_is_folded() {
    let (_c, _magoi, db) = setup_tables("sql_from_fold");
    let mut tx = db.begin().unwrap();
    model::setup(&mut tx, &[]);
    let one = Bound::Const(Value::Integer(1));
    let zero = Bound::Const(Value::Integer(0));
    let column = |value: &'static Bound| {
        move |p: usize| match p {
            1 => Placed::Value(value),
            p => Placed::Column(p),
        }
    };
    let bound = items(
        &tx,
        "SELECT i = 1, id = i + 1, 10 / i > 1, id + 10 / i FROM m",
    );
    let one: &'static Bound = Box::leak(Box::new(one));
    let zero: &'static Bound = Box::leak(Box::new(zero));
    let collations = tx.db().collations();
    let put = |x: &Bound, value: &'static Bound| {
        let mut x = x.clone();
        assert!(x.placed(&column(value)));
        x.folded(collations);
        x
    };
    // `i = 1` is the constant TRUE.
    assert_eq!(put(&bound[0], one), Bound::Const(Value::Boolean(true)));
    // `id = i + 1` is `id = 2`: the operand folded, the comparison not.
    let Bound::Compare { left, right, .. } = put(&bound[1], one) else {
        panic!("a comparison");
    };
    assert_eq!(
        (*left, *right),
        (Bound::Column(0), Bound::Const(Value::Integer(2)))
    );
    // `10 / i > 1` with `i` 0 fails when folded, and is left, to fail at its span.
    let left = put(&bound[2], zero);
    assert!(left.fails() && !left.is_const(), "{left:?}");
    assert!(left.columns().is_empty());
    let row = vec![Value::Null; COLUMNS.len()];
    assert!(matches!(
        evaluated(&tx, &left, &row),
        Err(("division by zero", _))
    ));
    // `id + 10 / i` with `i` 1 is `id + 10`.
    let Bound::Arithmetic { right, .. } = put(&bound[3], one) else {
        panic!("arithmetic");
    };
    assert_eq!(*right, Bound::Const(Value::Integer(10)));
}

/// A capture of each kind (section 4): a column captured made the column given, or an
/// alias's value where the value is no bare column; an alias's value in a capture walked;
/// the subquery's own block left; a row subquery's columns sharing one plan after.
#[test]
fn placed_through_a_capture_of_each_kind() {
    let (_c, _magoi, db) = setup_tables("sql_from_captures");
    let mut tx = db.begin().unwrap();
    model::setup(&mut tx, &[]);
    let item = Bound::Arithmetic {
        op: crate::sql::expr::ArithmeticOp::Add,
        left: Box::new(Bound::Column(7)),
        right: Box::new(Bound::Const(Value::Integer(1))),
        span: sqlparse::Span { start: 0, end: 1 },
    };
    let column = |p: usize| match p {
        0 => Placed::Value(&item),
        p => Placed::Column(p + 100),
    };
    // A column of the row around: put in place; the subquery's own block left.
    let block = block_of(
        &tx,
        "SELECT (SELECT s.i + o.r FROM m AS s WHERE s.id = o.id) FROM m AS o",
    );
    let mut x = block.output[0].value.clone();
    let before = subquery_of(&x).bound.clone();
    assert_eq!(
        subquery_of(&x).captures,
        [Capture::Column(2), Capture::Column(0)]
    );
    assert!(!x.placed(&column));
    assert_eq!(
        subquery_of(&x).captures,
        [Capture::Column(102), Capture::Alias(item.clone())]
    );
    assert_eq!(subquery_of(&x).bound, before);
    // A bare column given as a value is captured as a column; a constant, as an alias's
    // value.
    for (given, capture) in [
        (Bound::Column(5), Capture::Column(5)),
        (
            Bound::Const(Value::Integer(7)),
            Capture::Alias(Bound::Const(Value::Integer(7))),
        ),
    ] {
        let mut y = block.output[0].value.clone();
        let constant = y.placed(&|p| match p {
            0 => Placed::Value(&given),
            p => Placed::Column(p),
        });
        // A value in a capture is no operand to fold.
        assert!(!constant);
        assert_eq!(subquery_of(&y).captures[1], capture);
    }
    // An alias's value in a capture: walked, its columns put in place.
    let block = block_of(
        &tx,
        "SELECT id + r AS k FROM m WHERE EXISTS (SELECT 1 FROM m AS s WHERE s.id = k)",
    );
    let mut exists = block.conjuncts[0].bound.clone();
    exists.placed(&column);
    let Capture::Alias(k) = &subquery_of(&exists).captures[0] else {
        panic!("an alias");
    };
    let mut columns = k.columns();
    columns.sort_unstable();
    assert_eq!(columns, [7, 102]);
    // A row subquery's columns still share one plan, its captures put in place.
    let block = block_of(
        &tx,
        "SELECT (i, r) = (SELECT s.i, s.r FROM m AS s WHERE s.id = m.id) FROM m",
    );
    let mut x = block.output[0].value.clone();
    x.placed(&column);
    let mut elements = Vec::new();
    let mut stack = vec![&x];
    while let Some(b) = stack.pop() {
        if let Bound::Row(form) = b
            && let RowForm::Element(element) = &**form
        {
            elements.push(element);
        }
        b.parts(&mut stack);
    }
    assert_eq!(elements.len(), 2);
    assert!(Arc::ptr_eq(&elements[0].subquery, &elements[1].subquery));
    assert_eq!(
        elements[0].subquery.captures,
        [Capture::Alias(item.clone())]
    );
}

/// The three measures (section 4): `nodes`, a subquery one; `height`, a leaf 1; `named`,
/// each column with its depth, a capture at 0 and an alias's value's columns at their
/// depth in it.
#[test]
fn nodes_height_and_named() {
    let (_c, _magoi, db) = setup_tables("sql_from_measures");
    let mut tx = db.begin().unwrap();
    model::setup(&mut tx, &[]);
    let bound = items(
        &tx,
        "SELECT id, 1, id + i * 2, -(-(-id)), i IN (id, 3), id + 1 = i FROM m",
    );
    let measures: Vec<(usize, usize)> = bound.iter().map(|b| (b.nodes(), b.height())).collect();
    assert_eq!(measures, [(1, 1), (1, 1), (5, 3), (4, 4), (4, 2), (5, 3)]);
    let named = |b: &Bound| {
        let mut out = Vec::new();
        b.named(&mut out);
        out.sort_unstable();
        out
    };
    assert_eq!(named(&bound[0]), [(0, 0)]);
    assert_eq!(named(&bound[2]), [(0, 1), (1, 2)]);
    assert_eq!(named(&bound[3]), [(0, 3)]);
    assert_eq!(named(&bound[5]), [(0, 2), (1, 1)]);
    // A subquery: one node with its operand; its captures at depth 0, and an alias's
    // value's columns at their depth in it.
    let block = block_of(
        &tx,
        "SELECT id + r AS k FROM m WHERE NOT (i IN (SELECT s.i FROM m AS s WHERE s.id = k \
         AND s.r = m.r))",
    );
    let x = &block.conjuncts[0].bound;
    assert_eq!((x.nodes(), x.height()), (3, 3));
    assert_eq!(named(x), [(0, 1), (1, 2), (2, 0), (2, 1)]);
    assert!(x.holds_subquery() && !bound[2].holds_subquery());
}

/// A tall item's height, and a naming's depth beside it, are what the budget adds
/// (section 4): a chain of 126 `+` is 127 levels.
#[test]
fn the_tallest_items_measures() {
    let (_c, _magoi, db) = setup_tables("sql_from_tall");
    let mut tx = db.begin().unwrap();
    model::setup(&mut tx, &[]);
    let chain = vec!["i"; 127].join(" + ");
    let bound = items(&tx, &format!("SELECT {chain} FROM m"));
    assert_eq!(bound[0].height(), 127);
    assert_eq!(bound[0].nodes(), 253);
    let mut out = Vec::new();
    bound[0].named(&mut out);
    assert_eq!(out.len(), 127);
    assert_eq!(out.iter().map(|(_, d)| *d).max(), Some(126));
}

// Sections 5 to 9, by hand.

const SHOP: &[&str] = &[
    "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL COLLATE nocase, \
     age INTEGER, boss INTEGER, UNIQUE (name))",
    "CREATE INDEX users_age ON users (age, boss)",
    "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, total INTEGER, \
     at INTEGER)",
    "CREATE INDEX orders_user ON orders (user_id, at)",
    "CREATE TABLE profiles (user_id INTEGER PRIMARY KEY, bio TEXT)",
    "CREATE TABLE e (id INTEGER PRIMARY KEY, v INTEGER)",
    "CREATE TABLE z (id INTEGER PRIMARY KEY, total INTEGER, at INTEGER)",
    "INSERT INTO users VALUES (1, 'ann', 30, 5), (2, 'Bob', 30, 1), (3, 'cat', 40, 1), \
     (4, 'dan', 25, 1), (5, 'Eve', NULL, 3)",
    "INSERT INTO orders VALUES (1, 1, 10, 100), (2, 1, 20, 200), (3, 2, 30, 100), \
     (4, 3, 5, 300), (5, 9, 25, 100)",
    "INSERT INTO profiles VALUES (1, 'a'), (3, NULL), (7, 'x')",
    "INSERT INTO z VALUES (1, 0, NULL), (2, 5, 50), (3, 20, 200)",
];

type Setup = (SimCluster, Engine<Sim>, Db<Sim>);

fn shop(name: &str) -> Setup {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    for text in SHOP {
        run(&mut tx, text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    }
    tx.commit().unwrap();
    (c, engine, db)
}

/// Stages 1 and 3 alone.
fn unmerged() -> Choices {
    Choices {
        rewrites: Rewrites::Proofs,
        ..Choices::default()
    }
}

/// The reference: every table scanned and held.
fn reference() -> Choices {
    Choices {
        reads: Reads::Held,
        ..Choices::default()
    }
}

/// The text of `text`'s plan by `choices`, and how often each rule fired planning it.
#[track_caller]
fn planned(tx: &Tx<Sim>, text: &str, choices: &Choices) -> (String, [u64; RULES]) {
    note::rules();
    let plan = plan_with(tx, text, choices);
    let fired = note::rules();
    (check_text(&plan), fired)
}

/// What `text` gives by `choices` at `factor`: its rows sorted, or its error's `what`.
fn rows_by(
    tx: &mut Tx<Sim>,
    text: &str,
    choices: &Choices,
    factor: u64,
) -> Result<Vec<String>, &'static str> {
    let plan = plan_with(tx, text, choices);
    match exec::run_with(tx, plan, factor) {
        Ok(result) => {
            let mut rows: Vec<String> = result.rows().iter().map(|r| format!("{r:?}")).collect();
            rows.sort();
            Ok(rows)
        }
        Err(Error::Evaluation { what, .. }) => Err(what),
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// Asserts that `text` merges `merges` subqueries with the merges on, and that wherever the
/// reference runs it gives the reference's rows as a set, with the merges (the loops chosen
/// and as written) and without, at three factors; its plan's text and what fired.
#[track_caller]
fn check(tx: &mut Tx<Sim>, text: &str, merges: u64) -> (String, [u64; RULES]) {
    let (got, fired) = planned(tx, text, &Choices::default());
    assert_eq!(fired[Rule::FromMerged as usize], merges, "{text}\n{got}");
    let want = rows_by(tx, text, &reference(), 0);
    let written = Choices {
        order: LoopOrder::Written,
        ..Choices::default()
    };
    for factor in [0, WALK_FACTOR, u64::MAX] {
        for choices in [Choices::default(), written.clone(), unmerged()] {
            let rows = rows_by(tx, text, &choices, factor);
            if want.is_ok() {
                assert_eq!(rows, want, "{text} by {choices:?} at {factor}\n{got}");
            }
        }
    }
    (got, fired)
}

/// Section 5's rules, each by a shape that merges and the shape beside it that does not.
#[test]
fn which_subquery_is_merged() {
    let (_c, _magoi, db) = shop("sql_from_rules");
    let mut tx = db.begin().unwrap();
    // 1: the switch.
    let text = "SELECT * FROM (SELECT * FROM orders) t WHERE t.id = 3";
    assert_eq!(
        planned(&tx, text, &unmerged()).1[Rule::FromMerged as usize],
        0
    );
    check(&mut tx, text, 1);
    // 2: a block run for each row merges nothing; an uncorrelated subquery's does.
    check(
        &mut tx,
        "SELECT id FROM users u WHERE EXISTS (SELECT 1 FROM (SELECT * FROM orders) t \
         WHERE t.user_id = u.id)",
        0,
    );
    check(
        &mut tx,
        "SELECT id FROM users WHERE id IN (SELECT t.user_id FROM (SELECT * FROM orders) t \
         WHERE t.total > 5)",
        1,
    );
    // 3 and 4: a compound, a grouping, a `DISTINCT`, a `LIMIT`.
    for text in [
        "SELECT * FROM (SELECT id FROM users UNION ALL SELECT user_id FROM orders) t \
         WHERE t.id > 2",
        "SELECT * FROM (SELECT user_id, count(*) AS n FROM orders GROUP BY user_id) t",
        "SELECT * FROM (SELECT DISTINCT user_id FROM orders) t",
        "SELECT * FROM (SELECT * FROM orders ORDER BY id LIMIT 2) t",
    ] {
        check(&mut tx, text, 0);
    }
    // 5: sort keys gone under `From`; kept under `Ordered`, not merged; under `Kept` the
    // block's, its rows in their order; not into an arm.
    check(
        &mut tx,
        "SELECT t.id, u.name FROM (SELECT * FROM orders ORDER BY at) t JOIN users u \
         ON u.id = t.user_id",
        1,
    );
    check(
        &mut tx,
        "SELECT t.user_id, count(*) FROM (SELECT * FROM orders ORDER BY at) t \
         GROUP BY t.user_id",
        0,
    );
    let text = "SELECT t.id FROM (SELECT * FROM orders ORDER BY at DESC, id) t";
    let (got, _) = check(&mut tx, text, 1);
    assert!(got.starts_with("sort at DESC, id"), "{got}");
    let ids: Vec<Vec<Value>> = query(&mut tx, text);
    let want: Vec<Vec<Value>> = [4, 2, 1, 3, 5].map(|i| vec![Value::Integer(i)]).to_vec();
    assert_eq!(ids, want);
    check(
        &mut tx,
        "SELECT t.id FROM (SELECT * FROM orders ORDER BY at) t UNION ALL SELECT id FROM users",
        0,
    );
    check(
        &mut tx,
        "SELECT t.id FROM (SELECT * FROM orders) t UNION ALL SELECT id FROM users",
        1,
    );
    // 6: a `RIGHT JOIN` inside; a join under a `LEFT JOIN`; one table under it.
    check(
        &mut tx,
        "SELECT * FROM (SELECT o.id FROM orders o RIGHT JOIN users x ON x.id = o.user_id) t",
        0,
    );
    check(
        &mut tx,
        "SELECT u.id, t.bio FROM users u LEFT JOIN (SELECT o.user_id, p.bio FROM orders o \
         JOIN profiles p ON p.user_id = o.user_id) t ON t.user_id = u.id",
        0,
    );
    check(
        &mut tx,
        "SELECT u.id, t.total FROM users u LEFT JOIN (SELECT * FROM orders WHERE total > 5) t \
         ON t.user_id = u.id",
        1,
    );
    // 7: joined by `RIGHT JOIN` with a conjunct, and another written after it.
    check(
        &mut tx,
        "SELECT u.id, t.total, p.bio FROM users u RIGHT JOIN (SELECT * FROM orders \
         WHERE total > 5) t ON t.user_id = u.id RIGHT JOIN profiles p ON p.user_id = t.user_id",
        0,
    );
    check(
        &mut tx,
        "SELECT u.id, t.total FROM users u RIGHT JOIN (SELECT * FROM orders WHERE total > 5) t \
         ON t.user_id = u.id",
        1,
    );
    // 8: a constant item and a `coalesce` named past a `LEFT JOIN`; named only in its
    // own `ON`.
    check(
        &mut tx,
        "SELECT u.id, t.one FROM users u LEFT JOIN (SELECT user_id, 1 AS one FROM orders) t \
         ON t.user_id = u.id",
        0,
    );
    check(
        &mut tx,
        "SELECT u.id, t.c FROM users u LEFT JOIN (SELECT user_id, coalesce(total, 0) AS c \
         FROM orders) t ON t.user_id = u.id",
        0,
    );
    check(
        &mut tx,
        "SELECT u.id, t.user_id FROM users u LEFT JOIN (SELECT user_id, 1 AS one FROM orders) t \
         ON t.user_id = u.id AND t.one = 1",
        1,
    );
    // The review: a grouping with no `GROUP BY` over no row shows a row of NULLs, as a
    // fill does: an item that is no bare column named in its items, its `HAVING` or its
    // sort keys is not merged; one named in an aggregate's argument, or a bare column, is.
    for text in [
        "SELECT count(*), t.one FROM (SELECT 1 AS one FROM e) t",
        "SELECT count(*) FROM (SELECT 1 AS one FROM e) t HAVING t.one = 1",
        "SELECT count(*), t.c FROM (SELECT coalesce(total, 0) AS c FROM z WHERE total > 1000) t",
        "SELECT max(t.id), t.one + 1 FROM (SELECT id, 1 AS one FROM e) t ORDER BY t.one",
        "SELECT u.id FROM users u WHERE EXISTS (SELECT count(*) FROM (SELECT id, 1 AS k FROM e) t \
         HAVING t.k = 1)",
    ] {
        check(&mut tx, text, 0);
    }
    for text in [
        "SELECT sum(t.one), count(t.one), min(t.one) FROM (SELECT 1 AS one FROM e) t",
        "SELECT count(*), t.id FROM (SELECT id, 1 AS one FROM z WHERE total > 1000) t",
        "SELECT t.one, count(*) FROM (SELECT 1 AS one FROM e) t GROUP BY t.one",
    ] {
        check(&mut tx, text, 1);
    }
    let rows = rows_by(
        &mut tx,
        "SELECT count(*), t.one FROM (SELECT 1 AS one FROM e) t",
        &Choices::default(),
        0,
    );
    assert_eq!(rows, Ok(vec!["[Integer(0), Null]".to_string()]));
    // 9: an item that holds a subquery, named; not named.
    check(
        &mut tx,
        "SELECT t.id, t.m FROM (SELECT id, (SELECT max(total) FROM orders) AS m FROM users) t",
        0,
    );
    check(
        &mut tx,
        "SELECT t.id FROM (SELECT id, (SELECT max(total) FROM orders) AS m FROM users) t",
        1,
    );
    // A grouping around a merged subquery narrower than its row: the aggregates' places,
    // after the row, moved by the widths, in the items, the `HAVING` and the sort keys.
    check(
        &mut tx,
        "SELECT t.total, count(*), max(t.id) FROM (SELECT id, total FROM orders) t \
         GROUP BY t.total HAVING count(*) > 0 ORDER BY count(*), max(t.id)",
        1,
    );
    check(
        &mut tx,
        "SELECT u.name, count(*), sum(t.total) FROM (SELECT user_id, total FROM orders) t \
         JOIN users u ON u.id = t.user_id GROUP BY u.name HAVING sum(t.total) > 1",
        1,
    );
    // 1, a test's order or lengths: nothing merged, conditions still carried in.
    for choices in [
        Choices {
            order: LoopOrder::Given(vec![1, 0]),
            ..Choices::default()
        },
        Choices {
            lengths: Some(vec![5, 5]),
            ..Choices::default()
        },
    ] {
        let text = "SELECT u.id, t.total FROM users u JOIN (SELECT o.user_id AS user_id, \
                    o.total AS total FROM orders o JOIN profiles p ON p.user_id = o.user_id) t \
                    ON t.user_id = u.id";
        let (_, fired) = planned(&tx, text, &choices);
        assert_eq!(fired[Rule::FromMerged as usize], 0, "{choices:?}");
        let text = "SELECT u.id, t.n FROM users u JOIN (SELECT user_id, count(*) AS n \
                    FROM orders GROUP BY user_id) t ON t.user_id = u.id WHERE t.user_id = 1";
        let (_, fired) = planned(&tx, text, &choices);
        assert!(fired[Rule::Carried as usize] > 0, "{choices:?}");
    }
    // 11: a conjunct that reads nothing and is no constant; a constant one.
    check(
        &mut tx,
        "SELECT * FROM (SELECT * FROM users WHERE (SELECT count(*) FROM orders) > 2) t",
        0,
    );
    check(
        &mut tx,
        "SELECT * FROM (SELECT * FROM users WHERE 1 = 1) t",
        1,
    );
}

/// A filter's conjuncts are taken in turn, and a row stops at the first that is not TRUE
/// (the Implementation notes, "After the measurement"): a conjunct of the block that can
/// fail, beside a conjunct of the subquery that is NULL for a row, is not evaluated on it,
/// so the merge runs where the reference runs, and so does the same query written
/// without the subquery; so does an outer join stage 3 made inner whose `ON` is NULL for a
/// pair. Inside a value, an `AND` goes on past a NULL, and the division is evaluated.
#[test]
fn a_filter_stops_at_its_first_conjunct_that_is_not_true() {
    let (_c, _magoi, db) = shop("sql_from_in_turn");
    let mut tx = db.begin().unwrap();
    // `z` has a row whose `at` is NULL and whose `total` is 0.
    for text in [
        "SELECT t.v FROM (SELECT 100 / total AS v FROM z WHERE at <> 100) t WHERE t.v > 1",
        "SELECT t.total FROM (SELECT * FROM z WHERE at <> 100) t WHERE 100 / t.total > 1",
    ] {
        let (got, _) = check(&mut tx, text, 1);
        assert!(
            got.contains("filter: at <> 100 AND 100 / total > 1"),
            "{got}"
        );
        assert!(rows_by(&mut tx, text, &reference(), 0).is_ok(), "{text}");
        assert_eq!(
            rows_by(&mut tx, text, &Choices::default(), 0)
                .unwrap()
                .len(),
            2
        );
    }
    let text = "SELECT id FROM z WHERE at <> 100 AND 100 / total > 1";
    assert_eq!(rows_by(&mut tx, text, &reference(), 0).unwrap().len(), 2);
    // Stage 3's outer join made inner: its `ON` NULL for the row of `z`, its `WHERE`
    // waiting after it in the joining list.
    let text = "SELECT u.id FROM users u LEFT JOIN z o ON o.at = u.age * 10                 WHERE 100 / o.total > 1";
    let (_, fired) = planned(&tx, text, &Choices::default());
    assert!(fired[Rule::Inner as usize] > 0);
    for choices in [Choices::default(), unmerged(), reference()] {
        assert_eq!(
            rows_by(&mut tx, text, &choices, 0),
            Ok(Vec::new()),
            "{choices:?}"
        );
    }
    // In a value, three-valued: `NULL AND x` evaluates `x`.
    let text = "SELECT at <> 100 AND 100 / total > 1 FROM z WHERE id = 1";
    assert_eq!(
        rows_by(&mut tx, text, &Choices::default(), 0),
        Err("division by zero")
    );
    // No conjunct in the subquery: merged, failing where the reference fails.
    let text = "SELECT t.v FROM (SELECT 100 / total AS v FROM z) t WHERE t.v > 1";
    check(&mut tx, text, 1);
    assert!(rows_by(&mut tx, text, &reference(), 0).is_err());
}

/// An `AND` that is a conjunct, an alias of `a AND b` named in a filter or an item put
/// there by a merge, is taken in turn as the filter's own operands are, alone at its place
/// or beside another conjunct, nested to any depth (the second review: taken whole beside
/// another, the merged, inferred and made-inner plans divided where the reference ran);
/// under any other form it stays three-valued.
#[test]
fn an_and_that_is_a_conjunct_is_taken_in_turn() {
    let (_c, _magoi, db) = shop("sql_from_nested_and");
    let mut tx = db.begin().unwrap();
    let written = Choices {
        order: LoopOrder::Written,
        ..Choices::default()
    };
    let lookups = Choices {
        reads: Reads::Lookups,
        ..Choices::default()
    };
    // `z`'s row of `at` NULL and `total` 0: `at <> 100` NULL, `100 / total` divides by
    // zero.
    let x = "at <> 100 AND 100 / total > 1 AS x";
    for (text, n) in [
        // Merged: the subquery's `WHERE` beside `x` in one filter.
        (
            format!(
                "SELECT {x} FROM (SELECT * FROM z WHERE total >= 0) t, users u WHERE x AND u.id = 1"
            ),
            2,
        ),
        // An inferred `z.total = 30` beside `x` in `z`'s filter.
        (
            "SELECT z.at <> 100 AND 100 / z.total > 1 AS x FROM z JOIN users u \
             ON z.total = u.age WHERE x AND u.age = 30"
                .to_string(),
            0,
        ),
        // Stage 3's outer join made inner: `x` joining beside the `ON`'s conjunct.
        (
            "SELECT o.at <> 100 AND 100 / o.total > 1 AS x FROM users u LEFT JOIN z o \
             ON o.total = u.age - 30 WHERE x AND u.id > 0"
                .to_string(),
            0,
        ),
        // Alone, beside a conjunct a scan tests and beside one an index answers.
        (format!("SELECT id, {x} FROM z WHERE x"), 2),
        (format!("SELECT id, {x} FROM z WHERE x AND total >= 0"), 2),
        (format!("SELECT id, {x} FROM z WHERE x AND id = 1"), 0),
        // A `HAVING`, alone and beside a conjunct on a key that moves.
        (
            "SELECT id, min(at) <> 100 AND 100 / min(total) > 1 AS x FROM z GROUP BY id \
             HAVING x"
                .to_string(),
            2,
        ),
        (
            "SELECT id, min(at) <> 100 AND 100 / min(total) > 1 AS x FROM z GROUP BY id \
             HAVING x AND id > 0"
                .to_string(),
            2,
        ),
    ] {
        let (_, fired) = planned(&tx, &text, &Choices::default());
        if text.contains("LEFT JOIN") {
            assert!(fired[Rule::Inner as usize] > 0, "{text}");
        }
        let want = rows_by(&mut tx, &text, &reference(), 0);
        assert_eq!(want.as_ref().map(Vec::len), Ok(n), "{text}");
        for factor in [0, WALK_FACTOR, u64::MAX] {
            for choices in [
                Choices::default(),
                written.clone(),
                lookups.clone(),
                unmerged(),
            ] {
                let got = rows_by(&mut tx, &text, &choices, factor);
                assert_eq!(got, want, "{text} by {choices:?} at {factor}");
            }
        }
    }
    // Two rounds of merges: `b.x` is `a.y AND a.id > 0`, `a.y` an `AND`, so the filter's
    // first conjunct is an `AND` whose first operand is one. The reference makes `a.y` as
    // a value, three-valued, and divides; merged, the filter stops at `at <> 100`.
    let text = "SELECT b.id FROM (SELECT a.y AND a.id > 0 AS x, a.id AS id FROM \
                (SELECT id, at <> 100 AND 100 / total > 1 AS y FROM z) a) b \
                WHERE b.x AND b.id < 10";
    let (got, fired) = planned(&tx, text, &Choices::default());
    assert_eq!(fired[Rule::FromMerged as usize], 2, "{got}");
    assert!(
        got.contains(
            "filter: at <> 100 AND 100 / total > 1 AND id > 0
"
        ),
        "{got}"
    );
    assert_eq!(
        rows_by(&mut tx, text, &reference(), 0),
        Err("division by zero")
    );
    assert_eq!(
        rows_by(&mut tx, text, &Choices::default(), 0).map(|r| r.len()),
        Ok(2)
    );
    // A factor taken out of an `OR`, `x` first in each arm: a conjunct of its own.
    let text = format!("SELECT id, {x} FROM z WHERE (x AND id > 1) OR (x AND id < 3)");
    let (got, fired) = planned(&tx, &text, &Choices::default());
    assert!(fired[Rule::Factor as usize] > 0, "{got}");
    assert_eq!(
        rows_by(&mut tx, &text, &Choices::default(), 0).map(|r| r.len()),
        Ok(2)
    );
    assert_eq!(
        rows_by(&mut tx, &text, &reference(), 0),
        Err("division by zero")
    );
    // Under another form, three-valued: `NULL AND x` evaluates `x`.
    for text in [
        format!("SELECT id, {x} FROM z WHERE x IS TRUE"),
        format!("SELECT id, {x} FROM z WHERE x OR id > 5"),
        format!("SELECT id, {x} FROM z WHERE NOT NOT x"),
    ] {
        for choices in [Choices::default(), reference()] {
            assert_eq!(
                rows_by(&mut tx, &text, &choices, 0),
                Err("division by zero"),
                "{text} by {choices:?}"
            );
        }
    }
}

/// The merged block bound alone and given to the step: a subquery of three tables into a
/// join of three, its sources, their places and how each is joined, its conjuncts at the
/// head with their `on`s and reads, and a later position moved; and section 7's table,
/// each line by the `on` its `WHERE`'s conjunct is given.
#[test]
fn a_merge_into_a_join_its_places_and_its_ons() {
    use crate::sql::plan::join::Joined;
    let (_c, _magoi, db) = shop("sql_from_places");
    let mut tx = db.begin().unwrap();
    let merged = |tx: &Tx<Sim>, text: &str| {
        let mut block = block_of(tx, text);
        let merged = crate::sql::plan::from::step(
            &Choices::default(),
            tx.db().collations(),
            &mut block,
            false,
            true,
        );
        assert!(merged, "{text}");
        block
    };
    let text = "SELECT u.name, t.oid, t.bio, q.bio FROM users u JOIN (SELECT o.id AS oid, \
                o.user_id AS uid, p.bio AS bio FROM orders o JOIN profiles p \
                ON p.user_id = o.user_id LEFT JOIN users x ON x.id = o.user_id \
                WHERE o.total > 5) t ON t.uid = u.id JOIN profiles q ON q.user_id = u.id";
    let block = merged(&tx, text);
    let names: Vec<String> = block.sources.iter().map(|s| format!("{s:?}")).collect();
    assert_eq!(
        names,
        [
            "Table(\"users\")",
            "Table(\"orders\")",
            "Table(\"profiles\")",
            "Table(\"users\")",
            "Table(\"profiles\")"
        ]
    );
    // users 4 columns, orders 4, profiles 2, users 4, profiles 2.
    assert_eq!(block.starts, [0, 4, 8, 10, 14]);
    assert_eq!(
        block.joined,
        [
            Joined::First,
            Joined::Inner,
            Joined::Inner,
            Joined::Left,
            Joined::Inner
        ]
    );
    let ons: Vec<(Option<usize>, Vec<usize>)> = (block.conjuncts.iter())
        .map(|c| (c.on, c.reads.clone()))
        .collect();
    assert_eq!(
        ons,
        [
            // Its `ON`s, at their new places, then its `WHERE`'s, the block's scope.
            (Some(2), vec![1, 2]),
            (Some(3), vec![1, 3]),
            (None, vec![1]),
            // The block's: `t`'s `ON`, now its first table's; `q`'s, moved by two.
            (Some(1), vec![0, 1]),
            (Some(4), vec![0, 4]),
        ]
    );
    // `q.bio`, at 8 before, moved by the widths: 10 columns for 3.
    assert_eq!(block.output[3].value, Bound::Column(15));
    assert_eq!(block.output[1].value, Bound::Column(4));
    check(&mut tx, text, 1);
    // Section 7's table: the `on` of the subquery's `WHERE`'s conjunct.
    let sub = "(SELECT * FROM orders WHERE total > 5) t";
    for (text, on) in [
        (
            format!("SELECT * FROM users u JOIN {sub} ON t.user_id = u.id"),
            None,
        ),
        (format!("SELECT * FROM users u, {sub}"), None),
        (format!("SELECT * FROM {sub} CROSS JOIN users u"), None),
        (
            format!(
                "SELECT * FROM users u JOIN {sub} ON t.user_id = u.id \
                 RIGHT JOIN profiles p ON p.user_id = u.id"
            ),
            Some(1),
        ),
        (
            format!("SELECT * FROM {sub} RIGHT JOIN profiles p ON p.user_id = t.user_id"),
            Some(0),
        ),
        (
            format!("SELECT * FROM users u LEFT JOIN {sub} ON t.user_id = u.id"),
            Some(1),
        ),
        (
            format!("SELECT * FROM users u RIGHT JOIN {sub} ON t.user_id = u.id"),
            None,
        ),
    ] {
        let block = merged(&tx, &text);
        let first = &block.conjuncts[0];
        assert!(
            matches!(&first.bound, Bound::Compare { .. }) && first.on == on,
            "{text}: {:?}",
            first.on
        );
        check(&mut tx, &text, 1);
    }
}

/// Section 8's `waits`: a conjunct of the block that can fail and reads a subquery of two
/// tables waits for both, so that it is evaluated on no more rows than the reference
/// evaluates it on (here none: `e` is empty, and the reference makes no row of the
/// subquery); one that named constant items alone, and reads no column of the subquery's
/// one table, waits for it; one that cannot fail waits for nothing.
#[test]
fn a_conjunct_that_can_fail_waits_for_the_subquerys_tables() {
    let (_c, _magoi, db) = shop("sql_from_waits");
    let mut tx = db.begin().unwrap();
    let text = "SELECT t.total FROM (SELECT o.total AS total, e.v AS v FROM z o, e) t \
                WHERE 100 / t.total > 0";
    check(&mut tx, text, 1);
    assert!(rows_by(&mut tx, text, &reference(), 0).is_ok(), "{text}");
    let waits = |tx: &Tx<Sim>, text: &str| {
        let mut block = block_of(tx, text);
        let collations = tx.db().collations();
        assert!(crate::sql::plan::from::step(
            &Choices::default(),
            collations,
            &mut block,
            false,
            true
        ));
        let waits: Vec<Vec<usize>> = block.conjuncts.iter().map(|c| c.waits.clone()).collect();
        waits
    };
    assert_eq!(waits(&tx, text), [vec![0, 1]]);
    let text = "SELECT t.total FROM (SELECT o.total AS total, e.v AS v FROM z o, e) t \
                WHERE t.total > 0";
    assert_eq!(waits(&tx, text), [Vec::<usize>::new()]);
    let text = "SELECT u.id FROM users u JOIN (SELECT user_id, 0 AS zero FROM orders) t \
                ON t.user_id = u.id WHERE 10 / t.zero > 1";
    assert_eq!(waits(&tx, text), [vec![], vec![1]]);
    check(&mut tx, text, 1);
}

/// The names a merged table goes by (section 6): the subquery's alias for one; each its
/// own for several, `<alias>_<name>` where the block has one, numbered past one taken.
#[test]
fn the_names_a_merged_table_goes_by() {
    let (_c, _magoi, db) = shop("sql_from_names");
    let mut tx = db.begin().unwrap();
    for (text, wanted) in [
        (
            "SELECT * FROM (SELECT * FROM orders) t WHERE t.id = 3",
            &["search orders AS t"][..],
        ),
        (
            "SELECT * FROM users u JOIN (SELECT o.id, p.bio FROM orders o JOIN profiles p \
             ON p.user_id = o.user_id) t ON t.id = u.id",
            &["orders AS o", "profiles AS p"][..],
        ),
        (
            "SELECT * FROM orders o JOIN (SELECT o.id AS oid, p.bio FROM orders o JOIN \
             profiles p ON p.user_id = o.user_id) t ON t.oid = o.id",
            &["orders AS t_o", "profiles AS p"][..],
        ),
        (
            "SELECT * FROM profiles JOIN (SELECT orders.id AS oid, profiles.bio AS b \
             FROM orders JOIN profiles ON profiles.user_id = orders.user_id) t \
             ON t.oid = profiles.user_id",
            &["profiles AS t_profiles"][..],
        ),
        (
            "SELECT * FROM orders o JOIN users t_o ON t_o.id = o.user_id JOIN \
             (SELECT o.id AS oid FROM orders o JOIN profiles p ON p.user_id = o.user_id) t \
             ON t.oid = o.id",
            &["orders AS t_o_2"][..],
        ),
    ] {
        let (got, _) = check(&mut tx, text, 1);
        for line in wanted {
            assert!(got.contains(line), "{text}: {line}\n{got}");
        }
    }
}

/// The budget (section 4) at its edge either side: the nodes copied, an item of 3 named
/// 341 times and 342; the height, the tallest item named at depth 1 and at depth 2.
#[test]
fn the_budget_at_its_edge() {
    let (_c, _magoi, db) = shop("sql_from_budget");
    let mut tx = db.begin().unwrap();
    for (times, merges) in [(341, 1), (342, 0)] {
        let items = vec!["t.v"; times].join(", ");
        let text = format!("SELECT {items} FROM (SELECT total + 1 AS v FROM orders) t");
        let (_, fired) = planned(&tx, &text, &Choices::default());
        assert_eq!(fired[Rule::FromMerged as usize], merges, "{times}");
    }
    let chain = vec!["total"; 127].join(" + ");
    for (filter, merges) in [("t.v > 0", 1), ("NOT (t.v > 0)", 0)] {
        let text = format!("SELECT t.v FROM (SELECT {chain} AS v FROM orders) t WHERE {filter}");
        check(&mut tx, &text, merges);
    }
}

/// Three subqueries nested, merged to one block in three rounds; one in `FROM` of a
/// correlated subquery merged into each of its runs where an index then answers its
/// equality to a captured value (`docs/sql-heuristics-plan.md`, section 9: `orders_user`),
/// and with that section off made once still.
#[test]
fn nested_and_inside_a_subquery() {
    let (_c, _magoi, db) = shop("sql_from_nested");
    let mut tx = db.begin().unwrap();
    let text = "SELECT c.id FROM (SELECT * FROM (SELECT * FROM (SELECT * FROM orders \
                WHERE total > 1) a WHERE a.at > 50) b WHERE b.user_id < 5) c WHERE c.id <> 2";
    let (got, _) = check(&mut tx, text, 3);
    assert!(got.contains("orders AS c"), "{got}");
    let text = "SELECT u.id, (SELECT count(*) FROM (SELECT * FROM orders WHERE total > 5) t \
                WHERE t.user_id = u.id) FROM users u";
    check(&mut tx, text, 0);
    // Planned under `Rewrites::Merges`, its subquery run for each row
    // (`docs/sql-subquery-joins-plan.md`, section 18): five runs of the scalar subquery, the
    // subquery in its `FROM` merged into each; with the heuristics plan's section 9 off,
    // the subquery in its `FROM` made once besides.
    let (_, fired) = planned(&tx, text, &Choices::default());
    assert_eq!(fired[Rule::FromMergedRun as usize], 1);
    note::runs();
    let rows = super::support::query_runs(&mut tx, text);
    assert_eq!((rows.len(), note::runs()), (5, 5));
    let once = Choices {
        rewrites: Rewrites::Merges,
        tuning: Some(crate::sql::plan::Tuning {
            runs: false,
            ..crate::sql::plan::Tuning::ALL
        }),
        ..Choices::default()
    };
    let (_, fired) = planned(&tx, text, &once);
    assert_eq!(fired[Rule::FromMergedRun as usize], 0);
    let plan = super::support::plan_with(&tx, text, &once);
    note::runs();
    let rows = crate::sql::exec::run(&mut tx, plan)
        .unwrap()
        .rows()
        .to_vec();
    assert_eq!((rows.len(), note::runs()), (5, 6));
}

/// Section 9's table, each line by the subquery's plan, and each condition not carried:
/// beside a `LIMIT`, a `WHERE` on a filled subquery, the other collation under a
/// `DISTINCT` or a plain `UNION`, one that can fail, one with a captured value. Carried:
/// into a plain subquery that stays, a `SELECT DISTINCT`, a grouping's `WHERE` on a key and
/// its `HAVING`, each arm of a compound; inferred through an equality, and lent to a
/// `LEFT` join's `ON`; nothing twice.
#[test]
fn conditions_carried_in() {
    let (_c, _magoi, db) = shop("sql_from_carried");
    let mut tx = db.begin().unwrap();
    let carried = |tx: &mut Tx<Sim>, text: &str, carried: bool, line: &str| {
        let (got, fired) = check(tx, text, 0);
        assert_eq!(fired[Rule::Carried as usize] > 0, carried, "{text}\n{got}");
        assert!(got.contains(line), "{text}: {line}\n{got}");
    };
    // A plain subquery that stays (a constant item named past a `LEFT JOIN`): its own
    // `ON`'s condition goes in; its `WHERE`'s does not.
    carried(
        &mut tx,
        "SELECT u.id, t.one FROM users u LEFT JOIN (SELECT user_id, total, 1 AS one \
         FROM orders) t ON t.user_id = u.id AND t.total > 5",
        true,
        "scan orders\n          columns: user_id, total\n          filter: total > 5",
    );
    carried(
        &mut tx,
        "SELECT u.id, t.one FROM users u LEFT JOIN (SELECT user_id, total, 1 AS one \
         FROM orders) t ON t.user_id = u.id WHERE (t.total IS NULL OR t.total > 5)",
        false,
        "scan orders\n          columns: user_id, total\n        output:",
    );
    // A `SELECT DISTINCT`, in its collation and not in another.
    carried(
        &mut tx,
        "SELECT * FROM (SELECT DISTINCT name FROM users) d WHERE d.name = 'BOB'",
        true,
        "index users_name_key: name = 'BOB'",
    );
    carried(
        &mut tx,
        "SELECT * FROM (SELECT DISTINCT name COLLATE binary AS name FROM users) d \
         WHERE d.name COLLATE nocase = 'BOB'",
        false,
        "scan users\n",
    );
    // A grouping: on a key its `WHERE`, else its `HAVING`; with a `DISTINCT` too.
    carried(
        &mut tx,
        "SELECT * FROM (SELECT user_id, count(*) AS n FROM orders GROUP BY user_id) t \
         WHERE t.user_id = 2",
        true,
        "index orders_user: user_id = 2",
    );
    carried(
        &mut tx,
        "SELECT * FROM (SELECT user_id, count(*) AS n FROM orders GROUP BY user_id) t \
         WHERE t.n > 1",
        true,
        "having count(*) > 1",
    );
    carried(
        &mut tx,
        "SELECT * FROM (SELECT DISTINCT user_id FROM orders GROUP BY user_id, total) t \
         WHERE t.user_id = 1",
        true,
        "index orders_user: user_id = 1",
    );
    // A compound: each arm, its own item in place; under a plain `UNION`, its collation
    // and not another; beside a `LIMIT`, nothing.
    carried(
        &mut tx,
        "SELECT * FROM (SELECT id, name FROM users UNION ALL SELECT user_id, \
         bio COLLATE nocase FROM profiles) t WHERE t.id = 1",
        true,
        "index profiles_pkey: user_id = 1",
    );
    carried(
        &mut tx,
        "SELECT * FROM (SELECT name FROM users UNION SELECT bio COLLATE nocase FROM profiles) t \
         WHERE t.name = 'ANN'",
        true,
        "index users_name_key: name = 'ANN'",
    );
    carried(
        &mut tx,
        "SELECT * FROM (SELECT name FROM users UNION SELECT bio COLLATE nocase FROM profiles) t \
         WHERE t.name COLLATE binary = 'ann'",
        false,
        "scan users\n",
    );
    carried(
        &mut tx,
        "SELECT * FROM (SELECT id FROM users UNION ALL SELECT user_id FROM orders LIMIT 3) t \
         WHERE t.id = 1",
        false,
        "scan users",
    );
    carried(
        &mut tx,
        "SELECT * FROM (SELECT * FROM orders ORDER BY id LIMIT 3) t WHERE t.total > 15",
        false,
        "    limit 3\n",
    );
    // One that can fail, and one with a captured value.
    carried(
        &mut tx,
        "SELECT * FROM (SELECT DISTINCT total FROM orders) t WHERE 100 / t.total > 1",
        false,
        "scan orders",
    );
    carried(
        &mut tx,
        "SELECT id FROM users u WHERE EXISTS (SELECT 1 FROM (SELECT * FROM orders) t \
         WHERE t.user_id = u.id)",
        false,
        "scan orders",
    );
    // Inferred through an equality, and lent to a `LEFT` join's `ON`.
    for join in ["JOIN", "LEFT JOIN"] {
        carried(
            &mut tx,
            &format!(
                "SELECT u.name, t.n FROM users u {join} (SELECT user_id, count(*) AS n \
                 FROM orders GROUP BY user_id) t ON t.user_id = u.id WHERE u.id = 2"
            ),
            true,
            "index orders_user: user_id = 2",
        );
    }
    // The original stays: carried in, and the condition the block infers from it for the
    // table beside the subquery read through that table's key, in the order written. The
    // order chosen reads the subquery first, sized at one row by its estimate
    // (`docs/sql-estimate-plan.md`, section 6), and looks `users` up by its key.
    let text = "SELECT u.name, t.n FROM users u JOIN (SELECT user_id, count(*) AS n FROM orders \
                GROUP BY user_id) t ON t.user_id = u.id WHERE t.user_id = 2";
    let (got, fired) = check(&mut tx, text, 0);
    assert!(fired[Rule::Carried as usize] > 0, "{got}");
    for line in [
        "index orders_user: user_id = 2",
        "index users_pkey, for each outer row: id = t.user_id",
    ] {
        assert!(got.contains(line), "{line}\n{got}");
    }
    let written = Choices {
        order: LoopOrder::Written,
        ..Choices::default()
    };
    let (got, _) = planned(&tx, text, &written);
    for line in ["index orders_user: user_id = 2", "index users_pkey: id = 2"] {
        assert!(got.contains(line), "{line}\n{got}");
    }
    // Nothing twice: carried in the first round and looked for again in the second.
    let text = "SELECT * FROM (SELECT user_id, count(*) AS n FROM orders GROUP BY user_id) t \
                JOIN (SELECT * FROM users) x ON t.user_id = x.id WHERE x.id = 2";
    let (got, fired) = check(&mut tx, text, 1);
    assert_eq!(fired[Rule::Carried as usize], 1, "{got}");
    assert_eq!(
        got.matches("index orders_user: user_id = 2").count(),
        1,
        "{got}"
    );
}

/// The mark (section 3, assumption 23): a block whose order reaches a value, of one table
/// with no sort key, reads in row id order: two a merge left so, under a grouping and a
/// `LIMIT`; and one that stays, held in a join under a grouping. The row shown is the
/// reference's at each factor, and without the merges too: a read by id gave the index's
/// order there before the heuristics plan's gate 1, whose decision 9 reads every id in
/// row id order (`docs/sql-heuristics-plan.md`).
#[test]
fn an_ordered_block_of_one_table_reads_in_row_id_order() {
    let (_c, _magoi, db) = setup_tables("sql_from_mark");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE r (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER, g INTEGER, \
         name TEXT)",
        "CREATE INDEX r_c ON r (c)",
        "CREATE INDEX r_b ON r (b)",
        "INSERT INTO r VALUES (1, 1, 9, 9, 1, 'late'), (2, 1, 1, 1, 1, 'early')",
    ] {
        run(&mut tx, text).unwrap();
    }
    let rows: Vec<String> = (3..=200)
        .map(|i| format!("({i}, {i}, {}, {}, {i}, 'n{i}')", 100 + i, 100 + i))
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO r VALUES {}", rows.join(", ")),
    )
    .unwrap();
    for (text, merges) in [
        (
            "SELECT g, name FROM (SELECT * FROM r WHERE c IN (1, 9)) s GROUP BY g",
            1,
        ),
        (
            "SELECT name FROM (SELECT * FROM r WHERE c IN (1, 9)) s LIMIT 1",
            1,
        ),
        (
            "SELECT u.g, s.y, s.one FROM r u LEFT JOIN (SELECT id, name AS y, 1 AS one FROM r \
             WHERE b IN (1, 9)) s ON s.id <= 2 WHERE u.id = 1 GROUP BY u.g",
            0,
        ),
    ] {
        let (got, _) = planned(&tx, text, &Choices::default());
        assert!(got.contains("ids: sorted"), "{text}\n{got}");
        let late = |rows: Result<Vec<String>, &'static str>| {
            rows.unwrap().iter().any(|r| r.contains("late"))
        };
        let (_, fired) = planned(&tx, text, &Choices::default());
        assert_eq!(fired[Rule::FromMerged as usize], merges, "{text}");
        for factor in [0, WALK_FACTOR, u64::MAX] {
            let rows = rows_by(&mut tx, text, &Choices::default(), factor);
            assert!(late(rows), "{text} at {factor}");
        }
        assert!(late(rows_by(&mut tx, text, &reference(), 0)), "{text}");
        let rows = rows_by(&mut tx, text, &unmerged(), 0);
        assert!(late(rows), "{text}: without the merges");
    }
}
