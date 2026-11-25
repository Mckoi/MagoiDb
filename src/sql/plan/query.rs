//! Planning a query (`docs/sql-expressions-plan.md`, sections 2, 3 and 11): one
//! `SELECT` on one table of the partition or one system table, with select items of
//! `*`, `t.*` and expressions, and an optional `WHERE`. Its rows are read through an
//! index if the `WHERE` names an indexed column as [`index`] says, and by a scan of
//! every row otherwise (`docs/index-picking-plan.md`).
//!
//! **The order of refusals.** What is not supported, by a walk that reads nothing:
//! the parts of the query in the order written, then the forms of its expressions,
//! the select items' and then the `WHERE`'s. Then the table. Then the select items and
//! the `WHERE`, each bound from left to right. A value no parameter used is refused
//! last, by the dispatch.

use sqlparse::Span;
use sqlparse::ast::{Expr, ExprKind, QualifiedName, Query, Select, SelectItem, TableRef};

use super::{Access, Node, Output, Source, index};
use crate::magoi::Connector;
use crate::model::tables::{Column, Tx, Type};
use crate::sql::expr::Bound;
use crate::sql::expr::bind::{Binder, check_supported};
use crate::sql::params::Uses;
use crate::sql::{Error, NameError, Params, names};

/// Plans `query`, whose text is `text`, against `tx`, with the values of `params`,
/// marking those used in `uses`.
pub(super) fn query<C: Connector>(
    tx: &Tx<C>,
    text: &str,
    query: &Query,
    params: &Params,
    uses: &mut Uses,
) -> Result<Node, Error> {
    check(query)?;
    checked(tx, text, query, params, uses)
}

/// Refuses what the layer does not run in `query`, reading nothing: its parts in the
/// order written, then the forms of its expressions.
pub(super) fn check(query: &Query) -> Result<(), Error> {
    check_parts(query)?;
    check_forms(&query.select)
}

/// Plans `query`, which [`check`] has let through.
pub(super) fn checked<C: Connector>(
    tx: &Tx<C>,
    text: &str,
    query: &Query,
    params: &Params,
    uses: &mut Uses,
) -> Result<Node, Error> {
    let select = &query.select;
    let TableRef::Table { name, alias } = &select.from[0].table else {
        unreachable!("check_parts refuses a subquery in FROM");
    };
    let source = source(tx, name)?;
    let goes_by = match alias {
        Some(alias) => alias.name.to_string(),
        None => source.name().to_string(),
    };
    let columns = source.columns();
    let mut binder = Binder::new(tx.db().collations(), &columns, &goes_by, params, uses);
    let mut output = Vec::new();
    for item in &select.projection {
        items(&mut binder, text, &columns, &goes_by, item, &mut output)?;
    }
    let filter = match &select.selection {
        Some(selection) => Some(selection_of(&mut binder, selection)?),
        None => None,
    };
    // A system table has no index, and is always scanned.
    let (access, filter) = match (&source, filter) {
        (Source::Table(table), Some(filter)) => index::pick(table, tx.db().collations(), filter),
        (_, filter) => (Access::Scan, filter),
    };
    Ok(Node::Query {
        source,
        access,
        filter,
        output,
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

/// Refuses the first part of the query the layer does not run, in the order written.
fn check_parts(query: &Query) -> Result<(), Error> {
    let select = &query.select;
    if select.distinct {
        return unsupported("DISTINCT", None);
    }
    // `FROM` in the order written: the first item's table, its joins, then a second
    // item.
    let item = &select.from[0];
    if let TableRef::Subquery { alias, .. } = &item.table {
        return unsupported("a subquery in FROM", Some(alias.span));
    }
    if let Some(join) = item.joins.first() {
        return unsupported("a join", Some(table_span(&join.table)));
    }
    if let Some(second) = select.from.get(1) {
        return unsupported("a second table in FROM", Some(table_span(&second.table)));
    }
    if let Some(first) = select.group_by.first() {
        return unsupported("GROUP BY", Some(first.span));
    }
    if let Some(having) = &select.having {
        return unsupported("HAVING", Some(having.span));
    }
    if !query.compounds.is_empty() {
        return unsupported("UNION", None);
    }
    if let Some(first) = query.order_by.first() {
        return unsupported("ORDER BY", Some(first.expr.span));
    }
    if let Some(limit) = &query.limit {
        return unsupported("LIMIT", Some(limit.count.span));
    }
    Ok(())
}

/// Refuses the first form of expression the layer does not run: in the select items,
/// then in the `WHERE`.
fn check_forms(select: &Select) -> Result<(), Error> {
    for item in &select.projection {
        if let SelectItem::Expr { expr, .. } = item {
            check_supported(expr)?;
        }
    }
    if let Some(selection) = &select.selection {
        check_supported(selection)?;
    }
    Ok(())
}

/// The table `name` names: with no qualifier, a table of the partition; with
/// `system`, a system table; any other qualifier is [`NameError::NoSchema`]. In
/// expressions it goes by its alias if it has one, else by its stored name.
fn source<C: Connector>(tx: &Tx<C>, name: &QualifiedName) -> Result<Source, Error> {
    if let Some(schema) = &name.schema {
        return Ok(Source::System(names::system_table(schema, &name.name)?));
    }
    match names::table(tx, &name.name)? {
        Some(table) => Ok(Source::Table(table)),
        None => {
            let ident = &name.name;
            Err(Error::name(NameError::NoTable, &ident.name, ident.span))
        }
    }
}

/// The result columns of one select item, pushed to `output`.
fn items(
    binder: &mut Binder<'_>,
    text: &str,
    columns: &[Column],
    goes_by: &str,
    item: &SelectItem,
    output: &mut Vec<Output>,
) -> Result<(), Error> {
    match item {
        SelectItem::Wildcard => output.extend(all(columns)),
        SelectItem::QualifiedWildcard(table) => {
            names::qualifier(table, goes_by)?;
            output.extend(all(columns));
        }
        SelectItem::Expr { expr, alias } => {
            let typed = binder.bind(expr).map_err(|e| *e)?;
            let name = match (alias, &expr.kind) {
                (Some(alias), _) => alias.name.to_string(),
                (None, ExprKind::Column { name, .. }) => {
                    columns[names::column(columns, name)?].name().to_string()
                }
                (None, _) => text_of(text, expr),
            };
            output.push(Output {
                name,
                ty: typed.ty,
                value: *typed.bound,
            });
        }
    }
    Ok(())
}

/// Every column of the source, in order, as `*` gives them.
fn all(columns: &[Column]) -> impl Iterator<Item = Output> + '_ {
    columns.iter().enumerate().map(|(i, column)| Output {
        name: column.name().to_string(),
        ty: Some(column.ty()),
        value: crate::sql::expr::Bound::Column(i),
    })
}

/// An expression's text, as written in the statement.
fn text_of(text: &str, expr: &Expr) -> String {
    text.get(expr.span.start..expr.span.end)
        .unwrap_or_default()
        .to_string()
}

/// The span of a table in `FROM`: its alias's for a subquery, its name's otherwise.
fn table_span(table: &TableRef) -> Span {
    match table {
        TableRef::Table { name, .. } => name.name.span,
        TableRef::Subquery { alias, .. } => alias.span,
    }
}

fn unsupported(what: &'static str, span: Option<Span>) -> Result<(), Error> {
    Err(Error::Unsupported { what, span })
}
