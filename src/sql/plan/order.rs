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

/// How an index's order stands to every one of a statement's keys (section 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    /// Every key is on a fixed column: every row ties.
    Ties,
    /// The index's order is the keys' order, ascending.
    Forward,
    /// The index's order reversed is the keys' order, descending.
    Backward,
}

/// What a block's scope says of its rows that a read's order is weighed by
/// (`docs/sql-ordered-reads-plan.md`, section 3): the classes of its equalities, each with
/// the collation its columns are equal in, and its columns fixed, each with the collation it
/// is one value in, positions of the block's row (`known::Row`'s). Read once from the block
/// by its read before the block is taken apart, and handed down; empty where the plan's
/// `joins` is off, and for a write, which has no block.
#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::sql) struct Facts {
    pub(in crate::sql) classes: Vec<(Option<String>, Vec<usize>)>,
    pub(in crate::sql) fixed: Vec<(usize, Option<String>)>,
}

/// How many of a statement's keys a read in an index's order holds
/// (`docs/sql-ordered-reads-plan.md`, section 3, rule 6): `count`, the length of the first
/// run of the keys, as given, whose every key is held or dropped, and the direction of those
/// held, `None` where every one of them is dropped. A count of 0 holds nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::sql) struct Holding {
    pub(in crate::sql) count: usize,
    pub(in crate::sql) descending: Option<bool>,
    /// The index's first columns the keys held cover with its fixed ones: past the last of
    /// them held, 0 where none is (section 8's run).
    pub(in crate::sql) columns: usize,
}

impl Holding {
    /// How it stands to every one of `keys`, as before rule 6: `None` where it holds fewer.
    fn every(self, keys: &[Key]) -> Option<Held> {
        match (self.count == keys.len(), self.descending) {
            (false, _) => None,
            (true, None) => Some(Held::Ties),
            (true, Some(false)) => Some(Held::Forward),
            (true, Some(true)) => Some(Held::Backward),
        }
    }
}

/// How many of `keys` reading `index` in its order, or in its reverse, holds
/// (`docs/sql-ordered-reads-plan.md`, section 3), the index's table's `columns` starting at
/// `start` in the row the keys read, every range holding each column of `fixed` (positions
/// among the index's columns) to one point, and `facts` the scope's:
///
/// 1. every key held is a bare column, a TEXT one compared by the column's own collation;
/// 2. a key on a fixed column, and a column named a second time, are dropped; so is a key
///    whose column the scope fixes in the key's collation;
/// 3. the keys held have one direction;
/// 4. they are, in order, the first of the index's columns that are not fixed: fixed only
///    where every range holds it to one point, in its own collation;
/// 5. a key stands for its class: a key whose column is not the index's, or not the
///    table's, is read as any column of its class that is, where the class's collation is
///    the key's, and a key of the class of an earlier one is dropped by rule 2;
/// 6. where rule 1, 3 or 4 fails at a key, the keys before it are held: [`Holding`].
pub(in crate::sql) fn held(
    index: &Index,
    columns: &[Column],
    start: usize,
    fixed: &[usize],
    keys: &[Key],
    facts: &Facts,
) -> Holding {
    let width = columns.len();
    // The index's place of the column at `p` of the row, where it is the table's and its
    // own collation is `collation`.
    let place = |p: usize, collation: &Option<String>| -> Option<usize> {
        let column = (p.checked_sub(start))
            .filter(|&i| i < width)
            .map(|i| &columns[i])?;
        if collation.as_deref() != own_collation(column) {
            return None;
        }
        (index.columns().iter()).position(|name| name == column.name())
    };
    let open: Vec<usize> = (0..index.columns().len())
        .filter(|p| !fixed.contains(p))
        .collect();
    let mut taken: Vec<usize> = Vec::new();
    let mut descending = None;
    for (k, key) in keys.iter().enumerate() {
        let stop = Holding {
            count: k,
            descending,
            columns: taken.last().map_or(0, |&p| p + 1),
        };
        let Bound::Column(c) = key.value else {
            return stop;
        };
        if (facts.fixed.iter()).any(|(p, by)| *p == c && *by == key.collation) {
            continue;
        }
        // The key's column, then each of its class in the key's collation.
        let mut stands = vec![c];
        for (by, members) in &facts.classes {
            if *by == key.collation && members.contains(&c) {
                stands.extend(members.iter().copied().filter(|&m| m != c));
            }
        }
        let at: Vec<usize> = (stands.into_iter())
            .filter_map(|p| place(p, &key.collation))
            .collect();
        if at.iter().any(|p| fixed.contains(p) || taken.contains(p)) {
            continue;
        }
        let Some(&next) = open.get(taken.len()) else {
            return stop;
        };
        if !at.contains(&next) || descending.is_some_and(|d| d != key.descending) {
            return stop;
        }
        descending = Some(key.descending);
        taken.push(next);
    }
    Holding {
        count: keys.len(),
        descending,
        columns: taken.last().map_or(0, |&p| p + 1),
    }
}

/// Whether `holding` holds the first of a statement's `keys` and not every one: an index
/// whose order is the first keys', each run of them sorted by the rest
/// (`docs/sql-ordered-reads-plan.md`, section 8).
pub(in crate::sql) fn holds_first(holding: Holding, keys: &[Key]) -> bool {
    holding.descending.is_some() && holding.count > 0 && holding.count < keys.len()
}

/// How many times the bar a read in order whose run's length is the guess may cost at its
/// margin's rows (`docs/sql-ordered-reads-plan.md`, section 8, a heuristic): a quarter, so
/// that a wrong guess wastes a quarter of the sort it falls back on, at most, each run; kept
/// at gate 1 by the user's decision (30 November 2026): part seven found runs of 10 guessed
/// taken and 100 to 1,000 times cheaper, and runs of 10,000 guessed (the guess wrong) taken
/// and 1.09 to 1.19 times the sort.
pub(in crate::sql) const ON_A_GUESS: f64 = 0.25;

/// [`ON_A_GUESS`] for a grouping read in its keys' order whose groups are the guess
/// (section 12): the bar itself, the margin of a number read. Part seven B (the laptop
/// server, 1 December 2026): at a quarter, 100,000 rows turned away a grouping of a row a
/// group 489 times faster than the map, where at 1,000,000 rows all five groupings were
/// taken, that one 3,940 times faster and those of 100 to 10,000 rows a group 1.11 to 1.16
/// times slower; read in order the loss is bounded (1.2 times the map to its end, 1.8 past
/// its budget), the gain not. The user's decision at gate 2.
pub(in crate::sql) const ON_A_GUESS_GROUPED: f64 = 1.0;

/// The rows of a run of a read in `index`'s order of `table`, `length` rows long, that holds
/// the index's first `k` columns (`docs/sql-ordered-reads-plan.md`, section 8), and whether
/// the number was read: one where they are a key of the table's rows (a unique index whose
/// every column is among them and NOT NULL); the rows a value of them where `statistics`
/// give one; else the guess, `ROWS_A_VALUE`, no more than the table.
pub(in crate::sql) fn run_length(
    table: &Table,
    index: &Index,
    k: usize,
    statistics: Option<&crate::model::tables::Statistics>,
    length: f64,
) -> (f64, bool) {
    let held = &index.columns()[..k.min(index.columns().len())];
    let not_null =
        |name: &String| (table.columns().iter()).any(|c| c.name() == name && !c.is_nullable());
    let key = (table.indexes())
        .any(|ix| ix.is_unique() && ix.columns().iter().all(|c| held.contains(c) && not_null(c)));
    if key {
        return (1.0, true);
    }
    if let Some(per) = super::choose::rows_a_value(statistics, index.name(), k) {
        return (per, true);
    }
    let guess = super::choose::ROWS_A_VALUE as f64;
    (guess.min(length.max(1.0)), false)
}

/// Whether the first `k` columns of `index` of `table` are a key of its rows: a unique index
/// whose every column is among them and NOT NULL (`docs/sql-ordered-reads-plan.md`, sections
/// 7 and 8).
pub(in crate::sql) fn is_key(table: &Table, index: &Index, k: usize) -> bool {
    let held = &index.columns()[..k.min(index.columns().len())];
    let not_null =
        |name: &String| (table.columns().iter()).any(|c| c.name() == name && !c.is_nullable());
    (table.indexes())
        .any(|ix| ix.is_unique() && ix.columns().iter().all(|c| held.contains(c) && not_null(c)))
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
/// the budget and the fallback the weighing gave, where it gave them. The keys are read
/// through `facts`, the block's scope's (`docs/sql-ordered-reads-plan.md`, section 3). A
/// made read is read in its index's order where `made` (the plan's section 9) and the index
/// holds the keys under the columns its templates fix when it opens, unless the weighing
/// picked it sorted, and then with the budget the weighing gave, where it gave one. A read in
/// the index's order carries on past its budget where `carried` (section 10). With keys and no
/// `LIMIT`, where `alone` gives the columns the block's outputs name, an index read alone in its
/// order, its keys then dropped ([`alone_in_order`]), so that a key nothing else names is not
/// read.
#[allow(clippy::too_many_arguments)]
pub(super) fn access(
    table: Option<&Table>,
    collations: &Collations,
    picked: Picked,
    mut keys: Vec<Key>,
    window: Option<Window>,
    facts: &Facts,
    (made, carried): (bool, bool),
    alone: Option<&[usize]>,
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
    if window.is_none()
        && let (Some(table), Some(outside)) = (table, alone)
        && let Some(ordered) = alone_in_order(
            table,
            collations,
            (&access, filter.as_ref(), &fixed),
            &keys,
            facts,
            outside,
        )
    {
        return (ordered, filter, Vec::new());
    }
    let limited = window.is_some() && !keys.is_empty();
    let access = match (access, table) {
        (Access::Index { index, ranges, .. }, Some(table)) => {
            let ids = if limited {
                let ix = table.indexes().find(|ix| ix.name() == index);
                let holding = ix.map(|ix| held(ix, table.columns(), 0, &fixed, &keys, facts));
                match (holding.and_then(|held| held.every(&keys)), &order) {
                    (Some(Held::Ties), _) => {
                        keys.clear();
                        Ids::Sorted
                    }
                    (Some(_), Order::Sorted) => Ids::Sorted,
                    (Some(Held::Forward), _) => Ids::InIndexOrder,
                    (Some(Held::Backward), _) => Ids::InReverseOrder,
                    // The first keys held, each run sorted by the rest, where the weighing
                    // took the read so (`docs/sql-ordered-reads-plan.md`, section 8).
                    (None, Order::Then(then))
                        if holding
                            .is_some_and(|h| holds_first(h, &keys) && h.count == then.held) =>
                    {
                        match holding.and_then(|h| h.descending) {
                            Some(true) => Ids::InReverseOrder,
                            _ => Ids::InIndexOrder,
                        }
                    }
                    (None, _) => Ids::Sorted,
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
                carry: false,
            }
        }
        // A made read in the index's order (`docs/sql-ordered-reads-plan.md`, section 9);
        // without the section never, the subqueries plan's assumption 18.
        (Access::Made { index, values, .. }, Some(table)) if limited && made => {
            let ix = table.indexes().find(|ix| ix.name() == index);
            let held = ix.map(|ix| {
                let fixed = super::index::made_fixed(ix, table.columns(), &values);
                held(ix, table.columns(), 0, &fixed, &keys, facts)
            });
            let (ids, budget) = match (held.and_then(|held| held.every(&keys)), order) {
                (Some(Held::Ties), _) => {
                    keys.clear();
                    (Ids::Sorted, None)
                }
                (Some(_), Order::Sorted) | (None, _) => (Ids::Sorted, None),
                (Some(Held::Forward), Order::Budget(budget)) => (Ids::InIndexOrder, Some(budget)),
                (Some(Held::Backward), Order::Budget(budget)) => {
                    (Ids::InReverseOrder, Some(budget))
                }
                (Some(Held::Forward), _) => (Ids::InIndexOrder, None),
                (Some(Held::Backward), _) => (Ids::InReverseOrder, None),
            };
            Access::Made {
                index,
                values,
                ids,
                budget,
                carry: false,
            }
        }
        (Access::Made { index, values, .. }, _) => Access::Made {
            index,
            values,
            ids: Ids::Sorted,
            budget: None,
            carry: false,
        },
        (Access::Scan, Some(table)) if limited => {
            for_the_order(table, collations, &keys, facts).unwrap_or(Access::Scan)
        }
        (access, _) => access,
    };
    // A read in the index's order that gives up carries on, where section 10 is on.
    let in_order = |ids: Ids| carried && matches!(ids, Ids::InIndexOrder | Ids::InReverseOrder);
    let access = match access {
        Access::Index {
            index,
            ranges,
            ids,
            then,
            ..
        } => Access::Index {
            carry: in_order(ids),
            index,
            ranges,
            ids,
            then,
        },
        Access::Made {
            index,
            values,
            ids,
            budget,
            ..
        } => Access::Made {
            carry: in_order(ids),
            index,
            values,
            ids,
            budget,
        },
        Access::Scan => Access::Scan,
        // Several indexes' ids, or one's past its first column, sorted
        // (`docs/sql-new-reads-plan.md`, sections 11 and 12).
        other @ (Access::Merged(_) | Access::Skipped(_)) => other,
    };
    (access, filter, keys)
}

/// A read of an index alone in its order, with no `LIMIT` (`docs/sql-new-reads-plan.md`, section
/// 14): `access`'s index's ranges, where the index holds every key under the columns its ranges
/// fix (`fixed`) and gives every column the block's outputs name (`outside`) and `filter`'s (the
/// keys, dropped, are read nowhere else), read in its
/// order or its reverse with no row and no sort; or, in place of a scan, an index read whole
/// that holds them ([`for_the_order`]) where it gives them and no row is read for a slot (no
/// first column on INTEGER or REAL that may be NULL taken from the entries), so that nothing
/// needs weighing: it reads no more than the scan, and sorts nothing. `None` otherwise.
fn alone_in_order(
    table: &Table,
    collations: &Collations,
    (access, filter, fixed): (&Access, Option<&Bound>, &[usize]),
    keys: &[Key],
    facts: &Facts,
    outside: &[usize],
) -> Option<Access> {
    let width = table.columns().len();
    let mut named: Vec<usize> = (outside.iter().copied())
        .chain(
            filter
                .into_iter()
                .flat_map(|f| f.columns())
                .filter(|&p| p < width),
        )
        .collect();
    named.sort_unstable();
    named.dedup();
    match access {
        Access::Index { index, ranges, .. } => {
            let ix = table.indexes().find(|ix| ix.name() == index)?;
            let ids = match held(ix, table.columns(), 0, fixed, keys, facts).every(keys)? {
                Held::Forward => Ids::InIndexOrder,
                Held::Backward => Ids::InReverseOrder,
                Held::Ties => return None,
            };
            super::index::alone(table, index, Some(ranges), &named)?;
            Some(Access::index(index.clone(), ranges.clone(), ids))
        }
        Access::Scan => {
            let whole = for_the_order(table, collations, keys, facts)?;
            let Access::Index { index, ranges, .. } = &whole else {
                return None;
            };
            let alone = super::index::alone(table, index, Some(ranges), &named)?;
            (super::index::read_alone_rows(table, &alone, 1.0) == 0.0).then_some(whole)
        }
        Access::Made { .. } | Access::Merged(_) | Access::Skipped(_) => None,
    }
}

/// An index of `table` picked for the order of `keys` alone (section 11): of the
/// indexes the handle can open whose first columns are the keys, the one of fewest
/// columns, the first of equal ones; read whole, in its order or its reverse.
fn for_the_order(
    table: &Table,
    collations: &Collations,
    keys: &[Key],
    facts: &Facts,
) -> Option<Access> {
    let columns = table.columns();
    let mut best: Option<(&Index, Held)> = None;
    for index in table.indexes() {
        if !can_open(index, columns, collations) {
            continue;
        }
        let holding = held(index, columns, 0, &[], keys, facts);
        let Some(held @ (Held::Forward | Held::Backward)) = holding.every(keys) else {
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
