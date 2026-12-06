# Client guide: SQL

`db::sql` runs SQL on a transaction of a `tables` partition ([`tables.md`](tables.md)).
It runs five schema statements, `CREATE TABLE`, `DROP TABLE`, `ALTER TABLE` (`ADD` and
`DROP` of a column), `CREATE INDEX` and `DROP INDEX`; `ANALYZE`, which keeps statistics of a table for the planner (section 4);
queries, `SELECT [DISTINCT] <items> FROM <sources> [WHERE <expression>]
[GROUP BY <keys>] [HAVING <expression>] [ORDER BY <keys>] [LIMIT <count> [OFFSET
<offset>]]`, on tables of the partition and system tables, which read the schema as
rows, several joined by a comma, `CROSS JOIN`, `JOIN`, `LEFT JOIN` and `RIGHT JOIN`
(section 4, "Joins"), with the five aggregates (`count`, `sum`, `avg`, `min`, `max`); and the
three writes, `INSERT`, `UPDATE` and `DELETE`, on one table of the partition, an
`UPDATE` and a `DELETE` with the same `ORDER BY` and `LIMIT`. Their expressions take
seventeen scalar functions and `LIKE` (sections 5.8 to 5.10), and subqueries: a query as
a value, under `EXISTS` and after `IN`, and in `FROM` where a table stands (section 4,
"Subqueries"). A query, an `UPDATE` or a
`DELETE` whose `WHERE` compares an
indexed column with a constant, or matches it with a pattern that starts with literal
text, reads through that index, and one whose `ORDER BY` an index holds, with a
`LIMIT`, can read in that index's order and stop; an `OR` or an `AND` of conditions on
several indexes can read them all, an index can be read past a first column the `WHERE`
does not hold, and an index that gives every column a query names is read alone, no row
read; any other reads its whole table, and only the columns it names. Of
two indexes that could, a rule picks one, and where a count of the rows each one's ranges
hold costs a quarter of the table's length or less, the counts pick the cheaper, weighing
an index that holds the `ORDER BY` beside them, as do the statistics of a table analysed
(section 4, "Reading through an index"). `count(*)`, `min` and `max` can be answered from
an index's length and ends, and a `GROUP BY` from hops along an index (section 4,
"Aggregate queries"). Its
conditions are rewritten before the read is chosen: an `OR` of points of one column is
an `IN`, an `OR`'s common factor is taken out, a condition is inferred through an
equality of two columns, and a `HAVING` on a key is a condition of the `WHERE` (section
4, "Reading through an index").
`EXPLAIN` before any statement it runs gives that statement's plan as text, a row a line,
and runs nothing; `EXPLAIN ESTIMATE` gives the same plan with the planner's estimate of
each read and each block, its rows and its cost (section 4, "`EXPLAIN`"). Every other
statement parses and is refused.
The calls of `tables.md` work beside it, in the same transaction if you wish.

The rustdoc in `src/sql.rs` and `src/sql/` is the reference for each call.
`docs/sql-layer-plan.md`, `docs/sql-expressions-plan.md`,
`docs/index-picking-plan.md`, `docs/sql-writes-plan.md`,
`docs/sql-order-limit-plan.md`, `docs/sql-functions-plan.md`,
`docs/sql-aggregates-plan.md`, `docs/sql-joins-plan.md`,
`docs/sql-subqueries-plan.md`, `docs/sql-conditions-plan.md` and
`docs/sql-estimate-plan.md` are the design. The dialect
the parser takes is in
`docs/sqlparse.md`.

Every snippet here was compiled and run as written on a local system on 25 November
2026, those of subqueries and of section 7 on 26 November, and that of `EXPLAIN` on 27
November, run again the same day with the conditions rewritten, with the snippet of the
rewrite in section 4. The rewrite's rules that no snippet shows (section 4, "Reading
through an index", and the estimate's two rules in its part on joins) were not run as
snippets: the tests of `src/sql/tests/conditions.rs` and `join_order.rs` hold them. The
rows of the two-client tables in section 8 are run by the tests in
`src/sql/tests/concurrent.rs` and the script files of `sqltests/transactions/`, on a
simulated cluster. `EXPLAIN ESTIMATE` and the estimate's sizes and costs (section 4, 28
November 2026) were not run as snippets: the tests of `src/sql/tests/estimates.rs` and
the script file `sqltests/explain/estimates.sqltest` hold every line and number shown,
the example's, priced by default, in `the_guides_example_priced_by_default`.
Nor were the counts and the picks by cost (section 4, "Reading through an index", and
its part on joins, 29 November 2026): the tests of `src/sql/tests/numbers.rs` hold each
example and number given. `ANALYZE`, `system.statistics` and what the planner takes of
statistics (29 November 2026) were run as snippets for the statement and the system
table, and the numbers by the tests of `src/sql/tests/statistics.rs` and the script files
`sqltests/schema/analyze.sqltest` and `sqltests/explain/estimates.sqltest`. Every snippet
was run again on 2 December 2026 with the new reads (`docs/sql-new-reads-plan.md`), and
the snippet of the new reads' `EXPLAIN` lines in section 4 with them; what they read past
those lines, their weighing and their numbers were not run as snippets: the tests of
`src/sql/tests/new_reads.rs` and `explain.rs`, the oracles, and the script files of
`sqltests/index/reads.sqltest` and `sqltests/explain/` hold them. The snippet of `ALTER
TABLE` (section 4) was run as written on 3 December 2026, after the quick start's, with
each refusal, the 4,024 slots and the rows of section 8's two-client table it adds; the
tests of `src/sql/tests/alter_table.rs` and the script files of `sqltests/` hold them
too. That of `execute_with` (section 3) was run on 4 December 2026, and what it says is
counted is held by the tests of `src/sql/tests/memory.rs`.

## 1. The model

- **A statement is prepared once and run in a transaction.** `sql::prepare` parses the
  text and reads no schema, so a `Prepared` runs in any transaction of any `tables`
  partition, any number of times. `sql::execute` plans it against the transaction it
  is given, then runs the plan there.
- **The transaction is yours.** You begin it with `tables::Db::begin` and commit it
  with `tables::Tx::commit`; `execute` does neither. Several statements, and calls of
  the Rust API, can run in one transaction, and all of it commits together or not at
  all. `COMMIT` and `ROLLBACK` are refused: drop the transaction to roll it back.
- **A statement that is refused changes nothing**, and the transaction goes on. Every
  name is resolved and everything the planner checks is checked before the first edit,
  and each `tables` call checks what is its own before it edits. A write of many rows
  keeps it too: it **gathers, then applies**. It first reads every row it needs and
  evaluates every expression, editing nothing; then it makes one batch call on
  `tables` (`insert_rows`, `update_rows`, `delete_rows`), which checks every row, and
  each unique key as the statement leaves the table, before its first edit. Only a
  failure inside `tables`' own edits (a block that could not be read, a write stopped part
  way) ends the transaction, as with the Rust API (section 8).
- **A schema statement is one call on `tables`**: `create_table`, `drop_table`,
  `add_column`, `drop_column`, `create_index`, `drop_index`. Their costs, their limits and their conflicts are
  those of `tables.md`, sections 6 and 9. **A write is one batch call**, and writes
  what the same rows written one call at a time write: its conflicts and its rules
  (`BuildWithRows`, leases of row ids) are the Rust API's.
- **A query reads through an index, or its whole table.** If its `WHERE` compares a
  column with a constant in a way an index of the table answers, it reads the rows of
  ranges of that index (`tables::Tx::index_range`), one index picked by a rule from the
  schema alone, or by cost where the planner has numbers, and now and then several
  indexes, their ids met or joined; otherwise every row, with `tables::Tx::rows`. It reads
  only the columns the statement names (`tables::Tx::get_of`, `rows_of`), and where an
  index's entries give them all, the index alone (`tables::Tx::index_entries`). Either
  way it keeps the rows its `WHERE` makes TRUE, sorts them by its `ORDER BY` and cuts them
  to its `LIMIT`, and makes a result row of each it keeps from the select items, and gives
  the same rows (section 4, "Reading through an index"). An `UPDATE` and a `DELETE`
  read their rows the same way.
- **A join reads its tables as nested loops**, in an order the planner chooses by an
  estimate from the tables' lengths: the first read as one table is, each later one
  looked up through an index for each outer row or held in memory, searched by the
  columns an equality joins it on (section 4, "Joins").
- **Types are strict and settled when the plan is made** (section 5). Nothing
  converts by itself: `int_col = '12'` and `WHERE 1` are refused before any row is
  read, and `CAST` is the one conversion.
- **The system tables** of the schema `system` show the transaction's schemas as
  rows (section 7). Nothing is stored for them, and none can be written.

## 2. Quick start

```rust
use db::magoi::{LocalConfig, Magoi, TreeCaps};
use db::model::{self, tables};
use db::model::tables::{Type, Value};
use db::sql::{self, Params};

let config = LocalConfig {
    registry: model::registry(),
    ..LocalConfig::default()
};
let magoi = Magoi::local("data", config)?;
magoi.create_partition("shop", tables::KIND, TreeCaps::DEFAULT)?;
let db = tables::Db::new(&magoi.partition("shop")?)?;

let create = sql::prepare(
    "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT COLLATE nocase, UNIQUE (name))",
)?;
let params = Params::new();

let mut tx = db.begin()?;
let result = sql::execute(&mut tx, &create, &params)?;
assert!(result.is_empty()); // A schema statement returns no rows.
let insert = sql::prepare("INSERT INTO users (id, name) VALUES (1, 'Ann'), (2, 'Bob')")?;
let result = sql::execute(&mut tx, &insert, &params)?;
assert_eq!(result.rows_changed(), 2); // A write returns no rows, and counts them.
tx.commit()?;

let mut tx = db.begin()?;
let query = sql::prepare("SELECT id, name, id * 10 AS score FROM users WHERE name = ?")?;
let result = sql::execute(&mut tx, &query, &Params::positional([Value::text("ANN")]))?;
assert_eq!(result.columns(), ["id", "name", "score"]);
assert_eq!(result.types(), [Some(Type::Integer), Some(Type::Text), Some(Type::Integer)]);
assert_eq!(result.rows(), [[Value::Integer(1), Value::text("Ann"), Value::Integer(10)]]);

let indexes = sql::execute(
    &mut tx,
    &sql::prepare("SELECT name FROM system.indexes WHERE table_name = 'users'")?,
    &params,
)?;
assert_eq!(indexes.rows(), [[Value::text("users_pkey")], [Value::text("users_name_key")]]);
# Ok::<_, Box<dyn std::error::Error>>(())
```

`name = ?` compares by the column's collation, `nocase`, so `'ANN'` finds `Ann`, read
through the unique key's index, `users_name_key`.

## 3. The calls

| Call | What it does |
| --- | --- |
| `sql::prepare(text)` | Parses one statement, optionally ended by `;`, and returns a `Prepared`. `Error::Parse` if it does not parse; nothing else. |
| `Prepared::sql()` | The text it was prepared from. A `Prepared` is `Clone` and holds no reference to a database. |
| `Prepared::by_reference()` | The same statement, whose result gives large BLOB values as `Value::Stored`, not read, where it can ("Large values", below). |
| `Params::new()`, `Params::positional(values)`, `.named(name, value)` | The values of a statement's parameters: positional ones for `?` and `?N`, named ones by their whole name (`":a"`). Each parameter takes its value, and the value's type, when the plan is made (section 5.7). A parameter with no value, and a value no parameter uses, are `Error::Parameter`. |
| `sql::execute(&mut tx, &prepared, &params)` | Plans the statement against `tx` and runs it there. Returns a `ResultSet`. For `EXPLAIN <statement>`, the statement's plan as text, a row a line, and nothing run; for `EXPLAIN ESTIMATE <statement>`, the same with the planner's numbers (section 4, "`EXPLAIN`"). |
| `sql::execute_with(&mut tx, &prepared, &params, &limits)` | `execute`, which another thread can stop, and which stops itself past a limit on what it holds ("Stopping a statement", below). |
| `sql::create_plan(&tx, &prepared, &params)` | The `Plan` that `execute` would run, made and not run: every refusal of the planner, no row read and nothing edited. What it reads besides the schemas is tables' lengths, a `Tx::index_len` each: of each table of a join, of the table of a subquery's block of one table, of a table with two reads to weigh (two indexes that could read a query's or a write's conditions, or one that could and an index that holds its `ORDER BY` and `LIMIT` read whole, the same index or another, or one that could and holds them, weighed in its order against itself sorted), of the tables of a query with a correlated subquery that an index answers or whose outer columns are no key (`docs/sql-heuristics-plan.md`, section 8), of a table read by a read made when it opens whose index holds an `ORDER BY` under a `LIMIT`, and of one whose `WHERE` no index takes where an index holds the first of its sort keys (`docs/sql-ordered-reads-plan.md`, sections 8 and 9), of a table whose `WHERE` several indexes or an index read past its first column could read where nothing above read its length, and of one whose `GROUP BY` an index could answer by hops (`docs/sql-new-reads-plan.md`, sections 10 to 12), and under `EXPLAIN ESTIMATE` of every table; beside each length, the table's statistics (`Tx::statistics`, one record read whole, `None` for a table never analysed; section 4, "`ANALYZE`"); and, where a count costs a quarter of the table's length or less and the table is picked by cost or estimated, counts of the ranges an index would read, or each arm of an `OR` read through several indexes (`Tx::index_count`, which searches the index and can read the rows a search compares with, `tables.md` section 5; section 4, "Reading through an index"). A statement of one table with no subquery and no two reads to weigh (one index at most that could read its conditions, and none read whole for its `ORDER BY` and `LIMIT` beside it, nor holding them itself, no `OR` that several indexes could read, no index it could read past its first column, and no grouping an index could answer by hops) reads none. Its `Display` form is its text, the lines an `EXPLAIN` of the statement gives joined by line feeds (`plan.to_string()`); its `Debug` form shows what it holds, the index a query reads among it (section 4). The plan of an `EXPLAIN` is its statement's, marked: its text is the statement's text, and an `EXPLAIN ESTIMATE`'s with the numbers. |
| `ResultSet` | `columns()` (the names), `types()` (each column's `Option<tables::Type>`), `rows()` (each a `Vec<Value>`), `into_rows()` (the rows, taken), `len()`, `is_empty()`, `rows_changed()`. Owned: commit with it in hand. A schema statement gives no columns, no rows and 0, whether or not it did anything; a query changes 0 rows; a write gives no columns and no rows, and `rows_changed()` the rows it inserted, updated or deleted. |

`execute`, `execute_with` and `create_plan` are generic over the connector, as `tables::Tx` is.

**`sql::Error`:**

| Variant | When |
| --- | --- |
| `Parse(ParseError)` | The text does not parse. From `prepare` only. |
| `Unsupported { what, span }` | The statement parses and the layer does not run it, or a part of it. `span` is the part's, `None` for a whole statement and for a part with no span of its own. |
| `Name { kind, name, span }` | A name that cannot be used, as written, with its span. `kind` is a `NameError`: `NoTable`, `TableExists`, `NoIndex`, `IndexExists`, `NoColumn`, `DuplicateColumn`, `NoCollation`, `NoSchema`, `NoFunction` (a function the layer does not know), `Ambiguous`. |
| `Invalid { what, span }` | A statement that contradicts itself, or asks for what the layer refuses: a second primary key, a `COLLATE` on a column that is not TEXT or given twice, a key naming a column twice, an invented index name over 255 bytes, a change to the schema `system` (a write to a system table among them), `ANALYZE` of a system table, `DROP INDEX` of a constraint's index, two collations in one comparison or `LIKE`, `*` or `DISTINCT` in a call of a scalar function, `*` in an aggregate that is not `count`, a call with another number of arguments than its function takes, an aggregate where none may stand or an alias of one there (section 5.10), a `HAVING` on a query that groups nothing, a row of `VALUES` or a source query without a value for each column, a column list that leaves out a NOT NULL column, a `LIMIT` or an `OFFSET` below zero or NULL, an upload anywhere but as a value stored; of `ALTER TABLE`, a NOT NULL column added with no fill or a NULL one, a `DEFAULT` given twice or over 255 bytes, and a `DROP` of a column an index names or of a table's last column. |
| `Type { what, found, span }` | An expression of the wrong type, found when the plan is made. `what` says what was wanted (`` `=` takes two values of one type ``, `a value for a REAL column`); `found` is the types of the operands looked at, `None` for an untyped NULL; the span is the one operand's when one is wrong, the whole form's when two disagree. |
| `Evaluation { what, span }` | A value that cannot be computed, found when a row reaches it, or for a `LIMIT`, an `OFFSET` or an `ALTER TABLE`'s `DEFAULT` when the plan is made: `integer overflow` (of a `sum` too, when its group ends), `division by zero`, a cast whose value does not convert, a function's (`a negative length`, `a value too long`), a `LIKE`'s escape (`a LIKE escape that is not one character`, `a LIKE pattern that ends in its escape`), and a `LIKE` of constants too long to evaluate in a `LIMIT`, an `OFFSET` or a `DEFAULT` (section 5.8). The span is the form's: a call's, a `LIKE`'s. |
| `Parameter { kind, name, span }` | `kind` is a `ParameterError`: `NoValue`, a parameter of the statement with no value, at its span; or `Unused`, a value no parameter uses, with no span. `name` is the parameter as numbered or named, `?2` or `:a`. |
| `Db(magoi::Error)` | What `tables` or the layers below returned: a name over 255 bytes, too many columns, a unique key the rows break, `BuildWithRows`, a block that could not be read; and of a write, a NULL for a NOT NULL column (`NotNull`, naming the column), a key a row the statement leaves alone holds (`Duplicate`, naming that row's id), a key two rows of the statement would take (`DuplicateRows`, naming their positions among the rows the statement writes, counted from 0: for an `INSERT` its rows in order, for an `UPDATE` the rows in the order its read gave them, which is not promised and names no row), a row too long (`RowTooLong`), a lease of row ids in doubt (`LeaseInDoubt`). None has a span. `tables::Error::of(&err)` finds the model's own. |
| `Stopped(StopReason)` | The statement's flag was set (below): `Cancelled`, `TimedOut`, `Closing`, `Memory` or `ResultTooLong`. From `execute_with`, or from `execute` inside `tables::Tx::stoppable`. |

A span is a byte range of the text (`sql::Span`, the parser's). An error prints as the
parser's do, with the byte it starts at. `sql::ParseError` and `sql::Span` are the
parser's types, so an application names nothing in `sqlparse`.

```rust
use db::sql::{Error, NameError};

let mut tx = db.begin()?;
match sql::execute(&mut tx, &sql::prepare("DROP TABLE nope")?, &params) {
    Err(Error::Name { kind: NameError::NoTable, name, span }) => {
        assert_eq!((name.as_str(), span.start), ("nope", 11));
    }
    other => panic!("{other:?}"),
}
match sql::execute(&mut tx, &sql::prepare("SELECT name FROM users WHERE id = '1'")?, &params) {
    Err(Error::Type { what, found, span }) => {
        assert_eq!(what, "`=` takes two values of one type");
        assert_eq!(found, [Some(Type::Integer), Some(Type::Text)]);
        assert_eq!(span.start, 29);
    }
    other => panic!("{other:?}"),
}
match sql::execute(&mut tx, &sql::prepare("SELECT 10 / (id - 1) FROM users")?, &params) {
    Err(Error::Evaluation { what, .. }) => assert_eq!(what, "division by zero"),
    other => panic!("{other:?}"),
}
```

### Large values

A BLOB that is not to be held in memory is uploaded first (`tables::Db::upload`,
[`tables.md`](tables.md), section 4), and given as a parameter:

```rust
let mut upload = db.upload();
upload.append(&[7; 100_000])?;
let data = tables::Value::upload(upload.finish()?);

let mut tx = db.begin()?;
sql::execute(&mut tx, &sql::prepare("CREATE TABLE files (id INTEGER, data BLOB)")?, &params)?;
let insert = sql::prepare("INSERT INTO files VALUES (1, ?)")?;
sql::execute(&mut tx, &insert, &Params::positional([data]))?;

let select = sql::prepare("SELECT id, data FROM files")?.by_reference();
let result = sql::execute(&mut tx, &select, &params)?;
let tables::Value::Stored(blob) = &result.rows()[0][1] else { panic!("a large value") };
assert_eq!(tx.open_stored(blob)?.len(), 100_000);
```

- **An upload is only ever stored**: the whole value of a column in `VALUES` or `SET`, a BLOB
  column that no index names. Anywhere else it is `Invalid`, since the value would have to be in
  memory.
- **`by_reference`** has a query give each large value (over 255 bytes, or stored by an upload) of a
  BLOB column as a reference, which `Tx::open_stored` reads until the transaction writes the row or ends. It does so
  for a column that the query names as a plain item and nowhere else, where the query reads one
  table, with no `DISTINCT`, grouping or compound. A column it does more with, and any other query's,
  is loaded whole as without it. `EXPLAIN` marks the column `by reference`.
- **`Tx::set_most_loaded`** has a statement that would load a longer value fail, as
  `tables::Error::ValueTooLong`, before it reads a byte of it.

### Stopping a statement

A statement run by `execute` runs to its end, however long that takes. `execute_with` takes
a `Limits`: `stop`, a `StopFlag` that any thread may set at any time; `memory`, the most
bytes of rows the statement may hold at a time; and `result`, the most bytes a query's
result may take. `Limits::default()` has a flag of its own and no limit.

```rust
use db::magoi::StopReason;
use db::sql::Limits;

let mut tx = db.begin()?;
let limits = Limits { memory: 256 << 20, result: 64 << 20, ..Limits::default() };
let stop = limits.stop.clone();
let other = std::thread::spawn(move || stop.stop(StopReason::Cancelled));
let query = sql::prepare("SELECT count(*) FROM users a, users b, users c")?;
match sql::execute_with(&mut tx, &query, &params, &limits) {
    Err(Error::Stopped(why)) => {
        assert_eq!(why, StopReason::Cancelled);
        assert!(!tx.is_ended()); // A query changes nothing, so `tx` can go on.
    }
    result => assert_eq!(result?.len(), 1), // It finished first.
}
other.join().unwrap();
```

- **A stopped statement changed nothing, or its transaction is over.** A query, and a
  write stopped before it wrote anything, leave the transaction as it was, and the same
  statement can be run again in it. A write stopped part way through its writes ends the
  transaction: `tx.is_ended()` is true, and every later statement and call on it, its
  commit among them, is refused (`tables::Error::Interrupted`, inside `Error::Db`). Drop it
  and begin again.
- **A flag is one statement's.** It is never cleared, and the first reason given is kept.
  Set before the statement starts, it stops it at once; set after it has ended, it does
  nothing. Any error met while it is set is `Stopped`.
- **A time limit is yours**: nothing here reads a clock. Set `TimedOut` from another thread
  when the time is up.
- **Counted in `memory`**: the rows of a result, of a sort, of a `LIMIT`, of groups and of
  what their `DISTINCT` aggregates keep, of a `SELECT DISTINCT`, of a plain `UNION`, of a
  subquery in `FROM` (and a join's copy of them), of an `IN`'s set, and those a write
  gathers, each value at a fixed size and a TEXT's and a BLOB's bytes; and the entries of an
  index read in place of its table's rows. Not counted: a join's held tables, which have the
  64 MiB of section 4; the transaction's own edits; the row ids an index gives; and what a
  write, an index build and `ANALYZE` copy of rows inside `tables`.
- **How soon**: usually within a tenth of a second; a sort of a million rows took up to 0.6 s
  to end, on the laptop server. What does not look at the flag: a commit, the sort inside an
  index build (a second or more for a million rows of TEXT), a read of a block whose servers do
  not answer (30 s by the settings, not run), a lease of row ids, and a sort of rows already
  held, such as an `IN`'s set.

## 4. The statements

What is not listed is refused, `Unsupported`, with its span.

**`SELECT [DISTINCT | ALL] item, ... FROM source [join ...], ... [WHERE expression]
[GROUP BY key, ...] [HAVING expression] [ORDER BY key [ASC | DESC], ...] [LIMIT count
[OFFSET offset]]`**, a source being `[system.]table [[AS] alias]` or `(query) [AS]
alias`, and a join `[INNER] JOIN source ON expression`, `LEFT [OUTER] JOIN source ON
expression`, `RIGHT [OUTER] JOIN source ON expression` or `CROSS JOIN source`

| Part | What it does |
| --- | --- |
| `*` | Every column of the table, in order; of a join, every column of each source, in the order written. |
| `t.*` | The columns of the source that goes by `t`. |
| `expression [[AS] alias]` | A result column. Expressions are section 5's. |
| `FROM table` | A table of the partition. With the qualifier `system`, a system table (section 7); any other qualifier is `NoSchema`. A name with no qualifier never finds a system table. |
| `FROM (query) alias` | A subquery in `FROM`: its query's rows, under its alias, which is required ("Subqueries", below). |
| `AS alias` | The name the table goes by in expressions, in place of its own: after `FROM users u`, `users.id` is `NoTable`. Without one it goes by its stored name (`tables` for `system.tables`). |
| `, source`, `CROSS JOIN source` | A join with no condition ("Joins", below). |
| `JOIN source ON expression` | A join by the `ON`, a BOOLEAN. `INNER JOIN` is the same. |
| `LEFT JOIN`, `RIGHT JOIN` | An outer join: rows that match nothing kept, with NULLs. `OUTER` may be written. |
| `WHERE expression` | Keeps a row whose value is TRUE: not one whose value is FALSE or NULL. A BOOLEAN, or `Type`. |
| `GROUP BY key, ...` | Gathers the rows the `WHERE` keeps into groups, one result row each ("Aggregate queries", below). |
| `HAVING expression` | Keeps a group whose value is TRUE. A BOOLEAN, or `Type`; only on an aggregate query. |
| `DISTINCT` | Gives equal result rows once ("`SELECT DISTINCT`", below). `ALL` is the default written out. |
| `ORDER BY key [ASC \| DESC], ...` | Sorts the rows the `WHERE` keeps, by each key in turn, from the left ("Sorting and the window", below). `ASC` unless `DESC` is written. |
| `LIMIT count` | Keeps at most `count` rows: an INTEGER constant, zero or more. |
| `OFFSET offset` | Drops the first `offset` rows before the `LIMIT` counts: an INTEGER constant, zero or more. Only after a `LIMIT`. |

- **A column** is found by the rule of names (section 6) among the table's columns,
  and `t.c` checks `t` against the name the table goes by first. A select item's alias
  names the result's column, and a bare name with no qualifier that is no column finds
  it in the `WHERE`, an `ON`, a key of the `GROUP BY`, the `HAVING` and a sort key (a
  column first, but as a whole sort key; "Sorting and the window" and "Aggregate
  queries"): `SELECT price * 2 AS p FROM t WHERE p > 10` runs, the item's value copied
  in, and reads through an index as `price * 2 > 10` would. Another select item does not
  find it, nor a `LIMIT` or an `OFFSET` (`NoColumn`); two aliases a name finds are
  `Ambiguous`; an alias of an item that holds an aggregate is `Invalid` in a `WHERE` and
  an `ON`, with the text an aggregate written there has. The item's expression is
  evaluated for the `WHERE`, and again for the result.
- **The result's columns** are named: a column by its stored name (`SELECT NAME` gives
  `name`), an item with `AS` by its alias as written, any other expression by its text
  in the statement, parentheses included (`age + 1`, `(age + 1)`, `CAST(id AS TEXT)`).
  Two columns can have one name. Each has the type of its expression, or none for an
  untyped NULL (`SELECT NULL`): a value in it is of that type or NULL. A compound's are
  its first arm's, each of one type across its arms ("`UNION` and `UNION ALL`", below).
- **Refused**, `Unsupported`: `FULL JOIN`; a column's position as a sort key
  or a key of a `GROUP BY` (`ORDER BY 2`, `GROUP BY 1`); `REGEXP`, inside a call's
  arguments, an aggregate's, a `LIKE` or a subquery too; a subquery in a `LIMIT` or an
  `OFFSET`. `Invalid`: an aggregate where none may stand (section 5.10), and a `HAVING`
  on a query that groups nothing.
- **The order of refusals**: the parts of the query in the order written (in `FROM`,
  each source's table, a subquery there checked whole in its place, and then its kind of
  join), then the forms of its expressions in the order written (the select items',
  each `ON`'s, the `WHERE`'s, the `GROUP BY`'s, the `HAVING`'s, the sort keys', a
  position among them, the `LIMIT`'s and the `OFFSET`'s, an aggregate where none may
  stand among them, a subquery checked whole, its parts and then its forms, where the
  walk meets it), all before any name is looked up; then every table, from left to
  right, a subquery in `FROM` planned whole in its place, and then two sources of one
  name; then the select items, each `ON`, the `WHERE`, each key of the `GROUP BY`, the
  `HAVING` and each sort key, from left to right, a subquery planned whole where it
  stands, the first name that finds nothing (a function's among the columns'),
  parameter with no value or wrong type; then the `LIMIT` and the `OFFSET`; and last a
  value no parameter used. So `SELECT f(a) FROM nope` and `SELECT count(a) FROM nope`
  are `NoTable`, `SELECT a FROM nope WHERE count(a) > 1` the aggregate in the `WHERE`,
  and `SELECT nope FROM t WHERE EXISTS (SELECT 1 FROM nothere)` `NoColumn`. A compound's
  order is in "`UNION` and `UNION ALL`", below.
- **What a query costs**, read by a scan: one read of the table's schema, then the
  whole rows record and the record of each large value in a column the query names
  (one no expression names is passed over, its record not read: "Reading through an
  index", "Only the columns named"). Through an index, what "Reading through an index"
  below says. A system table costs what section 7 says. The result is held in memory, every
  row of it.
- **The order of the rows.** With an `ORDER BY`, the order of its keys; rows that tie
  in every key come in no promised order. With a `LIMIT` and no `ORDER BY`, row id
  order: the rows of lowest id the `WHERE` keeps, by a scan and through an index alike.
  With neither, no order is promised: a scan gives the rows in row id order, and a
  query through an index in the index's order or in row id order, depending on how many
  rows it found, so the same query can change its order as the table grows. A row's id
  is not its age: ids are leased to a handle 256 at a time, so two clients' rows
  interleave by run. An aggregate query and a `SELECT DISTINCT` have orders of their
  own, below; a `SELECT DISTINCT` whose rows are proved to differ already is a plain
  query, and its rows come as one's; and so does a query whose subquery in `FROM` is
  merged into it ("Subqueries", below): `SELECT * FROM (SELECT * FROM t WHERE c IN (1,
  9)) s LIMIT 1` takes the row of lowest id, as the same query written without the
  subquery does.

**Sorting and the window.**

- **A sort key** is an expression over the table's columns, of any type, or a bare
  name with no qualifier that is a select item's alias, which is looked for first: in
  `SELECT a + 1 AS a FROM t ORDER BY a` the key is `a + 1`. Inside a larger key a bare
  name finds a column first, then an alias: in `ORDER BY a + 0`, `a` is the column (and
  `t.a` always is), and in `SELECT a + b AS s FROM t ORDER BY s * 2`, where `t` has no
  column `s`, `s` is the item. Two aliases a name finds are `Ambiguous`. An `UPDATE`
  and a `DELETE` have no alias. A bare INTEGER is refused (`ORDER BY 2`, `ORDER BY (2)`): it
  is not a column's position here. A key that folds to a constant (`ORDER BY 'x'`,
  `ORDER BY ?`) orders nothing, and is left out.
- **The order is the one an index keeps** (section 5.3): NULL first, INTEGERs and REALs
  as numbers (REALs by `f64::total_cmp`), BOOLEAN false first, BLOBs as bytes, TEXT by
  the key's collation, which the comparison's rule gives with one operand: a written
  `COLLATE`, else the column's, else `binary`, and through an alias the item's. `DESC`
  is the exact reverse, NULL last.
- **`LIMIT` and `OFFSET` are INTEGER constants, settled when the plan is made**: a
  literal, a parameter, or an expression of constants. Another type is `Type`; below
  zero or NULL, typed or not, `Invalid`; one that cannot be computed (`LIMIT 1 / 0`) is
  its `Evaluation` error, from `create_plan`, however many rows the table has. A column
  is `NoColumn` (`LIMIT a`, `LIMIT t.a`), and a qualifier the table does not go by
  `NoTable`. `LIMIT 0` reads nothing; an `OFFSET` past the last row gives none.
- **The order of the work**: each row read goes to the `WHERE`; each row it keeps has
  its keys evaluated; the rows are sorted; the window is cut; and only then are the
  select items evaluated, for the rows returned. So `SELECT 1 / a FROM t ORDER BY a
  DESC LIMIT 1` runs on a table that holds a zero below the top, and a key that fails
  for any row the `WHERE` keeps fails the statement (section 5.6).
- **What a sort costs and holds**: every row the `WHERE` keeps is read and keyed; each
  is held, the columns the query names of it and their large values, until the sort ends, since the select items
  are made after it. With a `LIMIT`, at most `offset + count` rows are held at a time.
  An `OFFSET` is not free: the rows it skips are read, kept and keyed.

```rust
let mut tx = db.begin()?;
let run = |tx: &mut tables::Tx, text: &str| sql::execute(tx, &sql::prepare(text)?, &params);
run(&mut tx, "INSERT INTO users VALUES (5, 'eve'), (3, 'Cy'), (4, NULL)")?;
let rows = run(&mut tx, "SELECT id, name FROM users ORDER BY name DESC LIMIT 3")?;
let want = [(5, Value::text("eve")), (3, Value::text("Cy")), (2, Value::text("Bob"))];
assert_eq!(rows.rows(), want.map(|(id, name)| vec![Value::Integer(id), name]));
// A LIMIT alone takes the rows of lowest row id: the first inserted.
let rows = run(&mut tx, "SELECT id FROM users LIMIT 2 OFFSET 2")?;
assert_eq!(rows.rows(), [[Value::Integer(5)], [Value::Integer(3)]]);
let rows = run(&mut tx, "SELECT id * -1 AS id FROM users ORDER BY id LIMIT 1")?;
assert_eq!(rows.rows(), [[Value::Integer(-5)]]);
match run(&mut tx, "SELECT id FROM users LIMIT -1") {
    Err(Error::Invalid { what, .. }) => assert_eq!(what, "`LIMIT` is below zero"),
    other => panic!("{other:?}"),
}
drop(tx);
```

**Aggregate queries.** A query with a `GROUP BY`, or an aggregate in a select item
(section 5.10), is an aggregate query: the rows the `WHERE` keeps are gathered into
groups, and the select items, the `HAVING` and the sort keys are computed for each
group, from its **group row**: the columns of the row the group shows, then its
aggregates. A `HAVING`, or an aggregate in a sort key, does not make one: on any other
query a `HAVING` is `Invalid` (`` `HAVING` in a query with no `GROUP BY` and no
aggregate in its select items ``), and so is an aggregate in its `ORDER BY`.

- **A group is the rows equal in every key**, in the order an index keeps (section
  5.3): NULLs are one group, `-0.0` and `0.0` are two, and a TEXT key compares by a
  sort key's collation (a written `COLLATE`, else the column's, else `binary`), so a
  `nocase` key makes `Ann` and `ANN` one group. **With no `GROUP BY` there is one group**,
  of every row the `WHERE` keeps, there even when no row is: `SELECT count(*) FROM t
  WHERE FALSE` is one row, `0`. With one, no rows give no groups.
- **A key** is any expression over the table's columns but an aggregate: `GROUP BY
  city`, `GROUP BY lower(name)`, `GROUP BY a / 10`. A bare INTEGER is refused
  (`Unsupported`, `a column's position in GROUP BY`); a constant key (`GROUP BY 'x'`)
  divides nothing. A bare name finds a column first, then a select item's alias,
  alone or inside the key (`SELECT a / 10 AS d, count(*) FROM t GROUP BY d`); an alias
  of an item that holds an aggregate is `Invalid` there.
- **A column outside an aggregate is the shown row's**, in a select item, the `HAVING`
  or a sort key, and nothing is refused for not being grouped. **The row a group
  shows** is, in a query with exactly one `min` or `max` among its aggregates (each
  written counts, the same one written twice as two), the row that holds that least or
  greatest value, the first read of rows that tie, or the group's first row if every
  value is NULL; in any other query, the group's first row, its row of lowest id. So
  `SELECT name, max(joined) FROM users GROUP BY city` gives the name of each city's
  latest joiner, and `SELECT name, min(joined), max(joined) ...` the name of each
  city's first row. Over no rows, the one group shows no row: every column is NULL, a
  NOT NULL one too. A key shown is the shown row's too, its spelling under `nocase`.
- **`HAVING`** keeps the groups it makes TRUE; FALSE and NULL drop them. It reads the
  group row: an aggregate there (`HAVING max(joined) > 100`) is computed though no
  select item names it, and a bare name finds a column first, then a select item's
  alias (`count(*) AS n ... HAVING n > 10`), inside an aggregate's argument too.
  **A conjunct on a key moves to the `WHERE`**: in a query with a `GROUP BY`, one that
  compares a key's column, bare, with constants or a captured value (`=`, `<>`, `<`,
  `<=`, `>`, `>=`, `BETWEEN`, `IN` of a list, `IS NULL`, negated or not), for a TEXT key
  in the key's collation, is the same for every row of a group, so it is a condition of
  the `WHERE`, after its own: it reads through an index as any other does ("Reading
  through an index"), and keeps the same groups. `GROUP BY city HAVING city = 'Leeds'
  AND count(*) > 1` reads the index on `city` and keeps `count(*) > 1` above the groups.
  A conjunct in another collation stays (`HAVING name = 'ann' COLLATE binary` on a
  `nocase` key: the group of `Ann` and `ann` shows one of them), and so does everything
  of a `HAVING` with no `GROUP BY`, whose one group is there even when no row is. The
  rest of a `HAVING` reads no index.
- **The tail** sorts the group rows: a sort key is bound against the group row, a
  whole-key alias first, so `ORDER BY count(*) DESC`, `ORDER BY n`, `ORDER BY -n`,
  `ORDER BY max(a) - min(a)` and `ORDER BY name` (the shown row's) all run. Groups that
  tie come in the order of their keys. **With no `ORDER BY` the groups come in no
  promised order**; in this build, the order of their keys, ascending, NULL first, by
  any access. **A sort that orders nothing is not made**: keys in the order of the
  `GROUP BY`'s first keys, ascending, each in its key's collation (`GROUP BY city ORDER BY
  city`), since the groups come in it; keys past those that cover every key of the `GROUP
  BY`; a key on a column the `WHERE` holds to one value, or one written again; and every
  key of a query with no `GROUP BY`, or of one row. **An `ORDER BY` of every key of the
  `GROUP BY`, all descending, is not made either**: the groups are given last to first
  (`EXPLAIN` writes `group by <key>, ..., last first`). The window cuts the group rows,
  and `LIMIT 0` reads nothing. **A grouping can be read in its keys' order**
  (`docs/sql-ordered-reads-plan.md`, section 12): one table, a `LIMIT`, no sort key left,
  no `DISTINCT`, and an index that holds every key of the `GROUP BY` ascending, with no
  column after them its ranges do not fix (`GROUP BY a` on an index of `a`, or of `(c,
  a)` under `c = 1`). Its groups come one after another, a group ending at the first row
  whose keys differ, and the read stops once the window's end is reached. It is weighed as
  a read in order is: its rows expected the groups wanted over the share the `HAVING`
  keeps, times a group's rows (from the table's statistics, or one where the keys are a
  key of the rows; else the guess, weighed as a number is, `ON_A_GUESS_GROUPED`: read in
  order where the groups are large it costs at most about 1.2 times the map, and where
  they are small it was up to 3,940 times cheaper); past its budget it reads the cheapest
  read sorted (the scan, where the index is read whole) and groups it as below. Its groups and their rows are the same as below; a statement that fails on a
  group past the window (in its `HAVING`, or an INTEGER `sum`) gives the window's rows.
  `EXPLAIN` writes `ids: index order` and `gives up after: <n> rows, then:` under `group
  by`.
- **An aggregate written twice is computed once**: two of one function, `DISTINCT`
  inside and collation, of the same argument (`count(*)` and `count(*)`, `max(a)` in a
  select item and in the `HAVING`), give one result, read in each place. The row a group
  shows stays the one the aggregates as written decide: `min(a), min(a), name` shows each
  group's first row, as two `min` written do.
- **What it reads and holds**: but where an index answers it (below), every row the
  `WHERE` keeps, in row id order through an index too (read in its keys' order, above, a
  group's rows still come in row id order), so a group's first row, a REAL `sum`, and the
  result, are the same by any access. Each group holds its keys, its shown row (the
  columns the query names of it, a large value among them: one no expression names is not
  read; a row an index's answer or a hop reads, below, is read whole), and its aggregates'
  states, every value that differs for a `DISTINCT` inside
  one, until the read ends. Groups are found by comparing keys, not by hashing: each row
  costs about `log g` comparisons among `g` groups.
- **`count`, `min` and `max` from an index** (`docs/sql-new-reads-plan.md`, section 9): a
  query of one table with no `GROUP BY`, whose `HAVING` reads its aggregates alone and
  none of whose aggregates has `DISTINCT` inside, is answered with no row read, or one or
  two, where every aggregate is one of these:
  - `count(*)`, or `count(c)` of a NOT NULL column: with no `WHERE`, the length of the
    table's first index (`Tx::index_len`); with a `WHERE` an index's ranges answer whole,
    nothing of it left in a filter, the count of those ranges (`Tx::index_count`, two
    searches a range). A `count` with anything left in the filter reads the rows, and
    so then does every aggregate of the query.
  - `count(c)` of a column that may be NULL, where `c` is the index's next column after
    the `WHERE`'s points (with no `WHERE`, an index that starts with `c`): the count of
    the range past `c`'s NULLs.
  - `min(c)` and `max(c)`, `c` a bare column compared in its own collation, through the
    index the `WHERE` is read by, whose columns are its points of one value each and then
    `c` (with no `WHERE`, an index that starts with `c`): the
    first entry of its range past `c`'s NULLs, or the last; the value from the entry
    where it gives it ("An index read alone", in "Reading through an index"), else from
    its row, read by its id.

  A column outside the aggregates is taken only where the group shows the row of its one
  `min` or `max`, and then only from an index with no column after `c`, whose ties are in
  row id order; and a `max` then searches once more, for the first entry of its value's
  run, so that the row shown is the one the rows read would show, the first of its ties.
  An end that is not exact (TEXT in a collation other than `binary`, whose equal values
  can differ) takes no index with a column after `c` either. A group whose values of `c`
  are all NULL shows its row of lowest id, the NULL point's first, where the `WHERE`'s
  range lets the NULLs in. **With a filter left** (a conjunct the
  index does not answer), a `min` or a `max` reads its range in the index's order
  (backwards for `max`) until the filter keeps a row, taken where that read costs no more
  than the rows read as before, its budget four times the rows the filter's share says it
  reads (`EXPECTED_TIMES`), past which it reads the rows and groups them; not where the
  order of the query's rows decides a value further out. With no filter left they are
  taken wherever they apply, with nothing weighed: `SELECT count(*) FROM orders WHERE user_id = 7` is two
  searches, some 100 rows walked at 1,000,000 rows, where the rows read by id cost some
  9,100; `SELECT min(age), max(age) FROM users` two searches and no row, where the rows
  were the table. `EXPLAIN` writes a line an aggregate under `group`, in place of the
  read: `count(*) from: the length of index users_pkey`, `count(*) from: index users_age:
  age > 35`, `min(age) from: the first of index users_age: all`, `max(at) from: the last
  of index orders_user: user_id = 1`, and under an end with a filter left `gives up after:
  <n> rows, then: the rows read and grouped`.
- **A grouping by hops** (`docs/sql-new-reads-plan.md`, section 10): a query of one table
  whose `GROUP BY` keys are bare columns, each compared in its own collation, that an
  index holds as its first columns after the `WHERE`'s points of one value each (`GROUP BY
  status` on an index of `status`, or of `(region, status)` under `region = 1`), nothing
  left of the `WHERE` in a filter, every aggregate a `count(*)`, a `count` of a NOT NULL
  column, or a `min` or `max` of the index's next column in its own collation, none with
  `DISTINCT` inside: each group is one **hop**, a search of the index for the first entry
  past the group before, its `count(*)` a count of its keys' point and its ends as above.
  A group's row is read by its id only where its keys are not in the entry (one key, the
  index's first column, of INTEGER, REAL or BOOLEAN, is) or it shows a row; where it shows
  no `min` or `max`'s row, the index must hold no column after the keys, so that its first
  entry is the group's row of lowest id, the row the map shows, or the query must name no
  column but its keys, each compared exactly. The groups and their rows are the ones the
  rows read and grouped give, in the same order; the `HAVING` is evaluated for each, a
  `LIMIT` with no sort key stops the hops, and `last first` reads them from the far end.
  **Weighed**: a hop is priced a search in the keys' order, 35 rows walked
  (`HOP_SEARCH`: its blocks are met cached) and what its comparisons read of rows, a count
  0.8 of that, and a row by id where one is read. On a table analysed the groups are the
  statistics' values of the keys, and the hops are taken where four times their cost
  (`EXPECTED_TIMES`) is within the read of the rows, giving up past four times those
  groups; on one not analysed they are taken **on trial**, giving up past the hops that
  cost an eighth (`TRIAL_SHARE`) of that read. Giving up, it reads the rows as it would
  have and groups them as above. Measured on the laptop server: 5 groups 215 to 2,088 times
  faster than the scan at 100,000 and 1,000,000 rows, 1,000 groups of 1,000,000 rows 15 to 16
  times; a trial that gives
  up costs 1.04 to 1.12 times the scan. `EXPLAIN` writes `group by status, by hops of index
  orders_status`, under it `gives up after: <n> groups, then: its rows` where it has a
  budget, and the read it gives up onto under the aggregates.

**`SELECT DISTINCT`** gives equal result rows once.

- **Two result rows are equal when every column is**, as two rows of a group are equal
  in their keys: NULL equals NULL, `-0.0` is not `0.0`, and a TEXT column compares by
  its item's collation as a sort key's (written, else the column's own for an item that
  is a column, else `binary`). So `SELECT DISTINCT name` on a `nocase` column gives
  `Ann` and `ANN` once, in the spelling of the row of lowest id.
- **The row kept** of equal ones is the first read, the row of lowest id (for an
  aggregate query, the first group in its keys' order). **A sort key may be any
  expression**, and is that row's: `SELECT DISTINCT a FROM t ORDER BY b` places each
  `a` by the `b` of its row of lowest id.
- **Every select item is made for every row** the `WHERE` keeps (every group the
  `HAVING` keeps) before the sort and the window, and the window counts the rows that
  differ. With no `ORDER BY` no order is promised; in this build, the order of the
  result's columns. On an aggregate query it compares the outputs of the groups.
- **A `DISTINCT` whose rows differ already is left out**, and the query is a plain
  one: where the items that are bare columns, each compared as the `DISTINCT` compares
  it, hold a key of the rows (a column of the primary key, or every column of a unique
  index of NOT NULL columns, in its own collation, through a join where each other
  table is held to one row by them), where one row at most is read, or where an
  aggregate query's keys are among its items, or it has no `GROUP BY`. Its rows then
  come as a plain query's: in the order the read gives them, a `LIMIT` with no `ORDER
  BY` takes the rows of lowest id, an `ORDER BY` with a `LIMIT` may read an index in its
  order and stop, and each item is made for the window's rows alone. So `SELECT
  DISTINCT id, name FROM users LIMIT 2` gives the first two rows by id, where `SELECT
  DISTINCT age FROM users LIMIT 2` gives the two least ages. **It is kept where the order
  of its rows decides a value** further out: as a subquery in `FROM` of a query that
  groups or is a `SELECT DISTINCT` (a group shows, and a `DISTINCT` keeps, a row by the
  order the rows arrive in), or of a query that passes its rows' order on to one (reads
  it alone, or sorts it); and as an arm of a plain `UNION` whose collations could make
  two of its rows equal (`SELECT DISTINCT s FROM w UNION SELECT s COLLATE nocase FROM
  e`: the `UNION` keeps the first of `b` and `B` met), or of a compound in such a
  `FROM`.

```rust
let mut tx = db.begin()?;
let run = |tx: &mut tables::Tx, text: &str| sql::execute(tx, &sql::prepare(text)?, &params);
run(&mut tx, "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER, total REAL)")?;
run(&mut tx, "INSERT INTO orders VALUES (1, 1, 9.5), (2, 2, 3.0), (3, 1, 0.5), (4, 1, 20.0)")?;
let rows = run(
    &mut tx,
    "SELECT user_id, count(*) AS n, sum(total) FROM orders GROUP BY user_id HAVING n > 1",
)?;
assert_eq!(rows.columns(), ["user_id", "n", "sum(total)"]);
assert_eq!(rows.rows(), [[Value::Integer(1), Value::Integer(3), Value::Real(30.0)]]);
// With no GROUP BY, one group, there over no rows too.
let rows = run(&mut tx, "SELECT count(*), sum(total) FROM orders WHERE id > 9")?;
assert_eq!(rows.rows(), [[Value::Integer(0), Value::Null]]);
// A column beside one `max` is the row that holds it.
let rows = run(&mut tx, "SELECT id, max(total) FROM orders")?;
assert_eq!(rows.rows(), [[Value::Integer(4), Value::Real(20.0)]]);
// Each user_id placed by the id of its row of lowest id.
let rows = run(&mut tx, "SELECT DISTINCT user_id FROM orders ORDER BY id DESC")?;
assert_eq!(rows.rows(), [[Value::Integer(2)], [Value::Integer(1)]]);
drop(tx);
```

**Joins.** `FROM` takes several sources, each a table of the partition or a system
table: `FROM a, b`, `a CROSS JOIN b`, `a [INNER] JOIN b ON e`, `a LEFT [OUTER] JOIN b ON
e` and `a RIGHT [OUTER] JOIN b ON e`, mixed, as many as you write.

- **`FROM` is a flat list, each source joined to everything written before it**: a
  comma and `CROSS JOIN` with no condition; `JOIN` by its `ON`; `LEFT JOIN` keeping each
  combination before it that finds no row of its table, with NULLs for that table;
  `RIGHT JOIN` keeping each row of its table that finds no combination before it, with
  NULLs for every table before it, all at once. So an `ON` after a comma can name a
  table before the comma, and `FROM a, b RIGHT JOIN c ON c.b_id = b.id` keeps every row
  of `c`, with NULLs for both `a` and `b` where it finds no pair. `FULL JOIN` is
  refused (`Unsupported`); there is no `USING`, `NATURAL` or parenthesised join, and no
  join in a write but in an `INSERT`'s query. A subquery in `FROM` is a source as a
  table is ("Subqueries", below).
- **The joined row** is the sources' columns side by side in the order written,
  whatever order they are read in. `*` is every column of it, `t.*` those of the source
  that goes by `t`, and a column item is named by its stored name: `SELECT a.id, b.id`
  gives two columns named `id`. A source a row of an outer join matched nothing of is
  NULL in every column, a NOT NULL one too.
- **Names** (section 6): `t.c` finds the source that goes by `t`, its alias or else its
  stored name; a bare `c` finds the one column of that name among every source's, and
  two sources that have one are `Ambiguous`: qualify it. Two sources cannot go by one
  name (`Invalid`, `two tables of one name in FROM: give one an alias`), so a table
  joined to itself takes an alias, and so does a table called `tables` joined to
  `system.tables`. An `ON` sees the sources written before its table, and its table: a
  later one is `NoTable` with a qualifier and `NoColumn` without. It finds a select
  item's alias after a column, of any item, one on a later table too: the alias is a
  name of the query, and its conjunct is placed as the item's columns say. But an `ON`
  inside a group, an outer join's own or one written before a `RIGHT JOIN`, decides
  which of the group's rows match, and cannot read a table written after it: through an
  alias, or a subquery that captures one, it is `Invalid`, `an ON of an outer join, or
  inside one, that reads a table written after it`, at the `ON` (SQLite refuses it too).
- **`ON`** is a BOOLEAN (else `Type`, `` `ON` takes a BOOLEAN ``) with no aggregate
  (`Invalid`). Where no outer join comes after it, a `JOIN`'s `ON` and the `WHERE` say
  the same: `FROM a JOIN b ON b.k = a.k` and `FROM a, b WHERE b.k = a.k` are one plan.
- **An outer join's `ON` decides which rows match, and drops none**: `a LEFT JOIN b ON
  b.k = a.k AND a.x = 10` keeps every row of `a`, those of another `x` with NULLs. **The
  `WHERE` sees the NULLs**: `... WHERE b.y > 100` drops the rows that matched nothing,
  and `WHERE b.id IS NULL` keeps only them, though `id` is NOT NULL in `b`. `count(*)`
  counts a row of NULLs, `count(b.id)` does not. An inner join's `ON` written before a
  `RIGHT JOIN` only decides which combinations its table finds: `a JOIN b ON b.a_id =
  a.id AND a.x = 20 RIGHT JOIN c ON c.b_id = b.id` keeps every row of `c`.
- **The order of the loops is the planner's.** A join is read as nested loops, the
  outermost table first. `FROM` is cut at each `LEFT` and `RIGHT` join into runs of
  inner-joined tables, and the planner orders each run's tables by an estimate of the
  rows each order reads, from each table's length, read when the plan is made (the
  length of its first index; for a table with no index the rows its statistics hold, or
  1,000 not analysed; a system table's rows, counted; a subquery in `FROM`'s rows as its
  own estimate gives them, "Subqueries") and a share of rows assumed for each form of
  conjunct, by how many values a column is taken to have: the table's length for the one
  column of a unique index, else a tenth of it. **A table analysed** (`ANALYZE`) has
  numbers in place of that tenth and of the shares a read of points takes
  (`docs/sql-statistics-plan.md`, section 8): a column an index starts with has the
  table's length over the rows a value of that index's first column as analysed (`R /
  V`), the first such index in the order defined, so that a status of 5 values among
  50,000 rows is 5 values, not 5,000; a read whose ranges hold an index's first columns to
  points of values known when it opens (constants, a captured value, a subquery's) takes
  for each range the rows a value of those columns as analysed, times what a bound on the
  next column weighs; and a lookup whose values are another table's columns keeps the
  shares, no more than those rows a value. **The rows a value are kept, not the number of
  values**: a table grown since its analysis is taken to have as many rows a value as it
  had, and so more values, which is right for a key of another table and wrong for a
  status. Statistics hold no histogram: a column whose rows are nearly all of one value is
  weighed by its mean, as though they were spread, and a table not analysed by the
  guesses. **Where a count costs a quarter of a table's length or less, its own
  conditions of constants are counted** ("Reading through an index"): the rows its read
  holds are then the count of its
  ranges, which stands in place of the shares of the conjuncts the read answers, for what
  the read costs, the rows a held table holds and the rows it gives each outer row. Where
  the count holds a point whose condition was copied from a table read before (`a.x =
  b.x AND a.x = 5`, `b.x = 5` inferred), the equality between them weighs one point's
  share of the count (1 for one point): every row the second count holds joins every row
  the first left. A count of a bound so copied (`a.x > 5`) is used for the read alone. **A conjunct that runs a correlated subquery costs a run of it for
  each row that reaches it** (the rows the read gives that the conjuncts before it in its
  filter keep), what the subquery's own estimate says one run costs; so the loops are
  ordered to bring it as few rows as they can. An uncorrelated one runs once, whatever the
  order. Every other form costs nothing to evaluate in the estimate. **A condition and the conditions inferred from it count once**, at
  the first of their tables the loops reach, and **of the equalities of one chain that
  join a table to those before it one counts**, the one that keeps fewest rows: so `a.x
  = b.x AND b.x = c.x AND a.x = c.x` is weighed as the two of a chain, whether its third
  was written or inferred. What the estimate counts is applied: in a join an inferred
  condition is evaluated at its table where no read takes it, unless what is applied
  before it implies it ("The conditions are rewritten first"). A `LEFT` join's table
  comes after the tables written before it, a
  `RIGHT` join's before them. **A table joined by `JOIN` or a comma after a `LEFT` join**,
  whose `ON` reads nothing of the `LEFT` join's table, may be read before that table,
  where the estimate finds it cheaper (`(a LEFT JOIN b ON p) JOIN c ON q` gives the rows
  of `(a JOIN c ON q) LEFT JOIN b ON p`); none crosses a `RIGHT` join, or where a `RIGHT`
  join is written. **`CROSS JOIN` fixes an order**: its table is read after every table written before it, though one written
  after it is free (`FROM a CROSS JOIN b CROSS JOIN c` fixes all three). A plan of one
  table reads no length but where it has two reads to weigh ("Reading through an
  index"), but a subquery's block of one table reads its table's length, to be
  estimated; a plan of a join reads the length of each table that has an index the
  handle can open, and makes a system table's rows to count them, and counts its own
  ranges where a count costs a quarter of the table's length or less, but reads no row of
  a table of the partition through the SQL layer.
- **An outer join the `WHERE` refuses the NULLs of is an inner one.** Where a conjunct
  of the `WHERE` (or of an inner join's `ON` outside every group) reads a table an outer
  join fills and is never TRUE for that table's row of NULLs (`WHERE b.y > 100`, `WHERE
  b.name = 'x'`, not `WHERE b.y IS NULL` or `coalesce(b.y, 0) = 0`), the join gives the
  rows its inner join gives, and is planned as one: its table ordered with the run before
  it, a conjunct on it its own filter, read through an index. A conjunct of the `WHERE`
  that can fail (`10 / b.y > 0`) is still evaluated only on rows the `ON` matched, after
  the `ON`'s conjuncts, and so is one of the `ON` that reads only the tables before it.
  A conjunct of the `ON` on the table alone is the table's filter, as it was, evaluated
  on the rows the table's read reaches, which may now be others (`WHERE b.z = 1` read
  through an index on `z`, where the outer join looked `b` up by its key). So where the
  loops keep the order the joins as written fix, the statement fails only where a scan
  of every table fails; in another order (one the planner chooses, or a `RIGHT` join's
  table no longer read first), which conjunct fails, and whether one does, follows the
  plan, as in any join (section 5.6). The rows come in the order of the loops the
  planner chooses.
- **A subquery in `FROM` across an outer join** is merged only where it is one table: its
  `WHERE` then stands in its `ON` (`a LEFT JOIN (SELECT * FROM b WHERE y > 150) t ON
  t.a_id = a.id` is planned as `a LEFT JOIN b t ON t.a_id = a.id AND t.y > 150`), or, for
  one joined by `RIGHT JOIN` with none written after it, in the `WHERE`, since its rows are
  the side kept. One that holds a join, a `RIGHT JOIN` inside it, one joined by `RIGHT
  JOIN` with a `WHERE` and another `RIGHT JOIN` after it, and one whose items that are no
  bare column are read past the fill stay ("Subqueries", above).
- **A `LEFT` join whose table gives nothing is dropped**: where nothing outside its own
  `ON` reads its table (no select item, conjunct of the `WHERE` or of another `ON`, key,
  aggregate, `HAVING` or sort key) and its `ON` holds every column of a unique key of the
  table to a value (`LEFT JOIN profiles p ON p.user_id = u.id`, `user_id` its primary
  key, or a subquery in `FROM` grouped by the column), each row around it has exactly one
  joined row, so the join is not read, nor its `ON` evaluated, nor a subquery in `FROM`
  there run. A unique index counts only where every column of it is NOT NULL. Not under
  a `RIGHT` join, nor where the duplicates it makes would not show (a `SELECT
  DISTINCT`): it is kept there.
- **The `WHERE` reaches an outer join's `ON`**: a condition of constants of the `WHERE`
  (`=`, `<`, `<=`, `>`, `>=`, `BETWEEN`, `IN` of constants) on a table read before a
  group, which is itself in none, is copied into the `ON` through its equalities, as an
  inner join's are ("The conditions are rewritten first"): `u LEFT JOIN o ON o.user_id =
  u.id WHERE u.id = 2` reads `orders` at `user_id = 2`. The fills are what they were.
- **A later table is looked up or held.** **Looked up**: through an index that answers
  a conjunct comparing one of its columns with a column of a table read before it
  (`u.id = o.user_id`; "Reading through an index", below), its ranges made from each
  outer row, the rows of the ids read each by its id or by a walk as for one table. Of
  the table's indexes, one that takes an outer column's value comes before one that
  takes constants alone, whatever the rule of one table would pick: in `ON t.x = u.x AND
  t.flag` the lookup is through the index on `x`, and `t.flag` stays in its filter.
  **Held**: read once, when the first outer row reaches it (through an index where
  constants answer one), the rows its own conjuncts keep held in memory in row id order,
  only the columns the query names of it, and each tried against each outer row, or,
  keyed, only those its key finds (below). The planner weighs the two by its estimate, in
  rows walked: a lookup a search of the index (11 rows walked up to 1,000 rows, 75 at
  100,000, more where its comparisons read rows: "Reading through an index"), and each row
  it reads by its id at the price of "Reading through an index" (64 up to 300,000 rows, 90
  at 1,000,000: a lookup's rows priced as rows at random past the block cache, 600 at
  1,000,000, made joins whose lookups come in the index's order up to 3.8 times slower,
  `docs/sql-heuristics-plan.md`, gate 2); a held row tried about 0.3, and each row a table
  holds 0.25 once (each measured, the same plan, sections 4 and 7). So a table whose own
  conjuncts keep a few hundred rows or fewer is held, and a larger one looked up, unless
  it is keyed and the outer rows would look up more than a small share of it (about a
  46th of a table of 100,000 rows); of two orders that cost the same, the one that holds
  the shorter table.
  **Keyed** (`docs/sql-new-reads-plan.md`, section 4): a held table is searched by a
  **key** where an equality of its joining conjuncts compares one of its bare columns with
  a value of the tables before it (an outer column, or a value known from the outer row,
  below), in one type and, for TEXT, a collation the handle has: when the
  first outer row reaches it, the places of its held rows whose key holds no NULL are
  sorted by the key's columns, in each equality's collation, and then by place; each outer
  row evaluates the values, finds the run of equal keys by a binary search, and tries
  those rows alone, in row id order, so the rows come as with every held row tried. Every
  such equality is in the key, the table held however short, and each stays in
  `joining:`, tried on the rows the key finds. A NULL value finds nothing; a value that
  fails, or of another type than the key's, tries every held row, so that the conjunct
  fails where a row reaches it and only there. Not keyed: a bound (`a.x < b.y`), an
  INTEGER against a REAL, a conjunct that waits for an outer join's group, a table read
  again (below). The key is 8 bytes a held row against the 64 MiB; a table whose rows fit
  and whose key does not is held and tried whole. It is priced 0.1 rows walked a
  comparison (`KEY`), `n log2 n` of them to make it once for `n` held rows and `log2 n` a
  probe, and 0.3 a row it finds tried. A set made of a subquery and joined ("Subqueries")
  is held and keyed the same way. Measured on the laptop server, joins on a column with
  no index were 17 to 1,467 times faster keyed than with every pair tried.
  **A value known from the outer row** (section 5): a lookup's value, and a key's, can be
  an expression that reads a column of a table before it and none of its own (`o.user_id
  = u.id + 1`), a correlated scalar subquery whose captured values are such columns
  (`b.k = (SELECT max(k) FROM c WHERE c.a = a.id)`), run once for each outer row (its
  answer kept by its captured values, as any correlated subquery's), and a `LIKE` whose
  pattern is an outer column or such an expression, its escape a constant, in the
  column's own collation: the range of the pattern's stem, made for each outer row as a
  constant pattern's is, the `LIKE` staying in the filter. Each is evaluated when the
  lookup opens for an outer row. A value that cannot fail leaves the filter as an outer
  column does; one that can (arithmetic, a cast, a call, a subquery) stays in it, and
  where it fails for an outer row the lookup reads by the columns before it alone (or its
  whole table), the conjunct failing where a row reaches it: the statement fails exactly
  where the table held and tried row by row would. A NULL pattern reads nothing, and one
  with no stem reads by the columns before it. **A lookup whose ranges come to a scan**
  (a value that failed with nothing before it, a pattern with no stem, a set too large to
  read as points) holds its table once, the rows its own conjuncts keep, within the 64
  MiB, and tries them for that outer row and every later one that scans. `EXPLAIN` writes
  the value as its expression: `index orders_user, for each outer row: user_id = u.id +
  1`.
  **Kept by its values** (section 6): a lookup's rows, after its own conjuncts, are kept by
  the outer values its ranges read, up to 1,024 sets of them (`KEPT_LOOKUPS`, none dropped
  once full), their bytes against the 64 MiB, and a later outer row of the same values
  takes them from there, priced 0.5 rows walked an answer (`KEPT`). A lookup that ends
  early (a `LIMIT`, an `EXISTS`, an error) keeps nothing. Kept where the number of the
  outer values is known (each outer column its values read the one column of a unique
  index, whose values never repeat, or the first column of an index of a table analysed:
  on a table not analysed it is not guessed, and the lookup is not kept), the outer
  rows hold each set of them at least twice (`KEPT_FROM`), and the cost kept, those past
  the 1,024 looked up each time, is less; not a lookup of a set, a link of loops read in
  their keys' order, or a batched one. The last values' rows are kept whatever the plan
  says, so outer rows side by side of one value look it up once. Measured analysed, kept
  was 1.9 to 79 times faster than the last values alone from two rows a value.
  `EXPLAIN` writes `kept by: <the outer values>`.
  **A batch at a time** (section 7): the first lookup of a join (not read in its keys'
  order) whose table has 300,000 rows or more (`BATCH_LENGTH`), which 16 outer rows or
  more are expected to reach (`BATCH_FIRST`) and which finds one row a value (a unique
  index with a point on every column, or analysed at 2 rows a value or fewer,
  `BATCH_ONE_ROW`), not kept, not read alone, in no outer join's group that starts before
  it nor at the start of one of several tables: the loops before it gather a batch of
  joined rows, 16 and then twice as many each time up to 4,096 (`BATCH_ROWS`) while its
  ids stay under 16,384 (`BATCH_IDS`), their bytes against the 64 MiB; every id of the
  batch is read once, in row id order, by id or by a walk; then each outer row, in the
  order it came, is given its rows and the loops after it run. The rows come as
  unbatched. Reading ahead fails nothing that runs: an error met while a batch is gathered
  (a later outer row's conjunct, its value) is raised only once the loops reach that row.
  At 1,000,000 rows a lookup by id at random walked about 1,100 to 1,270 rows a row
  unbatched (priced 220) and about 250 in batches of 4,096. `EXPLAIN` writes `batched`.
  **Read again**: held tables take at most 64 MiB together (a value counted at its fixed
  size, and a TEXT or a BLOB at its bytes besides, of the columns held); a table past
  what is left is read again for each outer row in place of held, which runs, slowly, and
  gives the same rows; the planner prices it so, each read and each of its rows tried
  against the outer row, and takes a lookup where that costs less. It prices a held row
  at 128 bytes times the share of its columns the query names, 32 at least
  (`NAMED_BYTES`).
- **What it costs**: a lookup costs a search of the index and a row read for each outer
  row; a held table one read, and for each outer row a search of its key and a try of
  each row it finds, or, with no equality to key it by, a try of every held row: 10,000
  rows against 10,000 by `a.x < b.y` is 10^8 evaluations of the condition. A table with
  no index on its joined column is held whole in memory, its key with it. A table no row
  reaches is not read, and the result is held whole.
- **The rows come in the loops' order**, each table's rows by row id, the same by any
  read for one order of the loops. But the order is the planner's, and it can change
  when a table grows or an index is made, and with it the rows a `LIMIT` alone takes,
  rows that tie in a sort, a group's first row, the row a `DISTINCT` keeps and a REAL
  `sum`. Write an `ORDER BY`, or fix the order with `CROSS JOIN`.
- **The tail** takes the joined rows where it took a table's: the `WHERE`, `GROUP BY`,
  the aggregates, `HAVING`, `DISTINCT`, `ORDER BY`, `LIMIT` and `OFFSET`. A group row is
  the joined row's columns, then the aggregates; with no `GROUP BY` and no row, NULL in
  every column of every source. A `LIMIT` with no `ORDER BY` stops the loops once the
  window is full, and `LIMIT 0` reads nothing. **With an `ORDER BY` and a `LIMIT` the
  loops can be read in the keys' order** (`docs/sql-ordered-reads-plan.md`, sections 4 to
  6): their first table read through an index that holds the keys, a key of another table
  standing for a column of its class (`ORDER BY u.id` under `o.user_id = u.id` is held by
  an index of `orders` that starts with `user_id`), the loops stopped at the window's end
  and nothing sorted. The planner weighs it against the cheapest loops sorted, the rest of
  the loops chosen for the rows it expects to read, and takes it within the same margin as
  one table's read (`EXPECTED_TIMES`, 4); past four times those rows of its first table
  it gives up and reads those cheapest loops sorted, or, where a condition holds a
  subquery, the same loops sorted (where they cost no more than `SAME_LOOPS_TIMES`, 2,
  times the sort; else the join sorts). An index that holds only
  the first keys is read too, each run of rows equal in them sorted by the rest. **The keys
  can run past the first table** (section 7): where the keys held so far, with the columns
  fixed before them, are a key of that table's rows (a unique index whose columns are all
  NOT NULL), the next table is looked up through the first of its indexes that takes the
  outer row's value and holds the next keys, read in that index's order, and so on:
  `ORDER BY c.code, o.at` over `o.user_id = c.id`, `code` unique and NOT NULL, reads `c`
  by `code` and each customer's orders by an index on `(user_id, at)`. Its rows by id come
  out of id order, priced by the table's length (`OUT_OF_ORDER`: as in id order up to
  300,000 rows, twice as dear from 1,000,000; measured, such lookups cost the same as
  sorted ones at 100,000 rows and 0.7 to 1.9 times them at 1,000,000). `EXPLAIN`
  writes `gives up after: <n> rows of <table>, then:` under `join`, and the fallback's
  steps or `the same loops, sorted`, and `ids: index order` (or `reverse index order`)
  under a lookup so read. Which rows tie at the window's edge follow the read.
- **Parameters** are numbered in the order of the text: the select items, each `ON`
  from left to right, the `WHERE` and on.
- **The plan's `Debug` form** shows the order of the loops, `steps`, the outermost first,
  each with its source, where its columns start in the joined row, and its read: `Held {
  access, filter, joining }`, the filter what is left of its own conjuncts and `joining`
  those that read an outer table too, and `keyed` after them where it is keyed, or
  `Lookup { index, values, filter, joining }`, `values` the conjuncts the ranges are made
  from, and `looking: Looking { scan_held, kept, last }` (`batch` too where it is
  batched) where it is read by any of them; and `fills`, the groups of the outer joins.
  The columns a step reads, and an index read alone, are not in the form: `EXPLAIN`
  writes them.

```rust
let mut tx = db.begin()?;
let run = |tx: &mut tables::Tx, text: &str| sql::execute(tx, &sql::prepare(text)?, &params);
run(&mut tx, "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER, total INTEGER)")?;
run(&mut tx, "CREATE INDEX orders_user ON orders (user_id)")?;
run(&mut tx, "INSERT INTO orders VALUES (10, 1, 5), (11, 1, 7), (12, 3, 2)")?;
let rows = run(
    &mut tx,
    "SELECT u.name, o.total FROM users u JOIN orders o ON o.user_id = u.id ORDER BY o.total",
)?;
let ann = |total| vec![Value::text("Ann"), Value::Integer(total)];
assert_eq!(rows.rows(), [ann(5), ann(7)]);
// Bob has no order: a LEFT JOIN keeps him, with NULLs for the order's columns.
let rows = run(
    &mut tx,
    "SELECT u.name, count(o.id) FROM users u LEFT JOIN orders o ON o.user_id = u.id \
     GROUP BY u.name ORDER BY u.name",
)?;
assert_eq!(rows.rows(), [ann(2), vec![Value::text("Bob"), Value::Integer(0)]]);
// Order 12's user is not there: a RIGHT JOIN keeps the order, with NULLs for the user.
let rows = run(
    &mut tx,
    "SELECT u.name, o.id FROM users u RIGHT JOIN orders o ON o.user_id = u.id \
     WHERE u.id IS NULL",
)?;
assert_eq!(rows.rows(), [[Value::Null, Value::Integer(12)]]);
match run(&mut tx, "SELECT id FROM users u, orders o") {
    Err(Error::Name { kind: NameError::Ambiguous, .. }) => {}
    other => panic!("{other:?}"),
}
drop(tx);
```

**Subqueries.** A query can stand inside an expression, as a value, under `EXISTS`,
after `IN`, and after a comparison and `ANY`, `SOME` or `ALL`, and in `FROM`, where a
table stands; and, of several columns, across from a row value (section 5.1) and as the
value of an assignment to several columns. It runs in a query and in a write.

| Form | Its value |
| --- | --- |
| `(SELECT c ...)` | The value of its one column for its one row; NULL for no row; `Evaluation`, `a subquery of more than one row where a value stands`, at the subquery, for more than one. Of its column's type, with no collation |
| `EXISTS (SELECT ...)` | TRUE if it gives a row, else FALSE, never NULL. `NOT EXISTS` is its `NOT` |
| `x [NOT] IN (SELECT c ...)` | TRUE if `x = c` is TRUE for a row, else NULL if `x` or a value is NULL, else FALSE; FALSE over no rows, and `NOT IN` TRUE, whatever `x` is, a NULL included. `NOT IN` is its `NOT` |
| `x op ANY (SELECT c ...)`, `x op SOME (SELECT c ...)` | `op` one of `=`, `<>` (or `!=`), `<`, `<=`, `>`, `>=`: TRUE if `x op c` is TRUE for a row, else NULL if one is NULL, else FALSE; FALSE over no rows, whatever `x` is, a NULL included. `SOME` is `ANY`, and `= ANY` is `IN` |
| `x op ALL (SELECT c ...)` | FALSE if `x op c` is FALSE for a row, else NULL if one is NULL, else TRUE; TRUE over no rows, whatever `x` is, a NULL included. `<> ALL` is `NOT IN` |
| `(x1, x2, ...) op (SELECT c1, c2 ...)`, either way round | A **row subquery**: its one row, compared with the row value as two rows are (section 5.2); a row of NULLs for no row, so that the comparison is NULL; `Evaluation`, `a subquery of more than one row where a row value stands`, at the subquery, for more than one (SQLite takes the first). `op` any of the six |
| `(x1, x2, ...) [NOT] IN (SELECT c1, c2 ...)` | TRUE if `(x1, x2, ...) = (c1, c2, ...)` is TRUE for a row, else NULL if one of those is NULL, else FALSE; FALSE over no rows, and `NOT IN` TRUE, whatever `x` is |
| `(x1, x2, ...) op ANY (SELECT c1, c2 ...)`, `SOME`, `ALL` | As for one value, each row compared with the row value as two rows are |

- **Quantified comparisons**, the last two rows (the SQL standard's, as PostgreSQL has
  them; SQLite has neither). **`x > ALL (...)` over no rows is TRUE, a NULL `x`'s too**,
  so a `WHERE price > ALL (SELECT ...)` whose subquery finds nothing keeps every row;
  and **once the subquery gives a NULL, `x > ALL` keeps no row**, as `NOT IN` does: it is
  FALSE where a value decides it and NULL everywhere else (add `WHERE c IS NOT NULL`
  inside). **`x <> ANY (...)` is not `NOT IN`**: it is TRUE where some value differs from
  `x`, so over two different values TRUE for every `x` that is not NULL. **`x = ALL
  (...)`** is TRUE only where every value is `x`: over no rows, or over rows of one value.
  The quantifier stands on the right of the comparison, and takes `(SELECT ...)` alone:
  `x = ANY (1, 2)` and `x = ANY ((SELECT ...))` are parse errors (write `IN`), and there
  is no `NOT` form (write `NOT (x = ANY (...))`). It has its comparison's precedence:
  `a + 1 > ALL (...)` compares `a + 1`, and `a = b > ANY (...)` is `a = (b > ANY
  (...))`. `ANY` and `SOME` are not reserved: they are names everywhere but directly
  after a comparison and before `(`, so `x = any(1)` is a parse error, not a call, and
  `SELECT any FROM some` reads a column and a table of those names.

- **Where one stands**: anywhere an expression stands, in a select item, a `WHERE`, an
  `ON`, a key of a `GROUP BY`, a `HAVING`, a sort key, an argument of a call or of an
  aggregate, an operand of any form, a value of `VALUES`, an assignment, and in another
  subquery, sixteen deep at most (the parser's limit). Not in a `LIMIT` or an `OFFSET`
  (`Unsupported`, `a subquery in LIMIT or OFFSET`), whose values are settled when the
  plan is made. A subquery takes its own `WHERE`, joins, `GROUP BY`, `HAVING`,
  `DISTINCT`, `ORDER BY`, `LIMIT` and `OFFSET`, and subqueries, and may be a compound
  ("`UNION` and `UNION ALL`", below); `FULL JOIN` is refused in it as anywhere.
- **One column** for a scalar, an `IN` and a quantified comparison (`*` counting as the
  columns it gives), else `Invalid`, `a subquery of more than one column where a value
  stands`, `a subquery of more than one column after IN` or `a subquery of more than one
  column after ANY or ALL` (for `SOME` too), at the whole form. **As many columns as the
  row value** across from one, else `Invalid`, `a subquery of a different number of
  columns than the row value`, at the whole form. Two subqueries are not compared as
  rows: in `(SELECT a, b ...) = (SELECT x, y ...)` neither side is written as a row, and
  the first is `a subquery of more than one column where a value stands` (SQLite compares
  them); write one side as a row. `EXISTS` takes any number, and evaluates neither its
  select items nor its sort keys, which are still bound: `EXISTS (SELECT 1 / 0 FROM t)`
  is TRUE over a row, and `EXISTS (SELECT nope FROM t)` `NoColumn`. Its `WHERE`,
  grouping, `HAVING` and window are as written: `EXISTS (SELECT 1 FROM t LIMIT 0)` is
  FALSE. With no window, or an offset of 0, its `DISTINCT` and a compound's plain
  `UNION`s are left out too, whether a row exists resting on neither: their items are then
  not made either (`EXISTS (SELECT 1 / 0 FROM t UNION SELECT a FROM u)` is TRUE over a
  row), and the run stops at its first row. With an offset its `DISTINCT` stays, the count
  of its rows deciding. **An `IN`, `NOT IN`, `ANY` and `ALL`** with no window leave out the
  subquery's sort keys, its `DISTINCT` and a compound's plain `UNION`s, of which a set, a
  least and a greatest are the same; a scalar subquery with no window, its sort keys alone
  (two rows are an error whatever their order). With a window, nothing.
- **The comparison of an `IN`** is the one `x = c` would make: the types by the rule of
  `=` (else `Type`, `` `IN` takes values of one type ``, at the whole form), an INTEGER
  against REALs as numbers, TEXT by the collation rule, the item's collation the one a
  sort key of it takes (a written `COLLATE`, else its column's), so that two columns of
  different collations are `Invalid` until a `COLLATE` is written. **A quantified
  comparison's** is the one `x op c` would make, the same way; two types its operator
  does not compare are `Type` with the operator's own text (`` `>` takes two values of
  one type ``), at the whole form, for `= ANY` and `<> ALL` too. A scalar subquery's
  value has no collation: `(SELECT name FROM t WHERE id = 1) = 'ANN'` compares by
  `binary` though `name` is `nocase`, and `nocase_col = (SELECT ...)` by `nocase`. **A
  subquery across from a row value** compares each of its columns with the element in
  its place as an `IN`'s one column is compared, by the operator's rule, the column
  taking the collation a sort key of its item takes: a row subquery's too, unlike a
  scalar one's.
- **Names: the subquery's own first, then the query around it, outwards.** A bare name
  is a column of the subquery's sources, else one of its select items' aliases in a
  part that finds one, else what the same name written in the subquery's place would
  find in the query around it (its columns, then its aliases where that part finds
  them), and so on out. `t.c` takes the first query, inward to outward, that has a
  source going by `t`. So `(SELECT id FROM b WHERE b.a_id = a.id)` gives `b.id`, an alias
  in the subquery's `FROM` hides an outer table of that name, and two columns a name
  finds in the subquery are `Ambiguous` there, not looked for outside. An outer alias is
  found from a subquery in the `WHERE`, an `ON`, a key, the `HAVING` or a sort key, as
  the alias itself would be, and not from one in a select item. A subquery in an `ON`
  sees what the `ON` sees. And an `ON` inside a subquery sees what an `ON` sees, and a
  name of a table of the subquery's `FROM` written after that `ON` is the error it is in
  a query of its own, not looked for outside: in `(SELECT count(*) FROM c JOIN b ON
  b.a_id = x / 10 JOIN a d ON d.id = b.a_id)`, `x` is `NoColumn` though the query around
  is on `a`, which has an `x` (SQLite takes `d.x`), and `d.x` is `NoTable` though a query
  around goes by `d`; so is such a name in a subquery in that `ON`. A name that no table
  written after the `ON` has is looked for outside as any other. Write the conjunct in
  the later table's `ON` (`JOIN a d ON d.id = b.a_id AND b.a_id = d.x / 10`) or in the
  `WHERE`.
- **Correlated or not.** A subquery that names a column or an alias of a query around
  it is **correlated**; one that names none is **uncorrelated**. An outer column's value
  is captured when the subquery is run, from the row in hand (in an aggregate query's
  select item, `HAVING` or sort key, the row the group shows); an outer alias's value is
  evaluated when the subquery is run, whether or not the run reads it, so one that fails
  fails the run.
- **When one is run**, in this build (not a rule of the dialect: a later build may run a
  correlated subquery as a join): when the evaluation of an expression reaches it, after
  the operands before it, and not at all where `AND`, `OR`, `BETWEEN`, `IN` or `coalesce`
  stop first, nor over a table no row of which reaches it: `WHERE FALSE AND x =
  (SELECT ...)` runs nothing; but an `IN`'s and a quantified comparison's is run even
  where `x` is NULL, since over no rows the answer is not NULL. **An uncorrelated
  subquery is run at most once a statement**, wherever it stands, inside a correlated one
  too, **and two uncorrelated subqueries of one block that are the same** (of one form and
  one comparison, their queries alike), once between them (`WHERE a > (SELECT min(x) FROM
  u) AND b < (SELECT min(x) FROM u)`), and its value, its `EXISTS` or its `IN`'s values are kept in memory for the
  statement, outside the 64 MiB of held tables; a quantified comparison's every row is
  read, even where its first value would decide every row, and four things of its values
  kept: the least and the greatest in the comparison's order, whether a NULL was among
  them, and whether there was a row. **Those four come from an index** where the
  subquery's item is a bare column of its one table, compared in that column's
  collation (or an INTEGER against a REAL), with no grouping, `LIMIT` or `OFFSET`, and a
  `WHERE` that an index's points of one value each answer whole, bounds on the column
  beside them, the column the index's next (or no `WHERE`, and an index that starts with
  the column: `docs/sql-new-reads-plan.md`, section 9):
  whether its range and its NULL point hold an entry, and its first and last entries past
  the NULLs, whose rows alone are read; `EXPLAIN` writes `subquery <n>, its edges from:
  index <name>: <range>` in place of its block. Of several columns, an `IN`'s and a quantified
  comparison's rows are kept whole, each once: those with no NULL sorted, so that a row
  value with no NULL is searched for among them, and those that hold one apart, each
  compared in turn; a row value that holds a NULL is compared with every row. **A row
  subquery is run once for a row of the query around it**, however many of its columns
  are read: uncorrelated, at most once a statement, its row kept; correlated, when the
  first of its columns is reached, its row kept with the captured values it was run for,
  so that another of its columns reached for the same values takes it from there (the
  last row alone is kept). **A correlated scalar, `EXISTS`, `IN` or quantified comparison
  is run once for each set of the values it captures**, and of its operand's value for an
  `IN` or a quantified comparison: its answer is kept by them for the statement, up to
  1,024 answers a subquery, each of no more than 1 KiB with its values, none dropped;
  past them it is run each time it is evaluated. Two values are the same only where they
  are the same value: `-0.0` and `0.0` are two, a NaN is one, NULL is one. A row
  subquery keeps its last row alone, and a row `IN` or quantified comparison of rows
  keeps nothing. Where it is reached: in a `WHERE` for each row the conjuncts before it
  keep, in a select item for each row of the result (with a tail, the window's rows
  alone), and each run reads its table. With
  an index on the column it compares with the outer one (`o.user_id = u.id`) a run is one
  search of that index ("Reading through an index"); with none it is a scan of the table
  for each outer row, unless the rule makes it a join (below). A scalar run and a row
  subquery's stop at the second row, an `EXISTS` at its first, a correlated `IN` at the
  first equal value or row, a
  correlated quantified comparison at the first value that decides it (a TRUE comparison
  for `ANY`, a FALSE one for `ALL`) or, for a NULL `x`, at its first row; one that sorts
  or groups reads everything first.
- **A correlated subquery can be made a join** (`docs/sql-subquery-joins-plan.md`): a
  correlated `EXISTS`, `NOT EXISTS`, `IN`, `NOT IN` (both sides never NULL) or scalar
  aggregate whose correlation is equalities of its own bare columns and the outer values
  (`o.user_id = u.id`), of one block whose conjuncts cannot fail and which has no `LIMIT`,
  written once in the query, standing as a whole conjunct of the `WHERE` (or of an inner
  join's `ON`) or anywhere in a select item, is
  read once as a subquery in `FROM` named `s<number>`: the values its correlating columns
  hold, each once (`SELECT DISTINCT`), or its aggregates grouped by them, joined to the
  query on those columns: `JOIN` for `EXISTS` and `IN`, `LEFT JOIN` with `s0.c IS NULL`
  for `NOT EXISTS` and `NOT IN`, and `LEFT JOIN` for an aggregate, its `count` read as
  `coalesce(s0.count, 0)`. **The rule** makes the join where no index answers the
  correlation (its plan, run for each row, would scan for each outer row), where the
  query can keep more than one row (no key held to constants), and, for `EXISTS` and
  `NOT EXISTS`, where the correlation's outer columns are a key of the query's rows (else
  each set of outer values is answered once anyway, above) and an `EXISTS` is under no
  `LIMIT` without an `ORDER BY` (whose runs stop early); else the subquery runs as above.
  **Statistics widen the rule** (`docs/sql-heuristics-plan.md`, section 8; the subquery's
  table analysed, `ANALYZE`): an aggregate, an `IN` and a `NOT IN` of one table an index
  answers the correlation of are made a join where, for each outer row, the set's rows
  each tried against it at 0.3 rows walked a try (`S * 0.3`) and its making, its one read
  and its `DISTINCT` or grouping taken as twice the rows it reads, shared among the outer
  rows (`2 L / n`), cost no more than a run: its search and its rows a value by id;
  `S` the values of the correlating columns that index answers (each compared in its
  column's collation), by its statistics, times the values of each other correlating
  column and of the `IN`'s item, each by an index that starts with it and compared in its
  column's collation (else the table's rows), each grown with the table since its
  analysis, and `n` the rows the subquery runs for (in a conjunct, no more than the rows
  the query's reads give, and under a `LIMIT` with no `ORDER BY`, grouping or `DISTINCT`
  the window over what the conjunct keeps; in a select item, the rows the items are made
  for, under a `SELECT DISTINCT` every row past its grouping). And an `EXISTS` and a `NOT
  EXISTS` whose outer columns are no key are made a join where they are one table's
  columns with at least 1,024 values as analysed (`MANY_VALUES`, the answers a correlated
  subquery keeps, past which nearly every outer row runs it), by the statistics of an
  index of that table that starts with them (a column named by two equalities counted
  once), no more than the rows reaching the conjunct. **With the set keyed**
  (`docs/sql-new-reads-plan.md`, section 4 and its gate 1), where an index answers the
  correlation and the query has no `LIMIT` without a sort key, the first widening prices
  the set held and keyed: for each run a probe of its key (0.1 rows walked a comparison,
  `log2 S` of them) and its matches tried (`S` over the values of its keys, 0.3 each),
  the key made once (`0.1 S log2 S`) shared among the runs, besides `2 L / n`; and it
  weighs an `EXISTS` and a `NOT EXISTS` so too, where their outer columns are a key of the
  query's rows or one table's columns past `MANY_VALUES`, a run of theirs priced as
  reading the rows of its value over those its plan finds a run, since it stops at its
  first. Measured, the statements of many values whose runs read through an index took
  the keyed set, 22.8 to 73.0 million rows walked down to 1.7 to 3.2 million at 100,000
  users and 1,000,000 orders. None of these fires on a table not analysed. The query's
  lengths and statistics are then read to plan it, where a candidate needs them.
  **A query of one table with an `ORDER BY` and a `LIMIT`** (`docs/sql-ordered-reads-plan.md`,
  section 13): where no index holds its keys within the read-in-order budget, or it groups
  or is a `SELECT DISTINCT`, it sorts whatever is done, and the subqueries of its
  conditions are made joins as any query's. A subquery in a select item, made for the
  window's rows alone, is asked with the window's rows as `n` and priced
  (`docs/sql-rule14-items-plan.md`): its set, held and keyed by its correlating columns, is
  probed for every row the query keeps before the sort, so it is made a join only where
  `4 C + 0.1 S log2 S + 0.25 S + K (0.1 log2 S + 0.3)` is no more than `W R`, `C` the set's
  estimated cost (its read, taken 4 times, `ITEM_SET_MAKING`, measured at 3.2 to 3.4 times
  its read), `S` its estimated rows (the logarithm of at least one), `K` the rows the query
  keeps, `W` the window's rows and `R` a run's estimated cost; a number not estimated leaves
  it to the rule. Measured on two tables of 10,000 rows, no index answering the correlation,
  it is made from a window of 6 rows; at `LIMIT 10` it took 0.72 of the runs' time, at
  `LIMIT 1000` 0.01 (before the set was keyed, probed row by row, such a join was 787 times
  the runs at `LIMIT 1`). It is never made in a query that groups or whose order decides a
  value of the query around it; in a `SELECT DISTINCT`, which makes its items for every row
  it reads, it is asked as any query's. Where an index holds the keys, the query may read in that order and stop,
  running a subquery only for the rows it reads: so the rule is asked with those rows, four
  times the rows it expects to read (no more than the index's ranges hold), as `n`: a set
  the rule would make is made where `n` is at least 2 (`SET_MAKING`), for an `EXISTS` at
  least twice the rows a run is expected to find (a `NOT EXISTS` walks every row of its
  run for each row it keeps, and is taken at 2); the widenings by
  statistics with this `n`; and only where every conjunct holding a subquery is made a
  join, else none is (a join with a conjunct that holds a subquery sorts whatever is
  done); a subquery in a select item is asked with the window's rows as `n`, priced the
  same way with `K` the rows the read in order may read, and is made only once every
  conjunct's set stands. A set found too large to hold undoes every
  conjunct's set made before it, and then no item's set is made.
  A set whose estimated rows, at 128 bytes a row, pass 64 MiB is not made; it is held in
  memory outside that budget and, read after the query's tables, keyed by its correlating
  columns ("Joins": each outer row finds its matches by a search of the key). A condition of
  constants on the outer column is carried into the set (`WHERE u.id > 2` gives the set
  `user_id > 2`). Where the order of the query's rows decides a value (a grouping, a
  `DISTINCT`, an arm of a compound) or which rows are given (a `LIMIT` with no `ORDER
  BY`) the set is read after the query's tables; elsewhere
  the planner may read it first and look the query's table up. A conjunct that can fail,
  written after the subquery or at a later table, waits for the set, so that it is
  evaluated on the rows the subquery would have kept. Not made a join: an uncorrelated
  subquery (`WHERE id IN (SELECT user_id FROM orders)` runs it once and looks its values
  up), a quantified comparison, a row `IN`, a scalar subquery with no aggregate or an
  INTEGER `sum`, a scalar in an item of an aggregate query with no `GROUP BY` whose
  correlation reads only values from further out (over no row that query's one row of
  NULLs would read NULLs from the set), a subquery under `OR` or `NOT` or in a `HAVING`,
  a sort key or an aggregate's argument, an `UPDATE`'s or a `DELETE`'s own `WHERE`, and
  a correlation by a comparison (`o.at > u.joined`).
- **An aggregate inside a subquery is the subquery's**: `(SELECT count(*) FROM b WHERE
  b.a_id = a.id)` counts `b`'s rows, and one does not make the query around it an
  aggregate query. Its argument can read the subquery's columns and outer ones together
  (`sum(b.y * a.rate)`); one that reads only outer columns is `Invalid`, `an aggregate in
  a subquery that reads only the query around it`, at the call (SQLite makes it an
  aggregate of the outer query). An outer aggregate cannot be written inside one, though
  an outer alias of one can be named where that alias is found.
- **A subquery in `FROM`**, `(SELECT ...) [AS] alias`, the alias required, is a source:
  its rows are its query's result, in its query's order where the query around reads it
  alone, with no `ORDER BY` of its own, or groups or is a `SELECT DISTINCT`; where the
  query around joins it or sorts its rows, the subquery's `ORDER BY` (with no window) is
  left out, and its rows come in no order of theirs, as SQLite's do, but where the order
  of the query around decides a value further out: where that query stands in `FROM` of
  one that groups or is a `SELECT DISTINCT`, or of one that passes its order on to such a
  query, or is an arm of a plain `UNION` that can hold two of its rows equal. There the
  `ORDER BY` is kept, where SQLite leaves it out: in `SELECT g, name FROM (SELECT * FROM
  (SELECT * FROM t ORDER BY code) s ORDER BY s.g) q GROUP BY g` the sort by `g` leaves
  its ties in `code`'s order, and each group shows its row of least `code`. Where its
  order decides a value further out and it is one table with no `ORDER BY`, its rows
  come in row id order, as a scan gives them, merged or not: `SELECT g, name FROM
  (SELECT * FROM t WHERE c IN (1, 9)) s GROUP BY g` shows each group's row of least id,
  though an index on `c` gives the rows in `c`'s order. Its columns are
  its result columns: named as they are (a column item by its stored name, an alias as
  written, an expression by its text, which needs quotes to be named: `t."x + 1"`), of
  their types, an untyped NULL `Invalid` (`a column of no type in a subquery in FROM:
  write a CAST`, at its select item), a TEXT one compared by its item's collation (a
  written `COLLATE`, else its column's, else none, which takes the other operand's or
  `binary`), never NOT NULL. Two of one name are allowed and given by `*`; naming one is
  `Ambiguous`. It sees nothing outside itself, not the tables beside it and not the
  query around a subquery it stands in.
- **One that only picks rows and columns is merged** into the query around it: one
  `SELECT` with no grouping, no `DISTINCT`, no `LIMIT`, not a compound, its `ORDER BY`
  left out as above or, where the query around reads it alone and has none, that query's
  order. Its tables stand among the sources of the query around, where the planner picks
  their indexes and orders their loops with the rest, its `WHERE` beside the query's, and
  each of its items is put where its column is named, a constant folded into the form
  around it. So `SELECT * FROM (SELECT * FROM big) t WHERE t.id = 5` reads one row of
  `big` through its key, as `SELECT * FROM big t WHERE t.id = 5` does, and nested ones
  are merged one into the other. It is **not merged** where: the query around runs for
  each row (a correlated subquery's, and each arm of its compound), but where, merged,
  the read of one of its tables would take an index for a captured value
  (`docs/sql-heuristics-plan.md`, section 9: `EXISTS (SELECT 1 FROM (SELECT * FROM orders
  WHERE status = 1) o WHERE o.user_id = u.id)` reads `orders` through its index on
  `user_id` for each run, where it held the open orders and tried them all), by the pick
  a made read takes (an index on `status` first in the table's schema would take `status
  = 1`, and the subquery is not merged), in the equality's collation, none of its
  conditions can fail nor would a condition of the query once its items are put in, and
  the query, its items put in where named, stays within its budget; a correlated subquery
  made a join (above) is made of the merged query as it was of the unmerged one; it holds a `RIGHT
  JOIN`, or a join where it is joined by `LEFT` or `RIGHT JOIN`; an outer join fills it and
  an item that is no bare column is named anywhere but in its own `ON` (`1 AS one` read
  past a `LEFT JOIN` is NULL in a filled row, which SQLite gives by merging it anyway); the
  query around groups with no `GROUP BY` and names such an item in a select item, its
  `HAVING` or a sort key (over no row its one group shows a row of NULLs: `SELECT count(*),
  t.one FROM (SELECT 1 AS one FROM e) t` gives 0 and NULL over an empty `e`); an
  item named holds a subquery; its `WHERE` has a conjunct that reads no column and is no
  constant; or the copies of its items would come to more than 1,024 nodes, or make a
  tree taller than 128 levels.
- **One that stays** (a grouping, a `SELECT DISTINCT`, one with a `LIMIT`, a compound,
  or one of the above) is made at most once a statement, when the source is first read,
  and kept in memory outside the 64 MiB. A condition of the query around on its columns
  alone, written or inferred through an equality (`t.user_id = u.id AND u.id = 2` gives
  `t.user_id = 2`), that cannot fail, holds no subquery and reads no outer value, is
  **carried inside**, with each item it names in its place: into its `WHERE`; for a
  grouping, into its `WHERE` where it compares a key alone with constants in the key's
  collation, else into its `HAVING`; into every arm of a compound, each arm's own item in
  its place. Under a `DISTINCT` or a plain `UNION` it goes in only where it compares each
  TEXT column in the collation they compare it by, so that it gives one answer for the
  rows they hold equal. Nothing is carried beside a `LIMIT`, and where an
  outer join fills the subquery only its own `ON`'s conditions go in, not the `WHERE`'s
  (`u LEFT JOIN t ON .. WHERE t.x IS NULL` asks for the rows of `u` with no row of `t`).
  The condition stays outside too. In a join one that stays is held, or the outer side
  with the table looked up; for the planner's estimate it has the rows its own plan is
  estimated to give, rounded up: what its read keeps, after what was carried in; a
  grouping no more than the product of its keys' values (a table's length for the one
  column of a unique index, else a tenth of it), one for one group; a `DISTINCT` as a
  grouping by its items; its `LIMIT` if less. So `(SELECT g, count(*) FROM big GROUP BY
  g)` on 200 rows is 20, and with `WHERE g = 3` carried in, 10.
- **What it costs**: a subquery is planned with the statement, and estimated: its block
  of one table reads its table's length, and the plan of a join inside one its tables'
  lengths, as any join does. An uncorrelated one runs once;
  a correlated one, once for each row that reaches it as the planner's estimate counts it
  ("Joins": a run for each row that reaches its conjunct), though a run whose captured
  values were met before takes its kept answer (above), each run planned already and
  reading its table through an index or by a scan; a subquery in `FROM` that stays once,
  whole, and one merged as the tables of the query around are read.
- **Parameters** in a subquery are bound once, when it is planned, and numbered by where
  they stand in the text (section 5.7), a subquery in `FROM` among them though it is
  planned before the select items written before it.
- **The plan's `Debug` form** shows a subquery where it stands, as `Scalar(Subquery { id,
  node, captures, span })`, `Exists(..)`, `InSubquery { operand, subquery, .. }` (for `=
  ANY` and `<> ALL` too) or `Quantified { operand, rest: Quantified { op, all, subquery, ..
  } }`, its
  `node` a query's plan and `captures` where each captured value comes from (`Column(p)`
  of the row around it, `Outer(k)` a value it captured itself, `Alias(..)`); a captured
  value in an expression is `Outer(k)`. A subquery in `FROM` that stays is the source
  `Derived { name, id, node }`; a merged one's tables are sources of the query around it,
  `Table(..)`. A row form is `Row(..)`: `Compare { op, left, right, .. }`,
  `Between { operand, low, high, negated, .. }`, `In { operand, list, .. }`, `InSubquery
  { operand, subquery, .. }` or `Quantified { operand, op, all, subquery, .. }`, and a row
  subquery's column `Element(RowColumn { subquery, column })`, the subquery shown at its
  first column and as its number (`#0`) at the others. A row `=` or `<>` shows as the
  `Logical` `AND` or `OR` of its pairs: the form does not say a row was written.

```rust
let mut tx = db.begin()?;
let run = |tx: &mut tables::Tx, text: &str| sql::execute(tx, &sql::prepare(text)?, &params);
run(&mut tx, "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER, total INTEGER)")?;
run(&mut tx, "CREATE INDEX orders_user ON orders (user_id)")?;
run(&mut tx, "INSERT INTO orders VALUES (10, 1, 5), (11, 1, 7), (12, 3, 2)")?;
// A correlated scalar subquery, read through orders_user for each user.
let rows = run(
    &mut tx,
    "SELECT name, (SELECT count(*) FROM orders o WHERE o.user_id = u.id) AS n FROM users u \
     ORDER BY name",
)?;
let n = |name, n| vec![Value::text(name), Value::Integer(n)];
assert_eq!(rows.rows(), [n("Ann", 2), n("Bob", 0)]);
// An uncorrelated IN, run once; NOT EXISTS, run for each user.
let rows = run(&mut tx, "SELECT id FROM users WHERE id IN (SELECT user_id FROM orders)")?;
assert_eq!(rows.rows(), [[Value::Integer(1)]]);
let text = "SELECT name FROM users u WHERE NOT EXISTS (SELECT 1 FROM orders o WHERE o.user_id = u.id)";
assert_eq!(run(&mut tx, text)?.rows(), [[Value::text("Bob")]]);
// A subquery in FROM, and a scalar of two rows.
let rows = run(
    &mut tx,
    "SELECT t.user_id, t.spent FROM (SELECT user_id, sum(total) AS spent FROM orders \
     GROUP BY user_id) t WHERE t.spent > 5",
)?;
assert_eq!(rows.rows(), [[Value::Integer(1), Value::Integer(12)]]);
match run(&mut tx, "SELECT (SELECT total FROM orders WHERE user_id = 1) FROM users") {
    Err(Error::Evaluation { what, .. }) => {
        assert_eq!(what, "a subquery of more than one row where a value stands")
    }
    other => panic!("{other:?}"),
}
// Quantified comparisons: Ann's orders total 5 and 7, and Bob has none, where ALL is TRUE.
let text = "SELECT name FROM users u WHERE 6 < ANY (SELECT total FROM orders o WHERE o.user_id = u.id)";
assert_eq!(run(&mut tx, text)?.rows(), [[Value::text("Ann")]]);
let text = "SELECT name FROM users u WHERE 4 < ALL (SELECT total FROM orders o WHERE o.user_id = u.id) \
            ORDER BY name";
assert_eq!(run(&mut tx, text)?.rows(), [[Value::text("Ann")], [Value::text("Bob")]]);
// Row values: a row subquery, an IN of rows, and an assignment of a row subquery.
let text = "SELECT id FROM orders WHERE (user_id, total) = \
            (SELECT 1, max(total) FROM orders WHERE user_id = 1)";
assert_eq!(run(&mut tx, text)?.rows(), [[Value::Integer(11)]]);
let text = "SELECT name FROM users u WHERE (u.id, 7) IN (SELECT user_id, total FROM orders)";
assert_eq!(run(&mut tx, text)?.rows(), [[Value::text("Ann")]]);
let text = "UPDATE orders SET (user_id, total) = \
            (SELECT id, 9 FROM users WHERE name = 'Bob') WHERE id = 12";
assert_eq!(run(&mut tx, text)?.rows_changed(), 1);
let text = "SELECT id FROM orders WHERE (user_id, total) IN ((1, 5), (2, 9)) ORDER BY id";
assert_eq!(run(&mut tx, text)?.rows(), [[Value::Integer(10)], [Value::Integer(12)]]);
drop(tx);
```

**`UNION` and `UNION ALL`.** A compound query is two `SELECT`s or more joined by `UNION`
or `UNION ALL`, with one `ORDER BY` and one `LIMIT` after the last:
`select (UNION [ALL] select)... [ORDER BY key, ...] [LIMIT count [OFFSET offset]]`. Each
`SELECT` is an **arm**.

- **The rows.** `x UNION ALL y` is the rows of `x` and then those of `y`; `x UNION y`
  those rows, each given once. A chain applies from left to right, so the rows of every
  arm up to the one after the last plain `UNION` are given once, and the rows of the arms
  after it are given whole: `a UNION ALL b UNION c` gives the rows of all three once, and
  `a UNION b UNION ALL c` those of `a` and `b` once and then every row of `c`, those
  equal to one before too. A plain `UNION` drops the equal rows of one arm as well:
  `SELECT a FROM t UNION SELECT a FROM t WHERE FALSE` gives `SELECT DISTINCT a FROM t`'s
  rows. **A `UNION` that can hold no row is a `UNION ALL`**, and holds nothing: where,
  counting back from the last arm given once, an arm's own rows differ (its items hold a
  key of its rows, compared as the compound compares them, or it gives one row) and in
  some column it cannot meet any arm before it (two constants that differ, or a column
  held by conditions of constants of its `WHERE` to values the other arm's cannot take,
  in the column's collation): `SELECT 'u', id FROM users UNION SELECT 'o', id FROM
  orders`, `... WHERE id < 2 UNION ... WHERE id >= 2`. The rows, and their order, are
  the same.
- **Equal rows** are `SELECT DISTINCT`'s: every column equal, NULL equal to NULL, TEXT
  by the column's collation (below), `-0.0` not `0.0` (SQLite gives one row for the two
  zeros). Of equal rows the first met is given: of `Ann` and `ANN` under `nocase`, the
  earlier arm's spelling, and within an arm the row read first.
- **An arm is a query of its own**: its sources, joins, `WHERE`, grouping, `HAVING`,
  `DISTINCT` and subqueries are its own, and its index is picked by its own `WHERE`
  ("Reading through an index"). It has no `ORDER BY` and no `LIMIT` of its own and takes
  no parentheses: `SELECT a FROM t ORDER BY a UNION ...` and `(SELECT ...) UNION ...` are
  parse errors, as in SQLite. A subquery in `FROM` is how an arm is cut: `SELECT * FROM
  (SELECT a FROM t ORDER BY a LIMIT 3) x UNION ALL ...`. `INTERSECT`, `EXCEPT` and `UNION
  DISTINCT` do not parse.
- **The result's columns.** Every arm gives as many, `*` and `t.*` counted as the
  columns they give, else `Invalid`, `the SELECTs of a UNION give different numbers of
  columns`, at the name of the first table of the first arm that differs (a subquery's
  alias there). They are named by the first arm, as a query's result columns are; a
  later arm's names and aliases name nothing outside it. Each is of one type across the
  arms, the type of the first arm whose item has one, an untyped NULL fitting any;
  another type in a later arm is `Type`, `the SELECTs of a UNION give a column values of
  one type`, the two types found, at its item (at its first table's name for a column of
  `*`). Nothing converts: `SELECT 1 FROM t UNION SELECT 1.0 FROM t` is that error, where
  SQLite takes any mix; write a `CAST`. A column no arm types has no type.
- **A TEXT column's collation** is settled over all the arms together, as a comparison
  settles two operands, under `UNION ALL` too: a `COLLATE` written in an arm wins (two
  written of different names are `Invalid`, `two collations written for one column of a
  UNION`, at the second); else the columns' own, which must agree (else `Invalid`, `a
  column of a UNION from columns of different collations: write COLLATE`, at the later
  arm's item, or its first table's name); else none, `binary` wherever it is compared.
  So `SELECT name FROM a UNION ALL SELECT title FROM b`, of a `nocase` `name` and a
  `binary` `title`, is refused though a `UNION ALL` compares nothing: write `COLLATE` in
  either arm. SQLite takes the leftmost arm's column's. A plain `UNION` compares by it, a
  sort key takes it as a column's own (so that inside a key two result columns of
  different collations compared are `Invalid` until a `COLLATE` is written there, though a
  `COLLATE` in an arm settled one of them), and a compound that is a subquery hands it on
  to an `IN`, a quantified comparison, a row subquery and the columns of a subquery in
  `FROM`.
- **The tail reads the result row.** A sort key is any expression over the result
  columns, which go by the first arm's names: `ORDER BY n + 1` and `ORDER BY lower(name)`
  run, where SQLite refuses an expression (PostgreSQL does too, as far as is known: not
  run here). A later arm's name, an alias's
  column and a qualified name find nothing: after `SELECT a AS n FROM t UNION SELECT b
  FROM u`, `ORDER BY b` and `ORDER BY a` are `NoColumn` and `ORDER BY t.a` is `NoTable`
  (SQLite takes all three). A column named by its text is named in quotes: after
  `SELECT a + 1 FROM t UNION ...`, `ORDER BY "a + 1"` (`ORDER BY a + 1` is `NoColumn`);
  an alias is the plain way. Two result columns of one name are `Ambiguous` where a key
  names one (SQLite takes the first). An aggregate in a sort key is `Invalid`, `an
  aggregate function in the ORDER BY of a UNION`, whether or not an arm groups; a
  column's position is `Unsupported`, as everywhere. In a compound that is a subquery, a
  name no result column has is looked for in the query around it, as any sort key's.
  `LIMIT` and `OFFSET` are a query's.
- **The order of the rows**: with an `ORDER BY`, its keys', ties in the order the rows
  were given; with none, no order is promised. As built, the rows come arm by arm in the
  order written, each arm's in the order it gives them (an arm on one table in row id
  order, by any access; a join's in the order of its loops), a plain `UNION`'s row at its
  first appearance. SQLite's come sorted, and a `SELECT DISTINCT`'s here in the order of
  their columns. **With a `LIMIT` and no `ORDER BY` that decides the rows, not only their
  order**: the first given, so that over `t`'s `a` of 3, 1, 3, NULL and NULL, `SELECT a
  FROM t UNION SELECT b FROM u LIMIT 2` gives 3 and 1, where SQLite gives NULL and 1.
- **What is read.** With no `ORDER BY`, a `LIMIT` stops the read once its window is full:
  `SELECT a FROM t UNION ALL SELECT b FROM u LIMIT 3` reads three rows of `t` and nothing
  of `u`, and runs none of `u`'s subqueries; `LIMIT 0` reads nothing. An `EXISTS` and a
  correlated `IN` stop the read where they have their answer. **With an `ORDER BY` and a
  `LIMIT` over `UNION ALL` alone, each key a result column**, each arm is given the tail
  (`docs/sql-ordered-reads-plan.md`, section 11): the keys, as the arm's items at their
  columns in the compound's collations and directions (an item that is a constant left
  out, the arm's rows tying in it), and a `LIMIT` of the window's end, so that an arm may
  read an index in its order and stop; the compound then sorts what the arms give and cuts
  its window. Not under a plain `UNION`, a key that is an expression, an item that holds a
  subquery, or where the compound's order decides a value of what holds it. Which rows
  tie at the window's edge follow the arms' reads. `EXPLAIN` writes an arm's own `limit`
  and `sort` lines. Else, with an `ORDER BY`, every arm is read whole.
- **What is held in memory**, outside the 64 MiB a join's held tables take: for a plain
  `UNION`, every distinct row of the arms up to the one after the last plain `UNION`,
  until the last of them ends, each a copy; with an `ORDER BY`, the rows the sort holds
  (with a `LIMIT`, the rows wanted at most). Each arm has its own 64 MiB of held tables.
- **Where one stands**: wherever a query does. A statement; an `INSERT`'s source, each
  result column's type checked against its column at the item that gave it its type;
  and a subquery of every form, correlated or not, and in `FROM`. A scalar subquery that
  is a `UNION ALL` of two arms of one row each is the error of two rows; as a plain
  `UNION` of two equal rows it is one row. A correlated compound captures once for all
  its arms, a value two arms name once, and is run for each row that reaches it, as any
  correlated subquery is. Under `EXISTS` the arms' select items are left out where the
  compound has no plain `UNION`, so that `EXISTS (SELECT 1 / 0 FROM t UNION ALL SELECT x
  FROM u)` is TRUE over a row of `t`; under a plain `UNION` they decide which rows are
  equal, are evaluated, and `division by zero` is raised. SQLite evaluates them there too:
  its `1 / 0` is NULL, but `abs(-9223372036854775808)` in the first arm is `integer
  overflow` under a plain `UNION` and not under `UNION ALL`. A compound in `FROM` is never
  merged; a condition of the query around on its columns is carried into every arm
  ("Subqueries", above): `SELECT * FROM (SELECT id FROM t UNION ALL SELECT k FROM u) s
  WHERE s.id = 2` reads each arm through its index. A compound in
  `FROM` is taken, for the planner's estimate, to have the sum of its arms' estimated rows
  (each arm's as a subquery in `FROM`'s, above; under a plain `UNION` too, whose shared
  rows nothing estimates), or its `LIMIT` if that is less.
- **The order of refusals**: each arm's parts and then its forms, from left to right,
  then the forms of the compound's `ORDER BY`, `LIMIT` and `OFFSET`, all before any name
  is looked up; then each arm planned whole, from left to right, with its own refusals in
  the order of a query's; then the number of columns, the first arm that differs; then
  each result column from left to right, its type and then its collation; then the sort
  keys and the window.
- **The plan's `Debug` form** shows a compound as `Union(Union { arms, once, by, output,
  order, window })`: `arms` each a query's plan with no sort key and no window, `once`
  how many of the first arms' rows are given once (0 for a chain of `UNION ALL` alone),
  `by` the collation each column is compared by.

```rust
let mut tx = db.begin()?;
let run = |tx: &mut tables::Tx, text: &str| sql::execute(tx, &sql::prepare(text)?, &params);
run(&mut tx, "CREATE TABLE staff (id INTEGER PRIMARY KEY, name TEXT COLLATE nocase)")?;
run(&mut tx, "INSERT INTO staff VALUES (1, 'ANN'), (2, 'Cy')")?;
// A plain UNION gives each name once, by `nocase`, the first met kept: 'ANN' is 'Ann'.
// The UNION ALL after it appends staff 1's again.
let text = "SELECT name FROM users UNION SELECT name FROM staff \
            UNION ALL SELECT name FROM staff WHERE id = 1 ORDER BY name";
let names: Vec<Value> = run(&mut tx, text)?.rows().iter().map(|r| r[0].clone()).collect();
assert_eq!(names, ["Ann", "ANN", "Bob", "Cy"].map(Value::text));
// The first arm names the columns, and the tail reads the result row.
let text = "SELECT id AS n FROM users UNION ALL SELECT id + 10 FROM staff \
            ORDER BY n DESC LIMIT 2";
let result = run(&mut tx, text)?;
assert_eq!(result.columns(), ["n"]);
assert_eq!(result.rows(), [[Value::Integer(12)], [Value::Integer(11)]]);
// One type a column.
match run(&mut tx, "SELECT id FROM users UNION SELECT name FROM staff") {
    Err(Error::Type { what, .. }) => {
        assert_eq!(what, "the SELECTs of a UNION give a column values of one type")
    }
    other => panic!("{other:?}"),
}
// As a subquery.
let text = "SELECT name FROM users WHERE id IN (SELECT id FROM staff UNION SELECT 5 FROM staff) \
            ORDER BY id";
assert_eq!(run(&mut tx, text)?.rows(), [[Value::text("Ann")], [Value::text("Bob")]]);
drop(tx);
```

**Reading through an index.** The planner splits the `WHERE` at its top `AND` into
conjuncts, and finds those an index can answer:

| Conjunct, `c` a column and `k` a constant | Gives the index on `c` |
| --- | --- |
| `c = k`, `k = c` | A point |
| `c < k`, `c <= k`, `c > k`, `c >= k`, and with `k` on the left | A bound |
| `c BETWEEN k1 AND k2` | Two bounds, both included |
| `c IN (k1, k2, ...)` | A point for each element that is not NULL; each value once |
| `c IS NULL` | The point NULL |
| `c IS NOT NULL` | The bound "after NULL" |
| `c = k1 OR k2 = c OR c IN (k3, ...)`, every arm a point of one column | The `IN` it is read as: a point for each element that is not NULL |
| `flag`, `NOT flag`, `flag IS TRUE`, `flag IS FALSE`, `flag` a BOOLEAN column | The point TRUE, or FALSE |
| `flag IS NOT TRUE`, `flag IS NOT FALSE` | The other value's point and the point NULL |
| `c LIKE 'stem%'`, any pattern with a stem | The stem's range: from the stem, included, to its end, not included. The `LIKE` stays in the filter |
| `c > ANY (subquery)`, `c >= ANY`, `c < ANY`, `c <= ANY` (or `SOME`), the subquery uncorrelated | A bound, made when the read opens: from the least value (`>`, `>=`) or to the greatest (`<`, `<=`) |
| `c > ALL (subquery)`, `c >= ALL`, `c < ALL`, `c <= ALL`, the subquery uncorrelated | A bound, made when the read opens: from the greatest value (`>`, `>=`) or to the least (`<`, `<=`) |
| `(c1, c2, ...) = (k1, k2, ...)` | Its pairs, `c1 = k1 AND c2 = k2 AND ...`: a point on each column |
| `(c1, c2, ...) > (k1, k2, ...)`, `>=`, `<`, `<=`, and with the constants on the left | A **row bound**, on the index whose columns from `c1` are `c2, ...` in order: from or to the key `(k1, k2, ...)`, excluded for `>` and `<`, included for `>=` and `<=`. `>` and `>=` leave the filter; `<` and `<=` stay in it |
| `(c1, c2, ...) BETWEEN (k1, k2, ...) AND (j1, j2, ...)` | Both row bounds, included, on the same index: from the one key to the other. The `BETWEEN` stays in the filter |
| `(c1, c2, ...) IN ((k1, k2, ...), ...)` | **Row points**: a point of several columns for each row that holds no NULL; each row once |
| `(c1, c2, ...) IN (subquery)`, `= ANY`, the subquery uncorrelated | A **row set**: row points made when the read opens, from the subquery's rows that hold no NULL. The `IN` stays in the filter |

- **`k` is a constant**: a literal, a parameter, or an expression of constants that
  folds (`2 + 3`). It is never NULL: `c = NULL` and `c = ?` given NULL are NULL for
  every row, and use no index. One that fails to fold (`c = 1 / 0`) stays to fail
  where a row reaches it.
- **Or a value known when the read opens** (section 4, "Subqueries"): an uncorrelated
  scalar subquery (`c = (SELECT max(x) FROM t)`), and in a subquery a captured value,
  an outer column (`o.user_id = u.id`), in each form but `LIKE`, `IS NULL` and `IS NOT
  NULL`, each element of an `IN` list too; and `c IN (subquery)`, uncorrelated and not
  negated, whose values, its **set**, give points on `c`. A correlated subquery and an
  expression over a subquery's value or a captured one (`c = (SELECT ...) + 1`) are no
  values, and stay in the filter. Such a read's ranges are **made when it opens**, for a
  one-table query at its start, for a held table of a join when the first row of the
  loops reaches it, for a looked-up one for each outer row: the scalar subquery is run
  then, if it has not been, and a NULL value reads nothing, an `IN`'s being dropped.
  **The index** is picked by the same rule, such a value counting as a constant; **a
  set's column counts as a range of both bounds**, never makes a unique index whole and
  ends the index's walk, so `a IN (SELECT ...) AND b = 5` reads the index on `b`. **The
  set's points are read only if they cost less than a scan**: with `n` ranges in all and
  a table of `length` rows, where `n * 100 < length`, decided when the read opens from
  the set's size; else its column is left out (the ranges of the columns before it, or a
  scan). So `WHERE id IN (SELECT user_id FROM orders WHERE ...)` searches the key for
  each value of a small set and scans for a large one. The 64 does not count a set's
  values, and **the `IN` stays in the filter**, each row read tested against the set in
  memory. **For the planner's estimate a set holds as many values as its subquery is
  estimated to give**, no more than its column's values where that is a bare column (a
  row set as many as its rows): an `IN` of that many values, and its made read that many
  ranges. A made read's ids are gathered and read by id or by a walk, sorted under a
  grouping; under an `ORDER BY` and a `LIMIT` its index is read in its order where it holds
  the keys under the columns its values hold to one point (`WHERE o.user_id = u.id ORDER BY
  o.at DESC LIMIT 1` reads one row of `(user_id, at)`), giving up past the budget below onto
  its ranges sorted; on a table analysed it is first weighed against itself sorted, and
  `EXPLAIN` writes `gives up after: <n> rows, then: its ranges, sorted`
  (`docs/sql-ordered-reads-plan.md`, section 9).
- **A quantified comparison's bound** (the last two rows of the table) comes from the
  four things kept of its subquery's values ("Subqueries"): the subquery is run when the
  read opens, if it has not been. **An `ANY` of no value (no row, or NULLs alone) and an
  `ALL` over a NULL read nothing**, being TRUE for no row; **an `ALL` over no rows gives
  no bound**, being TRUE for every row, a row NULL in `c` too, so the read is the ranges
  the other conjuncts make, or every row. Its range holds exactly the rows it is TRUE
  for, so **it leaves the filter**. It ranks and counts as a comparison with a scalar
  subquery's value: one bound, no point, nothing in the 64, a quarter of the rows in the
  planner's estimate. `c = ANY (subquery)` is `c IN (subquery)`, a set; no index answers
  `c = ALL`, `c <> ANY` or `c <> ALL` (which is `NOT IN`), a correlated one, or one whose
  operand is not a bare column.
- **A row bound** (`(a, b) > (?, ?)`) takes every element of the row a bare column of
  the table and every constant a constant, a parameter included. It is read at the
  index's column that is the row's first, where that column has no points, with the
  index's next columns as far as they are the row's next columns, in order: on `(a, b)`
  and on `(a, b, c)`, `(a, b) > (1, 2)` is one range from the key (1, 2), excluded; on
  `(a)` alone, or on `(a, c)`, the key is cut to (1), included, and the conjunct stays in
  the filter; on `(b, a)` it reads nothing of the index, a comparison's order not being
  the index's. After points it is a range inside them: `tenant = ? AND (placed, id) >
  (?, ?)` on `(tenant, placed, id)` is one range of the tenant's entries. Each pair is
  in the order its column's index keeps, as a comparison of one value must be (below);
  the key ends at the first pair that is not, included, and the conjunct stays. **A NULL
  constant cuts the key where it stands**: `(a, b) >= (1, NULL)` is TRUE exactly where
  `a > 1`, and reads from after the entries that start with 1; a first constant that is
  NULL reads nothing. A REAL against an INTEGER column takes its cut: `(a, b) > (1,
  2.5)` reads from after (1, 2), as `b > 2.5` reads from after 2.
- **`>` and `>=` of rows leave the filter**: every entry from the key on makes the
  comparison TRUE, NULL sorting first. **`<` and `<=` stay in it**: the range up to (3,
  4) holds the entry (3, NULL), for which `(a, b) < (3, 4)` is NULL; with no lower bound
  it starts after the NULLs of the first column, as for one value. A row `BETWEEN` of
  constants, not negated, is a range of both bounds, from the low key, included, to the
  high, included, each cut as a row bound's is, and stays in the filter whole (its upper
  half would); a first constant that is NULL on either side reads nothing. A row bound ranks as a bound on its
  first column, so of an index on `(a)` and one on `(a, b, c)` the rule's last line reads
  `(a, b) > (1, 2)` through the narrower, the conjunct staying in the filter. It holds
  no column to a point, so it leaves the index's order whole for
  an `ORDER BY` and a `LIMIT`: **keyset paging**, `WHERE (placed, id) > (?, ?) ORDER BY
  placed, id LIMIT 20` on `(placed, id)`, reads twenty entries from the last page's key
  in the index's order, nothing left in the filter, and `WHERE (placed, id) < (?, ?)
  ORDER BY placed DESC, id DESC LIMIT 20` reads backwards, the conjunct in the filter.
  Both need the `ORDER BY` and the `LIMIT`, as any read in an index's order does.
- **Row points** (`(a, b) IN ((1, 2), (3, 4))`) take every element of the operand a
  bare column of the table, none twice, every element of every row a constant, and every
  pair in its column's order, the `IN` not negated. They are read at an index's column
  that is one of the row's, where they are the first conjunct written that gives it
  points, with the index's next columns as far as they are the row's too: a range for
  each row cut to those columns, each once, in the index's order. They multiply with the
  points before them, not with one another: `(a, b) IN ((1, 2), (3, 4))` on `(a, b)` is
  two ranges, not four, and `t IN (1, 2) AND (a, b) IN (...)` on `(t, a, b)` four. A row
  that holds a NULL, or a constant that is no value of its column's type (`2.5` for an
  INTEGER), equals no row and is left out. The `IN` leaves the filter where the index
  took every column of the row; else (on `(a)` alone, points on `a`) it stays. Its
  columns count as columns with points in the rule, and the 64 counts its rows.
- **A row set** (`(a, b) IN (SELECT x, y FROM s)`, uncorrelated and not negated, or `=
  ANY`) is read as row points made when the read opens, from the subquery's rows that hold
  no NULL, by the rule of the set (below: `n * 100 < length`); it ends the index's walk,
  is not counted in the 64, and the `IN` stays in the filter. A made read.
- **Not read through an index**, and so in the filter: a row form with an element that
  is not a bare column of the table; a row bound or row points with a value that is not a
  constant (an outer column, a captured value, a subquery's column: `(a, b) = (SELECT x,
  y ...)` reads by neither pair); a correlated `IN` of rows; `NOT IN` of rows; the ten
  quantified comparisons of rows. In a join a row bound and row points are read at the
  first table and a held one as for one table, and a row `=` is its pairs, so `ON
  (o.customer, o.region) = (c.id, c.region)` is two joining conjuncts, a lookup's.
- **The comparison is in the order the column's index keeps**: two values of the
  column's type in its own collation, or an INTEGER against a REAL, whose constant is
  placed in the column's order (`int_col > 1.5` reads from 2). A written `COLLATE`
  other than the column's uses no index (`name COLLATE binary = 'x'` on a `nocase`
  column), nor does an `IN` with one element in another collation.
- **No index answers** `<>`, `NOT` of anything but a BOOLEAN column (`NOT BETWEEN`,
  `NOT IN`, `NOT LIKE`), an `OR` but one of points of one column (`c < 5 OR c > 10`, `a =
  1 OR b = 2`: several indexes can read one, "Several indexes", below, and it stays in
  the filter), two columns compared but where a condition is inferred through them
  (below), a column inside arithmetic, a `CAST`, a call or a `COLLATE` of another order
  (`a + 0 = 5`, `lower(name) = 'ann'`). A call of constants folds, so `name = lower(?)`
  does read the index.
- **A `LIKE`'s stem** is its pattern's characters before the first wildcard, an escaped
  one being a character (`'a!%b%' ESCAPE '!'` has the stem `a%b`): `'ann%'` has `ann`,
  `'a_c%'` has `a`, and `'%son'`, `'_nn%'` and `''` have none and use no index. An index
  on the column reads the stem's range when the `LIKE` is not negated, its value is the
  column alone, its pattern and escape are constants (a parameter is one; in a join a
  pattern from the outer row too, "Joins") that read, its
  collation is the column's own (a written `COLLATE` of another uses none), and that
  collation has an end function (`tables.md`, section 5): `binary` and `nocase` do, and
  one added with `Collations::with` or `with_prefix` has none, so its `LIKE` runs by the
  filter alone. The range ranks as a range of two bounds, or one for a stem with no
  end, on the column after the points: `city = 'Leeds' AND name LIKE 'ann%'` on `(city,
  name)` is one range.
- **The `LIKE` stays in the filter**: its range holds every row the pattern matches and
  may hold others, those the rest of the pattern refuses (`'a_c%'` reads every `a`),
  and under `nocase` a few more (the range of `'@%'` holds the strings that begin with
  `[` to `` ` ``). A pattern with no wildcard (`name LIKE 'ann'`) reads its stem's range
  too, not a point.
- **An index's ranges**: for its columns in order, the points of each column that has
  points, and then at most one range on the next column, from its tightest bounds. `a
  = 1 AND b > 2` on an index `(a, b)` is one range; `a IN (1, 2) AND b IN (3, 4)` four.
  **A column's points are met**: they are the values every conjunct of points on it
  holds, cut by each of its bounds that leaves the filter (not a `LIKE`'s, not a row
  bound's), so `a = 1 AND a = 2` and `a = 1 AND a > 5` read nothing (`index ...:
  nothing`), `a IN (1, 2, 3) AND a IN (2, 3, 4)` reads 2 and 3, and `a IN (1, 5) AND a
  > 2` reads 5; where row points come first on a column they are read as below, and a
  conjunct of points on it stays in the filter. At most 64, counted after the points
  are met: an `IN` that would take the ranges past 64 is not used, and neither is
  anything after it. A conjunct on a column the index does not reach (`b = 2` alone on
  `(a, b)`) uses nothing of its ranges, though the index may be read past its first
  column ("Past a first column", below). Bounds that cross (`a > 5 AND a < 3`) are still one
  range, which holds no row. A table with no index on the column is scanned whatever
  its conditions say: `WHERE note = 'a' AND note = 'b'` reads every row, and so does
  `WHERE FALSE`.
- **The conditions are rewritten first** (`docs/sql-conditions-plan.md`), and the reads
  chosen over what the rewrite leaves; no statement's rows change, only which rows are
  read, and with no `ORDER BY` their order. **An `OR`'s common factor** is taken out:
  `(age = 30 AND name = 'a') OR (age = 30 AND name = 'c')` is `age = 30 AND name IN
  ('a', 'c')`, and `flag OR (flag AND x)` is `flag`. An operand of the first arm is a
  factor where every other arm has one the same, the operands in the order written
  (`a = b` is not `b = a`, and nothing that holds a subquery is the same as anything), and
  where it cannot fail (a column, a constant, a captured value, a comparison, `BETWEEN`,
  `IN` of a list, `IS [NOT] NULL`, `IS [NOT] TRUE`, `NOT`, `AND` and `OR`, over operands
  that cannot) or, on one table, it stands first in every arm. **An `OR` of points of
  one column** is the `IN` of its arms' constants (table above). **A condition is
  inferred through an equality**: from `a = b` of two columns of one type and a
  condition of constants on `a` (`a op k`, `op` one of `=`, `<`, `<=`, `>`, `>=`, `k` a
  constant or a captured value; `a BETWEEN k1 AND k2`; `a IN (k1, ...)`), the same
  condition on `b`; through a chain of equalities to every column of it, and `a = c`
  from `a = b AND b = c`. For TEXT only where every comparison of the condition is in
  the equality's collation; never from an INTEGER equal to a REAL, nor from a condition
  of a subquery's value. **On one table an inferred condition is never evaluated**: it
  is used only where a read takes it, as a range, and dropped where none does, every
  written condition left in the filter (in the order of section 5.6). So `WHERE id = boss AND boss = 2`
  reads the primary key at 2, `id = boss AND boss = 2` its filter; where no index
  answers a copy, nothing changes. **In a join an inferred condition is applied at its
  table**, as a written one is: a read takes it, as a range or a lookup's value, or it
  is a conjunct of the table's `filter:` or `joining:`, after the written ones there, so
  that the rows the estimate counts on it keeping are kept (`p JOIN q ON p.x = q.x WHERE q.x = 5` filters `p` by
  `p.x = 5` where `p` is read first and has no index on `x`). It is left out where what
  is applied before it implies it: a copy where the condition it copies, or another
  copy of it, is at a table read before; an inferred equality where another of its
  chain joins the table to those before it. One that waits for an outer join's group,
  or stands before one, is in no `before:` or `after:`. It raises no error: it compares
  columns and constants. In a join, the `WHERE` and every inner
  join's `ON` inside no outer join's group infer together; each outer join's `ON`
  (with, for a `RIGHT` join, the inner `ON`s before it) infers alone, so nothing is
  carried from the `WHERE` into an outer join's `ON`: `u LEFT JOIN o ON o.user_id = u.id
  WHERE u.id = 2` reads `o` whole. The reads these give are held by a statement's tests
  against the same statement planned as written.
- **The rule**: of the indexes whose ranges take anything, the first by: a unique index
  with a point on every column; then more columns with points; then the range on the
  next column, both bounds before one before none; then fewer columns; then the order
  the indexes were defined. The rule reads no row, so it knows nothing of how many rows a
  range holds: `a > 0` on an indexed `a` reads through the index even if it holds every
  row. An index on a TEXT column whose collation the handle lacks is passed over. No
  index of a system table, which is always scanned.
- **By cost, where each candidate has a number** (`docs/sql-counts-plan.md`,
  `docs/sql-heuristics-plan.md`): where two indexes or more take the conditions of
  constants (each a **candidate**, best first by the rule), the planner asks `tables` how
  many rows a candidate's ranges hold (`Tx::index_count`, two searches of the index each,
  no slot read between them; through the cache of probed rows the read then searches
  again) where the count costs a quarter of the table's length or less (`COUNT_TIMES`,
  4): a count of an INTEGER index is some 9 rows walked at 1,000 rows and 60 at 100,000,
  so such a candidate is counted from a table of about 40 rows; one of a TEXT index or of
  a key past an index's first column, whose searches read rows, some 290 at 1,000 rows,
  from about 1,500. The table is then read through the cheapest candidate where every
  candidate has a number of its own: its count, a unique index with a point on every
  column (`id = 5`, one row a range), statistics of its index ("`ANALYZE`", below), or
  more than `COUNTED_RANGES` ranges (8) where one range's count would have been counted
  (then weighed by the shares the joins' estimate takes); else the rule picks, so that a
  count is never weighed against a guess. Each read is priced in rows walked: a search
  of the index (11 rows walked up to 1,000 rows, 75 at 100,000, 130 at 1,000,000, 750 at
  3,000,000; and where its comparisons read rows, a TEXT index's or a key past a prefix's
  column, a row at random for each step among the rows they compare, 28 at 1,000 rows to
  115 at 100,000), a row by its id (64 up to 300,000 rows, 90 at 1,000,000, 107 at
  3,000,000), no more than the table's length (the two reads below), and what the
  conjuncts it leaves cost to evaluate on its rows (a correlated subquery's runs). The
  first by the rule of equal costs. So `WHERE x = 1 AND v = 5`, of 5 rows with `x` 1 and
  one with `v` 5, reads through `v`'s index where the rule would take `x`'s. A made read
  (a subquery's value, a set) and a lookup of a join keep the rule. A count is made each
  time a plan is, and only where the table is picked by cost or its estimate is asked
  (`EXPLAIN ESTIMATE`, a join); it searches the index as the read then does again.
- **By cost, on a table analysed** (`docs/sql-statistics-plan.md`): a candidate not
  counted of a table `ANALYZE` has statistics of is weighed by the rows a value of the
  columns its ranges hold to points (the part on joins), where its index has an entry in
  statistics that hold rows: a table analysed while empty, or with an index made since
  its analysis, is picked by the rule where a candidate lacks one. A count stands where
  one is made; a unique index with a point on every column keeps its one row a range. A
  made read's and a lookup's index stay the rule's, their rows estimated from the
  statistics.
- **What leaves the `WHERE`**: each conjunct the ranges answer: every conjunct of
  points of each column that has points, and every bound there that cut them, a
  `LIKE`'s aside; every bound on the range's column but a `LIKE`'s, the looser ones too
  (the ranges hold the tightest of each side, so a looser one is TRUE for every row they
  give); a row bound by `>` or `>=` whose whole key the index took, and row points whose
  every column it took. The rest are a filter on the rows the ranges give, in the order
  written: anything past the index's reach, and anything no index answers.
- **How the rows are read.** The ids of the ranges are gathered and counted, and their
  least and greatest noted, and sorted. A few are read each by its id, a search of the
  table's rows record each (some twenty entries read to return one); many are read by one
  walk of the rows record from the first id to the last, as a scan reads it. Either way
  they come in row id order (by id they came in the index's order before 30 November
  2026, which passed over the table once for each value they held). They are walked
  where the ids times the factor of the table's length (`WALK_FACTOR`, 64, up to 300,000
  rows, then rising to 90 at 1,000,000 and 107 at 3,000,000, on the logarithm of the
  length: where reading ids spread evenly one by one was measured to cross one walk of the
  table on a laptop server, 1 in 58 at 100,000 rows to 1 in 107 at 3,000,000) are at least
  the rows that walk would cost, the ids from the first to the last and one more row by id
  for the walk's start, or the table's rows if fewer. So 1/64 of a short table's rows or
  more are always walked, and ids that lie side by
  side (rows written together) are walked from two on: one id is read by its id, two
  next to each other walked, and a thousand spread over 100,000 rows read by id where the
  same thousand in one run are walked. A wide range costs about what a scan of the
  stretch it covers costs, and a narrow one a search a row. The planner reads nothing
  for this: the executor counts the ids it gathered.
- **What it costs** beyond the schema: two searches of the index for each range, each
  reading a row at every step (through the transaction's cache of probed rows), the
  index's slots inside the ranges, and the index's length if the ranges gave any id;
  then for each row read by
  its id, a search of the rows record and the record of each large value it has in a
  column the statement names, or, by a walk, every row from the first id to the last
  with those large values, kept or passed over; or, read alone (below), no row. The
  result is held whole, as for a scan.
- **Under a sort, and for a `LIMIT` alone**, the ids are always sorted, so that the
  rows come in row id order as a scan gives them; a `LIMIT` alone then stops at the
  window's last row, though every slot of the ranges was read to sort the ids. **So
  are they under a grouping and a `SELECT DISTINCT`**, which read every row the `WHERE`
  keeps, whatever their tail (but a grouping an index answers: "Aggregate queries"): no
  index is read in its order for them, nor picked for the order alone.
- **An index that holds the order.** A statement with an `ORDER BY` and a `LIMIT`
  reads through its index in the index's order, or backwards, when the index holds the
  keys' order: every key a bare column, a TEXT one compared by the column's own
  collation; leaving out each key on a column every range holds to one point (`a = 1`)
  and each column named twice, the rest of one direction and, in order, the first of
  the index's columns that are not so held. With an index on `(a, b, c)`: `WHERE a = 1
  ORDER BY b, c` is held, and `ORDER BY b DESC` backwards; `WHERE a IN (1, 2) ORDER BY
  a, b` is held, since the ranges are in the index's order; `WHERE a IN (1, 2) ORDER BY
  b`, `WHERE a = 1 ORDER BY c`, `ORDER BY b, c DESC` and `ORDER BY b COLLATE nocase`
  on a `binary` column are not, and sort. Without a `LIMIT` a statement sorts, but
  where it reads an index alone that holds the keys ("An index read alone", below): it
  reads every row either way, and a row by id costs more than its place in a sort.
- **The budget.** Each row read in the index's order is a search by its id, so the
  read gives up past `n / f` rows read, `n` the table's rows and `f` the factor of its
  length (64 up to 300,000 rows, as the two reads), and starts again on the sort path: the
  same ranges read the cheapest way, sorted, or, where the planner weighed the read
  (below), the read it gave up onto. If the window alone is past the budget, it sorts at
  once. So `ORDER BY k LIMIT 10` reads ten rows when nothing else is left of the `WHERE`
  (on a table of more than 640 rows; a smaller one is scanned and sorted); one whose
  filter keeps a row in a thousand gives up and sorts, having spent about a scan's worth
  of searches, the most it can waste where nothing weighed it.
- **An index for the order alone.** With an `ORDER BY` and a `LIMIT`, and a `WHERE`
  that uses no index (or none), an index the handle can open whose first columns are
  the keys, as above with no column held to a point, is read whole in its order, the
  fewest columns first, the `WHERE` its filter. Past the budget that is a scan and a
  sort. **The index a `WHERE` uses is kept** where another holds the order, on a table
  not picked by cost (above): `WHERE a > 5 ORDER BY b LIMIT 10`, with an index on each,
  reads `a`'s range and sorts. **On a table picked by cost the reads are weighed**
  (`docs/sql-heuristics-plan.md`, section 6): each candidate read sorted, at its cost;
  and each read in an index's order, a candidate that holds the keys under its points
  (one alone is weighed against itself sorted) or an index that holds them read whole,
  expected to read the window's offset and count over the share of the rows it holds
  that the `WHERE` keeps, each by its id, with its searches and its filter's runs. One
  in order is taken where it costs less, its rows are within the budget above, and
  **its margin** holds: at four times those rows (`EXPECTED_TIMES`, 4), no more than its
  ranges hold, it costs no more than the cheapest read sorted. So with 590 rows of 1,000
  kept, `WHERE x > 40 ORDER BY v LIMIT 2` reads about 4 rows of `v`'s index in its order;
  where 80 rows are kept, `LIMIT 1` sorts `x`'s read, its 12.5 expected rows by id
  within the budget but 50 past the sort. A read in order so taken gives up past four
  times its expected rows too, or the budget above if less, and then reads the cheapest
  read sorted the planner weighed (itself sorted where none is cheaper), with what its
  ranges leave of the `WHERE` as its filter: where its kept rows all lie at the order's
  far end, `WHERE z = 1 ORDER BY w LIMIT 10` reads 400 rows by id, not a scan's worth,
  then `z`'s rows. A candidate that holds the keys but which the weighing took sorted,
  or whose read is past the budget, is read sorted from the start. An index read whole
  past the budget is a scan, never weighed against an index. `EXPLAIN` writes the
  fallback under the read: `gives up after: <n> rows, then:` and the read it gives up
  onto, its index, `ids: sorted` and its filter, or, where that read is an index read
  whole (no `WHERE` it answers), `scan` and its filter.
- **An index that holds the first keys** (`docs/sql-ordered-reads-plan.md`, section 8):
  `ORDER BY age, name LIMIT 10` with an index on `age` reads it in its order, the rows of
  each run of one `age` sorted by `name`, and stops at the end of the run in which the
  window fills. It is weighed as a read in order is, expecting one run more: a run's
  length from the table's statistics, or one row where the columns are a key; else the
  guess, ten rows, and then taken only within a wider margin, a quarter of the sort's
  cost (`ON_A_GUESS`: runs of 10 guessed were 100 to 1,000 times cheaper than the sort,
  runs of 10,000 guessed 1.09 to 1.19 times dearer). `EXPLAIN` writes `in order: the first K
  of M keys` under the `sort` line. **A key stands for its class**: under `WHERE a = b`,
  `ORDER BY b` is held by an index of `a`.
- **Carrying on** (`docs/sql-ordered-reads-plan.md`, section 10): a read of one table in an
  index's order that gives up keeps the rows it took, and its fallback passes over the
  rows it read, reading only the rest.
- **Several indexes** (`docs/sql-new-reads-plan.md`, section 11): one table read through
  up to four indexes (`MERGED_INDEXES`), each a **part** whose ids are gathered and
  sorted, then joined or met, an id that comes twice taken once, and read as one index's
  sorted ids are, so that the rows come in row id order.
  - **An `OR`** of at most four arms, each a conjunct or an `AND` of them whose own
    conjuncts an index takes: a part an arm, its best read (the rule's, or the cheapest
    where the arm is numbered); two arms on one index are two parts. The `OR` stays in
    the filter whole. Where each part is numbered (counted, as a candidate is, where the
    parts' ranges together are no more than 8 and their counts cost a quarter of the
    length or less; a unique index with a point on every column; or analysed) it is
    weighed against the scan and the best read of one index, at each part's searches, its
    entries at 0.1 rows walked each (`SLOT`) and the rows of all parts by id once; else it
    is taken only where the table would be scanned. So `WHERE age = 30 OR city = 'x'`, an
    index on each, reads both indexes and each row they give once, and `WHERE c < 5 OR c
    > 10` two ranges of one index.
  - **An `AND`**: to the best read of one index, each other candidate on another index
    that answers none of the conjuncts or columns answered before it, in the rule's order,
    up to four parts, where reading the part costs no more than a quarter of that best
    read (`MET_SHARE`) and the parts met cost less, every part numbered; its rows are
    estimated as though the columns went apart, so that where they go together it loses a
    quarter at most. What each part answers leaves the filter as one index's would.

  It reads a query of one table, a join's first table and its held tables, an `UPDATE`
  and a `DELETE`; not a lookup, a read made when it opens, a read in an index's order, a
  grouping an index answers, or a statement with an `ORDER BY` and a `LIMIT`. Measured on
  the laptop server, an `OR` whose arms keep 1 row in 1,000 or fewer was 2.4 to 83 times
  faster than read without it, an `AND` up to 116 times. `EXPLAIN` writes `any of:` (an
  `OR`) or `all of:` (an `AND`) under `search`, an `index` line a part under it, and `ids:
  sorted`.
- **Past a first column** (section 12): an index of two columns or more whose first
  column no conjunct takes can read the conjuncts on its next columns, by **hops** along
  its first column, one column passed over: from the index's start, each value of the
  first column found by a search for the first entry past the one before (its value from
  the entry, or from its row, read by id; NULL is a value), and the ranges of the next
  columns read under each value; the ids are sorted and read as one index's. Every
  conjunct stays in the filter, those its ranges answer too, so that it gives up onto a
  scan. Weighed where neither part above is taken: a hop is a search, and a row by id
  where the index's entries do not give the first column's value (TEXT, BLOB), each range
  under it a search, then an entry a row and the rows by id. On a table analysed (the
  statistics' values of the first column) it is taken where four times its cost is within
  the best other read's, giving up past four times those values; on one not analysed,
  **on trial** where the read the table would take costs no less than a scan, giving up
  past the hops that cost an eighth (`TRIAL_SHARE`) of the scan. Measured on trial at
  100,000 and 1,000,000 rows, a skip past a first column of 5 values was 20 to 190 times
  faster than the range of another index the table would have read, and one past 1,000
  values gave up, at 1.05 to 1.09 times that read. `EXPLAIN`
  writes `index orders_status_at, past status: at = 20` and, after the filter, `gives up
  after: <n> values of status, then: a scan`.
- **Only the columns named** (section 13): a table is read for the columns an expression
  of the statement names of it: its select items, every conjunct that runs on its rows (a
  fallback's too), its sort keys, the `GROUP BY`'s keys, the aggregates and a `HAVING`, a
  join's joining conjuncts and the values its lookups take, and the captured values of a
  subquery; for an `UPDATE` those its assigned values, `WHERE` and `ORDER BY` name, and
  for a `DELETE` those its `WHERE` (none where its ranges answer it whole) and `ORDER BY`
  name. A row's entry is read whole, but no other column is made a value, and a large
  value of a column not named is not read (`tables::Tx::get_of` and `rows_of`, `tables.md`
  section 4). A held table, a lookup's kept rows and a key hold the columns named alone,
  and so does a group's shown row, but the few rows an aggregate answered from an index, a
  hop and a quantified comparison's edges read, which are read whole. Nothing is weighed: it is always so. Measured, a held
  join of large rows was 3.1 to 8.1 times faster, and a range of them 7.5 to 14.4.
  `EXPLAIN` writes `columns: <column>, ...` (or `columns: none`) under a read that leaves a
  column out, after its index lines and before its filter.
- **An index read alone** (section 14): where every column the statement names of a table
  is one the index's entries give, the read takes them from the entries and reads no row:
  no column at all (an `EXISTS`'s read, a `DELETE` whose ranges answer its `WHERE`); the
  index's first column, where its entries hold its value (one of INTEGER, REAL or BOOLEAN,
  as every index made through SQL on such a column: `tables.md` section 5, "An entry's
  first value"; an INTEGER or a REAL slot of NULL, which its entry cannot tell from the
  lowest INTEGER, reads its row); and a column every range holds to one value, of a type
  whose equal values are the same (not TEXT in another collation than `binary`). A
  lookup's and a made read's ranges are made when they open, so they read alone their
  first column, or none. A candidate read alone is priced so where the table is picked by
  cost, its rows by id taken off; a join's and a write's reads are read alone but priced
  reading their rows. Its rows come in row id order, its entries sorted by id, as with
  its rows read, but where its order serves the sort: **an `ORDER BY` with no `LIMIT`** is
  read in the index's order, or its reverse, where it holds the keys under the columns its
  ranges fix and gives every other column named (the keys need not be among those it
  gives: the sort is dropped), and nothing is sorted (an index
  read whole stands for a scan there where no slot's row could be read); not where the
  order of the rows decides a value further out. Measured, a range read alone was 2.5 to
  3.4 times faster than with its rows by id, a tenth of a table 18.8 to 54.5 times, and in
  the index's order 27 to 47. `EXPLAIN` writes `rows: <column>, ... from the index`, or
  `rows: none read`, in place of `columns:`.
- **The same rows as a scan**, for every query a scan runs without an error, but which
  of the rows that tie at a `LIMIT`'s edge: there, any of the tied rows may be kept;
  **and but this**: a subquery whose value makes a range is run when the read opens,
  where a scan runs it only when a row reaches its conjunct, so over a table no row of
  which reaches it, or behind a conjunct that keeps no row, a plan can fail with the
  subquery's error where a scan gives its rows. A
  unique column as the last key makes the order total, and every read gives the same
  rows in the same order. **An aggregate query and a `SELECT DISTINCT` give the same
  rows in the same order** through an index as by a scan, ties at a `LIMIT`'s edge
  included, since both read the rows in row id order; a `SELECT DISTINCT` whose
  `DISTINCT` is left out, its rows differing already ("`SELECT DISTINCT`"), is a plain
  query, and reads as one. A query that fails through a scan
  can give rows through an index, which evaluates fewer rows (section 5.6). All of this holds for the `WHERE` of
  an `UPDATE` and a `DELETE`: they write the same rows through an index as by a scan,
  wherever the scan runs.
- **The plan's `Debug` form** shows the index (`create_plan`):

```text
Query { source: Table("users"), access: Index { index: "users_pkey", ranges: [Range {
from: Included([Integer(5)]), to: Included([Integer(5)]) }], ids: Any }, filter: None,
output: [..], order: [], window: None, group: None, distinct: None }
```

  `access: Scan` is a scan; `ranges: []` reads nothing (`id IN ()`); `filter` is what
  is left of the `WHERE`; `order` the sort keys and `window` the `LIMIT` and `OFFSET`;
  `group` an aggregate query's keys, aggregates and `HAVING`, and `distinct` the
  collations a `SELECT DISTINCT` compares its columns by.
  `ids` is `Any` with no `ORDER BY` or `LIMIT` (an `ORDER BY` whose keys all fold to
  constants counts as none), `Sorted` under a sort and for a `LIMIT` alone, and `InIndexOrder` or `InReverseOrder` where the index holds the order. A read
  made when it opens is `Made { index, values, ids }`, `values` the conjuncts its ranges
  are made from. Several indexes are `Merged(Merged { parts, all })`, each part a `Part {
  index, ranges }` and `all` true for an `AND`; a read past a first column is
  `Skipped(Skipped { index, ranges, budget })`; the columns read and a read alone are not
  in the form. The form is for looking at, not part of the API. The same plan's text,
  which `EXPLAIN` gives, writes the read with names: `search users`, `index users_pkey:
  id = 5` ("`EXPLAIN`", below).
- **In a join**, the first table of the loops reads through an index as one table does,
  its ids sorted. A later table's conjunct may compare its column with **a bare column
  of a table read before it**, an outer column, where a constant stands in the table
  above, in every form: `b.k = a.k`, `b.k < a.k`, `b.k BETWEEN a.k AND 5`, `b.k IN (a.k,
  3)`, either way round, and `b.s LIKE a.p`, its pattern's stem. The index is picked by the
  same rule over the table's own conjuncts and the joining ones together, and its ranges
  are made from each outer row by the same cuts, so an INTEGER column joined to a REAL
  `1.5` finds nothing by `=`. **A NULL outer value reads nothing**, and an `IN`'s NULL is
  dropped. An expression over outer columns (`b.k = a.k + 1`) and a correlated scalar
  subquery are values too, known from the outer row ("Joins", which says what one that
  fails does). The 64 counts an outer column's values before equal ones are dropped.
  A lookup's ids are sorted, and the table's length is read once a statement. A written
  `COLLATE` other than the looked-up column's own uses no index, as above.
- **The same rows by any read, in a join**: for one order of the loops, every plan
  gives the rows that order gives with every table scanned and held, in the same order,
  wherever that runs; between two orders, the same rows, each as many times. Where a
  plan's reads evaluate fewer rows they can give rows where another order fails
  (section 5.6).
- **A known limit**: a handle that has a collation's name but not the prefix function
  an index on it was built with (`tables::Collations::with` in place of `with_prefix`)
  picks the index, and the query fails with `tables::Error::NoCollation`, as `Db`,
  where a scan would run; and so, picked for the order alone, does `ORDER BY k LIMIT
  10` with no `WHERE`, where a sort would run, and so does an `OR` whose arms it takes,
  read through several indexes, its parts counted when the plan is made. Such a handle cannot insert into the
  table either.

Keyset paging by a row bound, each page from the last row of the one before:

```rust
let mut tx = db.begin()?;
let run = |tx: &mut tables::Tx, text: &str, params: &Params| {
    sql::execute(tx, &sql::prepare(text)?, params)
};
run(&mut tx, "CREATE TABLE events (id INTEGER PRIMARY KEY, placed INTEGER, what TEXT)", &params)?;
run(&mut tx, "CREATE INDEX events_placed ON events (placed, id)", &params)?;
let rows = "(1, 30, 'a'), (2, 10, 'b'), (3, 20, 'c'), (4, 10, 'd'), (5, 20, 'e')";
run(&mut tx, &format!("INSERT INTO events VALUES {rows}"), &params)?;
let page = "SELECT placed, id FROM events WHERE (placed, id) > (?, ?) ORDER BY placed, id LIMIT 2";
let after = |placed: i64, id: i64| Params::positional([Value::Integer(placed), Value::Integer(id)]);
let row = |placed, id| vec![Value::Integer(placed), Value::Integer(id)];
assert_eq!(run(&mut tx, page, &after(0, 0))?.rows(), [row(10, 2), row(10, 4)]);
assert_eq!(run(&mut tx, page, &after(10, 4))?.rows(), [row(20, 3), row(20, 5)]);
assert_eq!(run(&mut tx, page, &after(20, 5))?.rows(), [row(30, 1)]);
// One range from the key, excluded, read in the index's order, nothing left to filter.
let plan = format!("{:?}", sql::create_plan(&tx, &sql::prepare(page)?, &after(10, 4))?);
assert!(plan.contains("from: Excluded([Integer(10), Integer(4)])"));
assert!(plan.contains("ids: InIndexOrder") && plan.contains("filter: None"));
drop(tx);
```

The conditions rewritten before the reads are chosen, as `EXPLAIN` shows them:

```rust
let mut tx = db.begin()?;
let run = |tx: &mut tables::Tx, text: &str| sql::execute(tx, &sql::prepare(text)?, &params);
run(&mut tx, "CREATE TABLE staff (id INTEGER PRIMARY KEY, age INTEGER, boss INTEGER)")?;
run(&mut tx, "CREATE INDEX staff_boss ON staff (boss)")?;
run(&mut tx, "INSERT INTO staff VALUES (1, 30, 2), (2, 40, 2), (3, 30, 1), (4, 50, NULL)")?;
let explain = |tx: &mut tables::Tx, query: &str| -> Result<Vec<String>, sql::Error> {
    let result = run(tx, &format!("EXPLAIN {query}"))?;
    Ok((result.rows().iter())
        .map(|row| match &row[0] {
            Value::Text(line) => line.clone(),
            other => panic!("{other:?}"),
        })
        .collect())
};
// An `OR` of points of one column is read as its `IN`, the key's entries alone.
let query = "SELECT id FROM staff WHERE id = 1 OR id IN (2, 3)";
let lines = [
    "search staff",
    "  index staff_pkey: id = 1 OR id = 2 OR id = 3",
    "  rows: id from the index",
    "output: id INTEGER = id",
];
assert_eq!(explain(&mut tx, query)?, lines);
// `id = 2`, inferred through `id = boss`, reads the key; what was written stays.
let query = "SELECT id FROM staff WHERE id = boss AND boss = 2";
let lines = [
    "search staff",
    "  index staff_pkey: id = 2",
    "  columns: id, boss",
    "  filter: id = boss AND boss = 2",
    "output: id INTEGER = id",
];
assert_eq!(explain(&mut tx, query)?, lines);
assert_eq!(run(&mut tx, query)?.rows(), [[Value::Integer(2)]]);
// Two points of one column that meet in none read nothing.
let lines = explain(&mut tx, "SELECT id FROM staff WHERE id = 1 AND id = 2")?;
assert_eq!(lines[1], "  index staff_pkey: nothing");
// A `HAVING` on a key is a condition of the `WHERE`.
let query = "SELECT boss, count(*) FROM staff GROUP BY boss HAVING boss = 2";
let lines = [
    "group by boss",
    "  aggregates: count(*)",
    "  search staff",
    "    index staff_boss: boss = 2",
    "    ids: sorted",
    "    rows: boss from the index",
    "output: boss INTEGER = boss, \"count(*)\" INTEGER = count(*)",
];
assert_eq!(explain(&mut tx, query)?, lines);
assert_eq!(run(&mut tx, query)?.rows(), [[Value::Integer(2), Value::Integer(2)]]);
drop(tx);
```

The new reads (`docs/sql-new-reads-plan.md`), as `EXPLAIN` shows them on a few rows:

```rust
let mut tx = db.begin()?;
let run = |tx: &mut tables::Tx, text: &str| sql::execute(tx, &sql::prepare(text)?, &params);
let explain = |tx: &mut tables::Tx, query: &str| -> Result<Vec<String>, sql::Error> {
    let result = run(tx, &format!("EXPLAIN {query}"))?;
    Ok((result.rows().iter())
        .map(|row| match &row[0] {
            Value::Text(line) => line.clone(),
            other => panic!("{other:?}"),
        })
        .collect())
};
run(&mut tx, "CREATE TABLE items (id INTEGER PRIMARY KEY, kind INTEGER, size INTEGER, note TEXT)")?;
run(&mut tx, "CREATE INDEX items_kind ON items (kind, size)")?;
run(&mut tx, "CREATE INDEX items_note ON items (note)")?;
run(&mut tx, "INSERT INTO items VALUES (1, 1, 10, 'a'), (2, 2, 20, 'b'), (3, 1, 30, 'c'), (4, 3, 10, NULL)")?;
run(&mut tx, "CREATE TABLE tags (item INTEGER, tag TEXT)")?;
run(&mut tx, "INSERT INTO tags VALUES (1, 'red'), (3, 'blue'), (3, 'big')")?;
// `count(*)` from an index's length, `min` and `max` from its ends: no row read.
let query = "SELECT count(*), min(kind), max(kind) FROM items";
let lines = [
    "group",
    "  aggregates: count(*), min(kind), max(kind)",
    "  count(*) from: the length of index items_pkey",
    "  min(kind) from: the first of index items_kind: all",
    "  max(kind) from: the last of index items_kind: all",
    "output: \"count(*)\" INTEGER = count(*), \"min(kind)\" INTEGER = min(kind), \
     \"max(kind)\" INTEGER = max(kind)",
];
assert_eq!(explain(&mut tx, query)?, lines);
let row = [Value::Integer(4), Value::Integer(1), Value::Integer(3)];
assert_eq!(run(&mut tx, query)?.rows(), [row]);
// An `OR` read through two indexes, their ids joined; the `OR` stays in the filter.
let query = "SELECT id FROM items WHERE kind = 2 OR note = 'c'";
let lines = [
    "search items",
    "  any of:",
    "    index items_kind: kind = 2",
    "    index items_note: note = 'c'",
    "  ids: sorted",
    "  columns: id, kind, note",
    "  filter: kind = 2 OR note COLLATE binary = 'c'",
    "output: id INTEGER = id",
];
assert_eq!(explain(&mut tx, query)?, lines);
assert_eq!(run(&mut tx, query)?.rows(), [[Value::Integer(2)], [Value::Integer(3)]]);
// An index read alone, in its order: no row read, and no sort with no `LIMIT`.
let query = "SELECT kind FROM items WHERE kind > 1 ORDER BY kind";
let lines = [
    "search items",
    "  index items_kind: kind > 1",
    "  ids: index order",
    "  rows: kind from the index",
    "output: kind INTEGER = kind",
];
assert_eq!(explain(&mut tx, query)?, lines);
// A table with no index on its joined column, held and keyed, by an expression too.
let query = "SELECT i.id, t.tag FROM items i CROSS JOIN tags t WHERE t.item = i.size / 10";
let lines = [
    "join",
    "  scan items AS i",
    "    columns: id, size",
    "  hold tags AS t",
    "    keyed by: t.item = i.size / 10",
    "    joining: t.item = i.size / 10",
    "output: id INTEGER = i.id, tag TEXT = t.tag",
];
assert_eq!(explain(&mut tx, query)?, lines);
assert_eq!(run(&mut tx, query)?.len(), 4);
drop(tx);
```

**`INSERT INTO table [(column, ...)] VALUES (expression, ...), ...`** and **`INSERT
INTO table [(column, ...)] query`**

| Part | What it does |
| --- | --- |
| `table` | A table of the partition, by the rule of names. `system.` is `Invalid`, another qualifier `NoSchema`. |
| No column list | A value for each column of the table, in order. |
| `(column, ...)` | The columns the values go to, in the order listed; each found by the rule of names (`NoColumn`), none twice (`DuplicateColumn`). A column the list leaves out is NULL. |
| `VALUES (..), (..)` | One row each, with a value for each column of the list (or of the table): else `Invalid`, at the row. An expression of `VALUES` names no column; a subquery in it is uncorrelated. |
| `query` | A query as section 4's `SELECT` (a join, `DISTINCT`, a `WHERE`, a `GROUP BY` and a `HAVING`, an `ORDER BY` and a `LIMIT`, subqueries); its result columns go to the columns by position, never by name, and there must be one for each column (else `Invalid`, at the table's name). It can read the table itself, or a system table. |

- **A column the list leaves out is NULL**, and one that is NOT NULL is refused when
  the plan is made (`Invalid`, at the list), whatever the rows. There is no default. A
  column added with a `DEFAULT` (`ALTER TABLE ... ADD`, or a fill value given to
  `tables::Tx::add_column`) is NULL in a row inserted after: the `DEFAULT` is the fill,
  what rows written before the column read as, not a default.
- **Each value is of its column's type** (section 5.1), checked when the plan is made:
  a value of `VALUES` at its expression, a result column of a query at its select
  item, or at the table's name for a column of `*`.
- **A NULL for a NOT NULL column** is `tables`' refusal, `Db`, `NotNull`, when the
  statement runs, before any row is written. It names the column, not the row.
- **The rows are inserted in order**, each given the next row id: from the handle's
  cache for a table of the transaction's base, which a lease fills (one lease commit a
  statement at most, of 256 ids or as many as the statement lacks, unless another
  transaction of the same handle takes ids from the cache meanwhile); from the table's
  own counter for a table the transaction created ([`tables.md`](tables.md), section
  7). A row id is never shown in SQL. A source query's rows are inserted in the order it
  gives them, so with an `ORDER BY` their ids rise with its keys; nothing promises a
  later read that order but a `LIMIT` with no `ORDER BY`.
- **The source query is read whole before the first row is inserted**, so `INSERT
  INTO t SELECT a + 10 FROM t` inserts one row for each row that was there.
- **What it costs**: for each row, what `tables::Tx::insert` costs, a search of each
  index for its place; for a source query, what the query costs. Every row is held in
  memory until the statement ends.

**`UPDATE table SET assignment, ... [WHERE expression] [[ORDER BY key, ...] LIMIT count
[OFFSET offset]]`**, an assignment being `column = expression` or `(column, ...) =
value`

| Part | What it does |
| --- | --- |
| `table` | As for `INSERT`. It takes no alias, and goes by its stored name: `t.a` is allowed in an expression. |
| `column = expression` | The column, by the rule of names, none twice in the statement, a list's included (`DuplicateColumn`, at the second; SQLite takes the last); the value, bound against the table's columns and of the column's type. A row value there is `Invalid`, `a row value where one value stands`. |
| `(column, ...) = (expression, ...)` | Each column the value in its place: `SET (a, b) = (1, 2)` is `SET a = 1, b = 2`, each value of its column's type (else `Type`, at the value). A row of another length is `Invalid`, `columns assigned a row value of a different length`, at the row, and one value (`SET (a, b) = 1`) `several columns assigned one value`, at the value. `(a) = 1` is `a = 1`. |
| `(column, ...) = (SELECT ...)` | A row subquery ("Subqueries"): each column the value of the subquery's column in its place, of its type (else `Type`, at the subquery); NULLs for no row, and `Evaluation` for a second. Of as many columns, else `Invalid`, `columns assigned a subquery of a different number of columns`, at the subquery. Correlated, it is run once for each row written, however many columns it gives; uncorrelated, once a statement. |
| `WHERE expression` | As a query's: the rows it makes TRUE are written, read through an index where the same `WHERE` in a query reads through one. With no `WHERE`, every row. |
| `ORDER BY`, `LIMIT`, `OFFSET` | As a query's: the rows written are the window of the rows the `WHERE` keeps, sorted by the keys, or with no `ORDER BY` the rows of lowest row id. An `ORDER BY` needs a `LIMIT` (the parser's rule). A sort key names the table's columns: there is no alias. |

- **Every assignment sees the row as read**: `SET a = b, b = a` swaps the two, and so
  does `SET (a, b) = (b, a)`.
- **A subquery in an assignment, the `WHERE` or a sort key** sees the table's columns as
  a query's would its source's, and the table as the statement found it: every row is
  read and every subquery run, for the last time, before the first row is written. So
  `UPDATE t SET x = (SELECT max(x) FROM t) + 1` gives every row the same value, and
  `UPDATE a SET x = (SELECT sum(o.x) FROM a o WHERE o.id <> a.id)` sums the others as
  they were, where SQLite sums the rows it has already written. The `WHERE` reads
  through an index as a query's does, a read made when it opens included (`DELETE FROM
  t WHERE id IN (SELECT ...)`). A subquery that fails, at any row, changes nothing.
- **The read is over before the first edit**, so an `UPDATE` never reads a row it
  wrote: `SET a = a + 1 WHERE a > 0`, read through an index on `a`, moves each row
  once.
- **A unique key is checked as the statement leaves the table**, not row by row: `SET
  id = id + 1` runs, whatever order the rows are read in, and so does a swap of two
  rows' keys. A new key that a row the statement leaves alone holds is `Duplicate`,
  naming that row; one that two of its rows would take, `DuplicateRows`.
- **Every row the `WHERE` keeps is written and counted**, whether or not its values
  differ: its version goes up once a transaction, and it is in the commit's log, so
  `UPDATE t SET a = a WHERE id = 1` holds the row against other commits, which a read
  does not do (section 8).
- **A large value the statement does not assign** is not written again, and is read
  only where an expression of the statement names its column.
- **What it costs**: the read, as a query's through an index or by a scan, every
  large value of a column it names of each row read; then for each row written what `tables::Tx::update`
  costs. Each row's id and new values are held in memory until the statement ends.

**`DELETE FROM table [WHERE expression] [[ORDER BY key, ...] LIMIT count [OFFSET
offset]]`**: deletes the rows the `WHERE` makes TRUE, or the window of them, read as an
`UPDATE` reads them; with no `WHERE`, every row, each read (no value of it, where
nothing names a column) and then deleted, one by one. The table, its schema and its indexes stay: it is not `DROP
TABLE`.

- **A write's tail** takes the rows a query with it would, and `rows_changed` counts
  the window's rows. `DELETE FROM t WHERE old LIMIT 1000` deletes the same thousand
  rows whichever index its `WHERE` picks, the thousand of lowest row id. Of rows that
  tie at the window's edge, which are written is not promised (`UPDATE t SET ... ORDER
  BY k LIMIT 5` with ties at the fifth row): name a unique column last. The read, the
  sort and the window are over before the first edit, and a sort key that fails
  changes nothing. `LIMIT 0` writes nothing, but is still refused `BuildWithRows`
  where a write of no rows is.
- **The order of refusals** of a write: a source query's parts; the forms of every
  expression, in the order written, its `ORDER BY` and `LIMIT` last (a position among
  them); all before any name is looked up. Then the table; then the column list of an
  `INSERT`, or the assignments of an `UPDATE` from left to right, each column and then
  its value; then each row of `VALUES`, its width and then each value; then the
  `WHERE`; then each sort key, the `LIMIT` and the `OFFSET`; and last a value no
  parameter used. A subquery is checked whole where the walk meets it, and planned whole
  where its value is bound. Parameters are numbered in the order of the text.
- **A transaction that built an index on a table of its base writes no rows of it**,
  and one that wrote rows of it builds no index (`Db`, `BuildWithRows`), as with the
  Rust API. The write is refused when it runs, whatever its `WHERE` keeps: `DELETE
  FROM t WHERE FALSE` too. An `UPDATE` or `DELETE` that kept no row wrote none, and an
  index can be built after it.
- **The plan's `Debug` form** shows a write's read as a query's:

```text
Delete { table: Table("users"), access: Index { index: "users_pkey", ranges: [Range {
from: Included([Integer(5)]), to: Included([Integer(5)]) }], ids: Any }, filter: None,
order: [], window: None }
```

```rust
let mut tx = db.begin()?;
let run = |tx: &mut tables::Tx, text: &str| sql::execute(tx, &sql::prepare(text)?, &params);
assert_eq!(run(&mut tx, "INSERT INTO users VALUES (3, 'Cy'), (4, 'Dee')")?.rows_changed(), 2);
assert_eq!(run(&mut tx, "UPDATE users SET id = id + 1 WHERE id >= 3")?.rows_changed(), 2);
assert_eq!(run(&mut tx, "DELETE FROM users WHERE name = 'CY'")?.rows_changed(), 1);
match run(&mut tx, "INSERT INTO users VALUES (6, 'Eve'), (7, 'ann')") {
    Err(Error::Db(err)) => assert!(matches!(
        tables::Error::of(&err),
        Some(tables::Error::Duplicate { index, row: 1 }) if index == "users_name_key"
    )),
    other => panic!("{other:?}"),
}
let ids = run(&mut tx, "SELECT id FROM users")?;
assert_eq!(ids.rows(), [[Value::Integer(1)], [Value::Integer(2)], [Value::Integer(5)]]);
drop(tx); // Rolled back: the snippets below see rows 1 and 2 alone.
```

The refused `INSERT` wrote neither of its rows, and the transaction went on.

**Making keys.** A row's id is not seen in SQL, and nothing in the dialect makes a key:
there is no column that numbers itself, no `RETURNING` and no function that makes one. The
application makes each key and passes it, normally as a parameter, into a column it
declared `PRIMARY KEY` or `UNIQUE`:

- **A key made apart from the database**, a random INTEGER of 63 bits or a UUID as
  TEXT or BLOB, is the one to use: two transactions that insert at the same time both
  merge ([`tables.md`](tables.md), section 8). If two ever make the same key, the
  second is refused at its `INSERT` if it sees the first, or at its commit as a
  constraint violation if it does not.
- **A counter kept in a row** works: `UPDATE counters SET next = next + 1 WHERE name =
  'orders'`, then `SELECT next FROM counters WHERE name = 'orders'`, in the transaction
  that inserts. It gives dense numbers at the price of one writer at a time: every
  transaction that takes a number writes the same row, and of two at the same time the
  second is a serialization failure, to run again.
- **Not `max(id) + 1`**: `INSERT INTO t SELECT max(id) + 1, ... FROM t` runs, but a
  read is not guarded at the commit, so two transactions from one head read the same
  maximum, and the second is a constraint violation, which is not worth another
  attempt; with no unique key on the column, both go in.

**`CREATE TABLE [IF NOT EXISTS] name (column, ... [, constraint, ...])`**

| Syntax | What it makes |
| --- | --- |
| `name INTEGER`, `REAL`, `TEXT`, `BLOB`, `BOOLEAN` | A nullable column of the type. |
| `NOT NULL` | A column that refuses NULL. |
| `COLLATE name` | A TEXT column's collation, found among the handle's (`nocase` finds `nocase`). `binary` unless one is given. |
| `PRIMARY KEY`, on a column or `PRIMARY KEY (a, b)` | The table's primary key: a unique index marked a constraint's, its columns NOT NULL. At most one. |
| `UNIQUE`, on a column or `UNIQUE (a, b)` | A unique key: a unique index marked a constraint's. |
| `CONSTRAINT name` before a key | The index's name. `IndexExists` if any index of the database has it. |
| `CONSTRAINT name` before `NOT NULL` or `COLLATE` | Accepted; the name is not kept. |
| A key's column with `COLLATE` | Accepted if it names the column's own collation (`binary` for a column with none). |
| `IF NOT EXISTS` | Nothing, if a table of the name is there. |

Refused: `CHECK`, `DEFAULT`, `REFERENCES`, `FOREIGN KEY`, `DESC` on a key's column, a
key column's `COLLATE` that is not the column's own. A key with no name gets one:
`<table>_pkey` for a primary key, `<table>_<columns>_key` for a unique key (the
columns joined by `_`), and `_2`, `_3` and on added past a name the database or the
statement has. A name invented over 255 bytes is refused: name the key with
`CONSTRAINT`. An index's slots take the model's default form: a prefix when the first
column is INTEGER, REAL or BOOLEAN, none on TEXT or BLOB.

**`DROP TABLE [IF EXISTS] name`**: drops the table, its rows and its indexes. `IF
EXISTS` on a missing table does nothing.

**`CREATE [UNIQUE] INDEX [IF NOT EXISTS] name ON table (column, ...)`**: builds an index
(`tables::Tx::create_index`), unique with `UNIQUE` but not a constraint's. `IF NOT
EXISTS` does nothing if any index of the database has the name. Refused: `WHERE`,
`DESC`, a `COLLATE` other than the column's. The build reads every row of the table on
the client, and is refused, as `Error::Db`, for a unique key the rows break and in a
transaction that wrote rows of the table (`BuildWithRows`).

**`DROP INDEX [IF EXISTS] name`**: drops the index, found by its name alone: an index's
name is unique in the database. **The index of a primary key, or of a `UNIQUE` of
`CREATE TABLE`, is refused** (`Invalid`), with `IF EXISTS` too: nothing drops a
constraint, short of dropping its table. One that `CREATE UNIQUE INDEX` made is
dropped like any other. The Rust API drops them all.

**`ALTER TABLE name ADD [COLUMN] column`** and **`ALTER TABLE name DROP [COLUMN] column`**
(`docs/sql-alter-table-plan.md`): one call each on `tables`, `add_column` and
`drop_column` ([`tables.md`](tables.md), section 6). The table is found as `CREATE INDEX`
finds its own, by the rule of names (`NoTable`); `system.` is `Invalid`, another
qualifier `NoSchema`. One action a statement.

| Syntax | What it does |
| --- | --- |
| `ADD [COLUMN] name TYPE`, with `NOT NULL` and `COLLATE name` | Adds the column, last, as `CREATE TABLE` takes a column. A name a live column has, without regard to ASCII case, is `DuplicateColumn` (`ADD A` beside `a`). |
| `DEFAULT value`, after the type | The column's **fill value**: what every row written before it reads. A literal, `-` and a number, or an expression of constants and functions in parentheses (`DEFAULT (1 + 2)`, `DEFAULT (upper('a'))`), settled when the plan is made, as a `LIMIT` is. Of the column's type or an untyped NULL (`Type`, at the expression), a TEXT or a BLOB of at most 255 bytes (`Invalid`). None, or a NULL, and the rows before it read NULL. |
| `DROP [COLUMN] name` | Drops the live column the name finds by the rule (`NoColumn`). |

- **A `DEFAULT` is the fill, not a default.** An `INSERT` that leaves the column out gives
  NULL, as for any column, and is refused for a NOT NULL one (`Invalid`, at the list); an
  `INSERT` with no column list takes a value for it. A row written again (an `UPDATE`)
  holds the fill as its own value. SQLite's `DEFAULT` is also what an `INSERT` that leaves
  the column out takes: here it is not.
- **A NOT NULL column needs a fill that is not NULL**, on an empty table too (`Invalid`,
  `a NOT NULL column added with no DEFAULT, or a NULL one`, at the column's name, once
  every constraint is read): a row another transaction inserts meanwhile merges, and
  reads the fill.
- **What a `DEFAULT` refuses**: a column, bare or qualified (`NoColumn`, `NoTable`); a
  subquery of any form (`Unsupported`, `a subquery in DEFAULT`); a parameter
  (`Unsupported`, `a parameter in DEFAULT`, whether or not a value is given); an
  aggregate (`Invalid`); a second `DEFAULT` on the column (`Invalid`, before its
  expression is read). One that fails is its own error: `DEFAULT (1 / 0)` is
  `Evaluation`. Its type is checked before its value: `DEFAULT (1 / 0)` on a TEXT column
  is `Type`.
- **Refused on `ADD`**: `PRIMARY KEY` and `UNIQUE` (`Unsupported`, `a PRIMARY KEY or
  UNIQUE column added to a table`: add the column, then `CREATE UNIQUE INDEX`), and
  `CHECK` and `REFERENCES`, as in `CREATE TABLE`; each at the constraint.
- **Refused on `DROP`** (`Invalid`, at the column's name): a column the index of a
  primary key or of a `UNIQUE` of `CREATE TABLE` names, `a column of a PRIMARY KEY or
  UNIQUE constraint is dropped only with its table`, whatever other index names it too;
  a column another index names, `a column an index names: drop the index first`; and
  the table's last column, `the last column of a table`.
- **It reads and writes no row.** `ADD` writes the schema, and each row written before
  it reads the fill. `DROP` writes the schema; the column's values, and its large
  values, stay in each row until the row is next written. A dropped column keeps its
  slot: a table takes 4,024 columns over its life, dropped ones counted, and the next is
  `Db` (`BadDefinition`), as is a smallest row that no longer fits. Its name is free:
  a column added with it later reads its own fill, not the dropped values.
- **It gives no rows**, as a schema statement does: `rows_changed()` is 0. It runs in
  the statement's transaction, committed or dropped with the rest. A statement after it
  in the transaction plans against the new schema: `SELECT *` gives an added column last
  and a dropped one not at all, and a row inserted before an `ADD` in the same
  transaction reads the fill, as a row of the base does.
- **It conflicts as every change of schema does** (section 8): with every other change
  of schema committed since the transaction began, on any table, a serialization
  failure of the catalog; and a transaction that wrote rows of a table altered since it
  began is a serialization failure of that table. Rows of the table another transaction
  wrote meanwhile merge beside it, and read the fill.
- **`RENAME TO` and `RENAME [COLUMN]`** parse and are `Unsupported`, `ALTER TABLE ...
  RENAME`, with no span, before any name is looked up: `tables` has no call behind them.
- **The order of refusals**: the table (its qualifier, then its name); then for `ADD`
  the column's name, its constraints in the order written (a `DEFAULT` settled where it
  stands: its forms, its names, its type, its value, its length), then a NOT NULL column
  with no fill; for `DROP` the column, an index that names it, the last column. A value
  no parameter uses comes last.

```rust
let mut tx = db.begin()?;
let run = |tx: &mut tables::Tx, text: &str| sql::execute(tx, &sql::prepare(text)?, &params);
run(&mut tx, "ALTER TABLE users ADD COLUMN plan TEXT NOT NULL DEFAULT 'free'")?;
run(&mut tx, "INSERT INTO users (id, name, plan) VALUES (3, 'Cy', 'paid')")?;
let rows = run(&mut tx, "SELECT id, plan FROM users ORDER BY id")?;
assert_eq!(
    rows.rows(),
    [
        [Value::Integer(1), Value::text("free")],
        [Value::Integer(2), Value::text("free")],
        [Value::Integer(3), Value::text("paid")],
    ]
);
// The fill is not a default: an INSERT still gives the column its value.
assert!(run(&mut tx, "INSERT INTO users (id, name) VALUES (4, 'Di')").is_err());
run(&mut tx, "ALTER TABLE users DROP COLUMN plan")?;
tx.commit()?;
```

**`ANALYZE [table]`** (`docs/sql-statistics-plan.md`): reads every row of the table, or
with no name of every table of the partition in the order of their names, and keeps its
**statistics** (`tables::Tx::analyze`, [`tables.md`](tables.md) section 5): its rows, and
for each index how many values its first column has, its first two together, and so on,
by the index's order (two names one value under `nocase`, a NULL equal to a NULL).
`system.statistics` shows them (section 7), and the planner reads them when it makes a
plan ("Reading through an index", and the part on joins).

- **It gives no rows**, as a schema statement does, and changes no row: `rows_changed()`
  is 0. It writes one record a table, in the statement's transaction, committed or
  dropped with the rest: a transaction dropped leaves nothing.
- **What it reads**: every row of the table, holding each row's values in the columns an
  index names in memory, large values among them, for the length of the statement.
- **Statistics age.** No insert, update or delete keeps them; they are as the last
  `ANALYZE` of the table left them until the next. An index made since has none, and a
  dropped one's are gone; `DROP TABLE` takes them with the table. Run `ANALYZE` again
  when a table has changed much.
- **Its refusals**: a table not there is `Name` (`NoTable`), found by the rule of names; a
  system table is `Invalid`, `ANALYZE of a system table`, its span the qualified name; any
  parameter is a value no parameter uses. `ANALYZE` is the word only as a statement's
  first word (`analyze` is a name anywhere else), and nothing follows the name.
  **`EXPLAIN ANALYZE` does not parse**, whatever follows it: `EXPLAIN ANALYZE` is kept
  for a statement run with what each step read, which is not built.

```rust
let mut tx = db.begin()?;
sql::execute(&mut tx, &sql::prepare("ANALYZE users")?, &params)?;
let statistics = sql::execute(
    &mut tx,
    &sql::prepare("SELECT index_name, column_count, value_count FROM system.statistics")?,
    &params,
)?;
tx.commit()?;
```

**`EXPLAIN statement`**: the plan of any statement the layer runs, as text
(`docs/sql-explain-plan.md`). `EXPLAIN` is the word only as a statement's first word, so
`explain` is a name anywhere else; it is taken once (`EXPLAIN EXPLAIN ...` does not parse)
and SQLite's `EXPLAIN QUERY PLAN` is a parse error, and so is `EXPLAIN ANALYZE`, whatever
follows it ("`ANALYZE`", above).

- **It runs nothing.** The statement is planned as `execute` would plan it, which reads
  the schemas and the tables' lengths `create_plan` reads (section 3), and under `EXPLAIN
  ESTIMATE` the length of every table besides; no row is read, no subquery is run,
  and a write or a schema statement changes nothing: `rows_changed()` is 0. So what only
  a run finds is not found: `EXPLAIN SELECT 1 / 0 FROM t` gives a plan, and so does an
  `INSERT` that would break a unique key.
- **The result** is one column, `plan`, of type TEXT, a row a line, in order: the lines
  `sql::create_plan(&tx, &prepared, &params)?.to_string()` gives for the statement,
  joined by line feeds.
- **It refuses what its statement refuses**, with the same error, its span in the whole
  text, the word included: a name, a type, a part the layer does not run (`EXPLAIN
  COMMIT` is `Unsupported` as `COMMIT` is). It takes the statement's parameters, which
  are planned in: a missing value or one no parameter uses is `Parameter`, and the text
  shows each value, not `?`.
- **The text is for reading, and is not promised**: it changes as the planner does.
  What is promised is the column and that each row is a line.

A line is its indentation, two spaces a level, and what it says. An operation's input is
indented under it, so a query reads from the last thing done to the first, the reads
innermost; a line with a colon after its first word or words is a detail of the line
above it.

| Line | What it says |
| --- | --- |
| `limit <count> [offset <offset>]` | The window, settled |
| `sort <key>, ...` | Each sort key; `COLLATE <c>` for a TEXT one, ` DESC` if descending. A key that folds to a constant is not there |
| `distinct`, `distinct by <column> COLLATE <c>, ...` | `SELECT DISTINCT`, and the collation each TEXT result column is compared by |
| `having <expression>` | Over the group row, above the `group` it applies to; its conjuncts in the order they are evaluated (section 5.6) |
| `group`, `group by <key>, ...` | One group, or the keys; under it `aggregates: <call>, ...` and, where a group shows the row of its one `min` or `max`, `shows: the row of <call>`; `, last first` after the keys where the groups are given last to first (an `ORDER BY` of every key, all descending); `, by hops of index <name>` after them where the groups are read by hops along that index ("Aggregate queries"), and then under it `gives up after: <n> groups, then: its rows` where it has a budget, the read it gives up onto under the aggregates |
| `<call> from: <where>` | Under `group`, an aggregate answered from an index, a line each, in place of the read ("Aggregate queries"): `the length of index <name>`, `index <name>: <ranges>` (a count of the ranges), `the first of index <name>: <range>` or `the last of ...` (an end); under an end with a filter left, `gives up after: <n> rows, then: the rows read and grouped`, and the `filter:` after the lines |
| `scan <source>` | Every row, in row id order |
| `search <source>` | Through an index: under it `index <name>: <ranges>`, or `index <name>, made when the read opens: <conditions>` for ranges made from a captured value or a subquery's result; `any of:` (an `OR`) or `all of:` (an `AND`) and an `index` line a part under it, for several indexes; `index <name>, past <column>: <ranges>` for an index read past its first column ("Reading through an index") |
| `columns: <column>, ...`, `columns: none` | Under a read (a scan, a search, a held table, a lookup, a write's read) that leaves a column out: the columns it reads, after its index lines and before its filter |
| `rows: <column>, ... from the index`, `rows: none read` | In `columns:`' place, under a read through an index read alone: the columns its entries give, or none, and no row read |
| `ids: sorted`, `ids: index order`, `ids: reverse index order` | What a sort, a `LIMIT` or an order the index holds needs of the ids; no line where nothing does. Under a `lookup`, `ids: index order` (or `reverse index order`) where loops read in their keys' order look the table up in its index's order (`docs/sql-ordered-reads-plan.md`, section 7); a sorted lookup writes none |
| `filter: <expression>` | What the ranges leave of the `WHERE`, its conjuncts in the order they are evaluated (section 5.6): those that cannot fail first |
| `gives up after: <n> rows, then:` | Under a read in an index's order the planner weighed: it gives up past `n` rows read by id (or the budget of the table's length, if less), and then reads the read under this line, its `index` line, `ids: sorted` and its `filter:`, what that read's ranges leave of the `WHERE`, or `scan` and its `filter:` where it would read an index whole |
| `gives up after: <n> rows, then: its ranges, sorted` | Under a read made when it opens, in its index's order (`docs/sql-ordered-reads-plan.md`, section 9): it gives up past `n` rows read by id (or the budget of the table's length, if less) and reads the same ranges sorted |
| `gives up after: <n> values of <column>, then: a scan` | Under a read past an index's first column, after its filter: it gives up past `n` values of that column and scans the table, every conjunct in its filter |
| `gives up after: <n> rows of <table>, then:` | Under `join`, where its loops are read in their keys' order (`docs/sql-ordered-reads-plan.md`, sections 4 to 6): they give up past `n` rows read of their first table, `<table>`, and then read the loops under this line, the cheapest loops sorted, written as any join's steps; or `the same loops, sorted` |
| `in order: the first K of M keys` | Under the `sort` line, where a read in an index's order holds only the first `K` of the `M` sort keys (`docs/sql-ordered-reads-plan.md`, section 8): each run of rows equal in them is sorted by the rest |
| `join` | A join; under it its tables in the order of the loops, the outermost first |
| `hold <source>` | A later table read once and held; its `index` line if read through one, its `filter:`, `keyed by: <equalities>` where it is keyed (the equalities its key is made of, joined by `AND`, which `joining:` holds too), and `joining: <expression>`, the conjuncts that read an outer table too, in the order they are evaluated |
| `lookup <source>` | A later table looked up: `index <name>, for each outer row: <conditions>` (a value known from the outer row written as its expression), `batched` where its outer rows are read a batch at a time, `kept by: <values>` where its rows are kept by those outer values, `filter:`, `joining:` |
| `fill with NULLs` | The tables an outer join fills with NULLs, under it; `before: <expression>` and `after: <expression>`, nested as the groups are, each in the order it is evaluated |
| `union all`, `union, arms 1 to <n> given once by <column> COLLATE <c>, ...` | A compound; each arm under it as `arm <n>` and its block |
| `subquery <n>, run at most once`, `..., run for each row` | A subquery, under the line that first names it, its block under it; named again it is `(subquery <n>)` alone. A quantified comparison's subquery whose four things come from an index is `subquery <n>, its edges from: index <name>: <range>`, with no block. A subquery in `FROM` that stays is `subquery <n>, in FROM, run once and held` under its `scan`; one merged has no line of its own, its tables read as the query's own, by the subquery's alias where it was of one table (`search orders AS t`), else each by its own name, or `<alias>_<name>` where the query has a source of that name |
| `output: <name> <TYPE> = <expression>, ...` | The result columns, last, at the block's own indentation (`NULL` for a column of no type); a compound's gives names and types alone. None under `EXISTS` |
| `update <table>`, `set: ...`; `delete from <table>` | A write, then its read as a query's, its `limit` and `sort` above it |
| `insert into <table>`, `values: <n> rows`, `row: ...`; `columns: <column> = #<n>, ...` | The rows of `VALUES`, the first 8 shown; or, for a query, the result column each column takes, from 1, or `NULL`, and the query's block |
| `create table`, `column:`, `index:`; `create [unique] index`; `drop index <name> on <table>`; `drop table`; `nothing` | What a schema statement would make, every name the stored one; `nothing` where `IF [NOT] EXISTS` leaves nothing to do |
| `alter table <table>`, `add column: <column>`, `fill: <value>`; `drop column: <column>` | An `ALTER TABLE`: the column added as `create table`'s `column:` writes it, and its fill value, no `fill:` line where the rows before it read NULL; or the column dropped |

**Expressions are written as SQL, with names.** A column is its name for one table and
`<source>.<column>` in a join, the source by its alias, else its name; a source of a read
line is its stored name, `system.<name>` or `(subquery <n>)`, then ` AS <alias>`. A value a
subquery takes from a query around it is `outer(<what it is there>)`, so a name two levels
out is `outer(outer(a.id))`. A subquery is `(subquery <n>)`, a row subquery's column
`(subquery <n>).2`. A constant is the folded one (`WHERE a = 1 + 2` shows `a = 3`) and a
parameter its value. A comparison of TEXT shows the collation it was settled to, always:
after its left operand, on a `BETWEEN`'s or an `IN`'s operand where its bounds or elements
share one, after a `LIKE`'s pattern, and on `nullif`'s second argument. A TEXT past 64
characters or a BLOB past 64 bytes is cut and followed by `...`, a control character is
`\u{..}`, a REAL is written with a point or an exponent (`NaN`, `inf`). A name is bare if
it is an ASCII letter or `_` and then letters, digits and `_`, else in double quotes, a
control character in it `\u{..}` too, so that no line holds a line break; a reserved word
used as a name is written bare, so such a line does not parse. A select item's alias that
a subquery names is written as its expression, `outer(a + 1)`; inside it, an alias it
names in turn from further out is written whole the first time and `outer(...)` after, so
that the text grows with the statement. Parentheses
stand only where precedence needs them. A NULL folded from a typed expression
(`CAST(NULL AS REAL)`) is written `NULL`: its type is not shown. **The conditions are
shown as rewritten** ("Reading through an index"): an `OR` of points of one column as
its `IN`, an `OR`'s common factor beside what is left of it, a `HAVING` on a key in the
`WHERE`'s place, and an inferred condition where a read takes it, on an `index` line
or a lookup's (`index users_pkey: id = 2` for `WHERE id = boss AND boss = 2`); in a
join also in a table's `filter:` or `joining:`, where no read takes it and nothing
applied before implies it; never in a `before:` or an `after:`.

**A range** is written as conditions on the index's columns, a place in the index's order
and not a comparison: `c = 5` where both its ends hold one value, `c IS NULL` for the point
an `IS NULL` gives, `c >= 1 AND c < 9` for its bounds, `(a, b) > (1, 2)` for a key that
goes on past a column (keyset paging), and `c > NULL`, the rows after the NULLs, where a
range has no lower bound of its own. Several ranges are joined by `OR`; `nothing` is no
range and `all` the whole index. A made read writes a template of constants as its range
would be. A filter is what the ranges left; a `LIKE`, a row `BETWEEN`, a set, a row's
upper bound and a row bound whose key the index cuts (`(c, id) > (2, 3)` on an index of
`(a, c)` reads `c >= 2`) stay in it as well.

**What is decided when the statement runs is not in the text**, since the plan does not
hold it:

| Decided when it runs | By |
| --- | --- |
| The rows of an index's ranges read by id or by a walk of the table | The factor of the table's length, `WALK_FACTOR` (64) up to 300,000 rows ("Reading through an index") |
| An index read in its order that gives up and sorts | Its budget of rows read by id, the table's length over that factor, or the `gives up after` its plan writes where less, and then the read its `then:` names |
| A held table read again for each outer row | `HOLD_BYTES`, 64 MiB |
| A held table keyed, or tried whole | Its key's bytes, 8 a row, against what is left of the 64 MiB |
| A lookup's rows kept, and which outer rows take them | The values met, up to 1,024 sets of them, and the bytes left |
| The size of a batch of outer rows | 16 doubling to 4,096 while its ids stay under 16,384, and the bytes left |
| A value known from the outer row that fails, or a pattern with no stem: the columns before it read, or the table held and tried | The outer row's values |
| An entry read alone that holds NULL on INTEGER or REAL: its row read by id | The entry |
| A set read as ranges or the table scanned | The rule of the set ("Subqueries") |
| A quantified comparison's bound: a range, nothing, or every row | The subquery's values |
| Whether an uncorrelated subquery runs at all | Whether an expression reaches it |
| `LIMIT 0` reading nothing | The executor |

Nor are the planner's own numbers there, but under `EXPLAIN ESTIMATE`. A plan that holds
a join depends on the tables' lengths, and one of a table whose ranges are counted on
those counts (on its length too, which prices each read), so the same `EXPLAIN` can give
other lines once a table has grown or its rows changed.

**`EXPLAIN ESTIMATE statement`** (`docs/sql-estimate-plan.md`, section 8): the plan
`EXPLAIN` gives, every block of it estimated, with one more line, `estimate: ...`, the
last under each read (a `scan`, a `search`, a `lookup`, a `hold`), and under each `join`
and each compound. `ESTIMATE` is the word only right after `EXPLAIN`, so `estimate` is a
name anywhere else. The numbers are whole, rounded up, in rows walked (a row of a scan is
1); the text is not promised, as `EXPLAIN`'s is not.

| Line | What it says |
| --- | --- |
| `estimate: <r> rows read (<from>), <k> kept, cost <c>` | Under a read of one table, of a statement or a subquery, or the first table of a join: the rows its read gathers, where that number came from, the rows the block is estimated to give (after its filter, grouping, `DISTINCT` and `LIMIT`; a first table's, after its filter) and what one run costs |
| `estimate: for <o> outer rows, <r> rows read each (<from>), <k> kept, cost <c>` | A table looked up, or held past the budget and read again: the outer rows that reach it, the rows each read gathers, the rows it gives each outer row, and its cost in all |
| `estimate: for <o> outer rows, <r> rows held (<from>), <k> kept, cost <c>` | A table held: the rows its one read gathers; `rows held and keyed` where it is keyed |
| `estimate: for <o> outer rows, looked up for <v> values, <r> rows read each (<from>), <k> kept, cost <c>` | A lookup kept by its values: the values it looks up, the other outer rows taking the rows kept |
| `estimate: <n> rows, cost <c>` | Under a `join` and a compound: the rows the block gives and what one run costs |

`<from>` is `guessed`, a length or a share taken, `unique`, one row for each range of a
unique index with a point on every column, `counted`, the rows its ranges hold by a
count made when the plan was ("Reading through an index"; a read in an index's order
that stops early says `guessed`, its rows the window over the share kept, and one that
reads every row its ranges hold keeps their word), or `statistics`, the rows a value of
the columns its ranges hold to points, from the table's statistics (`ANALYZE`). What a read costs: a scan its table's length;
an index's ranges a search each (as "Reading through an index" prices it: 75 rows walked
at 100,000 rows), each entry they hold 0.1 (`SLOT`), and each row they gather a row by
id (64 up to 300,000 rows), the table's length at most, the rows by id left out where it is read
alone but for the share of its entries whose rows are read all the same; several
indexes each part's searches and entries, and their rows once; a held table its read
and 0.3 for each held row tried against each outer row, or, keyed, the key made once
(0.1 a comparison, `KEY`) and for each outer row a probe of it and 0.3 for each row it
finds; a lookup kept by its values a lookup a value and 0.5 (`KEPT`) for each outer row
it answers from the rows kept; an aggregate answered from an index a count's price, or
an end's search and its row by id; a grouping by hops 35 for each hop's search and the
rows a search compares (`HOP_SEARCH`), a count of a group 0.8 of that, and a row by id
where one is read. A
block under `EXISTS`, or with a `LIMIT` and no sort key, grouping or `DISTINCT`, costs
its read's share of the rows it needs (one, or the window's end); a correlated
subquery's run is paid for each row that reaches it, a compound's sort key's for each row
it sorts, and an uncorrelated one's once, wherever it stands, inside a correlated
subquery too (it runs once a statement). A subquery in `FROM`, run once a statement and
its rows held, is paid once, its run in the cost of the block that reads it, beside the
scan of the rows held; the share a block under `EXISTS` or a `LIMIT` needs cuts neither
it nor an uncorrelated subquery's run, made whole before the first row. No
number is more than 10^18 (`1000000000000000000`): past that one plan is as bad as
another, as in a join of a hundred tables of a thousand rows. On a table of a few rows the
guesses are at their worst: a column of six rows is taken to have one value.

```text
EXPLAIN ESTIMATE SELECT * FROM users u JOIN orders o ON o.user_id = u.id WHERE u.age = 30
    (100,000 users and 50,000 orders, by the tests' lengths, priced as by default)

join
  search users AS u
    index users_age: age = 30
    ids: sorted
    estimate: 10 rows read (guessed), 10 kept, cost 716
  lookup orders AS o
    index orders_user, for each outer row: user_id = u.id
    estimate: for 10 outer rows, 1 rows read each (guessed), 1 kept, cost 858
  estimate: 5 rows, cost 1574
output: ...
```

A join explained before and after an index is made:

```rust
let mut tx = db.begin()?;
let run = |tx: &mut tables::Tx, text: &str| sql::execute(tx, &sql::prepare(text)?, &params);
run(&mut tx, "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER, total REAL)")?;
run(&mut tx, "INSERT INTO orders VALUES (1, 1, 10.5), (2, 1, 200.0), (3, 2, 150.0)")?;
let query = "SELECT u.name, o.total FROM users u JOIN orders o ON u.id = o.user_id \
    WHERE o.user_id = 1 AND o.total > 100.0 ORDER BY o.total DESC";
let lines = |tx: &mut tables::Tx| -> Result<Vec<String>, sql::Error> {
    let result = run(tx, &format!("EXPLAIN {query}"))?;
    assert_eq!(result.columns(), ["plan"]);
    Ok((result.rows().iter())
        .map(|row| match &row[0] {
            Value::Text(line) => line.clone(),
            other => panic!("{other:?}"),
        })
        .collect())
};
assert_eq!(
    lines(&mut tx)?,
    [
        "sort o.total DESC",
        "  join",
        "    scan orders AS o",
        "      columns: user_id, total",
        "      filter: o.user_id = 1 AND o.total > 100.0",
        "    lookup users AS u",
        "      index users_pkey, for each outer row: id = o.user_id",
        "      columns: name",
        "output: name TEXT = u.name, total REAL = o.total",
    ]
);
run(&mut tx, "CREATE INDEX orders_user ON orders (user_id)")?;
assert_eq!(
    lines(&mut tx)?,
    [
        "sort o.total DESC",
        "  join",
        "    search orders AS o",
        "      index orders_user: user_id = 1",
        "      ids: sorted",
        "      columns: user_id, total",
        "      filter: o.total > 100.0",
        "    lookup users AS u",
        "      index users_pkey, for each outer row: id = o.user_id",
        "      columns: name",
        "output: name TEXT = u.name, total REAL = o.total",
    ]
);
// The same text from `create_plan`'s `Display` form; and nothing ran.
let plan = sql::create_plan(&tx, &sql::prepare(query)?, &params)?;
assert_eq!(plan.to_string(), lines(&mut tx)?.join("\n"));
assert_eq!(run(&mut tx, "SELECT count(*) FROM orders")?.rows(), [[Value::Integer(3)]]);
drop(tx);
```

**Every other statement** is `Unsupported` with no span: `ALTER TABLE ... RENAME` (of a
table or a column), `CREATE VIEW`, `DROP VIEW`, `COMMIT` and `ROLLBACK`. A value given to a
statement with no parameters is `Parameter`, `Unused`, after anything else is refused.

Each schema statement is checked whole before its name is: `IF NOT EXISTS` does
nothing exactly where the statement without it would be refused `TableExists` or
`IndexExists`, and a refused part is refused with it too.

## 5. Expressions

### 5.1 Types

Every expression has one of the five types of `tables`, INTEGER, REAL, TEXT, BLOB or
BOOLEAN, or is an **untyped NULL** (the literal `NULL`, or a parameter given
`Value::Null`), which is taken wherever a value of any type is. The type is settled
when the plan is made, and **nothing converts by itself**: `CAST` is the one
conversion, and an INTEGER against a REAL the one comparison of two types.

| Form | Operands | Gives |
| --- | --- | --- |
| `NULL` | | No type |
| `TRUE`, `FALSE` | | BOOLEAN |
| An integer, a REAL, a string, a blob (`x'0aff'`) | | INTEGER, REAL, TEXT, BLOB |
| A parameter | | Its value's type |
| A column | | The column's type |
| `=` `<>` `<` `<=` `>` `>=` | Two of one type, or an INTEGER and a REAL | BOOLEAN |
| `AND`, `OR`, `NOT` | BOOLEAN | BOOLEAN |
| `IS [NOT] NULL` | Any | BOOLEAN, never NULL |
| `IS [NOT] TRUE`, `IS [NOT] FALSE` | BOOLEAN | BOOLEAN, never NULL |
| `[NOT] BETWEEN low AND high` | As `<=` takes them, the operand with each bound | BOOLEAN |
| `[NOT] IN (list)` | As `=` takes them, the operand with each element | BOOLEAN |
| `(e1, e2, ...)`, a row value | Any, each; only where the next bullet says | No type |
| `+` `-` `*` `/` | INTEGER or REAL, each | INTEGER if both are, else REAL |
| Unary `-` | INTEGER or REAL | The same |
| `COLLATE name` | TEXT | TEXT |
| `CAST(.. AS type)` | Section 5.5's table | The type |
| `[NOT] LIKE pattern [ESCAPE escape]` | TEXT, each (section 5.8) | BOOLEAN |
| `name(arguments)` | Section 5.9's table | Section 5.9's table |
| `WHERE` | BOOLEAN | |

- **A row value**, `(e1, e2, ...)`, two expressions or more in parentheses (`(e)` is
  `e`), is not a value: it stands only as an operand of one of the six comparisons, of
  `BETWEEN`, of `IN` and of a quantified comparison, and as an element of the list of an
  `IN` whose operand is a row. The other side is a row of the same length (for a
  `BETWEEN` both bounds, for an `IN` every element), or, across a comparison, after `IN`
  and after `ANY` or `ALL`, a subquery of as many columns (section 4, "Subqueries"). What
  each form gives is section 5.2's, the pairs' types and collations section 5.3's. The
  refusals, `Invalid`, found by the tree alone before any name is looked up, in the order
  written:

  | What | At | For |
  | --- | --- | --- |
  | `a row value where one value stands` | The row | A row anywhere else: a select item, a sort key, a key of a `GROUP BY`, an argument, an operand of arithmetic, `NOT`, `IS`, `LIKE`, `COLLATE` (outside a comparison) or `CAST`, an element of a row, a value of `VALUES`, an assignment to one column, a `LIMIT`, and a row in a form whose operand is one value (`1 IN ((1, 2), 3)`) |
  | `a row value compared with one value` | The one value | The other side of a comparison, a bound of a `BETWEEN` or an element of an `IN` list that is not a row (nor, across a comparison, a subquery): `(a, b) = 1`, `(a, b) = (1)`, and a `COLLATE` of a row on either side, `(a, b) = (1, 2) COLLATE nocase` and `(a, b) COLLATE nocase = (1, 2)` |
  | `row values of different lengths` | The row that differs from the first | `(a, b) = (1, 2, 3)`, a bound, an element of a list |

  SQLite refuses these too (`row value misused`). It also runs `IS` between two rows,
  which the dialect has no form for, and two subqueries of several columns compared
  ("Subqueries"). A row form is a BOOLEAN.
- **BOOLEAN is a type of its own**: `WHERE 1`, `TRUE = 1` and `NOT 0` are `Type`
  errors, and a BOOLEAN takes no arithmetic. `<` on a BOOLEAN or a BLOB is allowed,
  in an index's order: false before true, and bytes.
- **With an untyped NULL**, a comparison, `AND`, `OR` and `NOT` give a BOOLEAN;
  arithmetic gives the other operand's type, or none if both are untyped; a cast and
  `COLLATE` give their type.
- **The operands are bound and checked from left to right**: an operand that is
  wrong alone (`'a' + 1`) is refused at its span before the next is looked at; two
  that disagree (`id = 'a'`) at the whole form's span.

**The type of a stored value.** A value an `INSERT` or an `UPDATE` stores, a value of
`VALUES`, a result column of a source query or an assignment, is of its column's type,
or an untyped NULL; anything else is a `Type` error when the plan is made (`a value for
a REAL column`, at the expression). **An INTEGER is not stored in a REAL column**:
`INSERT INTO t (price) VALUES (5)` is refused; write `5.0` or `CAST(5 AS REAL)`. A REAL
holds the integers exactly only up to 2^53, so a silent conversion could store another
number than the one written. A parameter is of its value's type, so a REAL column takes
`Value::Real`. A `COLLATE` changes nothing stored: a stored value has no collation, and
its column's orders it.

### 5.2 NULL and logic

Three values: TRUE, FALSE and NULL.

- A comparison or an arithmetic operator with a NULL operand gives NULL, and so does
  a cast of one. `NOT NULL` is NULL.
- `AND` is FALSE if any operand is FALSE, else NULL if any is NULL, else TRUE. `OR` is
  TRUE if any operand is TRUE, else NULL if any is NULL, else FALSE.
- `IS NULL`, `IS TRUE` and `IS FALSE` and their `NOT` forms are never NULL: `NULL IS
  NOT TRUE` is TRUE and `NULL IS FALSE` is FALSE.
- `x BETWEEN low AND high` is `x >= low AND x <= high`, and `NOT BETWEEN` its `NOT`.
- `x IN (a, b, ...)` is TRUE if `x = e` is TRUE for an element, else NULL if `x` or an
  element is NULL, else FALSE; `NOT IN` is its `NOT`. **`x IN ()` is FALSE and `x NOT
  IN ()` TRUE**, whatever `x` is, a NULL included.
- `x IN (SELECT c ...)` is the same over the subquery's values: FALSE over no rows, and
  **`x NOT IN (SELECT ...)` keeps no row once the subquery gives a NULL**, being FALSE
  where `x` is found and NULL everywhere else: add `WHERE c IS NOT NULL` inside, or write
  `NOT EXISTS`. A scalar subquery of no row is NULL, so `x = (SELECT ...)` keeps no row
  then; `EXISTS` is never NULL (section 4, "Subqueries").
- `x op ANY (SELECT c ...)` is TRUE if `x op c` is TRUE for a value, else NULL if one
  comparison is NULL, else FALSE; `x op ALL (SELECT c ...)` FALSE if one is FALSE, else
  NULL if one is NULL, else TRUE. **Over no rows `ANY` is FALSE and `ALL` TRUE, whatever
  `x` is**, a NULL included; over a row or more a NULL `x` gives NULL. So **`x > ALL
  (SELECT ...)` keeps no row once the subquery gives a NULL**, as `NOT IN` does, and
  `x > ALL` over no rows keeps every row: neither is what `x > (SELECT max(c) ...)`
  gives, which is NULL over no rows and passes over a NULL among the values.
- `WHERE` keeps a row whose value is TRUE.

**Two rows compared** (section 5.1), as the SQL standard, SQLite and PostgreSQL compare
them, from the comparison of each pair, `l op r`, three-valued as above:

| | TRUE | FALSE | NULL |
| --- | --- | --- | --- |
| `=` | Every pair is equal | Some pair is not equal, neither of it NULL | Otherwise |
| `<>` | Some pair is not equal, neither of it NULL | Every pair is equal | Otherwise |

`<`, `<=`, `>` and `>=` go through the pairs from the left and stop at the first that is
not equal:

| The first pair that is not equal | `<`, `<=` | `>`, `>=` |
| --- | --- | --- |
| Holds a NULL | NULL | NULL |
| Its left is less | TRUE | FALSE |
| Its left is greater | FALSE | TRUE |
| There is none: every pair is equal | FALSE, TRUE | FALSE, TRUE |

So `(1, 2, NULL) < (1, 3, 0)` is TRUE, the third pair never looked at; `(1, NULL) < (1,
3)` is NULL; `(1, NULL) >= (3, 0)` is FALSE; `(NULL, 1) < (2, 0)` is NULL; and `(a, b) =
(1, 2)` is FALSE for the row (2, NULL), one pair that is FALSE deciding it.

- `x BETWEEN low AND high`, of rows, is `x >= low AND x <= high`, and `NOT BETWEEN` its
  `NOT`.
- `x IN (r1, r2, ...)`, of rows, is `x = r1 OR x = r2 OR ...`: TRUE if `x` equals a row,
  else NULL if one of those comparisons is NULL, else FALSE; FALSE for `IN ()`, whatever
  `x` is. `x IN (SELECT ...)` is the same over the subquery's rows, FALSE over no rows.
  `NOT IN` is its `NOT`, so **`(a, b) NOT IN (...)` keeps a row only where every row of
  the list or the subquery differs from it in a pair where neither is NULL**: `(5, 6)
  NOT IN` the rows (1, 2) and (3, NULL) is TRUE, `(3, 6) NOT IN` them NULL, and so is
  `(1, NULL) NOT IN` them; `(5, NULL) NOT IN` them is TRUE.
- `x op ANY (SELECT ...)` and `ALL` of rows are the rules above for one value, each
  comparison the row comparison. Over no rows `ANY` is FALSE and `ALL` TRUE, whatever `x`
  is. A NULL in a row is not "a NULL among the values": `(2, 0) > ALL` over the one row
  (1, NULL) is TRUE, the first pair deciding it.
- A row subquery of no row is a row of NULLs, so a comparison with it is NULL.

### 5.3 Comparison

**Two values of one type compare as an index of `tables` on a column of that type
orders them**, by `tables::Collations::compare`: INTEGERs as numbers, REALs by
`f64::total_cmp`, BOOLEAN false first, BLOBs as bytes, TEXT by a collation. So:

- **`-0.0 = 0.0` is FALSE** and `-0.0 < 0.0` TRUE, as a unique index holds the two as
  two keys.
- **A NaN equals a NaN of the same bits.** One with its sign clear is above every
  number, the infinity included, and one with its sign set below every number. A NaN
  that arithmetic makes has the sign the processor gives it (section 5.4).

**An INTEGER against a REAL** is compared exactly, as numbers, never by converting
one to the other: `9007199254740993 = 9007199254740992.0` is FALSE. The INTEGER stands
where the REAL of its exact value would in the REAL order, 0 as the positive zero: `0
= 0.0` is TRUE, `0 = -0.0` FALSE and `0 > -0.0` TRUE. An INTEGER is below a NaN with its
sign clear and above one with it set.

**The collation of a TEXT comparison.** Each TEXT operand has a collation from one of
three places: written, if it is `expr COLLATE name`; its column's, if it is a column;
or none (a string, a parameter, a cast). Then:

1. A written collation is used. Two written ones must be the same, else `Invalid` at
   the second.
2. Otherwise a column's. Two columns of different collations are `Invalid`, at the
   comparison: write `COLLATE`.
3. Otherwise `binary`.

`BETWEEN` is two comparisons and `IN` one for each element, each by the rule. A system
table's TEXT columns have the collation `binary`. A `COLLATE` on an operand that is
not TEXT is a `Type` error, and outside a comparison it changes nothing, but in a sort
key: `SELECT name COLLATE nocase` gives `name`, and `ORDER BY name COLLATE nocase`
sorts by `nocase`. A sort key is ordered as this section compares two values of one
type, its collation by the rule with one operand (section 4, "Sorting and the
window").

**A scalar subquery's value has no collation**, and `x IN (SELECT c ...)` and `x op ANY
(SELECT c ...)` or `ALL` take `c`'s as an operand's, by the rule (section 4,
"Subqueries"): over a `nocase` column, `'aa' > ANY (SELECT name ...)` compares by
`nocase`, and the least and the greatest of its values are found by it. An INTEGER
against REAL values, and the reverse, compares as numbers, as above. **A function's TEXT result has no
collation**, as a cast's has none:
`coalesce(name, '') = 'ANN'` on a `nocase` column compares by `binary`, and `lower(name)
COLLATE nocase` gives it one. The rule also gives the collation a `LIKE` matches by
(section 5.8), from its value and its pattern, and the one `nullif` compares by: so a
`LIKE` on a `nocase` column ignores ASCII case, and on a `binary` column does not.

**A pair of two rows** (section 5.1) is compared as `l op r` would be alone: the types by
the operator's rule, else `Type` with the operator's own text (`` `<` takes two values of
one type ``, `` `BETWEEN` takes values of one type ``, `` `IN` takes values of one type
``), `found` the pair's two types, at the whole form; an INTEGER against a REAL as
numbers; TEXT by the rule above, from the pair's two elements, so two columns of
different collations in one pair are `Invalid` at the whole form. **A collation is a
pair's**: `(a, b) = (c COLLATE nocase, d)` compares the first pair alone by `nocase`, and
`('a', 'B') = ('A', 'b' COLLATE nocase)` is FALSE, as in SQLite. A `COLLATE` of a whole
row, `(a, b) = (c, d) COLLATE nocase`, is refused (section 5.1): write it on each element.

**A collation also decides which values are one** where an aggregate query and
`DISTINCT` compare them (section 4, "Aggregate queries"; section 5.10), by a sort key's
rule: a `GROUP BY name` on a `nocase` column makes `Ann` and `ANN` one group, and so
does `SELECT DISTINCT name`; `min(name)` and `max(name)` find the least and the
greatest in it, and `count(DISTINCT name)` counts in it. **An aggregate's TEXT result
has no collation**, as a function's has none: `max(name)` is found by `nocase`, and
`ORDER BY max(name)` sorts it by `binary`.

### 5.4 Arithmetic

`+`, `-`, `*`, `/` and unary `-`, on INTEGER and REAL.

- **Two INTEGERs give an INTEGER.** A result outside `i64` is an `Evaluation` error,
  `integer overflow`, and so is a division by zero, `division by zero`. `/` drops the
  fraction, toward zero: `7 / 2` is 3 and `-7 / 2` is -3.
- **With a REAL**, the INTEGER becomes the nearest REAL and the result is a REAL.
- **REAL arithmetic never fails**: `1.0 / 0.0` is the infinity and `0.0 / 0.0` a NaN,
  which a REAL column can hold. **The sign of a NaN that arithmetic makes is the
  processor's**: on x86-64, `0.0 / 0.0` and `inf - inf` have it set, so they sort below
  every number (`0.0 / 0.0 < 1.0` is TRUE); on a processor whose default NaN has it
  clear, such as an ARM one, they sort above. To find one, test its text,
  `CAST(x AS TEXT) = 'NaN'`, which drops the sign, rather than where it sorts; `x <> x`
  finds nothing, since a NaN equals itself here.
- **Unary `-`** of an INTEGER fails only for the smallest (`- -9223372036854775808`);
  of a REAL it changes the sign, so `-0.0` is the negative zero.

### 5.5 `CAST`

A cast of NULL is NULL, of the cast's type. "Type error" is refused when the plan is
made; "or an error" is an `Evaluation` error when a row reaches it.

| From | To INTEGER | To REAL | To TEXT | To BLOB | To BOOLEAN |
| --- | --- | --- | --- | --- | --- |
| INTEGER | Itself | The nearest REAL | Its digits, with `-` if negative | Type error | Zero is false, anything else true |
| REAL | The fraction dropped, toward zero; a NaN, an infinity or a value outside `i64` is an error | Itself | The shortest text that reads back as the same REAL (`1.0`, `1e300`, `-0.0`); `NaN`, `inf`, `-inf` | Type error | Zero of either sign is false, anything else true, a NaN included |
| TEXT | An optional `+` or `-` and digits, the whole text, inside `i64`, or an error | An optional sign and a number as the dialect writes one (`1`, `1.5`, `1e3`), the whole text, finite, or an error | Itself | Its UTF-8 bytes | `true` or `false` in any ASCII case, or an error |
| BLOB | Type error | Type error | Its bytes if they are UTF-8, or an error | Itself | Type error |
| BOOLEAN | 1 or 0 | Type error | `true` or `false` | Type error | Itself |

Text with a space before or after is not a number: `CAST(' 1' AS INTEGER)` is an
error, and so are `'.5'`, `'5.'`, `'0x10'`, `'1e999'` and `'NaN'` as a REAL. A REAL
too small reads as zero (`'1e-400'`), and digits past `i64` read as a REAL
(`'99999999999999999999'` is `1e20`).

### 5.6 When an error is raised

- **An error is raised only if the operand that fails is evaluated**, and which
  operands are is not promised by the dialect; what follows is what this build does. A
  value goes from left to right, and `AND`, `OR`, `BETWEEN`, `IN` and `coalesce` stop
  when their result is decided: the select item `x <> 0 AND 10 / x = 2` never divides by
  zero, and `10 / x = 2 AND x <> 0` does on a row where `x` is 0; `coalesce(a, 1 / 0)`
  fails only for a row whose `a` is NULL. **A filter** (a `WHERE`, an `ON`, a `HAVING`)
  takes its conjuncts in turn, and a row stops at the first that is not TRUE, NULL as
  well as FALSE, as SQLite's does: over a row whose `a` is NULL, `WHERE a <> 1 AND 10 / b
  = 2` does not divide, where the select item `a <> 1 AND 10 / b = 2` goes on past the
  NULL (`NULL AND FALSE` is FALSE) and divides by a `b` of 0. A conjunct is an operand of
  the filter's top `AND`, nested `AND`s merged and a row `=` split into its pairs; an
  index may answer one, and a join places each where its tables are read. **Of those at
  one place, the conjuncts that cannot fail go first**, in the order written, and then
  those that can, in the order written. A conjunct cannot fail where it is a constant, a
  column, a value captured from the query around, a comparison, `BETWEEN`, `IN` of a
  list, `IS [NOT] NULL`, `IS [NOT] TRUE` or `FALSE`, `NOT`, `AND` or `OR`, each over
  operands that cannot fail (a `COLLATE` adds nothing, and a row `=` or `<>` is its
  pairs); anything else can, arithmetic, a call, a `CAST`, a `LIKE`, a subquery and the
  other forms over rows among them, whatever its values, but for a part of constants that
  succeeds, which is folded to its value when the plan is made (section 5.9) and is then a
  constant: `abs(1) = 1` cannot fail, where `abs(x) = 1` and `10 / 0 = 1` can. So `WHERE 10 /
  x = 2 AND x <> 0` does not divide by zero, as `WHERE x <> 0 AND 10 / x = 2` does not;
  `WHERE body LIKE '%a%' AND kind = 3` tests the `LIKE` only on the rows of kind 3, and
  `WHERE (SELECT ...) > 0 AND x = 1` runs the subquery only for the rows where `x` is 1;
  of two that can fail, `WHERE 10 / x = 2 AND abs(y) > 0`, the first written is evaluated
  first, as written; the pairs of a row `=` move as conjuncts, `(1 / x, a) = (2, 1)` in a
  `WHERE` comparing `a` first. Over one read, a conjunct that can fail meets no row it
  would not have met with the conjuncts in the order written, so the order adds no error
  there: a scan that runs with them as written runs, and one that fails gives an error that
  order gives for some row, though perhaps for another row first. But a read through an
  index takes the conjuncts in turn too, so the order can change which index is read or its
  ranges, as statistics can, and the read then reaches rows the read with the conjuncts as
  written did not: with an index on `r`, `WHERE 10 / x = 2 AND (i, r) IN () AND r IS NULL`
  reads nothing with them as written, and in this order reads the rows whose `r` is NULL
  and divides by one whose `x` is 0, as a scan does either way. A query never fails where a
  scan with its conjuncts as written runs (below). SQLite keeps the order written but for a
  conjunct that holds a correlated subquery, which it takes last. `EXPLAIN` writes each
  `filter:`, `joining:`, `before:`, `after:` and `having` line in the order it is
  evaluated. An alias of `a AND b` named in a filter is one conjunct, and so is an item of
  a merged subquery that is an `AND`: no index answers it and a join places it where all
  its tables are read, it can fail where any of its operands can and moves whole, and its
  operands are taken in turn there as the filter's own, so with `a <> 1 AND 10 / b = 2 AS
  m`, `WHERE m AND c > 0` does not divide over the row above; named alone, `WHERE m`, it
  is the filter's top `AND`, whose operands are conjuncts each. SQLite places each
  operand where its own tables are read: with `m` an alias of `a.p > 0 AND b.q > 0`,
  `FROM a CROSS JOIN b WHERE m AND abs(a.s) > 0` fails here over a row of `a` whose `p`
  is NULL and `s` the least INTEGER (the `abs` is at `a`, before `m`), and runs in
  SQLite, as both run it with `m` written out. An alias of the query around named in a
  subquery is a value the subquery captures, evaluated whole when it runs. Every
  other call evaluates all its arguments, and a `LIKE` its value, pattern and escape.
  **Two rows compared** evaluate their pairs from the left, the left element and then
  the right, until the answer is decided: `(1, 1 / x) = (2, 1)` does not divide.
  `BETWEEN` of rows compares the operand with the low bound and then, unless that is
  FALSE, with the high, each as two rows are compared, each of the operand's elements
  evaluated at most once, when the first pair that needs it is reached. An `IN` of a list of rows evaluates nothing for `IN ()`; else the
  operand's elements, each once, from the left, then each row of the list in turn, its
  elements from the left until a pair is FALSE (a NULL pair does not end the row, which
  may yet be FALSE: `(a, b) IN ((NULL, 1 / 0))` divides), and it stops at the first row
  that is equal (SQLite evaluates every element). An `IN` of a subquery and a quantified
  comparison of rows evaluate the operand's elements, each once, then run the subquery,
  even where an element is NULL; a row subquery is run when its first column is reached. **A query read through an index evaluates only the rows of its ranges**, so it can
  give rows where the same query through a scan fails: with an index on `name`, `WHERE 1
  / (id - 3) = 1 AND name LIKE 'Bo%'` reads the rows of the stem alone (a `LIKE` can
  fail, so a scan takes it after the division) and gives them, where a scan reaches row 3
  and fails. It fails only with an error a scan's evaluation of some row gives, and
  never where a scan runs. The conditions rewritten keep this ("Reading through an
  index"): **an `OR`'s common factor and what is left of the `OR` are two conjuncts**,
  ordered as any two, the factor first but where it can fail and what is left cannot; one
  that can fail is taken out only where it stands first in every arm, on one table, so that
  nothing that can fail is evaluated for a row the `OR` would not have evaluated it for;
  an inferred condition, which only a join evaluates, after the conjuncts written at its
  place, compares columns and constants and raises nothing; and points met, a read of
  nothing among them, and a `HAVING` on a key moved to the `WHERE`, read fewer rows, so
  a statement that fails by a scan can run: `WHERE 1 / (d - 4) = 1 AND id = 1 AND id = 2`
  reads no row.
- **In a join, a conjunct is evaluated as soon as the tables it reads have their rows**,
  in the order of the loops, not where it is written; one that must see an outer join's
  rows or NULLs waits for them. So which of two failing conjuncts raises its error, and
  whether one is raised at all, follows the plan: `WHERE b.k = 1 AND 10 / a.x > 0` can
  divide by a row of `a` whose `x` is 0 before any row of `b` is tried. Within one place
  a table's own conjuncts go before those that join it, each a filter taken in turn in
  the order above, those that cannot fail first, then those that can, each `ON`'s before
  the `WHERE`'s among them.
  A held table's own conjuncts are evaluated once for each of its rows when it is first
  read; a joining one for each pair tried, which, where the table is keyed, are the pairs
  its key finds; and an equality cannot fail, so it is evaluated before a joining
  conjunct that can, keyed or not: `ON 10 / (t.x - u.y) > 0 AND t.k = u.k` does not
  divide on a pair whose `k`s differ. One before an outer join's group is evaluated once
  for each outer row that reaches it. A value known from the outer row ("Joins"), a key's or a
  lookup's, is evaluated when the step opens for an outer row, and where it fails the
  step tries every held row, or the lookup reads by the columns before it, so that its
  conjunct fails where a row reaches it and only there; and a lookup read a batch at a
  time raises an error met while its outer rows are gathered only once the loops reach
  that row. A table no row reaches is never read, and a conjunct on it
  that would fail does not.
- **A subquery is run when the evaluation of an expression reaches it** (section 4,
  "Subqueries"), so one that would fail does not where nothing reaches it; but one whose
  value makes a range of an index is run when the read opens, and can fail where no row
  would have reached it. A quantified comparison evaluates `x`, then runs its subquery;
  uncorrelated, it reads every row of it once, and a row that fails fails it wherever its
  value would have stood; correlated, a run stops at the first value that decides it, so
  a row after that one is not evaluated. A run that fails fails the statement, at the error's own span,
  inside the subquery. An outer alias's value is evaluated when its subquery is run.
- **A subquery in `FROM` merged into the query around it** (section 4, "Subqueries")
  evaluates each of its items where its column is named, for the rows that reach the
  naming, and one named nowhere not at all, so a statement may run where the subquery
  made whole fails: `SELECT s.id FROM (SELECT id, 1 / x AS q FROM t) s` divides by
  nothing. Its `WHERE` comes before the conditions around it, and a filter takes its
  conjuncts in turn (above), so a condition around it that can fail is evaluated only on
  the rows its `WHERE` keeps: `SELECT * FROM (SELECT * FROM t WHERE a <> 1) s WHERE 100 /
  s.b > 1` does not divide on a row whose `a` is NULL. One that reads a subquery of
  several tables waits for them all. With the loops in the order the joins as written
  fix, a merge adds no failure: where a scan of every table, each subquery made whole,
  runs, the merged statement runs, but where a `RIGHT` join made inner reads its table in
  a new order (above).
- **A query that fails gives no rows**: the error is the result.
- **Work that orders or keeps nothing is not done**, and an error it would raise is not
  raised: a sort key that orders nothing ("Sorting and the window", and an aggregate
  query's tail), an aggregate written twice, a `DISTINCT` whose rows differ already, a
  subquery's sort keys or `DISTINCT` its holder does not read, a `LEFT` join dropped and
  its `ON`. So a statement may run where the same statement written another way fails:
  `SELECT a FROM t WHERE id = 1 ORDER BY 10 / b` evaluates no key. An outer join made
  inner keeps a conjunct that can fail after its `ON`'s conjuncts where it reads the
  join's table from the `WHERE`, or the tables before it from the `ON`, so that it meets
  no row the outer join did not give it; one of the `ON` on the table alone is the
  table's filter, evaluated on the rows a read of it reaches, and a new read may reach
  others. With the loops in the order the joins as written fix, such a statement fails
  only where a scan of every table fails.
- **The select items are evaluated only for a row the `WHERE` kept**, and with an
  `ORDER BY` or a `LIMIT` only for a row returned: `SELECT 1 / a FROM t LIMIT 2` does
  not divide by the third row's `a`. **A sort key is evaluated for every row the
  `WHERE` keeps**, whatever the window. **With a `LIMIT`, the `WHERE` may stop**: a
  `LIMIT` alone evaluates it only until the window is full, and so does a read in an
  index's order, which can give rows where a sort of the same statement fails on a row
  past the window.
- **In an aggregate query and a `SELECT DISTINCT`** (section 4):

  | | The `WHERE` | Keys and arguments | The `HAVING` and sort keys | The select items |
  | --- | --- | --- | --- | --- |
  | An aggregate query | Every row read | Every row kept | Every group | The window's groups |
  | A `SELECT DISTINCT` that groups nothing | Every row read | | The sort keys: the row kept of each result row | Every row kept |
  | A `SELECT DISTINCT` aggregate query | Every row read | Every row kept | The `HAVING`: every group; the sort keys: the group kept of each result row | Every group kept |

  An aggregate answered from an index evaluates no row, or the few an end reads, and a
  grouping by hops no row, its `HAVING` once a group (section 4, "Aggregate queries"), so
  they can give their answer where the rows read and grouped fail; an end with a filter
  left evaluates the filter only on the rows its read in the index's order reaches.
  So a `LIMIT` stops no read of theirs, and `SELECT DISTINCT 10 / a FROM t LIMIT 1`
  fails on a row past the window where `SELECT 10 / a FROM t LIMIT 1` runs; but a
  `SELECT DISTINCT` whose rows differ already is a plain query, whose items are made for
  the window's rows alone (`SELECT DISTINCT id, 10 / a FROM t LIMIT 1`, `id` the key). An error
  comes from the first row read, and in a row the first expression in the order above:
  each row's keys and then its aggregates' arguments, then each group's aggregates (a
  `sum` outside `i64`), in the order of the keys, then the `HAVING` of every group,
  then the sort keys.
- **Constants are folded when the plan is made**, and one that fails is left to fail
  when a row reaches it: `WHERE 1 / 0 = 1` on a table with no rows gives no rows and no
  error. So `create_plan` gives an `Evaluation` error only for a `LIMIT` or an `OFFSET`,
  which is computed then (section 4, "Sorting and the window").
- **Every expression of a write is evaluated before its first edit**: the values of
  `VALUES`, the source query, the `WHERE` of each row read, and the assignments of each
  row it keeps (with a tail, of each row of its window). An `Evaluation` error at the
  last row changes nothing. As for a query, an `UPDATE` or a `DELETE` through an index
  evaluates only the rows of its ranges.

### 5.7 Parameters

- **Numbering.** `?N` is parameter N. A bare `?` takes the number after the largest so
  far in the statement's text, the first being 1: `?, ?5, ?` are 1, 5 and 6. The numbers
  are settled by where each parameter starts in the text, before anything is planned,
  so a subquery in `FROM`, planned first, takes its numbers after the select items'
  written before it. A parameter in an alias named elsewhere, or in a subquery run many
  times, is bound once.
- **Values.** `Params::positional` gives the values of 1, 2 and on; `.named` gives a
  named parameter's, by its whole name: `:a`, `@a` and `$a` are three.
- **A parameter is a constant of its value's type**, taken when the plan is made, and
  `Value::Null` an untyped NULL. So a value of the wrong type is a `Type` error: `WHERE
  id = ?` given a TEXT value.
- **A parameter with no value** is `Parameter`, `NoValue`, at its span. **A value no
  parameter uses** is `Parameter`, `Unused`, found after everything else: the first by
  number, then named ones in the order given. A gap is one: with `?1` and `?3` and
  three values, `?2` is unused.

```rust
let mut tx = db.begin()?;
let query = sql::prepare("SELECT id FROM users WHERE name = :name OR id > ?")?;
let ann = Params::positional([Value::Integer(5)]).named(":name", Value::text("ann"));
let rows = sql::execute(&mut tx, &query, &ann)?;
assert_eq!(rows.rows(), [[Value::Integer(1)]]);
let after = Params::positional([Value::Integer(1)]).named(":name", Value::Null);
let rows = sql::execute(&mut tx, &query, &after)?;
assert_eq!(rows.rows(), [[Value::Integer(2)]]);
match sql::execute(&mut tx, &query, &Params::positional([Value::Integer(1)])) {
    Err(Error::Parameter { kind: sql::ParameterError::NoValue, name, .. }) => assert_eq!(name, ":name"),
    other => panic!("{other:?}"),
}
```

### 5.8 `LIKE`

`value [NOT] LIKE pattern [ESCAPE escape]`. Each of the three is TEXT or an untyped
NULL, checked from left to right, each at its own span (`` `LIKE` takes TEXT ``), and
then the collation is found: a BLOB is refused, `CAST` it. The result is a BOOLEAN, and `NOT LIKE` is the `NOT` of
`LIKE`.

| In the pattern | Matches |
| --- | --- |
| `%` | Any characters, none included |
| `_` | Any one character |
| The escape, then any character | That character, as a literal: so `%`, `_` and the escape itself can be matched |
| Any other character | One character equal to it in the collation, the two compared as strings of one character |

- **The whole value must match**: `'ann' LIKE 'ann'` is TRUE and `'anna' LIKE 'ann'`
  FALSE.
- **Characters are Unicode scalar values**, as `length` counts them: `_` matches `é`
  written as one code point, and only half of it written as `e` and a combining accent.
- **The collation** is a comparison's, by section 5.3's rule from the value and the
  pattern: written, else a column's, else `binary`; two columns of different
  collations are `Invalid` (write `COLLATE`), and one the handle lacks `NoCollation`.
  The escape has no part in it. Under `binary` a character matches the same code
  point; under `nocase` an ASCII letter matches itself in either case, and nothing else
  changes (`'É' LIKE 'é'` is FALSE); under a collation an application added, whatever
  its order calls equal.
- **There is no escape character unless `ESCAPE` gives one**: a backslash is a
  backslash. The escape must be one character, found in the pattern exactly, by code
  point, whatever the collation; else an `Evaluation` error, `a LIKE escape that is not
  one character`, at the `LIKE`. A pattern that ends in its escape is `a LIKE pattern
  that ends in its escape`.
- **NULL**: a NULL value, pattern or escape gives NULL, and comes before the two errors
  of the escape: `NULL LIKE 'a' ESCAPE 'xy'` is NULL.
- **A constant pattern is read once**, when the plan is made: one whose pattern and
  escape are constants (a parameter is one). One that cannot be read is left to fail
  when a row reaches it, so a table with no rows gives no error. A pattern from a column
  or a call is read for each row; either gives the same answer and the same error. The
  match costs at most the value's length times the pattern's, however many `%` it has.
- **A long `LIKE` of constants waits for a row.** One whose match takes more than 65,536
  steps is not evaluated when the plan is made, but when a row reaches it, where it can be
  stopped. In a `LIMIT`, an `OFFSET` or a `DEFAULT`, which are settled when the plan is made,
  it is an `Evaluation` error, at the `LIKE`.
- **Through an index**: a pattern with a stem reads the stem's range, and the `LIKE`
  stays in the filter (section 4, "Reading through an index").
- `REGEXP` is refused.

```rust
let mut tx = db.begin()?;
let run = |tx: &mut tables::Tx, text: &str| sql::execute(tx, &sql::prepare(text)?, &params);
// `name` is `nocase`: `a%` finds `Ann`. A written `binary` does not.
let rows = run(&mut tx, "SELECT id FROM users WHERE name LIKE 'a%'")?;
assert_eq!(rows.rows(), [[Value::Integer(1)]]);
assert!(run(&mut tx, "SELECT id FROM users WHERE name LIKE 'a%' COLLATE binary")?.is_empty());
let rows = run(&mut tx, "SELECT '50%' LIKE '50!%' ESCAPE '!', 'ab' LIKE 'a_' FROM users WHERE id = 1")?;
assert_eq!(rows.rows(), [[Value::Boolean(true), Value::Boolean(true)]]);
match run(&mut tx, "SELECT id FROM users WHERE name LIKE 'a!' ESCAPE '!'") {
    Err(Error::Evaluation { what, .. }) => assert_eq!(what, "a LIKE pattern that ends in its escape"),
    other => panic!("{other:?}"),
}
drop(tx);
```

### 5.9 Functions

A call is `name(arguments)`. The name is found by the rule of names (section 6), the
functions' names being lower case: `LENGTH(x)`, `Length(x)` and `"length"(x)` are
`length`, and `"LENGTH"(x)` is `NoFunction`. A name the layer does not know is `Name`,
`NoFunction`, at the name, found in the order written among the other names, after the
table. No name here is a reserved word.

| Function | Takes | Gives |
| --- | --- | --- |
| `length(x)` | TEXT or BLOB | INTEGER: the characters of TEXT, the bytes of a BLOB |
| `lower(s)`, `upper(s)` | TEXT | TEXT: the ASCII letters changed, every other character as it is |
| `substr(x, start)` | TEXT or BLOB, INTEGER | `x`'s type: from position `start` to the end |
| `substr(x, start, count)` | and INTEGER | `x`'s type: the positions `p` with `start <= p < start + count` |
| `trim(s)`, `ltrim(s)`, `rtrim(s)` | TEXT | TEXT: the spaces (U+0020) gone from both ends, the start, the end |
| `trim(s, chars)`, `ltrim`, `rtrim` | TEXT, TEXT | TEXT: every character that is in `chars`, exactly, gone from that end |
| `replace(s, from, to)` | TEXT, TEXT, TEXT | TEXT: each occurrence of `from`, exactly, from the left and not overlapping, replaced by `to` |
| `instr(s, part)` | TEXT, TEXT | INTEGER: the position of the first occurrence of `part`, exactly; 0 if there is none |
| `concat(a, b, ...)` | Two or more TEXT | TEXT: the arguments joined |
| `abs(n)` | INTEGER or REAL | `n`'s type |
| `round(r)`, `floor(r)`, `ceil(r)` | REAL | REAL: the nearest whole number with a half going away from zero, the one below, the one above |
| `mod(a, b)` | INTEGER, INTEGER | INTEGER: what `a / b` leaves, with the sign of `a` |
| `coalesce(a, b, ...)` | Two or more of one type | That type: the first argument that is not NULL |
| `nullif(a, b)` | As `=` takes them | `a`'s type: NULL if `a = b` is TRUE, else `a` |

- **Positions and counts** are in characters for TEXT and in bytes for a BLOB, the
  first position 1. "Exactly" is by code point, whatever collation a column has: no
  function reads a collation but `nullif`, which compares as `=` does.
- **`substr`** allows a `start` below 1, and the positions that do not exist give
  nothing: `substr('hello', 0, 3)` is `he`, `substr('hello', 4, 10)` `lo` and
  `substr('hello', 9)` the empty string. A `count` below zero is `a negative length`.
- **`trim` with an empty `chars`**, and `replace` with an empty `from`, give `s`;
  `instr(s, '')` is 1.
- **`abs`** of the smallest INTEGER is `integer overflow`; of a REAL it clears the sign,
  of a zero and a NaN too. **`round`, `floor` and `ceil`** take a REAL alone, a NaN and
  an infinity giving themselves: `round(5)` is a `Type` error, and
  `CAST(round(r) AS INTEGER)` gives an INTEGER. **`mod`** of a zero `b` is `division by
  zero`, and `mod(-9223372036854775808, -1)` is 0.
- **What the grammar lacks**: `concat` joins text, there being no `||`; `mod` is the
  remainder, there being no `%`; `coalesce` and `nullif` go to and from NULL, there being
  no `CASE`. `count`, `sum`, `avg`, `min` and `max` are the aggregates' names (section
  5.10), so there is no scalar `min(a, b)`.
- **Types are strict**: each argument is of a type the function takes, or an untyped
  NULL, checked from left to right as soon as it is bound (`` `length` takes TEXT or a
  BLOB ``, at the argument); `coalesce`'s arguments are of one type, an INTEGER and a REAL
  being two (`` `coalesce` takes values of one type ``, at the call: `CAST` one). A
  result whose type follows an argument's (`abs`, `substr`, `coalesce`, `nullif`) has
  none when every such argument is an untyped NULL. A function's TEXT result has no
  collation (section 5.3).
- **NULL**: a NULL argument gives NULL, in any place, but in `coalesce`, which is for
  them, and as the second argument of `nullif` (`nullif(1, NULL)` is 1). `concat(a,
  NULL)` is NULL: `coalesce(b, '')` inside it keeps the rest. NULL comes before a
  function's own error: `substr(NULL, 1, -1)` and `mod(NULL, 0)` are NULL.
- **Evaluation**: the arguments are evaluated from left to right, all of them, but in
  `coalesce`, which stops at its first that is not NULL (section 5.6). An error is
  `Evaluation`, at the call's span. **A result longer than `sql::MAX_TEXT`**, 16 MiB, is
  `a value too long`, whatever the function: only `replace` and `concat` make a value
  longer than their arguments, and work out its length before they make it, but a
  stored value or a parameter can be longer already, and then `upper`, `substr` or
  `coalesce` of it fails too where what it would give is past the limit. `length` and
  `instr` of it, a comparison and a `LIKE` read it as it is.
- **Every function gives the same result for the same arguments**, so a call whose
  arguments are constants is folded when the plan is made, and one that fails is left
  to fail when a row reaches it (`SELECT abs(-9223372036854775808) FROM t` on a table
  with no rows gives no rows and no error). None makes a key, or reads a clock or a
  random number.
- **The refusals of a call**, in order: an aggregate where none may stand, by the
  walk, before any name is looked up (section 5.10); then the name (`NoFunction`);
  `f(*)` (`Invalid`, `` `*` as the
  argument of a function that is not `count` ``); `f(DISTINCT ...)` (`Invalid`, ``
  `DISTINCT` in a function that is not an aggregate ``); the number of arguments
  (`Invalid`, the function's own text: `` `substr` takes two or three arguments ``),
  all before any argument is bound; then each argument from left to right.
- **No index holds a function of a column**: `lower(name) = 'ann'` reads by a scan.

```rust
let mut tx = db.begin()?;
let run = |tx: &mut tables::Tx, text: &str| sql::execute(tx, &sql::prepare(text)?, &params);
let rows = run(
    &mut tx,
    "SELECT upper(name), length(name), substr(name, 2), coalesce(nullif(id, 1), 0) FROM users ORDER BY id",
)?;
assert_eq!(rows.columns()[0], "upper(name)");
assert_eq!(
    rows.rows()[0],
    [Value::text("ANN"), Value::Integer(3), Value::text("nn"), Value::Integer(0)]
);
match run(&mut tx, "SELECT substr(name, 1, -1) FROM users") {
    Err(Error::Evaluation { what, .. }) => assert_eq!(what, "a negative length"),
    other => panic!("{other:?}"),
}
match run(&mut tx, "SELECT round(id) FROM users") {
    Err(Error::Type { what, .. }) => assert_eq!(what, "`round` takes a REAL"),
    other => panic!("{other:?}"),
}
drop(tx);
```

### 5.10 Aggregates

An aggregate computes one value over the rows of a group (section 4, "Aggregate
queries"). The names are found as a function's (section 5.9): `COUNT(*)` is `count`.

| Aggregate | Takes | Gives |
| --- | --- | --- |
| `count(*)` | | INTEGER, never NULL: the rows of the group |
| `count(x)` | Any type | INTEGER, never NULL: the rows whose `x` is not NULL |
| `sum(x)` | INTEGER or REAL | `x`'s type: the sum of the `x` that are not NULL; NULL if there is none |
| `avg(x)` | INTEGER or REAL | REAL: their sum divided by their number; NULL if there is none |
| `min(x)`, `max(x)` | Any type | `x`'s type: the least and the greatest `x` that is not NULL, in a sort key's order; NULL if there is none |

- **One argument each**, any expression over the table's columns, a constant included
  (`count(1)`, `sum(2)`); `*` is `count`'s alone. An aggregate is never folded.
- **NULLs are passed over** by all but `count(*)`: **`sum` over no value is NULL, not
  0**, and `count` 0. An untyped NULL argument is taken: `count(NULL)` is 0, `sum(NULL)`
  and `min(NULL)` untyped NULLs, `avg(NULL)` a REAL NULL.
- **`sum` of INTEGERs is exact**: a running sum may pass `i64`'s edges and come back,
  and only a sum that ends outside `i64` is `Evaluation`, `integer overflow`, at the
  call, when the group ends: `sum` over `9223372036854775807`, `1` and `-1` is
  `9223372036854775807` whatever the order of the rows. **`avg`** divides that exact
  sum, as REALs, and never overflows. **A REAL `sum`** adds in the order the rows are
  read, row id order, and never fails: an infinity and a NaN go through as in
  arithmetic.
- **`min` and `max`** compare as a sort key orders (section 4): a REAL by
  `f64::total_cmp`, a NaN included, TEXT by the argument's collation (written, else the
  column's, else `binary`). Of values that tie (`'a'` and `'A'` under `nocase`) the one
  read first is given. Their TEXT result has no collation (section 5.3).
- **`DISTINCT` inside** (`count(DISTINCT x)`) is the aggregate over the values that
  differ, in that same order: TEXT by the argument's collation, a REAL by its bits. It
  is allowed in all five, and changes nothing in `min` and `max`.
- **Each aggregate written is computed**, the same one written twice twice. An alias
  names one without writing it again: `count(*) AS n ... HAVING n > 10`.
- **An aggregate in a subquery is the subquery's** (section 4, "Subqueries"), whatever
  the query around it: `SELECT id, (SELECT count(*) FROM b) FROM a` is no aggregate
  query. One whose argument reads only the query around it is `Invalid`.
- **Where one may stand**: a select item of a query, and the `HAVING` and the `ORDER
  BY` of an aggregate query. Anywhere else it is `Invalid`, at the call, found before
  the table: `` an aggregate function in `WHERE` ``; `` an aggregate function in the
  `ORDER BY` of a query that groups nothing ``; `an aggregate function inside an
  aggregate function`; and `` an aggregate function outside a select item, `HAVING`
  and `ORDER BY` `` in a `GROUP BY`, a `LIMIT` or an `OFFSET`, every expression of an
  `UPDATE` or a `DELETE`, and a value of `VALUES`. The source query of an `INSERT` is a
  query, and takes them. An alias of an item that holds an aggregate is refused, at the
  name, with the place's text, in a `WHERE`, an `ON`, a `GROUP BY` and inside an
  aggregate's argument.
- **The refusals of a call of one**, where one may stand, in order: `f(*)` for another
  than `count` (`` `*` as the argument of a function that is not `count` ``); the
  number of arguments (`` `count` takes one argument or `*` ``, `` `sum` takes one
  argument ``, and the like), both at the call before the argument is bound; then the
  argument; its type (`Type`, `` `sum` takes a number ``, `` `avg` takes a number ``,
  at the argument); and for `min`, `max` and a `DISTINCT` of TEXT, its collation
  (`NoCollation`, at the argument).

```rust
let mut tx = db.begin()?;
let run = |tx: &mut tables::Tx, text: &str| sql::execute(tx, &sql::prepare(text)?, &params);
let rows = run(&mut tx, "SELECT count(*), max(name), count(DISTINCT lower(name)) FROM users")?;
assert_eq!(rows.rows(), [[Value::Integer(2), Value::text("Bob"), Value::Integer(2)]]);
match run(&mut tx, "SELECT id FROM users WHERE count(*) > 1") {
    Err(Error::Invalid { what, .. }) => assert_eq!(what, "an aggregate function in `WHERE`"),
    other => panic!("{other:?}"),
}
match run(&mut tx, "SELECT sum(name) FROM users") {
    Err(Error::Type { what, .. }) => assert_eq!(what, "`sum` takes a number"),
    other => panic!("{other:?}"),
}
drop(tx);
```

## 6. Names

- **A quoted name matches exactly.** `"Users"` finds `Users`, and `"users"` does not.
- **An unquoted name matches without regard to ASCII case**, the name spelled exactly
  as written first: `users`, `USERS` and `Users` find `Users`. Letters outside ASCII
  are compared as they are.
- **Several stored names that differ only in case**, none spelled as written, are
  `Ambiguous`. Only names made through the Rust API can be so.
- **A new name** may not equal a stored one of its kind without regard to ASCII case,
  quoted or not, and is stored as written: `CREATE TABLE "users"` beside `Users` is
  `TableExists`. A table against the tables, a column against the statement's columns
  before it, an index against every index of the database. A table and an index can
  share a name.
- The rule holds for tables, columns, indexes, collations, functions, the schema
  `system` and its tables, and for the qualifier of `t.c` and `t.*` against the name the
  table goes by.
  `system` is the only schema: any other qualifier is `NoSchema`, and `system` on a
  schema statement is `Invalid`. A name with no qualifier never finds a system table,
  so a table can be called `tables`, and `SELECT * FROM tables` reads it.
- **An index's name is unique in the database**, not only in its table, for the Rust
  API as for SQL: `tables` keeps a record of index names.
- **In a join** (section 4, "Joins"): a qualifier is found among the names the sources
  go by, and a bare column among every source's columns by the rule over all of them,
  a column spelled exactly as written first: two sources that each have the name, or
  two that match it without regard to case where none is spelled so, are `Ambiguous`.
  Two sources may not go by one name without regard to case. An `ON` sees the sources
  written before its table, and its table.
- **In a subquery** (section 4, "Subqueries"): a name is the subquery's own first, its
  columns and then its aliases, then what it finds in the query around it, outwards; a
  qualifier, the first query from the inside with a source that goes by it.
- **A select item's alias** is found by the rule, after a column of the name, in the
  `WHERE`, an `ON`, a key, the `HAVING` and inside a sort key, and before one as a whole
  sort key; never in another select item, a `LIMIT` or an `OFFSET`.

## 7. The system tables

`system.tables`, `system.columns`, `system.indexes`, `system.index_columns` and
`system.statistics`, read by a query as a table of the partition is, with a column list,
an alias and a `WHERE`:
`SELECT name FROM system.tables WHERE schema = ''` lists the partition's tables. Their
TEXT columns have the collation `binary`.

A system table stands in a subquery as any table does: `SELECT t.name, c.n FROM
system.tables t JOIN (SELECT table_name, count(*) AS n FROM system.columns GROUP BY
table_name) c ON c.table_name = t.name WHERE t.schema = ''` gives each table's number of
columns.

```rust
let mut tx = db.begin()?;
let run = |tx: &mut tables::Tx, text: &str| sql::execute(tx, &sql::prepare(text)?, &params);
let rows = run(
    &mut tx,
    "SELECT name FROM system.tables t WHERE schema = '' AND EXISTS \
     (SELECT 1 FROM system.columns c WHERE c.table_name = t.name AND c.type = 'TEXT')",
)?;
assert_eq!(rows.rows(), [[Value::text("users")]]);
drop(tx);
```

**`system.tables`**, a row a table, by schema and then name, in byte order:

| Column | Type | Holds |
| --- | --- | --- |
| `schema` | TEXT NOT NULL | `system` for a system table, the empty string for a table of the partition |
| `name` | TEXT NOT NULL | The stored name |

**`system.columns`**, a row a live column, by schema, table and position, an added
column last and the positions after a dropped one renumbered:

| Column | Type | Holds |
| --- | --- | --- |
| `schema` | TEXT NOT NULL | The table's, as in `system.tables` |
| `table_name` | TEXT NOT NULL | |
| `position` | INTEGER NOT NULL | From 1, among the live columns |
| `name` | TEXT NOT NULL | |
| `type` | TEXT NOT NULL | `INTEGER`, `REAL`, `TEXT`, `BLOB` or `BOOLEAN` |
| `nullable` | BOOLEAN NOT NULL | |
| `collation` | TEXT | The collation of a TEXT column, NULL for any other |

**`system.indexes`**, a row an index, by table and then the order defined:

| Column | Type | Holds |
| --- | --- | --- |
| `schema` | TEXT NOT NULL | Always the empty string: no system table has an index |
| `name` | TEXT NOT NULL | Unique in the database |
| `table_name` | TEXT NOT NULL | |
| `is_unique` | BOOLEAN NOT NULL | True for a primary key too |
| `is_primary` | BOOLEAN NOT NULL | |
| `is_constraint` | BOOLEAN NOT NULL | True for a primary key and a `UNIQUE` of `CREATE TABLE` (or `Index::unique_key`), false for `CREATE UNIQUE INDEX` |
| `has_prefix` | BOOLEAN NOT NULL | The form of its slots ([`tables.md`](tables.md), section 5) |

**`system.index_columns`**, a row a column of an index, by table, index and position:

| Column | Type | Holds |
| --- | --- | --- |
| `schema` | TEXT NOT NULL | Always the empty string |
| `table_name` | TEXT NOT NULL | |
| `index_name` | TEXT NOT NULL | |
| `position` | INTEGER NOT NULL | From 1, in the index's order |
| `column_name` | TEXT NOT NULL | |

**`system.statistics`** (`docs/sql-statistics-plan.md`, section 7), a row for each number
an analysis kept (section 4, "`ANALYZE`"), none for a table never analysed: for each
table analysed, by name, its own row, then for each index the analysis saw, in the order
defined, a row for its first column, its first two together, and so on:

| Column | Type | Holds |
| --- | --- | --- |
| `schema` | TEXT NOT NULL | Always the empty string |
| `table_name` | TEXT NOT NULL | |
| `index_name` | TEXT | The index, NULL for the table's own row |
| `column_count` | INTEGER | How many of the index's first columns the row is about, NULL for the table's own row |
| `row_count` | INTEGER NOT NULL | The table's rows when it was analysed |
| `value_count` | INTEGER | How many values those columns had then, NULL for the table's own row |

So a table `users` of 6 rows with an index on `(city, age)` of 3 cities and 4 pairs gives,
beside its key's row, `('', 'users', NULL, NULL, 6, NULL)`, `('', 'users',
'users_city_age', 1, 6, 3)` and `('', 'users', 'users_city_age', 2, 6, 4)`. It shows what the last analysis kept, which rows
written since leave as they were; an index made since has no row until the table is
analysed again.

- **They show what the Rust API shows**: live columns only, no dropped column, no
  fill value, no id. A table made through the Rust API is there as one made through
  SQL is.
- **They are the transaction's own view**: a table it created is there before the
  commit, and one it dropped is gone.
- **They list themselves**: `system.tables` has a row for each of the five,
  `system.columns` one for each of their columns. A database with no tables still
  gives rows.
- **A read is not guarded.** Its rows are not checked at the commit: a transaction that
  read `system.indexes` and then wrote rows commits beside a change of schema it did
  not see. A transaction that reads a system table and then changes a schema is
  covered, since every change of schema conflicts with every other.
- **What a read costs**: `system.tables` reads the catalog; the other four read every
  table's schema record, at each read, and `system.statistics` each table's statistics
  record besides. A `WHERE` is applied to rows already made.
- **The order of the rows** is this build's: schema, then name, then position. A
  query with no `ORDER BY` promises none, but a `LIMIT` alone takes them in that order,
  which is a system table's row id order.
- **They join**, to each other and to the tables of the partition, read whole and held
  as any table without an index: `schema` is the empty string and not NULL for a table
  of the partition, so `c.schema = t.schema` matches it.

```rust
let mut tx = db.begin()?;
let columns = sql::execute(
    &mut tx,
    &sql::prepare(
        "SELECT t.name, count(c.name) FROM system.tables t JOIN system.columns c \
         ON c.schema = t.schema AND c.table_name = t.name \
         WHERE t.schema = '' GROUP BY t.name",
    )?,
    &params,
)?;
assert_eq!(columns.rows(), [[Value::text("users"), Value::Integer(2)]]);
drop(tx);
```

## 8. Transactions

- **A rejected commit is yours to run again**, from `begin`, every statement again,
  with `tables::worth_another_attempt`, as with the Rust API ([`tables.md`](tables.md),
  section 8). A `Prepared` is used again as it is.
- **Every schema statement conflicts with every other** committed since the
  transaction began, on any table: a serialization failure of the catalog
  (`tables::Rejection::Serialization { table: 0, .. }`). So an index's name checked
  against the transaction's base holds on the head. An `ALTER TABLE` is one, and a
  transaction that wrote rows of a table another commit altered since it began is a
  serialization failure of that table: run again, its statements plan against the new
  schema. A `DROP TABLE` of a table another commit altered, dropped or wrote rows of since
  then is a serialization failure of that table too, not of the catalog.
- **A statement sees the statements before it** in the transaction, and the rows the
  transaction wrote through the Rust API, and nobody sees them until the commit.
- **A query is not guarded at the commit**, as no read of `tables` is: a transaction
  that ran a query and then wrote commits beside a change it did not see.
- **A write's commit is the rows it wrote**, each in the log with the version it read,
  as the Rust API's. The merge refuses the commit if another commit wrote one of them
  meanwhile (a serialization failure of the row), or holds a unique key it wrote (a
  constraint violation). Nothing of the statement is logged.
- **The `WHERE` of a write is a read, and is not guarded**: a row another commit made
  match it is not written, and the commit merges all the same; a row another commit
  made fail it was still written by this one, so its commit is a serialization failure
  of the row. The source query of an `INSERT` is not guarded either.
- **A failure inside `tables`' own edits** (a block that could not be read, a write stopped
  part way) ends the transaction: every later statement on it, and its commit, is refused
  `Interrupted`, as with the Rust API (section 3, "Stopping a statement").

Both begin from the same head; A commits first, then B:

| A runs | B runs | B's commit |
| --- | --- | --- |
| `CREATE INDEX i ON t (a)` | `CREATE INDEX i ON u (a)` | Serialization failure, the catalog. Run again: `IndexExists` |
| `CREATE INDEX i ON t (a)` | `CREATE TABLE x (a INTEGER, CONSTRAINT i UNIQUE (a))` | The same |
| `CREATE TABLE x (a INTEGER UNIQUE)` | `CREATE INDEX x_a_key ON t (a)` | The same |
| `DROP INDEX i` | `DROP INDEX i` | Serialization failure, the catalog. Run again: `NoIndex` |
| `CREATE INDEX i ON t (a)` | `CREATE INDEX j ON u (a)` | Serialization failure, the catalog. Run again: created |
| `CREATE INDEX i ON t (a)` | Rows of `u` through the Rust API | Merged |
| `CREATE INDEX i ON t (a)` | `SELECT * FROM system.indexes`, then rows of `u` through the Rust API | Merged: B read no `i`, and its read is not guarded |
| `ALTER TABLE t ADD c INTEGER DEFAULT 5` | `INSERT INTO t VALUES (2)` | Serialization failure, table `t`. Run again: `Invalid`, the row has no value for `c` |
| `INSERT INTO t VALUES (1, 'x')` | `ALTER TABLE t ADD c INTEGER DEFAULT 5` | Merged: A's row reads 5 |
| `INSERT INTO t VALUES (2, 'y', 6)` | `ALTER TABLE t DROP b` | Merged |
| `ALTER TABLE t ADD c INTEGER` | `ALTER TABLE u ADD c INTEGER` | Serialization failure, the catalog. Run again: added |

And for writes, on a table `t (id INTEGER PRIMARY KEY, k TEXT UNIQUE, v INTEGER)` of
rows 1, 2 and 3:

| A runs | B runs | B's commit |
| --- | --- | --- |
| `INSERT INTO t ...` | `INSERT INTO t ...`, other keys | Merged |
| `UPDATE t SET v = 11 WHERE id = 1` | `UPDATE t SET v = 21 WHERE id = 2` | Merged |
| `UPDATE t SET v = 11 WHERE id = 1` | `UPDATE t SET k = 'z' WHERE id = 1` | Serialization failure, row 1 |
| `DELETE FROM t WHERE id = 1` | `UPDATE t SET v = 0 WHERE id = 1` | Serialization failure, row 1 |
| `DELETE FROM t WHERE k = 'a'` | `INSERT INTO t VALUES (4, 'a', 0)` | Refused at B's `INSERT`, `Duplicate`: B's tree still has the row |
| `UPDATE t SET id = id + 10` | `INSERT INTO t VALUES (12, 'd', 0)` | Constraint violation |
| `UPDATE t SET v = 99 WHERE id = 3` | `UPDATE t SET k = 'big' WHERE v > 50`: no row | Merged: B wrote nothing, and its `WHERE` is not guarded |
| `UPDATE t SET v = 0 WHERE id = 2` | `UPDATE t SET k = 'x' WHERE v = 20`: row 2 | Serialization failure, row 2 |
| `UPDATE t SET v = 11 WHERE id = 1` | `SELECT v FROM t WHERE id = 1`, then `UPDATE t SET v = 21 WHERE id = 2` | Merged: reads are not checked |

## 9. What it does not do

- `DEFAULT` as a default: an `INSERT` that leaves a column out takes NULL, whatever fill
  `ALTER TABLE ... ADD` gave it; and `CREATE TABLE`'s `DEFAULT`. `RETURNING`; a column
  that numbers itself; `INSERT OR ...`, `ON CONFLICT` and
  `REPLACE`; `UPDATE ... FROM`. A key is the application's to make ("Making keys",
  section 4).
- A write too large for memory: a statement holds every row it writes until it ends,
  and a `DELETE` reads the columns it names of every row it deletes, with their large
  values.
- More of several indexes: an `OR` nested in an arm, an `OR` taken out of the filter
  where every arm is answered whole, an `AND` weighed by a sample of where its parts
  meet, several indexes for a lookup or a read made when it opens, and more than four.
  An index read past more than one first column, a skip as a lookup's read, and a
  grouping by hops with a filter left, with `sum` or `avg`, or for a `SELECT DISTINCT`.
  An index that holds its columns' values, so that a read alone gives any column of it,
  where now it gives the first column's (of INTEGER, REAL or BOOLEAN) and those its
  points fix; a lookup's or a made read's column fixed by their points read alone; a
  read alone priced in a join and in a write; and a large value read in part by a
  function (a whole result's comes by reference, section 3). A choice
  by the size of a range on a table shorter than 1,000 rows, or of more than 8 ranges,
  or of a lookup's or a read made when it opens, a scan weighed against an index, and a
  way to turn picking off for one query. A count's two positions handed to the read, so
  that it does not search again, and a count kept across the statements that plan it
  again.
  A `LIKE` that leaves the filter, one with no wildcard read as a point, and a stem from
  a pattern that is not a constant, but an outer row's in a join. An index on a
  function of a column. A read in an index's order without a `LIMIT` but an index read
  alone, indexes in descending order, and a sort larger than memory. `NULLS FIRST` and
  `NULLS LAST`, a column's position in `ORDER BY` and `GROUP BY`, and `LIMIT a, b`.
  `REGEXP`, `||`, `%` and `CASE`.
- More of compounds: `INTERSECT` and `EXCEPT`, and `UNION DISTINCT` as a spelling;
  parenthesised arms, and with them an arm's own `ORDER BY` and `LIMIT` (a subquery in
  `FROM` does it); a column's position as a sort key (`ORDER BY 1`); a sort key that
  names a later arm's column, `t.a` or an item's expression as written, as SQLite takes
  them; an INTEGER across from a REAL made a REAL (PostgreSQL's way, as far as is known: not
  run here); the tail carried
  into the arms, each arm read in an index's order and merged, so that no arm is read
  whole; a `UNION ALL` in `FROM` merged into the query around it, each arm a block of
  it; a plain `UNION` that holds less (its rows hashed, not
  copied, larger than memory, or proved a `UNION ALL` by a rule wider than its arms'
  keys and constants); an estimate of the rows two arms of a plain `UNION` share;
  `VALUES` as an arm; `WITH`, and a recursive one.
- More of subqueries: a subquery made a join where an index answers its correlation on a
  table not analysed, or of several tables, or by a correlation that is no equality (a
  semi-join), a quantified comparison and a `NOT IN` over NULLs made one; a row subquery's results kept past its last, and a held table kept between a
  correlated subquery's runs; a subquery in `FROM` merged into a query run for each row
  where an index answers a range of a captured value, not an equality, and a
  condition that reads an outer value carried inside one; a subquery in `FROM` merged
  where its own rules would make it plain (a `DISTINCT` proved away), where an item that
  is no bare column is read past an outer join (an item NULL where its row was filled),
  where an item named holds a subquery, where it holds a join under an outer join or a
  `RIGHT JOIN`, or where it has a `LIMIT` and the query around only passes its rows on;
  the `LIMIT` of the query around carried into a subquery in `FROM`; a condition that can
  fail carried inside one; the columns of one that stays that nothing names left
  unmade; two alike made once; a grouping's key held to one value by its `WHERE` estimated
  as one group; a read made when it opens in an index's order; an uncorrelated `EXISTS`
  weighed by its estimated rows; where a correlated quantified comparison stops, for its
  cost; a subquery in `FROM` that
  names the query around a subquery it stands in, and `LATERAL`; an aggregate of the
  query around a subquery, as SQLite reads `(SELECT sum(a.x) FROM b)`; a correlated
  subquery as a range's value but a join's lookup's; `LIMIT (SELECT ...)`; a set, a subquery in `FROM` or a
  sort larger than memory; a list or an array after `ANY` or `ALL` (`x = ANY (1, 2)`, `x
  > ALL (?)`), and `x = ANY ((SELECT ...))`; `c = ALL (...)` read as a point; a
  quantified comparison's least and greatest from an index's ends with its rows'
  values not read, and under a `LIMIT` or a filter left; views.
- More of row values: `IS` between rows, and `(a, b) IS NULL`; `IN (VALUES (1, 2), ...)`;
  two subqueries of several columns compared, and one as an `IN`'s operand; a row
  subquery's first row taken, as SQLite takes it; a row bound or row points from a value
  known later (an outer column, a captured value, a subquery's row); an upper row bound
  out of the filter; a row bound on an index of the row's columns in another order, or
  over columns of two directions; a quantified comparison of rows as a bound; a row as a
  value (a select item, a sort key, a key, an argument).
- More of joins: `FULL JOIN`, `USING`, `NATURAL`, a parenthesised join, `UPDATE ...
  FROM` and `DELETE ... USING`, and a test of equality that takes two NULLs as equal;
  a key of a held table by a bound (`a.x < b.y`) or by a hash, so that a join by
  another comparison than `=` with no index on its column tries every pair; a table
  moved across a `RIGHT` join; lookups kept by guessed values, and a batch of a lookup of
  many rows a value, across an outer join's group, or of loops read in their keys'
  order; a join's `ORDER BY` read in an index's order with no `LIMIT`; an
  outer join made an inner one by a conjunct inside another group; a join dropped where
  its duplicates do not show (under a `SELECT DISTINCT`, an `EXISTS`), or an inner one; a
  join through the order of two indexes; and a way to fix a
  plan from SQL, but `CROSS JOIN`.
- More of grouping: `count` with a filter left from an index, and an index that answers
  `min` and `max` under several points; SQLite's row for several `min` and `max`; a refusal of
  a column that is not grouped; a `HAVING`
  over keys moved by a rule of its forms beyond a column compared with constants, and
  a join's; a grouping proved away (a `GROUP BY` of a key); more aggregates (`total`,
  `group_concat`, a variance, `count(DISTINCT a, b)`, `FILTER`), ones an application
  adds, window functions, `ROLLUP`, `CUBE` and `GROUPING SETS`; a grouping larger than
  memory.
- More functions: a function that makes a key or reads a clock or a random number,
  functions an application adds, a number of digits for `round`, `sign`, `power`,
  `sqrt`, `least`, `greatest`, `hex`, `typeof`, `lower` and `upper` past ASCII, dates.
- More of the estimate: a cost for every form of expression, and a filter's cheapest
  conjunct evaluated first (its conjuncts are evaluated as written); a sort's and a
  grouping's cost; and a count as the share of a conjunct left in the filter.
- More of statistics (`docs/sql-statistics-plan.md`, section 15): statistics kept by each
  write, or that say they are old, or an analysis the layer starts itself; a sample or a
  histogram of an index's values, for a skewed column whose value is not known when the
  plan is made (half a table of one value is weighed by the mean); an analysis that does
  not hold the indexed columns in memory; the values of a column no index starts with; a
  row's mean size; a lookup's and a made read's index chosen by statistics; `ANALYZE` of
  an index or a schema, as SQLite takes.
- More of `ALTER TABLE`: `RENAME TO` and `RENAME COLUMN`, `ADD CONSTRAINT`, `ALTER
  COLUMN`, several actions in one statement and `IF [NOT] EXISTS`; a `UNIQUE` or
  `PRIMARY KEY` column added with its index in one statement; a column's fill shown in
  `system.columns`; a dropped column's space taken back before each row is written
  again. Views, `CHECK` and foreign keys.
- Dropping a constraint: nothing drops a primary key's or a unique key's index short of
  dropping the table, and so a column a key names cannot be dropped through SQL.
- A plan made without values and kept across them: a parameter takes its value's
  type when the plan is made.
- More of `EXPLAIN`: the lengths the planner read and the orders it weighed in its text
  (`EXPLAIN ESTIMATE` writes each read's rows and cost); `EXPLAIN ANALYZE`, the statement
  run with what each read did; the plan, and its numbers, as rows of columns for a tool
  to read, and
  SQLite's `EXPLAIN QUERY PLAN`; a plan made without values, a parameter shown as `?`; a
  call that runs a plan `create_plan` made; a name written in quotes where it is a
  reserved word, so that every line of an expression parses.
- Running on a `tables::View`, a session that owns its transaction, or a result read as
  you go: a result is held whole in memory.
- Choosing an index's form of slots.
- More of stopping: a commit stopped, and the sort inside an index build; a limit on the
  memory a write, an index build and `ANALYZE` take inside `tables`; a savepoint, so that a
  write stopped part way need not end its transaction.

## 10. Rules to keep

1. Begin and commit the transaction yourself; drop it to roll back.
2. Run a rejected commit again from `begin`, with `tables::worth_another_attempt`.
3. Give each parameter a value of the type it is compared or computed with, and no
   value that no parameter uses: a `Value::Null` for a NULL.
4. Read the schema through the system tables or `tables::Tx::table`, not through a
   `Plan`: a plan's contents are not part of the API.
5. Name a key with `CONSTRAINT` when its invented name would be long, or when you will
   look it up by name.
6. Write `COLLATE` to compare two TEXT columns of different collations, and `CAST` to
   compare values of two types other than an INTEGER and a REAL.
7. Do not rely on the order of rows without an `ORDER BY`, nor on the order of rows
   that tie in every key, nor on which operand's or row's error a statement raises.
   With a `LIMIT` and no `ORDER BY` the rows are those of lowest row id, which is not
   their age.
8. Make your keys yourself, apart from the database, or keep a counter in a row; not
   `max(id) + 1`.
9. Store a value of its column's type: `CAST` an INTEGER for a REAL column.
10. Name a unique column as the last sort key wherever the rows must be the same every
    time, and above all for an `UPDATE` or a `DELETE` with a `LIMIT`.
11. Mind a column's collation in a `LIKE`: on a `nocase` column it ignores ASCII case,
    and on a `binary` one it does not; write `COLLATE` to choose. Write `COLLATE` after a
    function's TEXT result to compare it by anything but `binary`.
12. Mind which row a column beside an aggregate comes from: the row of the one `min` or
    `max`, or else the group's first row; with two of them, not the second's. Group by
    the column, or take it with an aggregate, when it must be the group's own.
13. Write `coalesce(sum(x), 0)` where no rows must give 0: `sum` over no value is NULL.
14. Mind a key's collation: `GROUP BY name` and `DISTINCT name` on a `nocase` column
    make `Ann` and `ANN` one, shown in the spelling of the first row; write `COLLATE
    binary` to keep them apart.
15. Write an `ORDER BY` wherever a join's rows must come in an order: the planner
    chooses the order of the loops, and it changes as the tables grow.
16. Index the joined column of a large table: with none, a join holds the whole table in
    memory and keys it by an equality, and by any other comparison tries every pair.
17. Put a condition on an outer join's table in its `ON` to keep the rows that match
    nothing, and in the `WHERE` to drop them.
18. Write `CROSS JOIN` to fix the order of two tables by hand.
19. Give a table joined to itself an alias, and qualify a column two sources have.
20. Index the column a correlated subquery compares with the query around it
    (`o.user_id = u.id`): with none, each run scans the table.
21. Mind `NOT IN` and NULL: `x NOT IN (SELECT c ...)` keeps no row once `c` gives a NULL;
    write `WHERE c IS NOT NULL` inside, or `NOT EXISTS`.
22. Give a scalar subquery that can find several rows a `LIMIT 1`, with an `ORDER BY`
    that says which row: of more than one it is an error.
23. Write the join yourself where the order of the tables matters: a subquery is run as
    written, for each row that reaches it, and not reordered.
24. Mind `ALL` over no rows: `x > ALL (SELECT ...)` is TRUE for every row when the
    subquery finds nothing, a NULL `x` included. Add a test of the subquery's rows where
    that must keep none.
25. Mind `ALL` and `<> ALL` over a NULL: once the subquery gives a NULL, `x > ALL` and
    `x <> ALL` (`NOT IN`) keep no row; write `WHERE c IS NOT NULL` inside.
26. Mind `<> ANY`: it is not `NOT IN`, but TRUE where some value differs from `x`. Write
    `<> ALL` or `NOT IN` for "none of them".
27. Mind a NULL in a row value: `(a, b) < (3, 4)` is NULL for the row (3, NULL) and TRUE
    for (1, NULL), the first pair that is not equal deciding it; `(a, b) = (1, 2)` is
    FALSE for (2, NULL).
28. Mind `NOT IN` of rows: `(a, b) NOT IN (...)` keeps a row only where every row of the
    list or the subquery differs from it in a pair where neither is NULL.
29. Page by a row bound with an `ORDER BY` of the index's columns and a `LIMIT`: `WHERE
    (placed, id) > (?, ?) ORDER BY placed, id LIMIT n`, on an index on `(placed, id)`,
    with a unique column last, reads each page in the index's order. It needs both, as
    any read in an index's order does.
30. Cut an arm of a `UNION` with a subquery in `FROM`: an arm takes no `ORDER BY` and no
    `LIMIT` of its own.
31. Write `UNION ALL` where the arms cannot share a row: a plain `UNION` holds every row
    it gives, a copy each, to compare the next with.
32. Write a `CAST` or a `COLLATE` where the arms of a `UNION` disagree: a column takes one
    type and one collation across its arms, under `UNION ALL` too. And write an `ORDER
    BY` wherever its rows must come in an order, or a `LIMIT` must take the same rows
    every time.
33. Name the columns you need, not `*`: a read takes only the columns a statement names,
    passes over a large value no expression names, and reads an index alone where its
    entries give every column named.
34. `ANALYZE` a table whose joined values repeat, or that a large join looks up: a lookup
    is kept by its values, and a grouping or a read past a first column is weighed, only
    on numbers the planner knows; on a table not analysed they are guessed or tried on
    trial.
35. Give a column `ALTER TABLE ... ADD` adds a `DEFAULT` for the rows before it, and
    still give it a value in each `INSERT` after: its `DEFAULT` fills the rows written
    before it, and is not a default.
36. Run a statement someone waits for with `execute_with`, so that it can be stopped; and
    after `Error::Stopped`, or any other error of a write, ask `tx.is_ended()` before going
    on with the transaction.
