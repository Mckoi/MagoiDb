//! Planning a write (`docs/sql-writes-plan.md`): `INSERT`, `UPDATE` and `DELETE` on one
//! table of the partition, the target. Every name is resolved and every expression
//! bound and typed here, before a row is read; the executor then gathers what the
//! statement writes and applies it with one batch call on `tables`.
//!
//! **The type of a stored value** (section 7): a value's type is its column's, or it is
//! an untyped NULL. Nothing converts, an INTEGER into a REAL column included; `CAST` is
//! the conversion. A NULL for a NOT NULL column is `tables`' refusal, when the
//! statement runs.
//!
//! **The order of refusals.** What is not run first, reading nothing: a write's
//! `ORDER BY` and `LIMIT`, a source query's parts, then the forms of every expression
//! in the order written. Then the target. Then the column list of an `INSERT`, or the
//! assignments of an `UPDATE`, each column and then its value, from left to right.
//! Then the `WHERE`. A value no parameter used is refused last, by the dispatch.

use sqlparse::Span;
use sqlparse::ast::{
    Delete, Expr, Ident, Insert, InsertSource, Limit, OrderByItem, QualifiedName, Query,
    SelectItem, Update,
};

use super::{Access, Node, Output, Rows, Target, index, query};
use crate::magoi::Connector;
use crate::model::tables::{Collations, Column, Table, Tx, Type, Value};
use crate::sql::expr::Bound;
use crate::sql::expr::bind::{Binder, check_supported};
use crate::sql::params::Uses;
use crate::sql::{Error, NameError, Params, names};

/// Plans an `INSERT`, whose text is `text`.
pub(super) fn insert<C: Connector>(
    tx: &Tx<C>,
    text: &str,
    insert: &Insert,
    params: &Params,
    uses: &mut Uses,
) -> Result<Node, Error> {
    match &insert.source {
        InsertSource::Values(rows) => {
            for expr in rows.iter().flatten() {
                check_supported(expr)?;
            }
        }
        InsertSource::Query(query) => query::check(query)?,
    }
    let table = target(tx, &insert.table)?;
    let places = column_list(&table, &insert.columns)?;
    let columns = table.columns();
    let rows = match &insert.source {
        InsertSource::Values(values) => {
            // An expression of `VALUES` names no column.
            let mut binder = Binder::new(tx.db().collations(), &[], table.name(), params, uses);
            let mut rows = Vec::with_capacity(values.len());
            for row in values {
                if row.len() != places.len() {
                    return Err(Error::Invalid {
                        what: "a row of VALUES does not have a value for each column",
                        span: span_of(row.iter().map(|e| e.span)),
                    });
                }
                let mut bound = vec![Bound::Const(Value::Null); columns.len()];
                for (&p, expr) in places.iter().zip(row) {
                    let typed = binder.bind(expr).map_err(|e| *e)?;
                    check_stored(&columns[p], typed.ty, expr.span)?;
                    bound[p] = *typed.bound;
                }
                rows.push(bound);
            }
            Rows::Values(rows)
        }
        InsertSource::Query(source) => {
            let node = query::checked(tx, text, source, params, uses)?;
            let Node::Query { output, .. } = &node else {
                unreachable!("a query plans as a query");
            };
            let spans = output_spans(source, output, insert.table.name.span);
            if output.len() != places.len() {
                return Err(Error::Invalid {
                    what: "the query does not give a value for each column",
                    span: insert.table.name.span,
                });
            }
            let mut taken = vec![None; columns.len()];
            for (i, (&p, out)) in places.iter().zip(output).enumerate() {
                check_stored(&columns[p], out.ty, spans[i])?;
                taken[p] = Some(i);
            }
            Rows::Query {
                query: Box::new(node),
                places: taken,
            }
        }
    };
    Ok(Node::Insert {
        table: Target(table),
        rows,
    })
}

/// Plans an `UPDATE`.
pub(super) fn update<C: Connector>(
    tx: &Tx<C>,
    update: &Update,
    params: &Params,
    uses: &mut Uses,
) -> Result<Node, Error> {
    check_order_limit(&update.order_by, update.limit.as_ref())?;
    for assignment in &update.assignments {
        check_supported(&assignment.value)?;
    }
    if let Some(selection) = &update.selection {
        check_supported(selection)?;
    }
    let table = target(tx, &update.table)?;
    let columns = table.columns();
    let mut binder = Binder::new(tx.db().collations(), columns, table.name(), params, uses);
    let mut set: Vec<(String, Bound)> = Vec::with_capacity(update.assignments.len());
    for assignment in &update.assignments {
        let ident = &assignment.column;
        let p = names::column(columns, ident)?;
        let name = columns[p].name();
        if set.iter().any(|(n, _)| n == name) {
            return Err(Error::name(
                NameError::DuplicateColumn,
                &ident.name,
                ident.span,
            ));
        }
        let typed = binder.bind(&assignment.value).map_err(|e| *e)?;
        check_stored(&columns[p], typed.ty, assignment.value.span)?;
        set.push((name.to_string(), *typed.bound));
    }
    let collations = tx.db().collations();
    let (access, filter) = selection(&table, collations, &mut binder, update.selection.as_ref())?;
    Ok(Node::Update {
        table: Target(table.clone()),
        access,
        filter,
        set,
    })
}

/// Plans a `DELETE`.
pub(super) fn delete<C: Connector>(
    tx: &Tx<C>,
    delete: &Delete,
    params: &Params,
    uses: &mut Uses,
) -> Result<Node, Error> {
    check_order_limit(&delete.order_by, delete.limit.as_ref())?;
    if let Some(selection) = &delete.selection {
        check_supported(selection)?;
    }
    let table = target(tx, &delete.table)?;
    let columns = table.columns();
    let mut binder = Binder::new(tx.db().collations(), columns, table.name(), params, uses);
    let collations = tx.db().collations();
    let (access, filter) = selection(&table, collations, &mut binder, delete.selection.as_ref())?;
    Ok(Node::Delete {
        table: Target(table.clone()),
        access,
        filter,
    })
}

/// A write's `ORDER BY` and `LIMIT`, refused as a query's are: the layer has no sort,
/// and a `LIMIT` alone would take the rows in the order of the read.
fn check_order_limit(order_by: &[OrderByItem], limit: Option<&Limit>) -> Result<(), Error> {
    if let Some(first) = order_by.first() {
        return Err(Error::Unsupported {
            what: "ORDER BY",
            span: Some(first.expr.span),
        });
    }
    if let Some(limit) = limit {
        return Err(Error::Unsupported {
            what: "LIMIT",
            span: Some(limit.count.span),
        });
    }
    Ok(())
}

/// The table of the partition a write names: a qualifier is [`NameError::NoSchema`],
/// or [`Error::Invalid`] for `system`; a name that finds nothing [`NameError::NoTable`].
fn target<C: Connector>(tx: &Tx<C>, name: &QualifiedName) -> Result<Table, Error> {
    let ident = names::unqualified(name)?;
    names::table(tx, ident)?.ok_or_else(|| Error::name(NameError::NoTable, &ident.name, ident.span))
}

/// The positions, among the table's columns, that an `INSERT`'s values go to, in the
/// order given: every column with no list; else each name of the list, found by the
/// rule of names, none twice ([`NameError::DuplicateColumn`]), and none left out that is
/// NOT NULL ([`Error::Invalid`], at the list).
fn column_list(table: &Table, list: &[Ident]) -> Result<Vec<usize>, Error> {
    let columns = table.columns();
    if list.is_empty() {
        return Ok((0..columns.len()).collect());
    }
    let mut places = Vec::with_capacity(list.len());
    for ident in list {
        let p = names::column(columns, ident)?;
        if places.contains(&p) {
            return Err(Error::name(
                NameError::DuplicateColumn,
                &ident.name,
                ident.span,
            ));
        }
        places.push(p);
    }
    let left_out = |(i, c): &(usize, &Column)| !c.is_nullable() && !places.contains(i);
    if columns.iter().enumerate().any(|c| left_out(&c)) {
        return Err(Error::Invalid {
            what: "the column list leaves out a column that is NOT NULL",
            span: span_of(list.iter().map(|i| i.span)),
        });
    }
    Ok(places)
}

/// A write's `WHERE`, bound as a query's is, and the read it gives: through an index
/// where the same `WHERE` in a query reads through one, else a scan.
fn selection(
    table: &Table,
    collations: &Collations,
    binder: &mut Binder<'_>,
    selection: Option<&Expr>,
) -> Result<(Access, Option<Bound>), Error> {
    let Some(selection) = selection else {
        return Ok((Access::Scan, None));
    };
    let filter = query::selection_of(binder, selection)?;
    Ok(index::pick(table, collations, filter))
}

/// Refuses a value of type `ty` for `column`: a value is of its column's type, or an
/// untyped NULL ([`Error::Type`], at `span`).
fn check_stored(column: &Column, ty: Option<Type>, span: Span) -> Result<(), Error> {
    match ty {
        Some(ty) if ty != column.ty() => Err(Error::Type {
            what: value_for(column.ty()),
            found: vec![Some(ty)],
            span,
        }),
        _ => Ok(()),
    }
}

/// What a column of type `ty` takes, as a type error names it.
fn value_for(ty: Type) -> &'static str {
    match ty {
        Type::Integer => "a value for an INTEGER column",
        Type::Real => "a value for a REAL column",
        Type::Boolean => "a value for a BOOLEAN column",
        Type::Text => "a value for a TEXT column",
        Type::Blob => "a value for a BLOB column",
    }
}

/// The span from the first of `spans` to the last.
fn span_of(spans: impl Iterator<Item = Span>) -> Span {
    let mut spans = spans;
    let first = spans.next().expect("a row or a list of at least one");
    let last = spans.last().unwrap_or(first);
    Span::new(first.start, last.end)
}

/// The span of each result column of a source query, for a type error: the select
/// item's expression, or for a column of `*` or `t.*`, `star`, the target's name.
fn output_spans(query: &Query, output: &[Output], star: Span) -> Vec<Span> {
    let star_columns = {
        let items = query.select.projection.len();
        let exprs = query
            .select
            .projection
            .iter()
            .filter(|i| matches!(i, SelectItem::Expr { .. }))
            .count();
        // Each `*` gives every column of the source.
        (output.len() - exprs)
            .checked_div(items - exprs)
            .unwrap_or(0)
    };
    let mut spans = Vec::with_capacity(output.len());
    for item in &query.select.projection {
        match item {
            SelectItem::Expr { expr, .. } => spans.push(expr.span),
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                spans.extend(std::iter::repeat_n(star, star_columns));
            }
        }
    }
    spans
}
