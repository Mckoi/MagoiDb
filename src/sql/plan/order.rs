//! Planning a statement's tail (`docs/sql-order-limit-plan.md`): the `ORDER BY`,
//! `LIMIT` and `OFFSET` of a query, an `UPDATE` or a `DELETE`.
//!
//! - **A sort key** (section 3) is an expression over the source's columns, or, as a
//!   bare name with no qualifier, the alias of a select item, which is found first. A
//!   bare integer, a column's position elsewhere, is refused. Its TEXT values are
//!   compared by the comparison's collation rule with one operand. A key that folds to
//!   a constant orders nothing and is left out of the plan once it is checked.
//! - **`LIMIT` and `OFFSET`** (section 5) are INTEGERs bound against no columns and
//!   settled here, when the plan is made: below zero or NULL is [`Error::Invalid`], one
//!   that cannot be computed is the evaluation's error.
//! - **What a tail asks of the read** (sections 6, 8, 11 and 14), settled after
//!   [`index::pick_at`]: with keys and a `LIMIT`, an index whose order is the keys' is read
//!   in it ([`Ids::InIndexOrder`], or [`Ids::InReverseOrder`] for `DESC`), and with no
//!   `WHERE` an index can be picked for the order alone; every other read through an
//!   index is [`Ids::Sorted`], so that rows come in row id order before a sort and a
//!   `LIMIT` alone takes the rows of lowest id.

use std::ops::Bound as Edge;

use sqlparse::ast::{Expr, ExprKind, Limit, OrderByItem, SortOrder};

use super::index::{Order, Picked, can_open, own_collation};
use super::{Access, Ids, Key, Range, Window};
use crate::model::tables::{Collations, Column, Index, Table, Type, Value};
use crate::sql::Error;
use crate::sql::expr::Bound;
use crate::sql::expr::bind::{Binder, Place, alias_of, check_supported};
use crate::sql::expr::eval::{Env, eval};

/// Refuses, reading nothing, what the layer does not run in a tail: each item of the
/// `ORDER BY` in turn (a bare integer, a column's position, at the literal; then its
/// forms of expression, in `place`: an aggregate query's takes an aggregate, a plain
/// query's and a write's do not), then the `LIMIT`'s forms, then the `OFFSET`'s. The
/// one negative literal, `-9223372036854775808`, which the parser makes of a `-` and
/// its digits, is a negation as `-1` is, and a constant.
pub(super) fn check_forms(
    order_by: &[OrderByItem],
    limit: Option<&Limit>,
    place: Place,
) -> Result<(), Error> {
    for item in order_by {
        check_position(&item.expr, "a column's position in ORDER BY")?;
        check_supported(&item.expr, place)?;
    }
    if let Some(limit) = limit {
        check_supported(&limit.count, Place::Window)?;
        if let Some(offset) = &limit.offset {
            check_supported(offset, Place::Window)?;
        }
    }
    Ok(())
}

/// Refuses a bare integer, a column's position in an `ORDER BY` or a `GROUP BY`, as
/// `what`, at the literal: parentheses leave no node.
pub(super) fn check_position(expr: &Expr, what: &'static str) -> Result<(), Error> {
    if matches!(expr.kind, ExprKind::Integer(i) if i >= 0) {
        return Err(Error::Unsupported {
            what,
            span: Some(expr.span),
        });
    }
    Ok(())
}

/// The sort keys of `order_by`, from left to right, bound by `binder` against the
/// source's columns, or an aggregate query's group row. A key that is a bare name with
/// no qualifier is first found among the binder's aliases, and is then its item; inside
/// any other key, a bare name finds a column first, then an alias, as the binder does.
/// A key that folds to a constant is checked and then left out.
pub(super) fn keys(
    binder: &mut Binder<'_>,
    collations: &Collations,
    order_by: &[OrderByItem],
) -> Result<Vec<Key>, Error> {
    let mut keys = Vec::with_capacity(order_by.len());
    for item in order_by {
        let whole = match &item.expr.kind {
            ExprKind::Column { table: None, name } => {
                alias_of(name, binder.aliases())?.map(|alias| alias.typed.clone())
            }
            _ => None,
        };
        let typed = match whole {
            Some(typed) => typed,
            None => binder.bind(&item.expr).map_err(|e| *e)?,
        };
        let collation = typed.key_collation(collations, item.expr.span)?;
        if typed.bound.is_const() {
            continue;
        }
        keys.push(Key {
            value: *typed.bound,
            collation,
            descending: item.order == SortOrder::Desc,
        });
    }
    Ok(keys)
}

/// The window of `limit`: the count, then the offset, each bound by `binder`, which
/// has no columns, and settled now.
pub(super) fn window(
    binder: &mut Binder<'_>,
    collations: &Collations,
    limit: Option<&Limit>,
) -> Result<Option<Window>, Error> {
    let Some(limit) = limit else {
        return Ok(None);
    };
    let count = settle(binder, collations, &limit.count, Part::Limit)?;
    let offset = match &limit.offset {
        Some(offset) => settle(binder, collations, offset, Part::Offset)?,
        None => 0,
    };
    Ok(Some(Window { offset, count }))
}

/// Which number of a `LIMIT` is settled, for its errors.
#[derive(Clone, Copy)]
enum Part {
    Limit,
    Offset,
}

/// The value of a `LIMIT`'s count or its offset: an INTEGER ([`Error::Type`]), computed
/// now (its evaluation's error), neither NULL nor below zero ([`Error::Invalid`]).
fn settle(
    binder: &mut Binder<'_>,
    collations: &Collations,
    expr: &Expr,
    part: Part,
) -> Result<u64, Error> {
    let (takes, null, negative) = match part {
        Part::Limit => (
            "`LIMIT` takes an INTEGER",
            "`LIMIT` is NULL",
            "`LIMIT` is below zero",
        ),
        Part::Offset => (
            "`OFFSET` takes an INTEGER",
            "`OFFSET` is NULL",
            "`OFFSET` is below zero",
        ),
    };
    let typed = binder.bind(expr).map_err(|e| *e)?;
    if !matches!(typed.ty, None | Some(Type::Integer)) {
        return Err(Error::Type {
            what: takes,
            found: vec![typed.ty],
            span: expr.span,
        });
    }
    let invalid = |what| Error::Invalid {
        what,
        span: expr.span,
    };
    match eval(&typed.bound, &[], &Env::plain(collations))
        .map_err(|e| *e)?
        .as_ref()
    {
        Value::Integer(n) => u64::try_from(*n).map_err(|_| invalid(negative)),
        Value::Null => Err(invalid(null)),
        other => unreachable!("an INTEGER or a NULL, not {other:?}"),
    }
}

/// How an index's order stands to a statement's keys (section 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    /// Every key is on a fixed column: every row ties.
    Ties,
    /// The index's order is the keys' order, ascending.
    Forward,
    /// The index's order reversed is the keys' order, descending.
    Backward,
}

/// Whether reading `index` in its order, or in its reverse, gives the rows in the order
/// of `keys`, on the table's `columns`, where every range holds each column of `fixed`
/// (positions among the index's columns) to one point:
///
/// 1. every key is a bare column, a TEXT one compared by the column's own collation;
/// 2. keys on a fixed column, and a column named a second time, are dropped;
/// 3. the keys left have one direction;
/// 4. they are, in order, the first of the index's columns that are not fixed.
fn held(index: &Index, columns: &[Column], fixed: &[usize], keys: &[Key]) -> Option<Held> {
    let mut left: Vec<(usize, bool)> = Vec::new();
    for key in keys {
        let Bound::Column(c) = key.value else {
            return None;
        };
        let column = &columns[c];
        if key.collation.as_deref() != own_collation(column) {
            return None;
        }
        let at = index
            .columns()
            .iter()
            .position(|name| name == column.name());
        if let Some(at) = at
            && fixed.contains(&at)
        {
            continue;
        }
        if left.iter().any(|&(p, _)| at == Some(p)) {
            continue;
        }
        left.push((at?, key.descending));
    }
    let Some(&(_, descending)) = left.first() else {
        return Some(Held::Ties);
    };
    if left.iter().any(|&(_, d)| d != descending) {
        return None;
    }
    let open = (0..index.columns().len()).filter(|p| !fixed.contains(p));
    if left.len() > open.clone().count() || !left.iter().map(|&(p, _)| p).eq(open.take(left.len()))
    {
        return None;
    }
    Some(if descending {
        Held::Backward
    } else {
        Held::Forward
    })
}

/// Whether reading `index` of a table of `columns` in its order, or in its reverse, gives
/// the rows in the order of `keys`, where every range holds the positions `fixed` to one
/// point ([`held`]'s four rules), and not every row tied: an ordered read
/// (`docs/sql-counts-plan.md`, section 7).
pub(super) fn holds(index: &Index, columns: &[Column], fixed: &[usize], keys: &[Key]) -> bool {
    matches!(
        held(index, columns, fixed, keys),
        Some(Held::Forward | Held::Backward)
    )
}

/// How many times the rows an ordered read is expected to read it may read by id before it
/// gives up, and how many it is weighed at for its margin (`docs/sql-heuristics-plan.md`,
/// section 6): 4, the user's decision at the plan's gate 1 (30 November 2026), kept at its
/// gate 2 the same day. With the kept rows spread, ten rows of a tenth pass four times
/// where they are expected less than once in a million, one row once in 55.
pub(in crate::sql) const EXPECTED_TIMES: f64 = 4.0;

/// [`EXPECTED_TIMES`], or the number a test sets for this thread in its place (part six of
/// `tests/costs.rs`, which runs the ordered reads at 2, 4 and 8).
pub(in crate::sql) fn expected_times() -> f64 {
    #[cfg(test)]
    if let Some(times) = EXPECTED_AT.get() {
        return times;
    }
    EXPECTED_TIMES
}

#[cfg(test)]
thread_local! {
    /// A number in place of [`EXPECTED_TIMES`] for the plans made on this thread.
    pub(in crate::sql) static EXPECTED_AT: std::cell::Cell<Option<f64>> = const { std::cell::Cell::new(None) };
}

/// What an ordered read is expected to read, and whether the executor reads it so
/// (`docs/sql-counts-plan.md`, section 7): of the `holds` rows its ranges hold, of which the
/// block keeps `kept`, the window's offset and count, `end`, over the share kept (no more
/// than every row, where `kept` was guessed past what a count found the ranges hold), each
/// row by its id, no more than it holds; read in order only where `end` and those rows
/// are within the executor's budget, fewer than `length / factor` by id (`exec/order.rs`),
/// `factor` a row by id's price at the table's length (`choose::by_id`,
/// `docs/sql-heuristics-plan.md`, section 4), past which it gives up and sorts.
pub(super) fn expected(holds: f64, kept: f64, end: f64, length: f64, factor: f64) -> (f64, bool) {
    let share = if holds > 0.0 {
        (kept / holds).min(1.0)
    } else {
        0.0
    };
    let rows = match share > 0.0 {
        true => (end / share).min(holds),
        false => holds,
    };
    let within = end * factor < length && rows * factor < length;
    (rows, within)
}

/// The read a statement with this tail makes, and its keys: `picked`, the access
/// [`index::pick_at`](super::index::pick_at) chose (a scan for no `WHERE`), on `table`, `None`
/// for a system table, with what the tail asks of its ids; and the keys, emptied where
/// the index holds every row tied. An index that holds the keys is read in its order unless
/// the weighing picked it sorted (`docs/sql-heuristics-plan.md`, section 6), and then with
/// the budget and the fallback the weighing gave, where it gave them.
pub(super) fn access(
    table: Option<&Table>,
    collations: &Collations,
    picked: Picked,
    mut keys: Vec<Key>,
    window: Option<Window>,
) -> (Access, Option<Bound>, Vec<Key>) {
    let Picked {
        access,
        filter,
        fixed,
        order,
        ..
    } = picked;
    if keys.is_empty() && window.is_none() {
        return (access, filter, keys);
    }
    let limited = window.is_some() && !keys.is_empty();
    let access = match (access, table) {
        (Access::Index { index, ranges, .. }, Some(table)) => {
            let ids = if limited {
                let ix = table.indexes().find(|ix| ix.name() == index);
                match ix.and_then(|ix| held(ix, table.columns(), &fixed, &keys)) {
                    Some(Held::Ties) => {
                        keys.clear();
                        Ids::Sorted
                    }
                    Some(_) if order == Order::Sorted => Ids::Sorted,
                    Some(Held::Forward) => Ids::InIndexOrder,
                    Some(Held::Backward) => Ids::InReverseOrder,
                    None => Ids::Sorted,
                }
            } else {
                Ids::Sorted
            };
            // A fallback goes only with a read in the index's order.
            let then = match (ids, order) {
                (Ids::InIndexOrder | Ids::InReverseOrder, Order::Then(then)) => Some(then),
                _ => None,
            };
            Access::Index {
                index,
                ranges,
                ids,
                then,
            }
        }
        // A made read is never read in the index's order (assumption 18).
        (Access::Made { index, values, .. }, _) => Access::Made {
            index,
            values,
            ids: Ids::Sorted,
        },
        (Access::Scan, Some(table)) if limited => {
            for_the_order(table, collations, &keys).unwrap_or(Access::Scan)
        }
        (access, _) => access,
    };
    (access, filter, keys)
}

/// An index of `table` picked for the order of `keys` alone (section 11): of the
/// indexes the handle can open whose first columns are the keys, the one of fewest
/// columns, the first of equal ones; read whole, in its order or its reverse.
fn for_the_order(table: &Table, collations: &Collations, keys: &[Key]) -> Option<Access> {
    let columns = table.columns();
    let mut best: Option<(&Index, Held)> = None;
    for index in table.indexes() {
        if !can_open(index, columns, collations) {
            continue;
        }
        let Some(held @ (Held::Forward | Held::Backward)) = held(index, columns, &[], keys) else {
            continue;
        };
        if best.is_none_or(|(b, _)| index.columns().len() < b.columns().len()) {
            best = Some((index, held));
        }
    }
    let (index, held) = best?;
    Some(Access::index(
        index.name().to_string(),
        vec![Range {
            from: Edge::Unbounded,
            to: Edge::Unbounded,
        }],
        if held == Held::Backward {
            Ids::InReverseOrder
        } else {
            Ids::InIndexOrder
        },
    ))
}

#[cfg(test)]
mod tests {
    /// [`super::expected`]: the window over the share kept, no more than the rows held; a
    /// share past every row, where the rows kept were guessed past a count, taken as every
    /// row, so that the read is never expected to read fewer rows than its window (found
    /// by the second review); and the budget, `length / WALK_FACTOR` by id, on both of its
    /// tests.
    #[test]
    fn what_an_ordered_read_is_expected_to_read() {
        use super::expected;
        assert_eq!(expected(100.0, 10.0, 2.0, 100_000.0, 64.0), (20.0, true));
        assert_eq!(expected(100.0, 10.0, 20.0, 100_000.0, 64.0), (100.0, true));
        assert_eq!(expected(10.0, 40.0, 2.0, 100_000.0, 64.0), (2.0, true));
        assert_eq!(expected(0.0, 0.0, 2.0, 100_000.0, 64.0), (0.0, true));
        // A table of 4,096 rows: 63 by id within its budget; 64 by id at it, given up; a
        // window of 64 at it, given up.
        assert_eq!(expected(64.0, 64.0, 63.0, 4_096.0, 64.0), (63.0, true));
        assert_eq!(expected(128.0, 2.0, 1.0, 4_096.0, 64.0), (64.0, false));
        assert_eq!(
            expected(1_000.0, 1_000.0, 64.0, 4_096.0, 64.0),
            (64.0, false)
        );
    }

    /// The budget by the table's length (`docs/sql-heuristics-plan.md`, section 4): at
    /// 1,000,000 rows `length / 90` by id, at 300,000 rows `length / 64`, the factor the
    /// executor gives up by.
    #[test]
    fn the_budget_by_the_length() {
        use super::expected;
        use crate::sql::plan::Tuning;
        use crate::sql::plan::choose::{by_id, factor};
        let at = |length: f64| by_id(Tuning::ALL, length);
        assert!(expected(1e6, 1e6, 11_111.0, 1e6, at(1e6)).1);
        assert!(!expected(1e6, 1e6, 11_112.0, 1e6, at(1e6)).1);
        assert!(expected(3e5, 3e5, 4_687.0, 3e5, at(3e5)).1);
        assert!(!expected(3e5, 3e5, 4_688.0, 3e5, at(3e5)).1);
        // Between the measured lengths the price rounded, as the executor's factor is:
        // 100.7 at 2,000,000 rows, 101 (19,802 rows by id at 100.7 would be within).
        assert!(expected(2e6, 2e6, 19_801.0, 2e6, at(2e6)).1);
        assert!(!expected(2e6, 2e6, 19_802.0, 2e6, at(2e6)).1);
        assert_eq!((factor(1_000_000), factor(300_000)), (90, 64));
        assert_eq!((factor(2_000_000), at(2e6)), (101, 101.0));
    }
}
