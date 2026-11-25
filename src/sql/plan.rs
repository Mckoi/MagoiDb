//! The planner (`docs/sql-layer-plan.md`, section 5): a function a statement,
//! dispatched from one `match`. It reads the transaction's tree, resolves every name to
//! its stored spelling, binds and types every expression, refuses what cannot run, and
//! edits nothing.
//!
//! **Adding a statement**: an arm in [`plan`]'s `match` that is one call, a function of
//! its own, a [`Node`] variant, and an arm in the executor. Its parameters are bound
//! through `Params::value`, with the statement's `Uses`; a value it does not use is
//! refused after it is planned.

pub(super) mod index;
mod query;
mod schema;
mod write;

use std::fmt;
use std::ops;

use sqlparse::ast::Statement;

use super::expr::Bound;
use super::system::SystemTable;
use super::{Error, Params};
use crate::magoi::Connector;
use crate::model::tables::{Column, Index, Table, Tx, Type, Value};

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
    /// A query on one source: its rows read by `access`, those whose filter is TRUE
    /// kept, and the outputs of each made a result row.
    Query {
        source: Source,
        access: Access,
        /// BOOLEAN, or an untyped NULL. For an index, what is left of the `WHERE`
        /// once the ranges answer their conjuncts.
        filter: Option<Bound>,
        output: Vec<Output>,
    },
    /// `INSERT`: the rows, each a value for each column of `table` in order.
    Insert { table: Target, rows: Rows },
    /// `UPDATE`: the rows `access` reads and `filter` keeps, each given `set`, a value
    /// for each column of this stored name, bound against the row as read.
    Update {
        table: Target,
        access: Access,
        /// As a query's.
        filter: Option<Bound>,
        set: Vec<(String, Bound)>,
    },
    /// `DELETE`: the rows `access` reads and `filter` keeps.
    Delete {
        table: Target,
        access: Access,
        /// As a query's.
        filter: Option<Bound>,
    },
    /// `IF NOT EXISTS` on something there, or `IF EXISTS` on something missing.
    Nothing,
}

/// Where the rows of an `INSERT` come from.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Rows {
    /// `VALUES`: each row a value for each column of the table in order, `Const(Null)`
    /// for a column the list leaves out, bound against no columns.
    Values(Vec<Vec<Bound>>),
    /// A query: its plan, a [`Node::Query`], and for each column of the table the
    /// result column it takes, `None` for a column the list leaves out.
    Query {
        query: Box<Node>,
        places: Vec<Option<usize>>,
    },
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

/// The table a write changes, a table of the partition: a `Debug` form of its name
/// alone, as a query's source has.
#[derive(Clone, PartialEq)]
pub(super) struct Target(pub(super) Table);

impl fmt::Debug for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Table").field(&self.0.name()).finish()
    }
}

/// How a query's rows are read (`docs/index-picking-plan.md`, section 7).
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Access {
    /// Every row, in row id order.
    Scan,
    /// The rows of these ranges of the index of this stored name, read as `ids` says.
    /// No ranges is a query that reads nothing (`a IN ()`).
    Index {
        index: String,
        ranges: Vec<Range>,
        ids: Ids,
    },
}

/// What a plan needs of the row ids an index's ranges give (section 7). A plan states a
/// need only when something in it has one, and the executor is free where it states
/// none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ids {
    /// Nothing: the executor reads the rows whichever way is cheaper, and their order is
    /// whichever that gives. Every plan of this build asks for this.
    Any,
    /// A sorted set: the rows come in row id order. For a plan that joins sets of ids.
    Sorted,
    /// The index's order: the rows come in it, each read by its id, and no id is held.
    /// For an `ORDER BY` the index answers, or a `LIMIT` that stops early.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "no plan asks for it yet; the tests run it")
    )]
    InIndexOrder,
}

/// A range of an index: the two bounds `tables::Tx::index_range` is given, each a key
/// of the index's first columns.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Range {
    pub(super) from: ops::Bound<Vec<Value>>,
    pub(super) to: ops::Bound<Vec<Value>>,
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
        Statement::Insert(insert) => write::insert(tx, text, insert, params, &mut uses),
        Statement::Update(update) => write::update(tx, update, params, &mut uses),
        Statement::Delete(delete) => write::delete(tx, delete, params, &mut uses),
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
