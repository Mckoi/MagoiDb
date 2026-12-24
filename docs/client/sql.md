# Client guide: SQL

`magoidb::sql` runs SQL on a transaction of a `tables` partition ([`tables.md`](tables.md)). It supports the following statements:

- **Five schema statements:** `CREATE TABLE`, `DROP TABLE`, `ALTER TABLE` (`ADD` and `DROP` of a column), `CREATE INDEX` and `DROP INDEX`.
- **`ANALYZE`**, which collects statistics on a table for the planner (section 4).
- **Queries**, of the form `SELECT [DISTINCT] <items> FROM <sources> [WHERE <expression>] [GROUP BY <keys>] [HAVING <expression>] [ORDER BY <keys>] [LIMIT <count> [OFFSET <offset>]]`. A query reads tables of the partition and system tables (which present the schema as rows). Several sources can be joined with a comma, `CROSS JOIN`, `JOIN`, `LEFT JOIN` and `RIGHT JOIN` (section 4, "Joins"). The five aggregates are `count`, `sum`, `avg`, `min` and `max`.
- **Three writes:** `INSERT`, `UPDATE` and `DELETE`, each on one table of the partition. `UPDATE` and `DELETE` accept the same `ORDER BY` and `LIMIT` as a query.

Expressions support seventeen scalar functions and `LIKE` (sections 5.8 to 5.10), and subqueries: a query used as a value, under `EXISTS`, after `IN`, and in `FROM` in place of a table (section 4, "Subqueries").

**How rows are read.** In summary (section 4, "Reading through an index", has the details):

- A query, an `UPDATE` or a `DELETE` whose `WHERE` compares an indexed column with a constant, or matches the column against a pattern that starts with literal text, reads through that index.
- A statement whose `ORDER BY` is satisfied by an index's order, and which has a `LIMIT`, can read in that index's order and stop early.
- An `OR` or an `AND` of conditions on several indexes can read all of those indexes.
- An index can be read past a first column that the `WHERE` does not constrain.
- An index whose entries contain every column the query names is read alone, without reading any rows (an index-only scan).
- Any other statement reads its whole table, and only the columns it names.
- When two indexes could serve a statement, a rule picks one. Where counting the rows in each index's ranges costs a quarter of the table's length or less, the counts pick the cheaper index instead, weighing an index whose order satisfies the `ORDER BY` alongside them. The statistics of an analysed table are used the same way.
- `count(*)`, `min` and `max` can be answered from an index's length and its first and last entries, and a `GROUP BY` from hops along an index (section 4, "Aggregate queries").
- Before the read is chosen, the statement's conditions are rewritten: an `OR` of points of one column becomes an `IN`, a factor common to every arm of an `OR` is taken out, a condition is inferred through an equality of two columns, and a `HAVING` on a grouping key becomes a condition of the `WHERE` (section 4, "Reading through an index").

**`EXPLAIN`.** `EXPLAIN` placed before any supported statement returns that statement's plan as text, one row per line, and runs nothing. `EXPLAIN ESTIMATE` returns the same plan with the planner's estimate of each read and each block: its rows and its cost (section 4, "`EXPLAIN`").

Every other statement parses and is rejected. The calls of `tables.md` can be used alongside SQL, in the same transaction if you wish.

The rustdoc in `src/sql.rs` and `src/sql/` is the reference for each call. The design is in `docs/sql-layer-plan.md`, `docs/sql-expressions-plan.md`, `docs/index-picking-plan.md`, `docs/sql-writes-plan.md`, `docs/sql-order-limit-plan.md`, `docs/sql-functions-plan.md`, `docs/sql-aggregates-plan.md`, `docs/sql-joins-plan.md`, `docs/sql-subqueries-plan.md`, `docs/sql-conditions-plan.md` and `docs/sql-estimate-plan.md`. The dialect the parser accepts is described in `docs/sqlparse.md`.

How the examples in this guide were checked is recorded in [About the examples](#about-the-examples) at the end.

## 1. The model

- **A statement is prepared once and run in a transaction.** `sql::prepare` parses the text and reads no schema, so a `Prepared` statement can run in any transaction of any `tables` partition, any number of times. `sql::execute` plans the statement against the transaction it is given, then runs the plan in that transaction.
- **The transaction is yours.** You begin it with `tables::Db::begin` and commit it with `tables::Tx::commit`; `execute` does neither. Several statements, and calls of the Rust API, can run in one transaction, and all of them commit together or not at all. `COMMIT` and `ROLLBACK` are rejected: to roll back, drop the transaction.
- **A statement that is rejected changes nothing**, and the transaction remains usable. Every name is resolved, and everything the planner checks is checked, before the first edit; each `tables` call also checks its own preconditions before it edits. A write of many rows keeps this guarantee too: it **gathers, then applies**. It first reads every row it needs and evaluates every expression, editing nothing. Then it makes one batch call on `tables` (`insert_rows`, `update_rows`, `delete_rows`), which checks every row, and each unique key as the statement would leave the table, before its first edit. Only a failure inside `tables`' own edits (a block that could not be read, or a write stopped part way through) ends the transaction, as with the Rust API (section 8).
- **A schema statement is one call on `tables`**: `create_table`, `drop_table`, `add_column`, `drop_column`, `create_index` or `drop_index`. Its costs, limits and conflicts are those described in `tables.md`, sections 6 and 9.
- **A write is one batch call**, and it writes exactly what the same rows written one call at a time would write. Its conflicts and its rules (`BuildWithRows`, leases of row ids) are those of the Rust API.
- **A query reads through an index, or reads its whole table.** If its `WHERE` compares a column with a constant in a way that an index of the table can answer, the query reads the rows in ranges of that index (`tables::Tx::index_range`). The index is picked by a rule from the schema alone, or by cost where the planner has numbers; in some cases several indexes are read and their row ids intersected or united. Otherwise the query reads every row, with `tables::Tx::rows`. In either case:
  - It reads only the columns the statement names (`tables::Tx::get_of`, `rows_of`), and where an index's entries contain all of them, it reads the index alone (`tables::Tx::index_entries`).
  - It keeps the rows for which its `WHERE` is TRUE, sorts them by its `ORDER BY`, cuts them to its `LIMIT`, and builds a result row from the select items for each row it keeps.
  - Both ways return the same rows (section 4, "Reading through an index").

  An `UPDATE` and a `DELETE` read their rows the same way.
- **A join reads its tables as nested loops**, in an order the planner chooses from an estimate based on the tables' lengths. The first table is read as a single-table query would read it. Each later table is either looked up through an index for each outer row, or materialized in memory and searched by the columns an equality joins it on (section 4, "Joins").
- **Types are strict and settled when the plan is made** (section 5). Nothing is converted implicitly: `int_col = '12'` and `WHERE 1` are rejected before any row is read, and `CAST` is the only conversion.
- **The system tables** of the schema `system` present the transaction's schemas as rows (section 7). Nothing is stored for them, and they cannot be written.

## 2. Quick start

```rust
use magoidb::engine::{LocalConfig, Engine, TreeCaps};
use magoidb::model::{self, tables};
use magoidb::model::tables::{Type, Value};
use magoidb::sql::{self, Params};

let config = LocalConfig {
    registry: model::registry(),
    ..LocalConfig::default()
};
let engine = Engine::local("data", config)?;
engine.create_partition("shop", tables::KIND, TreeCaps::DEFAULT)?;
let db = tables::Db::new(&engine.partition("shop")?)?;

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

`name = ?` compares using the column's collation, `nocase`, so `'ANN'` finds `Ann`. The row is read through the unique key's index, `users_name_key`.

## 3. The calls

| Call | What it does |
| --- | --- |
| `sql::prepare(text)` | Parses one statement, optionally terminated by `;`, and returns a `Prepared`. Returns `Error::Parse` if the text does not parse, and no other error. |
| `Prepared::sql()` | Returns the text the statement was prepared from. A `Prepared` is `Clone` and holds no reference to a database. |
| `Prepared::by_reference()` | Returns the same statement, but its result gives large BLOB values as `Value::Stored` references, without reading them, where it can ("Large values", below). |
| `Params::new()`, `Params::positional(values)`, `.named(name, value)` | The values of a statement's parameters: positional values for `?` and `?N`, and named values by the parameter's whole name (`":a"`). Each parameter takes its value, and the value's type, when the plan is made (section 5.7). A parameter with no value, and a value that no parameter uses, are `Error::Parameter`. |
| `sql::execute(&mut tx, &prepared, &params)` | Plans the statement against `tx` and runs it there. Returns a `ResultSet`. For `EXPLAIN <statement>`, returns the statement's plan as text, one row per line, and runs nothing; for `EXPLAIN ESTIMATE <statement>`, the same with the planner's numbers (section 4, "`EXPLAIN`"). |
| `sql::execute_with(&mut tx, &prepared, &params, &limits)` | Like `execute`, but another thread can stop it, and it stops itself when it exceeds a limit on what it holds ("Stopping a statement", below). |
| `sql::create_plan(&tx, &prepared, &params)` | Returns the `Plan` that `execute` would run, made but not run: every rejection the planner makes, with no row read and nothing edited. What it reads besides the schemas is listed below the table. |
| `ResultSet` | `columns()` (the names), `types()` (each column's `Option<tables::Type>`), `rows()` (each a `Vec<Value>`), `into_rows()` (the rows, taken by value), `len()`, `is_empty()`, `rows_changed()`. A `ResultSet` is owned, so you can commit while holding it. A schema statement returns no columns, no rows and 0 rows changed, whether or not it did anything. A query changes 0 rows. A write returns no columns and no rows, and `rows_changed()` is the number of rows it inserted, updated or deleted. |

**What `create_plan` reads.** Besides the schemas, `create_plan` reads tables' lengths, one `Tx::index_len` call per table, for:

- each table of a join;
- the table of a subquery's single-table block;
- a table with two reads to weigh: two indexes that could read a query's or a write's conditions; or one index that could read them and an index whose order satisfies the `ORDER BY` and `LIMIT`, read whole (the same index or another); or one index that could read them and also satisfies the order, weighed reading in its order against itself followed by a sort;
- the tables of a query with a correlated subquery that an index answers, or whose outer columns are not a key (`docs/sql-heuristics-plan.md`, section 8);
- a table read by a read made when it opens (a read whose ranges are made when it opens, from a value known only then; section 4, "Reading through an index") whose index satisfies an `ORDER BY` under a `LIMIT`, and a table whose `WHERE` no index serves where an index satisfies the first of its sort keys (`docs/sql-ordered-reads-plan.md`, sections 8 and 9);
- a table whose `WHERE` could be read through several indexes, or through an index read past its first column, where nothing listed above has already read its length; and a table whose `GROUP BY` an index could answer by hops (`docs/sql-new-reads-plan.md`, sections 10 to 12);
- under `EXPLAIN ESTIMATE`, every table.

Beside each length, `create_plan` reads the table's statistics (`Tx::statistics`, one record read whole, `None` for a table never analysed; section 4, "`ANALYZE`"). Where a count costs a quarter of the table's length or less, and the table is picked by cost or estimated, it also counts the ranges an index would read, or each arm of an `OR` read through several indexes (`Tx::index_count`, which searches the index and can read the rows a search compares with; `tables.md` section 5; section 4, "Reading through an index").

A statement of one table with no subquery and no two reads to weigh reads none of these. That is: at most one index could read its conditions; no index is read whole for its `ORDER BY` and `LIMIT` beside it, and the index that could read its conditions does not satisfy them itself; no `OR` could be read through several indexes; no index could be read past its first column; and no grouping could be answered by an index's hops.

A `Plan`'s `Display` form is its text: the lines an `EXPLAIN` of the statement returns, joined by line feeds (`plan.to_string()`). Its `Debug` form shows what the plan holds, including the index a query reads (section 4). The plan of an `EXPLAIN` is its statement's plan, marked as such: its text is the statement's text, and for `EXPLAIN ESTIMATE` the text with the numbers.

`execute`, `execute_with` and `create_plan` are generic over the connector, as `tables::Tx` is.

**`sql::Error`:**

| Variant | When |
| --- | --- |
| `Parse(ParseError)` | The text does not parse. Returned by `prepare` only. |
| `Unsupported { what, span }` | The statement parses, but the layer does not run it, or does not run a part of it. `span` is the unsupported part's span; it is `None` for a whole statement and for a part that has no span of its own. |
| `Name { kind, name, span }` | A name that cannot be used, as written, with its span. `kind` is a `NameError`: `NoTable`, `TableExists`, `NoIndex`, `IndexExists`, `NoColumn`, `DuplicateColumn`, `NoCollation`, `NoSchema`, `NoFunction` (a function the layer does not know), or `Ambiguous`. |
| `Invalid { what, span }` | A statement that contradicts itself, or asks for something the layer rejects. The cases are listed below the table. |
| `Type { what, found, span }` | An expression of the wrong type, found when the plan is made. `what` says what was expected (`` `=` takes two values of one type ``, `a value for a REAL column`). `found` lists the types of the operands examined, with `None` for an untyped NULL. The span is the one wrong operand's when only one is wrong, and the whole form's when two operands disagree. |
| `Evaluation { what, span }` | A value that cannot be computed, found when a row reaches it; or, for a `LIMIT`, an `OFFSET` or an `ALTER TABLE`'s `DEFAULT`, when the plan is made. The cases are listed below the table. The span is the form's: a call's, or a `LIKE`'s. |
| `Parameter { kind, name, span }` | `kind` is a `ParameterError`: `NoValue`, a parameter of the statement with no value, at its span; or `Unused`, a value that no parameter uses, with no span. `name` is the parameter as numbered or named, such as `?2` or `:a`. |
| `Db(engine::Error)` | An error returned by `tables` or the layers below. The cases are listed below the table. None has a span. `tables::Error::of(&err)` extracts the model's own error. |
| `Stopped(StopReason)` | The statement's stop flag was set (below): `Cancelled`, `TimedOut`, `Closing`, `Memory` or `ResultTooLong`. Returned by `execute_with`, or by `execute` inside `tables::Tx::stoppable`. |

**`Invalid` cases:**

- a second primary key;
- a `COLLATE` on a column that is not TEXT, or given twice;
- a key that names a column twice;
- an invented index name over 255 bytes;
- a change to the schema `system`, including a write to a system table;
- `ANALYZE` of a system table;
- `DROP INDEX` of a constraint's index;
- two collations in one comparison or `LIKE`;
- `*` or `DISTINCT` in a call of a scalar function;
- `*` in an aggregate that is not `count`;
- a call with a different number of arguments than its function takes;
- an aggregate where none may stand, or an alias of an aggregate there (section 5.10);
- a `HAVING` on a query that groups nothing;
- a row of `VALUES`, or a source query, without a value for each column;
- a column list that leaves out a NOT NULL column;
- a `LIMIT` or an `OFFSET` that is below zero or NULL;
- an upload anywhere other than as a stored value;
- for `ALTER TABLE`: a NOT NULL column added with no fill value or with a NULL fill value, a `DEFAULT` given twice or over 255 bytes, and a `DROP` of a column that an index names or of a table's last column.

**`Evaluation` cases:**

- `integer overflow` (including a `sum`, when its group ends);
- `division by zero`;
- a cast whose value does not convert;
- a function's own errors (`a negative length`, `a value too long`);
- a `LIKE`'s escape (`a LIKE escape that is not one character`, `a LIKE pattern that ends in its escape`);
- a `LIKE` of constants too long to evaluate in a `LIMIT`, an `OFFSET` or a `DEFAULT` (section 5.8).

**`Db` cases:**

- a name over 255 bytes;
- too many columns;
- a unique key that existing rows violate;
- `BuildWithRows`;
- a block that could not be read;
- for a write:
  - a NULL for a NOT NULL column (`NotNull`, naming the column);
  - a key already held by a row the statement does not change (`Duplicate`, naming that row's id);
  - a key that two rows of the statement would both take (`DuplicateRows`, naming their positions among the rows the statement writes, counted from 0: for an `INSERT`, its rows in order; for an `UPDATE`, the rows in the order its read returned them, which is not guaranteed and names no row);
  - a row too long (`RowTooLong`);
  - a lease of row ids in doubt (`LeaseInDoubt`).

A span is a byte range of the statement text (`sql::Span`, the parser's type). An error prints as the parser's errors do, with the byte offset it starts at. `sql::ParseError` and `sql::Span` are re-exports of the parser's types, so an application does not need to name anything in `sqlparse`.

```rust
use magoidb::sql::{Error, NameError};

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

A BLOB that should not be held in memory is uploaded first (`tables::Db::upload`, [`tables.md`](tables.md), section 4) and then passed as a parameter:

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

- **An upload can only be stored.** It must be the whole value of a column in `VALUES` or `SET`, for a BLOB column that no index names. Anywhere else it is rejected with `Invalid`, since the value would have to be in memory. An upload that started more than 24 hours ago is rejected with `Db(engine::Error::UploadExpired)` while leaving the transaction open and usable ([`tables.md`](tables.md), section 4).
- **`by_reference`** makes a query return each large value of a BLOB column (one over 255 bytes, or stored by an upload) as a reference. `Tx::open_stored` can read the reference until the transaction writes the row or ends. A value is returned by reference only for a column that the query names as a plain select item and nowhere else, in a query that reads one table and has no `DISTINCT`, grouping or compound. A column the query does more with, and every column of any other query, is loaded whole, as without `by_reference`. `EXPLAIN` marks such a column `by reference`.
- **`Tx::set_most_loaded`** makes a statement that would load a longer value fail with `tables::Error::ValueTooLong`, before it reads a byte of that value.

### Stopping a statement

A statement run by `execute` runs to its end, however long that takes. `execute_with` takes a `Limits` with three fields:

- `stop`: a `StopFlag` that any thread may set at any time;
- `memory`: the maximum number of bytes of rows the statement may hold at a time;
- `result`: the maximum number of bytes a query's result may take.

`Limits::default()` has a flag of its own and no limits.

```rust
use magoidb::engine::StopReason;
use magoidb::sql::Limits;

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

- **A stopped statement has changed nothing, or its transaction has ended.** A query, and a write stopped before it wrote anything, leave the transaction as it was, and the same statement can be run again in it. A write stopped part way through its writes ends the transaction: `tx.is_ended()` is true, and every later statement and call on the transaction, including its commit, is rejected (`tables::Error::Interrupted`, inside `Error::Db`). Drop the transaction and begin again.
- **A flag belongs to one statement.** It is never cleared, and the first reason given is kept. A flag set before the statement starts stops it at once; a flag set after the statement has ended does nothing. Any error encountered while the flag is set is reported as `Stopped`.
- **Time limits are the caller's responsibility**: nothing here reads a clock. To impose a timeout, set `TimedOut` from another thread when the time is up.
- **Counted in `memory`**:
  - the rows of a result, of a sort, of groups and of what their `DISTINCT` aggregates keep, of a `SELECT DISTINCT`, of a plain `UNION`, of a subquery in `FROM` that is held (and a join's copy of those rows; one read as its rows are made holds none: section 4, "Subqueries"), of an `IN`'s set, and the rows a write gathers, each value at a fixed size plus a TEXT's or a BLOB's bytes;
  - the entries of an index read in place of its table's rows.

  A `LIMIT` with no `ORDER BY` holds no row of its own: each row of its window is passed on as it is read. The rows a sort or a grouping has made are counted until each is taken.
- **Not counted in `memory`**: a join's tables materialized in memory, which have the 64 MiB limit of section 4; the transaction's own edits; the row ids an index returns; and the copies of rows that a write, an index build and `ANALYZE` make inside `tables`.
- **How soon a statement stops**: usually within a tenth of a second; a sort of a million rows took up to 0.6 s to end, on the laptop server. These do not check the flag: a commit; the sort inside an index build (a second or more for a million rows of TEXT); a read of a block whose servers do not answer (30 s in the default shape, worked out and not run: the read asks each of the block's three copies in each of two rounds, and waits up to `Settings::block_client`'s `request_timeout`, 5 s by default, for each answer); a lease of row ids; and a sort of rows already held, such as an `IN`'s set.

## 4. The statements

Any statement or part of a statement that is not listed in this section is rejected with `Unsupported`, which carries the span of the rejected text.

**`SELECT [DISTINCT | ALL] item, ... FROM source [join ...], ... [WHERE expression] [GROUP BY key, ...] [HAVING expression] [ORDER BY key [ASC | DESC], ...] [LIMIT count [OFFSET offset]]`**

Here a source is `[system.]table [[AS] alias]` or `(query) [AS] alias`, and a join is one of `[INNER] JOIN source ON expression`, `LEFT [OUTER] JOIN source ON expression`, `RIGHT [OUTER] JOIN source ON expression` or `CROSS JOIN source`.

| Part | What it does |
| --- | --- |
| `*` | Every column of the table, in column order. For a join, every column of each source, with the sources in the order written. |
| `t.*` | The columns of the source that is referred to as `t`. |
| `expression [[AS] alias]` | A result column. Expressions are described in section 5. |
| `FROM table` | A table of the partition. With the qualifier `system`, a system table (section 7); any other qualifier is rejected with `NoSchema`. A name with no qualifier never finds a system table. |
| `FROM (query) alias` | A subquery in `FROM`: the rows of its query, under its alias. The alias is required ("Subqueries", below). |
| `AS alias` | The name by which expressions refer to the table, in place of its own name. After `FROM users u`, `users.id` is rejected with `NoTable`. Without an alias, the table is referred to by its stored name (`tables` for `system.tables`). |
| `, source`, `CROSS JOIN source` | A join with no condition ("Joins", below). |
| `JOIN source ON expression` | A join on the `ON` condition, which must be a BOOLEAN. `INNER JOIN` is the same. |
| `LEFT JOIN`, `RIGHT JOIN` | An outer join: rows that match nothing are kept, with NULLs for the other side. `OUTER` may be written. |
| `WHERE expression` | Keeps a row for which the expression is TRUE, and drops a row for which it is FALSE or NULL. The expression must be a BOOLEAN; otherwise the statement is rejected with `Type`. |
| `GROUP BY key, ...` | Collects the rows the `WHERE` keeps into groups, and gives one result row per group ("Aggregate queries", below). |
| `HAVING expression` | Keeps a group for which the expression is TRUE. The expression must be a BOOLEAN (otherwise `Type`), and is allowed only on an aggregate query. |
| `DISTINCT` | Returns each set of equal result rows only once ("`SELECT DISTINCT`", below). `ALL` is the default, written out. |
| `ORDER BY key [ASC \| DESC], ...` | Sorts the rows the `WHERE` keeps by each key in turn, from left to right ("Sorting and the window", below). A key is `ASC` unless `DESC` is written. |
| `LIMIT count` | Keeps at most `count` rows. `count` is an INTEGER constant, zero or greater. |
| `OFFSET offset` | Drops the first `offset` rows before the `LIMIT` counts. `offset` is an INTEGER constant, zero or greater, and is allowed only after a `LIMIT`. |

- **Finding a column.** A column name is resolved among the table's columns by the rule of names (section 6). For `t.c`, `t` is first checked against the name by which the table is referred to.
- **Select item aliases.** A select item's alias names the result column. A bare name with no qualifier that matches no column resolves to a select item's alias in the `WHERE`, in an `ON`, in a key of the `GROUP BY`, in the `HAVING`, and in a sort key. (In each of these places a column is found first, except where the name is a whole sort key, where the alias is found first; see "Sorting and the window" and "Aggregate queries".) For example, `SELECT price * 2 AS p FROM t WHERE p > 10` runs: the item's expression is substituted for `p`, and the query reads through an index as `price * 2 > 10` would.
  - An alias is not visible to another select item, to a `LIMIT` or to an `OFFSET` (`NoColumn`).
  - A name that matches two aliases is rejected with `Ambiguous`.
  - The alias of an item that contains an aggregate is rejected with `Invalid` in a `WHERE` and in an `ON`, with the same error text as an aggregate written directly in that place.
  - The item's expression is evaluated for the `WHERE`, and again for the result.
- **Result column names.** A result column that is a column is named by the column's stored name (`SELECT NAME` gives `name`). An item with `AS` is named by its alias, exactly as written. Any other expression is named by its text in the statement, parentheses included (`age + 1`, `(age + 1)`, `CAST(id AS TEXT)`). Two result columns can have the same name.
- **Result column types.** Each result column has the type of its expression, or no type for an untyped NULL (`SELECT NULL`). Every value in the column is of that type or NULL. A compound query's result columns are those of its first arm, and each column has one type across all arms ("`UNION` and `UNION ALL`", below).
- **Rejected forms.** The following are rejected with `Unsupported`:
  - `FULL JOIN`;
  - a column's position used as a sort key or as a key of a `GROUP BY` (`ORDER BY 2`, `GROUP BY 1`);
  - `REGEXP`, including inside a function call's arguments, an aggregate's arguments, a `LIKE` or a subquery;
  - a subquery in a `LIMIT` or an `OFFSET`.

  The following are rejected with `Invalid`: an aggregate in a place where no aggregate may stand (section 5.10), and a `HAVING` on a query that groups nothing.
- **The order of rejections.** When a statement has several faults, the one reported is the first found in this order:
  1. The parts of the query, in the order written. In `FROM`, this means each source's table (a subquery there is checked whole, in its place), and then the source's kind of join.
  2. The forms of its expressions, in the order written: the select items', each `ON`'s, the `WHERE`'s, the `GROUP BY`'s, the `HAVING`'s, the sort keys', the `LIMIT`'s and the `OFFSET`'s. A column's position used as a key, and an aggregate where none may stand, are each met in their place among these. A subquery is checked whole (its parts, then its forms) at the point where the walk over the expressions meets it. Steps 1 and 2 happen before any name is looked up.
  3. Every table, from left to right (a subquery in `FROM` is planned whole, in its place), and then two sources with the same name.
  4. The select items, each `ON`, the `WHERE`, each key of the `GROUP BY`, the `HAVING` and each sort key, from left to right, with a subquery planned whole where it stands: the first name that finds nothing (a function name is checked along with the column names), and a parameter with no value or with a value of the wrong type.
  5. The `LIMIT` and the `OFFSET`.
  6. Last, a supplied value that no parameter used.

  So `SELECT f(a) FROM nope` and `SELECT count(a) FROM nope` are rejected with `NoTable`; `SELECT a FROM nope WHERE count(a) > 1` is rejected for the aggregate in the `WHERE`; and `SELECT nope FROM t WHERE EXISTS (SELECT 1 FROM nothere)` is rejected with `NoColumn`. The order for a compound query is given in "`UNION` and `UNION ALL`", below.
- **What a query costs.** A query that reads by a scan costs one read of the table's schema, then every one of the table's rows, plus the record of each large value in a column the query names. A large-value column that no expression names is skipped, and its record is not read (see "Only the columns named" in "Reading through an index"). A query that reads through an index costs what "Reading through an index", below, says. A system table costs what section 7 says. The result is held in memory, every row of it.
- **The order of the rows.**
  - **With an `ORDER BY`**, rows come in the order of its keys. Rows that tie in every key come in no promised order.
  - **With a `LIMIT` and no `ORDER BY`**, rows come in row id order: the query returns the rows of lowest id that the `WHERE` keeps, whether it reads by a scan or through an index.
  - **With neither**, no order is promised. A scan returns the rows in row id order. A query through an index returns them in the index's order or in row id order, depending on how many rows it found, so the same query can change its order as the table grows.

  A row's id does not reflect its age: ids are leased to a handle 256 at a time, so the rows of two clients interleave in runs. An aggregate query and a `SELECT DISTINCT` have orders of their own, described below. A `SELECT DISTINCT` whose rows are proved to differ already runs as a plain query, and its rows come in a plain query's order. The same holds for a query whose subquery in `FROM` is merged into it ("Subqueries", below): `SELECT * FROM (SELECT * FROM t WHERE c IN (1, 9)) s LIMIT 1` returns the row of lowest id, as the same query written without the subquery does.

**Sorting and the window.** The window is the set of rows that a `LIMIT` and `OFFSET` keep.

- **A sort key** is an expression of any type over the table's columns, or a bare name with no qualifier that is a select item's alias.
  - When the whole sort key is a bare name, an alias is looked for first: in `SELECT a + 1 AS a FROM t ORDER BY a`, the key is `a + 1`.
  - Inside a larger key, a bare name finds a column first, and then an alias. In `ORDER BY a + 0`, `a` is the column (and `t.a` always is the column). In `SELECT a + b AS s FROM t ORDER BY s * 2`, where `t` has no column `s`, `s` is the select item.
  - A name that matches two aliases is rejected with `Ambiguous`.
  - An `UPDATE` and a `DELETE` have no aliases.
  - A bare INTEGER is rejected (`ORDER BY 2`, `ORDER BY (2)`): it is not taken as a column's position here.
  - A key that folds to a constant (`ORDER BY 'x'`, `ORDER BY ?`) orders nothing, and is left out.
- **The sort order is the order an index keeps** (section 5.3):
  - NULL first;
  - INTEGERs and REALs compared as numbers (REALs by `f64::total_cmp`);
  - BOOLEAN with false first;
  - BLOBs compared as bytes;
  - TEXT by the key's collation, which is given by the comparison rule applied to a single operand: a written `COLLATE`, else the column's collation, else `binary`. Through an alias, the select item's collation applies.

  `DESC` is the exact reverse, with NULL last.
- **`LIMIT` and `OFFSET` are INTEGER constants, settled when the plan is made.** Each may be a literal, a parameter, or an expression of constants.
  - A value of another type is rejected with `Type`.
  - A value below zero, or NULL (typed or not), is rejected with `Invalid`.
  - A value that cannot be computed (`LIMIT 1 / 0`) fails with its `Evaluation` error, from `create_plan`, however many rows the table has.
  - A column is rejected with `NoColumn` (`LIMIT a`, `LIMIT t.a`), and a qualifier the table is not referred to by is rejected with `NoTable`.
  - `LIMIT 0` reads nothing. An `OFFSET` past the last row returns no rows.
- **The order of the work.**
  1. Each row read is tested by the `WHERE`.
  2. Each row the `WHERE` keeps has its sort keys evaluated.
  3. The rows are sorted.
  4. The window is cut.
  5. Only then are the select items evaluated, for the rows returned.

  So `SELECT 1 / a FROM t ORDER BY a DESC LIMIT 1` runs on a table that holds a zero below the top row. A sort key that raises an error for any row the `WHERE` keeps fails the statement (section 5.6).
- **What a sort costs and holds in memory.** Every row the `WHERE` keeps is read and has its keys evaluated. Each such row (the columns of it that the query names, and their large values) is held in memory until the sort ends, since the select items are computed after the sort. With a `LIMIT`, at most `offset + count` rows are held at a time. An `OFFSET` is not free: the rows it skips are read, kept and have their keys evaluated.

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

**Aggregate queries.** A query with a `GROUP BY`, or with an aggregate in a select item (section 5.10), is an aggregate query. The rows the `WHERE` keeps are collected into groups, and the select items, the `HAVING` and the sort keys are computed for each group from its **group row**: the columns of the row the group shows, followed by the group's aggregates.

A `HAVING`, or an aggregate in a sort key, does not by itself make a query an aggregate query. On any other query, a `HAVING` is rejected with `Invalid` (`` `HAVING` in a query with no `GROUP BY` and no aggregate in its select items ``), and so is an aggregate in the query's `ORDER BY`.

- **A group is the set of rows that are equal in every key**, compared in the order an index keeps (section 5.3). All NULLs form one group; `-0.0` and `0.0` form two groups. A TEXT key compares by the collation a sort key would use (a written `COLLATE`, else the column's collation, else `binary`), so a `nocase` key puts `Ann` and `ANN` in one group.
- **With no `GROUP BY` there is one group**, made of every row the `WHERE` keeps. That group exists even when no row is kept: `SELECT count(*) FROM t WHERE FALSE` returns one row, `0`. With a `GROUP BY`, no rows give no groups.
- **A `GROUP BY` key** is any expression over the table's columns other than an aggregate: `GROUP BY city`, `GROUP BY lower(name)`, `GROUP BY a / 10`.
  - A bare INTEGER is rejected (`Unsupported`, `a column's position in GROUP BY`).
  - A constant key (`GROUP BY 'x'`) divides nothing.
  - A bare name finds a column first, and then a select item's alias, whether the name is the whole key or inside it (`SELECT a / 10 AS d, count(*) FROM t GROUP BY d`). The alias of an item that contains an aggregate is rejected with `Invalid` there.
- **A column outside an aggregate takes its value from the row the group shows**, whether it appears in a select item, the `HAVING` or a sort key. No column is rejected for not being grouped.
- **The row a group shows** is chosen as follows:
  - In a query with exactly one `min` or `max` among its aggregates (each one written counts, so the same aggregate written twice counts as two), the group shows the row that holds that least or greatest value. Of rows that tie, it shows the first read. If every value is NULL, it shows the group's first row.
  - In any other query, the group shows its first row, which is its row of lowest id.

  So `SELECT name, max(joined) FROM users GROUP BY city` gives the name of each city's latest joiner, while `SELECT name, min(joined), max(joined) ...` gives the name of each city's first row. Over no rows, the one group shows no row: every column is NULL, a NOT NULL column too. A key shown in the result also comes from the shown row, so under `nocase` it has that row's spelling.
- **`HAVING`** keeps the groups for which it is TRUE; FALSE and NULL drop them. It reads the group row:
  - An aggregate in the `HAVING` (`HAVING max(joined) > 100`) is computed even if no select item names it.
  - A bare name finds a column first, then a select item's alias (`count(*) AS n ... HAVING n > 10`), including inside an aggregate's argument.
- **A conjunct on a key moves to the `WHERE`.** In a query with a `GROUP BY`, a `HAVING` conjunct that compares a key's column (bare) with constants or with an outer reference, using `=`, `<>`, `<`, `<=`, `>`, `>=`, `BETWEEN`, `IN` of a list or `IS NULL` (negated or not), and for a TEXT key in the key's collation, has the same value for every row of a group. Such a conjunct is therefore applied as a condition of the `WHERE`, after the `WHERE`'s own conditions. It reads through an index as any other condition does ("Reading through an index"), and keeps the same groups. For example, `GROUP BY city HAVING city = 'Leeds' AND count(*) > 1` reads the index on `city`, and applies `count(*) > 1` to the groups.
  - A conjunct in another collation stays in the `HAVING` (`HAVING name = 'ann' COLLATE binary` on a `nocase` key: the group of `Ann` and `ann` shows one of them).
  - Everything in a `HAVING` with no `GROUP BY` stays too, since its one group exists even when no row does.
  - The rest of a `HAVING` reads no index.
- **The tail** (the `ORDER BY` and `LIMIT`/`OFFSET` together) sorts the group rows. A sort key is bound against the group row, an alias that is the whole key first, so `ORDER BY count(*) DESC`, `ORDER BY n`, `ORDER BY -n`, `ORDER BY max(a) - min(a)` and `ORDER BY name` (the shown row's name) all run. Groups that tie come in the order of their keys.
- **With no `ORDER BY`, the groups come in no promised order.** In this build, they come in the order of their keys, ascending, NULL first, whatever the access path.
- **A sort that orders nothing is not performed.** No sort is done for:
  - sort keys that match the leading keys of the `GROUP BY`, in the same order, ascending, each in its key's collation (`GROUP BY city ORDER BY city`), since the groups already come in that order;
  - sort keys after those that cover every key of the `GROUP BY`;
  - a sort key on a column that the `WHERE` fixes to one value, or a key written a second time;
  - every sort key of a query with no `GROUP BY`, or of a query of one row.
- **An `ORDER BY` of every key of the `GROUP BY`, all descending, is not performed as a sort either.** The groups are returned last to first (`EXPLAIN` writes `group by <key>, ..., last first`).
- **The window** cuts the group rows, and `LIMIT 0` reads nothing.
- **A grouping can be read in its keys' order** (`docs/sql-ordered-reads-plan.md`, section 12). This applies to a query of one table with a `LIMIT`, no sort key left, no `DISTINCT`, and an index whose order satisfies every key of the `GROUP BY` ascending, with no column after those keys that the index's key ranges do not fix (`GROUP BY a` on an index of `a`, or of `(c, a)` under `c = 1`).
  - The groups come one after another: a group ends at the first row whose keys differ, and the read stops once the end of the window is reached.
  - The read is weighed as any read in index order is. Its expected rows are the groups wanted divided by the share of groups the `HAVING` keeps, times the rows in a group. The rows in a group come from the table's statistics, or are one where the keys form a key of the rows; otherwise they come from the guess, which is weighed with the same margin as a number read (`ON_A_GUESS_GROUPED`). Read in order, where the groups are large it costs at most about 1.2 times grouping the rows read (the map), and where they are small it was up to 3,940 times cheaper.
  - Past its budget, the read falls back to the cheapest read with its row ids sorted (the scan, where that read is the index read whole), and groups its rows as described below.
  - Its groups and their rows are the same as below. A statement that fails on a group past the window (in its `HAVING`, or in an INTEGER `sum`) returns the window's rows.
  - `EXPLAIN` writes `ids: index order` and `gives up after: <n> rows, then:` under `group by`.
- **An aggregate written twice is computed once.** Two aggregates with the same function, the same `DISTINCT` inside, the same collation and the same argument (`count(*)` and `count(*)`, or `max(a)` in a select item and in the `HAVING`) give one result, read in each place. The row a group shows is still decided by the aggregates as written: `min(a), min(a), name` shows each group's first row, as two written `min` aggregates do.
- **What an aggregate query reads and holds in memory.** Except where an index answers it (below), the query reads every row the `WHERE` keeps, in row id order, through an index too. (When the grouping is read in its keys' order, above, a group's rows still come in row id order.) So a group's first row, a REAL `sum`, and the result are the same whatever the access path. Each group holds in memory, until the read ends:
  - its keys;
  - its shown row: the columns the query names of it, large values among them. A large value that no expression names is not read. A row that an index's answer or a hop reads (below) is read whole;
  - its aggregates' states, including every distinct value kept for an aggregate with `DISTINCT` inside.

  Groups are found by comparing keys, not by hashing: each row costs about `log g` comparisons among `g` groups.
- **`count`, `min` and `max` from an index** (`docs/sql-new-reads-plan.md`, section 9). A query of one table with no `GROUP BY`, whose `HAVING` reads only its aggregates and none of whose aggregates has `DISTINCT` inside, is answered with no row read (or one or two rows read) when every aggregate is one of the following:
  - `count(*)`, or `count(c)` of a NOT NULL column. With no `WHERE`, the answer is the length of the table's first index (`Tx::index_len`). With a `WHERE` whose conditions an index's key ranges answer entirely, nothing left in a filter, the answer is the count of those ranges (`Tx::index_count`, two searches per range). A `count` with anything left in the filter reads the rows, and then so does every aggregate of the query.
  - `count(c)` of a column that may be NULL, where `c` is the index's next column after the `WHERE`'s point lookups (with no `WHERE`, an index that starts with `c`): the answer is the count of the range past `c`'s NULLs.
  - `min(c)` and `max(c)`, where `c` is a bare column compared in its own collation, through the index the `WHERE` is read by, whose columns are the `WHERE`'s point lookups of one value each and then `c` (with no `WHERE`, an index that starts with `c`). The answer is the first entry of its range past `c`'s NULLs, or the last entry. The value comes from the index entry where the entry holds it ("An index read alone", in "Reading through an index"); otherwise it comes from the entry's row, read by its id.

  Further rules for these answers:
  - A query with a column outside the aggregates is answered this way only where the group shows the row of the query's one `min` or `max`, and then only from an index with no column after `c`, whose ties are in row id order. A `max` then searches once more, for the first entry of its value's run, so that the row shown is the one the rows read would show: the first of its ties.
  - An end that is not exact (TEXT in a collation other than `binary`, whose equal values can differ) does not use an index with a column after `c` either.
  - A group whose values of `c` are all NULL shows, among its rows whose `c` is NULL, the one of lowest id (the first entry of the index's point lookup of NULL for `c`). This holds only where the `WHERE`'s range on `c` admits NULLs; where the range excludes them, the group shows no row, and the shown row's columns are NULL.
  - **With a filter left** (a conjunct the index does not answer), a `min` or a `max` reads its range in the index's order (backwards for `max`) until the filter keeps a row. This is used where that read costs no more than reading the rows as before. Its budget is four times the rows the filter's share says it reads (`EXPECTED_TIMES`); past that budget it falls back to reading the rows and grouping them. It is not used where the order of the query's rows decides a value further out.
  - With no filter left, these answers are used wherever they apply, with no cost comparison. `SELECT count(*) FROM orders WHERE user_id = 7` is two searches, some 100 rows walked at 1,000,000 rows, where reading the rows by id costs some 9,100. `SELECT min(age), max(age) FROM users` is two searches and no row read, where otherwise the rows read would be the whole table.
  - `EXPLAIN` writes one line per aggregate under `group`, in place of the read: `count(*) from: the length of index users_pkey`, `count(*) from: index users_age: age > 35`, `min(age) from: the first of index users_age: all`, `max(at) from: the last of index orders_user: user_id = 1`. Under a `min` or `max` read from an end with a filter left, it writes `gives up after: <n> rows, then: the rows read and grouped`, indented under that aggregate's line.
- **A grouping by hops** (`docs/sql-new-reads-plan.md`, section 10). This applies to a query of one table where:
  - the `GROUP BY` keys are bare columns, each compared in its own collation;
  - an index has those columns as its first columns after the `WHERE`'s point lookups of one value each (`GROUP BY status` on an index of `status`, or of `(region, status)` under `region = 1`);
  - nothing of the `WHERE` is left in a filter;
  - every aggregate is a `count(*)`, a `count` of a NOT NULL column, or a `min` or `max` of the index's next column in its own collation, none with `DISTINCT` inside.

  Each group is then one **hop**: a search of the index for the first entry past the previous group. The group's `count(*)` is the number of index entries in the group's point: the entries whose leading columns equal the `WHERE`'s point-lookup values followed by the group's keys (`Tx::index_count` over that one point). Its `min` and `max` are the ends of that point past `c`'s NULLs, as above.
  - A group's row is read by its id unless the index entry alone gives what the group row needs. That is the case only where there is one key, it is the index's first column (so no `WHERE` point lookup comes before it), its type is INTEGER, REAL or BOOLEAN (whose value the entry holds), the group shows no row, and the group row needs no other column of the table. An entry whose key is NULL does not hold the value, so its row is read.
  - Where a group shows no `min` or `max` row, the index must have no column after the keys, so that its first entry is the group's row of lowest id (the row that grouping the rows read would show); otherwise the query must name no column but its keys, each compared exactly.
  - The groups and their rows are the ones that reading and grouping the rows gives, in the same order. The `HAVING` is evaluated for each group, a `LIMIT` with no sort key stops the hops, and `last first` reads the hops from the far end.
  - **Weighed.** A hop is priced as a search in the keys' order: 35 rows walked (`HOP_SEARCH`, since its blocks are met cached), plus what its comparisons read of rows; each `count` costs 0.8 of the 35 (28 rows walked), plus what its comparisons read of rows; and a row by id is added where the hop reads one. On an analysed table, the number of groups is the number of the keys' values in the statistics, and the hops are used where four times their cost (`EXPECTED_TIMES`) is within the cost of reading the rows; they fall back past four times that many groups. On a table that is not analysed, they are used **on trial**, falling back once the hops have cost an eighth (`TRIAL_SHARE`) of reading the rows. On fallback, the query reads the rows as it otherwise would have, and groups them as above.
  - Measured on the laptop server: with 5 groups, 215 to 2,088 times faster than the scan at 100,000 and 1,000,000 rows; with 1,000 groups of 1,000,000 rows, 15 to 16 times faster. A trial that falls back costs 1.04 to 1.12 times the scan.
  - `EXPLAIN` writes `group by status, by hops of index orders_status`, under it `gives up after: <n> groups, then: its rows` where the hops have a budget, and the fallback read under the aggregates.

**`SELECT DISTINCT`** returns each set of equal result rows only once.

- **Two result rows are equal when every column is equal**, in the same way as two rows of a group are equal in their keys: NULL equals NULL, `-0.0` is not `0.0`, and a TEXT column compares by its item's collation as a sort key would (a written collation; else, for an item that is a column, the column's own; else `binary`). So `SELECT DISTINCT name` on a `nocase` column returns `Ann` and `ANN` once, in the spelling of the row of lowest id.
- **The row kept** of equal rows is the first read: the row of lowest id (for an aggregate query, the first group in its keys' order).
- **A sort key may be any expression**, and is evaluated on the kept row: `SELECT DISTINCT a FROM t ORDER BY b` places each `a` by the `b` of its row of lowest id.
- **Every select item is computed for every row** the `WHERE` keeps (for every group the `HAVING` keeps) before the sort and the window, and the window counts only rows that differ.
- **With no `ORDER BY`, no order is promised.** In this build, the rows come sorted by the result's columns: by the first column, then the next, ascending, NULL first, each column compared as the `DISTINCT` compares it.
- On an aggregate query, `DISTINCT` compares the groups' outputs.
- **A `DISTINCT` whose rows differ already is left out**, and the query runs as a plain one. This happens where:
  - the items that are bare columns, each compared as the `DISTINCT` compares it, include a key of the rows: a column of the primary key, or every column of a unique index of NOT NULL columns in its own collation, including through a join where each other table is restricted to one row by those columns;
  - at most one row is read; or
  - the query is an aggregate query whose keys are among its items, or that has no `GROUP BY`.

  Its rows then come as a plain query's do: in the order the read gives them; a `LIMIT` with no `ORDER BY` takes the rows of lowest id; an `ORDER BY` with a `LIMIT` may read an index in its order and stop; and each item is computed for the window's rows alone. So `SELECT DISTINCT id, name FROM users LIMIT 2` returns the first two rows by id, whereas `SELECT DISTINCT age FROM users LIMIT 2` returns the two least ages.
- **The `DISTINCT` is kept where the order of its rows decides a value** further out:
  - as a subquery in `FROM` of a query that groups or is a `SELECT DISTINCT` (a group shows a row, and a `DISTINCT` keeps a row, according to the order in which the rows arrive), or of a query that itself stands in `FROM` of such a query, at any depth: the order of the rows passes through every query in between, whether that query reads the subquery alone, joins it with other tables, or sorts it;
  - as an arm of a plain `UNION` whose collations could make two of its rows equal (`SELECT DISTINCT s FROM w UNION SELECT s COLLATE nocase FROM e`: the `UNION` keeps whichever of `b` and `B` it meets first), or as an arm of a compound in such a `FROM`.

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

**Joins.** `FROM` takes several sources. Each source is a table of the partition or a system table. The join forms are `FROM a, b`, `a CROSS JOIN b`, `a [INNER] JOIN b ON e`, `a LEFT [OUTER] JOIN b ON e` and `a RIGHT [OUTER] JOIN b ON e`. They can be mixed, and a `FROM` can hold as many sources as you write.

- **`FROM` is a flat list, each source joined to everything written before it.** Each form joins its source to the combination of all the sources before it:
  - A comma and `CROSS JOIN` join with no condition.
  - `JOIN` joins by its `ON`.
  - `LEFT JOIN` keeps each combination of the sources before it that finds no row of its table, with NULLs for that table.
  - `RIGHT JOIN` keeps each row of its table that finds no combination of the sources before it, with NULLs for every table before it, all at once.

  Because the list is flat, an `ON` after a comma can name a table written before the comma, and `FROM a, b RIGHT JOIN c ON c.b_id = b.id` keeps every row of `c`, with NULLs for both `a` and `b` where the row of `c` finds no pair. `FULL JOIN` is rejected with `Unsupported`. There is no `USING`, `NATURAL` or parenthesized join, and a write takes no join except in an `INSERT`'s query. A subquery in `FROM` is a source just as a table is ("Subqueries", below).
- **The joined row** is the sources' columns side by side, in the order the sources are written, whatever order they are read in. `*` is every column of the joined row, and `t.*` is the columns of the source that goes by `t`. A column item is named by its stored name: `SELECT a.id, b.id` gives two columns named `id`. Where a row of an outer join matched nothing in a source, that source is NULL in every column, including a NOT NULL column.
- **Names** (section 6):
  - `t.c` finds the source that goes by `t`: its alias, or else its stored name. A bare `c` finds the one column of that name among the columns of every source. If two sources have a column of that name, the name is `Ambiguous`: qualify it.
  - Two sources cannot go by the same name (`Invalid`, `two tables of one name in FROM: give one an alias`). So a table joined to itself needs an alias, and so does a table called `tables` joined to `system.tables`.
  - An `ON` sees the sources written before its table, and its own table. A name of a later source is `NoTable` with a qualifier and `NoColumn` without one.
  - An `ON` finds a select item's alias after looking for a column. It finds the alias of any item, including an item on a later table: the alias is a name of the query, and the conjunct that uses it is placed where the item's columns say.
  - However, an `ON` inside a group (an outer join's own `ON`, or an `ON` written before a `RIGHT JOIN`) decides which of the group's rows match, and cannot read a table written after it. An `ON` that does so, through an alias or through a subquery with an outer reference to such a table, is rejected with `Invalid`, `an ON of an outer join, or inside one, that reads a table written after it`, reported at the `ON` (SQLite rejects it too).
- **`ON`** must be a BOOLEAN (otherwise `Type`, `` `ON` takes a BOOLEAN ``) and must contain no aggregate (otherwise `Invalid`). Where no outer join comes after it, a `JOIN`'s `ON` and the `WHERE` mean the same thing: `FROM a JOIN b ON b.k = a.k` and `FROM a, b WHERE b.k = a.k` produce one plan.
- **An outer join's `ON` decides which rows match, and drops none.** `a LEFT JOIN b ON b.k = a.k AND a.x = 10` keeps every row of `a`; the rows with another `x` get NULLs. **The `WHERE` sees the NULLs**: `... WHERE b.y > 100` drops the rows that matched nothing, and `WHERE b.id IS NULL` keeps only those rows, even though `id` is NOT NULL in `b`. `count(*)` counts a row of NULLs; `count(b.id)` does not. An inner join's `ON` written before a `RIGHT JOIN` only decides which combinations its own table (here `b`) finds: `a JOIN b ON b.a_id = a.id AND a.x = 20 RIGHT JOIN c ON c.b_id = b.id` keeps every row of `c`.
- **The order of the loops is the planner's.** A join is read as nested loops, the outermost table first. `FROM` is cut at each `LEFT` and `RIGHT` join into runs of inner-joined tables, and the planner orders the tables of each run by an estimate of the rows each order reads. The estimate is built from:
  - **Each table's length**, read when the plan is made: the length of its first index; for a table with no index, the rows its statistics hold, or 1,000 if it has not been analysed; for a system table, its rows, counted; for a subquery in `FROM`, the rows its own estimate gives ("Subqueries").
  - **A share of rows assumed for each form of conjunct**, by how many values a column is taken to have: the table's length for the one column of a unique index, otherwise a tenth of it.

  **An analysed table** (`ANALYZE`) has measured numbers in place of that tenth and of the shares a read of point lookups takes (`docs/sql-statistics-plan.md`, section 8):
  - A column that an index starts with is taken to have the table's length divided by the rows per value of that index's first column as analysed, and at least 1. Rows per value (`R / V`) is the rows the analysis counted, `R`, divided by the distinct values it counted in that column, `V`. The figure comes from the first such index, in the order the indexes were defined, whose statistics hold it. So a status with 5 values among 50,000 rows counts as 5 values, not 5,000.
  - A read whose ranges fix an index's first columns to point lookups of values known when the read opens (constants, an outer reference, a subquery's value) takes, for each range, the rows per value of those columns as analysed, times the weight of a bound on the next column.
  - A lookup whose values are another table's columns keeps the shares, but takes no more than those rows per value.

  **The rows per value are kept, not the number of values.** A table that has grown since its analysis is taken to have as many rows per value as it had, and therefore more values. This is right for a key of another table and wrong for a status. Statistics hold no histogram: a column whose rows nearly all have one value is weighed by its mean, as though the values were spread evenly. A table that has not been analysed is weighed by the guesses.

  **Where a count costs a quarter of a table's length or less, the table's own conditions of constants are counted** ("Reading through an index"). The rows the table's read covers are then the count of its ranges. This count stands in place of the shares of the conjuncts the read answers, for what the read costs, for the rows a materialized table holds, and for the rows the table gives each outer row. Where the count includes a point lookup whose condition was copied from a table read before (`a.x = b.x AND a.x = 5`, so that `b.x = 5` is inferred), the equality between the two tables weighs one point's share of the count (1 for one point): every row the second count covers joins every row the first count left. Where the count includes a range bound copied the same way (`a.x > 5`), the count is still used for what the read costs and for the rows a materialized table holds, but not for the rows the table gives each outer row: those are weighed by the conjuncts' shares instead.

  **A conjunct that runs a correlated subquery costs one run of the subquery for each row that reaches the conjunct** (the rows the read gives that the conjuncts before it in its filter keep), at what the subquery's own estimate says one run costs. So the loops are ordered to bring such a conjunct as few rows as they can. An uncorrelated subquery runs once, whatever the order. Every other form of conjunct costs nothing to evaluate in the estimate.

  **A condition and the conditions inferred from it count once**, at the first of their tables the loops reach. **Of the equalities of one chain that join a table to the tables before it, one counts**: the one that keeps the fewest rows. So `a.x = b.x AND b.x = c.x AND a.x = c.x` is weighed as the two equalities of a chain, whether its third equality was written or inferred. What the estimate counts is applied: in a join, an inferred condition is evaluated at its table where no read takes it, unless what is applied before it implies it ("The conditions are rewritten first").

  The order the planner can choose is constrained:
  - A `LEFT` join's table comes after the tables written before it, and a `RIGHT` join's table comes before them.
  - **A table joined by `JOIN` or a comma after a `LEFT` join**, whose `ON` reads nothing of the `LEFT` join's table, may be read before that table where the estimate finds this cheaper (`(a LEFT JOIN b ON p) JOIN c ON q` gives the rows of `(a JOIN c ON q) LEFT JOIN b ON p`). No table moves across a `RIGHT` join, and none moves where a `RIGHT` join is written.
  - **`CROSS JOIN` fixes an order**: its table is read after every table written before it, though a table written after it is free (`FROM a CROSS JOIN b CROSS JOIN c` fixes all three).

  What a plan reads while it is made: a plan of one table reads no length except where it has two reads to weigh ("Reading through an index"), but a subquery's block of one table reads its table's length, so that the block can be estimated. A plan of a join reads the length of each table that has an index the handle can open, makes a system table's rows to count them, and counts its own ranges where a count costs a quarter of the table's length or less. It reads no row of a table of the partition through the SQL layer.
- **An outer join whose NULLs the `WHERE` rules out is an inner join.** Suppose a conjunct of the `WHERE` (or of an inner join's `ON` outside every group) reads a table that an outer join fills, and is never TRUE for that table's row of NULLs (`WHERE b.y > 100` or `WHERE b.name = 'x'`, but not `WHERE b.y IS NULL` or `coalesce(b.y, 0) = 0`). Then the join gives the rows its inner join gives, and is planned as an inner join: its table is ordered with the run before it, a conjunct on the table becomes the table's own filter, and the table can be read through an index.

  Errors in such a join:
  - A conjunct of the `WHERE` that can raise an error (`10 / b.y > 0`) is still evaluated only on rows the `ON` matched, after the `ON`'s conjuncts. So is a conjunct of the `ON` that reads only the tables before it.
  - A conjunct of the `ON` on the table alone is the table's filter, as it was, evaluated on the rows the table's read reaches. These may now be other rows (`WHERE b.z = 1` read through an index on `z`, where the outer join looked `b` up by its key).
  - So where the loops keep the order that the joins as written fix, the statement fails only where a scan of every table fails. In another order (one the planner chooses, or one where a `RIGHT` join's table is no longer read first), which conjunct fails, and whether one fails at all, follows the plan, as in any join (section 5.6).

  The rows come in the order of the loops the planner chooses.
- **A subquery in `FROM` across an outer join** is merged only where it reads one table. Its `WHERE` then stands in the join's `ON` (`a LEFT JOIN (SELECT * FROM b WHERE y > 150) t ON t.a_id = a.id` is planned as `a LEFT JOIN b t ON t.a_id = a.id AND t.y > 150`), or, for a subquery joined by `RIGHT JOIN` with no `RIGHT JOIN` written after it, in the `WHERE`, since its rows are the side kept. These subqueries stay unmerged ("Subqueries", below):
  - one that contains a join;
  - one with a `RIGHT JOIN` inside it;
  - one joined by `RIGHT JOIN` that has a `WHERE`, with another `RIGHT JOIN` after it;
  - one whose items that are not a bare column are read past the fill.
- **A `LEFT` join whose table gives nothing is dropped.** This applies where both of these hold:
  - nothing outside the join's own `ON` reads its table: no select item, conjunct of the `WHERE` or of another `ON`, key, aggregate, `HAVING` or sort key;
  - its `ON` fixes every column of a unique key of the table to a value (`LEFT JOIN profiles p ON p.user_id = u.id`, with `user_id` the primary key of `profiles`, or a subquery in `FROM` grouped by the column).

  Each row around the join then has exactly one joined row, so the join is not read, its `ON` is not evaluated, and a subquery in `FROM` there is not run. A unique index counts only where every column of it is NOT NULL. The join is kept under a `RIGHT` join, and where the duplicates it makes would not show (a `SELECT DISTINCT`).
- **The `WHERE` reaches an outer join's `ON`.** A condition of constants in the `WHERE` (`=`, `<`, `<=`, `>`, `>=`, `BETWEEN`, `IN` of constants) on a table read before a group, where that table is itself in no group, is copied into the `ON` through its equalities, as an inner join's conditions are ("The conditions are rewritten first"). So `u LEFT JOIN o ON o.user_id = u.id WHERE u.id = 2` reads `orders` at `user_id = 2`. The fills (the rows of NULLs) are what they were.
- **A later table is looked up or held.** Every table after the first is read in one of two ways:
  - **Looked up**: the table is read through an index that answers a conjunct comparing one of the index's columns with a column of a table read before it (`u.id = o.user_id`; "Reading through an index", below). The lookup's ranges are made from each outer row, and the rows of the ids found are read each by its id, or by a walk, as for one table. Among the table's indexes, one that takes an outer column's value comes before one that takes constants alone, whatever the rule for one table would pick: in `ON t.x = u.x AND t.flag` the lookup is through the index on `x`, and `t.flag` stays in its filter.
  - **Held**: the table is read once, when the first outer row reaches it (through an index where constants answer one). The rows its own conjuncts keep are materialized in memory in row id order, with only the columns of the table the query names. Each held row is tried against each outer row, or, where the table is keyed, only the rows its key finds (below).

  **How the planner chooses.** The planner weighs the two by its estimate, in rows walked:
  - A lookup costs a search of the index: 11 rows walked up to 1,000 rows, 75 at 100,000, and more where its comparisons read rows ("Reading through an index").
  - Each row a lookup reads by its id costs the price of "Reading through an index": 10 up to 300,000 rows, 25 at 1,000,000, 30 at 3,000,000. Pricing a lookup's rows as rows at random past the block cache, 600 at 1,000,000, made joins whose lookups come in the index's order up to 3.8 times slower (`docs/sql-heuristics-plan.md`, gate 2).
  - A held row tried costs about 0.3, and each row a table holds costs 0.25 once (each measured, the same plan, sections 4 and 7).

  So a table whose own conjuncts keep a few hundred rows or fewer is held, and a larger one is looked up, unless it is keyed and the outer rows would look up more than a small share of it (about a 28th of a table of 100,000 rows). Of two orders that cost the same, the planner takes the one that holds the shorter table.

  - **Keyed** (`docs/sql-new-reads-plan.md`, section 4): a held table is searched by a **key** where an equality among its joining conjuncts compares one of its bare columns with a value of the tables before it (an outer column, or a value known from the outer row, below), in one type and, for TEXT, in a collation the handle has.
    - When the first outer row reaches the table, the places of its held rows whose key contains no NULL are sorted by the key's columns, in each equality's collation, and then by place. Each outer row evaluates the values, finds the run of equal keys by a binary search, and tries only those rows, in row id order. The rows therefore come as they would with every held row tried.
    - Every such equality is in the key, and the table is keyed however few rows it holds: there is no minimum length for a key. Each equality stays in `joining:`, tried on the rows the key finds.
    - A NULL value finds nothing. A value that raises an error, or a value of another type than the key's, tries every held row, so that the conjunct fails where a row reaches it, and only there.
    - These are not keyed: a bound (`a.x < b.y`), an INTEGER against a REAL, a conjunct that waits for an outer join's group, and a table read again (below).
    - The key takes 8 bytes per held row, counted against the 64 MiB. A table whose rows fit and whose key does not is held and tried whole.
    - The key is priced at 0.1 rows walked per comparison (`KEY`): `n log2 n` comparisons to make it once for `n` held rows, and `log2 n` per probe. Each row it finds costs 0.3 to try.
    - A set made from a subquery and joined ("Subqueries") is held and keyed the same way.
    - Measured on the laptop server, joins on a column with no index were 17 to 1,467 times faster keyed than with every pair tried.
  - **A value known from the outer row** (the same plan, section 5): a lookup's value, and a key's value, can be one of these:
    - an expression that reads a column of a table before it and none of its own table's (`o.user_id = u.id + 1`);
    - a correlated scalar subquery whose outer references are such columns (`b.k = (SELECT max(k) FROM c WHERE c.a = a.id)`), run once for each outer row, its answer kept by its outer references' values, as any correlated subquery's answer is;
    - a `LIKE` whose pattern is an outer column or such an expression, with a constant escape, in the column's own collation: the range of the pattern's stem, made for each outer row as a constant pattern's range is, with the `LIKE` staying in the filter.

    Each value is evaluated when the lookup opens for an outer row. A value that cannot raise an error leaves the filter, as an outer column does. A value that can (arithmetic, a cast, a call, a subquery) stays in the filter; where it fails for an outer row, the lookup reads by the columns before it alone (or reads its whole table), and the conjunct fails where a row reaches it. The statement therefore fails exactly where it would with the table held and tried row by row. A NULL pattern reads nothing, and a pattern with no stem reads by the columns before it.

    **A lookup whose ranges come to a scan** (a value that failed with no column before it, a pattern with no stem, a set too large to read as point lookups) holds its table once, the rows its own conjuncts keep, within the 64 MiB, and tries them for that outer row and for every later outer row that scans. `EXPLAIN` writes the value as its expression: `index orders_user, for each outer row: user_id = u.id + 1`.
  - **Kept by its values** (the same plan, section 6): a lookup's rows, after its own conjuncts, are kept by the outer values its ranges read, up to 1,024 sets of values (`KEPT_LOOKUPS`; none is dropped once the store is full), their bytes counted against the 64 MiB. A later outer row with the same values takes the rows from there, priced at 0.5 rows walked per answer (`KEPT`). A lookup that ends early (a `LIMIT`, an `EXISTS`, an error) keeps nothing.

    A lookup is kept where all of these hold:
    - the number of the outer values is known: each outer column its values read is the one column of a unique index, whose values never repeat, or the first column of an index of an analysed table (on a table not analysed the number is not guessed, and the lookup is not kept);
    - the outer rows hold each set of values at least twice (`KEPT_FROM`);
    - the cost kept, with the values past the 1,024 looked up each time, is less.

    A lookup of a set, a link of loops read in their keys' order, and a batched lookup are not kept. The last values' rows are kept whatever the plan says, so adjacent outer rows of one value look it up once. Measured on analysed tables, kept lookups were 1.9 to 79 times faster than keeping the last values alone, from two rows per value. `EXPLAIN` writes `kept by: <the outer values>`.
  - **A batch at a time** (the same plan, section 7): the first lookup of a join is batched where all of these hold:
    - it is not read in its keys' order;
    - its table has 300,000 rows or more (`BATCH_LENGTH`);
    - 16 outer rows or more are expected to reach it (`BATCH_FIRST`);
    - it finds one row per value: a unique index with a point lookup on every column, or analysed at 2 rows per value or fewer (`BATCH_ONE_ROW`);
    - it is not kept and not an index-only read;
    - it is in no outer join's group that starts before it, and not at the start of a group of several tables.

    The loops before it gather a batch of joined rows: 16, then twice as many each time, up to 4,096 (`BATCH_ROWS`), while the batch's ids stay under 16,384 (`BATCH_IDS`), with their bytes counted against the 64 MiB. Every id of the batch is read once, in row id order, by id or by a walk. Then each outer row, in the order it came, is given its rows, and the loops after it run. The rows come as they would unbatched. Reading ahead adds no failure to a statement that runs: an error met while a batch is gathered (a later outer row's conjunct, or its value) is raised only once the loops reach that row. Measured at 1,000,000 rows before 23 December 2026, when a table's rows were one record, a lookup by id at random cost as much as walking about 1,100 to 1,270 rows for each row unbatched, and about 250 in batches of 4,096; it is priced at 155 (a search and a row by id). `EXPLAIN` writes `batched`.
  - **Read again**: held tables take at most 64 MiB together (a value counted at its fixed size, plus the bytes of a TEXT or a BLOB, for the columns held). A table past what is left is read again for each outer row instead of held. This runs, slowly, and gives the same rows. The planner prices it so, each read and each of its rows tried against the outer row, and takes a lookup where that costs less. It prices a held row at 128 bytes times the share of its columns the query names, 32 at least (`NAMED_BYTES`).
- **What it costs.** A lookup costs a search of the index and a row read for each outer row. A held table costs one read, and for each outer row a search of its key and a try of each row the key finds, or, with no equality to key it by, a try of every held row: 10,000 rows against 10,000 by `a.x < b.y` is 10^8 evaluations of the condition. A table with no index on its joined column is held whole in memory, together with its key. A table that no row reaches is not read, and the result is held whole.
- **The rows come in the loops' order**, and each table's rows by row id; for one order of the loops this order is the same by any read. But the order of the loops is the planner's, and it can change when a table grows or an index is made. With it can change the rows a `LIMIT` alone takes, the order of rows that tie in a sort, a group's first row, the row a `DISTINCT` keeps, and a REAL `sum`. Write an `ORDER BY`, or fix the order with `CROSS JOIN`.
- **The tail** (the `WHERE`, `GROUP BY`, the aggregates, `HAVING`, `DISTINCT`, `ORDER BY`, `LIMIT` and `OFFSET`) takes the joined rows where it took a table's rows. A group row is the joined row's columns, then the aggregates; with no `GROUP BY` and no row, it is NULL in every column of every source. A `LIMIT` with no `ORDER BY` stops the loops once the window is full, and `LIMIT 0` reads nothing.

  **With an `ORDER BY` and a `LIMIT` the loops can be read in the keys' order** (`docs/sql-ordered-reads-plan.md`, sections 4 to 6): the first table is read through an index whose order satisfies the keys, the loops are stopped at the window's end, and nothing is sorted. A key of another table can stand for a column of its class: under `o.user_id = u.id`, `ORDER BY u.id` is satisfied by an index of `orders` that starts with `user_id`.
  - The planner weighs this read against the cheapest loops sorted, choosing the rest of the loops for the rows it expects to read, and takes it within the same margin as one table's read (`EXPECTED_TIMES`, 4).
  - Past four times those rows of its first table, the read falls back: it reads those cheapest loops sorted, or, where a condition contains a subquery, the same loops sorted (where they cost no more than `SAME_LOOPS_TIMES`, 2, times the sort; otherwise the join sorts).
  - An index whose order satisfies only the first keys is read too, each run of rows equal in those keys sorted by the rest.

  **The keys can run past the first table** (`docs/sql-ordered-reads-plan.md`, section 7). Where the keys satisfied so far, with the columns fixed before them, are a key of that table's rows (a unique index whose columns are all NOT NULL), the next table is looked up through the first of its indexes that takes the outer row's value and whose order satisfies the next keys, read in that index's order, and so on. For example, `ORDER BY c.code, o.at` over `o.user_id = c.id`, with `code` unique and NOT NULL, reads `c` by `code` and each customer's orders by an index on `(user_id, at)`. Such a lookup's rows by id come out of id order, and are priced by the table's length (`OUT_OF_ORDER`: as in id order up to 300,000 rows, and twice as dear from 1,000,000; measured, such lookups cost the same as sorted ones at 100,000 rows, and 0.7 to 1.9 times them at 1,000,000).

  `EXPLAIN` writes `gives up after: <n> rows of <table>, then:` under `join`, followed by the fallback's steps or `the same loops, sorted`, and writes `ids: index order` (or `reverse index order`) under a lookup read this way. Which rows tie at the window's edge follows the read.
- **Parameters** are numbered in the order of the text: the select items, each `ON` from left to right, the `WHERE`, and so on.
- **The plan's `Debug` form** shows:
  - the order of the loops, `steps`, the outermost first, each with its source, where its columns start in the joined row, and its read;
  - for a held table, `Held { access, filter, joining }`: `filter` is what is left of its own conjuncts and `joining` the conjuncts that also read an outer table, with `keyed` after them where the table is keyed;
  - for a lookup, `Lookup { index, values, filter, joining }`: `values` are the conjuncts the ranges are made from, and `looking: Looking { scan_held, kept, last }` (with `batch` too where the lookup is batched) appears where the lookup is read by any of these;
  - `fills`, the groups of the outer joins.

  The columns a step reads, and an index-only read, are not in the form: `EXPLAIN` writes them.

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

**Subqueries.** A query can stand inside an expression: as a value, under `EXISTS`, after `IN`, and after a comparison followed by `ANY`, `SOME` or `ALL`. A query can also stand in `FROM`, in place of a table. A subquery of several columns can stand opposite a row value (section 5.1) and as the value of an assignment to several columns. Subqueries run in queries and in writes.

| Form | Value |
| --- | --- |
| `(SELECT c ...)` | The value of its single column in its single row; NULL if there is no row. More than one row raises `Evaluation`, `a subquery of more than one row where a value stands`, at the subquery. The value has its column's type, and no collation. |
| `EXISTS (SELECT ...)` | TRUE if the subquery returns a row, otherwise FALSE; never NULL. `NOT EXISTS` is its `NOT`. |
| `x [NOT] IN (SELECT c ...)` | TRUE if `x = c` is TRUE for some row; otherwise NULL if `x` or any value is NULL; otherwise FALSE. Over no rows, `IN` is FALSE and `NOT IN` is TRUE, whatever `x` is, NULL included. `NOT IN` is its `NOT`. |
| `x op ANY (SELECT c ...)`, `x op SOME (SELECT c ...)` | `op` is one of `=`, `<>` (or `!=`), `<`, `<=`, `>`, `>=`. TRUE if `x op c` is TRUE for some row; otherwise NULL if any operand is NULL; otherwise FALSE. FALSE over no rows, whatever `x` is, NULL included. `SOME` is the same as `ANY`, and `= ANY` is the same as `IN`. |
| `x op ALL (SELECT c ...)` | FALSE if `x op c` is FALSE for some row; otherwise NULL if any operand is NULL; otherwise TRUE. TRUE over no rows, whatever `x` is, NULL included. `<> ALL` is the same as `NOT IN`. |
| `(x1, x2, ...) op (SELECT c1, c2 ...)`, either way round | A **row subquery**: its single row is compared with the row value as two rows are compared (section 5.2). With no row, it gives a row of NULLs, so that the comparison is NULL. More than one row raises `Evaluation`, `a subquery of more than one row where a row value stands`, at the subquery (SQLite takes the first row). `op` can be any of the six comparison operators. |
| `(x1, x2, ...) [NOT] IN (SELECT c1, c2 ...)` | TRUE if `(x1, x2, ...) = (c1, c2, ...)` is TRUE for some row; otherwise NULL if one of those comparisons is NULL; otherwise FALSE. Over no rows, `IN` is FALSE and `NOT IN` is TRUE, whatever `x` is. |
| `(x1, x2, ...) op ANY (SELECT c1, c2 ...)`, `SOME`, `ALL` | As for a single value, with each row compared with the row value as two rows are compared. |

- **Quantified comparisons** (the `ANY`/`SOME` and `ALL` forms) follow the SQL standard, as PostgreSQL implements them; SQLite has neither.
  - **`x > ALL (...)` over no rows is TRUE, even for a NULL `x`**, so a `WHERE price > ALL (SELECT ...)` whose subquery finds nothing keeps every row.
  - **Once the subquery returns a NULL, `x > ALL` keeps no row**, just as `NOT IN` does: it is FALSE where a non-NULL value decides it, and NULL everywhere else. To avoid this, add `WHERE c IS NOT NULL` inside the subquery.
  - **`x <> ANY (...)` is not `NOT IN`**: it is TRUE where some value differs from `x`, so over two different values it is TRUE for every `x` that is not NULL.
  - **`x = ALL (...)`** is TRUE only where every value equals `x`: over no rows, or over rows that all hold one value.
  - **Syntax.** The quantifier stands on the right of the comparison, and takes only a `(SELECT ...)`: `x = ANY (1, 2)` and `x = ANY ((SELECT ...))` are parse errors (write `IN` instead). There is no `NOT` form; write `NOT (x = ANY (...))`.
  - **Precedence.** A quantified comparison has its comparison operator's precedence: `a + 1 > ALL (...)` compares `a + 1`, and `a = b > ANY (...)` is `a = (b > ANY (...))`.
  - **`ANY` and `SOME` are not reserved words.** They are ordinary names everywhere except directly after a comparison operator and before `(`. So `x = any(1)` is a parse error, not a function call, and `SELECT any FROM some` reads a column and a table of those names.

- **Where a subquery can stand**: anywhere an expression can stand. That is, in a select item, a `WHERE`, an `ON`, a key of a `GROUP BY`, a `HAVING`, a sort key, an argument of a function call or of an aggregate, an operand of any form, a value of `VALUES`, an assignment, and inside another subquery, up to sixteen levels deep (the parser's limit). A subquery cannot stand in a `LIMIT` or an `OFFSET`, whose values are settled when the plan is made; this is rejected with `Unsupported`, `a subquery in LIMIT or OFFSET`. A subquery can have its own `WHERE`, joins, `GROUP BY`, `HAVING`, `DISTINCT`, `ORDER BY`, `LIMIT` and `OFFSET`, and its own subqueries, and it may be a compound query ("`UNION` and `UNION ALL`", below). `FULL JOIN` is rejected inside a subquery, as it is everywhere.

- **One column** is required for a scalar subquery, an `IN` and a quantified comparison (`*` counts as the columns it expands to). Otherwise the statement is rejected with `Invalid`, at the whole form, with `a subquery of more than one column where a value stands`, `a subquery of more than one column after IN` or `a subquery of more than one column after ANY or ALL` (the last also for `SOME`).
  - **As many columns as the row value** are required for a subquery opposite a row value. Otherwise the statement is rejected with `Invalid`, `a subquery of a different number of columns than the row value`, at the whole form.
  - **Two subqueries are not compared as rows.** In `(SELECT a, b ...) = (SELECT x, y ...)` neither side is written as a row, so the first subquery raises `a subquery of more than one column where a value stands` (SQLite compares them). Write one side as a row.
  - **`EXISTS` accepts any number of columns.** It evaluates neither its select items nor its sort keys, although both are still bound (their names are resolved): `EXISTS (SELECT 1 / 0 FROM t)` is TRUE over a table with a row, and `EXISTS (SELECT nope FROM t)` raises `NoColumn`. Its `WHERE`, grouping, `HAVING` and `LIMIT`/`OFFSET` window apply as written: `EXISTS (SELECT 1 FROM t LIMIT 0)` is FALSE. With no window, or with an offset of 0, the subquery's `DISTINCT` and a compound's plain `UNION`s are left out too, since whether a row exists depends on neither. Their items are then not computed either (`EXISTS (SELECT 1 / 0 FROM t UNION SELECT a FROM u)` is TRUE over a row), and the run stops at the first row. With an offset, the `DISTINCT` stays, because the count of its rows decides the answer.
  - **An `IN`, `NOT IN`, `ANY` and `ALL`** with no window leave out the subquery's sort keys, its `DISTINCT` and a compound's plain `UNION`s, which change neither the set of values, nor its least, nor its greatest. A scalar subquery with no window leaves out its sort keys alone (two rows are an error whatever their order). With a window, nothing is left out.

- **The comparison of an `IN`** is the one `x = c` would make. The types follow the rule of `=` (otherwise `Type`, `` `IN` takes values of one type ``, at the whole form); an INTEGER is compared with REALs as numbers; and TEXT is compared by the collation rule, the item's collation being the one a sort key of that item would take (a written `COLLATE`, otherwise its column's). So two columns of different collations are rejected with `Invalid` until a `COLLATE` is written.
  - **A quantified comparison** compares as `x op c` would, by the same rules. Two types that its operator does not compare raise `Type` with the operator's own text (`` `>` takes two values of one type ``), at the whole form; this applies to `= ANY` and `<> ALL` too.
  - **A scalar subquery's value has no collation**: `(SELECT name FROM t WHERE id = 1) = 'ANN'` compares by `binary` even though `name` is `nocase`, and `nocase_col = (SELECT ...)` compares by `nocase`.
  - **A subquery opposite a row value** compares each of its columns with the element in the same position, as an `IN`'s single column is compared, by the operator's rule. Each column takes the collation a sort key of its item would take. This holds for a row subquery too, unlike a scalar subquery.

- **Names: the subquery's own first, then the enclosing queries, outwards.** A bare name resolves to a column of the subquery's sources; otherwise to one of its select items' aliases, in a part of the query that finds aliases; otherwise to whatever the same name, written in the subquery's place, would find in the enclosing query (its columns, then its aliases where that part finds them); and so on outwards. A qualified `t.c` takes the first query, from inner to outer, that has a source named `t`. So `(SELECT id FROM b WHERE b.a_id = a.id)` returns `b.id`; an alias in the subquery's `FROM` hides an outer table of that name; and a name that matches two columns in the subquery is `Ambiguous` there, and is not looked up outside.
  - **Outer aliases.** An outer alias is found from a subquery in the `WHERE`, an `ON`, a key, the `HAVING` or a sort key, as the alias itself would be found there, but not from a subquery in a select item. A subquery in an `ON` sees what the `ON` sees.
  - **An `ON` inside a subquery** likewise sees what an `ON` sees. A name of a table of the subquery's `FROM` that is written after that `ON` raises the same error it would in a query of its own, and is not looked up outside. In `(SELECT count(*) FROM c JOIN b ON b.a_id = x / 10 JOIN a d ON d.id = b.a_id)`, `x` is `NoColumn` even though the enclosing query is on `a`, which has an `x` (SQLite takes `d.x`), and `d.x` is `NoTable` even though an enclosing query has a source named `d`. The same holds for such a name in a subquery inside that `ON`. A name that no table written after the `ON` has is looked up outside, as any other name is. Write the conjunct in the later table's `ON` (`JOIN a d ON d.id = b.a_id AND b.a_id = d.x / 10`) or in the `WHERE`.

- **Correlated or uncorrelated.** A subquery that names a column or an alias of an enclosing query is **correlated**; one that names none is **uncorrelated**. The value of an outer column (an outer reference) is captured when the subquery runs, from the current row (in an aggregate query's select item, `HAVING` or sort key, from the row the group shows). The value of an outer alias is evaluated when the subquery runs, whether or not the run reads it, so an alias whose evaluation raises an error makes the run fail.

- **When a subquery runs**, in this build. This is not a rule of the dialect: a later build may run a correlated subquery as a join.
  - **Order of evaluation.** A subquery runs when the evaluation of an expression reaches it, after the operands before it. It does not run at all where `AND`, `OR`, `BETWEEN`, `IN` or `coalesce` stop first, nor over a table none of whose rows reaches it: `WHERE FALSE AND x = (SELECT ...)` runs nothing. However, the subquery of an `IN` or of a quantified comparison runs even where `x` is NULL, since over no rows the answer is not NULL.
  - **An uncorrelated subquery runs at most once per statement**, wherever it stands, including inside a correlated subquery. **Two uncorrelated subqueries of one query block that are the same** (of one form and one comparison, with alike queries) run once between them (`WHERE a > (SELECT min(x) FROM u) AND b < (SELECT min(x) FROM u)`). The subquery's value, its `EXISTS` result or its `IN`'s values are kept in memory for the statement, outside the 64 MiB budget for materialized tables.
  - **An uncorrelated quantified comparison** reads every row of its subquery, even where its first value would decide every row, and keeps four facts about its values: the least and the greatest in the comparison's order, whether a NULL was among them, and whether there was a row.
  - **Those four facts come from an index** where all of the following hold (`docs/sql-new-reads-plan.md`, section 9): the subquery's item is a bare column of its single table, compared in that column's collation (or an INTEGER against a REAL); there is no grouping, `LIMIT` or `OFFSET`; and the `WHERE` is answered whole by an index's point lookups of one value each, with range bounds on the column beside them, the column being the index's next one (or there is no `WHERE`, and an index starts with the column). The read checks whether the key range and its NULL point lookup hold an entry, and finds its first and last entries past the NULLs; only the rows of those entries are read. `EXPLAIN` writes `subquery <n>, its edges from: index <name>: <range>` in place of the subquery's block.
  - **Several columns.** For an uncorrelated `IN` or quantified comparison of several columns, the subquery's rows are kept whole, each once. The rows with no NULL are sorted, so that a row value with no NULL is searched for among them; the rows that hold a NULL are kept apart, and each is compared in turn. A row value that holds a NULL is compared with every row.
  - **A row subquery runs once per row of the enclosing query**, however many of its columns are read. Uncorrelated, it runs at most once per statement, and its row is kept. Correlated, it runs when the first of its columns is reached, and its row is kept with the captured values it ran for, so that another of its columns reached for the same values takes the row from there (only the last row is kept).
  - **A correlated scalar subquery, `EXISTS`, `IN` or quantified comparison runs once for each set of the values it captures**, together with its operand's value for an `IN` or a quantified comparison. Its answer is kept for the statement, keyed by those values: up to 1,024 answers per subquery, each of no more than 1 KiB including its values, none dropped. Past that, the subquery runs each time it is evaluated. Two values are the same only where they are the same value: `-0.0` and `0.0` are two values, a NaN is the same value as a NaN with the same bits (as in section 5.3), and every NULL is the same value. A row subquery keeps only its last row, and a row `IN` or a quantified comparison of rows keeps nothing.
  - **Where it is reached.** In a `WHERE`, a subquery runs for each row that the conjuncts before it keep; in a select item, for each row of the result (where the query has an `ORDER BY` with a `LIMIT` or `OFFSET`, only for the rows of that window). Each run reads its table. With an index on the column the subquery compares with the outer one (`o.user_id = u.id`), a run is one search of that index ("Reading through an index"); with none, a run is a scan of the table for each outer row, unless the rule makes the subquery a join (below).
  - **Early stops.** A scalar subquery's run and a row subquery's run stop at the second row; an `EXISTS` stops at its first row; a correlated `IN` at the first equal value or row; and a correlated quantified comparison at the first value that decides it (a TRUE comparison for `ANY`, a FALSE one for `ALL`) or, for a NULL `x`, at its first row. A subquery that sorts or groups reads everything first.

- **A correlated subquery can be made a join** (`docs/sql-subquery-joins-plan.md`).
  - **Which subqueries.** A correlated `EXISTS`, `NOT EXISTS`, `IN`, `NOT IN` (with both sides never NULL) or scalar aggregate qualifies when its correlation is equalities between its own bare columns and the outer values (`o.user_id = u.id`); it is one query block whose conjuncts cannot raise an error and which has no `LIMIT`; it is written once in the query; and it stands as a whole conjunct of the `WHERE` (or of an inner join's `ON`) or anywhere in a select item.
  - **How.** Such a subquery is read once, as a subquery in `FROM` named `s<number>`: either the values its correlating columns hold, each once (`SELECT DISTINCT`), or its aggregates grouped by those columns. This set is joined to the query on those columns: `JOIN` for `EXISTS` and `IN`; `LEFT JOIN` with `s0.c IS NULL` for `NOT EXISTS` and `NOT IN`; and `LEFT JOIN` for an aggregate, its `count` read as `coalesce(s0.count, 0)`.
  - **The rule** makes the join where all of these hold: no index answers the correlation (the subquery's plan, run for each row, would scan for each outer row); the query can keep more than one row (no key is fixed to constants); and, for `EXISTS` and `NOT EXISTS`, the correlation's outer columns are a key of the query's rows (otherwise each set of outer values is answered once anyway, as described above), and an `EXISTS` is not under a `LIMIT` without an `ORDER BY` (where its runs stop early). Otherwise the subquery runs as described above.
  - **Statistics widen the rule** (`docs/sql-heuristics-plan.md`, section 8; the subquery's table must be analysed, `ANALYZE`). An aggregate, an `IN` or a `NOT IN` of one table, whose correlation an index answers, is made a join where the join costs no more than a run, for each outer row. The join's cost for each outer row is the set's rows, each tried against the row at 0.3 rows walked per try (`S * 0.3`), plus the set's making (its one read and its `DISTINCT` or grouping, taken as twice the `L` rows it reads) shared among the `n` outer rows (`2 L / n`). A run's cost is one search of the index plus the rows that one value of the correlating columns holds (the rows the analysis saw divided by the index's number of values for those columns), each read by id, that read costing no more than the table's rows. Here:
    - `S` is the number of values of the correlating columns that the index answers (each compared in its column's collation), by the index's statistics, multiplied by the number of values of each other correlating column and of the `IN`'s item, each taken by an index that starts with it and compared in its column's collation (otherwise the table's rows), and each grown with the table since its analysis.
    - `n` is the number of rows the subquery runs for. In a conjunct, it is no more than the rows the query's reads return, and under a `LIMIT` with no `ORDER BY`, grouping or `DISTINCT`, it is the window over what the conjunct keeps. In a select item, it is the rows the items are computed for, which under a `SELECT DISTINCT` is every row past its grouping.
  - **`EXISTS` and `NOT EXISTS` by statistics.** An `EXISTS` or a `NOT EXISTS` whose outer columns are not a key is made a join where those columns are one table's columns with at least 1,024 values as analysed (`MANY_VALUES`, the number of answers a correlated subquery keeps, past which nearly every outer row runs it). The values are counted by the statistics of an index of that table that starts with those columns (a column named by two equalities counted once), and are taken as no more than the rows that reach the conjunct.
  - **With the set keyed** (`docs/sql-new-reads-plan.md`, section 4 and its gate 1): where an index answers the correlation and the query has no `LIMIT` without a sort key, the first widening prices the set materialized and keyed. For each run, the cost is a probe of the key (0.1 rows walked per comparison, `log2 S` comparisons) and its matches tried (`S` divided by the number of values of its keys, 0.3 each); the key is built once (`0.1 S log2 S`) and shared among the runs, besides `2 L / n`. The same widening weighs an `EXISTS` and a `NOT EXISTS` this way too, where their outer columns are a key of the query's rows or one table's columns past `MANY_VALUES`; a run of theirs is priced as reading the rows of its value divided by the rows its plan finds per run, since such a run stops at its first row. In measurements at 100,000 users and 1,000,000 orders, statements of many values whose runs read through an index took the keyed set, and the rows walked fell from 22.8 to 73.0 million down to 1.7 to 3.2 million.
  - None of these widenings applies to a table that has not been analysed. Where a candidate needs them, the query's table lengths and statistics are read to plan it.
  - **A query of one table with an `ORDER BY` and a `LIMIT`** (`docs/sql-ordered-reads-plan.md`, section 13): where no index's order satisfies its sort keys within the read-in-order budget, or the query groups or is a `SELECT DISTINCT`, the query reads every row its `WHERE` keeps and sorts them whether or not its subqueries are made joins, so a join costs it no read in order, and the subqueries of its conditions are made joins as in any query.
    - **A subquery in a select item** is computed for the window's rows alone, so it is asked with the window's rows as `n`, and priced (`docs/sql-rule14-items-plan.md`). Its set, materialized and keyed by its correlating columns, is probed for every row the query keeps before the sort, so the subquery is made a join only where `4 C + 0.1 S log2 S + 0.25 S + K (0.1 log2 S + 0.3)` is no more than `W R`. Here `C` is the set's estimated cost (its read, taken 4 times: `ITEM_SET_MAKING`, measured at 3.2 to 3.4 times its read); `S` its estimated rows (the logarithm taken of at least one); `K` the rows the query keeps; `W` the window's rows; and `R` a run's estimated cost. A number that is not estimated leaves the decision to the rule.
    - Measured on two tables of 10,000 rows, with no index answering the correlation, the join is made from a window of 6 rows. At `LIMIT 10` it took 0.72 of the runs' time, and at `LIMIT 1000` 0.01 (before the set was keyed, when it was probed row by row, such a join took 787 times as long as the runs at `LIMIT 1`).
    - The join is never made in a query that groups, or whose order decides a value of the enclosing query. In a `SELECT DISTINCT`, which computes its items for every row it reads, the subquery is asked as in any query.
  - **Where an index's order satisfies the sort keys**, the query may read in that order and stop, running a subquery only for the rows it reads. So the rule is asked with those rows as `n`: four times the rows the query expects to read (no more than the index's ranges hold).
    - A set the rule would make is made where `n` is at least 2 (`SET_MAKING`), and for an `EXISTS` where `n` is at least twice the rows a run is expected to find (a `NOT EXISTS` walks every row of its run for each row it keeps, and is taken at 2). The widenings by statistics use this `n` too.
    - Sets are made only where every conjunct holding a subquery is made a join; otherwise none is (a block made a join that still has a conjunct holding a subquery is taken to sort all its rows, which would lose the read in the index's order and its early stop).
    - A subquery in a select item is asked with the window's rows as `n`, priced the same way with `K` the rows the read in order may read, and is made a join only once every conjunct's set stands.
    - A set found too large to materialize undoes every conjunct's set made before it, and then no item's set is made.
  - **The set's size.** A set whose estimated rows, at 128 bytes per row, exceed 64 MiB is not made. A set that is made is materialized in memory outside that budget and, when it is read after the query's tables, keyed by its correlating columns ("Joins": each outer row finds its matches by a search of the key).
  - **Conditions carried into the set.** A condition of constants on the outer column is carried into the set (`WHERE u.id > 2` gives the set `user_id > 2`).
  - **When the set is read.** Where the order of the query's rows decides a value (a grouping, a `DISTINCT`, an arm of a compound) or decides which rows are returned (a `LIMIT` with no `ORDER BY`), the set is read after the query's tables. Elsewhere, the planner may read the set first and look up the query's table.
  - **Conjuncts that can raise an error.** A conjunct that can raise an error, written after the subquery or at a later table, waits for the set, so that it is evaluated only on the rows the subquery would have kept.
  - **Not made a join:**
    - an uncorrelated subquery (`WHERE id IN (SELECT user_id FROM orders)` runs it once and looks its values up);
    - a quantified comparison;
    - a row `IN`;
    - a scalar subquery with no aggregate, or with an INTEGER `sum`;
    - a scalar subquery in an item of an aggregate query with no `GROUP BY`, whose correlation reads only values from further out (over no row, that query's one row of NULLs would read NULLs from the set);
    - a subquery under `OR` or `NOT`, or in a `HAVING`, a sort key or an aggregate's argument;
    - a subquery in an `UPDATE`'s or a `DELETE`'s own `WHERE`;
    - a correlation by a comparison other than equality (`o.at > u.joined`).

- **An aggregate inside a subquery belongs to the subquery**: `(SELECT count(*) FROM b WHERE b.a_id = a.id)` counts `b`'s rows, and does not make the enclosing query an aggregate query. Its argument can read the subquery's columns and outer columns together (`sum(b.y * a.rate)`). An aggregate whose argument reads only outer columns is rejected with `Invalid`, `an aggregate in a subquery that reads only the query around it`, at the call (SQLite makes it an aggregate of the outer query). An outer aggregate cannot be written inside a subquery, although an outer alias of one can be named where that alias is found.

- **A subquery in `FROM`**, `(SELECT ...) [AS] alias`, with the alias required, is a source.
  - **The order of its rows.** Its rows are its query's result. They come in its query's order where the enclosing query reads it alone, with no `ORDER BY` of its own, or groups, or is a `SELECT DISTINCT`. Where the enclosing query joins it or sorts its rows, the subquery's `ORDER BY` (with no window) is left out, and its rows come in no order of their own, as SQLite's do. The exception is where the order of the enclosing query decides a value further out: where that query stands in the `FROM` of a query that groups or is a `SELECT DISTINCT`, or of one that passes its order on to such a query, or where that query is an arm of a plain `UNION` that can hold two of its rows equal. There the `ORDER BY` is kept, where SQLite leaves it out: in `SELECT g, name FROM (SELECT * FROM (SELECT * FROM t ORDER BY code) s ORDER BY s.g) q GROUP BY g`, the sort by `g` leaves its ties in `code`'s order, and each group shows its row of least `code`.
  - **One table with no `ORDER BY`.** Where its order decides a value further out and it is one table with no `ORDER BY`, its rows come in row id order, as a scan returns them, merged or not: `SELECT g, name FROM (SELECT * FROM t WHERE c IN (1, 9)) s GROUP BY g` shows each group's row of least id, even though an index on `c` returns the rows in `c`'s order.
  - **Its columns** are its result columns. They are named as they are: a column item by its stored name, an alias as written, and an expression by its text, which needs quotes to be named (`t."x + 1"`). They have their items' types; an untyped NULL is rejected with `Invalid` (`a column of no type in a subquery in FROM: write a CAST`, at its select item). A TEXT column is compared by its item's collation (a written `COLLATE`, otherwise its column's, otherwise none, which takes the other operand's or `binary`). The columns are never NOT NULL. Two columns of one name are allowed and are returned by `*`; naming one of them is `Ambiguous`.
  - **Its scope.** It sees nothing outside itself: not the tables beside it, and not the query around a subquery it stands in.

- **A subquery in `FROM` that only selects rows and columns is merged** into the enclosing query. Such a subquery is one `SELECT` with no grouping, no `DISTINCT` and no `LIMIT`, not a compound, its `ORDER BY` left out as described above or, where the enclosing query reads it alone and has none, taken as that query's order. Its tables become sources of the enclosing query, where the planner picks their indexes and orders their loops with the rest; its `WHERE` stands beside the query's; and each of its items is put in where its column is named, a constant being folded into the form around it. So `SELECT * FROM (SELECT * FROM big) t WHERE t.id = 5` reads one row of `big` through its key, as `SELECT * FROM big t WHERE t.id = 5` does, and nested subqueries are merged one into another. A subquery is **not merged** where:
  - the enclosing query runs for each row (a correlated subquery's query, and each arm of its compound). The exception is where all of the following hold, and then the subquery is merged (`docs/sql-heuristics-plan.md`, section 9):
    - merged, the read of one of its tables would take an index for an outer reference: `EXISTS (SELECT 1 FROM (SELECT * FROM orders WHERE status = 1) o WHERE o.user_id = u.id)` reads `orders` through its index on `user_id` for each run, where unmerged it materialized the open orders and tried them all;
    - that index is the one the pick for a made read (a read whose ranges are made when it opens, from a value known only then; section 4, "Reading through an index") takes: an index on `status` that comes first in the table's schema would take `status = 1`, and the subquery is then not merged;
    - the index is taken in the equality's collation;
    - none of the subquery's conditions can raise an error, nor would a condition of the query once the subquery's items are put in;
    - the query, with the items put in where named, stays within its budget.

    A correlated subquery made a join (above) is made of the merged query as it would have been of the unmerged one.
  - the subquery holds a `RIGHT JOIN`, or is itself joined by `LEFT` or `RIGHT JOIN` in a join;
  - an outer join fills it (with NULLs) and an item that is not a bare column is named anywhere but in its own `ON` (`1 AS one` read past a `LEFT JOIN` is NULL in a filled row; SQLite merges such a subquery anyway and still gives that NULL, through a form of expression that asks whether its row was filled, which this database does not have, so here the subquery stays unmerged);
  - the enclosing query groups with no `GROUP BY` and names such an item in a select item, its `HAVING` or a sort key (over no row, its one group shows a row of NULLs: `SELECT count(*), t.one FROM (SELECT 1 AS one FROM e) t` gives 0 and NULL over an empty `e`);
  - an item that is named holds a subquery;
  - its `WHERE` has a conjunct that reads no column and is not a constant;
  - the copies of its items would come to more than 1,024 nodes, or make a tree taller than 128 levels.

- **A subquery in `FROM` that stays** (a grouping, a `SELECT DISTINCT`, one with a `LIMIT`, a compound, or one of the cases above) is computed at most once per statement, when the source is first read. Its rows are used as they are made, or kept in memory outside the 64 MiB budget:
  - **Read as its rows are made**: where it is the only source of its query block, or the first table of the block's loops, and the block runs once per statement (the statement itself, an uncorrelated subquery, a subquery in `FROM`, or an arm of a compound that does). No row of it is kept, and it stops as soon as the enclosing query needs no more rows: `SELECT * FROM (SELECT * FROM a UNION ALL SELECT * FROM a) s LIMIT 10` reads ten rows of `a`. A grouping, a `SELECT DISTINCT` and a sort inside it still read every row, and hold their groups or rows, before they give the first; a plain `UNION` holds the rows it has seen.
  - **Held**: anywhere else. It is a later table of the loops, or it is in a correlated subquery, which reads the rows again at each run. So is a third subquery read while two others are giving their rows: at most two do so at a time (`OPEN`), because each keeps its place on the stack. The count is made when the statement runs, so `EXPLAIN` does not show it.
  - Each of the query blocks in progress at once has its own 64 MiB for the tables its joins materialize: up to three along a chain of subqueries in `FROM`.
  - **Conditions carried inside.** A condition of the enclosing query on the subquery's columns alone, written or inferred through an equality (`t.user_id = u.id AND u.id = 2` gives `t.user_id = 2`), that cannot raise an error, holds no subquery and reads no outer value, is **carried inside**, with each item it names put in its place. It goes into the subquery's `WHERE`; for a grouping, into its `WHERE` where the condition compares a key alone with constants in the key's collation, otherwise into its `HAVING`; and into every arm of a compound, with each arm's own item in its place. Under a `DISTINCT` or a plain `UNION`, the condition goes in only where it compares each TEXT column in the collation the `DISTINCT` or `UNION` compares that column by, so that it gives one answer for the rows they hold equal. Nothing is carried in beside a `LIMIT`. Where an outer join fills the subquery, only its own `ON`'s conditions go in, not the `WHERE`'s (`u LEFT JOIN t ON .. WHERE t.x IS NULL` asks for the rows of `u` with no row of `t`). The condition stays outside too.
  - **In a join**, a subquery that stays is materialized, or is the outer side, read as its rows are made, with the other tables looked up or materialized.
  - **For the planner's estimate**, it has the rows its own plan is estimated to return, rounded up: what its read keeps, after the conditions carried in; for a grouping, no more than the product of its keys' numbers of values (a table's length for the one column of a unique index, otherwise a tenth of it), and one for one group; for a `DISTINCT`, as a grouping by its items; and its `LIMIT` if that is less. So `(SELECT g, count(*) FROM big GROUP BY g)` on 200 rows is 20, and with `WHERE g = 3` carried in, 10.

- **What a subquery costs**: a subquery is planned with the statement, and estimated. For the estimate, a block of one table reads its table's length, and the plan of a join inside a subquery reads its tables' lengths, as any join does. An uncorrelated subquery runs once. A correlated subquery runs once for each row that reaches it, as the planner's estimate counts it ("Joins": a run for each row that reaches its conjunct), although a run whose captured values were met before takes its kept answer (above); each run is planned already, and reads its table through an index or by a scan. A subquery in `FROM` that stays runs once, whole or, read as its rows are made, as far as the enclosing query needs it (the estimate counts it whole either way); a merged one is read as the tables of the enclosing query are.

- **Parameters** in a subquery are bound once, when the subquery is planned, and are numbered by where they stand in the text (section 5.7). This includes parameters in a subquery in `FROM`, even though it is planned before the select items written before it.

- **The plan's `Debug` form** shows a subquery where it stands, as `Scalar(Subquery { id, node, captures, span })`, `Exists(..)`, `InSubquery { operand, subquery, .. }` (also for `= ANY` and `<> ALL`) or `Quantified { operand, rest: Quantified { op, all, subquery, .. } }`. Its `node` is a query's plan, and `captures` says where each captured value comes from: `Column(p)` of the row around it, `Outer(k)` for a value it captured itself, or `Alias(..)`. A captured value in an expression is `Outer(k)`.
  - A subquery in `FROM` that stays is the source `Derived { name, id, node }`; a merged subquery's tables are sources of the enclosing query, `Table(..)`.
  - A row form is `Row(..)`: `Compare { op, left, right, .. }`, `Between { operand, low, high, negated, .. }`, `In { operand, list, .. }`, `InSubquery { operand, subquery, .. }` or `Quantified { operand, op, all, subquery, .. }`. A row subquery's column is `Element(RowColumn { subquery, column })`, with the subquery shown at its first column and as its number (`#0`) at the others.
  - A row `=` or `<>` shows as the `Logical` `AND` or `OR` of its pairs: the form does not record that a row was written.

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

**`UNION` and `UNION ALL`.** A compound query joins two or more `SELECT`s with `UNION` or `UNION ALL`, and has a single `ORDER BY` and a single `LIMIT` after the last `SELECT`: `select (UNION [ALL] select)... [ORDER BY key, ...] [LIMIT count [OFFSET offset]]`. Each `SELECT` in a compound is an **arm**.

- **The rows.** `x UNION ALL y` returns the rows of `x` followed by the rows of `y`. `x UNION y` returns the same rows, but each distinct row only once. A chain is applied from left to right. As a result, the rows of every arm up to and including the arm after the last plain `UNION` are returned once each, and the rows of the arms after that are returned in full. For example, `a UNION ALL b UNION c` returns the rows of all three arms once each, while `a UNION b UNION ALL c` returns the rows of `a` and `b` once each and then every row of `c`, including rows of `c` equal to rows returned before. A plain `UNION` also removes duplicates within a single arm: `SELECT a FROM t UNION SELECT a FROM t WHERE FALSE` returns the same rows as `SELECT DISTINCT a FROM t`.
  - **A `UNION` that can drop no row is run as a `UNION ALL`**, and holds nothing in memory. Counting back from the last arm whose rows are returned once, an arm's `UNION` is run as a `UNION ALL` where the arm's own rows are already distinct (its select items contain a key of its rows, compared as the compound compares them, or the arm returns only one row) and the arm, in some column, cannot match any arm before it; the count back stops at the first arm that does not qualify. An arm cannot match an earlier arm in a column when the two give different constants there, or when conditions of constants in its `WHERE` restrict the column to values that the other arm's conditions exclude, in the column's collation. Examples: `SELECT 'u', id FROM users UNION SELECT 'o', id FROM orders`, and `... WHERE id < 2 UNION ... WHERE id >= 2`. The rows returned, and their order, are the same as under the plain `UNION`.
- **Equal rows** are defined as for `SELECT DISTINCT`: every column is equal, NULL equals NULL, TEXT is compared by the column's collation (below), and `-0.0` is not equal to `0.0` (SQLite returns one row for the two zeros). Of a set of equal rows, the first one encountered is returned. For example, of `Ann` and `ANN` under `nocase`, the spelling from the earlier arm is returned, and within one arm the row read first.
- **An arm is a query of its own.** Its sources, joins, `WHERE`, grouping, `HAVING`, `DISTINCT` and subqueries belong to the arm alone, and its index is chosen by its own `WHERE` ("Reading through an index"). An arm has no `ORDER BY` and no `LIMIT` of its own, and cannot be put in parentheses: `SELECT a FROM t ORDER BY a UNION ...` and `(SELECT ...) UNION ...` are parse errors, as in SQLite. To sort or limit a single arm, use a subquery in `FROM`: `SELECT * FROM (SELECT a FROM t ORDER BY a LIMIT 3) x UNION ALL ...`. `INTERSECT`, `EXCEPT` and `UNION DISTINCT` do not parse.
- **The result's columns.** Every arm must return the same number of columns, with `*` and `t.*` counted as the columns they expand to. Otherwise the statement is rejected with `Invalid`, `the SELECTs of a UNION give different numbers of columns`, reported at the name of the first table of the first arm whose count differs (at the subquery's alias, if that table is a subquery). The result columns are named by the first arm, as a query's result columns are named; the names and aliases of a later arm are not visible outside that arm.
  - Each result column has a single type across all arms: the type of the column in the first arm whose item has a type. An untyped NULL fits any type. A different type in a later arm is rejected with `Type`, `the SELECTs of a UNION give a column values of one type`, which reports the two types found, at that arm's item (or at the arm's first table name, for a column of `*`). No conversion is made: `SELECT 1 FROM t UNION SELECT 1.0 FROM t` is rejected with this error, where SQLite accepts any mix of types. Write a `CAST` instead. A column that no arm gives a type has no type.
- **A TEXT column's collation** is settled across all arms together, in the same way a comparison settles the collation of its two operands. This applies under `UNION ALL` too.
  - A `COLLATE` written in an arm takes precedence. Two `COLLATE`s with different names written for the same column are rejected with `Invalid`, `two collations written for one column of a UNION`, at the second one.
  - Otherwise, the columns' own collations are used, and they must agree. If they do not, the statement is rejected with `Invalid`, `a column of a UNION from columns of different collations: write COLLATE`, at the later arm's item (or at that arm's first table name).
  - Otherwise, the column has no collation, and `binary` is used wherever it is compared.
  - So `SELECT name FROM a UNION ALL SELECT title FROM b`, where `name` is `nocase` and `title` is `binary`, is rejected, even though a `UNION ALL` compares nothing: write `COLLATE` in either arm. SQLite takes the collation of the leftmost arm's column.
  - A plain `UNION` compares rows by the settled collation. A sort key treats it as the column's own collation, so that inside a sort key, comparing two result columns of different collations is rejected with `Invalid` until a `COLLATE` is written in that key, even if a `COLLATE` in an arm settled one of the two columns' collations. A compound that is a subquery passes the collation on to an `IN`, a quantified comparison, a row subquery, and the columns of a subquery in `FROM`.
- **The tail reads the result row.** The compound's `ORDER BY` and `LIMIT` apply to the result rows. A sort key can be any expression over the result columns, which are referred to by the first arm's names: `ORDER BY n + 1` and `ORDER BY lower(name)` run, where SQLite rejects an expression (PostgreSQL is believed to as well; this was not checked by running it).
  - A later arm's column name, the underlying column of an aliased item, and a qualified name all fail to resolve: after `SELECT a AS n FROM t UNION SELECT b FROM u`, `ORDER BY b` and `ORDER BY a` return `NoColumn`, and `ORDER BY t.a` returns `NoTable` (SQLite accepts all three).
  - A result column that is named by its text must be written in quotes: after `SELECT a + 1 FROM t UNION ...`, write `ORDER BY "a + 1"` (`ORDER BY a + 1` returns `NoColumn`). An alias is the simpler way.
  - When two result columns share a name, a sort key that names it returns `Ambiguous` (SQLite takes the first).
  - An aggregate in a sort key is rejected with `Invalid`, `an aggregate function in the ORDER BY of a UNION`, whether or not an arm groups. A column's position is `Unsupported`, as it is everywhere.
  - In a compound that is a subquery, a name that no result column has is looked up in the enclosing query, as for any sort key.
  - `LIMIT` and `OFFSET` behave as they do for a single query.
- **The order of the rows.** With an `ORDER BY`, the rows come in the order of its keys, with ties in the order the rows were produced. Without one, no order is guaranteed. As currently built, the rows come arm by arm in the order the arms are written, and each arm's rows in the order that arm produces them: an arm on one table in row id order, whatever its access path, and a join in the order of its loops. Under a plain `UNION`, a row comes at its first appearance. SQLite returns them sorted, and a `SELECT DISTINCT` here returns its rows sorted in the order of their columns.
  - **With a `LIMIT` and no `ORDER BY`, this order decides which rows are returned, not only their order**: the first rows produced are returned. So, where `t`'s column `a` holds 3, 1, 3, NULL and NULL, `SELECT a FROM t UNION SELECT b FROM u LIMIT 2` returns 3 and 1, where SQLite returns NULL and 1.
- **What is read.** With no `ORDER BY`, a `LIMIT` stops reading once its window is full: `SELECT a FROM t UNION ALL SELECT b FROM u LIMIT 3` reads three rows of `t`, reads nothing of `u`, and runs none of `u`'s subqueries. `LIMIT 0` reads nothing. An `EXISTS` and a correlated `IN` stop reading as soon as they have their answer.
  - **With an `ORDER BY` and a `LIMIT`, over `UNION ALL` alone, with each sort key a result column**, each arm is given the tail (`docs/sql-ordered-reads-plan.md`, section 11). Each arm receives the sort keys, as the arm's items at the corresponding columns, in the compound's collations and directions (an item that is a constant is left out, since all the arm's rows tie on it), and a `LIMIT` equal to the end of the window. An arm can then read an index in its order and stop early. The compound then sorts the rows the arms return and cuts its window from them.
  - The arms are not given the tail under a plain `UNION`, when a sort key is an expression, when an item contains a subquery, or when the compound's order decides a value of the query that contains it.
  - Which of the rows that tie at the edge of the window are kept depends on the arms' reads. `EXPLAIN` shows an arm's own `limit` and `sort` lines.
  - Otherwise, with an `ORDER BY`, every arm is read in full.
- **What is held in memory**, in addition to the 64 MiB that a join's materialized tables may take: for a plain `UNION`, a copy of every distinct row of the arms up to and including the arm after the last plain `UNION`, kept until the last of those arms ends; with an `ORDER BY`, the rows the sort holds (with a `LIMIT`, at most the rows the window needs). Each arm has its own 64 MiB for materialized tables.
- **Where a compound may appear**: anywhere a query may. That is, as a statement; as an `INSERT`'s source, where each result column's type is checked against its target column at the item that gave the result column its type; and as a subquery of every form, correlated or not, including a subquery in `FROM`.
  - A scalar subquery that is a `UNION ALL` of two arms with one row each raises the error for two rows; as a plain `UNION` of two equal rows, it returns one row.
  - A correlated compound captures its outer references once for all its arms (a value that two arms refer to is captured once), and is run for each row that reaches it, as any correlated subquery is.
  - Under `EXISTS`, the arms' select items are left out when the compound has no plain `UNION`, so `EXISTS (SELECT 1 / 0 FROM t UNION ALL SELECT x FROM u)` is TRUE when `t` has a row. Under a plain `UNION` the items decide which rows are equal, so they are evaluated, and `division by zero` is raised. SQLite evaluates them there too: its `1 / 0` is NULL, but `abs(-9223372036854775808)` in the first arm raises `integer overflow` under a plain `UNION` and not under `UNION ALL`.
  - A compound in `FROM` is never merged into the query around it. Instead, a condition of the enclosing query on the compound's columns is carried into every arm ("Subqueries", above): `SELECT * FROM (SELECT id FROM t UNION ALL SELECT k FROM u) s WHERE s.id = 2` reads each arm through its index.
  - For the planner's estimate, a compound in `FROM` is treated as returning the sum of its arms' estimated rows (each arm's estimated as for a subquery in `FROM`, above; this applies under a plain `UNION` too, since nothing estimates the rows the arms share), or its `LIMIT` if that is smaller.
- **The order of errors.** A compound's errors are reported in this order:
  1. Each arm's parts, and then its forms, from left to right; then the forms of the compound's `ORDER BY`, `LIMIT` and `OFFSET`. All of these are checked before any name is looked up.
  2. Each arm planned in full, from left to right, with its own errors in the order of a single query's.
  3. The number of columns, at the first arm that differs.
  4. Each result column from left to right: its type, then its collation.
  5. The sort keys and the window.
- **The plan's `Debug` form** shows a compound as `Union(Union { arms, once, by, output, order, window })`. `arms` holds each arm's query plan, with no sort key and no window. `once` is the number of leading arms whose rows are returned once each (0 for a chain of `UNION ALL` alone). `by` is the collation each column is compared by.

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

**Reading through an index.** The planner splits the `WHERE` clause at its top-level `AND` into conjuncts, and finds the conjuncts that an index can answer:

| Conjunct (`c` a column, `k` a constant) | What it gives the index on `c` |
| --- | --- |
| `c = k`, `k = c` | A point lookup |
| `c < k`, `c <= k`, `c > k`, `c >= k`, and the same with `k` on the left | A range bound |
| `c BETWEEN k1 AND k2` | Two range bounds, both inclusive |
| `c IN (k1, k2, ...)` | A point lookup for each element that is not NULL; each value once |
| `c IS NULL` | A point lookup of NULL |
| `c IS NOT NULL` | The range bound "after NULL" |
| `c = k1 OR k2 = c OR c IN (k3, ...)`, where every arm is a point lookup on the same column | The `IN` it is read as: a point lookup for each element that is not NULL |
| `flag`, `NOT flag`, `flag IS TRUE`, `flag IS FALSE`, where `flag` is a BOOLEAN column | A point lookup of TRUE, or of FALSE |
| `flag IS NOT TRUE`, `flag IS NOT FALSE` | A point lookup of the other value, and a point lookup of NULL |
| `c LIKE 'stem%'`, or any pattern with a stem | The stem's key range: from the stem (inclusive) to the stem's end (exclusive). The `LIKE` stays in the filter |
| `c > ANY (subquery)`, `c >= ANY`, `c < ANY`, `c <= ANY` (or `SOME`), with the subquery uncorrelated | A range bound, made when the read opens: from the least value (`>`, `>=`) or up to the greatest (`<`, `<=`) |
| `c > ALL (subquery)`, `c >= ALL`, `c < ALL`, `c <= ALL`, with the subquery uncorrelated | A range bound, made when the read opens: from the greatest value (`>`, `>=`) or up to the least (`<`, `<=`) |
| `(c1, c2, ...) = (k1, k2, ...)` | Its pairs, `c1 = k1 AND c2 = k2 AND ...`: a point lookup on each column |
| `(c1, c2, ...) > (k1, k2, ...)`, `>=`, `<`, `<=`, and the same with the constants on the left | A **row bound** (see below) |
| `(c1, c2, ...) BETWEEN (k1, k2, ...) AND (j1, j2, ...)` | Both row bounds, inclusive, on the same index: from one key to the other. The `BETWEEN` stays in the filter |
| `(c1, c2, ...) IN ((k1, k2, ...), ...)` | **Row points**: a point lookup over several columns for each row that contains no NULL; each row once |
| `(c1, c2, ...) IN (subquery)`, or `= ANY`, with the subquery uncorrelated | A **row set**: row points made when the read opens, from the subquery's rows that contain no NULL. The `IN` stays in the filter |

A **row bound** applies to the index whose columns, starting from `c1`, are `c2, ...` in order. It reads from or up to the key `(k1, k2, ...)`, which is excluded for `>` and `<` and included for `>=` and `<=`. A row bound by `>` or `>=` leaves the filter; one by `<` or `<=` stays in it.

The table's terms, and the rules behind each row, are as follows:

- **`k` is a constant**: a literal, a parameter, or an expression of constants that folds to a value (`2 + 3`). A constant used for an index is never NULL: `c = NULL`, and `c = ?` given NULL, are NULL for every row and use no index. A constant expression that fails to fold (`c = 1 / 0`) is kept, and raises its error when a row reaches it.
- **Or a value known when the read opens** (section 4, "Subqueries"). The following count as values:
  - an uncorrelated scalar subquery (`c = (SELECT max(x) FROM t)`), and, in a subquery, an outer reference, that is, a column of the enclosing query (`o.user_id = u.id`). Either may stand in every form of the table except `LIKE`, `IS NULL` and `IS NOT NULL`, including as each element of an `IN` list;
  - `c IN (subquery)`, uncorrelated and not negated, whose values, called its **set**, give point lookups on `c`.

  A correlated subquery, and an expression over a subquery's value or over an outer reference (`c = (SELECT ...) + 1`), are not values, and stay in the filter.
  - **A read that uses such values has its key ranges made when it opens** (a *made read*): for a one-table query, when the query starts; for a materialized table of a join, when the first row of the join's loops reaches it; and for a table looked up by a join, once for each outer row. The scalar subquery is run at that point, if it has not already run. A NULL value reads nothing, and a NULL among an `IN`'s values is dropped.
  - **The index** is chosen by the same schema-only rule ("The rule", below), with such a value counted as a constant. **A set's column counts as a range with both bounds**: it never makes a unique index whole, and it ends the planner's walk over the index's columns (the walk that builds the key ranges), so `a IN (SELECT ...) AND b = 5` reads the index on `b`.
  - **The set's point lookups are used only if they cost less than a scan**: with `n` key ranges in all and a table of `length` rows, the points are used where `n` searches of the index, priced as "Reading through an index" prices them, cost less than `length`. This is decided when the read opens, from the set's size. Otherwise the set's column is left out, and the read uses the ranges of the columns before it, or a scan. So `WHERE id IN (SELECT user_id FROM orders WHERE ...)` searches the key once for each value of a small set, and scans for a large one.
  - The limit of 64 ranges (below) does not count a set's values, and **the `IN` stays in the filter**: each row read is tested against the set in memory.
  - **For the planner's estimate, a set holds as many values as its subquery is estimated to return**, but no more than the number of distinct values of its column where the subquery returns a bare column (for a row set, as many values as its rows). The set is then estimated as an `IN` of that many values, and its made read as that many key ranges.
  - A made read's row ids are collected and read either by id or by a walk of the table's rows, sorted under a grouping.
  - Under an `ORDER BY` and a `LIMIT`, a made read reads its index in the index's order where that order satisfies the sort keys after the columns its values fix to a single point. For example, `WHERE o.user_id = u.id ORDER BY o.at DESC LIMIT 1` reads one row of the index `(user_id, at)`. Past the budget described below, the read falls back to reading its key ranges and sorting them. On an analysed table, the in-order read is first weighed against the same read sorted, and `EXPLAIN` shows `gives up after: <n> rows, then: its ranges, sorted` (`docs/sql-ordered-reads-plan.md`, section 9).
- **A quantified comparison's bound** (the two `ANY` and `ALL` rows of the table) comes from the four facts kept about its subquery's values ("Subqueries"): the least and the greatest in the comparison's order, whether a NULL was among them, and whether there was a row. The subquery is run when the read opens, if it has not already run.
  - **An `ANY` over no value (no rows, or only NULLs) and an `ALL` over a NULL read nothing**, since they are TRUE for no row.
  - **An `ALL` over no rows gives no bound**, since it is TRUE for every row, including a row where `c` is NULL. The read is then the ranges that the other conjuncts make, or every row.
  - The bound's key range holds exactly the rows the comparison is TRUE for, so **the comparison leaves the filter**.
  - It ranks and counts as a comparison with a scalar subquery's value: one range bound, no point lookup, nothing counted toward the 64 ranges, and a quarter of the rows in the planner's estimate.
  - `c = ANY (subquery)` is `c IN (subquery)`, a set. No index answers `c = ALL`, `c <> ANY` or `c <> ALL` (which is `NOT IN`), a correlated quantified comparison, or one whose operand is not a bare column.
- **A row bound** (`(a, b) > (?, ?)`) requires every element of the column row to be a bare column of the table, and every element of the other row to be a constant (a parameter counts as a constant).
  - The index is used starting at the index column that is the row's first column, provided that column has no point lookups, and continues through the index's next columns as long as they are the row's next columns, in order. On `(a, b)` and on `(a, b, c)`, `(a, b) > (1, 2)` is one key range from the key (1, 2), excluded. On `(a)` alone, or on `(a, c)`, the key is cut to (1), included, and the conjunct stays in the filter. On `(b, a)` it reads nothing of the index, since the comparison's order is not the index's order.
  - After point lookups, the row bound is a range inside them: `tenant = ? AND (placed, id) > (?, ?)` on `(tenant, placed, id)` is one key range within the tenant's entries.
  - Each pair must compare in the order its column's index keeps, as a comparison of a single value must (below). The key is cut at the first pair that does not, with the cut key included, and the conjunct stays in the filter.
  - **A NULL constant cuts the key where it stands**: `(a, b) >= (1, NULL)` is TRUE exactly where `a > 1`, and reads from just after the entries that start with 1. If the first constant is NULL, the read returns nothing.
  - A REAL constant against an INTEGER column is placed as for a single comparison: `(a, b) > (1, 2.5)` reads from after (1, 2), just as `b > 2.5` reads from after 2.
- **A row bound by `>` or `>=` leaves the filter**: every entry from the key onward makes the comparison TRUE, since NULL sorts first. **A row bound by `<` or `<=` stays in the filter**: the range up to (3, 4) holds the entry (3, NULL), for which `(a, b) < (3, 4)` is NULL. With no lower bound, the range starts after the NULLs of the first column, as for a single value.
  - A row `BETWEEN` of constants, not negated, is a range with both bounds, from the low key (included) to the high key (included), each cut as a row bound's key is cut. It stays in the filter whole, since its upper half would stay in any case. If the first constant on either side is NULL, the read returns nothing.
  - A row bound ranks as a range bound on its first column. So, given an index on `(a)` and one on `(a, b, c)`, the two indexes tie on the rule's first three criteria, and its fourth (fewer columns) reads `(a, b) > (1, 2)` through the narrower index, `(a)`; the conjunct stays in the filter.
  - A row bound fixes no column to a single point, so the index's order remains whole for an `ORDER BY` and a `LIMIT`. This gives **keyset paging**: `WHERE (placed, id) > (?, ?) ORDER BY placed, id LIMIT 20` on `(placed, id)` reads twenty entries in the index's order, starting from the previous page's key, with nothing left in the filter; and `WHERE (placed, id) < (?, ?) ORDER BY placed DESC, id DESC LIMIT 20` reads backwards, with the conjunct in the filter. Both need the `ORDER BY` and the `LIMIT`, as any read in an index's order does.
- **Row points** (`(a, b) IN ((1, 2), (3, 4))`) require every element of the operand to be a bare column of the table, with no column repeated; every element of every row to be a constant; every pair to compare in its column's order; and the `IN` not to be negated.
  - Row points are used at an index column that is one of the row's columns, where the `IN` is the first written conjunct that gives that column point lookups, and continue through the index's next columns as long as they are also the row's columns. Each row gives one key range, cut to those columns, each range once, in the index's order.
  - Row points multiply with the point lookups before them, not with each other: `(a, b) IN ((1, 2), (3, 4))` on `(a, b)` is two key ranges, not four, and `t IN (1, 2) AND (a, b) IN (...)` on `(t, a, b)` is four.
  - A row that contains a NULL, or a constant that is not a value of its column's type (`2.5` for an INTEGER column), equals no row and is left out.
  - The `IN` leaves the filter where the index took every column of the row; otherwise (on `(a)` alone, with point lookups on `a`) it stays in the filter.
  - In the rule, the row's columns count as columns with point lookups, and the limit of 64 ranges counts its rows.
- **A row set** (`(a, b) IN (SELECT x, y FROM s)`, uncorrelated and not negated, or `= ANY`) is read as row points made when the read opens, from the subquery's rows that contain no NULL, under the rule of the set (above). It ends the planner's walk over the index's columns, is not counted toward the 64 ranges, and the `IN` stays in the filter. It is a made read.
- **Not read through an index**, and so left in the filter:
  - a row form with an element that is not a bare column of the table;
  - a row bound or row points with a value that is not a constant, such as an outer column (a column of an earlier table in a join), an outer reference, or a subquery's column (`(a, b) = (SELECT x, y ...)` reads by neither pair);
  - a correlated `IN` of rows;
  - `NOT IN` of rows;
  - the ten quantified comparisons of rows.

  In a join, row bounds and row points are used on the first table, and on a materialized table, as for a single table, and a row `=` is split into its pairs. So `ON (o.customer, o.region) = (c.id, c.region)` is two joining conjuncts, which a lookup uses.
- **The comparison must be in the order the column's index keeps**: two values of the column's type in the column's own collation, or an INTEGER compared with a REAL, where the constant is placed in the column's order (`int_col > 1.5` reads from 2). A written `COLLATE` other than the column's own uses no index (`name COLLATE binary = 'x'` on a `nocase` column), and neither does an `IN` with an element in another collation.
- **No index answers**:
  - `<>`;
  - `NOT` of anything other than a BOOLEAN column (`NOT BETWEEN`, `NOT IN`, `NOT LIKE`);
  - an `OR`, other than an `OR` of point lookups on one column (for `c < 5 OR c > 10` or `a = 1 OR b = 2`, several indexes can read it together, see "Several indexes", below, and the `OR` stays in the filter);
  - a comparison of two columns, except where a condition is inferred through them (below);
  - a column inside arithmetic, a `CAST`, a function call, or a `COLLATE` of another order (`a + 0 = 5`, `lower(name) = 'ann'`).

  A function call over constants folds, so `name = lower(?)` does read the index.
- **A `LIKE`'s stem** is the pattern's characters before the first wildcard, where an escaped wildcard counts as an ordinary character (`'a!%b%' ESCAPE '!'` has the stem `a%b`). `'ann%'` has the stem `ann` and `'a_c%'` has `a`, while `'%son'`, `'_nn%'` and `''` have no stem and use no index. An index on the column reads the stem's key range when all of the following hold:
  - the `LIKE` is not negated;
  - its value is the column alone;
  - its pattern and escape are TEXT constants, not NULL, that form a valid pattern: an escape of one character, and a pattern that does not end in its escape (a parameter counts as a constant; in a join, so does a pattern taken from the outer row, "Joins", whose escape must still be a TEXT constant);
  - its collation is the column's own (a written `COLLATE` of another collation uses no index);
  - that collation has an end function (`tables.md`, section 5). `binary` and `nocase` have one; a collation added with `Collations::with` or `with_prefix` has none, so a `LIKE` under it runs by the filter alone.

  The stem's range ranks as a range with two bounds (or one bound, for a stem with no end) on the column after the point lookups: `city = 'Leeds' AND name LIKE 'ann%'` on `(city, name)` is one key range.
- **The `LIKE` stays in the filter**: its key range holds every row the pattern matches, and may hold others that the rest of the pattern rejects (`'a_c%'` reads every `a`), and under `nocase` a few more (the range of `'@%'` holds the strings that begin with `[` to `` ` ``). A pattern with no wildcard (`name LIKE 'ann'`) also reads its stem's range, not a point lookup.
- **An index's key ranges** are built over its columns in order: the point lookups of each column that has them, and then at most one range on the next column, from that column's tightest bounds. `a = 1 AND b > 2` on an index `(a, b)` is one key range; `a IN (1, 2) AND b IN (3, 4)` is four.
  - **A column's point lookups are intersected**: they are the values that every conjunct of point lookups on the column allows, cut by each of the column's bounds that leaves the filter (not a `LIKE`'s bound, and not a row bound). So `a = 1 AND a = 2` and `a = 1 AND a > 5` read nothing (`index ...: nothing`), `a IN (1, 2, 3) AND a IN (2, 3, 4)` reads 2 and 3, and `a IN (1, 5) AND a > 2` reads 5. Where row points come first on a column, they are read as described under "Row points", and a conjunct of point lookups on that column stays in the filter.
  - There are at most 64 key ranges, counted after the point lookups are intersected. An `IN` that would take the ranges past 64 is not used, and neither is anything after it. An `IN` of 4 or more constants, each a single value, that is left in the filter is searched, not compared element by element, so its length adds little to the time of each row tested.
  - A conjunct on a column the index does not reach (`b = 2` alone on `(a, b)`) uses nothing of the index's ranges, although the index may be read past its first column ("Past a first column", below).
  - Bounds that cross (`a > 5 AND a < 3`) still make one key range, which holds no row.
  - A table with no index on the column is scanned whatever its conditions say: `WHERE note = 'a' AND note = 'b'` reads every row, and so does `WHERE FALSE`.
- **The conditions are rewritten first** (`docs/sql-conditions-plan.md`), and the reads are chosen over what the rewrite leaves. The rewrite changes no statement's rows; it changes only which rows are read, and, with no `ORDER BY`, their order.
  - **An `OR`'s common factor** is taken out: `(age = 30 AND name = 'a') OR (age = 30 AND name = 'c')` becomes `age = 30 AND name IN ('a', 'c')`, and `flag OR (flag AND x)` becomes `flag`. An operand of the first arm is a factor where every other arm has the same operand, with operands compared in the order written (`a = b` is not the same as `b = a`, and nothing that contains a subquery is the same as anything), and where the operand cannot raise an error (a column, a constant, an outer reference, a comparison, `BETWEEN`, `IN` of a list, `IS [NOT] NULL`, `IS [NOT] TRUE`, `NOT`, `AND` and `OR`, over operands that cannot raise an error) or, on one table, the operand comes first in every arm.
  - **An `OR` of point lookups on one column** becomes the `IN` of its arms' constants (table above).
  - **A condition is inferred through an equality**: from `a = b`, of two columns of the same type, and a condition of constants on `a` (`a op k`, where `op` is one of `=`, `<`, `<=`, `>`, `>=` and `k` is a constant or an outer reference; `a BETWEEN k1 AND k2`; `a IN (k1, ...)`), the same condition is inferred on `b`. Through a chain of equalities, the condition is inferred on every column of the chain, and `a = c` is inferred from `a = b AND b = c`. For TEXT, a condition is inferred only where every comparison in it uses the equality's collation. Nothing is inferred from an INTEGER equal to a REAL, nor from a condition on a subquery's value.
  - **On one table, an inferred condition is never evaluated**: it is used only where a read takes it as a key range, and dropped where no read does. Every written condition stays in the filter (in the order of section 5.6). So `WHERE id = boss AND boss = 2` reads the primary key at 2, with the filter `id = boss AND boss = 2`; where no index answers an inferred copy, nothing changes.
  - **In a join, an inferred condition is applied at its table**, as a written one is: a read takes it, as a key range or as a lookup's value, or it becomes a conjunct of the table's `filter:` or `joining:`, after the written conjuncts there. This ensures that the rows the estimate counts on it keeping are the rows kept (`p JOIN q ON p.x = q.x WHERE q.x = 5` filters `p` by `p.x = 5` where `p` is read first and has no index on `x`). An inferred condition is left out where the conditions applied before it imply it: a copy is left out where the condition it copies, or another copy of it, is applied at a table read before; and an inferred equality is left out where another equality of its chain joins the table to those before it. An inferred condition that waits for an outer join's group, or comes before one, appears in no `before:` or `after:` line. An inferred condition raises no error, since it compares only columns and constants.
  - In a join, the `WHERE` and the `ON` of every inner join that is inside no outer join's group infer conditions together. Each outer join's `ON` (with, for a `RIGHT` join, the inner `ON`s before it) infers on its own, so nothing is carried from the `WHERE` into an outer join's `ON`: `u LEFT JOIN o ON o.user_id = u.id WHERE u.id = 2` reads `o` in full.
  - The reads these rewrites give are held by a statement's tests against the same statement planned as written.
- **The rule** is the schema-only index-selection rule. Of the indexes whose key ranges take anything, the planner picks the first by these criteria, in order:
  1. a unique index with a point lookup on every column;
  2. more columns with point lookups;
  3. the range on the next column: two bounds before one, and one before none;
  4. fewer columns;
  5. the order in which the indexes were defined.

  The rule reads no row, so it knows nothing of how many rows a range holds: `a > 0` on an indexed `a` reads through the index even if the range holds every row. An index on a TEXT column whose collation the handle lacks is ignored. No index is used for a system table, which is always scanned.
- **By cost, where each candidate has a number** (`docs/sql-counts-plan.md`, `docs/sql-heuristics-plan.md`). Where two or more indexes take the conditions of constants (each is a **candidate**, ordered best first by the rule), the planner asks `tables` how many rows a candidate's key ranges hold (`Tx::index_count`).
  - Each count is two searches of the index, with no slot read between them; the read itself later repeats the searches, through the cache of probed rows.
  - A candidate is counted where the count costs a quarter of the table's length or less (`COUNT_TIMES`, 4). A count of an INTEGER index walks some 9 rows at 1,000 rows and 60 at 100,000, so such a candidate is counted from a table of about 40 rows. A count of a TEXT index, or of a key past an index's first column, whose searches read rows, walks some 100 rows at 1,000 rows, so such a candidate is counted from about 360 rows.
  - The table is then read through the cheapest candidate, where every candidate has a number of its own: its count; a unique index with a point lookup on every column (`id = 5`, one row per range); statistics of its index ("`ANALYZE`", below); or more than `COUNTED_RANGES` key ranges (8), where one range's count would have been counted (then weighed by the shares that the joins' estimate uses). Otherwise the rule picks, so that a count is never weighed against a guess.
  - Each read is priced in rows walked: a search of the index (11 rows walked up to 1,000 rows, 75 at 100,000, 130 at 1,000,000, 750 at 3,000,000; and, where its comparisons read rows, as for a TEXT index or a key past a prefix's column, one row at random for each step among the rows they compare: 9 at 1,000 rows, 19 at 100,000, 200 at 1,000,000 and 300 at 3,000,000); a row by its id (10 up to 300,000 rows, 25 at 1,000,000, 30 at 3,000,000), no more than the table's length (the two reads below); and the cost of evaluating the conjuncts the read leaves on its rows (a correlated subquery's runs). Of equal costs, the first by the rule is taken.
  - So `WHERE x = 1 AND v = 5`, with 5 rows where `x` is 1 and one row where `v` is 5, reads through `v`'s index, where the rule would take `x`'s.
  - A made read (a subquery's value, a set) and a join's lookup keep the rule.
  - A count is made each time a plan is made, and only where the table is chosen by cost or its estimate is requested (`EXPLAIN ESTIMATE`, a join). The count searches the index, and the read then searches it again.
- **By cost, on an analysed table** (`docs/sql-statistics-plan.md`). On a table that `ANALYZE` has statistics for, a candidate that is not counted is weighed by the rows per value of the columns its key ranges fix to point lookups (as described in the part on joins), provided its index has an entry in statistics that record rows. A table analysed while empty, or with an index created since its analysis, is chosen by the rule where a candidate lacks such an entry. A count, where one is made, takes precedence; a unique index with a point lookup on every column keeps its one row per range. A made read's index and a lookup's index stay the rule's choice, with their rows estimated from the statistics.
- **What leaves the `WHERE`**: each conjunct the key ranges answer. That is every conjunct of point lookups on each column that has them, and every bound there that cut them, except a `LIKE`'s; every bound on the range's column except a `LIKE`'s, including the looser ones (the ranges hold the tightest bound of each side, so a looser bound is TRUE for every row they return); a row bound by `>` or `>=` whose whole key the index took; and row points whose every column the index took. The rest form a filter on the rows the ranges return, in the order written: anything past the index's reach, and anything no index answers.
- **How the rows are read.** The row ids from the key ranges are collected and counted, their least and greatest are noted, and they are sorted. Then the rows are read in one of two ways:
  - A few ids are each read by id, with one search of the storage tree for each, which finds the group of some 4 KiB of neighbouring rows that holds the row.
  - Many ids are read by one walk of the table's rows, from the first id to the last, as a scan reads them.

  Either way, the rows come in row id order (before 30 November 2026, rows read by id came in the index's order, which passed over the table once for each value they held). The rows are walked where the number of ids, times the factor of the table's length, is at least the rows that the walk would cost: the ids from the first to the last plus one more row by id for the walk's start, or the table's row count if that is fewer. The factor is `WALK_FACTOR`: 10 up to 300,000 rows, then rising on the logarithm of the length to 25 at 1,000,000 and 30 at 3,000,000. Reading evenly spread ids one by one was measured to cross the cost of one walk of the table on the laptop server at 1 in 9 to 12 of its rows, at every length. The factor is higher past 300,000 rows because ids far apart, or in an index's order, miss the block cache there and cost 125 to 320 rows walked each (`docs/chunked-rows-plan.md`, step 5). So a tenth or more of a short table's rows are always walked, and ids that lie side by side (rows written together) are walked from two onward: one id is read by its id, two adjacent ids are walked, and a thousand ids spread over 100,000 rows are read by id, where the same thousand in one run are walked. A wide range costs about what a scan of the stretch it covers costs, and a narrow one a search per row. The planner reads nothing to make this choice: the executor counts the ids it collected.
- **What it costs**, beyond reading the schema: two searches of the index for each key range, each reading a row at every step (through the transaction's cache of probed rows); the index's slots inside the ranges; and the index's length, if the ranges gave any id. Then, for each row read by its id, one search of the storage tree for the row and one for the record of each large value the row has in a column the statement names; or, for a walk, every row from the first id to the last, with those large values, whether kept or skipped; or, for an index-only scan (below), no row at all. The result is materialized whole, as for a scan.
- **Under a sort, and for a `LIMIT` alone**, the ids are always sorted, so that the rows come in row id order, as a scan returns them. A `LIMIT` alone then stops at the window's last row, although every slot of the ranges was read to sort the ids. **The same applies under a grouping and a `SELECT DISTINCT`**, which read every row the `WHERE` keeps, whatever their tail (except a grouping that an index answers: "Aggregate queries"). For these, no index is read in its order, and no index is chosen for the order alone.

- **An index that holds the order.** A statement with an `ORDER BY` and a `LIMIT` reads through its index in the index's order, or in reverse, when the index's order satisfies the sort keys. That is the case when both of these hold:
  - Every key is a bare column, and a TEXT key is compared by the column's own collation.
  - After leaving out each key on a column that every range holds to one point (`a = 1`), and each column named twice, the remaining keys all have the same direction and are, in order, the first of the index's columns that are not held to a point.

  With an index on `(a, b, c)`: the index holds the order of `WHERE a = 1 ORDER BY b, c`, and of `ORDER BY b DESC` read in reverse; it holds the order of `WHERE a IN (1, 2) ORDER BY a, b`, since the ranges come in the index's order. It does not hold the order of `WHERE a IN (1, 2) ORDER BY b`, `WHERE a = 1 ORDER BY c`, `ORDER BY b, c DESC`, or `ORDER BY b COLLATE nocase` on a `binary` column; those statements sort. Without a `LIMIT`, a statement sorts, except where it uses an index-only scan whose order satisfies the keys ("An index read alone", below): the statement reads every row either way, and reading a row by its id costs more than that row's place in a sort.
- **The budget.** Each row read in the index's order is a search by its id, so the read falls back once it has read more than `n / f` rows, where `n` is the number of rows in the table and `f` is the factor of the table's length (10 up to 300,000 rows, as for the two ways of reading rows above). It then starts again on the sort path: the same ranges, read the cheapest way and sorted, or, where the planner weighed the read (below), the read the planner chose to fall back to. If the window alone is past the budget, the statement sorts at once. So `ORDER BY k LIMIT 10` reads ten rows when nothing else is left of the `WHERE` (on a table of more than 100 rows; a smaller table is scanned and sorted). The same statement, where its filter keeps one row in a thousand, falls back and sorts, having spent about a scan's worth of searches, which is the most the read can waste where nothing weighed it.
- **An index for the order alone.** With an `ORDER BY` and a `LIMIT`, and a `WHERE` that uses no index (or no `WHERE` at all), an index that the handle can open and whose first columns are the keys (as above, with no column held to a point) is read whole in its order, with the `WHERE` as its filter. Of several such indexes, the one with the fewest columns is taken first. Past the budget, that read becomes a scan and a sort.

  **The index a `WHERE` uses is kept** where another index holds the order, on a table not picked by cost (above): `WHERE a > 5 ORDER BY b LIMIT 10`, with an index on each column, reads `a`'s range and sorts.

  **On a table picked by cost the reads are weighed** (`docs/sql-heuristics-plan.md`, section 6). The planner weighs:
  - each candidate read sorted, at its cost;
  - each read in an index's order: a candidate whose index holds the keys under its points (where it is the only one, it is weighed against itself sorted), or an index that holds the keys, read whole. Such a read is expected to read the window's offset and count divided by the share of the rows it holds that the `WHERE` keeps, each row by its id, together with its searches and its filter's runs.

  A read in order is taken where it costs less, its rows are within the budget above, and **its margin** holds: at four times those rows (`EXPECTED_TIMES`, 4), but no more than its ranges hold, it costs no more than the cheapest sorted read. So with 590 rows of 1,000 kept, `WHERE x > 40 ORDER BY v LIMIT 2` reads about 4 rows of `v`'s index in its order. Where 80 rows are kept, `LIMIT 2` sorts `x`'s read: its 25 expected rows by id are within the budget, but at four times as many, 100, it costs more than the sorted read.

  A read in order taken this way also falls back past four times its expected rows, or past the budget above if that is less. It then reads the cheapest sorted read the planner weighed (itself sorted, where none is cheaper), with what its ranges leave of the `WHERE` as its filter. So where the kept rows all lie at the far end of the order, `WHERE z = 1 ORDER BY w LIMIT 10` reads 400 rows by id, not a scan's worth, and then `z`'s rows. A candidate that holds the keys but that the weighing took sorted, or whose read is past the budget, is read sorted from the start. An index read whole past the budget is a scan, and is never weighed against an index.

  `EXPLAIN` writes the fallback under the read: `gives up after: <n> rows, then:` followed by the read it falls back to, with its index, `ids: sorted` and its filter; or, where that read is an index read whole (no `WHERE` it answers), `scan` and its filter.
- **An index that holds the first keys** (`docs/sql-ordered-reads-plan.md`, section 8). With an index on `age`, `ORDER BY age, name LIMIT 10` reads the index in its order, sorts the rows of each run of one `age` value by `name`, and stops at the end of the run in which the window fills. This read is weighed as a read in order is, expecting one run more. A run's length comes from the table's statistics, or is one row where the columns are a key; otherwise it is the guess, ten rows, and the read is then taken only within a wider margin, a quarter of the sort's cost (`ON_A_GUESS`: with the length guessed, runs of 10 rows were 100 to 1,000 times cheaper than the sort, and runs of 10,000 rows 1.09 to 1.19 times more expensive). `EXPLAIN` writes `in order: the first K of M keys` under the `sort` line. **A key stands for its class**: under `WHERE a = b`, an index on `a` holds the order of `ORDER BY b`.
- **Carrying on** (`docs/sql-ordered-reads-plan.md`, section 10), that is, continuing the same read rather than restarting it: when a read of one table in an index's order falls back, it keeps the rows it has already taken, and its fallback skips the rows the first read covered, reading only the rest.
- **Several indexes** (`docs/sql-new-reads-plan.md`, section 11). One table can be read through up to four indexes (`MERGED_INDEXES`). Each index's read is a **part**, whose ids are gathered and sorted. The parts' ids are then joined, as a union (for an `OR`), or met, as an intersection (for an `AND`), an id that comes twice being taken once, and read as one index's sorted ids are, so that the rows come in row id order.
  - **An `OR`** of at most four arms, where each arm is a conjunct, or an `AND` of conjuncts, that an index takes. Each arm is a part, read by its best read (the rule's, or the cheapest where the arm is numbered, as defined below); two arms on one index are two parts. The `OR` stays in the filter whole. Where each part is numbered (counted, as a candidate is, where the parts' ranges together number no more than 8 and their counts cost a quarter of the table's length or less; a unique index with a point on every column; or analysed), the merged read is weighed against the scan and against the best read of one index, at each part's searches, its entries at 0.1 rows walked each (`SLOT`), and the rows of all parts read by id once. Otherwise it is taken only where the table would be scanned. So `WHERE age = 30 OR city = 'x'`, with an index on each column, reads both indexes and each row they give once, and `WHERE c < 5 OR c > 10` reads two ranges of one index.
  - **An `AND`**: to the best read of one index, the planner adds each other candidate on another index that answers none of the conjuncts or columns answered before it, in the rule's order, up to four parts. A part is added where reading it costs no more than half of that best read (`MET_SHARE`) and the parts met cost less; every part must be numbered. The rows are estimated as though the columns were independent, so that where they are correlated each part added loses at most half the best read's cost. What each part answers leaves the filter, as it would for a read of one index.

  Several indexes are read for a query of one table, a join's first table and its materialized tables, an `UPDATE` and a `DELETE`. They are not read for a lookup, a read made when it opens, a read in an index's order, a grouping an index answers, or a statement with an `ORDER BY` and a `LIMIT`. Measured on the laptop server, an `OR` whose arms keep 1 row in 1,000 or fewer was 2.4 to 83 times faster than the same statement read without it, and an `AND` up to 116 times faster. `EXPLAIN` writes `any of:` (for an `OR`) or `all of:` (for an `AND`) under `search`, one `index` line for each part under it, and `ids: sorted`.
- **Past a first column** (section 12). An index of two or more columns whose first column no conjunct takes can still answer the conjuncts on its next columns, by **hops** along its first column, passing over that one column. Starting from the index's start, each value of the first column is found by a search for the first entry past the value before it (the value is taken from the entry, or from its row, read by id; NULL counts as a value), and the ranges of the next columns are read under each value. The ids are sorted and read as one index's are. Every conjunct stays in the filter, including those the ranges answer, so that the read can fall back to a scan.

  This read is weighed where neither of the reads above (an `OR` or an `AND` of several indexes) is taken. A hop costs a search, plus a row by id where the index's entries do not give the first column's value (TEXT, BLOB); each range under a hop costs a search, then one entry for each row, and the rows by id. On a table analysed (the statistics give the values of the first column), the read is taken where four times its cost is within the best other read's cost, and falls back past four times that number of values. On a table not analysed, it is taken **on trial** where the read the table would otherwise take costs no less than a scan, and falls back past the hops that cost an eighth (`TRIAL_SHARE`) of the scan. Measured on trial at 100,000 and 1,000,000 rows, a skip past a first column of 5 values was 20 to 190 times faster than the range of another index the table would have read, and one past 1,000 values fell back, at 1.05 to 1.09 times that read's time. `EXPLAIN` writes `index orders_status_at, past status: at = 20` and, after the filter, `gives up after: <n> values of status, then: a scan`.
- **Only the columns named** (section 13). A table is read only for the columns of it that an expression of the statement names:
  - for a query: its select items, every conjunct that runs on its rows (a fallback's too), its sort keys, the `GROUP BY`'s keys, the aggregates and a `HAVING`, a join's joining conjuncts and the values its lookups take, and the outer references of a subquery;
  - for an `UPDATE`: the columns its assigned values, `WHERE` and `ORDER BY` name;
  - for a `DELETE`: the columns its `WHERE` (none where its ranges answer the `WHERE` whole) and `ORDER BY` name.

  A row's entry is read whole, but no other column is made into a value, and a large value of a column not named is not read (`tables::Tx::get_of` and `rows_of`, `tables.md` section 4). A materialized table, a lookup's kept rows and a key hold only the columns named, and so does a group's shown row. The exceptions are the few rows that an aggregate answered from an index, a hop, and a quantified comparison's edges read: those are read whole. Nothing is weighed: this always applies. Measured, a materialized join of large rows was 3.1 to 8.1 times faster, and a range of large rows 7.5 to 14.4 times faster. `EXPLAIN` writes `columns: <column>, ...` (or `columns: none`) under a read that leaves a column out, after its index lines and before its filter.
- **An index read alone** (section 14), an index-only scan. Where every column the statement names of a table is one that the index's entries give, the read takes those columns from the entries and reads no row. The columns the entries give are:
  - no column at all (an `EXISTS`'s read, or a `DELETE` whose ranges answer its `WHERE`);
  - the index's first column, where its entries hold the column's value: one of INTEGER, REAL or BOOLEAN, as in every index made through SQL on such a column (`tables.md` section 5, "An entry's first value"). An INTEGER or a REAL slot of NULL, which its entry cannot tell apart from the lowest INTEGER, reads its row;
  - a column that every range holds to one value, of a type whose equal values are identical (not TEXT in a collation other than `binary`).

  A lookup's and a made read's ranges are made when they open, so such reads read alone only their first column, or no column. A candidate read alone is priced as read alone where the table is picked by cost, its rows by id taken off; a join's and a write's reads are read alone but priced as reading their rows. The rows come in row id order, the entries sorted by id, as when the rows are read, except where the index's order serves the sort: **an `ORDER BY` with no `LIMIT`** is read in the index's order, or its reverse, where the index holds the keys under the columns its ranges fix and gives every other column named (the keys themselves need not be among the columns it gives: the sort is dropped), and nothing is sorted (where the query would otherwise scan the table, an index read whole that satisfies the keys takes the scan's place, but only where no row has to be read for a slot, that is, where no INTEGER or REAL first column that may be NULL is taken from the entries). That does not apply where the order of the rows decides a value further out. Measured, a range read alone was 2.5 to 3.4 times faster than with its rows read by id, a tenth of a table 18.8 to 54.5 times faster, and a read in the index's order 27 to 47 times faster. `EXPLAIN` writes `rows: <column>, ... from the index`, or `rows: none read`, in place of `columns:`.
- **The same rows as a scan.** For every query that a scan runs without an error, a read through an index gives the same rows, except for which of the rows that tie at a `LIMIT`'s edge are kept: there, any of the tied rows may be kept. **There is one further exception**: a subquery whose value makes a range is run when the read opens, whereas a scan runs it only when a row reaches its conjunct. So over a table none of whose rows reaches the conjunct, or behind a conjunct that keeps no row, a plan can fail with the subquery's error where a scan returns its rows.

  A unique column as the last sort key makes the order total, and then every read gives the same rows in the same order. **An aggregate query and a `SELECT DISTINCT` give the same rows in the same order** through an index as by a scan, ties at a `LIMIT`'s edge included, since both read the rows in row id order. A `SELECT DISTINCT` whose `DISTINCT` is left out because its rows already differ ("`SELECT DISTINCT`") is a plain query, and is read as one. A query that fails through a scan can return rows through an index, which evaluates fewer rows (section 5.6). All of this holds for the `WHERE` of an `UPDATE` and a `DELETE`: they write the same rows through an index as by a scan, wherever the scan runs.
- **The plan's `Debug` form** shows the index (`create_plan`):

```text
Query { source: Table("users"), access: Index { index: "users_pkey", ranges: [Range {
from: Included([Integer(5)]), to: Included([Integer(5)]) }], ids: Any }, filter: None,
output: [..], order: [], window: None, group: None, distinct: None }
```

  In this form, `access: Scan` is a scan, and `ranges: []` reads nothing (`id IN ()`). `filter` is what is left of the `WHERE`; `order` is the sort keys and `window` the `LIMIT` and `OFFSET`; `group` holds an aggregate query's keys, aggregates and `HAVING`; and `distinct` holds the collations a `SELECT DISTINCT` compares its columns by.

  `ids` is `Any` with no `ORDER BY` or `LIMIT` (an `ORDER BY` whose keys all fold to constants counts as none), `Sorted` under a sort and for a `LIMIT` alone, and `InIndexOrder` or `InReverseOrder` where the index holds the order. A read made when it opens is `Made { index, values, ids }`, where `values` is the conjuncts its ranges are made from. Several indexes are `Merged(Merged { parts, all })`, each part a `Part { index, ranges }`, and `all` true for an `AND`. A read past a first column is `Skipped(Skipped { index, ranges, budget })`. The columns read and a read alone are not shown in the form.

  The form is for inspection only, and is not part of the API. The same plan's text, which `EXPLAIN` gives, writes the read with names: `search users`, `index users_pkey: id = 5` ("`EXPLAIN`", below).
- **In a join**, the first table of the loops reads through an index as one table does, with its ids sorted. A later table's conjunct may compare its column with **a bare column of a table read before it** (an outer column) wherever a constant stands in the table above, in every form: `b.k = a.k`, `b.k < a.k`, `b.k BETWEEN a.k AND 5`, `b.k IN (a.k, 3)`, either way round, and `b.s LIKE a.p`, through its pattern's stem. The index is picked by the same rule, over the table's own conjuncts and the joining ones together, and its ranges are made from each outer row by the same cuts, so an INTEGER column joined to a REAL `1.5` finds nothing by `=`. **A NULL outer value reads nothing**, and a NULL in an `IN` list is dropped. An expression over outer columns (`b.k = a.k + 1`) and a correlated scalar subquery are values too, known from the outer row ("Joins" says what happens when one of them fails). The limit of 64 ranges counts an outer column's values before equal ones are dropped. A lookup's ids are sorted, and the table's length is read once per statement. A written `COLLATE` other than the looked-up column's own uses no index, as above.
- **The same rows by any read, in a join.** For one order of the loops, every plan gives the rows that order gives with every table scanned and materialized, in the same order, wherever that reference (every table scanned and materialized) runs. Between two orders, every plan gives the same rows, each as many times. Where a plan's reads evaluate fewer rows, it can return rows where another order fails (section 5.6).
- **A known limit**: a handle that has a collation's name, but not the prefix function an index on that collation was built with (`tables::Collations::with` in place of `with_prefix`), picks the index, and the query fails where a scan would run, with a `Db` error in which `tables::Error::of` finds `tables::Error::NoCollation` (not the `Name` error of kind `NoCollation`, which a collation name the handle lacks gives). The same failure happens for `ORDER BY k LIMIT 10` with no `WHERE`, where the index is picked for the order alone and a sort would run, and for an `OR` whose arms the index takes, read through several indexes, which fails when the plan is made, since the plan reads the table's length (`Tx::index_len`, which opens the table and its indexes) to weigh that read. Such a handle cannot insert into the table either.

Keyset paging by a row bound, each page starting after the last row of the page before:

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

The conditions as they are rewritten before the reads are chosen, as `EXPLAIN` shows them:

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

**`INSERT INTO table [(column, ...)] VALUES (expression, ...), ...`** and **`INSERT INTO table [(column, ...)] query`**

| Part | What it does |
| --- | --- |
| `table` | A table of the partition, found by the rule of names. A `system.` qualifier is rejected with `Invalid`; any other qualifier is rejected with `NoSchema`. |
| No column list | The statement supplies a value for each column of the table, in the table's column order. |
| `(column, ...)` | The columns that receive the values, in the order listed. Each column is found by the rule of names (`NoColumn`), and no column may be listed twice (`DuplicateColumn`). A column that the list leaves out is NULL. |
| `VALUES (..), (..)` | Each parenthesized list is one row, and must have one value for each column of the column list (or of the table, when there is no list); otherwise the statement is rejected with `Invalid`, at the row. An expression in `VALUES` cannot name a column, and a subquery in it is uncorrelated. |
| `query` | A query as described for `SELECT` in section 4 (a join, `DISTINCT`, a `WHERE`, a `GROUP BY` and a `HAVING`, an `ORDER BY` and a `LIMIT`, subqueries). Its result columns are assigned to the target columns by position, never by name, and there must be exactly one result column for each target column (otherwise `Invalid`, at the table's name). The query can read the target table itself, or a system table. |

- **A column that the list leaves out is NULL.** If that column is NOT NULL, the statement is rejected when the plan is made (`Invalid`, at the column list), regardless of the rows. There are no column defaults. A column added with a `DEFAULT` (by `ALTER TABLE ... ADD`, or with a fill value given to `tables::Tx::add_column`) is NULL in a row inserted after the column was added: the `DEFAULT` is the fill value, which is what rows written before the column existed read as, not a default.
- **Each value must be of its column's type** (section 5.1). This is checked when the plan is made, and the error points at the value of `VALUES` (its expression), at the query's select item for a result column of a query, or at the table's name for a column that comes from `*`.
- **A NULL for a NOT NULL column** is rejected by `tables`, as `Db` with `NotNull`, when the statement runs, before any row is written. The error names the column, not the row.
- **The rows are inserted in order**, and each row is given the next row id:
  - For a table of the transaction's base, the id comes from the handle's cache, which a lease fills. A statement makes at most one lease commit, of 256 ids or of as many ids as the statement still lacks (whichever is larger), unless another transaction of the same handle takes ids from the cache meanwhile.
  - For a table the transaction created, the id comes from the table's own counter ([`tables.md`](tables.md), section 7).

  A row id is never shown in SQL. A source query's rows are inserted in the order the query produces them, so with an `ORDER BY` their ids rise with its sort keys. Nothing promises that a later read returns the rows in that order, except a `LIMIT` with no `ORDER BY`.
- **The source query is read in full before the first row is inserted.** So `INSERT INTO t SELECT a + 10 FROM t` inserts one row for each row that was in `t` when the statement started.
- **What it costs**: for each row, the cost of `tables::Tx::insert`, which is a search of each index for the row's place; for a source query, also the cost of the query. Every row is held in memory until the statement ends.

**`UPDATE table SET assignment, ... [WHERE expression] [[ORDER BY key, ...] LIMIT count [OFFSET offset]]`**, where an assignment is `column = expression` or `(column, ...) = value`

| Part | What it does |
| --- | --- |
| `table` | As for `INSERT`. The table takes no alias and is referred to by its stored name: `t.a` is allowed in an expression. |
| `column = expression` | The column is found by the rule of names. No column may be assigned twice in the statement, counting columns inside a parenthesized list (`DuplicateColumn`, at the second occurrence; SQLite takes the last assignment instead). The value is bound against the table's columns and must be of the column's type. A row value in this position is rejected with `Invalid`, `a row value where one value stands`. |
| `(column, ...) = (expression, ...)` | Each column receives the value in the same position: `SET (a, b) = (1, 2)` is the same as `SET a = 1, b = 2`. Each value must be of its column's type (otherwise `Type`, at the value). A row of a different length is rejected with `Invalid`, `columns assigned a row value of a different length`, at the row. A single value (`SET (a, b) = 1`) is rejected with `Invalid`, `several columns assigned one value`, at the value. `(a) = 1` is the same as `a = 1`. |
| `(column, ...) = (SELECT ...)` | A row subquery (see "Subqueries"): each column receives the value of the subquery's column in the same position, which must be of the column's type (otherwise `Type`, at the subquery). If the subquery returns no row, the columns are set to NULL; a second row is an `Evaluation` error. The subquery must have as many columns as the list (otherwise `Invalid`, `columns assigned a subquery of a different number of columns`, at the subquery). A correlated subquery is run once for each row written, however many columns it supplies; an uncorrelated one is run once per statement. |
| `WHERE expression` | As in a query: the rows for which the expression is TRUE are written. They are read through an index wherever the same `WHERE` in a query would read through one. With no `WHERE`, every row is written. |
| `ORDER BY`, `LIMIT`, `OFFSET` | As in a query: the rows written are the `LIMIT`/`OFFSET` window of the rows the `WHERE` keeps, sorted by the keys, or, with no `ORDER BY`, the rows with the lowest row ids. An `ORDER BY` requires a `LIMIT` (a rule of the parser). A sort key names the table's columns; there are no aliases. |

- **Every assignment sees the row as it was read**: `SET a = b, b = a` swaps the two values, and so does `SET (a, b) = (b, a)`.
- **A subquery in an assignment, in the `WHERE` or in a sort key** sees the table's columns as a query's subquery sees its source's columns, and sees the table as it was when the statement started: every row is read, and every subquery is run for the last time, before the first row is written. So `UPDATE t SET x = (SELECT max(x) FROM t) + 1` gives every row the same value, and `UPDATE a SET x = (SELECT sum(o.x) FROM a o WHERE o.id <> a.id)` sums the other rows' original values, whereas SQLite sums the rows it has already written. The `WHERE` reads through an index as a query's does, including a read made when it opens (`DELETE FROM t WHERE id IN (SELECT ...)`). If a subquery raises an error, at any row, the statement changes nothing.
- **The read is finished before the first edit**, so an `UPDATE` never reads a row that it wrote: `SET a = a + 1 WHERE a > 0`, read through an index on `a`, updates each row exactly once.
- **A unique key is checked against the table as the statement leaves it**, not row by row. So `SET id = id + 1` succeeds whatever order the rows are read in, and so does a swap of two rows' keys. A new key that is held by a row the statement does not change is rejected with `Duplicate`, naming that row; a key that two of the statement's own rows would take is rejected with `DuplicateRows`.
- **Every row the `WHERE` keeps is written and counted**, whether or not its values change. The row's version goes up once per transaction, and the row appears in the commit's log. So `UPDATE t SET a = a WHERE id = 1` guards the row against other commits, which a read does not do (section 8).
- **A large value that the statement does not assign** is not written again, and is read only when an expression of the statement names its column.
- **What it costs**: the read, which costs what a query's read through an index or by a scan costs, plus reading every large value, of each row read, in a column the statement names; then, for each row written, the cost of `tables::Tx::update`. Each row's id and new values are held in memory until the statement ends.

**`DELETE FROM table [WHERE expression] [[ORDER BY key, ...] LIMIT count [OFFSET offset]]`**: deletes the rows for which the `WHERE` is TRUE, or the `LIMIT`/`OFFSET` window of those rows, reading them as an `UPDATE` reads them. With no `WHERE`, every row is deleted: each row is read (without reading any of its values, when nothing in the statement names a column) and then deleted individually, each row taken out of every index; all of these deletions are made in the one batch call that applies the statement, and nothing empties the table at once. The table, its schema and its indexes remain: `DELETE` is not `DROP TABLE`.

- **A write's `ORDER BY`, `LIMIT` and `OFFSET`** select the same rows that a query with the same clauses would, and `rows_changed` counts the rows in the window. `DELETE FROM t WHERE old LIMIT 1000` deletes the same thousand rows whichever index its `WHERE` uses: the thousand with the lowest row ids. When rows tie at the edge of the window, which of them are written is not promised (`UPDATE t SET ... ORDER BY k LIMIT 5` with ties at the fifth row); add a unique column as the last sort key to make the choice deterministic. The read, the sort and the window are all finished before the first edit, and a sort key that raises an error changes nothing. `LIMIT 0` writes nothing, but is still rejected with `BuildWithRows` wherever a write of no rows is rejected (see below).
- **The order in which a write's errors are reported** is as follows. First, a source query's parts. Then the forms of every expression, in the order written, with the `ORDER BY` and the `LIMIT` last; a column's position used as a sort key (`ORDER BY 2`) is rejected among these checks, at the literal. All of these are checked before any name is looked up. Then the table; then the column list of an `INSERT`, or the assignments of an `UPDATE` from left to right, each column followed by its value; then each row of `VALUES`, its width and then each of its values; then the `WHERE`; then each sort key, the `LIMIT` and the `OFFSET`; and last, a value that no parameter uses. A subquery is checked in full at the point where the check of the expressions reaches it, and planned in full at the point where its value is bound. Parameters are numbered in the order they appear in the text.
- **A transaction that built an index on a table of its base cannot write rows of that table**, and a transaction that wrote rows of the table cannot build an index on it (`Db`, `BuildWithRows`), as with the Rust API. The write is rejected when it runs, whatever rows its `WHERE` keeps: `DELETE FROM t WHERE FALSE` is rejected too. An `UPDATE` or `DELETE` that kept no row has written none, and an index can still be built after it.
- **The plan's `Debug` form** shows a write's read in the same way as a query's:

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

The rejected `INSERT` wrote neither of its rows, and the transaction remained usable.

**Making keys.** A row's id is not visible in SQL, and nothing in the dialect generates a key: there is no auto-incrementing column, no `RETURNING` clause and no key-generating function. The application generates each key itself and passes it, normally as a parameter, into a column declared `PRIMARY KEY` or `UNIQUE`. The options are:

- **A key generated outside the database** (a random 63-bit INTEGER, or a UUID stored as TEXT or BLOB) is the recommended choice: when two transactions insert at the same time, both commits merge ([`tables.md`](tables.md), section 8). If two transactions ever generate the same key, the second is rejected at its `INSERT` if it can see the first transaction's row, or at its commit, as a constraint violation, if it cannot.
- **A counter kept in a row** works: run `UPDATE counters SET next = next + 1 WHERE name = 'orders'`, then `SELECT next FROM counters WHERE name = 'orders'`, in the transaction that inserts. This gives dense numbers at the cost of allowing only one writer at a time: every transaction that takes a number writes the same row, so when two run at the same time, the second fails with a serialization failure and must be run again.
- **Not `max(id) + 1`**: `INSERT INTO t SELECT max(id) + 1, ... FROM t` runs, but a read is not guarded at commit. Two transactions that start from the same head read the same maximum, and the second fails with a constraint violation, which is not worth another attempt. If the column has no unique key, both rows are inserted.

**`CREATE TABLE [IF NOT EXISTS] name (column, ... [, constraint, ...])`**

| Syntax | What it creates |
| --- | --- |
| `name INTEGER`, `REAL`, `TEXT`, `BLOB`, `BOOLEAN` | A nullable column of the given type. |
| `NOT NULL` | A column that rejects NULL. |
| `COLLATE name` | The collation of a TEXT column, looked up among the handle's collations (`nocase` finds `nocase`). The default is `binary`. |
| `PRIMARY KEY`, on a column or `PRIMARY KEY (a, b)` | The table's primary key: a unique index marked as belonging to a constraint, whose columns are NOT NULL. A table has at most one. |
| `UNIQUE`, on a column or `UNIQUE (a, b)` | A unique key: a unique index marked as belonging to a constraint. |
| `CONSTRAINT name` before a key | The name of the key's index. Rejected with `IndexExists` if any index in the database already has that name. |
| `CONSTRAINT name` before `NOT NULL` or `COLLATE` | Accepted, but the name is not stored. |
| A key's column with `COLLATE` | Accepted if it names the column's own collation (`binary` for a column with no collation). |
| `IF NOT EXISTS` | Does nothing if a table with that name already exists. |

Rejected: `CHECK`, `DEFAULT`, `REFERENCES`, `FOREIGN KEY`, `DESC` on a key's column, and a `COLLATE` on a key's column that is not the column's own collation.

A key with no name is given one: `<table>_pkey` for a primary key, and `<table>_<columns>_key` for a unique key (the column names joined by `_`). If the database or the statement already uses that name, `_2`, `_3` and so on are appended. A generated name longer than 255 bytes is rejected; in that case, name the key with `CONSTRAINT`.

An index's slots take the model's default form: a prefix when the first column is INTEGER, REAL or BOOLEAN, and no prefix when it is TEXT or BLOB.

**`DROP TABLE [IF EXISTS] name`**: drops the table, its rows and its indexes. With `IF EXISTS`, dropping a table that does not exist does nothing.

**`CREATE [UNIQUE] INDEX [IF NOT EXISTS] name ON table (column, ...)`**: builds an index (`tables::Tx::create_index`). With `UNIQUE` the index is unique, but it does not belong to a constraint. With `IF NOT EXISTS`, the statement does nothing if any index in the database already has the name. Rejected: `WHERE`, `DESC`, and a `COLLATE` other than the column's own. The build reads every row of the table on the client. It is rejected, as `Error::Db`, for a unique index that the existing rows violate, and in a transaction that has written rows of the table (`BuildWithRows`).

**`DROP INDEX [IF EXISTS] name`**: drops the index, which is found by its name alone, since an index's name is unique in the database. **Dropping the index of a primary key, or of a `UNIQUE` constraint of `CREATE TABLE`, is rejected** (`Invalid`), with `IF EXISTS` too: nothing drops a constraint, short of dropping its table. An index created by `CREATE UNIQUE INDEX` is dropped like any other. The Rust API can drop all of them.

**`ALTER TABLE name ADD [COLUMN] column`** and **`ALTER TABLE name DROP [COLUMN] column`** (`docs/sql-alter-table-plan.md`): each is one call on `tables`, `add_column` and `drop_column` respectively ([`tables.md`](tables.md), section 6). The table is found in the same way `CREATE INDEX` finds its table, by the rule of names (`NoTable`). A `system.` qualifier is rejected with `Invalid`; any other qualifier is rejected with `NoSchema`. A statement takes exactly one action.

| Syntax | What it does |
| --- | --- |
| `ADD [COLUMN] name TYPE`, with `NOT NULL` and `COLLATE name` | Adds the column as the table's last column, accepting a column definition as `CREATE TABLE` does. A name that matches a live column's name, ignoring ASCII case, is rejected with `DuplicateColumn` (`ADD A` when `a` exists). |
| `DEFAULT value`, after the type | The column's **fill value**: the value that every row written before the column was added reads for it. The value is a literal, `-` followed by a number, or an expression of constants and functions in parentheses (`DEFAULT (1 + 2)`, `DEFAULT (upper('a'))`), evaluated once when the plan is made, as a `LIMIT` is. It must be of the column's type or an untyped NULL (otherwise `Type`, at the expression), and a TEXT or BLOB value must be at most 255 bytes (otherwise `Invalid`). With no `DEFAULT`, or a NULL one, the earlier rows read NULL. |
| `DROP [COLUMN] name` | Drops the live column that the name finds by the rule of names (`NoColumn`). |

- **A `DEFAULT` is the fill value, not a default.** An `INSERT` that leaves the column out gives it NULL, as for any column, and is rejected for a NOT NULL column (`Invalid`, at the column list); an `INSERT` with no column list must supply a value for it. A row that is written again (by an `UPDATE`) stores the fill value as its own value. In SQLite, `DEFAULT` is also the value an `INSERT` that leaves the column out receives; here it is not.
- **A NOT NULL column needs a fill value that is not NULL**, even on an empty table (`Invalid`, `a NOT NULL column added with no DEFAULT, or a NULL one`, at the column's name, reported after all of the column's constraints have been read). The reason: a row that another transaction inserts meanwhile merges, and reads the fill value.
- **What a `DEFAULT` rejects**:
  - a column, bare or qualified (`NoColumn`, `NoTable`);
  - a subquery of any form (`Unsupported`, `a subquery in DEFAULT`);
  - a parameter (`Unsupported`, `a parameter in DEFAULT`, whether or not a value is supplied for it);
  - an aggregate (`Invalid`);
  - a second `DEFAULT` on the same column (`Invalid`, reported before its expression is read).

  A `DEFAULT` whose evaluation raises an error is rejected with that error: `DEFAULT (1 / 0)` is `Evaluation`. Its type is checked before its value: `DEFAULT (1 / 0)` on a TEXT column is `Type`.
- **Rejected on `ADD`**: `PRIMARY KEY` and `UNIQUE` (`Unsupported`, `a PRIMARY KEY or UNIQUE column added to a table`: add the column, then use `CREATE UNIQUE INDEX`), and `CHECK` and `REFERENCES`, as in `CREATE TABLE`. Each error points at the constraint.
- **Rejected on `DROP`** (`Invalid`, at the column's name):
  - a column named by the index of a primary key or of a `UNIQUE` constraint of `CREATE TABLE`, whether or not another index also names it: `a column of a PRIMARY KEY or UNIQUE constraint is dropped only with its table`;
  - a column that another index names: `a column an index names: drop the index first`;
  - the table's last column: `the last column of a table`.
- **It reads and writes no row.** `ADD` writes the schema, and each row written before it reads the fill value. `DROP` writes the schema; the column's values, including its large values, stay in each row until that row is next written. A dropped column keeps its slot: a table can have 4,024 columns over its lifetime, dropped ones included, and adding the next one fails with `Db` (`BadDefinition`); so does an `ADD` after which the table's smallest row no longer fits in a row's maximum length (the smallest row holds NULL in each dropped column and each column that allows NULL, and the shortest value of its type in every other column). The dropped column's name becomes free: a column added later with the same name reads its own fill value, not the dropped values.
- **It returns no rows**, like any schema statement: `rows_changed()` is 0. It runs in the statement's transaction, and is committed or discarded with the rest of it. A later statement in the same transaction is planned against the new schema: `SELECT *` shows an added column last and a dropped column not at all, and a row inserted before an `ADD` in the same transaction reads the fill value, as a row of the base does.
- **It conflicts as every schema change does** (section 8). It conflicts with every other schema change committed since the transaction began, on any table, as a serialization failure of the catalog. A transaction that wrote rows of a table that has been altered since the transaction began fails with a serialization failure of that table. Rows of the table that another transaction wrote meanwhile merge alongside the change, and read the fill value.
- **`RENAME TO` and `RENAME [COLUMN]`** parse, but are rejected with `Unsupported`, `ALTER TABLE ... RENAME`, with no span, before any name is looked up: `tables` has no call to implement them.
- **The order in which errors are reported**: the table (its qualifier, then its name). Then, for `ADD`: the column's name; its constraints in the order written (a `DEFAULT` is evaluated where it stands: its forms, its names, its type, its value, its length); then a NOT NULL column with no fill value. For `DROP`: the column, an index that names it, the last column. A value that no parameter uses is reported last.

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

**`ANALYZE [table]`** (`docs/sql-statistics-plan.md`): reads every row of the named table, or, with no name, of every table of the partition in the order of their names, and stores the table's **statistics** (`tables::Tx::analyze`, [`tables.md`](tables.md) section 5). The statistics are the table's row count and, for each index, the number of distinct values of its first column, of its first two columns together, and so on, compared by the index's own ordering (two names that are equal under `nocase` count as one value, and a NULL is equal to a NULL). `system.statistics` shows them (section 7), and the planner reads them when it makes a plan (see "Reading through an index", and the part on joins).

- **It returns no rows**, like any schema statement, and changes no row: `rows_changed()` is 0. It writes one record per table, in the statement's transaction, and is committed or discarded with the rest of it: a discarded transaction leaves nothing behind.
- **What it reads**: every row of the table. For the duration of the statement it holds in memory each row's values in the columns that an index names, including large values.
- **Statistics go stale.** No insert, update or delete maintains them; they stay as the last `ANALYZE` of the table left them until the next one. An index created since then has no statistics, and a dropped index's statistics are removed; `DROP TABLE` removes them along with the table. Run `ANALYZE` again when a table has changed substantially.
- **What it rejects**: a table that does not exist is a `Name` error (`NoTable`), the table being found by the rule of names. A system table is rejected with `Invalid`, `ANALYZE of a system table`, its span covering the qualified name. Any parameter value is reported as a value that no parameter uses. `ANALYZE` is a keyword only as the first word of a statement (`analyze` is an ordinary name anywhere else), and nothing may follow the table name. **`EXPLAIN ANALYZE` does not parse**, whatever follows it: `EXPLAIN ANALYZE` is reserved for running a statement and reporting what each step read, which is not built.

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

**`EXPLAIN statement`**: returns the plan of any statement the layer runs, as text (`docs/sql-explain-plan.md`). `EXPLAIN` is a keyword only as the first word of a statement, so `explain` is an ordinary name anywhere else. The keyword is accepted only once (`EXPLAIN EXPLAIN ...` does not parse). SQLite's `EXPLAIN QUERY PLAN` is a parse error, and so is `EXPLAIN ANALYZE`, whatever follows it (see "`ANALYZE`", above).

- **It runs nothing.** The statement is planned exactly as `execute` would plan it. Planning reads the schemas and the table lengths that `create_plan` reads (section 3), and under `EXPLAIN ESTIMATE` it also reads the length of every other table. No row is read, no subquery is run, and a write or schema statement changes nothing: `rows_changed()` is 0. As a result, what only a run would find is not found: `EXPLAIN SELECT 1 / 0 FROM t` returns a plan, and so does an `INSERT` that would violate a unique key.
- **The result** has one column, `plan`, of type TEXT, with one row per line. The lines, in order, are the lines of `sql::create_plan(&tx, &prepared, &params)?.to_string()` for the statement, which joins them with line feeds.
- **It rejects whatever its statement rejects**, with the same error. The error's span is measured in the whole text, including the `EXPLAIN` keyword. This covers a bad name, a bad type, or a part the layer does not run (`EXPLAIN COMMIT` is rejected with `Unsupported`, as `COMMIT` is). `EXPLAIN` takes the statement's parameters, and their values are planned in: a missing value, or a value that no parameter uses, is rejected with `Parameter`. The text shows each parameter's value, not `?`.
- **The text is meant for reading and is not guaranteed**: it changes as the planner changes. What is guaranteed is the column, and that each row is one line.

Each line consists of its indentation, two spaces per level, followed by its content. An operation's input is indented beneath it, so a query reads from the last step performed down to the first, with the reads innermost. A line whose first word or words are followed by a colon is a detail of the line above it.

| Line | What it says |
| --- | --- |
| `limit <count> [offset <offset>]` | The `LIMIT`/`OFFSET` window, with its values settled |
| `sort <key>, ...` | Each sort key, followed by `COLLATE <c>` for a TEXT key and ` DESC` if the key is descending. A key that folds to a constant is not listed |
| `distinct`, `distinct by <column> COLLATE <c>, ...` | `SELECT DISTINCT`, and the collation by which each TEXT result column is compared |
| `having <expression>` | Evaluated over the group row; it appears above the `group` line it applies to. Its conjuncts are listed in the order they are evaluated (section 5.6) |
| `group`, `group by <key>, ...` | A single group, or the grouping keys. Under it: `aggregates: <call>, ...`; and, where a group shows the row of its one `min` or `max`, `shows: the row of <call>`. After the keys, `, last first` where the groups are produced last to first (an `ORDER BY` of every key, all descending), and `, by hops of index <name>` where the groups are read by hops along that index ("Aggregate queries"). A read by hops that has a budget then shows `gives up after: <n> groups, then: its rows` under it, with the read it falls back to written under the aggregates |
| `<call> from: <where>` | Under `group`, an aggregate answered from an index, one line per aggregate, in place of the read ("Aggregate queries"). `<where>` is `the length of index <name>`; `index <name>: <ranges>` (a count of the ranges); or `the first of index <name>: <range>` or `the last of ...` (an end of the index). Where a `min` or `max` is answered from an end (`the first of ...` or `the last of ...`) and the `WHERE` keeps a conjunct the index does not answer (a filter left), the line `gives up after: <n> rows, then: the rows read and grouped` is indented under that aggregate's line: the end is read in the index's order until the filter keeps a row, and after `n` rows it falls back to reading the rows and grouping them. The `filter:` line follows all the aggregate lines |
| `scan <source>` | Reads every row, in row id order |
| `search <source>` | Reads through an index. Under it: `index <name>: <ranges>`; or `index <name>, made when the read opens: <conditions>` for ranges built when the read starts from an outer reference or a subquery's result. For several indexes, `any of:` (an `OR`) or `all of:` (an `AND`), with one `index` line per part under it. `index <name>, past <column>: <ranges>` for an index read past its first column ("Reading through an index") |
| `columns: <column>, ...`, `columns: none` | Under a read (a scan, a search, a materialized table, a lookup, or a write's read) that leaves out at least one column: the columns the read fetches. It comes after the read's index lines and before its filter |
| `rows: <column>, ... from the index`, `rows: none read` | In place of `columns:`, under an index-only scan: the columns the index entries supply, or none; no row is read |
| `ids: sorted`, `ids: index order`, `ids: reverse index order` | What a sort, a `LIMIT`, or an `ORDER BY` satisfied by the index's order needs of the row ids; there is no line where nothing needs them. Under a `lookup`, `ids: index order` (or `reverse index order`) appears where loops read in their keys' order look the table up in its index's order (`docs/sql-ordered-reads-plan.md`, section 7); a sorted lookup writes no such line |
| `filter: <expression>` | What the ranges leave of the `WHERE`, its conjuncts in the order they are evaluated (section 5.6): conjuncts that cannot raise an error come first |
| `gives up after: <n> rows, then:` | Under a read in an index's order that the planner weighed. The read falls back after `n` rows read by id (or after the budget of the table's length, if that is less). It then performs the fallback read, the cheapest sorted read the planner weighed, which is written on the lines indented under this one: its `index <name>: <ranges>` line, `ids: sorted`, and its `filter:` (what that read's ranges leave of the `WHERE`). Where the fallback's ranges cover the whole index (no conjunct of the `WHERE` narrows it), those lines are instead `scan <table>` and its `filter:`, because the table is then scanned |
| `gives up after: <n> rows, then: its ranges, sorted` | Under a read built when it opens, read in its index's order (`docs/sql-ordered-reads-plan.md`, section 9). The read falls back after `n` rows read by id (or after the budget of the table's length, if that is less) and reads the same ranges sorted |
| `gives up after: <n> values of <column>, then: a scan` | Under a read past an index's first column, after its filter. The read falls back after `n` values of that column and scans the table, with every conjunct in its filter |
| `gives up after: <n> rows of <table>, then:` | Under `join`, where its loops are read in their keys' order (`docs/sql-ordered-reads-plan.md`, sections 4 to 6). The loops fall back after `n` rows read of their first table, `<table>`. They then run the loops written under this line, which are the cheapest loops with a sort, written as the steps of any join; or the line reads `the same loops, sorted` |
| `in order: the first K of M keys` | Under the `sort` line, where a read in an index's order satisfies only the first `K` of the `M` sort keys (`docs/sql-ordered-reads-plan.md`, section 8). Each run of rows that are equal in those keys is sorted by the remaining keys |
| `join` | A join. Under it are its tables in the order of the loops, outermost first |
| `hold <source>` | A later table, read once and materialized in memory. Under it: its `index` line if it is read through an index; its `filter:`; `keyed by: <equalities>` where it is keyed (the equalities its key is made of, joined by `AND`, which `joining:` also contains); and `joining: <expression>`, the conjuncts that also read an outer table, in the order they are evaluated |
| `lookup <source>` | A later table, looked up. Under it: `index <name>, for each outer row: <conditions>` (a value known from the outer row is written as its expression); `batched` where its outer rows are read a batch at a time; `kept by: <values>` where its rows are kept by those outer values; `filter:`; and `joining:` |
| `fill with NULLs` | The tables that an outer join fills with NULLs are listed under it, with `before: <expression>` and `after: <expression>`, nested as the groups are, each in the order it is evaluated |
| `union all`, `union, arms 1 to <n> given once by <column> COLLATE <c>, ...` | A compound query. Each arm appears under it as `arm <n>`, with its query block |
| `subquery <n>, run at most once`, `..., run for each row` | A subquery. It appears under the line that first names it, with its query block under it; when it is named again, it appears as `(subquery <n>)` alone. A quantified comparison's subquery whose four things come from an index appears as `subquery <n>, its edges from: index <name>: <range>`, with no block. A subquery in `FROM` that is not merged appears under its `scan` as `subquery <n>, in FROM, run once, its rows read as they are made` or, where it is not read first by a block that runs once, `subquery <n>, in FROM, run once and held` (above, "Subqueries"). A merged subquery has no line of its own: its tables are read as the query's own tables, under the subquery's alias where it had a single table (`search orders AS t`), otherwise each under its own name, or as `<alias>_<name>` where the query already has a source of that name |
| `output: <name> <TYPE> = <expression>, ...` | The result columns. This line comes last, at the query block's own indentation (`NULL` for a column with no type). A compound query's `output` line gives only names and types. There is no `output` line under `EXISTS` |
| `update <table>`, `set: ...`; `delete from <table>` | A write, followed by its read written as a query's read, with its `limit` and `sort` above it |
| `insert into <table>`, `values: <n> rows`, `row: ...`; `columns: <column> = #<n>, ...` | For `VALUES`, the rows, of which the first 8 are shown. For a query, the result column each table column takes, numbered from 1, or `NULL`, followed by the query's block |
| `create table`, `column:`, `index:`; `create [unique] index`; `drop index <name> on <table>`; `drop table`; `nothing` | What a schema statement would create, with every name written as it would be stored. `nothing` appears where `IF [NOT] EXISTS` leaves nothing to do |
| `alter table <table>`, `add column: <column>`, `fill: <value>`; `drop column: <column>` | An `ALTER TABLE`. For an added column: the column, written as `create table`'s `column:` line writes it, and its fill value; there is no `fill:` line where the existing rows read NULL. For a dropped column: the column dropped |

**Expressions are written as SQL, with names.**

- **Columns and sources.** A column is written as its name when the query has one table, and as `<source>.<column>` in a join, where the source is its alias, or its name if it has none. The source on a read line is its stored name, `system.<name>`, or `(subquery <n>)`, followed by ` AS <alias>`.
- **Outer references.** A value that a subquery takes from an enclosing query is written `outer(<what it is there>)`, so a name two levels out is written `outer(outer(a.id))`.
- **Subqueries.** A subquery is written `(subquery <n>)`, and a column of a row subquery `(subquery <n>).2`.
- **Constants and parameters.** A constant is shown folded (`WHERE a = 1 + 2` shows `a = 3`), and a parameter is shown as its value.
- **Collations.** A comparison of TEXT always shows the collation it was settled to: after its left operand; on the operand of a `BETWEEN` or an `IN` whose bounds or elements share one collation; after the pattern of a `LIKE`; and on the second argument of `nullif`.
- **Values.** A TEXT value longer than 64 characters, or a BLOB longer than 64 bytes, is truncated and followed by `...`. A control character is written `\u{..}`. A REAL is written with a decimal point or an exponent (`NaN`, `inf`).
- **Names.** A name is written bare if it is an ASCII letter or `_` followed by letters, digits and `_`; otherwise it is written in double quotes, with any control character in it also written `\u{..}`, so that no line contains a line break. A reserved word used as a name is written bare, so such a line does not parse.
- **Aliases named by a subquery.** A select item's alias that a subquery names is written as its expression, `outer(a + 1)`. Inside that expression, an alias that it in turn names from further out is written in full the first time and as `outer(...)` after that, so that the text grows only in proportion to the statement.
- **Parentheses** appear only where precedence requires them.
- **Typed NULLs.** A NULL folded from a typed expression (`CAST(NULL AS REAL)`) is written `NULL`: its type is not shown.

**The conditions are shown as rewritten** ("Reading through an index"):

- an `OR` of point values on one column is shown as the equivalent `IN`;
- an `OR`'s common factor is shown beside what remains of the `OR`;
- a `HAVING` condition on a grouping key is shown in the `WHERE`'s place;
- an inferred condition is shown where a read uses it, on an `index` line or a lookup's index line (`index users_pkey: id = 2` for `WHERE id = boss AND boss = 2`). In a join, an inferred condition is also shown in a table's `filter:` or `joining:` line, where no read uses it and nothing applied earlier implies it. An inferred condition never appears in a `before:` or an `after:` line.

**A range** is written as conditions on the index's columns. These describe a position in the index's order, not a comparison:

- `c = 5` where both ends of the range hold one value;
- `c IS NULL` for the point that an `IS NULL` gives;
- `c >= 1 AND c < 9` for a range's bounds;
- `(a, b) > (1, 2)` for a key that continues past a column (keyset paging);
- `c > NULL`, meaning the rows after the NULLs, where a range has no lower bound of its own.

Several ranges are joined by `OR`; `nothing` means no range, and `all` means the whole index. A read built when it opens writes a template, its constants written as its range would be. A filter is what the ranges leave of the conditions. In addition, these conditions stay in the filter as well: a `LIKE`, a row `BETWEEN`, a set, a row's upper bound, and a row bound whose key the index cuts short (`(c, id) > (2, 3)` on an index of `(a, c)` reads `c >= 2`).

**What is decided when the statement runs is not in the text**, because the plan does not contain it:

| Decided when it runs | Decided by |
| --- | --- |
| Whether the rows of an index's ranges are read by id or by a walk of the table | The factor of the table's length, `WALK_FACTOR` (10) up to 300,000 rows ("Reading through an index") |
| Whether an index read in its order falls back and sorts | Its budget of rows read by id: the table's length divided by that factor, or the `gives up after` value its plan writes where that is less; the read then performed is the one its `then:` names |
| Whether a materialized table is read again for each outer row | `HOLD_BYTES`, 64 MiB |
| Whether a subquery in `FROM` written `its rows read as they are made` is held after all | How many are giving their rows at that moment: a third is held (`OPEN`, 2) |
| Whether a materialized table is keyed, or tried whole | The bytes of its key, 8 per row, against what remains of the 64 MiB |
| Whether a lookup's rows are kept, and which outer rows use them | The values encountered, up to 1,024 sets of them, and the bytes remaining |
| The size of a batch of outer rows | 16, doubling up to 4,096 while the batch's ids stay under 16,384, and the bytes remaining |
| When a value known from the outer row raises an error, or a pattern has no stem: whether the columns before it are read, or the table is materialized and tried | The outer row's values |
| Whether an index entry read by an index-only scan that holds NULL in an INTEGER or REAL column has its row read by id | The entry |
| Whether a set is read as ranges or the table is scanned | The rule of the set ("Subqueries") |
| Whether a quantified comparison's bound is a range, nothing, or every row | The subquery's values |
| Whether an uncorrelated subquery runs at all | Whether evaluation reaches the expression that contains it |
| Whether `LIMIT 0` reads nothing | The executor |

The planner's own numbers are not in the text either; they appear only under `EXPLAIN ESTIMATE`. A plan that contains a join depends on the tables' lengths. A plan for a table whose ranges are counted depends on those counts, and also on the table's length, which prices each read. So the same `EXPLAIN` can produce different lines once a table has grown or its rows have changed.

**`EXPLAIN ESTIMATE statement`** (`docs/sql-estimate-plan.md`, section 8): returns the plan that `EXPLAIN` gives, with every query block estimated and one more line, `estimate: ...`. This line is the last line under each read (a `scan`, a `search`, a `lookup`, a `hold`), and also appears under each `join` and each compound query. `ESTIMATE` is a keyword only directly after `EXPLAIN`, so `estimate` is an ordinary name anywhere else. The numbers are whole numbers, rounded up, measured in rows walked (one row of a scan is 1). As with `EXPLAIN`, the text is not guaranteed.

| Line | What it says |
| --- | --- |
| `estimate: <r> rows read (<from>), <k> kept, cost <c>` | Under a read of one table (of a statement or a subquery), or under the first table of a join: the rows its read collects, where that number came from, the rows the block is estimated to produce (after its filter, grouping, `DISTINCT` and `LIMIT`; for a join's first table, after its filter), and the cost of one run |
| `estimate: for <o> outer rows, <r> rows read each (<from>), <k> kept, cost <c>` | A table that is looked up, or materialized past the budget and read again: the outer rows that reach it, the rows each read collects, the rows it produces for each outer row, and its total cost |
| `estimate: for <o> outer rows, <r> rows held (<from>), <k> kept, cost <c>` | A materialized table: the rows its single read collects; the line says `rows held and keyed` where the table is keyed |
| `estimate: for <o> outer rows, looked up for <v> values, <r> rows read each (<from>), <k> kept, cost <c>` | A lookup whose rows are kept by their values: the number of values it looks up; the other outer rows use the kept rows |
| `estimate: <n> rows, cost <c>` | Under a `join` and a compound query: the rows the block produces and the cost of one run |

`<from>` is one of:

- `guessed`: a length or a share was assumed;
- `unique`: one row for each range of a unique index that has a point value on every column;
- `counted`: the rows the read's ranges hold, from a count made when the plan was made ("Reading through an index"). A read in an index's order that is expected to stop early says `guessed`, its rows being the window divided by the share of rows kept. A read in an index's order that is expected to read every row its ranges hold shows the word that the same ranges would show read sorted (`counted`, `unique`, `statistics` or `guessed`);
- `statistics`: the rows per value of the columns that the read's ranges fix to point values, taken from the table's statistics (`ANALYZE`).

**What a read costs:**

- **A scan** costs its table's length.
- **An index's ranges** cost one search each (priced as "Reading through an index" prices it: 75 rows walked at 100,000 rows), plus 0.1 (`SLOT`) for each entry they hold, plus one row by id for each row they collect (10 up to 300,000 rows), at most the table's length. In an index-only scan the rows by id are left out, except for the share of its entries whose rows are read anyway.
- **Several indexes** cost each part's searches and entries, and their rows once.
- **A materialized table** costs its read plus 0.3 for each materialized row tried against each outer row. If it is keyed, it costs its read plus, in place of the rows tried, the key, built once (0.1 per comparison, `KEY`), and, for each outer row, one probe of the key plus 0.3 for each row the probe finds.
- **A lookup kept by its values** costs one lookup per value, plus 0.5 (`KEPT`) for each outer row it answers from the kept rows.
- **An aggregate answered from an index** costs the price of a count, or an end's search plus its row by id.
- **A grouping by hops** costs 35 for each hop's search plus the rows that search compares (`HOP_SEARCH`); a count of a group costs 0.8 of the 35, plus the rows its search compares; and a grouping by hops also costs a row by id where one is read.

**How blocks and subqueries are paid for:**

- A block under `EXISTS`, or with a `LIMIT` and no sort key, grouping or `DISTINCT`, costs its read's share for the rows it needs (one row, or the end of the window).
- A correlated subquery's run is paid for each row that reaches it, and a compound query's sort key's run for each row the compound sorts.
- An uncorrelated subquery's run is paid once, wherever it stands, including inside a correlated subquery (it runs once per statement).
- A subquery in `FROM`, which runs once per statement with its rows materialized, is paid once: its run is included in the cost of the block that reads it, beside the scan of the materialized rows.
- The share that a block under `EXISTS` or with a `LIMIT` needs reduces neither the cost of a subquery in `FROM` nor the run of an uncorrelated subquery, since both are completed in full before the first row.

No number exceeds 10^18 (`1000000000000000000`): beyond that, one plan is as bad as another, as in a join of a hundred tables of a thousand rows each. The guesses are least accurate on a table of only a few rows: a column of six rows is assumed to have one value.

```text
EXPLAIN ESTIMATE SELECT * FROM users u JOIN orders o ON o.user_id = u.id WHERE u.age = 30
    (100,000 users and 50,000 orders, by the tests' lengths, priced as by default)

join
  search users AS u
    index users_age: age = 30
    ids: sorted
    estimate: 10 rows read (guessed), 10 kept, cost 176
  lookup orders AS o
    index orders_user, for each outer row: user_id = u.id
    estimate: for 10 outer rows, 1 rows read each (guessed), 1 kept, cost 588
  estimate: 5 rows, cost 764
output: ...
```

A join explained before and after an index is created:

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

**Every other statement** is rejected with `Unsupported`, with no span: `ALTER TABLE ... RENAME` (of a table or a column), `CREATE VIEW`, `DROP VIEW`, `COMMIT` and `ROLLBACK`. A value given to a statement that has no parameters is rejected with `Parameter` (`Unused`), but only after every other rejection has been checked.

Each schema statement is checked in full before its name is checked. As a result, `IF NOT EXISTS` does nothing in exactly the cases where the same statement without it would be rejected with `TableExists` or `IndexExists`, and a part of the statement that is rejected is still rejected when `IF NOT EXISTS` is given.

## 5. Expressions

### 5.1 Types

Every expression has one of the five types of `tables` (INTEGER, REAL, TEXT, BLOB or BOOLEAN), or is an **untyped NULL**. An untyped NULL is the literal `NULL`, or a parameter given `Value::Null`, and it is accepted wherever a value of any type is accepted. The type of every expression is settled when the plan is made, and **no value is converted implicitly**: `CAST` is the only conversion, and comparing an INTEGER with a REAL is the only comparison between two different types.

| Form | Operands | Result type |
| --- | --- | --- |
| `NULL` | | No type |
| `TRUE`, `FALSE` | | BOOLEAN |
| An integer, a REAL, a string, a blob (`x'0aff'`) | | INTEGER, REAL, TEXT, BLOB |
| A parameter | | The type of its value |
| A column | | The column's type |
| `=` `<>` `<` `<=` `>` `>=` | Two values of the same type, or an INTEGER and a REAL | BOOLEAN |
| `AND`, `OR`, `NOT` | BOOLEAN | BOOLEAN |
| `IS [NOT] NULL` | Any | BOOLEAN, never NULL |
| `IS [NOT] TRUE`, `IS [NOT] FALSE` | BOOLEAN | BOOLEAN, never NULL |
| `[NOT] BETWEEN low AND high` | The operand with each bound, as `<=` accepts them | BOOLEAN |
| `[NOT] IN (list)` | The operand with each element, as `=` accepts them | BOOLEAN |
| `(e1, e2, ...)`, a row value | Any, for each element; allowed only where the next bullet says | No type |
| `+` `-` `*` `/` | INTEGER or REAL, each | INTEGER if both operands are INTEGER, otherwise REAL |
| Unary `-` | INTEGER or REAL | The same type |
| `COLLATE name` | TEXT | TEXT |
| `CAST(.. AS type)` | See section 5.5's table | The target type |
| `[NOT] LIKE pattern [ESCAPE escape]` | TEXT, each (section 5.8) | BOOLEAN |
| `name(arguments)` | See section 5.9's table | See section 5.9's table |
| `WHERE` | BOOLEAN | |

- **A row value**, `(e1, e2, ...)`, is two or more expressions in parentheses. A single expression in parentheses, `(e)`, is just `e`. A row value is not a value. It may appear only as an operand of one of the six comparisons, of `BETWEEN`, of `IN` and of a quantified comparison, and as an element of the list of an `IN` whose operand is a row. The other side must be a row of the same length (for a `BETWEEN`, both bounds; for an `IN`, every element). Alternatively, on the other side of a comparison, after `IN`, and after `ANY` or `ALL`, it may be a subquery with the same number of columns (section 4, "Subqueries"). The result of each form is given in section 5.2, and the types and collations of the element pairs in section 5.3.

  Misplaced row values are rejected with `Invalid`. These errors are found from the syntax tree alone, before any name is looked up, and are reported in the order the expressions are written:

  | `what` | Reported at | When |
  | --- | --- | --- |
  | `a row value where one value stands` | The row | A row anywhere else: a select item, a sort key, a key of a `GROUP BY`, an argument, an operand of arithmetic, `NOT`, `IS`, `LIKE`, `COLLATE` (outside a comparison) or `CAST`, an element of a row, a value of `VALUES`, an assignment to one column, a `LIMIT`, and a row in a form whose operand is a single value (`1 IN ((1, 2), 3)`) |
  | `a row value compared with one value` | The single value | The other side of a comparison, a bound of a `BETWEEN`, or an element of an `IN` list, is not a row (nor, on the other side of a comparison, a subquery): `(a, b) = 1`, `(a, b) = (1)`; also a `COLLATE` applied to a whole row on either side, `(a, b) = (1, 2) COLLATE nocase` and `(a, b) COLLATE nocase = (1, 2)` |
  | `row values of different lengths` | The first row whose length differs from the first row's | `(a, b) = (1, 2, 3)`, a bound, an element of a list |

  SQLite rejects these too (`row value misused`). SQLite also accepts `IS` between two rows, for which this dialect has no form, and a comparison between two subqueries of several columns ("Subqueries"). Every form over rows gives a BOOLEAN.
- **BOOLEAN is a type of its own**: `WHERE 1`, `TRUE = 1` and `NOT 0` are `Type` errors, and arithmetic on a BOOLEAN is not allowed. `<` on a BOOLEAN or a BLOB is allowed, and follows an index's order: false before true, and BLOBs byte by byte.
- **With an untyped NULL operand**, a comparison, `AND`, `OR` and `NOT` give a BOOLEAN; arithmetic gives the type of the other operand, or no type if both operands are untyped; a cast and `COLLATE` give their own type.
- **Operands are bound and type-checked from left to right.** An operand that is wrong on its own (`'a' + 1`) is rejected at its own span before the next operand is examined. Two operands that are each valid but disagree with each other (`id = 'a'`) are rejected at the span of the whole form.

**The type of a stored value.** A value that an `INSERT` or an `UPDATE` stores (a value of `VALUES`, a result column of a source query, or an assignment) must be of its column's type, or an untyped NULL. Anything else is a `Type` error when the plan is made (`a value for a REAL column`, reported at the expression). **An INTEGER is not stored in a REAL column**: `INSERT INTO t (price) VALUES (5)` is rejected; write `5.0` or `CAST(5 AS REAL)` instead. A REAL holds integers exactly only up to 2^53, so an implicit conversion could store a different number from the one written. A parameter has the type of its value, so a REAL column takes a `Value::Real`. A `COLLATE` changes nothing about what is stored: a stored value has no collation, and its column's collation orders it.

### 5.2 NULL and logic

Logic is three-valued: TRUE, FALSE and NULL.

- A comparison or an arithmetic operator with a NULL operand gives NULL, and so does a cast of NULL. `NOT NULL` is NULL.
- `AND` is FALSE if any operand is FALSE; otherwise NULL if any operand is NULL; otherwise TRUE. `OR` is TRUE if any operand is TRUE; otherwise NULL if any operand is NULL; otherwise FALSE.
- `IS NULL`, `IS TRUE`, `IS FALSE` and their `NOT` forms are never NULL: `NULL IS NOT TRUE` is TRUE, and `NULL IS FALSE` is FALSE.
- `x BETWEEN low AND high` is `x >= low AND x <= high`, and `NOT BETWEEN` is its `NOT`.
- `x IN (a, b, ...)` is TRUE if `x = e` is TRUE for some element `e`; otherwise NULL if `x` or any element is NULL; otherwise FALSE. `NOT IN` is its `NOT`. **`x IN ()` is FALSE and `x NOT IN ()` is TRUE**, whatever `x` is, including NULL.
- `x IN (SELECT c ...)` follows the same rule over the subquery's values, and is FALSE when the subquery returns no rows. **`x NOT IN (SELECT ...)` keeps no row once the subquery returns a NULL**: it is FALSE where `x` is found and NULL everywhere else. To avoid this, add `WHERE c IS NOT NULL` inside the subquery, or write `NOT EXISTS`. A scalar subquery that returns no row is NULL, so `x = (SELECT ...)` keeps no row in that case. `EXISTS` is never NULL (section 4, "Subqueries").
- `x op ANY (SELECT c ...)` is TRUE if `x op c` is TRUE for some value; otherwise NULL if any comparison is NULL; otherwise FALSE. `x op ALL (SELECT c ...)` is FALSE if any comparison is FALSE; otherwise NULL if any comparison is NULL; otherwise TRUE. **Over no rows, `ANY` is FALSE and `ALL` is TRUE, whatever `x` is**, including NULL. Over one row or more, a NULL `x` gives NULL. Consequently, **`x > ALL (SELECT ...)` keeps no row once the subquery returns a NULL**, just as `NOT IN` does, and `x > ALL` over no rows keeps every row. Neither behaviour matches `x > (SELECT max(c) ...)`, which is NULL over no rows and ignores a NULL among the values.
- `WHERE` keeps a row whose condition is TRUE.

**Comparing two rows** (section 5.1) follows the SQL standard, SQLite and PostgreSQL. The result is built from the comparison of each pair of elements, `l op r`, using the three-valued logic above:

| | TRUE | FALSE | NULL |
| --- | --- | --- | --- |
| `=` | Every pair is equal | Some pair is not equal, and neither element of that pair is NULL | Otherwise |
| `<>` | Some pair is not equal, and neither element of that pair is NULL | Every pair is equal | Otherwise |

`<`, `<=`, `>` and `>=` go through the pairs from the left and stop at the first pair that is not equal:

| The first pair that is not equal | `<`, `<=` | `>`, `>=` |
| --- | --- | --- |
| Contains a NULL | NULL | NULL |
| Its left element is less | TRUE | FALSE |
| Its left element is greater | FALSE | TRUE |
| There is none: every pair is equal | FALSE, TRUE | FALSE, TRUE |

For example, `(1, 2, NULL) < (1, 3, 0)` is TRUE, and the third pair is never examined; `(1, NULL) < (1, 3)` is NULL; `(1, NULL) >= (3, 0)` is FALSE; `(NULL, 1) < (2, 0)` is NULL; and `(a, b) = (1, 2)` is FALSE for the row (2, NULL), because one pair that is FALSE decides the result.

- `x BETWEEN low AND high` over rows is `x >= low AND x <= high`, and `NOT BETWEEN` is its `NOT`.
- `x IN (r1, r2, ...)` over rows is `x = r1 OR x = r2 OR ...`: TRUE if `x` equals some row; otherwise NULL if any of those comparisons is NULL; otherwise FALSE. It is FALSE for `IN ()`, whatever `x` is. `x IN (SELECT ...)` follows the same rule over the subquery's rows, and is FALSE over no rows. `NOT IN` is its `NOT`, so **`(a, b) NOT IN (...)` keeps a row only where every row of the list or the subquery differs from it in some pair where neither element is NULL**. For example, against the rows (1, 2) and (3, NULL): `(5, 6) NOT IN` them is TRUE; `(3, 6) NOT IN` them is NULL, and so is `(1, NULL) NOT IN` them; `(5, NULL) NOT IN` them is TRUE.
- `x op ANY (SELECT ...)` and `ALL` over rows follow the rules above for a single value, with each comparison being a row comparison. Over no rows, `ANY` is FALSE and `ALL` is TRUE, whatever `x` is. A NULL inside a row is not "a NULL among the values": `(2, 0) > ALL` over the single row (1, NULL) is TRUE, because the first pair decides it.
- A row subquery that returns no row is a row of NULLs, so a comparison with it is NULL.

### 5.3 Comparison

**Two values of the same type compare the way an index of `tables` on a column of that type orders them**, using `tables::Collations::compare`: INTEGERs as numbers, REALs by `f64::total_cmp`, BOOLEAN with false first, BLOBs byte by byte, and TEXT by a collation. As a result:

- **`-0.0 = 0.0` is FALSE**, and `-0.0 < 0.0` is TRUE, just as a unique index stores the two as two distinct keys.
- **A NaN equals a NaN with the same bits.** A NaN with its sign bit clear is above every number, including infinity, and a NaN with its sign bit set is below every number. A NaN produced by arithmetic has whatever sign the processor gives it (section 5.4).

**An INTEGER compared with a REAL** is compared exactly, as numbers, never by converting one to the other: `9007199254740993 = 9007199254740992.0` is FALSE. The INTEGER takes the place in the REAL order that the REAL of its exact value would take, with 0 treated as the positive zero: `0 = 0.0` is TRUE, `0 = -0.0` is FALSE, and `0 > -0.0` is TRUE. An INTEGER is below a NaN whose sign bit is clear, and above a NaN whose sign bit is set.

**The collation of a TEXT comparison.** Each TEXT operand gets a collation from one of three places: the collation written, if the operand is `expr COLLATE name`; the column's collation, if the operand is a column; or none (a string, a parameter, a cast). The comparison then uses:

1. A written collation. If both operands have a written collation, the two must be the same; otherwise the comparison is rejected with `Invalid` at the second.
2. Otherwise, a column's collation. Two columns with different collations are rejected with `Invalid` at the comparison: write a `COLLATE` to choose one.
3. Otherwise, `binary`.

`BETWEEN` is two comparisons, and `IN` is one comparison for each element, each following this rule. The TEXT columns of a system table have the collation `binary`. A `COLLATE` on an operand that is not TEXT is a `Type` error. Outside a comparison, a `COLLATE` changes nothing, except in a sort key: `SELECT name COLLATE nocase` returns `name` unchanged, while `ORDER BY name COLLATE nocase` sorts by `nocase`. A sort key is ordered the way this section compares two values of the same type, with its collation chosen by the rule above applied to a single operand (section 4, "Sorting and the window").

**A scalar subquery's value has no collation.** `x IN (SELECT c ...)`, `x op ANY (SELECT c ...)` and `ALL` treat `c`'s collation as an operand's collation, following the rule (section 4, "Subqueries"). For example, over a `nocase` column, `'aa' > ANY (SELECT name ...)` compares by `nocase`, and the least and greatest of the subquery's values are found by `nocase` too. An INTEGER compared with REAL values, and the reverse, compares as numbers, as described above. **A function's TEXT result has no collation**, just as a cast's result has none: `coalesce(name, '') = 'ANN'` on a `nocase` column compares by `binary`, and `lower(name) COLLATE nocase` gives the result a collation. The same rule also determines the collation a `LIKE` matches by (section 5.8), from its value and its pattern, and the collation `nullif` compares by. So a `LIKE` on a `nocase` column ignores ASCII case, and a `LIKE` on a `binary` column does not.

**A pair of elements in a row comparison** (section 5.1) is compared as `l op r` would be on its own:

- The pair's types must satisfy the operator's rule. Otherwise the comparison is a `Type` error with the operator's own text (`` `<` takes two values of one type ``, `` `BETWEEN` takes values of one type ``, `` `IN` takes values of one type ``), with `found` holding the pair's two types, reported at the span of the whole form.
- An INTEGER against a REAL compares as numbers.
- TEXT follows the collation rule above, applied to the pair's two elements, so two columns with different collations in one pair are rejected with `Invalid` at the span of the whole form.

**A collation belongs to a pair**: `(a, b) = (c COLLATE nocase, d)` compares only the first pair by `nocase`, and `('a', 'B') = ('A', 'b' COLLATE nocase)` is FALSE, as in SQLite. A `COLLATE` applied to a whole row, `(a, b) = (c, d) COLLATE nocase`, is rejected (section 5.1): write it on each element instead.

**A collation also decides which values count as equal** where an aggregate query or `DISTINCT` compares them (section 4, "Aggregate queries"; section 5.10), following the sort-key rule. A `GROUP BY name` on a `nocase` column puts `Ann` and `ANN` in one group, and `SELECT DISTINCT name` treats them as one value. `min(name)` and `max(name)` find the least and greatest value in that collation, and `count(DISTINCT name)` counts distinct values in it. **An aggregate's TEXT result has no collation**, just as a function's result has none: `max(name)` is found by `nocase`, but `ORDER BY max(name)` sorts the results by `binary`.

### 5.4 Arithmetic

The arithmetic operators are `+`, `-`, `*`, `/` and unary `-`, on INTEGER and REAL.

- **Two INTEGERs give an INTEGER.** A result outside the range of `i64` is an `Evaluation` error, `integer overflow`, and a division by zero is also an `Evaluation` error, `division by zero`. `/` truncates the fraction toward zero: `7 / 2` is 3, and `-7 / 2` is -3.
- **With a REAL operand**, the INTEGER operand is converted to the nearest REAL, and the result is a REAL.
- **REAL arithmetic never raises an error**: `1.0 / 0.0` is infinity, and `0.0 / 0.0` is a NaN, which a REAL column can store. **The sign of a NaN produced by arithmetic depends on the processor.** On x86-64, `0.0 / 0.0` and `inf - inf` have the sign bit set, so they sort below every number (`0.0 / 0.0 < 1.0` is TRUE). On a processor whose default NaN has the sign bit clear, such as an ARM processor, they sort above every number. To find a NaN, test its text, `CAST(x AS TEXT) = 'NaN'`, which ignores the sign, rather than relying on where it sorts. `x <> x` finds nothing, because a NaN equals itself here.
- **Unary `-`** of an INTEGER raises an error only for the smallest INTEGER (`- -9223372036854775808`). Unary `-` of a REAL changes its sign, so `-0.0` is the negative zero.

### 5.5 `CAST`

A cast of NULL is NULL, typed as the cast's target type. In the table below, "Type error" means the cast is rejected when the plan is made; "or an error" means an `Evaluation` error is raised when a row reaches the cast.

| From | To INTEGER | To REAL | To TEXT | To BLOB | To BOOLEAN |
| --- | --- | --- | --- | --- | --- |
| INTEGER | Itself | The nearest REAL | Its digits, with `-` if negative | Type error | Zero is false, anything else is true |
| REAL | The fraction truncated toward zero; a NaN, an infinity or a value outside `i64` is an error | Itself | The shortest text that reads back as the same REAL (`1.0`, `1e300`, `-0.0`); `NaN`, `inf`, `-inf` | Type error | Zero of either sign is false, anything else is true, including a NaN |
| TEXT | An optional `+` or `-` followed by digits, making up the whole text, within `i64`, or an error | An optional sign and a number written as the dialect writes one (`1`, `1.5`, `1e3`), making up the whole text, finite, or an error | Itself | Its UTF-8 bytes | `true` or `false` in any ASCII case, or an error |
| BLOB | Type error | Type error | Its bytes if they are valid UTF-8, or an error | Itself | Type error |
| BOOLEAN | 1 or 0 | Type error | `true` or `false` | Type error | Itself |

Text with a space before or after it is not a number: `CAST(' 1' AS INTEGER)` is an error, and so are `'.5'`, `'5.'`, `'0x10'`, `'1e999'` and `'NaN'` cast to REAL. A REAL too small to represent reads as zero (`'1e-400'`), and digits beyond the range of `i64` read as a REAL (`'99999999999999999999'` is `1e20`).

### 5.6 When an error is raised

- **An error is raised only if the operand that fails is evaluated.** The dialect does not promise which operands are evaluated; what follows describes what this build does.

  Within a value, evaluation goes from left to right, and `AND`, `OR`, `BETWEEN`, `IN` and `coalesce` stop as soon as their result is decided. For example, the select item `x <> 0 AND 10 / x = 2` never divides by zero, while `10 / x = 2 AND x <> 0` does on a row where `x` is 0; `coalesce(a, 1 / 0)` raises an error only for a row whose `a` is NULL.
- **A filter** (a `WHERE`, an `ON`, a `HAVING`) takes its conjuncts in turn, and a row stops at the first conjunct that is not TRUE, NULL as well as FALSE, as SQLite's filter does. For example, over a row whose `a` is NULL, `WHERE a <> 1 AND 10 / b = 2` does not divide, whereas the select item `a <> 1 AND 10 / b = 2` continues past the NULL (`NULL AND FALSE` is FALSE) and divides by a `b` of 0. A conjunct is an operand of the filter's top-level `AND`, with nested `AND`s merged and a row `=` split into its pairs. An index may answer a conjunct, and a join places each conjunct where its tables are read.
- **Of the conjuncts at one place, those that cannot raise an error go first**, in the order written, followed by those that can raise an error, in the order written.

  A conjunct cannot raise an error where it is a constant, a column, an outer reference (a value taken from the enclosing query), a comparison, `BETWEEN`, `IN` of a list, `IS [NOT] NULL`, `IS [NOT] TRUE` or `FALSE`, `NOT`, `AND` or `OR`, in each case over operands that cannot raise an error (a `COLLATE` changes nothing here, and a row `=` or `<>` counts as its pairs). Anything else can raise an error, whatever its values: arithmetic, a call, a `CAST`, a `LIKE`, a subquery and the other forms over rows among them. The exception is a part made only of constants that evaluates successfully: it is folded to its value when the plan is made (section 5.9) and is then a constant. So `abs(1) = 1` cannot raise an error, whereas `abs(x) = 1` and `10 / 0 = 1` can.

  Examples:
  - `WHERE 10 / x = 2 AND x <> 0` does not divide by zero, just as `WHERE x <> 0 AND 10 / x = 2` does not.
  - `WHERE body LIKE '%a%' AND kind = 3` tests the `LIKE` only on the rows of kind 3.
  - `WHERE (SELECT ...) > 0 AND x = 1` runs the subquery only for the rows where `x` is 1.
  - Of two conjuncts that can raise an error, as in `WHERE 10 / x = 2 AND abs(y) > 0`, the one written first is evaluated first.
  - The pairs of a row `=` move as separate conjuncts: `(1 / x, a) = (2, 1)` in a `WHERE` compares `a` first.

  Over a single read, a conjunct that can raise an error meets no row that it would not have met with the conjuncts in the order written, so the reordering adds no error there. A scan that runs with the conjuncts as written still runs, and a scan that fails gives an error that the written order gives for some row, though perhaps for a different row first. However, a read through an index also takes the conjuncts in turn, so the order can change which index is read or its ranges, as statistics can, and that read may then reach rows that the read with the conjuncts as written did not. For example, with an index on `r`, `WHERE 10 / x = 2 AND (i, r) IN () AND r IS NULL` reads nothing with the conjuncts as written, but in this order reads the rows whose `r` is NULL and divides by a row whose `x` is 0, as a scan does in either order. A query never fails where a scan with its conjuncts as written runs (below).

  SQLite keeps the order written, except for a conjunct that holds a correlated subquery, which it takes last. `EXPLAIN` writes each `filter:`, `joining:`, `before:`, `after:` and `having` line in the order in which its conjuncts are evaluated.
- **An alias of `a AND b` named in a filter is one conjunct**, and so is an item of a merged subquery that is an `AND`. No index answers such a conjunct, and a join places it where all its tables are read. It can raise an error where any of its operands can, and it moves as a whole. Where it is placed, its operands are taken in turn, as the filter's own conjuncts are. So, with `a <> 1 AND 10 / b = 2 AS m`, `WHERE m AND c > 0` does not divide over the row above. Named alone, as `WHERE m`, the alias is the filter's top-level `AND`, and each of its operands is a conjunct.

  SQLite instead places each operand where that operand's own tables are read. For example, with `m` an alias of `a.p > 0 AND b.q > 0`, `FROM a CROSS JOIN b WHERE m AND abs(a.s) > 0` fails here over a row of `a` whose `p` is NULL and whose `s` is the least INTEGER (the `abs` is evaluated at `a`, before `m`), but runs in SQLite. Both run the statement when `m` is written out.

  An alias of the enclosing query named in a subquery is an outer reference of the subquery, evaluated as a whole when the subquery runs.
- **Calls and `LIKE`.** Every call other than `coalesce` (above) evaluates all its arguments, and a `LIKE` evaluates its value, pattern and escape.
- **Two rows compared** evaluate their pairs from the left, the left element and then the right, until the answer is decided: `(1, 1 / x) = (2, 1)` does not divide.
- **`BETWEEN` of rows** compares the operand with the low bound and then, unless that comparison is FALSE, with the high bound, each the way two rows are compared. Each element of the operand is evaluated at most once, when the first pair that needs it is reached.
- **An `IN` of a list of rows** evaluates nothing for `IN ()`. Otherwise it evaluates the operand's elements, each once, from the left, then each row of the list in turn, that row's elements from the left until a pair is FALSE. A NULL pair does not end the row, because the row may still turn out FALSE: `(a, b) IN ((NULL, 1 / 0))` divides. The `IN` stops at the first row that is equal (SQLite evaluates every element).
- **An `IN` of a subquery and a quantified comparison of rows** evaluate the operand's elements, each once, and then run the subquery, even where an element is NULL. A row subquery is run when its first column is reached.
- **A query read through an index evaluates only the rows of its ranges**, so it can return rows where the same query through a scan fails. For example, with an index on `name`, `WHERE 1 / (id - 3) = 1 AND name LIKE 'Bo%'` reads only the rows of the `LIKE`'s stem and returns them (a `LIKE` can raise an error, so a scan evaluates it after the division), whereas a scan reaches row 3 and fails. Such a query fails only with an error that a scan's evaluation of some row gives, and never where a scan runs.

  The rewritten conditions keep this guarantee ("Reading through an index"):
  - **An `OR`'s common factor and what is left of the `OR` are two conjuncts**, ordered like any two conjuncts: the factor first, except where the factor can raise an error and what is left cannot. A factor that can raise an error is taken out only where it stands first in every arm, on one table, so that nothing that can raise an error is evaluated for a row the `OR` would not have evaluated it for.
  - An inferred condition, which only a join evaluates, is placed after the conjuncts written at its place; it compares columns and constants and raises nothing.
  - Intersected point lookups ("points met"), including an intersection that reads nothing, and a `HAVING` on a key moved to the `WHERE`, read fewer rows, so a statement that fails by a scan can run: `WHERE 1 / (d - 4) = 1 AND id = 1 AND id = 2` reads no row.
- **In a join, a conjunct is evaluated as soon as the tables it reads have their rows**, in the order of the loops, not where it is written. A conjunct that must see an outer join's rows or NULLs waits for them. So which of two failing conjuncts raises its error, and whether an error is raised at all, depends on the plan: `WHERE b.k = 1 AND 10 / a.x > 0` can divide by a row of `a` whose `x` is 0 before any row of `b` is tried. Within one place, a table's own conjuncts go before the conjuncts that join it to other tables. Each is a filter taken in turn in the order above (those that cannot raise an error first, then those that can), with each `ON`'s conjuncts before the `WHERE`'s among them.

  Further details of joins:
  - A materialized table's own conjuncts are evaluated once for each of its rows, when it is first read. A joining conjunct is evaluated for each pair tried; where the table is materialized and keyed by the join columns, those are the pairs its key finds. An equality cannot raise an error, so it is evaluated before a joining conjunct that can, whether keyed or not: `ON 10 / (t.x - u.y) > 0 AND t.k = u.k` does not divide on a pair whose `k`s differ.
  - A conjunct placed before an outer join's group is evaluated once for each outer row that reaches it.
  - A value known from the outer row ("Joins"), whether a key's or a lookup's, is evaluated when the step opens for an outer row. Where that value fails, the step tries every materialized row, or the lookup reads by the columns before it, so that its conjunct fails where a row reaches it and only there.
  - In a lookup read a batch at a time, an error met while a batch's outer rows are gathered (a later outer row's conjunct, or the value it looks up) is held. It is raised only after every outer row gathered before it has been given its rows and run through the loops after the lookup, which is the point the loops reach that row unbatched. If the statement finishes first (its `LIMIT` is filled), the error is never raised.
  - A table that no row reaches is never read, and a conjunct on it that would fail does not fail.
- **A subquery is run when the evaluation of an expression reaches it** (section 4, "Subqueries"), so a subquery that would fail does not fail where nothing reaches it. However, a subquery whose value makes a range of an index is run when the read opens, and can fail where no row would have reached it. A quantified comparison evaluates `x` and then runs its subquery. If the subquery is uncorrelated, every row of it is read once, and a row that fails makes the comparison fail wherever its value would have stood. If it is correlated, a run stops at the first value that decides the result, so a row after that one is not evaluated. A run that fails makes the statement fail, with the error at its own span inside the subquery. An outer alias's value is evaluated when its subquery is run.
- **A subquery in `FROM` merged into the enclosing query** (section 4, "Subqueries") evaluates each of its items where its column is named, for the rows that reach that place, and an item named nowhere is not evaluated at all. So a statement may run where the subquery evaluated in full would fail: `SELECT s.id FROM (SELECT id, 1 / x AS q FROM t) s` divides by nothing. The merged subquery's `WHERE` comes before the enclosing conditions, and a filter takes its conjuncts in turn (above), so an enclosing condition that can raise an error is evaluated only on the rows the subquery's `WHERE` keeps: `SELECT * FROM (SELECT * FROM t WHERE a <> 1) s WHERE 100 / s.b > 1` does not divide on a row whose `a` is NULL. A condition that reads a merged subquery of several tables waits for all of them. With the loops in the order the joins as written fix, a merge adds no failure: where a scan of every table, with each subquery evaluated in full, runs, the merged statement runs too, except where a `RIGHT` join made inner reads its table in a new order (section 4, "Joins").
- **A subquery in `FROM` that stays, read as its rows are made** (section 4, "Subqueries"), raises no error for a row that the enclosing query does not reach. If the fourth row of `t` has an `x` of 0, `SELECT * FROM (SELECT id, 6 / x AS v FROM t LIMIT 900) s LIMIT 3` returns three rows, and with `LIMIT 4` it fails. A grouping, a `SELECT DISTINCT` and a sort inside the subquery evaluate their keys and arguments for every row before they give the first, so an error in any of them is raised. Where both the subquery and the enclosing query fail, the error met first, row by row, is raised.
- **A query that fails returns no rows**: the error is the result.
- **Work that orders or keeps nothing is not done**, and an error it would raise is not raised. This covers a sort key that orders nothing ("Sorting and the window", and an aggregate query's `ORDER BY` and `LIMIT`/`OFFSET`), an aggregate written twice, a `DISTINCT` whose rows are already distinct, a subquery's sort keys or `DISTINCT` that the enclosing query does not read, and a `LEFT` join that is dropped, together with its `ON`. So a statement may run where the same statement written another way fails: `SELECT a FROM t WHERE id = 1 ORDER BY 10 / b` evaluates no key.

  When an outer join is made inner, two kinds of conjunct that can raise an error are evaluated after the `ON`'s conjuncts, once every table the outer join filled with NULLs and every table its `ON` reads have their rows (the filled tables are the joined table of a `LEFT` join, or the tables before a `RIGHT` join): a conjunct outside that `ON` (such as one of the `WHERE`) that reads a filled table, and a conjunct of the `ON` that reads none of the filled tables. So the conjunct meets no row the outer join did not give it. A conjunct of the `ON` on the joined table alone becomes that table's filter, evaluated on the rows a read of the table reaches, and a new read may reach other rows. With the loops in the order the joins as written fix, such a statement fails only where a scan of every table fails.
- **The select items are evaluated only for a row the `WHERE` kept**, and, with an `ORDER BY` or a `LIMIT`, only for a row returned: `SELECT 1 / a FROM t LIMIT 2` does not divide by the third row's `a`. **A sort key is evaluated for every row the `WHERE` keeps**, whatever the `LIMIT`/`OFFSET` window. **With a `LIMIT`, evaluation of the `WHERE` may stop early**: a `LIMIT` alone evaluates the `WHERE` only until the window is full, and so does a read in an index's order. Such a read can return rows where a sort of the same statement fails on a row past the window.
- **In an aggregate query and a `SELECT DISTINCT`** (section 4), each part is evaluated for these rows:

  | | The `WHERE` | Keys and arguments | The `HAVING` and sort keys | The select items |
  | --- | --- | --- | --- | --- |
  | An aggregate query | Every row read | Every row kept | Every group | The groups in the `LIMIT`/`OFFSET` window |
  | A `SELECT DISTINCT` that groups nothing | Every row read | | The sort keys: the row kept for each result row | Every row kept |
  | A `SELECT DISTINCT` aggregate query | Every row read | Every row kept | The `HAVING`: every group; the sort keys: the group kept for each result row | Every group kept |

  An aggregate answered from an index evaluates no row, or only the few rows an end reads; a grouping by hops evaluates no row, and its `HAVING` once per group (section 4, "Aggregate queries"). So both can give their answer where reading and grouping the rows would fail. An end with a filter left over evaluates the filter only on the rows that its read in the index's order reaches.

  So, as the table shows, a `LIMIT` stops no read of an aggregate query or a `SELECT DISTINCT`, and `SELECT DISTINCT 10 / a FROM t LIMIT 1` fails on a row past the window, whereas `SELECT 10 / a FROM t LIMIT 1` runs. However, a `SELECT DISTINCT` whose rows are already distinct is a plain query, whose items are evaluated for the window's rows alone (`SELECT DISTINCT id, 10 / a FROM t LIMIT 1`, where `id` is the key).

  An error comes from the first row read, and within a row from the first expression in the following order: each row's keys and then its aggregates' arguments; then each group's aggregates (a `sum` outside `i64`), in the order of the keys; then the `HAVING` of every group; then the sort keys.
- **Constants are folded when the plan is made**, and a constant expression that fails is left to fail when a row reaches it: `WHERE 1 / 0 = 1` on a table with no rows returns no rows and no error. So `create_plan` gives an `Evaluation` error only for a `LIMIT` or an `OFFSET`, which is computed at that point (section 4, "Sorting and the window").
- **Every expression of a write is evaluated before its first edit**: the values of `VALUES`, the source query, the `WHERE` for each row read, and the assignments for each row the write keeps (with an `ORDER BY` and `LIMIT`/`OFFSET`, for each row of its window). An `Evaluation` error at the last row changes nothing. As for a query, an `UPDATE` or a `DELETE` through an index evaluates only the rows of its ranges.

### 5.7 Parameters

- **Numbering.** `?N` is parameter number N. A bare `?` takes the number after the largest number used so far in the statement's text, and the first bare `?` is 1: in `?, ?5, ?`, the parameters are numbered 1, 5 and 6. The numbers are assigned by the position where each parameter starts in the text, before anything is planned. As a result, a subquery in `FROM`, which is planned first, still takes numbers that follow those of the select items written before it.
- **Bound once.** A parameter is bound once, where it is written. Inside a select item whose alias is named elsewhere, it takes one number and one value however many places name the alias: in `SELECT x + ? AS k FROM a WHERE k > ?`, the parameters are 1 and 2, and both are used. Inside a subquery that runs many times, it takes its value when the subquery is planned, and that value is the same in every run.
- **Values.** `Params::positional` supplies the values of parameters 1, 2 and onward. `.named` supplies the value of a named parameter, matched by its whole name: `:a`, `@a` and `$a` are three different parameters.
- **A parameter is a constant of its value's type**, fixed when the plan is made. `Value::Null` is an untyped NULL. A value of the wrong type is therefore a `Type` error: for example, `WHERE id = ?` given a TEXT value.
- **A parameter with no value** returns `Parameter`, `NoValue`, at the parameter's span.
- **A value that no parameter uses** returns `Parameter`, `Unused`. This check is made after every other check. The values are looked at positional ones first, by number, then named ones in the order they were given, and the first unused one is reported. A gap in the numbering counts as an unused value: with `?1` and `?3` in the statement and three values given, `?2` is unused.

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

The syntax is `value [NOT] LIKE pattern [ESCAPE escape]`.

Each of the three operands must be TEXT or an untyped NULL. They are checked from left to right, and an error is reported at the span of the operand that fails (`` `LIKE` takes TEXT ``). After the types are checked, the collation is determined. A BLOB is rejected; `CAST` it to TEXT first. The result is a BOOLEAN, and `NOT LIKE` is the `NOT` of `LIKE`.

| In the pattern | Matches |
| --- | --- |
| `%` | Any sequence of characters, including none |
| `_` | Exactly one character |
| The escape, then any character | That character as a literal, so `%`, `_` and the escape itself can be matched |
| Any other character | One character equal to it in the collation, the two compared as strings of one character |

- **The whole value must match**: `'ann' LIKE 'ann'` is TRUE and `'anna' LIKE 'ann'` is FALSE.
- **Characters are Unicode scalar values**, the same units `length` counts. So `_` matches `é` when it is written as one code point, but matches only half of it when it is written as `e` followed by a combining accent.
- **The collation** is determined as for a comparison, by section 5.3's rule applied to the value and the pattern: a written `COLLATE` first, else a column's collation, else `binary`. Two columns with different collations are rejected with `Invalid` (write a `COLLATE`), and a collation the handle lacks returns `NoCollation`. The escape plays no part in choosing the collation. The collation decides what counts as equal:
  - Under `binary`, a character matches only the same code point.
  - Under `nocase`, an ASCII letter matches itself in either case, and nothing else changes (`'É' LIKE 'é'` is FALSE).
  - Under a collation the application added, a character matches whatever that collation's order calls equal.
- **There is no escape character unless `ESCAPE` gives one**: a backslash is just a backslash. The escape must be exactly one character. It is matched in the pattern exactly, by code point, whatever the collation. An escape that is not one character is an `Evaluation` error, `a LIKE escape that is not one character`, at the `LIKE`. A pattern that ends in its escape is an `Evaluation` error, `a LIKE pattern that ends in its escape`.
- **NULL**: a NULL value, pattern or escape gives NULL. The NULL test comes before the two escape errors above, so `NULL LIKE 'a' ESCAPE 'xy'` is NULL.
- **A constant pattern is parsed once**, when the plan is made. A pattern is constant when both the pattern and the escape are constants (a parameter counts as a constant). A constant pattern that cannot be parsed is left to fail when a row reaches it, so a table with no rows gives no error. A pattern taken from a column or a function call is parsed for each row. Either way, the result and any error are the same. A match costs at most the value's length times the pattern's length, however many `%` the pattern has.
- **A long `LIKE` of constants waits for a row.** A `LIKE` of constants whose match takes more than 65,536 steps is not evaluated when the plan is made. Instead, it is evaluated when a row reaches it, where it can be stopped. In a `LIMIT`, an `OFFSET` or a `DEFAULT`, which are all settled when the plan is made, such a `LIKE` is an `Evaluation` error, at the `LIKE`.
- **Through an index**: a pattern with a stem (a fixed prefix) reads the stem's key range, and the `LIKE` stays in the filter (section 4, "Reading through an index").
- `REGEXP` is rejected.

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

A function call is written `name(arguments)`. The name is resolved by the rule of names (section 6), and the functions' names are lower case: `LENGTH(x)`, `Length(x)` and `"length"(x)` all call `length`, while `"LENGTH"(x)` returns `NoFunction`. A name the layer does not know returns `Name`, `NoFunction`, at the name. Among the errors for unknown names, this one comes in the order the names are written, except that the tables in `FROM` are looked up first: `SELECT f(a) FROM nope` returns `NoTable`, `SELECT nocol, f(a) FROM t` returns `NoColumn`, and `SELECT f(nocol) FROM t` returns `NoFunction`. None of the function names is a reserved word.

| Function | Takes | Gives |
| --- | --- | --- |
| `length(x)` | TEXT or BLOB | INTEGER: the number of characters of TEXT, or of bytes of a BLOB |
| `lower(s)`, `upper(s)` | TEXT | TEXT: the ASCII letters changed in case, every other character unchanged |
| `substr(x, start)` | TEXT or BLOB, INTEGER | `x`'s type: from position `start` to the end |
| `substr(x, start, count)` | TEXT or BLOB, INTEGER, INTEGER | `x`'s type: the positions `p` with `start <= p < start + count` |
| `trim(s)`, `ltrim(s)`, `rtrim(s)` | TEXT | TEXT: the spaces (U+0020) removed from both ends, from the start, and from the end, respectively |
| `trim(s, chars)`, `ltrim`, `rtrim` | TEXT, TEXT | TEXT: every character that is in `chars`, matched exactly, removed from the corresponding end or ends |
| `replace(s, from, to)` | TEXT, TEXT, TEXT | TEXT: each occurrence of `from`, matched exactly, from the left and not overlapping, replaced by `to` |
| `instr(s, part)` | TEXT, TEXT | INTEGER: the position of the first occurrence of `part`, matched exactly; 0 if there is none |
| `concat(a, b, ...)` | Two or more TEXT | TEXT: the arguments joined |
| `abs(n)` | INTEGER or REAL | `n`'s type |
| `round(r)`, `floor(r)`, `ceil(r)` | REAL | REAL: respectively, the nearest whole number (a half rounds away from zero), the whole number below, and the whole number above |
| `mod(a, b)` | INTEGER, INTEGER | INTEGER: the remainder of `a / b`, with the sign of `a` |
| `coalesce(a, b, ...)` | Two or more of one type | That type: the first argument that is not NULL |
| `nullif(a, b)` | As `=` takes them | `a`'s type: NULL if `a = b` is TRUE, else `a` |

- **Positions and counts** are in characters for TEXT and in bytes for a BLOB, and the first position is 1. "Exactly" means by code point, whatever collation a column has: no function reads a collation except `nullif`, which compares as `=` does.
- **`substr`** allows a `start` below 1, and positions that do not exist contribute nothing: `substr('hello', 0, 3)` is `he`, `substr('hello', 4, 10)` is `lo` and `substr('hello', 9)` is the empty string. A `count` below zero is the error `a negative length`.
- **Empty arguments**: `trim` with an empty `chars`, and `replace` with an empty `from`, return `s` unchanged; `instr(s, '')` is 1.
- **`abs`** of the smallest INTEGER is the error `integer overflow`. For a REAL, `abs` clears the sign bit, including for a zero and a NaN.
- **`round`, `floor` and `ceil`** take a REAL only; a NaN or an infinity is returned unchanged. `round(5)` is a `Type` error, and `CAST(round(r) AS INTEGER)` gives an INTEGER.
- **`mod`** with a zero `b` is the error `division by zero`, and `mod(-9223372036854775808, -1)` is 0.
- **What the grammar lacks**: `concat` joins text because there is no `||` operator; `mod` gives the remainder because there is no `%` operator; `coalesce` and `nullif` convert to and from NULL because there is no `CASE`. `count`, `sum`, `avg`, `min` and `max` are the names of aggregates (section 5.10), so there is no scalar `min(a, b)`.
- **Types are strict.** Each argument must be of a type the function takes, or an untyped NULL. Arguments are checked from left to right as soon as each is bound, and an error is reported at the argument (`` `length` takes TEXT or a BLOB ``). The arguments of `coalesce` must all be of one type; an INTEGER and a REAL count as two types (`` `coalesce` takes values of one type ``, reported at the call: `CAST` one of them). A result whose type follows an argument's type (`abs`, `substr`, `coalesce`, `nullif`) has no type when every such argument is an untyped NULL. A function's TEXT result has no collation (section 5.3).
- **NULL**: a NULL argument in any position gives NULL, except in `coalesce`, which exists to handle NULLs, and as the second argument of `nullif` (`nullif(1, NULL)` is 1). `concat(a, NULL)` is NULL; wrapping an argument as `coalesce(b, '')` inside `concat` keeps the rest of the text. The NULL test comes before a function's own errors: `substr(NULL, 1, -1)` and `mod(NULL, 0)` are NULL.
- **Evaluation**: all arguments are evaluated, from left to right, except in `coalesce`, which stops at its first argument that is not NULL (section 5.6). An error is an `Evaluation` error, at the call's span.
- **A result longer than `sql::MAX_TEXT`**, 16 MiB, is the error `a value too long`, whatever the function. Only `replace` and `concat` make a value longer than their arguments, and they compute the result's length before they build it. But a stored value or a parameter can already be longer than the limit, and then `upper`, `substr` or `coalesce` of it also fails wherever its result would be past the limit. `length` and `instr` of such a value, a comparison and a `LIKE` read it as it is.
- **Every function gives the same result for the same arguments.** So a call whose arguments are constants is folded when the plan is made, and a call that fails is left to fail when a row reaches it (`SELECT abs(-9223372036854775808) FROM t` on a table with no rows gives no rows and no error). No function makes a key, reads a clock or produces a random number.
- **The order in which a call is rejected**:
  1. An aggregate where none may stand, found by the check of the statement's expressions before any name is looked up (section 5.10).
  2. The name (`NoFunction`).
  3. `f(*)` (`Invalid`, `` `*` as the argument of a function that is not `count` ``).
  4. `f(DISTINCT ...)` (`Invalid`, `` `DISTINCT` in a function that is not an aggregate ``).
  5. The number of arguments (`Invalid`, with the function's own text, such as `` `substr` takes two or three arguments ``).
  6. Each argument, from left to right.

  Steps 1 to 5 all come before any argument is bound.
- **No index answers a function of a column**: `lower(name) = 'ann'` reads by a scan.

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

An aggregate computes one value over the rows of a group (section 4, "Aggregate queries"). Aggregate names are resolved as function names are (section 5.9): `COUNT(*)` is `count`.

| Aggregate | Takes | Gives |
| --- | --- | --- |
| `count(*)` | | INTEGER, never NULL: the number of rows of the group |
| `count(x)` | Any type | INTEGER, never NULL: the number of rows whose `x` is not NULL |
| `sum(x)` | INTEGER or REAL | `x`'s type: the sum of the values of `x` that are not NULL; NULL if there are none |
| `avg(x)` | INTEGER or REAL | REAL: the sum of those values divided by their number; NULL if there are none |
| `min(x)`, `max(x)` | Any type | `x`'s type: the least and the greatest value of `x` that is not NULL, in a sort key's order; NULL if there are none |

- **One argument each.** The argument can be any expression over the table's columns, including a constant (`count(1)`, `sum(2)`). `*` is allowed only in `count`. An aggregate is never folded.
- **NULLs are ignored** by every aggregate except `count(*)`. **`sum` over no values is NULL, not 0**, and `count` over no values is 0. An untyped NULL argument is accepted: `count(NULL)` is 0, `sum(NULL)` and `min(NULL)` are untyped NULLs, and `avg(NULL)` is a REAL NULL.
- **`sum` of INTEGERs is exact.** A running sum may pass the bounds of `i64` and come back within them; only a sum that ends outside `i64` is an `Evaluation` error, `integer overflow`, at the call, when the group ends. For example, `sum` over `9223372036854775807`, `1` and `-1` is `9223372036854775807` whatever the order of the rows.
- **`avg`** divides that exact sum, as REALs, and never overflows.
- **A REAL `sum`** adds the values in the order the rows are read (row id order) and never fails: an infinity or a NaN propagates as it does in arithmetic.
- **`min` and `max`** compare values as a sort key orders them (section 4): a REAL by `f64::total_cmp`, NaN included, and TEXT by the argument's collation (a written `COLLATE`, else the column's collation, else `binary`). Among values that tie (`'a'` and `'A'` under `nocase`), the one read first is returned. Their TEXT result has no collation (section 5.3).
- **`DISTINCT` inside an aggregate** (`count(DISTINCT x)`) computes the aggregate over the distinct values, compared in the same way: TEXT by the argument's collation, a REAL by its bits. `DISTINCT` is allowed in all five aggregates, and changes nothing in `min` and `max`.
- **Each aggregate written is computed**: the same aggregate written twice is computed twice. An alias refers to an aggregate without writing it again: `count(*) AS n ... HAVING n > 10`.
- **An aggregate in a subquery belongs to the subquery** (section 4, "Subqueries"), whatever the query around it: `SELECT id, (SELECT count(*) FROM b) FROM a` is not an aggregate query. An aggregate in a subquery whose argument reads only the query around it is rejected with `Invalid`.
- **Where an aggregate may stand**: a select item of a query, and the `HAVING` and the `ORDER BY` of an aggregate query. Anywhere else it is rejected with `Invalid`, at the call, before the table is looked up. The texts are:
  - `` an aggregate function in `WHERE` ``
  - `` an aggregate function in the `ORDER BY` of a query that groups nothing ``
  - `an aggregate function inside an aggregate function`
  - `` an aggregate function outside a select item, `HAVING` and `ORDER BY` ``, in a `GROUP BY`, a `LIMIT` or an `OFFSET`, any expression of an `UPDATE` or a `DELETE`, and a value of `VALUES`.

  The source query of an `INSERT` is a query, and accepts aggregates. An alias of a select item that contains an aggregate is rejected, at the name, with the text for the place, when it is named in a `WHERE`, an `ON`, a `GROUP BY` or inside an aggregate's argument.
- **The order in which a call of an aggregate is rejected**, where an aggregate may stand:
  1. `f(*)` for an aggregate other than `count` (`` `*` as the argument of a function that is not `count` ``).
  2. The number of arguments (`` `count` takes one argument or `*` ``, `` `sum` takes one argument ``, and so on).

     Both of these are reported at the call, before the argument is bound.
  3. The argument itself.
  4. The argument's type (`Type`, `` `sum` takes a number `` or `` `avg` takes a number ``, at the argument).
  5. For `min`, `max` and a `DISTINCT` over TEXT, the argument's collation (`NoCollation`, at the argument).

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
- **An unquoted name matches without regard to ASCII case**, with a name spelled exactly as written taking precedence: `users`, `USERS` and `Users` all find `Users`. Letters outside ASCII are compared as they are.
- **Several stored names that differ only in case**, none of them spelled exactly as written, make the name `Ambiguous`. Only names created through the Rust API can be in this state.
- **A new name** may not equal an existing name of its kind without regard to ASCII case, whether quoted or not, and it is stored as written: `CREATE TABLE "users"` beside an existing `Users` returns `TableExists`. A table name is checked against the other tables, a column name against the columns written before it in the same statement, and an index name against every index in the database. A table and an index can share a name.
- **Where the rule applies.** The rule holds for tables, columns, indexes, collations, functions, the schema `system` and its tables, and for the qualifier of `t.c` and `t.*`, which is matched against the name the table goes by. `system` is the only schema: any other qualifier returns `NoSchema`, and `system` on a schema statement is rejected with `Invalid`. A name with no qualifier never finds a system table, so a table can be called `tables`, and `SELECT * FROM tables` reads it.
- **An index's name is unique in the database**, not only within its table, for the Rust API as for SQL: `tables` keeps a record of index names.
- **In a join** (section 4, "Joins"), a qualifier is looked up among the names the sources go by. A bare column is looked up among the columns of every source, by the rule applied across all of them, with a column spelled exactly as written taking precedence. The column is `Ambiguous` if two sources each have that name, or, when no column is spelled exactly as written, if two match it without regard to case. Two sources may not go by the same name without regard to case. An `ON` sees its own table and the sources written before it.
- **In a subquery** (section 4, "Subqueries"), a name is looked up first in the subquery itself (its columns, then its aliases), then in the enclosing queries, working outwards. A qualifier is resolved to the first query, starting from the innermost, that has a source going by that name.
- **A select item's alias** is found by the rule:
  - In the `WHERE`, an `ON`, a `GROUP BY` key, the `HAVING` and inside a sort key, a column of that name takes precedence over the alias.
  - As a whole sort key, the alias takes precedence over a column of that name.
  - An alias is never found in another select item, a `LIMIT` or an `OFFSET`.

## 7. The system tables

The layer provides five system tables: `system.tables`, `system.columns`, `system.indexes`, `system.index_columns` and `system.statistics`. A query reads a system table in the same way as a table of the partition, with a column list, an alias and a `WHERE` clause. For example, `SELECT name FROM system.tables WHERE schema = ''` lists the partition's tables. The TEXT columns of the system tables have the collation `binary`.

A system table can stand in a subquery like any other table. For example, `SELECT t.name, c.n FROM system.tables t JOIN (SELECT table_name, count(*) AS n FROM system.columns GROUP BY table_name) c ON c.table_name = t.name WHERE t.schema = ''` gives the number of columns of each table.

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

**`system.tables`** has one row per table, ordered by schema and then by name, in byte order:

| Column | Type | Holds |
| --- | --- | --- |
| `schema` | TEXT NOT NULL | `system` for a system table, the empty string for a table of the partition |
| `name` | TEXT NOT NULL | The stored name |

**`system.columns`** has one row per live column, ordered by schema, table and position. An added column comes last, and the positions of the columns after a dropped column are renumbered:

| Column | Type | Holds |
| --- | --- | --- |
| `schema` | TEXT NOT NULL | The table's schema, as in `system.tables` |
| `table_name` | TEXT NOT NULL | |
| `position` | INTEGER NOT NULL | Counted from 1, among the live columns |
| `name` | TEXT NOT NULL | |
| `type` | TEXT NOT NULL | `INTEGER`, `REAL`, `TEXT`, `BLOB` or `BOOLEAN` |
| `nullable` | BOOLEAN NOT NULL | |
| `collation` | TEXT | The collation of a TEXT column, NULL for a column of any other type |

**`system.indexes`** has one row per index, ordered by table and then in the order the indexes were defined:

| Column | Type | Holds |
| --- | --- | --- |
| `schema` | TEXT NOT NULL | Always the empty string: no system table has an index |
| `name` | TEXT NOT NULL | Unique in the database |
| `table_name` | TEXT NOT NULL | |
| `is_unique` | BOOLEAN NOT NULL | True for a primary key too |
| `is_primary` | BOOLEAN NOT NULL | |
| `is_constraint` | BOOLEAN NOT NULL | True for a primary key and for a `UNIQUE` of `CREATE TABLE` (or `Index::unique_key`); false for `CREATE UNIQUE INDEX` |
| `has_prefix` | BOOLEAN NOT NULL | The form of the index's slots ([`tables.md`](tables.md), section 5) |

**`system.index_columns`** has one row per column of an index, ordered by table, index and position:

| Column | Type | Holds |
| --- | --- | --- |
| `schema` | TEXT NOT NULL | Always the empty string |
| `table_name` | TEXT NOT NULL | |
| `index_name` | TEXT NOT NULL | |
| `position` | INTEGER NOT NULL | Counted from 1, in the index's order |
| `column_name` | TEXT NOT NULL | |

**`system.statistics`** (`docs/sql-statistics-plan.md`, section 7) has one row for each number that an analysis kept (section 4, "`ANALYZE`"). A table that has never been analysed has no rows. For each analysed table, in order of table name, there is first the table's own row; then, for each index the analysis saw, in the order the indexes were defined, a row for the index's first column, a row for its first two columns together, and so on:

| Column | Type | Holds |
| --- | --- | --- |
| `schema` | TEXT NOT NULL | Always the empty string |
| `table_name` | TEXT NOT NULL | |
| `index_name` | TEXT | The index; NULL for the table's own row |
| `column_count` | INTEGER | How many of the index's leading columns the row describes; NULL for the table's own row |
| `row_count` | INTEGER NOT NULL | The number of rows in the table when it was analysed |
| `value_count` | INTEGER | How many distinct values those columns had at that time; NULL for the table's own row |

For example, a table `users` of 6 rows, with an index on `(city, age)` that has 3 cities and 4 distinct pairs, gives these rows besides the row of its key: `('', 'users', NULL, NULL, 6, NULL)`, `('', 'users', 'users_city_age', 1, 6, 3)` and `('', 'users', 'users_city_age', 2, 6, 4)`. The table shows what the last analysis kept: rows written since then leave the statistics unchanged, and an index created since then has no row until the table is analysed again.

- **The system tables show what the Rust API shows**: live columns only, with no dropped column, no fill value and no id. A table created through the Rust API appears in them just as a table created through SQL does.
- **The system tables show the transaction's own view.** A table that the transaction created appears before the commit, and a table that it dropped is gone.
- **The system tables list themselves.** `system.tables` has a row for each of the five, and `system.columns` has a row for each of their columns. A database with no tables therefore still gives rows.
- **A read of a system table is not guarded.** Its rows are not checked at commit: a transaction that read `system.indexes` and then wrote rows commits alongside a schema change that it did not see. A transaction that reads a system table and then changes a schema is covered, because every schema change conflicts with every other.
- **What a read costs**: `system.tables` reads the catalog. The other four tables read every table's schema record at each read, and `system.statistics` also reads each table's statistics record. A `WHERE` is applied to rows that have already been made.
- **The order of the rows** is this build's: schema, then name, then position. A query with no `ORDER BY` promises no order, but a `LIMIT` alone takes the rows in that order, which is a system table's row id order.
- **The system tables can be joined**, to each other and to the tables of the partition. In a join they are read whole and materialized in memory, like any table without an index. `schema` is the empty string, not NULL, for a table of the partition, so `c.schema = t.schema` matches it.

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

- **Retrying a rejected commit is the application's job.** Start again from `begin` and run every statement again, using `tables::worth_another_attempt` to decide, as with the Rust API ([`tables.md`](tables.md), section 8). A `Prepared` statement can be reused unchanged.
- **Every schema statement conflicts with every other schema statement** committed since the transaction began, on any table. The conflict is a serialization failure of the catalog (`tables::Rejection::Serialization { table: 0, .. }`). As a result, an index name that was checked against the transaction's base is still valid at the head.
  - An `ALTER TABLE` is a schema statement. In addition, a transaction that wrote rows of a table that another commit has altered since the transaction began fails with a serialization failure of that table. When the transaction is run again, its statements are planned against the new schema.
  - A `DROP TABLE` of a table that another commit has altered, dropped or written rows of since the transaction began is also a serialization failure, reported for that table, not for the catalog: the drop checks its own table's schema and rows before the catalog. A `DROP TABLE` that conflicts only with another schema statement is a serialization failure of the catalog, as above.
- **A statement sees the statements before it** in the transaction, and the rows that the transaction wrote through the Rust API. Nobody else sees them until the commit.
- **A query is not guarded at commit**, just as no read of `tables` is: a transaction that ran a query and then wrote rows commits alongside a change that it did not see.
- **A write's commit consists of the rows it wrote**, each recorded in the log with the version that the write read, as with the Rust API. The merge rejects the commit if another commit wrote one of those rows in the meantime (a serialization failure of the row), or if another commit now holds a unique key value that this commit wrote (a constraint violation). Nothing of the statement itself is logged.
- **The `WHERE` of a write is a read, and is not guarded.** If another commit made a row match the `WHERE`, that row is not written, and the commit merges all the same. If another commit made a row fail the `WHERE`, this commit still wrote the row, so its commit is a serialization failure of the row. The source query of an `INSERT` is not guarded either.
- **A failure inside `tables`' own edits** (a block that could not be read, or a write stopped part way) ends the transaction. Every later statement on the transaction, and its commit, is rejected with `Interrupted`, as with the Rust API (section 3, "Stopping a statement").

In the following examples, both transactions begin from the same head, A commits first, and then B commits:

| A runs | B runs | B's commit |
| --- | --- | --- |
| `CREATE INDEX i ON t (a)` | `CREATE INDEX i ON u (a)` | Serialization failure of the catalog. Run again: `IndexExists` |
| `CREATE INDEX i ON t (a)` | `CREATE TABLE x (a INTEGER, CONSTRAINT i UNIQUE (a))` | The same |
| `CREATE TABLE x (a INTEGER UNIQUE)` | `CREATE INDEX x_a_key ON t (a)` | The same |
| `DROP INDEX i` | `DROP INDEX i` | Serialization failure of the catalog. Run again: `NoIndex` |
| `CREATE INDEX i ON t (a)` | `CREATE INDEX j ON u (a)` | Serialization failure of the catalog. Run again: the index is created |
| `CREATE INDEX i ON t (a)` | Rows of `u` through the Rust API | Merged |
| `CREATE INDEX i ON t (a)` | `SELECT * FROM system.indexes`, then rows of `u` through the Rust API | Merged: B read no `i`, and its read is not guarded |
| `ALTER TABLE t ADD c INTEGER DEFAULT 5` | `INSERT INTO t VALUES (2)` | Serialization failure of table `t`. Run again: `Invalid`, because the row has no value for `c` |
| `INSERT INTO t VALUES (1, 'x')` | `ALTER TABLE t ADD c INTEGER DEFAULT 5` | Merged: A's row reads 5 |
| `INSERT INTO t VALUES (2, 'y', 6)` | `ALTER TABLE t DROP b` | Merged |
| `ALTER TABLE t ADD c INTEGER` | `ALTER TABLE u ADD c INTEGER` | Serialization failure of the catalog. Run again: the column is added |

And for writes, on a table `t (id INTEGER PRIMARY KEY, k TEXT UNIQUE, v INTEGER)` that holds rows 1, 2 and 3:

| A runs | B runs | B's commit |
| --- | --- | --- |
| `INSERT INTO t ...` | `INSERT INTO t ...`, other keys | Merged |
| `UPDATE t SET v = 11 WHERE id = 1` | `UPDATE t SET v = 21 WHERE id = 2` | Merged |
| `UPDATE t SET v = 11 WHERE id = 1` | `UPDATE t SET k = 'z' WHERE id = 1` | Serialization failure of row 1 |
| `DELETE FROM t WHERE id = 1` | `UPDATE t SET v = 0 WHERE id = 1` | Serialization failure of row 1 |
| `DELETE FROM t WHERE k = 'a'` | `INSERT INTO t VALUES (4, 'a', 0)` | Rejected at B's `INSERT` with `Duplicate`: B's tree still has the row |
| `UPDATE t SET id = id + 10` | `INSERT INTO t VALUES (12, 'd', 0)` | Constraint violation |
| `UPDATE t SET v = 99 WHERE id = 3` | `UPDATE t SET k = 'big' WHERE v > 50`, which matches no row | Merged: B wrote nothing, and its `WHERE` is not guarded |
| `UPDATE t SET v = 0 WHERE id = 2` | `UPDATE t SET k = 'x' WHERE v = 20`, which matches row 2 | Serialization failure of row 2 |
| `UPDATE t SET v = 11 WHERE id = 1` | `SELECT v FROM t WHERE id = 1`, then `UPDATE t SET v = 21 WHERE id = 2` | Merged: reads are not checked |

## 9. What it does not do

The layer does not support the following.

- **Defaults, upserts and generated keys.**
  - `DEFAULT` as a true column default: an `INSERT` that leaves a column out stores NULL in it, whatever fill value `ALTER TABLE ... ADD` gave the column. `CREATE TABLE`'s `DEFAULT` is not supported either.
  - `RETURNING`.
  - A column that numbers itself (an auto-increment column).
  - `INSERT OR ...`, `ON CONFLICT` and `REPLACE`.
  - `UPDATE ... FROM`.
  - Making keys is the application's job ("Making keys", section 4).
- **A write too large for memory.** A statement holds every row it writes in memory until it ends, and a `DELETE` reads the columns it names of every row it deletes, including their large values.
- **More of indexes, reads, sorts and some expressions:**
  - Of several indexes: an `OR` nested in an arm; an `OR` taken out of the filter where every arm is answered whole by its index; an `AND` weighed by a sample of where its parts meet; several indexes for a lookup or for a read made when it opens; and more than four indexes.
  - An index read past more than one leading column; a skip used as a lookup's read; and a grouping by hops with a filter left over, with `sum` or `avg`, or for a `SELECT DISTINCT`.
  - An index that stores its columns' values, so that an index-only scan can give any column of the index. At present an index-only scan gives the first column's value (of INTEGER, REAL or BOOLEAN) and the values that the index's point lookups fix.
  - An index-only scan of a lookup's or a made read's columns that their point lookups fix; an index-only scan priced in a join and in a write.
  - A large value read in part by a function (a whole value in a result comes by reference, section 3).
  - A choice by the size of a range on a table shorter than 1,000 rows, of more than 8 ranges, or for a lookup or a made read; a scan weighed against an index; and a way to turn picking off for one query.
  - A count's two positions handed to the read, so that the read does not search again; and a count kept across the statements that plan it again.
  - A `LIKE` that leaves the filter; a `LIKE` with no wildcard read as a point lookup; and a stem taken from a pattern that is not a constant, except an outer row's value in a join.
  - An index on a function of a column.
  - A read in an index's order without a `LIMIT`, except an index-only scan; indexes in descending order; and a sort larger than memory.
  - `NULLS FIRST` and `NULLS LAST`, a column's position in `ORDER BY` and `GROUP BY`, and `LIMIT a, b`.
  - `REGEXP`, `||`, `%` and `CASE`.
- **More of compound queries:**
  - `INTERSECT` and `EXCEPT`, and `UNION DISTINCT` as a spelling.
  - Parenthesised arms, and with them an arm's own `ORDER BY` and `LIMIT` (a subquery in `FROM` does this).
  - A column's position as a sort key (`ORDER BY 1`).
  - A sort key that names a later arm's column, `t.a`, or an item's expression as written, as SQLite accepts them.
  - An INTEGER in one arm across from a REAL in another made a REAL (PostgreSQL's way, as far as is known: not run here).
  - The tail (the `ORDER BY` and `LIMIT`/`OFFSET`) carried into the arms with each arm read in an index's order and the arms merged, so that no arm is read whole.
  - A `UNION ALL` in `FROM` merged into the query around it, each arm becoming a query block of that query.
  - A plain `UNION` that holds less: its rows hashed rather than copied, held larger than memory, or proved a `UNION ALL` by a rule wider than the arms' keys and constants.
  - An estimate of the rows that two arms of a plain `UNION` share.
  - `VALUES` as an arm; `WITH`, including a recursive `WITH`.
- **More of subqueries:**
  - A subquery made a join where an index answers its correlation on a table that has not been analysed, where it reads several tables, or where its correlation is not an equality (a semi-join); a quantified comparison, and a `NOT IN` over NULLs, made a join.
  - A row subquery's results kept past its last run, and a materialized table kept between a correlated subquery's runs.
  - A subquery in `FROM` merged into a query run for each row where an index answers a range of an outer reference rather than an equality; and a condition that reads an outer value carried inside a subquery in `FROM`.
  - A subquery in `FROM` merged where its own rules would make it plain (a `DISTINCT` proved away); where an item that is not a bare column is read past an outer join (an item that is NULL where its row was filled with NULLs); where a named item holds a subquery; where it holds a join under an outer join or a `RIGHT JOIN`; or where it has a `LIMIT` and the query around only passes its rows on.
  - The `LIMIT` of the query around carried into a subquery in `FROM`; a condition that can raise an error carried inside a subquery in `FROM`; the columns that nothing names of a subquery in `FROM` that stays unmerged left unmade; and two alike subqueries in `FROM` made once.
  - A grouping whose key its `WHERE` holds to one value estimated as one group.
  - A made read in an index's order.
  - An uncorrelated `EXISTS` weighed by its estimated rows; and a correlated quantified comparison's cost cut to where it stops (each run is priced at the whole cost of its subquery, although the run stops at the first value that decides it).
  - A subquery in `FROM` that names a column of the query enclosing the subquery it stands in (a subquery in `FROM` sees nothing outside itself), and `LATERAL` (a subquery in `FROM` that names the tables beside it).
  - An aggregate of the query around a subquery, as SQLite reads `(SELECT sum(a.x) FROM b)`.
  - A correlated subquery as a range's value, except as a join's lookup's value.
  - `LIMIT (SELECT ...)`.
  - A set, a subquery in `FROM` or a sort larger than memory.
  - A list or an array after `ANY` or `ALL` (`x = ANY (1, 2)`, `x > ALL (?)`), and `x = ANY ((SELECT ...))`.
  - `c = ALL (...)` read as a point lookup.
  - A quantified comparison's least and greatest values taken from an index's ends without reading its rows' values, and under a `LIMIT` or a filter left over.
  - Views.
- **More of row values:**
  - `IS` between rows, and `(a, b) IS NULL`.
  - `IN (VALUES (1, 2), ...)`.
  - Two subqueries of several columns compared, and such a subquery as an `IN`'s operand.
  - A row subquery's first row taken, as SQLite takes it.
  - A row bound or row points from a value known later (an outer column, an outer reference, a subquery's row).
  - An upper row bound taken out of the filter.
  - A row bound on an index of the row's columns in another order, or over columns of two directions.
  - A quantified comparison of rows as a bound.
  - A row as a value (a select item, a sort key, a key, an argument).
- **More of joins:**
  - `FULL JOIN`, `USING`, `NATURAL`, a parenthesised join, `UPDATE ... FROM` and `DELETE ... USING`, and a test of equality that treats two NULLs as equal.
  - A materialized table keyed by a bound (`a.x < b.y`) or by a hash. As a result, a join by a comparison other than `=` with no index on its column tries every pair of rows.
  - A table moved across a `RIGHT` join.
  - Lookups kept by guessed values; and a batch of a lookup of many rows per value, across an outer join's group, or of loops read in their keys' order.
  - A join's `ORDER BY` read in an index's order with no `LIMIT`.
  - An outer join made an inner join by a conjunct inside another group.
  - A join dropped where its duplicates do not show (under a `SELECT DISTINCT` or an `EXISTS`), or an inner join dropped.
  - A join through the order of two indexes.
  - A way to fix a plan from SQL, apart from `CROSS JOIN`.
- **More of grouping:**
  - `count` from an index with a filter left over, and an index that answers `min` and `max` under several point lookups.
  - SQLite's row for several `min` and `max`.
  - A rejection of a column that is not grouped.
  - A `HAVING` conjunct that reads only the keys moved to the `WHERE` in forms beyond one bare key column compared with constants or an outer reference (such as `HAVING a = b`, `HAVING a + 1 > 5`, or a conjunct on a key that is an expression); and any conjunct of a join's `HAVING` moved.
  - A grouping proved away (a `GROUP BY` of a key).
  - More aggregates (`total`, `group_concat`, a variance, `count(DISTINCT a, b)`, `FILTER`), and aggregates that an application adds; window functions; `ROLLUP`, `CUBE` and `GROUPING SETS`.
  - A grouping larger than memory.
- **More functions:** a function that makes a key or reads a clock or a random number; functions that an application adds; a number of digits for `round`; `sign`, `power`, `sqrt`, `least`, `greatest`, `hex` and `typeof`; `lower` and `upper` past ASCII; dates.
- **More of the estimate:** a cost for every form of expression, and a filter's cheapest conjunct evaluated first (today the conjuncts that cannot raise an error go first and those that can go after them, each group in the order written, section 5.6); a sort's and a grouping's cost; and a count used as the share of a conjunct left in the filter.
- **More of statistics** (`docs/sql-statistics-plan.md`, section 15):
  - Statistics kept up to date by each write, statistics that say they are old, or an analysis that the layer starts itself.
  - A sample or a histogram of an index's values, for a skewed column whose value is not known when the plan is made (a table half of whose rows have one value is weighed by the mean).
  - An analysis that does not hold the indexed columns in memory.
  - The values of a column that no index starts with.
  - A row's mean size.
  - A lookup's and a made read's index chosen by statistics.
  - `ANALYZE` of an index or a schema, as SQLite accepts.
- **More of `ALTER TABLE`:**
  - `RENAME TO` and `RENAME COLUMN`, `ADD CONSTRAINT`, `ALTER COLUMN`, several actions in one statement, and `IF [NOT] EXISTS`.
  - A `UNIQUE` or `PRIMARY KEY` column added together with its index in one statement.
  - A column's fill value shown in `system.columns`.
  - A dropped column's space taken back before each row is written again.
  - Views, `CHECK` and foreign keys.
- **Dropping a constraint.** Nothing drops a primary key's or a unique key's index short of dropping the table, so a column that a key names cannot be dropped through SQL.
- **A plan made without values and kept across them.** A parameter takes its value's type when the plan is made.
- **More of `EXPLAIN`:**
  - The lengths the planner read and the orders it weighed, in its text (`EXPLAIN ESTIMATE` writes each read's rows and cost).
  - `EXPLAIN ANALYZE`: the statement run, with what each read did.
  - The plan, and its numbers, as rows of columns for a tool to read; and SQLite's `EXPLAIN QUERY PLAN`.
  - A plan made without values, with a parameter shown as `?`.
  - A call that runs a plan that `create_plan` made.
  - A name written in quotes where it is a reserved word, so that every line of an expression parses.
- **Running on a `tables::View`, a session that owns its transaction, or a result read incrementally.** A result is held whole in memory.
- **Choosing an index's form of slots.**
- **More of stopping:** stopping a commit, and the sort inside an index build; a limit on the memory that a write, an index build and `ANALYZE` take inside `tables`; and a savepoint, so that a write stopped part way need not end its transaction.

## 10. Rules to keep

1. Begin and commit the transaction yourself; drop it to roll back.
2. Run a rejected commit again from `begin`, using `tables::worth_another_attempt`.
3. Give each parameter a value of the type that it is compared or computed with, and supply no value that no parameter uses. Use `Value::Null` for a NULL.
4. Read the schema through the system tables or `tables::Tx::table`, not through a `Plan`: a plan's contents are not part of the API.
5. Name a key with `CONSTRAINT` when its invented name would be long, or when you will look it up by name.
6. Write `COLLATE` to compare two TEXT columns of different collations, and `CAST` to compare values of two types other than an INTEGER and a REAL.
7. Do not rely on the order of rows without an `ORDER BY`, nor on the order of rows that tie in every sort key, nor on which operand's or row's error a statement raises. With a `LIMIT` and no `ORDER BY`, the rows are those of lowest row id, which is not the same as their age.
8. Make your keys yourself, apart from the database, or keep a counter in a row. Do not use `max(id) + 1`.
9. Store a value of its column's type: `CAST` an INTEGER for a REAL column.
10. Name a unique column as the last sort key wherever the rows must come out the same every time, and above all for an `UPDATE` or a `DELETE` with a `LIMIT`.
11. Mind a column's collation in a `LIKE`: on a `nocase` column it ignores ASCII case, and on a `binary` column it does not. Write `COLLATE` to choose. Write `COLLATE` after a function's TEXT result to compare it by any collation other than `binary`.
12. Mind which row a column beside an aggregate comes from: the row of the one `min` or `max`, or else the group's first row; with two of them, not the second one's row. Group by the column, or take it with an aggregate, when it must be the group's own value.
13. Write `coalesce(sum(x), 0)` where no rows must give 0: `sum` over no values is NULL.
14. Mind a key's collation: `GROUP BY name` and `DISTINCT name` on a `nocase` column treat `Ann` and `ANN` as one value, shown in the spelling of the first row. Write `COLLATE binary` to keep them apart.
15. Write an `ORDER BY` wherever a join's rows must come in an order: the planner chooses the order of the loops, and that order changes as the tables grow.
16. Index the joined column of a large table. Without such an index, a join materializes the whole table in memory, keyed by the equality; for any other comparison, it tries every pair of rows.
17. Put a condition on an outer join's table in its `ON` to keep the rows that match nothing, and in the `WHERE` to drop them.
18. Write `CROSS JOIN` to fix the order of two tables by hand.
19. Give a table joined to itself an alias, and qualify a column that two sources have.
20. Index the column that a correlated subquery compares with the query around it (`o.user_id = u.id`). Without such an index, each run of the subquery scans the table.
21. Mind `NOT IN` and NULL: `x NOT IN (SELECT c ...)` keeps no row once `c` gives a NULL. Write `WHERE c IS NOT NULL` inside the subquery, or use `NOT EXISTS`.
22. Give a scalar subquery that can find several rows a `LIMIT 1`, with an `ORDER BY` that says which row: more than one row is an error.
23. Write the join yourself where the order of the tables matters: a subquery is run as written, for each row that reaches it, and is not reordered.
24. Mind `ALL` over no rows: `x > ALL (SELECT ...)` is TRUE for every row when the subquery finds nothing, including a row where `x` is NULL. Add a test of the subquery's rows where such a case must keep no row.
25. Mind `ALL` and `<> ALL` over a NULL: once the subquery gives a NULL, `x > ALL` and `x <> ALL` (`NOT IN`) keep no row. Write `WHERE c IS NOT NULL` inside the subquery.
26. Mind `<> ANY`: it is not `NOT IN`, but TRUE where some value differs from `x`. Write `<> ALL` or `NOT IN` for "none of them".
27. Mind a NULL in a row value: `(a, b) < (3, 4)` is NULL for the row (3, NULL) and TRUE for (1, NULL), because the first pair that is not equal decides the result; `(a, b) = (1, 2)` is FALSE for (2, NULL).
28. Mind `NOT IN` of rows: `(a, b) NOT IN (...)` keeps a row only where every row of the list or the subquery differs from it in a pair where neither value is NULL.
29. Page through rows by a row bound with an `ORDER BY` of the index's columns and a `LIMIT`. For example, `WHERE (placed, id) > (?, ?) ORDER BY placed, id LIMIT n`, on an index on `(placed, id)` with a unique column last, reads each page in the index's order. It needs both the `ORDER BY` and the `LIMIT`, as any read in an index's order does.
30. Cut an arm of a `UNION` with a subquery in `FROM`: an arm takes no `ORDER BY` and no `LIMIT` of its own.
31. Write `UNION ALL` where the arms cannot share a row: a plain `UNION` holds a copy of every row it gives, to compare the next row with.
32. Write a `CAST` or a `COLLATE` where the arms of a `UNION` disagree: a column takes one type and one collation across its arms, under `UNION ALL` too. And write an `ORDER BY` wherever the rows must come in an order, or wherever a `LIMIT` must take the same rows every time.
33. Name the columns you need, not `*`. A read takes only the columns that a statement names, skips a large value that no expression names, and uses an index-only scan where the index's entries give every column named.
34. `ANALYZE` a table whose joined values repeat, or that a large join looks up. The planner keeps a lookup's results by their values, and weighs a grouping by hops or a read past an index's first column, only on numbers it knows. On a table that has not been analysed, a lookup's results are kept only where a unique index of the one column shows that its values never repeat; a grouping by hops and a read past an index's first column are used on trial, and each falls back to the read it replaces once it has cost an eighth (`TRIAL_SHARE`) of that read.
35. Give a column that `ALTER TABLE ... ADD` adds a `DEFAULT` for the rows written before it, and still give the column a value in each `INSERT` after: its `DEFAULT` fills the rows written before the column was added, and is not a default.
36. Run a statement that someone waits for with `execute_with`, so that it can be stopped. After `Error::Stopped`, or any other error of a write, ask `tx.is_ended()` before going on with the transaction.

## About the examples

Every snippet in this guide was compiled and run as written on a local system. All snippets were run again on 2 December 2026, with the new reads (`docs/sql-new-reads-plan.md`), and the four that show or check a plan on 23 December 2026, with the new prices. Claims that were not run as snippets are held by the tests and script files listed here.

| Part | Run as a snippet | Held by tests instead |
| --- | --- | --- |
| Snippets in general | 25 November 2026; those of subqueries and of section 7 on 26 November | |
| `EXPLAIN` (section 4) | 27 November 2026, run again the same day with the conditions rewritten, together with the snippet of the rewrite in section 4 | The rules of the conditions rewrite that no snippet shows (section 4, "Reading through an index", and the estimate's two rules in its part on joins): the tests of `src/sql/tests/conditions.rs` and `join_order.rs` |
| `EXPLAIN ESTIMATE`, and the estimate's sizes and costs (section 4, 28 November 2026) | No | Every line and number shown: the tests of `src/sql/tests/estimates.rs` and the script file `sqltests/explain/estimates.sqltest`; the example's, priced by default, in `the_guides_example_priced_by_default` |
| The counts and the picks by cost (section 4, "Reading through an index", and its part on joins, 29 November 2026) | No | Each example and number given: the tests of `src/sql/tests/numbers.rs` |
| `ANALYZE`, `system.statistics`, and what the planner takes from statistics (29 November 2026) | The statement and the system table | The numbers: the tests of `src/sql/tests/statistics.rs`, and the script files `sqltests/schema/analyze.sqltest` and `sqltests/explain/estimates.sqltest` |
| The new reads (2 December 2026) | The snippet of the new reads' `EXPLAIN` lines in section 4 | What they read beyond those lines, their weighing and their numbers: the tests of `src/sql/tests/new_reads.rs` and `explain.rs`, the oracles, and the script files `sqltests/index/reads.sqltest` and `sqltests/explain/` |
| `ALTER TABLE` (section 4) | 3 December 2026, after the quick start's, with each rejection, the 4,024 slots and the rows it adds to section 8's two-client table | Also the tests of `src/sql/tests/alter_table.rs` and the script files of `sqltests/` |
| `execute_with` (section 3) | 4 December 2026 | What it says is counted: the tests of `src/sql/tests/memory.rs` |
| A subquery in `FROM` read as its rows are made (sections 4 and 5.6, 22 December 2026) | No | What is read, kept and raised: the tests of `src/sql/tests/from_rows.rs` and `memory.rs`, and the script files `sqltests/subqueries/from.sqltest` and `sqltests/explain/subqueries.sqltest` |
| The rows of the two-client tables in section 8 | No | The tests in `src/sql/tests/concurrent.rs` and the script files of `sqltests/transactions/`, on a simulated cluster |
