# Writing rows through SQL: design plan

This is a plan for running `INSERT`, `UPDATE` and `DELETE` in `db::sql`, on the table
model `db::model::tables`: step 1 of the order in `docs/remaining_work.md`, section 7.
A statement is planned as a query is, with every name resolved and every expression
typed before a row is read. When it runs, it first **gathers** everything it will
write, reading rows and evaluating expressions, and then **applies** it with one call
on `tables`, which checks the whole statement before its first edit.

```text
UPDATE t SET a = a + 1 WHERE a > 0          index ix (a), unique

  gather   the rows of ix's range, each with its id; a + 1 from each row as read
  apply    tables::Tx::update_rows(t, ["a"], [(id, [value]), ...]): one call, checked
           whole, the unique key checked as the statement leaves it
```

**Status:** built, every step (25 November 2026). The
[Implementation notes](#implementation-notes) give each step's report. Every
[assumption](#assumptions) answered (25 November 2026): fourteen confirmed as written,
and one changed (15: one folder of script files, `writes/`). Written against `eab46d4`
with the working tree of 24 November 2026. Section 19 says what I read and what I did
not check.

What came from `docs/remaining_work.md`, section 7 (talked through with you, 24
November 2026):

- **The three statements are the first step** of the order, and the largest gap.
- **`UPDATE` and `DELETE` take a query's read**: `exec::read`, which gives each row
  with its id, and their `WHERE` through the binder and `index::pick`.
- **A column an `INSERT` leaves out is NULL until `DEFAULT` exists**: `tables` has no
  defaults, and a fill value is not one.
- **The `ORDER BY ... LIMIT` of an `UPDATE` or a `DELETE` waits for step 2.**
- **Open**: how an application makes a key.

**One thing in that section did not hold, and the plan turns on it.** It said "all of
it is the layer's" (corrected there since). Reading the code, a statement of several rows cannot keep the
guide's promise, "a statement that is refused changes nothing", from the layer alone,
by any of the three ways I could find (section 4): even failing the transaction needs
a call `tables` does not have. So this plan adds to `tables`, as a step of its own
(section 5, step 1), and that is assumption 1.

In short:

1. **Gather, then apply.** Every row is read and every expression evaluated before
   the first edit. An `UPDATE` never reads what it wrote, whichever index it reads
   through, and an `Evaluation` error changes nothing (section 3).
2. **Three batch calls in `tables`**: `insert_rows`, `update_rows` and `delete_rows`.
   Each checks its whole batch, the unique keys as the batch leaves them, before its
   first edit. A refused statement changes nothing, `SET id = id + 1` runs, and two
   rows can swap a unique key (sections 4 and 5).
3. **A column left out of an `INSERT` is NULL**, and one that is NOT NULL is refused
   when the plan is made (section 6).
4. **A stored value is of its column's type, or an untyped NULL.** Nothing converts,
   an INTEGER into a REAL column included; `CAST` is the conversion (section 7).
5. **The application makes its keys** and passes them as values. The dialect has
   nothing that makes one (section 11).
6. **A write's `ORDER BY` and `LIMIT` stay refused**, with a span (section 10).
7. **`ResultSet::rows_changed`** counts the rows inserted, the rows the `WHERE` kept
   or the rows deleted (section 12).

## 1. Terms

- **A write**: an `INSERT`, an `UPDATE` or a `DELETE`.
- **The target**: the table a write names.
- **Gather**: the first phase of a write's run. It reads rows and evaluates
  expressions, and edits nothing.
- **Apply**: the second phase: one batch call on `tables`.
- **A batch**: the rows one call of `insert_rows`, `update_rows` or `delete_rows` is
  given: all the rows of one statement.
- **Refused**: an error returned with nothing changed. A **failure inside the edits**
  is the other kind: a block that could not be read or written while `tables` was
  editing. It marks the transaction (`interrupted`), and its commit is then refused,
  as today (`Tx::steps` in `src/model/tables/handle.rs`).
- **The read**: `exec::read` in `src/sql/exec.rs`, which gives each row of an
  `Access` with its id.
- **The twins**, **the oracle**: as in `docs/index-picking-plan.md`, section 9.

## 2. What changes, and what does not

Changes:

- `tables` gains three calls and two errors (section 5).
- The planner gains `plan/write.rs` and three `Node` variants; the executor gains the
  gather and the apply (section 13).
- The three arms of `plan::plan`'s `match` that are `unsupported("INSERT")`,
  `unsupported("UPDATE")` and `unsupported("DELETE")` become one call each.
- `ResultSet` gains a constructor for a count; `rows_changed` returns it.
- The script files gain one expectation, `@changed <n>` (section 15), since nothing
  in the format can assert `rows_changed` today.

Does not change:

- The grammar and the AST (`sqlparse/src/ast.rs`: `Insert`, `InsertSource`, `Update`,
  `Assignment`, `Delete`). `docs/sql-dml-plan.md` built them.
- The binder, the evaluator, `index::pick` and `exec::read`: a write uses them as a
  query does.
- `sql::Error`: no new variant. So `.claude/rules/sqltest.md`'s "Adding a variant of
  `sql::Error`" does not apply.
- The merge function, the log's format and the stored bytes of `tables`. A batch
  writes what the same rows written one call at a time write.
- `prepare`, `create_plan` and `execute`: their signatures stay. `create_plan` of a
  write reads no row and edits nothing.
- The transaction is still the caller's.

## 3. Gather, then apply

A write runs in two phases.

**Gather** reads and computes, and edits nothing:

| Statement | What is gathered |
| --- | --- |
| `INSERT ... VALUES` | Each row's values, in the target's column order, each expression evaluated |
| `INSERT ... query` | The query's rows, run as a query runs, each put in the target's column order |
| `UPDATE` | For each row the read gives and the filter keeps: its id, and the value of each assignment, evaluated against the row as read |
| `DELETE` | The id of each row the read gives and the filter keeps |

**Apply** is one call: `insert_rows`, `update_rows` or `delete_rows` (section 5).

What follows from the order:

- **An `UPDATE` never reads what it wrote** (the Halloween problem). The read is over
  before the first edit, so `UPDATE t SET a = a + 1 WHERE a > 0` through an index on
  `a` moves each row once. The code would not compile another way: `exec::read`
  borrows the `Tx`, and an edit needs it `&mut`.
- **`INSERT INTO t SELECT ... FROM t`** reads `t` whole before it inserts, for the
  same reason.
- **Every assignment sees the row as read**: `SET a = b, b = a` swaps the two.
- **An `Evaluation` error changes nothing**: every expression is evaluated in the
  gather. So do a `Type` error and every other refusal of the planner, which come
  before the gather.
- **The whole statement is held in memory** between the phases: the rows of an
  `INSERT`, and for an `UPDATE` each id with its new values. A query's result is held
  whole already (`exec::query`), so this is the layer's rule, not a new one.

## 4. Statement atomicity

`docs/client/sql.md`, section 1, promises: "A statement that is refused changes
nothing, and the transaction goes on." For a schema statement it holds because the
statement is one `tables` call, and each call checks everything before its first edit.
`Tx::insert`, `update` and `delete` do too, **for one row**. A write of several rows
made as a loop of those calls does not:

- **A later row can be refused after earlier rows are written.** `Tx::insert` and
  `Tx::update` refuse a type (`WrongValue`), a NULL (`NotNull`), a unique key
  (`Duplicate`), a row that does not fit (`RowTooLong`) and a version at its last
  (`LastVersion`). None of these sets `interrupted`, so the transaction would commit
  with half a statement.
- **A lease can fail between rows.** `Tx::insert` takes its id from
  `Db::take_id`, which leases when the cache is empty and can end `LeaseInDoubt`.
- **A read can fail between rows.** `Tx::delete` reads the row before its edits. A
  block that cannot be read at the fifth row leaves four deleted, and `interrupted`
  not set, since the failure was outside `steps`.
- **`Tx::update` checks each unique key as each row is written** (`check_unique`,
  against the tree as it then is). `UPDATE t SET id = id + 1` on rows 1, 2 and 3 is
  refused at the first row, whose new key the second still holds, or runs, depending
  on the order the rows come in. A swap of two rows' keys is refused in any order.

The gather (section 3) already removes the layer's own failures: `Evaluation`, and
every read the statement makes. What is left is what the apply can refuse. Four ways
to deal with it:

**A. The layer checks everything before the first edit.** It cannot be complete:

- `RowTooLong` is decided by `Shape::place`, which is `pub(crate)`, and depends on
  the stored encoding. `LastVersion` reads the stored version, which no public call
  gives.
- The unique check would be written a second time, above the model: a search of each
  unique index through `Tx::index_range`, plus the keys of the statement's other
  rows. `CLAUDE.md` puts a model's rules in the model.
- It does nothing for a lease or a read that fails between rows, nor for `SET id =
  id + 1`.

**B. A savepoint in `tables`.** `execute` takes one, and returns to it when the
statement fails. The tree can do it: `BTree::flush` gives a root and `BTree::reopen`
returns to one (`src/btree.rs`). But:

- A flush writes the pending changes to the block store, so every write statement
  would cost block writes, and nothing frees them today.
- `magoi::Tx` has no such call. It would have to restore its edit log (`edits`) and
  its first error (`error`) too, and `tables::Tx` its `touched`, `large`, `built` and
  the rest of its bookkeeping.
- It reaches the two layers below the model for something one layer can do.
- It does not change when a unique key is checked, so `SET id = id + 1` still
  depends on the order of the rows.

It is the general tool, and a later statement that cannot be checked whole may want
it (section 18).

**C. Fail the transaction.** A write that fails after its first row marks the
transaction, and its commit is refused. It is the least work, but:

- It needs `tables` too: `interrupted` is private, and the layer holds no state of
  its own. A public call that marks a transaction would be new.
- It breaks the promise for the commonest error an application meets, a duplicate
  key in an `INSERT` of several rows. The whole transaction is lost, and every
  statement run again.
- A statement of one row would keep the promise and one of two would not, which is
  hard to explain.
- `SET id = id + 1` is as in B.

**D. One batch call a statement, in `tables`, checked whole before its first edit.**
`insert_rows`, `update_rows` and `delete_rows` (section 5). Each checks every row,
and each unique key as the batch leaves it, then makes all its edits inside one
`steps`.

- **The promise holds as it is written**: a refusal changes nothing, and only a
  failure inside the edits marks the transaction, which `execute`'s rustdoc already
  says (`src/sql.rs`).
- **The rules stay in the model**, written once: the single-row calls and the batch
  share them.
- **A unique key is checked at the end of the statement**, which is what SQL says:
  `SET id = id + 1` runs, and so does a swap. The merge already takes a swap: it
  checks each key on the final state (`merge.rs`, the passes of the table model's
  section 10; `rows_merge` tests swaps).
- **A lease is taken before the first edit**, all the ids at once.
- It is what `tables` does elsewhere: `load_table` and `create_index` are one call
  each, checked before they edit, and "a schema statement is one call on `tables`".
- **Its cost**: new code in `tables` (section 5), tested there (section 15), and a
  batch held in memory, which the gather holds anyway.

**I recommend D** (assumption 1). The other choice I would take is C, with a public
`Tx` call that marks the transaction, the guide's promise rewritten, and `SET id = id
+ 1` documented as depending on the order of the rows.

## 5. The batch calls in `tables`

Three public calls on `tables::Tx`, in `src/model/tables/handle.rs`. This is step 1 of
the build, and nothing in `sql` is needed to build or test it.

```rust
/// Inserts `rows`, each a value for each column in order, and returns their ids, in
/// order.
pub fn insert_rows(&mut self, table: &Table, rows: &[Vec<Value>])
    -> Result<Vec<u64>, magoi::Error>;

/// Changes the columns named `columns` of each row of `rows`: a row's id, and a value
/// for each of `columns`, in order.
pub fn update_rows(&mut self, table: &Table, columns: &[&str], rows: &[(u64, Vec<Value>)])
    -> Result<(), magoi::Error>;

/// Deletes the rows of these ids.
pub fn delete_rows(&mut self, table: &Table, rows: &[u64]) -> Result<(), magoi::Error>;
```

**Each is refused, changing nothing**, for what the single-row call refuses, checked
for every row of the batch before the first edit, and for what only a batch can get
wrong:

| Refusal | `insert_rows` | `update_rows` | `delete_rows` |
| --- | --- | --- | --- |
| The handle (`NoTable`, `TableChanged`), then `BuildWithRows` | Yes | Yes | Yes |
| `ColumnCount`, `WrongValue`, `NotNull` | Each row | Each value; `ColumnCount` for a row without a value for each of `columns` | |
| `NoColumn`, and a column named twice in `columns` (`DuplicateColumn`) | | Yes | |
| `NoRow` | | Each id | Each id |
| A row named twice (`RowTwice`, new) | | Yes | Yes |
| `LastVersion`, `RowTooLong` | `RowTooLong` | Both | |
| A unique key another row of the table holds (`Duplicate`) | As the batch leaves the table | As the batch leaves the table | |
| A unique key two rows of the batch would hold (`DuplicateRows`, new) | Yes | Yes | |
| `LeaseInDoubt` | Yes, after every check | | |

- **Two new errors** in `tables::Error`: `RowTwice(u64)`, and `DuplicateRows { index:
  String, first: usize, second: usize }`, the positions in the batch of two rows that
  would hold one key of the unique index named. Positions, not ids: a row being
  inserted into a table this transaction created has no id until the edits.
- **`delete_rows` refuses a missing row** (`NoRow`), where `Tx::delete` returns
  `false`. A batch is all or nothing, and its caller has just read the ids.
- **An empty batch** checks the handle and `BuildWithRows`, and edits nothing: it
  touches no row and leaves `has_pending` as it was.

**The unique check, as the batch leaves the table.** For each unique index:

- `update_rows`: the rows whose key in the index changes are the *moved* rows, as in
  `Tx::update`. A moved row's new key must not be held, in the tree, by a row that is
  not itself moved in this index (`Ix::holder` with no row excepted; a holder that is
  moved is leaving its key): else `Duplicate`, naming the holder. And no two moved
  rows may take the same new key: else `DuplicateRows`. A row that is not moved keeps
  its key in the tree, so the first check finds it.
- `insert_rows`: a new row's key must not be held in the tree (`Duplicate`), and no
  two rows of the batch may hold one key (`DuplicateRows`).
- Two keys of the batch are compared in the index's own order (`compare_value` in
  `index.rs`, the collations included). A key with a NULL in it equals no other, as
  `Ix::holder` has it.

**The edits**, inside one `steps`, so that a failure there sets `interrupted`:

- `insert_rows`: for each row in order, what `Tx::insert` does: the row put
  (`Shape::put_placed`), then each index's `put_in`.
- `update_rows`: every moved row taken out of each index it moves in (`Ix::take_out`,
  which needs the rows record to hold the old values still); then every row written;
  then every moved row put in (`Ix::put_in`, which needs the new values). This is
  `Tx::update`'s order, with each of its three stages run for the whole batch. An
  index's search compares slots by reading rows, so the stages cannot be mixed: while
  rows are written, no index holds a slot for a row whose key in it changed.
- `delete_rows`: for each row, what `Tx::delete` does.
- Then the bookkeeping the single calls do: `touched` and `large` (`note_large`).

**The cache of probed rows.** An index's search keeps the values of the rows it
compares against in the transaction's cache (`Ix::row_key` in `index.rs` fills
`Probes` on every read, inside the edits too). `Tx::update` forgets its one row before
and after its edits, which is enough for one row. A batch needs more: while one row
is taken out of an index, the search can cache the old values of another row of the
batch; that row is then written; and a later `put_in` that compares against it would
read the old values. So `update_rows` forgets every row of the batch after the last
`take_out` and before the first `put_in`, and all three calls forget their rows again
when they end, failed or not. `batch` runs with the cache on and off, and leaving the
forget out is one of the deliberate breaks (section 15).

**Row ids.** `insert_rows` into a table of the base takes all its ids after every
other check and before its first edit, from the handle's cache; when the cache runs
out it leases the larger of `lease_size` and what the batch still lacks, so a batch
of any size makes one lease commit at most, unless another thread of the same `Db`
takes ids from the shared cache meanwhile. A refused batch takes no id, but for
`LeaseInDoubt`. A table this transaction created takes ids from its own sequence
inside the edits, as now.

**The single-row calls** keep their signatures and what they return. They and the
batch calls share one copy of each check and each edit. A batch of one row writes the
same bytes as the single call, which the tests pin (section 15).

**What stays the same**: the log (`LogEntry::Table`, `Row`, `Large`: `entries` reads
`touched` and `large`, which the batch fills as the single calls do), `Covered`, the
merge, and every stored byte.

## 6. `INSERT`

`INSERT INTO table [(column, ...)] VALUES (expr, ...), ...` and `INSERT INTO table
[(column, ...)] query`.

**The target** is a table of the partition, found by `names::unqualified` and
`names::table`: `system.` is `Invalid` (``the tables of the schema `system` cannot be
changed``, the message schema statements give), another qualifier `NoSchema`, a name
that finds nothing `NoTable`.

**The column list.**

- **No list**: a value for every column of the table, in the order of
  `Table::columns()`, the live ones.
- **A list**: each name is found by the rule of names (`names::column`). A name that
  finds nothing is `NoColumn`; a column named twice is `Name`, `DuplicateColumn`, at
  the second. The values go to the columns in the order listed.
- **A column the list leaves out is NULL.** If it is NOT NULL, the statement is
  refused when the plan is made: `Invalid`, `the column list leaves out a column that
  is NOT NULL`, at the span of the list (its first name to its last). When `DEFAULT`
  exists, this is where its value goes, and the refusal goes for a column that has
  one.
- **A fill value is not a default.** `Tx::add_column`'s fill is what rows written
  before the column read as. A row inserted after gets what the statement gives:
  NULL.

**`VALUES`.**

- **Each row has a value for each column** of the list, or of the table with no
  list: else `Invalid`, `a row of VALUES does not have a value for each column`, at
  the row (its first expression to its last).
- **An expression of `VALUES` is bound against no columns**: a column's name in it is
  `NoColumn`. Literals, parameters, arithmetic, `CAST` and the rest of section 5 of
  the guide run as in a query, and constants fold when the plan is made. One that
  fails to fold (`1 / 0`) fails in the gather, `Evaluation`, with nothing written.
- **Each value is checked against its column's type** when the plan is made (section
  7).

**A query as the source.**

- It is planned by `plan/query.rs` as a statement's query is, and refused as one is:
  `UNION`, `ORDER BY`, `LIMIT`, a join and the rest are `Unsupported` there until
  their steps of the order. `query::query` makes its three checks in one call today
  (`check_parts`, `check_forms`, then its table), so for the order of refusals below
  the first two become callable from `plan/write.rs`, and the rest of `query` a
  function that runs after the target is found.
- **Its result columns go to the columns by position**, never by name. Their number
  must be the list's, or the table's: else `Invalid`, `the query does not give a value
  for each column`, at the target's name. Each result column's type (`Output::ty`) is
  checked as a value's is (section 7), at the target's name when it is `*`'s, else at
  the select item's expression. `Output` holds no span, so the spans come from the
  query's `projection` in the AST, walked beside the outputs.
- It can read the target itself, or a system table (section 3).

**The order of refusals**, as a query's: the parts of a source query, then the forms
the layer does not run (`check_supported`) over every expression in the order
written, all before a name is looked up; then the target; then the list; then each row
of `VALUES` from left to right, its count, then each value bound and its type checked
as soon as it is known; and last, by the dispatch, a value no parameter used.
Parameters are numbered in the order of the text, with the statement's one `Uses`.

**What it gives**: no columns, no rows, and `rows_changed` the number of rows
inserted.

## 7. The type of a stored value

One rule, for a value of `VALUES`, a result column of a source query, and an
assignment of an `UPDATE`:

**The expression's type is the column's, or it is an untyped NULL. Anything else is a
`Type` error when the plan is made**: `what` names the column's type (`a value for a
REAL column`), `found` is the expression's type, and the span is the expression's.

| Case | What happens |
| --- | --- |
| An INTEGER into a REAL column (`VALUES (1)`) | `Type`. Write `1.0`, or `CAST(1 AS REAL)` |
| A REAL into an INTEGER column | `Type`. `CAST(x AS INTEGER)` drops the fraction, or fails for a row |
| An untyped NULL (the literal, or a parameter given `Value::Null`) | Taken for any column. A NOT NULL column refuses it when the statement runs (below) |
| A parameter | Its value's type, taken when the plan is made: a value of another type is `Type`, at the parameter |
| `CAST(.. AS type)` | The one conversion, by the guide's table (section 5.5). A value that does not convert is `Evaluation`, in the gather |
| A TEXT value with `COLLATE` | The `COLLATE` changes nothing: a stored value has no collation, and the column's own orders it |
| A string over 255 bytes | Stored large by `tables`. Nothing for the layer to do |

- **Why an INTEGER does not become a REAL.** "Nothing converts by itself" is the
  layer's rule (the expressions plan, section 4), and a REAL holds only the integers
  up to 2^53 exactly, so a silent conversion can store another number than the one
  written. Arithmetic does convert (`1 + 0.5`), but it computes a new value; this
  would change the one given. It is assumption 4, since `INSERT INTO t (price) VALUES
  (5)` refused will be met often.
- **NOT NULL is the model's check, found when the statement runs**: `Db`, holding
  `tables::Error::NotNull(column)`, from the batch call, before any edit. It names
  the column and has no span, and does not say which row of several. The planner
  refuses only the column a list leaves out (section 6), which is wrong whatever the
  rows are. Assumption 6 is the other choice.
- **`tables` checks the types again**, as every write through it is checked
  (`Schema::check_row`). The layer's check comes first, so `WrongValue` is not
  reached from SQL.

## 8. `UPDATE`

`UPDATE table SET column = expr, ... [WHERE expr]`.

- **The target** as in section 6. It takes no alias (the grammar), and goes by its
  stored name: `t.a` is allowed in an expression, and an assignment's column takes no
  qualifier (the grammar).
- **An assignment's column** is found by the rule of names. One set twice is `Name`,
  `DuplicateColumn`, at the second (the parser takes it; assumption 9).
- **An assignment's value** is bound against the table's columns, and its type
  checked (section 7).
- **The `WHERE`** is bound as a query's is (BOOLEAN or an untyped NULL, else `Type`),
  and goes through `index::pick` with the table's handle. So an `UPDATE` reads
  through an index exactly where the same `WHERE` in a query does, and its plan's
  `Debug` form shows the `access`. With no `WHERE` it is a scan.
- **The order of refusals**: `ORDER BY` and `LIMIT` (section 10); the forms not run,
  over the assignments' values and then the `WHERE`; the target; then each assignment
  from left to right, its column and then its value; then the `WHERE`; then a value
  no parameter used. Parameters are numbered in the order of the text: the
  assignments, then the `WHERE`.
- **The gather**: `exec::read` with the plan's access; for each row the filter keeps,
  each assignment evaluated against the row as read, in the order written. A row the
  filter drops evaluates no assignment.
- **The apply**: `update_rows` with the assigned columns' stored names. Only the
  assigned columns are passed, so a large value the statement does not assign is not
  written again (`Tx::update` keeps a `Cell::Large` it is not given).
- **An index on a column the statement changes** is no special case: the read is
  over before the apply (section 3).
- **A unique key changed across several rows** is checked as the statement leaves the
  table (section 5): `SET id = id + 1` runs whatever order the rows were read in, and
  `SET a = b, b = a` on a table with a unique key on each runs.
- **Every row the `WHERE` keeps is written**, whether or not its values differ: its
  version goes up (once a transaction), it is in the commit's log, and it counts in
  `rows_changed`. `Tx::update` does the same today. It makes `UPDATE t SET a = a WHERE
  id = 1` a way to hold a row against other commits, which a read does not do
  (section 12). Assumption 8.
- **Through an index, fewer rows are evaluated than through a scan**, so an `UPDATE`
  can run through an index where the same statement by a scan fails on a row outside
  the ranges, as the guide's section 5.6 says of a query. It never writes other rows
  than the scan would where the scan runs.

## 9. `DELETE`

`DELETE FROM table [WHERE expr]`.

- The target, the `WHERE` and the picking as in section 8.
- **The gather**: the id of each row the read gives and the filter keeps.
- **The apply**: `delete_rows`.
- **With no `WHERE`** it is a scan of every row, each large value read, and then
  every row deleted one by one. It is not `DROP TABLE`: the table, its schema and its
  indexes stay. Section 18 has the cheaper reads.

## 10. `ORDER BY` and `LIMIT` on a write

The parser takes `[ORDER BY ...] LIMIT count [OFFSET offset]` on an `UPDATE` and a
`DELETE` (`Update::order_by`, `Update::limit`, and `Delete`'s). The layer has no sort
(step 2 of the order).

- **Both are refused**, `Unsupported`, as a query's are: `ORDER BY` at its first
  item's expression, else `LIMIT` at its count, with the same `what` (`check_parts` in
  `plan/query.rs`). They are refused first, before any name is looked up.
- **A `LIMIT` with no `ORDER BY` is refused too.** It could run now, but which rows
  it takes would be the order of the read, which differs between a scan and an index
  and changes as the table grows (the guide, section 4). Step 2 settles the order of
  a read and lifts both together.
- **A source query's `ORDER BY` and `LIMIT`** in an `INSERT` are refused by the
  query's own planner, and lifted with it.

## 11. How an application makes keys

A row's id is not seen in SQL: no column holds it, and the dialect has no `RETURNING`
and no column that numbers itself. Functions are step 3 of the order, so nothing in
SQL makes a value either. Inside this plan:

- **The application makes each key and passes it as a value**, normally a parameter,
  into a column it declared `PRIMARY KEY` or `UNIQUE`.
- **A key made apart from the database** is the one to recommend: a random INTEGER of
  63 bits, or a UUID as TEXT or BLOB. Two transactions that insert at the same time
  both merge (the guide's `tables.md`, section 8: "Inserts into `t`, inserts into
  `t`: merged"). If two ever make the same key, the second is refused at its `INSERT`
  when it sees the first, or at its commit as a `Rejection::Constraint` when it does
  not.
- **A counter kept in a row** works in SQL: `UPDATE counters SET next = next + 1
  WHERE name = 'orders'`, then `SELECT next FROM counters WHERE name = 'orders'`, in
  the transaction that inserts. The statement sees the one before it. Its cost is that
  every transaction that takes a number writes the same row, and the row is the unit
  of conflict: of two at the same time, the second is a serialization failure and
  runs again. It gives dense numbers at the price of one writer at a time.
- **Not `max(id) + 1`**: there are no aggregates yet, and a read is not guarded at
  the commit, so two transactions would read the same maximum. With a key on the
  column the second is a constraint violation, which `worth_another_attempt` does not
  run again.
- **Through the Rust API**, `Tx::insert` and `insert_rows` return row ids, which
  `Tx::get` reads by. They are not keys in SQL.

Nothing is built for this. The guide gets a part saying it (section 16), and section
18 lists what would make a key in the database.

## 12. How the statements fit the model's rules

- **`BuildWithRows`.** A transaction that built an index on a table of its base
  writes no rows of it. A write on such a table is refused by the batch call, as `Db`,
  before any edit. The planner cannot see it (`Tx::built` is private), so
  `create_plan` makes the plan and `execute` refuses. The executor makes the batch
  call whatever the gather found, so the refusal does not depend on the rows: `DELETE
  FROM t WHERE FALSE` is refused there too. The other way round, `CREATE INDEX` after
  a write is refused as now, but only if the write touched a row: an `UPDATE` that
  kept no row leaves `touched` empty. A table the transaction created is free of the
  rule, as now.
- **Large values.** The read gives each row with every large value read whole
  (`exec::read`), assigned or not, used by the `WHERE` or not: the cost the guide
  already states for a query. A new value over 255 bytes is stored large by `tables`;
  one not assigned stays where it is; a row that does not fit with every string out is
  `Db`, `RowTooLong`, before any edit.
- **Leases of row ids.** An `INSERT` into a table of the base takes its ids from the
  handle's cache, and leases when it is empty: a commit of its own that moves the
  head, after which the transaction's commit is merged (the guide's `tables.md`,
  section 7). One statement makes at most one lease commit (section 5).
  `Db::reserve_ids` before `begin` avoids it, as for the Rust API. A table created in
  the transaction leases nothing. `LeaseInDoubt` refuses the statement with nothing
  written, and the transaction goes on.
- **Conflicts at the commit.** The row is the unit. Each row a statement wrote is in
  the log with the version it read; the merge refuses the commit if another commit
  wrote the row meanwhile (a serialization failure of the row), or holds a unique key
  it wrote (a constraint violation). Nothing about the statement is logged: a commit
  is the rows it wrote.
- **The `WHERE` is a read, and reads are not guarded.** An `UPDATE` or a `DELETE`
  writes the rows its `WHERE` kept in the transaction's own tree. A row another commit
  made match meanwhile is not written, and the commit merges all the same. A row
  another commit changed so that it no longer matches is a serialization failure, since
  this transaction wrote it. The source query of an `INSERT` is not guarded either.
- **What `rows_changed` counts**: for an `INSERT` the rows inserted; for an `UPDATE`
  the rows the `WHERE` kept, each written; for a `DELETE` the rows deleted. A write
  gives no columns and no rows. A query and a schema statement give 0, as now.
- **A handle gone stale.** The plan holds the `Table` handle the planner read, and
  runs at once in the same transaction, so `TableChanged` is not met.

## 13. The plan and the executor

**`plan.rs`**: three variants of `Node`.

```rust
/// `INSERT`: the rows, each a value for each column of `table` in order.
Insert { table: Table, rows: Rows },
/// `UPDATE`: the rows `access` reads and `filter` keeps, each given `set`.
Update { table: Table, access: Access, filter: Option<Bound>, set: Vec<(String, Bound)> },
/// `DELETE`: the rows `access` reads and `filter` keeps.
Delete { table: Table, access: Access, filter: Option<Bound> },
```

`Rows` is `Values(Vec<Vec<Bound>>)`, each row already in the table's column order
with `Const(Null)` for a column left out, or `Query { query: Box<Node>, places:
Vec<Option<usize>> }`, the query's node and, for each column of the table, which
result column it takes. `set` holds each column's stored name. `Update` and `Delete`
show their `access` in the plan's `Debug` form, as `Query` does.

**`plan/write.rs`**, new: `insert`, `update` and `delete`, one call each from the
dispatch, with the statement's `Uses`. The check of a `WHERE`'s type moves out of
`plan/query.rs` into a function both files call, so that the rule is written once;
the source query of an `INSERT` is planned by `query::query`.

**`exec.rs`**: three arms of `run_with`, each a function: the gather, then the one
call, then `ResultSet::changed(n)`. `factor` goes to `read` as for a query, so the
tests run a write's read both ways. `exec.rs` is 258 lines; the three functions go in
`exec/write.rs` if it passes about 400.

**`result.rs`**: `ResultSet::changed(n)`, no columns, no rows, and the count.

**Errors.** No new variant:

| Error | From |
| --- | --- |
| `Unsupported` | `ORDER BY`, `LIMIT`; a form of expression not run; a part of a source query |
| `Name` | `NoTable`, `NoSchema`, `NoColumn`, `DuplicateColumn`, `Ambiguous` |
| `Invalid` | A system table as the target; a row of `VALUES` or a query of the wrong width; a NOT NULL column left out |
| `Type` | A value of another type than its column's; a `WHERE` that is not BOOLEAN; any operand, as in a query |
| `Evaluation` | In the gather |
| `Parameter` | As in a query |
| `Db` | From the batch call: `NotNull`, `Duplicate`, `DuplicateRows`, `RowTooLong`, `LastVersion`, `BuildWithRows`, `LeaseInDoubt`; or a failure below |

**What `sql` names of `tables`**, added: `Tx::insert_rows`, `update_rows` and
`delete_rows`. It still names only `sqlparse`, the public API of `tables`, and
`magoi`'s `Connector`, `Error` and `RecordKey`.

## 14. The source

| File | Change |
| --- | --- |
| `src/model/tables/handle.rs` | `insert_rows`, `update_rows`, `delete_rows`; the single calls sharing their checks and edits; ids taken for a batch |
| `src/model/tables.rs` | `Error::RowTwice`, `Error::DuplicateRows`, their `Display` |
| `src/model/tables/index.rs` | If needed, a comparison of two keys in an index's order made reachable from `handle.rs` |
| `src/sql/plan.rs` | Three `Node` variants, `Rows`, three arms of the dispatch |
| `src/sql/plan/write.rs` | New: the three planners |
| `src/sql/plan/query.rs` | The `WHERE`'s type check shared |
| `src/sql/exec.rs` | Three arms, the gather and the apply |
| `src/sql/result.rs` | `ResultSet::changed` |
| `src/sql.rs` | The module's documentation |
| `src/sqltest/format.rs`, `run.rs`, `report.rs` | `@changed <n>` |

Nothing in `sqlparse`, `magoi`, `merge.rs` or the stored formats.

## 15. Tests

**`tables`** (`src/model/tables/tests/`, a new topic `batch`, on the simulated
cluster):

- **A batch against the single calls, byte for byte**: random rows, updates and
  deletes applied to one table by the batch calls and to a twin by the single calls
  in the same order (where the single calls run at all): the same rows record, index
  records, large value records and log entries.
- **Every refusal of section 5's table changes nothing**: after it, `has_pending`,
  the edit log and every read are as before, the id cache but for `LeaseInDoubt`, and
  the transaction commits. Each refusal is put at the first row, the last, and one
  between.
- **The unique check at the end of the batch**: a shift (`id + 1` over every row, in
  ascending and descending id order), a swap, a cycle of three, a key freed and taken
  in one batch, two rows taking one key (`DuplicateRows`), a key held by a row outside
  the batch (`Duplicate`), keys with NULLs, both forms of slots and both collations.
- **A model**: the random model of `rows` and `indexes` given batch calls among its
  single ones, the indexes compared with `reference_cmp`'s order after each.
- **The merge**: a batch's commit off the head, merged beside another commit's rows;
  a swap merged; `faults` given batch calls.
- **Ids**: a batch larger than the cache makes one lease commit; a refused batch
  takes no id.

**The layer** (`src/sql/tests/`), new topics:

- **`insert`**, **`update`**, **`delete`**: each form, each refusal with its span,
  the order of refusals, parameters in the order of the text, `rows_changed`, the
  plan's `Debug` form with its `access`, `create_plan` reading no row and editing
  nothing, a dropped and an added column, large values kept and replaced, a table
  created in the transaction, `BuildWithRows` both ways round.
- **`atomic`**: for each way a write can be refused or fail in the gather (a
  duplicate at the last row of a `VALUES`, an `Evaluation` error at the last row an
  `UPDATE` reads, NOT NULL, a row too long), the table read back unchanged by a scan
  and through every index, and the transaction committed after.
- **`halloween`**: an `UPDATE` through an index on the column it changes, each row
  moved once (the plan's `Debug` form asserted to be that index); `SET id = id + 1`
  through the primary key, with `run_with` at a factor of 0 and of `u64::MAX`, so
  that the rows come in the index's order and in row id order; a swap of two columns;
  `INSERT INTO t SELECT ... FROM t`.
- **`write_model`**: a reference model written apart, in memory: the rows by a key
  column, and the table's unique keys, compared by `reference_cmp`. Random `INSERT`,
  `UPDATE` and `DELETE` statements, their expressions from `model`'s generator (its
  `Gen`, `write` and reference `eval` are `pub(super)` already), run on the layer and
  on the model. After each: the same `rows_changed`, or the same kind of error; the
  table by a scan equal to the model's rows; each index, through `Tx::index_range`
  whole, in the model's order. After a refused statement the model is unchanged, so
  the comparison is the atomicity check.
- **`write_oracle`**: the scan and the index read as each other's oracle, as `oracle`
  has them for queries. The twins `ix` and `sc`, with `oracle`'s indexes and
  `model`'s rows: the same random `UPDATE` (assigning columns other than `id`, which
  the rows are compared by) and `DELETE`, with `oracle`'s random `WHERE`s, run on
  both. Where the scan's statement runs, the index's gives the same `rows_changed` and
  leaves the same rows, read back by a scan of each twin, with the read by id always
  and by a walk always. Where the scan's fails with an `Evaluation` error, the
  index's either fails with an error some row gives, and leaves its twin unchanged,
  or writes exactly the rows whose `WHERE` is TRUE (index picking, section 9). The
  twin `sc` has no unique key, so this test holds no refusal of a key; `write_model`
  has those.
- **`concurrent`**: the rows of the guide's two-client tables written as statements
  (below).
- **`depth`**, extended: the tallest expressions the parser takes, as a value of
  `VALUES`, as an assignment and as a write's `WHERE`, and in the source query of an
  `INSERT`, which the parser recurses into below `parse_insert`
  (`.claude/rules/sqlparse.md`). Run on 448 and 384 KiB, as `.claude/rules/sql.md`
  says of a new form.

**Tests that pin the refusal today, rewritten**: `sqltests/refused/statements.sqltest`
(three tests use the three statements as their examples; they take `ALTER TABLE`
instead), `sqltests/transactions/one-client.sqltest` (an `INSERT` expected
`Unsupported`), `src/sql/tests/pipeline.rs` (four places), and the runner's own
`src/sqltest/tests/bless.rs`, `must_fail.rs` and `must_pass.rs`, which use `INSERT
INTO t VALUES (1)` as a statement that is `Unsupported`.

**The script files.**

- **`@changed <n>`**, a new expectation: the statement returns no columns and
  `rows_changed()` is `n`. With no `@changed` the count is not checked, so a setup
  written with `INSERT` needs none. A blessing writes it for a statement that
  returned no columns and changed at least one row. It needs `format.rs` (`Expect`),
  `run.rs` (`check`), `report.rs` (`expect_of`, `write_expect`), their tests in
  `format`, `must_fail`, `must_pass` and `bless`, and `docs/sqltest.md`, section 4.
- **A new folder, `writes/`** (assumption 15), a line in `folders!` and a row in
  `docs/sqltest.md`, section 10, with a file for each statement: `insert.sqltest`
  (each form, the column list, the columns left out, the types of section 7's table, a
  source query, several rows), `update.sqltest` (assignments, the `WHERE` through an
  index and not, the shift and the swap, a row written though unchanged) and
  `delete.sqltest`. Each test reads the table back with a `SELECT`.
- **`refused/`**: a file `writes.sqltest` for the parts of a write that are refused
  (`ORDER BY`, `LIMIT`, a system table, a source query with `UNION`), and the order
  of refusals. `grammar/statements.sqltest` stays as it is.
- **`transactions/`**: the rows of `docs/client/tables.md`, section 8's table that
  update and delete, as named transactions, which `docs/sql-test-suite-plan.md`,
  section 14, left for this ("`UPDATE` and `DELETE` in two transactions"); and a
  refused write that leaves the transaction usable.
- **Setups written with `INSERT`.** `docs/sqltest.md`, section 7, says `@insert` is
  "how a table gets rows while SQL has no `INSERT`, and after that how it gets a
  value SQL cannot write", and the suite's plan, section 14, lists "setups written in
  it, and `@insert` kept for what SQL cannot write". There are 40 `@insert`s in 15
  files. Step 7 rewrites each as an `INSERT` of several rows, where SQL can write the
  values, and runs the files with nothing blessed: every expectation must still pass,
  rejections' row ids included, since both ways take ids alike. `@insert` stays for a
  value no statement writes the same on every processor (a NaN of a given sign), and
  in the runner's own tests. Assumption 11 is the other choice.

**Deliberate breaks**, each made, seen to fail a named test, and put back: the apply
run row by row during the read (`halloween`); `update_rows` checking each key as it
writes each row (`batch`, `halloween`); the check of two rows of a batch left out
(`batch`, `write_model`); an assignment evaluated against the row as written
(`halloween`); a refusal placed after the first edit (`batch`, `atomic`); the forget
between `update_rows`'s stages left out (`batch`, with the cache on); a column left
out given the fill value (`insert`).

## 16. Documentation

- **`docs/client/sql.md`**:
  - The opening and section 1: the three statements run; "gather, then apply"; the
    promise of a refused statement, now with why it holds for several rows.
  - Section 2: the quick start inserts with `INSERT`.
  - Section 3: `ResultSet` (`rows_changed` for a write); the `Db` row of the error
    table (`NotNull`, `Duplicate`, `DuplicateRows`, `RowTooLong`).
  - Section 4: the three statements, each with its parts, its refusals and their
    order, and what it costs; "Every other statement" without the three; that
    "Reading through an index" holds for a write's `WHERE`.
  - Section 5.1: the type of a stored value (this plan's section 7). Section 5.6:
    every expression of a write is evaluated before its first edit.
  - A new part, "Making keys" (this plan's section 11).
  - Section 8: a write's rows at the commit, the `WHERE` not guarded, and rows for
    the two-client table. Sections 9 and 10: what is still not done (`ORDER BY` and
    `LIMIT` on a write, `DEFAULT`, `RETURNING`), and the rules to keep.
  - Every snippet run, as `.claude/rules/client-guide.md` says.
- **`docs/client/tables.md`**: section 3, the three calls and the two errors;
  section 9, what a batch costs.
- **`docs/client/introduction.md`**, section 4: the lines on `db::sql` (its line 17
  and its table of calls say "the schema statements, and queries").
- **`.claude/rules/sql.md`**: this plan among its paths; the three statements among
  what it runs; `plan/write.rs`, the `Node` variants, the executor's two phases; the
  three calls among what `sql` names of `tables`; the new tests; "Adding a statement",
  whose last sentence is then built.
- **`.claude/rules/tables.md`**: the batch calls, the two errors, the `batch` tests.
- **`.claude/rules/sqlparse.md`**: its line on what `db::sql` runs ("and refuses the
  rest").
- **`.claude/rules/sqltest.md`** and **`docs/sqltest.md`**: `@changed` (sections 4
  and 8), `@insert`'s place now (section 7), the folder `writes/` (section 10), the
  count of tests.
- **`.claude/rules/client-guide.md`**: nothing, unless a new behaviour is found by a
  run.
- **`CLAUDE.md`**: the line on `.claude/rules/sqlparse.md` ("the calls on `tables` for
  the other statements are not built"), the `sql.md` line of "Three kinds of work",
  and "Plans not built yet".
- **`docs/remaining_work.md`**: section 7, step 1, and "all of it is the layer's".
- **`src/sql.rs`**: the module's documentation ("What runs", and a paragraph on
  writes).

## 17. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo
fmt`. No step makes a commit.

1. **The batch calls in `tables`.** Section 5, and nothing in `sql`.
   - Tests: `batch`, and the model, merge and `faults` tests given batch calls.
   - Done when: the checks pass; a batch writes the bytes of the single calls; every
     refusal changes nothing; the shift, the swap and the cycle run.
   - **A gate for you**: the three signatures, the two errors, and `delete_rows`
     refusing a missing row, before the layer is built on them. If the single calls
     now run through shared code, the report gives the load tool's `tables` insert
     numbers before and after on the development PC: a first look, and a run on the
     second machine if they moved.
2. **`INSERT ... VALUES`.** `Node::Insert` with `Rows::Values`, `plan/write.rs`,
   the gather and the apply, `ResultSet::changed`; `@changed` in the runner.
   - Tests: `insert`, the part of `atomic` an `INSERT` reaches, `writes/insert.sqltest`, the
     runner's tests of `@changed`; the tests that pin the refusal rewritten.
   - Done when: the checks pass, and `INSERT INTO t (id, name) VALUES (1, 'a'), (2,
     'b')` followed by `SELECT * FROM t` gives both rows in a script file.
3. **`DELETE`.** `Node::Delete`, the `WHERE` through the binder and `index::pick`,
   the refusal of `ORDER BY` and `LIMIT`.
   - Tests: `delete`, `writes/delete.sqltest`, `refused/writes.sqltest`.
   - Done when: the checks pass, and `DELETE FROM t WHERE id = 5` on a primary key
     shows `t_pkey` in its plan.
4. **`UPDATE`.** `Node::Update`, the assignments, the shared type rule.
   - Tests: `update`, `halloween`, the rest of `atomic`, `writes/update.sqltest`.
   - Done when: the checks pass, and `UPDATE t SET id = id + 1` on a primary key runs
     by a scan, and with `WHERE id > 0` through the key's index, shown in its plan.
5. **`INSERT ... query`.** `Rows::Query`.
   - Tests: its part of `insert` and `halloween`, and `writes/insert.sqltest`.
6. **The random tests and two clients.** `write_model`, `write_oracle`, `concurrent`,
   and the named transactions of `transactions/`.
   - Done when: the checks pass and every deliberate break has been made and put
     back.
7. **Setups written with `INSERT`.** The 15 files, with nothing blessed.
   - Done when: every file passes as it did, and the report lists each `@insert`
     kept and why.
8. **The guide and the tidy-up.** Section 16, the guide's snippets run, the list of
   what `src/sql/` names of `tables`, `docs/remaining_work.md`.

## 18. Later, and not part of this plan

- **`ORDER BY`, `LIMIT` and `OFFSET` on a write**, with step 2 of the order. The
  gather then sorts, skips and stops before the apply.
- **`DEFAULT`**, in `tables` first. The column a list leaves out then takes it, and
  the refusal of section 6 goes for a column that has one.
- **A key the database makes**: a column that numbers itself, from the leased row ids
  or a sequence of its own; `RETURNING` (not in the grammar); the row id as a column;
  or functions (step 3) that make a random value. Each is a plan.
- **`ON CONFLICT`, `INSERT OR ...` and `REPLACE`**: not in the grammar.
- **An INTEGER into a REAL column**, if assumption 4 goes the other way later.
- **A savepoint** (section 4, B), for a statement that cannot be checked whole, or
  for `SAVEPOINT` in SQL.
- **A `DELETE` that reads no values.** With no filter left after the ranges, the ids
  an index gives are enough, and with no `WHERE` at all `tables` could empty a table
  in one call. Today every row is read with its large values.
- **A read of chosen columns**, so that an `UPDATE` reads only the large values its
  expressions name (the expressions plan, section 18).
- **A statement that streams**: rows applied as they are gathered, for a write too
  large for memory. It needs the savepoint, or gives up the promise.
- **`UPDATE ... FROM`**, and a write whose `WHERE` holds a subquery, with joins and
  subqueries.
- **`ALTER TABLE ... ADD COLUMN` and `DROP COLUMN`**: outside the order
  (`docs/remaining_work.md`, section 7).
- **Guarding a `WHERE`** at the commit: read conflicts, which nothing in the system
  has.
- **A scenario in the load tool** for writes through SQL.

## 19. What I checked

**Read:** `CLAUDE.md`; `docs/remaining_work.md`, sections 1 to 3 and 7, and its
uncommitted change; `.claude/rules/sql.md`, `tables.md`, `sqltest.md`,
`client-guide.md`, `model.md` and `magoi.md`; of `.claude/rules/sqlparse.md`, the
lines on what the layer runs and on the statements' frames, by a search; `docs/client/sql.md`, whole;
`docs/client/tables.md`, sections 1, 4, 7 and 8; `docs/sql-dml-plan.md`, its grammar
of the three statements and section 9; `docs/index-picking-plan.md`, its opening and
sections 12 to 15 and the assumptions; `docs/sql-expressions-plan.md`, section 18; `docs/sql-layer-plan.md`, section 15;
`docs/sqltest.md`, sections 4, 6, 7 and 10; `docs/sql-test-suite-plan.md`, section 14
and assumptions 8 and 9; `sqltests/refused/statements.sqltest`; `src/sql.rs`,
`plan.rs`, `plan/query.rs`, `exec.rs`, `result.rs` and `error.rs`, whole; in
`expr/bind.rs`, `check_supported`, `Typed` and `Binder::new`; `index::pick`'s
signature; `names::unqualified`; in `sqlparse/src/ast.rs`, `Statement`, `Insert`,
`InsertSource`, `Update`, `Assignment`, `Delete`, `Query`, `Limit`, and `Span`; in
`src/model/tables/handle.rs`, `Db::reserve_ids` and `take_id`, the fields of `Tx`,
`create_index`, `drop_index`, `alter`, `check_not_built`, `insert`, `update`,
`delete`, `get`, `rows`, `commit`, `entries`, `steps`, `key_at`, `check_unique`,
`values_in` and `live_values`; `tables::Error`; `Schema::check_value`, `check_row`
and `expand`; `Shape::place`; `Ix::holder`, `holder_as`, `put_in` and `take_out`;
`lease.rs`'s `Cache`; the head of `src/magoi/tx.rs` (the fields of `Tx`, `edits`,
`put`); `BTree::flush`, `discard` and `reopen`; the head of
`src/sql/tests/oracle.rs`, and the outline of `model.rs` and `support.rs`; in
`index.rs`, `Probes`'s documentation and `Ix::row_key`.

**Run:** searches only. `INSERT`, `UPDATE` and `DELETE` in `sqltests/`,
`src/sql/tests/` and `src/sqltest/` (the tests section 15 lists as pinning the
refusal); `@insert` in `sqltests/` (40, in 15 files); `rows_changed` and `changed` in
`src/sqltest/` (none: no expectation reads it); `savepoint` and `rollback` in
`src/magoi/` and `src/btree*` (none). `git log -1 --format=%h` gave `eab46d4`. Nothing
was compiled.

**Not checked:**

- **That `update_rows`'s three stages are sound in `index.rs`** beyond the comments on
  `put_in` and `take_out` ("the rows record must still hold the row's old values",
  "must hold the row's new values"), `Tx::update`'s own order, and `Ix::row_key`,
  which fills the cache of probed rows. I did not read `Ix::search` or `compare`
  whole. Two things in particular: that forgetting the batch's rows between the
  stages is all the cache needs (section 5), and that no search made while a later
  stage runs compares against a row whose slot in that index is stale. Step 1's
  byte-for-byte and model tests, with the cache on, are the check.
- **How two keys of a batch are best compared** in an index's order: `compare_value`
  is named in `.claude/rules/tables.md`; I did not read its signature.
- **The merge's passes**, past the module documentation's lines on a unique key and a
  swap (`merge.rs`, lines 38 to 42) and the rules file's `rows_merge` ("swaps"). The
  plan relies on the merge checking keys on the final state.
- **What a savepoint by `flush` and `reopen` would cost**, and whether `magoi::Tx`
  flushes on its own before a commit. Section 4 gives option B from the two calls'
  documentation alone.
- **The 15 files that use `@insert`**, one by one: whether every value in them can be
  written in SQL. Five files hold `NaN` or `inf` somewhere; step 7 finds which rows
  stay `@insert`.
- **Whether an `INSERT` in a setup takes the same row ids as `@insert`** in every
  file with a rejection that names a row. Both go through the same id cache, so I
  expect so; step 7 runs it.
- **How the binder treats `t.c` when it has no columns** (a `VALUES` expression):
  section 6 says a column's name is `NoColumn`; a qualified one may be `NoTable`
  first.
- **`docs/client/introduction.md`** past a search for `sql::`.
- **The three plans' Implementation notes**, past a search of each for the three
  statements, `rows_changed` and `NotNull`, which found nothing decided there. The
  bodies of the layer's plan and the expressions plan I did not read whole.
- **`.claude/rules/sqlparse.md`** past the two lines named above.
- **The load tool's insert numbers**, and whether sharing code with the batch moves
  them.
- **Other databases' behaviour** is from memory, not looked up: that SQL checks a
  unique key at the end of a statement, and that SQLite and PostgreSQL refuse `SET id
  = id + 1` in some row orders unless the key is deferred.

## Assumptions

You answered all fifteen on 25 November 2026. Fourteen are **confirmed** as written.
One you changed, marked **(decided)** with what you chose: 15. The plan above builds
what you chose.

1. **`tables` gains three batch calls, and a statement is one of them** (sections 4
   and 5), against `docs/remaining_work.md`'s "all of it is the layer's". *Other
   choices:* a public call that marks the transaction, the promise rewritten to "a
   write that fails part way loses the transaction" (C); or a savepoint through
   `tables`, `magoi` and the tree (B).
2. **A unique key is checked as the statement leaves the table**, so `SET id = id +
   1` and a swap run. *Other choice:* each row as it is written, as `Tx::update` does:
   simpler in `tables`, and those statements are refused or run by the order of the
   rows.
3. **The single-row calls stay, sharing the batch's checks and edits.** *Other
   choice:* the batch calls alone, the three old ones removed and their callers
   changed (the tests, the load tool, the guide).
4. **An INTEGER is not stored in a REAL column without `CAST`** (section 7). *Other
   choice:* an INTEGER becomes the nearest REAL when stored, as arithmetic makes it,
   lossy past 2^53; nothing else converts.
5. **A column a list leaves out is NULL, and a NOT NULL one is refused when the plan
   is made**, `Invalid`, at the list. *Other choice:* left to `tables` when a row is
   inserted (`Db`, `NotNull`, naming the column), so that an `INSERT ... SELECT` of
   no rows is not refused.
6. **A NULL for a NOT NULL column is `tables`' refusal**, `Db` with no span, before
   any edit. *Other choice:* the layer checks each value in the gather and gives the
   expression's span, the rule then written in two places.
7. **A write's `ORDER BY` and `LIMIT` are both refused until step 2**, a `LIMIT`
   alone included. *Other choice:* run a `LIMIT` with no `ORDER BY` now, in the order
   of the read.
8. **An `UPDATE` writes, and counts, every row its `WHERE` keeps**, changed or not.
   *Other choice:* a row whose values would not change is skipped: no version, no
   conflict, not counted.
9. **A column set twice in one `UPDATE` is refused** (`DuplicateColumn`). *Other
   choice:* the last assignment wins, as `Tx::update` has it.
10. **`delete_rows` refuses a row the table lacks** (`NoRow`). *Other choice:* it
    passes over it and returns how many it deleted, as `Tx::delete` returns `false`.
11. **The suite's setups are rewritten with `INSERT`** (step 7), `@insert` kept for
    what SQL cannot write. *Other choice:* the old files stay as they are, and only
    new files use `INSERT`; a test of `SELECT` then does not depend on `INSERT`.
12. **`@changed <n>` is a new expectation**, optional, and blessed when a row
    changed. *Other choice:* no change to the format, and `rows_changed` asserted in
    the Rust tests alone.
13. **Nothing is built for making keys**: the guide says how (section 11). *Other
    choice:* this plan waits for, or includes, a column that numbers itself.
14. **The batch errors name positions** (`DuplicateRows { index, first, second }`),
    and the layer passes them on as `Db`. *Other choice:* the layer turns a position
    into the span of the `VALUES` row, which needs the error mapped in `sql`.
15. **(decided) One folder, `writes/`**, with a file for each statement. *Other
    choice, as first written:* three folders, `insert/`, `update/` and `delete/`.

## Implementation notes

### Build step 1: the batch calls in `tables` (25 November 2026)

**Built.**

- `tables::Tx::insert_rows`, `update_rows` and `delete_rows`, with section 5's
  signatures, and `tables::Error::RowTwice(u64)` and `DuplicateRows { index, first,
  second }`, with their `Display`. `NoRow`, `LastVersion`, `LeaseInDoubt`, `NoColumn`
  and `DuplicateColumn` name the new calls in their rustdoc.
- **The single calls run through the batch's code.** `insert` is `insert_batch` of
  one row (generic over how a row is held, so `insert` copies no row into a `Vec`).
  `update` reads its row, checks its changes one by one as before (`NoColumn`, then
  the value), takes the last value of a column named twice, as before, and calls
  `update_read`, which `update_rows` calls too. `delete` and `delete_rows` share
  `delete_read`; `delete` still returns `false` for a missing row. `Db::take_id` became
  `Db::take_ids(table, n)`.
- **The unique check**, `check_batch_keys` in `handle.rs`: for each unique index in
  schema order, each new key in batch order against the tree (`Ix::holder` with no row
  excepted; a holder moved in that index is leaving its key), then the new keys against
  each other (`Ix::held_twice` in `index.rs`, new, which sorts the keys in the index's
  order with `compare_values`, NULLs left out). `Ix::is_unique` is new too.
- **The edits** as section 5 has them: `insert_rows` row by row (the row, then each
  index); `update_rows` in three stages; `delete_rows` row by row. `update_rows`
  forgets the batch's rows in the cache of probed rows before its edits, between the
  first stage and the second, and after, failed or not; the other two after.

**Choices the plan left open.**

- **The order of refusals.** `insert_rows`: the handle, `BuildWithRows`, each row's
  values in order (`ColumnCount`, `WrongValue`, `NotNull`), each unique index's keys
  (`Duplicate`, then `DuplicateRows`), each row's placement (`RowTooLong`), then the
  ids (`LeaseInDoubt`). `update_rows`: the handle, `BuildWithRows`, the columns
  (`NoColumn`, `DuplicateColumn`), `RowTwice` over the ids, then each row in order
  (`NoRow`, `ColumnCount`, each value), each unique index's keys, then each row's
  version and placement (`LastVersion`, `RowTooLong`). `delete_rows`: the handle,
  `BuildWithRows`, `RowTwice`, then `NoRow` for each row. The keys come before the
  placement, as in the single calls.
- **Which pair `DuplicateRows` names**: `second` is the first row of the batch whose key
  an earlier row has, and `first` the earliest row with that key.
- **An empty `update_rows`** checks its columns too, as well as the handle and
  `BuildWithRows`.
- **What the single calls now do differently**, all where two refusals meet or in what
  a refusal costs: `insert` places its row before it takes its id, so an `insert`
  refused as `RowTooLong` into a table of the base with an empty cache no longer leases
  first (the plan's "a refused batch takes no id"). `update` checks its unique keys with
  no row excepted, and lets its own row pass as leaving its key: the same answers.
  `update` forgets its row in the cache between its stages too. Nothing else moved, and
  every test of the table model passed unchanged before a test was added.

**Tests.** A new topic, `src/model/tables/tests/batch.rs`:

- `a_batch_writes_what_the_single_calls_write` (and `..._with_the_cache_of_probed_rows`):
  fourteen transactions of random batches (0 to 6 inserts, updates of 0 to 6 rows on a
  random set of columns in a random order, deletes of 0 to 4 rows) on one table by the
  batch calls and on its twin, in a partition of its own, by the single calls in the
  same order, with leases of 5 so that both lease part way: the same ids, the same log
  entries, and after each commit every record of the two partitions byte for byte but
  the stamp and the row id sequence (the batch leases more at a time). Indexes of both
  forms of slot, one that reads rows, two unique, large values.
- `every_refusal_of_a_batch_changes_nothing`: each refusal of section 5's table, its
  bad row at the first, middle and last position of a batch of three, leaves the
  transaction as it was (`has_pending`, the edit log, the log entries, every row, every
  index and the id cache), and the transaction then commits as its base.
  `a_row_at_its_last_version_refuses_the_batch`, and
  `the_handle_and_a_build_are_checked_even_for_an_empty_batch` (`TableChanged`,
  `NoTable` for a table the transaction dropped, and `BuildWithRows`, for each call,
  with rows and without, and an empty batch editing nothing).
- `keys_may_shift_swap_and_cycle_within_a_batch`: `k + 1` and `k - 1` over every row in
  ascending and descending id order, `k + 3`, a swap of an INTEGER key and of a `nocase`
  TEXT key given in the other case, a cycle of three, a key freed and taken, a value
  that changes only its case, NULLs in a key of one column and of two; every index
  checked against a model after each. `a_key_kept_or_taken_twice_refuses_the_batch`:
  `Duplicate` for a key held outside the batch and by a row of the batch that keeps
  its key, `DuplicateRows` with the pair rule, under `nocase`, and from `insert_rows`.
- `update_rows_reads_no_stale_row_from_the_cache_of_probed_rows`: 64 rows of a TEXT
  index without a prefix (and a unique one) given permutations of their values, cache
  on.
- `a_batch_makes_one_lease_commit_and_a_refused_one_none`, and
  `batches_merge_off_the_head` (a shift, a delete and inserts merged beside another
  commit's inserts and update; a swap merged; a key another commit took meanwhile is a
  `Constraint` naming the batch's row).

The model of `indexes` gains batch calls among its single ones (one call in four, half
of the batches of two or more rows made to take one key of `u` twice), the expected
refusal worked out from the model; `faults`' clients make one call in four a batch
call; `rows`' `random_transactions_keep_the_version_rule` makes one in three (the
version rule over batches), and its other tests now pin a version that goes up once
for two `update_rows` of a row in one transaction and `update`'s last value for a
column named twice (`delete`'s `false` was pinned already). `cargo test` passes (892 tests in `db`'s library, 10 of them new), and so do
`cargo clippy --all-targets -- -D warnings` and `cargo fmt --check`.

**Deliberate breaks**, each made with an edit, seen to fail, and put back with an edit:

- The forget between `update_rows`' stages left out:
  `batch::update_rows_reads_no_stale_row_from_the_cache_of_probed_rows`,
  `batch::a_batch_writes_what_the_single_calls_write_with_the_cache_of_probed_rows` and
  `indexes::every_form_of_index_keeps_its_order_with_the_cache_of_probed_rows` fail.
- No moved row taken as leaving its key, as a check of each key as each row is written
  would have it: `batch::keys_may_shift_swap_and_cycle_within_a_batch`,
  `batch::batches_merge_off_the_head`, `batch::a_batch_writes_what_the_single_calls_write`,
  `batch::update_rows_reads_no_stale_row_from_the_cache_of_probed_rows` and
  `indexes::unique_keys_are_checked_at_each_call` (a single `update` whose own row holds
  its new key under `nocase`) fail.
- The check of two rows of a batch left out: `batch::every_refusal_of_a_batch_changes_nothing`,
  `batch::a_key_kept_or_taken_twice_refuses_the_batch`,
  `batch::a_batch_makes_one_lease_commit_and_a_refused_one_none` and `faults` fail; and
  both tests of the `indexes` model once it was made to take one key twice (at first it
  did not, and passed).
- `insert_rows` placing every row but the first inside the edits:
  `batch::every_refusal_of_a_batch_changes_nothing` fails at the first `RowTooLong`.

**Not tested**: `LeaseInDoubt` from a batch. No test makes a lease end in doubt at its
last attempt; that the ids are taken after every other check is by the code's order.

**Documentation now**, since the calls are public: `docs/client/tables.md`, sections
3 (the three calls, the two errors, "Batches"), 7 (a batch's ids) and 9 (that a batch
has not been measured apart), and `.claude/rules/tables.md`. The rest of section 16
waits for step 8.

**The load tool's `tables` inserts, before and after**, on the development PC
(`--rows 10000,100000`, the default 400 calls; two runs of each build, alternating:
before, after, before, after). The p50 of one insert, the call alone, in µs:

| Table (index) | 10,000 before | 10,000 after | 100,000 before | 100,000 after |
| --- | --- | --- | --- | --- |
| `plain` (none) | 9, 10 | 10, 9 | 13, 13 | 15, 13 |
| `k` (INTEGER, a prefix) | 12, 12 | 12, 12 | 17, 16 | 17, 18 |
| `k_np` (INTEGER, none) | 127, 127 | 127, 127 | 220, 220 | 213, 214 |
| `t_p` (TEXT, a prefix) | 12, 12 | 12, 12 | 17, 18 | 31, 17 |
| `t` (TEXT, none) | 127, 126 | 126, 128 | 226, 219 | 220, 222 |
| `s_p` | 116, 115 | 124, 116 | 187, 190 | 324, 193 |
| `three` (three indexes) | 250, 236 | 241, 238 | 418, 420 | 405, 407 |

They did not move: every difference is inside what the two runs of one build differ
by, and the two outliers of the first run after (`t_p` and `s_p` at 100,000) are not
in the second. So no run on the second machine was made.

**The gate**: the three signatures, the two errors, and `delete_rows` refusing a
missing row (`NoRow`, where `delete` returns `false`), before the layer is built on
them.

**The user's decision at the gate** (25 November 2026): the batch calls passed as built,
the signatures, the two errors and `delete_rows`' `NoRow` unchanged, with "complete all
the steps in the plan".

### Build steps 2 to 8: the three statements in `db::sql` (25 November 2026)

**Built.**

- `src/sql/plan.rs`: `Node::Insert { table, rows }`, `Node::Update { table, access,
  filter, set }`, `Node::Delete { table, access, filter }`; `Rows` (`Values`, `Query {
  query, places }`); and `Target`, the write's table, which section 13 gives as a bare
  `Table`: a wrapper whose `Debug` form is the name alone, as a query's `Source` has, so
  that a write's plan shows its access and not the table's whole schema. The dispatch's
  three arms are one call each.
- `src/sql/plan/write.rs`, new: `insert`, `update`, `delete`, and their helpers
  (`check_order_limit`, `target`, `column_list`, `selection`, `check_stored`,
  `value_for`, `span_of`, `output_spans`). `src/sql/plan/query.rs`: `query` split into
  `check` (`check_parts` then `check_forms`) and `checked`, so that an `INSERT` refuses
  its source query's parts before it looks up its target; and `selection_of`, the
  `WHERE`'s binding and type check, written once for queries and writes.
- `src/sql/exec.rs`: `insert`, `update` and `delete`, each a gather and then one batch
  call, made whatever the gather found (an empty batch too). They stay in `exec.rs`
  (391 lines), under the plan's "about 400".
- `src/sql/result.rs`: `ResultSet::changed(n)` and `into_rows` (an `INSERT`'s source
  query's rows, taken).
- The runner: `@changed <n>` (`Expect::Changed`, its refusals in `format.rs`, `check`
  in `run.rs`, `Problem::Changed`, and in `report.rs` `expect_of` and `write_expect`).

**Choices the plan left open.**

- **The span of a row of `VALUES`** is its first expression to its last: a row of one
  value is that value.
- **`t.c` in a value of `VALUES`** (section 19's open question): `NoColumn`, at `c`.
  The binder is given no columns and the target's name to go by, so `t.c` passes the
  qualifier and finds no column; `x.c` is `NoTable`.
- **The `what` of a stored value's type error**: `a value for an INTEGER column` and
  the like, one for each type, the plan's form.
- **`@changed` on a result with columns** fails as a query nothing checks
  (`Problem::Unchecked`); a blessing writes `@changed <n>` for a statement of no
  columns that changed at least one row, and nothing for one that changed none.
- **The planners of `UPDATE` and `DELETE`** were written with `INSERT`'s, in one pass,
  and tested in their own steps; nothing of step 3 or 4 waited on step 2's report.
- **The tests read what `tables` keeps test-only**: `update`'s and `insert`'s tests
  read `tables::Tx::entries` (by its `Debug` form, since `LogEntry` is in a private
  module) and use `Db::with_lease_size`; the layer itself names nothing but the
  public API.

**Tests.** New topics in `src/sql/tests/`: `insert` (8), `delete` (4), `update` (7),
`atomic` (2), `halloween` (4), `write_model` (1), `write_oracle` (1); `concurrent` gained
the rows of the two-client table that insert, as statements; `depth` gained eight
shapes (the tallest `+` chain and nested `-` in `VALUES`, a `+` chain and a `BETWEEN`
chain as an assignment, nested `NOT` as a write's `WHERE`, a `+` chain in a source
query and a `BETWEEN` chain in its `WHERE`, and a `BETWEEN` chain as a `DELETE`'s
`WHERE`), passing on 1 MiB and three runs each on 448 and 384 KiB. Script files:
`writes/insert.sqltest` (15 tests), `writes/update.sqltest` (9), `writes/delete.sqltest`
(6), `refused/writes.sqltest` (5), `transactions/writes.sqltest` (11). The runner's tests
of `@changed`: `format` (`changed_is_read`, eight refusals), `must_fail` (three),
`must_pass` (one), `bless` (an `INSERT` blessed `@changed 2`, a refused one blessed with
its carets, a wrong `@changed` blessed, one that changed nothing left with nothing).

- **`write_model`**: sixteen rounds of thirty statements, each round committed, on a
  table of `model`'s columns with `id` the primary key, `i` and `n` (`nocase`) unique
  and two indexes that are not; `INSERT`s of literals, `UPDATE`s of random columns
  (`id` mostly shifted), `DELETE`s, their `WHERE`s mostly `oracle`'s. It saw 125
  inserts, 79 updates and 94 deletes run, 10 evaluation errors, every refusal of a key
  (`NotNull` 25; `Duplicate` of each key 70, 40 and 15; `DuplicateRows` 12, 7 and 3),
  99 statements read through an index, and 2 whose scan would fail where the index's
  read wrote.
- **`write_oracle`**: 300 statements from one head, 256 through an index; the scan
  failed for 39, the index's read failed too for 34 and wrote for 5; 2,776 rows
  changed in all.
- **Found by the first run of `write_oracle`**: `model`'s generator, asked for a REAL,
  can give an INTEGER (`- (7 + NULL)`: arithmetic with an untyped NULL takes the other
  operand's type). A query never minded; a stored value does. `Gen::stored` gives an
  expression of the type exactly, or an untyped NULL, and both random tests use it.
- **The tests that pinned the refusal**, rewritten: `refused/statements.sqltest` (the
  three statements gone from `statements`, `ALTER TABLE` in their place in the other
  two tests), `transactions/one-client.sqltest` (`ALTER TABLE`), `pipeline.rs` (four
  places: `ALTER TABLE` for a statement refused before its parameters, the three out
  of the list of statements not run, an `UPDATE` of the wrong type as the refused
  statement, and among `create_plan`'s refusals an `INSERT` of the wrong type, an
  `UPDATE` with `LIMIT` and a `DELETE` of no table), and the runner's `bless`,
  `must_fail` and `must_pass`.

`cargo test` passes (922 tests in `db`'s library; the script files hold 238 tests, from
192), and so do `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check`.

**Deliberate breaks**, each made with an edit, seen to fail, and put back with an edit:

- **The apply made row by row** (an `update_rows` a row, which is also a key checked as
  each row is written; the read cannot be run beside the writes, since `exec::read`
  borrows the transaction): `halloween::a_key_shifted_in_either_order`,
  `halloween::a_swap_of_two_columns`, `atomic::a_refused_update_changes_nothing`,
  `update::the_plan_of_an_update`, `update::a_table_created_in_the_transaction`,
  `update::build_with_rows_both_ways`, `write_model` and `sqltest::writes` fail.
- **An assignment evaluated against the row as written** (each later assignment seeing
  the earlier ones): `halloween::a_swap_of_two_columns`, `write_model`, `write_oracle`
  and `sqltest::writes` fail.
- **A refusal placed after the first edit** (an `INSERT`'s rows each a batch of their
  own): `atomic::a_refused_insert_changes_nothing`, `insert::ids_and_leases`,
  `write_model` and `sqltest::writes` fail.
- **The check of two rows of a batch left out** (in `tables`): `write_model`, both
  `atomic` tests and `sqltest::writes` fail.
- **A column left out given another value than NULL**: the layer cannot see a fill
  value (`tables` makes none public), so the break gives an INTEGER column left out
  the value 7. `insert::a_dropped_and_an_added_column`,
  `insert::an_insert_writes_its_rows_and_counts_them` and `sqltest::writes` fail.

**Step 7, the setups.** 36 `@insert` blocks became `INSERT`s of their rows (the plan's
40 counted lines, one of them a comment, and 39 blocks), `inf` and `-inf` written
`CAST('inf' AS REAL)` and `CAST('-inf' AS REAL)`. Every file then passed with nothing
blessed, the rejections' row ids included. Three blocks stay `@insert`, each for a NaN
of a given sign, with a comment saying so: `compare/numbers.sqltest` (`p`),
`compare/types.sqltest` (`r`) and `index/numbers.sqltest` (`s`).

**Step 8, the documentation.** `docs/client/sql.md`: the opening and section 1 (gather,
then apply, and why a refused write changes nothing), the quick start inserting with
`INSERT`, section 3 (`rows_changed`, the `Invalid`, `Type` and `Db` rows), section 4
(the three statements, a snippet, the order of refusals, `BuildWithRows`, the plan's
`Debug` form, "Making keys", "Every other statement" without the three, the `WHERE` of a
write read as a query's), section 5.1 (the type of a stored value), 5.6, section 8 (a
write's rows at the commit, the `WHERE` not guarded, and a two-client table of writes),
sections 9 and 10. Every snippet of `sql.md` was run as written (a throwaway example,
deleted after): the new one ends by dropping its transaction, so that 5.7's rows are as
before. `docs/client/tables.md` (its opening and section 10), `introduction.md` (section
4, the table of files and section 8), `docs/sqltest.md` (sections 4, 7, 8 and 10),
`.claude/rules/sql.md`, `sqltest.md` and `sqlparse.md`, `CLAUDE.md` and
`docs/remaining_work.md`; `src/sql.rs`'s module documentation.

**Not done, and why**: the load tool has no scenario for writes through SQL (section
18 leaves it for later); the plan's numbers for a batch are the step 1 report's only.

### The review (25 November 2026)

At the user's request, one agent (Fable) reviewed the whole of the work against the
plan, the code and the guide. It found no correctness bug, and eight findings, each
judged on its merit and fixed:

- **Ids lost to a failed lease** (a risk): `Db::take_ids` took ids from the cache one
  at a time and leased when it ran out; a lease that failed (in doubt, the table gone
  from the head, a store failure) lost the ids already taken, where the old `insert`
  could lose none. Now they go back to the front of the cache (`Cache::give_back`), so
  a refused batch takes no id, `LeaseInDoubt` included: better than the plan's "but
  for `LeaseInDoubt`". Tested by `batch::a_failed_lease_gives_back_the_ids_taken` (the
  table dropped on the head, so the lease is `NoTable`), which fails with the give-back
  left out.
- **`docs/sqlparse.md`** still said the layer refuses every statement but the schema
  statements and a query: now it names the writes.
- **`DuplicateRows`' positions**: the guide, `tables.md` and the rustdoc now say they
  count from 0, and `sql.md` that for an `UPDATE` they follow the order of the read,
  which is not promised and names no row.
- **`delete::build_with_rows_whatever_the_rows`** ran on an empty table: it now holds a
  row, so `DELETE FROM t` keeps one and is refused all the same.
- **`delete` lacked** section 15's dropped and added column, table created in the
  transaction, and parameters in the order of the text: one test,
  `columns_a_created_table_and_parameters`, has them.
- **The count of `writes/insert.sqltest`**: 15 tests, not 14.
- **"One lease commit a statement"** in `sql.md` and `tables.md` now carries the
  rustdoc's caveat, another user of the handle's cache taking ids meanwhile.
- **`LeaseInDoubt` from a batch** stays untested (no test makes a lease end in doubt
  at its last attempt); the give-back test covers the path it takes.

The reviewer also noted, rightly, that the twin test of step 1 now compares a batch
with single calls that run through the same code, so it pins a batch of N against N of
one, not two writers; the checks written apart are the `reference_cmp` models
(`batch`, the `indexes` model, `write_model`) and `load_table` against inserts byte for
byte.

After the fixes `cargo test` passes (924 tests in `db`'s library), and so do
`cargo clippy --all-targets -- -D warnings` and `cargo fmt --check`.

### The `tables` scenario on the laptop server (25 November 2026)

The single calls now run through the batch code, so the load tool's `tables` scenario
ran on the laptop server with its defaults (10,000, 100,000 and 1,000,000 rows, three
servers of each kind) for eab46d4, before the batch calls, and 4510513, this plan as
committed: alternating, two runs each, with a `dd` probe of 4 KiB synced writes before
and after each run (2.0 to 3.2 MB/s). Nothing moved. Over the 22 insert rows of each size
(each table with the cache of probed rows off, on and off again), the geometric mean of
4510513's p50 over eab46d4's was:

| | 10,000 rows | 100,000 | 1,000,000 |
| --- | --- | --- | --- |
| The insert call alone | 1.00 | 0.98 | 0.98 |
| Its transaction (the commit) | 0.99 | 0.99 | 1.01 |
| The reads (19 rows), which the plan left alone | 0.99 | 0.98 | 1.06 |

The medians are 0.99 to 1.01, but for the transactions and the reads at a million rows
(1.02 and 1.04). The rows that move by more, up to 1.6 either way, move as much between
the two runs of one binary: at a million rows a call on `t`, `k_np` or `three` takes 10
to 30 ms in one run and 40 to 65 ms in another, on either binary.

Both binaries measured slower than `docs/client/tables.md` section 9 on some rows, an
insert with no index into 10,000 rows taking 46 to 65 µs against its 15 µs, taken on 21
November. That is older than this plan: the runs of the single-server plan's step 4, on
24 November, gave one binary 15 to 65 µs for the same call across its runs. At the
user's word the section's table now holds the spread of these four runs (the two
binaries measured alike), with a line saying the cheapest calls vary from run to run.
