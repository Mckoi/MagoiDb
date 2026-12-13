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
//! **The order of refusals.** What is not run first, reading nothing: a source query's
//! parts, then the forms of every expression in the order written, an `UPDATE`'s or a
//! `DELETE`'s tail last (`docs/sql-order-limit-plan.md`: a position in `ORDER BY`, at
//! its item), an aggregate in any of them among the forms (`docs/sql-aggregates-plan.md`,
//! section 5: a write's expressions take none). Then the target. Then the column list of an `INSERT`, or the assignments
//! of an `UPDATE`, each column and then its value, from left to right. Then the
//! `WHERE`, then each sort key, then the `LIMIT` and the `OFFSET`. A value no parameter
//! used is refused last, by the dispatch.
//!
//! **A write's tail** takes the rows a query with the same tail would: the window of
//! the rows the `WHERE` keeps, sorted by the keys, or, with no `ORDER BY`, the rows of
//! lowest id. A sort key names the target's columns: there is no select list.
//!
//! **Its two halves** (`docs/sql-planner-form-plan.md`, section 5, "Writes"): every
//! expression is bound first, then the subqueries they hold are given their reads
//! ([`block::finish_exprs`]), then the write's own read is picked.

use sqlparse::Span;
use sqlparse::ast::{
    Delete, Expr, ExprKind, Ident, Insert, InsertSource, Limit, OrderByItem, QualifiedName, Update,
};

use super::block::{self, Done};
use super::choose::Guess;
use super::estimate::{self, Note};
use super::{
    Access, As, Cx, Key, Node, Planned, Rows, Source, Target, Window, conditions, numbers, order,
    query,
};
use crate::engine::Connector;
use crate::model::tables::{Collations, Column, Table, Tx, Type, Value};
use crate::sql::expr::Bound;
use crate::sql::expr::bind::{Around, Binder, Place, check_assigned, check_supported};
use crate::sql::params::Uses;
use crate::sql::{Error, NameError, names};

/// Plans an `INSERT`, in `cx`.
pub(super) fn insert<C: Connector>(
    cx: &Cx<'_, C>,
    insert: &Insert,
    uses: &mut Uses,
) -> Result<Node, Error> {
    let tx = cx.tx;
    let grouped = match &insert.source {
        InsertSource::Values(rows) => {
            for expr in rows.iter().flatten() {
                check_supported(expr, Place::Elsewhere)?;
            }
            false
        }
        InsertSource::Query(query) => query::check(query)?,
    };
    let table = target(tx, &insert.table)?;
    let places = column_list(&table, &insert.columns)?;
    let columns = table.columns();
    let rows = match &insert.source {
        InsertSource::Values(values) => {
            // An expression of `VALUES` names no column.
            let collations = tx.db().collations();
            let mut binder = Binder::new(collations, &[], table.name(), cx.params, uses, cx);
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
                    let typed = binder.stored(expr).map_err(|e| *e)?;
                    check_stored(&columns[p], typed.ty, expr.span)?;
                    bound[p] = *typed.bound;
                }
                rows.push(bound);
            }
            block::finish_exprs(cx, rows.iter_mut().flatten().collect(), &mut Done::new())?;
            Rows::Values(rows)
        }
        InsertSource::Query(source) => {
            let Planned { blocks, spans, .. } =
                query::bound(cx, source, grouped, Around::Nothing(uses))?;
            let output = blocks.output();
            // A column of `*` or `t.*` is refused at the target's name.
            let star = insert.table.name.span;
            let spans: Vec<Span> = spans.into_iter().map(|s| s.unwrap_or(star)).collect();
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
                query: Box::new(block::read(
                    cx,
                    blocks,
                    &mut Done::new(),
                    true,
                    cx.estimate,
                )?),
                places: taken,
            }
        }
    };
    Ok(Node::Insert {
        table: Target(table, super::As::default()),
        rows,
    })
}

/// Plans an `UPDATE`, in `cx`.
pub(super) fn update<C: Connector>(
    cx: &Cx<'_, C>,
    update: &Update,
    uses: &mut Uses,
) -> Result<Node, Error> {
    let tx = cx.tx;
    for assignment in &update.assignments {
        let n = assignment.columns.len();
        check_assigned(&assignment.value, n, Place::Elsewhere)?;
    }
    if let Some(selection) = &update.selection {
        check_supported(selection, Place::Elsewhere)?;
    }
    order::check_forms(&update.order_by, update.limit.as_ref(), Place::Elsewhere)?;
    let table = target(tx, &update.table)?;
    let columns = table.columns();
    let collations = tx.db().collations();
    let mut binder = Binder::new(collations, columns, table.name(), cx.params, uses, cx);
    let mut set: Vec<(String, Bound)> = Vec::with_capacity(update.assignments.len());
    let mut named: Vec<&str> = Vec::with_capacity(update.assignments.len());
    for assignment in &update.assignments {
        // Each column, none named twice in the statement; then the value.
        let mut places = Vec::with_capacity(assignment.columns.len());
        for ident in &assignment.columns {
            let p = names::column(columns, ident)?;
            let name = columns[p].name();
            if named.contains(&name) {
                return Err(Error::name(
                    NameError::DuplicateColumn,
                    &ident.name,
                    ident.span,
                ));
            }
            named.push(name);
            places.push(p);
        }
        let value = &assignment.value;
        for (p, bound) in assigned(&mut binder, columns, &places, value)? {
            set.push((columns[p].name().to_string(), bound));
        }
    }
    let filter = selection(&mut binder, update.selection.as_ref())?;
    let tail = (update.order_by.as_slice(), update.limit.as_ref());
    let (mut order, window) = tail_of(collations, binder, tail)?;
    let mut filter = filter;
    let mut roots: Vec<&mut Bound> = set.iter_mut().map(|(_, b)| b).collect();
    roots.extend(filter.as_mut());
    roots.extend(order.iter_mut().map(|k| &mut k.value));
    block::finish_exprs(cx, roots, &mut Done::new())?;
    let values: Vec<&Bound> = set.iter().map(|(_, value)| value).collect();
    let read = read(cx, &table, filter, (order, window), &values)?;
    let reads = columns_read(cx, &table, &read, &values);
    Ok(Node::Update {
        table: Target(table.clone(), reads),
        access: read.access,
        filter: read.filter,
        set,
        order: read.order,
        window: read.window,
        estimate: read.estimate,
    })
}

/// The columns an `UPDATE` or a `DELETE` of `table` reads (`docs/sql-new-reads-plan.md`,
/// section 13): those its read's filters and sort keys name, and an `UPDATE`'s assigned
/// `values`; every one under the switch off.
fn columns_read<C: Connector>(cx: &Cx<'_, C>, table: &Table, read: &Read, values: &[&Bound]) -> As {
    let mut source = Source::Table(table.clone(), As::default());
    let new_reads = cx.choices.new_reads();
    let on = (new_reads.named, new_reads.alone);
    let (access, filter) = (&read.access, read.filter.as_ref());
    block::name_write(on, &mut source, (access, filter), (values, &read.order));
    match source {
        Source::Table(_, named) => named,
        _ => unreachable!("a write's source is its table"),
    }
}

/// Plans a `DELETE`, in `cx`.
pub(super) fn delete<C: Connector>(
    cx: &Cx<'_, C>,
    delete: &Delete,
    uses: &mut Uses,
) -> Result<Node, Error> {
    let tx = cx.tx;
    if let Some(selection) = &delete.selection {
        check_supported(selection, Place::Elsewhere)?;
    }
    order::check_forms(&delete.order_by, delete.limit.as_ref(), Place::Elsewhere)?;
    let table = target(tx, &delete.table)?;
    let columns = table.columns();
    let collations = tx.db().collations();
    let mut binder = Binder::new(collations, columns, table.name(), cx.params, uses, cx);
    let filter = selection(&mut binder, delete.selection.as_ref())?;
    let tail = (delete.order_by.as_slice(), delete.limit.as_ref());
    let (mut order, window) = tail_of(collations, binder, tail)?;
    let mut filter = filter;
    let mut roots: Vec<&mut Bound> = filter.as_mut().into_iter().collect();
    roots.extend(order.iter_mut().map(|k| &mut k.value));
    block::finish_exprs(cx, roots, &mut Done::new())?;
    let read = read(cx, &table, filter, (order, window), &[])?;
    let reads = columns_read(cx, &table, &read, &[]);
    Ok(Node::Delete {
        table: Target(table.clone(), reads),
        access: read.access,
        filter: read.filter,
        order: read.order,
        window: read.window,
        estimate: read.estimate,
    })
}

/// The values `value` gives the columns at `places` of an `UPDATE`'s assignment, in the
/// order written (`docs/sql-row-values-plan.md`, section 11): for one column the value
/// bound; for several, a row value's elements, each checked against its column at the
/// element, or a row subquery's columns, of as many columns, else [`SUBQUERY_ASSIGNED`] at
/// the value, each a `RowForm::Element` of the one subquery, checked at the subquery.
fn assigned(
    binder: &mut Binder<'_>,
    columns: &[Column],
    places: &[usize],
    value: &Expr,
) -> Result<Vec<(usize, Bound)>, Error> {
    let mut out = Vec::with_capacity(places.len());
    if let [p] = places {
        let typed = binder.stored(value).map_err(|e| *e)?;
        check_stored(&columns[*p], typed.ty, value.span)?;
        out.push((*p, *typed.bound));
        return Ok(out);
    }
    match &value.kind {
        ExprKind::Row(elements) => {
            for (&p, element) in places.iter().zip(elements) {
                let typed = binder.stored(element).map_err(|e| *e)?;
                check_stored(&columns[p], typed.ty, element.span)?;
                out.push((p, *typed.bound));
            }
        }
        ExprKind::Subquery(query) => {
            let refusal = (SUBQUERY_ASSIGNED, value.span);
            let elements =
                (binder.row_subquery(query, places.len(), refusal, value.span)).map_err(|e| *e)?;
            for (&p, typed) in places.iter().zip(elements) {
                check_stored(&columns[p], typed.ty, value.span)?;
                out.push((p, *typed.bound));
            }
        }
        // The walk refuses any other value, and a row of another length.
        _ => {
            return Err(Error::Invalid {
                what: crate::sql::expr::bind::ONE_ASSIGNED,
                span: value.span,
            });
        }
    }
    Ok(out)
}

/// An assignment to several columns of a subquery of another number of columns, at the
/// subquery, once it is planned.
const SUBQUERY_ASSIGNED: &str = "columns assigned a subquery of a different number of columns";

/// How a write reads its rows once its tail is planned.
struct Read {
    access: Access,
    filter: Option<Bound>,
    order: Vec<Key>,
    window: Option<Window>,
    estimate: Note,
}

/// A write's tail: the sort keys bound by `binder`, the target's, then the `LIMIT` and
/// the `OFFSET` bound against no columns with the same parameters.
fn tail_of(
    collations: &Collations,
    mut binder: Binder<'_>,
    (order_by, limit): (&[OrderByItem], Option<&Limit>),
) -> Result<(Vec<Key>, Option<Window>), Error> {
    let keys = order::keys(&mut binder, collations, order_by)?;
    let mut binder = binder.without_columns();
    let window = order::window(&mut binder, collations, limit)?;
    Ok((keys, window))
}

/// A write's read, once its expressions are bound and their subqueries read: through an
/// index where the same `WHERE` in a query reads through one, else a scan, as it always is
/// in the reference; its conditions rewritten as a query's are, where `choices` say
/// (`docs/sql-conditions-plan.md`, section 11); then fitted to the tail, as a query's. Under
/// `EXPLAIN ESTIMATE` it is estimated, the table's length gathered
/// (`docs/sql-estimate-plan.md`, section 8), and `values`, an `UPDATE`'s assignments,
/// costed: an uncorrelated subquery once, a correlated one for each row written.
fn read<C: Connector>(
    cx: &Cx<'_, C>,
    table: &Table,
    filter: Option<Bound>,
    (keys, window): (Vec<Key>, Option<Window>),
    values: &[&Bound],
) -> Result<Read, Error> {
    let (choices, collations) = (cx.choices, cx.tx.db().collations());
    let source = [Source::Table(table.clone(), super::As::default())];
    let gathered = match cx.estimate && choices.estimates() {
        false => None,
        true => Some(numbers::gather(cx, &source)?),
    };
    let lengths = gathered.as_ref().map(|n| n.lengths.clone());
    let guess = (gathered.as_ref()).map(|n| {
        Guess::new(
            &source,
            &[0],
            &n.lengths,
            &n.statistics,
            collations,
            n.tuning,
        )
    });
    let (uncorrelated, per_row) = match guess.is_some() {
        true => {
            let mut roots = (filter.iter())
                .chain(keys.iter().map(|k| &k.value))
                .chain(values.iter().copied());
            let once = estimate::subquery_costs(&mut roots, false);
            (
                once,
                estimate::subquery_costs(&mut values.iter().copied(), true),
            )
        }
        false => (0.0, 0.0),
    };
    let picked = (!choices.scanned()).then_some(table);
    let numbers = guess.as_ref().zip(lengths.as_deref());
    let tail = window.filter(|_| !keys.is_empty()).map(|w| (&keys[..], w));
    // A write has no block, and so no scope's facts (`docs/sql-ordered-reads-plan.md`,
    // section 3).
    let facts = order::Facts::default();
    let picked = conditions::picked(
        cx,
        picked,
        &source[0],
        filter,
        numbers,
        tail,
        (&facts, None),
        None,
    )?;
    let mut estimated = picked.read;
    let scanned = picked.access == Access::Scan;
    let in_order = cx.choices.in_order();
    let made = (in_order.made, in_order.carried);
    let (access, filter, order) = order::access(
        Some(table),
        collations,
        picked,
        keys,
        window,
        &facts,
        made,
        None,
    );
    if !estimated.is_none() && scanned && access != Access::Scan {
        estimated.through_whole_index(cx.choices.tuned());
    }
    let estimate = block::write_estimate(estimated, &order, window, uncorrelated, per_row);
    Ok(Read {
        access,
        filter,
        order,
        window,
        estimate,
    })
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

/// A write's `WHERE`, bound as a query's is.
fn selection(binder: &mut Binder<'_>, selection: Option<&Expr>) -> Result<Option<Bound>, Error> {
    match selection {
        Some(selection) => Ok(Some(query::selection_of(binder, selection)?)),
        None => Ok(None),
    }
}

/// Refuses a value of type `ty` for `column`: a value is of its column's type, or an
/// untyped NULL ([`Error::Type`], at `span`).
pub(super) fn check_stored(column: &Column, ty: Option<Type>, span: Span) -> Result<(), Error> {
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
