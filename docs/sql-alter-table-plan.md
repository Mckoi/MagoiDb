# ALTER TABLE ADD and DROP COLUMN: design plan

`ALTER TABLE` parses today and is refused whole (`Unsupported`, `ALTER TABLE`). `tables`
already has the two calls behind its `ADD` and its `DROP` (`Tx::add_column`, which takes
the value the column holds in the rows written before it, and `Tx::drop_column`), built by
`docs/schema-change-plan.md`. This plan runs those two actions through the SQL layer: a
statement planned and checked whole, then one call on `tables`, as the four schema
statements are. The two `RENAME`s stay refused: `tables` has no call behind them.

```text
ALTER TABLE users ADD COLUMN plan TEXT NOT NULL DEFAULT 'free'
  users: 3 rows before it

today                              with this plan
Unsupported "ALTER TABLE"          the schema written and no row: each of the 3 rows
                                   reads plan = 'free', its fill value; a row inserted
                                   after gives its own value, and an INSERT whose
                                   column list leaves plan out is refused (NOT NULL)

EXPLAIN, today: the same refusal   alter table users
                                     add column: plan TEXT NOT NULL
                                     fill: 'free'

  by the rules of this plan and of docs/client/tables.md section 6; not run
```

**Status:** written on 2 December 2026 against `3eea76e`. **Built**, its three steps, by 3
December 2026: the [Implementation notes](#implementation-notes) give each step's report, the
choices the build made and the deliberate breaks. You confirmed
every one of its [assumptions](#assumptions) as written the same day: 1, 2, 3 and 8 each put
with its other choices (the renames left, `DEFAULT` the fill alone, `CREATE TABLE`'s `DEFAULT`
left, the script tests in the folders there are), then the other six together at your word.
No assumption is open. A review of the plan the same day added four points, each checked
against the code: `plan/block.rs`' match of a node's parts (section 2), a second `DEFAULT`
refused before its expression is read (section 4), a constraint's index asked first on a
`DROP` (section 5), and the edges of section 12's tests. Section 16 says what I read, what I
ran and what I did not check. SQLite 3.50.4 was run for every case its rules are compared
with (section 16).

In short:

1. **`ALTER TABLE t ADD [COLUMN] c TYPE [constraint ...]`** (section 4): the column's
   name, type, `NOT NULL` and `COLLATE` as `CREATE TABLE` takes them, and a `DEFAULT`,
   which is the column's **fill value**: what every row written before it reads. One call,
   `Tx::add_column`. No row is read or written.
2. **The fill is not a default** (assumption 2, as you decided for `tables` on 21 November
   2026): an `INSERT` that leaves the column out gives NULL, as for any column, and is
   refused for a NOT NULL one. SQLite's `DEFAULT` is both; that is the other choice.
3. **`ALTER TABLE t DROP [COLUMN] c`** (section 5): one call, `Tx::drop_column`; refused
   with a span where an index names the column, and for the last column.
4. **Every refusal the planner can make it makes with a span** (section 6), before
   `tables` is called, as `plan/schema.rs` does for the other schema statements; what it
   cannot (4,024 columns over a table's life, a smallest row that no longer fits) comes
   back from the call as `Db`.
5. **`EXPLAIN`** writes the change (section 8); **`RENAME`** stays `Unsupported`, and the
   tests that used `ALTER TABLE ... ADD` as their example of a refused statement take a
   `RENAME` (section 12).

Three build steps: the statement; the stack and the deliberate breaks; the guide, the
rules files and the tidy-up.

Eight things are easy to miss:

- **A fill value is not a default, at either layer.** `docs/client/sql.md` says so today
  ("A column the list leaves out is NULL ... the fill is what rows written before it read
  as, not a default"), and `src/sql/tests/insert.rs`' `a_dropped_and_an_added_column`
  pins it: the writes plan's deliberate break "a column left out given the fill value"
  failed it. Under SQL, `DEFAULT` is the only spelling there is for the fill, so the guide
  must say plainly that it is not a default.
- **A NOT NULL column needs a fill that is not NULL, on an empty table too.** `tables`
  refuses NULL as a NOT NULL column's fill whatever the rows, since a row another
  transaction inserted meanwhile merges and reads the fill (`docs/client/tables.md`,
  section 6's table: "Inserts into `t` | Adds a column to `t` | Merged; A's row reads the
  fill value"). SQLite takes `NOT NULL` with no default on an empty table (run).
- **The rule of names, not `tables`', finds a duplicate.** `tables` refuses a name a live
  column has as stored; `CREATE TABLE` refuses two columns whose names match without
  regard to ASCII case (`names::taken`). `ADD COLUMN A` beside a column `a` is refused,
  as SQLite refuses it (run).
- **A dropped column's name is free**, and its slot stays: a table takes 4,024 columns over
  its life, dropped ones counted. `ADD c ... ; DROP c; ADD c ...` is three slots.
- **`system.columns`' positions are the live order**, so a drop renumbers the columns after
  it (`system.rs`, `columns`: `i + 1` over `Table::columns()`).
- **Every change of schema conflicts with every other**, on any table, and a transaction
  that wrote rows of a table altered since it began is a serialization failure of that
  table (`docs/client/tables.md`, section 6). An `ALTER TABLE` inherits both.
- **A schema statement binds no parameter** (`params.rs`, `parameters`: "A schema
  statement binds no parameter"), so `DEFAULT (?)` is refused (assumption 4), and a value
  given to an `ALTER TABLE` is `Parameter`, `Unused`, as for `CREATE TABLE`.
- **Ten places use `ALTER TABLE ... ADD` or `DROP` as their example of a statement the
  layer does not run**, two of them the script runner's own tests of an `Unsupported` with
  no span. They take a `RENAME` (section 12), which stays refused and has no span.

## 1. Terms

- **The schema-change plan**, **the writes plan**, **the statistics plan**:
  `docs/schema-change-plan.md`, `docs/sql-writes-plan.md`, `docs/sql-statistics-plan.md`.
- **A fill value**, **a fill**: what `Tx::add_column` is given, kept in the schema and
  never changed, read by every row written before the column was added
  (`docs/client/tables.md`, section 6). `Value::Null` gives none.
- **Live columns**: `Table::columns()`, the columns not dropped, in the order added.
- **Run**: checked against SQLite 3.50.4 through Python 3.14's `sqlite3` (section 16).

## 2. What changes, and what does not

**Changes.** `plan.rs`' dispatch: `Statement::AlterTable` planned, its two `RENAME`s
refused. `plan/schema.rs`: `alter_table`. `Node::AlterTable`, an arm of `exec::run` (one
call on `tables`), one of `explain.rs`' `Writer::node`, and one in `plan/block.rs`'
exhaustive match of a node's parts (`node_parts`, which `is_finished` reads: a schema
statement's node holds none). A `Place` of the walk for a `DEFAULT` (`expr/bind.rs`). The
`sql` binary's `HELP` (its result of a schema statement, `ok`, is its match's default arm
already).

**Does not change.** Nothing of `tables`, of `sqlparse`
(the grammar takes the four actions already), of any other statement's plan, of the
merge, or of what a commit conflicts with. `INSERT`'s rule for a column its list leaves
out. Statistics: an analysis keeps each index's values, and no index names a column added
or dropped (a dropped column is named by none, section 5).

## 3. The statement

```sql
ALTER TABLE users ADD COLUMN plan TEXT NOT NULL DEFAULT 'free'
ALTER TABLE users ADD note TEXT COLLATE nocase
ALTER TABLE users DROP COLUMN note
ALTER TABLE users DROP note
ALTER TABLE users RENAME TO people           -- Unsupported
ALTER TABLE users RENAME COLUMN a TO b       -- Unsupported
```

- **Grammar** (`sqlparse`, `parse_alter_table`, unchanged): `ALTER TABLE qualified_name`
  and one action, `ADD [COLUMN] column`, `DROP [COLUMN] name`, `RENAME TO name` or `RENAME
  [COLUMN] from TO to`; `COLUMN` a contextual word. No `IF EXISTS`, no `ADD CONSTRAINT`,
  no `ALTER COLUMN`, one action a statement (`docs/sqlparse.md`).
- **The table** (`names::unqualified`, then `names::table`): a qualifier other than
  `system` is `NoSchema`; `system` is `Invalid`, `the tables of the schema `system` cannot
  be changed`, at the qualifier, as every schema statement's; a table not there is
  `NoTable`, at its name. SQLite refuses its own tables (`table sqlite_master may not be
  altered`, run).
- **`RENAME`**, either: `Unsupported`, `ALTER TABLE ... RENAME`, with no span (the statement
  carries none, and the action has no span of its own), before any name is looked up, as a
  statement the layer does not run is refused whole: `ALTER TABLE nope RENAME TO x` is
  `Unsupported`, as `ALTER TABLE nope ADD b TEXT` is today.
- **It gives no rows**, as a schema statement does: no columns, no rows, `rows_changed()`
  0. It runs in the statement's transaction, committed or dropped with the rest.

## 4. `ADD COLUMN`

The column is planned by `plan/schema.rs`' `column`, the function `CREATE TABLE` plans
each of its columns with, which takes the name, the type, `NOT NULL` and `COLLATE` as it
does today (a `COLLATE` on a column that is not TEXT, or a second one, `Invalid`; a
collation the handle lacks `NoCollation`). Then:

- **`PRIMARY KEY` and `UNIQUE`**: `Unsupported`, `a PRIMARY KEY or UNIQUE column added to a
  table`, at the constraint (assumption 5). SQLite refuses both (`Cannot add a PRIMARY KEY
  column`, `Cannot add a UNIQUE column`, run).
- **`CHECK` and `REFERENCES`**: `Unsupported` at the constraint, as in `CREATE TABLE`.
  SQLite takes both (run).
- **`DEFAULT`**: the fill value (section 4.1). A second one is `Invalid`, `a second DEFAULT
  on a column`, at the second, before its expression is walked, bound or evaluated, as a
  second `COLLATE` is refused before its collation is looked up: `DEFAULT 1 DEFAULT (1 /
  0)` is `Invalid`, not the division's `Evaluation`. `CREATE TABLE`'s `DEFAULT` stays
  `Unsupported` (assumption 3): `column` is told which statement it plans for.
- **The name**: refused `DuplicateColumn`, at the name, where a live column's name matches
  it without regard to ASCII case (`names::taken`, as `CREATE TABLE` checks its own).
- **The call**: `Tx::add_column(&table, &column, &fill)`, which adds the column in the next
  slot, writes the schema and nothing of the rows, and returns the new handle.

### 4.1 The `DEFAULT`, a fill value

- **Its form** (assumption 4): what the parser takes after `DEFAULT` (a literal, `-` and a
  number, or an expression in parentheses), **settled when the plan is made**, as a `LIMIT`
  is: bound by a binder of no sources (a column is `NoColumn`), through the walk with a
  `Place` of its own that refuses an aggregate (`Invalid`, as anywhere outside a select
  item, `HAVING` and `ORDER BY`), a subquery (`Unsupported`, `a subquery in DEFAULT`, by
  the walk's whole test of one, which `Place::Window` takes today: a scalar subquery,
  `EXISTS`, `IN (SELECT ...)`, a quantified comparison and a row compared with a subquery)
  and a parameter (`Unsupported`, `a parameter in DEFAULT`), a row value refused as
  anywhere a row may not stand, then folded and evaluated: `DEFAULT
  (1 + 2)` is 3, `DEFAULT (CAST(1 AS REAL))` 1.0, `DEFAULT (upper('a'))` `'A'`; one that
  fails (`DEFAULT (1 / 0)`) is its `Evaluation` error, from `create_plan`. SQLite takes
  literals alone (`(1 + 2)`, `(abs(-3))` and `(?)` refused, run).
- **Its type**: the column's, by `write.rs`' `check_stored` (made `pub(super)`), the check
  an `INSERT`'s value takes: an INTEGER for a REAL column is `Type`, `a value for a REAL
  column`, at the `DEFAULT`'s expression; an untyped NULL is taken. SQLite stores `'x'` in
  an INTEGER column (run).
- **NULL**: no fill; the column reads NULL in the rows before it. For a NOT NULL column, no
  `DEFAULT` or one whose value is NULL (`DEFAULT NULL`, and `DEFAULT (CAST(NULL AS
  INTEGER))`, which is typed and passes the type's check) is `Invalid`, checked once every
  constraint is read, so that `DEFAULT NULL NOT NULL` is refused as `NOT NULL DEFAULT
  NULL` is, `a NOT NULL column added with no DEFAULT, or a NULL
  one`, at the column's name: whatever the rows, since a row another transaction writes
  meanwhile reads the fill (section 9). SQLite refuses it but on an empty table (`Cannot
  add a NOT NULL column with default value NULL`, run).
- **Its length**: a TEXT or a BLOB over 255 bytes is `Invalid`, `a DEFAULT over 255 bytes`,
  at the expression, before `tables` would refuse it (`BadDefinition`, no span).
- **Its collation**: none of its own. A TEXT fill is a value; the column's collation
  compares it as any other.
- **It is not a default** (assumption 2): an `INSERT` that leaves the column out gives NULL,
  and is refused when the column is NOT NULL (`Invalid`, `the column list leaves out a
  column that is NOT NULL`, as today). A row written again (an `UPDATE`) holds the fill as
  its own value (`docs/client/tables.md`, section 6).

## 5. `DROP COLUMN`

- **The column**: found among the live columns by the rule of names (`names::column`),
  `NoColumn` at its name. SQLite finds it without regard to case (run).
- **An index that names it** (assumption 6): `Invalid` at the column's name, before
  `tables` would refuse it (`ColumnInUse`, no span): where any index that names it is a
  constraint's (a primary key, or a `UNIQUE` of `CREATE TABLE`), `a column of a PRIMARY KEY
  or UNIQUE constraint is dropped only with its table`, since nothing in the dialect drops
  a constraint, whatever other index names it too (the constraints' indexes asked first);
  else `a column an index names: drop the index first`. SQLite refuses each
  (`cannot drop PRIMARY KEY column`, `cannot drop UNIQUE column`, `error in index t_a after
  drop column`, run).
- **The last column**: `Invalid`, `the last column of a table`, at its name. SQLite refuses
  it (`no other columns exist`, run).
- **The call**: `Tx::drop_column(&table, name)`, which writes the schema and nothing of the
  rows; the column's values and large values stay in each row until it is next written.

## 6. The order of refusals

A `RENAME` is refused whole, before any name is looked up, as any statement the layer does
not run. Otherwise as `CREATE INDEX`, the other schema statement on a table that exists,
which finds its table first and then refuses its parts in the order written
(`sqltests/refused/schema-parts.sqltest`, `parts-of-create-index`):

- **`ADD`**: the table (its qualifier, then its name); the column's name among the live
  columns; its constraints in the order written, each refused or taken as `CREATE TABLE`'s
  `column` takes it (`PRIMARY KEY`, `UNIQUE`, `CHECK` and `REFERENCES` `Unsupported`; a
  `COLLATE` on a column that is not TEXT, a second one, a collation the handle lacks; a
  second `DEFAULT`), a `DEFAULT` settled where it stands (the walk's refusals of a
  subquery, a parameter and an aggregate, then its names, its type, its value and its
  length); then, the constraints all read, NULL or nothing for a NOT NULL column; and last
  a value no parameter used.
- **`DROP`**: the table; the column; an index that names it; the last column; and a value
  no parameter used.

So `ALTER TABLE nope ADD c INTEGER PRIMARY KEY` is `NoTable`, as `CREATE INDEX i ON nope (a)
WHERE a > 0` is, and `ALTER TABLE t ADD c INTEGER CHECK (c > 0) COLLATE nope` is
`Unsupported`, its `CHECK` written first.

## 7. Within one transaction

`execute` plans each statement against the transaction it is given, reading the table's
handle then, so a statement after an `ALTER TABLE` sees the new schema: `SELECT *` gives
the new column last, or not the dropped one, and an `INSERT` with no column list takes a
value for each live column. A row inserted before the `ADD` in the same transaction reads
the fill, as a row of the base does. `tables`' tests hold the reads across random changes
(`alter`'s `rows_across_random_changes_read_as_a_model`) and an insert after an alter in one
transaction (`an_insert_after_an_alter_leases_and_merges`); an insert before an `ADD` in the
same transaction I did not find there, and step 1's test holds it through SQL (section 12).
A `Plan` made by `create_plan` before an `ALTER TABLE` holds the old handle, and nothing
runs a `Plan` (`docs/client/sql.md`, section 9).

## 8. `EXPLAIN`

```text
alter table users
  add column: plan TEXT NOT NULL
  fill: 'free'

alter table users
  drop column: note
```

The `add column:` line is `CREATE TABLE`'s `column:` text (`explain.rs`, `column_text`),
and `fill:` the value as an expression writes a constant, left out where there is none
(assumption 7). `EXPLAIN ESTIMATE` writes the same: a schema statement has no `estimate:`
line. Under `EXPLAIN` the statement is planned whole, so each refusal of section 6 is
`EXPLAIN`'s too, and nothing is altered.

## 9. Two transactions

Nothing new: `tables` decides, and section 6 of `docs/client/tables.md` states it. Through
SQL, from one head, A committed first:

| A runs | B runs | B's commit |
| --- | --- | --- |
| `ALTER TABLE t ADD c ...` | `INSERT INTO t ...` | Serialization failure, table `t`; run again, the insert plans against the new schema |
| `INSERT INTO t ...` | `ALTER TABLE t ADD c ...` | Merged; A's row reads the fill |
| `INSERT INTO t ...` | `ALTER TABLE t DROP c` | Merged |
| `ALTER TABLE t ...`, or any other change of schema | `ALTER TABLE u ...` | Serialization failure, the catalog |

## 10. What a statement gives

- **Reads after an `ADD`**: a row written before it reads the fill in the column (NULL with
  none); `SELECT *` and a system table's rows show the column last.
- **Reads after a `DROP`**: the column is in no read, no `*` and no system table's rows;
  its name is free for a column added later, which reads its own fill, not the dropped
  values (`tables` holds it: `a_row_written_after_a_drop_loses_the_dropped_value`).
- **`system.columns`**: positions are the live order, renumbered by a drop.
- **Other statements' plans** do not move: a plan reads the schema it is made against.

## 11. The stack

- **`Node::AlterTable` is boxed**, `Node::AlterTable(Box<AlterTable>)`, `AlterTable` holding
  the table's handle and an action, `Add { column, fill }` or `Drop { column }`: a `Column`
  and a `Value` inline would widen `Node`, whose every variant sits in the frames of the
  derived traits under every level of subqueries.
- **The `DEFAULT`'s expression** is bound and evaluated once, as a `LIMIT`'s is, through the
  binder's and the evaluator's walks, which recurse once a level: `depth` gains a shape, an
  `ADD` whose `DEFAULT` is the deepest constant expression the parser takes, run on 448 KiB
  (and on the 1 MiB `depth` runs on).

## 12. Tests

**By hand** (`src/sql/tests/alter_table.rs`, new, beside `create_table.rs`):

- `ADD` of each type, with and without `NOT NULL`, `COLLATE` and a `DEFAULT` of each type (a
  literal, a negative number, `(1 + 2)`, a `CAST`, a function, TRUE, a blob); the rows read
  after, by `SELECT *`, a `WHERE` on the column, and an index built on it after
  (`CREATE INDEX`, which reads the fill); an `INSERT` after, the column given, left out
  (NULL), and left out where NOT NULL (refused).
- `DROP`: the rows after, `SELECT *`, the name taken again by an `ADD` (its own fill).
- Every refusal of sections 3 to 6, its kind, its text and its span, and its order where two
  meet; and each refused statement changing nothing (`tx.table(..)`'s schema the same).
- One transaction: an insert, an `ADD`, an insert, committed; the rows read on the head,
  and after a commit off the head beside another client's rows (section 7).
- `system.columns` after an `ADD` and after a `DROP` (positions renumbered);
  `system.statistics` unchanged by either.
- `EXPLAIN` and `EXPLAIN ESTIMATE` of each action (section 8).
- A prepared `ALTER TABLE ... ADD` run twice: the second `DuplicateColumn`.
- A value given to an `ALTER TABLE`: `Parameter`, `Unused`.
- The edges: `NOT NULL DEFAULT (CAST(NULL AS INTEGER))` refused; the constraints in either
  order (`DEFAULT NULL NOT NULL` refused, `DEFAULT 'x' COLLATE nocase` and `COLLATE nocase
  DEFAULT 'x'` both a `nocase` column filled with `'x'`); `DEFAULT 1 DEFAULT (1 / 0)`
  `Invalid`; a `DEFAULT` of each form of subquery (a scalar, `EXISTS`, `IN (SELECT ...)`, a
  quantified comparison, a row compared with a subquery) `Unsupported`; a column named by
  a constraint's index and another index, dropped: the constraint's text.

**`depth`** (`src/sql/tests/depth.rs`): section 11's shape.

**Script files**, in the folders there are (assumption 8): `sqltests/schema/alter-table.sqltest`,
new (the rows after each action, the fill of each type, `system.columns`); the refusals in
`sqltests/refused/schema-parts.sqltest`; the plans in `sqltests/explain/writes.sqltest`,
beside `CREATE TABLE`'s; section 9's rows in `sqltests/transactions/two-clients.sqltest`.
`sqltests/grammar/schema.sqltest` parses the four actions already.

**Edited expectations**, each a statement the layer does not run, which takes `ALTER TABLE t
RENAME TO u` (`Unsupported`, `ALTER TABLE ... RENAME`, no span) in place of `ALTER TABLE t
ADD b TEXT` or `DROP COLUMN a`:

| File | Test |
| --- | --- |
| `sqltests/refused/statements.sqltest` | `statements`, `statements-explained`, `unsupported-comes-before-parameters`, `a-refused-statement-leaves-the-transaction-usable` |
| `sqltests/transactions/one-client.sqltest` | the refused statement among its steps |
| `src/sql/tests/explain.rs` | `EXPLAIN ALTER TABLE t ADD z TEXT` |
| `src/sql/tests/pipeline.rs` | the prepared `ALTER TABLE t ADD COLUMN b INTEGER`, and the two `ALTER TABLE` rows of its list of refused statements (which gains `RENAME COLUMN`) |
| `src/sqltest/tests/must_fail.rs` | `a-span-on-an-error-with-none` |
| `src/sqltest/tests/must_pass.rs` | `an-error-with-no-span` |

Each step lists every expectation it edited; an edit no rule accounts for stops the step.

**Deliberate breaks**, each made, seen to fail a named test, and put back (step 2):

| Break | Fails |
| --- | --- |
| The duplicate name compared as stored, not by the rule | `alter_table` (`ADD A` beside `a`) |
| A `DEFAULT` of another type passed to `tables` | `alter_table` (the `Type` at its span) |
| A NULL fill of a NOT NULL column passed to `tables` | `alter_table` (the `Invalid` at the name) |
| A TEXT `DEFAULT` over 255 bytes passed to `tables` | `alter_table` |
| `DROP` of a column an index names passed to `tables` | `alter_table`, `sqltest::refused` |
| `DROP` of the last column passed to `tables` | `alter_table` |
| A column left out of an `INSERT` given its fill (the writes plan's break, again) | `insert`'s `a_dropped_and_an_added_column`, `sqltest::schema` |
| A parameter in a `DEFAULT` bound, as a `LIMIT`'s is | `alter_table` (the `Unsupported` at it) |
| `fill:` written for a column added with none | `explain`, `sqltest::explain` |

## 13. Documentation

- **`docs/client/sql.md`**: its opening (five schema statements); section 1 (a schema
  statement is one call on `tables`, `add_column` and `drop_column` among them); section 4,
  `ALTER TABLE` after `DROP INDEX` (its two actions, the `DEFAULT` as a fill and not a
  default, each refusal, what it reads and writes, that it conflicts as every change of
  schema does, `RENAME` refused); the `INSERT` bullet on a column left out (an added
  column's `DEFAULT` is its fill, not a default); `EXPLAIN`'s table (`alter table`, `add
  column:`, `fill:`, `drop column:`); "Every other statement" (`ALTER TABLE ... RENAME`);
  section 7 (`system.columns`' positions after a drop); section 8 (`ALTER TABLE` among the
  changes of schema); section 9 (the renames, `ADD COLUMN`'s keys, `CREATE TABLE`'s
  `DEFAULT`, `DEFAULT` as a default); section 10, a rule: an added column's `DEFAULT` fills
  the rows before it, and an `INSERT` still gives its value. Each new claim run as
  `.claude/rules/client-guide.md` says.
- **`docs/client/introduction.md`**, section 4, where it lists what `sql` runs; and
  **`docs/client/tables.md`** section 6, a line that `ALTER TABLE` runs the two calls.
- **`docs/sqlparse.md`**: "The parser accepts more than the table model can run": the layer
  now runs `ADD` and `DROP`.
- **`.claude/rules/sql.md`**: the status; `plan/schema.rs`' line (the column planned for
  either statement, the fill settled as a `LIMIT` is, the refusals made before `tables`);
  the tests' list. **`.claude/rules/sqltest.md`**: the new file and the edited ones, the runner's two tests
  among them.
- **`AGENTS.md`**: the plan out of "Plans not built yet".
- **`docs/remaining_work.md`**: section 1; section 3; section 5's "Statements the layer
  refuses" and section 7's "Outside the order" (`ALTER TABLE ... ADD COLUMN` and `DROP
  COLUMN`), built; section 15's list entered.

## 14. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D warnings`
and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo fmt`. No step
makes a commit.

1. **`ALTER TABLE ... ADD` and `DROP`.** Sections 3 to 8 and 10; the `sql` binary's `HELP`.
   - Tests: `alter_table`; the script files; the edited expectations.
   - Done when: the checks pass, and no plan of another statement moved.
2. **The stack and the deliberate breaks.** Section 11; every break of section 12.
   - Done when: `depth` passes on 1 MiB and on 448 KiB, 10 runs of 10, every shape that
     passes today; every break was made and put back, each file then compared with a copy
     made before.
3. **The guide, the rules files and the tidy-up.** Section 13.

Estimate: step 1 a few hours, the others an hour each.

## 15. Later, and not part of this plan

- **`RENAME TO` and `RENAME COLUMN`**: calls in `tables` first, with the catalog's name, the
  record of index names (an invented key name keeps the old table's name), statistics by
  id (unchanged), and the merge's conflicts.
- **`DEFAULT` as a default**: an `INSERT` that leaves a column out taking a value the schema
  keeps (assumption 2's other choice), and `CREATE TABLE`'s `DEFAULT` with it.
- **`ADD COLUMN` with a key**: a `UNIQUE` or `PRIMARY KEY` column built with its index in
  one statement (assumption 5's other choice).
- **`ADD CONSTRAINT`, `ALTER COLUMN`, several actions in one statement, `IF [NOT] EXISTS`**:
  the grammar's first.
- **A column's fill in `system.columns`** (assumption 7's other choice).
- **Reclaiming a dropped column's space**: its values stay until each row is written again
  (`docs/remaining_work.md`, section 5, "Reclaiming space").

## 16. What I checked

**Read:** `sqlparse`'s `AlterTable`, `AlterAction`, `ColumnDef` and `parse_alter_table`;
`tables`' `Tx::add_column` and `drop_column` and their errors (`DuplicateColumn`,
`WrongValue`, `NotNull`, `BadDefinition`, `ColumnInUse`); `docs/client/tables.md`, section
6; `src/sql/plan/schema.rs` whole; `plan.rs`' dispatch; `write.rs`' `column_list` and
`check_stored`; `order.rs`' `settle`; `expr/bind.rs`' `Place` and `check_supported` (its
test of a subquery under `Place::Window`); `plan/block.rs`' match of a node's parts;
`params.rs`' `parameters`; `explain.rs`' schema statements and `column_text`; `exec.rs`'
schema arms; `system.rs`' `columns`; the tests that name `ALTER TABLE`; the schema-change
plan's decision on fill values (its assumption 3 and "Raised by 3") and the writes plan's
(its section on `INSERT` and its deliberate break); `tables`' `alter` tests' names and two
of them.

**Run**, SQLite 3.50.4 (Python 3.14.3's `sqlite3`), on a table `t (id INTEGER PRIMARY KEY, a
INTEGER, b TEXT COLLATE nocase, u INTEGER UNIQUE)` with an index on `a` and two rows:

| Statement | SQLite |
| --- | --- |
| `ADD COLUMN c INTEGER` | the rows read NULL |
| `ADD c INTEGER DEFAULT 5`, then an `INSERT` leaving `c` out | every row 5, the new one too |
| `ADD c INTEGER NOT NULL` | `Cannot add a NOT NULL column with default value NULL`; on an empty table, taken |
| `ADD c INTEGER NOT NULL DEFAULT 0` | the rows read 0 |
| `... NOT NULL DEFAULT NULL` | refused, as with none |
| `ADD c INTEGER PRIMARY KEY`, `... UNIQUE` | `Cannot add a PRIMARY KEY column`, `Cannot add a UNIQUE column` |
| `ADD c INTEGER CHECK (c > 0)`, `... REFERENCES t (id)` | taken |
| `DEFAULT (1 + 2)`, `(abs(-3))`, `(1/0)`, `CURRENT_TIMESTAMP` | `Cannot add a column with non-constant default` |
| `DEFAULT (?)` | `default value of column [c] is not constant` |
| `ADD a INTEGER`, `ADD A INTEGER` | `duplicate column name` |
| `ADD c INTEGER DEFAULT 'x'` | taken, the rows hold TEXT |
| `DROP COLUMN c`, `DROP c`, `DROP COLUMN C` | dropped |
| `DROP COLUMN a` (indexed), `id`, `u` | `error in index t_a after drop column`, `cannot drop PRIMARY KEY column`, `cannot drop UNIQUE column` |
| `DROP COLUMN nope` | `no such column` |
| `DROP` of a table's one column | `cannot drop column "x": no other columns exist` |
| `ADD c ... DEFAULT 1`, `DROP c`, `ADD c TEXT` | the new `c` reads NULL |
| `ALTER TABLE sqlite_schema ADD c INTEGER` | `table sqlite_master may not be altered` |
| `RENAME COLUMN b TO bb` | taken |

**Not checked:** the stack (section 11) before the build; the plans of other statements, by
running the suite; an insert, an `ADD` and an insert in one transaction committed off the
head, through SQL (`tables`' tests cover it below SQL); the `sql` binary's output.

## Assumptions

Each is mine, with its other choice. **All ten confirmed by you as written**, 2 December
2026: the three that set the plan's reach and 8, each put with its other choices; the other
six together, at your word.

1. **`ADD` and `DROP` alone**; the two `RENAME`s stay `Unsupported`, `ALTER TABLE ...
   RENAME`. *Other choice:* the renames too, after calls in `tables` (section 15).
   **Confirmed by you as written.**
2. **A `DEFAULT` on `ADD COLUMN` is the fill value alone**: the rows written before the
   column read it, and an `INSERT` that leaves the column out gives NULL (refused for NOT
   NULL), as you decided for `tables` on 21 November 2026 ("Existing rows only", the
   schema-change plan's "Raised by 3") and the writes plan pins
   (`a_dropped_and_an_added_column`). A departure from SQLite, stated in the guide.
   *Other choice:* SQLite's, the fill also what an `INSERT` that leaves the column out
   takes (run): a public read of the fill in `tables`, `INSERT`'s rule changed, that
   decision reversed for SQL, and a build step more (section 14). *A third:* no `DEFAULT`
   on `ADD COLUMN`, so that only a nullable column is added, reading NULL. **Confirmed by
   you as written.**
3. **`CREATE TABLE`'s `DEFAULT` stays `Unsupported`**, so that `DEFAULT` runs in `ADD COLUMN`
   alone. *Other choice:* `CREATE TABLE` takes it too, as a fill `tables` keeps for a column
   made with its table (no row reads it before an insert, so it is a default or nothing:
   it waits for assumption 2's other choice). **Confirmed by you as written.**
4. **A `DEFAULT` is settled when the plan is made, as a `LIMIT` is**: a literal, a negative
   number, or a parenthesised expression of constants and functions, folded; no column, no
   subquery, no parameter, no aggregate. *Other choices:* literals alone, as SQLite (run);
   or a parameter too, as a `LIMIT` takes one (the parameter walk then reaches the
   `DEFAULT`). **Confirmed by you as written.**
5. **`PRIMARY KEY` and `UNIQUE` on `ADD COLUMN` are `Unsupported`**, as SQLite refuses them
   (run). *Other choice:* a `UNIQUE` column added with its constraint's index in one
   statement, `add_column` then `create_index`, `BuildWithRows` and the catch-up then
   applying to it. **Confirmed by you as written.**
6. **A `DROP` of a column an index names is refused by the layer**, `Invalid` at the
   column's name, two texts (a constraint's index; another index). *Other choice:*
   `tables`' `ColumnInUse` passed on as `Db`, which names the index but has no span. **Confirmed by you as written.**
7. **`EXPLAIN` writes `alter table <name>` and an action line, and a `fill:` line where
   there is one; `system.columns` shows no fill.** *Other choice:* a column `fill` in
   `system.columns` (`default` is a reserved word). **Confirmed by you as written.**
8. **Script tests in the folders there are**: a new file in `sqltests/schema/`, and cases in
   `refused/`, `explain/` and `transactions/`. *Other choice:* a folder of their own,
   `sqltests/alter/`. **Confirmed by you as written.**
9. **A NOT NULL column needs a fill that is not NULL, on an empty table too**, as `tables`
   has it. SQLite takes one with none on an empty table (run). *Other choice:* none without
   a change to `tables`' merge (a row written meanwhile would read NULL in a NOT NULL
   column). **Confirmed by you as written.**
10. **What is left** is section 15's list, entered in `docs/remaining_work.md`. *Other
    choice:* any of it built here. **Confirmed by you as written.**

## Implementation notes

**Step 1: `ALTER TABLE ... ADD` and `DROP`** (2 December 2026), sections 3 to 8 and 10.
`plan.rs`: `Node::AlterTable(Box<AlterTable>)`, `AlterTable` the table's handle and an
`Alter`, `Add { column, fill }` (`Value::Null` for no fill) or `Drop { column }`, the stored
name; the dispatch's arm one call, `schema::alter_table(&cx, alter, &mut uses)`.
`plan/schema.rs`: `alter_table` refuses either `RENAME` whole (`Unsupported`, `ALTER TABLE ...
RENAME`, no span) before `names::unqualified`, then finds the table as `create_index` does;
`add_column` (the name by `names::taken` over the live columns, then `column`, then NOT NULL
with no fill or a NULL one), `fill` (not inlined: `check_supported` with `Place::Default`, a
binder of no sources, `write::check_stored`, one `eval`, the 255-byte check) and
`drop_column` (`names::column`, a constraint's index asked first, then any index, then the
last column). `column` takes `For::Create { at, keys }` or `For::Add(settle)` and returns the
column with its fill: `CREATE TABLE`'s keys and `DEFAULT` as they were, `ADD`'s keys
`Unsupported`, and a second `DEFAULT` refused before `settle` is called. `expr/bind.rs`:
`Place::Default`, its subquery refusal by `Place::no_subquery` (`a subquery in LIMIT or
OFFSET`, `a subquery in DEFAULT`), and a parameter refused in the walk where it is met
(`a parameter in DEFAULT`). `plan/write.rs`: `check_stored` `pub(super)`. `exec.rs`: one arm,
`add_column` or `drop_column`. `explain.rs`: `alter table <table>`, then `add column:` (the
`column:` text of `CREATE TABLE`) and `fill:` (left out for `Value::Null`), or `drop column:`.
`plan/block.rs`: `node_parts`' arm. `src/bin/sql.rs`: `HELP`, run by hand (an `ADD` with a fill
read back, an `EXPLAIN` of a `DROP`, a `DROP` of a key's column and a `RENAME` refused, the
help).

Tests: `src/sql/tests/alter_table.rs`, new, 13 tests (section 12's list, its edges among
them); `explain.rs`' `schema_statements` takes five `ALTER TABLE`s, one an `ADD` with no fill
and one with `DEFAULT NULL`, for break 9. Scripts: `sqltests/schema/alter-table.sqltest`, new
(5 tests); `refused/schema-parts.sqltest`, 4 tests (`the-table-of-alter-table`,
`parts-of-add-column`, `parts-of-drop-column`, `alter-table-explained`);
`explain/writes.sqltest`'s `each-schema-statement` given four `ALTER TABLE`s, one an `ADD` with
no fill; `transactions/two-clients.sqltest`, 3 tests, section 9's rows (an `ADD` then an
insert, a serialization failure of `t`, run again `Invalid`; an insert then an `ADD`, merged,
its row reading the fill, and an insert then a `DROP`, merged; two `ALTER TABLE`s of two
tables, the catalog). 618 script tests.

Edited expectations, each in section 12's table and no other: `refused/statements.sqltest`'s
four tests and `transactions/one-client.sqltest`'s refused step take `ALTER TABLE t RENAME TO
u` (`ALTER TABLE ... RENAME`, `@span none`); `explain.rs`' `EXPLAIN ALTER TABLE t RENAME TO u`;
`pipeline.rs`' prepared statement and its list, `RENAME TO` and `RENAME COLUMN` in place of the
`ADD` and the `DROP`; the runner's `a-span-on-an-error-with-none` (`must_fail.rs`) and
`an-error-with-no-span` (`must_pass.rs`). No plan of another statement moved: every other
test passes as it was.

Choices the build made:

- **A `DEFAULT` is bound with no source at all**, so a bare column is `NoColumn` and a
  qualified one `NoTable` at its qualifier (`DEFAULT (t.a)`): the plan said "a column is
  `NoColumn`" of the bare name; with the table as a source of no columns, as `VALUES` binds,
  `t.a` would have been `NoColumn` too. Either refuses it.
- **A parameter is refused where the walk meets it**, in the order written, given a value or
  not: `DEFAULT (1 + ?)` at the `?`.
- **`add column:` writes the column as planned**, as `CREATE TABLE`'s `column:` does: a TEXT
  column with no `COLLATE` shows none, though `tables` gives it `binary` when the call runs
  (the plan's example of section 8 is written so).
- **The tests build an index on an added column in a transaction of its own**: a build in a
  transaction that wrote rows of the table is `BuildWithRows`, as with the Rust API.
- **The `sql` binary stops at a piped statement's error**, as before: each statement was run
  by hand as its own input.

Section 16's "Not checked", now checked: an insert, an `ADD` and an insert in one transaction,
committed on the head and off it beside another client's rows (`one_transaction_around_an_add`);
the plans of other statements, by the suite; the `sql` binary's output. The stack is step 2's.

Checks: `cargo test` (1,495 lib tests, 8 ignored, and the rest as before), `cargo clippy
--all-targets -- -D warnings` and `cargo fmt --check` pass. Files back to CRLF after `cargo
fmt` and after the edits that left them LF.

**Step 2: the stack and the deliberate breaks** (3 December 2026), section 11 and section 12's
breaks. `Node::AlterTable` was boxed at step 1, and `fill` is not inlined. `depth`: `alters`,
three shapes, an `ADD` whose `DEFAULT` is a chain of `+` (127), unary `-` nested (63) and a
chain of `BETWEEN` (127), the parser's deepest inside the constraint's parentheses, and
`alter_all`, the last phase, a function of its own not inlined: each under `EXPLAIN` and
`EXPLAIN ESTIMATE` first, since a run adds its column, then planned, formatted, written,
cloned, compared, dropped and run. The test asserts the three heights.

Runs: 10 of 10 pass on 1 MiB; 10 of 10 pass on 448 KiB with the known shape left out
(`SQL_DEPTH_SKIP`, "an alias of a chain of `+` in an ON's chain"); the three shapes alone
pass on 448 KiB; and the whole test on 448 KiB, nothing left out, overflows, as before this
plan, at the known shape, the one shape the passing runs leave out.

Deliberate breaks, each made, its named tests seen to fail, and the file put back byte for
byte from a copy made before it and touched (a script; the files compared after):

| Break | Failed |
| --- | --- |
| The duplicate name compared as stored, not by the rule | `alter_table`'s `what_add_refuses` |
| A `DEFAULT` of another type passed to `tables` | `what_add_refuses` |
| A NULL fill of a NOT NULL column passed to `tables` | `what_add_refuses`, `explained` |
| A TEXT `DEFAULT` over 255 bytes passed to `tables` | `what_add_refuses` |
| `DROP` of a column an index names passed to `tables` | `what_drop_refuses`, `sqltest::refused` |
| `DROP` of the last column passed to `tables` | `what_drop_refuses` |
| A column left out of an `INSERT` given its fill (in `tables`' `insert_batch`, a NULL in a slot with a fill made the fill) | `insert`'s `a_dropped_and_an_added_column`, `sqltest::schema` |
| A parameter in a `DEFAULT` bound, as a `LIMIT`'s is | `what_add_refuses` |
| `fill:` written for a column added with none | `explain`'s `schema_statements`, `sqltest::explain` |

Each failed as section 12 says and for the reason it names; each of the four files the
breaks touched (`plan/schema.rs`, `expr/bind.rs`, `explain.rs`, `tables`' `handle.rs`) is the
same, byte for byte, as its copy made before the step. Two comments made right after the step,
none of the code: `Alter::Add`'s (the column's name is as written) and `fill`'s (a qualified
column is `NoTable`).

**Step 3: the guide, the rules files and the tidy-up** (3 December 2026), section 13.
`docs/client/sql.md`: the opening (five schema statements); section 1 (`add_column` and
`drop_column` among the calls); section 3's error table (`ALTER TABLE`'s `Invalid`s, and a
`DEFAULT`'s `Evaluation` when the plan is made); section 4, `ALTER TABLE` after `DROP INDEX`
(its two actions, a table of its parts, the `DEFAULT` the fill and not a default, each
refusal, what it reads and writes, its slots, what a statement after it sees, its conflicts,
the `RENAME`s, the order of refusals, and a snippet), the `INSERT` bullet on a column left
out, `EXPLAIN`'s table (`alter table`, `add column:`, `fill:`, `drop column:`) and "Every
other statement" (`ALTER TABLE ... RENAME`); section 7 (`system.columns`' positions after an
`ADD` and a `DROP`); section 8 (an `ALTER TABLE` among the changes of schema, a write of a
table altered meanwhile, and four rows of the two-client table, those of
`transactions/two-clients.sqltest`); section 9 (`DEFAULT` as a default and `CREATE TABLE`'s,
and the rest of `ALTER TABLE`: the renames, `ADD CONSTRAINT`, `ALTER COLUMN`, several
actions, `IF [NOT] EXISTS`, a key added with its column, a fill in `system.columns`, a dropped
column's space); section 10, rule 35. `docs/client/introduction.md`, section 4, and
`docs/client/tables.md`, section 6, a line each. `docs/sqlparse.md`'s opening and "The parser
accepts more than the table model can run". `docs/sqltest.md`'s row of `schema/`. The
rustdoc of `src/sql.rs` ("What runs") and of `error.rs`' `Invalid` and `Evaluation`.
`.claude/rules/sql.md`: the status, `plan/schema.rs`' line, the tests' list and the stack's
shapes; `.claude/rules/sqltest.md`: the files and the edited ones, the runner's two among
them, 618 tests. `AGENTS.md`: the plan out of "Plans not built yet", the last built.
`docs/remaining_work.md`: section 1 (built), section 3 (built), section 5 ("Statements the
layer refuses", and section 15's list entered under "The SQL schema and the grammar") and
section 7's "Outside the order" (built).

The guide's claims, run as `.claude/rules/client-guide.md` says: the snippet as written, after
the quick start's, in a throwaway example on a `Magoi::local` system with `model::registry()`,
then deleted with its directory; and beside it each refusal the section names, its text and
kind, an `EXPLAIN`, `SELECT *` after an `ADD` with a row inserted before it,
`rows_changed()`, `system.columns` after a `DROP`, a column dropped and added until `tables`
refused the 4,025th slot (`BadDefinition`, `no slot left in the table`), and the four
two-client rows.
Each gave what the guide says; nothing was found to change. The example and its directory
are deleted.

Checks, the whole plan built: `cargo test` (1,495 lib tests, 8 ignored, and every other test target as before), `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check` pass; files back to CRLF after `cargo fmt`. The built
plans that name `ALTER TABLE` as refused are left as written.

After a review (3 December 2026), no code changed: two edges pinned in `alter_table` (`DEFAULT
NULL DEFAULT 1` is a second `DEFAULT`; the last column of a table named by a primary key or
an index gets the index's refusal, section 6's order), two comments made right
(`schema.rs`' on a name given to a constraint, `explain.rs`' `column_text`), and the guide's
opening given the run of the `ALTER TABLE` snippet.
