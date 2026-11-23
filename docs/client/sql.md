# Client guide: SQL

`db::sql` runs SQL on a transaction of a `tables` partition ([`tables.md`](tables.md)).
It is the first piece of a SQL layer: it runs four schema statements, `CREATE TABLE`,
`DROP TABLE`, `CREATE INDEX` and `DROP INDEX`, and one form of query,
`SELECT * FROM system.<name>`, which reads the schema as rows. Every other statement
parses and is refused. Rows are still read and written through the calls of
`tables.md`, in the same transaction if you wish.

The rustdoc in `src/sql.rs` and `src/sql/` is the reference for each call.
`docs/sql-layer-plan.md` is the design. The dialect the parser takes is in
`docs/sqlparse.md`.

Every snippet here was compiled and run as written on a local system on 23 November
2026. The rows of the two-client table in section 7 are run by the tests in
`src/sql/tests/concurrent.rs`, on a simulated cluster.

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
  and each `tables` call checks what is its own before it edits.
- **A schema statement is one call on `tables`**: `create_table`, `drop_table`,
  `create_index`, `drop_index`. Their costs, their limits and their conflicts are
  those of `tables.md`, sections 6 and 9.
- **The system tables** of the schema `system` show the transaction's schemas as
  rows (section 6). Nothing is stored for them, and none can be written.

## 2. Quick start

```rust
use db::magoi::{LocalConfig, Magoi, TreeCaps};
use db::model::{self, tables};
use db::model::tables::Value;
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
let users = tx.table("users")?.expect("made above");
tx.insert(&users, &[Value::Integer(1), Value::text("Ann")])?; // The Rust API, in the same transaction.
tx.commit()?;

let mut tx = db.begin()?;
let indexes = sql::execute(&mut tx, &sql::prepare("SELECT * FROM system.indexes")?, &params)?;
assert_eq!(indexes.columns()[1], "name");
assert_eq!(indexes.rows()[0][1], Value::text("users_pkey"));
assert_eq!(indexes.rows()[1][1], Value::text("users_name_key"));
# Ok::<_, Box<dyn std::error::Error>>(())
```

## 3. The calls

| Call | What it does |
| --- | --- |
| `sql::prepare(text)` | Parses one statement, optionally ended by `;`, and returns a `Prepared`. `Error::Parse` if it does not parse; nothing else. |
| `Prepared::sql()` | The text it was prepared from. A `Prepared` is `Clone` and holds no reference to a database. |
| `Params::new()`, `Params::positional(values)`, `.named(name, value)` | The values of a statement's parameters: positional ones for `?` and `?N`, named ones by their whole name (`":a"`). No statement the layer runs yet can hold a parameter, so values given are refused (`Error::Parameters`). |
| `sql::execute(&mut tx, &prepared, &params)` | Plans the statement against `tx` and runs it there. Returns a `ResultSet`. |
| `sql::create_plan(&tx, &prepared, &params)` | The `Plan` that `execute` would run, made and not run: every refusal of the planner, and nothing edited. A plan has a `Debug` form and no other call yet. |
| `ResultSet` | `columns()` (the names), `rows()` (each a `Vec<Value>`), `len()`, `is_empty()`, `rows_changed()`. Owned: commit with it in hand. A schema statement gives no columns, no rows and 0, whether or not it did anything. |

`execute` and `create_plan` are generic over the connector, as `tables::Tx` is.

**`sql::Error`:**

| Variant | When |
| --- | --- |
| `Parse(ParseError)` | The text does not parse. From `prepare` only. |
| `Unsupported { what, span }` | The statement parses and the layer does not run it, or a part of it. `span` is the part's, `None` for a whole statement and for a part with no span of its own (`DISTINCT`, `UNION`, `SELECT *, *`). |
| `Name { kind, name, span }` | A name that cannot be used, as written, with its span. `kind` is a `NameError`: `NoTable`, `TableExists`, `NoIndex`, `IndexExists`, `NoColumn`, `DuplicateColumn`, `NoCollation`, `NoSchema`, `Ambiguous`. |
| `Invalid { what, span }` | A statement that contradicts itself, or asks for what the layer refuses: a second primary key, a `COLLATE` on a column that is not TEXT or given twice, a key naming a column twice, an invented index name over 255 bytes, a change to the schema `system`, `DROP INDEX` of a constraint's index. |
| `Parameters { expected, given }` | Values given for parameters the statement does not have. |
| `Db(magoi::Error)` | What `tables` or the layers below returned: a name over 255 bytes, too many columns, a unique key the rows break, `BuildWithRows`, a block that could not be read. `tables::Error::of(&err)` finds the model's own. |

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
```

## 4. The statements

What is not listed is refused, `Unsupported`, with its span.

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

**Every other statement** is `Unsupported` with no span: `INSERT`, `UPDATE`, `DELETE`,
`ALTER TABLE`, `CREATE VIEW`, `DROP VIEW`, `COMMIT` and `ROLLBACK`. A query of another
form than section 6's is `Unsupported` too, with the span of the first part it does not
take (a `WHERE`, a column list, a table of the partition), where the part has one.

Each statement is checked whole before its name is: `IF NOT EXISTS` does nothing
exactly where the statement without it would be refused `TableExists` or
`IndexExists`, and a refused part is refused with it too.

## 5. Names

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
- The rule holds for tables, columns, indexes, collations, the schema `system` and its
  tables. `system` is the only schema: any other qualifier is `NoSchema`, and
  `system` on a schema statement is `Invalid`. A name with no qualifier never finds a
  system table, so a table can be called `tables`.
- **An index's name is unique in the database**, not only in its table, for the Rust
  API as for SQL: `tables` keeps a record of index names.

## 6. The system tables

`SELECT * FROM system.<name>`, exactly: one `SELECT`, `*` alone, one table in `FROM`
qualified `system`. A `WHERE`, a column list, an alias, `DISTINCT`, a join, `GROUP BY`,
`HAVING`, `UNION`, `ORDER BY` and `LIMIT` are refused, and so is a query on a table of
the partition (`SELECT * FROM users`).

**`system.tables`**, a row a table, by schema and then name, in byte order:

| Column | Type | Holds |
| --- | --- | --- |
| `schema` | TEXT NOT NULL | `system` for a system table, the empty string for a table of the partition |
| `name` | TEXT NOT NULL | The stored name |

**`system.columns`**, a row a live column, by schema, table and position:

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

- **They show what the Rust API shows**: live columns only, no dropped column, no
  fill value, no id. A table made through the Rust API is there as one made through
  SQL is.
- **They are the transaction's own view**: a table it created is there before the
  commit, and one it dropped is gone.
- **They list themselves**: `system.tables` has a row for each of the four,
  `system.columns` one for each of their columns (each TEXT one with the collation
  `binary`). A database with no tables still gives rows.
- **A read is not guarded.** Its rows are not checked at the commit: a transaction that
  read `system.indexes` and then wrote rows commits beside a change of schema it did
  not see. A transaction that reads a system table and then changes a schema is
  covered, since every change of schema conflicts with every other.
- **What a read costs**: `system.tables` reads the catalog; the other three read every
  table's schema record, at each read.
- **The order of the rows** is this build's. A query with no `ORDER BY` will promise
  none.

## 7. Transactions

- **A rejected commit is yours to run again**, from `begin`, every statement again,
  with `tables::worth_another_attempt`, as with the Rust API ([`tables.md`](tables.md),
  section 8). A `Prepared` is used again as it is.
- **Every schema statement conflicts with every other** committed since the
  transaction began, on any table: a serialization failure of the catalog
  (`tables::Rejection::Serialization { table: 0, .. }`). So an index's name checked
  against the transaction's base holds on the head.
- **A schema statement is seen by the statements after it** in the transaction, and by
  nobody else until the commit.
- **A failure inside `tables`' own edits** (a block that could not be read) marks the
  transaction, and its commit is refused `Interrupted`, as with the Rust API.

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

## 8. What it does not do

- Queries on the partition's tables, `INSERT`, `UPDATE`, `DELETE`: read and write rows
  through `tables::Tx`.
- `ALTER TABLE`, views, `CHECK`, `DEFAULT` and foreign keys.
- Dropping a constraint: nothing drops a primary key's or a unique key's index short of
  dropping the table, and so a column a key names cannot be dropped through SQL.
- Parameters in any statement it runs.
- Running on a `tables::View`, a session that owns its transaction, `EXPLAIN`, or a
  plan kept across calls.
- Choosing an index's form of slots.

## 9. Rules to keep

1. Begin and commit the transaction yourself; drop it to roll back.
2. Run a rejected commit again from `begin`, with `tables::worth_another_attempt`.
3. Give `Params::new()` to every statement: none takes a parameter yet.
4. Read the schema through the system tables or `tables::Tx::table`, not through a
   `Plan`: a plan's contents are not part of the API.
5. Name a key with `CONSTRAINT` when its invented name would be long, or when you will
   look it up by name.
