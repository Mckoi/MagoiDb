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
- **Writing application code that uses the database as a client**, through a data model's handle (`db::model::named`, or `db::model::tables` for tables of rows) and `db::magoi`: read `docs/client/introduction.md` first, then `transactions.md` and `merge-functions.md` beside it, `collections.md` for the collection classes of `db::collections` (lists, sets and maps, each in one record), which are built on `db::magoi`, `tables.md` for the table model, and `sql.md` for the SQL layer, `db::sql`, which runs schema statements, queries (joins of several tables among them: a comma, `CROSS JOIN`, `JOIN`, `LEFT JOIN` and `RIGHT JOIN`) and `INSERT`, `UPDATE` and `DELETE`, with typed expressions (seventeen scalar functions and `LIKE` among them), the five aggregates, `GROUP BY`, `HAVING` and `SELECT DISTINCT`, `ORDER BY`, `LIMIT` and `OFFSET`, read through an index where the `WHERE` answers one (a `LIKE` pattern's stem among what it answers) or an index holds the order, on a `tables` transaction. The guide stands on its own. Of the Architecture section below and the files it points to, client work needs none; "Client API" (`.claude/rules/magoi.md`), "Collections" (`.claude/rules/collections.md`), "Data models" (`.claude/rules/model.md`), "The table model" (`.claude/rules/tables.md`) and "The SQL layer" (`.claude/rules/sql.md`) say where each call lives in the source, and the rustdoc in `src/model/named.rs`, `src/model/tables.rs`, `src/model/tables/`, `src/magoi.rs`, `src/magoi/`, `src/collections.rs`, `src/collections/`, `src/sql.rs` and `src/sql/` is the reference for each call. Where the guide and the code disagree, the code is right, and the guide is fixed (see `.claude/rules/client-guide.md`).

## Tech stack

- A Cargo workspace whose root package is `db`: a library and two binaries, `load` (the load tool, the `default-run`) and `admin` (the operator's tool: a directory's shape, and a reshape). Its other member is `sqlparse` (`sqlparse/`), the SQL parser, which `db::sql` uses.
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
- `.claude/rules/sql.md`: The SQL layer (`src/sql.rs`, `docs/sql-layer-plan.md`, `docs/sql-expressions-plan.md`, `docs/index-picking-plan.md`, `docs/sql-writes-plan.md`, `docs/sql-order-limit-plan.md`, `docs/sql-functions-plan.md`, `docs/sql-aggregates-plan.md`, `docs/sql-joins-plan.md`)
- `.claude/rules/collections.md`: Collections (`src/collections.rs`, `docs/collections-plan.md`)
- `.claude/rules/load-tool.md`: Load tool (`src/bin/load/`)
- `.claude/rules/sqltest.md`: The SQL test suite (`src/sqltest.rs`, `sqltests/`, `docs/sql-test-suite-plan.md`, `docs/sqltest.md`)
- `.claude/rules/sqlparse.md`: SQL parser, a crate of its own (`sqlparse/`, `docs/sqlparse.md`). It parses a query, a data statement (`INSERT`, `UPDATE`, `DELETE`), a schema statement (the five on tables and indexes, `CREATE VIEW`, `DROP VIEW`), or `COMMIT` or `ROLLBACK`, and names nothing in `db`. `db::sql` consumes its AST and runs four schema statements, a query (several tables joined by a comma, `CROSS JOIN`, `JOIN`, `LEFT JOIN` and `RIGHT JOIN` among them; `FULL JOIN` refused), and `INSERT`, `UPDATE` and `DELETE` on one table, with their expressions bound, typed and evaluated (calls of seventeen scalar functions and `LIKE` with `ESCAPE` among them, and the five aggregates in an aggregate query, with `GROUP BY`, `HAVING` and `SELECT DISTINCT`; `REGEXP` refused), and their `ORDER BY`, `LIMIT` and `OFFSET`, read through one index a `WHERE` answers or that holds the order, or by a scan; the other statements are refused.
- `.claude/rules/client-guide.md`: The client guide (`docs/client/`): what it leaves out, which of its files a change updates, how a snippet is checked, and five behaviours the runs showed (loaded with any file under `src/`)

Five rules from those files hold everywhere: the block store has no update operation, by design (a layer changes data by writing a new block and repointing its references to the new key; don't add `update` or in-place mutation); the B-tree never calls `free` (every flushed root stays readable); services never block, never read a clock and keep multi-message work as state, timed out in `tick`; a module names only modules below it (application → `sql` → `model` → `collections` → `magoi` → `partition` → `btree`), so nothing below a model checks a key or runs a transaction again; and a change to a public call, an error, a limit or a default that the client guide (`docs/client/`) describes updates the guide in the same piece of work.

### Plans not built yet

None. The plans in `docs/` (the `*-plan.md` files) are built, all their steps and tidy-ups included, except the block cache of `docs/service-throughput-plan.md` (its step 5 left it out). The last built, `docs/sql-joins-plan.md` (joins in `db::sql`, step 5 of the order in `docs/remaining_work.md`, section 7: `FROM` as a flat list of sources, the joined row the sources' columns side by side in the order written, the order of the loops chosen by an estimate from the tables' lengths with no table crossing an outer join and `CROSS JOIN` holding its order, each conjunct evaluated at its place in the loops, a later table held in memory up to `HOLD_BYTES` or looked up through an index whose ranges are made from each outer row, `LEFT JOIN` and `RIGHT JOIN` as groups filled with NULLs, and the tail, aggregates and `DISTINCT` over the joined rows), was built on 25 November 2026, every step; its step 8 measured `SEARCH` and `TRY` on the development PC and the laptop server, and at that step's gate the user set them at the measured 100 and 0.3 rows walked (26 November 2026), in place of the built 0 and 1. Before it, `docs/sql-aggregates-plan.md` (aggregates, `GROUP BY`, `HAVING` and `DISTINCT` in `db::sql`, step 4 of the order in `docs/remaining_work.md`, section 7: an aggregate query's group row, the columns of the row a group shows, its first or the one `min`'s or `max`'s, and then its aggregates; the rows under a grouping read in row id order by any access; an alias found in a `GROUP BY`, a `HAVING` and inside a sort key, a column first; seven of its assumptions decided as SQLite has it), was built on 25 November 2026, every step; no step had a gate for the user. The depth test passes on 448 and 416 KiB; on 384 KiB the derived `Clone` of a plan into which an alias copies a tall expression overflows, which only the test calls. The one before it, `docs/sql-functions-plan.md` (functions and `LIKE` in `db::sql`, step 3 of the order in `docs/remaining_work.md`, section 7: a table of seventeen scalar functions, the aggregates' names and types settled and still refused, `LIKE` with `ESCAPE` matched by a collation, and a constant pattern's stem read through an index by two calls new in `tables::Collations`, `compare_text` and an end function, the `LIKE` kept in the filter), was built on 25 November 2026, every step; no step had a gate for the user, and its seventeen assumptions were confirmed as written before it was built. Before it, `docs/sql-order-limit-plan.md` (`ORDER BY`, `LIMIT` and `OFFSET` in `db::sql`, on a query and on an `UPDATE` and a `DELETE`: a sort by the order an index keeps, a window settled when the plan is made, a `LIMIT` alone in row id order, and with a `LIMIT` an index that holds the order read in it, forwards or by `tables::Tx::index_range_rev`, new with `collections::FixedList::range_rev`, under a budget of `n / WALK_FACTOR` rows read by id), was built on 25 November 2026, every step; at its step 4 gate the user kept the budget at `n / WALK_FACTOR`. Before it, `docs/sql-writes-plan.md` (`INSERT`, `UPDATE` and `DELETE` in `db::sql`, gathered and applied by three batch calls new in `tables`, `insert_rows`, `update_rows` and `delete_rows`, each checked whole, its unique keys as the statement leaves the table; `@changed` in the script files, and their setups written with `INSERT`), passed its step 1 gate as built, by the user's decision of 25 November 2026. Before it, `docs/single-server-plan.md` (the shapes and `LocalConfig::single()`, the shape file, a growing pause while a partition has no primary, a flush that waits for one sync through `BlockStore::write_linked`, and the reshape with `admin` and `docs/operations.md`), kept the preset's three settings at their defaults at its step 2 gate and `write_linked` at its step 4 gate, both by the user's decision. Before it, `docs/sync-thread-plan.md` (a sync thread for each service, so that it goes on handling frames while its files are synced), missed its step 4 gate, so `RunSettings::sync_thread` is off by default; its step 5 (the lookup service and the partition server syncing through jobs too) was kept, by the user's decision. Each lists in its own sections what it leaves for later, and its Implementation notes give each step's report, the choices it left open, the user's decisions and the deliberate breaks.
