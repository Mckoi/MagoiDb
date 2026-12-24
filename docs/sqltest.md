# SQL test files (`sqltests/`)

The SQL test suite is a set of script files, each holding named tests: SQL statements,
each followed by what it must give, rows or an error. A runner inside `magoidb`'s tests
reads them and runs them through `magoidb::sql` on the simulated cluster, as part of
`cargo test`, so a run is the same every time. This page is for whoever writes a test
file. `docs/sql-test-suite-plan.md` is the design, and its Implementation notes say
where the build departs from it; `src/sqltest.rs` and `src/sqltest/` are the runner.

The suite tests the grammar (what parses, and the error and its place when it does
not) and the actions (what a statement does, returns or refuses). It does not replace
the Rust tests in `src/sql/tests/` and `sqlparse/tests/`: the shape of a parsed tree,
random expressions, the stack, a plan's `Debug` form, faults and speed stay there.

## 1. Running it

```powershell
cargo test -p magoidb sqltest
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
folder of `sqltests/` that is not listed, a file outside a folder other than `README.md`,
and anything in a folder that is not a `.sqltest` file.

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
  - `@in <name>`: the statement runs in that named transaction (section 7).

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
| `@changed <n>` | It returns no columns, and `ResultSet::rows_changed` is `n`: the rows a write inserted, updated or deleted |
| `@columns <name> [<type>], ...` | With `@rows` or `@count`: the result's columns have these names, in order, and these types if given |
| `@error <Variant> [<detail>]` | It fails with this error (section 5) |
| `@bless` | Never, until a run that blesses writes one of the above in its place (section 8) |

- **A query needs `@rows` or `@count`**: one with neither fails, and so does `@rows`
  or `@count` on a statement that returns no columns.
- **A write needs nothing**: with no expectation the rows it changed are not
  checked, so a setup or a step that fills a table with `INSERT` takes none.
  `@changed` goes with no other expectation, and fails on a statement that returns
  columns.
- **A row** is a line of values separated by commas, a value for each column. A TEXT
  value can run over lines, the line feed part of it. `@rows {}` is no rows.
- **A column's name** in `@columns` is written bare if it is ASCII letters, digits and
  `_` and does not start with a digit, else in double quotes, `""` for a quote:
  `"a + 1"`.
- **Types in `@columns`** (`@columns id INTEGER, name TEXT`, `NULL` for a column with
  no type, such as `SELECT NULL`) are given for all the columns or for none. Given,
  they are compared with `ResultSet::types`; left out, only the names are.
- **A plan is pinned** by its `EXPLAIN` (`docs/sql-explain-plan.md`): one TEXT column,
  `plan`, a row a line, under `@rows ordered`, each line a TEXT value, its indentation
  inside the quotes (`'  index t_a: a = 1'`, a quote in the line doubled). Write `@rows
  ordered {}` and bless it: a failed `@rows ordered` is blessed in the order given. Read
  each blessed line before it is kept: the text is the planner's, not promised from
  version to version, and a join's plan rests on its tables' lengths, which its setup
  gives.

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
| `Name` | The `NameError` (`NoTable`, `TableExists`, `NoIndex`, `IndexExists`, `NoColumn`, `DuplicateColumn`, `NoCollation`, `NoSchema`, `NoFunction`, `Ambiguous`), then the name as written in double quotes; or the `NameError` alone, which is then all that is checked |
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
  would run in. A table gets its rows by `INSERT`; `@insert` is for a value no
  statement writes the same on every processor, a NaN of a given sign, and for the
  runner's own tests. A row `tables` refuses, or a table that is not there, fails the
  step.
- **A query reads the rows a test's transaction sees**: those of its setups, and
  those its own `@insert`s and statements wrote before it.

**Named transactions**, for two clients from one head and commits at the same time:

```text
setup t-u {
    CREATE TABLE t (a INTEGER);
    CREATE TABLE u (a INTEGER);
}

@setup t-u
test two-indexes-of-one-name-on-two-tables {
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

- **`@begin <name>`** begins a transaction from the head as it is then. A name is
  letters, digits, `_` and `-`, and not `rejected`.
- **`@in <name>`**, on the line before a statement or an `@insert`, runs that one step
  in it. A step with no `@in` runs in the unnamed transaction, which is a client of its
  own beside the named ones: begun from the head at the first step that needs it, and
  committed at the end of the test, where its commit must succeed. `@in` does not go
  on a `@parse` statement, which does not run.
- **`@commit <name>`** commits it, and must succeed. **`@commit <name> rejected
  [<detail>]`** must be rejected by the partition (`engine::Error::Rejected`), as the
  detail says, below.
- **`@rollback <name>`** drops it. A name can be begun again once it is ended.
- **Checked as the file is read**, so that the check of the files finds them with no
  cluster: a `@begin` of a name already open; an `@in`, `@commit` or `@rollback` of one
  that is not; and one still open at the end of its test.
- **Nothing runs at the same time.** The transactions hold their trees from their
  bases, and the calls come in the order of the script, so the merge is given the same
  trees, and gives the same answer, on every run.
- **Row ids.** Before a test's first `@begin`, the runner leases ids (256,
  `tables::LEASE_IDS`) for every table on the head, each table in a commit of its own
  (`Db::reserve_ids`). An insert in a named transaction then takes its id from the
  handle's cache and leases none, which would be a commit of its own and move the head
  between the begins and the commits. A table made after the first `@begin` has none
  reserved, and its first insert leases them in a commit of its own. An unnamed transaction
  open at the first `@begin` has the lease commits after its base, and its commit is
  merged beside them.

The detail of a rejection, each part optional from the right; what is written must be
the same, and what is left out is not checked:

| Detail | The commit is rejected with |
| --- | --- |
| None | Any rejection |
| `serialization` | `tables::Rejection::Serialization`: of any table and row |
| `serialization catalog` | One of the catalog (table 0), as a change of schema is beside any other |
| `serialization <table>` | One of the table: any row, or `row 0`, the table itself (its schema, or the table) |
| `serialization <table> row <id>` | One of that row of the table |
| `constraint [<table> [index <id> [row <id>]]]` | `tables::Rejection::Constraint`: a unique index of the table, by its id (`tables` gives no name for one), holds the key this commit wrote for the row, by its id |
| `Stale`, `Conflict([])`, ... | Any other rejection: the `Debug` form of its `CommitRejection`, exactly. A script on a `tables` partition does not normally meet one: every conflict there is one of the two above |

- **A table** is written by its name, bare or in double quotes (`"my table"`, and
  `"catalog"` for a table of that name), or `#<id>` for one with no name. The runner
  finds the name in the transaction's base, where a table another commit dropped still
  is; a table the transaction made itself has no name there, and is written `#<id>`.
- **A report gives the rejection in full**, the form to copy (section 9): ids of rows
  and indexes are seen there first.

## 8. Blessing

There is no second engine to check the suite against: an expectation is right because
someone read it. `SQLTEST_BLESS=1` has the runner write it:

- **`@bless` is replaced** by what the step gave, and so is **an expectation that
  failed**: an error in full (its detail, and its carets, or its `@span`); or
  `@columns`, with the types, and `@rows`, the rows sorted by their text, so that a change in the order a
  query returns them changes no file. `@rows ordered` keeps the order given, a `@count`
  stays a count, a write that changed at least one row gets `@changed` with its count,
  and the expectation of any other statement that now succeeds with no columns is
  removed.
- **The test goes on** after a step it blessed, so one run blesses every step of a
  file.
- **Nothing else in the file is touched**: every other line keeps its bytes and its
  ending. An expectation that is replaced goes whole, with any comment or blank line
  between its rows.
- **What it writes is checked first**: the new file must read back with every
  statement and expectation as intended. If it would not, nothing is written and the
  file is reported "not blessed".
- **Not blessed**: a setup that fails, an `@insert` that fails, a commit that fails or
  is not rejected as written. These still fail the run. A statement in a named
  transaction is blessed in place, its `@in` kept.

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
not expected. A commit is named by its line, and its rejection given in full, as
`@commit` writes one:

```text
sqltests/transactions/rows.sqltest:71: in test `one-unique-key-inserted-twice`:
    | @commit b rejected constraint t index 2 row 3
  the commit was rejected constraint t index 2 row 2, where it was to be rejected constraint t index 2 row 3
```

A commit that must succeed and is rejected says `the commit failed: rejected
serialization catalog`; the commit at the end of a test is named so. After a step
fails, the rest of its test is not run; the other tests of the file are.

## 10. The folders

| Folder | What it holds |
| --- | --- |
| `explain/` | `EXPLAIN` (`docs/sql-explain-plan.md`): the text of a query on one table, a range of each shape, `ids`, a `LIKE`'s stem and the filter left (`single.sqltest`); joins, each reading, a fill, `CROSS JOIN`, a `RIGHT JOIN`'s loops, and the plan after a table grows (`joins.sqltest`); subqueries of each form, correlated and not, made reads, a subquery in `FROM` (`subqueries.sqltest`); correlated subqueries that the planner makes joins, and those it runs for each row (`subjoins.sqltest`); groups, `HAVING`, `DISTINCT` and the row a group shows (`groups.sqltest`); compounds and their tail (`union.sqltest`); each write and schema statement explained and the table read after it, as it was (`writes.sqltest`); `EXPLAIN ESTIMATE`, with the rows and the cost that the planner expects of a query or a write, before and after `ANALYZE` (`estimates.sqltest`); and a plan of each rule of `docs/sql-conditions-plan.md` in these files (a BOOLEAN column, conditions met, an `OR`, inferred conditions, a `HAVING` on a key, a write rewritten). Each plan pinned with `@rows ordered` (section 4) |
| `grammar/` | `@parse` steps, a file a kind of statement: its forms, and the errors a writer of SQL most often meets, each with its message and span. A sample, not a copy of the parser's tests |
| `schema/` | `CREATE TABLE`, `DROP TABLE`, `ALTER TABLE`, `CREATE INDEX`, `DROP INDEX` and `ANALYZE`: what each makes, read back through the system tables; the rule of names; invented names; each refusal |
| `system/` | The five system tables, on an empty database and after schema statements |
| `refused/` | Every statement, every part of a query or a write and every form of expression the layer does not run (a column's position in `ORDER BY` and `GROUP BY`, a source query's parts, `REGEXP`, an aggregate where none may stand, a `HAVING` on a query that groups nothing), and the order they are refused in, a tail's place in it included, and `FULL JOIN` in each place of `FROM`; a part or a form inside a subquery, refused where the walk meets the subquery, and the refusals of a subquery (in a `LIMIT` or an `OFFSET`, more than one column, an aggregate that reads only the query around it) and their order; the refusals of a call of a scalar function (an unknown name, `*`, `DISTINCT`, the number and the types of its arguments) and of an aggregate (`*`, the number of arguments, the type and the collation of its argument), and their order |
| `select/` | The form of a query: `*`, `t.*`, columns and expressions as items, the names and types of the result's columns, an alias on the table, the rule of names over columns and qualifiers, a system table with a column list, a `WHERE`, an `ORDER BY` and a `LIMIT`; `ORDER BY` (each type's order, NULLs, both directions, several keys, aliases, constant keys, ties by a scan) and `LIMIT` and `OFFSET` (the window at its edges, the row id order of a `LIMIT` alone, each value refused, what is evaluated for which rows); the text functions (`functions.sqltest`), a call as a select item, its column's name and type, and a function's name by the rule of names; an alias inside a sort key's expression, after a column, and in a `WHERE`, after a column; the aggregates over one group (`aggregates.sqltest`: each aggregate over no rows and some, `DISTINCT` inside, a column beside one, the result's columns), `GROUP BY` (`group-by.sqltest`: keys, an alias as a key, the row a group shows, `HAVING` and an alias in it, the tail over groups) and `SELECT DISTINCT` (`distinct.sqltest`: equal rows, the row kept and its sort keys, with a `GROUP BY`, every output made); `UNION` and `UNION ALL` (`union.sqltest`: the chains, a plain `UNION`'s equal rows, the result's names and types, the sort keys over the result row, the window, the names a sort key finds, arms of every kind, the number of columns); a query's conditions rewritten (`where.sqltest`, `docs/sql-conditions-plan.md`: a BOOLEAN column, conditions on one column met, an `OR`, inferred conditions, each on a table with indexes and on its twin with none), and a `HAVING` on a key (`aggregates.sqltest`); `count(*)` and a `GROUP BY` on a system table |
| `logic/` | Three-valued logic: `NOT`, `AND`, `OR`, the `IS` forms, `WHERE` keeping TRUE alone, `BETWEEN` and `IN` with NULLs in every place and the empty list; NULL through each function, `coalesce` (stopping) and `nullif`, NULL through each aggregate, the NULL group, a `HAVING` that is NULL and the columns of the one group of no rows, and NULL through a scalar subquery, `EXISTS` and `IN (subquery)` (`null.sqltest`) |
| `compare/` | Each type's order, the REAL order (the zeros, NaNs, infinities), an INTEGER against a REAL, the collation rule, and comparisons of two types refused; the same orders as a sort gives them, and a sort key's collation; `LIKE` (`like.sqltest`: the wildcards, the escape, NULL, `NOT LIKE`, each error with its span), the collation of a `LIKE` and a function's result with none; a group, a `DISTINCT`, `min` and `max` by a collation, an aggregate's result with none, and the zeros and NaNs as groups; row values (`rows.sqltest`: two rows by each of the six operators and `BETWEEN`, a NULL in each place, the pairs' types and collations, each form against its form written out) |
| `params/` | Parameters: the numbering, named ones, a value of each type, `NoValue`, `Unused`, a gap, the order of refusals; in a `LIMIT` and an `OFFSET`, as a sort key, as a function's argument and as a `LIKE` pattern; in a key, an aggregate's argument and a `HAVING`, an aliased item's numbered once; in a join's `ON`, numbered in the order of the text; in subqueries, numbered in the order of the text, a subquery's among them |
| `arithmetic/` | The four operators and unary `-` on each pair of types, overflow at each end, division and its rounding, REAL results that are an infinity or a NaN, an error only where a row reaches it; `abs`, `round`, `floor`, `ceil` and `mod`, their edges and their errors, `sum` at its edges and its overflow, `avg` (`functions.sqltest`) |
| `cast/` | Every cell of the cast table, and text that is nearly a number |
| `index/` | Queries read through an index: a primary key, a unique key under `nocase` and an index of two columns, each form an index answers and some it does not, the filter left, NULL constants, a REAL index, each number type against the other, and a query that fails through a scan and gives rows through an index; an `ORDER BY` with a `LIMIT` through an index that holds its order and one that does not, an index for the order alone, and a `LIMIT` alone through an index; a `LIKE`'s stem through a key under `binary`, a unique key under `nocase` and an index of two columns, and the forms with no stem (`like.sqltest`); an aggregate query and a `SELECT DISTINCT` through an index, the scan's rows in the scan's order; rows (`rows.sqltest`: row bounds, a NULL or a cut ending the key, keyset paging forward and backward, row points and a row set); reads of several indexes, past a first column and of an index alone (`reads.sqltest`). The rows alone: which index a query picks, and how it reads it, is a plan's `Debug` form, pinned in `src/sql/tests/picking.rs` and `src/sql/tests/held.rs`, and its text, pinned in `explain/` |
| `transactions/` | The unnamed transaction (a statement sees the ones before it, a failed statement leaves it usable, `@rollback`, `@commit` read back), and two transactions from one head: every row of `docs/client/sql.md` section 8's tables, and of `docs/client/tables.md` section 8's, those that update and delete written as statements, a `WHERE` another commit changed the answer of, and a refused write that leaves its transaction usable; a change of a table's schema beside writes of it, and beside another of it (`schema-and-rows.sqltest`); `ANALYZE` beside each (`analyze.sqltest`) |
| `joins/` | Joins (`docs/sql-joins-plan.md`): each kind of inner join, several tables, a table joined to itself, `*`, names and `Ambiguous`, a NULL in a joined column, the collations of a joined column (`inner.sqltest`); `LEFT` and `RIGHT` joins alone and together, the NULLs through each form, the rows SQLite gave, an `ON` inside a group that reads a later table through an alias refused (`outer.sqltest`); `CROSS JOIN` fixing the rows' order, an INTEGER joined to a REAL, the zeros and the NaNs, a table looked up and held (`order.sqltest`); the tail over a join, each aggregate, the row a group shows, `DISTINCT`, `ORDER BY`, `LIMIT` and `OFFSET` (`tail.sqltest`); the system tables joined (`system.sqltest`); conditions inferred in each scope of an outer join, SQLite's rows (`outer.sqltest`). Wherever the order of the loops is not what a case is about, its rows are pinned as a set, sorted, or fixed with `CROSS JOIN`: the planner chooses the order |
| `subqueries/` | Subqueries (`docs/sql-subqueries-plan.md`): a scalar subquery in each clause, of no rows and of two, its type and name, nested (`scalar.sqltest`); `EXISTS` and `NOT EXISTS`, a `LIMIT 0`, the select items not evaluated (`exists.sqltest`); `IN` and `NOT IN` of a subquery, every case of NULL, each type, collations, an INTEGER against REALs (`in.sqltest`); the quantified comparisons (`docs/sql-quantified-plan.md`): the twelve forms, `SOME`, every case of NULL and of no rows, each type, collations, an INTEGER against REALs, in each clause, nested (`quantified.sqltest`); each form naming an outer column, the scopes, in a join, an outer join and an aggregate query (`correlated.sqltest`); each made read by its rows, a quantified comparison's bound among them, against the same statement on a table with no index (`index.sqltest`); a subquery in `FROM`: its columns, names, order, joins, grouping, nesting (`from.sqltest`); subqueries in `INSERT`, `UPDATE` and `DELETE`, which see the table as the statement found it (`writes.sqltest`); the system tables in each kind (`system.sqltest`); subqueries of several columns (`docs/sql-row-values-plan.md`): a row subquery of one row, of none and of two, `IN` and `NOT IN` of rows and the quantified comparisons of rows, every case of NULL and of no rows (`rows.sqltest`); a compound (`docs/sql-union-plan.md`) as each form, correlated and not, the collation it hands on, in `FROM`, nested (`union.sqltest`); what a subquery's form leaves unevaluated, and a subquery over analysed tables |
| `writes/` | `INSERT`, `UPDATE` and `DELETE`, a file each: each form, the column list and the columns it leaves out, the type of a stored value, a source query (with a tail, a grouped one, a `DISTINCT` one and a join), assignments, the `WHERE` through an index and not, an `ORDER BY` and a `LIMIT`, a unique key shifted and swapped, a row written though unchanged, a call in a value, an assignment and a `WHERE`, a `LIKE` in a `WHERE`, each refusal and the order they come in, each table read back with a `SELECT`; a key of several columns written to (`keys.sqltest`); what a tail evaluates, and its keys (`tail.sqltest`) |

**What a test costs.** Each file has a cluster of its own and each test a partition of
its own on it; a test grows dearer as partitions gather on one cluster, so keep a file
to a few dozen tests. The cluster has one server of each kind (the single shape),
since nothing a script checks depends on the copies; replication is tested by the
Rust tests. The simulated cluster is small and slow on purpose (leaves of 16
bytes): the suite is for answers, not for speed, and a test of ten thousand rows does
not belong in it.
