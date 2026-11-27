//! Planning an aggregate query and a `SELECT DISTINCT` (`docs/sql-aggregates-plan.md`,
//! sections 6 to 13), once [`query`](super::query) has bound their select items and
//! their `WHERE`: the keys of the `GROUP BY`, the `HAVING`, the sort keys and the
//! window, and the read.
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

use super::query::Block;
use super::{Access, Choices, Group, Ids, Key, Node, Output, Source, Window, conditions, order};
use crate::model::tables::{Collations, Type};
use crate::sql::Error;
use crate::sql::expr::Bound;
use crate::sql::expr::aggregate::Aggregate;
use crate::sql::expr::bind::{Binder, Part};
use crate::sql::expr::func::AggregateFn;

/// What [`query`](super::query) made of a query before the `GROUP BY`: whether it is
/// an aggregate query, its select items, its `WHERE`, and for a `SELECT DISTINCT` the
/// collation each result column is compared by.
pub(super) struct Before {
    pub(super) grouped: bool,
    pub(super) output: Vec<Output>,
    pub(super) filter: Option<Bound>,
    pub(super) distinct: Option<Vec<Option<String>>>,
}

/// Plans the rest of `block`, an aggregate query or a `SELECT DISTINCT`, on `source`,
/// with `binder`, which bound what `before` holds; by `choices`, its table scanned
/// whatever its `WHERE` in the reference, and its conditions rewritten where they say
/// (`docs/sql-conditions-plan.md`, section 3).
pub(super) fn planned(
    source: Source,
    binder: Binder<'_>,
    collations: &Collations,
    block: Block<'_>,
    before: Before,
    choices: &Choices,
) -> Result<Node, Error> {
    let Before {
        grouped,
        output,
        filter,
        distinct,
    } = before;
    let Tail {
        mut group,
        order,
        window,
    } = tail(binder, collations, block, grouped)?;
    let table = match &source {
        Source::Table(table, _) if !choices.scanned() => Some(table),
        _ => None,
    };
    let mut filter = filter;
    if choices.rewrites()
        && let Some(group) = &mut group
    {
        conditions::having(group, &mut filter, source.columns().len());
    }
    let picked = conditions::picked(table, collations, filter, choices.rewrites());
    Ok(Node::Query {
        access: in_row_id_order(picked.access),
        filter: picked.filter,
        source,
        output,
        order,
        window,
        group,
        distinct,
    })
}

/// What an aggregate query or a `SELECT DISTINCT` has after its `WHERE`: the grouping
/// of an aggregate query, the sort keys and the window.
pub(super) struct Tail {
    pub(super) group: Option<Group>,
    pub(super) order: Vec<Key>,
    pub(super) window: Option<Window>,
}

/// The keys of the `GROUP BY`, the `HAVING`, the sort keys and the window of `block`,
/// bound by `binder` after the select items and the `WHERE`, over one source's row or a
/// join's (`docs/sql-joins-plan.md`, section 13).
pub(super) fn tail(
    mut binder: Binder<'_>,
    collations: &Collations,
    block: Block<'_>,
    grouped: bool,
) -> Result<Tail, Error> {
    let select = block.select;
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
    let order = order::keys(&mut binder, collations, block.order_by)?;
    let aggregates = binder.take_aggregates();
    let mut binder = binder.without_columns();
    let window = order::window(&mut binder, collations, block.limit)?;
    let group = grouped.then(|| Group {
        keys,
        shown: shown(&aggregates),
        aggregates,
        having,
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
        Access::Index { index, ranges, .. } => Access::Index {
            index,
            ranges,
            ids: Ids::Sorted,
        },
        Access::Made { index, values, .. } => Access::Made {
            index,
            values,
            ids: Ids::Sorted,
        },
        Access::Scan => Access::Scan,
    }
}
