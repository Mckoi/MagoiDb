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

**Status:** written on 28 November 2026, and **built**, every step, on 29 November 2026,
after the two plans before it; its step 4 gate you decided the same day, everything kept as
built (the Implementation notes, below). It was first written as one plan for the whole
stage. You were asked that day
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

## Implementation notes

**Step 1: statistics in `tables`** (29 November 2026). `stats_key` (kind 5, inside
`table_keys`) and `kind::STATS` in `tables.rs`; `src/model/tables/stats.rs`, new:
`Statistics` (`rows`, `values`, as section 3 has them, and nothing more public), `Kept`
(the record's numbers by index id, `encode` and `decode`), `read` and `analyze`.
`Kept::decode` refuses as `Malformed`, beside the cut and the unreadable, ids not in
ascending order, an entry of no columns, and numbers that fall or pass the rows (the rule
of section 3 read as part of the format); `Statistics::of` skips an entry whose id the
schema lacks and refuses one whose index has another number of columns. The analysis is
as section 4 says: one `Shape::scan`, each row's values in the slots any opened index
names (`Shape::load` for a large one) in a list in row id order, then each index walked
by `Ix::range` from end to end with no search, a slot's row found by a binary search of
that list (a slot whose row the list lacks is `Malformed`), and for each slot how many of
the index's first columns it shares with the slot before by `Ix::equal_in` (new: the
column's `compare_value` with its collation, NULL equal to NULL), every `k` past them a
new value. Each index is opened alone (`Ix::of`) and one whose collation the handle
lacks is skipped, where `Ix::all` would refuse the whole table. `value.rs`' `put_varint`
and `get_varint` became `pub(crate)`.

`Tx::analyze` checks the handle (`open`), analyses on the transaction's tree, writes the
record in one `steps` and adds the table to `analysed`, a set that holds created tables
too (a created table's `Create` covers its schema and sequence alone) and that
`drop_table` removes the table from; `Tx::statistics` and `View::statistics` check the
handle and read. `LogEntry::Stats { table }`, `[7][table u32]`, one for each table in
`analysed`, in table id order, after the `Alter` entries; it covers `stats_key(table)`.
The replay (`replay_stats`) refuses a `Stats` after any `Table` entry, as `Alter`'s does,
then answers `Replayed::Drop` where the merged tree has no schema for the table or the
head changed the record (`Merge::unchanged`), and otherwise takes the record. Of
section 17's unchecked points, these were settled by tests: `Merge::unchanged` is true of a
key neither the base nor the head has (the table created and analysed, merged off the
head); `Replayed::Drop` of every entry leaves an empty stored log; the entry's place breaks
no check of the replay (the merges off the head with an `Alter` and rows, and a log with
`Stats` after `Table` refused); an analysis in a transaction that builds an index on a
table of its base is no `BuildWithRows` and commits on the head and off it
(`an_analysis_beside_a_build`, added after step 6); and `Shape::scan` with an index read
whole serves the analysis (the model). The rest are steps 2 to 5's.

Tests (`tables/tests/stats.rs`, eleven): the codec, pinned bytes and twelve malformed
records; a record read against the schema (an entry of a missing id skipped, one of
another width and bad bytes `Malformed`); the analysis against a model over the fifteen
indexes in six rounds of random inserts, updates and deletes with NULLs, `nocase`
collisions and large values (asserted to come up), an empty table first, and the record
read back through `Tx::statistics` and a `View`; an index whose collation the handle
lacks; the record after each kind of row write, a column added and dropped, an index
built, one dropped and one of the same columns built (none read for it), the table
analysed again, dropped, and made again under its name; stale handles; the log's
entries and their place (an analysed table dropped has none, two analyses one entry)
and `forget_stats` refused `Uncovered`; off the head beside rows, rows and an analysis in
one commit beside rows (the passes), an alter, a create, a newer analysis (the head's
kept, the entry dropped) and a drop (nothing refused, nothing kept); a table created and
analysed in one transaction merged off the head; and a hand-written log with `Stats`
after `Table` a violation with no detail. Each row of section 5's table runs on a
cluster of its own; "two clusters" in section 5 is read so. The model of fifteen
indexes' `pick`, `columns` and `indexes` moved from `tests/indexes.rs` to
`tests/support.rs` (`pick`, `fifteen_columns`, `fifteen_indexes`), which both topics now
use. `faults`: a row client analyses a random table one time in three, drawn by a
generator of its own so that the rows, faults and orders are drawn as before; an accepted
commit's analysis is the head's statistics from then on unless an analysis of the table
was accepted after its base; after every commit the head's statistics are checked (rows,
the three fixed indexes, the extra one as found or none). The two seeds accepted 34
analyses, 21 of them merged off the head and 3 left for the head's newer one (asserted
above 3 and above 0).

Edited expectations: `tests/merge.rs`' list of log entries gained `Stats`, and its
entry that does not decode moved from kind 7, now `Stats`, to kind 8. Nothing of `sql`
changed. The checks passed.

**Step 2: `ANALYZE` and `system.statistics`** (29 November 2026). `sqlparse`:
`Statement::Analyze(Option<QualifiedName>)`; `parse_statement`'s arm for a bare `analyze`
is one call, `parse_analyze(explain)`, which takes the word, refuses it after `EXPLAIN` or
`EXPLAIN ESTIMATE` (``EXPLAIN ANALYZE` is not supported``, at the word, whatever follows),
and then takes nothing or a qualified name; `parse_statement` wants the end of input after
it as after any statement. `Statement` stays 384 bytes (`explain_before_each_statement`).
Tests (`sqlparse/tests/parse.rs`): `analyze_with_a_name_or_none`,
`analyze_is_a_name_elsewhere`, `analyze_errors` (twelve, the four `EXPLAIN` ones among
them).

The layer: `Node::Analyze { tables }`, planned by `schema::analyze` (the table by the rule
of names, `NoTable`; with no name every table in the order of their names; a qualified
name found as a read finds a system table, `names::system_table`, so that `system.nosuch`
is `NoTable` and `other.t` `NoSchema`, then `Invalid`, `ANALYZE of a system table`, its
span the qualified name), run by `exec::run`'s arm (`Tx::analyze` for each, no rows), and
written by `explain.rs` as `analyze` with a line `table: <name>` under it for each table
(seen only in a plan's text: `EXPLAIN ANALYZE` does not parse). `system.statistics`:
`SystemTable::Statistics`, in `ALL` between `indexes` and `tables`, read through
`names::schemas`, which now takes the system table and reads each table's statistics where
`reads_statistics` (the three callers pass the table in place of `reads_schemas()`);
`Schemas::statistics`. Rows: for each table analysed its own row, then each index the
statistics have in the order defined, a row for its first column, its first two and so on.
`src/bin/sql.rs`' `HELP` names `ANALYZE [table]` and `system.statistics`.

**A departure:** section 7's columns were to be checked against the four tables', and each
of the four begins with `schema`; `system.statistics` does too, so it has six columns,
`schema` (always the empty string), `table_name`, `index_name`, `column_count`, `row_count`
and `value_count`. None is a reserved word. `index_name`, `column_count` and `value_count`
are nullable, as section 7 has them; `row_count` is not.

Tests: `tests/statistics.rs` (new, five: of one table, every table and none, rows written
after it leaving it, read by a query; the refusals and a parameter, `EXPLAIN ANALYZE` a
parse error, nothing analysed by them; rolled back; an index dropped and one built, the
table dropped and made again; the plan's text); `tests/system.rs`, the fifth table among
the names, its columns and no rows on a database with no tables, in `count(*)` and among
the tables whose columns are their results. Script files, in the folders there are:
`schema/analyze.sqltest` (new, six tests), two tests added to `grammar/statements`, one to
`refused/statements` and one to `system/tables`.

Edited expectations, each for the fifth system table and nothing else: `tests/system.rs`'
lists of the system tables and their columns; eleven script files that list
`system.tables` or `system.columns` or count them (`joins/system`, `refused/statements`,
`schema/create-table`, `schema/drop-table`, `schema/names`, `select/aggregates`,
`select/functions`, `select/system`, `subqueries/system`, `system/schemas`,
`system/tables`), blessed and then the bless's rewrite of their `@columns` lines put back,
so that only rows and counts moved; and the suite's own tests that hold such a listing in
a script (`sqltest/tests/isolation.rs`, `must_fail.rs`, `must_pass.rs`, `bless.rs`: a row
`'system', 'statistics'`, a count one more, and in `must_fail` the line and row a failure
is found at, three lines and a row later). No plan moved. The checks passed; `depth` passes
10 runs of 10 on 448 KiB, every shape but the known one.

**Step 3: the planner reads statistics** (29 November 2026). Read against the two plans as
built (their Implementation notes and `numbers.rs`, `choose.rs`, `conditions.rs`,
`index.rs` whole where this step touches them); section 8's names held but for where a
candidate's rows are worked out, which the counts plan put in three places
(`numbers::pick`, `conditions::estimate_of` and `Problem::step`), each given the rows a
value below.

- **The choices** (section 12): `Choices::statistics: Option<Analysed>`, `Analysed::Read`,
  `Ignored` or `Given(Vec<Option<Statistics>>)` (each source of the statement's query in
  the order written); `Choices::analysed()` the one place it is decided, as `counted()`
  is: `Ignored` in the reference and under an order, reads or lengths a test gives, unless
  it gives them; `for_subqueries` settles it (`Given` becomes `Ignored`: given statistics
  are the statement's query's own, as given lengths are); `Cx::analysed` gives none of a
  test's inside a subquery in `FROM`. `Statistics::given`, `cfg(test)` and
  `pub(crate)`, is how a test makes some: no public call was added.
- **The gather** (`numbers::gather`, which now takes the `Cx`; `gather_with` beneath it, and
  `gather_tx`, `cfg(test)`, for the two tests that called it with a transaction, whose
  import was renamed): each table's statistics where `Read` (`note::statistic()` a read),
  then the lengths, a test's where it gives them, a table with no index the rows its
  statistics hold (section 8's fourth row). `Numbers` gained `statistics`. The five places
  that gathered keep their conditions: a block not estimated, a join that needs no length
  and `by_cost`'s early return to the rule read nothing, as before.
- **`Guess`** holds the statistics: `values` (section 8's first row: a column an index
  starts with, its table analysed, has its live length over that index's rows a value,
  `R / V(i, 1)`, the first such index in the schema's order whose statistics have it; the
  unique rule first; else the tenth), `analysed`, `rows_a_value` and `analysed_rows`
  (`ranges` times `R / V(i, k)` times what the read's other answered conjuncts weigh, a
  bound on the next column; no more than the live length; `None` where the analysis found
  no row, so an empty analysed table takes the guesses).
- **`index::Pointed`** (the index, its first columns with points and the conjuncts that
  give them), on `Candidate`, `Reach`, `OwnRead` and `Looked`: none for row points (a
  joint) or a set, which the shares weigh: a set's share already reads `values`, section
  8's first row, and a second path would count it twice. Section 8's second row in `numbers::pick` (the cost of a candidate not
  counted), `conditions::estimate_of` (an index read or a made read not counted) and
  `Problem::step` (a table's own read, through `analysed_own`, and a made read, through
  `ranges_cost`); a unique whole key keeps its one row a range, and a count stands. **A
  choice the plan left open:** the rows from statistics stand for the conjuncts the read
  answers as a count does, the rest weighed past them (`kept` in `estimate_of`, the rows
  passed on and held in `step`), so that `kept` and the rows gathered agree once two
  columns have points. The third row in `ranges_cost`: a lookup whose values are outer
  columns takes the lesser of its weights and the statistics' rows, and where the
  statistics are the lesser the rows it passes on are cut to them too.
- **The pick by cost** (assumption 8): `numbers::pick` and `conditions::by_cost` weigh by
  cost where the table is counted or analysed. `by_cost`'s early return under
  `Counts::Never` is left as it was, since only a test gives `Never` with statistics read.
- **`Word::Statistics`**, written `statistics`, and `note::analysed()` wherever a read's
  rows are taken from statistics (counted again for each order the join's search weighs:
  the oracles ask only whether one was met).

Unanalysed plans are the same to the bit: each new branch falls through to the expression
there was. The whole suite passed after the wiring and again after the four rows with no
expectation edited, `sqltests/explain/` untouched, before any test of statistics was
written.

Tests: `tests/statistics.rs` gains nine: an analysis giving the statistics the tests give;
the second row (one point, two, a bound, two ranges and a filter, beside the guesses);
the first and fourth (a grouping's 4 groups where the guess is 20; a table with no index
30 rows where it is 1,000); a grown table (16 groups and 12.5 rows a value, from 50 rows
analysed); a count standing beside statistics that disagree; the pick of an analysed short
table by cost (`p_d` where the rule takes `p_c`); the third row (two points of outer
columns, 1 row where the weights say 2.5 and, not analysed, a quarter; one point where the
weights' 80 are less than the 100 rows a value); what a plan reads by `note` (a join reads
two statistics and two lengths, the reference and an order given none, one table of one
candidate neither, of two candidates one each); and `ANALYZE` read when the plan is made.
`join_order::statistics_move_the_openings_join`: the opening's example, `orders` looked up
not analysed and held analysed. Every number by hand from the rules and the constants.
The seven oracles (`oracle`, `join_oracle`, `group_oracle`, `union_oracle`,
`from_oracle`, `write_oracle`, `sub_oracle`) plan a share of their statements again in a
transaction where `ANALYZE` ran (`support::analysed`; dropped, never committed), drawn by a
generator of their own (`support::ANALYSED_SEED`), against the check each already makes,
and assert they met reads from statistics: 312 and 156, 119 and 74, 280 and 25, 103 and
56, 151 and 11, 170 and 56, 85 and 49 (statements and those that met one). `oracle`,
`join_oracle`, `group_oracle` and `from_oracle` now commit their tables before their loops,
so that the transaction they analyse sees them. `sqltests/explain/estimates.sqltest`
gains `before-and-after-analyze`, blessed and then written `@rows ordered` line by line.

Edited expectations: none. The checks passed; `depth` passed 10 runs of 10 on 448 KiB after
the wiring and again after the step.

**Step 4: the measurement** (29 November 2026). Section 9 named a part of the load tool's
`sql-costs`, but the counts plan built its part two as an ignored test that prints, since a
choice is forced through `Choices`, which only the crate's tests give; this part is the
same, `tests/costs.rs`' `sql_costs_part_three` (a departure): `SQL_COSTS_DIR=<dir> cargo
test --release -p db --lib sql_costs_part_three -- --ignored --nocapture`, at 100,000 and
1,000,000 rows (`SQL_COSTS_ROWS`), on a `Magoi::local` system of the single shape. Its
tables: part two's `c` (five indexes); `orders` (`status` of 5 values, `user_id` of 3
orders a user, `skew` 0 in half its rows and of 1,000 values in the rest, an index on
each); `rates` and `kinds` (5 and 10 rows, `k` their key, `v` the same with an index);
`users` (a third as long, `g` of 100 values); and `orders_t` and `users_t`, a tenth as
long, whose analysis, its index names put to the long tables', stands for the long tables
analysed at a tenth of their rows (`grown`: `Analysed::Given`). Each join was run as
chosen with statistics read (`analysed`), with none (`not analysed`), with the tenth's
(`grown`), and in each order with its reads chosen and with lookups, statistics read; three
rounds each, timed from the plan to its last row in a transaction of its own, the least
and greatest given in rows walked of that size's row walked and over the fastest way's
least. Run twice on the laptop server (`~/db_work/db-statistics`, results in
`~/db_work/results/sql_costs_three_run1.txt` and `run2.txt`); the second resets the
process's high-water mark before each `ANALYZE` (`/proc/self/clear_refs`).

`ANALYZE c`, five INTEGER indexes: 113 to 160 ms at 100,000 rows (2.4 to 3.4 rows walked
a row) and 2.0 to 2.1 s at 1,000,000 (3.0 to 3.3), its commit 5 ms; `orders`, four
indexes, 150 ms and 1.6 s. The values it holds, by their sizes, 18 and 183 MiB (192
bytes a row for five INTEGERs: a `Value` is 32 bytes); the process's resident memory and
its peak, reset before it, did not grow with it (the heap the load had freed taking them,
it is likely: not measured), so that number is by the sizes alone.

The joins, as the fastest way's multiple, run one (run two within 0.02 of it at 100,000
rows, and at 1,000,000 1.03 / 2.67 / 1.03 for 7a and 1.59 / 1.00 / 1.59 for 7b):

| Join | 100,000: analysed / not / grown | 1,000,000: analysed / not / grown | The fastest |
| --- | --- | --- | --- |
| 7a, `rates` and `orders` by a status of 5 values | 1.22 / 2.09 / 1.22 | 1.02 / 2.56 / 1.00 | `orders` first, `rates` held |
| 7b, the same, one rate (`r.v = 2`) | 1.01 / 1.01 / 1.00 | 1.57 / 1.00 / 1.56 | `rates` first, `orders` looked up |
| 7c, `users` of one `g` and their orders, 3 a user | 1.01 / 1.00 / 1.00 | 1.04 / 1.01 / 1.00 | the same plan each way |
| 7d, a range of `users` and their orders | 1.01 / 1.00 / 1.01 | 1.00 / 1.01 / 1.01 | the same plan each way |
| 7e, `kinds` and `orders` by `skew`, half its rows 0 | 1.01 / 1.00 / 1.00 | 1.01 / 1.01 / 1.01 | the same plan each way |
| 7f, the same, the common value | 1.01 / 1.00 / 1.00 | 1.07 / 1.05 / 1.00 | the same plan each way |
| 7g, the same, a rare value | 1.12 / 1.02 / 1.04 | 1.13 / 1.00 / 1.02 | the same plan each way |

Where the chosen plan was not the fastest, analysed:

- **7a at 100,000 rows** (1.22 in both runs): `rates` first and `orders` held, where `orders`
  first holding `rates`' 5 rows is the fastest. The estimate costs both 250,000 (each
  reads `orders` once and tries 100,000 pairs of 5 rows, `TRY` a try), a tie the order
  written breaks; holding 100,000 rows costs more than holding 5, it is likely, which `TRY`
  does not see (not measured apart).
  Not analysed it looked `orders` up, 2.09. At 1,000,000 rows holding `orders` passes the
  budget, and analysed it chose the fastest order (1.02, where not analysed 2.56).
- **7b at 1,000,000 rows** (1.57 and 1.59, grown 1.56 and 1.59): `orders` read again for its one rate, a
  scan, where the lookup the guesses chose is the fastest. The statistics give `orders` its
  200,000 rows a status; the lookup costs 1,000,100 in the estimate (a search and its
  200,000 rows by id, no more than the table's length) and the read again 1,000,000 (the
  table's read for its one outer row): the estimate of a table read again counts no try of
  its rows against the outer row, which a held one pays `TRY` for, and the executor reads
  the lookup's 200,000 ids at about a walk's cost. At 100,000 rows the read again is under
  the budget, held, and the lookup won the estimate (1.01).
- **7g** (1.12 to 1.13 in each run, the same plan as the fastest, some 40 rows walked on a
  statement of 350): not explained. It is not the read of the statistics, since the two
  ways of the order given read them too and run at 1.00 to 1.04.

Everything else was chosen the same with statistics as without, within 1.08 of the
fastest in run one (run two: 7c 1.10, and 7g, of 350 rows walked, 1.34, its noise). No statement turned on `ROWS_A_VALUE` or a share with statistics read. As built
(the rows a value kept), the grown runs chose the fresh analysis's plan in all 14 cases;
their numbers differ (7a's rows kept 2,000 where analysed 20,000, the status taken to have
50 values) but no plan. Keeping the number of values instead was not run: it would give the
fresh analysis's numbers for the statuses and the skewed column (7a, 7b, 7e to 7g) and
differ from it on the key of `users` (7c, 7d), whose values grow with the table; to run it
needs no code, a `Given` of the live rows and the tenth's numbers of values.
`EXPLAIN ESTIMATE`'s word for a lookup bounded by statistics can turn on noise: 7c says
`guessed` at 100,000 rows and `statistics` at 1,000,000 for one shape, `ranges_cost`
comparing two numbers equal by their arithmetic (`rows < given`); left so.

**The gate** (put to you on 29 November 2026, each with its other choice, and decided the
same day): **7b kept as built**, the estimate of a table read again counting no `TRY` for
its rows tried against the outer row listed in `docs/remaining_work.md` for a later plan,
since a fix moves plans of statements not analysed (the other choice was to fix it here);
**`ROWS_A_VALUE` and the shares kept** (the other was to measure more first); **the rows a
value kept as a table grows** (assumption 3, as built; the other was the number of values);
and the two departures kept: `system.statistics`' `schema` column, and the measurement a
test run by hand rather than a part of the load tool (the other was to drop the column).
No constant moved, so no expectation was edited.

**Step 5: the stack and the deliberate breaks** (29 November 2026). `depth` gains
`analysed_all`, after `counted_all`, a function of its own: `ANALYZE` of every table, then
the counts plan's shapes planned as chosen, each asserted to read rows from statistics
(`note::analysed_reads`), written, run, and planned under `EXPLAIN ESTIMATE`. It passes on
the 1 MiB it runs on, and every shape but the known one passes 10 runs of 10 on 448 KiB,
measured after step 2 (the baseline, with `ANALYZE`'s arm in the dispatch), after step 3's
wiring, after step 3, and with this phase after the breaks below. The parser's own stack test
(`deepest_inputs_fit_on_a_1_mib_stack`, its thread set to 448 KiB in a copy and put back)
passes 10 runs of 10 too: `parse_statement` gained a guarded arm, and `.claude/rules/sqlparse.md`
puts its margin at about 7 KB.

Every break of section 12, each made in a copy of its file, the tests named run, the file
put back from the copy, compared with it byte for byte (each the same) and touched:

| Break | Failed |
| --- | --- |
| `analyze` counting NULLs as values that differ (`Ix::equal_in`) | `stats`: the model |
| `analyze` comparing TEXT in `binary` under `nocase` | `stats`: the model, the collation the handle lacks |
| `analyze` counting the first column's values for every `k` | `stats`: the same two |
| The `Stats` entry not covering its key | `stats`: nine, `Uncovered` at each commit of an analysis |
| The `Stats` entry written after a `Table` entry | `stats`: the log's place, and the two merges off the head with rows (the replay refuses it) |
| The replay taking the proposal's record over a head's newer one | `stats`: the newer analysis |
| The replay refusing where the head dropped the table | `stats`: the drop |
| The replay checking the head, not the merged tree, for the table | `stats`: the table created and analysed |
| An insert writing the statistics record | `stats`: five, the record after rows among them; `faults`, whose analysed tables' inserts were then `Uncovered` |
| An entry of a dropped index read for another (entries matched by position) | `stats`: the record after a drop of an index, and off the head beside an alter |
| The number of values kept, not the rows a value, on a grown table (`Guess::values`) | `statistics`: the grown table |
| A statistic taken where a count was made | `statistics`: the count standing |
| A lookup's rows from the first column's values where its walk has two points | `statistics`: the lookup |
| The rows a value taken for a lookup whose point is an outer column, in place of the lesser | `statistics`: the lookup; not `join_order`, whose opening case has the weights and the rows a value equal (10,000 each), so `statistics` alone holds it |
| `ANALYZE` of a system table run | `statistics`: the refusals |
| `EXPLAIN ANALYZE t` parsed as the explanation of `ANALYZE t` | `sqlparse`'s `analyze_errors` |

The section's table named `merge` beside `stats` for the insert's break: the merge's own
tests analyse nothing, so the commit's coverage check is met in `stats` and `faults`. No
other test failed under any break.

**Step 6: the guide, the rules files and the tidy-up** (29 November 2026).
`docs/client/sql.md`: the opening (`ANALYZE`, the pick by statistics); the run's note
(what was run as a snippet and what the tests hold); section 3 (`create_plan` reads each
table's statistics beside its length; `Invalid` for `ANALYZE` of a system table); section
4, "`ANALYZE`" (new, with its snippet), the joins' order (what statistics replace, the rows
a value kept as a table grows, no histogram), "Reading through an index" (by cost on a
table analysed), "`EXPLAIN`" (`EXPLAIN ANALYZE` refused) and `EXPLAIN ESTIMATE`'s word
`statistics`; section 7, `system.statistics`; section 9, statistics off the joins' list and
section 15's list on. `docs/client/tables.md`: `analyze` and `statistics` among the calls,
`Statistics`, a paragraph in section 5, the three rows of statistics in section 8's
two-client table and the merge's rule, and the analysis's cost in section 9 (step 4's
numbers). `docs/client/introduction.md`, section 4 (`ANALYZE`) and the list of what is not
there; section 7, what the merge refuses: nothing new. `docs/sqlparse.md`: the grammar,
`ANALYZE`, the contextual word, and the departure from SQLite. The guide's new snippet and
the claims of section 7 and of `ANALYZE` were run as written on a local system, in a
throwaway example deleted after, as `.claude/rules/client-guide.md` says; the numbers of
section 4 are the tests'. The rules files: `tables.md` (`stats.rs`, the key, the entry, the
replay, the tests), `sql.md` (this plan among its plans, the lines of `system.rs`,
`plan.rs`, `plan/schema.rs`, `plan/numbers.rs`, `plan/choose.rs`, `plan/estimate.rs`,
`plan/index.rs`, `exec.rs`, the tests, the stack, "Adding a system table"), `sqlparse.md`
and `client-guide.md` (the rows of its table for `sql` and `tables`); `load-tool.md`
unchanged, since the measurement is a test (step 4). `CLAUDE.md`: the plan out of "Plans not
built yet", none left, and the Architecture list's line for the SQL layer.
`docs/remaining_work.md`: its opening and section 1, section 3's gate, section 5's
"Statistics for the planner" built, section 6's results on the laptop server, section 8's
stage 5 and "Estimates from the tables' lengths alone", and the read-again item the gate
left there.

**After step 6** (29 November 2026). A review of the built steps found section 8's second
row by hand for a constant and a lookup but not for a made read, whose code the oracles
reach and check by rows alone; `tests/statistics.rs` gains `a_made_read_takes_the_rows_a_value`
(an uncorrelated subquery's point, 50 rows by the statistics where the guess is 10, and a
unique whole key still `unique`, each cost holding the subquery's one run) and
`a_made_read_held_keeps_the_rows_it_gathers` (the same read as a join's held table: 50 rows
held, 2.5 given each outer row, its cost 375, where not analysed 10, a half and 315), every
number by hand; `tables/tests/stats.rs` gains `an_analysis_beside_a_build`. Section 12 put
the word `statistics` in `tests/explain.rs`; `tests/statistics.rs` and
`sqltests/explain/estimates.sqltest` hold it instead, every line whole. The `sql` binary
prints `ok` for `ANALYZE` and the parse error for `EXPLAIN ANALYZE`, run once on a scratch
directory. The checks passed again, and `depth` 10 runs of 10 on 448 KiB.

Left as known: 7b, kept at the gate and listed in `docs/remaining_work.md`; 7g's 40 rows
walked, unexplained; the analysis's memory, given by its values' sizes alone; `by_cost`
under a `Counts::Never` a test gives keeping the rule's index, analysed or not; and the
lookup's break caught by `statistics` alone.

**The second review** (29 November 2026), of the whole change by another agent. Fixed:
a bound on a column with points, which cuts the points met (`met_points`), was left out of
`Pointed::answered` (`index::pointed_of` kept only the conjuncts that give points), so the
estimate weighed it again on the rows a value: `c IN (1, 2, 3) AND c > 1` on 200 rows of
four values of `c` was 25 rows by the statistics where `c IN (2, 3)`, the same two ranges,
was 100, and 100 rows read. The pick, `estimate_of` and a join's own read took it;
`ranges_cost` did not, since `shape` takes one template a column. `pointed_of` now keeps
every conjunct the walk answers on a column with points, and a bound on the next column is
weighed after, as section 8 says; `a_read_of_constants_takes_the_rows_a_value` gains both
(100 rows, and 25 with `d > 5`). Unanalysed, the guess still weighs such a bound twice, as it
did before this plan. `ANALYZE` with no name skipped a name the catalog lists and does not
find, and read the catalog outside `names.rs`: `names::every_table` reads it, that name
`Malformed` as `names::schemas` has it. `from_oracle` dropped a failed analysed run
uncounted: it counts them (`analysed_failed`, none at the seed) and asserts over the runs
that gave rows. `docs/sqltest.md`'s `system/` row said four system tables;
`tests/statistics.rs` had a second `use` block and a header that named sections 6 and 7
alone.

Left for the user, unchanged: a table analysed with no numbers (analysed while empty, or
every index built after) is picked by cost on the guesses, assumption 8 taking any record;
the statistics bound a lookup's rows given each outer row but not a held read's, so a
join's rows depend on the read chosen; and the oracles' "met statistics" counts a read the
estimate weighed, the search's included, not a plan the statistics changed.
