//! The executor: runs a plan on the transaction it was made in. For a schema
//! statement that is one call on `tables`, which checks everything of its own before
//! its first edit.

use super::names;
use super::plan::{Node, Plan};
use super::{Error, Params, ResultSet};
use crate::magoi::Connector;
use crate::model::tables::{TableDef, Tx};

/// Runs `plan` on `tx`, with `params`.
pub(super) fn run<C: Connector>(
    tx: &mut Tx<C>,
    plan: Plan,
    _params: &Params,
) -> Result<ResultSet, Error> {
    match plan.0 {
        Node::CreateTable {
            name,
            columns,
            indexes,
        } => {
            tx.create_table(&TableDef {
                name: &name,
                columns: &columns,
                indexes: &indexes,
            })?;
            Ok(ResultSet::empty())
        }
        Node::CreateIndex { table, index } => {
            tx.create_index(&table, &index)?;
            Ok(ResultSet::empty())
        }
        Node::DropIndex { table, index } => {
            tx.drop_index(&table, &index)?;
            Ok(ResultSet::empty())
        }
        Node::DropTable { name } => {
            tx.drop_table(&name)?;
            Ok(ResultSet::empty())
        }
        Node::SystemScan(table) => {
            let schemas = names::schemas(tx, table.reads_schemas())?;
            let columns = table
                .columns()
                .iter()
                .map(|c| c.name().to_string())
                .collect();
            Ok(ResultSet::of(columns, table.rows(&schemas)))
        }
        Node::Nothing => Ok(ResultSet::empty()),
    }
}
