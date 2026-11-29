# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Rules

- Never run `git commit` (or anything else that creates commits, such as amend, merge or rebase). The user makes all commits. Leave changes in the working tree.

## Project

An experimental project for exploring data structures suited to database storage, written in Rust. It is meant for exploration and learning, not as a production database.

Nothing is deployed, so compatibility between versions is not kept (the user, 19 November 2026): a file format, wire message or encoding is changed in place, with no reader for the old one and no migration.

A system runs in one process in a *shape*: block servers, partition servers, copies of each block and members of each partition (`db::magoi::Shape`). `LocalConfig::default()` is three of each, `LocalConfig::single()` one of each; a directory records its shape in `magoi.shape`, and only a reshape of the stopped system into a new directory (`admin reshape`, `docs/operations.md`) changes it.

## Three kinds of work

- **Working on the database itself** (its services, data structures, tests and plans): this file, then the plan in `docs/` for the area. Running a system (its shape, backups, promoting and demoting): `docs/operations.md`, the operator's document, which is not part of the client guide.
- **Writing a data model**: a partition type with its own API and merge function, built on the model library `db::model` (`src/model.rs`, `src/model/`), with `db::model::named` as the worked example. Read `docs/client/merge-functions.md` (writing a model with the library), then `.claude/rules/model.md` and the rustdoc in `src/model/`. A model owns its key layout and its rules; nothing below it checks a key or runs a transaction again. `docs/data-model-plan.md` is the design, and its Implementation notes say where the code departs from it.
- **Writing application code that uses the database as a client**, through a data model's handle (`db::model::named`, or `db::model::tables` for tables of rows) and `db::magoi`: read `docs/client/introduction.md` first, then `transactions.md` and `merge-functions.md` beside it, `collections.md` for the collection classes of `db::collections` (lists, sets and maps, each in one record), which are built on `db::magoi`, `tables.md` for the table model, and `sql.md` for the SQL layer, `db::sql`, which runs SQL on a `tables` transaction. The guide stands on its own. Of the Architecture section below and the files it points to, client work needs none; "Client API" (`.claude/rules/magoi.md`), "Collections" (`.claude/rules/collections.md`), "Data models" (`.claude/rules/model.md`), "The table model" (`.claude/rules/tables.md`) and "The SQL layer" (`.claude/rules/sql.md`) say where each call lives in the source, and the rustdoc in `src/model/named.rs`, `src/model/tables.rs`, `src/model/tables/`, `src/magoi.rs`, `src/magoi/`, `src/collections.rs`, `src/collections/`, `src/sql.rs` and `src/sql/` is the reference for each call. Where the guide and the code disagree, the code is right, and the guide is fixed (see `.claude/rules/client-guide.md`).

## Tech stack

- Dependencies are local: workspace members, each with no dependencies of its own. Nothing comes from crates.io.
- The data structures belong in the library and are exercised mainly through tests (`cargo test`); `cargo run --release` runs the load tool

## Test layout

- A module's tests live in `<module>/tests.rs`, not in an inline `mod tests { ... }` block, unless they are short (up to about 150 lines).
- Once they need more than one file, `tests.rs` holds only the `//!` line and `mod` lines, as `src/btree/tests.rs` does. The shared helpers go in `tests/support.rs`, marked `pub(super)`, and each topic gets a file of its own. A helper only one topic uses stays in that topic's file. A topic file has its own `use` lines and imports the helpers by name (`use super::support::{...};`). Most import the module under test by name, as btree's do; some import it by glob (`use crate::block_server::*;`).
- The crate-root `cluster_tests` and `partition_tests` (tests that span services) are laid out the same way, in `src/cluster_tests.rs` with `src/cluster_tests/`, and likewise for `partition_tests`.
- Helpers that tests of several modules share go in `src/test_support.rs`.
- SQL tests written as script files go in `sqltests/<folder>/<name>.sqltest` (`docs/sqltest.md` is the format), run by the crate-root test-only module `sqltest` (`src/sqltest.rs` with `src/sqltest/`), one test function a folder. The Rust tests of `src/sql/tests/` stay for what a script cannot hold.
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

## Architecture

Each area has a description in a file of its own under `.claude/rules/`, which Claude Code loads when a session works with that area's files (the `paths` list at the top of each). Read the area's file before planning work in it, or when a question needs it. Where a plan says to update "the Architecture section of `CLAUDE.md`", that means these files as well as this section.

- `.claude/rules/block-store.md`: Block store, the lowest layer (`src/block_store.rs`, `src/block_store/`)
- `.claude/rules/btree.md`: Record B*-tree (`src/btree.rs`, `docs/btree-plan.md`)
- `.claude/rules/block-services.md`: Block services (`wire`, `transport`, `service`, `host`, `block_server`, `lookup`, `block_store/cluster.rs`, `test_support`, `cluster_tests`; `docs/block-services-plan.md`)
- `.claude/rules/partition.md`: Partition service (`src/partition.rs`, `docs/partition-service-plan.md`)
- `.claude/rules/magoi.md`: Client API, the tree transaction, shapes and the reshape (`src/magoi.rs`, `src/bin/admin.rs`, `docs/client-api-plan.md`, `docs/operations.md`)
- `.claude/rules/model.md`: Data models (`src/model.rs`, `docs/data-model-plan.md`)
- `.claude/rules/tables.md`: The table model (`src/model/tables.rs`, `docs/table-model-plan.md`)
- `.claude/rules/sql.md`: The SQL layer (`src/sql.rs`, `src/bin/sql.rs`, `docs/sql-layer-plan.md`, `docs/sql-expressions-plan.md`, `docs/index-picking-plan.md`, `docs/sql-writes-plan.md`, `docs/sql-order-limit-plan.md`, `docs/sql-functions-plan.md`, `docs/sql-aggregates-plan.md`, `docs/sql-joins-plan.md`, `docs/sql-subqueries-plan.md`, `docs/sql-quantified-plan.md`, `docs/sql-row-values-plan.md`, `docs/sql-union-plan.md`, `docs/sql-explain-plan.md`, `docs/sql-conditions-plan.md`, `docs/sql-planner-form-plan.md`, `docs/sql-proofs-plan.md`, `docs/sql-from-merge-plan.md`, `docs/sql-estimate-plan.md`)
- `.claude/rules/collections.md`: Collections (`src/collections.rs`, `docs/collections-plan.md`)
- `.claude/rules/load-tool.md`: Load tool (`src/bin/load/`)
- `.claude/rules/sqltest.md`: The SQL test suite (`src/sqltest.rs`, `sqltests/`, `docs/sql-test-suite-plan.md`, `docs/sqltest.md`)
- `.claude/rules/sqlparse.md`: SQL parser, a crate of its own (`sqlparse/`, `docs/sqlparse.md`), which names nothing in `db`; `db::sql` consumes its AST.
- `.claude/rules/client-guide.md`: The client guide (`docs/client/`): what it leaves out, which of its files a change updates, how a snippet is checked, and five behaviours the runs showed (loaded with any file under `src/`)

Five rules from those files hold everywhere: the block store has no update operation, by design (a layer changes data by writing a new block and repointing its references to the new key; don't add `update` or in-place mutation); the B-tree never calls `free` (every flushed root stays readable); services never block, never read a clock and keep multi-message work as state, timed out in `tick`; a module names only modules below it (application → `sql` → `model` → `collections` → `magoi` → `partition` → `btree`), so nothing below a model checks a key or runs a transaction again; and a change to a public call, an error, a limit or a default that the client guide (`docs/client/`) describes updates the guide in the same piece of work.

### Plans not built yet

Two plans of stage 5 of the order in `docs/remaining_work.md`, section 8 (numbers for the planner), are not built whole (28 November 2026): `docs/sql-counts-plan.md`, of which steps 1 and 2 are built (`tables::Tx::index_count`, the load tool's `sql-costs`, and its gate: `WALK_FACTOR`, and with it `BY_ID`, set at 64 from the measurement on the laptop server, `SEARCH` kept at 100, `COUNTED_ROWS` 1,000 and `COUNTED_RANGES` 8, the user's decisions that day) and steps 3 to 8 are not (a count of a range read when a plan is made on a table of at least `COUNTED_ROWS` rows; an index picked by cost, one pick carried through the estimate and the plan; the `WHERE`'s index weighed against one that holds the order; the choices measured by `sql-costs`' part two; gates at step 6); and `docs/sql-statistics-plan.md`, nothing built (statistics kept in `tables`, a record a table written by `Tx::analyze` alone and merged without ever refusing a commit, gathered by `ANALYZE`, shown by `system.statistics` and read by the planner in place of its guesses; six steps, a gate at step 4). The user decided that the stage is three plans built in this order: the counts plan's steps 1 and 2, then the estimate plan whole, then the counts plan's steps 3 to 8, then the statistics plan; every assumption of the three is answered (`docs/remaining_work.md`, section 3). The last built (28 November 2026) is `docs/sql-estimate-plan.md`, stage 5's first plan, every step: an estimate of any query kept in its plan (`plan/estimate.rs`: `Estimate`, boxed in a node as a `Note`), made from the lengths a gather reads (`plan/numbers.rs`) by an estimate that reads nothing; every subquery's block estimated, a statement's own under `EXPLAIN ESTIMATE` alone, so a statement of one table still reads nothing when planned; a subquery in `FROM` that stays, a compound and a set sized by their estimates (`SET_VALUES` gone); a conjunct that runs a correlated subquery costing a run for each row that reaches it; `EXPLAIN ESTIMATE` writing an `estimate:` line under each read and block, `EXPLAIN` unchanged. Its two gates (step 2: two plans of the suite moved by a subquery in `FROM` sized by its estimate; step 3: none) are in its Implementation notes, its rules kept as built by the user the same day. Before it, `docs/sql-from-merge-plan.md`, stage 4: a subquery in `FROM` merged into the query around it where it is one plain block, and conditions carried into one that stays, every step; and before that the proofs plan, stage 3, and stages 1 and 2, `docs/sql-conditions-plan.md` and `docs/sql-planner-form-plan.md`.

The other plans in `docs/` (the `*-plan.md` files) are built, all their steps and tidy-ups included, except the block cache of `docs/service-throughput-plan.md` (its step 5 left it out). Each lists in its own sections what it leaves for later, and its Implementation notes give each step's report, the choices it left open, the user's decisions and the deliberate breaks.
