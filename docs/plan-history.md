# Plan history

This file summarises the more recently built plans, newest first. It is a record of what was decided and measured, so
read it only when you need to know why something was built the way it was. How the code works today is described in
`AGENTS.md` and the files under `.claude/rules/`.

All the plans in `docs/` that are not listed under "Plans not built yet" in `AGENTS.md` are built. There is one
exception: the block cache of `docs/service-throughput-plan.md` was left out at its step 5.

Each plan holds its own full record. Its Implementation notes give the report of each step, the user's decisions and the
tests that were broken on purpose to check that they fail. Work that a plan left for later is in
`docs/remaining_work.md`.

## Adding a plan

When a plan is finished, add an entry at the top of the list below. Two or three sentences are enough: what changed, why,
and where `docs/remaining_work.md` lists what is left. Follow "Writing comments and documents" in `AGENTS.md`.

The entries below were moved here from `AGENTS.md` on 23 December 2026, word for word. They were written before those
rules, so do not copy their style. "The last built" and "before it" in them refer to the order on that date.

## `reclaim-space-plan.md`

Built on 23 and 24 December 2026, in eight steps. The *sweeper*, a background thread, finds which blocks the kept versions
use, and block files are written again without the rest. Before it nothing was ever deleted, and with eight
writers nearly half of the disk held data that no version used. Every version is still kept by default, which is the
user's decision. An administrator can set a time for each partition, after which its old versions are dropped, and have
some of them kept for longer as snapshots. The user accepted the gates of steps 2, 5, 6 and 7 as built.
What it leaves is in `docs/remaining_work.md`, section 5, "Storage, space and the tree".

## `chunked-rows-plan.md`

The last built is `docs/chunked-rows-plan.md`, written on 22 December 2026 against `71bd643` and built by 23 December (a table's rows kept in records of about a leaf each, keyed by row id, in place of one record searched by halving, so that a row is found in one walk of the tree; the tree given a cursor that goes on into the next record and a walk of the records two versions hold differently), its seven steps but step 6, its eleven assumptions confirmed by the user, the last with a change. Step 1's gate, a prototype measured on the laptop server, met every bar (at 1,000,000 rows a row by id 3.6 times as fast, a fresh scan and the scans after change within theirs). Its step 5 gate set a row by id at 10 up to 300,000 rows (`WALK_FACTOR`, `BY_LENGTH`, from 64), 25 at 1,000,000 and 30 at 3,000,000, a probe (`PROBE`) at 9 to 300, and `MET_SHARE` at a half, and its step 6 gate left `repack`, a call that would join a table's short chunks, unbuilt (the user's decisions, 23 December 2026). What it leaves (its section 10, `repack` and the planner's numbers not measured again) is entered in `docs/remaining_work.md`, section 5, "The table model", and section 8, "What the chunked rows leave".

## `sql-from-rows-plan.md`

Before it, `docs/sql-from-rows-plan.md`, written on 22 December 2026 against `c96b5b6` and built the same day, its four steps (a subquery in `FROM` that is not merged, read first by a block that runs once, hands its rows on as they are made in place of holding them, at most two at a time, and a `LIMIT` with no sort gives its rows as they come; no row, order or plan changed, fewer errors raised, and a line of `EXPLAIN` that says which way each is read), its ten assumptions confirmed by the user as written. Measured on the laptop server (part eleven of `src/sql/tests/costs.rs`: over 1,000,000 rows a `UNION ALL` or a `LIMIT` counted 0.85 to 0.87 times as long with nothing held, and with a `LIMIT 10` around under a millisecond where it took 1.2 to 2.4 s; no case slower by more than 2%); its step 4 gate kept the limit of two (the user's decision, 22 December 2026). What it leaves (its section 9) is entered in `docs/remaining_work.md`, section 8, "What the from-rows plan leaves".

## `welcome-limits-plan.md`

Before it, `docs/welcome-limits-plan.md`, written on 22 December 2026 against `cf1d74d` and built the same day, its three steps (the server's `Welcome` gives the five limits it left out, uploads at once, the server's cap on transactions, the bytes of requests waiting, a field of `Limits` now and no constant, and the two idle limits; the JavaScript library keeps to them and shows them on `conn.limits`, its pool lowering `transactions` and `pingAfter` to the server's), its eight assumptions confirmed by the user as written, with no gate. With the default limits nothing behaves differently. What it leaves (its section 8) is entered in `docs/remaining_work.md`, section 5, "The SQL server".

## `sql-in-list-plan.md`

Before it, `docs/sql-in-list-plan.md`, written on 22 December 2026 against `cf1d74d` and built the same day, its three steps (an `IN` of 4 constants or more sorted when the first value reaches it and searched from then on, in place of comparing each element for every row; no answer, error, plan or `EXPLAIN` line changed), its eight assumptions confirmed by the user as written. Its gate, after the measurement on the laptop server (part ten of `src/sql/tests/costs.rs`: over 1,000,000 rows 100 integers 0.41 times as long, 1,000 0.07 and 100 texts 0.34, and a value that is always the first written 1.04 times as long among 4 and 1.11 among 100), kept it as built, `SEARCHED_FROM` at 4 (the user's decision, 22 December 2026). What it leaves is entered in `docs/remaining_work.md`, section 8, "What the `IN` list's plan leaves".

## `directory-sync-plan.md`

Before it, `docs/directory-sync-plan.md`, written on 21 December 2026 against `9c330d3` and built the same day, its four steps (a block server syncs its directory after a file is created or renamed, before it relies on the name, above all before it deletes a block's open file for the sealed one just renamed into place; and so do the places that make the names above it: the services' directories, the lookup service's journal, the shape file, a new partition log and a reshape's target; the simulator undoes names not yet durable on a power loss), its eight assumptions confirmed by the user as written. Its step 4 gate kept the sync in the handler, as built (the user's decision, 22 December 2026), after the measurement on the laptop server (putting a sealed file in place 3.4 ms slower a block, 8.7 against 5.3, and no client's number moved). What it leaves (its section 8) is entered in `docs/remaining_work.md`, sections 4 and 5.

## `js-client-plan.md`

Before it, `docs/js-client-plan.md`, written on 6 December 2026 against `2584772` and built the same day, every step: a JavaScript library for Node over the SQL server's protocol (`docs/client-implementors/sql-protocol.md`), with a pool that shares a few connections among many transactions, in a package of its own, `clients/js/`, built by none of the cargo commands. Decided by the user before it was written: TypeScript, with `typescript` and `@types/node` as its only development dependencies and no runtime dependency, and Node alone. Its twenty-four assumptions confirmed by the user as written the same day, a review's recommendation of each, and the review's findings against the server's code folded in (its Implementation notes). Steps 1 to 7 and 9 (the protocol layer and the vectors' test, connections, transactions and statements, batches, the loop and the administrators' requests, large values, the pool, endings, faults, the soak and eighteen deliberate breaks, and the guide `clients/js/README.md`, its every snippet run), the protocol document's three gaps written in. Step 8 the same evening: Node 22 and 24 installed on the laptop server with the user's word (`~/node/`), `npm test` passing whole on both there, and the measurements taken beside the Rust client's (`npm run measure`, `bench/measure.ts`; its Implementation notes); its gate kept the pool's defaults as built (the user's decision, 6 December 2026). A review of the built library that night found faults in it and in its tests, each fixed with a test and broken once to see it fail (a frame past the longest and an upload whose source fails among them, and a batch's `signal` added): 126 tests passing on the development PC and on the laptop server under both Nodes (its Implementation notes, "A review after the build"). What it leaves (its section 16) is entered in `docs/remaining_work.md`, section 5.

## `sql-filter-order-plan.md`

Before it, `docs/sql-filter-order-plan.md`, written on 6 December 2026 against `33025e3` and built the same day, its four steps (a filter's conjuncts that cannot fail (`Bound::fails`) evaluated before those that can, which keep the order written, so that no error is added and a guard written after what it guards works; ordered once where the conditions are rewritten, `conditions::evaluation_order`, the estimate following; behind `Choices::filter_order`, on by default), its twelve assumptions confirmed by the user as written, and SQLite's order not emulated (the user's decision before it was written). Its gate 1 kept the estimate following the order and the reads the order moves, the promise against a scan as written; its gate 2, after the measurement on the laptop server (part nine of `src/sql/tests/costs.rs`: a `LIKE` and a correlated subquery written before a comparison keeping 1% 0.46 and 0.03 times as long, and a cheap call keeping one row written before conjuncts that cannot fail and keep every row 1.02 to 1.8 times as long, the most from an `IN` of 100 values searched element by element), kept the switch on by default as built, the `IN` left to a search of its list sorted (the user's decisions, 6 December 2026). It settles the open question of `docs/remaining_work.md`, section 8, whether a filter's conjuncts may be evaluated in another order than written; what it leaves is entered there, "What the filter-order plan leaves".

## `sql-rule14-items-plan.md`

Before it, `docs/sql-rule14-items-plan.md`, a follow-up of stage 7's gate 2, written on 1 December 2026, rewritten on 5 December 2026 at the user's word around stage 8's keyed set and built by 6 December (a select item's subquery of a rule 14 block that sorts whatever is done asked with the window's rows and made a join where a price keeps it, the set's making, its key and hold and a probe for every row the block keeps against the window's runs, and priced within the budget too, behind `InOrder::items_sorted`, `sub::item_priced`), its four steps, its twelve assumptions confirmed by the user as written on 5 December 2026; its gate 1 took the rule and the price, the set's making at `ITEM_SET_MAKING` (4.0, measured at 3.2 to 3.4 times its read) and the price within the budget too (criterion 4), and its gate 2 kept the switch on by default as built (the user's decisions, 5 and 6 December 2026); what it leaves is entered in `docs/remaining_work.md`, section 8, "What the select item's plan leaves". Its first version (only where an index holds the keys, `InOrder::items_held`), left unbuilt at the new-reads plan's gate 1, is recorded in its section 12.

## `commit-log-plan.md`

Before it, `docs/commit-log-plan.md`, written and built on 5 December 2026 (a partition's recent log entries kept in memory and in its `<id>.log`, 8,192 to 16,384 of them, `PartitionServerConfig::log_tail`, and the older ones moved to `<id>.old` and read from it; replicas told the commit point in `Append`; no table of commit ids at the primary, a commit sent again found by a search of the log from its base, and clients forgotten after one to two `max_base_age`s; the reshape copies and checks the old entries), its four steps, its nine assumptions confirmed by the user as written; its step 4 gate accepted by the user (one server's 4/4 commits 2.4 to 3.3% lower on the laptop server, level on the development PC and without syncing); what it leaves (its section 11) is entered in `docs/remaining_work.md`.

## `sql-server-plan.md`

Before it, `docs/sql-server-plan.md`, written on 3 December 2026 and built on 4 December (a TCP server for SQL clients over `magoidb::sql`, in a crate of its own, `server/`, its profiles in the database, with large values streamed in and out, several statements sent as one request and a running one stopped), its ten steps, its twenty-two assumptions settled by the user, all as written but 18 (a batch that fails leaves its transaction open); its gate 1 kept `rustls` and `ring` with `server/` in a workspace of its own, its gate 6 set no limit on an upload's length, and its gate 9 kept every default; what it leaves (its section 14) is entered in `docs/remaining_work.md`, section 5.

## `sql-stop-plan.md`

Before it, `docs/sql-stop-plan.md`, written and built on 4 December 2026 (a running statement stopped from another thread by a flag the tree and the executor look at, and limits on the memory its rows take and on its result, `sql::execute_with`; a write stopped part way ends its transaction, the user's decision, and any data model can use the flag), its four steps, its nine assumptions confirmed by the user as written; what it leaves (its section 11) is entered in `docs/remaining_work.md`, section 5.

## `sql-alter-table-plan.md`

Before it, `docs/sql-alter-table-plan.md`, written on 2 December 2026 and built by 3 December (`ALTER TABLE ... ADD [COLUMN]` and `DROP [COLUMN]` through the SQL layer, one call each on `tables`' `add_column` and `drop_column`, a `DEFAULT` on `ADD` the column's fill value for the rows before it and not a default, the two `RENAME`s still refused), its three steps, its ten assumptions all confirmed by the user as written (1, 2, 3 and 8 each put with its other choices, the renames left, `DEFAULT` as the fill alone, `CREATE TABLE`'s `DEFAULT` left, the script tests in the folders there are; the other six together); what it leaves (its section 15) is entered in `docs/remaining_work.md`, section 5.

## `sql-new-reads-plan.md`

Before that, `docs/sql-new-reads-plan.md`, stage 8 of the order in `docs/remaining_work.md`, section 8, the last of its stages (new reads: a held table keyed by the columns it is joined on, a value known from the outer row as a lookup's value and a key's, lookups kept by their values and read a batch at a time, `count`, `min` and `max` and a grouping by hops from an index, several indexes for one table, an index read past a first column, only the columns a block names, and an index read alone as far as its slots allow, behind `Choices::new_reads`), written on 1 December 2026 and built every step by 2 December, its twenty-two assumptions settled as written (1, 2, 11 and 12 confirmed directly by the user); its gate 1 (2 December, after part eight A) kept sections 4 to 6 with `KEY`, `KEPT` and `KEPT_FROM`, kept a lookup only on known values (statistics or a unique index), widened stage 6's rule with the set keyed (`NewReads::rule_keyed`) and left `docs/sql-rule14-items-plan.md` unbuilt; its gate 2 (2 December, after part eight B) kept sections 7 and 9 to 14, `SLOT` in every read of an index, set `BATCH_ROWS` to 4,096 and batched only a lookup of one row a value (`BATCH_ONE_ROW`), priced a hop's search at `HOP_SEARCH`, offered a skip's trial where the read costs no less than the scan, and priced a `LIKE` from the outer row at `OUTER_STEM`. What it leaves (its section 22, the gates' and the review's) is entered in `docs/remaining_work.md`, section 8, "What stage 8 leaves".

## `sql-ordered-reads-plan.md`

Then `docs/sql-ordered-reads-plan.md`, stage 7 of the order in `docs/remaining_work.md`, section 8 (an order read, not sorted: a join and a chain past its first table, a made read, an index that holds the first keys, a read that gives up carrying on, a compound's arms, a grouping and its groups read backwards, and stage 6's rule 14 lifted), written on 30 November 2026 and built every step by 1 December, its twenty assumptions confirmed by the user as written; its gate 1 kept every section and heuristic, and its gate 2 (1 December, after part seven B on the laptop server) kept sections 7, 11, 12 and 13, lowered `OUT_OF_ORDER` to 2 from 1,000,000 rows, weighed a grouping on a guessed group length against the bar itself (`ON_A_GUESS_GROUPED`), and asked a select item's subquery of rule 14's block with the window's rows (never made a join where the block sorts whatever, but in a `SELECT DISTINCT`, which makes its items for every row). What it leaves (its section 21 and the gates') is entered in `docs/remaining_work.md`, section 8, "What stage 7 leaves".

## `sql-heuristics-plan.md`

And before those, `docs/sql-heuristics-plan.md`, after stage 6 (`docs/sql-subquery-joins-plan.md`) and stage 5's three plans. Each plan's Implementation notes give its steps, gates and the user's decisions.
