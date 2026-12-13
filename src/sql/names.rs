//! Names (`docs/sql-layer-plan.md`, section 4): the rule that matches a name as
//! written against stored names, and every lookup the layer makes. Nothing else in the
//! layer reads the catalog, and no lookup of a name reads every table's schema: only
//! [`schemas`], for a system table's rows, does.
//!
//! - **A quoted name matches exactly.**
//! - **An unquoted name matches without regard to ASCII case.** A stored name spelled
//!   exactly as written is taken; otherwise the one stored name that matches, and
//!   several are [`NameError::Ambiguous`].
//! - **A new name** must not equal a stored name of its kind without regard to ASCII
//!   case, quoted or not, and is stored as written.

use sqlparse::ast::{Ident, QualifiedName};

use super::error::{Error, NameError};
use super::expr::func::{FUNCTIONS, Named};
use super::system::{Schemas, SystemTable};
use crate::engine::Connector;
use crate::model::tables::{self, CATALOG, Collations, Column, Table, Tx};

/// The one schema, which holds the system tables.
pub(super) const SYSTEM: &str = "system";

/// The stored name `ident` finds among `stored`, by the rule: `None` if none matches,
/// [`NameError::Ambiguous`] if several match and none is spelled as written.
pub(super) fn find<'a>(
    ident: &Ident,
    stored: impl IntoIterator<Item = &'a str>,
) -> Result<Option<&'a str>, Error> {
    let name = &*ident.name;
    let mut inexact = None;
    let mut several = false;
    for s in stored {
        if s == name {
            return Ok(Some(s));
        }
        if !ident.quoted && s.eq_ignore_ascii_case(name) {
            several |= inexact.is_some();
            inexact = Some(s);
        }
    }
    if several {
        return Err(Error::name(NameError::Ambiguous, name, ident.span));
    }
    Ok(inexact)
}

/// Whether the new name `name` is taken: equal to one of `stored` without regard to
/// ASCII case.
pub(super) fn taken<'a>(name: &str, mut stored: impl Iterator<Item = &'a str>) -> bool {
    stored.any(|s| s.eq_ignore_ascii_case(name))
}

/// The name of a table or an index of the partition, which a schema statement makes,
/// drops or names: a qualifier is [`NameError::NoSchema`], or [`Error::Invalid`] if
/// it is `system`, whose tables cannot be made, dropped or indexed.
pub(super) fn unqualified(name: &QualifiedName) -> Result<&Ident, Error> {
    if let Some(schema) = &name.schema {
        if find(schema, [SYSTEM])?.is_some() {
            return Err(Error::Invalid {
                what: "the tables of the schema `system` cannot be changed",
                span: schema.span,
            });
        }
        return Err(Error::name(NameError::NoSchema, &schema.name, schema.span));
    }
    Ok(&name.name)
}

/// The table of the partition that `ident` names: one search of the catalog, and if
/// that finds nothing and the name is unquoted, every table's name, then the match.
pub(super) fn table<C: Connector>(tx: &Tx<C>, ident: &Ident) -> Result<Option<Table>, Error> {
    if let Some(table) = tx.table(&ident.name)? {
        return Ok(Some(table));
    }
    if ident.quoted {
        return Ok(None);
    }
    let names = tx.tables()?;
    match find(ident, names.iter().map(String::as_str))? {
        Some(name) => Ok(tx.table(name)?),
        None => Ok(None),
    }
}

/// Whether a new table may not be called `ident`: a table's name equals it without
/// regard to ASCII case. Every table's name is read.
pub(super) fn table_taken<C: Connector>(tx: &Tx<C>, ident: &Ident) -> Result<bool, Error> {
    let names = tx.tables()?;
    Ok(taken(&ident.name, names.iter().map(String::as_str)))
}

/// The index `ident` names, and the table that has it: one search of the record of
/// index names, then its table's schema; and if that finds nothing and the name is
/// unquoted, every index's name, then the match.
pub(super) fn index<C: Connector>(
    tx: &Tx<C>,
    ident: &Ident,
) -> Result<Option<(Table, String)>, Error> {
    if let Some(table) = tx.index_table(&ident.name)? {
        return Ok(Some((table, ident.name.to_string())));
    }
    if ident.quoted {
        return Ok(None);
    }
    let names = index_names(tx)?;
    let Some(name) = find(ident, names.iter().map(String::as_str))? else {
        return Ok(None);
    };
    Ok(tx.index_table(name)?.map(|table| (table, name.to_string())))
}

/// Every index's name in the database, from the record of index names alone: what a
/// new index's name is checked against.
pub(super) fn index_names<C: Connector>(tx: &Tx<C>) -> Result<Vec<String>, Error> {
    Ok(tx.index_names()?)
}

/// The stored name of the collation `ident` names, among the handle's collations
/// ([`NameError::NoCollation`]).
pub(super) fn collation<C: Connector>(tx: &Tx<C>, ident: &Ident) -> Result<String, Error> {
    collation_in(tx.db().collations(), ident)
}

/// The stored name of the collation `ident` names, among `collations`
/// ([`NameError::NoCollation`]).
pub(super) fn collation_in(collations: &Collations, ident: &Ident) -> Result<String, Error> {
    match find(ident, collations.names())? {
        Some(name) => Ok(name.to_string()),
        None => Err(Error::name(NameError::NoCollation, &ident.name, ident.span)),
    }
}

/// What the function `ident` names is, in the table of functions
/// ([`NameError::NoFunction`]). It reads nothing.
pub(super) fn function(ident: &Ident) -> Result<Named, Error> {
    let found = find(ident, FUNCTIONS.iter().map(|(name, _)| *name))?;
    FUNCTIONS
        .iter()
        .find(|(name, _)| Some(*name) == found)
        .map(|(_, named)| *named)
        .ok_or_else(|| Error::name(NameError::NoFunction, &ident.name, ident.span))
}

/// The position of the column `ident` names among a query's source's `columns`
/// ([`NameError::NoColumn`]).
pub(super) fn column(columns: &[Column], ident: &Ident) -> Result<usize, Error> {
    let found = find(ident, columns.iter().map(Column::name))?;
    found
        .and_then(|name| columns.iter().position(|c| c.name() == name))
        .ok_or_else(|| Error::name(NameError::NoColumn, &ident.name, ident.span))
}

/// The position of the column a bare name `ident` names among the columns of several
/// sources side by side (`docs/sql-joins-plan.md`, section 4): by the rule over all of
/// them, a column spelled as written taken, two spelled so [`NameError::Ambiguous`];
/// with none, for an unquoted name, the one that matches without regard to ASCII case,
/// several [`NameError::Ambiguous`]; none [`NameError::NoColumn`]. For one source it
/// is [`column`].
pub(super) fn column_among(columns: &[Column], ident: &Ident) -> Result<usize, Error> {
    let name = &*ident.name;
    let exact = only(ident, columns, |c| c == name)?;
    if let Some(i) = exact {
        return Ok(i);
    }
    if !ident.quoted
        && let Some(i) = only(ident, columns, |c| c.eq_ignore_ascii_case(name))?
    {
        return Ok(i);
    }
    Err(Error::name(NameError::NoColumn, name, ident.span))
}

/// The one column of `columns` whose name `matches`, `None` for none, and
/// [`NameError::Ambiguous`] at `ident` for several.
fn only(
    ident: &Ident,
    columns: &[Column],
    matches: impl Fn(&str) -> bool,
) -> Result<Option<usize>, Error> {
    let mut found = (columns.iter().enumerate())
        .filter(|(_, c)| matches(c.name()))
        .map(|(i, _)| i);
    match (found.next(), found.next()) {
        (Some(_), Some(_)) => Err(Error::name(NameError::Ambiguous, &ident.name, ident.span)),
        (first, _) => Ok(first),
    }
}

/// Which of the names the sources go by (each its alias, or else its stored name) a
/// qualifier, the `t` of `t.c` or `t.*`, finds, by the rule ([`NameError::NoTable`]).
/// No two of them are one name without regard to ASCII case, so none is ambiguous.
pub(super) fn qualifier<'a>(
    ident: &Ident,
    goes_by: impl IntoIterator<Item = &'a str>,
) -> Result<usize, Error> {
    let names: Vec<&str> = goes_by.into_iter().collect();
    match find(ident, names.iter().copied())? {
        Some(found) => Ok(names
            .iter()
            .position(|n| *n == found)
            .expect("the name found is one of them")),
        None => Err(Error::name(NameError::NoTable, &ident.name, ident.span)),
    }
}

/// The system table `schema.name` names: the qualifier must be `system`
/// ([`NameError::NoSchema`]), and the name one of its tables ([`NameError::NoTable`]).
pub(super) fn system_table(schema: &Ident, name: &Ident) -> Result<SystemTable, Error> {
    if find(schema, [SYSTEM])?.is_none() {
        return Err(Error::name(NameError::NoSchema, &schema.name, schema.span));
    }
    let found = find(name, SystemTable::ALL.iter().map(|t| t.name()))?;
    SystemTable::ALL
        .into_iter()
        .find(|t| Some(t.name()) == found)
        .ok_or_else(|| Error::name(NameError::NoTable, &name.name, name.span))
}

/// What the rows of `system` are made from: every table's name, from the catalog alone;
/// where its rows need them every table's schema record, one each; and where they need
/// them each table's statistics record (`system.statistics`).
pub(super) fn schemas<C: Connector>(tx: &Tx<C>, system: SystemTable) -> Result<Schemas, Error> {
    let names = tx.tables()?;
    let tables = match system.reads_schemas() {
        true => listed(tx, &names)?,
        false => Vec::new(),
    };
    let mut statistics = Vec::new();
    if system.reads_statistics() {
        for table in &tables {
            statistics.push(tx.statistics(table)?);
        }
    }
    Ok(Schemas {
        names,
        tables,
        statistics,
    })
}

/// Every table of the partition, in the order of their names, for `ANALYZE` with no name
/// (`docs/sql-statistics-plan.md`, section 6).
pub(super) fn every_table<C: Connector>(tx: &Tx<C>) -> Result<Vec<Table>, Error> {
    listed(tx, &tx.tables()?)
}

/// The schema record of each of `names`, as the catalog lists them: one it does not find
/// is `Malformed`.
fn listed<C: Connector>(tx: &Tx<C>, names: &[String]) -> Result<Vec<Table>, Error> {
    let mut tables = Vec::with_capacity(names.len());
    for name in names {
        let Some(table) = tx.table(name)? else {
            let err = tables::Error::Malformed {
                key: CATALOG,
                why: "a name the catalog lists and does not find",
            };
            return Err(crate::engine::Error::from(err).into());
        };
        tables.push(table);
    }
    Ok(tables)
}
