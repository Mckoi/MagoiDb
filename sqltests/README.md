# sqltests

`sqltests/` is the declarative SQL test suite for [MagoiDB](../README.md). It holds `.sqltest` script files organized into topic folders. Each script pairs SQL statements with their expected rows, row counts, changed counts, or exact errors and source spans.

The test runner lives in [`src/sqltest.rs`](../src/sqltest.rs) and [`src/sqltest/`](../src/sqltest/). It runs every script through `magoidb::sql` on a deterministic, simulated single-node cluster as part of `cargo test`.

The suite covers SQL grammar, expression evaluation, schema changes, index reads, joins, subqueries, writes, `EXPLAIN` plans, and multi-transaction commit conflicts. Tests for AST shapes, randomized inputs, stack depth, fault injection, and performance live in Rust tests under `src/sql/tests/` and `sqlparse/tests/`.

---

## Running the Suite

Run all SQL test folders from the repository root:

```bash
cargo test -p magoidb sqltest
```

Each folder under `sqltests/` is registered as its own Rust test function (for example, `sqltest::schema` or `sqltest::joins`), so folders run in parallel. Run a single folder by name:

```bash
cargo test -p magoidb sqltest::schema
```

Pass `-- --nocapture` to print per-folder pass/fail/skip counts and the paths of blessed files.

### Environment Variables

| Variable | Effect |
| --- | --- |
| `SQLTEST=<text>` | Runs only tests whose `<folder>/<file>::<test>` label contains `<text>` (for example, `SQLTEST=schema/indexes` or `SQLTEST=::drop-index`). Fails if no test matches. |
| `SQLTEST_BLESS=1` | Rewrites `@bless` placeholders and failing expectations in place with the actual output. |

Examples:

```bash
# Bash / zsh: filter to one file
SQLTEST=schema/indexes cargo test -p magoidb sqltest

# PowerShell: filter to one test
$env:SQLTEST="::drop-index"; cargo test -p magoidb sqltest; Remove-Item Env:SQLTEST
```

Additional test functions validate the suite without spinning up a cluster:

- `sqltest::every_file_parses` checks that every `.sqltest` file parses cleanly and that any `SQLTEST` filter matches at least one test.
- `sqltest::every_folder_is_listed` checks that every folder on disk is registered in `src/sqltest.rs`, that only `README.md` sits outside a folder, and that every folder contains only `.sqltest` files.

---

## Script Format

Scripts are UTF-8 files at `sqltests/<folder>/<name>.sqltest`. Each test starts from an empty `tables` partition, runs its listed `setup` blocks in separate committed transactions, and then executes its steps in order.

```text
# Indexes on a table with rows.

setup t {
    CREATE TABLE t (a INTEGER PRIMARY KEY, b TEXT COLLATE nocase);
    INSERT INTO t VALUES (1, 'x'), (2, 'X');
}

@setup t
test a-unique-index-the-rows-break {
    CREATE UNIQUE INDEX t_b ON t (b);
    @error Db Duplicate { index: "t_b", row: 1 }

    SELECT name, is_unique FROM system.indexes;
    @columns name TEXT, is_unique BOOLEAN
    @rows {
        't_pkey', TRUE
    }
}

test missing-table-span {
    DROP TABLE nope;
               ^^^^
    @error Name NoTable "nope"
}
```

### Directives and Expectations

| Syntax | Meaning |
| --- | --- |
| `setup <name> { ... }` | Reusable block of setup statements, committed before any test that requests it. |
| `test <name> { ... }` | Isolated test case with a fresh `tables` partition. |
| `@setup <name>` | Applies a named `setup` block before the test (repeatable). |
| `@skip "reason"` | Skips the test and reports the reason. |
| `@params <values>` | Supplies positional and named bind parameters (`:a`, `@a`, `$a`) for the next statement. |
| `@parse` | Calls `sql::prepare` only without executing the statement. |
| `@insert <table> { ... }` | Inserts raw rows via `tables::Tx::insert` (used for signed `NaN` values and runner tests). |
| `@columns <name> [<type>], ...` | Asserts result column names (and optionally column types) before `@rows` or `@count`. |
| `@rows { ... }` | Asserts the exact multiset of returned rows in any order. |
| `@rows ordered { ... }` | Asserts the exact returned rows in order. |
| `@count <n>` | Asserts that a query returns `n` rows. |
| `@changed <n>` | Asserts that a write statement reports `rows_changed == n`. |
| `@error <Variant> [<detail>]` | Asserts a `sql::Error` variant, with optional detail and caret/byte `@span` check. |
| `@bless` | Placeholder replaced by actual output when running with `SQLTEST_BLESS=1`. |

Values use SQL literal syntax plus `NaN`, `-NaN`, `inf`, and `-inf` for `REAL`. Comparisons check both value and type, and `REAL` values are compared by bit pattern so `0.0` and `-0.0` remain distinct.

---

## Testing Concurrent Transactions

By default, all steps in a test run in one unnamed transaction that commits at the end. Named transactions (`@begin`, `@in`, `@commit`, `@rollback`) let a script interleave two clients against the same partition head and pin commit rejections deterministically:

```text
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
}
```

---

## Blessing Expectations

Running with `SQLTEST_BLESS=1` replaces `@bless` markers and failed expectations with what the engine produced:

```bash
SQLTEST=explain/single SQLTEST_BLESS=1 cargo test -p magoidb sqltest -- --nocapture
```

- Always narrow the run with `SQLTEST` and read every changed line of the diff before keeping it.
- To pin an `EXPLAIN` plan, write `@rows ordered {}` below the `EXPLAIN` statement and bless it so line order is preserved.
- The runner parses its blessed output back in memory before touching disk. If the rewritten file would not parse back identically, nothing is written.
- Setup failures, `@insert` failures, and `@commit` rejections are never blessed automatically.

---

## Test Folders

| Folder | Coverage |
| --- | --- |
| `arithmetic/` | Binary arithmetic, unary `-`, overflow, division, `REAL` infinities/NaNs, and numeric functions (`abs`, `round`, `floor`, `ceil`, `mod`, `sum`, `avg`). |
| `cast/` | Every type pair in `CAST` and malformed numeric strings. |
| `compare/` | Value ordering, `REAL` edge cases, collations, `LIKE ... ESCAPE`, aggregate/group collations, and row-value comparisons. |
| `explain/` | Pinned `EXPLAIN` and `EXPLAIN ESTIMATE` plans for single-table scans, joins, subqueries, grouping, `UNION`, writes, and `ANALYZE` statistics. |
| `grammar/` | `@parse` coverage of statement syntax and common parse errors with exact spans. |
| `index/` | Index range/point reads, multi-index reads, index-only scans, index-ordered `ORDER BY`/`LIMIT`, `LIKE` prefix scans, and row-value bounds. |
| `joins/` | `INNER`, `LEFT`, `RIGHT`, and `CROSS` joins, self-joins, `NULL` propagation, join ordering, tails over joins, and joined `system.*` tables. |
| `logic/` | Three-valued logic (`AND`, `OR`, `NOT`, `IS`, `BETWEEN`, `IN`) and `NULL` handling across functions, aggregates, and subqueries. |
| `params/` | Positional and named bind parameters, numbering order, `NoValue`, and `Unused` errors. |
| `refused/` | Unsupported statements, clauses, functions, aggregates, subqueries, and refusal precedence. |
| `schema/` | `CREATE`/`DROP`/`ALTER TABLE`, `CREATE`/`DROP INDEX`, `ANALYZE`, identifier naming rules, and schema errors. |
| `select/` | Projections, aliases, `WHERE` rewrites, `ORDER BY`, `LIMIT`/`OFFSET`, text functions, aggregates, `GROUP BY`/`HAVING`, `DISTINCT`, and `UNION`. |
| `subqueries/` | Scalar, `EXISTS`, `IN`, quantified (`ANY`/`SOME`/`ALL`), correlated, `FROM`, row-value, compound, indexed, and write subqueries. |
| `system/` | The `system.*` catalog tables on empty and populated databases. |
| `transactions/` | Transaction isolation, rollback, read-your-writes, concurrent row/index conflicts, schema changes alongside writes, and `ANALYZE` concurrency. |
| `writes/` | `INSERT`, `UPDATE`, and `DELETE`, source queries, multi-column keys, write `ORDER BY`/`LIMIT`, and unique-key updates. |

---

## Adding Tests and Folders

- Place query result tests in the folder matching the feature being tested.
- Place pinned `EXPLAIN` plans in `explain/` rather than beside query result tests.
- Keep each `.sqltest` file to a few dozen tests. Each test creates a partition on the file's simulated cluster, so very large files run slower.
- To add a new top-level folder under `sqltests/`, register it in `folders!` in [`src/sqltest.rs`](../src/sqltest.rs) and document it in [`docs/sqltest.md`](../docs/sqltest.md).

---

## Runner Layout

| Path | Role |
| --- | --- |
| [`src/sqltest.rs`](../src/sqltest.rs) | `folders!` macro, test entry points, layout/parse checks, and environment variable handling. |
| [`src/sqltest/format.rs`](../src/sqltest/format.rs) | Script AST and `.sqltest` parser. |
| [`src/sqltest/value.rs`](../src/sqltest/value.rs) | Typed literal parsing, formatting, and bit-exact value/row comparison. |
| [`src/sqltest/run.rs`](../src/sqltest/run.rs) | Simulated-cluster execution, named transactions, and expectation checking. |
| [`src/sqltest/report.rs`](../src/sqltest/report.rs) | Failure formatting, caret span rendering, and expectation serialization. |
| [`src/sqltest/bless.rs`](../src/sqltest/bless.rs) | Round-trip-verified in-place script blessing. |
| [`src/sqltest/tests/`](../src/sqltest/tests/) | Self-tests for the runner (`must_pass`, `must_fail`, `named`, `isolation`, and formatting). |

---

## Documentation

- [SQL Test Suite Reference](../docs/sqltest.md) — full specification of script syntax, values, errors, named transactions, blessing, and failure reports.
- [SQL Dialect & Query Planner Reference](../docs/client/sql.md) — behavior of `magoidb::sql` exercised by this suite.
- [SQL Parser Grammar Reference](../docs/sqlparse.md) — grammar specification for `sqlparse`.
- [SQL Test Suite Maintainer Rules](../.claude/rules/sqltest.md) — conventions for writing tests, avoiding traps, and extending the runner.
- [MagoiDB Overview](../README.md) — root repository overview.

---

## License

Licensed under the [MIT No Attribution License (MIT-0)](../LICENSE).
