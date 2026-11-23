# SQL test files (`sqltests/`)

The SQL test suite is a set of script files, each holding named tests: SQL statements,
each followed by what it must give, rows or an error. A runner inside `db`'s tests
reads them and runs them through `db::sql` on the simulated cluster, as part of
`cargo test`, so a run is the same every time. This page is for whoever writes a test
file. `docs/sql-test-suite-plan.md` is the design, and its Implementation notes say
where the build departs from it; `src/sqltest.rs` and `src/sqltest/` are the runner.

The suite tests the grammar (what parses, and the error and its place when it does
not) and the actions (what a statement does, returns or refuses). It does not replace
the Rust tests in `src/sql/tests/` and `sqlparse/tests/`: the shape of a parsed tree,
random expressions, the stack, a plan's `Debug` form, faults and speed stay there.

## 1. Running it

```powershell
cargo test -p db sqltest
```

Each folder of `sqltests/` is one test function (`sqltest::grammar`,
`sqltest::schema`, and so on), so the folders run in parallel and a failure names its
folder. Two more functions check every file without running it: that each parses,
and that every folder on disk is listed in the runner.

| Variable | What it does |
| --- | --- |
| `SQLTEST=<text>` | Runs only the tests whose `<folder>/<file>::<test>` holds the text: `SQLTEST=schema/indexes`, `SQLTEST=::drop-index`. A folder with no such test passes having run none; the check of the files fails if the text selects no test of any file. |
| `SQLTEST_BLESS=1` | Writes what a step gave in place of its `@bless` or of an expectation that failed (section 8). |

A folder's function prints its counts and each skipped test with its reason, and a
run that blesses prints the files it wrote; Rust's test harness shows them with
`-- --nocapture`.

**A new folder** is a line in the `folders!` list in `src/sqltest.rs`.
`sqltest::every_folder_is_listed` fails on anything the runner would never read: a
folder of `sqltests/` that is not listed, a file outside a folder, and anything in a
folder that is not a `.sqltest` file.

## 2. A file

`sqltests/<folder>/<name>.sqltest`: UTF-8 text, with either line ending.

```text
# Indexes on a table with rows.

setup t {
    CREATE TABLE t (a INTEGER PRIMARY KEY, b TEXT COLLATE nocase);
    @insert t {
        1, 'x'
        2, 'X'
    }
}

@setup t
test a-unique-index-the-rows-break {
    CREATE UNIQUE INDEX t_b ON t (b);
    @error Db Duplicate { index: "t_b", row: 1 }
    SELECT * FROM system.indexes;
    @columns schema, name, table_name, is_unique, is_primary, is_constraint, has_prefix
    @rows {
        '', 't_pkey', 't', TRUE, TRUE, TRUE, TRUE
    }
}

test a-table-that-is-not-there {
    DROP TABLE nope;
               ^^^^
    @error Name NoTable "nope"
}
```

- **`test <name> {` ... `}`**: a test, its steps in order.
- **`setup <name> {` ... `}`**: statements and `@insert`s that a test asks for with
  `@setup <name>`. A setup has no expectations: each of its statements must succeed.
- **Before a test**, on lines of their own: `@setup <name>`, any number, applied in
  the order written; and `@skip "reason"`, which leaves the test out and counts it. A
  skipped test may not hold a `@bless`, which no run would bless.
- **A name** is letters, digits, `_` and `-`, and unique in its file, tests among
  tests and setups among setups.
- **`#` starts a comment** on a line of its own, outside a statement: between blocks,
  between steps, and between the rows of a `@rows` or an `@insert`.
- **Every test starts from an empty database**: a fresh `tables` partition, then the
  setups it names, then its steps. Nothing carries from one test to the next.

## 3. Statements

Inside a block, a line that does not begin with `@`, `^` or `#` begins a statement,
which runs to the first line whose last character, spaces aside, is `;`.

- **That `;` is the script's.** It is cut off, and the text before it is what
  `sql::prepare` is given: the lines as written, indentation included, joined by a line
  feed. So `SELECT a FROM;` is the statement `SELECT a FROM`, whose error is at the end
  of the input, and a statement's own `;` is written as a second one:
  `COMMIT;;`.
- **The rule knows no SQL.** A `;` at the end of a line ends the statement there, even
  inside a string, a quoted name or a comment; and a `--` comment after the `;` keeps
  the statement open, so the next line joins it. Write such a statement another way, or
  test it in the parser's own tests.
- **A line inside a statement can begin with anything**, `@a` (a parameter) included,
  but for two:
  - a caret line (section 6), which is never statement text. A line that begins with
    `^` must be one: nothing but spaces and `^`, no tab;
  - `}` alone, the end of the block: a statement must end before it, so that one whose
    `;` is missing is refused and does not run on into the next test.
- **Directives before a statement**, each for that statement alone:
  - `@params <value>, ..., <name> = <value>, ...`: the positional values in order, then
    the named ones, each name with its prefix (`:a`, `@a`, `$a`), on one line.
  - `@parse`: the statement is prepared and not run. It expects nothing (it must
    parse), `@error Parse` or `@bless`, and takes no `@params`.

## 4. Expectations

An expectation's lines follow the statement directly, each directly after the one
before: no blank line and no comment between them (but between the rows of a
`@rows`). A blank line leaves the statement with no expectation, and the expectation
under it with no statement, which is an error of the file.

| Expectation | The step passes when |
| --- | --- |
| None | The statement succeeds and returns no columns |
| `@rows { ... }` | It returns exactly these rows, in any order, each as many times as written |
| `@rows ordered { ... }` | The same, in this order |
| `@count <n>` | It returns this many rows |
| `@columns <name> [<type>], ...` | With `@rows` or `@count`: the result's columns have these names, in order, and these types if given |
| `@error <Variant> [<detail>]` | It fails with this error (section 5) |
| `@bless` | Never, until a run that blesses writes one of the above in its place (section 8) |

- **A query needs `@rows` or `@count`**: one with neither fails, and so does `@rows`
  or `@count` on a statement that returns no columns.
- **A row** is a line of values separated by commas, a value for each column. A TEXT
  value can run over lines, the line feed part of it. `@rows {}` is no rows.
- **A column's name** in `@columns` is written bare if it is ASCII letters, digits and
  `_` and does not start with a digit, else in double quotes, `""` for a quote:
  `"a + 1"`.
- **Types in `@columns`** (`@columns id INTEGER, name TEXT`, `NULL` for a column with
  no type, such as `SELECT NULL`) are given for all the columns or for none. Given,
  they are compared with `ResultSet::types`; left out, only the names are.

## 5. Values

A value is written as the dialect writes a literal, with four forms for REALs SQL
cannot write:

| Type | Written |
| --- | --- |
| NULL | `NULL` |
| INTEGER | `1`, `-1`, `-9223372036854775808` |
| REAL | `1.0`, `-0.0`, `1.5e-3`, `1e300`: a point or an exponent, always; and `NaN`, `-NaN`, `inf`, `-inf` |
| BOOLEAN | `TRUE`, `FALSE` |
| TEXT | `'Ann'`, `'it''s'`, `''` |
| BLOB | `x'0aff'`, `x''` |

- **Values are compared with their types**: `1` is not `1.0`, `TRUE` is not `1`, `''`
  is not `NULL`, and `'1'` is not `x'31'`. Two spellings of one value are one
  expectation: `true` and `TRUE`, `1.50` and `1.5`.
- **REALs are compared by their bits**, so `0.0` is not `-0.0`; a NaN matches a NaN of
  its sign, whatever its payload.
- **The words** (`NULL`, `TRUE`, `FALSE`, `NaN`, `inf`) are read without regard to
  ASCII case. A number is read as the dialect reads one: `.5`, `5.` and `1.e3` are not
  numbers.
- **Rows in any order** are compared as two collections in which a row counts as many
  times as it is there.

## 6. Errors

```text
    CREATE TABLE t (a INTEGER, a TEXT);
                               ^
    @error Name DuplicateColumn "a"
```

`@error <Variant> [<detail>]`: the variant of `sql::Error` by name, and its detail. The
detail is optional: written, it must be the error's exactly; left out, only the
variant is checked.

| Variant | Detail |
| --- | --- |
| `Parse` | The message in double quotes, `""` for a quote |
| `Unsupported`, `Invalid`, `Evaluation` | The `what` in double quotes |
| `Name` | The `NameError` (`NoTable`, `TableExists`, `NoIndex`, `IndexExists`, `NoColumn`, `DuplicateColumn`, `NoCollation`, `NoSchema`, `Ambiguous`), then the name as written in double quotes; or the `NameError` alone, which is then all that is checked |
| `Type` | The `what` in double quotes, then the types found, separated by commas, `NULL` for an untyped NULL: `@error Type "`=` takes two values of one type" INTEGER, TEXT` |
| `Parameter` | The `ParameterError` (`NoValue`, `Unused`), then the parameter as numbered or named, bare: `@error Parameter Unused ?2`, `@error Parameter NoValue :a`; or the kind alone |
| `Db` | The rest of the line: the `Debug` form of the `tables::Error` inside (`BuildWithRows("t")`), or of a rejection, or else the error's text |

**The span.** A line of carets directly under a line of the statement, a caret under
each character of the span: a span counts bytes, and a caret marks a character, so a
name with letters outside ASCII has fewer carets than bytes.

- A span over several lines has a caret line under each line it covers: from its
  start to the end of its first line, under all of each line between, and from the
  first column of its last line, indentation included. The caret lines above the
  statement's last line sit inside the statement; they are never its text.
- An empty span at the end of the text is one caret under the script's `;`.
- What carets cannot draw (another empty span, a span over a line of which it holds no
  character) is written `@span <start>..<end>`, in bytes of the statement's text, on a
  line after `@error`. `@span none` is an error with no span, such as a whole
  statement `Unsupported`.
- `Db` errors never have a span: they take no carets, and no `@span` but `@span
  none`. A `Parameter` error has one for `NoValue`, the parameter's, and none for
  `Unused`.
- A detail stands on one line. A message or a name that holds a line break cannot be
  written: leave the detail out (for `Name`, write the kind alone), as a blessing
  does.
- With no caret line and no `@span`, the span is not checked. Carets must be exactly
  the drawing of a span; any other drawing is an error of the file.

## 7. Transactions and rows

- **A test's statements run in one transaction**, begun at the first statement that
  needs one and committed after the last; that commit must succeed. A statement that
  fails leaves the transaction as it was, and the next step runs in it.
- **`@commit`** commits it there, and the next statement begins another from the new
  head, so a test can read back what it committed. **`@rollback`** drops it. With no
  transaction open, each does nothing.
- **Each setup is a transaction of its own**, committed before the test begins.
- **`@insert <table> { rows }`** puts each row into the table of that stored name
  (bare, or in double quotes) with `tables::Tx::insert`, in the transaction a statement
  would run in. It is how a table gets rows while SQL has no `INSERT`, and after that
  how it gets a value SQL cannot write. A row `tables` refuses, or a table that is not
  there, fails the step.
- **A query reads the rows a test's transaction sees**: those of its setups, and
  those its own `@insert`s and statements wrote before it.
- **Named transactions** (`@begin <name>`, `@in <name>`, `@commit <name> [rejected
  ...]`, `@rollback <name>`), for commits at the same time, are read and not run: a
  test that uses them fails as not built (`docs/sql-test-suite-plan.md`, section 6 and
  its step 5).

## 8. Blessing

There is no second engine to check the suite against: an expectation is right because
someone read it. `SQLTEST_BLESS=1` has the runner write it:

- **`@bless` is replaced** by what the step gave, and so is **an expectation that
  failed**: an error in full (its detail, and its carets, or its `@span`); or
  `@columns`, with the types, and `@rows`, the rows sorted by their text, so that a change in the order a
  query returns them changes no file. `@rows ordered` keeps the order given, a `@count`
  stays a count, and the expectation of a statement that now succeeds with no columns
  is removed.
- **The test goes on** after a step it blessed, so one run blesses every step of a
  file.
- **Nothing else in the file is touched**: every other line keeps its bytes and its
  ending. An expectation that is replaced goes whole, with any comment or blank line
  between its rows.
- **What it writes is checked first**: the new file must read back with every
  statement and expectation as intended. If it would not, nothing is written and the
  file is reported "not blessed".
- **Not blessed**: a setup that fails, an `@insert` that fails, a commit that fails, a
  form not built. These still fail the run.

A run without the variable never writes, and fails on a `@bless` left in a file.
**Blessing writes what happened, right or wrong**: narrow the run with `SQLTEST`, and
read every changed line of the diff before it is kept.

## 9. The report

A failing step is named by its file and line, its test and its statement (with its
`@params`, `@parse` and `@in` lines), then what was expected and what came, written as
a script writes them:

```text
sqltests/system/tables.sqltest:82: in test `names-of-the-schema-and-its-tables`:
    |     SELECT * FROM "SYSTEM".tables;
  another error, by its span; expected:
    |     SELECT * FROM "SYSTEM".tables;
    |                    ^^^^^^^^
    |     @error Name NoSchema "SYSTEM"
  got:
    |     SELECT * FROM "SYSTEM".tables;
    |                   ^^^^^^^^
    |     @error Name NoSchema "SYSTEM"
```

Rows that differ are listed as the rows expected and not given and the rows given and
not expected. After a step fails, the rest of its test is not run; the other tests of
the file are.

## 10. The folders

| Folder | What it holds |
| --- | --- |
| `grammar/` | `@parse` steps, a file a kind of statement: its forms, and the errors a writer of SQL most often meets, each with its message and span. A sample, not a copy of the parser's tests |
| `schema/` | `CREATE TABLE`, `DROP TABLE`, `CREATE INDEX`, `DROP INDEX`: what each makes, read back through the system tables; the rule of names; invented names; each refusal |
| `system/` | The four system tables, on an empty database and after schema statements |
| `refused/` | Every statement, every part of a query and every form of expression the layer does not run, and the order they are refused in |
| `select/` | The form of a query: `*`, `t.*`, columns and expressions as items, the names and types of the result's columns, an alias on the table, the rule of names over columns and qualifiers, a system table with a column list and a `WHERE` |
| `logic/` | Three-valued logic: `NOT`, `AND`, `OR`, the `IS` forms, `WHERE` keeping TRUE alone, `BETWEEN` and `IN` with NULLs in every place and the empty list |
| `compare/` | Each type's order, the REAL order (the zeros, NaNs, infinities), an INTEGER against a REAL, the collation rule, and comparisons of two types refused |
| `params/` | Parameters: the numbering, named ones, a value of each type, `NoValue`, `Unused`, a gap, the order of refusals |
| `arithmetic/` | The four operators and unary `-` on each pair of types, overflow at each end, division and its rounding, REAL results that are an infinity or a NaN, an error only where a row reaches it |
| `cast/` | Every cell of the cast table, and text that is nearly a number |

**What a test costs.** Each file has a cluster of its own and each test a partition of
its own on it; a test grows dearer as partitions gather on one cluster, so keep a file
to a few dozen tests. The simulated cluster is small and slow on purpose (leaves of 16
bytes): the suite is for answers, not for speed, and a test of ten thousand rows does
not belong in it.
