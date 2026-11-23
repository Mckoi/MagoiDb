//! The planner (`docs/sql-layer-plan.md`, section 5): a function a statement,
//! dispatched from one `match`. It reads the transaction's tree, resolves every name to
//! its stored spelling, refuses what cannot run, and edits nothing.
//!
//! **Adding a statement**: an arm in [`plan`]'s `match` that is one call, a function of
//! its own, a [`Node`] variant, and an arm in the executor.

mod query;
mod schema;

use std::fmt;

use sqlparse::ast::Statement;

use super::system::SystemTable;
use super::{Error, Params};
use crate::magoi::Connector;
use crate::model::tables::{Column, Index, Table, Tx};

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
    /// `SELECT * FROM system.<name>`.
    SystemScan(SystemTable),
    /// `IF NOT EXISTS` on something there, or `IF EXISTS` on something missing.
    Nothing,
}

impl fmt::Debug for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Plans `statement` against `tx`, and checks `params` against it.
pub(super) fn plan<C: Connector>(
    tx: &Tx<C>,
    statement: &Statement,
    params: &Params,
) -> Result<Plan, Error> {
    let node = match statement {
        Statement::DropTable(drop) => schema::drop_table(tx, drop),
        Statement::CreateTable(create) => schema::create_table(tx, create),
        Statement::CreateIndex(create) => schema::create_index(tx, create),
        Statement::DropIndex(drop) => schema::drop_index(tx, drop),
        Statement::Query(query) => query::query(query),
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
    // No plan of this build holds an expression, so none has a parameter.
    params.check_none()?;
    Ok(Plan(node))
}

/// A statement the layer does not run.
fn unsupported(what: &'static str) -> Result<Node, Error> {
    Err(Error::Unsupported { what, span: None })
}
