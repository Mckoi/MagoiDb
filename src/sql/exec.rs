//! The executor: runs a plan on the transaction it was made in. For a schema
//! statement that is one call on `tables`, which checks everything of its own before
//! its first edit. A query is a scan: every row of its source, the filter for each,
//! and the outputs of each row the filter keeps.

use super::expr::Bound;
use super::expr::eval::{eval, is_true};
use super::names;
use super::plan::{Node, Output, Plan, Source};
use super::{Error, ResultSet};
use crate::magoi::Connector;
use crate::model::tables::{TableDef, Tx, Value};

/// Runs `plan` on `tx`.
pub(super) fn run<C: Connector>(tx: &mut Tx<C>, plan: Plan) -> Result<ResultSet, Error> {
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
        Node::Scan {
            source,
            filter,
            output,
        } => query(tx, &source, filter.as_ref(), &output),
        Node::Nothing => Ok(ResultSet::empty()),
    }
}

/// A query: the rows of `source` that `filter` keeps, each made from `output`. A
/// query that fails gives no rows: the error is the result.
fn query<C: Connector>(
    tx: &Tx<C>,
    source: &Source,
    filter: Option<&Bound>,
    output: &[Output],
) -> Result<ResultSet, Error> {
    let collations = tx.db().collations();
    let mut rows = Vec::new();
    scan(tx, source, |_id, row| {
        if let Some(filter) = filter
            && !is_true(filter, &row, collations).map_err(|e| *e)?
        {
            return Ok(());
        }
        let made = output
            .iter()
            .map(|o| match eval(&o.value, &row, collations) {
                Ok(value) => Ok(value.into_owned()),
                Err(err) => Err(*err),
            })
            .collect::<Result<_, _>>()?;
        rows.push(made);
        Ok(())
    })?;
    let columns = output.iter().map(|o| o.name.clone()).collect();
    let types = output.iter().map(|o| o.ty).collect();
    Ok(ResultSet::of(columns, types, rows))
}

/// Every row of `source`, given to `each` with its id (`None` for a system table's)
/// and its values in the order of the source's columns: a table's in row id order,
/// each large value read whole; a system table's made from the schemas, in the order
/// its module gives.
fn scan<C: Connector>(
    tx: &Tx<C>,
    source: &Source,
    mut each: impl FnMut(Option<u64>, Vec<Value>) -> Result<(), Error>,
) -> Result<(), Error> {
    match source {
        Source::Table(table) => {
            for item in tx.rows(table, 0)? {
                let (id, values) = item?;
                each(Some(id), values)?;
            }
        }
        Source::System(table) => {
            let schemas = names::schemas(tx, table.reads_schemas())?;
            for row in table.rows(&schemas) {
                each(None, row)?;
            }
        }
    }
    Ok(())
}
