# Statistics for the planner: design plan

This is the third of three plans for stage 5 of the order in `docs/remaining_work.md`,
section 8 ("Numbers for the planner"), and for its section 5's "Statistics for the
planner". It rests on the two before it: `docs/sql-estimate-plan.md` ("the estimate
plan": the gather, `Numbers`, the cost of a read, `EXPLAIN ESTIMATE`) and
`docs/sql-counts-plan.md` ("the counts plan": the candidates, the pick, where a
candidate's rows come from).

After those two the planner counts a range whose values it knows when the plan is made.
For everything else it still guesses: ten rows to a value of a column that is not unique
on its own, whatever the column holds. A lookup of a join, a read made when it opens and
a set are all of that kind. Here a table can be **analysed**: a statement reads it once
and keeps, for the table, its rows, and for each index, how many values its first column
has, its first two, and so on. The planner reads those in place of the guess.

```text
SELECT * FROM rates r JOIN orders o ON o.status = r.status
  orders: 50,000 rows of 5 statuses, an index on status; rates: 5 rows, status unique

orders' rows for one rate, as the estimate takes them
  today, and after the two plans before this one   10: a tenth of the length is taken
                                                   as the column's values, 5,000
  after ANALYZE orders                             10,000: 50,000 rows over 5 values
  where the statement says o.status = 'paid'       its rows, counted (the counts plan)

  by hand, from the rules of this plan and the two before it. At 10 rows a lookup the
  planner looks orders up for each rate; at 10,000 it holds or scans it
```

**Status:** written on 28 November 2026; nothing is built, and it waits for the two plans
before it. It was first written as one plan for the whole stage. You were asked that day
about the five assumptions that set its reach and **decided three plans**, built in the
order the estimate, the count, this one; of this plan's, you confirmed assumptions 1
(statistics gathered by a statement and left to age) and 2 (kept in `tables`, a record a
table) as written, and then 3 (the rows a value kept as a table grows), 5 (the analysis
holds the indexed columns in memory) and 6 (`EXPLAIN ANALYZE` a parse error). The other
[assumptions](#assumptions), 4 and 7 to 12, each with its other choice, you approved
together as written the same day. No assumption is open. Written against `240f101`, before either plan is
built: where this plan names their code, it names it as they describe it. Section 17
says what I read, what I ran and what I did not check. SQLite 3.50.4 was run for
assumptions 1, 2, 3, 6 and 9.

In short:

1. **What is kept** (section 3): for a table its rows; for each index how many values its
   first column has, its first two columns together, and so on.
2. **Where** (section 4): one record a table in `tables`, at a key of a new kind, written
   by `Tx::analyze` alone. No write of rows touches it.
3. **The merge never refuses over it** (section 5): a log entry of its own, replayed by
   taking the proposal's record unless the head's is newer or the table is gone.
4. **`ANALYZE [table]`** gathers them (section 6), and **`system.statistics`** shows
   them (section 7). They age until it is run again.
5. **The planner reads them** (section 8): the values of a column an index starts with,
   in every share that reads them; the rows a range of points gives, where the points'
   values are no outer columns; and the length of a table with no index.
6. **The rows a value are kept as analysed; the table's length is read live.** A table
   grown since keeps its rows a value, not its number of values.
7. **`EXPLAIN ANALYZE` is a parse error**: the spelling is kept for a later form.

Six build steps: statistics in `tables`; `ANALYZE` and `system.statistics`; the planner
reading them; a measurement, with a gate; the stack and the deliberate breaks; the guide
and the tidy-up.

Ten things are easy to miss:

- **Statistics are a guess that ages.** No write of rows touches them, so no commit pays
  for them and no merge can refuse over them.
- **An index's id is never used again** (`Schema::next_index` only grows), so an entry of
  a dropped index is read by nothing and needs no removing.
- **A table created and analysed in one transaction is in neither the base nor the
  head.** The replay checks the merged tree, after the `Create` before it is replayed.
- **`EXPLAIN ANALYZE t`.** `EXPLAIN` takes any statement, and the explain plan keeps that
  spelling for a statement run with its counts. SQLite explains its `ANALYZE`.
- **`values` is a reserved word.** `system.statistics`' columns are named around it.
- **Two keys are one value where the index's order makes them equal**: `a` and `A` under
  `nocase`, a NULL and a NULL. Counted in `binary`, a `nocase` index's values would be
  too many.
- **The analysis holds every row's indexed columns in memory** for the length of the
  call, large values among them.
- **A count beats a statistic.** Where the counts plan counted a candidate, the count
  stands; statistics are for the reads it cannot count.
- **The rows a value are not the rows a lookup finds.** A user who has orders has 6; a
  user taken at random has half of one. A join's share already says the second, and the
  statistic only feeds and bounds it (section 8).
- **An analysed table under `COUNTED_ROWS` rows now has numbers** where the counts plan
  left it to the rule: its pick is by cost (assumption 8).

## 1. Terms

- **The estimate plan**, **the counts plan**: the two above. **An estimate**, **the
  numbers**, **the gather**: as in the first. **A candidate**, **the pick**, **counted**:
  as in the second. **A share**, **a weight**, **looked up**, **held**: as in
  `docs/sql-joins-plan.md`. **A walk**, **points**, **a range**: as in
  `docs/index-picking-plan.md`. **A made read**, **a set**: as in
  `docs/sql-subqueries-plan.md`.
- **Statistics**: what an analysis kept of a table. **Analysed**: the table has them.
- **The values**, of an index's first `k` columns: how many different keys of those
  columns its rows had, by the index's order.
- **Rows a value**, of an index's first `k` columns: the table's rows when analysed over
  those values.
- **The base**, **the head**, **the proposal**, **the merged tree**, **replay**: as in
  `docs/table-model-plan.md` and `.claude/rules/tables.md`.

## 2. What changes, and what does not

Changes:

- `src/model/tables/`: a key of a new kind, `stats_key` (`tables.rs`); `stats.rs`, new:
  `Statistics`, its record's codec and the analysis; `Tx::analyze`, `Tx::statistics`,
  `View::statistics`, `LogEntry::Stats` and its coverage (`handle.rs`); the replay of the
  entry (`merge.rs`).
- `sqlparse/`: `Statement::Analyze`, the contextual word `ANALYZE`, and the refusal of
  `EXPLAIN ANALYZE`.
- `src/sql/plan.rs`: `Node::Analyze`, and `Choices`' statistics. `src/sql/plan/schema.rs`:
  the statement. `src/sql/exec.rs`: its arm, and `note`'s count of statistics read.
- `src/sql/system.rs`: `system.statistics`.
- `src/sql/plan/numbers.rs`: the gather reads statistics. `src/sql/plan/choose.rs`:
  `values`, and the rows a range gives (section 8).
- `src/sql/explain.rs`: `analyze`'s line, and the word `statistics` on an `estimate:`
  line. `src/bin/sql.rs`: `HELP`.
- `src/bin/load/`: a part of `sql-costs` (section 9).
- The guide, the rules files, `docs/sqlparse.md`, `docs/remaining_work.md` (section 13).

Does not change:

- What a statement gives, as a set of rows, and with an `ORDER BY` in its order.
  `ANALYZE` changes no statement's rows.
- The plan of a statement over tables that are not analysed.
- The write path of `tables`: an insert, an update or a delete writes no statistic, and
  the merge of a commit of rows is as it was.
- The stored formats there are. One record kind and one log entry are added.
- The count of a range, the candidates and the rule of what is counted.
- The executor's reads, the evaluator, the binder, the pass.
- The reference, and a plan made under an order, reads or lengths given by a test: no
  statistics are read unless the test gives them.
- `collections`, `magoi`, the services.

## 3. What is kept

```rust
/// What an analysis found of a table, as it was then.
pub struct Statistics { /* private */ }

impl Statistics {
    /// The table's rows.
    pub fn rows(&self) -> u64;
    /// For the index named `index`, how many values its first column had, its first
    /// two columns together, and so on, one number a column; `None` for an index the
    /// analysis did not see.
    pub fn values(&self, index: &str) -> Option<&[u64]>;
}
```

- **Two keys are one value** where the index's order makes them equal: TEXT by the
  column's collation, a NULL equal to a NULL.
- **Each number is at least the one before it and at most the rows**; all are 0 for an
  empty table.
- **Nothing else**: no histogram, no sample, no size of a row (section 15).

SQLite 3.50.4 keeps the same, as the mean rows of a value in place of the values: for
`orders` above, `50000 6 1`.

## 4. Where, and who writes it

**The record**: one a table, at `stats_key(table)`, kind 5 in `[table u32][kind
u8][part u24][low u64]`. It is inside `table_keys(table)`, so `drop_table` removes it
with the rest and a `Drop` entry covers it. Its bytes: the rows, seven bits to a byte;
then for each index, in id order, `[index id u16][columns u8]` and a number a column,
seven bits to a byte. A record that does not read so is `Malformed`. An entry whose index
the schema no longer has is skipped by the reader; ids are not used again.

**`Tx::analyze(&mut self, table: &Table) -> Result<Statistics, magoi::Error>`**, and
nothing else, writes it.

- It reads every row once (`Shape::scan`), keeping for each row id its values in the
  columns any index names, a large value read whole; then walks each index the handle can
  open, slot by slot in its order, and counts for each `k` the slots whose first `k`
  values differ from the slot before, by the index's comparison. The rows is the count of
  the scan.
- It holds those values in memory for the length of the call (assumption 5).
- An index whose collation the handle lacks gets no entry.
- It writes the record in one `steps`, and marks the table analysed in the transaction.
- It writes no row and no index, and sees the transaction's own rows.
- Its refusals are a read's: `NoTable`, `TableChanged`.

**`Tx::statistics(&self, table)` and `View::statistics`** read it: `None` for a table
never analysed.

**Staleness.** No insert, update or delete writes the record. It is as the last analysis
left it until the next. `add_column`, `drop_column`, `create_index` and `drop_index`
leave it: a new index has no entry until the table is analysed again, and a dropped
one's is skipped.

## 5. The log and the merge

A commit that analysed a table carries `LogEntry::Stats { table }` (7), written after the
`Alter` entries and before the first `Table`. It covers `stats_key(table)`. A table
dropped later in the same transaction loses its entry, as it loses its `Alter`. On the
head the commit is accepted as any is. Off the head the entry is replayed so:

| What the replay finds | It does |
| --- | --- |
| The merged tree has no schema for the table, the log's entries before this one replayed: the head dropped it | Nothing: the entry is dropped from the stored log |
| The head left the table's statistics record as the base had it (`Merge::unchanged`), a table this log's `Create` made among them | The proposal's record is taken |
| The head changed it (another analysis) | The head's stays; the entry is dropped |

The first check reads the merged tree, as `Lease`'s does (`catalog::schema(&*merge,
table)`), not the head: a table created and analysed in one transaction is in neither
the base nor the head, and its `Create` is replayed first. It never refuses.

Rows committed between the analysis and the merge make the record as stale as a minute's
wait would; a statistic is a guess either way. A head that altered the table's schema
does not stop the record being taken: an entry of an index the head dropped is skipped
when read.

**Tests** (`tables/tests/stats.rs`): the codec and every malformed record; `analyze`
against a model (the rows sorted by `reference_cmp`, distinct prefixes counted) over the
fifteen indexes, NULLs, `nocase`, large values in an indexed column, an empty table; the
record after a drop of the table, of an index, of a column, and after rows written
(unchanged); stale handles; the log entry, its place and its coverage; each row of the
table above on two clusters, beside a commit of rows, an `Alter`, a drop and a create; a
table created and analysed in one transaction, merged off the head; `faults` given a
client that analyses; `merge`'s list of entries.

## 6. `ANALYZE`

```sql
ANALYZE            -- every table of the partition
ANALYZE users      -- one
```

- **Grammar** (`sqlparse`): `ANALYZE` is a contextual word, the word only as a
  statement's first token, as `EXPLAIN` is; `Statement::Analyze(Option<QualifiedName>)`.
  Nothing else follows the name.
- **`EXPLAIN ANALYZE` and `EXPLAIN ESTIMATE ANALYZE` are parse errors**, whatever
  follows: ``EXPLAIN ANALYZE` is not supported``. The spelling stays free for the
  statement run with its counts (`docs/sql-explain-plan.md`, section 15). SQLite 3.50.4
  explains its `ANALYZE` as bytecode, 57 rows (run: section 17).
- **The statement** (`plan/schema.rs`, `Node::Analyze`): the table found by the rule of
  names (`NoTable`); a system table is `Invalid`, `ANALYZE of a system table`, as a write
  to one is; any parameter is unused, as for a schema statement. With no name, every
  table of the partition in the order of their names, none an error.
- **It runs** `Tx::analyze` for each table, in the statement's transaction, and gives no
  rows, as a schema statement does. Committed or rolled back with the rest.
- **The `sql` binary**: `HELP` lists it; it prints `ok`.

## 7. `system.statistics`

A fifth system table, a row for each number kept:

| Column | Type | It is |
| --- | --- | --- |
| `table_name` | TEXT | The table |
| `index_name` | TEXT | The index, or NULL for the table's own row |
| `column_count` | INTEGER | How many of the index's first columns the row is about, or NULL |
| `row_count` | INTEGER | The table's rows when analysed |
| `value_count` | INTEGER | The values those columns had, or NULL for the table's own row |

Rows in the order table, then index, then columns; none for a table never analysed. It
reads the transaction, as the rule for adding a system table allows
(`.claude/rules/sql.md`): a read in `names` that gives each table's `Statistics`. The
names are checked against the four tables' at step 2, and none is a reserved word.

## 8. The planner reads statistics

**The gather** (the estimate plan's section 3) reads `Tx::statistics` for each table it
reads a length for, and keeps them in the `Numbers`. `note` counts each read.

Where a table is analysed, four guesses are replaced. `R` is the rows the statistics
hold and `V(i, k)` the values of the first `k` columns of index `i`.

| The guess | With statistics |
| --- | --- |
| `values(c)`: the length for the one column of a unique index, else a tenth of it | Where `c` is the first column of an index: the length over that index's rows a value, `R / V(i, 1)`, and at least 1. The unique rule first, as today. Else the guess. Every share that reads `values` reads this: `c = v`, `c = d` of two tables, an `IN`, `IS NULL`, a grouping's keys |
| The rows a range gives where the walk has points on the first `k` columns and each point's value is a constant, a captured value or a scalar subquery's (a made read, a candidate not counted, a lookup of constants): the length times the weights of those conjuncts | The rows a value, `R / V(i, k)`. With a bound on the next column, that times the bound's share |
| The rows a lookup's range gives where a point's value is an outer column: the length times the weights of what it answers | The weights still, by `values` as above, and no more than the rows a value |
| The length of a table with no index: 1,000 | `R` |

The third row is the one to get right. A join's equality `o.user_id = u.id` keeps one row
in the larger of the two columns' values: with 100,000 users and 8,334 of them with
orders, half an order for each user, though a user who has orders has 6. The statistic
says 6; the share says a half, and the share is right for a row of `users` taken at
random. So the statistic feeds the share (the first row) and bounds it, and does not
stand in for it.

- **Where a candidate's rows come from**, in order (the counts plan's section 6, with
  one line more): its count; one a range for a unique whole key; **the rows a value of
  the columns it has points on, where the table is analysed**; else the shares.
- **The rows a value are kept, not the number of values** (assumption 3). A table of
  1,000 orders of 100 users, analysed, then grown to 100,000 orders, is taken to have 10
  orders a user still, and so 10,000 users. That is right for a column whose values grow
  with the table (a key of another table) and wrong for one whose values are fixed (a
  status), where a constant's range is counted and corrects it.
- **Of two indexes that start with one column**, the first in the schema's order gives
  its values.
- **The pick of an analysed table is by cost**, counted or not (assumption 8): the counts
  plan picks by cost where the table is counted, and an analysed table has numbers too.
- **A lookup's and a made read's index stay the rule's**, as the counts plan left them.
- **A table not analysed** is estimated as before this plan. Nothing warns.
- **`ROWS_A_VALUE` and the shares stay** as the guesses with no statistics and for a
  column no index starts with.
- **A BOOLEAN column's share** stays a half where nothing counts it; an index on it has
  its points counted (the counts plan), and its values kept here.
- **`EXPLAIN ESTIMATE`** says `statistics` where a read's rows came from them.

## 9. The measurement

`sql-costs` (the counts plan's section 9) gains a part, run on the laptop server at step
4:

- **`ANALYZE` itself**: its time and the memory it holds, at 100,000 and 1,000,000 rows,
  for a table of the scenario's five indexes.
- **Joins analysed and not**: a join through a column of many rows a value (a status), of
  few (a key of another table), and of a skewed one (half its rows of one value), each
  run as the planner chose it not analysed, as it chose it analysed, and with the other
  order and read forced.
- **A grown table**: the same joins with the tables analysed at a tenth of their rows.

**Gate:** every statement where the chosen plan was not the fastest, with the numbers
the planner had; whether `ROWS_A_VALUE` or a share moves; whether the rows a value or the
values are kept (assumption 3), for you to set.

## 10. What a statement gives

- **Its rows are what it gives without statistics**, as a set with each row as often,
  and with an `ORDER BY` whose keys leave no tie, in the same sequence.
- **With no `ORDER BY`**, the sequence, the rows a `LIMIT` alone takes, a group's shown
  row and which error is raised follow the plan, as they do today, and a plan can now
  change when a table is analysed. `docs/client/sql.md`, section 4, promises none.
- **`ANALYZE`** gives no rows, reads every row of each table it names and writes one
  record a table. In a transaction that is rolled back it leaves nothing.
- **A statement over tables not analysed** has the plan the two plans before this one
  give it.

## 11. The stack

`Tx::analyze` is called from the executor's arm for `ANALYZE`, a statement that holds no
expression: nothing sits under it. The analysis is loops; nothing recurses.

The gather's read of a statistics record is a call into `tables` from under the read
half, one record opened and read whole, shallower than the counts plan's search. `depth`
gains the counts plan's phase run again with every table analysed. Every step that
touches the planner measures on 448 KiB, 10 runs of 10, and stops if a shape that passes
today fails.

The parser's frame for a statement holds nothing more: `parse_statement`'s arm for
`ANALYZE` is one call to a function of its own.

## 12. Tests

**The choices**: `Choices` gains `Statistics`: read, none, or given. Under the reference
none; under an order, reads or lengths given, none unless the test gives them.

**The oracles there are** gain, for a share of their statements, a run after `ANALYZE`
of their tables, against the same reference: `oracle`, `join_oracle`, `sub_oracle`,
`group_oracle`, `union_oracle`, `from_oracle`, `write_oracle`. Each asserts it met a read
whose rows came from statistics.

**By hand:**

- `tables/tests/stats.rs`: section 5's list.
- `src/sql/tests/statistics.rs`: `ANALYZE` of one table, of all, of none, of a system
  table, of a missing one, with a parameter, in a transaction rolled back, after a drop
  of an index and a new one; `system.statistics`' rows after each, and for a table never
  analysed; section 8's table, each row, with statistics given, by `note::estimates` and
  the plan; the grown table; a count standing where there are both; a table not
  analysed, its plan the one before; the pick of an analysed short table by cost; what a
  plan reads, by `note`.
- `tests/system.rs`: the fifth table among the names, its columns, its rows on a database
  with no tables.
- `tests/explain.rs`: `EXPLAIN ESTIMATE`'s word `statistics`.

**`sqlparse`** (`sqlparse/tests/parse.rs`): `ANALYZE` bare and with a name, quoted and
qualified, by its tree; `analyze` a name anywhere else; what follows the name an error;
`EXPLAIN ANALYZE` and `EXPLAIN ESTIMATE ANALYZE` with their spans.

**Script files**, in the folders there are (assumption 10): `ANALYZE` in
`sqltests/schema/` and `sqltests/grammar/`; `system.statistics` in `sqltests/system/`;
the refusals in `sqltests/refused/` (step 2); a plan before and after `ANALYZE` in
`sqltests/explain/estimates.sqltest` (step 3, where the numbers first move).

**Edited expectations.** Step 1 edits `merge`'s list of log entries. Step 2 edits the
tests that list the system tables (`tests/system.rs`, `sqltests/system/`). Step 3 moves
no plan of a statement over tables not analysed. Each step lists every expectation it
edited; an edit no rule accounts for stops the step.

**Deliberate breaks**, each made, seen to fail a named test, and put back (step 5):

| Break | Fails |
| --- | --- |
| `analyze` counting NULLs as values that differ | `stats` |
| `analyze` comparing TEXT in `binary` under `nocase` | `stats` |
| `analyze` counting the first column's values for every `k` | `stats` |
| The `Stats` entry not covering its key | `stats`, `Uncovered` |
| The `Stats` entry written after a `Table` entry | `stats`, the log's order |
| The replay taking the proposal's record over a head's newer one | `stats` |
| The replay refusing where the head dropped the table | `stats` |
| The replay checking the head, not the merged tree, for the table | `stats`, a table created and analysed |
| An insert writing the statistics record | `stats`, the record after rows; `merge`, `Uncovered` |
| An entry of a dropped index read for another | `stats` |
| The number of values kept, not the rows a value, on a grown table | `statistics` |
| A statistic taken where a count was made | `statistics` |
| A lookup's rows from the first column's values where its walk has two points | `statistics` |
| The rows a value taken for a lookup whose point is an outer column, in place of the lesser of it and the weights | `statistics`; `join_order` |
| `ANALYZE` of a system table run | `statistics` |
| `EXPLAIN ANALYZE t` parsed as the explanation of `ANALYZE t` | `sqlparse`'s tests |

## 13. Documentation

- **`docs/client/sql.md`**: its opening and section 3, the calls (what a plan reads);
  section 4, the statements: `ANALYZE` (what it reads and writes, that statistics age,
  that it changes no rows); the joins (what statistics replace: the rows a value, a
  lookup's rows, a table with no index); "Reading through an index" (a made read's
  rows; the pick of an analysed table); "`EXPLAIN`" (`statistics`, `EXPLAIN ANALYZE`
  refused); section 7, `system.statistics`; section 9, the list of what it does not do
  (statistics come off; what section 15 leaves goes on). Each new claim is run as
  `.claude/rules/client-guide.md` says.
- **`docs/client/tables.md`**: `analyze`, `statistics`, `Statistics`; that statistics age
  and no write keeps them; the merge's rule for them, and that it refuses nothing.
  **`docs/client/introduction.md`**, section 7, where it lists what the merge refuses:
  nothing new.
- **`docs/sqlparse.md`**: `ANALYZE`'s grammar, the contextual word, `EXPLAIN ANALYZE`
  and the names it takes among the departures from SQLite.
- **`.claude/rules/tables.md`**: `stats.rs`, the key, the log entry, the replay, the
  tests. **`.claude/rules/sql.md`**: this plan among its plans; the lines of
  `plan/numbers.rs`, `plan/choose.rs`, `plan/schema.rs`, `system.rs`, `explain.rs`; the
  tests; "Adding a system table" (one that reads the transaction). **`sqlparse.md`**,
  **`load-tool.md`**, **`client-guide.md`** (the rows of its table for `sql` and
  `tables`).
- **`CLAUDE.md`**: the plan out of "Plans not built yet"; the Architecture list's line
  for the SQL layer.
- **`docs/remaining_work.md`**: its opening and section 1; section 3, the gate; section
  5, "Statistics for the planner", built or left; section 6, the results kept on the
  laptop server; section 8's stage 5, and "Estimates from the tables' lengths alone",
  built or left.

## 14. Build order

One step at a time, after the two plans before this one are built. Each ends with `cargo
test`, `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check`, and a report.
Files go back to CRLF after `cargo fmt`. No step makes a commit. Each step that touches
the planner measures `depth` on 448 KiB, 10 runs of 10.

1. **Statistics in `tables`.** Sections 3 to 5.
   - Tests: `stats`; `faults`; `merge`'s log entries.
   - Done when: the checks pass; nothing of `sql` changed.
2. **`ANALYZE` and `system.statistics`.** Sections 6 and 7.
   - Tests: `statistics`; `system`; `sqlparse`'s; the script files.
   - Done when: the checks pass, and no plan moved.
3. **The planner reads statistics.** Section 8.
   - Tests: `statistics`; `join_order`; the oracles after `ANALYZE`.
   - Done when: the checks pass, and no expectation of a statement over tables not
     analysed was edited.
4. **The measurement.** Section 9, on the laptop server.
   - Done when: each statement's plans are timed. **Gate:** section 9's.
5. **The stack and the deliberate breaks.** Section 11; every break of section 12.
   - Done when: `depth` passes on the 1 MiB it runs on and on 448 KiB, 10 runs of 10,
     every shape that passes today; every break was made and put back, each file then
     compared with a copy made before.
6. **The guide, the rules files and the tidy-up.** Section 13.

Step 1 rests on nothing of the two plans before this one, and could be built before
them. Step 2 rests on step 1 and, for the refusal of `EXPLAIN ESTIMATE ANALYZE` alone,
on the estimate plan's word. Step 3 rests on both plans.

## 15. Later, and not part of this plan

- **Statistics kept by each write**: a count of rows and of values moved by every insert
  and delete, which every commit would then write and every merge reconcile. You chose
  the statement (assumption 1).
- **Statistics that say they are old**: the rows when analysed against the length now,
  and an analysis started by the layer.
- **A sample or a histogram** of an index's values (SQLite's `sqlite_stat4`, which the
  build that was run lacks), for a skewed column whose value is not known when the plan
  is made: the 25,000 orders of one user show here as a mean of 6.
- **An analysis that does not hold the indexed columns in memory**: each index's rows
  read by id as its slots are walked, or a sample.
- **A captured value and a join weighed alike.** Section 8 gives a correlated subquery's
  read the rows a value (6 orders for the user it is run for) and the same rows met
  through a join the share (half an order for a user). Each is right for its own
  estimate, and stage 6, which weighs a subquery against the join it could be made,
  needs them on one footing: the share of outer rows that find anything.
- **A column no index starts with**: its values are a guess still.
- **A row's mean size**, for `ROW_BYTES`.
- **A lookup's and a made read's index chosen by statistics**, where two indexes take
  the outer value (the counts plan's section 15).
- **`ANALYZE` of an index or a schema**, as SQLite takes.
- **`EXPLAIN ANALYZE`**: the statement run, each line with what it read beside what was
  estimated.
- **"No index is read past a first column it has no condition on"**
  (`docs/remaining_work.md`, section 8): the values of an index's first column are now
  known; the read is stage 8's.

## 16. Rests on the two plans before it

What this plan takes as built: from the estimate plan, `Numbers` and the gather (its
section 3), the cost of a read taking the rows gathered (4), the `estimate:` lines and
their word (8); from the counts plan, the candidates and where a candidate's rows come
from (its section 6), `Choices`' `Counts` and `Pick` (12), the scenario `sql-costs` (9).
If either build departs from one of these, its Implementation notes say so, and this
plan is read against them before its step 3.

## 17. What I checked

**Read:** what the estimate plan lists (its section 15), and for this plan in
`src/model/tables/`: `handle.rs` (`LogEntry`, `Covered`, `drop_table`, `commit`,
`entries`), `merge.rs` (`merge`, `take_catalog`, `take_schema_count`), `tables.rs` (the
keys and their ranges), `index.rs` (its opening, `compare`, `range_as`);
`.claude/rules/tables.md`, `model.md` and `sqlparse.md`, whole.

**Run**, 28 November 2026: SQLite 3.50.4, through Python 3.14's `sqlite3`, on `users`
(10,000 rows, 50 ages, 7 cities, indexes on `age` and on `(city, age)`), `orders` (50,000
rows, half of them of user 1, an index on `(user_id, at)`) and a table with no index:

- `ANALYZE` writes `sqlite_stat1`, a row an index: `orders_user` `50000 6 1`, `users_age`
  `10000 200`, `users_city_age` `10000 1429 29` (the rows, then the mean rows of a value
  of the first column, of the first two), and `bare` `100` for the table with no index.
  This build has no `sqlite_stat4`: `orders`' 25,000 rows of one user show as a mean of
  6.
- After 49,990 rows of `orders` were deleted the row was unchanged: statistics age.
- After `DROP INDEX users_age` its row was gone.
- `EXPLAIN ANALYZE t` and `EXPLAIN ANALYZE` each gave 57 rows of bytecode: the
  explanation of the `ANALYZE` statement. `EXPLAIN QUERY PLAN ANALYZE t` gave none.
- `ANALYZE t_a` (an index), `ANALYZE main` (a schema) and `ANALYZE main.t` ran; `ANALYZE
  nosuch` was `no such table`.

Searches: no `ANALYZE` in `sqlparse/src/`; `Schema::next_index` only added to;
`table_keys` covers every kind of a table's keys; the four system tables' names in
`src/sql/system.rs`.

Nothing was compiled for this plan.

**Not checked:**

- **The merge's replay of an entry that is dropped** (`Replayed::Drop`): from
  `.claude/rules/model.md`, as `named`'s `Open` uses it; not read in `model/log.rs`.
- **That `Merge::unchanged` is true of a key neither the base nor the head has**: taken
  from its use for a created table's keys; not read.
- **`Tx::analyze` beside a build**: that a statistics record written in a transaction
  that also builds an index is not a `BuildWithRows`, and that `steps` and `interrupted`
  serve it as they serve the other calls.
- **The place of the `Stats` entry**: `entries` was read (creates, drops, alters, then
  each table's rows); that an entry between the alters and the first `Table` breaks no
  check of the replay but the one read (`Alter` after a `Table`) was not run.
- **`Shape::scan` and reading an index's slots whole** (`FixedList::range` over its
  length): named in the rules file, not read.
- **The memory of an analysis**, and its time: nothing was measured.
- **How a system table reads the transaction**: `system.rs`'s four read the schemas
  alone; the rules file says one may read the transaction through `names`. Not read.
- **The other system tables' column names**, for `system.statistics`' to match.
- **`plan/schema.rs`, `explain.rs`'s line for a schema statement, `src/bin/sql.rs`**: not
  read for this plan.
- **The two plans before this one as built**: neither is built.
- **The stack**: nothing was built.
- **Section 8's third row**: that a lookup's rows are the lesser of the weights and the
  rows a value is from the reasoning there, not from a run; step 4 measures it.
- **Every number in the opening**: by hand.

## Assumptions

**Decided by you**, 28 November 2026, each put with its other choices:

- **Three plans for the stage**, built in the order the estimate, the count, this one.

1. **Statistics are gathered by a statement and left to age**, as SQLite's are (run).
   Confirmed as written. *The other choice was:* kept by each write, so that every
   commit of rows writes them and the merge reconciles them.
2. **They are kept in `tables`**, a record a table, behind `Tx::analyze` and
   `Tx::statistics`. Confirmed as written. SQLite keeps them in a table of its own,
   `sqlite_stat1` (run). *The other choices were:* a table of the partition that the SQL
   layer writes as rows; or gathered by the SQL layer through the public reads and handed
   to `tables` to store.

**Mine.** Each has its other choice. Assumptions 3, 5 and 6 were put to you on 28
November 2026, each with an example, and confirmed. The rest, 4 and 7 to 12, you
approved together as written the same day, at your word and without their being put one
by one.

3. **The rows a value are kept as analysed, and the table's length is read live**
   (section 8). SQLite keeps both as analysed (run). **Confirmed by you as written.**
   *The other choice was:* the number of values kept, which is right for a column of
   fixed values and wrong for a key of another table. Step 4's gate asks again with
   numbers.
4. **A statistic's merge never refuses**, and a head's newer record wins. *Other
   choice:* the later commit's record wins.
5. **`analyze` holds the indexed columns of every row in memory.** **Confirmed by you as
   written.** *The other choices were:* each index's rows read by id as its slots are
   walked, slower and holding nothing; or a sample.
6. **`EXPLAIN ANALYZE` is a parse error**, and `ANALYZE` is not explained, where every
   other statement is. SQLite explains it (run). **Confirmed by you as written.** *The
   other choice was:* `EXPLAIN ANALYZE t` explains the statement, and the later form is
   told apart by the word after `ANALYZE`.
7. **`system.statistics` is built here.** *Other choice:* statistics shown only through
   `EXPLAIN ESTIMATE`.
8. **An analysed table's pick is by cost, counted or not.** *Other choice:* by cost only
   where counted, as the counts plan has it, statistics serving the estimate alone.
9. **`ANALYZE` takes a table's name or nothing.** *Other choice:* an index's name and a
   schema's too, as SQLite's does (run).
10. **The script tests go in the folders there are.** *Other choice:* a folder of their
    own, `sqltests/statistics/`.
11. **A changed schema leaves the record**: a new index has no entry until the next
    analysis. *Other choice:* `create_index` gathers its own entry as it builds.
12. **What is left** is section 15's list. *Other choice:* any of it built here.
