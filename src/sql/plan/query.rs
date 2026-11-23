//! Planning a query (`docs/sql-layer-plan.md`, section 8): one form,
//! `SELECT * FROM system.<name>`, exactly. Every part beyond it is refused, in the
//! order it is written, with its span where it has one. A query planner grows from
//! here.

use sqlparse::Span;
use sqlparse::ast::{Query, SelectItem, TableRef};

use super::Node;
use crate::sql::Error;
use crate::sql::names;

/// `SELECT * FROM system.<name>`, made with no read.
pub(super) fn query(query: &Query) -> Result<Node, Error> {
    let select = &query.select;
    if select.distinct {
        return unsupported("DISTINCT", None);
    }
    if !matches!(select.projection.as_slice(), [SelectItem::Wildcard]) {
        let span = select.projection.iter().find_map(|item| match item {
            SelectItem::Wildcard => None,
            SelectItem::QualifiedWildcard(table) => Some(table.span),
            SelectItem::Expr { expr, .. } => Some(expr.span),
        });
        return unsupported("a column list", span);
    }
    if let Some(second) = select.from.get(1) {
        return unsupported("a second table in FROM", Some(table_span(&second.table)));
    }
    let item = &select.from[0];
    if let Some(join) = item.joins.first() {
        return unsupported("a join", Some(table_span(&join.table)));
    }
    let name = match &item.table {
        TableRef::Subquery { alias, .. } => {
            return unsupported("a subquery in FROM", Some(alias.span));
        }
        TableRef::Table {
            alias: Some(alias), ..
        } => {
            return unsupported("an alias", Some(alias.span));
        }
        TableRef::Table { name, alias: None } => name,
    };
    let Some(schema) = &name.schema else {
        return unsupported("a query on a table of the partition", Some(name.name.span));
    };
    let table = names::system_table(schema, &name.name)?;
    if let Some(selection) = &select.selection {
        return unsupported("WHERE", Some(selection.span));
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
    Ok(Node::SystemScan(table))
}

/// The span of a table in `FROM`: its alias's for a subquery, its name's otherwise.
fn table_span(table: &TableRef) -> Span {
    match table {
        TableRef::Table { name, .. } => name.name.span,
        TableRef::Subquery { alias, .. } => alias.span,
    }
}

fn unsupported(what: &'static str, span: Option<Span>) -> Result<Node, Error> {
    Err(Error::Unsupported { what, span })
}
