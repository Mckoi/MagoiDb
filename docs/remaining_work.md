# Remaining work

What is left to do, as of 24 December 2026. Every item of the original request (the throughput,
client API and append plans, and what followed them) is built and committed, and so are the table
model, the data-model plan and the SQL parser's plans, the first piece of the SQL layer
(`docs/sql-layer-plan.md`), the first section of the query planner and evaluator
(`docs/sql-expressions-plan.md`), the SQL test suite (`docs/sql-test-suite-plan.md`) and index
picking (`docs/index-picking-plan.md`), the planner's second section, every step; the single-server
plan (`docs/single-server-plan.md`) is built too, every step, and so are writing rows through SQL
(`docs/sql-writes-plan.md`), `ORDER BY` and `LIMIT` (`docs/sql-order-limit-plan.md`),
functions and `LIKE` (`docs/sql-functions-plan.md`, every step) and aggregates, `GROUP BY`,
`HAVING` and `DISTINCT` (`docs/sql-aggregates-plan.md`, every step), joins
(`docs/sql-joins-plan.md`, every step), subqueries (`docs/sql-subqueries-plan.md`, every
step), `ANY`, `ALL` and `SOME` (`docs/sql-quantified-plan.md`, every step), row values
(`docs/sql-row-values-plan.md`, every step), `UNION` and `UNION ALL`
(`docs/sql-union-plan.md`, every step), `EXPLAIN` (`docs/sql-explain-plan.md`, every
step), the conditions rewritten (`docs/sql-conditions-plan.md`, every step), the planner
in two halves (`docs/sql-planner-form-plan.md`, every step) and the pass's first proofs
(`docs/sql-proofs-plan.md`, every step) and a subquery in `FROM` merged into the query
around it (`docs/sql-from-merge-plan.md`, every step), stages 1 to 4 of section 8's order.
Of stage 5's three plans, the estimate plan (`docs/sql-estimate-plan.md`, every step, 28
November 2026) and the counts plan (`docs/sql-counts-plan.md`, every step: its steps 1 and 2
on 28 November, `tables::Tx::index_count`, the load tool's `sql-costs`, and `WALK_FACTOR`
measured and set at 64 at their gate; its steps 3 to 8 on 29 November, a count of a range
read when a plan is made and the index by cost) are built, and so is the third,
`docs/sql-statistics-plan.md` (every step, 29 November 2026: `ANALYZE`, `system.statistics`,
and the planner reading a table's statistics in place of its guesses). The counts plan's
step 6 gate was decided by the user the same day, everything kept as built (its
Implementation notes), and so was the statistics plan's step 4 gate, its one plan made worse
(a table read again) left for later (section 8, "A table read again is costed with no
try"). The
estimate plan's two gates (steps 2 and 3: the plans its rules moved, two and none) are in
its Implementation notes, its rules kept as built by the user the same day. The proofs plan's two gates (steps 6 and 7: the join
plans its rules moved) are listed in its Implementation notes, the rules built as written
and kept by the user the same day; and so was the from-merge plan's gate (step 3), its
rule kept as built. Stages 6, 7 and 8 of section 8's order are built too
(`docs/sql-subquery-joins-plan.md`, `docs/sql-ordered-reads-plan.md` and
`docs/sql-new-reads-plan.md`, 29 November to 2 December 2026), and so is
`docs/sql-heuristics-plan.md` (section 1). So is shortening the commit log (`docs/commit-log-plan.md`, every
step, 5 December 2026, reviewed and validated; section 1), and a select item's subquery under
rule 14 made a join with its set keyed (`docs/sql-rule14-items-plan.md`, every step, 6 December
2026; section 1), and so is syncing directories (`docs/directory-sync-plan.md`, every step, 21
December 2026; section 1), an `IN` of constants searched (`docs/sql-in-list-plan.md`, every
step, 22 December 2026; section 1), `Welcome` giving the limits it left out
(`docs/welcome-limits-plan.md`, every step, 22 December 2026; section 1), and a subquery in `FROM`
read as its rows are made (`docs/sql-from-rows-plan.md`, every step, 22 December 2026; section 1), and
a table's rows in chunks (`docs/chunked-rows-plan.md`, 23 December 2026, every step but `repack`;
section 1). Section 8
gathers the points where queries could be made faster, and proposes an order to take them
in. One
thing is to be done next, a measurement of the planner's older constants (section 2); every other
item is for the user to take up or leave. Sections 1 and 3 are a
record, of the plans built and of the user's decisions, and hold nothing open; what is left is in
sections 4, 5, 7 and 8. Read `AGENTS.md` first for the architecture
and the rules (the user makes every commit; no compatibility between versions is kept).

## 1. Plans built, a record

Every plan here is built, the latest first. What each leaves is in sections 5 and 8.

**A table's rows in chunks**: `docs/chunked-rows-plan.md`, written on 22 December 2026 against
`71bd643`, **built by 23 December, its seven steps but `repack`** (step 6, left at its gate), its
eleven assumptions confirmed by the user, the last with a change. A table's rows are records of about
4,096 bytes, each under the highest row id it may hold, in place of one record searched by halving, so
that a row is found in one walk of the tree; the tree has a cursor that goes on into the next record
and a walk of the records two versions hold differently. Measured on the laptop server, a prototype
against the tree before at 1,000,000 rows: a row by id 3.6 times as fast, an index search and its row
2.9, a commit of one update 6.6 to 7.1 ms from 9.5 to 13.3, a fresh scan as long, the scans after
updates, turnover, inserts of four clients and deletes 1 to 9% faster, and one after 150,000 updates
8% slower; at 100,000 rows a scan after turnover was up to 17% slower at the mean and one after the
clients' inserts 9%. The planner's prices were measured again and set (section 3). What it leaves is
in section 5, "The table model", and section 8, "What the chunked rows leave".

**A subquery in `FROM` read as its rows are made**: `docs/sql-from-rows-plan.md`, written on 22
December 2026 against `c96b5b6`, **built the same day, its four steps**, its ten assumptions confirmed
by the user as written; its gate kept the limit of two (section 3). One that is not merged,
read first by a block that runs once, hands each row on as it is made in place of holding them all, so
that a `LIMIT` around stops it; at most two do so at a time, for the stack; and a `LIMIT` with no sort
holds nothing, whatever the statement. No row, order or plan changes; an error in a row not reached is
no longer raised, and `EXPLAIN` says which way each is read. Measured on the laptop server (part eleven of
`src/sql/tests/costs.rs`, 1,000,000 rows): a `UNION ALL` or a `LIMIT` counted 0.85 to 0.87 times as
long and nothing held where it was 294 and 147 MB, one with a `LIMIT 10` around under a millisecond
where it was 1.2 to 2.4 s, one joined 0.93 to 0.97, and no case slower by more than 2%.
What it leaves is in section 8, "What the from-rows plan leaves".

**`Welcome` gives the limits it left out**: `docs/welcome-limits-plan.md`, written on 22 December 2026
against `cf1d74d`, **built the same day, its three steps**, its eight assumptions confirmed by the user
as written, with no gate. Five numbers more at the end of the message, the version still 1: uploads at
once, the server's cap on transactions, the bytes of requests waiting (a field of `Limits` now, a
constant before) and the two idle limits. The JavaScript library keeps to them in place of its
constants, and its pool lowers its own cap and its ping to the server's. With the default limits
nothing behaves differently. What it leaves is in section 5, "The SQL server".

**An `IN` of constants searched**: `docs/sql-in-list-plan.md`, written on 22 December 2026 against
`cf1d74d`, **built the same day, its three steps**, its eight assumptions confirmed by the user as
written, and its gate kept as built (section 3). A list of 4 constants or more is sorted when the first
value that is not NULL reaches it, and searched from then on, a set for each way its elements compare;
no answer, error, plan or `EXPLAIN` line changes. Measured on the laptop server (part ten of
`src/sql/tests/costs.rs`, 1,000,000 rows): 100 integers 0.41 times as long, 1,000 0.07, 100 texts
0.34, and a value that is always the first written 1.04 times as long among 4 and 1.11 among 100.
What it leaves is in section 8, "What the `IN` list's plan leaves".

**Syncing directories**: `docs/directory-sync-plan.md`, written on 21 December 2026 against
`9c330d3`, **built the same day, all four steps**, its eight assumptions confirmed by the user as
written, and its gate kept as built on 22 December (section 3). A block server syncs its directory after a
file is created or renamed, before it relies on the name: above all, before it deletes a block's open
file for the sealed one just renamed into place. So do the places that make the names above it (the
services' directories, the lookup service's journal, the shape file, a new partition log, a reshape's
target). On a power loss the simulator undoes the names not yet durable. What it leaves is in sections 4
and 5.

**A JavaScript library for the SQL server, with a pool**: `docs/js-client-plan.md`, written on 6
December 2026 against `2584772`, **built the same day, every step**, step 8's measurements taken on
the laptop server, Node 22 and 24 installed there with the user's word: the guide
`clients/js/README.md` among it, 100 tests passing here and there on both Nodes, and eighteen
deliberate breaks each seen to fail a named test (its Implementation notes); after a review of it the
same night, 126, and the review's fixes each broken once to see its test fail. Its gate kept the pool's
defaults as built (the user's decision, 6 December 2026; section 3). What it leaves is in section 5,
"The SQL server". A package of its own, `clients/js/` (`magoidb`), for
Node: connections that carry many transactions with requests sent without waiting, values strict both
ways (a number's tag, an INTEGER past 2^53 never rounded), commit outcomes told apart with a commit in
doubt resumed, a retry loop on the **retry** flag, batches, rows streamed by windows, large values
streamed both ways, and a pool that places transactions on a few shared connections. Nine steps. Decided
by the user before it was written: TypeScript with `typescript` and `@types/node` as development
dependencies alone, no runtime dependency, and Node alone. Its twenty-four assumptions were confirmed
by the user as written the same day (section 3), and a review's findings against the server's code are
folded in (its Implementation notes).

**A filter's conjuncts that cannot fail first**: `docs/sql-filter-order-plan.md`, written on 6
December 2026 against `33025e3`, **built the same day, its four steps**, its two gates decided
by the user the same day. In every list of conjuncts a filter
evaluates (a `WHERE`, an `ON`, a `HAVING`, a join step's own and joining ones, a fill), those that
cannot fail (`Bound::fails`) go first, and those that can keep the order written: no error is
added, and a guard written after what it guards works (`WHERE 10 / x = 2 AND x <> 0`). Ordered
once where the conditions are rewritten, the estimate following it, behind
`Choices::filter_order`. Decided by the user before it was written: SQLite's order (a correlated
subquery's conjunct last) is not emulated. Its twelve assumptions confirmed by the user as written
the same day. Its gate 1 kept the estimate following the order and the reads the order moves,
the promise against a scan as written (the user). Measured on the laptop server (part nine of
`src/sql/tests/costs.rs`, 1,000,000 rows): every conjunct that cannot fail, the same plan and
time within noise; a `LIKE` and a correlated subquery written before a comparison keeping 1%,
0.46 and 0.03 times as long; and four cases more, added to find the rule's cost, a cheap call
keeping one row written before conjuncts that cannot fail and keep every row, 1.02 to 1.8 times
as long, the most where those are an `IN` of 100 values; its gate 2 kept the switch on by default
as built, the `IN`'s cost left to a search of its list sorted (since built, `docs/sql-in-list-plan.md`) rather than a price in
the rule (the user). It answers section 8's
open question, "Whether a filter's conjuncts may be evaluated in another order than written";
what it leaves is in section 8, "What the filter-order plan leaves".

**A select item's subquery under rule 14, made a join with its set keyed**:
`docs/sql-rule14-items-plan.md`, written on 1 December 2026 from stage 7's gate 2, rewritten on
5 December 2026 at the user's word around stage 8's keyed set, and **built by 6 December, its
four steps**, its twelve assumptions confirmed as written (section 3). Where rule 14's block
(one table, sort keys, a window) sorts whatever is done, a select item's subquery is now asked
with the window's rows, as within the budget, and made a join where a price keeps it: the
set's making (4.0 times its read, `ITEM_SET_MAKING`), its key and hold and a probe for every row
the block keeps, against the window's runs (`sub::item_priced`, behind
`InOrder::items_sorted`). Within the budget the same price applies, with the rows the read in
order may read as the probes. Measured first (step 1, part eight's `eight_rule14` widened, on
the laptop server): the item made won from a window of about 7 rows of 10,000, at `LIMIT 1000`
0.01 of the runs, and lost at small windows and on a long outer table against a short set.
Gate 1 took the rule and the price, the set's making at 4.0 for the 3.2 to 3.4 measured, and
the price within the budget too; gate 2 kept the switch on by default as built (the worst case
1.17 times the switch off). What it leaves is in section 8, "What the select item's plan
leaves".

**Shortening the commit log**: `docs/commit-log-plan.md`, written on 5 December 2026, **built the same day, its
four steps, and completed: reviewed, the review's six findings fixed, and validated by the reviewer**, its nine
assumptions confirmed by the user as written (section 3). Recent entries stay in memory and
in the log (`PartitionServerConfig::log_tail`, 8,192 to 16,384 of them); older ones move to a second file, `<id>.old`,
and are read from it, so that memory, a start and a change of primary stop growing with the log. No version is
lost, and the files are not cut. What it leaves (its section 11) is in section 5, "To settle before any use beyond
exploring" and "Partitions, replication and availability"; its measurements are in its Implementation notes, and
its step 4 gate was accepted by the user the same day.

**Stopping a running statement**: `docs/sql-stop-plan.md`, written on 4 December 2026, **built the
same day, its four steps**. Another thread sets a flag and the statement ends with an error
(`sql::execute_with`): for a client that cancels or goes away, a time limit, or too much memory
held. A write can be stopped too, and then its transaction is over (the user, the same day). The TCP
server, below, rests on it. Its nine assumptions are confirmed (section 3); what it
leaves is in section 5, "Stopping a statement".

**A TCP server for SQL clients**: `docs/sql-server-plan.md`, written on 3 December 2026, **built on
4 December, its ten steps**. A crate of its own, `server/`, that hosts a system and runs
`magoidb::sql` for clients over a
binary protocol: log in, begin, execute, commit or roll back, several transactions side by side
on one connection. Several statements, with their begin and commit, can go as one request, and a
running statement can be stopped (both added on 4 December 2026). The user decided its reach on 3
December: no networking between nodes (section 5, "Networking", stays), `rustls` allowed as a
dependency of that crate, and profiles kept in the database. Permission groups and the language libraries are later plans. A file larger than memory is
streamed in and out (its section 7, added at the user's request). Ten steps, three gates.

**`ALTER TABLE ... ADD` and `DROP COLUMN`**: `docs/sql-alter-table-plan.md`, written on 2 December
2026, **built, its three steps, by 3 December**. The two actions run through the SQL layer, a statement checked whole and then
one call on `tables` (`Tx::add_column`, `Tx::drop_column`), every refusal the planner can make
made with a span before it; a `DEFAULT` on `ADD` is the column's fill value, settled when the
plan is made as a `LIMIT` is, for the rows written before it and not a default for later
inserts (as decided for `tables` on 21 November 2026); `PRIMARY KEY` and `UNIQUE` on `ADD`, and
the two `RENAME`s, refused. Its ten assumptions are confirmed as written (section 3); its
Implementation notes give each step's report and the deliberate breaks.
Left for later by its assumptions (2 December 2026): the two `RENAME`s, which need calls in
`tables` first; a `DEFAULT` that is a default, an `INSERT` that leaves the column out taking it
(SQLite's), and with it `CREATE TABLE`'s `DEFAULT`, both reversing the decision of 21 November
2026 that a fill value is for existing rows only. Its section 15 lists the rest, entered in
section 5, "The SQL schema and the grammar".

**New reads**: `docs/sql-new-reads-plan.md`, written on 1 December 2026, stage 8 of section
8's order and the last of its stages. Eleven reads in four parts, each behind a field of
`Choices::new_reads`: a held table keyed by the columns an equality joins it on (a set made
first among them), a value known from the outer row as a lookup's value and as a key (an
expression, a correlated scalar subquery, a `LIKE`'s stem), lookups kept by their values and
read a batch of outer rows at a time; `count(*)` from an index's length or a count, `min`
and `max` and an uncorrelated quantified comparison's edges from a range's two ends, and a
grouping by hops along an index; several indexes for one table (an `AND` met, an `OR`
joined) and an index read past a first column it has no condition on; and, after two calls
in `tables` (a row's chosen columns, an index's entries), a read and a hold of only the
columns a block names and a read of an index alone. An index's slots hold a row id and the
first column's prefix, so the read alone is of ids, counts and that one value: an index
that holds its columns' values, and a join through the order of two indexes, are left (its
section 22). Nine heuristics and eight new numbers, each starting unmeasured, set by part
eight of `tests/costs.rs` at two gates. **Built every step by 2 December 2026**, its
twenty-two assumptions settled as written (section 3). Gate 1 (after part eight A, which ran
stage 6's and rule 14's measurements again with the set keyed) kept sections 4 to 6 with
`KEY`, `KEPT` and `KEPT_FROM`, kept a lookup only on known values (statistics or a unique
index), widened stage 6's rule with the set priced keyed (`NewReads::rule_keyed`), and left the
plan below unbuilt; gate 2 (after part eight B) kept sections 7 and 9 to 14 and `SLOT` in every
read of an index, set `BATCH_ROWS` to 4,096 and batched only a lookup of one row a value
(`BATCH_ONE_ROW`), priced a hop's search at `HOP_SEARCH`, offered a skip's trial where the read
costs no less than the scan, and priced a `LIKE` from the outer row at `OUTER_STEM` (the
user's decisions, its Implementation notes). What it leaves is section 8's "What stage 8
leaves".

**An order read, not sorted**: `docs/sql-ordered-reads-plan.md`, written on 30 November
2026, stage 7 of section 8's order, and built every step by 1 December 2026. Gate 1 (30
November, after part seven A) kept every section and heuristic and their numbers; gate 2 (1
December, after part seven B) kept sections 7, 11, 12 and 13, lowered `OUT_OF_ORDER` to 2
from 1,000,000 rows, weighed a grouping on a guessed group length against the bar itself
(`ON_A_GUESS_GROUPED`), and asked a select item's subquery of rule 14's block with the
window's rows, never made a join where the block sorts whatever (but in a `SELECT DISTINCT`,
which makes its items for every row: as any block's; its Implementation notes).
What it leaves is in section 8, "What stage 7 leaves". Its twenty assumptions were confirmed
by the user as written the same day (section 3). A review the user gave the same day found eight faults,
and a second, of its heuristics, five points more: each checked against the source and
fixed in the plan (its section 22). Thirteen steps, each section behind a switch and kept or
dropped at one of two gates after a measurement on the laptop server (part seven of
`tests/costs.rs`): `order::held` taught the classes of equal columns and how many of the
first keys an index holds; a join read in its keys' order, its first table through an index
that holds them, costed at the rows a `LIMIT` stops at, with a margin, a budget and the
cheapest loops sorted as its fallback; keys past the first table's, looked up in an index's
order; an index that holds only the first keys, each run sorted by the rest; a made read in
its index's order; a read of one table that gives up carrying on; a `UNION ALL`'s tail
carried into its arms; a grouping read in its keys' order, and its groups read backwards;
and stage 6's rule 14 lifted, by the runs a block may make before its `LIMIT` stops it.
After the user's note of 30 November 2026 that a heuristic is welcome where measured
methods differ by scenario, it holds five (its section 18), three with a new number that
starts unmeasured and is set at a gate: the same loops sorted as a join's fallback where a
conjunct holds a subquery (`SAME_LOOPS_TIMES`), a wider margin on a guessed length
(`ON_A_GUESS`), a made read weighed by statistics, a lookup out of id order priced by the
table's length (`OUT_OF_ORDER`), and rule 14 by the runs expected.

**Heuristics for the planner's choices**: `docs/sql-heuristics-plan.md`, written on 30
November 2026 from a review of stages 3 to 6 of section 8's order, and built the same day
every step, its gate 2 (after step 9's measurement of the choices, part six) decided by the
user the same day (`EXPECTED_TIMES` kept at 4, a lookup's rows priced by `BY_LENGTH` and not
at random, `MANY_VALUES` `KEPT_RUNS`, (a)'s set's making counted twice). Its
assumptions were confirmed by the user as written the same day; a second review then
changed six of them (3, 5, 7, 9, 10 and 12), which the user confirmed as changed. Seven
parts, each measured on the laptop server and kept or dropped at one of two gates: the
executor's walk bounded by the span of its ids (bunched ids were read 33 to 84 times slower
by id); a row by id priced by the table's length (`WALK_FACTOR` and `BY_ID` one function of
it); a search priced by the rows it reads, `tables` saying how a search reads rows, a count
priced apart, and a candidate counted where its count's price is within the table's length,
in place of `COUNTED_ROWS`; an ordered read taken only with a margin, giving up sooner onto
the cheapest read sorted (the counts plan's 2b, 12 to 16 times); a held row's cost with the
read again's `TRY`, and a table picked by cost only where every candidate has a number of
its own; stage 6's rule widened by statistics, and a merge into a block run for each row
where an index then answers its correlation, stage 6 reading past that index. It leaves two
of the review's eight points and part of a third (its section 16, entered in section 8
below, as its assumption 14 has it).

**Subqueries made joins**, stage 6 of section 8's order: `docs/sql-subquery-joins-plan.md`,
written on 29 November 2026 and built the same day but its group (its steps 8 and 9), which
its step 5 gate left out (its Implementation notes). A correlated `EXISTS`, `IN`, `NOT
EXISTS`, `NOT IN` or scalar aggregate whose correlation is by equalities of a column and a
captured value is made a subquery in `FROM`, read once, and joined (`plan/sub.rs`): a set of
the values asked for (`SELECT DISTINCT`), an inner join for `EXISTS` and `IN` and a `LEFT`
join with an `IS NULL` for the two negated; the aggregate grouped by them below a `LEFT`
join. By default by the rule as the gate decided it, measured on the laptop server: where no
index answers the correlation, the query can keep more than one row, and for `EXISTS` and
`NOT EXISTS` the correlation's outer columns are a key of its rows and an `EXISTS` is under
no `LIMIT` without a sort key (126 of 149 measured statements the faster way, none slower
than before); the estimate's weighing (`Weigh::Chosen`) built beside it and a test's choice.
Every level of a nest is rewritten, and a correlated subquery's answers are kept by its
captured values. What it leaves is section 5's and section 8's.

**Numbers for the planner**, stage 5 of section 8's order: three plans, written on 28
November 2026. The stage was first written as one plan; the user decided the same day
that it is three, written and built in this order, each resting on those before it, but
that the second's first two steps are built first of all (below). Built the same day: the
counts plan's steps 1 and 2, and the estimate plan, every step (its Implementation
notes); and on 29 November the counts plan's steps 3 to 8, its step 6 gate decided by
the user the same day, everything kept as built, and then the statistics plan, every
step, its step 4 gate decided the same day, everything kept as built. Nothing of the stage
is left; each plan lists what it leaves.

1. **An estimate of any query** (`docs/sql-estimate-plan.md`), **built**. Every subquery's plan
   carries an estimate of its rows and its cost (`Estimate`, in `Node::Query`,
   `Node::Join` and `Union`), made from the numbers the planner has today: the planner
   gathers its lengths before it estimates (`plan/numbers.rs`), and the estimate still
   reads nothing. What a read costs becomes one function. A subquery in `FROM` that
   stays, a compound and a set are sized by their estimates (`SET_VALUES` and the 1,000
   rows go), and a conjunct that runs a correlated subquery costs a run for each row that
   reaches it. `EXPLAIN ESTIMATE` writes a plan with its numbers, `EXPLAIN` unchanged. No
   index pick changes, and a statement of one table reads nothing when planned, as today.
   Five steps, gates at steps 2 and 3 (the plans that moved). It leaves the cheapest
   conjunct first, a sort's cost and `EXPLAIN ANALYZE` (its section 14).
2. **A count of a range, and the index by cost** (`docs/sql-counts-plan.md`), **built**,
   every step (steps 1 and 2 on 28 November 2026, the count and the measurement's part one
   and its gate: `WALK_FACTOR` and `BY_ID` 64, `SEARCH` 100, `COUNTED_ROWS` 1,000 and
   `COUNTED_RANGES` 8, the user's decision; steps 3 to 8 on 29 November, its step 6 gate
   decided by the user the same day: `COUNTED_ROWS` kept at 1,000, the estimate plan's two
   rules standing, the measurement kept).
   `tables` gains `Tx::index_count` (the two searches `index_range` makes and no slot read).
   Ranges of constants are counted when a plan is made, only on a table of at least
   `COUNTED_ROWS` rows and at most `COUNTED_RANGES` of them, so a short table is planned
   as today. An index is picked by cost where its table is counted, one pick used by the
   estimate and the plan both; on one table with keys and a `LIMIT` the `WHERE`'s index
   is weighed against one that holds the order; a join's estimate takes a count in place
   of a share. The plan sets no constant: a load-tool scenario, `sql-costs`, measured
   `WALK_FACTOR`, `SEARCH` and its own two on the laptop server (part one), and an ignored
   test that prints, `src/sql/tests/costs.rs`, times the choices (part two). Eight steps,
   gates at steps 2 (the constants) and 6 (the choices measured). It leaves a count's
   positions handed to the read, a scan weighed against an index, a lookup's index by
   cost, a count as a filter conjunct's share, past `COUNTED_RANGES`, and a `count(*)`
   from the count (its section 15).
3. **Statistics** (`docs/sql-statistics-plan.md`), **built**. For a table its rows, and for each
   index the values of its first column, its first two and so on: one record a table in
   `tables`, written by `Tx::analyze` alone, never by a write of rows, merged without
   ever refusing a commit. `ANALYZE [table]` gathers them and `system.statistics` shows
   them; they age until it is run again. The planner reads them in place of
   `ROWS_A_VALUE` for a column an index starts with, for a range of points whose values
   it does not know, and for the length of a table with no index. `EXPLAIN ANALYZE` is a
   parse error. Six steps, a gate at step 4 (the measurement). It leaves statistics kept
   by each write or that say they are old, a sample or a histogram, and an analysis that
   holds nothing in memory (its section 15).

**The order they are built in** (the user, 28 November 2026): the counts plan's steps 1
and 2 first (`Tx::index_count`, and `WALK_FACTOR`, `BY_ID`, `SEARCH` and a count
measured on the laptop server, with their gate), which rest on nothing; then the
estimate plan, every step, so that its two gates show plans moved under the constants
as set and those plans are pinned once; then the counts plan's steps 3 to 8; then the
statistics plan.

Every assumption of the three was answered by the user on 28 November 2026 (section 3):
one decided otherwise (three plans, not one), twelve put with their other choices and
confirmed, and the rest approved together as written.

The last plan built, **a subquery in `FROM` merged into the query around it**
(`docs/sql-from-merge-plan.md`, stage 4 of section 8's order, written and built on 28
November 2026, every step). A step of the
pass, after the proofs: a subquery in `FROM` that is one plain block (no grouping, no
`DISTINCT`, no window, no compound) is merged, its tables among the sources of the block
around it, its conjuncts in that block's list and each of its columns replaced by its select
item, under a budget of copies; across an outer join only where it is one table and its
items named past the join are bare columns; never into a block run for each row, nor under
a test's order or lengths. Into one that stays, a copy of each condition on its columns
alone, written or inferred through an equality, is carried: into its `WHERE`, its `HAVING`
or each arm of its compound, never beside a window, and below a `DISTINCT`, a `UNION` or a
key only in their collation. `Node`, the executor, the evaluator and the binder do not
change. Seven steps, a gate at step 3 (the join plans that moved: one, its Implementation
notes list it; the rule kept by the user the same day). Section 8 took a filter to stop at its first conjunct that is
not TRUE, where `AND` stopped at the first FALSE; after a measurement on the laptop
server (a merge 1.6 to 18 times faster than the subquery left whole, the filter's cost
the same), the user chose SQLite's way: the executor takes a filter's conjuncts in turn
(`exec::keeps`), which closes the same hole in stage 3's outer joins made inner (its
Implementation notes, "After the measurement"). Its twenty-two
assumptions were put to the user the same day, each with its other choice, and confirmed as
written, and a twenty-third was added at the user's word the same day: a block whose order
reaches a value further out (marked `ordered`), of one table with no sort key, reads in row
id order, where today it follows its index. SQLite 3.50.4 was run for the seven that it
bears on. It leaves views, a merge into
a block run for each row, an item past an outer join that is no bare column, a compound
merged and the rows of a subquery that stays not held (its section 18). Views and the rows
not held are entered below as work to do later, at the user's word on confirming its
assumption 22 (28 November 2026): section 7, "Outside the order", and section 8, "Outside the
order" and "A subquery in `FROM` is read whole"; the rest of its section 18 is in section 8,
"Subqueries", "Left by the merges".

Before it, **sorts, rows and joins proved away**
(`docs/sql-proofs-plan.md`, stage 3 of section 8's order, written and built on 28 November
2026, every step, its twenty assumptions confirmed by the user before it was built): more
facts of a block's rows in `src/sql/plan/known.rs` (the NULLs its scope refuses, columns
fixed and equal, a key of a join's rows, one row at most reaching the tail, a `SELECT
DISTINCT`'s order); a wider test of two expressions (`Bound::alike`, beside `same`) and
`Bound::refuses`; and the pass's first rules, in `src/sql/plan/proofs.rs`: an aggregate
written twice computed once, a `DISTINCT` proved away, sort keys that order nothing dropped,
what a subquery's holder does not read left out before its read, two uncorrelated
subqueries the same run once, a `UNION` proved a `UNION ALL`, a `LEFT` join whose table gives
nothing dropped, an outer join made an inner one (a conjunct that can fail waiting for its
`ON`), the `WHERE` lent to an outer join's `ON`, and a table read across a `LEFT` join where
the estimate takes the second layout. `Node`, the executor and the evaluator did not
change. One departure: under an order given, a `RIGHT` join is made inner only where the new
layout allows that order (its Implementation notes, step 6); and after its review, a
`DISTINCT` and a subquery's sort are kept wherever their order reaches a grouping's, a
`DISTINCT`'s or a plain `UNION`'s values, through any number of blocks, where SQLite drops
the sort (its Implementation notes, the review; kept by the user the same day). Its gates (steps 6 and 7) are listed
there, the rules kept as built by the user the same day. It leaves an alias named twice, a correlated subquery written
twice and a grouping read backwards (its section 22).

Before it, **the planner in two halves** (`docs/sql-planner-form-plan.md`,
stage 2 of section 8's order, written and built on 27 November 2026, every step, its
assumptions confirmed by the user before it was built: section 3): each planning function cut
into a half that binds, which gives a `Block` (`src/sql/plan/block.rs`), and a half that
chooses the reads; one `Block` for a query of one source and of several; a subquery and a
subquery in `FROM` kept bound until the read half of the query around them runs, its copies
read once by their number; a place for the pass, which does nothing; the walk that moves a
bound expression's positions (`Bound::moved`); and what is known of a block's rows
(`src/sql/plan/known.rs`: never NULL, unique, one row at most, a grouping's order). No
statement and no plan changed, and no test's expectation was edited. The walk and the facts
have no caller yet: each is held by the tests against something written apart, the walk
against the evaluator and the facts against the rows of six oracles. One departure: a
subquery under `EXISTS` has its items and sort keys left out once its read is chosen, not
when it is bound, since its sort keys shape that read (the plan's Implementation notes, step
4).

Before it, **conditions rewritten** (`docs/sql-conditions-plan.md`, stage 1 of
section 8's order, written and built on 27 November 2026, every step): a block's conjuncts
rewritten between their binding and the choice of a read, in `src/sql/plan/conditions.rs`;
`Bound::same` and `Bound::fails`; an `OR` of points of one column read as an `IN`, and an
`OR`'s common factor taken out where it cannot fail or, on one table, stands first in every
arm; a column's points met in the index's walk, cut by its bounds, so that `id = 1 AND id =
2` reads nothing; a BOOLEAN column a point; conditions inferred through an equality, in the
scopes of a join, kept where a read takes them, and in a join evaluated at their table where
none does and nothing implies them (the review's change, below); a `HAVING` on a key
moved to the `WHERE`; the estimate counting a condition and its copies once, and one
equality of a chain at a table; and `Choices::rewrites`, off for the reference. At step 6's
gate 27 join plans of the suite's moved, all but one through an inferred condition, none by
a ring of equalities or an `OR` read as an `IN`; the user kept the two rules as written. A
review the same day found the estimate counting inferred conditions that nothing applied (a
chain of three tables read as a product, a join of two as a lookup for every row), and the
user chose to have a join evaluate them (the plan's "After the review"). It
leaves three of the points section 8 gives stage 1 (its section 17): the `LIKE` points, a
call simplified, and `c = ALL` as a point; and it carries nothing from a `WHERE` into an
outer join's `ON`. Two findings of its build are in section 4.

Before it, **`EXPLAIN`** (`docs/sql-explain-plan.md`, written and built on 27
November 2026, every step): `EXPLAIN <statement>` in the grammar, a contextual word at a
statement's start and `Statement::Explain(Box<Statement>)`; its result one TEXT column,
`plan`, a row a line, and `Plan`'s `Display` form the same text (`src/sql/explain.rs`, a
writer that does not recurse over an expression); the text the plan as made, every
expression as SQL with names, nothing run and no number of the planner's shown; a
source's alias kept in `Source` and a flag on `Plan`, `Node` and every `Debug` form as
they were; tests by hand, a round trip of `model`'s expressions through the writer, the
parser and the binder (`explain_round`), the oracles writing every plan they make, and
`sqltests/explain/`, 20 tests pinned with `@rows ordered`. Its Implementation notes give
each step's report. What the build found: `nullif`'s collation is written on its second
argument, not its first (on the first it changes what `nullif` gives); a NULL folded from
a typed expression is written `NULL`, its type not in the plan, so that its text can be
refused when planned again (section 3); the planner's cost makes "the loops' order after
a table grows" hard to show on tables a script holds, so `explain/joins` shows a hold
turned into a lookup; and the depth test's `run_all` frame sits under every phase, two
shapes within about a frame of the edge on 448 KiB (step 5). Its section 15 lists what it
leaves for later, and section 8 below starts from it.

The plan before it, `UNION` and `UNION ALL` (`docs/sql-union-plan.md`, step 7 of
section 7's order), written and built on 26 November 2026, every step: the parser took a
compound query already, so nothing in `sqlparse` changed: each `SELECT` is planned as a query
with no tail,
the result's columns are named by the first and each is of one type across them, a chain
applies from left to right, a plain `UNION` drops equal rows as `DISTINCT` compares them, the
rows come arm by arm as first met, and one `ORDER BY` and `LIMIT` apply to the whole; a
compound stands wherever a query does, as a subquery of every form too. Four choices were the
user's, the same day (its assumptions 1 to 4): an INTEGER across from a REAL is refused; a
TEXT column's collation is settled as a comparison settles it, two that differ refused, under
`UNION ALL` too; a sort key is any expression over the result columns; and the script tests
go in the folders that are there. The twenty assumptions of the plan's own (5 to 24) were
put to the user the same day and all confirmed as written (section 3). Five build steps, none
with a gate. The stack: compounds nested 16 deep as subqueries first needed up to 640 KiB, and
fit on 448 KiB once the planner's and the executor's frames under each arm were made small (its
Implementation notes, step 4); every other shape measures as before.

The plan built before it, row values and subqueries of several columns
(`docs/sql-row-values-plan.md`, step 9 of section 7's order: `(e1, e2, ...)` a node of the
grammar wherever an expression stands, and `SET (a, b) = ...`; the layer taking a row as an
operand of the six comparisons, `BETWEEN`, `IN` and a quantified comparison, and as an element
of an `IN` list of rows, refusing it anywhere else; `=` and `<>` bound to the `AND` and the
`OR` of their pairs, so that an index, a lookup and a conjunct's place serve each pair; the
ordering comparisons by the first pair that is not equal; a row subquery of one row, NULLs for
none, an error for a second (the user's decision), run once for a row however many of its
columns are read; an `IN` and a quantified comparison of rows over the subquery's rows kept
whole, the complete ones sorted and the partial ones apart; and three reads through an index,
a row bound of several columns from a key (keyset paging), row points and a row set), was built
on 26 November 2026, every step; no step stopped at its stack gate. Its step 7 found that a row
`BETWEEN` nested through its operand grew as a power of two, and at the user's decision the same
day a row `BETWEEN` now holds its operand once (section 3). Its section 16 lists what it leaves
for later.

The plan before it, `ANY`, `ALL` and `SOME` (`docs/sql-quantified-plan.md`, step 8 of section
7's order: `x op ANY (subquery)`, `x op SOME (subquery)` and `x op ALL (subquery)` for each of the
six comparisons, wherever an expression stands, uncorrelated and correlated; `ANY` and `SOME`
not reserved, the quantifier only after a comparison and before `(`; `= ANY` and `<> ALL` bound
to `IN` and `NOT IN`; the other ten answered from four things kept of an uncorrelated
subquery's values, the least, the greatest, whether a NULL was among them and whether there was
a row, and a correlated one's run stopping when the answer is decided; and eight of them read as
one bound of an index made when the read opens, an `ALL` over no rows giving no bound), was built
on 26 November 2026, every step. Two of its steps stopped at a stack gate, and the user kept the
remedy each time: step 1's quantifier found as a keyword operator is, so that the Pratt loop's
frame did not grow, and step 2's `Bound::Quantified` holding its parts in boxes, so that the
derived `Clone` of a plan did not grow past 448 KiB (after the review, two: the operand's, and the
rest's with its subquery boxed). Its section 16 lists what it leaves for later.

The plan before it, subqueries (`docs/sql-subqueries-plan.md`, step 6 of section 7's order: a
scalar subquery, `EXISTS` and `IN (subquery)` wherever an expression stands but a `LIMIT`, in a
query and in a write; a name not found in a subquery looked for in the query around it, and an
outer column captured when the subquery is run; an uncorrelated subquery run at most once a
statement, when an expression first reaches it, a correlated one each time; a read whose ranges
are made when it opens, from a captured value, a scalar subquery's value or an `IN`'s set; a
subquery in `FROM` as a source, run whole at most once; and a `WHERE` and an `ON` finding a
select item's alias, as SQLite's do, in every query, by the user's decision of 26 November 2026),
was built on 26 November 2026, every step. At its step 7 gate the user kept its two numbers as
built for now, to revisit with the query optimization work (sections 3 and 8); its step 8 stopped
at a shape of the depth test that overflows on 448 KiB, which the user kept as it stands. Its section 20 lists what it leaves for later, and section 8
below the query work among it.

Before it, joins (`docs/sql-joins-plan.md`, step 5 of section 7's order: `FROM` as a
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

The plan before it, aggregates, `GROUP BY`, `HAVING` and `DISTINCT` (`docs/sql-aggregates-plan.md`,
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
`DELETE` in `magoidb::sql`, step 1 of section 7's order, on three batch calls new in `tables`,
`insert_rows`, `update_rows` and `delete_rows`, so that a refused statement of several rows
changes nothing), was built on 25 November 2026, every step; at its step 1 gate the user took the
batch calls as built. Its section 18 lists what it leaves for later.

Before that, the single-server system (`docs/single-server-plan.md`), was
built on 24 November 2026: at its step 2 gate the user kept the preset's three settings at their
defaults, and at its step 4 gate kept `write_linked`. Its section 14 lists what it leaves for
later (section 5 below).

## 2. To do now

**The planner's older constants measured again** (the user, 23 December 2026): **not started**. The
near-term objective, to be done before more work on the planner. `docs/chunked-rows-plan.md` made a row
read by its id cheaper and set its price and a probe's again, but these were set on the old layout: how
an ordered read is weighed against a sort (`OUT_OF_ORDER`, `EXPECTED_TIMES`, `ON_A_GUESS`), when a
lookup is batched and by how many rows (`BATCH_LENGTH`, `BATCH_ROWS`), and a hop's search
(`HOP_SEARCH`). A constant that is off makes a query slower, never wrong.

- **Run**, on the laptop server, a copy of the tree as it is then, in a release build: part seven of
  `src/sql/tests/costs.rs` whole (`sql_costs_part_seven`), and of part eight B the batches and the hops
  alone (`sql_costs_part_eight_b`, `SQL_COSTS_EIGHT=batched,hops`). Some 2 to 3 hours, by the runs of
  30 November to 2 December 2026: part seven took 1.3, and most of eight B's 5.6 went to its `LIKE`
  cases, left out here.
- **Look first at** `BATCH_LENGTH`, 300,000 rows: a row at random there now costs about 14 rows walked,
  in two rounds of three, so a batch may gain nothing at that length. Then at the three that weigh an
  ordered read. Little is expected of `HOP_SEARCH`, since indexes are stored as they were, or of
  `BATCH_ROWS`.
- **Then** new values are proposed where the runs show one off, with the plans that move, and the user
  decides.
- **Not in it**: part eight A (11 hours or more, some of its cases stopped or capped) and the rest of
  eight B, so `OUTER_STEM`, `TRIAL_SHARE`, `KEPT` and `ITEM_SET_MAKING` stay as they are; and
  statistics of how an index's order follows the ids', which would gain more than any constant and
  needs a plan of its own (section 8, "What the chunked rows leave").

**The SQL server keeps its last administrator** (the user, 21 December 2026): **built the same day**.
A `DropProfile` or a `PutProfile` that would leave no enabled administrator is refused,
`LastAdministrator` (206), and changes nothing; two at once conflict, by a row each writes of the
administrator that stays (`keeps_an_administrator`, `server/src/profiles.rs`).

**A block other clients filled or closed uses no attempt of a write** (the user, 22 December 2026):
**built the same day**. `partition_tests::local::on_local_threads` had failed now and then since
November with `Store(Unavailable)`, a timeout under load being the guess. It was none: a write that
was handed three blocks in a row that others had filled (`Full`) or closed to be sealed (`NotOpen`)
before it reached them gave up within some 35 ms, every server well. Such a block now counts only
once the window's budget of `max_attempts` request timeouts is spent (`write_window`,
`src/block_store/cluster.rs`; its tests in `cluster/tests/refusals.rs`). Real blocks, of 32 MiB,
made it far rarer than the test's of 1 KiB; how rare was not measured.

**The seal restart test's two faults** (the user, 22 December 2026): **fixed the same day**, in the
tests alone. `engine::tests::shapes::a_restart_after_a_stop_part_way_through_a_seal` had failed once
on 5 December 2026, its message not captured. Under heavy load it failed in two ways, neither of them
its last assertions, which that entry guessed: a sync of the lookup service's journal took 1.5 to 1.7 s,
longer than the clients' three tries of 500 ms, so a write was `Unavailable`; and its scan of the block
server's directory read an open file that the server had just replaced with the sealed one. The tests that
sync now have the default request timeouts (`synced`, `src/engine/tests/support.rs`), the sync thread's
test among them, and the scan passes over a file that is gone.

The last plan built, `docs/chunked-rows-plan.md` (section 1), leaves what is in section 5, "The
table model", and section 8, "What the chunked rows leave". The one before it,
`docs/sql-from-rows-plan.md` (section 1), leaves what is in section 8, "What the from-rows plan
leaves". The one before it, `docs/welcome-limits-plan.md` (section 1), leaves what is in
section 5, "The SQL server". The one before it, `docs/sql-in-list-plan.md` (section 1), leaves what is in
section 8, "What the `IN` list's plan leaves". The one before it, `docs/directory-sync-plan.md` (section 1), leaves what is in
sections 4 and 5. The one before it, `docs/js-client-plan.md` (section 1), the JavaScript
library for the SQL server, leaves what is in section 5, "The SQL server", beside what the server
plan leaves. The one before it, `docs/sql-filter-order-plan.md` (section 1), leaves what is in
section 8, "What the filter-order plan leaves". Between those two and the directory plan (7 to 15 December 2026) no plan was built:
the client guide and the protocol document were rewritten, the crate's modules came to be named
under `magoidb`, and a license and a root `README.md` were added.

## 3. The user's decisions, a record

Nothing waits for the user's decision. What follows is what was asked and how it was answered, the
latest first.

**The planner's prices with rows in chunks, and `repack`, the gates of steps 5 and 6 of
`docs/chunked-rows-plan.md`**: **decided by the user on 23 December 2026**, each as recommended. A
row by id is priced at 10 up to 300,000 rows, 25 at 1,000,000 and 30 at 3,000,000, and a probe at 9
to 300; `MET_SHARE` is a half, from a quarter; and `repack` is left unbuilt. The other choices were
11 at every length, which took a read in a shuffled index's order that is three times as slow at
1,000,000 rows, and 90 there, which left other gains.

**How many subqueries in `FROM` hand their rows on at a time, step 4's gate of
`docs/sql-from-rows-plan.md`**: two, **kept as built by the user on 22 December 2026**, no case measured
slower by more than 2%. The other choices were three, which showed no cost in stack in steps of 64 KiB, or
no limit, with 640 KiB in place of 448 as what `depth` holds.

**The assumptions of `docs/reclaim-space-plan.md`**, written on 23 December 2026: sixteen, each with its
other choice, **all confirmed by the user the same day**, after two reviews. The ones that decide most:
- 4 and 14, the user's own: every version is kept until an administrator sets a window, and blocks no
  version ever used are cleared by default;
- 2 and 3: unfinished work is protected for 24 hours, and refused after that;
- 1 and 16: sealed files are rewritten under the same block ids, and partitions are put in groups that
  share no block file.

The plan is built (24 December 2026). Its gates' decisions are in its Implementation notes.

**The assumptions of `docs/sql-from-rows-plan.md`**, written on 22 December 2026: ten, each with its
other choice, **all confirmed by the user as written the same day**. The ones that decide most: only
where the block around runs once (2); a `LIMIT` alone gives its rows as they come, for every statement
(3); an error in a row not reached is not raised (4); and at most two subqueries hand their rows on at a
time, decided again at step 4's gate (5).

**The assumptions of `docs/welcome-limits-plan.md`**, written on 22 December 2026: eight, each with its
other choice, **all confirmed by the user as written the same day**. The ones that decide most: fixed
fields at the end of `Welcome`, the version still 1 (2, 3); and the pool lowers its cap and its ping to
the server's (6, 7).

**From how many elements an `IN` is searched, step 3's gate of `docs/sql-in-list-plan.md`**: 4, **kept as
built by the user on 22 December 2026**, with the one loss measured, a value that is always the first
written, 3 to 4% of a query among 4 constants and 11% among 100. The other choice, the first element
compared before the search, is entered in section 8.

**The assumptions of `docs/sql-in-list-plan.md`**, written on 22 December 2026: eight, each with its
other choice, **all confirmed by the user as written the same day**. The ones that decide most: sorted
at the first row that needs it, not when the plan is made (1); lists of constants alone (3); and one
value, not rows (4).

**Where the directory is synced, step 4's gate of `docs/directory-sync-plan.md`**: in the handler, **kept
as built by the user on 22 December 2026**. Measured on the laptop server: putting a sealed file in place
took 8.7 ms at the mean against 5.3, slower in all 8 pairs of runs, and no number a client sees moved. The
other choice, in the service's next sync job with the deletion and the answer held until it ends, is
entered in section 5.

**The assumptions of `docs/directory-sync-plan.md`**, written on 21 December 2026: eight, each with
its other choice, **all confirmed by the user as written the same day**. The ones that decide most:
the names above the block servers' are part of the work (2); the sync is made in the handler (3); and
a failed directory sync stops the server (4).

**The pool's defaults, step 8's gate of `docs/js-client-plan.md`**: 1 to 4 connections, 8
transactions on one before another is opened, 32 in all, 30 s to wait for a place, 60 s idle, **kept
as built by the user on 6 December 2026**. Measured on the laptop server the same day (Node installed
there with the user's word, the tests passing on Node 22 and 24; the plan's Implementation notes):
through the pool, 32 workers' point queries ran as fast on 1, 2 or 4 connections (18,119 to 22,260 a
second) and slower on 8 (15,925 to 19,815); `perConnection` changed nothing measured; commits were the
disk's to pace at some 220 a second whatever the settings; and the library on one connection carried
as many point queries as the Rust client on 32 (22,683 against 22,853 a second), on a connection
each only 13,185.

**The assumptions of `docs/js-client-plan.md`**, written on 6 December 2026: twenty-four, each with
its other choice, **all confirmed by the user as written the same day**, in one answer, a review's
recommendation of each with its reason: **no assumption of the plan is open**. The ones that decide most: a number sent as an INTEGER where it is an
integer, else a REAL, with `real()` and `integer()` to say it (3); an INTEGER read as a number, one past
2^53 - 1 failing its statement, `bigint`s on request (4); `begin` returning at once with its statements
sent behind it (6); the commit's "only if no statement failed" set where a statement had no answer yet
(7); and the pool sharing connections among transactions rather than giving each its own (15).

**The assumptions of
`docs/sql-filter-order-plan.md`**, written on 6 December 2026: twelve, each
with its other choice, **all confirmed by the user as written the same day**, in one answer, a
review's recommendation of each with its reason: **no assumption of the plan is open**. Decided
before it was written: SQLite's order is not emulated. The ones that decide most: the rule itself, those that cannot fail first and the rest as written, the
recommendation the user asked a plan for (1); filters only, values left to right (2); ordered once
where the conditions are rewritten (5); the estimate following the order (6); and a switch, off
for the exact checks, the default held to the rule that no error is added (10).

The plan is built (6 December 2026); its gates' decisions are in its Implementation notes.

**The assumptions of `docs/sql-rule14-items-plan.md`**, rewritten on 5 December 2026: twelve,
each with its other choice, **all confirmed by the user as written the same day**, on a review
whose four watch-outs are folded into the plan (its section 12). The ones that decide most:
- 1: the measurement first, with `Weigh::Always`;
- 4 and 5: the price, and past the budget alone (gate 1 then took the price within the budget
  too, its criterion 4, and the set's making at 4.0);
- 6: a conjunct left holding a subquery does not stop the item.

The plan is built (6 December 2026); its gates' decisions are in its Implementation notes.

**The assumptions of `docs/commit-log-plan.md`**, written on 5 December 2026: nine, each with its other choice,
**all confirmed by the user as written the same day**. The one that sets its reach is the first: the files are not
cut, so every version stays readable. Reclaiming space has since been built, and leaves them uncut too (section 5).

**The assumptions of `docs/sql-stop-plan.md`**, written on 4 December 2026: nine, each with its
other choice, **all confirmed by the user as written the same day**. One point was decided before it
was written: a write can be stopped, and its transaction is then over.

**The assumptions of `docs/sql-server-plan.md`**, written on 3 December 2026: sixteen, each with its
other choice, **all confirmed by the user as written the same day**. Its three decided points are in
section 1, and what it leaves for later in section 5, "The SQL server". Six more, 17 to 22, came with
batches and stopping on 4 December 2026: five **confirmed as written the same day**, and one decided
otherwise (18: a batch that fails leaves its transaction open, as SQLite does).

**The assumptions of `docs/sql-alter-table-plan.md`**. Written on 2 December 2026 with no
question asked first, ten assumptions, each with its other choice. The three that set its reach,
**confirmed by the user as written the same day** with 8, each put with its other choices, and
the other six together at the user's word: **no assumption of the plan is open**. The three:
the two `RENAME`s left `Unsupported` (1); a `DEFAULT` on `ADD COLUMN` the fill value alone, not a
default an `INSERT` that leaves the column out takes, a departure from SQLite that keeps the
decision of 21 November 2026 (2); and `CREATE TABLE`'s `DEFAULT` left `Unsupported` (3). The
others: a `DEFAULT` settled as a `LIMIT` is, with no parameter (4); `PRIMARY KEY` and `UNIQUE`
on `ADD` refused, as SQLite refuses them (5); a `DROP` of an indexed column refused by the layer
with a span (6); `EXPLAIN`'s lines and no fill in `system.columns` (7); script tests in the
folders there are (8); a NOT NULL column's fill required on an empty table too (9); what is left
(10). The plan is built (3 December 2026).

**The assumptions of `docs/sql-new-reads-plan.md`** (stage 8). The plan was written on 1
December 2026 with no question asked first, twenty-two assumptions, each with its other
choice. The four that set its reach were put to the user the same day, each with its other
choice, and **confirmed as written, all four**: one plan for the stage, not three as stage 5
was (1); an index's slots as they are, a read alone giving ids, counts and the first
column's value, with no index that holds its columns' values planned first in `tables`
(2); lookups a batch at a time in the plan (11); and the row a `max` shows among its ties
kept as today, where SQLite 3.50.4 shows the index's last (12). **The other eighteen were
settled as written** the same day, at the user's request after a review against the source:
**no assumption of the plan is open**, and the plan is built (2 December 2026), its gates'
decisions in its Implementation notes. Of the eighteen, the ones that decide most: the lookup giving way to a keyed hold by the
estimate alone (5); a slot priced in every read of an index, which moves existing
estimates a little (6); a lookup's value that can fail taken, its outer row read as today
where it fails (7); a grouping by hops and a skip tried on a table not analysed, within an
eighth of the read they stand in for (14); and `docs/sql-rule14-items-plan.md` left unbuilt
until the plan's gate 1 (20), rewritten and built since (6 December 2026).

**The assumptions of `docs/sql-ordered-reads-plan.md`** (stage 7). The plan was written on
30 November 2026 with no question asked first, twenty assumptions, each with its other
choice (two changed and one added by a review the same day, and six changed for the
heuristics the user asked for after it). **The user confirmed all twenty as written the same
day**, in one answer, given as a review's recommendation of each with its reason: **no
assumption of the plan is open.** The ones that decide most: one plan for the stage (1); an order read only with a `LIMIT` (2); ties left unpromised for the new reads,
a scalar subquery's tied value among them (3); a join's fallback a second list of reads,
the cheapest loops sorted, and the same loops sorted, by a heuristic, where a conjunct
holds a subquery (4); a join weighed on guessed numbers too (5); every cut of an estimate
leaving a held table's read whole (7); a read on a guessed length taken by a wider margin
(9); three new numbers, each starting unmeasured (16); a grouping read
in its keys' order only where it gives today's rows (13); and stage 6's rule 14 lifted
outright where the block sorts whatever is done, and by the runs the block may make where
an index holds its keys, decided at the plan's second gate (15).

**The assumptions of `docs/sql-subquery-joins-plan.md`** (stage 6). The plan was written on
29 November 2026 with no question asked first, twenty-one assumptions, each with its other
choice. The seven that decide most were put to the user the same day, in two rounds, each
with its other choices and an example. Confirmed as written, four: the plan's reach, the
rewrite with results kept by captured values (1); a statement runs wherever its reference
runs, a subquery with a conjunct that can fail left as it is (6); an INTEGER `sum` not
taken below a join (7); a set never read first where the order of a block's rows reaches a
value (21). Decided otherwise, three: both forms in this plan, the set first and then the
semi-join's group for what a set cannot take, where the plan had the set alone (2); a rule
first (rewritten where no index answers the correlation), the estimate's weighing built
too and switched on only if the measurement on the laptop server shows it picks the faster
way, where the plan had the estimate (3); and every level of a nest rewritten, where the
plan had the innermost alone (9). The plan was reworked for them the same day, and the
nine assumptions the decisions brought (22 to 30) were put next, with the rest. All
confirmed as written: the group stays in the plan after its measurement's gate, once the
user was told it does not take a set too large to hold, as had been said when it was first
asked (22); a group's table placed anywhere after the tables its `ON` reads (23); the rule
read from the subquery's plan, not the schema (25); the rule the default only after the
measurement, form by form (26); results kept for every correlated subquery, 1,024 a
subquery, the estimate unchanged (15); a block of one table with sort keys and a `LIMIT`
left as it is until stage 7 (11); only an equality of bare columns correlating a set (8);
a set bounded by `HOLD_BYTES` at its estimate (13); uncorrelated subqueries left (14); an
`UPDATE`'s and a `DELETE`'s own `WHERE` not reached (17); a set that would be a product
refused (27); and a `NOT IN` over NULLs and the quantified comparisons left for later (10
and 30), which the user asked to have noted here as work to do later (section 8,
"Subqueries"). The last ten (4, 5, 12, 16, 18, 19, 20, 24, 28, 29) the user approved
together as written. **No assumption of the plan is open.**

**The gates of `docs/sql-subquery-joins-plan.md`** (stage 6). Its step 5 gate, decided by the
user on 29 November 2026 after the measurement on the laptop server: the rule the default
for all five forms, with two checks more than its section 9 (the query can keep more than
one row; for `EXISTS` and `NOT EXISTS` the correlation's outer columns a key of its rows,
and an `EXISTS` under no `LIMIT` without a sort key); the estimate's weighing not the
default; the group (steps 8 and 9) left out, entered in section 5; step 7's stack kept,
`depth`'s nest 15 deep. Its step 6 gate, every plan of the suite the rule moved (the tests
that count runs or pin a run's text planned under `Rewrites::Merges`, and one script case
made a comparison), kept by the user the same day, with the departures listed with it (its
Implementation notes). Nothing of the plan is open.

**The assumptions of stage 5's three plans** (`docs/sql-estimate-plan.md`,
`docs/sql-counts-plan.md`, `docs/sql-statistics-plan.md`). The stage was written on 28
November 2026 as one plan with no question asked first. The five assumptions that set
its reach were put to the user the same day, each with its other choices. Decided
otherwise, one: the stage is three plans, not one in three parts, written and built in
the order the estimate, the count, the statistics (asked as a question of its own).
Confirmed as written, four: statistics gathered by a statement and left to age, not
kept by each write (the statistics plan's 1); kept in `tables`, a record a table (its
2); the numbers written by `EXPLAIN ESTIMATE`, and `EXPLAIN` unchanged (the estimate
plan's 1); and a count made each time a plan is made, bounded by the table's length and
the number of ranges (the counts plan's 1). Put next, the same day, each with an
example, and confirmed as written: `SET_VALUES` goes, a set sized by its subquery's
estimate (the estimate plan's 2; the user had kept it at the subqueries plan's step 7
gate to revisit with this work); that plan's two rules are timed on the laptop server
with the counts plan's step 6, not by a step of its own (its 12); and an index is picked
by cost only on a table that is counted, a shorter one keeping the rule (the counts
plan's 2 and 3). And, after the user asked for each choice's gains and costs: every
subquery's block is estimated, a statement's own top block only under `EXPLAIN
ESTIMATE`, so that a plain statement of one table reads nothing when planned (the
estimate plan's 3; the other choice was every block). Then four more, each with an
example, all confirmed as written: on one table with keys and a `LIMIT` the `WHERE`'s
index is weighed against one that holds the order in the counts plan, not left to stage
7 (its 5); a table grown since its analysis keeps its rows a value, not its number of
values (the statistics plan's 3); `EXPLAIN ANALYZE` is a parse error, where SQLite
3.50.4 explains the statement (its 6); and `ANALYZE` holds every row's indexed columns
in memory, exact and unmeasured (its 5). The smaller ones (the estimate plan's 4 to 11,
the counts plan's 4 and 6 to 11, and the statistics plan's 4 and 7 to 12) the user
approved together as written the same day, without their being put one by one. **No
assumption of the three plans is open.** The counts plan's step 2 gate was decided on 28
November 2026 (`WALK_FACTOR` 64, `BY_ID` the same number, the rest as built), and the
estimate plan's two gates (its step 2, two plans of the suite moved by a subquery in
`FROM` sized by its estimate, and its step 3, none) were kept as built by the user the
same day. The counts plan's step 6 gate was decided on 29 November 2026, everything kept as
built: `COUNTED_ROWS` 1,000, the estimate plan's two rules (a set sized by its subquery's
estimate, a correlated subquery's runs), the measurement (`src/sql/tests/costs.rs`) kept,
and the estimate costing the plan's own pick on every table (its Implementation notes,
step 6). The statistics plan's step 4 gate was decided on 29 November 2026, everything kept
as built: the one statement its statistics made slower (a join of one rate to a million
orders, a table read again where a lookup was faster) left for later, `ROWS_A_VALUE` and the
shares kept, the rows a value kept as a table grows (its assumption 3), and its two
departures (`system.statistics`' `schema` column, and its measurement a test run by hand)
kept (its Implementation notes, step 4).

**The assumptions of `docs/sql-conditions-plan.md` (17) and of
`docs/sql-planner-form-plan.md` (13)** were answered on 27 November 2026. Each plan was written
with no question asked first; the user then went through them question by question, each with
its other choice, and confirmed every one as written (of the second plan, 11 and 13 have no
other choice and were not asked). The ones that decide most: the planning functions are cut in
two, not the conjuncts made again from a finished plan; a common factor leaves an `OR` only
where no statement can newly fail; nothing is carried from a `WHERE` into an outer join's `ON`;
the estimate takes the plan's two rules, which the user kept as written at step 6's gate the
same day, its plans changing as expected; the walk and the
facts are built in stage 2, before anything uses them; and stage 1 is built first. With stage
1's assumption 2 (the `LIKE` points left out) the user asked for an entry here: section 5,
"`LIKE` exploits indexes when able".

**The assumptions of `docs/sql-explain-plan.md`** were all answered on 27 November 2026.
Four were decided before the plan was written: `EXPLAIN` is a statement and `Plan` has a
`Display` form, with no new directive in the script files (1); it is spelled `EXPLAIN
<statement>` and gives one TEXT column, a row a line, where SQLite 3.50.4's bare
`EXPLAIN` gives bytecode and its `EXPLAIN QUERY PLAN` four columns (2); the text is the
plan as made, nothing run and no number shown (3); and the script tests take a folder of
their own, `sqltests/explain/` (4). The twenty-two that were the plan's own (5 to 26)
were put to the user question by question, each with its other choice, and every one was
confirmed as written, assumption 9 first: a source's alias is kept in `Source`, so that
the text names a table as the statement did, as SQLite's does, at 16 bytes more in
`Node` and two plans that differ only in an alias no longer equal. Three say what a
statement gives: `EXPLAIN QUERY PLAN` and `EXPLAIN EXPLAIN` are parse errors (6 and 7),
`EXPLAIN` runs nothing, an uncorrelated subquery included (12), and a schema statement is
explained too, where SQLite gave no rows (25). The plan is built.

**A NULL folded from a typed expression is written `NULL`** (`docs/sql-explain-plan.md`,
step 3, found by `explain_round`). The binder folds `CAST(NULL AS REAL)`, and any constant
expression that gives NULL, to `Bound::Const(Null)`, and the plan keeps no type for it,
so `floor(CAST(NULL AS REAL) / i)` is written `floor(NULL / i)`, which `floor` refuses
when the text is planned again (`NULL / i` is an INTEGER). The values are the same; the
text alone loses the type. The round trip counts such expressions apart (2 to 6 in
10,000). The user's decision, 27 November 2026: left as it is (the plan keeps `Bound`
unchanged). The other choice was a typed NULL kept in the plan and written `CAST(NULL AS
REAL)`, a change to `Bound` or to the binder's folding.

**The assumptions of `docs/sql-union-plan.md`** were all answered on 26 November 2026. Four
were decided before the plan was written, each with what SQLite 3.50.4 gave beside it, all
departures from SQLite: an INTEGER across from a REAL in one column of a `UNION` is refused
(1), where SQLite mixes any types; a TEXT column's collation is settled as a comparison
settles it, two that differ refused, under `UNION ALL` too (2), where SQLite takes the
leftmost `SELECT`'s that has one; a sort key is any expression over the result columns,
named by the first `SELECT` (3), where SQLite takes a name of any `SELECT` and no other
expression; and the script tests go in the folders that are there (4). The twenty that were
the plan's own (5 to 24) were put to the user question by question, each with its other
choice, and every one was confirmed as written. Four of them say what a statement gives:
with no `ORDER BY` a plain `UNION`'s rows come as first met, so that a `LIMIT` alone takes
the first met where SQLite takes the first of its sorted rows (5); `EXISTS` leaves the
select items out only where the compound has no plain `UNION` (8), as SQLite ran; `-0.0`
is not `0.0`, as for `DISTINCT` here, where SQLite gives one row (10); and two result
columns of one name are `Ambiguous` where a sort key names one, where SQLite takes the
first (14). The plan is built, every step.

**The subqueries plan's step 7 gate** (`docs/sql-subqueries-plan.md`, step 7 and its
Implementation notes). Measured on the development PC and the laptop server: an `IN`'s set read
through the index against a scan crosses at the rule's edge (`n * SEARCH < length`) on the
server, 999 values on 100,000 rows costing 0.083 s each way, and at about 1,050 values on the PC;
a point of the set costs some 145 to 155 rows walked on the server. A correlated subquery costs
what the join of the same rows costs where its column has an index, and a correlated `count(*)`
13 times the join where it has none; a correlated `EXISTS` costs less than the join either way.
Three questions: whether the rule of the set keeps `SEARCH` (100) or takes a number of its own;
whether `SET_VALUES` (10), which nothing measures, moves; and whether one of the plan's section
20's first four (a subquery made a join, a correlated result kept by its captured values) is
planned next. Passed on 26 November 2026: the user kept both numbers as built for now, to be
revisited after or during the query optimization work (section 8), which lists the first four
of section 20 too; none is planned next.

**A row `BETWEEN` nested through its operand grew as a power of two**
(`docs/sql-row-values-plan.md`, step 7 of its Implementation notes). The plan binds `x BETWEEN
low AND high` of rows as `x >= low AND x <= high`, the operand's elements bound once and copied
into both comparisons (its assumption 8, confirmed by the user). Nested through an element,
`WHERE (((i, i) BETWEEN (1, 2) AND (3, 4)), i) BETWEEN (FALSE, 1) AND (TRUE, 4)` and on, each
level copies the one below twice: in a release build, at 18 levels (775 bytes of text) the
plan's `Debug` form is 193 MB and planning takes 0.32 s, each doubling a level; the parser
takes 30 (1,255 bytes), where the bound tree would outgrow any memory, so a statement of about
a kilobyte can exhaust it while it is planned. Three choices were put to the user: keep it;
share the copy (an `Arc`, which bounds the memory but not the time, each level still evaluating
its operand twice); or a form of its own that holds and evaluates the operand once (the plan's
section 16), which bounds both. **Decided on 26 November 2026: the form of its own**, built the
same day (the plan's Implementation notes, "After the build"): `RowForm::Between`, one conjunct,
each element of its operand evaluated at most once, read through an index as a range of both
bounds that stays in the filter; `depth` now holds it nested 30 deep.

**A departure from SQLite the build found** (`sqltests/subqueries/writes.sqltest`): an `UPDATE`
whose subquery reads the table it writes sees the table as the statement found it, as the plan's
section 12 says, so `UPDATE a SET x = (SELECT sum(o.x) FROM a o WHERE o.id <> a.id)` over 10, 20 and
30 gives each row the sum of the others' old values, 50, 40 and 30, where SQLite 3.50.4 sees
the rows it has already written and gives 50, 80 and 130. Written down as the plan has it, in the
guide and the script, and accepted by the user on 26 November 2026, as the SQL standard has it.
Only a correlated subquery in an `UPDATE`'s `SET` that reads the target differs: SQLite 3.50.4,
run the same day, gave the same rows as this layer for an uncorrelated one in `SET`, a correlated
one in an `UPDATE`'s or a `DELETE`'s `WHERE`, and an `INSERT` whose source query counts the target.

**A shape of the subqueries plan's depth test overflows on 448 KiB** (step 8 and its
Implementation notes): an alias of the tallest select item (126 `+`) named in the tallest `ON`
(126 more), which doubles the bound tree's height, overflows while it is planned, under
`join::planned`'s frame, and passes on 512 KiB; every other shape, sixteen nested subqueries of
each form among them, passes 10 runs of 10 on 448 and on 416 KiB. The user kept it as it stands
on 26 November 2026: the shape stays in `depth`, which passes on the 1 MiB it runs on and fails
when measured on 448 KiB; the chain is not shortened and `join::planned`'s frame not made
smaller.

**The assumptions of `docs/sql-subqueries-plan.md`** were all answered on 26 November 2026. The
twenty-three that were the plan's own (4 to 23 and 26 to 28) were put to the user question by
question, each with its other choice and with what SQLite 3.50.4 gave where it was run, and
every one was confirmed as written.

**A `WHERE` finds a select item's alias, as SQLite's does** (the plan's assumption 25; the user,
26 November 2026): in every query, a statement's own and a subquery's, after a column of the
name. It reverses the expressions plan's section 3 ("the `WHERE` cannot use it"), a rule the
user called wrong and one that should not have been agreed to. It was raised by a subquery,
where the old rule would have bound such a name to a column of the query around it, silently,
and it is built with the subqueries plan's step 1. `SELECT y AS x FROM b WHERE x > 150` was
`NoColumn` before it. Three assumptions it brought were confirmed as written the same day: an
`ON` finds an alias too, as SQLite's does (26; narrowed by the review to an `ON` outside every
group: an outer join's `ON`, or one before a `RIGHT JOIN`, that reads a later table through an
alias is `Invalid`, as SQLite refuses it); two aliases of one name are `Ambiguous` wherever
one is named, where SQLite takes the first (27); and a subquery sees an alias of the query around
it where a name in its place would, as SQLite ran, its value taken when the subquery is run (28).
And an `ON`'s subquery sees only what the `ON` sees (8), where SQLite lets it name a later table.
After the review, a name in an `ON` inside a subquery of a table written after that `ON` is the
error it is in a query of its own, `NoColumn` or `NoTable`, not looked for outside (the user, 26
November 2026; it had been looked for outside, and SQLite takes the later table's column).
The last thirteen, confirmed as written too: a subquery run only when an expression reaches it
(4), as SQLite; an uncorrelated one run at most once and kept in memory, a correlated one run
each time with nothing kept (5); an `IN`'s set read through the index only where its searches
cost less than a scan (7); `EXISTS` not evaluating its select items (11), as SQLite; the texts of
the refusals (13); a subquery in `FROM` run whole, once, into memory outside the budget (15);
the estimate's unmeasured numbers (17); a read whose ranges are made at run time never read in
the index's order (18); a bare `?` numbered by the text (19); nesting to the parser's 16, measured
at step 8 (20); a correlated subquery never a range's value (21); each run of a subquery with its
own budget of held tables (22); and the tests' choices (23).

Six were confirmed as written on 26 November 2026, each a departure from SQLite: a subquery
whose value makes a range of an index is run when that read opens, the one exception to the
promise that a plan never fails where a scan runs (6); an aggregate in a subquery that reads
only the query around it is refused, where SQLite makes it the outer query's (9); `LIMIT
(SELECT ...)` is refused (10); `x IN (SELECT c ...)` compares as `x = c` would, two columns of
different collations refused (12); a subquery in `FROM` sees nothing outside itself (14); and
two of its columns of one name are `Ambiguous` when named, an untyped NULL column refused (16).
The same day the user decided that no subquery is made a join in the plan, with the build
keeping the way open (24; section 5, "Correlated subqueries made joins"). Three were decided
before the plan was written: subqueries run in writes too, the script tests take a folder of
their own (`sqltests/subqueries/`), and a scalar subquery of more than one row is an error,
where SQLite takes the first row.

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
record handle, fails its `commit` (`.claude/rules/engine.md`).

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
  GiB). `docs/operators/operations.md` section 7 tells an operator to raise `ulimit -n` for such loads.
- An alias of an `AND` named in an `AND` is one conjunct, an `AND` itself: `Binder::logical`
  takes into its `AND` the pairs of a row `=` alone, so with `a = 1 AND b = 2 AS m`, `WHERE m
  AND c > 0` scans where `WHERE a = 1 AND b = 2 AND c > 0` reads `a`'s index, and no rule of
  `docs/sql-conditions-plan.md` and no estimate sees inside it; the rows are the same. A factor
  taken out of an `OR` whose arms hold such an alias is one too. The comments that said no
  conjunct is an `AND` (`index::conjuncts`, `conditions.rs`, `Binder::logical`) were
  corrected after the review of `docs/sql-planner-form-plan.md` (28 November 2026), which
  found it; flattening it in the binder would change the plans of such statements. The
  executor takes its operands in turn wherever it is a filter's conjunct (the from-merge
  plan's "The second review"), but a join places it where all its tables are read, where
  SQLite places each operand at its own: with `m` an alias of `a.p > 0 AND b.q > 0`,
  `FROM a CROSS JOIN b WHERE m AND abs(a.s) > 0` fails here over a row of `a` whose `p` is
  NULL and `s` the least INTEGER, its `abs` at `a` evaluated before `m`, and runs in
  SQLite 3.50.4, as both run it with `m` written out.

### Durability and robustness

- A damaged byte in the middle of a partition's log file drops every entry after it at the next start, with no
  error: the member cuts the file there, as it does a torn end. With one copy those commits are lost. Found
  writing `docs/commit-log-plan.md`, which limits it to the recent entries, 8,192 to 16,384 (built, 5 December
  2026). Telling a damaged entry from a torn end, so that the good entries after it are kept, is its section
  11's third item (section 5 here).
- On Windows no directory is synced after a file is created or renamed (the standard library has no such
  call), so names there rest on NTFS's own journal. On Unix each is, before anything relies on it
  (`docs/directory-sync-plan.md`).
- An open block's file lost some other way than by a power loss, such as by hand or by a damaged file system,
  comes back as a complete empty block when a client next uses it (`docs/directory-sync-plan.md`, section 8).
- A system's first start fails if this user can write the directory above it and not read it, since that
  directory has to be opened to be synced; a second start finds the directory made and goes on
  (`docs/directory-sync-plan.md`, Implementation notes).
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

- **`engine::tests::shapes::a_restart_after_a_stop_part_way_through_a_seal` can miss what it looks for**: it
  failed once in some 16 runs on 22 December 2026, in a whole run with two other parts of the suite beside
  it, by its last assertion, "no stop found a seal part way": in none of its eight rounds did the stop, which
  the test does not time, fall inside a seal. No record was lost and nothing timed out, the two faults fixed
  that day. Alone it passed 12 times of 12. Load moving the stop is the likely cause, not reproduced.
  **Suggested, not built** (the user, 22 December 2026: not now): the test waits after its commits until it
  sees a block frozen and not yet sealed (`seal_state`, which it reads already while the system runs), and
  stops then, in place of stopping at once and trying again for up to eight rounds. A seal can still end
  between the look and the stop, so a few rounds stay.
- **`sub_oracle`'s reference and the layer disagree on an error** where a join's `ON` holds a
  conjunct that folds to a constant NULL (found building `docs/sql-conditions-plan.md`, step
  5): `... JOIN sc m ON m.id = p.id AND ... AND ((NULL, substr(...), ...) = (upper('true'),
  substr(m.n, 9007199254740993, -1), m.r))`. The row's first pair folds to `Const(Null)`, a
  conjunct that reads nothing, which the joins plan places at the first table, so no pair
  is tried and no row comes; the reference evaluates the `ON` from the left, NULL not
  stopping its `AND`, and reaches the `substr` of a negative length. The rows agree; which
  operands are evaluated does not, which `docs/client/sql.md` section 5.6 allows, and the
  oracle holds the error exactly. Not met by the oracle's statements as they are drawn:
  the step drew its new equalities by a second generator, so that every statement drawn
  before is drawn as it was. Either the reference stops an `AND` at a constant NULL of an
  `ON`, or the oracle allows it.
- Over 8 times its seeds the cluster model test fails on one (seed 42) with read workers, from the
  simulator dropping frames on the link to a worker; its own 8 seeds pass.
- The library's tests take about 41 to 45 s on the development PC (882 tests, 24 November 2026).
  They took 16 s before the read workers, whose hosted worker threads in the simulator cost real
  time at each hand-off, and 25 to 28 s just after; the table model, the SQL layer and the
  single-server plan (the single shape's model tests and the reshape's) added the rest.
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

What each plan's "Later" section leaves that is not built, by area, each with the plan and
section it comes from. An item several plans list is written once.

### To settle before any use beyond exploring

- **Cutting a partition's old entries** (`docs/commit-log-plan.md`, section 11 and assumption 1; partition
  plan, section 18; single-server plan, section 14). Built on 5 December 2026 for the memory: a member keeps
  8,192 to 16,384 entries in memory and its `<id>.log`, and moves the older ones to `<id>.old`, which grows by
  69 bytes a commit for ever. Old versions can be dropped since 24 December 2026, and each partition's cut says
  which are kept, but the entries stay (`docs/reclaim-space-plan.md`, assumption 12): they are some 0.2% of what a
  commit writes, and they answer a commit that is sent again. If they are cut, a replica behind the cut starts from an
  entry's index, epoch and root, which is what the log's start holds. The other choices the plan put aside: `<id>.old` as a file for each
  million entries, which a cut could delete whole and a backup tool would copy once (assumption 2), and
  fewer entries in memory where a server holds thousands of partitions (assumption 3).

### Storage, space and the tree

The first entries are what `docs/reclaim-space-plan.md` leaves. It is built: the space of what no version uses is given back,
and old versions are dropped where a retention says so.

- **Rolling back**, which makes an old version the head again (its section 10). An entry with the old root is easy to
  add. What clients hold is not: a `tables::Db` has row ids leased from the versions rolled away, and the table's
  counter would go back and hand them out again. It needs a plan of its own.
- **Joining thin block files** (section 10). A file that is written again keeps its id, so files get smaller and their
  number falls only as they die whole. After a year of one commit every 90 seconds there were 3,488 files for 1.1 GiB, and
  5,946 for 1.8 GiB with a snapshot a day. A start with nothing cached took 1 s and 3 s.
- **Unfinished work that holds the line back** while it runs, in place of the 24 hours of `unfinished_for` (section 10 and
  assumption 3). A transaction or an upload could then take longer than that.
- **The sweeper over several machines** (section 10), which waits for a transport between them. The lookup service would have to
  give each marker and collector to a server, and to another when that one is lost.
- **Moving a partition to another group** (section 10), which means writing all that it holds again.
- **Shortening the lookup service's journal**, which only grows (section 10).
- **The daily check reads all links of a partition.** With every version kept they grow with the history. By the measured
  sizes, 90 days of 10 commits a second would be some 16 GB to read a day (step 6's notes). That has not been measured.
- **The sweeper on a tree much larger than its cache** has not been measured (`docs/reclaim-space-plan.md`, step 2's
  numbers). It reads the branches of the older version again there.
- **The SQL server has no option for the sweeper's settings**, such as `unfinished_for` and `clear`. It runs with the
  library's defaults.
- **A commit loop does not start again after `Reclaimed`.** `transact` runs its closure again only for a rejected commit, and this
  error comes from a read inside the closure. A transaction gets it only if its version is dropped while it is open, or if
  it reads back work of its own that is a day old. The JavaScript library's loop does run it again.
- **The daily check does not walk the snapshots**, only the newest version of each partition (`docs/reclaim-space-plan.md`,
  step 7). A fault that loses a snapshot's block is found by whoever reads the snapshot.
- **The daily pass reads the files of snapshots several times over.** It asks for what is used in pieces of 16,384 blocks, and
  each piece reads at least a page of every file that reaches into it. With 149 snapshots of a small partition it read 32 MiB
  where the files held 11 MiB. A large partition with thousands of snapshots has not been measured.
- **Snapshots are chosen by time alone.** There is no call to keep one version of the user's choice, and a snapshot can be
  dropped only once it is the oldest. A rule with moments further apart does not thin those there are.
- **A stopped group cannot be started again on a running SQL server.** `admin space DIR --restart` needs the server stopped.
- **A block with a server away is not rewritten** until the server is back, or another has taken its place
  (`docs/reclaim-space-plan.md`, step 4).
- **A block server remembers the order of its messages for each freed block** until it restarts. That is some tens of
  bytes a block.
- **Node itself crashes at times on Windows** while it runs the JavaScript library (24 December 2026, Node 24.15). The process
  ends with the code 3221226505 (`0xC0000409`) and prints nothing, so a test file fails as a whole, or a snippet of the
  README does. A small program that connects, runs a query and closes crashed once in 1,466 runs, 12 at a time, and an
  empty program never in 6,598. The library has no native code, so the fault lies in Node. The likely cause is a fault in
  libuv, Node's I/O library: turning on TCP keep-alive on Windows passes the system a structure whose size is not set, which can
  overwrite the stack (libuv commit `aabb7651de`). The library turns keep-alive on for each connection. Node 24.16.0 has
  the fix. This is not confirmed: 6,993 small programs with a plain socket and keep-alive did not crash, and a fixed version
  has not been run here. It may also explain the two whole-file failures of 23 December 2026, whose exit codes were not kept.
- **Reclaiming the records of dropped tables and columns** (table model, section 16; schema change, section 14). The
  newest version still holds them, so the sweeper counts them as used. A dropped table needs its records removed. A
  dropped column needs a call that writes every row again, and one that removes its large values' records.
- **Removing a range of keys** in the tree, which `drop_table` and the reclaiming of a dropped
  column would use. (Streaming a large BLOB in, named beside it in the table model's section 16, is built:
  `tables::Db::upload`.)
- **Cloning a range of a record, `clone_range`** (partition, sections 7 and 18): the ends of
  the range fall inside leaves, so their bytes are rewritten and may need merging with their
  neighbours. **Merging inserts in the middle of a record** rests on it (append, section 12).
- **Skipping the subtrees two trees share** when a record is cloned (partition, section 7). (The
  walk that lists the records that differ between two trees, named beside it in the partition
  plan's section 18, is built: `BTree::changed_records_at`.)
- **Appends** (append plan, section 12): a splice addressed by record end, so that an append is
  one descent; appending a hole, so that a write after a seek past the end can be a declared
  append; and packing the right edge's branches full for records written in key order.
- **Compacting automatically**, once records can report how many leaves they have (append,
  section 12).
- **The partial flush on `write_linked`** (single-server, section 14).
- **Batched reads in the B-tree** (throughput, section 12; client API, section 14):
  `read_range` and a cursor's read-ahead asking for several leaves at once, with a batched read
  on `BlockStore` like `write_many`.
- **A block cache shared by every client set in a process** (throughput, section 12; client API,
  section 14). Blocks never change, so it cannot be stale.

### Block servers and syncing

- **The block cache** of the throughput plan's section 8, the one piece of the built plans left
  out: it would answer its hits on the server's thread with no job (throughput, section 12;
  sync thread, section 17).
- **Read workers that hold more than one job**, so that a server hands out more than
  `read_workers` reads in a sync cycle, and **a read worker that answers the client itself**
  (throughput, section 12; sync thread, section 17).
- **Several service threads for one block server**, each holding the blocks of some block ids,
  if one thread's CPU becomes the limit (throughput, section 12).
- **The server-side walk**: a block server following branch entries itself and returning a whole
  path, only if bottom-level round trips still dominate after neighbour reads (block-services,
  section 15).
- **Read-ahead for open blocks** (block-services, section 15), which answer one allocation a
  read.
- **File creation off the service's thread** (sync thread, section 17): `NewBlock` creates and
  syncs a file in its handler (section 4).
- **Appends kept in memory during a sync**, written when it ends, only if the probe shows that
  appends wait for an `fsync`; and **more than one sync in flight**, one for each file (sync
  thread, section 17).
- **A directory's sync off the server's thread**, in the service's next sync job, with the deletion of the
  open file and the answer held until it ends (`docs/directory-sync-plan.md`, assumption 3's other choice).
  It would save the thread some 3.4 ms a sealed block, and needs a state for blocks between the rename and
  the sync, with crash tests of its own.
- **Fewer directory syncs**, by one for several names (`docs/directory-sync-plan.md`, section 8). One a
  block is already rare.
- **Reading the sound chunks of a damaged sealed file** when it is the only copy
  (single-server, section 14).

### Partitions, replication and availability

- **A damaged old entry fetched from another member** (`docs/commit-log-plan.md`, section 11). Today one
  costs that version alone at that member: `view_at` of it and a commit on it are `Unavailable`, and a replica
  that needs it stays behind until another member is primary.
- **A damaged entry in `<id>.log` told from a torn end** (`docs/commit-log-plan.md`, section 11), so that the
  good entries after it are not dropped (section 4, "Durability and robustness").
- **Old entries read on a worker** (`docs/commit-log-plan.md`, assumption 9): they are read on the partition
  server's thread, as its log writes are; read from the disk and not the page cache, each is a seek, and keeps
  the server's other partitions waiting meanwhile. A read worker, as block servers have, would not.
- **Pipelined commits** (partition, section 18; throughput, section 12): evaluating the next
  commit against the last appended entry, and committing several in one entry. Sound under
  Raft's log rules, but it changes the decided rule that one commit is evaluated at a time.
  With it, **the flush's sync and the log's sync as one** (single-server, section 14).
- **The fast path** (partition, sections 4 and 18): a proposal whose base is the head added
  without running the merge function, for types that say it is safe.
- **Replacing a member** that is gone for good or lost its directory, which needs a period in
  which the old and the new set must both agree (partition, section 18); and with it
  **reshaping a running system**, changing members and block sets under load, **adding servers**
  without a reshape, **reshaping in place** for a system too large to hold twice (a record of
  intent and steps that can each be run again), and **a source or target shape that is not
  whole** (single-server, section 14).
- **A primary that steps down** when it can reach the lookup service but not a majority
  (partition, section 18).
- **A highly available lookup service** (partition, section 18; block-services, section 15), and
  **a system without the lookup service**, for a single shape that will never be promoted
  (single-server, section 14).
- **Reads from replicas, and telling clients about a new head** (partition, section 18).
- **Checking declared changes in the service**, by comparing the trees (partition, section 18).
- **Isolation** (partition, section 18; client API and table model, sections 14 and 16): read
  sets, ranges included, as conflicts, chosen for each type. In the table model, checked reads
  would close write skew and phantoms (and let a `WHERE` be guarded at commit, SQL writes,
  section 18); the merge would have to know what other commits wrote.
- **Commits that span partitions**, by a two-phase commit between primaries (partition,
  section 18).
- **Telling the application that a service has stopped**, with its error, in place of timeouts
  (single-server, section 14).

### Networking

- **Real sockets** (block-services, section 15 and "Deferred to the networking work";
  throughput, section 12): threads that read whole frames from many connections into a service's
  channel. Not decided: framing on a stream, how a node finds the lookup service and the other
  servers, authentication and encryption between nodes, whether a server's identity and address
  differ, and back-pressure. With it, **joining a remote system** (client API, section 14),
  **servers on other machines** (single-server, section 14: a promoted system's directories are
  already one for each server), and a reconsidering of **an async runtime**, which is not
  planned (throughput, section 12).

### The SQL server

Left for later by `docs/sql-server-plan.md` (its section 14), which is built:

- **Joining a remote cluster**, once its services have sockets ("Networking", above): a public way
  to make an `Engine` over another connector.
- **Permission allow and deny groups** (its section 9), and a profile changing its own password.
- **Language libraries** beyond JavaScript's (`clients/js/`, `docs/js-client-plan.md`, built), and the
  `sql` shell as a client of a server.
- **Options of `magoidb-server` for its limits** (`docs/welcome-limits-plan.md`, section 8). Only a
  program that embeds `magoidb_server` can change one today. `Welcome` gives a client every limit it
  keeps to, so changing them is safe for clients.
- **A connection of the JavaScript library that pings itself** without a pool (the same plan, section
  8): one kept silent for the server's 10 minutes is closed.
- **Left for later by `docs/js-client-plan.md`** (its section 16; the plan is built):
  Deno and Bun, which may run it through their Node compatibility, and browsers (through a gateway,
  since a browser opens no raw TCP socket); publishing to npm, and keeping versions; a pool over
  several servers; typed rows and a query builder over the library. What the server plan leaves that a
  library would take up at once is entered below: asking after a commit whose connection was lost,
  statements prepared on the server, and one statement with many sets of parameters.
- **Left by the review of the JavaScript library** (`docs/js-client-plan.md`, "A review after the
  build"): the pool's calls given a signal aborted already reject with the signal's reason, where a
  connection's reject `Cancelled`, nothing sent either way.
- **Asking after a commit whose connection was lost**, by a token the client chose (its assumption
  10).
- **Rows sent as they are read**, in place of a whole result in memory (9).
- **Large values, further** (its section 7): TEXT, an upload taken up again after a lost connection,
  larger leaves for them, `INSERT ... SELECT` of one without loading it, references from a join (16),
  and an index on a value's first bytes (15).
- **A commit that stores a value of more than some 60 GiB**, worked out and not run: an upload has no limit of
  length (the user, 4 December 2026), but a commit off the head clones its leaves' places one by one in the merge,
  which may take 30 s at the most, so beside other commits it could stay in doubt for good. Cloning whole subtrees
  (section 5, "Skipping the subtrees two trees share"), or larger leaves, would lift that, and the memory it takes,
  which grows with the value too (591 MiB at the peak for 4 GiB, 914 MiB for 16).
- **Statements prepared on the server**, which would save the parse alone.
- **Listing databases** for a profile that is no administrator. The lookup service lists its
  partitions to the sweeper (`ListPartitions`), but no client call or request asks for that. An
  administrator finds the names in the report of `retention`.
- **One statement with many sets of parameters**, in place of a batch's part for each; and **a batch run
  again by the server** after a conflict (21).
- **SCRAM** beside TLS (5), **a transaction of one statement run again by the server** (7), and **a
  list of databases for each profile** (12).

### Stopping a statement

Left for later by `docs/sql-stop-plan.md` (its section 11), which is built. A statement may take 2
seconds to stop, and about 5 at the most (the user, 4 December 2026). A wait for
block servers that do not answer does not count against that (the user, the same day). The sort in
an index build took 1.2 s for a million rows of text, and grows with the table:

- **Stopping a wait for a block server**, by waiting in short slices.
- **A limit on the memory `tables` takes**: a write's copies, an index build and `ANALYZE`.
- **A stop in an index build's sort.**
- **Savepoints**, so that a stopped write need not end its transaction ("SQL writes", below).
- **A time limit and Ctrl+C in the `sql` shell.**

### Client API, collections and data models

- **An async wrapper** that runs calls on a thread pool (client API, section 14).
- **Write handles that skip the tree's bound walks** by passing the start they know; it saves
  CPU only (client API, section 14).
- **A `PendingCommit` that outlives the process** (client API, section 14): an encoding for it,
  so that an application can store it, with the commit id known before the commit
  (`PartitionClient::next_commit_id`, which exists), and resume after a restart.
- **Telling an appender where its bytes landed**, in the commit's reply (append, section 12).
- **A transaction that survives a rejection**, rebased on the new head (data model, section 20).
- **A file system model** (directories, metadata, renames), the other model the layer is for;
  whether it joins the library is the user's to say (data model, section 20; the partition
  plan's section 18 had filesystem-style functions).
- **For models** (data model, section 20): a limit on a log's length, checked at commit, so that
  a transaction too long to replay fails early (the table model's section 16 asks the same for
  its row entries); `RecordMut` and `Appender` over `Edit`, for a model that streams in its
  merge; a three-way merge of the entries of one sorted record, if several models write the
  same one; validation on the head, for models that do not trust their clients; and a true
  system key known to every layer, if one is needed.
- **Collections** (collections, section 15): a handle kept open over several calls, loading many
  sorted elements at once (these two to be decided by the batch test's numbers), `Tx::replace`
  so that `replace_at` is one edit, delimited values that are
  not strings (which need escaping), floating-point elements (which need an order chosen),
  iterating a delimited collection backwards, and a load tool scenario for these calls.

### The table model

From its section 16 and the schema change plan's section 14; foreign keys, `CHECK` and
defaults are under the SQL schema below.

- **The column layout**: a sorted list of row ids gives each row a position, each fixed-width
  column is a list of slots at those positions and each TEXT column a map from row id. It needs
  a fixed-width list whose width is known at run time. And **a row a record**, a third layout,
  found in one walk (as a row is now, in chunks) and merged by the record rules at a block a row, to
  be measured beside the others.
- **What the chunked rows leave** (`docs/chunked-rows-plan.md`, section 10):
  - **`repack`**, a call that would join a table's short chunks (its section 5): left unbuilt at its
    gate (the user, 23 December 2026), since the scan after four of five rows were deleted met its
    bar. To be taken up if space is to be got back, or workloads delete more heavily.
  - **Indexes in chunks**: they are searched by halving still, but counts and `index_at` need
    positions across records, and many rows of one value would share one key.
  - **A public collection over a range of keys**, a sorted map in chunks.
  - **Entries without the escape**: a chunk is read whole, so an entry could carry its length.
  - **A range of keys removed in one edit**, for `drop_table`, which removes each chunk: 82 ms at
    1,000,000 rows and 275 at 3,000,000, before its commit, where one record took under 1.
  - **The merge taking a table by its chunks**: rows changed in chunks the head left alone need no
    replay, but the indexes do.
  - **`View::get` in one walk**, not three.
- **Indexes in descending order, or on part of a value.**
- **Merging changes to different columns of one row.**
- **The merge function keeping parsed schemas** between commits.
- **Schema changes**: renaming a table, a column or an index (a column's or an index's new name
  is a change to the schema record alone); changing a column's type or collation; dropping a
  column with its indexes in one call; and a second way for a build that keeps losing to other
  commits (a comparison of versions, or a tree call: the schema change plan's section 8).

### The SQL schema and the grammar

- **Statements the layer refuses**: `ALTER TABLE ... RENAME` (`ADD` and `DROP COLUMN` run since
  `docs/sql-alter-table-plan.md`; the renames have no call in `tables`), views (`CREATE VIEW`,
  `DROP VIEW`), and `CHECK`, `DEFAULT` as a default (and `CREATE TABLE`'s), foreign keys, and an
  index with `DESC`, a `WHERE` or a `COLLATE` other than its column's, each of which needs
  `tables` first (SQL schema, sections 10 and 15; layer, section 15; section 7, "Outside the
  order").
- **What `docs/sql-alter-table-plan.md` leaves** (its section 15, 2 December 2026):
  - **`RENAME TO` and `RENAME COLUMN`** (its assumption 1's other choice): calls in `tables`
    first, with the catalog's name, the record of index names (an invented key name keeps the
    old table's name), statistics by id (unchanged), and the merge's conflicts.
  - **`DEFAULT` as a default** (its assumption 2's other choice): an `INSERT` that leaves a
    column out taking a value the schema keeps, as SQLite's does, which needs a public read of
    the fill in `tables` and reverses the decision of 21 November 2026 for SQL; and
    `CREATE TABLE`'s `DEFAULT` with it (its assumption 3).
  - **`ADD COLUMN` with a key** (its assumption 5's other choice): a `UNIQUE` or `PRIMARY KEY`
    column added with its index in one statement, `add_column` then `create_index`, with
    `BuildWithRows` and the catch-up then applying to it.
  - **`ADD CONSTRAINT`, `ALTER COLUMN`, several actions in one statement, `IF [NOT] EXISTS`**:
    the grammar's first.
  - **A column's fill in `system.columns`** (its assumption 7's other choice; `default` is a
    reserved word, so a column `fill`).
  - **Reclaiming a dropped column's space**: its values stay in each row until the row is
    written again (section 5, "Reclaiming space").
- **Not in the grammar** (SQL schema, section 15): other type names, `AUTOINCREMENT`, generated
  columns, `CREATE TABLE ... AS`, temporary tables, triggers, expressions as indexed columns,
  and `MATCH` and `DEFERRABLE` on a foreign key.
- **More than one statement a call** (SQL schema, section 15; DML, section 11); a tool that
  reads a script splits it itself.
- **Names** (quoted identifiers, section 16): Unicode normalisation; `"a"."b"."c"` and
  `s.t.c` or `s.t.*` (DML, section 11); a hint in the error for a backtick or a bracket; and
  reserving fewer words, which quoting makes safe. The quoted identifiers plan also lists a
  byte order mark at the start of a statement, which `docs/sqlparse.md` records as a chosen
  departure from SQLite.
- **Literals** (SQL types, section 8): hex integers (`0x1F`), `-(9223372036854775808)`, which
  the parser refuses, and an infinity or a NaN, which `tables` can hold and the dialect cannot
  write (the layer's question first). The plan also lists `.5`, `5.` and other type names in
  `CAST` (`INT`, `VARCHAR(10)`, `NUMERIC`), which `docs/sqlparse.md` records as chosen
  departures from SQLite.

### The SQL layer, expressions, index picking, order and functions

The SQL layer's first piece is built (`magoidb::sql`, `docs/sql-layer-plan.md`): four schema statements
and four system tables. The expressions plan (`docs/sql-expressions-plan.md`) is built on it: a
query on one table, with expressions, parameters and result columns with types.
Index picking (`docs/index-picking-plan.md`) is built on it: a query's `WHERE` conjuncts that
compare an indexed column with a constant read through one index picked by rule, the rest a
filter, the executor reading a few rows each by its id and many by one walk of the rows record.
Its section 14 lists what it leaves: a count of a range before it is read (so that two indexes
could be weighed by cost; built by `docs/sql-counts-plan.md`, on a table of 1,000 rows or more); a walk that skips between far clusters of ids (a walk of each, or a
search from where the last ended, which needs a call in `tables`); `ORDER BY` and `LIMIT`
on `Ids::InIndexOrder` (built by the order plan, with a `LIMIT`); `OR` as several ranges, and two
indexes for one `AND` (both built by `docs/sql-new-reads-plan.md`, but an `OR` of bounds of one column:
section 8, "One table");
a bare BOOLEAN column, `IS TRUE` and `IS FALSE` as points (built by
`docs/sql-conditions-plan.md`); a prefix of text for `LIKE` (built by
the functions plan); a read of an index alone (built by `docs/sql-new-reads-plan.md`, as far as an
index's
slots allow); `@plan` in the script files and a way to turn picking off for one query;
and a scenario in the load tool on the second machine, which would give `WALK_FACTOR` its
number (built: `sql-costs`, `docs/sql-counts-plan.md`, which set it at 64). The expressions plan's
section 18 lists what it leaves: the features of section 7's
order, each since built (`ORDER BY`, writes, functions, aggregates, joins, subqueries and
`UNION`); and later, a scan of
chosen columns in `tables` (built by `docs/sql-new-reads-plan.md`), a result read as the
caller asks, a comparison resolved once in place of a collation found by name for each row, a
filter taken into the read of a system table, a query on a `tables::View`, and a parameter's type
from where it stands with plans kept across values. The layer's
plan's section 15 lists the rest: `ALTER TABLE` (its `ADD` and `DROP COLUMN` since built,
`docs/sql-alter-table-plan.md`), views, `CHECK`, `DEFAULT` and foreign keys, each needing
something in `tables` first; running on a
`tables::View`; a session that owns its transaction, runs `COMMIT` and `ROLLBACK`, and has a policy
for a rejected commit, for a command line tool to sit on; dropping a constraint, and a column under
one (the user, 23 November 2026: later work), which nothing in the dialect can do now; constraints
as a list of their own in the schema; a call that runs a plan made by `create_plan`;
plans kept across calls; what a read of a system table costs (every schema at each read), a
filter taken into the read, more system tables (the collations, the partition's head and schema
count), and stored ones, which the user set aside; syntax
for an index's form of slots. `ORDER BY`, `LIMIT` and `OFFSET`
are built (`docs/sql-order-limit-plan.md`), and its section 19 lists what it leaves: a count of a
range, so that the planner can weigh the `WHERE`'s index against one that holds the order (built by
`docs/sql-counts-plan.md`); an index that holds only the first keys, with a sort inside each group,
and carrying on from where an index read gave up in place of starting again (both built by
`docs/sql-ordered-reads-plan.md`); keys past a unique index's columns dropped (built by
`docs/sql-proofs-plan.md`); an index path without a `LIMIT` (built by `docs/sql-new-reads-plan.md` for
an index read alone), and one for a result read as the caller asks; ties settled by the row id;
`NULLS FIRST`, `NULLS LAST`, a column's
position and `LIMIT a, b`; indexes in descending order; a sort larger than memory; a read of chosen
columns (built by `docs/sql-new-reads-plan.md`); a key compared without finding its collation by
name each time; `DISTINCT`, `GROUP BY`
and aggregates, whose `ORDER BY` sorts the rows they make (built); and `@plan` in the script files.
Functions and `LIKE` are built (`docs/sql-functions-plan.md`), and its section 16 lists what it
leaves: aggregates with `GROUP BY`, `HAVING` and `DISTINCT` (built, step 4 of section 7); a
function that makes a key, or reads a clock or a random number, each needing a rule for
folding and for a transaction run again; functions an application adds, and
`system.functions`; more functions (a number of digits for `round`, `sign`, `power`, `sqrt`,
`least`, `greatest`, `hex`, `typeof`, `lower` and `upper` past ASCII, dates); `||`, `%` and
`CASE` in the grammar; `REGEXP`, with an engine written here; a `LIKE` that leaves the filter
where its collation's range is exact, one with no wildcard read as a point, and a stem from a
pattern that is not a constant (built by `docs/sql-new-reads-plan.md` for a pattern from the outer
row of
a join); an
index on a function of a column; a collation resolved once; a call simplified when only some
arguments are constants; a function's result carrying a collation; and `@plan`.

### SQL entries written out

**Index intersection**, two indexes for one `AND` (index picking, section 14; talked through with
the user on 24 November 2026). For `WHERE a = 10 AND b = 50` with an index on each column, a plan
reads both indexes' ranges, merges their ids (`Ids::Sorted`, which the executor already runs and
the tests prove against the scan), and reads only the rows of both. It pays when each condition
alone matches many rows and both together few: an index slot is 8 or 16 bytes beside its
neighbours, while a row read by its id was a search of the rows record (about 40 rows walked, by
step 3's first look; a walk to its chunk since 23 December 2026, some 10) with its large values. On
100,000 rows where `a = 10` and `b = 50` each match
2,000 and both 10, one index and the filter read 2,000 rows by id, about 80,000 rows walked, near a
scan; the intersection reads 4,000 slots, sorts them and reads 10 rows. It does not pay when one
condition is already narrow (read its few rows and filter), when neither is (the result is large,
and a walk or a scan reads it once), when the columns go together (the intersection is no smaller
than one range), or when an index on `(a, b)` exists (one range lands on the rows, and the rule
already takes it). The planner picks by rule and cannot tell these apart, so it needs **a count of
a range** first: `Ix::range` finds the positions of a range's two ends before it reads a slot, so
`tables` could give a range's size for two searches, and the planner would weigh the indexes by
cost at the price of reading. **Built** by `docs/sql-new-reads-plan.md` (stage 8, section 11, 2 December 2026): an
`AND`'s parts met where each is numbered and costs no more than `MET_SHARE` of the best single
read, the columns taken as independent; an `AND` weighed by a sample of where its parts meet is
left (section 8, "What stage 8 leaves").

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
**Built** by `docs/sql-new-reads-plan.md` (stage 8, sections 9, 10 and 13, 2 December 2026): all three (the
`GROUP BY` as a grouping by hops along the index, a group a search), and a read of chosen
columns; stage 7 built the `GROUP BY` read in its keys' order under a `LIMIT`.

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
guessing (built by `docs/sql-counts-plan.md`). **Built** by `docs/sql-statistics-plan.md` (29
November 2026): `ANALYZE` keeps a table's rows and, for each index, the values of its first
columns, in `tables`, left to age; the planner reads them for a column an index starts with,
a range of points, a lookup's bound and a table with no index. It leaves statistics kept by
each write or that say they are old, a sample or a histogram (a skewed column is weighed by
its mean), an analysis that holds nothing in memory, a column no index starts with, a row's
mean size, and a lookup's index chosen by statistics (its section 15).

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
index on the column. **Built** by `docs/sql-new-reads-plan.md` (section 4, 2 December 2026) for an
equality: a held table is keyed by the columns it is joined on. A key on a bound is left (section 8,
"What stage 8 leaves"). What follows is the section as it was written. The addition: the held rows
kept in an ordered map by the joined columns
(`aggregate::Ordered` compares as an index does), where a conjunct is an equality or a bound in
the column's order, so that each outer row is a search of memory. It is what SQLite's automatic
index is: run for the plan, SQLite showed `SEARCH b USING AUTOMATIC COVERING INDEX` for the
same join. It is one more read for the planner to weigh, and the same map could take the place
of lookups once they have read a share of a table. Step 8 of the joins plan timed the join with
no index: on the laptop server 1,000 rows against 100,000 took 7.6 s, about 0.28 rows walked
for each pair tried, where the lookup of the same join took 0.05 s.

**`LIKE` exploits indexes when able** (`docs/sql-functions-plan.md`, sections 10 and 16;
`docs/sql-conditions-plan.md`, assumption 2 and section 17; the user, 27 November 2026: left out
of that plan, and entered here). As built, a `LIKE` reaches an index one way
(`plan/index.rs`, `usable_at`): it is not negated, its value is a bare column, its pattern was
read when the plan was made and starts with a stem of one character or more, and it compares in
the column's own collation, which has an end function. The read is then the range from the stem
to its end, or from the stem up where it has no end, and the `LIKE` stays in the filter for
every row of the range. Where it could do more:

- **A pattern with no wildcard read as a point**: `name LIKE 'abc'` as `name = 'abc'`, one
  search of the index, and with a unique index one row.
- **A `LIKE` that leaves the filter** where its stem's range holds exactly the rows the pattern
  matches (`'abc%'`, a stem and then `%` alone), so that no row of the range is matched again.
- **A stem known only when the read opens**: a pattern that is a captured value or an
  uncorrelated scalar subquery's, as a made read's template. (One that is an outer column of
  a join, as a lookup's value, is built: `docs/sql-new-reads-plan.md`, section 5.)
- **A pattern that does not start with a stem** (`'%abc'`), which no index of a column answers:
  an index on a function of the column, which `tables` does not have.

What has to be settled first: a `LIKE` compares character by character
(`Collations::compare_text` on strings of one character) and an index compares whole strings,
so the first two are true only in a collation where the two agree, and the collation has to say
so: a call on `tables::Collations` beside `stem_end`. They would agree in a collation that
compares bytes; whether `binary` is one was not read. A `NOT LIKE` gives no range in any case.

**Correlated subqueries made joins** (`docs/sql-subqueries-plan.md`, sections 15 and 20 and
assumption 24; the user, 26 November 2026: not in the subqueries plan, but correlated subqueries
will probably go through an optimizer on the plan at some point, and the build is to keep that
in mind). **Built** by `docs/sql-subquery-joins-plan.md` (29 November 2026) for a correlation
by equalities, as a set made first and joined, by the rule its step 5 gate decided, and with
answers kept by the captured values; not the semi-join's group below, which that gate left
out, nor a correlation an index answers, nor the quantified comparisons. What follows is the
section as it was written. As planned, a correlated subquery is run once for each row that
reaches it, and no subquery is made a join. With an index on the column compared with the outer one that costs what
a join's lookup costs. What it loses:

- **With no index, each run scans the subquery's table**, where a join would read it once, hold
  it and try the held rows, about 0.3 rows walked each (the joins plan's step 8).
- **The order is fixed**: the query around the subquery is always the outer side. `WHERE EXISTS
  (SELECT 1 FROM orders o WHERE o.user_id = u.id AND o.total > 100)` walks every row of `users`,
  where a join could start from the few orders over 100.
- **Nothing is kept between runs**: the same outer value runs the subquery again.

The addition is a pass over the plan, between the binding of a statement and the choice of its
reads, that makes a join of a subquery **where it can and where the estimate says it is
cheaper**:

- **`EXISTS` and `IN (subquery)` in a conjunct of a `WHERE` or an `ON`**: a join that keeps each
  outer row once, however many rows match (a semi-join). It is a group of the loops with a flag,
  as an outer join's is, that stops at its first match.
- **`NOT EXISTS`**: the same, keeping the outer rows with no match (an anti-join).
- **`NOT IN (subquery)`** is not `NOT EXISTS`: one NULL among the subquery's values, or a NULL
  operand, makes it keep no row. It is rewritten only where neither can be NULL, or with a test
  for the NULL beside the join.
- **A scalar subquery in a select item**: a `LEFT` join, and for one with an aggregate a
  grouping by the outer row. `count(*)` over no rows is 0 where the join's NULLs would give
  NULL, and a subquery of two rows is an error where a join would give two rows: both have to
  be kept.

Where it can: the correlating conjuncts are conjuncts of the subquery's own `WHERE`, the
subquery has no `LIMIT` or `OFFSET`, and it names only the query directly around it. Where it
is cheaper: the estimate has to weigh a subquery's runs against the join, which it does not do
today (the subqueries plan, section 9: what a conjunct costs to evaluate is not weighed), so
this rests on the statistics above too. What must not change: the rows, where the statement's
reference runs without an error. What may: their order with no `ORDER BY`, and which error is
raised, since a join reads the subquery's table whether or not a row reaches the subquery; both
already follow the plan for a join.

A quantified comparison would go through the same pass (the quantified plan's section 16): `>
ANY` a semi-join and `> ALL` an anti-join, with its NULLs and its empty case kept.

Two smaller things give part of it and are listed with it in the plan's section 20: a
correlated subquery's result kept by its captured values, and a held table kept between its
runs. The plan's step 7 timed a correlated `EXISTS` and a correlated `count(*)` against the
joins that give the same rows: with an index on `orders.user_id` the `count(*)` cost what the
join cost and the `EXISTS` less; with none, on 1,000 users and 10,000 orders, the `count(*)`
took 3.4 s on the laptop server against the join's 0.26, 13 times. At its gate it was not
planned next; it is part of the query optimization work (sections 3 and 8). What the build keeps for it is the plan's section 15, "Built for a rewrite to
come": binding finished before a read is chosen, a correlating conjunct kept a conjunct until
then, the captures the one road into a subquery, the executor knowing a subquery in one place,
the tests that hold a result apart from those that hold the way it was run, and a guide that
promises the result and not the way. The first holds across a subquery's edge too since
`docs/sql-planner-form-plan.md`: a subquery stays bound, its correlating conjunct a conjunct,
until the read half of the query around it runs, after that query's pass (section 8, "The
planner's form").

Row values are built (`docs/sql-row-values-plan.md`), and its section 16 lists what it leaves:
`IS` and `IS NOT` between rows, and `(a, b) IS NULL`, with a general `x IS y`; `IN (VALUES (1,
2), ...)`, with `VALUES` as a query (section 7, "Outside the order"); two subqueries of several
columns compared, and one as an `IN`'s operand, which SQLite runs; a row subquery's first row
taken, as SQLite takes it; a row bound or row points from a value known later (an outer column,
so a lookup by a row bound; a captured value; a scalar or a row subquery); an upper row bound
out of the filter, where its later columns are NOT NULL or as a range for each column; a row
bound on an index of the row's columns in another order, or over columns of two directions; a
quantified comparison of rows as a bound, and its rows kept as two ends and the partial rows; a
row as a value (a select item, a sort key, a key, an argument); and a correlated subquery's result kept by more of its captured values
than the last, for every form.

`UNION` and `UNION ALL` are built (`docs/sql-union-plan.md`), and its section 16 lists what it
leaves: `INTERSECT` and `EXCEPT`, and `UNION DISTINCT` as a spelling, the parser's first (both
compare rows as a plain `UNION` does, and `INTERSECT` binds tighter than `UNION`); parenthesised
arms, and with them an arm's own `ORDER BY` and `LIMIT`, the grammar's first (a subquery in
`FROM` does it today); a column's position as a sort key (`ORDER BY 1`), refused everywhere and
the most asked for on a compound, whose columns have no good names; a sort key that names a
later arm's column, `t.a`, or an item's expression as written, as SQLite takes them; an INTEGER
across from a REAL made a REAL, as PostgreSQL has it, with a rule for where the layer converts
without a `CAST`; `VALUES` as an arm, with `VALUES` as a query, and `WITH`, and a recursive one,
whose body is a `UNION ALL` (section 7, "Outside the order"). What it leaves of the way a
compound is read is in section 8, "Compounds".

### SQL writes

From the writes plan's section 18 and the DML plan's section 11. `ORDER BY` and `LIMIT` on a
write, and a subquery in its `WHERE`, are built.

- **`DEFAULT`**, in `tables` first: a column an `INSERT` leaves out then takes it.
- **A key the database makes**: a column that numbers itself, from the leased row ids or a
  sequence of its own; `RETURNING`; the row id as a column; or a function that makes a random
  value. Each is a plan.
- The writes plan also lists an INTEGER into a REAL column without a `CAST`, only if its
  assumption 4 goes the other way; it was confirmed as written.
- **A savepoint**, for a statement that cannot be checked whole, and **a statement that
  streams**, rows applied as they are gathered, for a write too large for memory, which needs
  the savepoint or gives up that a refused statement changes nothing. The DML plan records
  `BEGIN` and savepoints in SQL as set aside by the user.
- **`UPDATE ... FROM` and `DELETE ... USING`**: the grammar's first.
- **`ON CONFLICT`, `INSERT OR ...` and `REPLACE`**: not in the grammar. The DML plan's section
  11 keeps them out by the user's test for syntax (`INSERT OR ...` is SQLite's alone, and so
  `ON CONFLICT`, `ON DUPLICATE KEY` and `MERGE` stay out too).
- What a write reads is in section 8, "One table".

### SQL aggregates, joins and subqueries

What their sections 20, and the quantified plan's section 16, leave besides the entries above
(statistics, `FULL JOIN`, an index made for a statement, subqueries made joins and aggregates
answered from an index) and section 8's. Views are under the schema above.

- **More aggregates**: `total`, `group_concat` or `string_agg`, `bool_and` and `bool_or`, a
  variance; `count(DISTINCT a, b)`; `FILTER (WHERE ...)`, which the grammar lacks; and
  aggregates an application adds.
- **Window functions** (`OVER`), `ROLLUP`, `CUBE` and `GROUPING SETS`: the grammar's first.
- **A position in `GROUP BY`**, with one in `ORDER BY`.
- **SQLite's row for several `min` and `max`** (that of the last one written, in the runs
  made).
- The aggregates plan also lists a refusal, or a warning, for a column that is not grouped; the
  user decided on 25 November 2026 to take the column from a row, as SQLite does (section 3).
- **`USING`, `NATURAL` and parenthesised joins**, and **`IS NOT DISTINCT FROM`**, for a join
  that takes two NULLs as equal: the grammar's first.
- **A subquery in `FROM` that names the query around a subquery it stands in**, as SQLite
  runs, and **`LATERAL`**.
- **An aggregate of the query around a subquery**, as SQLite reads `(SELECT sum(a.x) FROM b)`,
  and an outer aggregate or alias named inside a subquery.
- **`LIMIT (SELECT ...)`**, which needs a window settled when the statement runs.
- **A list or an array after `ANY` or `ALL`** (`x = ANY (1, 2)`, `x > ALL (?)`), which the
  standard does not have, and the doubled parentheses of `x = ANY ((SELECT ...))`.

### SQL tests

From the SQL test suite plan's section 14. Setups written in `INSERT`, and `UPDATE` and
`DELETE` in two transactions, are built.

- **`@plan`**: a plan's `Debug` form as an expectation, blessed (also index picking and the
  later SQL plans).
- **A way to make many rows** in a setup (a repeat).
- **The same files on a real system**, `Engine::local` or a cluster, from a binary, which needs
  the runner outside `cfg(test)`.
- **Moving cases out of `src/sql/tests/`** that are a statement and its result.
- **A block for a statement the `;` rule cannot write.**
- **Load tool scenarios for SQL statements** on the second machine (the expressions, layer, index
  picking, order, functions, aggregates, joins and writes plans). The tool has one scenario for SQL,
  `sql-costs`, which measures the planner's reads through `tables` and gave `WALK_FACTOR` and
  `SEARCH` their values; whole statements are timed only by the ignored tests of
  `src/sql/tests/costs.rs`.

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
  `results/step4-thread3/`. The counts plan's step 2 (28 November 2026): `~/db_work/db-counts`,
  the copy its `sql-costs` was built from, run twice with `--servers 1`, results in
  `results/sql_costs_run1.txt` and `sql_costs_run2.txt`, and twice again after the review's
  fixes to the scenario (29 November 2026), `sql_costs_run3.txt` and `sql_costs_run4.txt`,
  and twice after the verification's, `sql_costs_run5.txt` and `sql_costs_run6.txt`
  (`docs/sql-counts-plan.md`, Implementation notes). Its step 6 (29 November 2026), part
  two, the choices timed: the same copy with the tree of that day, the ignored test
  `sql_costs_part_two` (`src/sql/tests/costs.rs`) in a release build, results in
  `results/sql_costs_two_run1.txt` (its first statements), `sql_costs_two_run2.txt` and
  `sql_costs_two_run3.txt` (with the tables around `COUNTED_ROWS` and a set the two rules
  weigh apart), and the development PC's beside them, `sql_costs_two_pc.txt`. The
  statistics plan's step 4 (29 November 2026): `~/db_work/db-statistics`, a copy of the tree
  of that day, the ignored test `sql_costs_part_three` run twice by
  `~/db_work/stats-run.sh`, results in `results/sql_costs_three_run1.txt` and
  `sql_costs_three_run2.txt` (the second resets the process's peak memory before each
  `ANALYZE`). The subquery joins plan's step 5 (29 November 2026): `~/db_work/db-subjoins`,
  `sql_costs_part_four`, results in `results/sql_costs_four_run1.txt` to `run3.txt`. The
  heuristics plan (30 November 2026): `~/db_work/db-heuristics`, a copy of the tree,
  copied again before each run; its step 2, part five (`sql_costs_part_five`, by
  `~/db_work/heuristics-five.sh` and `heuristics-five-b.sh`), results in
  `results/sql_costs_five_*.txt`; its step 9, part six (`sql_costs_part_six`, by
  `~/db_work/heuristics-six.sh`, each group and size a file of its own), results in
  `results/sql_costs_six_<group>_<size>.txt`, `sql_costs_six_done.txt` written at the end. The
  directory-sync plan's step 4 (21 December 2026): `~/db_work/dirsync-step4.sh` (`ROUNDS` and `WHAT`
  narrow it), results in `results/dirsync/`. It ran two trees interleaved, `db-dirsync-before`
  (`9c330d3`) and `db-dirsync`, since deleted: build them again to run it. The `IN` list's step 3 (22
  December 2026): `~/db_work/db-in-list`, a copy of the tree, parts ten and nine run by
  `~/db_work/in-list.sh`, results in `results/in-list/`.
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
   left for later: a count of a range to weigh one index against another (built by
   `docs/sql-counts-plan.md`, on a table of 1,000 rows or more), an index that holds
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
6. **Subqueries**. Built (`docs/sql-subqueries-plan.md`, 26 November 2026, every step): a scalar
   subquery, `EXISTS` and `IN (subquery)`, uncorrelated and correlated, in a query and in a
   write, a read whose ranges are made when it opens, and a subquery in `FROM`. At its step 7
   gate the user kept its two numbers as built for now (section 3), and its section 20 lists the
   rest left for later; the plan says where it
   departs from these lines, which it was planned from: uncorrelated ones first (a scalar subquery, `IN (SELECT ...)`, `EXISTS`), then
   correlated ones, then a subquery in `FROM`. A correlated subquery sees the columns of the query
   around it, through step 5's list of sources. `IN (SELECT ...)` has its values only once the
   subquery has run, so it reads through an index with step 5's ranges made when the plan runs. A
   subquery in `FROM` puts a query where a table stands, as a view will, so it comes last of them,
   just before views (below).
7. **`UNION` and `UNION ALL`.** `INTERSECT` and `EXCEPT` are refused by the parser. Built
   (`docs/sql-union-plan.md`, 26 November 2026, every step); what it leaves is in sections 5
   and 8.
8. **`ANY`, `ALL` and `SOME`** (the subqueries plan's section 20; added by the user on 26
   November 2026). Built (`docs/sql-quantified-plan.md`, 26 November 2026, every step); the
   lines below are what it was planned from, and the plan says where it departs from them. `x op ANY (subquery)` and `x op ALL (subquery)` for each comparison operator,
   `SOME` the same as `ANY`. It rests on step 6 alone, so its place after step 7 is not fixed.
   - **The grammar first.** `ANY` and `SOME` are not keywords (`ALL` is, for `UNION ALL`), and
     no node of `sqlparse`'s tree holds a quantified comparison: a change to `sqlparse` and
     `docs/sqlparse.md`, with the choice of whether `any` and `some` become reserved words (a
     column of that name would then need quotes).
   - **What they mean.** SQLite 3.50.4 has none of the three (each a syntax error, run on 26
     November 2026), so the SQL standard sets it, as PostgreSQL has it: `ANY` is TRUE when the
     comparison is TRUE for some value of the subquery, `ALL` when it is TRUE for every value;
     over no rows `ANY` is FALSE and `ALL` TRUE, whatever `x`; otherwise a NULL `x`, or a NULL
     among the values where no other value decides it, gives NULL. The subquery has one column,
     compared as `x = c` would be (types and collations), as `IN (subquery)`'s is.
   - **What is built for it.** `= ANY` is `IN (subquery)` and `<> ALL` is `NOT IN`, so those two
     bind to the forms that run. The others can take the kept set (`eval::Set`: the values in the
     comparison's order, each once, and whether a NULL was among them): `x > ANY` compares with
     the least value and `x > ALL` with the greatest, the NULL flag turning an answer no value
     decided into NULL. Uncorrelated, the set is run once a statement; correlated, at each run,
     as today.
   - **Reading through an index.** `= ANY` reads as `IN`'s set does (the rule of the set);
     `x > ALL (...)`, `x < ANY (...)` and the others are one range from the set's greatest or
     least value, made when the read opens, as a scalar subquery's value makes one, and kept in
     the filter where the set held a NULL.
   - **Then** the guide's "Subqueries", script tests in `sqltests/subqueries/`, rows in
     `sub_oracle`'s language and reference, and `depth`. Row values (`(a, b) = ANY (...)`) need
     row values in the grammar first.
   - **Planned and built** (`docs/sql-quantified-plan.md`, 26 November 2026). The plan says where
     it departs from these lines: `ANY` and `SOME` stay names but directly before `(` after a
     comparison; `= ALL` and `<> ANY` are answered from the least and the greatest together;
     four things are kept of the values, not the set; and a made read's conjunct leaves the
     filter, with the subquery of no rows, where `ALL` is TRUE for every row, giving no bound.
9. **Row values, and subqueries of several columns** (added by the user on 26 November 2026).
   Built (`docs/sql-row-values-plan.md`, 26 November 2026, every step); the lines below are what
   it was planned from, and the plan says where it departs from them. `(a, b) IN (SELECT x, y ...)` and the other forms where a row of values stands where
   one value does. It rests on step 6, and on step 8 for its quantified forms.
   - **The grammar first.** `sqlparse` has no row value: `WHERE (4, 5) IN (SELECT a, b FROM t)`
     is ``expected `)`, found `,` ``, at the comma, since a `(` not followed by `SELECT` takes one
     expression. A node for `(e1, e2, ...)`, two or more in parentheses, and the places it may
     stand, in `sqlparse` and `docs/sqlparse.md`; `SET (a, b) = ...` is a parse error today,
     listed among the departures from SQLite.
   - **The forms**, each run in SQLite 3.50.4 (through Python 3.14's `sqlite3`, 26 November 2026,
     `t (a, b)` holding (1, 2), (1, NULL), (3, 4) and (NULL, 2), and `s (x, y)` holding (1, 2)
     and (3, NULL)):
     - `(a, b) [NOT] IN (SELECT x, y ...)`, the subquery of as many columns as the row (else
       SQLite's `sub-select returns 1 columns - expected 2`, and this dialect's `a subquery of
       more than one column after IN` for one value against two columns): TRUE where a row
       equals, else NULL where a comparison is NULL, else FALSE; FALSE over no rows, and `NOT
       IN` TRUE. Against `s`: (1, 2) TRUE, (1, NULL) NULL, (3, 4) NULL (beside (3, NULL)),
       (NULL, 2) NULL.
     - `(a, b) [NOT] IN ((1, 2), (3, 4))`, a list of row values; SQLite takes `IN (VALUES (1, 2),
       (3, 4))` too, which needs `VALUES` as a query (section 7's "Outside the order").
     - `(a, b) = (SELECT x, y ...)`, a subquery of one row of several columns: NULL over no rows;
       over two rows SQLite takes the first, where this dialect's scalar subquery refuses a
       second row. Which the dialect takes is the plan's to put to the user.
     - Two row values compared: `=` and `<>` element by element (`(1, NULL) = (1, 2)` NULL,
       `(1, NULL) = (2, 2)` FALSE); `<`, `<=`, `>` and `>=` in the order of the elements, the
       first pair that differs deciding (`(1, NULL) < (1, 3)` NULL, `(1, NULL) >= (3, 0)` FALSE);
       `BETWEEN` of row values; `IS`, never NULL (`(1, NULL) IS (1, 2)` FALSE). Two rows of
       different lengths, and a row value anywhere but such a comparison (a select item, an
       argument, an operand of arithmetic), are refused: SQLite's `row value misused`.
     - `(a, b) op ANY (SELECT x, y ...)` and `ALL`, which SQLite does not run (a syntax error, as
       for one value): step 8's forms over rows, with the row comparisons above.
     - `UPDATE t SET (a, b) = (SELECT x, y ...)` and `SET (a, b) = (1, 2)`, which SQLite runs (a
       subquery's first row; `(3, NULL)` set from `s` where `x = 3`).
   - **What is built for it.** `EXISTS` takes any number of columns already and is how to write
     these today: `(a, b) IN (SELECT x, y ...)` as `EXISTS (SELECT 1 FROM ... WHERE x = a AND y =
     b)`, which differs only where a NULL makes the `IN` NULL, where `EXISTS` is FALSE (so `NOT
     IN` and `NOT EXISTS` differ). `IN (subquery)`'s set (`eval::Set`) and a quantified
     comparison's edges (`eval::Edges`) hold single values: rows would be held as rows, sorted
     and searched in the element-wise order, each element compared by its own `By`, the types
     and collations settled column by column as `IN`'s comparison is today. A correlated run
     stops at the first equal row, as today's does at the first equal value.
   - **Reading through an index.** `(a, b) IN (SELECT x, y ...)` on an index on `(a, b)`: points
     of two columns, by the rule of the set; an `IN` list of rows the same, its points counted
     against the 64. `(a, b) > (1, 2)` on an index on `(a, b)`: one range from the key `(1, 2)`,
     excluded, which is how keyset paging is written (`WHERE (a, b) > (?, ?) ORDER BY a, b LIMIT
     n`), and which the index's walk cannot make today: it takes points on its first columns and
     then a range on one column, so the same query written out as `a > ? OR (a = ? AND b > ?)`
     reads no index (`OR` uses none).
   - **Then** the client guide (its section 9 lists row values among what the layer does not do),
     script tests, the oracles' languages and references, and `depth`.
   - **Planned and built** (`docs/sql-row-values-plan.md`, 26 November 2026). The plan says where
     it departs from these lines: rows are kept as complete rows, sorted, and partial ones apart,
     not as a set with a NULL flag; a quantified comparison of rows is not answered from two
     ends alone; one range from the key is exact for `>` and `>=` only, and `<` and `<=` stay in
     the filter; a NULL in the constant row cuts the key short; and `IS` between rows is left
     for later, the dialect having no `x IS y`. A row subquery's second row is an error, by the
     user's decision of 26 November 2026. The build found that a row `BETWEEN` nested through its
     operand doubled a level, and a row `BETWEEN` now holds its operand once (section 3).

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
  in `tables`. Built: `docs/sql-alter-table-plan.md` (2 December 2026).
- `DEFAULT`, `CHECK`, foreign keys, views, and indexes in descending order or with a `WHERE` each
  need something in `tables` first (the layer's plan, section 15). Dropping a constraint has no
  statement in the dialect, and dropping a column a key names no way through (the user, 23
  November 2026: later work).
- **Views, to be done later** (the user, 28 November 2026, on confirming assumption 22 of
  `docs/sql-from-merge-plan.md`, which leaves them). `CREATE VIEW` and `DROP VIEW` parse and
  are `Unsupported`. A view is a stored query named where a table stands, which the planner
  reads as a subquery in `FROM`; that plan's rules then merge it into the query around it, or
  carry conditions into it, so that a view costs what its query written out costs. It needs a
  place in `tables` for the stored query and its name first, and a plan of its own: the two
  statements, the stored form, a view's name against the tables' names, what its columns are
  called, a view named in a view, and a table or a column dropped under one.
  `docs/sql-from-merge-plan.md`, which it waited for, is built.
- Not in the grammar: `SELECT` without `FROM`, `CASE`, `||`, `%`, `IS DISTINCT FROM`, `VALUES` as
  a query, `RETURNING` and `ON CONFLICT`, and type names other than the five. Each is a change to
  `sqlparse` and `docs/sqlparse.md` before the layer.

## 8. Query optimization work

Where `magoidb::sql` reads, holds or computes more than a query needs: the points to look at when the
work turns to making queries faster. Each says what is done now, where, and what would do less.
Most come from a plan's "later" section; the larger ones are written out in section 5, and are
only named here. None is measured unless it says so. Each plan promises a statement's rows and
not the way they are read, so each of these changes how a statement runs and not what it gives
(with no `ORDER BY`, the order of its rows and which error is raised may change, as they already
follow the plan).

**A way to see a plan is built.** `EXPLAIN <statement>` and `Plan`'s `Display` form
(`docs/sql-explain-plan.md`) write a plan as text, a row a line, and `sqltests/explain/`
pins plans with `@rows ordered`; checking any point below on a real query, or a change to
one, starts there. Each point below changes the text, which is not promised. The plan's
section 15 leaves for later the planner's numbers in the text (the lengths it read, each
step's rows expected and its cost, the orders it weighed), `EXPLAIN ANALYZE` (the
statement run, with what each read and each choice of its section 6 came to;
`exec::note`'s counts are test-only today), the plan as rows of columns and SQLite's
`EXPLAIN QUERY PLAN`, a plan made without values, the tests of a plan's `Debug` form moved
to the text, `@plan` in the script files, and a name written in quotes where it is a
reserved word.

### The order to take them in

Written on 27 November 2026 at the user's request, from a read of the planner and from plans
printed by `EXPLAIN` that day on a scratch database (`users` and `orders`, three rows each, an
index on `users.age` and one on `orders (user_id, at)`): what a plan is said to lack is from
those runs, and nothing was timed. It is proposed, not decided, and an order, not a schedule:
each stage is for the user to take up or leave, and each would get a plan of its own. A stage
names its points by their bold names in the subsections below, says what it needs first, and
stands before what leans on it. Stages 1 to 4 need no number from the planner: each does less
work whatever the tables hold. Stage 5 gives the numbers, and the stages after it choose by
them.

1. **The conditions rewritten.** Needs nothing before it: it works on the conjuncts of one
   block, after they are bound and before `index::pick_at` or a join's places. "Nothing is
   inferred from an equality" (Joins), whose classes of equal columns stages 3 and 7 read;
   "Two conditions on one column are not met", "An `OR` of bounds of one column is a scan",
   "A `LIKE` stays in the filter" and "No walk that skips" (One table, each now saying what
   is left); "A call is not simplified" (Expressions); and a `HAVING` on keys alone moved into the `WHERE` ("Work a
   grouping does not need"). Built: `docs/sql-conditions-plan.md` (27 November 2026), which
   leaves the `LIKE` points, the call and `c = ALL` as a point for later (its section 17),
   and with them: the `WHERE` carried into an outer join's `ON` (stage 3, with the outer join
   made an inner one); an equality of an INTEGER and a REAL as a class, and one in `binary`
   carrying a condition in another collation; `a = b` the same as `b = a`, and two
   subqueries the same (stage 3's widening of `same`); an `OR` of bounds as several ranges,
   of two columns, or nested in an arm; a condition never true with no index to say so
   (`WHERE FALSE` and `note = 'a' AND note = 'b'` on a column with no index scan every row);
   crossed bounds made a read of nothing; conditions met in a lookup's and a made read's
   templates; conditions weighed against each other (`a = b AND a IS NULL`); a BOOLEAN
   column's share in the estimate (stage 5); and a copy that no read takes counted in the
   estimate all the same, as its section 9 has it (kept so at its gate).
2. **The planner in two halves.** "The planner's form", below: a block bound and not yet given
   its reads, the walk that moves a bound expression's positions, what is known of a block's
   rows, and a switch for the tests. No statement runs differently, so the stage is done when
   every plan's text is what it was. Built: `docs/sql-planner-form-plan.md` (27 November
   2026, every step), every plan's text as it was (the switch is stage 1's plan's, built:
   `Choices::rewrites`). It leaves the facts of its section 16: a column a `WHERE` refuses the
   NULLs of, a join of one row for each outer row, a unique set of a join where a source has
   none, and stage 1's classes read as sets of equal columns.
3. **Sorts, rows and joins proved away.** Needs stage 2's knowledge of a block, and reads
   stage 1's classes where they are built. "A sort that sorts nothing is still made" and "A
   sort inside a subquery whose order nothing reads"; a `DISTINCT` proved away and an aggregate
   written twice ("Work a grouping does not need"); a `UNION` proved a `UNION ALL` ("A plain
   `UNION` that holds less") and "`EXISTS` over a plain `UNION` not making its items"; "A
   subquery written twice is run twice", and an alias named twice evaluated once ("A filter's
   conjuncts are evaluated as written"), by the same test of two expressions; "An outer join
   is kept where its table gives nothing"; and an outer join made an inner one, and a table
   moved across one ("Ways of reading a join not tried"), which give the order of the loops
   more to choose from. Built: `docs/sql-proofs-plan.md` (28 November 2026, every step),
   which also took stage 1's `WHERE` carried into an outer join's `ON` and the facts stage
   2 left, and leaves the alias named twice (a value kept for a row is a form of `Bound` and
   an arm of the evaluator), a correlated subquery written twice, the groups read
   backwards, a join dropped where its duplicates do not show, an outer join made inner by
   a conjunct inside another group, a proof across collations and a grouping proved away
   (its section 22).
4. **A subquery in `FROM` merged into the query around it.** Needs stage 2 (the block and the
   walk) and stage 3 (what may cross an outer join's NULLs). "A subquery in `FROM` is read
   whole", and for one that cannot be merged the conjuncts carried in, "A `WHERE` around a
   compound in `FROM` carried into its arms" among them. Views (section 7, "Outside the
   order") wait for this stage, and make stage 3's join that gives nothing common.
   Built: `docs/sql-from-merge-plan.md` (28 November 2026, every step), which merges a
   subquery of one plain block and carries conditions into one that stays, and leaves
   views, a merge into a block run for each row, an item past an outer join that is no
   bare column, a compound merged and the rows not held (its section 18; "Left by the
   merges", below).
5. **Numbers for the planner.** Needs `tables` first: a count of a range, and the statistics
   of section 5 ("Statistics for the planner"). Nothing in stages 1 to 4 waits for it, so it
   can be taken beside them; it stands here because stages 6 to 8 cannot choose without it.
   "The index is picked by rule, not by cost", "`WALK_FACTOR` (16) is not measured",
   "Estimates from the tables' lengths alone", "What a subquery costs is not weighed" (with
   `SEARCH` and `SET_VALUES`, which the user left to this work), "An estimate of a compound's
   rows", and an estimate of the rows any query gives. The planner's numbers in the text of an
   `EXPLAIN` (above) belong with it: they are how a choice is checked.
   Three plans in this order (28 November 2026, the user's decision):
   `docs/sql-estimate-plan.md` ("What a subquery costs is not weighed", "An estimate of a
   compound's rows", the rows any query gives, the numbers in an `EXPLAIN`), **built**;
   `docs/sql-counts-plan.md` (the count of a range, "The index is picked by rule, not by
   cost", "`WALK_FACTOR` (16) is not measured"), **built**, its steps 1 and 2 first and the
   rest after the estimate plan, its step 6 gate decided, everything kept as built; and
   `docs/sql-statistics-plan.md` (the statistics, "Estimates from the tables' lengths
   alone"), **built**, its step 4 gate decided, everything kept as built. Each lists what it
   leaves.
6. **Subqueries made joins.** Needs stage 2; stage 3 (a `NOT IN` needs both sides never NULL,
   and a join that keeps each outer row once is a plain join where the subquery's column is
   unique); and stage 5, for "where it is cheaper". "Correlated subqueries made joins"
   (section 5), the quantified comparisons with them. Section 5's join keeps the query around
   the subquery as the outer side; the loops can start from the subquery's table only where
   its column is unique or its values are first made a set, each once, as an uncorrelated
   `IN`'s are today. "No aggregate is taken below a join" stands here too: it is one way to
   run a scalar subquery with an aggregate once it is a join. Two smaller points give part of
   it and need no stage before them: "A correlated subquery's result kept by its captured
   values", and the held table kept between runs beside it.
   Built: `docs/sql-subquery-joins-plan.md` (29 November 2026; its group, steps 8 and 9,
   left out at its step 5 gate), which takes
   both: a set of the values made first, or the aggregate grouped below a `LEFT` join,
   for a correlation by equalities; a group of the loops with a flag for one a set cannot
   take; by a rule (no index answers the correlation), the estimate's weighing built
   beside it; every level of a nest; and results kept by captured values. It leaves the
   quantified comparisons and the held table kept between runs (its section 21).
7. **An order read, not sorted.** Needs stage 1's classes, stage 2's order of a block's rows
   and stage 5's numbers. "A join's sort keys are always sorted"; "The tail carried into the
   arms"; "A made read is never in the index's order"; "An index read in order that gives up
   starts again", with the index that holds only the first keys; and a `GROUP BY` an index
   holds the order of ("An aggregate reads every row its `WHERE` keeps").
   Built: `docs/sql-ordered-reads-plan.md` (30 November and 1 December 2026), which takes
   all five, with keys past the first table's, the groups read backwards and stage 6's
   rule 14 (a block of one table with keys and a `LIMIT`), and answers the last open
   question below as "only with a `LIMIT`" (its assumption 2). What it leaves is "What
   stage 7 leaves" below; its assumptions are in section 3.
8. **New reads.** Each is one more read for the chooser to weigh, so after stage 5. "No index
   made for a statement"; "Each lookup reads its rows by id", and lookups kept by their values
   ("Ways of reading a join not tried"); "Every column of a row is read", which needs `tables`
   first and is what makes an index's order pay without a `LIMIT`, and with it a held table
   of only the columns a query names and a join through the order of two indexes; "One index
   a query" and "`OR` read as a `UNION` of two index reads"; "No index is read past a first
   column it has no condition on"; `count(*)`, `min` and `max` from an index ("An aggregate
   reads every row its `WHERE` keeps"), and the edges from an index's two ends ("An
   uncorrelated quantified comparison reads its whole subquery"); and "A correlated subquery
   is never a range's value", with an expression over outer columns as one and a `LIKE` whose
   pattern is an outer column.
   Built: `docs/sql-new-reads-plan.md` (1 and 2 December 2026, every step), which takes every
   point above but a join through the order of two indexes, and reads an index alone only
   as far as its slots go (a row id and the first column's prefix): an index that holds
   its columns' values is `tables`' first, and left (its sections 3 and 22). What it leaves
   is "What stage 8 leaves" below; its assumptions are in section 3. Every stage of the
   order is built.

**Outside the order**, each to take up at any point, and none waited for:

- What is held: "Everything held is held in memory", "A held table past `HOLD_BYTES` is read
  again", "Groups and `DISTINCT` rows are held in a `BTreeMap`", the rest of "A plain `UNION`
  that holds less", the shown row held whole ("Work a grouping does not need"), and "A result
  is held whole in memory". And, to be done later (the user, 28 November 2026, on confirming
  assumption 22 of `docs/sql-from-merge-plan.md`): the rows of a subquery in `FROM` that
  stays, not held where it is the first table of the loops: **built**,
  `docs/sql-from-rows-plan.md` ("A subquery in `FROM` is read whole", below).
- "A plan is made at every `execute`".
- "`LIKE` exploits indexes when able" (section 5; "A `LIKE` stays in the filter" below), which
  stage 1's plan leaves and which needs a call in `tables::Collations` first.
- The small ones: "A collation is found by name", "A set is cut again for each outer row", "A
  `DELETE` reads every row it deletes", "A system table is made from every schema", "Past
  eight tables a run's order is chosen greedily", a walk that skips between far clusters of
  ids ("No walk that skips"), and "A filter's conjuncts are evaluated as
  written".

**Open, for the plans to ask:**

- **How stage 2 gets its block**: "The planner's form" gives three ways. Settled by the user
  on 27 November 2026: each path cut in two (`docs/sql-planner-form-plan.md`, assumption 1),
  and built so.
- **Whether stage 6 waits for stage 5.** Section 5 has a subquery made a join "where it can
  and where the estimate says it is cheaper". A rule could come first (a join wherever no
  index answers the correlating conjunct, the case measured at 13 times), the estimate after.
  Stage 5 is built, so nothing waits. Settled by the user on 29 November 2026
  (`docs/sql-subquery-joins-plan.md`, assumption 3): the rule first, the estimate's
  weighing built too and switched on only if the measurement supports it. Built: at its
  step 5 gate the rule was made the default with two checks more (the query can keep more
  than one row; an `EXISTS`'s outer values a key and no `LIMIT` without a sort key), and the
  weighing left a test's choice, the slower way in 52 of 149 measured statements.
- **Whether a filter's conjuncts may be evaluated in another order than written**, which
  changes what `docs/client/sql.md` section 5.6 says this build does. Settled by
  `docs/sql-filter-order-plan.md`, built on 6 December 2026: those that cannot
  fail first, those that can in the order written, so that no error is added; SQLite's order
  not emulated (the user).
- **Whether a subquery in `FROM` keeps its `ORDER BY`** for a query around it that has none
  ("A sort inside a subquery whose order nothing reads"). SQLite 3.50.4, run on 28 November
  2026 for `docs/sql-proofs-plan.md` (its section 23), keeps it where the subquery is the
  query's one source and the query has no `ORDER BY` (a `LIMIT`, a `GROUP BY` and a
  `DISTINCT` around it see its order), and drops it in a join and under an `ORDER BY` of the
  query around, under a grouping too, where a group's bare column then changes its value.
  Settled by the user on 28 November 2026 (the plan's assumption 4): SQLite's rule, but
  under a grouping or a `DISTINCT` the sort stays.
- **Whether an index's order is read without a `LIMIT`** before stage 8's read of an index
  alone: until then a row read by its id costs more than its place in a sort held in memory.
  Settled by the user on 30 November 2026 (`docs/sql-ordered-reads-plan.md`, assumption 2):
  only with a `LIMIT`, as the order plan's assumption 8 has it for one table.

### The planner's form

What stage 2 builds and the stages after it stand on. Found by reading `plan/query.rs`,
`plan/join.rs` and `expr/bind.rs`, before `docs/sql-planner-form-plan.md` designed and built
it (27 November 2026): each point below says what the plan built of it.

- **A block has no form between bound and planned.** Built: each path cut in two, one `Block`
  for one source and several, a subquery and one in `FROM` held bound until the read half of
  the block around it, after that block's pass (`plan/block.rs`, `pass`, whose rules stage 3
  built: `plan/proofs.rs`); the second and the third ways were not taken. As it was: `query::planned`, `join::planned` and the
  grouping's path each bind a `SELECT` and choose its reads in one function, and a subquery is
  planned whole while the block around it is still being bound: `Binder::subquery` calls
  `Plans::subquery`, which gives a finished `Node`, and `Subquery` and `Derived` keep that
  node alone. So the subqueries plan's "binding is finished before a read is chosen" (its
  section 15, "Built for a rewrite to come") holds inside a block and not across a subquery's
  edge: when the query around a correlated `EXISTS` is in hand, the correlating conjunct is
  already a made read (`index orders_user, made when the read opens: user_id = outer(id)`, in
  the runs above). A pass needs the conjuncts back. Three ways, for the plan to choose
  between: each path cut into a half that binds and a half that chooses the reads, a subquery
  kept bound until the pass around it has run; the conjuncts made again from a plan's
  templates and ranges, as `explain.rs` writes them; or the subquery planned a second time
  from its tree once the pass has decided. A subquery in `FROM` merged into a query of one
  source makes it a join, so the two paths want one form to start from.
- **Positions move when blocks are joined.** Built: `Bound::moved`, one loop over the list of
  operands `Bound::columns` reads, called by stage 3's aggregates merged and `LEFT` join
  dropped, held against the evaluator and against
  a subquery's runs (`tests/moved.rs`). As it was: a column is its place in the block's row, and an
  aggregate's is the count of the columns and then its place, so a row made wider moves the
  positions of the block around it too. The subqueries plan left this as one walk of a `Bound`
  that maps its positions and its captures, written once in `expr.rs` and not recursing. A
  subquery's output put where its column was named copies a tree, as an alias does: the
  copies that overflowed the depth test before (`.claude/rules/sql.md`, "The stack").
- **Nothing is known of a block's rows.** Built (`plan/known.rs`, held against the rows of
  seven oracles, the proofs' among them, and read by stage 3's pass): which columns are never
  NULL (the schema's, less those an outer join fills, and those its scope refuses the NULLs
  of), which sets of columns are unique (a unique index whose columns are NOT NULL, a key of
  a join's rows, a grouping's keys, a `DISTINCT`'s items), the columns held to one value and
  equal to one another (stage 1's classes), whether one row at most reaches the tail, and the
  order a grouping's or a `SELECT DISTINCT`'s rows come in. Left: the order a read gives,
  which `order::held` works out for one index of one table (stage 7), and a proof across
  collations (`docs/sql-proofs-plan.md`, section 22).
- **The tests have no switch for a rewrite.** Built with stage 1: `Choices::rewrites`. As it
  was: `Choices` gives a join's order and its reads,
  and `Choices::scanned` the reference. A rewrite wants one more choice, off for the
  reference, so that every oracle holds a statement rewritten against the same one left
  alone. The counts by `exec::note` in `subqueries`, `correlated` and `sub_picking` hold
  today's way and change with stage 6; the files of `sqltests/explain/` are pinned again at
  each stage; `explain.rs` gets a line for each new kind of step; and `docs/client/sql.md`
  says how often a subquery runs and that none is made a join.

### Compounds

From `docs/sql-union-plan.md`, sections 13 and 16. Each arm is planned and read as a query of
its own; what reaches it from outside is the tail and the conditions of the first two points.

- **The tail carried into the arms.** **Built** by `docs/sql-ordered-reads-plan.md` (section 11): under
  `UNION ALL` with keys that are bare result columns and a `LIMIT`, each arm gives only its first
  `offset + count` rows by the keys, through an index that holds the order where it has one, and
  the compound sorts what they give. Left: the arms merged in order ("What stage 7 leaves").
- **A `WHERE` around a compound in `FROM` carried into its arms**: built
  (`docs/sql-from-merge-plan.md`, section 9), each arm's own item in place, under a plain
  `UNION` in its collation alone. The compound itself is never merged (its section 18).
- **`OR` read as a `UNION` of two index reads** (index picking, section 14): with a compound's
  node there is something to rewrite it to. **Built** otherwise by `docs/sql-new-reads-plan.md` (stage 8, its section
  11, 2 December 2026): an `OR` of up to four arms read through several indexes, their ids
  joined, the `OR` left in the filter; an `OR` inside an arm, and one out of the filter, are left
  (section 8, "What stage 8 leaves").
- **A plain `UNION` that holds less**: its rows hashed, not compared in a `BTreeSet` of
  `Ordered` rows; the rows seen not cloned (each kept row is copied into the set today); one too
  large for memory. A `UNION` proved a `UNION ALL` where the arms cannot share a row (a key in
  each, constants or disjoint conditions of constants) is built (`docs/sql-proofs-plan.md`,
  section 11), and so is `EXISTS` over a plain `UNION` not making its items (its section 9);
  a proof wider than one column's constants is left.
- **An estimate of a compound's rows**: built by `docs/sql-estimate-plan.md` (the sum of its
  arms' estimated rows, a plain `UNION`'s too, then its `LIMIT`). Left: the rows two arms of
  a plain `UNION` share, which nothing estimates.

### Subqueries

- **A set is cut again for each outer row** (the review of the subqueries plan). Where a later
  table of a join is looked up through an index whose ranges take an `IN (subquery)`'s set,
  `index::ranges_for` turns the set's values into points of the column (`cut`), sorts them and
  drops the equal ones, and reads the table's length by `Tx::index_len` (the closure in
  `exec/join.rs`'s `Loops::cursor`, not the length `State` keeps for the read of ids), for every
  outer row, though for an uncorrelated set both are the same for the whole statement. The set
  itself is run once and kept. Its points could be kept beside it, cut and in the column's
  order, and the length read once into `State`. Small beside the searches each lookup makes
  (`n * SEARCH` rows walked), so left as built; it shows on a large set looked up for many outer
  rows.
- **Correlated subqueries made joins** (section 5): built for a correlation by equalities
  where no index answers it (`docs/sql-subquery-joins-plan.md`). Left, from its step 5 gate
  (29 November 2026): **the semi-join's and the anti-join's group of the loops** (its section
  13, steps 8 and 9), for a correlation that is no equality, which holds the subquery's table
  and tries it row by row; **a set where an index answers the correlation**, which the
  measurement had win 2 to 16 times for `IN`, `NOT IN` and `count` of many values and lose
  where it is held, `n` values tried for each of `n` rows (1e10 tries at 100,000); **an index
  made for a held set** (section 21 of the plan; stage 8's "no index made for a statement"),
  without which a large set beside a large table is tried row by row (**built** by
  `docs/sql-new-reads-plan.md`, section 4: a set held is keyed by its correlating equalities, and its gate 1
  widened the rule with the set priced keyed, `NewReads::rule_keyed`); **the estimate's size
  of a set**, where an equality on a column no index starts with is taken to keep ten rows,
  which made `Weigh::Chosen` keep sets that lose, and a set's rows guessed past `HOLD_BYTES`
  undo it under the rule too (`IN` and `NOT IN` of few values at 100,000 rows, which the set
  would win); and the rest of the plan's section 21. `docs/sql-heuristics-plan.md` (built,
  its section 8) widens the rule by statistics: a set where an index answers,
  by a bound on the set's rows and a run's cost, and an `EXISTS` or a `NOT EXISTS` whose
  outer columns have many values. Left by it: (a) on a table not analysed, or for a
  subquery of several tables; (b) by a count of the values in place of statistics.
  **A set over a subquery in `FROM` made from its rows, made first** (found by a review of
  that plan, 30 November 2026): the copy the rewrite reads holds the subquery already read,
  so `SELECT 1 FROM (SELECT * FROM orders) o WHERE o.user_id = u.id` holds `orders` as the
  subquery and again as the set; the copy given with the subquery still bound would let the
  set's block, which runs once, merge it. That plan's section 9 takes the case where an
  index answers the correlation, and leaves the rest (its section 16).
- **Left by the subquery joins plan, to be done later** (the user, 29 November 2026, on
  assumptions 10 and 30 of `docs/sql-subquery-joins-plan.md`, its section 21): a `NOT IN`
  where either side can be NULL, and the quantified comparisons (`x > ANY (S)`, `x > ALL
  (S)`), made joins. The plan rewrites `EXISTS`, `NOT EXISTS`, `IN` and a `NOT IN` whose
  sides are never NULL; these stay run for each row. Each is one conjunct more of the
  plan's semi-join group: `x > ANY` a semi-join on `x > i`, `x > ALL` an anti-join on `(x >
  i) IS NOT TRUE`, and `x NOT IN` an anti-join on `(i = x) IS NOT FALSE`, right for every
  NULL, which no index reads. They wait for the group, which its step 5 gate left out (29
  November 2026): a later plan.
- **A correlated subquery's result kept by its captured values**: built by
  `docs/sql-subquery-joins-plan.md`, section 14, for a scalar, `EXISTS`, `IN` and a quantified
  comparison (1,024 answers a subquery, 1 KiB each); a row `IN` and a row quantified
  comparison keep nothing, and a row subquery its last row. Left: **a held table kept between
  runs** where its read names no captured value (each run holds its tables again, under a
  budget of its own). The subqueries plan's section 20 and assumption 22. **Answers not
  kept where the captured columns are a key of the block's rows**, proposed by a review on
  29 November 2026, is left by `docs/sql-heuristics-plan.md` (its section 16): such answers
  are taken again where an alias names the subquery twice or the block itself runs for each
  row, the subquery joins plan's assumption 15 keeps them, and nothing measured the cost.
- **A subquery in `FROM` is read whole**, where it stays: run once into memory, outside the
  budget, and held even where it is the first table of the loops. Built,
  `docs/sql-from-merge-plan.md` (28 November 2026): one that is a plain block is merged
  into the block around it, so that `SELECT * FROM (SELECT * FROM big) t WHERE t.id = 5`
  reads one row of `big`; into one that stays, the conditions on its columns are carried.
  **Left by it, to be done
  later** (the user, 28 November 2026): the rows not held where the subquery is the first
  table of the loops, or the block's one source. Its rows would be read as they are made, so
  that a `LIMIT` around it stops it and nothing is kept, where the block around runs once (in
  a correlated subquery it is made once and kept for every run, and stays so). One that stays
  is a grouping, a `DISTINCT`, a window or a compound: a `UNION ALL` and a `LIMIT` with no
  sort need hold nothing, and the others hold their rows to make them. **Built**:
  `docs/sql-from-rows-plan.md` (22 December 2026), for a block that runs once, at most two
  open at a time. What it leaves is below, "What the from-rows plan leaves".
- **Left by the merges** (`docs/sql-from-merge-plan.md`, section 18, and its Implementation
  notes): a merge into a block run for each row, and a condition with a captured value
  carried in (the subquery's result kept by its captured values); a subquery its own pass
  would make plain (a `DISTINCT` proved away) merged; an item past an outer join that is no
  bare column (a form of `Bound` NULL where its row was filled, as SQLite has); an item that
  holds a subquery put in place; an item that is no bare column merged under a grouping
  with no `GROUP BY` that shows it (over no row its group shows a row of NULLs: the same
  form of `Bound`); a subquery that holds a join merged under an outer join,
  and one that holds a `RIGHT JOIN` (a layout that is not a flat list); a `UNION ALL` in
  `FROM` merged, the block made a compound over each arm; a subquery with a window merged
  where the block around only passes its rows on, and the block's `LIMIT` carried in; a
  condition that can fail carried in; the columns nothing names of one that stays, not
  made; two alike, made once; the estimate of one that stays from what was carried in
  (stage 5); stage 1's rules seen by the step (an `OR`'s factor); ties of a sort read in an
  index's order under a block whose order reaches a value. A merge into a block run for each
  row where an index then answers an equality to a captured value is
  `docs/sql-heuristics-plan.md`, section 9 (built); one where the index
  answers a range of a captured value, not an equality, is left.
- **A made read is never in the index's order**: it is since, **built** by
  `docs/sql-ordered-reads-plan.md` (section 9), so that
  "the latest order of each user" (`ORDER BY o.at DESC LIMIT 1` under a captured `user_id`) reads one
  row of an index on `(user_id, at)`. Left: one that holds only the first keys, and one weighed on
  a table not analysed ("What stage 7 leaves").
- **A correlated subquery is never a range's value** at a later table of a join (`b.k =
  (SELECT max(k) FROM c WHERE c.a = a.id)`): the conjunct is a filter. Assumption 21. **Built** by
  `docs/sql-new-reads-plan.md` (section 5): a correlated scalar subquery over outer columns is a lookup's value,
  and a held table's key's; one over captured values alone is still no value.
- **An uncorrelated quantified comparison reads its whole subquery** (the quantified plan,
  section 6): every row, once, to keep the least and the greatest, even where its first value
  would decide every row. **Its edges from an index's two ends**, where the subquery is a bare
  column of a table with an index on it, would read two entries and whether the table has a row,
  with "Aggregates answered from an index" (section 5). A correlated one stops when decided, and
  is run for each row as any correlated subquery is; a correlated one's least and greatest are
  never a range's value at a later table of a join. Its section 16. **Built** by
  `docs/sql-new-reads-plan.md` (section 9): the edges from an index's ends, where the subquery's `WHERE` is
  answered whole by an index's points and bounds and its next column is the item, with no
  `LIMIT`; the two ends' rows are read whole ("What stage 8 leaves").
- **What a subquery costs is not weighed**: built by `docs/sql-estimate-plan.md`, 28 November
  2026: a conjunct that runs a correlated subquery costs a run for each row that reaches it,
  so the order of the loops is chosen with it in mind; a set is sized by its subquery's
  estimate, and `SET_VALUES` is gone (10 is kept only where a set's subquery is not
  estimated, the reference). Left (that plan's section 14): the cheapest conjunct first,
  a cost for every form of expression, where a correlated quantified comparison stops, an
  uncorrelated `EXISTS` weighed by its rows, and the counts plan's step 6, which times
  these two rules on the laptop server.
- **A correlated subquery written twice is run twice.** Two uncorrelated subqueries alike
  share one number and run once (`docs/sql-proofs-plan.md`, section 10); two correlated ones
  are each run for each row, their answers kept apart by their two numbers (the subquery
  joins plan, section 14): two alike sharing one number, now that answers are kept, is left
  (its section 21).
- **A sort inside a subquery whose order nothing reads** is left out of its blocks before
  its read (`docs/sql-proofs-plan.md`, section 9): under `EXISTS`, `IN`, `ANY`, `ALL` and a
  scalar subquery with no window, and in `FROM` where the query around joins it or sorts
  (the user's choice, its assumption 4). A column of a row subquery keeps its keys.

### Joins

- **A lookup of loops read in their keys' order is priced as any lookup's rows**
  (`docs/sql-ordered-reads-plan.md`, gate 1, 30 November 2026, left for later by the user):
  at 1,000,000 orders, the far end of a join in order (`WHERE o.far = 1 ORDER BY u.id LIMIT
  10`, the kept users last in the order) gave up after 400 users whose lookups cost about
  4,700 rows walked each, where the estimate priced a row of a lookup at `BY_LENGTH`'s 90, 25 since the
  chunked rows (a
  row at random past the block cache costs 470 to 720, the heuristics plan's part five): the
  budget's work came to about twice the sort, 3.06 times the sort in all not analysed, 1.21
  analysed. Pricing those lookups as rows at random would turn it away; the heuristics plan's
  gate 2 priced every lookup by `BY_LENGTH` on purpose.

- **Ways of reading a join not tried** (the joins plan's section 20): a table moved across a
  `RIGHT` join (one moved across a `LEFT` join, and an outer join made an inner one where the
  `WHERE` refuses its NULLs, are built: `docs/sql-proofs-plan.md`, sections 13 and 15; an
  outer join made inner by a conjunct inside another group is left, its section 22);
  lookups kept by their values, so that a thousand orders of one user read the user once; an
  expression over outer columns (`u.id = o.user_id + 1`), or a `LIKE` pattern from an outer
  column, as a range's value (the first can fail for an outer row whose lookup finds nothing, so
  the plan's promise would need an exception); the sort keys read in the first table's index
  order, with a `LIMIT` that stops the loops and the order of the loops chosen with the `ORDER
  BY` in mind; a held table of only the columns the query names; a read of an index alone; and
  a join through the order of two indexes, merged, with no search for each row. **Built** by
  `docs/sql-new-reads-plan.md` (stage 8): lookups kept by their values (its section 6, on known values only),
  an expression over outer columns and a `LIKE` pattern from an outer column as a range's value
  (section 5: a value that fails reads by the columns before it, so that the conjunct fails
  only where a row reaches it, and no exception is needed), a held table of only the columns
  named (section 13) and a read of an index alone (section 14, as far as its slots go); the
  sort keys read in order are stage 7's. A join through the order of two indexes is left (its
  section 22).
- **Estimates from the tables' lengths alone**: a table not analysed has no statistics, and
  a range not counted is weighed by fixed shares (section 5, "Statistics for the planner"):
  `ANALYZE` and the counts give a table numbers (`docs/sql-statistics-plan.md`,
  `docs/sql-counts-plan.md`, built), but a skewed column is weighed by its mean, and a
  column no index starts with by the guess. The shares of each form of conjunct,
  `ROWS_A_VALUE`, `ROW_BYTES`, `HOLD_BYTES` and `UNCOUNTED_ROWS` are not measured; the joins
  plan's step 8 gate kept them, and the statistics plan's step 4 gate kept them again.
  **The number of values kept for a column of few values as a table grows**, and the rows a
  value for one of many (a rule by `V / R`), proposed by a review on 29 November 2026, is
  left by `docs/sql-heuristics-plan.md` (its section 16): every grown table the statistics
  plan measured chose the fresh analysis's plan with the rows a value kept, as built.
- **A table read again is costed with no try** (`docs/sql-statistics-plan.md`, its step 4
  gate, the user's decision of 29 November 2026 to leave it here): a later table held past
  `HOLD_BYTES` is costed as its read for each outer row, with no `TRY` for each of its rows
  tried against the outer row, which a held one pays. So a join of one rate to a million
  orders of five statuses, analysed (200,000 rows a status), read `orders` again, a scan,
  where the lookup was 1.57 to 1.59 times faster: the estimate gave the lookup 1,000,100 and
  the scan 1,000,000. A fix moves the plans of statements not analysed too. Taken with a
  held row's cost by `docs/sql-heuristics-plan.md`, section 7 (built, its assumption 8: 7b
  at 1,000,000 rows chose the lookup, 1.00 where it was 1.61, its part six).
- **A lookup's rows are priced as rows by id in id order** (`BY_LENGTH`), though a lookup
  whose outer rows come in no order reads its rows at random, 530 to 720 rows walked each at
  1,000,000 rows past the 16 MiB block cache (the heuristics plan's part five). Priced so
  at its gate 1 (`AT_RANDOM`, decision 8), three joins whose lookups came in the index's
  order ran 1.11 to 3.83 times slower (its part six), and its gate 2 (30 November 2026, the
  user's decision) reversed it. Left: telling a lookup whose outer rows come in the index's
  order from one whose rows lie at random, and pricing the second as rows at random.
- **No index made for a statement**: a join on a column with no index tries every held pair,
  10,000 rows against 10,000 some 10^8 conditions (section 5). **Built** by `docs/sql-new-reads-plan.md`
  (section 4): a held table is keyed by the columns an equality joins it on, a sorted list of
  its places searched for each outer row (17 to 1,467 times faster in part eight A). Left: a key
  on a bound (`a.x < b.y`), and a key of a hash (its section 22).
- **A held table past `HOLD_BYTES` is read again** for every outer row; nothing goes to disk.
- **Past eight tables a run's order is chosen greedily** (`EXACT_TABLES`), not exactly.
- **A join's sort keys are always sorted.** **Built** by `docs/sql-ordered-reads-plan.md` (sections
  4 to 7),
  with a `LIMIT`: the loops are read in their keys' order where an index holds the keys and the
  margin takes it, a chain past the first table among them; what it leaves is in "What stage 7
  leaves". The rest is the point as it was written. `FROM users u JOIN orders o ON o.user_id = u.id
  ORDER BY u.id LIMIT 2` read every joined row and sorted: a `LIMIT` alone stopped the loops,
  keys never did (`exec/order.rs`, `joined`), and every index read of a join was `Ids::Sorted`.
  The loops give their rows in the first table's order, so the sort can go where an index of
  the first table holds the keys by `order::held`'s rules: every key a column of that table;
  or a column an equality makes equal to one (`ORDER BY o.user_id` under `o.user_id = u.id`,
  by the classes below); or, past keys that are unique in the first table, columns of the
  next, looked up in its index's order. It needs the first step read `InIndexOrder` or
  `InReverseOrder` and a lookup read in its index's order (the reads exist for one table),
  and `plan/choose.rs` keeping, beside the cheapest order of each set of tables, the cheapest
  whose rows come in the keys' order, to weigh against the cheapest with its sort. It pays
  with a `LIMIT`, where the loops stop at `offset + count` rows. With none, a row read by its
  id costs more than its place in a sort held in memory, until an index is read alone ("Every
  column of a row is read").
- **Nothing is inferred from an equality.** Built (`docs/sql-conditions-plan.md`, 27 November
  2026): a condition of constants copied through an equality, and an equality between the
  members of a chain, in each scope of a join, kept where a read takes it and, in a join,
  evaluated at its table where none does. Left: the
  classes kept past the rewrite for the order above (the `WHERE` carried into an outer
  join's `ON` is built: `docs/sql-proofs-plan.md`, section 14; stage 3's facts read the
  classes again in the pass).
- **A join kept where its duplicates do not show.** A `LEFT` join whose table nothing reads
  and whose `ON` pins it is dropped (`docs/sql-proofs-plan.md`, section 12); one under a
  `SELECT DISTINCT` or an `EXISTS`, whose duplicates would not show, an inner one (which
  needs a foreign key), and a `RIGHT` join's group are left (its section 22).
- **Each lookup reads its rows by id.** A looked-up table is searched for each outer row and
  each id found is read by `Tx::get`, where a read of one table gathers its ids, sorts them
  and past `WALK_FACTOR` walks the rows once. Outer rows taken a batch at a time would let a
  join do the same; within a batch the joined rows then come in another order, unless they
  are put back. **Built** by `docs/sql-new-reads-plan.md` (section 7): the first lookup of a join whose table
  has 300,000 rows, which finds one row a value, read a batch of outer rows at a time, its ids
  in row id order and each outer row served its rows in the order it came; what gate 2 left of
  it is in "What stage 8 leaves".
- **No aggregate is taken below a join.** A grouping over a join joins every row and then
  groups. Where the keys and the aggregates' arguments allow, the side of many rows could be
  grouped first and its groups joined. Built for one case: a correlated scalar aggregate
  grouped by its correlating columns below a `LEFT` join (`docs/sql-subquery-joins-plan.md`,
  section 7).

### One table: the index and the rows

- **Rows by id in an index's order are priced as if their ids were spread**
  (`docs/sql-ordered-reads-plan.md`, section 21's "a heuristic told how ids lie", and its gate
  1, 30 November 2026, left for later by the user): where an index's order is the ids'
  order, a read in it reads by id as a walk does. At 1,000,000 rows a run of 10,000 rows read
  in order (`ORDER BY r10k, x LIMIT 10`, `r10k` the id over 10,000) cost 449,013 rows walked
  where the sort the margin chose cost 1,144,199 (2.55 times); at 100,000 rows it was 1.7
  times dearer. A join in order under a filter that keeps one row in 1,000 was 1.5 to 1.8
  times cheaper than the sort the margin chose. A heuristic that tells how an index's ids lie
  (from statistics, or the index's columns against the order the ids were leased in) would
  take them.

- **The index is picked by rule, not by cost** (`index::pick_at`'s `Rank`): built by
  `docs/sql-counts-plan.md` on a table of at least `COUNTED_ROWS` (1,000) rows, two indexes
  weighed by the counts of their ranges and the `WHERE`'s index against a read in an index's
  order. Left (its section 15): a shorter table, a candidate of more than `COUNTED_RANGES` (8)
  ranges, a lookup's and a made read's index, a scan against an index, a count as the share
  of a conjunct the read leaves, and a count's positions handed to the read, which today
  searches the index again. Measured at its step 6: a count of a TEXT index without a prefix, or
  of an index whose first column repeats, costs some 300 to 750 rows walked, about even
  with what it saves at 1,000 rows, where a count of one INTEGER column pays from 100 rows:
  a threshold by the kind of index was offered and not taken (`COUNTED_ROWS` kept); and a
  read in an index's order whose kept rows lie at the far end of the order gives up at
  the budget, 12 to 16 times the sort, as its section 7 accepted. Left after its second
  review: on a table not counted, or picked by the rule, a read that holds the keys is
  estimated sorted, within the executor's budget or past it (the estimate plan's rule).
  Taken up by `docs/sql-heuristics-plan.md` (built): a candidate counted by its count's
  cost against a share of the table's length, and the ordered read's margin, budget and
  fallback. Left by it: the estimate told how ids lie (a read of bunched ids is priced as
  spread, the fallback bounding it); and, found by its part six, an ordered read near the
  break-even (its alternative within 1.5 times its cost) whose kept rows are spread, which
  the margin turns away: where its rows by id come in id order it was the fastest, 2.1 to
  2.25 times the sort the margin took, and where they lie at random past the block cache
  the margin's sort was 8 times faster. Its gate 2 kept `EXPECTED_TIMES` at 4 (30 November
  2026, the user's decision); telling the two apart is the estimate told how ids lie.
- **One index a query**: no `OR` read as several ranges of different columns, and no two indexes
  for one `AND` (section 5, "Index intersection"). **Built** by `docs/sql-new-reads-plan.md` (section 11):
  an `OR` joined and an `AND` met, up to four indexes (`MERGED_INDEXES`), an `AND`'s part only
  within `MET_SHARE` of the best single read.
- **`WALK_FACTOR` was not measured**: measured by the load tool's `sql-costs` and set at 64
  by the user at `docs/sql-counts-plan.md`'s step 2 gate, 28 November 2026 (it was 16).
  Reading ids spread evenly one by one crossed one walk at about 1 in 55 of a table's rows on
  the laptop server at 100,000 rows and 1 in 85 to 90 at 1,000,000 (measured again after the
  review of 29 November 2026; the first runs gave 50 and 85). Left: ids bunched in one run
  were read 33 to 84 times slower by id than by a walk at every spacing measured, and the
  executor's rule (`ids * 64 < rows`) does not see how the ids lie; and a search of a TEXT
  index without a prefix, or of an index whose first column repeats, measured 15 to 30
  times an INTEGER one, where `SEARCH` is one number for every index.
  Measured again by the counts plan's step 6 (29 November 2026): at 1,000,000 rows, in a
  transaction of its own, 10,000 ids spread 1 in 100 read one by one cost some 250 rows
  walked each, the read 2.2 to 2.7 times a walk of 300,000, where `WALK_FACTOR` and
  `BY_ID` (64) take them by id; part one, after an untimed walk, gave 61 to 102. A number
  that depends on the table's length, or on how warm the cache is, is left. Taken up by
  `docs/sql-heuristics-plan.md` (built): the walk bounded by its ids' span, and a row by id
  and a search priced by the table's length and by the rows a search reads. Left by it: the
  block cache's size given to the SQL layer (the length's tiers are by rows), a walk that
  skips between far runs of ids, and a probe of a NULL or of the lowest INTEGER, whose
  prefix is all zeros, priced as none.
- **Every column of a row is read**, its large values with it: `tables` has no read of chosen
  columns, and no read of an index alone where it holds every column a query names. **Built**
  by `docs/sql-new-reads-plan.md` (sections 13 and 14, `tables::Tx::get_of`, `rows_of` and `index_entries`):
  the columns a block names are read and held, and an index is read alone where its entries
  give them (its first column of INTEGER, REAL or BOOLEAN, and the columns its points fix);
  an index that holds its columns' values is left (its section 22).
- **An index read in order that gives up starts again**: one of one table now carries on, and an
  index that holds only an `ORDER BY`'s first keys is read with a sort inside
  each group: both **built** by `docs/sql-ordered-reads-plan.md` (sections 10 and 8). Keys past a
  key of the
  rows are dropped (`docs/sql-proofs-plan.md`, section 8). Left: a join's fallback carried on ("What
  stage 7 leaves").
- **A `LIKE` stays in the filter** where its stem's range is exact, and one with no wildcard is
  not read as a point; a stem from a pattern that is not a constant makes no range, and no index
  is on a function of a column (the functions plan's section 16). Written out in section 5,
  "`LIKE` exploits indexes when able". A stem from a pattern of the outer row, in a join's
  lookup, is built (`docs/sql-new-reads-plan.md`, section 5).
- **No walk that skips** between far clusters of ids (index picking, section 14). A bare
  BOOLEAN column, `IS TRUE` and `IS FALSE` are points now (`docs/sql-conditions-plan.md`,
  section 7), weighed as a half in the estimate still. `c = ALL (...)` is not read as a
  point where the edges are one value and no NULL (the quantified plan, section 16).
- **A `DELETE` reads every row it deletes**, large values too, even where no filter is left
  after the ranges and the index's ids would be enough (**built** by `docs/sql-new-reads-plan.md`,
  sections 13 and 14: it reads the columns it names, and the index's ids alone where its
  ranges answer its `WHERE` whole); with no `WHERE`, `tables` could empty a
  table in one call (the writes plan, section 18).
- **A result is held whole in memory**, not read as the caller asks, which is also what an
  index path without a `LIMIT` waits for (the expressions plan, section 18, and the order
  plan, section 19).
- **A system table is made from every schema** at each read, and its filter is not taken into
  the read (the layer's plan, section 15).
- **Two conditions on one column are not met.** Built (`docs/sql-conditions-plan.md`, section
  6): a column's points are met and cut by its bounds, so `WHERE id = 1 AND id = 2` reads
  nothing. Left: points met in a lookup's and a made read's templates, and on a column with no
  index.
- **An `OR` of bounds of one column is a scan.** An `OR` of points of one column is read as
  its `IN`, and an `OR`'s common factor is taken out (`docs/sql-conditions-plan.md`, section
  5); `WHERE id < 5 OR id > 10` still scans, where it could be two ranges. An `OR` over
  different columns is "One index a query", above.
- **No index is read past a first column it has no condition on.** An index on `(a, b)` does
  nothing for `WHERE b = 5`; where `a` has few values it could be read once for each. Knowing
  that `a` has few needs the statistics. **Built** by `docs/sql-new-reads-plan.md` (section 12): one column
  passed over, by its statistics or on trial where the read costs no less than the scan; more
  than one column, and a skip as a lookup, are left.

### Expressions

- **A collation is found by name** for each comparison of each row (`Collations::compare` takes
  the name), not resolved once when the plan is made (the expressions plan's section 18).
- **A call is not simplified** when only some of its arguments are constants (the functions
  plan's section 16).
- **A filter's conjuncts that can fail are evaluated as written**: since
  `docs/sql-filter-order-plan.md` (built on 6 December 2026) those that cannot fail
  go first, a subquery's conjunct after a comparison of two columns that would refuse its
  row; the cheapest first among those that can would change which operand is evaluated, and
  so which error is raised ("What the filter-order plan leaves"). And an
  alias named twice is evaluated twice: `SELECT age + 1 AS n ... WHERE n > 5 AND n < 100`
  filters by `age + 1 > 5 AND age + 1 < 100`, the bound value copied to each naming.

### Aggregates, `DISTINCT` and sorts

- **An aggregate reads every row its `WHERE` keeps**: `count(*)` from an index's length, `min`
  and `max` from an index's ends, and a `GROUP BY` an index holds the order of, read group by
  group, are section 5's "Aggregates answered from an index". **Built** by `docs/sql-new-reads-plan.md`
  (sections 9 and 10): `count`, `min` and `max` from an index with no `GROUP BY`, and a grouping
  by hops; a grouping by hops with a filter left, with `sum` or `avg`, or of a `SELECT DISTINCT`
  is left.
- **Groups and `DISTINCT` rows are held in a `BTreeMap`**, compared value by value in their
  collations, with no hashing; a `GROUP BY` of many groups holds them all until the read ends.
  A hash of a key would be a function a collation gives, beside its comparison.
- **Work a grouping does not need** (the aggregates plan's section 20): the shown row held
  whole, even where no column of it is asked for (**built** by `docs/sql-new-reads-plan.md`, section 13: it
  holds the columns named alone, but a row an aggregate answered from an index or a hop reads,
  which is read whole); a `HAVING` over keys moved only where it
  compares one key with constants (`docs/sql-conditions-plan.md`, section 10), and not a
  join's; and a grouping proved away (a `GROUP BY` of a key). An aggregate written twice is
  computed once, and a `DISTINCT` whose rows differ already is proved away
  (`docs/sql-proofs-plan.md`, sections 6 and 7).
- **Everything held is held in memory**: a set, a subquery in `FROM`, a sort and a grouping,
  with no spill to disk.
- **A `DISTINCT` or a sort in `FROM` kept under any grouping or `DISTINCT`**
  (`Block::ordered`, the proofs plan's review). Narrowed to a block around that reads the
  order, it would let them go: a group's shown row; `min` or `max` over values equal but not
  alike (a REAL's `0.0` and `-0.0`, TEXT in a collation other than `binary`), which keep the
  first; a REAL `sum` or `avg`; a key, or a row a `DISTINCT` or a plain `UNION` keeps, of
  values equal but not alike. Proposed by a review on 29 November 2026 and left by
  `docs/sql-heuristics-plan.md` (its section 16): a guard of what a statement gives, its
  cost not measured.
- **A grouping's rows read backwards**: **built** by `docs/sql-ordered-reads-plan.md` (section 12).
  Sort keys that order nothing are dropped
  (`docs/sql-proofs-plan.md`, section 8: one row, a fixed column, a key again, keys past a key
  of the rows, and the first keys of the grouping or of a `SELECT DISTINCT` in order,
  ascending); every key of the grouping, all descending, is the groups read backwards, a field of
  `Group`.

### Plans

- **A plan is made at every `execute`**: `prepare` parses once, but `create_plan` reads the
  schema and plans again at each call, a parameter's value planned in as a constant. Plans kept
  across calls, with a parameter's type from where it stands, are the expressions plan's
  section 18 and the layer's plan's section 15.

### What stage 7 leaves

`docs/sql-ordered-reads-plan.md`'s section 21, and what its gate 2 left (1 December 2026,
part seven B on the laptop server; its step 11 notes give the numbers). Gate 1's two are
under "Joins" and "One table" above.

- **The bar of a join read in order rests on the guess of rows a value.** Not analysed, the
  loops sorted are estimated at `ROWS_A_VALUE`'s 10 rows a value where they hold 100 or
  1,000, and the sort itself is not priced, so a chain (or any join in order) within 10 % of
  that bar is turned away: 9.7 to 9.9 times slower at 100,000 rows, 92 times at 1,000,000
  (`ORDER BY c.code, l.at LIMIT 10000`, 1,000 lines a code). Analysed, it is taken. The
  sort's cost in the bar, or a join's fan-out told by the index (stage 8's numbers), would
  take it.
- **Rule 14 where the set made turns the read in order away.** Section 13 weighs a block's
  subqueries for the read in order it may take, and then the block, a join now, is weighed
  again and may sort: an `EXISTS` correlated by a column no index answers, `ORDER BY s LIMIT
  10`, ran 18.7 times the rule as it was, a `NOT IN` at `LIMIT 1` 3.9 times. The block's
  read and its subqueries decided together (section 21's "rule 14 where a conjunct is left
  holding a subquery", below) would see it. The same blind spot for a select item (gate 2's
  rule, never made where the block sorts whatever): `ORDER BY s LIMIT 1000` over an index of
  `s`, which section 13's test takes for a block that sorts (no read in order within the
  budget), made its item a join 4.7 times faster than now, the join reading in order after all
  (planned: `docs/sql-rule14-items-plan.md`). These are part seven B's numbers, with the set
  tried row by row. With the set keyed (stage 8), the join is sorted instead, so that plan was
  rewritten on 5 December 2026 to make the item of any such block that sorts into a join,
  measured first. **The item's case is taken**: built on 6 December 2026, the item made and
  priced (below, "What the select item's plan leaves"); the conjuncts' case stays.
- **A grouping's margin turns away a read in order several times cheaper.** Analysed, at
  100,000 rows, `GROUP BY g LIMIT 10` over groups of 100 rows read in order was 3.9 times
  (3.2 spread) cheaper than the map, and `EXPECTED_TIMES` times its rows passed the bar; at
  1,000,000 rows the same was taken and 35 times cheaper. A grouping's loss read in order is
  bounded (1.2 times the map to its end, 1.8 past its budget), so a narrower margin may suit
  it.
- **`OUT_OF_ORDER` rests on one noisy run at 1,000,000 rows.** There one plan measured as two
  ways differed by up to three times, and the slow ways ran once (past the 20 s cutoff); set
  at 2 by the user from best against best (0.7 to 1.9 times). Rounds interleaved across the
  ways, or the block cache's size given, would settle it.
- **An order read with no `LIMIT`**, which waits for a read of an index alone (stage 8,
  "Every column of a row is read"). **Built** by `docs/sql-new-reads-plan.md` (section 14) for an index
  read alone; a read of rows by id in an index's order with no `LIMIT` is not taken.
- **A compound's arms merged**: each arm read in its order and the least row taken, so that
  the compound reads `end` rows in all and holds none; and a plain `UNION`'s arms.
- **A grouping in order** over a join; descending (a group's rows then come last first,
  which a shown row and a REAL `sum` see); through an index with columns after the keys,
  where nothing reads the order within a group; a `SELECT DISTINCT` the same way.
- **A made read that holds only the first keys**, and one weighed on a table not analysed.
- **A join in order whose conjuncts hold a subquery, past `SAME_LOOPS_TIMES`**: the two
  lists of reads sharing their conjuncts (a filter as places in one list, or a subquery held
  by an `Arc`, as a row subquery is).
- **A join's fallback carried on**, and its loops sorted within runs past a chain.
- **A `LIMIT` with no sort key**: its loops chosen under the cut (the plan's assumption 7).
- **Rule 14 where a conjunct is left holding a subquery**, and where an index holds the keys
  only through an inferred condition; the block's read and its subqueries decided together,
  so that `n` is the rows of the read taken.
- **A chain through a held table**, its rows held in the keys' order; and a join through the
  order of two indexes (stage 8).
- **Where a lookup's outer rows come in its index's order**, told from rows at random (the
  heuristics plan's gate 2).
- **Ties settled**, an index in descending order, `NULLS FIRST` (the order plan's section
  19).
- **A read in order under `Block::ordered`**, where the tie does not reach the value.
- **`Known::order` for a plain block**: the order its read gives, known only once the read
  is chosen, for a block around it to read.

### What stage 8 leaves

`docs/sql-new-reads-plan.md`, built (1 and 2 December 2026): what its section 22 leaves for later,
and what its steps, gates and review leave. From its section 22:

- **An index that holds its columns' values**, in `tables`: a slot of every column's value needs
  a list of slots whose width is known when the index is opened (the column layout of "The table
  model", section 5), TEXT values of any length somewhere, and the merge's whole-table and
  catch-up paths, `load_table` and `analyze` written for it. With it: a read alone of any column
  of an index, an order with no `LIMIT` for them, and a held table read from an index.
- **A join through the order of two indexes**: as the slots are, it spares a lookup's search an
  outer row and still reads each row by id, so a keyed hold beats it wherever the table can be
  held; it pays only past `HOLD_BYTES`, or with the index above.
- **A key on a bound** (`a.x < b.y`), its matches then in the key's order and not the held
  order; and **a key of a hash**, which needs a function a collation gives beside its comparison.
- **A held table kept between a correlated subquery's runs**, its key with it: a correlated
  subquery's join holds its tables, and makes its key, again at each run.
- **A batch across a group's edge**, under a join read in its keys' order, and of a made read's
  runs.
- **Hops and skips past more than one column**; a grouping by hops with a filter left or with
  `sum` and `avg`; a `SELECT DISTINCT` by hops; a skip as a lookup.
- **An `AND` weighed by a sample**: the first slots of each part met, to see whether the columns
  go together, before the rest is read.
- **An `OR` inside an arm, and one that leaves the filter** where every arm is answered whole.
- **Several indexes for a lookup and a made read.**
- **A count's two positions handed to the read** (the counts plan's section 15), which an index
  alone would use twice.
- **A large value read in part**, and a row's mean size in the statistics, for `ROW_BYTES`.
- **`SLOT` by the index's form** (8 or 16 bytes a slot), and by the block cache; and `SLOT` in
  stage 6's run of a made read (`sub::indexed_takes`' run prices no slot, which step 1 left for
  gate 1 and gate 1 did not take up).
- **A semi-join's and an anti-join's group of the loops**, the quantified comparisons made
  joins, and the rest the subquery joins plan leaves.

From step 13, a read of an index alone (its section 14):

- **A made read's and a lookup's column fixed by their points**: their ranges are made when
  they open, so only their first column (where the entries give it) or none is read alone; a
  lookup on a TEXT column in `binary` reads its rows.
- **A read alone priced in a join and in a write**: a join's held steps and lookups, and a
  write's read, are read alone where the index gives every column named, but `Problem` and a
  write's pick price them reading rows by id.
- **An index read whole alone in a scan's place where a slot's row may be read** (a first
  column on INTEGER or REAL that may be NULL), with a by-id budget for a column found mostly
  NULL (section 14): not taken; sorted as before.
- **A merged read or a skip weighed against a single read alone** (left at gate 2):
  `merged::read` and the skip weigh against the read of one index priced with its rows by id,
  so a merged read can beat a single read that would run alone.

From step 14, lookups batched (its section 7):

- **`BATCH_IDS` past a walk's crossing** (gate 2 set `BATCH_ROWS` at 4,096 and kept
  `BATCH_IDS`): a batch stops growing once its ids pass `BATCH_IDS` (16,384), then above `length /
  factor` at 300,000 rows (4,687) and 1,000,000 (11,111; at the prices of 23 December 2026 it is
  30,000 and 40,000, so `BATCH_IDS` lies below it now), where a batch's ids are read by a walk
  of the table; so a batch of a lookup of many rows a value walks the whole table for each
  batch. Part B's lookup of 100 rows a value (`b.h = i / 100`, its ids side by side, so that
  unbatched each lookup is one short walk, `Stream::Walk`) was 2 to 3 times slower batched at
  random; gate 2 batches only a lookup of one row a value (`BATCH_ONE_ROW`), which leaves it
  unmeasured whether a batch of many rows a value bounded by the crossing would pay. With 10,000
  outer rows doubling from 16, a batch of 4,096 and one of 16,384 ran the same batches (8,176
  rows, then 1,824).
- **The NULL share of a read alone** (step 13, kept as it is at gate 2):
  `index::read_alone_rows` prices rows by id for a NULL's share on a nullable INTEGER or REAL
  first column, where the planner's ranges never hold a NULL slot they do not fix.
- **A batch's bytes against a later hold**: they come off the budget before a later step first
  holds its table, so near the budget that table is read again for each outer row.

From gate 1 (2 December 2026, the user's decisions):

- **A set's distinct columns guessed a tenth** (gate 1 item (a)): `Guess::values` takes every
  column of a `Source::Derived` as a tenth of its length, so a set made first (`SELECT DISTINCT
  o.user_id ...`, a column unique in fact) is guessed to hold each value ten times, and a
  lookup from it priced some ten times short; a set's distinct or grouped columns, or a unique
  one, should count as unique. Part A's losses did not trace to it.
- **`Weigh::Chosen`'s runs priced for every outer row**: the estimate prices a correlated
  subquery's run for each outer row that reaches it, `Runner::answers` (the answers kept by
  their captured values, `KEPT_RUNS`) not priced, so with few values it took the set where the
  runs won by up to 7,583 times (part A's "EXISTS, few values, o", 100,000 runs priced, 1e11
  rows walked, against 0.1 million); it stays a test's choice.
- **A correlated `count` made a set at 1,000 rows a value** (left at gate 2): part four's "count,
  many values, oi" at 1,000 users and 1,000,000 orders takes the set, keyed, 3.51 times the
  runs (timed on the dev PC, one round), where the rule as it was took it unkeyed, 4.05 times;
  `indexed_takes` prices a run as a search and its rows by id, where an index read alone
  (section 14 of `docs/sql-new-reads-plan.md`) would count them from the index, unpriced there.
- **`docs/sql-rule14-items-plan.md`**, a select item's subquery of rule 14's block made a join
  where an index holds the keys past the executor's budget: left unbuilt. Part A ran its own
  case (6.7 and 7.0 million rows walked) with every way one plan, so it does not decide it, and
  the plan's review recommended skipping it. On 5 December 2026 it was rewritten at the user's
  word around the keyed set (section 1). Keyed, the item's join is sorted and is one plan
  whether or not an index holds the keys, at every window planned (100 to 2,500 rows of 10,000,
  not analysed). It reads 20,000 rows from the tree there, where the runs read 10,000 for each
  row of the window. **Built** on 6 December 2026 (section 1).

From gate 2 (2 December 2026, the user's decisions, after part eight B):

- **An `OR` not numbered on a short table** (section 11's rule): it stands in for the scan
  whatever it costs; on `u` of 30 rows, `k = 1 OR name = 'n3'` is estimated at 194 rows walked
  against the scan's 30.
- **No merged read or skip under a tail** (`merged::read`'s `tail`): it also turns one away under
  `ORDER BY ... LIMIT` where no index holds the sort keys, so that the block scans and sorts; the
  check could be narrowed to where an index read in the keys' order can serve the tail
  (`order::access`'s `for_the_order`, or a candidate that holds the keys).
- **Section 4's keyed hold against lookups priced on a guess**: not analysed, a lookup is priced
  at `ROWS_A_VALUE` (10) rows a value, so the keyed hold of the outer rows is chosen where the
  inner column has one. Against the plain lookups chosen before the plan (part B's `kept` group,
  `plan off`): 4.6 to 4.9 times faster at 100,000 rows with 10,000 outer rows, 1.65 times slower
  with 1,000, and 1.13 to 1.82 times slower at 1,000,000 rows; at 3,000,000 rows, analysed or
  not, the hold is 2.06 to 2.11 times slower than lookups whose outer rows come in id order (1.28
  to 1.37 at 100 a lookup), the lookups' order not seen.
- **A lookup kept on guessed values** (gate 1's rule, known values only): not analysed, the hold
  chosen in its place lost up to 12.6 times at 100,000 rows and 143 at 1,000,000 (`ok`, 1,000 a
  value) to lookups kept; analysed, chosen right in all 14 cases.
- **A lookup by id at random, unbatched, past the store's cache** (gate 1's item 8): about 1,100
  to 1,270 rows walked at 1,000,000 rows, priced 220 (a search and `BY_LENGTH`'s 90); batched in
  4,096 rows, about 250. (Measured before the rows were in chunks;
  priced 155 since.) A lookup no batch takes (kept, in a group, a chain's link, under
  `BATCH_FIRST` outer rows, more than one row a value) is priced some five times short there.
- **Hops not measured**: `HOP_SEARCH` was measured on a hop that reads no row with its `count(*)`
  at 100,000 and 1,000,000 rows; a hop that reads its row, a `min` or `max` end (still priced a
  fresh search and a row by id), and hops at 3,000,000 rows (a fresh search 750 there) were not.
- **A stem from the outer row of a sixteenth of its table**: not measured (`OUTER_STEM` looks it
  up; priced, about three times slower than the hold).
- **A `LIKE` from the outer row with no stem**: `OUTER_STEM` cannot tell, at planning, a pattern
  whose stem is empty, so it is looked up and walks the index whole for each outer row: 1.40 to
  1.56 times slower than the hold at 100,000 and 1,000,000 rows (part B's `none`; gate 2's
  check).
- **A trial that gives up**: a skip or hops on trial past their budget cost the scan and the
  `TRIAL_SHARE` spent first: 1.04 to 1.12 times the scan in gate 2's check (`g100k`, `g1k` at
  100,000 rows not analysed, a skip of 1,000 values where the range read was 5). At 100,000
  rows `g1k`'s hops are 1.6 times faster than the scan, but on trial the budget (about 198
  groups) gives up before its 1,000 groups, and analysed they are priced past
  `EXPECTED_TIMES`.

From the review of steps 1 to 15 (2 December 2026), its findings not fixed:

- **A lookup past `KEPT_LOOKUPS` values left neither kept nor batched**: `Problem::kept_cost`
  does not keep a lookup whose values pass `KEPT_LOOKUPS` where `choose::batch_worth` says it
  would be batched, but `join::batch_first` batches at most one lookup a join, and none in a
  group of an outer join, read alone, under a join read in its keys' order or a chain's link.
  Such a lookup is then looked up for every outer row: the estimate and the read agree (priced
  unkept, read unkept), but keeping its first `KEPT_LOOKUPS` values would save `KEPT_LOOKUPS`
  times `outer / values - 1` lookups (about half of them where the values are twice
  `KEPT_LOOKUPS`). The
  second lookup of `o JOIN u JOIN p` by two keys of large tables is the plain case. Whether it
  is batched is known only once the loops are chosen (`alone` from `block::name_join`, the
  first worth batching from the order), so `kept_cost` cannot ask it as it prices a step.
- **A hop's row read for its key where the group shows an end's row**: section 10's hop of one
  key takes the key from the index's entry (`Hops::keyed_alone`) only where no row is shown;
  where the group shows its one `min` or `max`'s row (`SELECT k, max(v) FROM t GROUP BY k`), the
  group row is the end's, and the hop's row by id serves only its key, which the entry gives as
  well. Found fixing the review's item on `keyed_alone`; not built, since it moves the price of
  every such grouping.
- **`decode_body_of`'s allocations**: three vectors a row (the slots wanted, their cells, the
  cells chosen) and each chosen cell cloned, a value read whole included, where a slot chosen
  once could be moved out. Not measured; `tables/tests/codec.rs` holds it against
  `decode_body`.
- **A quantified comparison's edges read whole rows** (section 9): the two ends' rows are read
  by id, as step 13 chose, where an entry's value would serve an INTEGER, REAL or BOOLEAN item.
- **The review's weighing not measured**: its fixes to the weighing (a join table's scan priced
  with its filter, a kept lookup priced by every outer column its values read, a skip's hop and a
  hop's row priced as they read) change what the planner picks after gate 2's measurements, and
  were not run on the laptop server.

From the review's second look (2 December 2026):

- **No index weighed for an order with no `LIMIT`**: the pick weighs no index read alone that
  holds the keys against the `WHERE`'s index, so `SELECT a FROM z WHERE a = 1 ORDER BY b` reads
  `z_a`, which holds no `b`, and sorts, where an index of `(a, b)` read alone would not.

### What the chunked rows leave

`docs/chunked-rows-plan.md` (23 December 2026), step 5: the prices of a row by id and of a probe were
measured again and set; what is left of the table's own is in section 5, "The table model".

- **`MET_SHARE`, a half, was tried beside a quarter alone**, on part six's 41 queries, and narrowly lets
  in the query it was raised for: in 1a of `tests/costs.rs` (`p = 3 AND q = 7`, 1,000,000 rows) the second index's part costs 10,130
  against a limit of 12,565. A second index a quarter less selective is left out, and the read of one
  index then took 148 to 176 ms where both took 3.8.
- **Numbers set on the old layout and not touched**: `HOP_SEARCH`, `OUTER_STEM`, `TRIAL_SHARE`,
  `KEPT`, `BATCH_LENGTH`, `BATCH_ROWS`, `BATCH_ONE_ROW`, `EXPECTED_TIMES`, `ON_A_GUESS`,
  `OUT_OF_ORDER` and `ITEM_SET_MAKING`. Each compares reads of rows by id, which are now cheaper, with
  walks, which are not. Parts seven and eight of `tests/costs.rs`, which set most of them, were not
  run again, and part six not at 3,000,000 rows. The shorter run of them is the next thing to do
  (section 2).
- **One price for ids near and far**: from 1,000,000 rows, past the block cache, a row by id among
  ids far apart, or in an index's order, costs 125 to 320 rows walked, and among ids near each other
  10 to 12. 25 and 30 stand between. So `ORDER BY w LIMIT 1250`, `w` rising with the ids, is sorted
  where its index is 12 times as fast (61 ms against 704), since the same price would take the same
  read of a shuffled column, three times as slow as its sort. Telling them apart needs statistics of
  how an index's order follows the ids'.

### What the select item's plan leaves

`docs/sql-rule14-items-plan.md`, built (5 and 6 December 2026): its section 11, and what its
gates found.

- **A join read in order that `ordering::best` turns away for the same join sorted** (gate 1's
  decision 3). `SELECT l.id, (SELECT count(*) FROM short_t t WHERE t.q = l.id) FROM lines l
  ORDER BY l.at LIMIT 1000`, 100,000 rows of `lines` (an index on `at`), 100 of `short_t`: the
  item is made (within the budget, 1,562 rows) and the keyed join is sorted, 237,691 / 249,426
  rows walked against 130,898 / 141,957 for the runs read in order (rule 14 as it was). Forced
  to read in order (`InOrder { margin: false, ..ALL }`), the keyed join is estimated at 64,623
  against the sorted one's 133,338, and the unkeyed join read in order ran in 59,359 / 63,823:
  `ordering::best`'s margin takes the sorted one. At 1,000,000 rows the keyed join is read in
  order. The price within the budget (`K` the rows the read in order may read) keeps the join
  here and cannot cure it: its cost is the scan and the sort.
- **`KEY` measured** (its section 11): a probe of the set and its key's making were measured
  by step 1. Case A's remainder (the item made, less its baseline and the set alone) less case
  C's, over the 9,000 rows more, gives 1.4 to 1.65 rows walked a probe of a set of 10,000 rows
  (`KEY · log2 S + TRY` prices 1.30 with the set guessed at 1,000, 1.63 at its 10,000), and
  some 4,000 to 4,600 for the key (priced 997 guessed, 13,288 at 10,000). The set alone, a
  count grouped by a column, took 3.2 to 3.4 times its read at 10,000 and 100,000 rows, 1.85 to
  3.7 on `short_t` (`SET_MAKING` 2, `ITEM_SET_MAKING` 4.0). Setting `KEY` belongs to the new
  reads' numbers.
- **A gain missed by `indexed_takes`**: correlated by a column an index answers (`r`), analysed,
  the rule refuses the item at a window of 2,500 rows of 10,000, where made it ran 0.76 of the
  runs; it takes it at 5,000 (0.43 / 0.44). Not analysed, it refuses both.
- **The price's edge**: on two tables of 10,000 rows it makes the item from a count of 6, where
  measured it wins from about 7 (6 paid 1.09 / 1.17 times the switch off); and on 1,000,000
  rows of `lines` against 1,000 of `short_t`, at `LIMIT 1000`, it keeps a join that paid 1.13 /
  1.14 (the probes, 968,477 priced against 1,000,000). Gate 2 kept both, a margin of 5.0 past
  the budget not worth a constant and the tests it moves.
- **A grouping block's and an `ordered` block's items**, past the budget (its assumption 2).
- **The conjuncts' blind spot** (above, "What stage 7 leaves"): the set made turns the read in
  order away; the block's read and its subqueries decided together would see it.
- **The runs priced with the answers kept** (`Runner::answers`), as for `Weigh::Chosen` (above,
  "What stage 8 leaves"): the price takes a run for every row of the window.
- **Large values by reference lost** where the item is made (its section 10, assumption 10),
  as for every item made a join.
- **A second item's probes** (a review's observation, 6 December 2026, not checked): where a
  block has two select items priced, the second's `K` is taken on the block with the first's
  set kept as a source, a grouped set `choose.rs` may count as more than one row a key, so
  more rows than the block keeps. The price would then refuse more than it should, not less.

### What the from-rows plan leaves

`docs/sql-from-rows-plan.md` (22 December 2026): its section 9.

- **A subquery in `FROM` first in a correlated block** is still held. Where the correlated subquery
  stops early and runs once or twice, making the rows each time would be cheaper; that needs a price.
- **The loops' order weighed with it in mind**: a large `UNION ALL` read first now costs no memory, and
  read later still does. The planner prices both as before (assumption 7), and as if every row were
  wanted: `(f UNION ALL f) s, f g WHERE g.id = s.x LIMIT 10` holds `g` whole, 0.9 s over 1,000,000 rows,
  where ten lookups would do (the plan's step 4 notes, case *k*).
- **A `LIMIT` around carried into the subquery**, so that a sort or a grouping in it keeps fewer rows
  (also among what the merges leave, "Subqueries" above).
- **A `DISTINCT` that gives each row when first met**, as SQLite does. Its rows come in the order of
  their columns today, which this would change where no key asks for an order.
- **A sort's rows freed as they are taken**: each row is, but the `Vec` that held them is not until the
  last.

### What the `IN` list's plan leaves

`docs/sql-in-list-plan.md` (22 December 2026): its section 7, its gate, and what its build found.

- **The first element compared before the search**: a value that is always the first written costs one
  comparison in turn, and a search at any length (3 to 4% of a query among 4 constants, 11% among 100).
  It would take most of that away for one comparison more in every other search. Not built or measured
  (its gate, the user's decision).
- **An `IN` of rows** (`(a, b) IN ((1, 2), ...)`) is still taken in turn. `RowSet` would serve, but the
  elements of one position may compare in different ways from row to row, so it needs a group for each
  combination.
- **A list of constants and a few others** (`x IN (1, 2, ..., y)`), taken in turn too: search the
  constants, then take the others. The constants written after one that can fail must still wait for it,
  or an error goes missing.
- **More than 64 points through an index**: `id IN (100 constants)` on a key walks the whole table and
  tests each row, 868 ms over 1,000,000 rows on the laptop server with the list searched. The limit is
  the index-picking plan's assumption 10. Likely the larger gain for such a query.
- **Keys for TEXT**: a `nocase` search folds both sides at every comparison.
- **The sort looks at no flag**: a long list's sort can run past a statement's time limit (10,000 texts
  took 3.8 ms on the development PC).
- **A gap in `group_oracle`'s check**: where a `DISTINCT` is proved away it takes the reference with no
  window, which can fail where a `LIMIT 0` evaluates nothing. No seed in use reaches it; found when the
  generator's draws moved.

### What the filter-order plan leaves

`docs/sql-filter-order-plan.md` (6 December 2026): its section 12, and what its build found.

- **Those that cannot fail ordered by what they keep**, the fewest rows first, by the guess's
  shares: a few comparisons a row, against a plan's text that would follow the statistics
  (its assumption 3's other choice).
- **`Bound::fails` widened**: calls and operators that cannot fail for the types the binder
  lets through (`abs` of a REAL, `length`, `lower`, a `LIKE` whose pattern and escape are
  constants read when the plan is made), so that more conjuncts move under the same rule (its
  assumption 4's other choice). A candidate found at its gate 1: a row form (`RowForm`'s
  comparison, `BETWEEN` and `IN` of a list) over operands that cannot fail, which step 2's
  report found put after the comparisons and so read through other ranges; it touches
  `factored` and the known values too (the user, 6 December 2026: left for later).
- **What the rule costs** (its step 4, cases d to g; kept at its gate 2, the user's decision of
  6 December 2026): a conjunct that can fail and keeps few
  rows, cheap to evaluate, written before conjuncts that cannot fail and keep most rows, is now
  evaluated after them, which run for every row it would have turned away. Over 1,000,000 rows,
  `abs(x) = 5` written first: before two integer comparisons 1.02 to 1.06 times as long, before
  a TEXT comparison under `nocase` 1.03 to 1.08, before an `IN` of 100 constants 1.11 to 1.14 (1.6
  until the list was searched, `docs/sql-in-list-plan.md`, 22 December 2026), before an `IN`, a
  `BETWEEN` and a TEXT comparison 1.21 (1.7 to 1.8). Ordering those that cannot fail by what they keep (above) does not reach
  it. Leaving a costly one that cannot fail where it was written, after a cheap one that can,
  would, and adds no error (the plan's section 3 covers any order in which those that can fail
  keep their order), but loses the guard written after what it guards wherever it is done, so
  it needs a price of what each conjunct costs and keeps.
- **The reads the order moves** (kept at its gate 1, the user's decision of 6 December 2026):
  the walk, the pick, the merge, a lookup's and a key's value take the conjuncts in the order
  evaluated, so a read can differ from the one chosen over the order written and meet a row
  that one did not, adding an error against it (`filter_order::a_read_the_order_moves`). The
  promise is against a scan with the conjuncts as written. Its other choice, the reads chosen
  over the order written and the filters left then ordered, brings back two orders at the
  places of the plan's assumption 5.
- **An alias of an `AND` split into its parts** (section 4, "An alias of `a AND b`"), so that
  its parts move each on its own; named alone, as the whole `WHERE`, its parts already do,
  and left alone as what a read leaves of a filter it is evaluated whole in the order written.
- **A lookup step's own filter and its joining conjuncts as one list**, both evaluated for the
  same rows, so that a joining conjunct that cannot fail goes before an own one that can (its
  assumption 8's other choice).
- **Values**: an `AND` in a select item or in an `OR`'s arm in the same order. It adds no error
  by the same argument, but `docs/client/sql.md` section 5.6 promises values left to right (its
  assumption 2's other choice).
- **The inferred conditions after the written ones** in a join's step: an inferred condition
  nothing implies, which cannot fail, is evaluated after a written conjunct that can (the
  plan's section 2 keeps their place), where before it would turn rows away more cheaply.
- **No assertion over a finished plan**: a walk of the plan cannot tell a list of conjuncts from
  one conjunct that is an `AND` (an alias's, a merged item's, a factor's) left alone as a
  filter, nor, in a join's step, a written conjunct from an inferred one; the assertion is made
  where each list is made (`conditions::in_order_evaluated`). A plan that marked a list as
  ordered, or kept a conjunct that is an `AND` apart from a list, would let a walk check it.
