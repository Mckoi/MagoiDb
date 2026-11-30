# Data statements, views and transaction ends in the SQL parser: design plan

This is a plan for adding seven statements to the SQL parser (`sqlparse/`): `INSERT`,
`UPDATE`, `DELETE`, `CREATE VIEW`, `DROP VIEW`, `COMMIT` and `ROLLBACK`. Today the
parser has a query and five schema statements. It also lets a schema qualifier stand
wherever a statement names a table, which changes three constructs that are built.

It changes nothing in `db`: `sqlparse` still names nothing there and has no
dependencies, and nothing under `src/` changes. The SQL layer that would run these
statements against the table model (`db::model::tables`) is not built, and this plan
does not build it.

**Status:** built, all five steps (22 November 2026). The
[Implementation notes](#implementation-notes) at the end give each step's report and
where the code departs from this plan: the qualifier's schema is boxed, which you
chose at step 2's gate, and the statements' frames were trimmed at step 3. Written on
22 November 2026, against `22db8a1`, and revised the same day for your answers. Every question I put to you is answered; your eight
decisions and five smaller choices of mine that you confirmed are under
[Decisions and assumptions](#decisions-and-assumptions). Section 12
says what I read, what I ran and what I did not check.

What came from you (22 November 2026):

- **The statements**: `INSERT INTO` with `VALUES` or a query, `UPDATE`, `DELETE FROM`,
  `CREATE VIEW`, `DROP VIEW`, `COMMIT`, `ROLLBACK` **(decided)**.
- **`ORDER BY`, `LIMIT` and `OFFSET` on `UPDATE` and `DELETE`** **(decided)**.
- **No `BEGIN` and no `START TRANSACTION`** **(decided)**. `COMMIT` and `ROLLBACK` are
  for a command line tool, and probably not used outside one.
- **`ROLLBACK` is reserved**, as `COMMIT` is **(decided)**.
- **A schema qualifier where it is missing, consistently** **(decided)**: on every
  table name, and not on a column, which stays `t.c`.
- **`CREATE VIEW` takes `IF NOT EXISTS`** **(decided)**.
- **The parser does not compare the lengths of rows** **(decided)**.
- **Views are in the grammar and are not run yet** **(decided)**.
- **None of the borderline forms** **(decided)**: `INSERT ... DEFAULT VALUES`,
  `DEFAULT` as a value, an alias on the table of `UPDATE` or `DELETE`, `TRUNCATE`,
  `CREATE TABLE ... AS`, savepoints, `CREATE SCHEMA`, more forms of `ALTER TABLE`.
- **The test for syntax**: what is common to most database systems. SQLite is a
  reference for what is unclear, not something to emulate, and a statement that
  cannot be checked against it is fine **(decided)**.

Everything else is mine. The names of the AST types are mine too.

In short:

1. **Seven statements.** Two of them hold a query (`INSERT ... SELECT` and
   `CREATE VIEW`), which no statement does today.
2. **Five words become reserved** (`INSERT`, `INTO`, `VALUES`, `COMMIT`, `ROLLBACK`)
   and **one becomes contextual** (`VIEW`).
3. **A write takes a query's tail**: `[ORDER BY ...] LIMIT count [OFFSET offset]`.
4. **Every table name takes a schema qualifier**: in a data statement, in `FROM` and
   `JOIN`, after `ON` in `CREATE INDEX` and after `REFERENCES`. A column is still
   `t.c`, not `s.t.c` (section 4).
5. **The parser accepts more than the SQL layer will run at first.** Section 9 lists
   what `tables` has behind each statement.

Five build steps: the shape, the words, `COMMIT`, `ROLLBACK` and the two view
statements, with a stack measurement; the qualifier on the table names that are
built, with another; `DELETE` and `UPDATE`; `INSERT`; then a check against SQLite and
the tidy-up.

Eight things are easy to miss:

- **Five words stop being bare names.** `SELECT values FROM t` parses today and will
  not. `docs/sqlparse.md` lists `INSERT`, `INTO` and `VALUES` as names here, and that
  line changes. No query changes its meaning (section 3).
- **A statement can hold a query.** The comment on `Statement` in `ast.rs` and the
  rules file both say no statement holds another. Two more frames sit above
  `parse_query` in `CREATE VIEW`, and the stack margin is thin, so step 1 measures it
  and stops if it fails.
- **The qualifier changes the public AST of a query.** `TableRef::Table` holds a
  `QualifiedName` where it held an `Ident`, and so do `CreateIndex` and `Reference`.
  `TableRef` grows by 40 bytes, and it is on the stack in the case with the least
  room, subqueries in `FROM` 16 deep. Step 2 measures it and stops if it fails.
- **`s.t.c` and `s.t.*` are still errors** (decided). A table read as `FROM s.t` is
  named `t` in an expression, or by its alias (section 4).
- **An `ORDER BY` on a write needs a `LIMIT`** (decided). Alone it changes nothing a
  statement can see, so it is an error.
- **A write's `ORDER BY` and `LIMIT` cannot be checked against SQLite here.**
  Python's SQLite is built without them and refuses every form (run). You have said
  that is fine.
- **After the table of `INSERT`, `(` always starts a column list.**
  `INSERT INTO t (SELECT ...)` is an error, as in SQLite (run).
- **There is no statement that opens a transaction.** When one starts is the SQL
  layer's or the command line tool's.

## 1. Terms

| Term | Meaning |
| --- | --- |
| **Data statement** | `INSERT`, `UPDATE` or `DELETE`. |
| **A write** | `UPDATE` or `DELETE`. |
| **Reserved word** | A keyword: never a bare name anywhere. Quoted, it is a name. |
| **Contextual word** | A word that is not reserved and has a meaning in one position of the grammar, written bare. |
| **Qualified name** | `name` or `schema.name`. |
| **The SQL layer** | The planner and executor to come, which reads this AST and calls `tables`. |
| **The stack test** | `deepest_inputs_fit_on_a_1_mib_stack` in `sqlparse/tests/parse.rs`. |
| **(run)** | Checked on SQLite 3.50.4 before this plan was written (section 12). |

## 2. The grammar

```
statement   := (query | insert | update | delete
                | create_table | drop_table | alter_table
                | create_index | drop_index
                | create_view | drop_view
                | COMMIT | ROLLBACK) [";"]

insert      := INSERT INTO qualified_name ["(" ident ("," ident)* ")"]
               ( VALUES row ("," row)* | query )
row         := "(" expr ("," expr)* ")"

update      := UPDATE qualified_name SET assignment ("," assignment)*
               [WHERE expr] [write_limit]
assignment  := ident "=" expr

delete      := DELETE FROM qualified_name [WHERE expr] [write_limit]

write_limit := [ORDER BY expr [ASC | DESC] ("," expr [ASC | DESC])*]
               LIMIT expr [OFFSET expr]

create_view := CREATE VIEW [IF NOT EXISTS] qualified_name
               ["(" ident ("," ident)* ")"] AS query
drop_view   := DROP VIEW [IF EXISTS] qualified_name
```

Three rules that are built change, each to take a qualified name where it took a
name (section 4):

```
table        := qualified_name [[AS] ident] | "(" query ")" [AS] ident
create_index := CREATE [UNIQUE] INDEX [IF NOT EXISTS] qualified_name
                ON qualified_name "(" indexed_column ("," indexed_column)* ")"
                [WHERE expr]
references   := REFERENCES qualified_name ["(" ident ("," ident)* ")"]
                (ON (DELETE | UPDATE) action)*
```

`query` is as it is today but for `table`, and `expr`, `ident` and `qualified_name`
are unchanged.

- **One statement a call**, as now.
- **Every list has at least one element** and takes no trailing comma. `VALUES ()`,
  `INSERT INTO t () ...` and `CREATE VIEW v () AS ...` are errors, as in SQLite (run).
- **`INTO` and `FROM` are required.** `INSERT t ...` and `DELETE t` are errors, as in
  SQLite (run).
- **The table of a data statement takes no alias** (decided). SQLite takes one with
  `AS` (run).
- **Nothing is checked across a statement**: a column named twice in a column list or
  a `SET`, rows of `VALUES` of different lengths (decided), a row longer than the
  column list, a view's column list of another length than its query's. SQLite
  accepts the first, refuses the two of `VALUES` after parsing, and refuses the view
  when it is read (run). The SQL layer has to check each against the table anyway.
- **What an expression may hold is not checked**: a column name in a `VALUES` row, a
  bind parameter in a view. SQLite parses both and refuses them afterwards (run).

### `INSERT`

- **Two sources**: `VALUES` with one row or more, or a query. The query is a whole
  `query`: it may be a `UNION` and have its own `ORDER BY` and `LIMIT`.
- **`VALUES` belongs to `INSERT` alone.** It is not a query, so
  `VALUES (1) UNION ...`, a bare `VALUES (1)` and `CREATE VIEW v AS VALUES (1)` are
  errors. SQLite takes all three (run).
- **The column list holds names**, quoted or not. Not `t.a` (nor in SQLite, run) and
  not a string (SQLite takes one, run).
- **Left out:** `DEFAULT VALUES` and `DEFAULT` as a value (decided), `INSERT OR ...`,
  `REPLACE INTO`, `ON CONFLICT` and `RETURNING`.

### `UPDATE`

- **An assignment is `name = expr`.** The name takes no qualifier (nor in SQLite,
  run). There is no row form, `SET (a, b) = (1, 2)`, which SQLite takes (run).
- **The `=` is the token `=`.** The dialect has no `==`, so `SET a == 1` is an error.
  SQLite takes it (run). `SET a = b = c` sets `a` to the comparison `b = c`; SQLite
  takes that statement too (run; I did not check the value it stores).
- **`SET a = DEFAULT` is an error** (decided). `DEFAULT` is reserved, so the
  expression parser refuses it with nothing added.
- **Left out:** `UPDATE ... FROM`, `UPDATE OR ...`, `INDEXED BY` and `RETURNING`.

### `ORDER BY`, `LIMIT` and `OFFSET` on a write

- **The tail of a query**, after the `WHERE`: the same `ORDER BY` items, the same
  `LIMIT` and the same contextual `OFFSET`, parsed by the same functions. Any
  expression stands in each, so `LIMIT ?` parses.
- **An `ORDER BY` needs a `LIMIT`** (decided). `DELETE FROM t ORDER BY a` is
  ``expected `LIMIT`, found end of input``. An order alone changes nothing a
  statement can see here. MySQL accepts it (from memory), since the order rows are
  written in can matter to its unique checks.
- **An `OFFSET` needs a `LIMIT`**, as in a query.
- **A `LIMIT` needs no `ORDER BY`.** Then it names a number of rows, and which rows
  is the SQL layer's.
- **Where it exists.** MySQL has `[ORDER BY ...] [LIMIT count]` on both statements,
  with no offset. SQLite has `[ORDER BY ...] LIMIT count [OFFSET offset]`, only in a
  build with `SQLITE_ENABLE_UPDATE_DELETE_LIMIT`. PostgreSQL and SQL Server have
  neither. All of this is from memory, not looked up.

### `CREATE VIEW` and `DROP VIEW`

- **`IF NOT EXISTS`** (decided) **and `IF EXISTS`**, as on tables and indexes. No
  `OR REPLACE` (SQLite refuses it, run) and no `TEMP`.
- **The column list is optional** and holds names alone.
- **The query starts with `SELECT`.** `AS (SELECT ...)` is an error, as in SQLite
  (run). So is `WITH CHECK OPTION` after it.
- **`DROP VIEW` names one view**: no list and no `CASCADE`, as in SQLite (run).

### `COMMIT` and `ROLLBACK`

- **The bare word.** `COMMIT TRANSACTION`, `COMMIT WORK`, `END` and
  `ROLLBACK TO name` are errors. SQLite takes `TRANSACTION`, `END` and `ROLLBACK TO`,
  and refuses `WORK` (run).
- **The parser accepts them anywhere.** Whether they mean anything outside a command
  line tool is the SQL layer's.

## 3. Reserved words

**Reserved by this plan**, five: `INSERT`, `INTO`, `VALUES`, `COMMIT`, `ROLLBACK`.
SQLite refuses the first four as a column name, a table name and an alias, and takes
`ROLLBACK` as all three (run). You chose to reserve `ROLLBACK` beside `COMMIT`.

- **What it costs:** a statement that uses one as a bare name stops parsing. `values`
  is the likely one. Quoted, they are names as before (`"values"`).
- **No query changes its meaning.** None of the five is a word of the query grammar,
  so where a query had one as a name there is now a keyword the grammar does not
  take. I reasoned this and did not run it; step 1 tests each word in each position a
  name can stand.
- **The existing tests use none of them as a bare name** (searched). Four cases
  assert that `UPDATE t`, `INSERT INTO t`, `DROP VIEW v` and `CREATE VIEW v AS ...`
  are errors at their first or second word, and are replaced.
- `UPDATE`, `DELETE` and `SET` are reserved already, for this plan.

**Contextual by this plan**, one: `VIEW`, after `CREATE` and after `DROP`. SQLite
lets it be a column name, a table name and an alias (run).

- **No name can stand in its position**, so the bare word is always the word.
  Quoted, it is a name, and an error there.
- **`IF` gains two positions**: after `CREATE VIEW` and after `DROP VIEW`. As today,
  the bare word wins: `CREATE VIEW if AS ...` and `DROP VIEW if` are errors, and
  `DROP VIEW IF EXISTS if` drops a view called `if`. SQLite reads all three the same
  way (run).

The words of what is left out (`BEGIN`, `END`, `TRANSACTION`, `WORK`, `REPLACE`,
`RETURNING`, `TEMP`, `SAVEPOINT` and the rest) get no meaning and stay names. SQLite
reserves `TRANSACTION` and `RETURNING` (run), so the two lists go on differing.

## 4. Schema qualifiers

Today a qualifier stands on the name a schema statement creates, drops or alters, and
nowhere else. After this plan it stands **wherever a statement names a table, a view
or an index**:

| Position | Today | After |
| --- | --- | --- |
| The table of `CREATE TABLE`, `DROP TABLE`, `ALTER TABLE` | Qualified | Qualified |
| The index of `CREATE INDEX`, `DROP INDEX` | Qualified | Qualified |
| The view of `CREATE VIEW`, `DROP VIEW` | | Qualified |
| The table of `INSERT`, `UPDATE`, `DELETE` | | Qualified |
| A table in `FROM` and `JOIN` | A name | **Qualified** |
| The table after `ON` in `CREATE INDEX` | A name | **Qualified** |
| The table after `REFERENCES` | A name | **Qualified** |
| The table before a column or a `*` (`t.c`, `t.*`) | A name | A name |

- **The parser keeps the schema as written and gives it no meaning**, as now.
  `tables` has no schemas; what a qualifier names, or whether it is refused, is the
  SQL layer's.
- **A table's name has at most two parts.** `FROM a.b.c` is an error, as
  `CREATE TABLE s.t.u` is today.
- **An alias follows a qualified table as it follows a name**: `FROM s.t x`,
  `FROM s.t AS x`.
- **`CREATE INDEX s1.i ON s2.t` parses**, with a qualifier on each. Whether the two
  must agree is the SQL layer's. SQLite takes one on the index and refuses one on
  the table, and refuses one after `REFERENCES` (run for `docs/sql-schema-plan.md`).

Three positions stay a single name:

- **The new name after `RENAME TO`.** It is a new name in the table's own schema,
  not a reference to a table.
- **A column of a column list, a `SET` or an index.** A column belongs to the
  statement's table.
- **The table before a column or a `*` in a query** (decided). `s.t.c` and `s.t.*`
  stay errors, and `ExprKind::Column` and `SelectItem::QualifiedWildcard` do not
  change.
  - **What stands in for it:** a table read as `FROM s.t` is named `t` in an
    expression, or by its alias. Two tables of one name from two schemas in one
    query are told apart by aliases.
  - **What it saves:** a third name in `ExprKind::Column` would add 40 bytes to
    `Expr`, which every level of every expression holds, and the stack margin is
    thin. Boxing the qualifier would keep the size at the price of an allocation
    for every `t.c` and a change to every caller that reads a column's table.
  - **SQLite** takes `main.t.a` and refuses `main.t.*`. It reads `t.a` after
    `FROM main.t`, and after `FROM main.t AS x` it refuses both `t.a` and
    `main.t.a`: the alias replaces the name. With `t` in two schemas, `t.a` is
    ambiguous and aliases or `main.t.a` settle it (all run).

## 5. The AST

In `sqlparse/src/ast.rs`. Every type derives `Debug`, `Clone` and `PartialEq`.

```rust
pub enum Statement {
    Query(Box<Query>),
    Insert(Insert),
    Update(Update),
    Delete(Delete),
    CreateTable(CreateTable),
    DropTable(DropTable),
    AlterTable(AlterTable),
    CreateIndex(CreateIndex),
    DropIndex(DropIndex),
    CreateView(CreateView),
    DropView(DropView),
    Commit,
    Rollback,
}

pub struct Insert {
    pub table: QualifiedName,
    pub columns: Vec<Ident>,          // empty when no list is written
    pub source: InsertSource,
}
pub enum InsertSource {
    Values(Vec<Vec<Expr>>),           // at least one row, each of at least one value
    Query(Box<Query>),
}

pub struct Update {
    pub table: QualifiedName,
    pub assignments: Vec<Assignment>, // at least one, in source order
    pub selection: Option<Expr>,      // WHERE
    pub order_by: Vec<OrderByItem>,   // empty unless `limit` is `Some`
    pub limit: Option<Limit>,
}
pub struct Assignment { pub column: Ident, pub value: Expr }

pub struct Delete {
    pub table: QualifiedName,
    pub selection: Option<Expr>,      // WHERE
    pub order_by: Vec<OrderByItem>,   // empty unless `limit` is `Some`
    pub limit: Option<Limit>,
}

pub struct CreateView {
    pub if_not_exists: bool,
    pub name: QualifiedName,
    pub columns: Vec<Ident>,          // empty when no list is written
    pub query: Box<Query>,
}
pub struct DropView { pub if_exists: bool, pub name: QualifiedName }
```

Three types that are built change a field from `Ident` to `QualifiedName`:

```rust
pub enum TableRef {
    Table { name: QualifiedName, alias: Option<Ident> },
    Subquery { subquery: Box<Query>, alias: Ident },
}
pub struct CreateIndex { /* ... */ pub table: QualifiedName, /* ... */ }
pub struct Reference   { pub table: QualifiedName, /* ... */ }
```

- **A write has a query's two fields**, `order_by` and `limit`, with the query's
  types, `OrderByItem` and `Limit`.
- **`selection`** is the name `Select` and `CreateIndex` use for a `WHERE`.
- **Sizes, counted by hand, not measured.** A `QualifiedName` is 80 bytes. `Update`
  is about 416, `Delete` 392, `CreateIndex` 288 (248 today), `Insert` 128,
  `CreateView` 120. `Statement` is 248 today and would be about 424. It sits in no
  recursive frame, so the stack margin does not rest on it. Clippy's
  `large_enum_variant` looks at the gap between the largest variant and the next,
  which stays under its 200. Step 1 measures and runs clippy; if it asks, `Update`
  and `Delete` are boxed as `Query` is.
- **`TableRef` grows from about 80 bytes to 120**, and with it `FromItem` and
  `Join`. `Select` and `Query` hold them in a `Vec`, so their sizes do not move, but
  `parse_table_ref` and `parse_from_item` return them by value at every level of a
  subquery in `FROM` (section 6).
- **Nothing in `ExprKind`, `Expr`, `Ident`, `Query`, `Select` or the token
  changes.**
- **The statements carry no span**, as now. Every name and expression in them has
  one.
- **A row is a `Vec<Expr>`**, so a `VALUES` of a million rows makes a million small
  allocations. A flat list with a width would need rows of one length, which the
  parser does not check. Left as it is.

## 6. The parser, the depth limits and the stack

- **`parse_statement`** gains arms for `INSERT`, `UPDATE`, `DELETE`, `COMMIT` and
  `ROLLBACK`, each a single call to a function of its own. Its error becomes
  ``expected a statement, found ...``: the list of nine first words is too long to
  read. Eight cases in the tests assert today's message and change with it.
- **`parse_create`** takes the word `VIEW` after `CREATE`, and its error becomes
  `` expected `TABLE`, `UNIQUE`, `INDEX` or `VIEW` ``. **`parse_drop`** takes it after
  `DROP`, and shares `IF EXISTS` and the qualified name with the other two.
- **One function a construct:** `parse_insert`, `parse_values_row`, `parse_update`,
  `parse_assignment`, `parse_delete`, `parse_write_limit`, `parse_create_view`.
  `parse_column_names`, `parse_if_not_exists`, `parse_order_by_item`, `parse_limit`
  and `parse_qualified_name` are there already.
- **`parse_write_limit`** reads an `ORDER BY` list if one is next, then requires
  `LIMIT` if it read one, then calls `parse_limit`. It returns the list and the
  `Option<Limit>`.
- **The qualifier** is `parse_qualified_name` in place of `parse_ident` in
  `parse_table_ref`, `parse_create_index` and `parse_references`. In `FROM` nothing
  is ambiguous: after a table name a `.` is an error today. `parse_name` and
  `parse_select_item` do not change.
- **Every expression goes through `parse_expr(&mut 0)`**: a value of a row, the value
  of an assignment, a `WHERE`, an `ORDER BY` item, a `LIMIT`, an `OFFSET`. No
  `Select` needs their height, and `node_height` checks each node as it is built, so
  `MAX_EXPR_DEPTH`, `MAX_SUBQUERY_DEPTH` and `MAX_EXPR_HEIGHT` hold with nothing
  added.
- **A row of `VALUES` takes no level of depth.** A row is not an expression and
  cannot hold another row, so nothing nests through it, unlike the argument list of
  `parse_expr_list`. Rows and values are plain loops, so a statement of any number
  of rows takes no more stack than one. `parse_expr` hands each value back through
  `Boxes::unbox`, so the box is used again for the next.
- **`INSERT ... query` and `CREATE VIEW` call `parse_query`**, as `parse_statement`
  does for a query. The query is a top-level one: it takes no level of
  `MAX_SUBQUERY_DEPTH` and no levels of `MAX_EXPR_DEPTH`.
- **The stack, in two places.** The margin is thin: the stack test passes on 448 KiB
  and fails on 384.
  - *Frames above a query.* A query's deepest recursion runs under `parse_statement`
    and `parse_query`. Under `INSERT` there is one more frame (`parse_insert`), and
    under `CREATE VIEW` two (`parse_create`, `parse_create_view`). The test gains
    its deepest queries after `CREATE VIEW v AS` and after `INSERT INTO t`, and its
    deepest expressions in a row of `VALUES`, a `SET`, and the `WHERE`, `ORDER BY`,
    `LIMIT` and `OFFSET` of a write.
  - *A larger `TableRef`.* It is returned by value through two frames at each level
    of a subquery in `FROM`, 16 levels at most, so I expect a few kilobytes. That
    case has the least room of any. If the test fails on 448 KiB after step 2, the
    first remedy is to box the schema (`Option<Box<Ident>>` inside the table's
    name), which gives back all but 8 bytes.
  - The test is run with the stack halved and with `{:#?}`, as the rules file asks.

## 7. Departures from SQLite

To be added to the table in `docs/sqlparse.md`.

| SQLite | This dialect |
| --- | --- |
| `VALUES` is a select: alone, in a `UNION`, as a view's query | Only after `INSERT INTO t [(...)]` |
| `INSERT OR REPLACE`, `REPLACE INTO`, `ON CONFLICT ...`, `RETURNING` | Errors |
| `INSERT INTO t DEFAULT VALUES` | An error **(decided)** |
| `AS alias` on the table of `INSERT`, `UPDATE` and `DELETE` | An error **(decided)** |
| A string as a column of an `INSERT`'s list, a `SET` or a view's list | An error, as a string is nowhere a name |
| `SET (a, b) = (1, 2)`, `UPDATE ... FROM`, `UPDATE OR IGNORE`, `INDEXED BY` | Errors |
| `SET a == 1` | An error: there is no `==` |
| `ORDER BY`, `LIMIT` and `OFFSET` on `UPDATE` and `DELETE` only in some builds | Always there **(decided)** |
| `COMMIT TRANSACTION`, `END`, `ROLLBACK TRANSACTION`, `ROLLBACK TO name`, `BEGIN` | Errors (`BEGIN` decided) |
| `ROLLBACK` is a name | Reserved **(decided)** |
| `CREATE TEMP VIEW` | An error |
| `COLLATE` or `ASC`/`DESC` on a column of a view's list, parsed and then refused | Errors |
| Rows of `VALUES` of different lengths, and a row longer than the column list, refused | Parsed; the SQL layer refuses them **(decided)** |
| A qualifier on the table after `ON` in `CREATE INDEX` and after `REFERENCES`, refused | Accepted **(decided)** |
| A column as `s.t.c` | An error **(decided)**; `s.t.*` is an error in both |

The page's lines on the reserved lists change: `INSERT`, `INTO` and `VALUES` leave
the words SQLite reserves and this dialect does not, and `ROLLBACK` joins the words
this dialect reserves and SQLite does not. Its bullet on where a qualifier stands is
written again from section 4, and "schema-qualified names" in "Not supported"
becomes the column form alone (`s.t.c`, `s.t.*`).

## 8. Tests

In `sqlparse/tests/parse.rs`, through the public API, asserting the tree's shape with
`render_statement`, and for errors the message and the span.

- **Each statement**, least and fullest form: every optional part present and absent,
  quoted and bare names, a qualified name, `;` at the end.
- **`INSERT`:** one row and several, one value and several, with and without a column
  list, each kind of expression as a value (a parameter, a subquery, a function);
  a query with a `UNION`, an `ORDER BY` and a `LIMIT`; rows of different lengths
  parsing.
- **`UPDATE` and `DELETE`:** one assignment and several, `SET a = b = c`, a column
  set twice; each of `WHERE`, `ORDER BY`, `LIMIT` and `OFFSET` present and absent in
  every combination the grammar allows, several `ORDER BY` items with `ASC` and
  `DESC`.
- **Views:** with and without the column list, `IF NOT EXISTS`, `IF EXISTS`, a
  query with a `UNION`.
- **`COMMIT` and `ROLLBACK`:** bare, with `;`, in any case.
- **Qualifiers:** `s.t` in `FROM`, in each kind of `JOIN`, with a bare alias and with
  `AS`, quoted in either part, in a subquery; after `ON` in `CREATE INDEX` and after
  `REFERENCES` in a column's and a table's constraint; on each data statement;
  `t.c` and `t.*` after `FROM s.t` parsing as they do today. The
  cases that assert `FROM s.t`, `ON s.t` and `REFERENCES s.t` are errors are
  replaced.
- **Reserved words:** each of the five as a bare column, table, alias and function
  name in a query is an error, and quoted is a name.
- **Contextual words:** `VIEW` as a bare table, column and alias in a query and as a
  table and column in `CREATE TABLE`; `CREATE "view"` as an error; the `IF` cases of
  section 3.
- **What is left out**, each an error at the right token: every row of section 7,
  an empty list, a trailing comma, `INSERT t`, `DELETE t`, `INSERT INTO t (SELECT
  ...)`, `UPDATE t SET t.a = 1`, `SET a = DEFAULT`, an `ORDER BY` with no `LIMIT`,
  an `OFFSET` with no `LIMIT`, `FROM a.b.c`, `s.t.c`, `s.t.*`, `RENAME TO s.t`,
  `CREATE VIEW v AS (SELECT ...)`, `COMMIT WORK`, `BEGIN`, two statements.
- **The limits:** an expression too deep, too tall and with too many subqueries in a
  row of `VALUES`, a `SET`, and a write's `WHERE`, `ORDER BY`, `LIMIT` and `OFFSET`;
  the stack test's new inputs (section 6).
- **Deliberate breaks**, each made, seen to fail a test, and undone: `VIEW` accepted
  quoted; a third part accepted in a table's name; an `ORDER BY` accepted with no
  `LIMIT` on a write; `VALUES` accepted as a view's query; a second word accepted
  after `COMMIT`. A file restored after a break is touched, so that cargo builds it
  again.

## 9. What `tables` has behind each statement

The parser does not depend on this. It is here so that what the syntax promises is
plain, and for whoever plans the SQL layer. I read the four signatures and
`.claude/rules/tables.md`, no further.

| Syntax | `tables` |
| --- | --- |
| `INSERT ... VALUES` | `Tx::insert(&Table, &[Value])`, a row a call, every column given. The layer evaluates each value, puts the row in the table's column order and supplies the columns left out |
| `INSERT ... query` | The same call for each row of a query the planner runs |
| `UPDATE` | `Tx::update(&Table, row, &[(&str, Value)])`, by row id. The layer finds the rows of the `WHERE` and evaluates each value against the row |
| `DELETE` | `Tx::delete(&Table, row)`, by row id |
| `ORDER BY`, `LIMIT` and `OFFSET` on a write | Nothing: the layer orders the rows it found, skips and stops |
| `CREATE VIEW`, `DROP VIEW` | Nothing **(decided: not run yet)** |
| A schema qualifier | Nothing: `tables` has no schemas |
| `COMMIT` | `Tx::commit(self)`. A rejection is the tool's to report or to run again |
| `ROLLBACK` | No call: the layer lets go of the `Tx`. I did not read what else that needs |

What the layer has to settle:

- **When a transaction starts.** There is no `BEGIN`. A tool could open one at its
  first statement and keep it to the next `COMMIT` or `ROLLBACK`, or commit each
  statement when none is open. `tables` gives no default.
- **A column left out of an `INSERT`** has no `DEFAULT` behind it in `tables`. It is
  NULL, or refused when the column is `NOT NULL`.
- **Which rows a `LIMIT` takes** when there is no `ORDER BY`. Row id order is what
  `Tx::rows` gives; an index read gives another.
- **How a column's table is matched**: `t.c` has to name a table read as
  `FROM s.t`, since nothing else can, and is ambiguous when two schemas' `t` are
  read without aliases.

## 10. Build order

One step at a time. Each ends with `cargo test -p sqlparse`, `cargo clippy -p sqlparse
--all-targets -- -D warnings` and `cargo fmt -p sqlparse --check`, then the same three
for the whole workspace, and a report. Files go back to CRLF after `cargo fmt`. Each
step brings `docs/sqlparse.md` and `.claude/rules/sqlparse.md` up to date for what it
changed. No step makes a commit.

1. **The shape, the words, `COMMIT`, `ROLLBACK` and the two view statements,
   measured.**
   - Code: the five keywords (`lexer.rs`); `Statement` with its thirteen variants and
     every new type of section 5 (`ast.rs`); `parse_statement`'s dispatch and
     message, `parse_create` and `parse_drop` with `VIEW`, `parse_create_view`
     (`parser.rs`); the docs on `parse` (`lib.rs`); `render_statement` for every new
     variant.
   - Tests: the four statements; the reserved and contextual words; the
     statement-start error, which the cases for `UPDATE t` and `INSERT INTO t` take
     too until steps 3 and 4 replace them; the cases for `DROP VIEW v` and
     `CREATE VIEW v AS ...` replaced; the breaks for a quoted `VIEW` and for a
     second word after `COMMIT`; the stack test's deepest queries after
     `CREATE VIEW v AS`.
   - Done when: the checks pass; the report gives `size_of` for `Statement` and each
     new type, and the stack sizes at which the stack test passes and fails. If it
     fails on 512 KiB, the step stops and asks.
2. **The qualifier on the table names that are built, measured.**
   - Code: `TableRef::Table`, `CreateIndex` and `Reference` hold a `QualifiedName`
     (`ast.rs`); `parse_table_ref`, `parse_create_index` and `parse_references` call
     `parse_qualified_name` (`parser.rs`); the tests' renderers.
   - Tests: section 8's for qualifiers but the data statements'; the four replaced
     cases (one for `FROM`, one for `ON`, two for `REFERENCES`); `FROM a.b.c`,
     `s.t.c`, `s.t.*` and `RENAME TO s.t` as errors; the break for a third part; the
     stack test's subqueries in `FROM` with a qualified table at the bottom of each.
   - Done when: the checks pass; the report gives `size_of` for `TableRef`,
     `FromItem`, `Join`, `CreateIndex` and a constraint, and the stack sizes at which
     the stack test passes and fails, run several times each. If it fails on
     448 KiB, where it passes today, the step stops and asks.
3. **`DELETE` and `UPDATE`**, with their `ORDER BY`, `LIMIT` and `OFFSET`.
   - Code: `parse_delete`, `parse_update`, `parse_assignment`, `parse_write_limit`.
   - Tests: section 8's for the two; the stack test's inputs for a `SET`, a `WHERE`,
     an `ORDER BY`, a `LIMIT` and an `OFFSET`; the break for an `ORDER BY` with no
     `LIMIT`.
   - Done when: the checks pass.
4. **`INSERT`.**
   - Code: `parse_insert`, `parse_values_row`.
   - Tests: section 8's for `INSERT`; the stack test's deepest queries after
     `INSERT INTO t` and deepest expressions in a row; the break for `VALUES` in a
     view; a `VALUES` of 100,000 rows parsing.
   - Done when: the checks pass; the stack test passes where it did after step 2.
5. **The check against SQLite, and the tidy-up.**
   - The check looks for differences nobody chose. It is not a target: a difference
     it finds is listed as a departure, and fixed only if it is a mistake.
   - A one-off check in the manner of those the rules file records, its script not
     kept. A throwaway `sqlparse/examples/<name>.rs` reads statements and prints for
     each whether it parsed and a rendering of the tree; a Python script runs the
     same statements on SQLite 3.50.4 and compares.
   - SQLite's answer is "rejected by its parser" for an error of the form
     `near "...": syntax error`, incomplete input or an unrecognised token, and
     "accepted" otherwise, a refusal after parsing included.
   - The statements are generated: every form of section 2 with each optional part
     in and out, the six words of section 3 with the words left out as names in
     every position, a qualifier in every position of section 4, and each row of
     section 7. A write with an `ORDER BY` or a `LIMIT` is left out: this SQLite
     refuses every one, and those forms rest on the parser's own tests.
   - For an `INSERT` of literals that both accept, the rows SQLite stored are
     compared with the tree's values. For a view, `PRAGMA table_info` is compared
     with the tree's column list.
   - Done when: every statement only one side accepts is a row of section 7 or a
     reserved word the two lists differ on, or is fixed; `docs/sqlparse.md` has the
     grammar, the words, where a qualifier stands, the departures and what is not
     supported; `.claude/rules/sqlparse.md` has the conventions (a statement that
     holds a query, a write's tail, where a qualifier stands and why not on a
     column) and the check's numbers; the comments on `Statement` and
     `QualifiedName` and the line in `AGENTS.md`'s Architecture index no longer say
     "five schema statements" or "queries take no qualifier"; `AGENTS.md` moves this
     plan to the built ones.

## 11. Later

Not part of this plan:

- **`s.t.c` and `s.t.*`** (section 4).
- **A conflict rule on `INSERT`.** `docs/sql-schema-plan.md` section 15 named
  `INSERT OR IGNORE` and `INSERT OR REPLACE` as where one would go. Both are SQLite's
  alone, so by your test for syntax they stay out, and so do `ON CONFLICT`,
  `ON DUPLICATE KEY` and `MERGE`.
- **`BEGIN`, savepoints, and the borderline forms** you set aside.
- **`RETURNING`**, joins in a write (`UPDATE ... FROM`, `DELETE ... USING`).
- **`VALUES` as a query.**
- **More than one statement a call.** A command line tool that reads a script splits
  it itself for now.
- **In the SQL layer:** everything. Views are the part you have said comes last.

## Decisions and assumptions

**Decided by you** (22 November 2026), in answer to the first draft:

1. **A write takes `ORDER BY`, `LIMIT` and `OFFSET`.** The draft had `LIMIT` alone.
2. **`ROLLBACK` is reserved.** The draft had it contextual, as SQLite does.
3. **A schema qualifier is added where it was missing, consistently.** The draft
   refused one on a data statement's table.
4. **`CREATE VIEW` takes `IF NOT EXISTS`**, and no `OR REPLACE`.
5. **The parser does not compare the lengths of rows**, or a row with the column
   list.
6. **SQLite is not a target**, and forms it cannot check are fine.
7. **The qualifier stands on every table name and not on a column.** `FROM` and
   `JOIN`, `ON` in `CREATE INDEX`, `REFERENCES` and the data statements take one;
   `s.t.c` and `s.t.*` stay errors, since `FROM s.t` leaves `t.c` working and
   aliases cover the rest. The new name after `RENAME TO` takes none, which was
   mine and which you have seen.

8. **An `ORDER BY` on a write with no `LIMIT` is an error.** The other way was to
   accept it and let the SQL layer ignore it.

**Smaller choices of mine**, which you confirmed (22 November 2026):

9. **A view's column list is optional and holds names alone**, and its length is not
   checked against the query.
10. **`VALUES` is part of `INSERT` and not a query.**
11. **A `SET` assigns to one bare or quoted name**: no qualifier and no row form.
12. **`COMMIT` and `ROLLBACK` are the bare words.**
13. **The error at the start of a statement is `expected a statement, found ...`.**

## 12. What I checked

**Read:** `sqlparse/src/ast.rs` to `ExprKind::Column`; `parse_statement`,
`parse_create`, `parse_drop`, `parse_qualified_name`, `parse_query`, `parse_select`,
`parse_limit`, `parse_list`, `parse_select_item`, `parse_table_ref`, `parse_alias`,
`parse_expr_list` and `parse_name` in `parser.rs`; the keyword list and the operator
tokens in `lexer.rs`; `docs/sqlparse.md`; `.claude/rules/sqlparse.md`;
`docs/sql-schema-plan.md`; the signatures of `Tx::insert`, `update`, `delete` and
`commit` in `src/model/tables/handle.rs`. I searched `sqlparse/tests/parse.rs` for
the six words, for the statement-start message and for qualified table names.

**Run**, on SQLite 3.50.4 through Python 3.14's `sqlite3`, with the
double-quoted-string fallback off: which of 21 words can name a column, name a table
and stand as an alias, bare and after `AS` (the answers were the same for all four
uses); and 170 statements, each on a fresh database holding two tables, an index and
a view, from which every "(run)" in this plan comes but those marked as run for the
schema plan and section 4's on a column's table, which come from 12 more statements
with a second database attached. Of the 170, SQLite's parser took 100 and refused
70. Three that it refused with other words were refusals after parsing and are
counted as taken:
`CREATE VIEW IF NOT EXISTS if AS ...` ("malformed database schema") and a view's
column with `COLLATE` or `DESC` ("syntax error after column name"). The script is
not in the repository.

**Not checked:**

- **`ORDER BY`, `LIMIT` and `OFFSET` on a write in SQLite.** This build has no
  `SQLITE_ENABLE_UPDATE_DELETE_LIMIT`, and refused all five forms I gave it.
- **What MySQL, PostgreSQL and SQL Server accept.** Every statement about them here
  is from memory.
- **The sizes of section 5**, counted by hand, and that clippy accepts `Statement`.
- **The stack test** with a query under `CREATE VIEW` and `INSERT`, and with the
  larger `TableRef`.
- **That no query changes its meaning** when the five words are reserved, or when a
  table in `FROM` takes a qualifier. The first is argued in section 3; for the
  second, `FROM s.t` is an error today.
- **How a `tables` transaction is given up.** I read no `rollback` call and did not
  look for what dropping a `Tx` leaves behind.

## Implementation notes

Built on 22 November 2026, all five steps, in the working tree with no commit. Each
step ended with `cargo test -p sqlparse`, `cargo clippy -p sqlparse --all-targets --
-D warnings` and `cargo fmt -p sqlparse --check`, all clean, and the files went back
to CRLF after each `cargo fmt`.

Where the build departs from the plan:

- **The qualifier's schema is boxed** (your choice at step 2's gate):
  `QualifiedName { schema: Option<Box<Ident>>, name }`, 48 bytes and not the 80 of
  section 5. Every size in section 5 is smaller for it; the measured ones are below.
- **The statements' frames were trimmed** at step 3, which section 6 did not foresee.
  Every function a statement is parsed by returns `Result<Statement, ParseError>`
  (`parse_create_table`, `parse_create_index` and `parse_create_view` too),
  `parse_statement`'s arms are each that one call, and its one `?` comes after the
  `match`. Step 3 says why.
- **Two functions the plan did not name**: `parse_values_rows`, so that
  `parse_insert`, which sits under a query, holds no loop; and
  `parse_transaction_end` for `COMMIT` and `ROLLBACK`.
- **`parse_drop`'s error** is `` expected `TABLE`, `INDEX` or `VIEW` ``. The plan gave
  the new message for `CREATE` alone.
- **The workspace-wide checks** (`cargo test`, clippy and `cargo fmt --check` with no
  `-p`) were run after step 4 and again at the end, not after every step: nothing in
  `db` changed. Both runs were clean (640 tests of `db`, 12 of the lexer, 114 in
  `sqlparse/tests/parse.rs`, the doc test).
- **`docs/sqlparse.md` and the rules file** were brought up to date once, after
  step 5, not step by step.

### Step 1: the shape, the words, `COMMIT`, `ROLLBACK` and views

- **Built**: the five keywords; `Statement` with thirteen variants and the types of
  section 5; `parse_statement`'s dispatch and its `expected a statement` error;
  `VIEW` in `parse_create` and `parse_drop`; `parse_create_view`; the docs on `parse`;
  `render_statement` for every new variant.
- **Tests**: `views`, `view_errors`, `transaction_ends`, `data_words_are_reserved`
  (each of the five in the nine positions of a query, in either case, and quoted);
  `VIEW` joined the contextual words of the older tests, which have it as a table, a
  column and an alias in a query, in `CREATE TABLE` and in `CREATE INDEX`; the eight
  cases with the old statement-start message and the two for `DROP VIEW v` and
  `CREATE VIEW v AS ...` changed; the stack test runs every one of its queries again
  after `CREATE VIEW v AS`.
- **Sizes** (measured, schema not yet boxed): `Statement` 416, `Update` 416, `Delete`
  392, `Insert` 128, `InsertSource` 24, `Assignment` 136, `CreateView` 120, `DropView`
  88, `QualifiedName` 80. Clippy accepted `Statement`, so `Update` and `Delete` are
  not boxed.
- **The stack test**: passed on 512 and 448 KiB and failed on 384, 10 runs of 10
  each, the band it had before.
- **Breaks**: `at_word` taking a quoted word failed `view_errors`, `views` and twelve
  older tests; a second word taken after `COMMIT` failed `transaction_ends`.

### Step 2: the qualifier on the table names that were built

- **Built**: `TableRef::Table`, `CreateIndex.table` and `Reference.table` hold a
  `QualifiedName`; `parse_table_ref`, `parse_create_index` and `parse_references`
  call `parse_qualified_name`; the doc test and the tests' renderers.
- **The gate tripped.** With the schema unboxed, `TableRef` was 120 bytes (80
  before), `FromItem` 144, `Join` 224, `CreateIndex` 288, `Reference` 112, a
  `ColumnConstraint` 168 and a `TableConstraint` 192. The stack test passed on 512 KiB
  and failed on 448, 10 runs of 10, and it failed there with the step's new inputs
  taken out, so the larger `TableRef` was the cause. I stopped and asked.
- **You chose to box the schema.** `QualifiedName` is 48 bytes, `TableRef` 88,
  `FromItem` 112, `Join` 192, `CreateIndex` 224, `Reference` 80, each constraint 160,
  `Statement` 384, `Update` 384, `Delete` 360, `Insert` 96, `CreateView` 88,
  `DropView` 56, `CreateTable` 104, `AlterTable` 128. The test passed on 448 KiB and
  failed on 384, 10 runs of 10 each. No test needed a change for the box.
- **Tests**: `qualified_tables_in_queries` (`FROM`, each kind of `JOIN`, a bare alias
  and `AS`, quoted in either part, in subqueries, `t.c` and `t.*` after `FROM s.t`,
  the spans) and `qualified_tables_in_schema_statements`; the four cases that had a
  qualifier as an error now have a third part as one; `FROM a.b.c`, `s.t.*`, `s.t.c`
  in a `WHERE`, `FROM s.` and the like as errors (`RENAME TO s.u` was one already);
  five inputs in the stack test with qualified tables at the bottom of the subqueries
  in `FROM` and beside each.
- **Break**: a third part taken by `parse_qualified_name` failed seven tests, among
  them `table_and_column_reference_errors`, `create_index_errors` and
  `foreign_key_errors`.

### Step 3: `DELETE` and `UPDATE`

- **Built**: `parse_update`, `parse_assignment`, `parse_delete`, `parse_write_limit`.
- **Tests**: `delete_statements`, `delete_errors`, `update_statements`,
  `update_errors`, `write_tails` (each of `WHERE`, `ORDER BY`, `LIMIT` and `OFFSET`
  in and out on each write: the ten combinations the grammar allows parse and the
  other six are errors), `limits_in_data_statements`, and the stack test's deepest
  expressions in a `SET` and in the `WHERE`, `ORDER BY`, `LIMIT` and `OFFSET` of each
  write.
- **The stack test then failed on 448 KiB**, 5 runs of 5, in the subqueries in `FROM`
  under `CREATE VIEW`, which had passed after step 2. Pass and fail at steps of
  64 KiB could not say why, so I measured in bytes: a throwaway test painted 900 KiB
  of a 1 MiB thread's stack, ran one input and read back the lowest byte changed.
  - A thread asked for 448 KiB could go 426,767 bytes below its first frame and not
    427,983. One asked for 400 KiB went as deep but for a frame, and one asked for
    384 KiB 361,103 bytes: the stack is rounded up to 64 KiB, as the rules file had
    inferred.
  - The deepest query (subqueries in `FROM` 16 deep, each holding 31 nested `CAST`s)
    touched 421,519 bytes as a statement and 426,335 as a view's query. That is
    within a frame of the 426,767 above and not over it: the two figures are not on
    one yardstick (the probe gives the address of its last frame, an input's figure
    is the lowest byte touched, and the stack test has frames of its own above
    `parse`), so they say the view's query was at the edge, which the test's
    failing agrees with, and not by how much it was over.
  - The cause was `parse_statement`'s frame. In a debug build a `?` in an arm keeps
    its own copies of the statement in the frame, about a kilobyte an arm, and the
    step had added two arms. `parse_create` did the same for a view.
  - With every arm one call that returns the `Result`, and one `?` after the
    `match`, the same input touches 416,863 bytes as a statement and 419,423 as a
    view's query. I did not measure in bytes before this plan, so how that compares
    with the parser as it was is not known.
- **After the trim** the test passed on 448 KiB and failed on 384, 10 runs of 10
  each.
- **Break**: an `ORDER BY` accepted with no `LIMIT` failed `delete_errors`,
  `update_errors` and `write_tails`.

### Step 4: `INSERT`

- **Built**: `parse_insert`, `parse_values_rows`, `parse_values_row`.
- **Tests**: `insert_statements`, `insert_errors`, `insert_of_many_rows` (100,000
  rows), the stack test's queries after `INSERT INTO t (a)` and its deepest
  expressions in a row of `VALUES` and in a later row.
- **The stack test** passed on 512 and 448 KiB and failed on 384, 10 runs of 10
  each, where it did after step 2. In bytes: the deepest query touches 419,103 as an
  `INSERT`'s, and the deepest expression in any of the 17 places a statement holds
  one 412,887. The margin on 448 KiB is about 7 KB.
- **Break**: `VALUES` taken as a view's query failed `insert_errors`.

### Step 5: the check against SQLite

SQLite 3.50.4 through Python 3.14's `sqlite3`, the double-quoted-string fallback off,
each statement on a fresh database holding tables `t` and `r`, an index and a view,
in `main` and in an attached `s`. The script and the example are not kept.

- **8,660 statements**: 7,346 accepted by both, 776 rejected by both, 180 only by
  SQLite, 355 only by the parser, and 3 that held two statements, which Python's
  `sqlite3` does not run.
- **Every one-sided statement is a row of section 7 or a reserved word the lists
  differ on.**
  - Only SQLite, 180: `ROLLBACK` as a name (86: every one of 43 positions, in either
    case) and 94 rows of section 7.
  - Only the parser, 355: `NOTHING`, `RETURNING`, `TRANSACTION` and `USING` as names
    (86 each), `INDEXED` as a bare alias (4), and a qualifier after `ON` in
    `CREATE INDEX` or after `REFERENCES` (7).
  - The other 31 words, the four more that are reserved and `VIEW` among them, got
    SQLite's answer in every position, and quoted every word did.
- **Three things the plan had not listed**, none a mistake: SQLite reserves `NOTHING`;
  it refuses `INDEXED` as a bare alias; and the dialect has no `||` operator, which
  it never had and `docs/sqlparse.md` did not say. All three are on that page now.
- **Values**: for the 302 `INSERT`s of literals that both accepted and SQLite ran,
  the rows it stored were the tree's values, but for one: with a column named twice
  (`INSERT INTO t (a, a) VALUES (1, 2)`) SQLite stores the first value, and the tree
  keeps both. For 840 views with a column list, `PRAGMA table_info` gave the tree's
  names, but for `(x, x)`, where SQLite calls the second `x:1`. Both are the SQL
  layer's to settle: the parser checks nothing across a statement.
- **Not run**, as section 12 said: a write with an `ORDER BY` or a `LIMIT`, which
  this SQLite refuses. Those forms rest on `write_tails` and the two error tests.

Of section 12's list of what was not checked, the sizes, clippy's answer, the stack
test and the five words in every position of a query are checked now. What MySQL,
PostgreSQL and SQL Server accept, and how a `tables` transaction is given up, are
not.

### After the review

A review of the working tree (22 November 2026) found no defect in the parser or the
AST. It ran some 280 inputs beyond the tests, and 18,377 through this parser and the
one of `22db8a1` side by side: no input both accept gave another tree, and the 82
that parsed before and do not now each fail on one of the five words. Four things
were fixed from it:

- **`docs/sqlparse.md` said `tables` has nothing behind `CREATE INDEX` on a table
  that exists, `DROP INDEX` and `ALTER TABLE`.** It has `create_index`, `drop_index`,
  `add_column` and `drop_column` since `docs/schema-change-plan.md`; only the two
  `RENAME`s have nothing. The sentence was older than this plan, which had edited it
  and kept the claim.
- **Step 3's two stack figures were not reconciled** (426,335 bytes "overflowed" where
  a thread "could go 426,767"). They are not on one yardstick, and the notes and the
  rules file now say so.
- **A case of `qualified_tables_in_queries` asserted nothing about its subquery.** The
  qualified tables in an `EXISTS`, an `IN`, a `NOT IN` and a scalar subquery are now
  asserted through the `WHERE`.
- **No test refused an over-deep query held by a view or an `INSERT`.**
  `limits_in_held_queries` has the three limits at the values a statement's query
  has them, under both statements. The parser was right already.

Left as they are: three errors that name some of what could stand there and not all
(`INSERT INTO t x` is `` expected `VALUES` or `SELECT` `` though `(` could follow), as
the older statements' do; `ASC` on a view's column, tested for `COLLATE` and `DESC`
alone.
