//! The SQL layer (`docs/sql-layer-plan.md`, `docs/sql-expressions-plan.md`,
//! `docs/index-picking-plan.md`, `docs/sql-writes-plan.md`,
//! `docs/sql-order-limit-plan.md`, `docs/sql-functions-plan.md`,
//! `docs/sql-aggregates-plan.md`, `docs/sql-joins-plan.md`,
//! `docs/sql-subqueries-plan.md`, `docs/sql-quantified-plan.md`,
//! `docs/sql-row-values-plan.md`, `docs/sql-union-plan.md`, `docs/sql-explain-plan.md`,
//! `docs/sql-conditions-plan.md`, `docs/sql-planner-form-plan.md`,
//! `docs/sql-proofs-plan.md`, `docs/sql-from-merge-plan.md`, `docs/sql-estimate-plan.md`,
//! `docs/sql-counts-plan.md`, `docs/sql-statistics-plan.md`,
//! `docs/sql-subquery-joins-plan.md`, `docs/sql-heuristics-plan.md`,
//! `docs/sql-stop-plan.md`): a statement is parsed by [`prepare`], planned against a
//! transaction of a `tables` partition, and run on it by [`execute`], or by
//! [`execute_with`] where another thread may stop it.
//!
//! ```no_run
//! use magoidb::{Engine, LocalConfig, TreeCaps};
//! use magoidb::model::{self, tables};
//! use magoidb::sql::{self, Params};
//!
//! let config = LocalConfig {
//!     registry: model::registry(),
//!     ..LocalConfig::default()
//! };
//! let engine = Engine::local("data", config)?;
//! engine.create_partition("shop", tables::KIND, TreeCaps::DEFAULT)?;
//! let db = tables::Db::new(&engine.partition("shop")?)?;
//!
//! let prepared = sql::prepare(
//!     "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT COLLATE nocase, UNIQUE (name))",
//! )?;
//! let params = Params::new();
//!
//! let mut tx = db.begin()?;
//! let result = sql::execute(&mut tx, &prepared, &params)?;
//! assert!(result.is_empty());
//! tx.commit()?;
//! # Ok::<_, Box<dyn std::error::Error>>(())
//! ```
//!
//! **The pipeline.** [`prepare`] parses the text and keeps the statement; it reads no
//! schema, so a [`Prepared`] runs in any transaction of any `tables` partition, any
//! number of times. [`execute`] plans the statement against the transaction it is
//! given, which reads but edits nothing, and then runs the plan: for a schema
//! statement, one call on the transaction, which checks everything of its own before
//! its first edit. A statement that is refused leaves the transaction as it was.
//! [`create_plan`] gives the plan `execute` would run, without running it; its
//! `Display` form is its text.
//!
//! **`EXPLAIN`** (`docs/sql-explain-plan.md`). `EXPLAIN <statement>` plans the statement as
//! `execute` would and gives the plan's text, one TEXT column, `plan`, a row a line, and
//! runs nothing: no row is read, no subquery run, and a write or a schema statement
//! changes nothing. Its refusals are the statement's, its parameters the statement's. The
//! text writes every read, the loops' order, the filters, grouping, sort, window,
//! subqueries and writes, each expression as SQL with names; it is for reading, and
//! changes with the planner.
//!
//! **The transaction is the caller's.** `execute` neither begins nor commits: several
//! statements, and calls of the Rust API, can run in one transaction, and all of it
//! commits together or not at all. `COMMIT` and `ROLLBACK` are refused; a rejected
//! commit is the caller's to run again, from `begin`, as with the Rust API.
//!
//! **Stopping.** [`execute_with`] runs a statement with a flag that any thread may set, and
//! with limits on what it holds: it then ends with [`Error::Stopped`]. It changed nothing,
//! and the transaction can go on; or it was part way through its writes, and the
//! transaction is over ([`Tx::is_ended`]).
//!
//! **Names.** A quoted name matches exactly; an unquoted one without regard to ASCII
//! case, the name spelled exactly as written first. A new name may not equal a stored
//! one of its kind without regard to ASCII case, and is stored as written.
//!
//! **System tables.** The schema `system` holds five tables whose rows the layer makes
//! from the transaction at each read: `system.tables`, `system.columns`,
//! `system.indexes` and `system.index_columns` from its schemas, and `system.statistics`
//! from the statistics `ANALYZE` kept (`docs/sql-statistics-plan.md`, section 7). They
//! list themselves, and none can be written.
//!
//! **Queries.** `SELECT [DISTINCT] <items> FROM [system.]<table> [[AS] alias] [WHERE
//! <expression>] [GROUP BY <keys>] [HAVING <expression>] [ORDER BY <keys>] [LIMIT <count>
//! [OFFSET <offset>]]`: one table, read through one index
//! if the `WHERE` compares an indexed column with a constant, the index picked by a rule
//! from the schema alone and the rest of the `WHERE` kept as a filter, and read whole by
//! a scan otherwise; both give the same rows (`docs/index-picking-plan.md`). The rows
//! the `WHERE` keeps are sorted by the order an index keeps, `DESC` its exact reverse,
//! and cut to the window, and only then are the select items evaluated, for the rows
//! returned. A `LIMIT` and an `OFFSET` are INTEGER constants settled when the plan is
//! made; a `LIMIT` with no `ORDER BY` takes the rows of lowest row id; with an `ORDER
//! BY` and a `LIMIT`, an index that holds the order is read in it, forwards or
//! backwards, and stops early, under a budget of rows read by id past which it sorts
//! (`docs/sql-order-limit-plan.md`). Rows that tie in every key come in no promised
//! order; with neither part, no order is promised. Every expression is
//! given a type when the plan is made, and nothing converts by itself ([`Error::Type`]); NULL is
//! three-valued, and `WHERE` keeps a row whose value is TRUE; two values of one type
//! compare as an index of `tables` orders them (`tables::Collations::compare`), an
//! INTEGER and a REAL exactly as numbers. A value that cannot be computed is an error
//! when a row reaches it ([`Error::Evaluation`]), or for a `LIMIT` or an `OFFSET` when
//! the plan is made. A parameter takes its value, and its
//! value's type, when the plan is made ([`Params`]).
//!
//! **Joins** (`docs/sql-joins-plan.md`). `FROM` takes several tables, each joined to
//! everything written before it: by a comma or `CROSS JOIN` with no condition, by `[INNER]
//! JOIN ... ON`, or by `LEFT JOIN ... ON` and `RIGHT JOIN ... ON`, which keep the rows that
//! match nothing with NULLs for the other side; `FULL JOIN` is refused. The joined row is the
//! tables' columns side by side in the order written; a bare name is found among all of
//! them, and one two tables have is `Ambiguous`. The planner reads the tables as nested loops,
//! in an order it chooses by an estimate from their lengths, read when the plan is made: no
//! table crosses an outer join, and `CROSS JOIN` keeps its table after those written before
//! it. Each conjunct is evaluated as soon as the tables it reads have their rows. A later
//! table is looked up through an index whose ranges are made from each outer row, or held in
//! memory, up to 64 MiB for the statement's held tables, and past it read again for each
//! outer row. The rows come in the loops' order; the tail, aggregates and `DISTINCT` take
//! them as they take one table's.
//!
//! **Subqueries** (`docs/sql-subqueries-plan.md`). A scalar subquery `(SELECT ...)`, of one
//! column and at most one row, its value or NULL; `[NOT] EXISTS (SELECT ...)`; and `x [NOT]
//! IN (SELECT ...)`, of one column, as `x = c` would compare: wherever an expression stands
//! but a `LIMIT` and an `OFFSET`, in a query and in a write. A name a subquery does not find
//! among its own sources is looked for in the queries around it, outward, a column before an
//! alias at each, and captured when the subquery is run; a subquery that captures nothing is
//! run at most once a statement, when an expression first reaches it, and its result kept,
//! and one that captures is run each time. A read can take its ranges from a captured value,
//! from an uncorrelated scalar subquery's value or from an `IN`'s set, made when it opens. A
//! subquery in `FROM`, `(SELECT ...) [AS] name`, is a source whose rows are run whole, once,
//! into memory; it sees nothing outside itself. A `WHERE` and an `ON` find a select item's
//! alias, after a column of the name.
//!
//! **Quantified comparisons** (`docs/sql-quantified-plan.md`). `x op ANY (SELECT ...)`,
//! `SOME` the same, and `x op ALL (SELECT ...)`, for each of the six comparisons, of one
//! column compared as `x op c` would be: `ANY` TRUE if a comparison is TRUE, `ALL` FALSE if
//! one is FALSE, else NULL if one is NULL; over no rows `ANY` FALSE and `ALL` TRUE, whatever
//! `x` is. `= ANY` is `IN` and `<> ALL` is `NOT IN`. An uncorrelated one reads its subquery
//! once and keeps the least and the greatest of its values, whether a NULL was among them
//! and whether there was a row, and answers from them; a correlated one stops at the first
//! value that decides it. `c < ANY`, `<=`, `>` and `>=` of `ANY` or `ALL`, uncorrelated, read
//! as one bound of an index on `c`, made when the read opens.
//!
//! **`UNION` and `UNION ALL`** (`docs/sql-union-plan.md`). Two `SELECT`s or more joined by
//! `UNION` or `UNION ALL`, with one `ORDER BY` and one `LIMIT` after the last: each
//! `SELECT` planned and read as a query of its own, with no tail; a chain applying from
//! left to right, so that the rows of the arms up to the one after the last plain `UNION`
//! are given once, as `DISTINCT` compares rows, and the rest whole, arm by arm; the
//! result's columns named by the first, each of one type and, for TEXT, one collation
//! across them, settled as a comparison settles it; the sort keys any expression over the
//! result row. A compound stands wherever a query does, a subquery of every form among
//! them, and a `LIMIT` with no `ORDER BY` stops its read once the window is full.
//!
//! **Aggregates, `GROUP BY`, `HAVING` and `DISTINCT`** (`docs/sql-aggregates-plan.md`). A
//! query with a `GROUP BY` or an aggregate (`count`, `sum`, `avg`, `min`, `max`) in a
//! select item gathers the rows its `WHERE` keeps into groups, the rows equal in every
//! key in the order an index keeps, and its select items, `HAVING` and sort keys read a
//! group row: the columns of the row the group shows (its first, the row of lowest id,
//! or the row of the query's one `min` or `max`) and then its aggregates. With no `GROUP
//! BY` there is one group, even of no rows. An aggregate anywhere else is
//! [`Error::Invalid`]. `SELECT DISTINCT` gives equal result rows once, a sort key being
//! that of the row kept, the first read. Their rows are read in row id order by any
//! access, so a query gives the same rows in the same order through an index as by a
//! scan, and nothing of their tail stops the read.
//!
//! **Functions and `LIKE`** (`docs/sql-functions-plan.md`). Seventeen scalar functions,
//! found by the rule of names (`length`, `lower`, `upper`, `substr`, `trim`, `ltrim`,
//! `rtrim`, `replace`, `instr`, `concat`, `abs`, `round`, `floor`, `ceil`, `mod`,
//! `coalesce`, `nullif`), each taking the types it names and nothing converted; a NULL
//! argument gives NULL, but in `coalesce`, which alone stops at its first argument that
//! is not NULL, and as `nullif`'s second; a call of constants is folded, and a value
//! longer than [`MAX_TEXT`] is an error. `value [NOT] LIKE pattern [ESCAPE escape]` matches by the
//! collation a comparison of the value and the pattern would use, with no escape
//! character unless `ESCAPE` gives one; a constant pattern is read once, and its stem,
//! its characters before the first wildcard, is read as a range of an index on the
//! value's column, the `LIKE` kept as a filter. `REGEXP` is refused.
//!
//! **Writes.** `INSERT INTO t [(columns)] VALUES (...), ...` or `INSERT ... query`,
//! `UPDATE t SET column = expression, ... [WHERE ...]` and `DELETE FROM t [WHERE ...]`, on
//! one table of the partition. A write is planned as a query is, every name resolved and
//! every expression typed; a value stored is of its column's type or an untyped NULL,
//! and a column an `INSERT` leaves out is NULL. When it runs it first gathers
//! everything it will write, reading rows (an `UPDATE`'s and a `DELETE`'s `WHERE` read
//! through an index as a query's would) and evaluating every expression against the
//! rows as read, and then applies it with one batch call on `tables` (`insert_rows`,
//! `update_rows`, `delete_rows`), which checks the whole statement, each unique key as
//! the statement leaves the table, before its first edit. So a write refused anywhere
//! changes nothing, an `UPDATE` never reads a row it wrote, and `SET id = id + 1` runs.
//! [`ResultSet::rows_changed`] counts the rows written. An `UPDATE` and a `DELETE` take
//! a query's `ORDER BY` and `LIMIT`, and write the window's rows.
//!
//! **What runs**: `CREATE TABLE`, `DROP TABLE`, `ALTER TABLE`'s `ADD` and `DROP` of a
//! column (a `DEFAULT` there the fill of the rows before the column, not a default),
//! `CREATE INDEX`, `DROP INDEX`, a query on one table or a join, with subqueries, `INSERT`,
//! `UPDATE`, `DELETE` and `ANALYZE`, and `EXPLAIN` and `EXPLAIN ESTIMATE` of any of them
//! but `ANALYZE`. Every other statement parses and is refused ([`Error::Unsupported`]),
//! `ALTER TABLE ... RENAME` among them.

mod error;
mod exec;
mod explain;
mod expr;
mod names;
mod params;
mod plan;
mod result;
mod system;

#[cfg(test)]
mod tests;

pub use error::{Error, NameError, ParameterError};
pub use expr::text::MAX_TEXT;
pub use params::Params;
pub use plan::Plan;
pub use result::ResultSet;
pub use sqlparse::{ParseError, Span};

use sqlparse::ast::Statement;

use crate::engine::{Connector, StopFlag};
use crate::model::tables::Tx;
use exec::memory::Most;

/// A parsed statement, and its text. It holds no reference to a database: it can run
/// in any transaction of any `tables` partition, any number of times.
#[derive(Debug, Clone)]
pub struct Prepared {
    sql: String,
    statement: Statement,
    references: bool,
}

impl Prepared {
    /// The same statement, whose result gives large BLOB values by reference
    /// ([`Value::Stored`](crate::model::tables::Value::Stored)), their bytes not read, where it
    /// can: those of a column that a query on one table names as a plain item and nowhere else,
    /// with no `DISTINCT`, grouping or compound. [`Tx::open_stored`] reads them. Anywhere else
    /// nothing changes.
    pub fn by_reference(self) -> Self {
        Self {
            references: true,
            ..self
        }
    }

    /// The text it was prepared from.
    pub fn sql(&self) -> &str {
        &self.sql
    }
}

/// Parses `sql`, one statement, optionally ended by `;`. Refused only if it does not
/// parse ([`Error::Parse`]): what depends on a schema is found when it runs.
pub fn prepare(sql: &str) -> Result<Prepared, Error> {
    let statement = sqlparse::parse(sql).map_err(Error::Parse)?;
    Ok(Prepared {
        sql: sql.to_string(),
        statement,
        references: false,
    })
}

/// The plan [`execute`] would run for `prepared` in `tx` with `params`: every name
/// resolved and everything the planner checks checked, and nothing edited. It returns
/// every error the planner gives `execute`. A plan that is made can still be refused
/// when it runs, by what the transaction alone checks.
///
/// `plan.to_string()` is the plan's text, the lines an `EXPLAIN` of the statement gives
/// joined by line feeds. The plan of an `EXPLAIN` is the plan of the statement inside,
/// marked: its text is that statement's, and `execute` gives it as rows.
pub fn create_plan<C: Connector>(
    tx: &Tx<C>,
    prepared: &Prepared,
    params: &Params,
) -> Result<Plan, Error> {
    let mut plan = plan::plan(tx, &prepared.sql, &prepared.statement, params)?;
    if prepared.references {
        plan.refer();
    }
    Ok(plan)
}

/// [`create_plan`], a join planned by `choices` in place of the planner's: for the
/// tests.
#[cfg(test)]
pub(in crate::sql) fn create_plan_with<C: Connector>(
    tx: &Tx<C>,
    prepared: &Prepared,
    params: &Params,
    choices: &plan::Choices,
) -> Result<Plan, Error> {
    plan::plan_with(tx, &prepared.sql, &prepared.statement, params, choices)
}

/// What stops a statement run by [`execute_with`] before its end. The default stops none:
/// a flag of its own, and no limit.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Set by any thread, at any time, it stops the statement. The statement's own: it is
    /// never cleared, and the limits below set it too.
    pub stop: StopFlag,
    /// The most bytes of rows the statement may hold at a time: past it, it is stopped with
    /// [`StopReason::Memory`](crate::engine::StopReason::Memory).
    pub memory: u64,
    /// The most bytes a query's result may take: past it, the query is stopped with
    /// [`StopReason::ResultTooLong`](crate::engine::StopReason::ResultTooLong).
    pub result: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            stop: StopFlag::new(),
            memory: u64::MAX,
            result: u64::MAX,
        }
    }
}

/// Plans `prepared` against `tx` and runs it there with `params`. A statement that is
/// refused leaves the transaction as it was, but for a failure inside the transaction's
/// own edits, which ends it ([`Tx::is_ended`]).
pub fn execute<C: Connector>(
    tx: &mut Tx<C>,
    prepared: &Prepared,
    params: &Params,
) -> Result<ResultSet, Error> {
    run(tx, prepared, params, Most::ANY)
}

/// [`execute`], which `limits` can stop: planning and running both. A statement whose flag is
/// set ends with [`Error::Stopped`] at its next look at it, whatever else went wrong
/// meanwhile; one that finished first gives its result. It changed nothing, or it ended the
/// transaction ([`Tx::is_ended`]).
pub fn execute_with<C: Connector>(
    tx: &mut Tx<C>,
    prepared: &Prepared,
    params: &Params,
    limits: &Limits,
) -> Result<ResultSet, Error> {
    let most = Most {
        memory: limits.memory,
        result: limits.result,
    };
    tx.stoppable(&limits.stop, |tx| run(tx, prepared, params, most))
}

/// Plans and runs `prepared`, an error met while the transaction's flag is set given as
/// [`Error::Stopped`].
fn run<C: Connector>(
    tx: &mut Tx<C>,
    prepared: &Prepared,
    params: &Params,
    most: Most,
) -> Result<ResultSet, Error> {
    let result =
        create_plan(tx, prepared, params).and_then(|plan| exec::run_within(tx, plan, most));
    result.map_err(|err| match tx.stop_flag().and_then(StopFlag::reason) {
        Some(why) => Error::Stopped(why),
        None => err,
    })
}
