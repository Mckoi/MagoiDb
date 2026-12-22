//! The scan as the oracle (`docs/index-picking-plan.md`, sections 9 and 11): twin tables
//! of `model`'s columns, one with indexes and one with none, given the same rows, each
//! with the column `id` the results are compared by. Random `WHERE`s, conjuncts an
//! index can answer among others and random expressions of `model`'s generator, with
//! random outputs, run on both twins and through `model`'s reference evaluator, which
//! is written apart:
//!
//! Among the conjuncts, rows of an index's columns compared with rows of constants
//! (`docs/sql-row-values-plan.md`, section 7): row bounds, now and then of columns out of
//! the index's order, a NULL constant, a collation written or a constant of the other
//! number type.
//!
//! - **The scan gives what the reference gives**: the same rows, or the same error at
//!   the same span.
//! - **Where the scan runs, the index plan gives the same rows**, run with each value of
//!   `Ids` set in the plan the planner made, through `exec::run_with`: `Sorted` by id
//!   always (a factor of 0) and by a walk always (the largest), both in the scan's
//!   order; `InIndexOrder` in the index's order (the values of the index's columns by
//!   `reference_cmp`, then the row id), and `InReverseOrder` in its exact reverse;
//!   `Any` with a factor of 0 in the index's order,
//!   with the largest in the scan's, and with `WALK_FACTOR` in one of the two.
//! - **Where the scan fails, the index plan** fails with an error the reference gives
//!   for some row, or gives exactly the rows whose `WHERE` is TRUE, none of them a row
//!   whose outputs fail.
//! - **As chosen at the factor of the table's length, and with no section of the
//!   heuristics plan on** (`docs/sql-heuristics-plan.md`, section 13): the plan the
//!   planner made run as made under `Factor::Measured`, and the statement planned with
//!   `Tuning::NONE` run as made at a factor of 0, of `WALK_FACTOR` and of `u64::MAX`, each
//!   by the two rules above in the scan's order: a scan, or `Any`, which reads its ids in
//!   row id order at every factor.
//! - **A filter's conjuncts** (`docs/sql-filter-order-plan.md`, section 9): the scan and the
//!   index plan as made take them in the order written, as the reference does; the index
//!   plan with the default order (those that cannot fail first), and every plan of the
//!   checks below, are held to the rule above, which holds that plan's section 3 too.
//! - **A list of constants searched** (`docs/sql-in-list-plan.md`, section 4): one statement
//!   in two is planned and run with every such list searched, whatever its length.
//! - **The new reads forced** (the margin off: `docs/sql-new-reads-plan.md`, section 18):
//!   a read of several indexes and one past an index's first column, at factors of 0 and
//!   `u64::MAX` and a skip under a budget of one hop; and in a test of its own, statements
//!   drawn apart whose outputs and `WHERE` name one index's columns alone, read from the
//!   index alone at three factors: each by the two rules above in the scan's order.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ops::Bound as Edge;

use super::model::{self, COLUMNS, E, Failure, Gen, K, e, write};
use super::support::{ANALYSED_SEED, Facts, analysed, check_known, execute_written, written};
use super::support::{Sim, setup_tables};
use crate::model::tables::{Collations, Column, Index, Table, TableDef, Tx, Type, Value};
use crate::sql::exec::note::{self, Rule};
use crate::sql::exec::{self, Factor, WALK_FACTOR};
use crate::sql::expr::Bound;
use crate::sql::expr::like::{Pattern, stem};
use crate::sql::expr::list::VALUES_SEARCHED;
use crate::sql::plan::index::conjuncts;
use crate::sql::plan::{Access, Choices, Counts, Ids, NewReads, Node, Pick, Plan, Tuning};
use crate::sql::{self, Error, Params};
use crate::test_support::{Rng, reference_cmp};

/// The indexed twin's indexes: one to three columns, every type, both collations, both
/// forms of slots, unique and not.
pub(super) fn indexes() -> Vec<Index> {
    vec![
        Index::new("ix_id", &["id"]).unique(),
        Index::new("ix_i", &["i"]),
        Index::new("ix_r", &["r"]).without_prefix(),
        Index::new("ix_t", &["t"]).with_prefix(),
        Index::new("ix_n_i", &["n", "i"]),
        Index::new("ix_b", &["b"]).with_prefix(),
        Index::new("ix_o_t", &["o", "t"]),
        Index::new("ix_i_r_n", &["i", "r", "n"]).without_prefix(),
    ]
}

/// The twins, `ix` with the indexes and `sc` with none, each given `rows`. Their
/// names are of one length, so that a query's spans are the same on both.
pub(super) fn twins(tx: &mut Tx<Sim>, rows: &[Vec<Value>]) -> (Table, Table) {
    let columns: Vec<Column> = COLUMNS
        .iter()
        .map(|(name, ty, collation)| match collation {
            Some(c) => Column::new(*name, *ty).collate(*c),
            None => Column::new(*name, *ty),
        })
        .collect();
    let mut make = |name: &str, indexes: &[Index]| {
        tx.create_table(&TableDef {
            name,
            columns: &columns,
            indexes,
        })
        .unwrap()
    };
    let indexed = make("ix", &indexes());
    let scanned = make("sc", &[]);
    for row in rows {
        tx.insert(&indexed, row).unwrap();
        tx.insert(&scanned, row).unwrap();
    }
    // Row id order is `id` order, so that the test can sort by row id through `id`.
    let ids: Vec<Value> = tx
        .rows(&indexed, 0)
        .unwrap()
        .map(|r| r.unwrap().1[0].clone())
        .collect();
    let want: Vec<Value> = rows.iter().map(|r| r[0].clone()).collect();
    assert_eq!(ids, want);
    (indexed, scanned)
}

/// A conjunct on column `c` that an index may answer, or one of the forms that it
/// cannot: a comparison with a constant on either side, `IS NULL`, `IS NOT NULL`,
/// `BETWEEN`, `IN` (NULLs among their constants), a NULL constant, `<>`, `NOT`, `NOT
/// BETWEEN`, `NOT IN`, and on TEXT a written collation and a `LIKE` with a random stem
/// (`docs/sql-functions-plan.md`, section 10). A number column's constants are of the
/// other number type now and then.
pub(super) fn conjunct(g: &mut Gen, c: usize) -> E {
    let ty = COLUMNS[c].1;
    let mut column = e(K::Col(c));
    if ty == Type::Text && g.rng.one_in(4) {
        column = e(K::Collate(Box::new(column), g.pick(&["binary", "nocase"])));
    }
    if ty == Type::Text && g.rng.one_in(3) {
        return like_conjunct(g, column);
    }
    // A number column is compared with the other number type one time in three.
    let of = |g: &mut Gen| match ty {
        Type::Integer if g.rng.one_in(3) => Type::Real,
        Type::Real if g.rng.one_in(3) => Type::Integer,
        ty => ty,
    };
    let k = of(g);
    let constant = e(K::Lit(g.literal(k)));
    let op = g.pick(&["=", "<", "<=", ">", ">="]);
    let compared = |a: E, b: E, op| e(K::Cmp(op, Box::new(a), Box::new(b)));
    let literal = |g: &mut Gen| {
        if g.rng.one_in(8) {
            e(K::Lit(Value::Null))
        } else {
            let k = of(g);
            e(K::Lit(g.literal(k)))
        }
    };
    match g.rng.below(16) {
        0..=4 => compared(column, constant, op),
        5 | 6 => compared(constant, column, op),
        7 => e(K::IsNull(Box::new(column), false)),
        8 => e(K::IsNull(Box::new(column), true)),
        9 => compared(column, e(K::Lit(Value::Null)), op),
        10 => compared(column, constant, "<>"),
        11 => e(K::Not(Box::new(compared(column, constant, "=")))),
        12 | 13 => {
            let high = literal(g);
            let negated = g.rng.one_in(4);
            e(K::Between(
                Box::new(column),
                Box::new(constant),
                Box::new(high),
                negated,
            ))
        }
        _ => {
            let n = g.rng.below(5);
            let list = (0..n).map(|_| literal(g)).collect();
            let negated = g.rng.one_in(4);
            e(K::In(Box::new(column), list, negated))
        }
    }
}

/// A `LIKE` of `column` with a constant pattern: a stem of the rows' text and a
/// wildcard after it now and then, or no stem; an escape now and then; `NOT LIKE` too.
fn like_conjunct(g: &mut Gen, column: E) -> E {
    let stems = [
        "a", "A", "ab", "aB", "1", "-", "x'", "é", "t", "TRUE", "", "a!", "%",
    ];
    let stem = g.pick(&stems);
    let (stem, escape) = if stem.contains(['!', '%']) {
        (stem.replace('!', "!!").replace('%', "!%"), true)
    } else {
        (stem.to_string(), g.rng.one_in(6))
    };
    let tail = g.pick(&["%", "%", "", "_", "_%", "%b", "%_"]);
    let pattern = e(K::Lit(Value::text(format!("{stem}{tail}"))));
    let escape = escape.then(|| Box::new(e(K::Lit(Value::text("!")))));
    let negated = g.rng.one_in(6);
    e(K::Like(
        Box::new(column),
        Box::new(pattern),
        escape,
        negated,
    ))
}

/// Whether `plan` reads a `LIKE`'s stem: one of its ranges runs from the stem of a
/// `LIKE` of a column its filter keeps, included, to the stem's end in the `LIKE`'s
/// collation, not included, as the last column of the range's keys.
fn reads_a_stem(plan: &Plan, collations: &Collations) -> bool {
    let Node::Query {
        access: Access::Index { ranges, .. },
        filter: Some(filter),
        ..
    } = &plan.0
    else {
        return false;
    };
    let stems: Vec<(String, String)> = conjuncts(filter.clone())
        .iter()
        .filter_map(|c| match c {
            Bound::Like {
                value,
                pattern,
                negated: false,
                collation,
                ..
            } if matches!(**value, Bound::Column(_)) => match &**pattern {
                Pattern::Read(parts) => Some((stem(parts), collation.clone())),
                Pattern::Operands { .. } => None,
            },
            _ => None,
        })
        .filter(|(stem, _)| !stem.is_empty())
        .collect();
    ranges.iter().any(|range| {
        stems.iter().any(|(stem, collation)| {
            let Some(Some(end)) = collations.stem_end(collation, stem) else {
                return false;
            };
            let from = matches!(&range.from, Edge::Included(k) if k.last() == Some(&Value::text(stem.as_str())));
            let to = matches!(&range.to, Edge::Excluded(k) if k.last() == Some(&Value::text(end.as_str())));
            from && to
        })
    })
}

/// A row of the columns `focus`, an index's, compared with a row of constants
/// (`docs/sql-row-values-plan.md`, section 7): its first two columns or more, in the
/// index's order but one time in six, or, one time in four, two or three of the table's
/// columns drawn as they come (a column twice among them now and then); a constant of the column's type, of the other number
/// type one time in four, NULL one time in eight; a collation written on a TEXT column one
/// time in six; the constants on the left one time in four; mostly by `<`, `<=`, `>` and
/// `>=`; or, one time in three, `IN` a list of up to three rows of such constants.
pub(super) fn row_conjunct(g: &mut Gen, focus: &[usize]) -> E {
    let mut columns: Vec<usize> =
        focus[..2 + g.rng.below(focus.len() as u64 - 1) as usize].to_vec();
    if g.rng.one_in(6) {
        columns.reverse();
    }
    if g.rng.one_in(4) {
        let n = 2 + g.rng.below(2) as usize;
        columns = (0..n)
            .map(|_| g.rng.below(COLUMNS.len() as u64) as usize)
            .collect();
    }
    let mut row = Vec::with_capacity(columns.len());
    for &c in &columns {
        let mut column = e(K::Col(c));
        if COLUMNS[c].1 == Type::Text && g.rng.one_in(6) {
            column = e(K::Collate(Box::new(column), g.pick(&["binary", "nocase"])));
        }
        row.push(column);
    }
    let constants = |g: &mut Gen| -> Vec<E> {
        (columns.iter())
            .map(|&c| {
                let k = match COLUMNS[c].1 {
                    Type::Integer if g.rng.one_in(4) => Type::Real,
                    Type::Real if g.rng.one_in(4) => Type::Integer,
                    ty => ty,
                };
                if g.rng.one_in(8) {
                    e(K::Lit(Value::Null))
                } else {
                    e(K::Lit(g.literal(k)))
                }
            })
            .collect()
    };
    // Row points one time in three: a list of rows of constants.
    if g.rng.one_in(3) {
        let n = g.rng.below(4);
        let list = (0..n).map(|_| constants(g)).collect();
        return e(K::RowIn(row, list, g.rng.one_in(6)));
    }
    let constants = constants(g);
    let op = g.pick(&["<", "<=", ">", ">=", "<", "<=", ">", ">=", "=", "<>"]);
    if g.rng.one_in(4) {
        return e(K::RowCmp(op, constants, row));
    }
    e(K::RowCmp(op, row, constants))
}

/// A random `WHERE`: one to four conjuncts, most on the columns of one index, and now
/// and then a random BOOLEAN of `model`'s generator.
pub(super) fn random_where(g: &mut Gen, indexes: &[Index]) -> E {
    let index = &indexes[g.rng.below(indexes.len() as u64) as usize];
    let focus: Vec<usize> = index
        .columns()
        .iter()
        .map(|name| COLUMNS.iter().position(|c| c.0 == name).unwrap())
        .collect();
    let n = 1 + g.rng.below(4);
    let mut list: Vec<E> = (0..n)
        .map(|_| {
            // One in five a random BOOLEAN of `model`'s generator, which may fail.
            if g.rng.one_in(5) {
                return g.of(Type::Boolean, 3);
            }
            // A row of the index's columns, where it has two or more, one in five.
            if focus.len() > 1 && g.rng.one_in(5) {
                return row_conjunct(g, &focus);
            }
            let c = if g.rng.one_in(4) {
                g.rng.below(COLUMNS.len() as u64) as usize
            } else {
                g.pick(&focus)
            };
            conjunct(g, c)
        })
        .collect();
    if list.len() == 1 {
        list.pop().unwrap()
    } else {
        e(K::Logic(true, list))
    }
}

/// `filter` with, one time in four, a conjunct more: the column `o` bare, under `NOT`, or
/// under `IS [NOT] TRUE` or `FALSE` (`docs/sql-conditions-plan.md`, section 7), first or
/// last. This oracle's alone, so that the oracles that share [`random_where`] draw as
/// they did.
fn with_a_boolean(g: &mut Gen, filter: E) -> E {
    if !g.rng.one_in(4) {
        return filter;
    }
    let column = e(K::Col(COLUMNS.iter().position(|c| c.0 == "o").unwrap()));
    let form = match g.rng.below(4) {
        0 => column,
        1 => e(K::Not(Box::new(column))),
        _ => e(K::IsBool(
            Box::new(column),
            g.rng.one_in(2),
            g.rng.one_in(2),
        )),
    };
    let mut list = match filter.kind() {
        K::Logic(true, list) => list.clone(),
        _ => vec![filter],
    };
    if g.rng.one_in(2) {
        list.insert(0, form);
    } else {
        list.push(form);
    }
    e(K::Logic(true, list))
}

/// An `OR` the rewrite takes (`docs/sql-conditions-plan.md`, section 5), on the column
/// `c`, its other arms' conjuncts on `other`: two to four points of `c` (`c = k`, `k = c`,
/// `c IN (...)`, a NULL among the constants now and then), one time in five with an arm
/// on `other` that keeps it whole; arms with a common factor, `(f AND x) OR (f AND y)`,
/// `f` a conjunct on `c` or one time in three a random BOOLEAN of `model`'s generator,
/// which may fail, first in both arms or one time in three second in the first; or `f
/// OR (f AND x)`, an arm left with nothing.
pub(super) fn or_conjunct(g: &mut Gen, c: usize, other: usize) -> E {
    let point = |g: &mut Gen| {
        let ty = COLUMNS[c].1;
        let k = |g: &mut Gen| {
            if g.rng.one_in(8) {
                e(K::Lit(Value::Null))
            } else {
                e(K::Lit(g.literal(ty)))
            }
        };
        let column = e(K::Col(c));
        match g.rng.below(4) {
            0 => e(K::Cmp("=", Box::new(k(g)), Box::new(column))),
            1 => {
                let list = (0..1 + g.rng.below(3)).map(|_| k(g)).collect();
                e(K::In(Box::new(column), list, false))
            }
            _ => e(K::Cmp("=", Box::new(column), Box::new(k(g)))),
        }
    };
    match g.rng.below(4) {
        0 | 1 => {
            let mut arms: Vec<E> = (0..2 + g.rng.below(3)).map(|_| point(g)).collect();
            if g.rng.one_in(5) {
                let at = g.rng.below(arms.len() as u64) as usize;
                arms.insert(at, conjunct(g, other));
            }
            e(K::Logic(false, arms))
        }
        2 => {
            let f = if g.rng.one_in(3) {
                g.of(Type::Boolean, 2)
            } else {
                conjunct(g, c)
            };
            let (x, y) = (conjunct(g, other), conjunct(g, other));
            let first = if g.rng.one_in(3) {
                vec![x, f.clone()]
            } else {
                vec![f.clone(), x]
            };
            e(K::Logic(
                false,
                vec![e(K::Logic(true, first)), e(K::Logic(true, vec![f, y]))],
            ))
        }
        _ => {
            let f = conjunct(g, c);
            let x = conjunct(g, other);
            e(K::Logic(
                false,
                vec![f.clone(), e(K::Logic(true, vec![f, x]))],
            ))
        }
    }
}

/// A column equal to a column (`docs/sql-conditions-plan.md`, section 8): `id` and `i`,
/// either way round; `t` and `n` with a collation written, binary or `nocase`, so that a
/// condition in the other carries nothing; or now and then `i` and `r`, an INTEGER and a
/// REAL, which is no equality there. Gives the conjunct and the two columns.
pub(super) fn equality(g: &mut Gen) -> (E, [usize; 2]) {
    let at = |name: &str| COLUMNS.iter().position(|c| c.0 == name).unwrap();
    let (a, b) = match g.rng.below(5) {
        0 | 1 => (at("id"), at("i")),
        2 | 3 => (at("t"), at("n")),
        _ => (at("i"), at("r")),
    };
    let (a, b) = if g.rng.one_in(2) { (a, b) } else { (b, a) };
    let mut right = e(K::Col(b));
    if COLUMNS[a].1 == Type::Text {
        right = e(K::Collate(Box::new(right), g.pick(&["binary", "nocase"])));
    }
    (
        e(K::Cmp("=", Box::new(e(K::Col(a))), Box::new(right))),
        [a, b],
    )
}

/// `filter` with, one time in four, an [`equality`] more and, but one time in four, a
/// conjunct on one of its columns, each first or last: the shape a condition is inferred
/// from.
pub(super) fn with_an_equality(g: &mut Gen, filter: E) -> E {
    if !g.rng.one_in(4) {
        return filter;
    }
    let (equal, columns) = equality(g);
    let mut list = match filter.kind() {
        K::Logic(true, list) => list.clone(),
        _ => vec![filter],
    };
    let mut forms = vec![equal];
    if !g.rng.one_in(4) {
        let c = g.pick(&columns);
        forms.push(conjunct(g, c));
    }
    for form in forms {
        if g.rng.one_in(2) {
            list.insert(0, form);
        } else {
            list.push(form);
        }
    }
    e(K::Logic(true, list))
}

/// `filter` with, one time in four, an [`or_conjunct`] more, on the first column of one
/// of `indexes` and a column drawn as it comes, first or last.
pub(super) fn with_an_or(g: &mut Gen, filter: E, indexes: &[Index]) -> E {
    if !g.rng.one_in(4) {
        return filter;
    }
    let index = &indexes[g.rng.below(indexes.len() as u64) as usize];
    let c = COLUMNS
        .iter()
        .position(|col| col.0 == index.columns()[0])
        .unwrap();
    let other = g.rng.below(COLUMNS.len() as u64) as usize;
    let form = or_conjunct(g, c, other);
    let mut list = match filter.kind() {
        K::Logic(true, list) => list.clone(),
        _ => vec![filter],
    };
    if g.rng.one_in(2) {
        list.insert(0, form);
    } else {
        list.push(form);
    }
    e(K::Logic(true, list))
}

/// What the reference gives for one row of `SELECT id, outputs ... WHERE filter`.
#[derive(Debug, Clone, PartialEq)]
enum Outcome {
    Skipped,
    Kept(Vec<Value>),
    /// The `WHERE` or an output fails.
    Fails(Failure),
}

fn outcome(row: &[Value], filter: &E, outputs: &[E]) -> Outcome {
    // The filter's conjuncts in turn, as the layer tests a filter (`model::keeps`).
    match model::keeps(&model::filter_conjuncts(filter), row) {
        Err(f) => Outcome::Fails(f),
        Ok(false) => Outcome::Skipped,
        Ok(true) => {
            let mut made = vec![row[0].clone()];
            for o in outputs {
                match model::eval(o, row) {
                    Ok(v) => made.push(v),
                    Err(f) => return Outcome::Fails(f),
                }
            }
            Outcome::Kept(made)
        }
    }
}

/// The rows of a plan run, or its evaluation error's `what` and span.
fn result(run: Result<sql::ResultSet, Error>, text: &str) -> model::Rows {
    match run {
        Ok(result) => Ok(result.rows().to_vec()),
        Err(Error::Evaluation { what, span }) => Err((what, (span.start, span.end))),
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// The access of a plan.
fn access_of(plan: &Plan) -> &Access {
    match &plan.0 {
        Node::Query { access, .. } => access,
        other => panic!("not a query: {other:?}"),
    }
}

/// `kept` in the order of `index`: its columns' values, then the row id, which is the
/// order of `id` here.
fn in_index_order(kept: &mut [Vec<Value>], index: &Index, rows: &BTreeMap<i64, Vec<Value>>) {
    let positions: Vec<usize> = index
        .columns()
        .iter()
        .map(|name| COLUMNS.iter().position(|c| c.0 == name).unwrap())
        .collect();
    let id = |row: &[Value]| match row[0] {
        Value::Integer(i) => i,
        _ => unreachable!(),
    };
    kept.sort_by(|a, b| {
        let (ra, rb) = (&rows[&id(a)], &rows[&id(b)]);
        for &p in &positions {
            let o = reference_cmp(COLUMNS[p].2 == Some("nocase"), &ra[p], &rb[p]);
            if o != Ordering::Equal {
                return o;
            }
        }
        id(a).cmp(&id(b))
    });
}

/// A read of a plan: the ids it asks for, the factor, and the orders its rows may come
/// in.
type Read<'a> = (Ids, u64, &'a [&'a Vec<Vec<Value>>]);

/// What the checks saw.
#[derive(Debug, Default)]
struct Seen {
    /// Read through several indexes (`docs/sql-new-reads-plan.md`, section 11).
    merged: usize,
    /// Read past an index's first column (section 12).
    skipped: usize,
    by_index: BTreeMap<String, usize>,
    scans: usize,
    scan_failed: usize,
    index_failed_too: usize,
    scan_failed_index_ran: usize,
    several_ranges: usize,
    no_ranges: usize,
    index_ran: usize,
    rows: usize,
    /// Plans that read a `LIKE`'s stem: a range from the stem of a `LIKE` the filter
    /// keeps, included, to that stem's end, not included.
    like_through_an_index: usize,
    /// Plans through an index of a `WHERE` that holds a comparison or an `IN` of rows, and of those
    /// the ones whose filter keeps none.
    rows_through_an_index: usize,
    rows_left_the_filter: usize,
    /// Plans through an index whose first range starts at a BOOLEAN value, of a `WHERE`
    /// that holds `o` bare, under `NOT` or under `IS` (`docs/sql-conditions-plan.md`,
    /// section 7), and of those the ones whose filter keeps no such form.
    booleans_through_an_index: usize,
    booleans_left_the_filter: usize,
    /// The index plans each rule of `docs/sql-conditions-plan.md` fired on, in the order
    /// of `exec::note::Rule`.
    fired: [usize; crate::sql::exec::note::RULES],
    /// Statements planned under `Counts::Always` that counted a range; those whose second
    /// candidate's plan differed from the first's; and their plans run against the scan
    /// (`docs/sql-counts-plan.md`, section 12).
    counted: usize,
    two_candidates: usize,
    picks_ran: usize,
    /// Statements planned again after `ANALYZE` (`docs/sql-statistics-plan.md`, section
    /// 12), and those whose plan read a table's rows from its statistics.
    analysed_ran: usize,
    analysed_met: usize,
    /// Runs of a statement planned with no section of `docs/sql-heuristics-plan.md` on, and
    /// of a plan as chosen at the factor of the table's length (its section 13).
    untuned: usize,
    measured: usize,
    /// Read through several indexes, and past an index's first column, with the new reads
    /// forced (the margin off: `docs/sql-new-reads-plan.md`, section 18).
    forced_merged: usize,
    forced_skipped: usize,
}

/// The plan of `prepared` under `Counts::Always`, its read picked by `pick` (by cost, every
/// range counted; a candidate named, nothing counted), its ids in row id order: whatever
/// index it reads, its rows come as the scan's.
fn picked_by(tx: &Tx<Sim>, prepared: &sql::Prepared, pick: Pick) -> Plan {
    let choices = Choices {
        counts: Some(Counts::Always),
        pick: Some(pick),
        ..Choices::default()
    };
    let mut plan = sql::create_plan_with(tx, prepared, &Params::new(), &choices).unwrap();
    super::support::check_text(&plan);
    if let Node::Query {
        access: Access::Index { ids, .. },
        ..
    } = &mut plan.0
    {
        *ids = Ids::Sorted;
    }
    plan
}

#[test]
fn an_index_plan_gives_what_the_scan_gives() {
    let mut facts = Facts::default();
    let (_c, _magoi, db) = setup_tables("sql_oracle");
    let mut rng = Rng::new(401);
    let rows = model::rows(&mut rng, 40);
    let mut tx = db.begin().unwrap();
    twins(&mut tx, &rows);
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let mut with_statistics = analysed(&db);
    let mut share = Rng::new(ANALYSED_SEED);
    let by_id: BTreeMap<i64, Vec<Value>> = rows
        .iter()
        .map(|r| match r[0] {
            Value::Integer(i) => (i, r.clone()),
            _ => unreachable!(),
        })
        .collect();
    let indexes = indexes();
    let untuned = Choices {
        tuning: Some(Tuning::NONE),
        ..Choices::default()
    };
    let forced = forced();
    let mut seen = Seen::default();
    let half = model::SearchHalf::start();
    let searched = VALUES_SEARCHED.get();
    for statement in 0..1_000 {
        half.statement(statement);
        let mut g = Gen { rng: &mut rng };
        let filter = random_where(&mut g, &indexes);
        let filter = with_a_boolean(&mut g, filter);
        let filter = with_an_or(&mut g, filter, &indexes);
        let mut filter = with_an_equality(&mut g, filter);
        let n = g.rng.below(3);
        let mut outputs: Vec<E> = (0..n)
            .map(|_| {
                let ty = g.any_type();
                g.of(ty, 2)
            })
            .collect();
        let mut text = String::from("SELECT id");
        for o in outputs.iter_mut() {
            text.push_str(", ");
            write(o, &mut text);
        }
        let from = text.len();
        text.push_str(" FROM sc WHERE ");
        write(&mut filter, &mut text);
        let on_index = format!("{} FROM ix{}", &text[..from], &text[from + 8..]);
        // The scan, against the reference.
        let prepared = sql::prepare(&text).unwrap();
        let scan = result(execute_written(&mut tx, &prepared, &Params::new()), &text);
        assert_eq!(scan, model::reference(&rows, &filter, &outputs), "{text}");
        if let Ok(rows) = &scan {
            check_known(&tx, &text, rows, true, &mut facts);
        }
        // The index plan, against the scan.
        let prepared = sql::prepare(&on_index).unwrap();
        note::rules();
        let as_written = written(&Choices::default());
        let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &as_written).unwrap();
        for (seen, fired) in seen.fired.iter_mut().zip(note::rules()) {
            *seen += usize::from(fired > 0);
        }
        super::support::check_text(&plan);
        let outcomes: Vec<Outcome> = rows.iter().map(|r| outcome(r, &filter, &outputs)).collect();
        let in_scan_order: Vec<Vec<Value>> = outcomes
            .iter()
            .filter_map(|o| match o {
                Outcome::Kept(row) => Some(row.clone()),
                _ => None,
            })
            .collect();
        // A row whose `WHERE` is TRUE and whose outputs fail.
        let outputs_fail = rows.iter().zip(&outcomes).any(|(row, o)| {
            matches!(o, Outcome::Fails(_))
                && model::keeps(&model::filter_conjuncts(&filter), row).unwrap_or(false)
        });
        // Section 9's rule, for rows given in the order `kept` is in.
        let fits = |got: &model::Rows, kept: &Vec<Vec<Value>>| match (&scan, got) {
            (Ok(_), Ok(rows)) => rows == kept,
            (Ok(_), Err(_)) => false,
            (Err(_), Err(f)) => outcomes.contains(&Outcome::Fails(*f)),
            (Err(_), Ok(rows)) => rows == kept && !outputs_fail,
        };
        // As chosen at the factor of the table's length, and with no section of
        // `docs/sql-heuristics-plan.md` on at three factors (its section 13), each plan as
        // made, against the scan by section 9's rule: a scan, or `Any`, in row id order. And
        // the plan as chosen with a filter's conjuncts that cannot fail first.
        let none = sql::create_plan_with(&tx, &prepared, &Params::new(), &untuned).unwrap();
        super::support::check_text(&none);
        let ordered = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
        super::support::check_text(&ordered);
        for (made, tuning, factor) in [
            (&plan, None, Factor::Measured),
            (&ordered, None, Factor::Measured),
            (&none, Some(Tuning::NONE), Factor::Fixed(0)),
            (&none, Some(Tuning::NONE), Factor::Fixed(WALK_FACTOR)),
            (&none, Some(Tuning::NONE), Factor::Fixed(u64::MAX)),
        ] {
            let made = Plan(made.0.clone(), crate::sql::plan::Explain::No);
            let got = result(exec::run_with(&mut tx, made, factor), &on_index);
            assert!(
                fits(&got, &in_scan_order),
                "{on_index}, {tuning:?} at {factor:?}: {got:?}"
            );
            seen.untuned += usize::from(tuning.is_some());
            seen.measured += usize::from(factor == Factor::Measured);
        }
        // The new reads forced (the margin off: `docs/sql-new-reads-plan.md`, section 18): a
        // read of several indexes, or of one past its first column, in row id order by id and
        // by a walk, and a skip under a budget of one hop, against the scan by section 9's
        // rule (it may read no row whose `WHERE` fails).
        let made = sql::create_plan_with(&tx, &prepared, &Params::new(), &forced).unwrap();
        super::support::check_text(&made);
        if let Access::Merged(_) | Access::Skipped(_) = access_of(&made) {
            let skip = matches!(access_of(&made), Access::Skipped(_));
            seen.forced_merged += usize::from(!skip);
            seen.forced_skipped += usize::from(skip);
            for (factor, one_hop) in [(0, false), (u64::MAX, false), (0, skip)] {
                let plan = Plan(made.0.clone(), crate::sql::plan::Explain::No);
                let was = exec::order::budget::set(one_hop);
                let got = result(exec::run_with(&mut tx, plan, factor), &on_index);
                exec::order::budget::set(was);
                assert!(
                    fits(&got, &in_scan_order),
                    "{on_index}, forced: at {factor}, one hop {one_hop}: {got:?}"
                );
            }
        }
        let index = match access_of(&plan) {
            Access::Scan => None,
            Access::Index { index, ranges, .. } => {
                match ranges.len() {
                    0 => seen.no_ranges += 1,
                    1 => {}
                    _ => seen.several_ranges += 1,
                }
                Some(
                    indexes
                        .iter()
                        .find(|ix| ix.name() == index)
                        .unwrap()
                        .clone(),
                )
            }
            Access::Made { .. } => unreachable!("a WHERE of constants is no made read"),
            // Several indexes' ids, or one's past its first column, in row id order by id
            // and by a walk: the scan's rows; and a skip under a budget of one hop.
            Access::Merged(_) | Access::Skipped(_) => {
                let skip = matches!(access_of(&plan), Access::Skipped(_));
                seen.merged += usize::from(!skip);
                seen.skipped += usize::from(skip);
                for (factor, one_hop) in [(0, false), (u64::MAX, false), (0, skip)] {
                    let plan = Plan(plan.0.clone(), crate::sql::plan::Explain::No);
                    let was = exec::order::budget::set(one_hop);
                    let got = result(exec::run_with(&mut tx, plan, factor), &on_index);
                    exec::order::budget::set(was);
                    assert_eq!(got, scan, "{on_index}: at {factor}, one hop {one_hop}");
                }
                continue;
            }
        };
        let Some(index) = index else {
            seen.scans += 1;
            let got = result(exec::run(&mut tx, plan), &on_index);
            assert_eq!(got, scan, "{on_index}");
            continue;
        };
        *seen.by_index.entry(index.name().to_string()).or_default() += 1;
        if reads_a_stem(&plan, tx.db().collations()) {
            seen.like_through_an_index += 1;
        }
        let mut holds_a_row = false;
        filter.visit(&mut |k| holds_a_row |= matches!(k, K::RowCmp(..) | K::RowIn(..)));
        if holds_a_row {
            seen.rows_through_an_index += 1;
            let shown = format!("{:?}", plan.0);
            if !shown.contains("Row(Compare") && !shown.contains("Row(In {") {
                seen.rows_left_the_filter += 1;
            }
        }
        if let Some(left) = boolean_read(&plan, &filter) {
            seen.booleans_through_an_index += 1;
            seen.booleans_left_the_filter += usize::from(left);
        }
        let mut in_order = in_scan_order.clone();
        in_index_order(&mut in_order, &index, &by_id);
        let mut in_reverse = in_order.clone();
        in_reverse.reverse();
        let (scan_order, index_order) = (&in_scan_order, &in_order);
        let reverse_order = &in_reverse;
        let reads: [Read<'_>; 7] = [
            (Ids::Sorted, 0, &[scan_order]),
            (Ids::Sorted, u64::MAX, &[scan_order]),
            (Ids::InIndexOrder, WALK_FACTOR, &[index_order]),
            (Ids::InReverseOrder, WALK_FACTOR, &[reverse_order]),
            // `Any` in row id order by id as well (`docs/sql-heuristics-plan.md`, gate 1's
            // decision 9).
            (Ids::Any, 0, &[scan_order]),
            (Ids::Any, u64::MAX, &[scan_order]),
            (Ids::Any, WALK_FACTOR, &[scan_order]),
        ];
        for (ids, factor, orders) in reads {
            let mut plan = Plan(plan.0.clone(), crate::sql::plan::Explain::No);
            match &mut plan.0 {
                Node::Query {
                    access: Access::Index { ids: made, .. },
                    ..
                } => {
                    assert_eq!(*made, Ids::Any, "{on_index}");
                    *made = ids;
                }
                other => panic!("{other:?}"),
            }
            let got = result(exec::run_with(&mut tx, plan, factor), &on_index);
            assert!(
                orders.iter().any(|kept| fits(&got, kept)),
                "{on_index}, {ids:?} with {factor}: {got:?}"
            );
            if (ids, factor) == (Ids::Any, WALK_FACTOR) {
                match &got {
                    Ok(r) => {
                        seen.index_ran += 1;
                        seen.rows += r.len();
                        if scan.is_err() {
                            seen.scan_failed_index_ran += 1;
                        }
                    }
                    Err(_) => seen.index_failed_too += 1,
                }
                if scan.is_err() {
                    seen.scan_failed += 1;
                }
            }
        }
        // Every other statement under `Counts::Always`, its read by cost (every range
        // counted) and as each of its first four candidates (nothing counted), in row id
        // order, against the scan by section 9's rule.
        if seen.by_index.values().sum::<usize>() % 2 == 0 {
            note::counts();
            let mut plans = Vec::new();
            for pick in [
                Pick::Chosen,
                Pick::Nth(0),
                Pick::Nth(1),
                Pick::Nth(2),
                Pick::Nth(3),
            ] {
                let plan = picked_by(&tx, &prepared, pick);
                plans.push(format!("{:?}", plan.0));
                let got = result(exec::run_with(&mut tx, plan, 0), &on_index);
                assert!(fits(&got, scan_order), "{on_index}, {pick:?}: {got:?}");
                seen.picks_ran += 1;
            }
            seen.counted += usize::from(note::counts() > 0);
            seen.two_candidates += usize::from(plans[1] != plans[2]);
        }
        // A share planned again after `ANALYZE`, as chosen, in row id order, against the
        // scan by section 9's rule.
        if share.one_in(3) {
            note::analysed_reads();
            let atx = &mut with_statistics;
            let mut plan = sql::create_plan(atx, &prepared, &Params::new()).unwrap();
            super::support::check_text(&plan);
            if let Node::Query {
                access: Access::Index { ids, .. },
                ..
            } = &mut plan.0
            {
                *ids = Ids::Sorted;
            }
            let got = result(exec::run_with(atx, plan, 0), &on_index);
            assert!(fits(&got, scan_order), "{on_index}, analysed: {got:?}");
            seen.analysed_ran += 1;
            seen.analysed_met += usize::from(note::analysed_reads() > 0);
        }
    }
    let searched = VALUES_SEARCHED.get() - searched;
    eprintln!("oracle: {searched} values searched for in a sorted list");
    assert!(searched > 1_000, "searched {searched}");
    eprintln!("oracle: {seen:?}");
    assert!(seen.by_index.len() == indexes.len(), "{seen:?}");
    assert!(seen.by_index.values().all(|&n| n > 3), "{seen:?}");
    assert!(
        seen.scans > 50 && seen.index_ran > 300 && seen.rows > 1_000,
        "{seen:?}"
    );
    assert!(seen.several_ranges > 30 && seen.no_ranges > 10, "{seen:?}");
    assert!(seen.scan_failed_index_ran > 10, "{seen:?}");
    assert!(
        seen.scan_failed > 10 && seen.index_failed_too > 5,
        "{seen:?}"
    );
    assert!(seen.like_through_an_index > 30, "{seen:?}");
    assert!(
        seen.rows_through_an_index > 30 && seen.rows_left_the_filter > 10,
        "{seen:?}"
    );
    assert!(
        seen.booleans_through_an_index > 100 && seen.booleans_left_the_filter > 100,
        "{seen:?}"
    );
    assert!(seen.fired[Rule::Met as usize] > 100, "{seen:?}");
    assert!(
        seen.fired[Rule::Factor as usize] > 50 && seen.fired[Rule::In as usize] > 50,
        "{seen:?}"
    );
    assert!(seen.fired[Rule::Inferred as usize] > 50, "{seen:?}");
    assert!(
        seen.counted > 200 && seen.two_candidates > 50 && seen.picks_ran > 1_000,
        "{seen:?}"
    );
    assert!(
        seen.analysed_ran > 100 && seen.analysed_met > 30,
        "{seen:?}"
    );
    assert!(seen.untuned > 0 && seen.measured > 0, "{seen:?}");
    assert!(
        seen.forced_merged > 100 && seen.forced_skipped > 20,
        "{seen:?}"
    );
    facts.require("oracle", &["not null"]);
}

/// The new reads forced: the margin off (`docs/sql-new-reads-plan.md`, section 17), so that
/// each is taken wherever it applies.
fn forced() -> Choices {
    Choices {
        new_reads: Some(NewReads {
            margin: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    }
}

/// An index read alone, forced (`docs/sql-new-reads-plan.md`, sections 14 and 18), on the
/// twins and rows of [`an_index_plan_gives_what_the_scan_gives`]: statements of their own,
/// drawn by a generator apart, each on one index of `ix`, a `WHERE` of one or two of
/// [`conjunct`]'s forms on its columns and outputs of one or two of its columns bare, so that
/// the index's entries can answer it. The scan gives what `model`'s reference gives; the read
/// alone (a read of several indexes and a skip off, so that the pick's index is read), at
/// factors 0, `WALK_FACTOR` and `u64::MAX`, what the scan gives by section 9's rule, in the
/// scan's order; and where its plan reads the index alone, some entries made rows. Every
/// index is read alone.
#[test]
fn an_index_read_alone_gives_what_the_scan_gives() {
    let (_c, _magoi, db) = setup_tables("sql_oracle_alone");
    let mut rng = Rng::new(401);
    let rows = model::rows(&mut rng, 40);
    let mut tx = db.begin().unwrap();
    twins(&mut tx, &rows);
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let mut drawn = Rng::new(0x0061_6c6f_6e65);
    let indexes = indexes();
    // A read of several indexes or past a first column off, so that each index is read as
    // the pick has it.
    let forced = Choices {
        new_reads: Some(NewReads {
            margin: false,
            merged: false,
            skipped: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    };
    let (mut statements, mut alone, mut entries) = (0, 0, 0);
    let mut by_index: BTreeMap<String, usize> = BTreeMap::new();
    for _ in 0..800 {
        let mut g = Gen { rng: &mut drawn };
        let index = &indexes[g.rng.below(indexes.len() as u64) as usize];
        let columns: Vec<usize> = (index.columns().iter())
            .map(|c| COLUMNS.iter().position(|(n, ..)| n == c).expect("a column"))
            .collect();
        let pick = |g: &mut Gen| columns[g.rng.below(columns.len() as u64) as usize];
        let mut conjuncts: Vec<E> = (0..1 + g.rng.below(2))
            .map(|_| {
                let c = pick(&mut g);
                conjunct(&mut g, c)
            })
            .collect();
        let mut filter = match conjuncts.len() {
            1 => conjuncts.pop().expect("one"),
            _ => e(K::Logic(true, conjuncts)),
        };
        let mut outputs: Vec<E> = (0..1 + g.rng.below(2))
            .map(|_| e(K::Col(pick(&mut g))))
            .collect();
        let mut text = String::from("SELECT ");
        for (i, o) in outputs.iter_mut().enumerate() {
            if i > 0 {
                text.push_str(", ");
            }
            write(o, &mut text);
        }
        let from = text.len();
        text.push_str(" FROM sc WHERE ");
        write(&mut filter, &mut text);
        let on_index = format!("{} FROM ix{}", &text[..from], &text[from + 8..]);
        statements += 1;
        let prepared = sql::prepare(&text).unwrap();
        let scan = result(execute_written(&mut tx, &prepared, &Params::new()), &text);
        // The reference's rows begin with `id`, which these statements do not name.
        let want = model::reference(&rows, &filter, &outputs)
            .map(|rows| rows.into_iter().map(|r| r[1..].to_vec()).collect());
        assert_eq!(scan, want, "{text}");
        let outcomes: Vec<Outcome> = rows.iter().map(|r| outcome(r, &filter, &outputs)).collect();
        let kept: Vec<Vec<Value>> = (outcomes.iter())
            .filter_map(|o| match o {
                Outcome::Kept(row) => Some(row[1..].to_vec()),
                _ => None,
            })
            .collect();
        let prepared = sql::prepare(&on_index).unwrap();
        let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &forced).unwrap();
        super::support::check_text(&plan);
        let read_alone = (crate::sql::explain::lines(&plan.0, false).iter())
            .any(|l| l.trim_start().starts_with("rows: "));
        if read_alone {
            alone += 1;
            *by_index.entry(index.name().to_string()).or_default() += 1;
        }
        for factor in [0, WALK_FACTOR, u64::MAX] {
            let made = Plan(plan.0.clone(), crate::sql::plan::Explain::No);
            note::entries();
            let got = result(exec::run_with(&mut tx, made, factor), &on_index);
            entries += usize::from(read_alone && note::entries() > 0);
            let fits = match (&scan, &got) {
                (Ok(_), Ok(rows)) => *rows == kept,
                (Ok(_), Err(_)) => false,
                (Err(_), Err(f)) => outcomes.contains(&Outcome::Fails(*f)),
                (Err(_), Ok(rows)) => *rows == kept,
            };
            assert!(
                fits,
                "{on_index}, forced at {factor}: {got:?}, the scan {scan:?}"
            );
        }
    }
    eprintln!(
        "oracle alone: {statements} statements, {alone} read alone ({entries} runs read \
         entries), {by_index:?}"
    );
    assert!(
        alone > 200 && entries > 400 && by_index.len() == indexes.len(),
        "{alone} {entries} {by_index:?}"
    );
}

/// For a plan of `filter` through an index whose first range starts at a BOOLEAN value,
/// where `filter` holds a conjunct that is the column `o` bare, under `NOT` or under `IS
/// [NOT] TRUE` or `FALSE`: whether the plan's filter keeps no such form. `None` for any
/// other plan.
fn boolean_read(plan: &Plan, filter: &E) -> Option<bool> {
    let o = COLUMNS.iter().position(|c| c.0 == "o").unwrap();
    let Node::Query {
        access: Access::Index { ranges, .. },
        filter: left,
        ..
    } = &plan.0
    else {
        return None;
    };
    let boolean = |k: &Option<Vec<Value>>| matches!(k.as_deref(), Some([Value::Boolean(_), ..]));
    let from = |r: &crate::sql::plan::Range| match &r.from {
        Edge::Included(k) | Edge::Excluded(k) => Some(k.clone()),
        Edge::Unbounded => None,
    };
    if !ranges.first().map(from).is_some_and(|k| boolean(&k)) {
        return None;
    }
    let is_form = |x: &E| match x.kind() {
        K::Col(c) => *c == o,
        K::Not(a) | K::IsBool(a, ..) => matches!(a.kind(), K::Col(c) if *c == o),
        _ => false,
    };
    let held = match filter.kind() {
        K::Logic(true, list) => list.iter().any(is_form),
        _ => is_form(filter),
    };
    if !held {
        return None;
    }
    let forms = |b: &Bound| match b {
        Bound::Column(c) => *c == o,
        Bound::Not(a) | Bound::IsBoolean { operand: a, .. } => {
            matches!(**a, Bound::Column(c) if c == o)
        }
        _ => false,
    };
    Some(
        left.clone()
            .is_none_or(|left| !conjuncts(left).iter().any(forms)),
    )
}
