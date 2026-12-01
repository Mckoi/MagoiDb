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
//! record from the first to the last, as a scan reads it. [`WALK_FACTOR`] decides,
//! against the rows that walk would pass ([`Span`], `docs/sql-heuristics-plan.md`,
//! section 3): ids side by side are walked where they would be few against the table.
//!
//! **A statement with a tail** (`docs/sql-order-limit-plan.md`, section 7) takes its
//! rows through [`order::rows`]: read, filter, sort keys, sort, window, and only then
//! the outputs, the assignments or the ids, for the window's rows alone. A statement
//! with no tail takes the path here, as before. Every read can be told to stop: its
//! `each` answers [`ControlFlow::Break`] once it has what it needs.
//!
//! **An aggregate query and `SELECT DISTINCT`** (`docs/sql-aggregates-plan.md`, section
//! 12) take the path of [`group`]: every row the `WHERE` keeps, read in row id order,
//! gathered into groups or kept once, and only then sorted and cut.
//!
//! **A compound** (`docs/sql-union-plan.md`, section 6) takes the path of [`union`]: each
//! arm run here in turn, in the compound's environment, a plain `UNION`'s rows given
//! once, then its tail.
//!
//! **Subqueries** (`docs/sql-subqueries-plan.md`, section 15) are run by the [`Runner`]
//! of [`subquery`], one a statement, made before its first read and dropped before a
//! write's batch call; every evaluation here takes its [`Env`]. A read whose ranges are
//! made when it opens ([`Access::Made`]) makes them from that environment, and a subquery
//! in `FROM` ([`Source::Derived`]) is read from the rows the runner keeps.

mod group;
pub(super) mod join;
pub(super) mod order;
pub(super) mod subquery;
mod union;

use std::ops::{self, ControlFlow};

use sqlparse::ast::LogicalOp;

use super::expr::Bound;
use super::expr::eval::{Env, eval, is_true};
use super::names;
use super::plan::index::{Made, Template, ranges_for};
use super::plan::{
    Access, Explain, Fill, Ids, Key, Node, Output, Plan, Range, Rows, Source, Step, Window,
};
use super::{Error, ResultSet};
use crate::magoi::{self, Connector, RecordKey};
use crate::model::tables::{self, Table, TableDef, Tx, Value};
use subquery::Runner;

/// How many times fewer than the rows a walk would pass the ids gathered must be for each
/// to be read by its id, at a table of up to 300,000 rows: measured by the load tool's
/// `sql-costs` (`docs/sql-counts-plan.md`, section 9, step 2), where reading ids spread
/// evenly one by one crossed one walk of the table at about 1 in 55 of its rows on the
/// laptop server at 100,000 rows and 1 in 85 to 90 at 1,000,000 (measured again after the
/// review of 29 November 2026; the first runs gave 50 and 85, and 40 and 58 on the
/// development PC), and set at 64 by the user's decision at that step's gate, 28 November
/// 2026 (it was 16, not measured). Past 300,000 rows the factor is a function of the
/// table's length (`choose::BY_LENGTH`, `docs/sql-heuristics-plan.md`, section 4), as a
/// run reads it ([`Factor::Measured`]); this is the factor a test gives to read as before
/// ([`Factor::Fixed`]). The estimate's `BY_ID` is the same number.
pub(super) const WALK_FACTOR: u64 = 64;

/// The factor of the executor's two reads of an index's ids
/// (`docs/sql-heuristics-plan.md`, section 4): by the table's length, as a run reads it,
/// or one a test gives, 0 to read every id by its id and `u64::MAX` to walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Factor {
    /// The factor of the table's length (`choose::factor`).
    Measured,
    /// The same factor at every length.
    Fixed(u64),
}

impl Factor {
    /// The factor at a table of `rows` rows.
    pub(super) fn at(self, rows: u64) -> u64 {
        match self {
            Factor::Measured => super::plan::choose::factor(rows),
            Factor::Fixed(factor) => factor,
        }
    }
}

impl From<u64> for Factor {
    fn from(factor: u64) -> Self {
        Factor::Fixed(factor)
    }
}

/// The most bytes a statement's held tables take together (`docs/sql-joins-plan.md`,
/// section 8 and assumption 24): a later table of a join whose rows would pass it is
/// read again for each outer row in place of held.
pub(super) const HOLD_BYTES: u64 = 64 << 20;

/// Runs `plan` on `tx`.
pub(super) fn run<C: Connector>(tx: &mut Tx<C>, plan: Plan) -> Result<ResultSet, Error> {
    run_with(tx, plan, Factor::Measured)
}

/// Runs `plan` on `tx`, with `factor` in place of the table's length's: for the tests,
/// which read by id always with 0 and by a walk always with `u64::MAX`, and as before the
/// heuristics plan with [`WALK_FACTOR`].
pub(super) fn run_with<C: Connector>(
    tx: &mut Tx<C>,
    plan: Plan,
    factor: impl Into<Factor>,
) -> Result<ResultSet, Error> {
    run_held(tx, plan, factor, HOLD_BYTES)
}

/// [`run_with`], with `budget` in place of [`HOLD_BYTES`]: for the tests, which read
/// every later table of a join again with 0 and hold every one with `u64::MAX`.
pub(super) fn run_held<C: Connector>(
    tx: &mut Tx<C>,
    plan: Plan,
    factor: impl Into<Factor>,
    budget: u64,
) -> Result<ResultSet, Error> {
    let factor = factor.into();
    if plan.1 != Explain::No {
        // `EXPLAIN` or `EXPLAIN ESTIMATE`: the text of the plan, and nothing run.
        let estimates = plan.1 == Explain::Estimate;
        return Ok(super::explain::result(&plan.0, estimates));
    }
    let limits = Limits { factor, budget };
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
        Node::Analyze { tables } => {
            for table in &tables {
                tx.analyze(table)?;
            }
            Ok(ResultSet::empty())
        }
        node @ (Node::Query { .. } | Node::Join { .. } | Node::Union(_)) => {
            let runner = Runner::new(tx, limits);
            query(tx, &node, &runner.env(), limits)
        }
        Node::Insert { table, rows } => insert(tx, &table.0, rows, limits),
        Node::Update {
            table,
            access,
            filter,
            set,
            order,
            window,
            ..
        } => {
            let read = Read {
                access: &access,
                factor,
                filter: filter.as_ref(),
                order: &order,
                window,
            };
            update(tx, &table.0, &read, &set, limits)
        }
        Node::Delete {
            table,
            access,
            filter,
            order,
            window,
            ..
        } => {
            let read = Read {
                access: &access,
                factor,
                filter: filter.as_ref(),
                order: &order,
                window,
            };
            delete(tx, &table.0, &read, limits)
        }
        Node::Nothing => Ok(ResultSet::empty()),
    }
}

/// An `INSERT`: every row gathered, each value evaluated or the source query run
/// whole, every subquery of either run, and then one `Tx::insert_rows`.
fn insert<C: Connector>(
    tx: &mut Tx<C>,
    table: &Table,
    rows: Rows,
    limits: Limits,
) -> Result<ResultSet, Error> {
    let runner = Runner::new(tx, limits);
    let env = runner.env();
    let gathered: Vec<Vec<Value>> = match rows {
        Rows::Values(rows) => rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|value| match eval(value, &[], &env) {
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
            let result = query(tx, &node, &env, limits)?;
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
    drop(runner);
    tx.insert_rows(table, &gathered)?;
    Ok(ResultSet::changed(gathered.len() as u64))
}

/// What a run is given in place of the defaults: the factor of the two reads, and the
/// bytes a join's held tables may take.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    pub(super) factor: Factor,
    pub(super) budget: u64,
}

/// Where a query's rows come from: one source, its access and its filter; or a join's
/// steps and groups (`docs/sql-joins-plan.md`, section 13).
#[derive(Clone, Copy)]
pub(super) enum Input<'a> {
    Table {
        source: &'a Source,
        access: &'a Access,
        filter: Option<&'a Bound>,
    },
    Join {
        steps: &'a [Step],
        fills: &'a [Fill],
    },
}

impl Input<'_> {
    /// The width of its rows: the source's columns, or the joined row's.
    pub(super) fn width(&self) -> usize {
        match self {
            Input::Table { source, .. } => source.columns().len(),
            Input::Join { steps, .. } => join::width(steps),
        }
    }
}

/// The rows of `input` its filter keeps, each given to `each`, which can stop the read:
/// a source's as its access reads them, a join's in the loops' order; every expression
/// evaluated in `env`.
pub(super) fn input_rows<C: Connector>(
    tx: &Tx<C>,
    input: Input<'_>,
    env: &Env<'_>,
    limits: Limits,
    mut each: impl FnMut(Vec<Value>) -> Result<ControlFlow<()>, Error>,
) -> Result<(), Error> {
    match input {
        Input::Table {
            source,
            access,
            filter,
        } => read(tx, source, access, env, limits.factor, |_id, row| {
            if keeps(filter, &row, env)? {
                each(row)
            } else {
                Ok(ControlFlow::Continue(()))
            }
        }),
        Input::Join { steps, fills } => {
            join::rows(tx, steps, fills, *env, limits.factor, limits.budget, each)
        }
    }
}

/// What a statement reads, and what it keeps of it: the access, the factor of the
/// two reads, the filter, and the tail.
struct Read<'a> {
    access: &'a Access,
    factor: Factor,
    filter: Option<&'a Bound>,
    order: &'a [Key],
    window: Option<Window>,
}

impl Read<'_> {
    /// Whether the statement has an `ORDER BY` or a `LIMIT`.
    fn has_tail(&self) -> bool {
        !self.order.is_empty() || self.window.is_some()
    }
}

/// The rows of `source` that `read` takes, each given to `each` with its id, which can
/// stop them: with no tail as the access reads them, every row the filter keeps; with
/// one, the window's rows in their order ([`order::rows`]).
fn taken<C: Connector>(
    tx: &Tx<C>,
    source: &Source,
    read: &Read<'_>,
    env: &Env<'_>,
    mut each: impl FnMut(Option<u64>, Vec<Value>) -> Result<ControlFlow<()>, Error>,
) -> Result<(), Error> {
    if read.has_tail() {
        for (id, row) in order::rows(tx, source, read, env)? {
            if each(id, row)?.is_break() {
                break;
            }
        }
        return Ok(());
    }
    self::read(tx, source, read.access, env, read.factor, |id, row| {
        if keeps(read.filter, &row, env)? {
            each(id, row)
        } else {
            Ok(ControlFlow::Continue(()))
        }
    })
}

/// Whether `filter` keeps `row`: no filter keeps every row, and one keeps a row it
/// makes TRUE. A filter's top-level conjuncts (its `AND`'s operands) are taken in turn,
/// and the row stops at the first that is not TRUE, NULL as well as FALSE, as SQLite
/// evaluates a `WHERE` (`docs/sql-from-merge-plan.md`, Implementation notes, "After the
/// measurement"): the row is not kept either way, and nothing after it is evaluated, so
/// a conjunct that can fail is evaluated only on rows every conjunct before it makes
/// TRUE. A conjunct that is itself an `AND` (an alias of `a AND b` named in the filter,
/// an item a merge put there, a factor out of an `OR`) is taken in turn the same way, to
/// any depth (the plan's "The second review"), so that it is evaluated alike alone and
/// beside another conjunct. Under any other form an `AND` goes on past a NULL (`NULL AND
/// FALSE` is FALSE); a filter asks only whether it is TRUE. Every filter of the executor
/// is tested here: a `WHERE`, a step's `filter` and `joining`, a fill's `before` and
/// `after`, a `HAVING`.
fn keeps(filter: Option<&Bound>, row: &[Value], env: &Env<'_>) -> Result<bool, Error> {
    match filter {
        Some(Bound::Logical {
            op: LogicalOp::And,
            operands,
        }) => {
            for operand in operands {
                let kept = match operand {
                    Bound::Logical {
                        op: LogicalOp::And, ..
                    } => keeps_nested(operand, row, env)?,
                    operand => is_true(operand, row, env).map_err(|e| *e)?,
                };
                if !kept {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        Some(filter) => is_true(filter, row, env).map_err(|e| *e),
        None => Ok(true),
    }
}

/// [`keeps`] of a conjunct that is an `AND`: its operands in turn, each `AND` among them
/// the same, to any depth, by a list of its own, so that the common filter, of no such
/// conjunct, takes no list and its frame stays as it was. Not inlined.
#[inline(never)]
fn keeps_nested(conjunct: &Bound, row: &[Value], env: &Env<'_>) -> Result<bool, Error> {
    let mut left = vec![conjunct];
    while let Some(next) = left.pop() {
        match next {
            Bound::Logical {
                op: LogicalOp::And,
                operands,
            } => left.extend(operands.iter().rev()),
            next => {
                if !is_true(next, row, env).map_err(|e| *e)? {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

/// An `UPDATE`: for each row it takes, its id and each assignment's value, evaluated
/// against the row as read, every subquery run; then one `Tx::update_rows`.
fn update<C: Connector>(
    tx: &mut Tx<C>,
    table: &Table,
    read: &Read<'_>,
    set: &[(String, Bound)],
    limits: Limits,
) -> Result<ResultSet, Error> {
    let mut gathered = Vec::new();
    let source = Source::Table(table.clone(), None);
    let runner = Runner::new(tx, limits);
    let env = runner.env();
    taken(tx, &source, read, &env, |id, row| {
        let values = set
            .iter()
            .map(|(_, value)| match eval(value, &row, &env) {
                Ok(value) => Ok(value.into_owned()),
                Err(err) => Err(*err),
            })
            .collect::<Result<_, Error>>()?;
        gathered.push((id.expect("a table's rows have ids"), values));
        Ok(ControlFlow::Continue(()))
    })?;
    drop(runner);
    let columns: Vec<&str> = set.iter().map(|(name, _)| name.as_str()).collect();
    tx.update_rows(table, &columns, &gathered)?;
    Ok(ResultSet::changed(gathered.len() as u64))
}

/// A `DELETE`: the id of each row it takes, every subquery run; then one
/// `Tx::delete_rows`.
fn delete<C: Connector>(
    tx: &mut Tx<C>,
    table: &Table,
    read: &Read<'_>,
    limits: Limits,
) -> Result<ResultSet, Error> {
    let mut gathered = Vec::new();
    let source = Source::Table(table.clone(), None);
    let runner = Runner::new(tx, limits);
    taken(tx, &source, read, &runner.env(), |id, _row| {
        gathered.push(id.expect("a table's rows have ids"));
        Ok(ControlFlow::Continue(()))
    })?;
    drop(runner);
    tx.delete_rows(table, &gathered)?;
    Ok(ResultSet::changed(gathered.len() as u64))
}

/// A query, `node`, a [`Node::Query`], a [`Node::Join`] or a [`Node::Union`]: the rows
/// of its source it takes, each made from its outputs, in `env`. A query that fails gives no rows: the
/// error is the result.
fn query<C: Connector>(
    tx: &Tx<C>,
    node: &Node,
    env: &Env<'_>,
    limits: Limits,
) -> Result<ResultSet, Error> {
    let mut rows = Vec::new();
    query_each(tx, node, env, limits, |row| {
        rows.push(row);
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(result_of(node.output(), rows))
}

/// The result rows of `node`, a [`Node::Query`], a [`Node::Join`] or a [`Node::Union`],
/// each given to `each`, which can stop them, in `env`: a query with no sort and no
/// grouping gives its rows as it reads them, so that stopping them stops the read; one
/// that sorts or groups reads everything first (`docs/sql-subqueries-plan.md`, section
/// 7). A compound runs each arm through here ([`union`]).
pub(super) fn query_each<C: Connector>(
    tx: &Tx<C>,
    node: &Node,
    env: &Env<'_>,
    limits: Limits,
    mut each: impl FnMut(Vec<Value>) -> Result<ControlFlow<()>, Error>,
) -> Result<(), Error> {
    if let Node::Union(compound) = node {
        return union::rows(tx, compound, env, limits, &mut each);
    }
    let factor = limits.factor;
    if let Node::Join {
        steps,
        fills,
        output,
        order,
        window,
        group,
        distinct,
        keys_held,
        ..
    } = node
    {
        let input = Input::Join { steps, fills };
        if group.is_some() || distinct.is_some() {
            return group::query(tx, node, input, env, limits, each);
        }
        if order.is_empty() && window.is_none() {
            // With no tail, each row's outputs as it comes, as for one table.
            return input_rows(tx, input, env, limits, |row| {
                each(outputs(output, &row, env)?)
            });
        }
        let held = keys_held.as_deref();
        for row in order::joined(tx, input, order, *window, held, env, limits)? {
            if each(outputs(output, &row, env)?)?.is_break() {
                break;
            }
        }
        return Ok(());
    }
    let Node::Query {
        source,
        access,
        filter,
        output,
        order,
        window,
        group,
        distinct,
        ..
    } = node
    else {
        unreachable!("a query plans as a query");
    };
    if group.is_some() || distinct.is_some() {
        let input = Input::Table {
            source,
            access,
            filter: filter.as_ref(),
        };
        return group::query(tx, node, input, env, limits, each);
    }
    let read = Read {
        access,
        factor,
        filter: filter.as_ref(),
        order,
        window: *window,
    };
    taken(tx, source, &read, env, |_id, row| {
        each(outputs(output, &row, env)?)
    })
}

/// The outputs of `row`, a result row.
fn outputs(output: &[Output], row: &[Value], env: &Env<'_>) -> Result<Vec<Value>, Error> {
    output
        .iter()
        .map(|o| match eval(&o.value, row, env) {
            Ok(value) => Ok(value.into_owned()),
            Err(err) => Err(*err),
        })
        .collect()
}

/// A query's result: its columns, named and typed by `output`, and `rows`.
fn result_of(output: &[Output], rows: Vec<Vec<Value>>) -> ResultSet {
    let columns = output.iter().map(|o| o.name.clone()).collect();
    let types = output.iter().map(|o| o.ty).collect();
    ResultSet::of(columns, types, rows)
}

/// The rows of `source` that `access` reads, each given to `each` with its id (`None`
/// for a system table's) and its values in the order of the source's columns, each
/// large value read whole, so that `UPDATE` and `DELETE` can take the same read.
///
/// - **The scan**: a table's every row in row id order; a system table's made from the
///   schemas, in the order its module gives.
/// - **An index's ranges** ([`read_index`]): the rows of their ids, as the plan's
///   [`Ids`] asks.
///
/// The read ends as soon as `each` answers [`ControlFlow::Break`].
fn read<C: Connector>(
    tx: &Tx<C>,
    source: &Source,
    access: &Access,
    env: &Env<'_>,
    factor: Factor,
    mut each: impl FnMut(Option<u64>, Vec<Value>) -> Result<ControlFlow<()>, Error>,
) -> Result<(), Error> {
    match (source, access) {
        (Source::Table(table, _), Access::Scan) => scan(tx, table, each)?,
        (Source::System(table, _), Access::Scan) => {
            let schemas = names::schemas(tx, *table)?;
            for row in table.rows(&schemas) {
                if each(None, row)?.is_break() {
                    break;
                }
            }
        }
        (Source::Derived(derived), Access::Scan) => {
            let rows = env.subqueries.derived(derived)?;
            for row in rows.iter() {
                if each(None, row.clone())?.is_break() {
                    break;
                }
            }
        }
        (
            Source::Table(table, _),
            Access::Index {
                index, ranges, ids, ..
            },
        ) => read_index(tx, table, index, ranges, *ids, factor, None, each)?,
        (
            Source::Table(table, _),
            Access::Made {
                index, values, ids, ..
            },
        ) => match made(tx, table, index, values, &[], env)? {
            Made::Nothing => {}
            Made::Scan => scan(tx, table, each)?,
            Made::Ranges(ranges) => {
                read_index(tx, table, index, &ranges, *ids, factor, None, each)?
            }
        },
        (Source::System(..) | Source::Derived(_), Access::Index { .. } | Access::Made { .. }) => {
            unreachable!("a system table and a subquery in FROM have no index")
        }
    }
    Ok(())
}

/// The rows of `source`, a table of the partition, that `access`, a scan or an index's
/// ranges read sorted, reads, but those of the ids `passed` (`docs/sql-ordered-reads-plan.md`,
/// section 10: a read in an index's order that gave up carrying on): an index's ids passed
/// over among those it gathers, before their rows are read; a scan's rows passed over
/// before anything is done with them.
pub(super) fn read_passing<C: Connector>(
    tx: &Tx<C>,
    source: &Source,
    access: &Access,
    factor: Factor,
    passed: &std::collections::BTreeSet<u64>,
    mut each: impl FnMut(Option<u64>, Vec<Value>) -> Result<ControlFlow<()>, Error>,
) -> Result<(), Error> {
    match (source, access) {
        (Source::Table(table, _), Access::Scan) => scan(tx, table, |id, row| match id {
            Some(id) if passed.contains(&id) => Ok(ControlFlow::Continue(())),
            _ => each(id, row),
        }),
        (
            Source::Table(table, _),
            Access::Index {
                index, ranges, ids, ..
            },
        ) => read_index(tx, table, index, ranges, *ids, factor, Some(passed), each),
        _ => unreachable!("a read that carries on is a table's scan or an index's ranges"),
    }
}

/// Every row of `table` in row id order, each given to `each` until it answers
/// [`ControlFlow::Break`].
fn scan<C: Connector>(
    tx: &Tx<C>,
    table: &Table,
    mut each: impl FnMut(Option<u64>, Vec<Value>) -> Result<ControlFlow<()>, Error>,
) -> Result<(), Error> {
    for item in tx.rows(table, 0)? {
        let (id, values) = item?;
        note::walked();
        if each(Some(id), values)?.is_break() {
            break;
        }
    }
    Ok(())
}

/// What a made read of `index` of `table` reads when it opens
/// (`docs/sql-subqueries-plan.md`, section 8): `values` put in, from `row`, the joined row,
/// and from `env`; the table's length read only for a set.
pub(super) fn made<C: Connector>(
    tx: &Tx<C>,
    table: &Table,
    index: &str,
    values: &[Template],
    row: &[Value],
    env: &Env<'_>,
) -> Result<Made, Error> {
    let ix = (table.indexes())
        .find(|ix| ix.name() == index)
        .expect("the plan's index is the table's");
    let mut length = || Ok(tx.index_len(table, index)?);
    ranges_for(ix, table.columns(), values, row, env, &mut length)
}

/// The rows of the ranges of `index`, which never overlap, so that no id comes twice:
///
/// - **`InIndexOrder`**: each range's ids in turn, and each id's row read by `Tx::get`
///   as it comes; no id is held.
/// - **`InReverseOrder`**: its mirror, the ranges last to first and each range's ids
///   last to first, by `Tx::index_range_rev`.
/// - **`Sorted`** and **`Any`**: every range's ids gathered and sorted, then read as
///   [`by_id`] says of the walk they would make ([`Span`]) and the factor of the table's
///   length, in row id order either way (`Any` in the index's order by id before the
///   heuristics plan's gate 1, `docs/sql-heuristics-plan.md`, decision 9); those of `passed`
///   passed over as they are gathered, where given.
#[allow(clippy::too_many_arguments)]
fn read_index<C: Connector>(
    tx: &Tx<C>,
    table: &Table,
    index: &str,
    ranges: &[Range],
    ids: Ids,
    factor: Factor,
    passed: Option<&std::collections::BTreeSet<u64>>,
    mut each: impl FnMut(Option<u64>, Vec<Value>) -> Result<ControlFlow<()>, Error>,
) -> Result<(), Error> {
    if let Ids::InIndexOrder | Ids::InReverseOrder = ids {
        let backward = ids == Ids::InReverseOrder;
        let mut in_turn: Vec<&Range> = ranges.iter().collect();
        if backward {
            in_turn.reverse();
        }
        for range in in_turn {
            let (from, to) = bounds(range);
            let ids = if backward {
                tx.index_range_rev(table, index, from, to)?
            } else {
                tx.index_range(table, index, from, to)?
            };
            for id in ids {
                let id = id?;
                if each(Some(id), get(tx, table, id)?)?.is_break() {
                    return Ok(());
                }
            }
        }
        return Ok(());
    }
    let mut gathered = Vec::new();
    let mut span = Span::default();
    for range in ranges {
        let (from, to) = bounds(range);
        for id in tx.index_range(table, index, from, to)? {
            let id = id?;
            if passed.is_some_and(|passed| passed.contains(&id)) {
                continue;
            }
            span.take(id);
            gathered.push(id);
        }
    }
    if gathered.is_empty() {
        return Ok(());
    }
    // Every row of a table is in each of its indexes.
    let length = tx.index_len(table, index)?;
    let factor = factor.at(length);
    let by_id = by_id(gathered.len() as u64, span.walked(length, factor), factor);
    // Sorted whichever read, `Any`'s too: ids read by id in the index's order pass over
    // the table once for each value they hold (`docs/sql-heuristics-plan.md`, gate 1's
    // decision 9), four times dearer than in id order past the block cache.
    gathered.sort_unstable();
    debug_assert!(
        gathered.windows(2).all(|w| w[0] < w[1]),
        "the ranges of a plan overlap"
    );
    if by_id {
        for id in gathered {
            if each(Some(id), get(tx, table, id)?)?.is_break() {
                break;
            }
        }
        Ok(())
    } else {
        walk(tx.rows(table, gathered[0])?, &gathered, table, each)
    }
}

/// A range's two bounds, as `Tx::index_range` takes them.
pub(super) fn bounds(range: &Range) -> (ops::Bound<&[Value]>, ops::Bound<&[Value]>) {
    let from = range.from.as_ref().map(Vec::as_slice);
    let to = range.to.as_ref().map(Vec::as_slice);
    (from, to)
}

/// The values of the row `id`, which an index gave.
pub(super) fn get<C: Connector>(tx: &Tx<C>, table: &Table, id: u64) -> Result<Vec<Value>, Error> {
    note::by_id();
    tx.get(table, id)?.ok_or_else(|| no_row(table))
}

/// Whether the rows of `ids` gathered ids are read each by its id rather than by a walk
/// that passes `rows` rows: when `ids * factor` is below `rows`.
pub(super) fn by_id(ids: u64, rows: u64, factor: u64) -> bool {
    ids.saturating_mul(factor) < rows
}

/// The least and the greatest of the ids gathered, found as they are gathered
/// (`docs/sql-heuristics-plan.md`, section 3), so that a read of ids side by side is
/// weighed against the walk it would make, not a walk of the table.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Span {
    least: Option<u64>,
    greatest: u64,
}

impl Span {
    /// Takes in one more id.
    pub(super) fn take(&mut self, id: u64) {
        self.least = Some(self.least.map_or(id, |least| least.min(id)));
        self.greatest = self.greatest.max(id);
    }

    /// What a walk of the ids taken costs, in rows walked, in a table of `rows` rows,
    /// for [`by_id`]: the rows from the first id to the last, which the walk passes at
    /// most (ids are leased in runs and rows deleted, so some are gaps), and its start,
    /// a search of the rows record, priced as one row by id (`factor`); never more than
    /// the table. One id, or a few far apart, is still read by id; two or more side by
    /// side are walked. A factor of 0 reads every id by id (`0 < rows`) and `u64::MAX`
    /// walks (`ids * factor` saturates at `u64::MAX`, never below what this gives).
    pub(super) fn walked(&self, rows: u64, factor: u64) -> u64 {
        match self.least {
            Some(least) => rows.min(
                (self.greatest - least)
                    .saturating_add(1)
                    .saturating_add(factor),
            ),
            None => rows,
        }
    }
}

/// The rows of `ids`, sorted and each once, by one walk of `rows`, the table's rows
/// from the first of them on: each row whose id is among them given to `each`, the
/// others passed over, and nothing read after the last, or after `each` answers
/// [`ControlFlow::Break`]. An id the walk passes without meeting its row is
/// [`no_row`].
pub(super) fn walk(
    rows: impl Iterator<Item = Result<(u64, Vec<Value>), magoi::Error>>,
    ids: &[u64],
    table: &Table,
    mut each: impl FnMut(Option<u64>, Vec<Value>) -> Result<ControlFlow<()>, Error>,
) -> Result<(), Error> {
    let mut wanted = ids.iter().copied().peekable();
    if wanted.peek().is_none() {
        return Ok(());
    }
    for item in rows {
        let (id, values) = item?;
        note::walked();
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
        if each(Some(id), values)?.is_break() || wanted.peek().is_none() {
            return Ok(());
        }
    }
    Err(no_row(table))
}

/// An id an index gave whose row the table lacks: the table's rows record is
/// malformed.
pub(super) fn no_row(table: &Table) -> Error {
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

/// What this thread's reads took, for the tests: the rows read by id, and the rows
/// `Tx::rows` gave to a scan or a walk. Nothing outside the tests.
pub(super) mod note {
    #[cfg(test)]
    use std::cell::Cell;

    #[cfg(test)]
    thread_local! {
        static BY_ID: Cell<u64> = const { Cell::new(0) };
        static WALKED: Cell<u64> = const { Cell::new(0) };
        static LENGTHS: Cell<u64> = const { Cell::new(0) };
        static RUNS: Cell<u64> = const { Cell::new(0) };
    }

    /// A table's length read by the planner of a join.
    pub(in crate::sql) fn length() {
        #[cfg(test)]
        LENGTHS.with(|n| n.set(n.get() + 1));
    }

    /// The lengths the planner read since the last call, on this thread.
    #[cfg(test)]
    pub(in crate::sql) fn lengths() -> u64 {
        LENGTHS.replace(0)
    }

    #[cfg(test)]
    thread_local! {
        static COUNTED: Cell<u64> = const { Cell::new(0) };
    }

    /// A range counted by the planner's gather (`docs/sql-counts-plan.md`, section 5).
    pub(in crate::sql) fn counted() {
        #[cfg(test)]
        COUNTED.with(|n| n.set(n.get() + 1));
    }

    /// The ranges the planner counted since the last call, on this thread.
    #[cfg(test)]
    pub(in crate::sql) fn counts() -> u64 {
        COUNTED.replace(0)
    }

    #[cfg(test)]
    thread_local! {
        static STATISTICS: Cell<u64> = const { Cell::new(0) };
        static ANALYSED: Cell<u64> = const { Cell::new(0) };
    }

    /// A table's statistics read by the planner's gather (`docs/sql-statistics-plan.md`,
    /// section 8).
    pub(in crate::sql) fn statistic() {
        #[cfg(test)]
        STATISTICS.with(|n| n.set(n.get() + 1));
    }

    /// The statistics the planner read since the last call, on this thread.
    #[cfg(test)]
    pub(in crate::sql) fn statistics() -> u64 {
        STATISTICS.replace(0)
    }

    /// A read the estimate took the rows of from statistics (section 8): its word
    /// `statistics`.
    pub(in crate::sql) fn analysed() {
        #[cfg(test)]
        ANALYSED.with(|n| n.set(n.get() + 1));
    }

    /// The reads estimated from statistics since the last call, on this thread.
    #[cfg(test)]
    pub(in crate::sql) fn analysed_reads() -> u64 {
        ANALYSED.replace(0)
    }

    /// A row read by its id.
    pub(super) fn by_id() {
        #[cfg(test)]
        BY_ID.with(|n| n.set(n.get() + 1));
    }

    /// A row `Tx::rows` gave.
    pub(super) fn walked() {
        #[cfg(test)]
        WALKED.with(|n| n.set(n.get() + 1));
    }

    /// A run of a subquery (`docs/sql-subqueries-plan.md`, section 7).
    pub(super) fn run() {
        #[cfg(test)]
        RUNS.with(|n| n.set(n.get() + 1));
    }

    /// The runs of subqueries since the last call, on this thread.
    #[cfg(test)]
    pub(in crate::sql) fn runs() -> u64 {
        RUNS.replace(0)
    }

    #[cfg(test)]
    thread_local! {
        static SAVED: Cell<u64> = const { Cell::new(0) };
    }

    /// A run of a correlated subquery a kept answer saved
    /// (`docs/sql-subquery-joins-plan.md`, section 14).
    pub(super) fn saved() {
        #[cfg(test)]
        SAVED.with(|n| n.set(n.get() + 1));
    }

    /// The runs kept answers saved since the last call, on this thread.
    #[cfg(test)]
    pub(in crate::sql) fn saved_runs() -> u64 {
        SAVED.replace(0)
    }

    /// The rows read by id and walked since the last call, on this thread.
    #[cfg(test)]
    pub(in crate::sql) fn take() -> (u64, u64) {
        (BY_ID.replace(0), WALKED.replace(0))
    }

    /// A rule of the rewrite of a block's conditions (`docs/sql-conditions-plan.md`) or of
    /// the pass's proofs (`docs/sql-proofs-plan.md`), as the planner notes that it fired,
    /// for the oracles to count the statements each fired on.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(in crate::sql) enum Rule {
        /// A column's points met with another conjunct of points, or cut by a bound
        /// (section 6).
        Met,
        /// A common factor taken out of an `OR` (section 5).
        Factor,
        /// An `OR` of one column made an `IN` (section 5).
        In,
        /// A condition inferred through an equality (section 8).
        Inferred,
        /// A conjunct of a `HAVING` moved to the `WHERE` (section 10).
        Having,
        /// Aggregates written twice computed once (the proofs plan, section 6).
        Merged,
        /// A `DISTINCT` proved away (section 7).
        Distinct,
        /// Sort keys that order nothing dropped (section 8).
        Keys,
        /// What a subquery's holder does not read left out (section 9).
        Holder,
        /// Two subqueries alike given one number (section 10).
        Shared,
        /// A `UNION`'s arm proved to share no row (section 11).
        UnionAll,
        /// A `LEFT` join whose table gives nothing dropped (section 12).
        Dropped,
        /// An outer join made an inner one (section 13).
        Inner,
        /// A condition of the `WHERE` lent to an outer join's `ON` (section 14).
        Lent,
        /// A table read across a `LEFT` join (section 15).
        Crossed,
        /// A subquery in `FROM` merged into the block around it (the from-merge plan,
        /// section 6).
        FromMerged,
        /// A subquery in `FROM` merged into a block run for each row
        /// (`docs/sql-heuristics-plan.md`, section 9).
        FromMergedRun,
        /// A condition carried into a subquery in `FROM` that stays (section 9).
        Carried,
        /// A correlated `EXISTS` or `IN` made a join to a set (the subquery-joins plan,
        /// section 5).
        SubSet,
        /// A correlated `NOT EXISTS` or `NOT IN` made a `LEFT` join to a set (section 6).
        SubAnti,
        /// A correlated scalar aggregate made a `LEFT` join to its grouping (section 7).
        SubGrouped,
    }

    /// How many values [`Rule`] has.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(in crate::sql) const RULES: usize = Rule::SubGrouped as usize + 1;

    #[cfg(test)]
    thread_local! {
        static FIRED: Cell<[u64; RULES]> = const { Cell::new([0; RULES]) };
    }

    /// `rule` fired, once.
    pub(in crate::sql) fn fired(rule: Rule) {
        #[cfg(test)]
        FIRED.with(|n| {
            let mut counts = n.get();
            counts[rule as usize] += 1;
            n.set(counts);
        });
        let _ = rule;
    }

    /// How often each rule fired since the last call, on this thread, in the order of
    /// [`Rule`].
    #[cfg(test)]
    pub(in crate::sql) fn rules() -> [u64; RULES] {
        FIRED.replace([0; RULES])
    }

    /// How often each rule has fired since the last [`rules`], left as it is, for
    /// [`put_back`].
    #[cfg(test)]
    pub(in crate::sql) fn rules_now() -> [u64; RULES] {
        FIRED.get()
    }

    /// The counts put back as [`rules_now`] gave them: what fired since is forgotten, as
    /// for a set made and undone (`docs/sql-subquery-joins-plan.md`, section 8; the
    /// review's).
    #[cfg(test)]
    pub(in crate::sql) fn put_back(counts: [u64; RULES]) {
        FIRED.set(counts);
    }

    /// How often each rule fired while `f` ran, on this thread.
    #[cfg(test)]
    pub(in crate::sql) fn rules_after<T>(f: impl FnOnce() -> T) -> [u64; RULES] {
        rules();
        let _ = f();
        rules()
    }

    #[cfg(test)]
    thread_local! {
        static ESTIMATES: std::cell::RefCell<Vec<f64>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// The estimate's cost of the loops a join's planner settled on, in rows walked.
    #[cfg(test)]
    pub(in crate::sql) fn estimated(cost: f64) {
        ESTIMATES.with(|e| e.borrow_mut().push(cost));
    }

    /// The estimates of the joins planned since the last call, on this thread, in the
    /// order planned.
    #[cfg(test)]
    pub(in crate::sql) fn estimates() -> Vec<f64> {
        ESTIMATES.with(|e| std::mem::take(&mut *e.borrow_mut()))
    }
}
