---
paths:
  - "src/sqltest.rs"
  - "src/sqltest/**"
  - "sqltests/**"
  - "docs/sql-test-suite-plan.md"
  - "docs/sqltest.md"
---

# The SQL test suite (`src/sqltest.rs`, `sqltests/`, `docs/sqltest.md`)

The SQL test suite is a set of script files. Each script holds SQL statements, each followed by what it must give: rows, a count or an error. A runner in `src/sqltest.rs` and `src/sqltest/` executes them through `magoidb::sql`, on the simulated cluster, as part of `cargo test`.

`docs/sqltest.md` is the reference for whoever writes a script: the format, the values, the errors, transactions, blessing, the report and what each folder holds. The file comments describe the runner. This file keeps the rules for choosing and writing tests, the traps, and the steps for changing the runner.

**A change to the format, the values, the errors, blessing, the report or the folders updates `docs/sqltest.md` in the same piece of work.**

## Terms

- A *script* is one file, `sqltests/<folder>/<name>.sqltest`. It holds named *tests* and named *setups*. A setup is a block of statements that a test can ask for before its own.
- A *step* is one statement of a test, or one directive such as `@insert` or `@commit`.
- An *expectation* is what a script says a statement must give.
- To *bless* a script is to have the runner write what the statements gave as their expectations (`SQLTEST_BLESS=1`).
- To *pin* something is to have a test that fails when it changes.
- The *head* is the newest committed version of a partition. A transaction's *base* is the version that it began from.
- A *rejection* is the partition's refusal of a commit, because another commit came first or a unique index would break.
- A *named transaction* is one that a script begins with `@begin`. With two of them, a test can have two clients that begin from one head.

## Where the design is

`docs/sql-test-suite-plan.md` is the design, and it is built. Its Implementation notes say where the code departs from it. `@changed` is designed in `docs/sql-writes-plan.md`.

## Where a test goes

- A test that a script can hold goes in a script. These stay Rust tests, in `src/sql/tests/` or `sqlparse/tests/`:
  - the shape of a parsed tree, and a plan's `Debug` form
  - random tests, and comparisons with a second implementation
  - the depth of the stack, faults of the servers, and speed
- The folders follow what a statement does, not the plan that added it. A new clause or function goes into the folders that are there. A large feature with statements of its own may get a folder, as joins, subqueries, writes and `EXPLAIN` did. The user decides that each time, so ask, and offer both choices.
- **A query's rows and its plan are pinned in different places.** The rows go in the folder of the feature. The plan goes in `explain/`, as the output of an `EXPLAIN`.
- Keep a file to a few dozen tests. Each test has a partition of its own on the file's cluster, and a test takes longer as the partitions gather.

## Writing a test

- **Read each blessed line before you keep it.** Blessing writes what happened, right or wrong.
- Where our rules are SQLite's, get the expected rows from a real SQLite and say so in a comment. Work the others out by hand.
- Fill a table with `INSERT`. `@insert` is only for a row that holds a NaN of a given sign, because no statement gives that sign on every processor.

### The order of rows

- The planner chooses the order in which a join reads its tables. Unless that order is what the test is about, compare the rows in any order, or sort them, or fix the order with `CROSS JOIN`.
- The rows of a `GROUP BY` or a `DISTINCT` have an order only if an `ORDER BY` gives it. Use `@rows ordered` only then.
- Rows with equal sort keys come in no promised order. With a `LIMIT` or an `OFFSET`, pin the order only if the keys are unique at the first and the last row kept.

### Plans

- Write `@rows ordered {}` under the `EXPLAIN` and bless it. A plain `@bless` would sort the lines of the plan.
- **A short table can hide the read that you mean to test.** There the planner may choose a scan, or a read may start and be given up after a few rows. Some reads are chosen only with statistics. A script cannot force a choice, so make the table long enough, run `ANALYZE` if the read needs statistics, and pin the plan in `explain/`.
- The last test of `index/order` has 512 rows for this reason. A read in an index's order is tried only if the rows wanted are few beside the table's length.
- A read that needs a very long table is covered by the Rust tests, which can force it.
- Double a table's rows with `INSERT ... SELECT` from itself to make it long.
- Some setups are written twice, once beside the rows and once beside the plan. Change both together:

| Setup | Beside the rows | Beside the plan |
| --- | --- | --- |
| `runs`, `hops`, `few-groups` | `select/group-by` | `explain/groups` |
| `ends` | `select/aggregates` | `explain/groups` |
| `shop`, `chain` | `joins/order` | `explain/joins` |
| `bills` | `joins/tail` | `explain/joins` |
| `keys` | `joins/inner`, `subqueries/joins` | `explain/joins`, `explain/subqueries` |
| `one-value`, `each-type` | `index/reads` | `explain/single` |
| `tables`, called `reads` beside the plan | `index/reads` | `explain/single` |
| `edges` | `subqueries/quantified` | `explain/subqueries` |
| `analysed` | `subqueries/joins` | `explain/subjoins` |

Other files have setups of the same names, such as `shop`, that hold other tables.

### Transactions

- The ids in a rejection, of a row or an index, come from the run. Write the commit as `rejected` with what you know, run it, and copy the full form from the report. A commit is never blessed.

## Traps

- **Blessing writes the whole expectation again.** It adds types to an `@columns` that had none, and puts an `@columns` before a lone `@count`. If only rows or counts were to change, put the old `@columns` lines back.
- A new system table changes every script that lists or counts the system tables. Those are in `system/`, `schema/`, `select/`, `joins/` and elsewhere.
- Some tests use a statement that the SQL layer does not run yet, as an example of one that is refused. When that statement is built, give each of them another one. `ALTER TABLE ... RENAME` is in `refused/statements`, `refused/schema-parts`, `transactions/one-client`, and the runner's own `must_fail` and `must_pass`. `FULL JOIN` and `REGEXP` are used the same way, mostly in `refused/`.
- The scripts have CRLF line endings, as the rest of the working tree has. The runner reads either, and a blessing keeps the file's own.

## The runner

- It is a module at the crate root that is compiled only for tests, because the simulated cluster is. It uses `sql`, `model::tables`, `engine` and `test_support`.
- A file's cluster has the single shape, one server of each kind. Nothing that a script checks depends on the copies, and the tests run more than twice as fast.
- **The parser refuses whatever it can.** `every_file_parses` then finds the mistake without a cluster. One example is a transaction that is named before it is begun. The runner relies on these checks and does not repeat them.
- A statement whose `;` is missing must not run on into the next test. The parser therefore refuses a lone `}` inside a statement.
- The name of a rejected commit's table is looked up in the transaction's base, never on the head. Another commit's table can have the same id on the head.
- `bless::bless` reads its own output back before anything is written. If any statement or expectation would read differently, it writes nothing.
- `every_file_parses` does nothing in a run that blesses, because the other test functions are then rewriting the files.

### Adding a variant of `sql::Error`

1. Add it to `Variant`, with its name.
2. If its detail has a form of its own, add that to `Detail`, `read_error` and `write_detail`.
3. Add it to `variant_of`, `detail_of` and `span_of` in `report.rs`. `Stopped` is there too, although no script can cause it.
4. If its span is optional, add it to `error_expect` in `report.rs`, so that a blessing writes `@span none`.
5. Add tests to `format` and `must_fail`.
6. Add it to the table in section 6 of `docs/sqltest.md`.

### Adding a folder

Add a line to `folders!` in `src/sqltest.rs`, and a row to section 10 of `docs/sqltest.md`. `every_folder_is_listed` fails for a folder that is not listed.

### Tests of the runner

They are in `src/sqltest/tests/`, and each file's first comment says what it covers. Most are scripts given as strings.

- A script that must fail goes in `must_fail`, and the same case written right goes in `must_pass`. The pair shows that the expectation failed, and not the script. Named transactions have both in `named`.
- In `must_fail`, every test of a script must fail, and each failure is asserted.
- `support.rs` has the helpers that parse and run a script.

## Where things are

- `src/sqltest.rs`: the folders and their test functions, the two checks of the files, and the environment variables.
- `src/sqltest/format.rs`: a script as data, and its parser.
- `src/sqltest/value.rs`: reading, writing and comparing values and rows.
- `src/sqltest/run.rs`: running a script, and comparing an outcome with its expectation.
- `src/sqltest/report.rs`: the text of a failure, carets, and an outcome written as an expectation.
- `src/sqltest/bless.rs`: rewriting a script.
- `sqltests/`: the scripts. Section 10 of `docs/sqltest.md` says what each folder holds.
