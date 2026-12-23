# AGENTS.md

This file provides guidance to coding agents when working with code in this repository.

## Rules

- Never run `git commit` (or anything else that creates commits, such as amend, merge or rebase). The user makes all commits. Leave changes in the working tree.

## Writing comments and documents

These rules apply to code comments, rustdoc, plans, rules files and every other document. Write for a programmer who knows databases but has not read the plans.

- Say what the thing is or does first, then why. Leave out the history.
- Use full sentences with a subject and a verb, and put one idea in each.
- Use at most one short parenthesis in a sentence. Give an exception a sentence of its own.
- Prefer the standard database term. If we need a term of our own, define it where a file first uses it.
- A comment must make sense without opening a plan. If it links to a plan, put the link last.
- In a comment, give only the number that explains the choice. Put the other measurements in the plan, in a table.
- Put dates, gates, reviews and the story of a decision in the plan's Status line and Implementation notes. A rules file or a comment may say that the user decided something, in a few words.
- Start a plan with the problem, the proposed change and the decisions needed from the user.
- Much of the older text in this repository breaks these rules. Do not copy its style.
- Before finishing, reread new text as someone who has not seen it before, and rewrite any sentence that needs a second reading.

## Project

An experimental project for exploring data structures suited to database storage, written in Rust. It is meant for exploration and learning, not as a production database.

Nothing is deployed, so compatibility between versions is not kept (the user, 19 November 2026): a file format, wire message or encoding is changed in place, with no reader for the old one and no migration.

A system runs in one process in a *shape*: block servers, partition servers, copies of each block and members of each partition (`magoidb::engine::Shape`). `LocalConfig::default()` is three of each, `LocalConfig::single()` one of each; a directory records its shape in `magoi.shape`, and only a reshape of the stopped system into a new directory (`admin reshape`, `docs/operators/operations.md`) changes it.

## Five kinds of work

- **Working on the database itself** (its services, data structures, tests and plans): this file, then the plan in `docs/` for the area. Running a system (its shape, backups, promoting and demoting): `docs/operators/operations.md`, and the SQL server: `docs/operators/sql-server.md`. They are the operator's documents, which are not part of the client guide.
- **Writing a data model**: a partition type with its own API and merge function, built on the model library `magoidb::model` (`src/model.rs`, `src/model/`), with `magoidb::model::named` as the worked example. Read `docs/client/merge-functions.md` (writing a model with the library), then `.claude/rules/model.md` and the rustdoc in `src/model/`. A model owns its key layout and its rules; nothing below it checks a key or runs a transaction again. `docs/data-model-plan.md` is the design, and its Implementation notes say where the code departs from it.
- **Writing a client of the SQL server**, in any language: `docs/client-implementors/sql-protocol.md`, which stands on its own, and the vectors in `server/vectors/`. That directory is for implementors of clients; the guide in `docs/client/` is for application code.
- **Writing JavaScript application code** that uses the database through the SQL server, on Node: `clients/js/README.md` alone, the guide of the library `magoidb` (`clients/js/`), which stands on its own. Working on the library itself: `.claude/rules/js-client.md` and `docs/js-client-plan.md`.
- **Writing application code that uses the database as a client**, through a data model's handle (`magoidb::model::named`, or `magoidb::model::tables` for tables of rows) and `magoidb::engine`: read `docs/client/introduction.md` first, then `transactions.md` and `merge-functions.md` beside it, `collections.md` for the collection classes of `magoidb::collections` (lists, sets and maps, each in one record), which are built on `magoidb::engine`, `tables.md` for the table model, and `sql.md` for the SQL layer, `magoidb::sql`, which runs SQL on a `tables` transaction. The guide stands on its own. Of the Architecture section below and the files it points to, client work needs none; "Client API" (`.claude/rules/engine.md`), "Collections" (`.claude/rules/collections.md`), "Data models" (`.claude/rules/model.md`), "The table model" (`.claude/rules/tables.md`) and "The SQL layer" (`.claude/rules/sql.md`) say where each call lives in the source, and the rustdoc in `src/model/named.rs`, `src/model/tables.rs`, `src/model/tables/`, `src/engine.rs`, `src/engine/`, `src/collections.rs`, `src/collections/`, `src/sql.rs` and `src/sql/` is the reference for each call. Where the guide and the code disagree, the code is right, and the guide is fixed (see `.claude/rules/client-guide.md`).

## Tech stack

- Dependencies are local: workspace members, each with no dependencies of its own. Nothing comes from crates.io, but in `server/`, the TCP server for SQL clients, a workspace of its own that takes `rustls` and `ring` (the user's decision). The JavaScript library in `clients/js/` takes `typescript` and `@types/node` from npm as development dependencies alone, and has no runtime dependency (the user's decision).
- The data structures belong in the library and are exercised mainly through tests (`cargo test`); `cargo run --release` runs the load tool

## Test layout

- A module's tests live in `<module>/tests.rs`, not in an inline `mod tests { ... }` block, unless they are short (up to about 150 lines).
- Once they need more than one file, `tests.rs` holds only the `//!` line and `mod` lines, as `src/btree/tests.rs` does. The shared helpers go in `tests/support.rs`, marked `pub(super)`, and each topic gets a file of its own. A helper only one topic uses stays in that topic's file. A topic file has its own `use` lines and imports the helpers by name (`use super::support::{...};`). Most import the module under test by name, as btree's do; some import it by glob (`use crate::block_server::*;`).
- The crate-root `cluster_tests` and `partition_tests` (tests that span services) are laid out the same way, in `src/cluster_tests.rs` with `src/cluster_tests/`, and likewise for `partition_tests`.
- Helpers that tests of several modules share go in `src/test_support.rs`.
- SQL tests written as script files go in `sqltests/<folder>/<name>.sqltest` (`docs/sqltest.md` is the format), run by the crate-root test-only module `sqltest` (`src/sqltest.rs` with `src/sqltest/`), one test function a folder. The Rust tests of `src/sql/tests/` stay for what a script cannot hold. The `sql` binary is run as a process by `tests/sql_shell.rs`.
- Moving a test into a topic file changes its path (for example, `block_server::tests::writes::writes_read_back`), so filter by test name or module name, not by the full old path.

## Commands

The root `Cargo.toml` lists both members as `default-members`, so `cargo test` and `cargo clippy` run both crates. Add `-p magoidb` or `-p sqlparse` for one.

```bash
cargo run --release -- all          # the load tool: every scenario on a real cluster (--help lists them)
cargo run --release --bin admin -- shape DIR   # a system's shape; also: reshape SOURCE TARGET --servers N
cargo run --release --bin sql -- DIR "SELECT ..."   # SQL on the system in DIR, made if new; EXPLAIN shows a plan; with no statement, a shell (\help)
cargo test                          # all tests (unit tests and doc tests)
cargo test -p magoidb sqltest            # the SQL test files (SQLTEST=<text> narrows, SQLTEST_BLESS=1 blesses)
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

The server is a workspace of its own, which none of these build. In `server/`:

```bash
cargo run --release -- DIR          # serves SQL on the system in DIR over TCP (docs/operators/sql-server.md)
cargo test                          # and clippy and fmt, as above
```

The JavaScript library is a package of its own, which none of these build either. In `clients/js/` (Node 22 or later; its tests against `magoidb-server` need it built in `server/` with `cargo build --release`, or named by `MAGOIDB_SERVER`):

```bash
npm install                         # typescript and @types/node, its only development dependencies
npm run build                       # tsc, strict: the only check (no formatter or linter)
npm test                            # builds, then every test (npm run test:unit: those that need no magoidb-server)
npm run measure                     # step 8's measurements of docs/js-client-plan.md, by hand
```

## Architecture

Each area has a description in a file of its own under `.claude/rules/`, which Claude Code loads when a session works with that area's files (the `paths` list at the top of each). Read the area's file before planning work in it, or when a question needs it. Where a plan says to update "the Architecture section of `AGENTS.md`", that means these files as well as this section.

- `.claude/rules/block-store.md`: Block store, the lowest layer (`src/block_store.rs`, `src/block_store/`)
- `.claude/rules/btree.md`: Record B*-tree (`src/btree.rs`, `docs/btree-plan.md`)
- `.claude/rules/block-services.md`: Block services (`wire`, `transport`, `service`, `host`, `block_server`, `lookup`, `block_store/cluster.rs`, `test_support`, `cluster_tests`; `docs/block-services-plan.md`)
- `.claude/rules/partition.md`: Partition service (`src/partition.rs`, `docs/partition-service-plan.md`)
- `.claude/rules/reclaim.md`: The sweeper, which finds the space no version uses (`src/reclaim.rs`, `docs/reclaim-space-plan.md`)
- `.claude/rules/engine.md`: Client API, the tree transaction, shapes and the reshape (`src/engine.rs`, `src/bin/admin.rs`, `docs/client-api-plan.md`, `docs/operators/operations.md`)
- `.claude/rules/model.md`: Data models (`src/model.rs`, `docs/data-model-plan.md`)
- `.claude/rules/tables.md`: The table model (`src/model/tables.rs`, `docs/table-model-plan.md`)
- `.claude/rules/sql.md`: The SQL layer (`src/sql.rs`, `src/bin/sql.rs`, `docs/sql-layer-plan.md`, `docs/sql-expressions-plan.md`, `docs/index-picking-plan.md`, `docs/sql-writes-plan.md`, `docs/sql-order-limit-plan.md`, `docs/sql-functions-plan.md`, `docs/sql-aggregates-plan.md`, `docs/sql-joins-plan.md`, `docs/sql-subqueries-plan.md`, `docs/sql-quantified-plan.md`, `docs/sql-row-values-plan.md`, `docs/sql-union-plan.md`, `docs/sql-explain-plan.md`, `docs/sql-conditions-plan.md`, `docs/sql-planner-form-plan.md`, `docs/sql-proofs-plan.md`, `docs/sql-from-merge-plan.md`, `docs/sql-estimate-plan.md`, `docs/sql-counts-plan.md`, `docs/sql-statistics-plan.md`, `docs/sql-subquery-joins-plan.md`, `docs/sql-heuristics-plan.md`, `docs/sql-ordered-reads-plan.md`, `docs/sql-rule14-items-plan.md`, `docs/sql-new-reads-plan.md`, `docs/sql-alter-table-plan.md`, `docs/sql-stop-plan.md`, `docs/sql-filter-order-plan.md`, `docs/sql-in-list-plan.md`, `docs/sql-from-rows-plan.md`)
- `.claude/rules/collections.md`: Collections (`src/collections.rs`, `docs/collections-plan.md`)
- `.claude/rules/load-tool.md`: Load tool (`src/bin/load/`)
- `.claude/rules/sqltest.md`: The SQL test suite (`src/sqltest.rs`, `sqltests/`, `docs/sql-test-suite-plan.md`, `docs/sqltest.md`)
- `.claude/rules/server.md`: The SQL server, a workspace of its own (`server/`, `docs/sql-server-plan.md`, `docs/client-implementors/sql-protocol.md`), which the root's commands do not build: build it after a change to a public item of `magoidb`
- `.claude/rules/sqlparse.md`: SQL parser, a crate of its own (`sqlparse/`, `docs/sqlparse.md`), which names nothing in `magoidb`; `magoidb::sql` consumes its AST.
- `.claude/rules/js-client.md`: The JavaScript library, a package of its own (`clients/js/`, `docs/js-client-plan.md`), which none of the cargo commands build: its vectors' test fails until a change to a message reaches it
- `.claude/rules/client-guide.md`: The client guide (`docs/client/`): what it leaves out, which of its files a change updates, how a snippet is checked, and five behaviours the runs showed (loaded with any file under `src/`)

Five rules from those files hold everywhere: the block store has no update operation, by design (a layer changes data by writing a new block and repointing its references to the new key; don't add `update` or in-place mutation); the B-tree never calls `free` (every flushed root stays readable); services never block, never read a clock and keep multi-message work as state, timed out in `tick`; a module names only modules below it (application → `sql` → `model` → `collections` → `engine` → `reclaim` → `partition` → `btree`), so nothing below a model checks a key or runs a transaction again; and a change to a public call, an error, a limit or a default that the client guide (`docs/client/`) describes updates the guide in the same piece of work.

### Plans not built yet

- `docs/reclaim-space-plan.md` deletes blocks that no kept version of a partition uses. Steps 1 and 2 of its 8 steps are built: the sweeper reports what space is unused, and nothing is deleted yet. Two of the rules above hold until its steps 5 and 6 are built: the B-tree never calls `free`, and every flushed root stays readable.

Every other `*-plan.md` file in `docs/` is built, except for one part: the block cache of `docs/service-throughput-plan.md`.

When a plan is finished, remove it from this list and add a short entry to `docs/plan-history.md`. Do not describe built plans here, because this file is loaded into every session.
