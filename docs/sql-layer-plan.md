# The SQL layer: design plan

This is a plan for the first piece of the SQL layer: a module `db::sql` through which a
SQL string is parsed (`sqlparse`), planned, and run on a transaction of a `tables`
partition (`db::model::tables`). It builds the framework and the client API, and runs
four statements: `CREATE TABLE`, `DROP TABLE`, `CREATE INDEX` and `DROP INDEX`, and
one form of query, `SELECT * FROM system.<name>`, which reads a system table: the
schema as rows. Every other statement parses and is refused. The planner is a
scaffold: for the four it resolves names and checks the statement, and each plan is
one call on `tables`. `tables` changes in two places: it gains a record of index
names, which makes an index's name unique in the database, and a mark on an index
that says whether a constraint made it.

```text
application -> [sql] -> [model::tables] -> [model] -> [collections] -> [magoi] -> ...
                 |
                 +----> [sqlparse]
```

**Status:** built, all six steps, on 23 November 2026; the Implementation notes at the
end give each step's report. Written the same day, against `d561822`. Section 14 says
what I read, what I searched and what I did not check before the build.

What came from you (23 November 2026):

- The pipeline and the shape of the client API: prepare a string, make parameters,
  begin a transaction on a `tables` partition, execute, commit. `execute` plans the
  statement and runs the plan on the transaction it is given, and returns a result
  set.
- A very small first subset, schema statements only, and no `SELECT`.
- **Index names are unique in the database** **(decided)**, and kept by `tables`
  itself, in a record of index names **(decided)**, so that the Rust API keeps the
  rule too. The merge must fail for index changes made at the same time
  **(decided)**: it already does, the record rides on that, and the plan adds tests
  that pin it. Section 7.
- **`ALTER TABLE` is left out** of the first subset **(decided)**.
- **`PRIMARY KEY` implies `NOT NULL`** **(decided)**.
- A plan first, nothing built until you say so **(decided)**.
- **System tables**, so that SQL can query the schema itself, with the table and
  index schema as the first of them and the index name check made on it. Their rows
  are **computed from the schema records `tables` keeps**, not stored **(decided)**,
  and this build reads them with **`SELECT * FROM system.<name>`, exactly that form**
  **(decided)**. Section 8.

- **A plan can be had by a call of its own**, `sql::create_plan`, for an `EXPLAIN`
  later **(decided)**. Section 3.
- **`DROP INDEX` of a constraint's index is refused** by the layer: a primary key's,
  and a `UNIQUE` constraint's, told from a `CREATE UNIQUE INDEX` by a mark on the
  index in `tables` **(decided)**. What that leaves undroppable is for later work
  **(decided)**. Section 6.
- **The system tables list themselves** **(decided)**. Section 8.

Everything else was mine, and what you would want to decide was listed as
twenty-three assumptions. You answered them all (23 November 2026): twenty confirmed
as written, and three changed, which are the three decisions above. They are kept
under [Assumptions](#assumptions) with your answers. Writing the three changes in
took four choices of mine, at the end of that list. You confirmed three and changed
the fourth: an index carries a mark that says whether a constraint made it, so that
`DROP INDEX` is refused for a `UNIQUE` constraint's index too **(decided)**. Nothing
is open. The names of the
types and calls are mine, but for `create_plan`, which follows yours.

In short:

1. **Four calls**: `sql::prepare(text)` gives a `Prepared` (the parsed statement),
   `Params` holds the parameters' values, `sql::execute(&mut tx, &prepared, &params)`
   gives a `ResultSet`, and `sql::create_plan(&tx, &prepared, &params)` gives the
   `Plan` that `execute` would run, without running it, for an `EXPLAIN` later. The
   transaction is a `tables::Tx`, begun and committed by the caller as today.
2. **`prepare` sees no schema.** Everything that depends on one (a name that is
   missing or taken) is found by the planner, inside `execute`.
3. **A plan is checked before anything is edited.** The planner reads, resolves every
   name to its stored spelling and refuses what cannot run; the executor then makes
   one call on `tables`.
4. **The layer uses `tables` through its public API only.** `tables` gains a record
   of index names, with a new refusal and two reads (section 7), and a mark on an
   index a constraint made (section 6), and nothing else.
5. **Four system tables** (`system.tables`, `system.columns`, `system.indexes`,
   `system.index_columns`), read-only, made from the schema records at each read,
   and listing themselves. The layer's own name lookups read the catalog and the
   record, not these.

Six build steps: the frame with `DROP TABLE`; the record of index names in `tables`;
the system tables; `CREATE TABLE`; the two index statements with the tests of
commits at the same time; the guide and the tidy-up.

Ten things are easy to miss:

- **`COMMIT` and `ROLLBACK` are refused.** The caller owns the transaction: it
  commits with `tx.commit()` and rolls back by dropping `tx`.
- **Nothing is run again.** A commit that is rejected is the caller's to run again,
  from `begin`, with `tables::worth_another_attempt`, as with the Rust API.
- **Every schema statement conflicts with every other** committed since the
  transaction began, on any table (`docs/client/tables.md`, section 6). Two clients
  creating different tables at once: one commits, the other is rejected and goes
  through when run again.
- **`CREATE INDEX` reads every row of the table**, on the client, and sorts the keys
  in memory. It is `Tx::create_index`, with its costs and its limits.
- **The Rust API refuses a repeated index name too.** `create_table`, `load_table`
  and `create_index` return `IndexExists` for a name any table's index has. Tests and
  the load tool that give two tables of one partition an index of one name must
  rename it (section 7 lists those found), and a partition made before has no
  record.
- **An unnamed `PRIMARY KEY` or `UNIQUE` gets an invented index name** (`users_pkey`,
  `users_email_key`). `DROP INDEX` is refused for both: nothing in the dialect drops
  a constraint, short of dropping its table.
- **Names keep the spelling they were written in.** `CREATE TABLE Users` stores
  `Users`; `users`, `USERS` and `"Users"` find it, and `"users"` does not.
- **`db` gains its first dependency**, the workspace's own `sqlparse`.
- **`SELECT * FROM system.tables` runs and `SELECT * FROM users` does not.** The one
  form of query is on a system table, and a `WHERE`, a column list or an alias makes
  it refused.
- **A system table shows what the Rust API shows**: live columns only, no dropped
  ones and no fill values. Its rows are the transaction's own view, its uncommitted
  schema statements included, and a read of one is not guarded at the commit. The
  system tables list themselves, so a database with no tables still gives rows.

## 1. Terms

- **The layer**: `db::sql`, this plan.
- **Statement**: one parsed SQL statement, a `sqlparse::ast::Statement`.
- **Plan**: what the planner makes of a statement against one transaction's schema:
  every name resolved, everything checked, ready to run.
- **Stored name**: a table's, column's, index's or collation's name as `tables` holds
  it, byte for byte.
- **Refused**: the call returns an error and the transaction is as it was.

## 2. The pipeline

```text
text --prepare--> Prepared --+
                              +--execute(tx)--> plan --> run --> ResultSet
                    Params --+        |                   |
                                      reads tx            one call on tx
```

1. **`prepare`** parses the text with `sqlparse::parse` and keeps the tree and the
   text. It takes no transaction and reads nothing, so a `Prepared` can be made once
   and run in any transaction, of any `tables` partition, any number of times.
2. **Plan** (inside `execute`, and alone as `create_plan`). The planner matches on
   the statement. It refuses what
   the layer does not run, looks each name up in the transaction's tree, and builds a
   `Plan` that holds stored names and `tables` definitions. It edits nothing.
3. **Run** (inside `execute`). The executor matches on the plan and calls `tables`.
   For this subset that is one call a plan, and each of the four calls checks
   everything of its own before its first edit. A read of a system table makes its
   rows (section 8).
4. **`ResultSet`** is owned: it borrows nothing from the transaction, so the caller
   can commit with it in hand.

A plan is good for the transaction it was made in, and until a schema it names
changes: it holds `tables::Table` handles. `execute` makes its own at each call,
which costs a few catalog reads for these statements. A plan from `create_plan` is
for looking at. Running one, and keeping plans across calls, are for later (section
15).

## 3. The client API

Your outline, in Rust:

```rust
use db::model::tables;
use db::sql::{self, Params};

let db = tables::Db::new(&magoi.partition("shop")?)?;

let prepared = sql::prepare(
    "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT COLLATE nocase, UNIQUE (name))",
)?;
let params = Params::new();

let mut tx = db.begin()?;
let result = sql::execute(&mut tx, &prepared, &params)?;
tx.commit()?;
```

| Your outline | Here |
| --- | --- |
| `prepareQuery(sql_str)` | `sql::prepare(&str) -> Result<Prepared, sql::Error>` |
| `queryParams(...)` | `Params::new()`, `Params::positional(values)`, `.named(name, value)` |
| `createTransaction(tables_partition)` | `tables::Db::begin()`, as today |
| `executeQuery(tx, prepared_query, params)` | `sql::execute(&mut tx, &prepared, &params) -> Result<ResultSet, sql::Error>` |
| `commit(tx)` | `tables::Tx::commit(self)`, as today |
| `createPlan(tx, prepared_query, params)`, yours of 23 November | `sql::create_plan(&tx, &prepared, &params) -> Result<Plan, sql::Error>` |

**`Prepared`.** The statement and its text. `sql()` gives the text back. It is
`Clone` and holds no reference to a database. The tree is not handed out: the AST
stays `sqlparse`'s contract with the layer, not the layer's with applications
(assumption 5).

**`Params`.** The values a statement's parameters take, each a `tables::Value`:
positional ones in order, for `?` and `?N`, and named ones (`:a`, `@a`, `$a`, the
prefix part of the name). No statement of this subset can hold a parameter: the only
expressions the four schema statements have are a `CHECK`, a `DEFAULT` and an index's
`WHERE`, all refused, and the one form of query has none. So the type and its
constructors are built, `execute` takes it, and one rule
is enforced: **values given to a statement with no parameters are refused**
(`Error::Parameters`). The rest of the binding rules come with the first statement
that reads a value; assumption 7 has what I would build then.

**`execute`.** Generic over the connector, as `tables::Tx<C>` is, so it runs on a
local system, a cluster and the tests' simulated one. It takes `&mut Tx`: several
statements can run in one transaction, with calls of the Rust API between them, and
all of it commits together or not at all.

**`create_plan` and `Plan`.** The plan `execute` would run, made and not run
**(decided)**: the planner's checks and its errors, and nothing edited. It is there
for an `EXPLAIN` later. `execute` is `create_plan` and then the executor. A plan that
is made can still fail when it is run: what `tables` alone refuses (a name too long,
a unique index the rows break, `BuildWithRows`) is found by the call, not the
planner.

- `Plan` is public and opaque. It has a `Debug` form and no other call yet, and what
  it holds is not part of the API (choice 2 after the assumptions).
- It takes the transaction shared, since planning edits nothing. A caller can write
  `&mut tx` there, as in your outline (choice 1).
- It takes the parameters as `execute` does, and checks them. No plan of this build
  depends on their values.

**`ResultSet`.** `columns()` (the names of the result's columns), `rows()` (each a
`Vec<Value>`), `len()`, `is_empty()` and `rows_changed()`. A schema statement gives
no columns, no rows and 0; a read of a system table gives its columns' names and its
rows. Its fields are private, so that what a query returns
later (rows held in memory, or read as the caller asks) can change behind the same
calls (assumption 8).

**`sql::Error`.**

| Variant | When |
| --- | --- |
| `Parse(ParseError)` | The text does not parse. From `prepare` only |
| `Unsupported { what, span }` | The statement parses and the layer does not run it: another statement, or a part of the four or of the query (sections 6 and 8). `span` is `None` for a whole statement, which carries no span in the AST |
| `Name { kind, name, span }` | A name that cannot be used: `NoTable`, `TableExists`, `NoIndex`, `IndexExists`, `NoColumn`, `DuplicateColumn`, `NoCollation`, `NoSchema`, `Ambiguous`. The span is the name's |
| `Invalid { what, span }` | A statement that contradicts itself: a second primary key, a second `COLLATE` on a column, a `COLLATE` on a column that is not TEXT, a schema statement on the `system` schema, `DROP INDEX` of a constraint's index |
| `Parameters { expected, given }` | Values given that the statement has no parameters for |
| `Db(magoi::Error)` | Anything `tables` or the layers below return. `tables::Error::of` still finds the model's error inside |

`sql` exports `ParseError` and `Span` from `sqlparse`, so an application names
nothing in that crate. An error with a span prints as `ParseError` does, with the
byte it starts at.

## 4. Names

The parser folds nothing and matches nothing; `tables` matches byte for byte. The
layer's rule is the one `docs/quoted-identifiers-plan.md` (section 6) recommended:

- **A quoted name matches exactly.**
- **An unquoted name matches without regard to ASCII case.** If a stored name is
  spelled exactly as written, it is taken. Otherwise, one stored name that matches is
  taken, and several are `Ambiguous`.

It applies to tables, columns, indexes and collations (`COLLATE NOCASE` finds
`nocase`), and to the schema `system` and the names of its tables.

**A new name** must not equal a stored name of its kind without regard to ASCII
case, quoted or not (assumption 3): a table against the tables, a column against
the columns before it in its statement, an index against every index in the
database. So names made through SQL never make an unquoted name ambiguous; only
names made through the Rust API can. The name is stored as written.

**What a lookup reads.** Every lookup is a function of `names`, and nothing else in
the layer reads the catalog or the record of index names (section 7). No lookup
reads every table's schema.

- A table: `Tx::table(name)`, one search of the catalog. If that finds nothing and
  the name is unquoted, `Tx::tables()`, every table's name, then `Tx::table` of the
  match.
- A new table's name: `Tx::tables()`.
- An index: `Tx::index_table(name)`, one search of the record and then its table's
  schema. If that finds nothing and the name is unquoted, `Tx::index_names()`, every
  index's name, then `Tx::index_table` of the match.
- A new index's name: `Tx::index_names()`.
- A column or a collation: nothing more (the table's handle; `Db::collations()`).

**A schema qualifier** (`s.t`) is resolved by the same rule. `system` is the only
schema: any other is `NoSchema`, with the qualifier's span. A name with no qualifier
never finds a system table, so a user table can be called `tables`, or `system`.

## 5. The plan and the planner

```rust
enum Plan {
    CreateTable { name: String, columns: Vec<Column>, indexes: Vec<Index> },
    DropTable { name: String },
    CreateIndex { table: Table, index: Index },
    DropIndex { table: Table, index: String },
    /// `SELECT * FROM system.<name>`.
    SystemScan(SystemTable),
    /// `IF NOT EXISTS` on something there, or `IF EXISTS` on something missing.
    Nothing,
}
```

`Column`, `Index` and `Table` are `tables`' own types, and every name is a stored
name. `Plan` is public and its variants are not (section 3): the enum above is what
the crate sees, the crate's tests assert it, and nothing outside depends on its
shape while it is still moving.

The planner is laid out as the parser is, a function a statement, dispatched from one
`match` on `Statement`. Each statement the layer does not run is one arm that returns
`Unsupported`, so adding a statement is: an arm, a function, a `Plan` variant, an arm
in the executor. What a query will need (a tree of operators, expressions bound to
columns, a choice of index) is not designed here, and `SystemScan` is a plan for one
form of query, not the first node of that tree. Three things are put where it will
find them:

- **Name resolution** is a module of its own (`names`), used by every statement.
- **The plan is made against a transaction** and handed to an executor that takes
  the same transaction and the parameters, which is the shape a query needs too.
- **The parameters reach both.** The planner checks them, and may come to choose by
  their values; the executor reads them.

The planner recurses nowhere for these statements. When it comes to walk
expressions, the parser's `MAX_EXPR_HEIGHT` (128) bounds its depth, and its stack
use is to be measured then (`.claude/rules/sqlparse.md`, "Depth limits").

## 6. The statements

Rows marked *refused* return `Unsupported` with the span of the part, unless another
error is named.

A qualifier on any name of the four schema statements is `NoSchema`, or `Invalid` if
it is `system`: a system table cannot be made, dropped or indexed.

### `CREATE TABLE`

| Syntax | The layer |
| --- | --- |
| `IF NOT EXISTS` | A table of that name there: `Plan::Nothing`. Without it: `TableExists` |
| A column `name type` | `Column::new(name, type)`, the five types by name |
| `NOT NULL` | `.not_null()` |
| `COLLATE name` | `.collate(stored name)`; `NoCollation`; `Invalid` on a column that is not TEXT, or given twice |
| `PRIMARY KEY` on a column | `Index::primary(name, [column])`, and the column not nullable |
| `UNIQUE` on a column | `Index::unique_key(name, [column])`: unique, and marked a constraint's |
| `PRIMARY KEY (a, b)` | `Index::primary(name, [a, b])`, and each column not nullable |
| `UNIQUE (a, b)` | `Index::unique_key(name, [a, b])` |
| A second primary key, on a column or the table | `Invalid` |
| `CONSTRAINT name` on a key | The index's name. `IndexExists` if the database has it |
| `CONSTRAINT name` on `NOT NULL` or `COLLATE` | Accepted, and the name is not kept: `tables` has nowhere for it (assumption 10) |
| A key with no name | An invented name, below |
| A key column with `COLLATE` | Accepted if it resolves to the column's own collation (`binary` for a column with none); otherwise *refused* |
| A key column with `DESC` | *refused* |
| `CHECK`, `DEFAULT`, `REFERENCES`, `FOREIGN KEY` | *refused* |
| A column named twice | `DuplicateColumn` |
| A key column that is not a column | `NoColumn` |

Then `Tx::create_table`. What the layer has no span for is still refused there, as
`Error::Db`: a name over 255 bytes, more than 4,024 columns, a smallest row that does
not fit.

**Invented names.** A primary key is `<table>_pkey`. A unique key is
`<table>_<columns>_key`, the columns joined by `_`, in the stored spellings. If the
database or the statement already has the name, `_2` is added, then `_3`, and so on.
A name over 255 bytes is refused with the constraint's span: name it with
`CONSTRAINT`. (This is PostgreSQL's scheme.)

**The form of an index's slots** has no syntax. The model's default applies: a prefix
when the first column is INTEGER, REAL or BOOLEAN, none on TEXT or BLOB.

### The constraint mark, in `tables`

An index says whether a constraint made it **(decided)**, so that a `UNIQUE` in
`CREATE TABLE` can be told from a `CREATE UNIQUE INDEX`.

- **In the schema.** A fourth bit in the byte a stored index has for unique, primary
  and prefix. The stored form changes in place.
- **On `Index`.** `Index::unique_key(name, columns)`, beside `Index::primary`: a
  unique index marked a constraint's. `is_constraint()` reads the mark, and is true
  for a primary key too: `add_index` sets the mark for one, as it sets `unique`, so
  the bit is stored for both. `Index::new(...).unique()` is not marked. `decode`
  refuses the bit on an index that is not unique, and a primary key without it.
- **The model enforces nothing by it.** A marked index is kept and checked as any
  unique index is, `create_index` takes one, and `drop_index` drops one, as it drops
  a primary key's. The merge needs no change: it compares an index's definition
  whole.
- **The layer** marks what `UNIQUE` and `PRIMARY KEY` make, leaves `CREATE UNIQUE
  INDEX` unmarked, refuses `DROP INDEX` of a marked index, and shows the mark in
  `system.indexes`.

Nothing in the dialect then drops a constraint, short of dropping its table, and a
column under one cannot be dropped. Both are left for later work (section 15), as
you said.

### `DROP TABLE`

`IF EXISTS` on a missing table is `Plan::Nothing`; without it, `NoTable`. Then
`Tx::drop_table(stored name)`.

### `CREATE INDEX`

| Syntax | The layer |
| --- | --- |
| `IF NOT EXISTS` | An index of that name anywhere in the database: `Plan::Nothing`. Without it: `IndexExists` |
| `ON table` | `NoTable` |
| `UNIQUE` | `.unique()`, not marked a constraint's |
| A column | `NoColumn`; `COLLATE` and `DESC` as for a key above |
| `WHERE` | *refused* |

Then `Tx::create_index(&table, &index)`. It refuses, as `Error::Db`, a unique key the
rows break (`Duplicate`) and a build in a transaction that wrote rows of the table
(`BuildWithRows`).

### `DROP INDEX`

The name is looked up in the record of index names (section 4). None: `NoIndex`, or
`Plan::Nothing` with `IF EXISTS`. One: `Tx::drop_index(&table, stored name)`. Several
that differ only in case, none spelled as written, which only the Rust API can make:
`Ambiguous`.

**A constraint's index is not dropped** **(decided)**: for a primary key's, and for
one a `UNIQUE` in `CREATE TABLE` made, `Invalid`, with the name's span, with `IF
EXISTS` or without. `Index::is_constraint()` says which. One that `CREATE UNIQUE
INDEX` made is dropped like any other, and the Rust API still drops them all.

### `SELECT * FROM system.<name>`

Section 8 has the form and what it returns. Every other query is `Unsupported`.

### Everything else

`INSERT`, `UPDATE`, `DELETE`, `ALTER TABLE`, `CREATE VIEW` and `DROP VIEW` are
`Unsupported`, each named. `COMMIT` and `ROLLBACK` are `Unsupported` with a
message that says the transaction is the caller's.

## 7. Index names, and commits at the same time

An index's name is unique in the database, and `tables` itself keeps it so
**(decided)**, for the Rust API as for SQL. The layer adds only its rule of case
(section 4).

### The record in `tables`

- **The record.** `INDEX_NAMES`, a system key of its own (`u128::MAX - 5`, the next
  below the schema count), with an entry for each index of the partition: `name 0xFE
  id`, the id its table's, in the byte order of the names. That is the catalog's
  form, and `catalog.rs` serves both records, given the key.
- **Writes.** `create_table` and `load_table` add each index's name, `create_index`
  adds one, `drop_index` removes one, and `drop_table` removes the table's, which it
  learns by reading the table's schema record (it reads none today).
- **Refusals.** `create_table`, `load_table` and `create_index` refuse a name the
  record has, before any edit: `tables::Error::IndexExists(name)`, a new variant.
  Two indexes of one name in one definition stay `BadDefinition`.
- **Reads**, on `Tx` and on `View`. `index_table(name)` gives the handle of the table
  that has the index: one search of the record, then that table's schema record.
  `index_names()` gives every index's name in byte order, from the record alone. A
  name in the record whose table lacks the index is `Malformed`.
- **The log and coverage.** No new entry. `Create`, `Drop` and `Alter` cover the key,
  as they cover the schema count.
- **The merge.** The record is taken from the proposal where the schema count is
  (`take_schema_count`), which every `Create`, `Drop` and `Alter` passes. There is no
  new rule of conflict: every change to the record is a change of schema, so when
  the count is as in the base, the head's record is the base's too. The merge does
  not check the record against the schemas, as it does not check the catalog
  (assumption 23).
- **No compatibility.** A partition made before has no record, and its indexes are
  not in it. Nothing reads the old form.

**What it breaks.** The Rust API has taken one index name on two tables until now,
and code that does so must rename. A search (section 14) found:

- the three `two_tables` helpers of `src/model/tables/tests/` (`alter_merge.rs`,
  `replay.rs`, `rows_merge.rs`), each making `t` and `u` from one definition;
- the load tool's `tables` scenario, whose six tables each have an index `ix`.

Four more test files give one name more than once (`alter.rs`, `catch_up.rs`,
`faults.rs`, `indexes.rs`). I did not check whether in one partition; the build's
step finds the rest by running the tests.

### Commits at the same time

A transaction checks an index's name against its own tree. Two transactions from one
head could each find the name free, on two different tables. What stops both
committing was in `tables` before the record, and the record rides on it:

- Every change of schema adds 1 to the schema count (`SCHEMA_CHANGES`) the first
  time a transaction makes one. `CREATE TABLE`, `DROP TABLE`, `CREATE INDEX` and
  `DROP INDEX` are all changes of schema.
- A commit on the head is accepted: the check ran against that tree.
- A commit off the head whose log has a `Create`, a `Drop` or an `Alter` is taken
  only if the head left the schema count as in the base (`take_schema_count` in
  `src/model/tables/merge.rs`). Otherwise it is a serialization failure of the
  catalog (`Rejection::Serialization { table: 0, .. }`).

So when a schema statement commits, no schema changed between its base and the head,
and what was checked on the base holds on the head. Commits of rows between
the two change no name. `every_change_of_schema_conflicts_with_every_other` in
`src/model/tables/tests/alter_merge.rs` has every pair of create, drop and alter,
across two tables; its alter is `add_column`, and `a_build_loses_to_a_change_of_schema_anywhere`
has a build.

The plan adds tests that pin it through SQL (step 5), each with two transactions
from one head, the first committed, then the second:

| A runs | B runs | B's commit |
| --- | --- | --- |
| `CREATE INDEX i ON t (a)` | `CREATE INDEX i ON u (a)` | Serialization failure, the catalog. Run again: `IndexExists` |
| `CREATE INDEX i ON t (a)` | `CREATE TABLE x (a INTEGER, CONSTRAINT i UNIQUE (a))` | The same |
| `CREATE TABLE x (a INTEGER UNIQUE)` | `CREATE INDEX x_a_key ON t (a)` | The same |
| `DROP INDEX i` | `DROP INDEX i` | Serialization failure, the catalog. Run again: `NoIndex` |
| `CREATE INDEX i ON t (a)` | `CREATE INDEX j ON u (a)` | Serialization failure, the catalog. Run again: created |
| `CREATE INDEX i ON t (a)` | Rows of `u` through the Rust API | Merged |
| `CREATE INDEX i ON t (a)` | `SELECT * FROM system.indexes`, then rows of `u` through the Rust API | Merged: B read no `i`, and its read is not guarded |

**The rule for a system table.** Its rows are a function of the schema records in
the transaction's tree. A statement that decides something from them and then
changes a schema is covered: its commit is refused if any schema changed since its
base. The index name check is of that kind. A statement that reads them and writes
only rows, or nothing, is not covered, as no read is in this database: it commits
beside a change of schema it did not see.

And in `tables`' own tests (step 2), through the Rust API:

- The table's first row: two `create_index` calls of one name on two tables from
  one head. The second is a serialization failure, and run again `IndexExists`.
- The merge's taking of the record, which a commit on the head never runs. A row
  commit on another table lands first; then each of `create_table`, `drop_table`,
  `create_index` and `drop_index` merges, and `index_names()` on the new head is
  asserted.

## 8. System tables

A **system table** is a table of the schema `system` whose rows the layer makes from
the transaction's tree each time it is read. Nothing is stored for one and none can
be written **(decided)**: the schema records of `tables` stay the one source. The four below describe the
tables and their indexes. They are the first, and the pattern for the rest.

### The tables

`system.tables`, a row a table, by schema and then name, in byte order:

| Column | Type | Holds |
| --- | --- | --- |
| `schema` | TEXT NOT NULL | `system` for a system table, the empty string for a table of the partition |
| `name` | TEXT NOT NULL | The stored name |

`system.columns`, a row a live column, by schema, table and then position:

| Column | Type | Holds |
| --- | --- | --- |
| `schema` | TEXT NOT NULL | The table's, as in `system.tables` |
| `table_name` | TEXT NOT NULL | |
| `position` | INTEGER NOT NULL | From 1, among the live columns |
| `name` | TEXT NOT NULL | |
| `type` | TEXT NOT NULL | `INTEGER`, `REAL`, `TEXT`, `BLOB` or `BOOLEAN` |
| `nullable` | BOOLEAN NOT NULL | |
| `collation` | TEXT | The collation's name for a TEXT column, NULL for any other |

`system.indexes`, a row an index, by table and then the order defined:

| Column | Type | Holds |
| --- | --- | --- |
| `schema` | TEXT NOT NULL | The table's: always the empty string, as no system table has an index |
| `name` | TEXT NOT NULL | |
| `table_name` | TEXT NOT NULL | |
| `is_unique` | BOOLEAN NOT NULL | True for a primary key too |
| `is_primary` | BOOLEAN NOT NULL | |
| `is_constraint` | BOOLEAN NOT NULL | True for a primary key and for a `UNIQUE` of `CREATE TABLE`; false for a `CREATE UNIQUE INDEX` |
| `has_prefix` | BOOLEAN NOT NULL | The form of its slots |

`system.index_columns`, a row a column of an index, by table, index and position:

| Column | Type | Holds |
| --- | --- | --- |
| `schema` | TEXT NOT NULL | The table's, as in `system.indexes` |
| `table_name` | TEXT NOT NULL | |
| `index_name` | TEXT NOT NULL | |
| `position` | INTEGER NOT NULL | From 1, in the index's order |
| `column_name` | TEXT NOT NULL | |

An index's `name` is unique in the database (section 7).

**The `schema` column** is what lets the system tables list themselves beside a
table of the partition called `tables`. A table of the partition has no schema, and
the column holds the empty string for it (choice 4). Not NULL: the dialect has
no test of equality that takes two NULLs as equal, so a join on the column could
not be written. No schema can ever be called `""`, since the parser refuses the
empty name.

### What the rows are

- **What the public API of `tables` gives**: `Tx::tables()`, and each `Table`'s
  `columns()` and `indexes()`. So a table made through the Rust API is in them.
- **Not in them**: dropped columns, fill values, and the ids of tables, columns and
  indexes. A column can be added to a system table at any time, since nothing is
  stored.
- **The transaction's own view**: a table it created is there before the commit, and
  one it dropped is gone.
- **The system tables are in them** **(decided)**: `system.tables` has a row for each
  of the four, itself included, and `system.columns` a row for each of their columns,
  its own included, made from the definitions in the code, where each TEXT column
  is given the collation `binary`. They have no indexes, so
  the other two hold the partition's alone. A database with no tables still gives
  rows in the first two.

### The read

`system.tables` needs the catalog's names alone (`Tx::tables()`), and the system
tables' own rows need no read. The other three
read every table's schema record (`Tx::table` of each name). The layer reads the
schemas at most once in an `execute`, into a `Schemas` (the handles, in the order of
the names). Only a read of one of those three does so: no name lookup reads every
schema (section 4). The rows are made whole, in memory.

### The type

```rust
enum SystemTable { Tables, Columns, Indexes, IndexColumns }
```

with `ALL`, `name()`, `columns()` (as `tables::Column`s, so a system table is defined
as a stored one is) and `rows(&Schemas)`. An enum and not a trait: the set is closed
and compiled in. It is private to the crate.

**Adding a system table:** a variant; its name and its columns; a function from
`Schemas` to its rows, in a stated order (or from the transaction, if it shows
something other than schemas); its table in the guide; its tests in `system`.

### Reading one from SQL

`SELECT * FROM system.<name>`, exactly **(decided)**: one `SELECT`, `*` alone, and
one item in `FROM`, a table qualified `system`.

- `system.nothing` is `NoTable`, with the name's span.
- Refused `Unsupported`, with the part's span where it has one: `DISTINCT`, a column
  list or `t.*`, an alias, a second item or a join, `WHERE`, `GROUP BY`, `HAVING`,
  `UNION`, `ORDER BY`, `LIMIT` (assumption 19).
- A table with no qualifier, or a subquery, in `FROM` is `Unsupported`: queries on
  the partition's own tables are not built.

The plan is `Plan::SystemScan(table)`, made with no read. The executor reads, and
returns a `ResultSet` of the columns' names and the rows in the order given above.
That order is this build's: a query with no `ORDER BY` will promise none.

### The record and the rows

The layer's own lookups of an index read the record of index names (section 4), not
these rows (assumption 22). A test pins that the two agree: over random schemas, the
names `index_names()` gives are the `name`s of `system.indexes`, and `index_table` of
each is its `table_name` (section 11).

## 9. Transactions

- **The caller's.** `execute` neither begins nor commits. `COMMIT` and `ROLLBACK` are
  refused. A tool that takes strings alone, opens a transaction at the first
  statement and ends it at `COMMIT` is a layer above this one (section 15).
- **A statement that fails changes nothing**, and the transaction can go on: the
  planner edits nothing, and each of the four `tables` calls checks before its first
  edit. The exception is `tables`' own: a failure inside the edits (a block store
  error part way) marks the transaction, and its `commit` is refused `Interrupted`.
- **A schema statement is seen by the statements after it** in the transaction, and
  by nobody else until the commit.
- **No handle is kept between calls.** The planner fetches each table at each
  `execute`, so `TableChanged` cannot come from the layer.
- **A rejected commit** is run again by the caller, from `begin`, every statement
  again. `tables::worth_another_attempt` says which rejections are worth it. A
  `Prepared` is used again as it is.

## 10. The source

- `Cargo.toml`: `[dependencies] sqlparse = { path = "sqlparse" }`.
- `src/lib.rs`: `pub mod sql;`.
- `src/sql.rs`: the module's documentation, `prepare`, `execute`, `Prepared`, and the
  exports.
- `src/sql/error.rs`: `Error`, `NameError`.
- `src/sql/params.rs`: `Params`.
- `src/sql/result.rs`: `ResultSet`.
- `src/sql/names.rs`: the matching rule, and the lookups of section 4.
- `src/sql/plan.rs`: `Plan`, and the planner's dispatch.
- `src/sql/plan/schema.rs`: planning the four schema statements.
- `src/sql/plan/query.rs`: the one form of query. A query planner grows from here.
- `src/sql/system.rs`: `SystemTable`, `Schemas`, and each system table's columns and
  rows.
- `src/sql/exec.rs`: the executor.
- `src/sql/tests.rs`, `src/sql/tests/`: section 11.
- `src/model/tables/`: section 7's record, in `tables.rs`, `catalog.rs`, `handle.rs`
  and `merge.rs`, with its tests in `tests/index_names.rs`; and section 6's mark, in
  `schema.rs`.

**The layer names `sqlparse`, `model::tables` and `magoi` (for `Error` and
`Connector`), and only what they make public** (assumption 2). Nothing below names
`sql`.

## 11. Tests

In `src/sql/tests/`, on the simulated cluster. `setup_tables` moves from
`src/model/tables/tests/support.rs` to `src/test_support.rs`, since two modules' tests
now use it. Each test of a statement asserts what `tables` then holds (`Tx::table`:
the columns, their types, nullability and collations, each index's columns,
`is_unique`, `is_primary` and `is_constraint`), after a commit and through a new
transaction. Error tests assert
the variant and the span.

- `pipeline`: the outline end to end; one `Prepared` run in two transactions and on
  two partitions; several statements in one transaction, with a Rust API call
  between; a transaction dropped leaves nothing; a parse error; values given to a
  statement with no parameters; every statement the layer does not run, each
  `Unsupported`; a failed statement leaves the transaction usable; `create_plan`
  gives the plan `execute` runs, edits nothing (the transaction commits as one with
  no change), returns `execute`'s error for every refusal of the planner, and gives
  a plan for a statement that `tables` then refuses.
- `names`: the rule over tables, columns, indexes and collations, quoted and not;
  exact before inexact; `Ambiguous` from names made through the Rust API; a new name
  that differs only in case; a qualifier that is not `system`, and `system` in each
  of the four schema statements.
- `system`: each table's columns and rows, in order, against tables made through
  the Rust API and through SQL (every type, nullability, collations, a primary key,
  a unique index beside a unique key on the same columns, told apart by
  `is_constraint`, both forms of slot); a column dropped and one added through the
  Rust API; a database with no tables (the four system tables and their columns,
  each row asserted, and no index); the columns `system.columns` lists for a system
  table against the columns its `ResultSet` has; the transaction's
  own creates and drops, before the commit and after; `SYSTEM.Tables` and
  `"system"."tables"`, and `"System".tables` refused; `system.nothing`; each refused
  form of the query; `SELECT * FROM t` for a table `t`; a user table called `tables`
  beside `system.tables`, both rows there and told apart by `schema`; and, over random schemas, `index_names()` and
  `index_table` against the rows of `system.indexes`.
- `create_table`: every row of section 6's table; invented names, their numbering
  and the 255-byte refusal; `IF NOT EXISTS`; what `tables` refuses coming through as
  `Error::Db`.
- `indexes`: `CREATE INDEX` and `DROP INDEX`, every row; a unique build the rows
  break; an index made and dropped in one transaction; a table and its index made in
  one transaction; `DROP INDEX` refused for a primary key's index and for a `UNIQUE`
  constraint's, with `IF EXISTS` too, and taken for a `CREATE UNIQUE INDEX`'s on the
  same columns.
- `concurrent`: section 7's table.

In `src/model/tables/tests/`, a topic `index_names`: the record after each of the
five calls that write it, on the head and merged off it (section 7); `IndexExists`
from `create_table`, `load_table` and `create_index`, each leaving the transaction
as it was; a name free again after `drop_index` and after `drop_table`, in the same
transaction and after a commit; `index_table` and `index_names` on a `Tx` and a
`View`; coverage (a commit that writes the record under each of `Create`, `Drop` and
`Alter`); a record that names a table without the index. The existing tests that
give one name to two tables of a partition are renamed.

And for the constraint mark, in the `schema` and `alter` topics there: `unique_key`
is unique and marked, `primary` is marked, `new(...).unique()` is not; the mark
through `create_table`, `load_table` and `create_index`, read back from a new
transaction; the stored bit, and a schema with the bit on an index that is not
unique refused by `decode`; `drop_index` of a marked index; an index that differs
from the base's only in the mark refused by the merge, as any changed index is.

Deliberate breaks, each made, seen to fail a test, and put back (touching the file
after, as a restored file can leave cargo on the broken build): the inexact match
taken before the exact one; a new index's name checked without the rule of case; a
primary
key's columns left nullable; the `IF NOT EXISTS` test left out; a refused part
(`CHECK`) let through; `is_unique` and `is_primary` swapped in `system.indexes`; a
`WHERE` on a system table let through; the system tables' own rows left out; a
primary key's index dropped by `DROP INDEX`; a `UNIQUE` of `CREATE TABLE` left
unmarked; and in `tables`, the mark not stored, the record not taken in the
merge, and a dropped table's names left in the record.

## 12. Documentation

- `docs/client/sql.md`, a new page of the client guide: the model, a quick start, a
  table of the calls, the statements and what each refuses, names, the system tables
  with their columns, transactions, what it does not do. Its snippets compiled and run on a `Magoi::local` system as
  the guide's rule says.
- `docs/client/introduction.md`: a pointer to the page, and its table of calls.
- `CLAUDE.md`: the third kind of work and the layering sentence (application → `sql`
  → `model`); the tech stack line (`db` uses `sqlparse`); the Architecture index; the
  client guide's list, its "Keeping it current" table (a row for `sql`, a system
  table's columns included) and "the five files"; this plan among the built ones.
- `.claude/rules/sql.md`, new, with `src/sql.rs`, `src/sql/**`, this plan and the
  guide's page as its paths. It has the steps for adding a statement and for adding
  a system table.
- `.claude/rules/sqlparse.md` and `docs/sqlparse.md`: where they say the SQL layer is
  not built or that `db` does not depend on `sqlparse`.
- `docs/client/tables.md` and `.claude/rules/tables.md`, for the mark
  (`Index::unique_key`, `is_constraint`, the flag in the schema's encoding) and for
  the record: the two reads and `IndexExists` in the tables of calls and errors, the rule in "Indexes"
  and in "Changing a schema", the key among the system keys, what the merge takes,
  and `catalog.rs` serving two records. `docs/client/introduction.md` section 7, if
  it lists what the merge refuses by name.
- `docs/remaining_work.md`: section 15's list.

The built plans are left as they are, `docs/sql-schema-plan.md` section 10 included,
which says `CREATE INDEX` and `DROP INDEX` have nothing behind them: the schema
change plan built both since.

## 13. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo
fmt`. No step makes a commit.

1. **The frame, and `DROP TABLE`.**
   - Code: the dependency; `sql.rs`, `error.rs`, `params.rs`, `result.rs`; `names.rs`
     with the rule and the table lookup; `plan.rs` with the public `Plan`,
     `create_plan`, and every statement `Unsupported` but `DROP TABLE`; `exec.rs`;
     `setup_tables` moved.
   - Tests: `pipeline`, and `names` for tables.
   - Done when: the checks pass, and the outline of section 3 runs as a test with
     `DROP TABLE IF EXISTS`.
2. **The record of index names and the constraint mark, in `tables`** (sections 7
   and 6). Nothing of `sql`.
   - Code: the mark in `schema.rs` (`Index`, `add_index`, `encode`, `decode`);
     `INDEX_NAMES` in `tables.rs`; `catalog.rs` given the key; the five calls
     of `handle.rs` that write the record, `IndexExists`, `index_table` and
     `index_names` on `Tx` and `View`; `Covered`; `take_schema_count` in `merge.rs`;
     the load tool's `tables` scenario renamed.
   - Tests: `index_names`; the mark's; the renames; the three breaks.
   - Done when: the checks pass for the whole workspace, every scenario of the load
     tool that makes a table runs (`cargo test` runs none of them), and the report
     lists every test and tool that was renamed.
3. **The system tables.**
   - Code: `system.rs`; `plan/query.rs` and `Plan::SystemScan`; the qualifier and the
     index lookups in `names.rs`.
   - Tests: `system`, with tables made through the Rust API (SQL makes none yet), and
     `names` for qualifiers and indexes; the two breaks.
   - Done when: the checks pass, and the first `ResultSet` with rows is asserted
     column by column.
4. **`CREATE TABLE`.**
   - Code: `plan/schema.rs`: columns, constraints, invented names.
   - Tests: `create_table`, `names` for columns and collations, the deliberate
     breaks, and the tables it makes read back through the system tables.
   - Done when: the checks pass.
5. **`CREATE INDEX` and `DROP INDEX`, and commits at the same time.**
   - Code: the two statements.
   - Tests: `indexes`, `concurrent`, the remaining breaks.
   - Done when: the checks pass, and every row of section 7's table is a test.
6. **The guide and the tidy-up.** Section 12, with the snippets run.
   - Done when: the checks pass and the report lists each snippet run.

## 14. What I checked

**Read:** `sqlparse/src/lib.rs`, `error.rs`, and the statement and constraint types of
`ast.rs`; `src/model/tables/handle.rs` from `Tx` to `tables` (the seven schema calls
and their documentation), the public items of `tables.rs` and `schema.rs`, `Index`,
`Table`'s calls and `Column::collation`; the `keywords!` list of
`sqlparse/src/lexer.rs` (no name of section 8, of a schema, a table or a column, is a
reserved word: `TABLE`, `INDEX`, `UNIQUE` and `PRIMARY` are, and none stands alone
there);
the module documentation of `merge.rs` with `take_catalog`, `take_schema_count` and the start of `replay_alter` (its first line is `take_schema_count`), and in `handle.rs` `alter`, `count_schema_change` and where the log gets its `Alter` entries;
`alter_merge.rs` to the end of its first test, and `a_build_loses_to_a_change_of_schema_anywhere`; `tables/tests/support.rs` to
`transact`; `.claude/rules/tables.md`, `sqlparse.md` and `model.md`;
`docs/sql-schema-plan.md` section 10, `docs/sql-dml-plan.md` section 9,
`docs/quoted-identifiers-plan.md` section 6, `docs/client/tables.md` sections 2 and 6.

For the record of index names I also read `catalog.rs` whole, `LogEntry` and `Covered`
in `handle.rs`, the merge's replay of the log down to `take_schema_count`, and
`Schema::add_index`. For the mark, `Schema::encode`: a stored index has one byte of
flags, with 1 for unique, 2 for primary and 4 for a prefix, so 8 is free. And
`Schema::follows_from`, which compares a kept index with the old one whole (`o ==
index`), so a changed mark is refused with no line added there.

**Run:** a search of the names given to `Index::new` and `Index::primary` under
`src/model/tables/tests/`, `src/bin/load/` and `docs/client/tables.md`, for a name
given more than once in a file, and a reading of the three `two_tables` helpers and
of the load tool's table list. Nothing was compiled.

**Not checked:**

- What a table is like after its primary key's index is dropped through the Rust
  API (`Schema::without_index` removes any index). The layer refuses the statement.
- What `Tx::table` costs at each call, and so what the index lookup costs on a
  database of many tables.
- That a `COLLATE` on a column that is not TEXT is refused by `tables` as
  `BadDefinition` (the rules file says collations are TEXT only). The layer refuses
  it first.
- A table dropped and made again under one name in one transaction.
- How many tests give one index name to two tables of one partition, beyond the
  three helpers and the load tool's scenario. The search counts a name in a file,
  not in a partition.
- That nothing else reads or writes the system keys in a way the new one disturbs. I
  read where `Covered` and the merge name them, not every use.
- That every index of a `Table` read from a tree has `has_prefix()` `Some`, and every
  TEXT column a collation. The documentation of `Index::has_prefix` and
  `Column::collation` says so; `system.indexes` and `system.columns` rest on it.
- That moving `setup_tables` to `test_support.rs` names nothing that file should not.

## 15. Later

Not part of this plan:

- **Queries and the data statements**, and with them: a real planner, expressions,
  the binding of parameters, result columns with types, and whether a result is held
  in memory or read as the caller asks.
- **`ALTER TABLE`** (`ADD COLUMN` needs a meaning for `DEFAULT`; the renames have no
  call in `tables`), views, and `CHECK`, `DEFAULT` and foreign keys, each of which
  needs something in `tables` first.
- **Running on a `tables::View`**, for a read that needs no transaction. `Tx` and
  `View` share no trait for `table` and `tables`.
- **A session**: an object that takes strings, begins a transaction at the first
  statement, runs `COMMIT` and `ROLLBACK`, and has a policy for a rejected commit. A
  command line tool would sit on it.
- **Dropping a constraint, and a column under one** (the user, 23 November 2026:
  later work). The dialect has no `ALTER TABLE ... DROP CONSTRAINT`. And `DROP
  COLUMN` of a column a constraint's index names has no way through: `tables` refuses
  the column while an index names it (`ColumnInUse`), and the layer refuses to drop
  the index. The two ways out are to refuse the statement, or to have it drop the
  constraint's index and then the column in one transaction, with the Rust calls
  there are.
- **Constraints as a list of their own in the schema**, when `CHECK` or foreign keys
  are designed. The mark can become an entry of it.
- **`EXPLAIN`**: a text form of a `Plan`, and the statement. And a call that runs a
  plan made by `create_plan`.
- **Plans kept across calls**, good while the schema count stands.
- **What a read of a system table costs**: every table's schema record, at each
  read. The layer could keep what it read for the life of a transaction.
- **More of the system tables.**
  - Any query on one beyond `SELECT *`, which comes with queries.
  - A filter taken into the read, so that `WHERE table_name = 't'` reads one schema,
    and rows read as the caller asks instead of made whole.
  - More tables: the collations, the partition's head and schema count.
  - *Stored* system tables, which you set aside for computed ones: ordinary tables of
    the partition with a unique index on an index's name, written by the layer or by
    `tables`. They would hold the schema twice, and the record of index names
    already gives what they would for an index's name.
- **Syntax for an index's slots** (`with_prefix`, `without_prefix`).
- **A scenario in the load tool.**

## Assumptions

You answered all twenty-three on 23 November 2026. Twenty are **confirmed** as
written. Three you changed, and each is marked **(decided)** with what you chose: 6,
12 and 17. Four choices that came with writing those changes in are
[after the list](#the-choices-that-followed), answered too.

1. **The layer is a module of `db`** (`db::sql`), not a crate of its own, as
   `.claude/rules/sqlparse.md` foresaw. *Other choice:* a third workspace member
   depending on `db` and `sqlparse`, which keeps `db` free of dependencies and makes
   assumption 2 hold by construction, but cannot use the simulated cluster of
   `test_support` in its tests.
2. **The layer uses only the public API of `tables`**, so it could move to a crate
   later. `tables` gains the record of index names (section 7), the constraint mark
   (section 6), and nothing else.
3. **A new name is refused if it equals a stored one without regard to ASCII case,
   quoted or not** (section 4). *Other choice:* refuse only what the name as written
   would find, so that `"users"` can be made beside `Users`; then `(a INTEGER, "A"
   TEXT)` is accepted and `("A" INTEGER, a TEXT)` refused.
4. **Lookups follow the recommendation of the quoted identifiers plan** (quoted
   exact; unquoted without regard to ASCII case, the exact spelling first, several
   inexact ambiguous). You confirmed it there as a recommendation to a layer not
   planned; this plan builds it.
5. **`Prepared` does not hand out the AST.** *Other choice:* a `statement()` call and
   `sqlparse::ast` exported from `sql`, for a tool that wants to look at what it
   prepared.
6. **A plan is made by a public call of its own, `sql::create_plan(tx, prepared,
   params)`, for an `EXPLAIN` later (decided).** I had `Plan` and the planner private
   to the crate. Section 3.
7. **Values given to a statement with no parameters are refused.** For later, not
   built: `?` takes the number after the largest so far, as in SQLite; a parameter
   with no value is an error, not NULL; a value with no parameter is an error.
8. **A `ResultSet` is owned and its fields are private.** For a schema statement it
   is empty, and `IF NOT EXISTS` that did nothing gives the same as one that did.
9. **Unsupported parts are refused, never ignored**: `CHECK`, `DEFAULT`, foreign
   keys, an index's `WHERE`, `DESC`, a key column's `COLLATE` that is not the
   column's.
10. **A `CONSTRAINT name` on `NOT NULL` or `COLLATE` is accepted and the name
    dropped.** *Other choice:* refuse it.
11. **Invented names are `<table>_pkey` and `<table>_<columns>_key`, numbered on a
    clash** (section 6). *Other choices:* refuse a key with no name; or refuse a
    clash instead of numbering.
12. **The layer refuses `DROP INDEX` of a primary key's index (decided)**, and of a
    `UNIQUE` constraint's (choice 3 below). I had it dropped, as `tables` lets it.
    Section 6.
13. **`IF NOT EXISTS` on `CREATE INDEX` looks at the name alone**, on any table, as
    SQLite does.
14. **Every refusal the layer can make with a span, it makes itself**, before
    `tables` is called; what it cannot (lengths, counts) comes back as `Error::Db`.
15. **Four system tables, with the columns of section 8**: `tables`, `columns`,
    `indexes`, `index_columns`. You asked for the table and index schema; a column
    and an index's column are each a row, so that a later query can join and filter
    them. *Other choice:* two tables, `tables` and `indexes`, each with its columns
    as one TEXT value, which no query could then take apart.
16. **The schema is called `system`.** *Other choices:* `sys`; `information_schema`,
    with the standard's table and column names.
17. **The system tables list themselves (decided)**, with a column that says which
    schema a table is in. I had `system.tables` hold the partition's tables only.
    Section 8.
18. **A qualifier that is not `system` is `NoSchema`, and `system` on a schema
    statement is `Invalid`** (sections 4 and 6).
19. **"Exactly that form" refuses an alias, `DISTINCT`, an `ORDER BY` and a `LIMIT`
    too**, though each could be run without a query planner. *Other choice:* accept
    an alias, which changes nothing in the result.
20. **The index names have a record of their own**, at the next system key, and are
    not entries of the catalog record, as I first put it to you. The catalog's rule
    in the merge stays as it is (taken by a create or a drop, never by an alter),
    and table names and index names stay two sets, so a table and an index can share
    a name. *Other choice:* one record, each entry marked a table or an index.
21. **The new public names in `tables`** are `Error::IndexExists`, `index_table` and
    `index_names`.
22. **The layer's lookups of an index read the record, not `system.indexes`**: one
    search, where the rows cost every schema. *Other choice:* read the rows, so that
    the check is one on a system table, as you first described it.
23. **The merge takes the record without checking it against the schemas**, as it
    takes the catalog. *Other choice:* the merge checks each name of an `Alter` or a
    `Create` against the schema it takes, which is more reads on the primary.

### The choices that followed

Each came with writing your three changes in. You confirmed 1, 2 and 4 (23 November
2026), and changed 3. None is open.

1. **`create_plan` takes the transaction shared** (`&tables::Tx`), since planning
   edits nothing; `&mut tx`, as you wrote it, is accepted there. *Other choice:*
   require `&mut`, to leave room for a planner that writes.
2. **`Plan` is opaque**: a `Debug` form, no public variants, and no call that runs a
   plan made by `create_plan`. `execute` always plans for itself. *Other choices:*
   public variants a tool could match on, which fixes their shape now; a
   `sql::execute_plan(tx, plan, params)`, which has to say what a plan from another
   transaction, or from before a change of schema, does.
3. **An index carries a mark that says whether a constraint made it, and `DROP
   INDEX` is refused for a marked one (decided).** I had only a primary key's index
   refused, since `tables` kept no mark. Of the three ways (the mark; constraints
   as a list of their own in the schema; a rule on names or a table kept by the
   layer alone) you chose the mark. What it leaves with no statement that drops it,
   a constraint and a column under one, you set aside for later work (section 15).
   Section 6. Mine in writing it in, to change if you wish:
   - the names `Index::unique_key` and `is_constraint`, and the column
     `is_constraint` of `system.indexes`;
   - a primary key counts as a constraint, so one test covers both;
   - `tables` itself enforces nothing by the mark: its `drop_index` still drops a
     marked index, as it drops a primary key's.
4. **The `schema` column is on all four tables, TEXT NOT NULL, and holds the empty
   string for a table of the partition** (section 8). *Other choices:* NULL there,
   which a join cannot compare; a name for the partition's own schema, which would
   then also have to be accepted as a qualifier; a BOOLEAN `is_system` in its place.

## Implementation notes

### Step 1: the frame, and `DROP TABLE` (23 November 2026)

Built: the dependency on `sqlparse` (`Cargo.toml`); `src/sql.rs` (`prepare`,
`create_plan`, `execute`, `Prepared`, the exports, `ParseError` and `Span` among them);
`error.rs` (`Error`, `NameError`); `params.rs` (`Params`: `new`, `positional`, `named`,
`len`, `is_empty`); `result.rs` (`ResultSet`); `names.rs` (the rule, `find`; a schema
statement's qualifier, `unqualified`; the table lookup, `table`); `plan.rs` (the public
opaque `Plan`, whose `Debug` form is its node's, the private `Node`, and the dispatch,
every statement `Unsupported` but `DROP TABLE`); `plan/schema.rs` (`DROP TABLE`);
`exec.rs`. `setup_tables` moved to `src/test_support.rs`; the table model's
`tests/support.rs` re-exports it, so no test file of `tables` changed.

Tests: `sql::tests::pipeline` (section 3's outline with `DROP TABLE IF EXISTS`, one
`Prepared` in two transactions and on two partitions, statements and Rust calls in one
transaction, a transaction dropped, a parse error, values given to a statement with no
parameters, every statement the layer does not run, a refusal leaving the transaction
usable, `create_plan`) and `sql::tests::names` (tables: quoted, unquoted, only ASCII
folded, the exact spelling first, `Ambiguous`, qualifiers on `DROP TABLE`, and a user
table called `tables` or `system`). 654 tests of the library pass, with clippy and
`cargo fmt --check`.

Choices the plan left open, each pinned by a test:

- **`Unsupported` before `Parameters`.** The parameters are checked after the planner,
  so a statement the layer does not run is `Unsupported` with values given or not.
  Since every plan of this build holds no expression, `expected` is always 0.
- **`what` is a `&'static str`** in `Unsupported` and `Invalid`, and `Invalid` always
  has a span (every case of section 3's table has one). A statement the layer does
  not run is named by its words (`INSERT`, `ALTER TABLE`); `COMMIT` and `ROLLBACK` say
  the transaction is the caller's.
- **A qualifier `system` on a schema statement** is `Invalid` with the message "the
  tables of the schema `system` cannot be changed" and the qualifier's span, for
  `IF EXISTS` too; `"System"` quoted is `NoSchema`.
- **`create_plan` with `&mut tx`** compiles, as section 3 says; clippy refuses the
  literal `&mut tx` as an argument (`unnecessary_mut_passed`), so the test passes a
  `&mut Tx` it holds.
- **`Params::named`** replaces the value a name had.

Not yet: "a plan for a statement that `tables` then refuses" (section 11's `pipeline`)
needs `CREATE TABLE`, and comes with step 4.

### Step 2: the record of index names and the constraint mark (23 November 2026)

Built, in `tables` alone:

- **The mark** (`schema.rs`): `Index::unique_key`, `is_constraint`; `Index::primary`
  sets the mark, and `add_index` sets it for a primary key as it sets `unique`. The
  stored flag is 8; `decode` refuses it on an index that is not unique, a primary key
  without it, and any flag past it.
- **The record** (`INDEX_NAMES`, `u128::MAX - 5`, in `tables.rs`). `catalog.rs` serves
  both records through `Names` (`TABLES` at `CATALOG`, `INDEXES` at `INDEX_NAMES`);
  `catalog::create` adds a new table's index names; `check_index_names` refuses a name
  the record has; `remove_index_name` refuses, as `Malformed`, a name missing or under
  another table; `index_table` refuses, as `Malformed`, a name whose table lacks the
  index or whose table is gone.
- **The calls** (`handle.rs`): `create_table`, `load_table` and `create_index` refuse a
  name the record has before any edit (`load_table` before it reads a row;
  `create_index` before it checks the definition, so a name the same table has is now
  `IndexExists` and not `BadDefinition`); each writes its names inside its `steps`.
  `drop_table` reads the table's schema before its edits and removes its names;
  `drop_index` removes its name. `Tx::index_table`, `Tx::index_names`, and the same on
  `View`. `Covered` covers `INDEX_NAMES` under `Create`, `Drop` and `Alter`.
- **The merge** (`merge.rs`): `take_schema_count` takes `INDEX_NAMES` with the count.
- **`tables::Error::IndexExists`.**

Renamed, since one partition's two tables can no longer share an index's name:

- `src/model/tables/tests/`: the `two_tables` helpers of `replay.rs` (`u`'s index is
  `u_k`; the helper `by_k` reads a table's own index), `rows_merge.rs` (`u`'s are
  `u_k` and `u_name`, `indexes(prefix)`) and `alter_merge.rs` (`u_by_k`); in
  `replay.rs`, table `v`'s index, `v_k`; `faults.rs` (each table's indexes named after
  it: `a_k`, `b_extra` and so on); `catch_up.rs` (`the_limits_bound_the_whole_merge`
  builds `c` on `u`); `alter.rs` (`a_built_index_is_what_inserts_build` builds each
  index under `built_` and its name) and `indexes.rs` (`a_loaded_table_is_what_inserts_build`
  gives `inserted` the same indexes under `inserted_` names). The two byte-for-byte
  tests compare records by index id, which the names do not change. A test-only
  `Index::renamed` makes the renamed copies.
- `alter.rs`'s `what_each_call_refuses_changes_nothing` expects `IndexExists` for
  `create_index` of a name the table has.
- The load tool's `tables` scenario: each table's one index is `ix_` and the table's
  name (`index_of`), at its definition and where it is read. `index-build`,
  `catch-up-reads` and `tables-writers` make one table each, and needed nothing.

Tests: a new topic `index_names` (the record after each of the five calls on the head,
and merged off it after a row commit on another table; `IndexExists` from each of the
three calls, with `load_table` refused before its rows are read and the transaction
committing as one with no change; byte-for-byte names; a name free again after
`drop_index` and `drop_table`, in one transaction and after a commit; the reads on a
`Tx` and a `View`; coverage, by `Covered::of` for each entry and by commits that
write the record under `Create`, `Drop` and `Alter` alone; a record naming a table
without the index, and a table that is gone; two builds of one name on two tables
from one head, the second a serialization failure of the catalog and `IndexExists`
run again). `schema::the_constraint_mark` (the three constructors, the stored flags,
the refusals of `decode`); `alter::the_constraint_mark_is_kept_and_enforces_nothing`
(the mark through `create_table`, `load_table` and `create_index` read back from a new
transaction, a marked unique key refusing a duplicate, `drop_index` of a primary key's
and a unique key's index); `alter_merge::an_index_changed_only_in_its_mark_is_a_violation`.

Deliberate breaks, each restored from a copy and touched:

| Break | Failed |
| --- | --- |
| The mark not stored | 6 tests: `schema::the_constraint_mark`, `alter::the_constraint_mark_is_kept_and_enforces_nothing`, `alter_merge::an_index_changed_only_in_its_mark_is_a_violation`, `index_names::the_reads_on_a_transaction_and_a_view`, and two of `indexes` (a primary key no longer reads) |
| The record not taken in the merge | 6: `index_names::the_record_merges_off_the_head`, four of `catch_up`, `faults` |
| A dropped table's names left in the record | 4 of `index_names` |

Checks: 665 tests of the library pass, with the workspace's other tests, clippy and
`cargo fmt --check`. The load tool's four scenarios that make a table ran to the end
in release, syncing off, at 2,000 rows (`--rows 2000 --ops 50 --seconds 2`): `tables`
(every table's index read by its new name), `tables-writers`, `catch-up-reads` and
`index-build`.

### Step 3: the system tables (23 November 2026)

Built: `src/sql/system.rs` (`SystemTable`, its `ALL` in the byte order of the names,
`name`, `columns`, `reads_schemas`, `rows`; `Schemas`; `type_name`);
`src/sql/plan/query.rs` (the one form of query, `Node::SystemScan`); in `names.rs`,
`system_table` (the qualifier and the name, by the rule) and `schemas` (every table's
name, and only for the three tables that need them, every table's handle); the
executor's read. A read of `system.tables` reads the catalog alone.

Tests: `sql::tests::system` (a database with no tables, each row of the four asserted;
each system table's listed columns against its result's; the rows of tables made
through the Rust API, column by column: every type, a `nocase` column, a primary key,
a unique key beside a unique index on the same column, told apart by
`is_constraint`, indexes of both forms of slot, a key of two columns; a column dropped
and one added; the transaction's own create and drop, before and after the commit, and
another transaction's view; `SYSTEM.Tables`, `"system"."tables"`, `"System".tables`,
`main.tables`, `system.nothing`, `system."Tables"`; seventeen refused forms with their
spans; a user table called `tables`, and one called `system`; and over twelve rounds of
random schemas, the record of index names against `system.indexes`).

Choices the plan left open:

- **The order of the refusals of a query** is the order the parts are written:
  `DISTINCT`, the column list, a second table, a join, the table (an alias, a
  subquery, no qualifier, then the qualifier and the name), `WHERE`, `GROUP BY`,
  `HAVING`, `UNION`, `ORDER BY`, `LIMIT`. So `SELECT * FROM system.nothing WHERE ...` is
  `NoTable`.
- **Spans**: a column list's is its first item that is not `*`; a second table's and a
  join's, the table's name (a subquery's alias); `ORDER BY`'s and `GROUP BY`'s, the
  first item; `LIMIT`'s, the count. `DISTINCT` and `UNION` have none in the tree.
- **The messages**: "a query on a table of the partition", "a subquery in FROM", "a
  second table in FROM", "a join", "an alias", "a column list", and the clause's words.

Deferred to step 5: the index lookups of `names.rs` (section 4), which only `DROP INDEX`
uses; written now they would be dead code until then.

Deliberate breaks:

| Break | Failed |
| --- | --- |
| `is_unique` and `is_primary` swapped in `system.indexes` | `system::the_rows_of_tables_made_through_the_rust_api` |
| A `WHERE` on a system table let through | `system::every_other_form_of_query_is_refused` |
| The system tables' own rows left out | 4 of `system` |
| The inexact match taken before the exact one (in `find`, with the exact search of the catalog skipped, which alone would hide it) | `names::the_exact_spelling_is_taken_before_another`, `names::names_that_differ_only_in_case_are_ambiguous_unless_one_is_spelled_as_written` |

Checks: 674 tests of the library pass, with the workspace's other tests, clippy and
`cargo fmt --check`. Outside its tests, the layer names `crate::magoi` (`Connector`,
`Error`) and `crate::model::tables` alone.

### Step 4: `CREATE TABLE` (23 November 2026)

Built: `create_table` in `src/sql/plan/schema.rs` (the columns and their constraints,
the keys of the columns and of the table, a primary key's columns made not nullable,
the name, then the keys' names), `Node::CreateTable` and its arm in the executor; in
`names.rs`, `taken` (the rule for a new name), `table_taken`, `index_names` and
`collation`.

Tests: `sql::tests::create_table` (every type, `NOT NULL`, `COLLATE` by the rule, a
`CONSTRAINT` name on `NOT NULL` and `COLLATE` accepted and not kept; what a `COLLATE`
refuses; keys on a column and on the table, with their columns not nullable and the
default form of slots; a second primary key three ways; `CONSTRAINT` names, refused
for a name the database or the statement has without regard to case, and a table and
an index of one name; invented names numbered past names of another table, in another
case and of the statement, and the stored spellings in them; the 255-byte refusal,
numbering included; a key column's `COLLATE` and `DESC`; `CHECK`, `DEFAULT`,
`REFERENCES` and `FOREIGN KEY`, with `IF NOT EXISTS` on a table there too; columns
named twice, key columns missing or named twice, found by the rule; collations made
ambiguous through the Rust API; `IF NOT EXISTS` against `Users` written five ways,
the plan `Nothing`; what `tables` refuses, as `Error::Db`, leaving the transaction to
commit; a plan for a statement `tables` then refuses; the tables made, read through
`system.columns` and `system.indexes`). `pipeline`'s test of `create_plan` gains five
refusals of `CREATE TABLE` and two of a query.

Choices the plan left open, each pinned by a test:

- **The statement is checked whole before its name.** So `IF NOT EXISTS` gives
  `Nothing` exactly where the statement without it gives `TableExists`, and a refused
  part (`DEFAULT`) is refused with `IF NOT EXISTS` on a table that is there. A
  `CONSTRAINT` name the database has is still `IndexExists` with `IF NOT EXISTS`: the
  clause is about the table.
- **Names given with `CONSTRAINT` are reserved before any is invented**, so an invented
  name is numbered past them wherever they stand in the statement. Two keys given one
  name are `IndexExists`, at the second.
- **More refusals with a span**, made by the layer and not left to `tables`: a key
  that names a column twice (`Invalid`, "a key or an index that names a column twice",
  at the second), and `DESC`, whose span is its column's name (the tree has none for
  the word).
- **The messages of `Invalid`**: "a COLLATE on a column that is not TEXT", "a second
  COLLATE on a column", "a second primary key" (each at the constraint), and "an
  invented index name over 255 bytes: name the key with CONSTRAINT".
- A key column's `COLLATE` that names no collation is `NoCollation`; one that names
  another than the column's is `Unsupported` ("a COLLATE other than the column's").

Deliberate breaks:

| Break | Failed |
| --- | --- |
| A primary key's columns left nullable | 7 of `create_table` (`tables` refuses each as `BadDefinition`) |
| The `IF NOT EXISTS` test left out | `create_table::if_not_exists` |
| A refused part (`CHECK`) let through | `create_table::what_the_layer_does_not_run_is_refused` |
| A `UNIQUE` of `CREATE TABLE` left unmarked | 5 of `create_table` |
| A new index's name checked without the rule of case (`CONSTRAINT T_ID` beside `t_id`) | `create_table::constraint_names`, `create_table::invented_names_are_numbered_past_a_name_taken` |

Checks: 689 tests of the library pass, with the workspace's other tests, clippy and
`cargo fmt --check`.

### Step 5: `CREATE INDEX`, `DROP INDEX`, and commits at the same time (23 November 2026)

Built: `create_index` and `drop_index` in `src/sql/plan/schema.rs`, `Node::CreateIndex`
and `Node::DropIndex` with their arms in the executor, and the index lookup of
section 4 in `names.rs` (`index`: one search of the record, then its table's schema;
for an unquoted name not found, every index's name and the match). `CREATE INDEX`'s
columns go through the same check as a key's (`key_columns`, `check_indexed_column`).

Tests: `sql::tests::indexes` (an index of each form asked for, read back with its
form of slots, and its rows in its order; every refusal of `CREATE INDEX` with its
span, qualifiers on the index's name and on the table's, `IF NOT EXISTS` against a
name written three ways, the statement checked before the name; a unique build the
rows break and `BuildWithRows`, as `Error::Db`, the transaction going on; an index made
and dropped in one transaction; a table, its rows and two indexes made in one;
`DROP INDEX` by the rule, `Ambiguous` from names made through the Rust API, the plan
`DropIndex` with the stored name; `DROP INDEX` refused for a primary key's index and a
`UNIQUE` constraint's, with `IF EXISTS` too, and for an `Index::unique_key` made
through the Rust API, and taken for a `CREATE UNIQUE INDEX`'s on the same column, the
Rust API dropping the rest) and `sql::tests::concurrent` (section 7's seven rows, each
a test: B's commit read with `Rejection::of` and `worth_another_attempt`, and B's
statement run again on the new head). `pipeline`'s test of `create_plan` gains four
refusals of the index statements.

Choices the plan left open, each pinned by a test:

- **`CREATE INDEX` checks its table and columns, then `WHERE`, then its name**, so `IF
  NOT EXISTS` gives `Nothing` exactly where the statement without it gives
  `IndexExists`, and `CREATE INDEX IF NOT EXISTS i ON t (missing)` is `NoColumn` with
  `i` there.
- **The message of the refused `DROP INDEX`**: "the index of a PRIMARY KEY or UNIQUE
  constraint is dropped only with its table", at the name.

Deliberate break:

| Break | Failed |
| --- | --- |
| A primary key's index dropped by `DROP INDEX` | `indexes::drop_index_refuses_a_constraints_index_and_takes_a_unique_indexs` |

Checks: 703 tests of the library pass, with the workspace's other tests, clippy and
`cargo fmt --check`. Every row of section 7's table is a test.

### Step 6: the guide and the tidy-up (23 November 2026)

Written:

- `docs/client/sql.md`, a new page of the client guide: the model, a quick start, the
  calls and `sql::Error`, the four statements and what each refuses, names, the four
  system tables with their columns, transactions with section 7's two-client table,
  what it does not do, and the rules a client keeps.
- `docs/client/introduction.md`: the page in the list of files and in the sentence on
  snippets run, a subsection "SQL: `db::sql`" in section 4 with the four calls, and
  section 8's "query language" bullet. Section 7 names no refusal of the merge that
  changed, and is as it was.
- `docs/client/tables.md`: `IndexExists` among the errors; `index_table` and
  `index_names` on `Tx` and `View`; `IndexExists` from `create_table` and
  `create_index`; `Index::unique_key`, and `Index::primary` marked; in section 5, the
  rule of index names and the constraint mark; in section 6's two-client table, two
  builds of one name on two tables (run by `index_names::two_builds_of_one_name_on_two_tables_conflict`);
  the opening and section 10 point at `sql.md`. No snippet was added there.
- `.claude/rules/sql.md`, new, with the steps for adding a statement and a system
  table; `.claude/rules/tables.md` (the key `INDEX_NAMES`, `IndexExists`, the mark and
  its flag, `catalog.rs` serving two records, the calls and `Covered`, what the merge
  takes, the `index_names` topic and the renames, the load tool's index names);
  `.claude/rules/sqlparse.md` and `docs/sqlparse.md` (the layer is built and `db`
  depends on the parser; an index's name unique in the partition);
  `.claude/rules/load-tool.md` (the `tables` scenario's index names).
- `CLAUDE.md`: the third kind of work, the tech stack line, the Architecture index,
  the layering sentence (application → `sql` → `model`), the client guide's list, a row
  for `sql` in "Keeping it current" and "the six files", and this plan among the built
  ones.
- `docs/remaining_work.md`: the item of this plan gone from section 1, and section
  15's list in section 5.
- `src/sql.rs`'s example is section 3's outline.

Snippets run: the two of `docs/client/sql.md` (the quick start, and the `NoTable`
error), pasted as written into `examples/sql_guide.rs`, run with
`cargo run --example sql_guide -- <a scratch directory>` on a `Magoi::local` system, and
deleted with their data. The rows of the two-client table are `sql::tests::concurrent`.
`src/sql.rs`'s example is compiled by the doc tests.

Checks: 703 tests of the library pass (704 after the review below), with the
workspace's other tests (the doc tests included), clippy and `cargo fmt --check`.
Nothing is committed.

**After a review of the whole build.** Three gaps closed: `create_table` gained
`a_qualifier_on_the_name_is_refused` (section 11's `names` asks for `system` in each
of the four schema statements, and `CREATE TABLE` had none), and `constraint_names`
pins the one choice of step 4 no test held (a `CONSTRAINT` name the database has is
`IndexExists` under `IF NOT EXISTS` on a new table); `docs/client/sql.md` no longer
says a refused query has no span. `.claude/rules/block-services.md` lists
`setup_tables` in `test_support.rs`.

### The table scenarios on the second machine (23 November 2026)

At the user's request, after the build: the load tool's four scenarios that make a
table, run with their defaults on the second machine (syncing on) from this working
tree, by `~/db_work/sql-layer-tables.sh`, into `~/db_work/results/sql-layer-*.txt`
there. All four ran to the end (`exit 0`); `tables` read every table's index by its
new name. Compared with the runs recorded before the record of index names
(`tables-fair.txt`, `tables-writers.txt`, `catch-up-reads.txt`, `index-build.txt`):

| Scenario | Before | Now |
| --- | --- | --- |
| `tables`, 189 medians at 10k, 100k and 1M rows | | new over old: median 1.02, geometric mean 0.98; single rows moved from 0.2 to 4.5 times, both ways, as runs on this disk did before |
| `tables`, loading a table at 1M rows (the call / with its commit) | `plain` 1.30 / 3.55 s, `three` 5.56 / 7.74 s | 1.47 / 3.77 s, 5.95 / 8.12 s |
| `tables-writers`, commits a second, 1 / 4 / 8 writers | 71.0 / 44.5 / about 45 | 70.5 / 44.7 / 46.1 |
| `index-build` at 1M rows, `k` / `t`: alone, its commit beside a writer | 1.92 s, 2.50 s / 2.86 s, 1.02 s | 1.90 s, 2.47 s / 2.81 s, 1.00 s |
| `catch-up-reads`: 10,000 entries committed; a log of the last 1,000 / 10,000; a search of `k` / `t` | 1,542 s; 787 / 907 µs; 2.72 / 71.4 ms | 1,538 s; 889 / 728 µs; 1.54 / 30.1 ms |

Loading was 5 to 15% slower at 100k and 1M rows, `plain` included, which has no
index and so writes no index name: the machine's state, not the change (the disk
probe before `tables` was 926 kB/s, and 2.4 to 3.1 MB/s around the others). Nothing
else moved beyond the spread this disk shows between runs.

**After a second review** (a reviewer of its own, 23 November 2026), which found no bug
and no departure from a decided point, three small things fixed:

- A refused query has no span for a part the tree gives none, and step 3's note named
  only `DISTINCT` and `UNION`: a column list of `*` alone (`SELECT *, *`) has none
  either. `Error::Unsupported`'s rustdoc, `docs/client/sql.md` and
  `.claude/rules/sql.md` now say so, and `every_other_form_of_query_is_refused` has the
  case.
- `docs/client/tables.md`'s row for `load_table` names `IndexExists`, before a row is
  read, and `Duplicate`.
- A bad entry of either record of names reads "an entry of a record of names that does
  not read"; the error's key says which record.

The reviewer's fourth point is the plan's own choice and is left: `Alter` covers
`INDEX_NAMES` for every change of a table's schema, so the commit's coverage check
cannot catch an `add_column` or `drop_column` that wrote the record by mistake.
