# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Rules

- Never run `git commit` (or anything else that creates commits, such as amend, merge or rebase). The user makes all commits. Leave changes in the working tree.

## Project

An experimental project for exploring data structures suited to database storage, written in Rust. It is meant for exploration and learning, not as a production database.

Nothing is deployed, so compatibility between versions is not kept (the user, 19 November 2026): a file format, wire message or encoding is changed in place, with no reader for the old one and no migration.

## Three kinds of work

- **Working on the database itself** (its services, data structures, tests and plans): this file, then the plan in `docs/` for the area.
- **Writing a data model**: a partition type with its own API and merge function, built on the model library `db::model` (`src/model.rs`, `src/model/`), with `db::model::named` as the worked example. Read `docs/client/merge-functions.md` (writing a model with the library), then `.claude/rules/model.md` and the rustdoc in `src/model/`. A model owns its key layout and its rules; nothing below it checks a key or runs a transaction again. `docs/data-model-plan.md` is the design, and its Implementation notes say where the code departs from it.
- **Writing application code that uses the database as a client**, through a data model's handle (`db::model::named`, or `db::model::tables` for tables of rows) and `db::magoi`: read `docs/client/introduction.md` first, then `transactions.md` and `merge-functions.md` beside it, `collections.md` for the collection classes of `db::collections` (lists, sets and maps, each in one record), which are built on `db::magoi`, `tables.md` for the table model, and `sql.md` for the SQL layer, `db::sql`, which runs schema statements and reads the schema as rows on a `tables` transaction. The guide stands on its own. Of the Architecture section below and the files it points to, client work needs none; "Client API" (`.claude/rules/magoi.md`), "Collections" (`.claude/rules/collections.md`), "Data models" (`.claude/rules/model.md`), "The table model" (`.claude/rules/tables.md`) and "The SQL layer" (`.claude/rules/sql.md`) say where each call lives in the source, and the rustdoc in `src/model/named.rs`, `src/model/tables.rs`, `src/model/tables/`, `src/magoi.rs`, `src/magoi/`, `src/collections.rs`, `src/collections/`, `src/sql.rs` and `src/sql/` is the reference for each call. Where the guide and the code disagree, the code is right, and the guide is fixed (see "Client guide" below).

## Tech stack

- A Cargo workspace whose root package is `db`: a library and a binary, `load` (the load tool). Its other member is `sqlparse` (`sqlparse/`), the SQL parser, which `db::sql` uses.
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
cargo test                          # all tests (unit tests and doc tests)
cargo test -p db sqltest            # the SQL test files (SQLTEST=<text> narrows, SQLTEST_BLESS=1 blesses)
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

## Architecture

Each area below the index has a description in a file of its own under `.claude/rules/`, which Claude Code loads when a session works with that area's files (the `paths` list at the top of each). Read the area's file before planning work in it, or when a question needs it. Where a plan says to update "the Architecture section of `CLAUDE.md`", that means these files as well as the sections below.

- `.claude/rules/btree.md`: Record B*-tree (`src/btree.rs`, `docs/btree-plan.md`)
- `.claude/rules/block-services.md`: Block services (`wire`, `transport`, `service`, `host`, `block_server`, `lookup`, `block_store/cluster.rs`, `test_support`, `cluster_tests`; `docs/block-services-plan.md`)
- `.claude/rules/partition.md`: Partition service (`src/partition.rs`, `docs/partition-service-plan.md`)
- `.claude/rules/magoi.md`: Client API, the tree transaction (`src/magoi.rs`, `docs/client-api-plan.md`)
- `.claude/rules/model.md`: Data models (`src/model.rs`, `docs/data-model-plan.md`)
- `.claude/rules/tables.md`: The table model (`src/model/tables.rs`, `docs/table-model-plan.md`)
- `.claude/rules/sql.md`: The SQL layer (`src/sql.rs`, `docs/sql-layer-plan.md`)
- `.claude/rules/collections.md`: Collections (`src/collections.rs`, `docs/collections-plan.md`)
- `.claude/rules/load-tool.md`: Load tool (`src/bin/load/`)
- `.claude/rules/sqltest.md`: The SQL test suite (`src/sqltest.rs`, `sqltests/`, `docs/sql-test-suite-plan.md`, `docs/sqltest.md`)
- `.claude/rules/sqlparse.md`: SQL parser, a crate of its own (`sqlparse/`, `docs/sqlparse.md`). It parses a query, a data statement (`INSERT`, `UPDATE`, `DELETE`), a schema statement (the five on tables and indexes, `CREATE VIEW`, `DROP VIEW`), or `COMMIT` or `ROLLBACK`, and names nothing in `db`. `db::sql` consumes its AST and runs four schema statements and one form of query; a query planner, and the calls on `tables` for the other statements, are not built.

Three rules from those files hold everywhere: the B-tree never calls `free` (every flushed root stays readable); services never block, never read a clock and keep multi-message work as state, timed out in `tick`; and a module names only modules below it (application → `sql` → `model` → `collections` → `magoi` → `partition` → `btree`), so nothing below a model checks a key or runs a transaction again.

### Block store (`src/block_store.rs`)

The lowest layer. It stores immutable blocks of bytes behind the `BlockStore` trait. Its operations today:

- `write(bytes) -> BlockKey`: stores a new block
- `read(key) -> Vec<u8>`: returns a copy of a block's bytes
- `free(key)`: releases the whole block for reclaiming
- `write_many(blocks) -> Vec<Result<BlockKey>>`: several writes, one result per block, in order. After a block fails, blocks not yet started get the same error; blocks already under way keep their own results, so an `Ok` can follow an `Err`. The default loops over `write`.

Requirements set by the user:

- Keys are 128-bit. The trait is not limited to `write`, `read` and `free`: operations can be added when a layer needs them, as `write_many` was (`docs/service-throughput-plan.md`, section 7).
- **No update operation, by design.** Higher layers change data by writing a new block and repointing their references to the new key. Don't add `update` or in-place mutation.
- Blocks live in main memory for now. Later backends may load them from other sources, such as disk.

First-iteration choices, open to change as the user's design develops:

- `BlockKey` is opaque and unique per write. It comes from a counter, isn't derived from the content (identical bytes get different keys), and encodes no storage location. Keys are unique only within one store, and a freed key is never reissued.
- `read` returns an owned copy (`Vec<u8>`), not a borrowed slice, so a disk backend can implement it.
- Every operation returns `Result<_, BlockStoreError>`, because future backends can fail on any of them.
- Single-threaded: `write` and `free` take `&mut self`.
- The trait has no generic methods, so it can be used as `dyn BlockStore`.

Backends live in `src/block_store/`. `MemoryBlockStore` (`memory.rs`) keeps blocks in a `HashMap<BlockKey, Box<[u8]>>`, with keys from an increasing counter. The plan is to add other backends later, such as disk, behind the same trait.

### Client guide (`docs/client/`)

The guide for agents writing application code against the database, and for those writing a data model. Unlike the plans, which are history once built, it describes how things are and is kept current.

- `introduction.md`: the model (records, partitions, heads, transactions, merge functions, data models); what the design is for (snapshots that cost nothing, strong consistency inside one partition, more partitions for write throughput with nothing checked across them, and the type and the number of partitions as two separate settings); a quick start on the reference model's handle, with `model::registry()` in the config; a table of every call (the system, a partition, `named::Tx` and `named::View`, record handles, `Snapshot` and `Edit`, the bare tree transaction and why an application does not use it, errors and `named::Error::of`, and the four calls of `db::sql`); records and keys; choosing partitions and exactly what sharding gives up; what each type guarantees; what is not there; and the rules a client keeps.
- `transactions.md`: the pipeline from `named::begin` to the answer (the client's commit steps, the primary's checks in order, evaluation, the log and the majority), every outcome and rejection with what the caller does, a commit loop written from `model::Backoff` and `worth_another_attempt` (no layer runs a transaction again), a commit in doubt and `resume`, commits at the same time, and reading.
- `merge-functions.md`: what a merge function is and its three trees, `HeadOnly`, the reference model `named` (the record-level rules, the names and the replay, a two-client table, explicit appends and where they land, its write set, what it does not do), and writing a data model with the library: `Merge` and `At` and the borrow rule, record-level merges, the operation log and the coverage rule, `Stop`, the contract, `Model` and `model::register::<M>`, a worked model (counters, with a log, a replay and a violation, built from outside the crate), and `named` step by step.
- `collections.md`: `db::collections`: the model (one record a collection, descriptors, every read taking a `Snapshot` and every edit an `Edit`), the classes, the fixed-width and delimited layouts with the encodings and the entry limit, what a call costs, transactions and conflicts in a `named` partition, the composed index of strings, and what the library does not do.
- `tables.md`: `db::model::tables`: the model (tables, rows with ids and versions, indexes, one record a table), a quick start, a table of every call (`Db`, `Tx`, `View`, definitions and values, `tables::Error`), rows and values (the row cap and large values), indexes (the order of values, the two forms of slot and which index has a prefix, reads and bounds, unique keys, an index's name unique in the partition, the constraint mark, collations and `register_with`), changing a schema (the four calls, fill values, dropped columns, builds and the catch-up with its limits, a two-client table), row ids (leases, `reserve_ids`, `load_table`), commits at the same time (the whole-table path and the rows, a two-client table, `Rejection`, `tables::worth_another_attempt` and a commit loop), what a call costs (the second machine's numbers, builds included), what it does not do, and the rules a client keeps.
- `sql.md`: `db::sql`: the model (a statement prepared once and run in the caller's transaction, nothing edited before everything is checked), a quick start, a table of the calls (`prepare`, `Params`, `execute`, `create_plan`, `ResultSet`) and of `sql::Error`, the four schema statements and what each refuses (invented key names, `DROP INDEX` of a constraint's index), the rule of names, the four system tables with their columns, transactions with a two-client table, what it does not do, and the rules a client keeps.

It leaves out, on purpose, the block services, the tree's stored structure, replication and failover, except where one explains something a client sees (`InDoubt`, a head index that counts no-op entries). Don't add them.

**Keeping it current.** A change to any of these updates the guide in the same piece of work:

| Change | Update |
| --- | --- |
| A public call of `magoi` added, removed or changed; `Error`; `Settings` and `LocalConfig` | `introduction.md` section 4, and wherever the call is used in a snippet |
| A public call of `named`'s handle or view, `named::Error`, its keys or its limits (`MAX_NAME`, `key_of`) | `introduction.md` sections 4 and 5, `merge-functions.md` section 3 |
| Record semantics (missing records, holes, the size limit) | `introduction.md` section 5 |
| Something on the "what is not there" list gets built (cross-partition work, listing or deleting partitions, remote systems, async, read conflicts, reclaiming space, a `PendingCommit` that outlives the process) | `introduction.md` sections 6 and 8 |
| `named::Tx::commit`'s order, the primary's checks on a `Commit`, `CommitRejection`, what `PartitionClient` sends again, `Backoff`, `worth_another_attempt`, `resume` | `transactions.md` |
| The record-level rules (`Merge::check`, `apply`), the write set's format, the log's format, `replay` or `read_log`, `Stop`, `MergeFunction`, `Proposal` (its `between`), `Merge::between`, `Decision`, the `Registry`, `Model`, `register`, what the worker does with a verdict or a failure, the tree calls a model uses (`same_record_at`, `same_prefix_at`, `clone_record`, `clone_suffix`) | `merge-functions.md`, and `introduction.md` section 7 |
| A public call of `collections` added, removed or changed; a stored layout or encoding; `collections::Error`; what a call reads | `collections.md`, and wherever the call is used in a snippet |
| A public call of `sql` added, removed or changed; `sql::Error` or `NameError`; a statement run, or a part of one refused; the rule of names; invented key names; a system table, or one of its columns | `sql.md`, and `introduction.md` section 4 |
| A public call of `tables` added, removed or changed; `tables::Error`, `Rejection` or `worth_another_attempt`; what the merge refuses; a limit (`MAX_ROW`, `INLINE_MAX`, `MAX_NAME`, `LEASE_IDS`, the 4,024 slots, `CATCH_UP_ROWS`, `CATCH_UP_ROWS_PLAIN`, `CATCH_UP_LOG_BYTES`) or the prefix rules; the rules of a change of schema (fill values, builds and rows, the schema count); new numbers from the load tool's `tables`, `tables-writers`, `catch-up-reads` or `index-build` | `tables.md`, and `introduction.md` section 7 for what the merge refuses |
| A default the guide quotes: three servers of each kind, `Backoff`'s 10 attempts and waits bounded from 2 ms to 250 ms, `commit_timeout` 60 s, `max_base_age` an hour, `max_queue` 64, `evaluate_timeout` 30 s, `max_between` 4,096, the 1,024-byte conflict detail, the 1,023-byte name, the 64 KiB log entry | Search the six files for the old value |

**Checking it.** Every snippet was compiled and run on a `Magoi::local` system with `model::registry()` in its config, and so was every row of the two-client table in `merge-functions.md` (the rows of `tables.md`'s two-client table are run by the tests in `src/model/tables/tests/`); the two `InDoubt` pieces were compiled only, and the guide says so. To check a changed snippet or a new claim, paste it as written into a throwaway `examples/<name>.rs` (the crate keeps no examples), run `cargo run --example <name> -- <a scratch directory>`, then delete the example and its data directory. A claim that was not run says so in the guide. A snippet that edits a `named` partition goes through `named::begin`: a bare `Partition::begin` passes on the head and teaches the hazard below.

Five behaviours the runs showed, which the guide states and the source's comments do not put this plainly (rerun on `named` on 20 November 2026):

- A compaction merges with appends committed while it ran, but not the other way: an append open while a compaction of its record is committed is a `Conflict` (the compaction stored the bytes again, so `same_prefix_at(base, head)` fails), and goes through when run again.
- An append to a record missing in its base merges after a `put` that created the record meanwhile: `from` is 0, and a prefix of no bytes is always the same.
- A transaction cannot guard a record's absence. A `put` of the bytes it read makes another commit's change a conflict, but removing a missing record notes nothing.
- An append through `named::Tx::lookup` relies on nothing: after another client deleted the name of an empty record, it merges and leaves a record with no name, whose name `create` refuses until a transaction removes the record by key and then creates the name. Through `open`, it is refused.
- A bare `magoi::Tx` on a `named` partition writes no metadata of its own, and its tree carries the base entry's write set and log, which the merge would take as its own (half a transaction published, found by the review). The handle stamps each commit with its base's index (`named::STAMP`), and the merge refuses a proposal without its base's stamp, on the head and off it, as a `Conflict` with no detail. Tests and the load tool that build proposals by hand write the metadata with `named::write_metadata`. With `LocalConfig::default()` (no registry) a commit off the head is `Stale`.

### Plans not built yet

`docs/sync-thread-plan.md`: a thread for each service's sync point, so that the service goes on handling frames while its files are synced (the throughput plan's section 5 said to revisit it, and its step 5 numbers show reads beside writers waiting for the `fsync`). Every assumption is answered; nothing is built, and build step 1 is a probe.

`docs/sql-expressions-plan.md`: the first section of the query planner and evaluator in `db::sql` (the user, 23 November 2026: built in sections, starting small, with no joins, unions or subqueries). A query on one table, `SELECT <items> FROM <table> [WHERE <expression>]`, read by a scan of every row, with expressions bound, typed and evaluated: strict types, three-valued NULL, comparison as an index of `tables` orders values (by a new public call, `Collations::compare`), collations, arithmetic, `CAST` and parameters. It picks no index; index picking is the section after it, not yet planned. Its twenty-three assumptions are confirmed as written (23 November 2026); nothing is built. The SQL test suite below is built but for its step 5, and its section 15 says which of its tests are script files.

`docs/sql-test-suite-plan.md`: a suite of SQL tests in script files (`sqltests/<area>/<name>.sqltest`), in the manner of Turso's `.sqltest` files but in a format of its own (the user, 23 November 2026), run by a test-only module of `db` (`sqltest`) through `db::sql` on the simulated cluster, as part of `cargo test`. Each test starts from a fresh `tables` partition and its named setups; a statement is followed by what it must give (`@rows`, `@count`, `@columns`, or `@error` with its span marked by carets); values are written as the dialect's literals, with their types; rows are loaded by `@insert` through the Rust API while SQL has no `INSERT`; expectations can be written by the runner (`SQLTEST_BLESS=1`) and read in the diff; and its last step adds named transactions for commits at the same time, in an order the script fixes. The user expects to build it before the expressions plan. Its seventeen assumptions are confirmed as written (23 November 2026). Steps 1 to 4 and 6 are built (23 November 2026): `src/sqltest.rs` and `src/sqltest/` (the format, the runner, `@insert`, `@params` and blessing, with the runner's own tests), the first files, `sqltests/grammar/`, `refused/`, `schema/` and `system/`, run by `cargo test -p db sqltest`, and the format's page, `docs/sqltest.md`; the probe's numbers kept a partition a test. Step 5, named transactions for commits at the same time, is left for later (the user, 23 November 2026): the format reads them, and the runner fails a test that uses them as not built. Its Implementation notes give each step's report.

The other plans are built, all their steps and tidy-ups included: `docs/sql-layer-plan.md` (the SQL layer's first piece, `db::sql`: `prepare`, `Params`, `execute` and `create_plan` on a `tables::Tx`, `ResultSet`, and a scaffold of a planner running `CREATE TABLE`, `DROP TABLE`, `CREATE INDEX` and `DROP INDEX`, with four system tables read by `SELECT * FROM system.<name>`, every other statement refused; in `tables`, a record of index names (`INDEX_NAMES`), which makes an index's name unique in the partition for the Rust API too, and a mark on an index that a key constraint made (`Index::unique_key`, `is_constraint`), by which the layer refuses `DROP INDEX` of one; its section 15 lists what it leaves for later, and its Implementation notes give each step's report, the choices the plan left open, the tests and the load tool's scenario renamed for the record, and the deliberate breaks), `docs/schema-change-plan.md` (changing a table's schema in the table model: `add_column` with a fill value, `drop_column`, `create_index`, `drop_index`; a row stores its count of slots, so no row is written again; every change of schema conflicts with every other through the schema count; a new index built on the client is taken by graft, or caught up in the merge from the logs of the entries between the base and the head, whose roots ride in `Evaluate`, the user's exception of 22 November 2026 to the rule that a merge function never reads them; its section 14 lists what it leaves for later, and its Implementation notes give each step's report, the second machine's numbers of steps 1 and 7, and the limits the user chose from them: 4,096 entries between, 512 changed rows with a prefix and 32 without, shared by a whole merge since the review, which also added a bound of 16 MiB on the logs read), `docs/sql-schema-plan.md` (the schema statements in the SQL parser: `CREATE TABLE`, `DROP TABLE`, `ALTER TABLE`, `CREATE INDEX`, `DROP INDEX`; seventeen words reserved and eight contextual; `Statement::Query` boxed; the parser accepts more than `tables` can run, which its section 10 lists, and its Implementation notes give each step's report, the deliberate breaks and the check against SQLite), `docs/sql-dml-plan.md` (seven more statements in the SQL parser: `INSERT` with `VALUES` or a query, `UPDATE` and `DELETE`, each with a query's `ORDER BY`, `LIMIT` and `OFFSET`, where an `ORDER BY` needs a `LIMIT`, `CREATE VIEW`, `DROP VIEW`, `COMMIT` and `ROLLBACK`; no `BEGIN`; five words reserved and one contextual; a schema qualifier wherever a statement names a table, `FROM` and `JOIN`, `ON` in `CREATE INDEX` and `REFERENCES` included, and not on a column: `s.t.c` and `s.t.*` stay errors (the user, 22 November 2026); its section 9 lists what `tables` has behind each statement and its section 11 what it leaves for later, and its Implementation notes give each step's report, the stack measured in bytes, the two things the measurements changed (the qualifier's schema boxed, the user's choice, and no `?` in an arm of `parse_statement`), the deliberate breaks and the check against SQLite), `docs/sql-types-plan.md` (the SQL parser able to express every type of the table model: blob literals, `BLOB` and `BOOLEAN` in `CAST`, exponent literals; BOOLEAN first class; its section 9 lists what it leaves to the SQL layer, and its Implementation notes give each step's report and the check against SQLite), `docs/quoted-identifiers-plan.md` (quoted identifiers, always names, and letters outside ASCII in bare ones; `Ident { name: Box<str>, quoted, span }`, no case folded; its section 16 lists what it leaves for later, and its Implementation notes the check against SQLite and why the token's name is a `Box<str>` too), `docs/service-throughput-plan.md` (its section 12 lists what it leaves for later, and its step 5 the block cache, not built), `docs/client-api-plan.md` (its section 14), `docs/append-plan.md` (its section 12), `docs/collections-plan.md` (its section 15, and its Implementation notes, which give the batch test's numbers), `docs/data-model-plan.md` (its section 20; its Implementation notes give each step's report and where the code departs from the plan), `docs/model-test-hang-plan.md`, whose Implementation notes say what hung the test (a stopped merge worker looping in `ClusterBlockStore::next_block`) and what was built, and `docs/table-model-plan.md` (the table model, `db::model::tables`; its section 16 lists what it leaves for later, and its Implementation notes give each step's report, the second machine's numbers of steps 4 and 7, and the user's decisions from them: the cache of probed rows kept, off by default, and the third form of index not built).
