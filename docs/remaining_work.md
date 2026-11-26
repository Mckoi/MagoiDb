# Remaining work

What is left to do, as of 25 November 2026. Every item of the original request (the throughput,
client API and append plans, and what followed them) is built and committed, and so are the table
model, the data-model plan and the SQL parser's plans, the first piece of the SQL layer
(`docs/sql-layer-plan.md`), the first section of the query planner and evaluator
(`docs/sql-expressions-plan.md`), the SQL test suite (`docs/sql-test-suite-plan.md`) and index
picking (`docs/index-picking-plan.md`), the planner's second section, every step; the single-server
plan (`docs/single-server-plan.md`) is built too, every step, and so are writing rows through SQL
(`docs/sql-writes-plan.md`), `ORDER BY` and `LIMIT` (`docs/sql-order-limit-plan.md`),
functions and `LIKE` (`docs/sql-functions-plan.md`, every step) and aggregates, `GROUP BY`,
`HAVING` and `DISTINCT` (`docs/sql-aggregates-plan.md`, every step). One plan is written and not
built: joins (`docs/sql-joins-plan.md`, section 1). Nothing here is
scheduled: each is for the user to take up or leave. Read `CLAUDE.md` first for the architecture
and the rules (the user makes every commit; no compatibility between versions is kept).

## 1. Planned, not started

Nothing.

The last plan built, joins (`docs/sql-joins-plan.md`, step 5 of section 7's order: `FROM` as a
flat list of sources, a comma, `CROSS JOIN`, `JOIN ... ON`, `LEFT JOIN ... ON` and `RIGHT JOIN
... ON`, `FULL` still refused; the joined row the sources' columns side by side in the order
written; the order of the loops chosen by an estimate from the tables' lengths, no table
crossing an outer join and `CROSS JOIN` holding its order; each conjunct at its place in the
loops; a later table held up to 64 MiB, past it read again, or looked up through an index whose
ranges are made from each outer row; an outer join as a group of tables filled with NULLs; and
the tail, aggregates and `DISTINCT` over the joined rows), was built on 25 November 2026, every
step; at its step 8 gate the user set the estimate's `SEARCH` and `TRY` at the measured 100 and
0.3 rows walked (26 November 2026). Its section 20 lists what it leaves for
later.

The plan before it, aggregates, `GROUP BY`, `HAVING` and `DISTINCT`, `GROUP BY`, `HAVING` and `DISTINCT` (`docs/sql-aggregates-plan.md`,
step 4 of section 7's order: an aggregate query's group row, the columns of the row a group shows
and then its aggregates, the five aggregates, a column outside an aggregate taken from that row,
`HAVING`, and `SELECT DISTINCT`, on one table, the rows under a grouping read in row id order by
any access), was built on 25 November 2026, every step; no step had a gate for the user. Its
section 20 lists what it leaves for later.

Before it, functions and `LIKE` (`docs/sql-functions-plan.md`, step 3 of section 7's
order: seventeen scalar functions, the aggregates' names and types settled and still refused,
`LIKE` with `ESCAPE` matched by a collation, and a pattern's stem read through an index by two
calls new in `tables::Collations`, `compare_text` and an end function), was built on 25 November
2026, every step; no step had a gate for the user. Its section 16 lists what it leaves for later.

Before it, `ORDER BY`, `LIMIT` and `OFFSET` (`docs/sql-order-limit-plan.md`, step 2
of section 7's order, on a query and on an `UPDATE` and a `DELETE`, with a backward read of an
index added to `tables` and `collections`), was built on 25 November 2026, every step. At its step 4
gate the user kept the budget of the index path at `n / WALK_FACTOR` rows read by id. Its
section 19 lists what it leaves for later.

Before it, writing rows through SQL (`docs/sql-writes-plan.md`: `INSERT`, `UPDATE` and
`DELETE` in `db::sql`, step 1 of section 7's order, on three batch calls new in `tables`,
`insert_rows`, `update_rows` and `delete_rows`, so that a refused statement of several rows
changes nothing), was built on 25 November 2026, every step; at its step 1 gate the user took the
batch calls as built. Its section 18 lists what it leaves for later.

Before that, the single-server system (`docs/single-server-plan.md`), was
built on 24 November 2026: at its step 2 gate the user kept the preset's three settings at their
defaults, and at its step 4 gate kept `write_linked`. Its section 14 lists what it leaves for
later (section 5 below).

## 2. To do now

- **Scripts on the second machine** that start `target/release/db` (as `~/db_work/step5-ab.sh` ran
  the two binaries) now need `target/release/load`, since the load tool was split into
  `src/bin/load/`. Not checked.

## 3. Waiting for the user's decision

Nothing is waiting.

**The joins plan's step 8 gate** (`docs/sql-joins-plan.md`, step 8 and its Implementation notes)
was passed on 26 November 2026: the user set `SEARCH` at 100 and `TRY` at 0.3 rows walked, as
measured (on the laptop server a search of an index about 110 and a held row tried about 0.30;
the built 0 and 1 always took a lookup, 14 times slower than holding on a table of 10 rows). The
gate's other questions were not taken up, and stay as built: the shares, `ROWS_A_VALUE`,
`HOLD_BYTES` and `ROW_BYTES` unmeasured, and statistics and the index made for a statement ideas
of section 5, not planned.

Nine assumptions of `docs/sql-joins-plan.md`, 20 to 28, which the user's decisions brought
with them, were answered on 25 November 2026, all confirmed as written. Two change what a
statement gives: a comma
before a `RIGHT JOIN` is a join like any other, so `FROM a, b RIGHT JOIN c` fills `a` with
NULLs too (as SQLite 3.50.4 gave; the grammar's nesting would not); and the plan follows the
tables' lengths, so with no `ORDER BY` the order of a join's rows, the rows a `LIMIT` alone
takes, a group's shown row and which error is raised can change as a table grows. The rest
are the estimate's numbers, none measured: a table with no index taken to have 1,000 rows,
the share of rows each form of conjunct keeps, the costs until step 8's gate, a budget of
64 MiB for a statement's held tables, a run of up to eight tables ordered exactly, each run
ordered for its own cost, and no way outside the crate to give the planner an order but
`CROSS JOIN`.

The first sixteen assumptions of `docs/sql-joins-plan.md` were answered on 25 November 2026,
with three questions the first answer raised. Ten stand as written. Decided otherwise, five: the
planner chooses the order of the tables, as SQLite does, by the tables' lengths read when the
plan is made (statistics for better estimates: section 5); `RIGHT JOIN` is in the plan (`FULL`
wanted in time: section 5); a later table is held or looked up by an estimate whose numbers
are decided at a gate; a held table is held up to a budget of bytes and past it read again;
and the script tests take a folder of their own, `sqltests/joins/`. Kept as written, with a
note asked for: no index is made for a statement (section 5). And restated by a decision: a
join's rows come in the order of the loops, each table by row id. The three raised: the orders
weighed by the tables' lengths, `CROSS JOIN` holding the order written, and no table crossing
an outer join.

The assumptions of `docs/sql-aggregates-plan.md` were answered on 25 November 2026:
twelve confirmed as written, two carried from the functions plan, one withdrawn, and seven
decided as SQLite has it, each run on SQLite 3.50.4: a column outside an aggregate is taken from
its group's first row (the row of lowest id; SQLite's depends on its plan), or from the row that
holds the query's one `min` or `max`, and none is refused as not grouped, a `GROUP BY` and a `HAVING` find a select item's alias after a column, only a `GROUP BY`
or an aggregate in a select item makes an aggregate query, and a `SELECT DISTINCT`'s sort key is
that of the row kept, and a name inside a sort key's expression finds an alias after a column, in
a plain query too. The plan is built.

The seventeen assumptions of `docs/sql-functions-plan.md` were answered on 25 November
2026, all confirmed as written: the list of functions, `LIKE` compared by a column's collation,
and the two calls it asks of `tables::Collations` among them; the plan is built.

The budget of an index read in a statement's order (`docs/sql-order-limit-plan.md`, step
4 gate) was answered on 25 November 2026: it stays at `n / WALK_FACTOR` rows read by id.

The fifteen assumptions of `docs/sql-writes-plan.md` were answered on 25 November 2026. Before them, the last item, the sync-thread plan's step 5 (the lookup service and the
partition server syncing through jobs like the block server), which its missed step 4 gate left
to the user, was decided on 24 November 2026: it is kept (`docs/sync-thread-plan.md`). The one
before it, a failed apply inside a record handle's `write` or `append` (raised by the append
plan's review), was decided the same day: every failed edit of a transaction, through `Tx` or a
record handle, fails its `commit` (`.claude/rules/magoi.md`).

## 4. Known issues, not scheduled

### Performance

- Reads beside writers with many readers stay far below their rate before the read pool (a server
  hands out at most `read_workers` reads in a sync cycle). With 4 readers beside writers reads are
  820 to 960 a second (24 November 2026; `--read-workers 0`: 1,110 to 1,200); with many readers
  about 1,500 against 4,500 to 5,500, though writes went from 35 to 100 a second to about 320. The
  sync thread (`--sync-thread` in the load tool, `LocalConfig::sync_thread` for an application;
  off by default) lifts reads to 3,800 to 7,700 a second, but writes then fall to 160 to 310,
  since the `fsync` slows with the extra reads on the disk (`docs/sync-thread-plan.md`, step 4). Not yet tried: the block cache, or syncing less often
  while reads are heavy.
- The sync point's `fsync` is slower with read workers, and slower again with the sync thread.
  With 4 readers beside 4 writers its p50 was 4.7 to 5.2 ms with no read workers and 5.8 to 6.8 ms
  with 4 (24 November 2026); with the thread and 4 to 32 readers, 6.8 to 12.6 ms, against 5.8 to
  7.3 ms without it in the same runs. Reads on the same disk are the likely cause, not isolated.
  Appends beside an `fsync` do not slow it (the sync probe, `load sync-probe`). Before the
  sync-thread plan the figure with no workers read low (2.9 to 3.2 ms), since the report then
  counted a batch with nothing to sync as a sync of 0, which overstated the gap to the 3.4 to 6.3
  ms with workers (`docs/sync-thread-plan.md`, step 4).
- The default path (the sync thread off) may be 3 to 5% slower beside writers than the code
  before the sync-thread plan with `--read-workers 0`, in reads and writes alike, and about 0.5%
  on reads alone: eleven interleaved pairs on 24 November 2026 lean that way without showing it,
  and the code shows no cause (`docs/sync-thread-plan.md`, step 4). Settling it on the second
  machine's disk would take some thirty pairs with clean probes.
- Commits measured inside `all` run slower than on their own (1 client: 42 to 69 a second against
  110 to 121), straight after the seal scenario. Not explained.
- `max_batch` (256 frames) binds before `max_batch_bytes` (8 MiB): a 4 MiB window of 4 KiB leaves
  shares four syncs, not one. Both defaults are agreed.
- Handlers that wait on the disk under heavy writes: at 16 allocations a write, `NewBlock` (which
  creates and syncs a file in the handler) took up to 141 ms, the lookup service's syncs up to 162
  ms, and `WriteTo` appends up to 94 ms.
- Commits are limited by the block servers (92 to 94% busy with 4 partitions), not by the
  primaries, so spreading primaries did not raise the rate.
- In the single shape, reads alone of a 2 GiB set of 64 KiB allocations that miss the page cache
  run at 1,455 to 1,525 a second, against 2,530 to 2,643 in the default shape, in every run on the
  second machine; cached, and with 4 KiB allocations, the single shape is as fast or faster. Not
  explained (`docs/single-server-plan.md`, step 2).
- In the default shape a block server syncs 1.02 to 1.68 times for one client's commit, not once:
  a commit's frames reach a server together, but its runner can wake for the first before the
  rest are queued and take them in two batches, each with its own sync
  (`docs/single-server-plan.md`, step 4).
- With `write_linked`, the second machine's syncs ran slower than before it, by about 0.1 to 0.3
  ms at p50, the partition server's too, which the change does not touch, and so did handlers it
  does not touch (`Read`, `Verdict`): part of each saved sync came back. The machine doing less
  for each commit is the guess; not measured (`docs/single-server-plan.md`, step 4).
- In the single shape one disk worker builds every sealed file. Writing with syncing off at about
  190 MiB a second, the seals fell behind and about 1,020 open files piled up past the limit of
  1,024, and writes failed; a set written so is mostly unsealed until `load settle` (734 s for 40
  GiB). `docs/operations.md` section 9 tells an operator to raise `ulimit -n` for such loads.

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

### Tests

- Over 8 times its seeds the cluster model test fails on one (seed 42) with read workers, from the
  simulator dropping frames on the link to a worker; its own 8 seeds pass.
- The library's tests take about 41 to 45 s on the development PC (882 tests, 24 November 2026).
  They took 16 s before the read workers, whose hosted worker threads in the simulator cost real
  time at each hand-off, and 25 to 28 s just after; the table model, the SQL layer and the
  single-server plan (the single shape's model tests and the reshape's) added the rest.
- `partition_tests::local::on_local_threads` failed once in 21 suite runs (a client thread's
  `tree.flush().unwrap()` panicked; the error text was not captured) and was not reproduced in
  about 90 further runs. A timeout under load is the likely cause (500 ms request timeouts on real
  threads); not confirmed.
- No test of a server silent through a window of several allocations (throughput step 4); one
  losing power part way through a linked window and starting again is tested
  (`a_server_losing_power_part_way_through_a_window_loses_no_link`). Nor of one put-back path of the B-tree's partial flush (unwritten pieces before a written piece of one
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
query on one table, with expressions, parameters and result columns with types.
Index picking (`docs/index-picking-plan.md`) is built on it: a query's `WHERE` conjuncts that
compare an indexed column with a constant read through one index picked by rule, the rest a
filter, the executor reading a few rows each by its id and many by one walk of the rows record.
Its section 14 lists what it leaves: a count of a range before it is read (so that two indexes
could be weighed by cost); a walk that skips between far clusters of ids; `ORDER BY` and `LIMIT`
on `Ids::InIndexOrder`; `OR` as several ranges, and two indexes for one `AND` (below), on
`Ids::Sorted`;
a bare BOOLEAN column, `IS TRUE` and `IS FALSE` as points; a prefix of text for `LIKE` (built by
the functions plan); a read of an index alone; `@plan` in the script files and a way to turn picking off for one query;
and a scenario in the load tool on the second machine, which would give `WALK_FACTOR` its
number (step 3's first look, on the development PC, put a row read by id at about 40 rows
walked, not 16). The expressions plan's section 18 lists what it leaves: in an order to choose (section 7 gives one), `ORDER BY`,
`LIMIT` and `OFFSET`; `INSERT`, `UPDATE` and `DELETE` on its expressions and its read of rows
(`exec::read`, so that they pick an index as a query does); functions and
`LIKE` (built); aggregates, `GROUP BY` and `DISTINCT`; joins; subqueries; `UNION`; and later, a scan of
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
for an index's form of slots; and a scenario in the load tool. `ORDER BY`, `LIMIT` and `OFFSET`
are built (`docs/sql-order-limit-plan.md`), and its section 19 lists what it leaves: a count of a
range, so that the planner can weigh the `WHERE`'s index against one that holds the order (it keeps
the `WHERE`'s); the order as a line of the picking rule; an index that holds only the first keys,
with a sort inside each group; keys past a unique index's columns dropped; carrying on from where
an index read gave up in place of starting again; an index path without a `LIMIT`, for a result
read as the caller asks; ties settled by the row id; `NULLS FIRST`, `NULLS LAST`, a column's
position and `LIMIT a, b`; indexes in descending order; a sort larger than memory; a read of chosen
columns; a key compared without finding its collation by name each time; `DISTINCT`, `GROUP BY`
and aggregates, whose `ORDER BY` sorts the rows they make; `@plan` in the script files; and a
scenario in the load tool, with `WALK_FACTOR`'s number, which the budget now leans on too.
Functions and `LIKE` are built (`docs/sql-functions-plan.md`), and its section 16 lists what it
leaves: aggregates with `GROUP BY`, `HAVING` and `DISTINCT` (step 4 below, from its section 7's
table); a function that makes a key, or reads a clock or a random number, each needing a rule for
folding and for a transaction run again; functions an application adds, and
`system.functions`; more functions (a number of digits for `round`, `sign`, `power`, `sqrt`,
`least`, `greatest`, `hex`, `typeof`, `lower` and `upper` past ASCII, dates); `||`, `%` and
`CASE` in the grammar; `REGEXP`, with an engine written here; a `LIKE` that leaves the filter
where its collation's range is exact, one with no wildcard read as a point, and a stem from a
pattern that is not a constant (ranges made when the plan runs, which joins make first); an
index on a function of a column; a collation resolved once; a call simplified when only some
arguments are constants; a function's result carrying a collation; and `@plan` and a scenario in
the load tool.

**Index intersection**, two indexes for one `AND` (index picking, section 14; talked through with
the user on 24 November 2026). For `WHERE a = 10 AND b = 50` with an index on each column, a plan
reads both indexes' ranges, merges their ids (`Ids::Sorted`, which the executor already runs and
the tests prove against the scan), and reads only the rows of both. It pays when each condition
alone matches many rows and both together few: an index slot is 8 or 16 bytes beside its
neighbours, while a row read by its id is a search of the rows record (about 40 rows walked, by
step 3's first look) with its large values. On 100,000 rows where `a = 10` and `b = 50` each match
2,000 and both 10, one index and the filter read 2,000 rows by id, about 80,000 rows walked, near a
scan; the intersection reads 4,000 slots, sorts them and reads 10 rows. It does not pay when one
condition is already narrow (read its few rows and filter), when neither is (the result is large,
and a walk or a scan reads it once), when the columns go together (the intersection is no smaller
than one range), or when an index on `(a, b)` exists (one range lands on the rows, and the rule
already takes it). The planner picks by rule and cannot tell these apart, so it needs **a count of
a range** first: `Ix::range` finds the positions of a range's two ends before it reads a slot, so
`tables` could give a range's size for two searches, and the planner would weigh the indexes by
cost at the price of reading.

**Aggregates answered from an index** (`docs/sql-aggregates-plan.md`, section 20 and assumption
15; the user, 25 November 2026: not in that plan, and noted here). As built, every aggregate
reads the rows its `WHERE` keeps, so `SELECT count(*) FROM t` reads every row, each large value
with it. Three shortcuts, each a rule of its own in the planner: `count(*)` with no `WHERE` from
`Tx::index_len`, for a table that has an index (and, with **a count of a range**, above, a
`count(*)` under a `WHERE` that an index answers whole); `min` and `max` of an indexed column from
the index's two ends, a row each by `index_range` and `index_range_rev` (`min`'s the first after
the NULLs); and a `GROUP BY` an index holds the order of, whose groups then come one after
another, so that no map is held and a `LIMIT` stops the read. A read of chosen columns (the
expressions plan, section 18) would spare `count(*)` the large values without any of the three.

**Statistics for the planner** (`docs/sql-joins-plan.md`, sections 10 and 20 and assumptions 17,
21 and 22; the user, 25 November 2026: the join planner weighs orders by row counts, and
statistics for better estimates are to be added). As planned, the planner reads one number for
each table of a join, its length, by `Tx::index_len`, and guesses the rest: ten rows to a value
of a column that is not unique on its own (`ROWS_A_VALUE`), a fixed share of rows kept for each
form of conjunct, 128 bytes a row, and 1,000 rows for a table with no index, which has no
length to read. So a column whose rows are nearly all of one value is weighed as though they
were spread, a unique index of several columns counts for nothing until every column has a
point, and a range is a quarter of a table whatever its ends. What would be kept: a table's
length whether or not it has an index; for each index, how many values its first column has,
its first two, and so on (what SQLite keeps in `sqlite_stat1`, as I recall and did not look
up); perhaps a row's mean size.
What has to be designed: where they are stored (`tables`, so a stored format and its merge),
whether they are kept current by each write or gathered by a statement such as `ANALYZE` and
left to age, and what the planner does with none. **A count of a range** (above) is the other
half: with it the planner can ask an index how many rows a constant's range holds in place of
guessing.

**`FULL JOIN`** (`docs/sql-joins-plan.md`, section 20 and assumption 6; the user, 25 November
2026: `RIGHT` is in the joins plan, and `FULL` is wanted eventually). It parses, and is
refused as `Unsupported`. Both sides keep their rows with no match. The loops of a `LEFT`
join give one side's; the other side's are the rows of the group that matched nothing, which
needs each matched row marked. For a held table that is a flag beside each held row. For a
table read by lookups, or read again past the budget, there is no row to flag: the ids
matched are kept, and the table is read once more at the end for the rest. Their place in the
order of the rows has to be chosen too (after every other row is the plain choice).

**An index made for a statement** (`docs/sql-joins-plan.md`, section 20 and assumption 11; the
user, 25 November 2026: not in the joins plan, the limit and its cure noted here). The limit as
planned: a join whose column has no index holds the table and tries every pair, so 10,000 rows
against 10,000 is 10^8 evaluations of the condition, and the cure a user has is to create an
index on the column. The addition: the held rows kept in an ordered map by the joined columns
(`aggregate::Ordered` compares as an index does), where a conjunct is an equality or a bound in
the column's order, so that each outer row is a search of memory. It is what SQLite's automatic
index is: run for the plan, SQLite showed `SEARCH b USING AUTOMATIC COVERING INDEX` for the
same join. It is one more read for the planner to weigh, and the same map could take the place
of lookups once they have read a share of a table. Step 8 of the joins plan timed the join with
no index: on the laptop server 1,000 rows against 100,000 took 7.6 s, about 0.28 rows walked
for each pair tried, where the lookup of the same join took 0.05 s.

## 6. Measuring

Throughput decisions are taken from the second machine's numbers, not the development PC's: the
user said it is closer to the hardware the system will run on.

- **Access:** `ssh 192.168.0.12` works without a prompt. Rust is installed with rustup
  (`. ~/.cargo/env` before `cargo`). The project copy is `~/db_work/db` (copy `src`, `sqlparse`,
  `Cargo.toml` and `Cargo.lock` over with tar before building there), temporary clusters go in
  `~/db_work/tmp`, results in `~/db_work/results`. There is no sudo. `~/db_work/db/src/main.rs`
  there is stale (from before the source reorganisation), so `cargo build --release` fails; build
  with `cargo build --release --bin load`.
- **Data sets kept there:** `~/db_work/cold` (the 122 GiB cold-read set, 40 GiB of 4 KiB
  allocations with three copies, larger than memory; version 2 sealed files), `~/db_work/warm`
  (2 GiB of 64 KiB allocations) and `~/db_work/warm4k` (256 MiB of 4 KiB allocations). Each
  `read-data` run adds what its writers wrote to the set, a few tens of MiB. The single-server
  plan's step 2 added `~/db_work/single1` (`warm`, `warm4k` and `cold`, the last 40 GiB of 4 KiB
  allocations, 41 GiB on disk, in the single shape) and `~/db_work/single3` (`warm` and `warm4k`
  in the default shape), all settled (every block sealed); 51 GiB and 14 GiB on disk. A set
  written in the single shape must be written with `ulimit -n 65536` and settled
  (`load settle DIR`) before it is read.
- **Binaries and scripts kept there:** `~/db_work/db-before`, the load tool built from `173ced2`
  (before the read pool), and `~/db_work/step5-ab.sh`, which runs it and the new one interleaved;
  `~/db_work/tables-step4.sh` and `~/db_work/tables-writers.sh`, and in `~/db_work/results/`
  `tables-all.txt` (the table model's step 4 numbers), `tables-writers.txt` (step 7's),
  `tables-small.txt` (a first run of step 4, put aside: it timed every table without the cache
  before every table with it) and `tables-fair.txt` (the rerun after the review, with a warm-up
  and a run without the cache after the one with it); and `~/db_work/sql-layer-tables.sh`, the
  four table scenarios with their defaults, whose results are `results/sql-layer-*.txt` (23
  November 2026, after the record of index names; `docs/sql-layer-plan.md` has the comparison);
  and `~/db_work/sync-step1.sh`, `sync-step4.sh` and `sync-step5.sh`, the sync-thread plan's
  measurements (the sync probe and the case to beat; the sync thread on and off on every data set
  and `all`, with the descriptors of a `write-data` run; `commits` and `all` with every service
  moved), whose results are `results/sync-step1.txt`, `results/sync-step4*.txt` and
  `results/sync-step5*.txt` (24 November 2026). They run `target/release/load`; `sync-step4.sh`
  predates the change of default and passes `--no-sync-thread`, which the tool now refuses (use
  `--sync-thread` for on). `~/db_work/sync-ab.sh` runs the default path against the binary from
  before that plan, built from HEAD (48d8abe) in `~/db_work/db-head`, interleaved in three rounds,
  and `sync-ab2.sh` eight more pairs of its `--read-workers 0` case; their results are
  `results/sync-ab*.txt` (24 November 2026). The single-server plan's (24 November 2026):
  `~/db_work/db-single` (after its step 1, with `--servers`; `db-single-target2` is a leftover
  cargo target directory from its rebuild at 14:29, whose `load` is the one in `db-single`), `db-pre4` (before its step 4) and `db-step4` (with `write_linked`);
  `single-step2.sh` and `single-step2b.sh` (step 2: both shapes and the three settings), whose
  results are `results/single/`, summarized by `gate2.py` (`RESULTS=<dir> python3 gate2.py
  commits|all|rows <glob>`) and `summarize-single.py`; `single-step4.sh` (step 4: pre4 against
  step4 in both shapes), results in `results/step4/`; and `series41.sh` with `series41.py`, six
  alternating pairs of one client's commit in each shape, results in `results/step4-series/`;
  and `thread4.sh` and `thread4-3.sh`, `commits` with the sync thread off and on after step 4,
  in the single shape and the default, results in `results/step4-thread/` and
  `results/step4-thread3/`.
- **`tables` and `tables-writers` print no runner counters**, so their syncs a commit are not
  counted; `commits` and `all` print them.
- **Its disk varies a lot**: probe before and after each run with
  `dd if=/dev/zero of=~/db_work/tmp/dd.probe bs=4k count=500 oflag=dsync`, repeat runs, and check a
  suspected regression on the PC too.
- **Reads that miss the cache without root**: drop a data set's pages file by file with
  `dd if=FILE iflag=nocache count=0`, then run `read-data` with `--scrub-rate 1` so the scrub does
  not read the files meanwhile. `cat` the files to warm them for the comparison.
- **Long runs**: start them with `nohup` and a script that touches a `.done` file at the end, and
  wait for that file. A `pgrep -f` check matches itself and never finishes.
- The Linux open-file limit there is 1024; the `max_open_files` bound keeps sealed files under
  it, but not open blocks waiting to be sealed, so writing in the single shape with syncing off
  needs `ulimit -n 65536` (the single-server plan's scripts set it).
- Its disk's random 32 KiB reads: about 2,339 a second one at a time, about 17,000 with 12 or more
  under way.

## 7. Working through the SQL features

The order in which to take up the SQL features the layer does not run, talked through with the
user on 24 November 2026. It is an order, not a schedule: each step is still for the user to take
up, and each would get a plan of its own. Most of what it covers parses already and is refused by
the planner (`Unsupported`); a step that needs the grammar or `tables` first says so.

1. **`INSERT`, `UPDATE` and `DELETE`.** Built (`docs/sql-writes-plan.md`, 25 November 2026). A
   statement gathers what it writes and applies it with one of three batch calls new in `tables`,
   which checks the whole statement, each unique key as the statement leaves the table, before
   its first edit. A column an `INSERT` leaves out is NULL until `DEFAULT` exists; the application
   makes its keys (the guide's "Making keys"). The `ORDER BY ... LIMIT` of an `UPDATE` or a
   `DELETE` came with step 2, and the plan's section 18 lists the rest left for later.
2. **`ORDER BY`, `LIMIT` and `OFFSET`.** Built (`docs/sql-order-limit-plan.md`, 25 November
   2026), on a query and on an `UPDATE` and a `DELETE`: a sort by the order an index keeps, a
   window settled when the plan is made, a `LIMIT` alone in row id order, and with a `LIMIT` an
   index that holds the order read in it, forwards or backwards (`Tx::index_range_rev`, new in
   `tables`, on `FixedList::range_rev`), under a budget of `n / WALK_FACTOR` rows read by id past
   which it sorts. The user kept that budget at its step 4 gate, and its section 19 lists the rest
   left for later: a count of a range to weigh one index against another, an index that holds
   only the first keys, carrying on in place of starting again, and others.
3. **Functions and `LIKE`.** Built (`docs/sql-functions-plan.md`, 25 November 2026): a table
   of seventeen scalar functions (`length`, `lower`, `upper`, `substr`, the three `trim`s,
   `replace`, `instr`, `concat`, `abs`, `round`, `floor`, `ceil`, `mod`, `coalesce`, `nullif`),
   strictly typed, folded when their arguments are constants; the five aggregates' names and
   types settled and still refused (`an aggregate function`); `LIKE` with `ESCAPE`, matched by
   the collation a comparison of its operands would use; and a constant pattern's stem read as a
   range of an index on its column, the `LIKE` kept in the filter, through
   `tables::Collations::compare_text` and an end function the library's two collations have.
   `REGEXP` stays refused. Its section 16 lists the rest left for later.
4. **Aggregates, `GROUP BY`, `HAVING` and `DISTINCT`**, on one table, with step 3's functions and
   step 2's sort. Built (`docs/sql-aggregates-plan.md`, 25 November 2026, every step): the five
   aggregates, `GROUP BY`, `HAVING` and `SELECT DISTINCT`, an alias found in a `GROUP BY`, a
   `HAVING` and inside a sort key. Its section 20 lists the rest left for later.
5. **Joins**. Built (`docs/sql-joins-plan.md`, 25 November 2026, every step): inner, cross,
   `LEFT` and `RIGHT` joins, the order of the tables chosen by the planner from their lengths, a
   later table held or looked up through an index whose ranges are made from each outer row when
   the plan runs (`index::Template` and `ranges_for`), and the tail over the joined rows. At its
   step 8 gate the user set the estimate's two costs as measured; its section 20 lists the rest
   left for later, `FULL
   JOIN`, statistics and an index made for a statement among them (section 5).
6. **Subqueries**: uncorrelated ones first (a scalar subquery, `IN (SELECT ...)`, `EXISTS`), then
   correlated ones, then a subquery in `FROM`. A correlated subquery sees the columns of the query
   around it, through step 5's list of sources. `IN (SELECT ...)` has its values only once the
   subquery has run, so it reads through an index with step 5's ranges made when the plan runs. A
   subquery in `FROM` puts a query where a table stands, as a view will, so it comes last of them,
   just before views (below).
7. **`UNION` and `UNION ALL`.** `INTERSECT` and `EXCEPT` are refused by the parser.

**Why aggregates come before joins.** Joins are the largest piece, and `count(*)` and `GROUP BY`
on one table are needed as often, for far less work. Building aggregates first makes joins no
harder: what assumes one table is the two places step 5 names, and aggregates add nothing to them.

**Why subqueries come straight after joins.** They need two things joins make: the list of
sources, for a correlated subquery's outer references, and ranges made when the plan runs, for
`IN (SELECT ...)`. Built once for joins, both serve subqueries.

**The other choice.** Uncorrelated subqueries could come before joins: they are cheaper, and
`WHERE id IN (SELECT user_id FROM orders)` gives much of what a join is wanted for. The ranges
made when the plan runs would then be designed for subqueries, and joins would adapt them. Joins
stay first because how several tables share one row is the harder design, and the subqueries'
scope is better built on it.

**Outside the order:**

- `ALTER TABLE ... ADD COLUMN` and `DROP COLUMN` are the layer's alone (`Tx::add_column`, which
  takes a fill value, and `Tx::drop_column`) and could come at any point; the renames have no call
  in `tables`.
- `DEFAULT`, `CHECK`, foreign keys, views, and indexes in descending order or with a `WHERE` each
  need something in `tables` first (the layer's plan, section 15). Dropping a constraint has no
  statement in the dialect, and dropping a column a key names no way through (the user, 23
  November 2026: later work).
- Not in the grammar: `SELECT` without `FROM`, `CASE`, `||`, `%`, `IS DISTINCT FROM`, `VALUES` as
  a query, `RETURNING` and `ON CONFLICT`, and type names other than the five. Each is a change to
  `sqlparse` and `docs/sqlparse.md` before the layer.
