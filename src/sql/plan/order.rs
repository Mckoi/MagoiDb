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
//!   [`index::pick`]: with keys and a `LIMIT`, an index whose order is the keys' is read
//!   in it ([`Ids::InIndexOrder`], or [`Ids::InReverseOrder`] for `DESC`), and with no
//!   `WHERE` an index can be picked for the order alone; every other read through an
//!   index is [`Ids::Sorted`], so that rows come in row id order before a sort and a
//!   `LIMIT` alone takes the rows of lowest id.

use std::ops::Bound as Edge;

use sqlparse::ast::{Expr, ExprKind, Ident, Limit, OrderByItem, SortOrder};

use super::index::{Picked, can_open, own_collation};
use super::{Access, Ids, Key, Range, Window};
use crate::model::tables::{Collations, Column, Index, Table, Type, Value};
use crate::sql::expr::Bound;
use crate::sql::expr::bind::{Binder, Typed, check_supported};
use crate::sql::expr::eval::eval;
use crate::sql::{Error, NameError};

/// A select item named with `AS`, as an `ORDER BY` can name it: the alias as written,
/// and the item bound, its type and its collation kept.
pub(super) struct Alias {
    pub(super) name: Ident,
    pub(super) typed: Typed,
}

/// Refuses, reading nothing, what the layer does not run in a tail: each item of the
/// `ORDER BY` in turn (a bare integer, a column's position, at the literal; then its
/// forms of expression), then the `LIMIT`'s forms, then the `OFFSET`'s. The one
/// negative literal, `-9223372036854775808`, which the parser makes of a `-` and its
/// digits, is a negation as `-1` is, and a constant.
pub(super) fn check_forms(order_by: &[OrderByItem], limit: Option<&Limit>) -> Result<(), Error> {
    for item in order_by {
        if matches!(item.expr.kind, ExprKind::Integer(i) if i >= 0) {
            return Err(Error::Unsupported {
                what: "a column's position in ORDER BY",
                span: Some(item.expr.span),
            });
        }
        check_supported(&item.expr)?;
    }
    if let Some(limit) = limit {
        check_supported(&limit.count)?;
        if let Some(offset) = &limit.offset {
            check_supported(offset)?;
        }
    }
    Ok(())
}

/// The sort keys of `order_by`, from left to right, bound by `binder` against the
/// source's columns, a bare name first against `aliases`. A key that folds to a
/// constant is checked and then left out.
pub(super) fn keys(
    binder: &mut Binder<'_>,
    collations: &Collations,
    order_by: &[OrderByItem],
    aliases: &[Alias],
) -> Result<Vec<Key>, Error> {
    let mut keys = Vec::with_capacity(order_by.len());
    for item in order_by {
        let bound;
        let typed = match alias_of(&item.expr, aliases)? {
            Some(alias) => &alias.typed,
            None => {
                bound = binder.bind(&item.expr).map_err(|e| *e)?;
                &bound
            }
        };
        let collation = typed.key_collation(collations, item.expr.span)?;
        if typed.bound.is_const() {
            continue;
        }
        keys.push(Key {
            value: (*typed.bound).clone(),
            collation,
            descending: item.order == SortOrder::Desc,
        });
    }
    Ok(keys)
}

/// The select item a sort key names by its alias: only a bare name with no qualifier,
/// the whole of the key, by the rule of names. A name spelled as written is taken,
/// else, unquoted, one alias that matches it without regard to ASCII case; several of
/// either are [`NameError::Ambiguous`].
fn alias_of<'a>(expr: &Expr, aliases: &'a [Alias]) -> Result<Option<&'a Alias>, Error> {
    let ExprKind::Column { table: None, name } = &expr.kind else {
        return Ok(None);
    };
    let one = |matches: Vec<&'a Alias>| match matches.as_slice() {
        [] => Ok(None),
        [alias] => Ok(Some(*alias)),
        _ => Err(Error::name(NameError::Ambiguous, &name.name, name.span)),
    };
    let exact: Vec<&Alias> = aliases
        .iter()
        .filter(|a| a.name.name == name.name)
        .collect();
    if !exact.is_empty() || name.quoted {
        return one(exact);
    }
    one(aliases
        .iter()
        .filter(|a| a.name.name.eq_ignore_ascii_case(&name.name))
        .collect())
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
    match eval(&typed.bound, &[], collations)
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

/// The read a statement with this tail makes, and its keys: `picked`, the access
/// [`index::pick`](super::index::pick) chose (a scan for no `WHERE`), on `table`, `None`
/// for a system table, with what the tail asks of its ids; and the keys, emptied where
/// the index holds every row tied.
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
                    Some(Held::Forward) => Ids::InIndexOrder,
                    Some(Held::Backward) => Ids::InReverseOrder,
                    None => Ids::Sorted,
                }
            } else {
                Ids::Sorted
            };
            Access::Index { index, ranges, ids }
        }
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
    Some(Access::Index {
        index: index.name().to_string(),
        ranges: vec![Range {
            from: Edge::Unbounded,
            to: Edge::Unbounded,
        }],
        ids: if held == Held::Backward {
            Ids::InReverseOrder
        } else {
            Ids::InIndexOrder
        },
    })
}
