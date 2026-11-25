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
//! **The order of refusals.** What is not supported, by a walk that reads nothing:
//! the parts of the query in the order written, then the forms of its expressions,
//! the select items', the `WHERE`'s, the `GROUP BY`'s (a position among them, at its
//! item), the `HAVING`'s (on a query that groups nothing, the `HAVING` itself), the
//! `ORDER BY` items' (a position among them, at its item), the `LIMIT`'s and the
//! `OFFSET`'s, an aggregate refused where none may stand. Then the table. Then the
//! select items, the `WHERE`, each key of the `GROUP BY`, the `HAVING` and each sort
//! key, bound from left to right; then the `LIMIT` and the `OFFSET`. A value no
//! parameter used is refused last, by the dispatch.

use sqlparse::Span;
use sqlparse::ast::{Expr, ExprKind, QualifiedName, Query, Select, SelectItem, TableRef};

use super::index::Picked;
use super::{Access, Node, Output, Source, group, index, order};
use crate::magoi::Connector;
use crate::model::tables::{Collations, Column, DEFAULT_COLLATION, Tx, Type};
use crate::sql::expr::Bound;
use crate::sql::expr::bind::{Alias, Binder, Part, Place, check_supported};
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
    let grouped = check(query)?;
    checked(tx, text, query, grouped, params, uses)
}

/// Refuses what the layer does not run in `query`, reading nothing: its parts in the
/// order written, then the forms of its expressions. Gives whether it is an aggregate
/// query: one with a `GROUP BY`, or an aggregate in a select item.
pub(super) fn check(query: &Query) -> Result<bool, Error> {
    check_parts(query)?;
    let grouped = check_forms(&query.select)?;
    let place = if grouped {
        Place::Aggregates
    } else {
        Place::PlainOrder
    };
    order::check_forms(&query.order_by, query.limit.as_ref(), place)?;
    Ok(grouped)
}

/// Plans `query`, which [`check`] has let through and found `grouped` or not.
pub(super) fn checked<C: Connector>(
    tx: &Tx<C>,
    text: &str,
    query: &Query,
    grouped: bool,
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
    let collations = tx.db().collations();
    let mut binder = Binder::new(collations, &columns, &goes_by, params, uses);
    if grouped {
        binder.grouping();
    }
    let mut made = Made {
        output: Vec::new(),
        // The aliased items, kept for the parts that can name one.
        keep_aliases: !query.order_by.is_empty()
            || !select.group_by.is_empty()
            || select.having.is_some(),
        distinct: select.distinct.then(Vec::new),
        star: name.name.span,
    };
    binder.part(Part::Item);
    for item in &select.projection {
        items(
            &mut binder,
            collations,
            text,
            &columns,
            &goes_by,
            item,
            &mut made,
        )?;
    }
    binder.part(Part::Where);
    let filter = match &select.selection {
        Some(selection) => Some(selection_of(&mut binder, selection)?),
        None => None,
    };
    if grouped || made.distinct.is_some() {
        let before = group::Before {
            grouped,
            output: made.output,
            filter,
            distinct: made.distinct,
        };
        return group::planned(source, binder, collations, query, before);
    }
    binder.part(Part::Having);
    let keys = order::keys(&mut binder, collations, &query.order_by)?;
    let mut binder = binder.without_columns();
    let window = order::window(&mut binder, collations, query.limit.as_ref())?;
    // A system table has no index, and is always scanned.
    let table = match &source {
        Source::Table(table) => Some(table),
        Source::System(_) => None,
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
    Ok(Node::Query {
        source,
        access,
        filter,
        output: made.output,
        order,
        window,
        group: None,
        distinct: None,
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
    if !query.compounds.is_empty() {
        return unsupported("UNION", None);
    }
    Ok(())
}

/// Refuses the first form of expression the layer does not run: in the select items,
/// the `WHERE`, the `GROUP BY` and the `HAVING`, in that order. Gives whether the query
/// is an aggregate query, which a `HAVING` needs: on any other it is refused, at its
/// expression, before its forms are walked.
fn check_forms(select: &Select) -> Result<bool, Error> {
    let mut grouped = !select.group_by.is_empty();
    for item in &select.projection {
        if let SelectItem::Expr { expr, .. } = item {
            grouped |= check_supported(expr, Place::Aggregates)?;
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

/// What the select items make: the result columns; whether an item named with `AS` is
/// kept as an [`Alias`] in the binder; for `SELECT DISTINCT`, the collation each result
/// column is compared by; and the span a collation of `*`'s columns is refused at, the
/// table's name.
struct Made {
    output: Vec<Output>,
    keep_aliases: bool,
    distinct: Option<Vec<Option<String>>>,
    star: Span,
}

/// The result columns of one select item, pushed to `made`; an item named with `AS`,
/// kept by the binder if `made` says so; and for `SELECT DISTINCT` the collation of
/// each, as a sort key's: written, else a column's own, else `binary`.
fn items(
    binder: &mut Binder<'_>,
    collations: &Collations,
    text: &str,
    columns: &[Column],
    goes_by: &str,
    item: &SelectItem,
    made: &mut Made,
) -> Result<(), Error> {
    match item {
        SelectItem::Wildcard => all(collations, columns, made.star, made)?,
        SelectItem::QualifiedWildcard(table) => {
            names::qualifier(table, goes_by)?;
            all(collations, columns, table.span, made)?;
        }
        SelectItem::Expr { expr, alias } => {
            let before = binder.aggregate_count();
            let typed = binder.bind(expr).map_err(|e| *e)?;
            let name = match (alias, &expr.kind) {
                (Some(alias), _) => alias.name.to_string(),
                (None, ExprKind::Column { name, .. }) => {
                    columns[names::column(columns, name)?].name().to_string()
                }
                (None, _) => text_of(text, expr),
            };
            if let Some(distinct) = &mut made.distinct {
                distinct.push(typed.key_collation(collations, expr.span)?);
            }
            let ty = typed.ty;
            let value = match alias {
                Some(alias) if made.keep_aliases => {
                    let value = (*typed.bound).clone();
                    let aggregate = binder.aggregate_count() > before;
                    binder.push_alias(Alias {
                        name: alias.clone(),
                        typed,
                        aggregate,
                    });
                    value
                }
                _ => *typed.bound,
            };
            made.output.push(Output { name, ty, value });
        }
    }
    Ok(())
}

/// Every column of the source, in order, as `*` gives them, pushed to `made`; for
/// `SELECT DISTINCT`, each TEXT one's collation, one the handle lacks refused at `span`.
fn all(
    collations: &Collations,
    columns: &[Column],
    span: Span,
    made: &mut Made,
) -> Result<(), Error> {
    for (i, column) in columns.iter().enumerate() {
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
            value: Bound::Column(i),
        });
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
fn table_span(table: &TableRef) -> Span {
    match table {
        TableRef::Table { name, .. } => name.name.span,
        TableRef::Subquery { alias, .. } => alias.span,
    }
}

fn unsupported(what: &'static str, span: Option<Span>) -> Result<(), Error> {
    Err(Error::Unsupported { what, span })
}
