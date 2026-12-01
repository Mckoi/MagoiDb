//! Binding an aggregate query and a `SELECT DISTINCT` (`docs/sql-aggregates-plan.md`,
//! sections 6 to 13), once [`query`](super::query) has bound their select items and
//! their `WHERE`: the keys of the `GROUP BY`, the `HAVING`, the sort keys and the
//! window. Their read is the read half's (`block.rs`).
//!
//! - **A key** is bound against the source's columns, a bare name that is no column
//!   finding a select item's alias (of an item with no aggregate), and its TEXT values
//!   compared by a sort key's collation rule. A key that is a constant is kept: it
//!   divides nothing, and the query still has a `GROUP BY`.
//! - **The `HAVING` and the sort keys** are bound against the group row of an
//!   aggregate query, an aggregate in them joining it; for a plain `SELECT DISTINCT`
//!   the sort keys are bound against the source row, as a plain query's.
//! - **The read**: the `WHERE` picks an index as any `WHERE` does, and its ids are
//!   read in row id order, [`Ids::Sorted`], so that what depends on the order rows
//!   arrive in (a group's first row, a REAL `sum`, the row a `DISTINCT` keeps) is the
//!   same by any access. Nothing of the tail reaches the read: no index is picked for
//!   an order, and the read never stops early.

use super::query::Tree;
use super::{Access, Group, Ids, Key, Window, order};
use crate::model::tables::{Collations, Type};
use crate::sql::Error;
use crate::sql::expr::aggregate::Aggregate;
use crate::sql::expr::bind::{Binder, Part};
use crate::sql::expr::func::AggregateFn;

/// What an aggregate query or a `SELECT DISTINCT` has after its `WHERE`: the grouping
/// of an aggregate query, the sort keys and the window.
pub(super) struct Tail {
    pub(super) group: Option<Group>,
    pub(super) order: Vec<Key>,
    pub(super) window: Option<Window>,
}

/// What a block has after its `WHERE`, bound by `binder` after the select items, each
/// `ON` and the `WHERE` of `tree`, over one source's row or a join's: for an aggregate
/// query, `grouped`, or a `SELECT DISTINCT`, `distinct`, by [`tail`]; for any other, the
/// sort keys, against the row, and the window.
pub(super) fn rest(
    mut binder: Binder<'_>,
    collations: &Collations,
    tree: Tree<'_>,
    grouped: bool,
    distinct: bool,
) -> Result<Tail, Error> {
    if grouped || distinct {
        return tail(binder, collations, tree, grouped);
    }
    binder.part(Part::Having);
    let order = order::keys(&mut binder, collations, tree.order_by)?;
    let mut binder = binder.without_columns();
    let window = order::window(&mut binder, collations, tree.limit)?;
    Ok(Tail {
        group: None,
        order,
        window,
    })
}

/// The keys of the `GROUP BY`, the `HAVING`, the sort keys and the window of `tree`,
/// bound by `binder` after the select items and the `WHERE`, over one source's row or a
/// join's (`docs/sql-joins-plan.md`, section 13).
pub(super) fn tail(
    mut binder: Binder<'_>,
    collations: &Collations,
    tree: Tree<'_>,
    grouped: bool,
) -> Result<Tail, Error> {
    let select = tree.select;
    binder.part(Part::Key);
    let mut keys = Vec::with_capacity(select.group_by.len());
    for expr in &select.group_by {
        let typed = binder.bind(expr).map_err(|e| *e)?;
        let collation = typed.key_collation(collations, expr.span)?;
        keys.push(Key {
            value: *typed.bound,
            collation,
            descending: false,
        });
    }
    binder.part(Part::Having);
    let having = match &select.having {
        Some(having) => {
            let typed = binder.bind(having).map_err(|e| *e)?;
            if !matches!(typed.ty, None | Some(Type::Boolean)) {
                return Err(Error::Type {
                    what: "`HAVING` takes a BOOLEAN",
                    found: vec![typed.ty],
                    span: having.span,
                });
            }
            Some(*typed.bound)
        }
        None => None,
    };
    let order = order::keys(&mut binder, collations, tree.order_by)?;
    let aggregates = binder.take_aggregates();
    let mut binder = binder.without_columns();
    let window = order::window(&mut binder, collations, tree.limit)?;
    let group = grouped.then(|| Group {
        keys,
        shown: shown(&aggregates),
        aggregates,
        having,
        backward: false,
    });
    Ok(Tail {
        group,
        order,
        window,
    })
}

/// The one `min` or `max` among `aggregates` whose row a group shows, if there is
/// exactly one: each written counts, the same one written twice included.
fn shown(aggregates: &[Aggregate]) -> Option<usize> {
    let mut extremes = aggregates
        .iter()
        .enumerate()
        .filter(|(_, a)| matches!(a.function, AggregateFn::Min | AggregateFn::Max));
    match (extremes.next(), extremes.next()) {
        (Some((i, _)), None) => Some(i),
        _ => None,
    }
}

/// `access` with its ids read in row id order.
pub(super) fn in_row_id_order(access: Access) -> Access {
    match access {
        Access::Index { index, ranges, .. } => Access::index(index, ranges, Ids::Sorted),
        Access::Made { index, values, .. } => Access::Made {
            index,
            values,
            ids: Ids::Sorted,
            budget: None,
            carry: false,
        },
        Access::Scan => Access::Scan,
    }
}
