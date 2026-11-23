# The SQL test suite: design plan

This is a plan for a suite of SQL tests kept as script files: each file holds named
tests, and each test is SQL statements with what each must give, rows or an error. A
runner inside `db`'s tests reads the files and runs them through `db::sql` on the
simulated cluster, so a run is the same every time. The suite tests the grammar (what
parses, and the error and its place when it does not) and the actions (what a
statement does, returns or refuses), and, in its last step, commits made at the same
time, in an order the script fixes.

```text
sqltests/<area>/<name>.sqltest --parse--> tests --run--> a report, or the test fails
                                            |
                                            a fresh `tables` partition a test,
                                            `sql::prepare` and `sql::execute`
```

**Status:** built, every step (23 November 2026). Steps 1 to 4 and 6 first: the probe,
the format, the runner with the first files, `@insert`, `@params` and blessing, and the
format's page (`docs/sqltest.md`) with the tidy-up. Step 5, named transactions, which you
had left for later, after them the same day. The Implementation notes at the end give
each step's report, and where the build departs from sections 6 and 12. Every assumption is confirmed (23 November
2026), and the probe's numbers kept assumption 3 as written. Written the same day,
against `5c67a43`. Section 15 says what I read and what I did not check before the
build.

What came from you (23 November 2026):

- **A test suite for SQL in particular**, in the manner of the `.sqltest` files of
  Turso's SQLite conformance tests.
- **A plan of its own**, apart from the expressions plan
  (`docs/sql-expressions-plan.md`).
- **The format need not be theirs** and is to fit this system.
- **A number of SQL test files that give reproducible queries**, testing the grammar
  and the actions.
- **Whether it covers commits at the same time is mine to decide.** It does, where
  the outcome is fixed by the order of the calls (section 6), as a last step that can
  be left out.
- **The suite is likely built before the expressions plan** (said while this was
  being written). That plan now says so, in its status and its section 15, and this
  plan's last step brings it up to date again with what the suite then is.

Everything else is mine, and what you would want to decide is listed as seventeen
[assumptions](#assumptions), each with the other choice. **You confirmed all
seventeen as written** (23 November 2026). One of them reverses what I
told you before the plan: rows are loaded by a directive of the runner, not held back
until SQL has `INSERT` (assumption 9).

In short:

1. **Files of tests.** `sqltests/` at the repository root, a folder an area, each
   file `<name>.sqltest`: named `setup` blocks and named `test` blocks.
2. **Every test starts from an empty database**: a fresh `tables` partition, then the
   setups it names, then its statements. Nothing carries from one test to the next.
3. **A statement is followed by what it must give**: rows, a count, column names, or
   an error with its place marked by a line of carets under the statement.
4. **Values are written as the dialect writes literals** (`NULL`, `1`, `1.0`, `TRUE`,
   `'it''s'`, `x'0aff'`), so a NULL, an empty string, `1` and `1.0` cannot be taken
   for each other. Rows are compared in any order unless the test says otherwise.
5. **The runner is part of `cargo test`**, on the simulated cluster, one test function
   a folder. Two environment variables narrow a run and rewrite expectations.
6. **There is no second engine to check against.** Expected results are written by
   hand, or written by the runner (`@bless`) and then read in the diff.
7. **Commits at the same time** are named transactions begun and committed in the
   order the script gives, in one thread.

Six build steps: a timing probe; the format and its parser; the runner with the first
files; `@insert`, `@params` and blessing; named transactions; the format's page and
the tidy-up. You expect to build it before the expressions plan, which is what I
would recommend: each of that plan's steps then adds its files (assumption 15).

Fourteen things are easy to miss:

- **The `;` that ends a statement is the script's, not the statement's.** It is cut
  off before the text is prepared. So `SELECT a FROM;` in a file is the statement
  `SELECT a FROM`, whose error is at the end of input, and a statement's own `;` is
  written as a second one.
- **A `;` at the end of a line ends the statement, wherever it is**: inside a string
  or a comment too. And a comment after the `;` keeps the statement open. Section 3
  has the rule.
- **`1` is not `1.0`, and `''` is not `NULL`**: a row is compared value by value,
  with its types.
- **Rows match in any order** by default. Nothing in the dialect promises an order
  yet.
- **A query whose result nothing checks is a failure**, not a pass.
- **After a step fails, the rest of its test is not run.** The other tests of the
  file are.
- **`@insert` goes through the Rust API**: it tests no SQL, and a test of `INSERT`
  will be written in SQL when there is one.
- **Built before the expressions plan, no file could read a row it inserted**:
  `SELECT * FROM t` was refused until that plan's step 2. Until then the suite's
  results came from the system tables, and `@insert` was proven by the runner's own
  tests. That plan is built, and files now read their rows.
- **Blessing writes what happened, right or wrong.** The diff is the review.
- **Commits at the same time are an order of calls and nothing more**: no threads, no
  faults, no timing. Those stay in the Rust tests.
- **A folder must be listed in the runner**, one line each; a test fails if a folder
  of `sqltests/` is not.
- **A span counts bytes and a caret marks a character**: under a name with letters
  outside ASCII there are fewer carets than bytes.
- **The simulated cluster is small and slow on purpose** (leaves of 16 bytes): the
  suite is for answers, not for speed, and a test of ten thousand rows does not
  belong in it.
- **The suite does not replace the Rust tests.** What cannot be a script stays there:
  random expressions against a reference, the stack, a plan's `Debug` form, faults.

## 1. Terms

- **The suite**: the files under `sqltests/`. **The runner**: the code that reads and
  runs them. **The format**: what a file may hold (section 3).
- **Test**: one `test` block. **Step**: one statement of a test with its
  expectation, or one directive that does something (`@insert`, `@commit`).
- **Expectation**: what a step must give: `@rows`, `@count`, `@columns`, `@error`.
- **Bless**: to have the runner write an expectation from what a step gave.
- **Turso's format**: the `.sqltest` format of `tursodatabase/turso`, as its
  documents describe it.

## 2. What it is for, and what it is not

**For:**

- **The grammar, through `sql::prepare`**: that a statement parses, and for one that
  does not, the message and the span.
- **The actions, through `sql::execute`**: the rows and the columns of a result, and
  every refusal of the layer with its span (`Unsupported`, `Name`, `Invalid`, and the
  expressions plan's `Type`, `Evaluation` and `Parameter`), and what `tables` refuses
  beneath it.
- **A statement's effect on later statements**, in one transaction and after a
  commit.
- **Two transactions from one head**, committed in a stated order (section 6).

**Not for:**

- **The shape of the tree** a statement parses to. That stays in
  `sqlparse/tests/parse.rs`, which asserts it (assumption 13).
- **Anything random**, or checked against a second implementation: the expressions
  plan's reference evaluator and partition check.
- **The stack**, a plan's `Debug` form, and whatever needs the Rust API beyond
  loading rows.
- **Faults**: servers stopping, commits in doubt.
- **Speed.**

**The Rust tests in `src/sql/tests/` stay as they are** (assumption 14). Some of what
they check the suite will check again. Moving a case from one to the other is not
part of this plan.

## 3. The format

A file is text, UTF-8, read with either line ending. It holds comments, `setup`
blocks and `test` blocks, in any order.

```text
# Comparisons in a WHERE.

setup people {
    CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT COLLATE nocase, age INTEGER);
    @insert people {
        1, 'Ann', 30
        2, 'bob', NULL
        3, 'Cy', 41
    }
}

@setup people
test where-keeps-true-alone {
    SELECT id, age FROM people WHERE age > 35;
    @columns id INTEGER, age INTEGER
    @rows {
        3, 41
    }

    SELECT id FROM people WHERE age IS NULL;
    @rows {
        2
    }
}

@setup people
test text-against-an-integer {
    SELECT id FROM people WHERE age = '30';
                                ^^^^^^^^^^
    @error Type
}

test a-table-that-is-not-there {
    DROP TABLE nope;
               ^^^^
    @error Name NoTable "nope"
}
```

**Blocks.**

- `setup <name> { ... }`: statements and `@insert`s that a test can ask for. No
  expectations: every step of a setup must succeed.
- `test <name> { ... }`: steps. Before it, on lines of their own: `@setup <name>`,
  any number, applied in the order written; and `@skip "reason"`, which leaves the
  test out and counts it.
- A name is letters, digits, `_` and `-`. Names are unique in a file, tests among
  tests and setups among setups.
- `#` starts a comment on a line of its own, outside a statement: between blocks,
  between steps, and between the rows of a `@rows` or an `@insert`.

**Statements.** Inside a block, a line that does not begin with `@`, `^` or `#`
begins a statement, which runs to the first line whose last character, spaces aside,
is `;`.

- **That `;` is cut off**, and the text before it is what `sql::prepare` is given:
  its lines as written, indentation included, joined by a line feed. The parser takes
  a `;` of the statement's own, so `SELECT a FROM t;;` tests that.
- **The rule knows no SQL.** A `;` that ends a line inside a string, a quoted name or
  a comment ends the statement there, and a `--` comment after the `;` keeps the
  statement open, so that the next line joins it. Such a statement is written
  another way, or tested in the parser's own tests. The runner's tests pin both
  (section 12).
- A line inside a statement can begin with anything: `@name`, a parameter, is not a
  directive there. The one exception is **a caret line**, a line of nothing but
  spaces and `^`: it is never statement text. Inside a statement it marks the line
  above it and is left out of the text; after the statement it marks the last line
  (section 5).

**Directives before a statement**, each for the next statement alone:

- `@params <value>, ..., <name> = <value>, ...`: the positional values in order, then
  the named ones, each name with its prefix (`:a`, `@a`, `$a`).
- `@parse`: the statement is prepared and not run. It must parse, or fail as its
  `@error` says.
- `@in <transaction>`: section 6.

**Expectations after a statement.**

| Expectation | The step passes when |
| --- | --- |
| None | The statement succeeds and returns no columns |
| `@rows { ... }` | It returns exactly these rows, in any order, each the number of times written |
| `@rows ordered { ... }` | The same, in this order |
| `@count <n>` | It returns this many rows |
| `@columns <name> [<type>], ...` | With `@rows` or `@count`: the result's columns have these names, in order, and these types if given |
| `@error <Variant> [<detail>]` | It fails with this error (section 5) |
| `@bless` | Never, until the runner has written one of the above in its place (section 8) |

- **A query needs `@rows` or `@count`**: a statement that returns columns with
  neither is a failure (assumption 7).
- **A row** is a line of values separated by commas, a value for each column. A TEXT
  value can run over lines, the line feed part of it.
- **A column's name** in `@columns` is written bare if it is letters, digits and `_`
  and does not start with a digit, else in double quotes, `""` for a quote: `"a +
  1"`. Its type is one of the five, or `NULL` for a column with none, compared with
  `ResultSet::types` (the expressions plan, step 3); all are given or none.

**Other steps**: `@insert` (section 4), and `@begin`, `@commit` and `@rollback`
(section 6).

## 4. Values and rows

A value is written as the dialect writes a literal, with four forms the dialect lacks
for values SQL cannot write:

| Value | Written |
| --- | --- |
| NULL | `NULL` |
| INTEGER | `1`, `-1` |
| REAL | `1.0`, `-0.0`, `1e300`: the shortest text that reads back as the same REAL, always with a point or an exponent; and `NaN`, `-NaN`, `inf`, `-inf` |
| BOOLEAN | `TRUE`, `FALSE` |
| TEXT | `'Ann'`, `''` for a quote |
| BLOB | `x'0aff'` |

- **An expected row is read into values and compared as values**, by their type and
  contents: `1` is not `1.0`, `TRUE` is not `1`, and `''` is not `NULL`. So `true`
  and `TRUE`, and `1.50` and `1.5`, are one expectation.
- **REALs are compared by their bits**, as `tables::Value` compares them, but for the
  payload of a NaN, which the text does not carry: a NaN matches a NaN of its sign.
- **Rows in any order** are compared as two collections where each row counts as
  many times as it is there. The runner sorts both by their text.
- **`@insert <table> { rows }`** puts each row into the table of that stored name
  with `tables::Tx::insert`, in the transaction a statement would run in. It is how a
  table gets rows while SQL has no `INSERT`, and after that how it gets a value SQL
  cannot write (assumption 9). A row `tables` refuses fails the step.

## 5. Errors

```text
    CREATE TABLE t (a INTEGER, a TEXT);
                               ^
    @error Name DuplicateColumn "a"
```

- **The variant** is `sql::Error`'s, by name: `Parse`, `Unsupported`, `Name`,
  `Invalid`, `Type`, `Evaluation`, `Parameter` and `Db`. (When this was written there
  was `Parameters` in place of `Parameter`, and no `Type` or `Evaluation`: the
  expressions plan changed them.)
- **The detail** is optional. Written, it must be the error's, exactly; left out,
  only the variant is checked (assumption 6). Its form for each variant:

  | Variant | Detail |
  | --- | --- |
  | `Parse` | `"message"` |
  | `Unsupported`, `Invalid`, `Evaluation` | `"what"` |
  | `Name` | The `NameError`, then `"name"`; or the kind alone |
  | `Type` | `"what"`, then the types found, `NULL` for none |
  | `Parameter` | `NoValue` or `Unused`, then the parameter (`?2`, `:a`); or the kind alone |
  | `Db` | The `Debug` form of the `tables::Error` inside, or of a rejection, or the error's text |

- **The span** is a line of carets directly under the line of the statement it is
  in, a caret under each character of the span. A span over several lines has a
  caret line under each, the ones before the last inside the statement (section 3's
  exception). With no caret line the span is not checked.
- **What carets cannot draw** has a line of its own: `@span <start>..<end>`, in bytes
  of the statement's text, and `@span none` for an error that has none (a whole
  statement `Unsupported`). An empty span at the end of the text is one caret under
  the script's `;`.
- A blessed error is written in full: the detail, and the carets or the `@span`.

## 6. Transactions, and commits at the same time

**With no transaction named**, the statements of a test run in one transaction, begun
at the first and committed after the last; that commit must succeed (assumption 8).
A statement that fails leaves it open, as the layer promises, and the next step runs
in it.

- `@commit` commits it there, and the next statement begins a new one from the new
  head. So a test can read back what it committed.
- `@rollback` drops it.
- Each setup is a transaction of its own, committed before the test begins.

**Named transactions** (assumption 10), for two clients from one head:

```text
setup two-tables {
    CREATE TABLE t (a INTEGER);
    CREATE TABLE u (a INTEGER);
}

@setup two-tables
test two-indexes-of-one-name {
    @begin a
    @begin b
    @in a
    CREATE INDEX i ON t (a);
    @in b
    CREATE INDEX i ON u (a);
    @commit a
    @commit b rejected serialization catalog

    CREATE INDEX i ON u (a);
                 ^
    @error Name IndexExists "i"
}
```

- `@begin <name>` begins a transaction from the head as it is then.
- `@in <name>` before a statement or an `@insert` runs that one step in it. A step
  with no `@in` runs in the unnamed transaction.
- `@commit <name>` commits it and must succeed. `@commit <name> rejected [<detail>]`
  must be rejected (`magoi::Error::Rejected`). Each part of the detail may be left out
  from the right, and is then not checked; what is written must be the same:
  `serialization`, `serialization catalog`, `serialization <table>` (any row, or `row
  0`, the table itself), `serialization <table> row <id>`, and `constraint [<table>
  [index <id> [row <id>]]]`; for any other rejection, the `Debug` form of its reason,
  exactly. A table is written by its name, found by its id in the transaction's base
  (where a table another commit dropped still is), or `#<id>` with no name there;
  `tables` gives no name for an index's id. A report writes the rejection in full.
- `@rollback <name>` drops it. A name can be begun again once it is ended.
- A `@begin` of a name already open, an `@in`, `@commit` or `@rollback` of one that is
  not, and a name still open at the end of its test, are errors of the file, found as
  it is read. `@in` does not go on a `@parse` statement.

**Why this is reproducible.** Nothing runs at the same time. Two transactions hold
two trees from one base, and the second commit is merged by the partition's merge
function, which is given the same trees whenever the calls come in the same order.
The simulated network is seeded and nothing in a script fails a server.

**Row ids, and the head.** An insert into a committed table takes its id from the
handle's cache, and when the cache is empty it first leases ids in a commit of its
own, which moves the head. So before a test's first `@begin`, the runner reserves ids
(`Db::reserve_ids`, `tables::LEASE_IDS` of them) for every table on the head, as
`src/sql/tests/concurrent.rs` does by hand (assumption 11), and never again: a lease
at a later `@begin` would move the head between transactions already begun. A table
made after the first `@begin` has none reserved, and its first insert leases them in
a commit of its own. A table created in a transaction takes ids from its own counter
until it is committed, so a setup that creates a table and fills it is one
transaction with no lease.

**What stays in the Rust tests**: servers stopping, commits in doubt, clients against
a model over random rounds, the paths the merge counts, and every case that needs the
Rust API to update or delete a row. The suite's rows are those of
`docs/client/sql.md`, section 8 (section 7 when this was written), and those of
`docs/client/tables.md`, section 8, that insert, create or drop, with `@insert`; those
that update or delete wait for SQL to write rows.

## 7. The runner

- **A module of `db`'s tests**, `sqltest`, at the crate root as `cluster_tests` is,
  since the simulated cluster exists only under `cfg(test)` (assumption 1). It names
  `sql`, `model::tables`, `magoi` and `test_support`.
- **One cluster a file, one partition a test** (assumption 3): `client_cluster`, a
  system on it, and for each test a new partition of type `tables` and a new
  `tables::Db`. The partition is made at the first step that needs it, so a test of
  `@parse` steps alone makes none.
- **One test function a folder** of `sqltests/`, a line each in the runner, so that
  `cargo test` runs the folders in parallel and names the one that fails. A further
  test fails if a folder on disk has no line, and another reads every file and fails
  on one that does not parse, with no cluster made (assumption 2).
- **A test** runs its setups, then its steps in order. At the first step that fails
  the test stops and the failure is kept; the file goes on with its next test.
- **The report** names each failure by file, line, test and step, with the
  statement, what was expected and what came: the rows missing and the rows not
  expected, or the error with its span drawn as carets. The test function then fails
  with the count. Skipped tests are counted and listed.
- **`SQLTEST=<text>`** runs only the tests whose `folder/file::test` holds the text.
  A folder with no such test passes, having run none, so the check that reads every
  file is also the one that fails when the text matches no test of any file.
- **`SQLTEST_BLESS=1`** blesses (section 8). The check that reads every file does
  nothing in such a run, since the folders are rewriting files beside it; the run
  without the variable that follows a blessing makes it.

```powershell
cargo test -p db sqltest
```

## 8. Blessing

There is no second engine whose answers the suite can be checked against, as Turso's
is against SQLite. An expectation is right because someone read it.

With `SQLTEST_BLESS=1` the runner rewrites the files it runs (assumption 12):

- **`@bless` is replaced** by what the step gave: `@columns` and `@rows`, or the
  error in full.
- **An expectation that failed is replaced** in the same way.
- **Rows that match in any order are written sorted** by their text, so that a
  change in the order a query returns them changes no file.
- Nothing else in the file is touched, and the file keeps its line endings.

A run without the variable never writes, and fails on a `@bless` left in a file. The
rule for whoever blesses: narrow the run with `SQLTEST`, and read every changed line
of the diff before it is kept. A step's report lists the files it blessed.

## 9. The files

`sqltests/<area>/<name>.sqltest`. The areas this plan made:

- `grammar/`: `@parse` steps, a file a kind of statement, its forms and the errors a
  writer of SQL most often meets, each with its message and span. It is a sample, not
  a copy of the parser's tests.
- `schema/`: `CREATE TABLE`, `DROP TABLE`, `CREATE INDEX`, `DROP INDEX`: what each
  makes, read back through the system tables; the rule of names; invented names; each
  refusal.
- `system/`: the four system tables, on an empty database and after schema
  statements.
- `refused/`: every statement and every part of a query the layer does not run.
- `transactions/` (step 5): a refused statement leaves the transaction usable; a
  rollback; a commit read back; the two-client rows of `docs/client/sql.md`, section
  8 (section 7 when this was written); and those of `docs/client/tables.md`, section
  8, that insert, create or drop.

And with the expressions plan, a folder for each of its topics, written as its steps
are built (assumption 15):

| Expressions plan | Files |
| --- | --- |
| Step 2 | `select/` (the form of a query, columns, a system table with a `WHERE`); `logic/`; `compare/` for a column against a literal |
| Step 3 | `select/` (an alias, `t.c`, `t.*`, expressions as items); the types in `@columns` |
| Step 4 | `params/` |
| Step 5 | `logic/` and `compare/` (`BETWEEN`, `IN`, `IS TRUE`, the collation rule) |
| Step 6 | `arithmetic/`, `cast/` |

## 10. The source

- `src/lib.rs`: `#[cfg(test)] mod sqltest;`.
- `src/sqltest.rs`: the module's documentation, the folders' test functions, the two
  checks of the files.
- `src/sqltest/format.rs`: a file as data (`Script`, `Setup`, `Test`, `Step`,
  `Expectation`), and the parser, whose errors name a line.
- `src/sqltest/value.rs`: a value read from text and written as text; rows.
- `src/sqltest/run.rs`: running a file, a test and a step; transactions.
- `src/sqltest/report.rs`: failures, carets drawn from a span and read to one.
- `src/sqltest/bless.rs`: rewriting a file.
- `src/sqltest/tests.rs`, `src/sqltest/tests/`: the runner's own tests (section 12).
- `sqltests/`: the suite.

The runner takes a script as text, so that its own tests give it one in a string.

## 11. Documentation

- `docs/sqltest.md`, new, kept current: the format, for whoever writes a test file,
  with the commands and the rule for blessing.
- `.claude/rules/sqltest.md`, new, with `src/sqltest.rs`, `src/sqltest/**`,
  `sqltests/**`, this plan and the page as its paths.
- `CLAUDE.md`: the command; a line in "Test layout" for the suite and the module; the
  Architecture index; this plan among the built ones.
- `.claude/rules/sql.md`: "Adding a statement" gains its files in `sqltests/`.
- `docs/sql-expressions-plan.md`: its status and its section 15, which name this
  suite, checked against what was built.
- `docs/remaining_work.md`: section 14's list.

## 12. Tests of the runner

A runner that passes everything is the likely defect, so most of its tests are
scripts that must fail, each given as a string and each asserting the failure it
reports.

- `format`: every form of section 3 read into data; each error of the format with
  its line (a block not closed, a name twice, a setup not defined, an expectation
  with no statement, two expectations, a row inside `@rows` that is no row, `@error`
  with carets and `@span` both); either line ending; a statement over lines; the two
  limits of the `;` rule, each pinned as what it does.
- `value`: every form of section 4 read and written back to the same text; the REAL
  forms; a TEXT over lines; a row with the wrong text.
- `must_fail`: a wrong value in a row; a row missing; a row not expected; a row
  there twice and expected once, and the reverse; `1` for `1.0` and `''` for `NULL`;
  rows in another order under `ordered`; a wrong count; a wrong column name; a query
  with no expectation; a statement expected to succeed that fails; `@error` on a
  statement that succeeds; the wrong variant; a wrong detail; a caret line one
  character to the left, one to the right, one too short; `@span none` on an error
  with a span; a setup that fails; a `@bless` left in.
- `must_pass`: the same cases written right, so that each failure above is the
  expectation's and not the script's.
- `carets`: spans drawn and read back, at the start and end of a line, over two
  lines, under letters outside ASCII, and the empty span at the end.
- `bless`: a file with `@bless` steps and failing expectations rewritten to one that
  passes, byte for byte against an expected text, for both line endings; rows written
  sorted; a second blessing changes nothing.
- `isolation`: a table made by one test is not there in the next; a setup applied
  twice by two tests.
- `named` (step 5): a commit expected rejected that goes through, and the reverse,
  and a rejection of another kind, table, index, row or reason, each with its
  `must_pass` twin. A named transaction left open is an error of the format, so it is
  in `format`.

Deliberate breaks, each made, seen to fail a test, and put back (touching the file
after): rows compared as sets, so that a duplicate is lost; values compared by their
text with the type dropped; a span not checked; the first failure of a file ending
the run as a pass; a filter that matches no test of any file reported as a pass;
the script's `;` left on the statement; a setup's failure ignored.

## 13. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo
fmt`. No step makes a commit.

1. **The probe.** A throwaway test, not kept: one cluster, then a hundred times a new
   `tables` partition, a `Db`, a transaction that creates a table and inserts ten
   rows, a commit, and a read in a new transaction. The report gives the time to make
   the cluster and the time a test.
   - Done when: the numbers are in the report, and you have chosen between a
     partition a test and assumption 3's other choice.
2. **The format.** `format.rs` and `value.rs`, with `format` and `value`, and the
   test that every file of `sqltests/` parses. Nothing runs.
3. **The runner, and the first files.** `run.rs` and `report.rs`: setups, the unnamed
   transaction with `@commit` and `@rollback`, statements, `@parse`, `@rows`,
   `@count`, `@columns` with names, `@error` with carets and `@span`, `@skip`, the
   filter, the folders' functions and their check.
   - Tests: `must_fail`, `must_pass`, `carets`, `isolation`; the breaks that apply.
   - Files: `grammar/`, `schema/`, `system/`, `refused/`.
   - Done when: the checks pass, and the report gives the time `cargo test -p db
     sqltest` takes.
4. **`@insert`, `@params` and blessing.** `bless.rs`.
   - Tests: `bless`, and the two directives in `must_fail` and `must_pass`. No SQL
     reads a table of the partition until the expressions plan's step 2, so what
     `@insert` stored is read by these tests through `Tx::rows`, and the comparison
     of rows is tested on rows given to it directly, a REAL, a BLOB and a NaN among
     them. Through SQL, `@rows` is proven on what the system tables hold: TEXT,
     INTEGER, BOOLEAN and NULL.
   - Done when: the checks pass, and a file written with `@bless` alone has been
     blessed, read and kept.
5. **Named transactions.** `@begin`, `@in`, `@commit ... rejected`, `@rollback`, and
   the ids reserved.
   - Files: `transactions/`.
   - Done when: every row of `docs/client/sql.md` section 8's table is a test of the
     suite, beside the Rust tests of the same rows.
6. **The page and the tidy-up.** Section 11, and `docs/sql-expressions-plan.md`
   brought up to date: its status, and its section 15 against the format and the
   folders as they were built.

Steps 1 to 4 are enough for the expressions plan to add its files. Step 5 can wait
or be left out.

## 14. Later

- **`@plan`**: the `Debug` form of a statement's plan as an expectation, blessed, for
  the section that picks an index.
- **Rows through SQL**: once there is `INSERT`, setups written in it, and `@insert`
  kept for what SQL cannot write.
- **`UPDATE` and `DELETE` in two transactions**: the rows of `docs/client/tables.md`,
  section 8.
- **A way to make many rows** in a setup (a repeat), if a test needs a table past
  what is pleasant to write.
- **The same files on a real system**, `Magoi::local` or a cluster, from a binary: on
  the second machine, say. The runner would need to be outside `cfg(test)`.
- **Moving cases out of `src/sql/tests/`** that are a statement and its result.
- **A statement the `;` rule cannot write**, as a block of its own.

## 15. What I checked

**Read:** `src/sql/tests/support.rs` and `concurrent.rs` whole, and the tests named
in `pipeline.rs` and `system.rs`; in `src/test_support.rs`, `TempDir`, `SimCluster`
and `SimCluster::new`, `client_cluster`, `client_partition`, `setup_tables` and
`SimConnector`; `Rejection`, `Rejection::of` and `worth_another_attempt` in
`tables/merge.rs`; `magoi::Error` in `magoi/error.rs`; `docs/client/tables.md`,
sections 7 and 8; `docs/client/sql.md`, sections 3, 6 and 7; `docs/sqlparse.md` on
comments; in `sqlparse`, where a span runs to the end of the input (`lexer.rs`) and
`parse_statement`'s end; `Cargo.toml`; and what the expressions plan's work read.

**Turso's format** I know from its documents, not its source, and through summaries
of them: `dsl-spec.md`, `cli-usage.md`, `snapshot-testing.md` and `parallelism.md` of
`testing/sqltest/docs`, the `Makefile` of `sqlite/conformance`, and five test files.
What this plan takes from it: named setups, a fresh database a test, a check that
reads the files without running them, a skip with a reason, rows in any order as a
form, and a snapshot's place for plans, later. What it leaves: a choice of database,
backends, regular expressions, the macro and matrix forms. What it adds: values with
their types, spans, several steps a test, blessing, and named transactions, for
which their documents show no form.

**Run:** nothing. Nothing was compiled.

**Not checked:**

- What a cluster, a partition and a commit cost on the simulated network in real
  time. Step 1 measures it, and section 7's isolation rests on it.
- That many partitions on one simulated cluster behave as one does. The tests I read
  make one or two.
- That `Db::reserve_ids` before the first `@begin` leaves no lease commit in a script
  of the size the suite will hold; and how many ids to reserve.
- That a merge on the simulated cluster gives the same rejection on every run. The
  network is seeded and `concurrent.rs` asserts exact rejections, which is the ground
  for it.
- Whether any error of the parser or the layer has an empty span elsewhere than at
  the end of the input.
- That Rust's shortest text of an `f64` (`{:?}`) always has a point or an exponent.
- How a test function finds `sqltests/` (the manifest's directory, by
  `CARGO_MANIFEST_DIR`) when `cargo test` is run from another directory.
- The `Debug` forms of `tables::Error`'s variants, which `@error Db` writes.

The Implementation notes say which of these the build checked.

## Assumptions

You confirmed all seventeen as written on 23 November 2026. Each is what the plan
above builds, with the other choice that was put to you. None is open; step 1's
probe kept assumption 3 as written.

1. **The runner is a test-only module of `db`, on the simulated cluster.** *Other
   choice:* a binary on `Magoi::local`, which runs outside `cargo test` and on a real
   system, and is not decided by a seed.
2. **The files are in `sqltests/`, a folder an area, and each folder is one test
   function, listed by hand and checked.** *Other choices:* one test function for
   everything; or a test target with its own `main`, which could name each file as a
   test but cannot reach the simulated cluster.
3. **A fresh partition for each test, on one cluster a file.** *Other choice,* if
   step 1 finds it slow: a database a file, its tests run in order on what the ones
   before left, as SQLite's own logic tests do.
4. **The format of section 3**: blocks, directives that begin with `@`, a statement
   ended by a line's last `;`, which is the script's. *Other choice:* Turso's, one
   block of SQL and one of expected rows for each test, which needs a test for every
   statement checked.
5. **Values are written as literals with their types, and rows match in any order
   unless `ordered`.** *Other choice:* rows in order by default, which every query
   without an `ORDER BY` would then depend on.
6. **An error is its variant, an optional detail and an optional span in carets.**
   *Other choice:* the detail and the span required, so that no test is loose.
7. **A statement with no expectation must succeed and return no columns.** *Other
   choice:* it must only succeed.
8. **A test's statements are one transaction, committed at its end**, with `@commit`
   and `@rollback` to end it sooner. *Other choice:* a transaction for each
   statement, committed, as a command line tool would.
9. **`@insert` loads rows through the Rust API.** Before this plan I told you I would
   rather wait for `INSERT ... VALUES` than give the runner a way to load rows it
   would throw away. I changed my mind on writing it down: the reader of rows is
   needed for expected rows anyway, so the directive is a few lines, it is kept
   afterwards for values SQL cannot write, and it lets the suite serve the
   expressions plan from its second step. *Other choice:* no directive, and no test
   of an expression over a table until SQL has `INSERT`.
10. **Commits at the same time are in the suite**, as named transactions in one
    thread, built last. *Other choice:* leave them to the Rust tests, and stop at
    step 4.
11. **The runner reserves ids for every table before a test's first `@begin`.**
    *Other choice:* a directive, `@reserve <table> <n>`, written where the script
    wants it.
12. **Blessing**, by an environment variable, of `@bless` steps and of expectations
    that failed. *Other choice:* `@bless` steps alone, so that an expectation once
    written is changed only by hand.
13. **The grammar is tested by what parses and by a parse error's message and span;
    the tree's shape stays in the parser's tests.** *Other choice:* an expectation
    holding the tree, in the form `sqlparse/tests/parse.rs` renders.
14. **No Rust test is moved or removed.** *Other choice:* move the cases of
    `src/sql/tests/` that are a statement and its result into the suite in step 3.
15. **The suite's steps 1 to 4 are built before the expressions plan's step 2
    (likely, you said)**, and
    each step of that plan then adds the files section 9 lists. *Other choice:* the
    expressions plan first, and its files written afterwards in one piece.
16. **No expectation on a plan yet.** *Other choice:* `@plan` now, on the plans there
    are.
17. **A run is narrowed and blessed by environment variables.** *Other choice:* a
    binary with arguments, which goes with assumption 1's other choice.

## Implementation notes

### Step 1: the probe (23 November 2026)

A throwaway test in `src/sql/tests/`, removed afterwards: one cluster
(`client_cluster`, three block servers and three partition servers), then a hundred
times a new `tables` partition, a `Db`, a transaction that creates a table and inserts
ten rows, a commit, and a read of the rows in a new transaction. A debug build on the
development PC, three runs:

| | Time |
| --- | --- |
| Making the cluster | 3.6 to 5.8 ms |
| Dropping it (its services stopped, its directory removed) | 150 to 180 ms |
| A partition and its `Db` | 10 to 14 ms |
| A test, tests 1 to 10 on the cluster | 40 to 55 ms |
| A test, tests 91 to 100 | 99 to 116 ms |
| A test, the mean of 100 | 67 to 95 ms |
| A test on one partition (a table each), the mean of 100 | 53 to 73 ms, flat |

The cost of a test grows with the number of partitions on the cluster, not with the
cluster's age: on one partition it stays flat. In files of a few dozen tests, a
partition a test costs about 55 to 65 ms a test against about 50 on one partition. You
chose a partition a test (assumption 3 as written; your answer said "a partition a
step", read as a test).

The simulated cluster's services write real files, under the system's temporary
directory, with every sync turned off; a file's cluster removes them when it drops.

### Step 2: the format (23 November 2026)

Built: `src/sqltest.rs` (the module's documentation; `folders!`, which makes both the
list of folders and a test function a folder from one line each; `check_files`, and
the two checks, `every_file_parses` and `every_folder_is_listed`);
`src/sqltest/format.rs` (`Script`, `Setup`, `Test`, `Step`, `Statement` with its
`Place` for a blessing, `Insert`, `Expect`, `Rows`, `Columns`, `ErrorExpect`,
`Variant`, `Detail`, `SpanExpect`, `FormatError`, `split_lines`, `parse`);
`src/sqltest/value.rs` (a `Cursor` over lines, values and rows read and written,
`same`, `same_row`, `sorted`, `compare_rows` and `Mismatch`). `lib.rs` gains
`#[cfg(test)] mod sqltest;`.

Tests: `sqltest::tests::format` (every form of section 3 read into data, either line
ending, a statement over lines, the statement's own `;`, the two limits of the `;`
rule, caret lines inside a statement, a parameter at the start of a line, a TEXT over
lines holding a `#` and a `}`, and 43 errors of the format, each with its line) and
`sqltest::tests::value` (every form read and written back, other spellings, the REALs,
a TEXT over lines, rows, the wrong text, values compared with their types, and rows in
any order and in order, compared on rows given directly: REALs, BLOBs, NaNs of either
sign, a row there twice and expected once, and the reverse).

Choices the plan left open, each pinned by a test:

- **An expectation follows its statement directly**, each of its lines directly after
  the one before (comments and blank lines are allowed only inside `@rows`), so that a
  blessing rewrites a statement and its expectation as one run of lines and touches
  nothing else. A blank line between them leaves the statement with no expectation and
  makes the expectation "an expectation with no statement directly above it".
- **`@rows {}`** on one line for no rows, with `ordered` too, and `@insert t {}`.
- **Details**: `Parse`, `Unsupported` and `Invalid` take a message in double quotes,
  `""` for a quote; `Name` its kind, then the name in double quotes, or the kind alone,
  which is then all that is checked; `Db` the rest of the line as it is, since the
  `Debug` forms hold quotes.
- **The words of values** (`NULL`, `TRUE`, `FALSE`, `NaN`, `inf`) are read without
  regard to ASCII case; a number is read as the dialect writes one, so `.5`, `5.` and
  `1.e3` are refused.
- **A caret line must be exactly the drawing of a span**: it is read to a span and
  drawn back, and any other drawing is refused (a gap, two runs on a line, a line of the
  span without carets, a first line whose carets stop before its end). A span over
  several lines is drawn from the first column of each later line, its indentation
  included. A second caret line under one line is refused.
- **What later steps run is read now**: named transactions (`@begin`, `@in`,
  `@commit <name> [rejected ...]`, `@rollback <name>`) and the types of `@columns`. The
  runner fails a test that uses them as "not built", and never skips it. (Both are run
  now: the types since the expressions plan's step 3, named transactions since step 5,
  which also read the detail after `rejected` into parts.)
- **A setup** takes statements, with `@params`, and `@insert`s: no expectation, and no
  `@parse`, `@in`, `@begin`, `@commit` or `@rollback`.

Checked here, of section 15's list: Rust's `{:?}` of a finite `f64` always has a point
or an exponent, and reads back as the same bits, over 20,000 random bit patterns, every
power of ten from 1e-320 to 1e308, and the edges
(`reals_write_with_a_point_or_an_exponent`); and a test function finds `sqltests/` by
`env!("CARGO_MANIFEST_DIR")`, wherever `cargo test` runs.

### Step 3: the runner, and the first files (23 November 2026)

Built: `src/sqltest/run.rs` (`Options`; `Env`, a cluster a file made at the first test
that needs a partition, and a partition a test, `t1`, `t2` and on, made at its first
step that needs one; `run_script` and `FileRun`; the unnamed transaction with
`@commit` and `@rollback`; `check`); `src/sqltest/report.rs` (`Failure`, `Problem`,
`ErrorPart` and their report; `draw_carets` and `read_carets`; an outcome as the
expectation that would pass, `expect_of`, `error_expect`, `db_detail`; `write_expect`
and `render`); `run_folder` and the four folders' functions in `src/sqltest.rs`.

Files: `grammar/` (6 files, 49 tests, `@parse` alone: queries, literals, names,
`CREATE TABLE`, the other schema statements, the data statements and the ends of a
transaction), `refused/` (3 files, 8 tests), `schema/` (4 files, 27 tests) and
`system/` (2 files, 8 tests): 92 tests in all.

Tests: `sqltest::tests::must_fail` (36 tests in four scripts, every one of which must
fail, each failure asserted), `must_pass` (the same cases written right, 24 tests, one
of them skipped, with `@commit` and `@rollback` where no transaction is open and a
query in a setup; a file of `@parse` steps that makes no cluster; the filter), `carets`,
and `isolation` (a table made by one test is not there in the next, a setup applied by
two tests, a partition a test, and the check of the files on a directory of its own,
with a file that does not read and a filter that selects no test).

`cargo test -p db sqltest`, once built: 0.7 to 0.9 s for its 44 test functions, the four
folders running beside the runner's own tests. Much less than the probe's numbers
promised: most of the suite's statements are schema statements and reads of the system
tables in one transaction, and only `schema/indexes.sqltest` and the runner's own tests
insert rows. The whole workspace's `cargo test` took 47 s.

Choices the plan left open, each pinned by a test:

- **`@rows` or `@count` on a statement that returns no columns fails**
  (`Problem::NoColumns`): found by the blessing test, where `@rows {}` on a
  `CREATE TABLE` passed. A query with no expectation fails too (`Unchecked`).
- **`@commit` and `@rollback` with no transaction open** do nothing.
- **A setup's statement must only succeed**: a query's rows there are not checked. A
  setup's failure fails the test, named with the setup and the step's line.
- **Not tested**: the commit at the end of a test failing. No script can make it fail
  before named transactions (step 5). (Step 5 tests it: `named`'s
  `the-commit-at-the-end-rejected`.)
- **The report** names a failure `sqltests/<folder>/<file>.sqltest:<line>: in test
  <name>:`, then gives the step, and then what was expected and what came, each
  written as a script writes it (rows, or the statement with the error's carets under
  it). A folder's function prints its counts, and each skipped test with its reason, to
  stderr (`--nocapture` shows them). Read on two failures made in the suite's files, a
  wrong row and a caret line one to the right: each named its file and line, its
  statement, and what was expected against what came, the carets aligned.

Deliberate breaks, each made, seen to fail tests, put back, and the file touched:

| Break | Tests that failed |
| --- | --- |
| Rows compared as sets: duplicates removed before matching | `value::rows_in_any_order`, `must_fail::rows_and_values` |
| Values compared by their text with the type dropped (a TEXT by its contents) | `value::values_are_compared_with_their_types`, `must_fail::rows_and_values` |
| A span not checked | `must_fail::errors` |
| The first failure of a file ending its run as a pass | four of `must_fail`, and `must_pass::a_filter_selects_tests` |
| A filter that selects no test of any file passing the check | `isolation::the_check_of_the_files` |
| The script's `;` left on the statement | eleven: seven of `format`, two of `must_fail`, one of `must_pass`, and the folder `grammar` |
| A setup's failure ignored | `must_fail::setups_blessings_and_what_is_not_built` |

### Step 4: `@insert`, `@params` and blessing (23 November 2026)

Built: `@insert` (the table by its stored name, `Tx::table`, then `Tx::insert` for each
row, in the transaction a statement would run in; a missing table, or a row `tables`
refuses, fails the step with the row and the `Debug` form of the error); `@params`
(`Params::positional`, then `named` for each name); `src/sqltest/bless.rs` (`apply`)
and its use in `run_folder`. In a run that blesses, a statement whose expectation
failed is blessed and passes, and its test goes on, so one run blesses every step of a
file.

Tests: `sqltest::tests::bless` (a file of `@bless` steps and failing expectations
rewritten byte for byte against an expected text, for both line endings; rows written
sorted, and in the order given under `ordered`; an expectation no longer needed
removed; blessed a second time, nothing changes; the blessed file passes; a `Db` error;
a span carets cannot draw, written `@span`; a setup's failure, an `@insert`'s and a
form not built still failing a run that blesses, with nothing blessed; a TEXT over
lines); `@insert` and `@params` in `must_fail` (a value of the wrong type, too many
values, a NULL for a NOT NULL column, a table that is not there, a wrong detail of
`Parameters`) and in `must_pass`, where what `@insert` stored, in a setup and in a test
(a REAL, a BLOB, a NaN with its sign, a NULL, a TEXT over lines, and rows after a
commit, which lease their ids), is read back through `Tx::rows`.

The files written with `@bless` alone: `system/schemas.sqltest`, whose every
expectation was `@bless`, and every error and nearly every set of rows of the files of
step 3, which were written as statements and `@bless` once the blessing worked, then
blessed and read line by line. The reading changed two tests: an invented name meant to
pass 255 bytes did not (now 266), and `DROP TABLE Café` had no read after it to show
which table it dropped (added). `schema/indexes.sqltest` is the one file of the suite
that uses `@insert`, for a unique index the rows break and a build in a transaction
that wrote rows.

Choices the plan left open, each pinned by a test:

- **What a blessing writes** in place of an expectation: an error in full (the detail;
  carets if they can draw the span, else `@span <start>..<end>`; `@span none` for an
  `Unsupported` with none; nothing for `Parameters` and `Db`, which never have a span);
  for a result, `@columns` and then `@rows`, sorted by their text, but `@rows ordered`
  keeps the order given and a `@count` stays a count; for a statement that succeeds
  with no columns, nothing, the old expectation removed.
- **Line endings**: the statement's own lines keep their bytes and their endings, a new
  line takes the file's first ending, and a TEXT value's line feeds are written in that
  ending too (read back, each is a line feed again).
- **Not blessed**: a setup's failure, an `@insert`'s, a commit's, and a form not built.

`cargo test`, `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check` were
run once the four steps were built, not at the end of each; the files are CRLF.

### Step 6: the page and the tidy-up (23 November 2026)

Built before step 5, which you left for later (23 November 2026). Section 11, as it
stands with step 5 waiting:

- `docs/sqltest.md`, new: the format for whoever writes a test file (running it and the
  two variables, a file, statements and the `;` rule, expectations, values, errors and
  carets, transactions and `@insert`, blessing and its rule, the report, the folders and
  what a test costs). Its example file was run as written; its report is one the
  runner gave. Named transactions are on it as read and not run (until step 5, which
  gave them section 7).
- `.claude/rules/sqltest.md`, new, with `src/sqltest.rs`, `src/sqltest/**`,
  `sqltests/**`, this plan and the page as its paths: the source file by file, adding a
  variant of `sql::Error`, the types of `@columns` and a folder, and the rules.
- `CLAUDE.md`: the command; a line in "Test layout"; the Architecture index; and this
  plan's paragraph. **The plan stays under "Plans not built yet"**, where section 11
  said "among the built ones", since step 5 waits; the paragraph says what is built
  and what is not, and the expressions plan's paragraph names the suite as built but
  for its step 5. (Step 5 moved the plan among the built ones.)
- `.claude/rules/sql.md`: "Adding a statement" gains its files in `sqltests/` (what it
  parses in `grammar/`, what it does in a folder of its kind, what it refuses in
  `refused/`, the files whose refusal it lifts rewritten), and "Adding a system table"
  its rows in `sqltests/system/`.
- `docs/sql-expressions-plan.md`: its status, section 15 (a few dozen tests a file; the
  suite's files and the runner's tests each step rewrites, by name: with step 2 the
  refusals of `refused/query.sqltest` and `schema/names.sqltest` that it lifts, with
  step 4 every `@error Parameters`; the three variants the runner learns, and the
  types of `@columns`), section 16 (the page and the rules file), section 17's opening
  and section 18's last item. Checked against the suite as built: every
  `@error Parameters` of `sqltests/` and `src/sqltest/tests/` is in the list.
- `docs/remaining_work.md`: step 5 under "Planned, not started" (removed with step 5),
  and section 14's list under the ideas for later.

`cargo test`, `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check` pass;
no code changed in this step. The new and changed files are CRLF.

### The review (23 November 2026)

A review of steps 1 to 4 and 6 by a second reader found no way for a wrong row, value,
error detail or span to pass a well-formed test, and eleven findings, each judged on
its merits:

- **A statement whose `;` is missing ran on** through the `}` of its block into the
  next test, and could take that test's expectation, leaving the suite green with a
  test lost. Fixed: a `}` alone inside a statement is refused.
- **A blessed error whose name or message holds a line feed wrote a file that did not
  read.** Fixed twice over: a detail stands on one line, so `write_detail` leaves such
  a message out (a `Name` keeps its kind), and `bless::bless` now reads the blessed
  text back and compares every statement and its expectation, as a script writes it,
  with what was meant, writing nothing on a difference ("not blessed"). The second
  also catches a TEXT value holding a carriage return, which no SQL can give yet.
- **A caret line indented with a tab was statement text**, so it began a statement
  that swallowed the expectation. Fixed: a line that begins with `^` and is not a
  caret line is refused, wherever it stands.
- **A blessing drops comments and blank lines between the rows** of an expectation it
  replaces. Left so, and said on the page: the expectation is replaced whole.
- **`@span none` on a `Parameters` or `Db` error could never pass**, and carets on one
  were read. Fixed: the two never have a span, so `@span none` passes on them, and
  carets or `@span <start>..<end>` are refused. `report::span_of` is an
  `Option<Span>`.
- **A `@bless` in a skipped test never failed.** Fixed: the format refuses it.
- **A test's name claimed more than it showed**: `refused/statements.sqltest`'s
  `a-refused-statement-changes-nothing` is now `...-leaves-the-transaction-usable`.
  `refused/query.sqltest` claimed the order of its refusals without a statement of two
  refused parts: `the-first-part-written-is-refused` pins it. The carets of a second
  table and of a join sit under the table's name alone, without its qualifier; that is
  the layer's span (`table_span`), left as it is.
- **Gaps against `docs/client/sql.md`**, filled: a key's `CONSTRAINT` name taken by
  an index of the database and by another key of the statement; `CONSTRAINT` before
  `NOT NULL` and `COLLATE`; a key column's `COLLATE binary` on an INTEGER column and on
  a TEXT one; a table's and a column's name over 255 bytes (`Db`, `BadDefinition`);
  the form of an index's slots on each type's first column; `CREATE INDEX IF NOT
  EXISTS` with a refused part; a qualifier on `DROP INDEX`; a span carets cannot draw,
  written `@span`, in a real file. Not filled: too many columns (a statement of 4,025
  columns); `@rows ordered` and `@skip` in a file (no order of rows is promised, and
  no test needs skipping).
- **The expressions plan's list of tests to rewrite** lacked `bless`'s file and
  `must_fail`'s `types-in-columns`: added, with the new test of the order of
  refusals. Its claim that `must_pass`'s `SELECT * FROM t WHERE a = ?` changes was not
  taken: that step is `@parse`, which no plan changes.
- **Small cases**: `@commit rejected` (a transaction named `rejected`) and a bare name
  of `@columns` or `@insert` starting with a digit are refused; `check_files` names
  the file it could not read; `every_folder_is_listed` (`check_layout`) fails on a
  file outside a folder, a folder in a folder, and anything that is not a `.sqltest`
  file; the report shows the `@params`, `@parse` and `@in` lines of a statement. Not
  taken: refusing `1e-400`, which the dialect reads as 0.0 (`docs/sqlparse.md`), as
  the runner does. `ResultSet::rows_changed` gets an expectation when SQL writes rows.
- **Choices on the page and not in these notes**: `@parse` takes no `@params`, and
  expects nothing, `@error Parse` or `@bless`; `SQLTEST_BLESS` blesses only when it is
  `1`; an empty `SQLTEST` selects every test.

Tests added for each fix (`format`, `must_pass`, `must_fail`, `bless`, `isolation`):
48 test functions, and 98 tests in the files. `cargo test`, `cargo clippy --all-targets
-- -D warnings` and `cargo fmt --check` pass.

### Step 5: named transactions (23 November 2026)

Built after step 6 and the review. `@begin <name>`, `@in <name>` before a statement or an
`@insert`, `@commit <name>`, `@commit <name> rejected [<detail>]` and `@rollback <name>`
(`run.rs`: `begin_named`, `tx_in`, `commit_named`, `finish`); the ids reserved
(`reserve_ids`); the rejection's detail read into data (`format.rs`: `Rejected`,
`TableRef`, `read_rejected`), written back (`report::write_rejected`) and matched part by
part (`rejection_matches`); `Problem::NotRejected` and `Problem::Rejection`, and
`Problem::NotBuilt` gone, with nothing left that is not built. The page's section 7 gives
the form, with the table of details.

Files: `sqltests/transactions/` (3 files, 21 tests): `one-client.sqltest` (the unnamed
transaction: a statement sees the statements and rows before it, a failed statement of
each variant of `sql::Error` leaves it usable and changes nothing, a rollback, a commit read back, what a commit made changed in
the next), `two-clients.sqltest` (every row of `docs/client/sql.md` section 8's table,
each B run again where the table says so, beside `src/sql/tests/concurrent.rs`; each
transaction seeing its own work and not the other's; a rollback and a name begun again)
and `rows.sqltest` (the rows of `docs/client/tables.md` section 8's table that insert,
create or drop: inserts into one table and into two, one unique key and one primary key
inserted twice, two tables created, a table created beside rows, and rows of a table
dropped). Every expectation of a statement was blessed and read; every rejection was
written with what was known and then in full from the report. 180 tests in the files.

Tests: `sqltest::tests::named` (eleven commits and steps that fail, each failure
asserted: not rejected, rejected where it should succeed, another kind, table, index,
row and reason, a statement in `b` and one in the unnamed transaction that see what `a`
did, the commit at the end of a test rejected (step 3's "not tested"), an `@insert` in a
named transaction; the same written right, and an unnamed transaction's change of schema
merged beside the lease commits made after its base, twelve; each form of the detail read and
written back to its text; the ids reserved; a statement in a named transaction blessed,
its `@in` kept); `format` gains the new refusals (seventeen); `bless`'s form not built is
now a commit not rejected, which is not blessed.

Choices the plan left open, each pinned by a test:

- **Errors of the file, where section 6 as first written had failures of a run**
  (`check_named`): a `@begin` of a name already open, an `@in`, `@commit` or
  `@rollback` of a name not open, and a name still open at the end of its test, which
  section 12 as first written put in `must_fail`. A test's steps run in order, so each is known as the file is read, and
  the check of the files finds them with no cluster. Skipped tests are checked too.
- **`@in` on a `@parse` statement** is refused: it does not run.
- **The detail is read, not compared as text**: each part may be left out from the
  right, and what is written must be the same, so `serialization t` is any
  serialization failure of `t`, a row or the table itself. A report writes the
  rejection in full: `row 0` for the table itself (`serialization u row 0`), and the
  catalog without its row, which is always 0. A detail whose first word is in lower
  case and is neither `serialization` nor `constraint` is refused, so that a misspelt
  one is not taken for the `Debug` form of another rejection, which is compared
  exactly.
- **A table's name** is looked for in the transaction's base, where section 6 as
  first written said the head: `DROP TABLE u` in A beside an `@insert u` in B leaves no `u` on the head, and
  B's rejection is `serialization u row 0`. A table with no name there is written
  `#<id>`, and one named `catalog` is written `"catalog"`.
- **The ids reserved**: `tables::LEASE_IDS` (256) for every table on the head, read
  from a view of the head, at the test's first `@begin` and never again, since a lease
  at a later `@begin` would move the head between two transactions already begun. A
  table made after the first `@begin` has none, and its first insert leases them in a
  commit of its own; pinned as what it does. An unnamed transaction open at the first
  `@begin` has the lease commits after its base, and is merged beside them.
- **Every commit's failure is written as `@commit` writes a rejection**, the unnamed
  transaction's too: `the commit failed: rejected serialization catalog`.
- **A commit is not blessed**, as section 8 said: its ids come from the run, and a
  report gives the form to copy.

Checked here, of section 15's list:

- **The reservation leaves no lease commit** between a test's first `@begin` and the
  commits: each named commit's base and head are kept (`FileRun::commits`), and the first
  of two commits lands on its base plus one, the second on that plus one. A table
  committed by the unnamed transaction before the first `@begin` is reserved; one made
  after it costs a lease commit (base plus two).
- **A merge on the simulated cluster gives the same rejection on every run**: the
  rejections in full, row and index ids included, were the same on every run of the
  folder and of the runner's tests while this was built, a dozen runs.
- `cargo test -p db sqltest`: 1.8 s for its 61 test functions (62 after the review
  below); the folder `transactions` 1.2 s alone. The workspace's `cargo test`: `db`'s 781 tests in 36 s.

Deliberate breaks, each made, seen to fail, put back, and the file touched:

| Break | Tests that failed |
| --- | --- |
| `@in` ignored: every step in the unnamed transaction | `named::commits_and_steps_that_fail`, `named::commits_and_steps_written_right`, `named::ids_are_reserved_before_the_first_begin`, the folder `transactions` |
| A rejection's detail not compared | `named::commits_and_steps_that_fail` |
| A commit expected rejected that goes through passing | `named::commits_and_steps_that_fail`, `bless::what_a_blessing_does_not_write` |
| No ids reserved | `named::ids_are_reserved_before_the_first_begin` alone: the suite's merges merge either way, so only where a commit landed shows it |
| A name left open at the end not refused | `format::errors_of_the_format` |

In passing: the report of `@rows` on a statement that returns no columns had a run of
spaces inside its message, from a broken line; mended.

`cargo test`, `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check` pass;
the new and changed files are CRLF.

**After a review** of step 5 by a second reader, which found no way for a wrong
expectation to pass, no valid script refused and no panic a script can reach, and four
findings:

- **`Other`'s exact match was never run**: making it match anything failed no test, and
  no script on a `tables` partition makes such a rejection. Fixed:
  `named::rejections_are_matched_part_by_part` calls `rejection_matches` on rejections
  given directly, every part of each form, and `Other` against itself, another reason
  and a serialization failure. The page says a script does not normally meet one.
- **`table_ref` looked on the head after the base**, for "a table another commit
  created", which a rejection never names: it names a table the transaction wrote, in
  its base unless the transaction made it. And table ids come from a sequence in each
  tree, so a table another commit made can hold the id of one this transaction made:
  the head could have given the wrong name. Fixed: the base alone, else `#<id>`.
- **"A failed statement of each kind"** covered four variants of `sql::Error`. Fixed:
  `a-failed-statement-leaves-the-transaction-usable` now has one statement of each of
  the eight, blessed and read, then reads that the failed ones changed nothing, and its
  unused setup is gone.
- **A failed commit's step is written as `write_rejected` writes it**, not as the
  script did (`serialization catalog row 0` is reported without its row). Left so: the
  two mean the same.

`cargo test`, `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check` pass.
