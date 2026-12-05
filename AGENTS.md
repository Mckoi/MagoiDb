# AGENTS.md

This file provides guidance to coding agents when working with code in this repository.

## Rules

- Never run `git commit` (or anything else that creates commits, such as amend, merge or rebase). The user makes all commits. Leave changes in the working tree.

## Project

An experimental project for exploring data structures suited to database storage, written in Rust. It is meant for exploration and learning, not as a production database.

Nothing is deployed, so compatibility between versions is not kept (the user, 19 November 2026): a file format, wire message or encoding is changed in place, with no reader for the old one and no migration.

A system runs in one process in a *shape*: block servers, partition servers, copies of each block and members of each partition (`db::magoi::Shape`). `LocalConfig::default()` is three of each, `LocalConfig::single()` one of each; a directory records its shape in `magoi.shape`, and only a reshape of the stopped system into a new directory (`admin reshape`, `docs/operations.md`) changes it.

## Four kinds of work

- **Working on the database itself** (its services, data structures, tests and plans): this file, then the plan in `docs/` for the area. Running a system (its shape, backups, promoting and demoting): `docs/operations.md`, the operator's document, which is not part of the client guide.
- **Writing a data model**: a partition type with its own API and merge function, built on the model library `db::model` (`src/model.rs`, `src/model/`), with `db::model::named` as the worked example. Read `docs/client/merge-functions.md` (writing a model with the library), then `.claude/rules/model.md` and the rustdoc in `src/model/`. A model owns its key layout and its rules; nothing below it checks a key or runs a transaction again. `docs/data-model-plan.md` is the design, and its Implementation notes say where the code departs from it.
- **Writing a client of the SQL server**, in any language: `docs/client-implementors/sql-protocol.md`, which stands on its own, and the vectors in `server/vectors/`. That directory is for implementors of clients; the guide in `docs/client/` is for application code.
- **Writing application code that uses the database as a client**, through a data model's handle (`db::model::named`, or `db::model::tables` for tables of rows) and `db::magoi`: read `docs/client/introduction.md` first, then `transactions.md` and `merge-functions.md` beside it, `collections.md` for the collection classes of `db::collections` (lists, sets and maps, each in one record), which are built on `db::magoi`, `tables.md` for the table model, and `sql.md` for the SQL layer, `db::sql`, which runs SQL on a `tables` transaction. The guide stands on its own. Of the Architecture section below and the files it points to, client work needs none; "Client API" (`.claude/rules/magoi.md`), "Collections" (`.claude/rules/collections.md`), "Data models" (`.claude/rules/model.md`), "The table model" (`.claude/rules/tables.md`) and "The SQL layer" (`.claude/rules/sql.md`) say where each call lives in the source, and the rustdoc in `src/model/named.rs`, `src/model/tables.rs`, `src/model/tables/`, `src/magoi.rs`, `src/magoi/`, `src/collections.rs`, `src/collections/`, `src/sql.rs` and `src/sql/` is the reference for each call. Where the guide and the code disagree, the code is right, and the guide is fixed (see `.claude/rules/client-guide.md`).

## Tech stack

- Dependencies are local: workspace members, each with no dependencies of its own. Nothing comes from crates.io, but in `server/`, the TCP server for SQL clients, a workspace of its own that takes `rustls` and `ring` (the user's decision).
- The data structures belong in the library and are exercised mainly through tests (`cargo test`); `cargo run --release` runs the load tool

## Test layout

- A module's tests live in `<module>/tests.rs`, not in an inline `mod tests { ... }` block, unless they are short (up to about 150 lines).
- Once they need more than one file, `tests.rs` holds only the `//!` line and `mod` lines, as `src/btree/tests.rs` does. The shared helpers go in `tests/support.rs`, marked `pub(super)`, and each topic gets a file of its own. A helper only one topic uses stays in that topic's file. A topic file has its own `use` lines and imports the helpers by name (`use super::support::{...};`). Most import the module under test by name, as btree's do; some import it by glob (`use crate::block_server::*;`).
- The crate-root `cluster_tests` and `partition_tests` (tests that span services) are laid out the same way, in `src/cluster_tests.rs` with `src/cluster_tests/`, and likewise for `partition_tests`.
- Helpers that tests of several modules share go in `src/test_support.rs`.
- SQL tests written as script files go in `sqltests/<folder>/<name>.sqltest` (`docs/sqltest.md` is the format), run by the crate-root test-only module `sqltest` (`src/sqltest.rs` with `src/sqltest/`), one test function a folder. The Rust tests of `src/sql/tests/` stay for what a script cannot hold. The `sql` binary is run as a process by `tests/sql_shell.rs`.
- Moving a test into a topic file changes its path (for example, `block_server::tests::writes::writes_read_back`), so filter by test name or module name, not by the full old path.

## Commands

The root `Cargo.toml` lists both members as `default-members`, so `cargo test` and `cargo clippy` run both crates. Add `-p db` or `-p sqlparse` for one.

```bash
cargo run --release -- all          # the load tool: every scenario on a real cluster (--help lists them)
cargo run --release --bin admin -- shape DIR   # a system's shape; also: reshape SOURCE TARGET --servers N
cargo run --release --bin sql -- DIR "SELECT ..."   # SQL on the system in DIR, made if new; EXPLAIN shows a plan; with no statement, a shell (\help)
cargo test                          # all tests (unit tests and doc tests)
cargo test -p db sqltest            # the SQL test files (SQLTEST=<text> narrows, SQLTEST_BLESS=1 blesses)
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

The server is a workspace of its own, which none of these build. In `server/`:

```bash
cargo run --release -- DIR          # serves SQL on the system in DIR over TCP (docs/operations.md, section 10)
cargo test                          # and clippy and fmt, as above
```

## Architecture

Each area has a description in a file of its own under `.claude/rules/`, which Claude Code loads when a session works with that area's files (the `paths` list at the top of each). Read the area's file before planning work in it, or when a question needs it. Where a plan says to update "the Architecture section of `AGENTS.md`", that means these files as well as this section.

- `.claude/rules/block-store.md`: Block store, the lowest layer (`src/block_store.rs`, `src/block_store/`)
- `.claude/rules/btree.md`: Record B*-tree (`src/btree.rs`, `docs/btree-plan.md`)
- `.claude/rules/block-services.md`: Block services (`wire`, `transport`, `service`, `host`, `block_server`, `lookup`, `block_store/cluster.rs`, `test_support`, `cluster_tests`; `docs/block-services-plan.md`)
- `.claude/rules/partition.md`: Partition service (`src/partition.rs`, `docs/partition-service-plan.md`)
- `.claude/rules/magoi.md`: Client API, the tree transaction, shapes and the reshape (`src/magoi.rs`, `src/bin/admin.rs`, `docs/client-api-plan.md`, `docs/operations.md`)
- `.claude/rules/model.md`: Data models (`src/model.rs`, `docs/data-model-plan.md`)
- `.claude/rules/tables.md`: The table model (`src/model/tables.rs`, `docs/table-model-plan.md`)
- `.claude/rules/sql.md`: The SQL layer (`src/sql.rs`, `src/bin/sql.rs`, `docs/sql-layer-plan.md`, `docs/sql-expressions-plan.md`, `docs/index-picking-plan.md`, `docs/sql-writes-plan.md`, `docs/sql-order-limit-plan.md`, `docs/sql-functions-plan.md`, `docs/sql-aggregates-plan.md`, `docs/sql-joins-plan.md`, `docs/sql-subqueries-plan.md`, `docs/sql-quantified-plan.md`, `docs/sql-row-values-plan.md`, `docs/sql-union-plan.md`, `docs/sql-explain-plan.md`, `docs/sql-conditions-plan.md`, `docs/sql-planner-form-plan.md`, `docs/sql-proofs-plan.md`, `docs/sql-from-merge-plan.md`, `docs/sql-estimate-plan.md`, `docs/sql-counts-plan.md`, `docs/sql-statistics-plan.md`, `docs/sql-subquery-joins-plan.md`, `docs/sql-heuristics-plan.md`, `docs/sql-ordered-reads-plan.md`, `docs/sql-rule14-items-plan.md`, `docs/sql-new-reads-plan.md`, `docs/sql-alter-table-plan.md`, `docs/sql-stop-plan.md`)
- `.claude/rules/collections.md`: Collections (`src/collections.rs`, `docs/collections-plan.md`)
- `.claude/rules/load-tool.md`: Load tool (`src/bin/load/`)
- `.claude/rules/sqltest.md`: The SQL test suite (`src/sqltest.rs`, `sqltests/`, `docs/sql-test-suite-plan.md`, `docs/sqltest.md`)
- `.claude/rules/server.md`: The SQL server, a workspace of its own (`server/`, `docs/sql-server-plan.md`, `docs/client-implementors/sql-protocol.md`), which the root's commands do not build: build it after a change to a public item of `db`
- `.claude/rules/sqlparse.md`: SQL parser, a crate of its own (`sqlparse/`, `docs/sqlparse.md`), which names nothing in `db`; `db::sql` consumes its AST.
- `.claude/rules/client-guide.md`: The client guide (`docs/client/`): what it leaves out, which of its files a change updates, how a snippet is checked, and five behaviours the runs showed (loaded with any file under `src/`)

Five rules from those files hold everywhere: the block store has no update operation, by design (a layer changes data by writing a new block and repointing its references to the new key; don't add `update` or in-place mutation); the B-tree never calls `free` (every flushed root stays readable); services never block, never read a clock and keep multi-message work as state, timed out in `tick`; a module names only modules below it (application → `sql` → `model` → `collections` → `magoi` → `partition` → `btree`), so nothing below a model checks a key or runs a transaction again; and a change to a public call, an error, a limit or a default that the client guide (`docs/client/`) describes updates the guide in the same piece of work.

### Plans not built yet

One. `docs/sql-rule14-items-plan.md`, written on 1 December 2026, a follow-up of stage 7's gate 2 (a select item's subquery of rule 14's block made a join where an index holds the keys though the window is past the executor's budget for one table, behind `InOrder::items_held`), not built, its six assumptions open, left unbuilt at the new-reads plan's gate 1 (2 December 2026, the user's decision: its case not decided by part A) and entered in `docs/remaining_work.md`. The last built is `docs/commit-log-plan.md`, written and built on 5 December 2026 (a partition's recent log entries kept in memory and in its `<id>.log`, 8,192 to 16,384 of them, `PartitionServerConfig::log_tail`, and the older ones moved to `<id>.old` and read from it; replicas told the commit point in `Append`; no table of commit ids at the primary, a commit sent again found by a search of the log from its base, and clients forgotten after one to two `max_base_age`s; the reshape copies and checks the old entries), its four steps, its nine assumptions confirmed by the user as written; its step 4 gate accepted by the user (one server's 4/4 commits 2.4 to 3.3% lower on the laptop server, level on the development PC and without syncing); what it leaves (its section 11) is entered in `docs/remaining_work.md`. Before it, `docs/sql-server-plan.md`, written on 3 December 2026 and built on 4 December (a TCP server for SQL clients over `db::sql`, in a crate of its own, `server/`, its profiles in the database, with large values streamed in and out, several statements sent as one request and a running one stopped), its ten steps, its twenty-two assumptions settled by the user, all as written but 18 (a batch that fails leaves its transaction open); its gate 1 kept `rustls` and `ring` with `server/` in a workspace of its own, its gate 6 set no limit on an upload's length, and its gate 9 kept every default; what it leaves (its section 14) is entered in `docs/remaining_work.md`, section 5. Before it, `docs/sql-stop-plan.md`, written and built on 4 December 2026 (a running statement stopped from another thread by a flag the tree and the executor look at, and limits on the memory its rows take and on its result, `sql::execute_with`; a write stopped part way ends its transaction, the user's decision, and any data model can use the flag), its four steps, its nine assumptions confirmed by the user as written; what it leaves (its section 11) is entered in `docs/remaining_work.md`, section 5. Before it, `docs/sql-alter-table-plan.md`, written on 2 December 2026 and built by 3 December (`ALTER TABLE ... ADD [COLUMN]` and `DROP [COLUMN]` through the SQL layer, one call each on `tables`' `add_column` and `drop_column`, a `DEFAULT` on `ADD` the column's fill value for the rows before it and not a default, the two `RENAME`s still refused), its three steps, its ten assumptions all confirmed by the user as written (1, 2, 3 and 8 each put with its other choices, the renames left, `DEFAULT` as the fill alone, `CREATE TABLE`'s `DEFAULT` left, the script tests in the folders there are; the other six together); what it leaves (its section 15) is entered in `docs/remaining_work.md`, section 5. Before that, `docs/sql-new-reads-plan.md`, stage 8 of the order in `docs/remaining_work.md`, section 8, the last of its stages (new reads: a held table keyed by the columns it is joined on, a value known from the outer row as a lookup's value and a key's, lookups kept by their values and read a batch at a time, `count`, `min` and `max` and a grouping by hops from an index, several indexes for one table, an index read past a first column, only the columns a block names, and an index read alone as far as its slots allow, behind `Choices::new_reads`), written on 1 December 2026 and built every step by 2 December, its twenty-two assumptions settled as written (1, 2, 11 and 12 confirmed directly by the user); its gate 1 (2 December, after part eight A) kept sections 4 to 6 with `KEY`, `KEPT` and `KEPT_FROM`, kept a lookup only on known values (statistics or a unique index), widened stage 6's rule with the set keyed (`NewReads::rule_keyed`) and left `docs/sql-rule14-items-plan.md` unbuilt; its gate 2 (2 December, after part eight B) kept sections 7 and 9 to 14, `SLOT` in every read of an index, set `BATCH_ROWS` to 4,096 and batched only a lookup of one row a value (`BATCH_ONE_ROW`), priced a hop's search at `HOP_SEARCH`, offered a skip's trial where the read costs no less than the scan, and priced a `LIKE` from the outer row at `OUTER_STEM`. What it leaves (its section 22, the gates' and the review's) is entered in `docs/remaining_work.md`, section 8, "What stage 8 leaves". Then `docs/sql-ordered-reads-plan.md`, stage 7 of the order in `docs/remaining_work.md`, section 8 (an order read, not sorted: a join and a chain past its first table, a made read, an index that holds the first keys, a read that gives up carrying on, a compound's arms, a grouping and its groups read backwards, and stage 6's rule 14 lifted), written on 30 November 2026 and built every step by 1 December, its twenty assumptions confirmed by the user as written; its gate 1 kept every section and heuristic, and its gate 2 (1 December, after part seven B on the laptop server) kept sections 7, 11, 12 and 13, lowered `OUT_OF_ORDER` to 2 from 1,000,000 rows, weighed a grouping on a guessed group length against the bar itself (`ON_A_GUESS_GROUPED`), and asked a select item's subquery of rule 14's block with the window's rows (never made a join where the block sorts whatever, but in a `SELECT DISTINCT`, which makes its items for every row). What it leaves (its section 21 and the gates') is entered in `docs/remaining_work.md`, section 8, "What stage 7 leaves". And before those, `docs/sql-heuristics-plan.md`, after stage 6 (`docs/sql-subquery-joins-plan.md`) and stage 5's three plans. Each plan's Implementation notes give its steps, gates and the user's decisions.

The other plans in `docs/` (the `*-plan.md` files) are built, all their steps and tidy-ups included, except the block cache of `docs/service-throughput-plan.md` (its step 5 left it out). Each lists in its own sections what it leaves for later, and its Implementation notes give each step's report, the choices it left open, the user's decisions and the deliberate breaks.
