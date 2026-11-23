# Remaining work

What is left to do, as of 23 November 2026. Every
item of the original request (the throughput, client API and append plans, and what followed them)
is built and committed, and so are the table model, the data-model plan and the SQL parser's
plans, the first piece of the SQL layer (`docs/sql-layer-plan.md`) and the SQL test suite but for
its step 5; the first section of the query planner and evaluator
(`docs/sql-expressions-plan.md`) is built and not yet committed. Nothing here is scheduled: each is for the user to take up or leave. Read `CLAUDE.md`
first for the architecture and the rules (the user makes every commit; no compatibility between
versions is kept).

## 1. Planned, not started

- **The sync-thread plan** (`docs/sync-thread-plan.md`): a thread for each service's sync point, so
  that a service goes on handling frames while its files are synced. Every assumption is answered
  (all twelve accepted as written); it has not been read against the code by a second reader, and
  nothing is built. Its build step 1 is a probe on both machines, which decides how a file is
  synced while appends go on, and is a gate: if appends wait for the sync whichever handle is
  used, it stops there. It is aimed at what the read pool left: reads beside writers wait for the
  sync point's `fsync` (the throughput plan's notes, "Step 5: the numbers with direct answers",
  have the case to beat). Its tidy-up (step 6) updates this file: the item, and "Reads beside
  writes" under section 4.

- **The SQL test suite's step 5** (`docs/sql-test-suite-plan.md`): named transactions
  (`@begin`, `@in`, `@commit <name> [rejected ...]`, `@rollback <name>`) for two clients
  from one head, committed in the order a script gives, ids reserved for every table before
  a test's first `@begin`, and the folder `transactions/` with every row of
  `docs/client/sql.md` section 8's table. Its other steps are built; the user left this one
  for later (23 November 2026). The format already reads the directives, and the runner
  fails a test that uses them as not built.

- **Index picking**, the section of the query planner after the expressions plan: picking an
  index from a query's `WHERE` (the user's first interest, 23 November 2026). Not planned yet.
  The expressions plan's section 18 lists what it leaves for it: a `WHERE`'s conjuncts are the
  operands of one flat `AND`; a comparison of a column with a folded constant holds the column's
  position, the value and its collation, and for two of one type the value is an index's bound as
  it stands; an INTEGER against a REAL is not, and needs the constant turned into a bound of the
  column's type, rounded the right way; the scan is its oracle; and `tables` has no estimate of a
  range's size, so the picking will be by rule unless it gains one.

## 2. To do now

- **Scripts on the second machine** that start `target/release/db` (as `~/db_work/step5-ab.sh` ran
  the two binaries) now need `target/release/load`, since the load tool was split into
  `src/bin/load/`. Not checked.

## 3. Waiting for the user's decision

- **A failed apply inside `write` or `append` on a record handle** drops the gathered bytes and
  reports only to that caller (a `BufWriter` dropped unflushed loses them; a retried append that
  failed part way repeats its first pieces), as writes did before the append plan. Making every
  such failure fail `commit` changes the client API's error handling. Raised by the append plan's
  review (its Implementation notes, "After a review of the whole build"), not decided.

## 4. Known issues, not scheduled

### Performance

- Reads beside writers with many readers stay far below their rate before the read pool (a server
  hands out at most `read_workers` reads in a sync cycle; the sync thread, or workers holding more
  than one job, would lift it). With 4 readers beside writers reads are 70 to 80% of the old rate
  (about 750 a second against 1,040); with many readers about 1,500 against 4,600 to 5,600, though
  writes went from 35 to 99 a second to about 320.
- The sync point's `fsync` is slower with read workers (3.4 to 6.3 ms at p50), not isolated.
- Commits measured inside `all` run slower than on their own (1 client: 42 to 69 a second against
  110 to 121), straight after the seal scenario. Not explained.
- `max_batch` (256 frames) binds before `max_batch_bytes` (8 MiB): a 4 MiB window of 4 KiB leaves
  shares four syncs, not one. Both defaults are agreed.
- Handlers that wait on the disk under heavy writes: at 16 allocations a write, `NewBlock` (which
  creates and syncs a file in the handler) took up to 141 ms, the lookup service's syncs up to 162
  ms, and `WriteTo` appends up to 94 ms.
- Commits are limited by the block servers (92 to 94% busy with 4 partitions), not by the
  primaries, so spreading primaries did not raise the rate.

### Durability and robustness

- No directory is synced after a file is created or renamed, so on Linux a new or renamed file's
  name may not survive a power loss.
- A failed scrub is not tried again, and the scrub waits while the disk worker has other jobs, so
  constant seals would starve it.
- A failed delete of an open file, when a copy replaces it, is retried only at the next startup.
- A build whose worker timed out can create its temporary file after the server deleted it; it
  stays until the next startup. On `SimNetwork` only, a late duplicate of an old `BuildSealed`
  does the same.
- A client's read queued before a sealed block's version is replaced can end `Corrupt` rather than
  `Unavailable` (throughput plan, "After a review of step 5").
- In the cluster client, `Written { full: true }` from one server with silence from another counts
  as `Full`, so with the run-on rule it uses no try; bounded. An empty server set from `Locate`
  would report a write stored; no path returns one.
- A service stopped by a failed sync looks silent in the load tool; its error is seen only at join.
- Counters: tick-only batches are counted, and a batch whose sync failed is not.
- When a tick is due, the runner refills until the inbox is empty or a bound is reached, so it can
  take frames that arrived during the refill. Within the bounds.
- A failed apply inside a record handle's `write` or `append`: see section 3.

### Tests

- Over 8 times its seeds the cluster model test fails on one (seed 42) with read workers, from the
  simulator dropping frames on the link to a worker; its own 8 seeds pass.
- The suite takes about 25 to 28 s on the development PC, from 16 s, since the read workers: hosted
  worker threads in the simulator cost real time at each hand-off.
- `partition_tests::local::on_local_threads` failed once in 21 suite runs (a client thread's
  `tree.flush().unwrap()` panicked; the error text was not captured) and was not reproduced in
  about 90 further runs. A timeout under load is the likely cause (500 ms request timeouts on real
  threads); not confirmed.
- No test of a server silent through a window of several allocations (throughput step 4), nor of
  one put-back path of the B-tree's partial flush (unwritten pieces before a written piece of one
  leaf: `TestStore`'s `write_many` never answers `Ok` after an `Err`).
- Tests that prove less than their names: the sync-at-open tests check the synced length, not that
  `fsync` ran (tests run with syncing off); no test makes a real service's sync fail;
  `one_job_at_a_time_and_a_silent_worker_is_replaced` cannot tell the worker-address guard from the
  job being gone; `a_cancelled_job_only_cleans_up_after_itself` does not exercise the second
  delete; the scrub's version guard has no test of a block replaced meanwhile.
- `many_writers_share_the_sync_points_of_servers_that_sync` needs two frames to arrive during one
  handle and sync on each server, and could fail on a very fast disk.

## 5. Ideas the plans leave for later

Each plan's "Later" section: the throughput plan's section 12 (pipelined commits, real sockets,
several service threads for one block server, batched reads in the B-tree, the block cache, read
workers holding more than one job), the partition plan's section 18, the client API plan's section
14, the append plan's section 12, the sync-thread plan's section 17, the collections plan's section
15, the data-model plan's section 20, the table model plan's section 16, the SQL types plan's
section 9, the quoted-identifiers plan's section 16, the SQL test suite plan's section 14
(`@plan`, setups in `INSERT`, `UPDATE` and `DELETE` in two transactions, a repeat for many
rows, the same files on a real system, moving cases out of `src/sql/tests/`, and a block for
a statement the `;` rule cannot write), and the block-services plan's "Deferred to the
networking work". Before any use beyond exploring, the partition plan's section 18 marks
**shortening the commit log** as one that must be settled (every commit grows each member's memory
and file for ever), and also lists replacing lost members and a highly available lookup service.
The SQL layer's first piece is built (`db::sql`, `docs/sql-layer-plan.md`): four schema statements
and four system tables. The expressions plan (`docs/sql-expressions-plan.md`) is built on it: a
query on one table read by a scan, with expressions, parameters and result columns with types.
Its section 18 lists what it leaves: after index picking, in an order to choose, `ORDER BY`,
`LIMIT` and `OFFSET`; `INSERT`, `UPDATE` and `DELETE` on its expressions and scan; functions and
`LIKE`; aggregates, `GROUP BY` and `DISTINCT`; joins; subqueries; `UNION`; and later, a scan of
chosen columns in `tables` (a query reads every large value of its rows), a result read as the
caller asks, a comparison resolved once in place of a collation found by name for each row, a
filter taken into the read of a system table, a query on a `tables::View`, a parameter's type
from where it stands with plans kept across values, and a scenario in the load tool. The layer's
plan's section 15 lists the rest: `ALTER TABLE`,
views, `CHECK`, `DEFAULT` and foreign keys, each needing something in `tables` first; running on a
`tables::View`; a session that owns its transaction, runs `COMMIT` and `ROLLBACK`, and has a policy
for a rejected commit, for a command line tool to sit on; dropping a constraint, and a column under
one (the user, 23 November 2026: later work), which nothing in the dialect can do now; constraints
as a list of their own in the schema; `EXPLAIN` and a call that runs a plan made by `create_plan`;
plans kept across calls; what a read of a system table costs (every schema at each read), a
filter taken into the read, more system tables, and stored ones, which the user set aside; syntax
for an index's form of slots; and a scenario in the load tool.

## 6. Measuring

Throughput decisions are taken from the second machine's numbers, not the development PC's: the
user said it is closer to the hardware the system will run on.

- **Access:** `ssh 192.168.0.12` works without a prompt. Rust is installed with rustup
  (`. ~/.cargo/env` before `cargo`). The project copy is `~/db_work/db` (copy `src`, `Cargo.toml`
  and `Cargo.lock` over with tar before building there), temporary clusters go in
  `~/db_work/tmp`, results in `~/db_work/results`. There is no sudo. `~/db_work/db/src/main.rs`
  there is stale (from before the source reorganisation), so `cargo build --release` fails; build
  with `cargo build --release --bin load`.
- **Data sets kept there:** `~/db_work/cold` (the 122 GiB cold-read set, 40 GiB of 4 KiB
  allocations with three copies, larger than memory; version 2 sealed files), `~/db_work/warm`
  (2 GiB of 64 KiB allocations) and `~/db_work/warm4k` (256 MiB of 4 KiB allocations). Each
  `read-data` run adds what its writers wrote to the set, a few tens of MiB.
- **Binaries and scripts kept there:** `~/db_work/db-before`, the load tool built from `173ced2`
  (before the read pool), and `~/db_work/step5-ab.sh`, which runs it and the new one interleaved;
  `~/db_work/tables-step4.sh` and `~/db_work/tables-writers.sh`, and in `~/db_work/results/`
  `tables-all.txt` (the table model's step 4 numbers), `tables-writers.txt` (step 7's),
  `tables-small.txt` (a first run of step 4, put aside: it timed every table without the cache
  before every table with it) and `tables-fair.txt` (the rerun after the review, with a warm-up
  and a run without the cache after the one with it); and `~/db_work/sql-layer-tables.sh`, the
  four table scenarios with their defaults, whose results are `results/sql-layer-*.txt` (23
  November 2026, after the record of index names; `docs/sql-layer-plan.md` has the comparison).
- **Its disk varies a lot**: probe before and after each run with
  `dd if=/dev/zero of=~/db_work/tmp/dd.probe bs=4k count=500 oflag=dsync`, repeat runs, and check a
  suspected regression on the PC too.
- **Reads that miss the cache without root**: drop a data set's pages file by file with
  `dd if=FILE iflag=nocache count=0`, then run `read-data` with `--scrub-rate 1` so the scrub does
  not read the files meanwhile. `cat` the files to warm them for the comparison.
- **Long runs**: start them with `nohup` and a script that touches a `.done` file at the end, and
  wait for that file. A `pgrep -f` check matches itself and never finishes.
- The Linux open-file limit there is 1024; the `max_open_files` bound keeps the tool under it.
- Its disk's random 32 KiB reads: about 2,339 a second one at a time, about 17,000 with 12 or more
  under way.
