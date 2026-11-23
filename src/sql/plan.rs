//! The planner (`docs/sql-layer-plan.md`, section 5): a function a statement,
//! dispatched from one `match`. It reads the transaction's tree, resolves every name to
//! its stored spelling, binds and types every expression, refuses what cannot run, and
//! edits nothing.
//!
//! **Adding a statement**: an arm in [`plan`]'s `match` that is one call, a function of
//! its own, a [`Node`] variant, and an arm in the executor. Its parameters are bound
//! through `Params::value`, with the statement's `Uses`; a value it does not use is
//! refused after it is planned.

mod query;
mod schema;

use std::fmt;

use sqlparse::ast::Statement;

use super::expr::Bound;
use super::system::SystemTable;
use super::{Error, Params};
use crate::magoi::Connector;
use crate::model::tables::{Column, Index, Table, Tx, Type};

/// What [`execute`](super::execute) runs for a statement in one transaction: every
/// name resolved to its stored spelling, everything the planner checks checked. Made
/// by [`create_plan`](super::create_plan), for looking at: it has a `Debug` form, and
/// what it holds is not part of the API.
pub struct Plan(pub(super) Node);

/// A plan's step.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Node {
    /// `CREATE TABLE`: the definition `tables` is given, every name a stored one.
    CreateTable {
        name: String,
        columns: Vec<Column>,
        indexes: Vec<Index>,
    },
    /// `DROP TABLE` of the table of this stored name.
    DropTable { name: String },
    /// `CREATE INDEX`: the index, every name a stored one, built on the table.
    CreateIndex { table: Table, index: Index },
    /// `DROP INDEX` of the index of this stored name, from its table.
    DropIndex { table: Table, index: String },
    /// A query on one source: every row read, those whose filter is TRUE kept, and
    /// the outputs of each made a result row.
    Scan {
        source: Source,
        /// BOOLEAN, or an untyped NULL.
        filter: Option<Bound>,
        output: Vec<Output>,
    },
    /// `IF NOT EXISTS` on something there, or `IF EXISTS` on something missing.
    Nothing,
}

/// The table a query reads.
#[derive(Clone, PartialEq)]
pub(super) enum Source {
    /// A table of the partition.
    Table(Table),
    System(SystemTable),
}

impl Source {
    /// Its stored name: `tables` for `system.tables`.
    pub(super) fn name(&self) -> &str {
        match self {
            Source::Table(table) => table.name(),
            Source::System(table) => table.name(),
        }
    }

    /// Its columns, in the order of its rows' values.
    pub(super) fn columns(&self) -> Vec<Column> {
        match self {
            Source::Table(table) => table.columns().to_vec(),
            Source::System(table) => table.columns(),
        }
    }
}

impl fmt::Debug for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Source::Table(table) => f.debug_tuple("Table").field(&table.name()).finish(),
            Source::System(table) => f.debug_tuple("System").field(&table.name()).finish(),
        }
    }
}

/// A result column: its name, its type (`None` for an untyped NULL), and its value.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Output {
    pub(super) name: String,
    pub(super) ty: Option<Type>,
    pub(super) value: Bound,
}

impl fmt::Debug for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Plans `statement`, whose text is `text`, against `tx`, with the values of `params`;
/// then refuses a value no parameter used.
pub(super) fn plan<C: Connector>(
    tx: &Tx<C>,
    text: &str,
    statement: &Statement,
    params: &Params,
) -> Result<Plan, Error> {
    let mut uses = params.uses();
    let node = match statement {
        Statement::DropTable(drop) => schema::drop_table(tx, drop),
        Statement::CreateTable(create) => schema::create_table(tx, create),
        Statement::CreateIndex(create) => schema::create_index(tx, create),
        Statement::DropIndex(drop) => schema::drop_index(tx, drop),
        Statement::Query(query) => query::query(tx, text, query, params, &mut uses),
        Statement::Insert(_) => unsupported("INSERT"),
        Statement::Update(_) => unsupported("UPDATE"),
        Statement::Delete(_) => unsupported("DELETE"),
        Statement::AlterTable(_) => unsupported("ALTER TABLE"),
        Statement::CreateView(_) => unsupported("CREATE VIEW"),
        Statement::DropView(_) => unsupported("DROP VIEW"),
        Statement::Commit => unsupported(
            "COMMIT: the transaction is the caller's, committed with `tables::Tx::commit`",
        ),
        Statement::Rollback => {
            unsupported("ROLLBACK: the transaction is the caller's, rolled back by dropping it")
        }
    }?;
    params.check_used(&uses)?;
    Ok(Plan(node))
}

/// A statement the layer does not run.
fn unsupported(what: &'static str) -> Result<Node, Error> {
    Err(Error::Unsupported { what, span: None })
}
