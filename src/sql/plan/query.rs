//! Planning a query (`docs/sql-expressions-plan.md`, sections 2, 3 and 11): one
//! `SELECT` on one table of the partition or one system table, with select items of
//! `*`, `t.*` and expressions, an optional `WHERE`, and an optional `ORDER BY`,
//! `LIMIT` and `OFFSET` ([`order`], `docs/sql-order-limit-plan.md`). Its rows are read
//! through an index if the `WHERE` names an indexed column as [`index`] says, or if an
//! index holds the order of a `LIMIT`'s keys, and by a scan of every row otherwise
//! (`docs/index-picking-plan.md`).
//!
//! **An aggregate query and `SELECT DISTINCT`** (`docs/sql-aggregates-plan.md`): a
//! query with a `GROUP BY` or an aggregate in a select item is an aggregate query, and
//! its select items, `HAVING` and sort keys read a group row. It and a `SELECT
//! DISTINCT` are planned here up to the `WHERE`, and then by [`group`].
//!
//! **A join** (`docs/sql-joins-plan.md`): `FROM` is read as a flat list of sources, each
//! joined to everything written before it. A query of one source is planned here as it
//! always was; one of several by [`join`](super::join), which takes the same items, the
//! same `WHERE` and the same tail over the joined row.
//!
//! **A compound** (`docs/sql-union-plan.md`): each `SELECT` of a `UNION` is planned here
//! as a [`Block`] with no tail, by [`union`](super::union), which settles the result's
//! columns and plans the tail over them.
//!
//! **The order of refusals.** What is not supported, by a walk that reads nothing:
//! the parts of the query in the order written (in `FROM`, each source's table and kind
//! of join), then the forms of its expressions, the select items', each
//! `ON`'s, the `WHERE`'s, the `GROUP BY`'s (a position among them, at its item), the
//! `HAVING`'s (on a query that groups nothing, the `HAVING` itself), the `ORDER BY`
//! items' (a position among them, at its item), the `LIMIT`'s and the `OFFSET`'s, an
//! aggregate refused where none may stand. Then every table, from left to right, and
//! then a second source of one name. Then the select items, each `ON`, the `WHERE`, each
//! key of the `GROUP BY`, the `HAVING` and each sort key, bound from left to right; then
//! the `LIMIT` and the `OFFSET`. A value no parameter used is refused last, by the
//! dispatch. For a compound: the walk over each arm, its parts and then its forms, from
//! left to right, then the tail's forms (an aggregate refused in its sort keys); then
//! each arm planned whole, from left to right; then the number of columns, the first
//! arm that differs; then each result column from left to right, its type and then its
//! collation; then the sort keys and the window.

use sqlparse::Span;
use sqlparse::ast::{
    Expr, ExprKind, Ident, JoinKind, Limit, OrderByItem, QualifiedName, Query, Select, SelectItem,
    TableRef,
};

use super::index::Picked;
use super::join::{Joined, Written};
use super::{Access, Cx, Node, Output, Planned, Source, group, index, join, order, union};
use crate::magoi::Connector;
use crate::model::tables::{Collations, Column, DEFAULT_COLLATION, Tx, Type};
use crate::sql::expr::Bound;
use crate::sql::expr::bind::{Alias, Around, Binder, Origin, Part, Place, check_supported};
use crate::sql::params::Uses;
use crate::sql::{Error, NameError, names};

/// Plans `query`, a statement's, in `cx`, marking the values used in `uses`.
pub(super) fn query<C: Connector>(
    cx: &Cx<'_, C>,
    query: &Query,
    uses: &mut Uses,
) -> Result<Node, Error> {
    let grouped = check(query)?;
    checked(cx, query, grouped, Around::Nothing(uses))
}

/// Refuses what the layer does not run in `query`, reading nothing: its parts in the
/// order written, then the forms of its expressions, a subquery in them checked whole
/// where it stands; for a compound (`docs/sql-union-plan.md`, section 5), each arm's
/// parts and then its forms, from left to right, then the tail's forms. Gives whether
/// its first `SELECT` is an aggregate query: one with a `GROUP BY`, or an aggregate in a
/// select item.
pub(in crate::sql) fn check(query: &Query) -> Result<bool, Error> {
    check_parts(&query.select)?;
    let grouped = check_forms(&query.select)?;
    for compound in &query.compounds {
        check_parts(&compound.select)?;
        check_forms(&compound.select)?;
    }
    let place = if !query.compounds.is_empty() {
        Place::CompoundOrder
    } else if grouped {
        Place::Aggregates
    } else {
        Place::PlainOrder
    };
    order::check_forms(&query.order_by, query.limit.as_ref(), place)?;
    Ok(grouped)
}

/// Plans `query`, which [`check`] has let through and found `grouped` or not, with
/// `around` it.
pub(super) fn checked<C: Connector>(
    cx: &Cx<'_, C>,
    query: &Query,
    grouped: bool,
    around: Around<'_>,
) -> Result<Node, Error> {
    Ok(checked_with_spans(cx, query, grouped, around)?.node)
}

/// One `SELECT` and the tail it is planned with: a query's own, or none for an arm of a
/// compound (`docs/sql-union-plan.md`, section 5).
#[derive(Clone, Copy)]
pub(super) struct Block<'q> {
    pub(super) select: &'q Select,
    pub(super) order_by: &'q [OrderByItem],
    pub(super) limit: Option<&'q Limit>,
}

impl<'q> Block<'q> {
    /// The block of a query of one `SELECT`: its `SELECT` and its own tail.
    fn of(query: &'q Query) -> Self {
        Self {
            select: &query.select,
            order_by: &query.order_by,
            limit: query.limit.as_ref(),
        }
    }
}

/// [`checked`], and for each result column where its collation comes from and the span
/// of its select item's expression, `None` for a column of `*` or `t.*`: what an
/// `INSERT` refuses a type at. A compound is handed on whole to [`union::planned`], so
/// that this frame, which sits under every level of a subquery, holds nothing of it.
pub(super) fn checked_with_spans<C: Connector>(
    cx: &Cx<'_, C>,
    query: &Query,
    grouped: bool,
    around: Around<'_>,
) -> Result<Planned, Error> {
    if !query.compounds.is_empty() {
        return union::planned(cx, query, around);
    }
    planned(cx, Block::of(query), grouped, around)
}

/// Plans `block`, one `SELECT` with its tail, found `grouped` or not, with `around` it:
/// what [`checked_with_spans`] gives.
pub(super) fn planned<C: Connector>(
    cx: &Cx<'_, C>,
    block: Block<'_>,
    grouped: bool,
    around: Around<'_>,
) -> Result<Planned, Error> {
    let tx = cx.tx;
    let text = cx.text;
    let mut around = around;
    let written = sources(cx, block.select, &mut around)?;
    if written.len() > 1 {
        return join::planned(cx, block, grouped, written, around);
    }
    let Written {
        source,
        goes_by,
        name: star,
        ..
    } = written.into_iter().next().expect("FROM has a source");
    let select = block.select;
    let columns = source.columns();
    let collations = tx.db().collations();
    let mut binder = Binder::new(collations, &columns, &goes_by, cx.params, around, cx);
    if grouped {
        binder.grouping();
    }
    let mut made = Made::new(select);
    let scopes = [Star {
        goes_by: &goes_by,
        start: 0,
        len: columns.len(),
        span: star,
    }];
    binder.part(Part::Item);
    for item in &select.projection {
        items(
            &mut binder,
            collations,
            text,
            &columns,
            &scopes,
            item,
            &mut made,
        )?;
    }
    binder.part(Part::Where);
    let filter = match &select.selection {
        Some(selection) => Some(selection_of(&mut binder, selection)?),
        None => None,
    };
    let spans = std::mem::take(&mut made.spans);
    let origins = std::mem::take(&mut made.origins);
    let scanned = cx.choices.scanned();
    if grouped || made.distinct.is_some() {
        let before = group::Before {
            grouped,
            output: made.output,
            filter,
            distinct: made.distinct,
        };
        let node = group::planned(source, binder, collations, block, before, scanned)?;
        return Ok(Planned {
            node,
            origins,
            spans,
        });
    }
    binder.part(Part::Having);
    let keys = order::keys(&mut binder, collations, block.order_by)?;
    let mut binder = binder.without_columns();
    let window = order::window(&mut binder, collations, block.limit)?;
    // A system table has no index, and is always scanned; so is every table of the
    // reference.
    let table = match &source {
        Source::Table(table, _) if !scanned => Some(table),
        _ => None,
    };
    let picked = match (table, filter) {
        (Some(table), Some(filter)) => index::pick(table, collations, filter),
        (_, filter) => Picked {
            access: Access::Scan,
            filter,
            fixed: Vec::new(),
        },
    };
    let (access, filter, order) = order::access(table, collations, picked, keys, window);
    let node = Node::Query {
        source,
        access,
        filter,
        output: made.output,
        order,
        window,
        group: None,
        distinct: None,
    };
    Ok(Planned {
        node,
        origins,
        spans,
    })
}

/// A `WHERE`, of a query or a write, bound: BOOLEAN or an untyped NULL, else
/// [`Error::Type`].
pub(super) fn selection_of(binder: &mut Binder<'_>, selection: &Expr) -> Result<Bound, Error> {
    let typed = binder.bind(selection).map_err(|e| *e)?;
    if !matches!(typed.ty, None | Some(Type::Boolean)) {
        return Err(Error::Type {
            what: "`WHERE` takes a BOOLEAN",
            found: vec![typed.ty],
            span: selection.span,
        });
    }
    Ok(*typed.bound)
}

/// `FROM` as a flat list (`docs/sql-joins-plan.md`, section 3): each item's table, then
/// its joins in order, then the next item; each with how it is joined to everything
/// written before it, a `FULL` join as `None`, and its `ON`.
pub(in crate::sql) fn flat(select: &Select) -> Vec<(&TableRef, Option<Joined>, Option<&Expr>)> {
    let mut flat = Vec::new();
    for (i, item) in select.from.iter().enumerate() {
        let joined = if i == 0 { Joined::First } else { Joined::Comma };
        flat.push((&item.table, Some(joined), None));
        for join in &item.joins {
            let joined = match join.kind {
                JoinKind::Inner => Some(Joined::Inner),
                JoinKind::Left => Some(Joined::Left),
                JoinKind::Right => Some(Joined::Right),
                JoinKind::Cross => Some(Joined::Cross),
                JoinKind::Full => None,
            };
            flat.push((&join.table, joined, join.on.as_ref()));
        }
    }
    flat
}

/// Refuses the first part of `select` the layer does not run, in the order written: in
/// `FROM`, each source's table, a subquery there checked whole in its place, and kind of
/// join (`FULL`).
fn check_parts(select: &Select) -> Result<(), Error> {
    for (table, joined, _) in flat(select) {
        if let TableRef::Subquery { subquery, .. } = table {
            check(subquery)?;
        }
        if joined.is_none() {
            return unsupported("FULL JOIN", Some(table_span(table)));
        }
    }
    Ok(())
}

/// Refuses the first form of expression the layer does not run: in the select items,
/// each `ON`, the `WHERE`, the `GROUP BY` and the `HAVING`, in that order. Gives whether
/// the query is an aggregate query, which a `HAVING` needs: on any other it is refused,
/// at its expression, before its forms are walked. An `ON` takes no aggregate, as a
/// `GROUP BY` takes none.
pub(super) fn check_forms(select: &Select) -> Result<bool, Error> {
    let mut grouped = !select.group_by.is_empty();
    for item in &select.projection {
        if let SelectItem::Expr { expr, .. } = item {
            grouped |= check_supported(expr, Place::Aggregates)?;
        }
    }
    for (_, _, on) in flat(select) {
        if let Some(on) = on {
            check_supported(on, Place::Elsewhere)?;
        }
    }
    if let Some(selection) = &select.selection {
        check_supported(selection, Place::Where)?;
    }
    for key in &select.group_by {
        order::check_position(key, "a column's position in GROUP BY")?;
        check_supported(key, Place::Elsewhere)?;
    }
    if let Some(having) = &select.having {
        if !grouped {
            return Err(Error::Invalid {
                what: "`HAVING` in a query with no `GROUP BY` and no aggregate in its select items",
                span: having.span,
            });
        }
        check_supported(having, Place::Aggregates)?;
    }
    Ok(grouped)
}

/// Every source of `FROM` in the order written, each table found and each subquery
/// planned from left to right, a subquery seeing nothing outside itself and the
/// statement's uses through `around`; then a source that goes by the name an earlier one
/// goes by, without regard to ASCII case, refused at its alias, or at its name if it has
/// none.
fn sources<'q, C: Connector>(
    cx: &Cx<'_, C>,
    select: &'q Select,
    around: &mut Around<'_>,
) -> Result<Vec<Written<'q>>, Error> {
    let mut written = Vec::new();
    for (table, joined, on) in flat(select) {
        let joined = joined.expect("check_parts refuses a FULL join");
        let (name, alias) = match table {
            TableRef::Table { name, alias } => (name, alias),
            TableRef::Subquery { subquery, alias } => {
                let source = derived(cx, subquery, alias, around.uses())?;
                written.push(Written {
                    source,
                    goes_by: alias.name.to_string(),
                    name: alias.span,
                    at: alias.span,
                    joined,
                    on,
                });
                continue;
            }
        };
        let source = source(cx.tx, name, alias.as_ref())?;
        let (goes_by, at) = match alias {
            Some(alias) => (alias.name.to_string(), alias.span),
            None => (source.name().to_string(), name.name.span),
        };
        written.push(Written {
            source,
            goes_by,
            name: name.name.span,
            at,
            joined,
            on,
        });
    }
    for (i, w) in written.iter().enumerate() {
        if names::taken(&w.goes_by, written[..i].iter().map(|e| e.goes_by.as_str())) {
            return Err(Error::Invalid {
                what: "two tables of one name in FROM: give one an alias",
                span: w.at,
            });
        }
    }
    Ok(written)
}

/// A subquery in `FROM`, `query` by the name `alias` (`docs/sql-subqueries-plan.md`,
/// section 10): planned whole in its place, with nothing around it, its parameters bound
/// once; its columns its result columns, each of its result column's type, an untyped
/// NULL refused at its select item, and for TEXT its item's collation, as a sort key of
/// it would take it from a column or a written `COLLATE`, or none.
fn derived<C: Connector>(
    cx: &Cx<'_, C>,
    query: &Query,
    alias: &Ident,
    uses: &mut Uses,
) -> Result<Source, Error> {
    let grouped = check(query)?;
    let Planned {
        node,
        origins,
        spans,
    } = checked_with_spans(cx, query, grouped, Around::Nothing(uses))?;
    let mut columns = Vec::with_capacity(origins.len());
    for (i, output) in node.output().iter().enumerate() {
        let Some(ty) = output.ty else {
            return Err(Error::Invalid {
                what: "a column of no type in a subquery in FROM: write a CAST",
                span: spans[i].unwrap_or(alias.span),
            });
        };
        let column = Column::new(&output.name, ty);
        let column = match &origins[i] {
            Some(Origin::Column(name) | Origin::Written { name, .. }) if ty == Type::Text => {
                column.collate(name)
            }
            _ => column,
        };
        columns.push(column);
    }
    let id = uses.next_subquery();
    Ok(Source::Derived(Box::new(super::Derived {
        name: alias.name.to_string(),
        columns,
        id,
        node,
    })))
}

/// The table `name` names: with no qualifier, a table of the partition; with
/// `system`, a system table; any other qualifier is [`NameError::NoSchema`]. In
/// expressions it goes by its alias if it has one, else by its stored name; the alias
/// is kept as written, for the text of an `EXPLAIN`.
fn source<C: Connector>(
    tx: &Tx<C>,
    name: &QualifiedName,
    alias: Option<&Ident>,
) -> Result<Source, Error> {
    let alias = alias.map(|alias| alias.name.clone());
    if let Some(schema) = &name.schema {
        return Ok(Source::System(
            names::system_table(schema, &name.name)?,
            alias,
        ));
    }
    match names::table(tx, &name.name)? {
        Some(table) => Ok(Source::Table(table, alias)),
        None => {
            let ident = &name.name;
            Err(Error::name(NameError::NoTable, &ident.name, ident.span))
        }
    }
}

/// What the select items make: the result columns; for `SELECT DISTINCT`, the
/// collation each result column is compared by; and for each result column where its
/// collation comes from and its item's span, `None` for `*`'s. Every item named with `AS`
/// is kept as an [`Alias`] in the binder, for the parts that can name one.
pub(super) struct Made {
    pub(super) output: Vec<Output>,
    pub(super) distinct: Option<Vec<Option<String>>>,
    pub(super) origins: Vec<Option<Origin>>,
    pub(super) spans: Vec<Option<Span>>,
}

impl Made {
    pub(super) fn new(select: &Select) -> Self {
        Self {
            output: Vec::new(),
            distinct: select.distinct.then(Vec::new),
            origins: Vec::new(),
            spans: Vec::new(),
        }
    }
}

/// A source as `*` and `t.*` read it: the name it goes by, where its columns start among
/// those bound against and how many, and the span a collation of its columns that the
/// handle lacks is refused at, its table's name.
pub(super) struct Star<'a> {
    pub(super) goes_by: &'a str,
    pub(super) start: usize,
    pub(super) len: usize,
    pub(super) span: Span,
}

/// The result columns of one select item, pushed to `made`; an item named with `AS`,
/// kept by the binder; and for `SELECT DISTINCT` the collation of
/// each, as a sort key's: written, else a column's own, else `binary`. `columns` are the
/// sources' side by side, and `stars` each source as `*` reads it.
pub(super) fn items(
    binder: &mut Binder<'_>,
    collations: &Collations,
    text: &str,
    columns: &[Column],
    stars: &[Star<'_>],
    item: &SelectItem,
    made: &mut Made,
) -> Result<(), Error> {
    match item {
        SelectItem::Wildcard => {
            for star in stars {
                all(collations, columns, star, star.span, made)?;
            }
        }
        SelectItem::QualifiedWildcard(table) => {
            let s = names::qualifier(table, stars.iter().map(|s| s.goes_by))?;
            all(collations, columns, &stars[s], table.span, made)?;
        }
        SelectItem::Expr { expr, alias } => {
            let before = binder.aggregate_count();
            let typed = binder.bind(expr).map_err(|e| *e)?;
            let name = match (alias, &*typed.bound) {
                (Some(alias), _) => alias.name.to_string(),
                // A column item is bound to its column, whose stored name it takes.
                (None, Bound::Column(i)) if matches!(expr.kind, ExprKind::Column { .. }) => {
                    columns[*i].name().to_string()
                }
                (None, _) => text_of(text, expr),
            };
            if let Some(distinct) = &mut made.distinct {
                distinct.push(typed.key_collation(collations, expr.span)?);
            }
            let ty = typed.ty;
            made.origins.push(typed.origin());
            let value = match alias {
                Some(alias) => {
                    let value = (*typed.bound).clone();
                    let aggregate = binder.aggregate_count() > before;
                    binder.push_alias(Alias {
                        name: alias.clone(),
                        typed,
                        aggregate,
                    });
                    value
                }
                None => *typed.bound,
            };
            made.output.push(Output { name, ty, value });
            made.spans.push(Some(expr.span));
        }
    }
    Ok(())
}

/// Every column of the source `star` reads, in order, as `*` gives them, pushed to
/// `made`; for `SELECT DISTINCT`, each TEXT one's collation, one the handle lacks
/// refused at `span`.
fn all(
    collations: &Collations,
    columns: &[Column],
    star: &Star<'_>,
    span: Span,
    made: &mut Made,
) -> Result<(), Error> {
    let of = &columns[star.start..star.start + star.len];
    for (i, column) in of.iter().enumerate() {
        if let Some(distinct) = &mut made.distinct {
            let collation = match column.ty() {
                Type::Text => {
                    let name = column.collation().unwrap_or(DEFAULT_COLLATION);
                    if !collations.contains(name) {
                        return Err(Error::name(NameError::NoCollation, name, span));
                    }
                    Some(name.to_string())
                }
                _ => None,
            };
            distinct.push(collation);
        }
        made.output.push(Output {
            name: column.name().to_string(),
            ty: Some(column.ty()),
            value: Bound::Column(star.start + i),
        });
        // A stored table's TEXT column always has a collation; a subquery's in `FROM` may
        // have none.
        let origin = match (column.ty(), column.collation()) {
            (Type::Text, Some(name)) => Some(Origin::Column(name.to_string())),
            _ => None,
        };
        made.origins.push(origin);
        made.spans.push(None);
    }
    Ok(())
}

/// An expression's text, as written in the statement.
fn text_of(text: &str, expr: &Expr) -> String {
    text.get(expr.span.start..expr.span.end)
        .unwrap_or_default()
        .to_string()
}

/// The span of a table in `FROM`: its alias's for a subquery, its name's otherwise.
pub(super) fn table_span(table: &TableRef) -> Span {
    match table {
        TableRef::Table { name, .. } => name.name.span,
        TableRef::Subquery { alias, .. } => alias.span,
    }
}

fn unsupported(what: &'static str, span: Option<Span>) -> Result<(), Error> {
    Err(Error::Unsupported { what, span })
}
