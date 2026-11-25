//! The executor: runs a plan on the transaction it was made in. For a schema
//! statement that is one call on `tables`, which checks everything of its own before
//! its first edit. A query reads its source's rows by its access (a scan, or ranges of
//! one index), evaluates the filter for each, and makes the outputs of each row the
//! filter keeps.
//!
//! **A write gathers, then applies** (`docs/sql-writes-plan.md`, section 3). The
//! gather reads every row and evaluates every expression, and edits nothing; the apply
//! is one batch call on `tables` (`insert_rows`, `update_rows`, `delete_rows`), which
//! checks the whole statement before its first edit. So a statement refused anywhere
//! changes nothing, an `UPDATE` never reads a row it wrote, and every assignment sees
//! the row as read. The batch call is made whatever the gather found, an empty batch
//! included, so that what it checks of the table does not depend on the rows.
//!
//! **Reading an index's rows** (`docs/index-picking-plan.md`, section 8). A table's rows
//! are one record in row id order with nothing that maps an id to its place, so a row
//! read by its id is a binary search of the record, some twenty entries read to return
//! one. A few ids are read each by its id; many are sorted and read by one walk of the
//! record from the first to the last, as a scan reads it. [`WALK_FACTOR`] decides.

use super::expr::Bound;
use super::expr::eval::{eval, is_true};
use super::names;
use super::plan::{Access, Ids, Node, Output, Plan, Range, Rows, Source};
use super::{Error, ResultSet};
use crate::magoi::{self, Connector, RecordKey};
use crate::model::tables::{self, Table, TableDef, Tx, Value};

/// How many times fewer than the table's rows the ids gathered must be for each to be
/// read by its id: set from the turns of one search of the rows record
/// (`docs/index-picking-plan.md`, section 8 and assumption 3), and not decided. The
/// plan's step 3 measured a row read by its id at about 40 rows walked on the
/// development PC, so that at the edge reading by id costs up to about 2.5 times a walk
/// of the whole table.
pub(super) const WALK_FACTOR: u64 = 16;

/// Runs `plan` on `tx`.
pub(super) fn run<C: Connector>(tx: &mut Tx<C>, plan: Plan) -> Result<ResultSet, Error> {
    run_with(tx, plan, WALK_FACTOR)
}

/// Runs `plan` on `tx`, with `factor` in place of [`WALK_FACTOR`]: for the tests, which
/// read by id always with 0 and by a walk always with `u64::MAX`.
pub(super) fn run_with<C: Connector>(
    tx: &mut Tx<C>,
    plan: Plan,
    factor: u64,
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
        Node::Query {
            source,
            access,
            filter,
            output,
        } => query(tx, &source, &access, factor, filter.as_ref(), &output),
        Node::Insert { table, rows } => insert(tx, &table.0, rows, factor),
        Node::Update {
            table,
            access,
            filter,
            set,
        } => update(tx, &table.0, &access, factor, filter.as_ref(), &set),
        Node::Delete {
            table,
            access,
            filter,
        } => delete(tx, &table.0, &access, factor, filter.as_ref()),
        Node::Nothing => Ok(ResultSet::empty()),
    }
}

/// An `INSERT`: every row gathered, each value evaluated or the source query run
/// whole, and then one `Tx::insert_rows`.
fn insert<C: Connector>(
    tx: &mut Tx<C>,
    table: &Table,
    rows: Rows,
    factor: u64,
) -> Result<ResultSet, Error> {
    let collations = tx.db().collations();
    let gathered: Vec<Vec<Value>> = match rows {
        Rows::Values(rows) => rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|value| match eval(value, &[], collations) {
                        Ok(value) => Ok(value.into_owned()),
                        Err(err) => Err(*err),
                    })
                    .collect::<Result<_, _>>()
            })
            .collect::<Result<_, _>>()?,
        Rows::Query {
            query: node,
            places,
        } => {
            let Node::Query {
                source,
                access,
                filter,
                output,
            } = *node
            else {
                unreachable!("an INSERT's source is a query");
            };
            let result = query(tx, &source, &access, factor, filter.as_ref(), &output)?;
            result
                .into_rows()
                .into_iter()
                .map(|mut row| {
                    places
                        .iter()
                        .map(|place| match place {
                            Some(i) => std::mem::replace(&mut row[*i], Value::Null),
                            None => Value::Null,
                        })
                        .collect()
                })
                .collect()
        }
    };
    tx.insert_rows(table, &gathered)?;
    Ok(ResultSet::changed(gathered.len() as u64))
}

/// An `UPDATE`: for each row the read gives and the filter keeps, its id and each
/// assignment's value, evaluated against the row as read; then one `Tx::update_rows`.
fn update<C: Connector>(
    tx: &mut Tx<C>,
    table: &Table,
    access: &Access,
    factor: u64,
    filter: Option<&Bound>,
    set: &[(String, Bound)],
) -> Result<ResultSet, Error> {
    let collations = tx.db().collations();
    let mut gathered = Vec::new();
    let source = Source::Table(table.clone());
    read(tx, &source, access, factor, |id, row| {
        if let Some(filter) = filter
            && !is_true(filter, &row, collations).map_err(|e| *e)?
        {
            return Ok(());
        }
        let values = set
            .iter()
            .map(|(_, value)| match eval(value, &row, collations) {
                Ok(value) => Ok(value.into_owned()),
                Err(err) => Err(*err),
            })
            .collect::<Result<_, Error>>()?;
        gathered.push((id.expect("a table's rows have ids"), values));
        Ok(())
    })?;
    let columns: Vec<&str> = set.iter().map(|(name, _)| name.as_str()).collect();
    tx.update_rows(table, &columns, &gathered)?;
    Ok(ResultSet::changed(gathered.len() as u64))
}

/// A `DELETE`: the id of each row the read gives and the filter keeps; then one
/// `Tx::delete_rows`.
fn delete<C: Connector>(
    tx: &mut Tx<C>,
    table: &Table,
    access: &Access,
    factor: u64,
    filter: Option<&Bound>,
) -> Result<ResultSet, Error> {
    let collations = tx.db().collations();
    let mut gathered = Vec::new();
    let source = Source::Table(table.clone());
    read(tx, &source, access, factor, |id, row| {
        if let Some(filter) = filter
            && !is_true(filter, &row, collations).map_err(|e| *e)?
        {
            return Ok(());
        }
        gathered.push(id.expect("a table's rows have ids"));
        Ok(())
    })?;
    tx.delete_rows(table, &gathered)?;
    Ok(ResultSet::changed(gathered.len() as u64))
}

/// A query: the rows of `source` read by `access` that `filter` keeps, each made from
/// `output`. A query that fails gives no rows: the error is the result.
fn query<C: Connector>(
    tx: &Tx<C>,
    source: &Source,
    access: &Access,
    factor: u64,
    filter: Option<&Bound>,
    output: &[Output],
) -> Result<ResultSet, Error> {
    let collations = tx.db().collations();
    let mut rows = Vec::new();
    read(tx, source, access, factor, |_id, row| {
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

/// The rows of `source` that `access` reads, each given to `each` with its id (`None`
/// for a system table's) and its values in the order of the source's columns, each
/// large value read whole, so that `UPDATE` and `DELETE` can take the same read.
///
/// - **The scan**: a table's every row in row id order; a system table's made from the
///   schemas, in the order its module gives.
/// - **An index's ranges** ([`read_index`]): the rows of their ids, as the plan's
///   [`Ids`] asks.
fn read<C: Connector>(
    tx: &Tx<C>,
    source: &Source,
    access: &Access,
    factor: u64,
    mut each: impl FnMut(Option<u64>, Vec<Value>) -> Result<(), Error>,
) -> Result<(), Error> {
    match (source, access) {
        (Source::Table(table), Access::Scan) => {
            for item in tx.rows(table, 0)? {
                let (id, values) = item?;
                each(Some(id), values)?;
            }
        }
        (Source::System(table), Access::Scan) => {
            let schemas = names::schemas(tx, table.reads_schemas())?;
            for row in table.rows(&schemas) {
                each(None, row)?;
            }
        }
        (Source::Table(table), Access::Index { index, ranges, ids }) => {
            read_index(tx, table, index, ranges, *ids, factor, each)?
        }
        (Source::System(_), Access::Index { .. }) => {
            unreachable!("a system table has no index")
        }
    }
    Ok(())
}

/// The rows of the ranges of `index`, which never overlap, so that no id comes twice:
///
/// - **`InIndexOrder`**: each range's ids in turn, and each id's row read by `Tx::get`
///   as it comes; no id is held.
/// - **`Sorted`**: every range's ids gathered and sorted, then read as [`by_id`] says,
///   in row id order either way.
/// - **`Any`**: every range's ids gathered and counted. If [`by_id`], each read by its
///   id in the order gathered, the index's; if not, sorted and read by a walk, in row id
///   order.
fn read_index<C: Connector>(
    tx: &Tx<C>,
    table: &Table,
    index: &str,
    ranges: &[Range],
    ids: Ids,
    factor: u64,
    mut each: impl FnMut(Option<u64>, Vec<Value>) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut gathered = Vec::new();
    for range in ranges {
        let from = range.from.as_ref().map(Vec::as_slice);
        let to = range.to.as_ref().map(Vec::as_slice);
        for id in tx.index_range(table, index, from, to)? {
            let id = id?;
            match ids {
                Ids::InIndexOrder => each(Some(id), get(tx, table, id)?)?,
                Ids::Sorted | Ids::Any => gathered.push(id),
            }
        }
    }
    if gathered.is_empty() {
        return Ok(());
    }
    // Every row of a table is in each of its indexes.
    let by_id = by_id(gathered.len() as u64, tx.index_len(table, index)?, factor);
    if ids == Ids::Sorted || !by_id {
        gathered.sort_unstable();
        debug_assert!(
            gathered.windows(2).all(|w| w[0] < w[1]),
            "the ranges of a plan overlap"
        );
    }
    if by_id {
        for id in gathered {
            each(Some(id), get(tx, table, id)?)?;
        }
        Ok(())
    } else {
        walk(tx.rows(table, gathered[0])?, &gathered, table, each)
    }
}

/// The values of the row `id`, which an index gave.
pub(super) fn get<C: Connector>(tx: &Tx<C>, table: &Table, id: u64) -> Result<Vec<Value>, Error> {
    tx.get(table, id)?.ok_or_else(|| no_row(table))
}

/// Whether the rows of `ids` gathered ids, in a table of `rows` rows, are read each by
/// its id rather than by a walk: when `ids * factor` is below `rows`.
pub(super) fn by_id(ids: u64, rows: u64, factor: u64) -> bool {
    ids.saturating_mul(factor) < rows
}

/// The rows of `ids`, sorted and each once, by one walk of `rows`, the table's rows
/// from the first of them on: each row whose id is among them given to `each`, the
/// others passed over, and nothing read after the last. An id the walk passes without
/// meeting its row is [`no_row`].
pub(super) fn walk(
    rows: impl Iterator<Item = Result<(u64, Vec<Value>), magoi::Error>>,
    ids: &[u64],
    table: &Table,
    mut each: impl FnMut(Option<u64>, Vec<Value>) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut wanted = ids.iter().copied().peekable();
    if wanted.peek().is_none() {
        return Ok(());
    }
    for item in rows {
        let (id, values) = item?;
        let Some(&next) = wanted.peek() else {
            unreachable!("the walk ends at the last id");
        };
        if id < next {
            continue;
        }
        if id > next {
            return Err(no_row(table));
        }
        wanted.next();
        each(Some(id), values)?;
        if wanted.peek().is_none() {
            return Ok(());
        }
    }
    Err(no_row(table))
}

/// An id an index gave whose row the table lacks: the table's rows record is
/// malformed.
fn no_row(table: &Table) -> Error {
    let err = tables::Error::Malformed {
        key: rows_record(table),
        why: "an index names a row the table does not have",
    };
    crate::magoi::Error::from(err).into()
}

/// The key of a table's rows record, by the layout `tables` documents for its keys:
/// `[table u32][kind u8][part u24][low u64]`, the kind of a rows record 2.
fn rows_record(table: &Table) -> RecordKey {
    RecordKey::from_u128(u128::from(table.id()) << 96 | 2 << 88)
}
