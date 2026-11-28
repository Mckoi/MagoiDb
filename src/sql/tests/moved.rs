//! The walk that moves a bound expression's positions (`docs/sql-planner-form-plan.md`,
//! section 9), which has no caller yet, held against what it stands for:
//!
//! 1. **Against the evaluator.** `model`'s random expressions over its table's row, each
//!    moved by a random order of the columns and evaluated on each row put in that order,
//!    give what they give unmoved: the same value, or the same error at the same span
//!    (`MOVED_SEED`, `MOVED_N`).
//! 2. **Against a capture's meaning.** A correlated scalar subquery of a random expression
//!    over its own row and the row around it, or the same inside a subquery between them,
//!    which captures the outer row's columns and gives them on as values it captured: its
//!    item moved to read the joined row, the outer row then its own, with each captured
//!    value given as the capture's own expression in the outer row, evaluated on the joined
//!    rows gives what the statement's runs give.
//!
//! And by hand: a capture of each kind, an alias's value walked, a subquery's own
//! positions left, a row subquery's columns sharing their plan.

use std::sync::Arc;

use super::model::{self, COLUMNS, E, Gen, write};
use super::support::{Sim, setup_tables, subquery_of};
use crate::model::tables::{Tx, Value};
use crate::sql::expr::eval::{Env, eval};
use crate::sql::expr::{Bound, Capture, RowForm};
use crate::sql::plan::block::{Block, Blocks};
use crate::sql::plan::{self, Node};
use crate::sql::{self, Error, Params};
use crate::test_support::Rng;

/// A value, or an evaluation error's `what` and span.
type Got = Result<Value, (&'static str, (usize, usize))>;

/// `bound` evaluated on `row`, with `outer` the captured values.
fn evaluated(tx: &Tx<Sim>, bound: &Bound, row: &[Value], outer: &[Value]) -> Got {
    let env = Env {
        outer,
        ..Env::plain(tx.db().collations())
    };
    match eval(bound, row, &env) {
        Ok(value) => Ok(value.into_owned()),
        Err(err) => match *err {
            Error::Evaluation { what, span } => Err((what, (span.start, span.end))),
            other => panic!("{other:?}"),
        },
    }
}

/// The first select item of `text`'s plan, bound.
fn item(tx: &Tx<Sim>, text: &str) -> Bound {
    let prepared = sql::prepare(text).unwrap_or_else(|err| panic!("{text}: {err}"));
    match sql::create_plan(tx, &prepared, &Params::new()) {
        Ok(plan) => match plan.0 {
            Node::Query { output, .. } => output.into_iter().next().unwrap().value,
            other => panic!("{other:?}"),
        },
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// The seed and the count of the random checks.
fn seed_and_count(default_n: usize) -> (u64, usize) {
    let seed = std::env::var("MOVED_SEED")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(20_261_127);
    let n = std::env::var("MOVED_N")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(default_n);
    (seed, n)
}

#[test]
fn moved_by_an_order_of_the_columns_against_the_evaluator() {
    let (_c, _magoi, db) = setup_tables("sql_moved_order");
    let (seed, n) = seed_and_count(2_000);
    let mut rng = Rng::new(seed);
    let rows = model::rows(&mut rng, 14);
    let mut tx = db.begin().unwrap();
    model::setup(&mut tx, &rows);
    let width = COLUMNS.len();
    let (mut moved_columns, mut failed) = (0, 0);
    for _ in 0..n {
        let mut g = Gen { rng: &mut rng };
        let ty = g.any_type();
        let mut x = g.of(ty, 4);
        let mut text = String::from("SELECT ");
        write(&mut x, &mut text);
        text.push_str(" FROM m");
        let bound = item(&tx, &text);
        // A random order: the column at `p` goes to `order[p]`.
        let mut order: Vec<usize> = (0..width).collect();
        for i in (1..width).rev() {
            order.swap(i, rng.below(i as u64 + 1) as usize);
        }
        let mut moved = bound.clone();
        moved.moved(&|p| order[p], None);
        moved_columns += usize::from(!bound.columns().is_empty());
        for row in &rows {
            let mut put = vec![Value::Null; width];
            for (p, value) in row.iter().enumerate() {
                put[order[p]] = value.clone();
            }
            let want = evaluated(&tx, &bound, row, &[]);
            failed += usize::from(want.is_err());
            assert_eq!(evaluated(&tx, &moved, &put, &[]), want, "{text}: {order:?}");
        }
    }
    eprintln!("moved: {n} expressions, {moved_columns} reading a column, {failed} errors");
    assert!(
        moved_columns > n / 2 && failed > 0,
        "{moved_columns}, {failed}"
    );
}

#[test]
fn moved_into_the_row_around_against_a_subquerys_runs() {
    let (_c, _magoi, db) = setup_tables("sql_moved_captures");
    let (seed, n) = seed_and_count(600);
    let mut rng = Rng::new(seed ^ 0x5eed);
    let rows = model::rows(&mut rng, 8);
    let mut tx = db.begin().unwrap();
    model::setup(&mut tx, &rows);
    let width = COLUMNS.len();
    let (mut correlated, mut through_outer, mut failed) = (0, 0, 0);
    for _ in 0..n {
        let mut g = Gen { rng: &mut rng };
        let ty = g.any_type();
        let mut x: E = g.of(ty, 3);
        // Each column of the outer row `o` or of the subquery's own `s`, by a coin.
        let outer: Vec<bool> = (0..width).map(|_| rng.one_in(2)).collect();
        x.qualify(&mut |c| match outer[c] {
            true => (format!("o.{}", COLUMNS[c].0), c),
            false => (format!("s.{}", COLUMNS[c].0), width + c),
        });
        let k = rng.below(rows.len() as u64) as usize;
        let mut written = String::new();
        write(&mut x, &mut written);
        let inner_text = format!("SELECT {written} FROM m AS s WHERE s.id = {k}");
        // One level, or two: the subquery inside one over a row of its own, `p`.
        let nested = rng.one_in(2);
        let j = rng.below(rows.len() as u64);
        let text = match nested {
            false => format!("SELECT ({inner_text}) FROM m AS o"),
            true => {
                format!("SELECT (SELECT ({inner_text}) FROM m AS p WHERE p.id = {j}) FROM m AS o")
            }
        };
        // Bound: the subquery's item, over its own row, reading captured values.
        let prepared = sql::prepare(&text).unwrap();
        let planned = plan::bound_of(&tx, &prepared).unwrap();
        let Blocks::One(block) = &planned.blocks else {
            panic!("one block");
        };
        let Bound::Scalar(sub) = &block.output[0].value else {
            panic!("{text}");
        };
        let Some(Blocks::One(level)) = &sub.bound else {
            panic!("{text}");
        };
        let column = |c: &Capture| match c {
            Capture::Column(p) => Bound::Column(*p),
            other => panic!("{text}: {other:?}"),
        };
        let first: Vec<Bound> = sub.captures.iter().map(column).collect();
        // Each captured value of the subquery whose item is moved, as an expression of the
        // outer row: two levels in, a value the subquery between captured, which is a column.
        let (inner, captures): (&Block, Vec<Bound>) = match nested {
            false => (level, first),
            true => {
                let Bound::Scalar(innermost) = &level.output[0].value else {
                    panic!("{text}");
                };
                let Some(Blocks::One(inner)) = &innermost.bound else {
                    panic!("{text}");
                };
                let captures: Vec<Bound> = (innermost.captures.iter())
                    .map(|c| match c {
                        Capture::Outer(i) => first[*i].clone(),
                        other => panic!("{text}: {other:?}"),
                    })
                    .collect();
                through_outer += usize::from(!captures.is_empty());
                (inner, captures)
            }
        };
        correlated += usize::from(!captures.is_empty());
        // Moved: its own columns after the outer row's, each captured value the column
        // it captures.
        let mut moved = inner.output[0].value.clone();
        moved.moved(&|p| width + p, Some(&captures));
        assert!(!moved.reads_outer(), "{text}: {moved:?}");
        let mut want: model::Rows = Ok(Vec::new());
        for row in &rows {
            let joined: Vec<Value> = row.iter().chain(&rows[k]).cloned().collect();
            match evaluated(&tx, &moved, &joined, &[]) {
                Ok(value) => want.as_mut().unwrap().push(vec![value]),
                Err(err) => {
                    want = Err(err);
                    break;
                }
            }
        }
        failed += usize::from(want.is_err());
        let got = match sql::execute(&mut tx, &prepared, &Params::new()) {
            Ok(result) => Ok(result.rows().to_vec()),
            Err(Error::Evaluation { what, span }) => Err((what, (span.start, span.end))),
            Err(err) => panic!("{text}: {err:?}"),
        };
        assert_eq!(got, want, "{text}");
    }
    eprintln!(
        "moved into the row around: {n} subqueries, {correlated} correlated, \
         {through_outer} through a value captured further out, {failed} errors"
    );
    assert!(
        correlated > n / 5 && through_outer > n / 20 && failed > 0,
        "{correlated}, {through_outer}, {failed}"
    );
}

#[test]
fn a_capture_of_each_kind() {
    let (_c, _magoi, db) = setup_tables("sql_moved_by_hand");
    let mut tx = db.begin().unwrap();
    model::setup(&mut tx, &[]);
    let block_of = |text: &str| {
        let prepared = sql::prepare(text).unwrap();
        let planned = plan::bound_of(&tx, &prepared).unwrap();
        let Blocks::One(block) = planned.blocks else {
            panic!("one block");
        };
        block
    };
    let shift = |p: usize| p + 100;
    // A column of the row around: moved; the subquery's own block left.
    let block = block_of("SELECT (SELECT s.i + o.r FROM m AS s WHERE s.id = o.id) FROM m AS o");
    let mut x = block.output[0].value.clone();
    let before = subquery_of(&x).bound.clone();
    assert_eq!(
        subquery_of(&x).captures,
        [Capture::Column(2), Capture::Column(0)]
    );
    x.moved(&shift, None);
    assert_eq!(
        subquery_of(&x).captures,
        [Capture::Column(102), Capture::Column(100)]
    );
    assert_eq!(subquery_of(&x).bound, before);
    // A value captured further out: given, made what the given expression is; not given,
    // left.
    let block = block_of(
        "SELECT (SELECT (SELECT p.i FROM m AS p WHERE p.id = o.i) FROM m AS s) FROM m AS o",
    );
    let mut x = block.output[0].value.clone();
    let Some(Blocks::One(middle)) = &subquery_of(&x).bound else {
        panic!("bound");
    };
    let inner = middle.output[0].value.clone();
    assert_eq!(subquery_of(&inner).captures, [Capture::Outer(0)]);
    for (given, capture) in [
        (Bound::Column(5), Capture::Column(5)),
        (Bound::Outer(3), Capture::Outer(3)),
        (
            Bound::Const(Value::Integer(7)),
            Capture::Alias(Bound::Const(Value::Integer(7))),
        ),
    ] {
        let mut moved = inner.clone();
        moved.moved(&shift, Some(std::slice::from_ref(&given)));
        assert_eq!(subquery_of(&moved).captures, [capture]);
    }
    let mut left = inner.clone();
    left.moved(&shift, None);
    assert_eq!(subquery_of(&left).captures, [Capture::Outer(0)]);
    // The middle one captures `o.i`, the outer row's column 1.
    assert_eq!(subquery_of(&x).captures, [Capture::Column(1)]);
    x.moved(&shift, None);
    assert_eq!(subquery_of(&x).captures, [Capture::Column(101)]);
    // A captured value among the operands, given: the expression given, not moved again.
    let mut outer = Bound::Outer(0);
    outer.moved(&shift, Some(&[Bound::Column(4)]));
    assert_eq!(outer, Bound::Column(4));
    // An alias's value in a capture: walked, its columns moved; the subquery's own
    // `WHERE`, over its own row, left.
    let block =
        block_of("SELECT i + r AS k FROM m WHERE EXISTS (SELECT 1 FROM m AS s WHERE s.id = k)");
    let mut k = block.output[0].value.clone();
    let mut exists = block.conjuncts[0].bound.clone();
    assert_eq!(subquery_of(&exists).captures, [Capture::Alias(k.clone())]);
    exists.moved(&shift, None);
    k.moved(&shift, None);
    assert_eq!(subquery_of(&exists).captures, [Capture::Alias(k)]);
    let Some(Blocks::One(own)) = &subquery_of(&exists).bound else {
        panic!("bound");
    };
    assert!(matches!(
        &own.conjuncts[0].bound,
        Bound::Compare { left, right, .. }
            if **left == Bound::Column(0) && **right == Bound::Outer(0)
    ));
}

#[test]
fn a_row_subquerys_columns_still_share_their_plan() {
    let (_c, _magoi, db) = setup_tables("sql_moved_rows");
    let mut tx = db.begin().unwrap();
    model::setup(&mut tx, &[]);
    let text = "SELECT (i, r) = (SELECT s.i, s.r FROM m AS s WHERE s.id = m.id) FROM m";
    let prepared = sql::prepare(text).unwrap();
    let planned = plan::bound_of(&tx, &prepared).unwrap();
    let Blocks::One(block) = planned.blocks else {
        panic!("one block");
    };
    let mut x = block.output[0].value.clone();
    x.moved(&|p| p + 10, None);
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
    assert_eq!(elements[0].subquery.captures, [Capture::Column(10)]);
    // The row `=` is the `AND` of its pairs.
    assert!(matches!(x, Bound::Logical { .. }));
}
