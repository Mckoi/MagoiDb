# A count of a range, and the index by cost: design plan

This is the second of three plans for stage 5 of the order in `docs/remaining_work.md`,
section 8 ("Numbers for the planner"). It rests on the first, `docs/sql-estimate-plan.md`
("the estimate plan" below): its gather and `Numbers`, its one function for what a read
costs, the estimates kept in a plan, and `EXPLAIN ESTIMATE`. The third is
`docs/sql-statistics-plan.md`.

Today the planner knows one number of a table, its length, and picks an index by a rule
that reads no number at all: of two indexes that each answer a condition it takes the
first, and it keeps the `WHERE`'s index whatever the `ORDER BY` could save. Here the
planner **asks an index how many rows a range of constants holds**, and with that count
**picks an index by cost**, weighs the `WHERE`'s index against one that holds the order,
and gives a join's estimate a true number where it had a share. The constants the costs
rest on are **measured on the laptop server**.

```text
SELECT * FROM users WHERE age = 30 AND city = 'x'
  users: 100,000 rows; 2,000 with age 30; 40 with city 'x'; an index on each column

today, as run                              with this plan, under EXPLAIN ESTIMATE
search users                               search users
  index users_age: age = 30                  index users_city: city = 'x'
  filter: city COLLATE binary = 'x'          filter: age = 30
                                             estimate: 40 rows read (counted), 1 kept, cost 740

  today's lines are `EXPLAIN`'s on a scratch database of four users (section 17), the
  same lines with the two conditions written the other way round; the lengths, the lines
  beside them and every number are by hand, from the rules of this plan, `SEARCH` at 100
  and `BY_ID` at 16
```

**Status:** written on 28 November 2026, and **built**, every step. Its steps 1 and 2
were built first of the whole stage (28 November 2026), before the estimate plan, and
their gate decided by you the same day (`WALK_FACTOR` 64, the rest as built); steps 3 to
8 after the estimate plan, on 29 November 2026 (your decision: section 14; the
Implementation notes, below). Step 6's gate you decided the same day: everything kept as
built (the Implementation notes, step 6). It was first written as one plan for the whole stage. You were asked that day about
the five assumptions that set its reach and **decided three plans**, built in the order
the estimate, this one, the statistics; of this plan's, you confirmed assumption 1 (a
count made each time a plan is made, bounded) as written, and then 2 and 3 (a short
table planned as today, and cost picking only where a table is counted) and 5 (the
ordered read weighed here). The other [assumptions](#assumptions), 4 and 6 to 11, each
with its other choice, you approved together as written the same day. No assumption is
open. Written against `240f101`, before the estimate plan is built: where this plan
names that plan's code, it names it as that plan describes it. Section 17 says what I
read, what I ran and what I did not check.

In short:

1. **A count of a range** (section 3): `tables::Tx::index_count`, the two searches
   `index_range` already makes, and no slot read. No stored format changes for it.
2. **A range is counted only where it can pay** (section 4): ranges of constants, on a
   table of at least `COUNTED_ROWS` rows, at most `COUNTED_RANGES` of them, and never a
   unique index with a point on every column. So a short table is planned as today, and
   every plan the suite pins stands.
3. **The gather counts** (section 5): the estimate plan's `Numbers` gains each table's
   candidates and their counts, and the estimate still reads nothing.
4. **One pick, carried through** (section 6): an index's walk over a table's own
   conjuncts is a *candidate*; the candidates are costed once, the cheapest is the pick,
   and the estimate and the plan both use that one. On a table that is not counted the
   rule of today picks.
5. **The `WHERE`'s index is weighed against one that holds the `ORDER BY`** (section 7),
   on one table with keys and a `LIMIT`.
6. **A join's estimate takes a count** in place of the shares of the conjuncts a read
   answers (section 8), with one change to the conditions plan's two rules: where both
   ends of an equality are held to a counted point, the equality weighs 1.
7. **The plan sets no constant** (section 9). A scenario of the load tool measures them
   on the laptop server, and you set them at two gates.

Eight build steps: the count; the measurement and its gate; counts in a join; the index
of one table by cost; the order's index; the choices measured, with the last gate; the
stack and the deliberate breaks; the guide and the tidy-up. Every step that touches the
planner stops and reports if a stack measurement that passes today fails.

Ten things are easy to miss:

- **A count is a search made twice.** The planner finds a range's two ends to count it,
  and the executor finds them again to read it. A search was measured at about 110 rows
  walked. `COUNTED_ROWS` keeps that from being most of a statement's work.
- **A count reads rows.** `tables` compares a slot with a key by its prefix, and where
  prefixes tie (TEXT past 8 bytes, a key of several columns, a NULL) it reads the slot's
  row. So `create_plan` and `EXPLAIN`, which read no row today, can.
- **The suite's tables are short.** Under the rule of section 4 nothing in them is
  counted, which keeps their plans and hides every new path. The tests switch counting on
  whatever the length (`Counts::Always`), and `depth` does too.
- **The pick is made twice today.** `choose::Problem::step` ranks the indexes to cost a
  table, and `join::steps` ranks them again to plan it. They agree because both use
  `Rank`. A pick by cost has to be made once and handed to both.
- **A table's own conjuncts do not depend on the order of the loops**, so its read can be
  picked and counted once, before any order is weighed. A lookup's do, and it has no
  constants to count.
- **Counts exist only for values known when the plan is made.** A lookup, a read made
  when it opens and a set keep the guess, and get statistics from the plan after this.
- **A counted point and its equality.** Under `a.x = b.x AND a.x = 5` stage 1 infers `b.x
  = 5`, and its rule weighs the second of the two met in the loops 1 and the equality by
  its share. With both counted, the equality is what is implied, and it must weigh 1, or
  the rows are divided twice. Which table is second depends on the order weighed.
- **A statement of one table with one candidate still reads nothing** when it is
  planned. `tests/join_order.rs` asserts it.
- **`WALK_FACTOR` is two things**: where the executor crosses from reading by id to a
  walk, and what the estimate takes a row read by id to cost. One measurement gives both;
  they need not stay one constant.
- **`SEARCH` is read when a statement runs too**: the rule of an `IN`'s set
  (`index::ranges_for`). Changing it at a gate changes what a made read reads.

## 1. Terms

- **The estimate plan**: `docs/sql-estimate-plan.md`. **An estimate**, **estimated**,
  **the numbers**, **the gather**, **the constants**: as there. **A conjunct**, **a
  family**, **a class**, **a copy**, **inferred**: as in `docs/sql-conditions-plan.md`.
  **A run**, **a group**, **held**, **looked up**, **a share**, **a weight**, **rows
  walked**: as in `docs/sql-joins-plan.md`. **A walk**, **points**, **a range**, **the
  rule** (of picking), **answered**: as in `docs/index-picking-plan.md`. **A made read**,
  **a set**: as in `docs/sql-subqueries-plan.md`. **The reference**: as in
  `docs/sql-proofs-plan.md`.
- **A table's own conjuncts**: those placed at the table, reading it alone and waiting
  for nothing (`choose::Problem::step`'s `own`).
- **A count**: how many rows an index holds between two bounds, asked of `tables` when the
  plan is made.
- **Counted**, of a table: its ranges of constants may be counted (section 4). Of a read:
  the rows its ranges hold are known from counts.
- **A candidate**: one index of a table with its walk over the table's own conjuncts: its
  ranges, the conjuncts it answers, its rank by the rule.
- **The pick**: the candidate the table is read through, or a scan.
- **The sorted read**, **the ordered read**: section 7's.

## 2. What changes, and what does not

Changes:

- `src/model/tables/`: `Tx::index_count` and `View::index_count` (`handle.rs`),
  `Ix::count` (`index.rs`).
- `src/sql/plan/numbers.rs`: the gather reads counts, and `Numbers` holds each table's
  candidates, their counts and the pick.
- `src/sql/plan/index.rs`: `candidates`, and `pick_at` given the candidate to take.
- `src/sql/plan/choose.rs`: `Problem` given each table's pick and count; the weight of a
  counted point's equality; `COUNTED_ROWS` and `COUNTED_RANGES`.
- `src/sql/plan/join.rs`: `steps` takes the picks. `src/sql/plan/block.rs`: `one` picks
  through the candidates. `src/sql/plan/order.rs`: `access` weighs the ordered read
  (section 7). `src/sql/plan/conditions.rs` and `plan/write.rs`: `picked` is handed the
  pick.
- `src/sql/plan.rs`: `Choices` gains the counts and the pick (section 12).
- `src/sql/explain.rs`: the word `counted` on an `estimate:` line. `src/sql/exec.rs`:
  `note`'s count of counts; `WALK_FACTOR` if the gate moves it.
- `src/bin/load/`: the scenario `sql-costs` (section 9).
- The guide, the rules files, `docs/remaining_work.md` (section 13).

Does not change:

- What a statement that runs today gives, as a set of rows, and with an `ORDER BY` in its
  order (section 10). Every rule here chooses between reads the executor already makes.
- The executor's reads, the evaluator, the binder, the pass and its rules, `Node`, the
  estimate plan's `Estimate`, every error and its span.
- The reference: nothing is counted where `Choices::scanned()` is set.
- A plan made under an order, reads or lengths given by a test: nothing is counted unless
  the test says so.
- The plan of a statement over tables shorter than `COUNTED_ROWS`.
- A made read's and a lookup's index, picked by the rule as today.
- The text of an `EXPLAIN`, but where a pick moves.
- The stored formats, the write path and the merge of `tables`; `collections`, `magoi`,
  `sqlparse`.

## 3. A count of a range

```rust
impl<C: Connector> Tx<C> {
    /// How many rows of the index named `index` lie between two bounds, as
    /// `index_range` reads them: the count of the ids it would give.
    pub fn index_count(
        &self,
        table: &Table,
        index: &str,
        from: Bound<&[Value]>,
        to: Bound<&[Value]>,
    ) -> Result<u64, magoi::Error>;
}
```

and the same on `View`.

- **It is `range_as` without its read.** `Ix::range_as` finds a start and an end position
  by one search each (none for an `Unbounded` end) and then reads the slots between them.
  `Ix::count` shares the two searches (a function both call, giving the two positions) and
  answers `end.max(start) - start`. Its refusals are `index_range`'s.
- **What it reads**: the turns of two binary searches of the index's record, and for each
  slot compared, the slot's row where the prefix does not decide (`Ix::compare`): never
  for an index of one INTEGER, REAL or BOOLEAN column with a prefix and a key that is not
  NULL; otherwise the rows the last turns compare. With the cache of probed rows on, the
  executor's search of the same key then finds them there. The cache is off by default.
- **No stored format, no log entry, no merge**: it is a read.
- **Tests** (`tables/tests/indexes.rs`): against `index_range(..).count()` for random
  bounds over the model of fifteen indexes, on a `Tx` and a `View`, cache off and on;
  bounds that cross, empty keys, NULLs, an unknown index.

## 4. Which ranges are counted

A count buys a better choice and costs a search. The rule keeps the cost a small share of
what the statement would read anyway.

1. **Only constants.** A candidate's ranges are made of constants when the plan is made
   (`index::ranges`). A lookup's, a made read's and a set's are not, and are never
   counted.
2. **Only a long table.** A table is counted where its length is at least `COUNTED_ROWS`.
   Built at 1,000; set at the first gate.
3. **Only a few ranges.** A candidate of more than `COUNTED_RANGES` ranges is not counted;
   its rows are estimated as today. Built at 8; set at the first gate.
4. **Never a unique index with a point on every column**: a range holds one row at most,
   as the estimate has it today.
5. **Never in the reference**, nor under an order, reads or lengths given by a test.
6. **Each range once.** A candidate's count is the sum of its ranges' counts; the ranges
   of one walk never overlap.

So a statement's planning makes at most `COUNTED_RANGES` searches for each index of each
table it names, and none on a table under `COUNTED_ROWS` rows.

- **The transaction's own rows count**, as its lengths do: the plan is made in the
  transaction it runs in.
- **For the tests**, `Counts::Always` drops rule 2 and `Counts::Never` counts nothing
  (section 12).

## 5. The gather counts

The estimate plan's gather reads a block's lengths into a `Numbers`. Here it also, for
each table of the block that has a choice to make:

- makes the table's candidates over its own conjuncts (section 6);
- where the table is counted, asks `index_count` for each range of each candidate that
  rule 3 and rule 4 let it, and keeps the sum;
- picks (section 6), and keeps the pick, its rows and where they came from.

| The block | Lengths | Counts |
| --- | --- | --- |
| A join | Read, as today | Its tables' own reads, where counted |
| One table, one candidate or none, not estimated | Not read, as today | None |
| One table, two candidates or more; or keys and a `LIMIT` with an index that holds them beside a candidate | Read | Where counted |
| One table, estimated (the estimate plan's section 3) | Read | Where counted |
| Any block of the reference, or under an order, reads or lengths given | As today | None |

- **The estimate reads nothing still**: `Problem`, the cost of a read and the estimate of
  a block take the `Numbers`.
- **What planning promises now.** `create_plan` reads no row through the SQL layer's own
  reads and edits nothing, as today; it reads lengths, as today; and it may now search an
  index, which inside `tables` can read the rows the search compares with (section 3).
  `EXPLAIN` runs nothing still, and reads what `create_plan` reads. The guide's lines on
  both are rewritten (section 13).
- **`note`** gains a count of the ranges counted, as it counts the lengths.
- **The gather is a function of its own, not inlined** (section 11).

## 6. One pick, carried through

**Candidates.** `index::candidates(table, start, collations, conjuncts, written)` gives,
for each index the handle can open whose walk takes something, a `Candidate`: the index,
its walk (so its ranges, its fixed columns and what it answers), and its `Rank`. They come
best first by the rule, the first of equal ranks first, so that the first is today's pick.
`pick_at` becomes: the made pick if there is one (unchanged); else the candidate it is
told to take, or the first.

**What a candidate costs**: the estimate plan's function (its section 4), a search for
each range and `BY_ID` for each row gathered, or the table's length if that is less. The
rows it gathers are, in this order: its ranges' count, where it is counted; one a range,
for a unique index with a point on every column; else the length times the weights of
what it answers, as today.

**The pick** of a table over its own conjuncts:

- **Where the table is not counted**: the first candidate, the rule's. Nothing moves.
- **Else**: the candidate of least cost, where the cost is the read's and, for each
  conjunct the candidate leaves in the filter, what evaluating it costs for the rows
  gathered (the estimate plan's section 7: a correlated subquery's run); of equal costs
  the first by the rule. A scan is not a candidate: the cost of a candidate's rows is
  never more than the table's length, and the executor already walks where the ids are
  many.

**Carried through.** The gather keeps each table's pick in the `Numbers`. Then:

- `block::one` plans through that pick (`conditions::picked` is given it).
- `Problem` is given each table's pick in place of calling `index::look_up` over the own
  conjuncts (`step`'s `read_once` and `held_rows`), so that what it costs is what is
  planned.
- `join::steps` plans a first table and a held table through the same pick.
- `write.rs`'s read of an `UPDATE` and a `DELETE` is one table's, by the same path.
- A read under a grouping or a `SELECT DISTINCT` is picked the same way and read in row
  id order, as today.

A table's own conjuncts are the same at every place in the loops, so one pick serves every
order weighed. The inferred ones that an order makes implied (`join::steps`' `implied`)
are still handed to the pick, as today, and only leave the filter.

**A lookup and a made read** keep the rule (`index::best`): their values are not known,
so nothing is counted (assumption 4).

## 7. The index that holds the order

On one table, with sort keys and a `LIMIT`, today's planner keeps the `WHERE`'s index and
sorts, unless that index holds the keys too; with no `WHERE` index it reads an index that
holds the keys (`order::for_the_order`). Here the two are weighed, where the table is
counted.

- **The sorted read**: the pick of section 6, read whole and sorted. Its cost is the
  pick's.
- **The ordered read**: each index that holds the keys by `order::held`'s four rules, read
  in its order with the block's conjuncts as its filter, or a candidate that holds them
  under its fixed columns (today's `InIndexOrder`). It stops when the window is full. It
  is expected to read `end / share` rows, each by its id, where `end` is the window's
  offset and count and `share` is the rows the block is estimated to keep over the rows
  the read holds; its cost is a search for each range and `BY_ID` for each of those rows.
- **The ordered read is taken** where its cost is less and its expected rows are within
  the executor's budget (`rows / WALK_FACTOR` read by id, past which it gives up and
  sorts: `exec/order.rs`).

This assumes the rows the `WHERE` keeps are spread evenly through the order. Where they
are not (the kept rows all at the far end), the executor's budget bounds the loss: it
gives up after about a scan's worth of work and sorts, as today. Step 6 measures both.

A table that is not counted keeps today's rule. A join's sort keys are stage 7.

## 8. A join's estimate with counts

`Problem::step` changes in three places, and nowhere else.

- **The cost of a table read once** (`read_once`): the pick's cost (section 6), in place
  of `ranges_cost` over a second ranking.
- **The rows a held table holds** (`held_rows`): the pick's rows times the weights of the
  own conjuncts it does not answer, in place of the length times the weights of all.
- **The rows the table gives for one outer row** (`rows`): as today, the length times the
  weights of the conjuncts at its place, but with the weights of the conjuncts a counted
  pick answers replaced, together, by the count over the length.

**The two rules of the conditions plan** (its section 9) weigh a conjunct 1 where another
of its family is counted before it, and one equality of a class by its share. A count is
the truth about the table it was made on, and it meets those rules in one case:

| The answered conjunct | Today's rule weighs it | With a count |
| --- | --- | --- |
| Of no family, or the first of its family in the loops: no other of it is at a table read before | Its share | The count stands for it |
| Points (`c = k`, `c IN (...)`, `c IS NULL`), another of its family at a table read before | 1 | The count stands for it, and the equality of its class that counts at this table (the one that joins it to the tables before) weighs `1 / n` of its `n` points in place of its share: for one point, 1 |
| A bound (`<`, `BETWEEN`, a `LIKE`'s stem), another of its family at a table read before | 1 | 1 still: the count is used for the read's cost and the rows held, and not for the rows passed on |

The rows go by the order of the loops, not by which conjunct was written and which
inferred: `weight`'s rule of a family is the same for both, and so is this one. Under
`a.x = b.x AND a.x = 5`, with `b.x = 5` inferred, the table read second is in the second
row whichever it is: `a` first, the copy at `b` is; `b` first, the written `a.x = 5` at
`a` is.

The second row is the easy one to get wrong. Once both tables hold `x` to 5, every row
the second count holds joins every row of the first that is left: the equality `a.x =
b.x` keeps them all. Taking the count and dividing by the equality's share as well would
divide twice.

A lookup's rows are as today. After a group, never fewer rows than reached it, as today.

## 9. The constants, and the measurement

The plan sets none. Each is built at the value below and set by you at a gate, from a run
on the laptop server (`docs/remaining_work.md`, section 6).

| Constant | Today | Built at | Set at |
| --- | --- | --- | --- |
| `WALK_FACTOR`, the executor's crossing from by id to a walk | 16, not measured there | 16 | Step 2 |
| `BY_ID`, a row read by id in the estimate | `WALK_FACTOR` | `WALK_FACTOR` | Step 2: one number or two |
| `SEARCH` | 100, measured at 110 | 100 | Step 2, measured again with the count beside it |
| `COUNTED_ROWS` | | 1,000 | Step 2, and again at step 6 |
| `COUNTED_RANGES` | | 8 | Step 2 |
| `TRY`, `UNCOUNTED_ROWS`, `ROWS_A_VALUE`, the shares, `ROW_BYTES`, `HOLD_BYTES`, `EXACT_TABLES` | As they are | The same | Not asked here |

**The scenario** `sql-costs` of the load tool (`src/bin/load/sql_costs.rs`, not in
`all`), on a `Magoi::local` system, at each of `--rows` sizes (100,000 and 1,000,000),
one table with an INTEGER key, an INTEGER column of few values, one of many, a TEXT
column, an index on each and one on two columns:

- **Part one, the primitives** (step 2), through the public calls of `tables` alone,
  each timed over `--ops` calls and given as rows walked: a row of a scan (`Tx::rows`); a
  row by its id (`Tx::get`); a search of each index (`index_range` opened and its first
  id read); a count of the same range (`index_count`), with the cache of probed rows off
  and on. And the crossing itself: the ids of 1 row in 4, 8, 16, 32, 64 and 128 of the
  table, spread evenly and bunched, read each by `Tx::get` and by one walk of `Tx::rows`
  from the first to the last, as the executor's two reads do.
- **Part two, the choices** (step 6): statements whose plan this plan chooses, each run
  as chosen and with each other choice forced: two indexes of one table at several
  selectivities, with the count's own cost in the time; the `WHERE`'s index against the
  order's, with the kept rows spread evenly and all at the far end; a join whose first
  table's range is narrow and wide; and the same statements on a table just under and
  just over `COUNTED_ROWS`. And two for the estimate plan's rules, which that plan does
  not measure (its assumption 12): a set at the edge of its rule, sized by its
  subquery's estimate and by ten values; and a correlated subquery in a join's conjunct,
  its table placed early and late in the loops.

Part one needs nothing of `db::sql`. Part two forces a choice, and `Choices` is
`cfg(test)`: either the scenario reaches it through a way in made for the load tool, or
part two is a test that prints, run by hand on the server as the joins plan's step 8
was. Step 6 settles which and says so in its report (assumption 7).

## 10. What a statement gives

- **Its rows are what it gives today**, as a set with each row as often, and with an
  `ORDER BY` whose keys leave no tie, in the same sequence.
- **With no `ORDER BY`**, the sequence, the rows a `LIMIT` alone takes, a group's shown
  row and which error is raised follow the plan, as they do today, and a plan can now
  change with what a count finds, where before it changed only with a table's length.
  `docs/client/sql.md`, section 4, promises none of them.
- **One table's rows come in row id order, or in the index's order where they are few and
  nothing sorts them** (`Ids::Any`), by any index picked, as today. Which index is picked
  can now differ, and with it that sequence.
- **An error of a filter** can be raised by one pick and not another, as today between
  two reads: a conjunct an index answers is not evaluated.
- **Ties of a sort**: an ordered read gives rows equal in the keys in the index's order,
  a sorted read in row id order, as today between the two reads.
- **A statement over tables shorter than `COUNTED_ROWS`** has the plan it has today.

## 11. The stack

The gather is the estimate plan's: a function of its own, not inlined, a loop over the
block's sources. The candidates and the pick are loops over lists of their own. Nothing
recurses over an expression.

One thing is new under the planner's frames: a count calls into `tables` (a search of an
index, a search of the rows record under it, the tree under that) from the read half,
which sits under every level of subqueries. Today the deepest call from there is
`Tx::index_len`. `depth`'s tables are short and would never be counted, so:

- `depth` gains a phase planned with `Counts::Always`: subqueries nested 16 deep, each
  with a conjunct two indexes answer; the same in `FROM`, which do not merge (each a
  `DISTINCT`); a correlated `EXISTS` 16 deep whose innermost table has two candidates; a
  join of 8 tables each with two candidates; `EXPLAIN ESTIMATE` of each.
- Every step that touches the planner measures on 448 KiB, 10 runs of 10, and stops if a
  shape that passes today fails. If the count is what overflows, the counts move out
  from under the recursion: those of every block made in one loop after the statement is
  bound, before any block is read.

`run_all`'s frame is not touched; the new phase is a function of its own.

## 12. Tests

**The choices** (`Choices`, test-only as it is):

- `Counts`: `Chosen` (section 4), `Never`, `Always` (whatever the length).
- `Pick`: `Chosen` (by cost), `Rule` (the first candidate), `Nth(k)` (the `k`th candidate
  of every table, the last where there are fewer), so that every candidate's plan can be
  run.
- Under `Reads::Held` with every table scanned, the reference, neither applies. Under an
  order, reads or lengths given, `Never` and `Rule` unless the test says otherwise.

**The oracles there are.** Each holds its plans against the reference already, at three
factors. Each gains, for a share of its statements: the plan under `Counts::Always`, and
under each `Pick::Nth(k)` up to the most candidates a table has, against the same
reference. `oracle` (the twins `ix` and `sc`, given a second index that answers the same
conjuncts), `order_oracle` (the ordered read forced and not), `join_oracle`,
`sub_oracle`, `group_oracle`, `union_oracle`, `from_oracle`, `write_oracle`. Each asserts
it met a statement with two candidates and a counted read, and `order_oracle` an ordered
read chosen against a sorted one.

**By hand** (`src/sql/tests/numbers.rs`):

- The rule of section 4, each line: what is counted by `note`'s count, on a table one row
  short of `COUNTED_ROWS` and at it, a candidate of `COUNTED_RANGES` ranges and one more,
  a unique whole key, the reference, an order given.
- The candidates: their order is the rule's; the first is `pick_at`'s of today for
  `picking`'s every case (`Pick::Rule` against the plan before this one).
- The pick by cost: two indexes at selectivities either side of each other; a tie to the
  rule; a residual subquery's cost tipping it; a made read and a lookup by the rule.
- One pick, used twice: for a join, the index of each step's read is the one `Problem`
  costed (asserted for every statement `join_oracle` draws, by a check in `join::read`
  under `cfg(test)`).
- Section 7: the ordered read taken and not, either side of its cost and of the budget;
  no `WHERE` index, as today; a candidate that holds the order under a fixed column.
- Section 8's table, each row by `note::estimates` against the number worked out by
  hand, in both orders of the two tables (the written condition's table first, and the
  copy's), and the double division as a deliberate break in each.
- `EXPLAIN ESTIMATE`'s word `counted`, and `EXPLAIN` of the same statements as today.
- What a plan reads: `tests/join_order.rs`'s `the_lengths_a_plan_reads` stands, with a
  line for a counted table.

**Script files**: none new. A script's tables are short, so its plans are the rule's.

**Edited expectations.** Step 1 edits none. Step 2 edits what its gate changes (a
`WALK_FACTOR` or `SEARCH` that moves edits `tests/reads.rs`, `tests/sub_picking.rs` and
the plans those constants decide), listed. Steps 3 to 5 move no plan under the default
choices on the suite's tables. Each step lists every expectation it edited with the rule
that moved it; an edit no rule accounts for stops the step.

**Deliberate breaks**, each made, seen to fail a named test, and put back (step 7):

| Break | Fails |
| --- | --- |
| `index_count` gives the end position, not the difference | `indexes` |
| A count of an excluded bound taken as included | `indexes`; `numbers` |
| A table one row short of `COUNTED_ROWS` counted | `numbers` |
| A candidate of nine ranges counted | `numbers` |
| The reference counted | `numbers` |
| The candidates not in the rule's order | `numbers`; `picking` |
| `Problem` costing the first candidate while `steps` plans the pick | `numbers`, the check in `join::read` |
| A counted point and the equality of its class both dividing, the second table the copy's, and the written one's | `numbers`, each order; `join_order` |
| A bound's copy counted into the rows passed on | `numbers` |
| The ordered read taken past the executor's budget | `numbers`; `order_oracle`'s count |
| The pick's filter made from what the first candidate answers, not the pick | `oracle`, under `Pick::Nth` |
| A made read's index picked by a count of its template | `numbers`; `sub_oracle` |

## 13. Documentation

- **`docs/client/sql.md`**: its opening and section 3, the calls (what `create_plan` and
  `execute` read when they plan: "no row read, no index opened" is rewritten); section 4:
  "Reading through an index" (the rule, and now the count and the cost: which tables are
  counted, what a count reads, the two constants), the order's index against the
  `WHERE`'s, the joins (a count in place of a share), "`EXPLAIN`" (`counted`); the table
  of what decides each read; section 9, the list of what it does not do (a count of a
  range and the index by cost come off; what section 15 leaves goes on). Each new claim
  is run as `.claude/rules/client-guide.md` says.
- **`docs/client/tables.md`**: `index_count`, on a `Tx` and a `View`, and what it reads.
- **`.claude/rules/sql.md`**: this plan among its plans; the lines of `plan/numbers.rs`,
  `plan/index.rs` (`candidates`), `plan/choose.rs`, `plan/join.rs`, `plan/block.rs`,
  `plan/order.rs`, `plan.rs` (`Choices`), `exec.rs` (`note`, the constants); the tests;
  "Adding a form of expression" (whether a count answers it: it does where `usable_at`
  gives it ranges of constants); the stack.
- **`.claude/rules/tables.md`**, **`load-tool.md`**, **`client-guide.md`** (the rows of
  its table for `sql` and `tables`).
- **`CLAUDE.md`**: the plan out of "Plans not built yet"; the Architecture list's line
  for the SQL layer.
- **`docs/remaining_work.md`**: its opening and section 1; section 3, the gates; section
  5, the count of a range; section 6, the scripts and results kept on the laptop server;
  section 8's stage 5, and of its points "The index is picked by rule, not by cost" and
  "`WALK_FACTOR` (16) is not measured", built or left.

## 14. Build order

**Steps 1 and 2 are built before the estimate plan, and steps 3 to 8 after it** (your
decision, 28 November 2026). Steps 1 and 2 rest on nothing of that plan: the count is a
call of `tables`, and part one of the measurement uses the public calls of `tables`
alone. Their gate sets `WALK_FACTOR`, `BY_ID` and `SEARCH` before the estimate plan's
gates list the plans its rules move, so that those plans are pinned once.
`COUNTED_ROWS` and `COUNTED_RANGES` are set there too, and nothing reads them until
step 3.

One step at a time. Each ends with `cargo test`, `cargo
clippy --all-targets -- -D warnings` and `cargo fmt --check`, and a report. Files go back
to CRLF after `cargo fmt`. No step makes a commit. Each step that touches the planner
measures `depth` on 448 KiB, 10 runs of 10.

1. **The count.** Section 3.
   - Tests: `indexes`.
   - Done when: the checks pass; nothing of `sql` changed; `docs/client/tables.md` and
     `.claude/rules/tables.md` have the call, since the estimate plan is built before
     this plan's step 8.
2. **The measurement, part one.** Section 9's scenario, its primitives and the
   crossing; run on the laptop server and on the development PC.
   - Done when: the numbers are in the report, each with its spread over repeated runs.
     **Gate:** `WALK_FACTOR`, `BY_ID` (one number or two), `SEARCH`, `COUNTED_ROWS` and
     `COUNTED_RANGES`, for you to set. A `WALK_FACTOR` or `SEARCH` that moves edits
     the tests that pin them and the plans they decide, each listed, and the guide's
     lines that quote it (`docs/client/sql.md`) and `.claude/rules/load-tool.md` for the
     scenario, in this step. The estimate plan is built after this gate.
3. **Counts in a join.** The candidates; the gather's counts; `Problem` and `steps` given
   the picks; section 8; `Choices`' new values; `EXPLAIN ESTIMATE`'s word.
   - Tests: `numbers`; `join_order`; `join_oracle` under `Counts::Always` and each
     `Pick::Nth`.
   - Done when: the checks pass, and no expectation under the default choices was
     edited.
4. **The index of one table by cost.** Section 6 for `block::one` and `write.rs`.
   - Tests: `numbers`; `picking` under `Pick::Rule`; `oracle`, `group_oracle`,
     `write_oracle`.
   - Done when: as step 3.
5. **The index that holds the order.** Section 7.
   - Tests: `numbers`; `order_oracle`.
   - Done when: as step 3.
6. **The measurement, part two.** Section 9's choices, on the laptop server.
   - Done when: each statement's chosen plan is timed beside each choice forced.
     **Gate:** every statement where the chosen plan was not the fastest, with the
     numbers the planner had; `COUNTED_ROWS` again; and whether the estimate plan's two
     rules (a set's size, a subquery's cost) stand as built; for you to set.
7. **The stack and the deliberate breaks.** Section 11's phase; every break of section
   12.
   - Done when: `depth` passes on the 1 MiB it runs on and on 448 KiB, 10 runs of 10,
     every shape that passes today; every break was made and put back, each file then
     compared with a copy made before.
8. **The guide, the rules files and the tidy-up.** Section 13.

Steps 1 and 2 rest on nothing. Step 3 rests on them and on the estimate plan, built
between. Steps 4 and 5 rest on step 3; step 5 can be left out alone.

## 15. Later, and not part of this plan

**The plan after this one**, `docs/sql-statistics-plan.md`, gives a candidate that is not
counted, a lookup and a made read their rows from statistics, by section 6's order of
where a candidate's rows come from.

**What stages 7 and 8 call.** Stage 7 (an order read, not sorted) reads section 7's
ordered read's cost for a join's first table. Stage 8 (new reads) adds each new read as a
candidate with a cost, and forces it in the oracles by `Pick::Nth`.

What this plan's own rules stop short of:

- **A count's two positions handed to the read**, so that the executor does not search
  again: a read by positions in `tables`, and a plan that is good only in the transaction
  and at the moment it was made. With plans kept across calls ("A plan is made at every
  `execute`"), which also spares the counts of a statement run again.
- **A lookup's and a made read's index chosen by cost**, where two indexes take the outer
  value.
- **A scan weighed against an index** for one table. Today an index that takes anything
  is read, and the executor walks where its ids are many.
- **A count as the share of a conjunct left in the filter**: where another candidate
  answers that conjunct alone, its count over the length is the conjunct's true share.
- **Past `COUNTED_RANGES`**: the first few ranges counted and the rest taken to be alike.
- **A `count(*)` under a `WHERE` an index answers whole**, from the count ("Aggregates
  answered from an index", `docs/remaining_work.md`, section 5): stage 8's.
- **`TRY`, `ROW_BYTES`, `HOLD_BYTES` and `EXACT_TABLES`** measured again.
- **A copy that no read takes, counted in the estimate all the same** (stage 1's
  leftover): kept as its gate left it.

## 16. Rests on the estimate plan

What this plan takes as built, by that plan's sections: `Numbers` and the gather (3); the
cost of a read as one function that takes the rows gathered (4); the estimate of a block,
which reads the pick's rows from the `Numbers` (5); a conjunct's cost (7); the
`estimate:` lines and their word for where a number came from (8); the flag for a block
that is estimated (3). If that plan's build departs from one of these, its Implementation
notes say so, and this plan is read against them before its step 3.

## 17. What I checked

**Read:** what the estimate plan lists (its section 15), and for this plan in
`src/model/tables/`: `index.rs` (its opening, `row_key`, `compare`, `search`, `len`,
`at`, `range_as`), `handle.rs` (the index reads, `with_probe_cache`);
`.claude/rules/tables.md` and `collections.md`, whole.

**Run**, 28 November 2026, on the scratch database the estimate plan describes (its
section 15), `EXPLAIN` through the `sql` binary in `target/debug/`:

- `WHERE age = 30 AND city = 'x'`, and the two the other way round: `index users_age: age
  = 30` and `filter: city COLLATE binary = 'x'` both times, the first index of equal
  ranks.
- `WHERE age > 20 ORDER BY city LIMIT 2`: `sort city` over `index users_age: age > 20`,
  `ids: sorted`: the `WHERE`'s index kept.
- A join on `o.user_id = u.id` under `o.user_id = 1`: `users_pkey: id = 1` by the
  inferred condition, and a lookup of `orders`.
- SQLite 3.50.4, through Python 3.14's `sqlite3`, on `users` of 10,000 rows with indexes
  on `age` and on `(city, age)`: `WHERE age > 60 ORDER BY city LIMIT 5` read `users_age`
  and sorted before `ANALYZE`, and `users_city_age` in its order after: it weighs the two
  once it has numbers.

Nothing was compiled for this plan.

**Not checked:**

- **What a count costs.** Taken to be a search's, about 110 rows walked: `range_as` makes
  the same two searches before it reads. Step 2 measures it.
- **That a search reads few rows.** `Ix::compare` was read; how many of a binary search's
  turns tie on a prefix, for TEXT and for a key of several columns, was not counted.
- **That a table's own conjuncts are the same at every place.** Read from `step`'s `own`
  and `steps`' `is_own`; a conjunct that reads nothing is placed at the first table and
  is in `steps`' list there (`all()`), where `step`'s `own` leaves it out. No index takes
  one, so the pick is the same; not run.
- **`Problem::step`'s `looked` over `at` for a lookup, with the pick for the own read
  beside it**: that giving `Problem` the picks leaves the lookup's path as it is was read,
  not built.
- **Section 8's second row beyond one point**: `1 / n` for `n` points is from the
  reasoning there, not from a run.
- **`conditions::picked`, `plan/write.rs`, `plan/group.rs`, `exec/order.rs`**: not read
  for this plan. That `picked` can be handed a pick, and the executor's budget of an
  ordered read, are from the rules file.
- **How the load tool can force a choice** (section 9, part two): `Choices` is
  `cfg(test)`.
- **The constants' first values**: `COUNTED_ROWS` at 1,000 and `COUNTED_RANGES` at 8 are
  guesses.
- **The estimate plan as built**: it is not built.
- **The stack**: nothing was built.
- **The lines "with this plan" and every number in the opening**: by hand.

## Assumptions

**Decided by you**, 28 November 2026, each put with its other choices:

- **Three plans for the stage**, built in the order the estimate, this one, the
  statistics.
- **This plan's steps 1 and 2 are built before the estimate plan** (section 14), at my
  suggestion; its steps 3 to 8 after it.

1. **A count is made when the plan is made, every time**, bounded by section 4.
   Confirmed as written. *The other choices were:* counts only under a join, where an
   order rests on them; or no count until plans are kept across calls.

**Mine.** Each has its other choice. Assumptions 2 and 3 (together) and 5 were put to
you on 28 November 2026, each with an example, and confirmed. The rest, 4 and 6 to 11,
you approved together as written the same day, at your word and without their being put
one by one.

2. **A table under `COUNTED_ROWS` rows is planned as today**, by the rule. **Confirmed
   by you as written.** *The other choice was:* every table counted, every pick by cost,
   the suite's plans pinned again.
3. **Cost picks only where the table is counted**; elsewhere the rule stands though the
   shares could rank the candidates. **Confirmed by you as written.** *The other choice
   was:* cost by the shares everywhere.
4. **A made read and a lookup keep the rule** for their index. *Other choice:* ranked by
   cost here, from the shares.
5. **The ordered read is weighed here** (section 7), for one table. **Confirmed by you
   as written**, 28 November 2026, put with an example. *The other choice was:* left to
   stage 7 with a join's.
6. **A scan is not weighed against an index.** *Other choice:* a scan a candidate, taken
   where every index's cost is the table's length.
7. **The measurement is a scenario of the load tool**, as the "later" lists of six plans
   ask. *Other choice:* a test that prints, run by hand on the server, as the joins
   plan's step 8 was measured.
8. **The constants are set at step 2, before anything is built on them**, and
   `COUNTED_ROWS` again at step 6. *Other choice:* one gate, at the end.
9. **Counted points make their equality weigh `1 / n`; a counted bound changes no
   rows passed on** (section 8). *Other choice:* a count used for a read's cost and held
   rows alone, the conditions plan's two rules untouched.
10. **`Choices` forces every candidate in the oracles** (`Pick::Nth`). *Other choice:*
    the chosen plan and the rule's alone.
11. **What is left** is section 15's list. *Other choice:* any of it built here.

## Implementation notes

**Step 1: the count** (28 November 2026). `Ix::count` (`src/model/tables/index.rs`) and
`range_as` share `positions_as`, the two searches (none for an `Unbounded` start, the
list's length for an `Unbounded` end), so a count answers `end.max(start) - start` with no
slot read and refuses what a range refuses, by the same `check_key`. `Tx::index_count` and
`View::index_count` (`handle.rs`) open the index with the cache of probed rows, as
`index_range` does, so that a count's rows are found again by the read after it. No
stored format, log entry or merge changed. Tests (`tables/tests/indexes.rs`): `check`, which
the model of fifteen indexes runs on a `Tx` and a `View` with the cache off and on, also
counts its random range against the range's length, the same bounds crossed against the
range read crossed, and an empty key included at both ends (every row) and excluded from
the start (none); `nulls_sort_first_and_many_may_share_a_unique_index` counts the NULLs, the
rows after them, a range before 1 and a crossed one; `a_count_is_refused_as_a_range_is`, a
key of the wrong type and one of too many columns refused with `index_range`'s error on a
`Tx` and a `View`, an unknown index `NoIndex`. Nothing of `sql` changed.
`docs/client/tables.md` (the call in the tables of a transaction's calls and a view's, and
a paragraph in section 5: what a count reads) and `.claude/rules/tables.md` have it. The
checks passed; no expectation was edited.

**Step 2: the measurement, part one** (28 November 2026). `src/bin/load/sql_costs.rs`, the
scenario `sql-costs`, not in `all`: one table `c` (`id` its key, `few` an INTEGER of 100
values, `many` an INTEGER distinct, `t` 12 random letters, an index on each, TEXT without
a prefix as `CREATE INDEX` makes it, and one on `(few, many)`), loaded by `load_table`, at
`--rows` 100,000 and 1,000,000; three rounds, each in a transaction of its own, of
`--ops` (4,000) calls a line; each line given as each round's mean, in time and in rows
walked against that round's row walked, and the least and greatest. Run on the laptop
server twice, `--servers 1` (`~/db_work/db-counts`, results in
`~/db_work/results/sql_costs_run1.txt` and `run2.txt`), and once on the development PC. In
rows walked, the least and greatest of the six rounds of the server's two runs (the PC's
three in brackets):

| | 100,000 rows | 1,000,000 rows |
| --- | --- | --- |
| A row walked (`Tx::rows`) | 466-520 ns (316-322 ns) | 725-766 ns (503-523 ns) |
| A row by its id, at random (`Tx::get`) | 47-54 (41-44) | 498-720 (617-637): the 16 MiB block cache misses |
| A search of the INTEGER key | 48-57 (40-42) | 82-178 (71-74) |
| A search of `few`, of `many` (INTEGER, a prefix) | 52-63 (44-47) | 82-102 (64-75) |
| A search of `t` (TEXT, no prefix) | 1,610-1,788 (1,405-1,415) | 13,658-15,292 (13,535-14,397) |
| A search of `(few, many)` (its first column repeats) | 1,014-1,167 (962-974) | 12,226-16,015 (11,689-11,945) |
| A count of the INTEGER key, `few`, `many` | 40-52 (33-39) | 49-60 (34-38) |
| A count of `t`, of `(few, many)` | 1,002-1,794 (953-1,414) | 11,389-29,873 (11,594-14,030) |
| The same with the cache of probed rows | 513-579 (415-452) | 9,510-22,262 (9,264-10,126) |
| A count and then the search, the cache on: INTEGER; `t` | 87-115; 552-623 | 108-130; 9,339-15,674 |
| A count of half the table (`few` in 50 values) | 42-51 (36) | 72-81 (54-58) |

The crossing, reading the ids of 1 row in `k` one by one against one walk of the table
from the first to the last, by id over the walk (the server's six rounds, the PC's three
in brackets):

| `k` | 100,000, spread | 1,000,000, spread |
| --- | --- | --- |
| 4 | 12.1-12.8 (9.8-9.9) | 12.3-12.8 (9.2-9.3) |
| 16 | 3.1-3.3 (2.4-2.5) | 3.3-3.6 (2.6) |
| 32 | 1.6 (1.2) | 1.9-2.0 (1.5) |
| 64 | 0.77-0.83 (0.63-0.66) | 1.15-1.19 (0.92) |
| 128 | 0.39-0.42 (0.31-0.32) | 0.72-0.78 (0.62-0.63) |

The same ids bunched in one run were read 45 to 83 times slower by id than by the walk
(37 to 57 on the PC) at every `k`. So reading spread ids by id crosses one walk at about 1
in 50 of the rows on the server at 100,000 rows and 1 in 85 at 1,000,000 (40 and 58 on the
PC). A row read by its id in id order, as the executor reads them, cost the ratio times
`k` in rows walked: 48 to 54 at 100,000 rows at every spacing, and at 1,000,000 from 50 (1
in 4) to 64 (1 in 32) and 96 to 100 (1 in 128), dearer as the ids thin out and each reads
blocks the last did not. A count of an INTEGER index costs 0.6 to 0.8 of its search; of a TEXT index without
a prefix, or of an index whose first column repeats, as much as its search, the
comparisons' row reads being the cost, a third of it with the cache of probed rows on,
the search after it then some 10% more (with a cache the round's earlier keys had warmed:
measured again after the review, below). A row walked is 470-760 ns here, where the joins
plan's step 8 found 275 ns on a narrower table: a row walked is a unit of the table
measured.

**The gate** (put to you on 28 November 2026, each with its other choices, and decided the
same day): **`WALK_FACTOR` 64** (it was 16: by id at the old edge cost about 3.2 times the
walk on the server; 32 and 16 were the other choices); **`BY_ID` one number with
`WALK_FACTOR`**, so 64 (the other choice was its own, 50); **`SEARCH` kept at 100** (60,
the INTEGER searches at 100,000 rows, was the other); **`COUNTED_ROWS` 1,000 and
`COUNTED_RANGES` 8 kept** (`COUNTED_RANGES` 4 was the other). The two constants of
counting are not in the code yet: nothing reads them until step 3, which adds them at
these values. `WALK_FACTOR` moved, so this step edited what pins it: `tests/reads.rs`' edge
(`by_id` at 65 and 64, 129 and 128) and its table of the choice in the order of the rows
(192 rows, `2 * 64 < 192`, in place of 48 and 16); `tests/correlated.rs`'
`the_openings_select_item`, whose 20 orders of a user among 400 were now walked, given
1,600 orders so that they are read by id as the test says; `tests/held.rs`' three
factors, `[0, 16, u64::MAX]` written out, now `[0, WALK_FACTOR, u64::MAX]`; and
`sqltests/index/order.sqltest`'s last test, its table grown from 128 to 512 rows so that
the index path's budget (`n / 64`) still lets it read 8 rows by id; and the estimate plan's
own tests, written by then, their costs by hand at 64. No plan of the suite moved:
`join_order`, `join_budget` and every oracle passed under `BY_ID` 64 unchanged. The
guide's quotes (`docs/client/sql.md`: 1/64 of a table's rows read by a walk, the budget
`n / 64` and a table of more than 640 rows, about a scan's worth wasted at most, a row read
by id 64 in a join's estimate) and `.claude/rules/load-tool.md` (the scenario) were edited
in this step. The checks passed, 1,290 tests.

**Left for step 6, from what this measured:** ids bunched in one run read 45 to 83 times
slower by id than by a walk at every spacing (33 to 84 measured again after the review,
below), where the executor's rule (`ids * 64 <
rows`) does not see how the ids lie; and `SEARCH` is one number for every index, where a
TEXT index without a prefix, or one whose first column repeats, searched 15 to 30 times an
INTEGER one.

**Measured again after the review** (29 November 2026: the review of the session's work,
its fourth finding, and the verification of its fixes). Three things measured something
other than what a plan meets: each round of the cached counts ran in one transaction, so
a count found the cache of probed rows warmed by the thousands of keys before it, where a
plan's first count finds it empty; the crossing read the ids by id first and walked after,
the walk finding blocks the reads had fetched; and, found by the verification, each
cached call in a transaction of its own then timed its first call's read and check of the
table's schema, which the uncached lines, a round in one transaction, paid once and a
plan's count never pays. Now each cached call runs in a transaction of its own, begun and
given one read of the index's length before the clock starts, as a plan's gather reads
one before it counts; and each timed read of the crossing, by id or by the walk, follows a
whole walk of the table that is not timed. Run on the laptop server four times more:
`~/db_work/results/sql_costs_run3.txt` and `run4.txt` with the first two fixes, `run5.txt`
and `run6.txt` with all three (not again on the PC). In rows walked, the six rounds' least
and greatest of runs 5 and 6, then of runs 3 and 4, then of the first runs:

| | 100,000 rows | 1,000,000 rows |
| --- | --- | --- |
| A count of the INTEGER key, `few`, `many`, the cache on | 50-58 (62-79; 42-58) | 73-102 (88-116; 72-92) |
| A count of `t`, of `(few, many)`, the cache on | 659-1,105 (642-1,119; 513-579) | 11,186-28,247 (11,597-35,051; 9,510-22,262) |
| A count and then the search, the cache on: INTEGER | 96-125 (106-137; 87-115) | 112-136 (123-146; 108-130) |
| The same: `t` | 1,016-1,183 (988-1,189; 552-623) | 12,674-16,945 (12,041-24,637; 9,339-15,674) |

So an empty cache of probed rows saves some 40% of a count of `t` or of `(few, many)` at
100,000 rows (the rows its two searches both compare with), not the half to two thirds the
warm one gave, and at 1,000,000 rows about nothing, the block cache's misses being the
cost. On an INTEGER index, whose search reads no row, the cached line costs 3 to 8 rows
walked more than the count without the cache at 100,000 rows (runs 3 and 4's 20 was the
schema's check) and 20 to 45 at 1,000,000, where a transaction's first search reads
blocks that the uncached lines' transaction, a round long, holds already; a plan's first
count pays that too. The search after the count costs 4 to 13% more than the count alone
on `t` and `(few, many)` at 100,000 rows, and on an INTEGER index some 45 to 70 more at
100,000 rows (about a search) and 20 to 55 at 1,000,000. The crossing changed nothing
between runs 3 and 4 and runs 5 and 6, so its rows are the twelve rounds of the four
(the first runs' in brackets):

| `k` | 100,000, spread | 1,000,000, spread |
| --- | --- | --- |
| 4 | 12.9-14.0 (12.1-12.8) | 12.1-13.5 (12.3-12.8) |
| 16 | 3.2-3.5 (3.1-3.3) | 3.3-3.9 (3.3-3.6) |
| 32 | 1.6-1.8 (1.6) | 1.9-2.2 (1.9-2.0) |
| 64 | 0.83-0.89 (0.77-0.83) | 1.12-1.43 (1.15-1.19) |
| 128 | 0.42-0.44 (0.39-0.42) | 0.74-0.80 (0.72-0.78) |

By id is some 5% dearer against the walk at 100,000 rows than the first runs gave, and at
1,000,000 about as dear, over a wider spread: spread ids read one by one cross one walk at
about 1 in 55 of the rows at 100,000 and 1 in 85 to 90 at 1,000,000 (50 and 85 before), a
row by id in id order costing 52 to 57 rows walked at 100,000 rows at every spacing, and at
1,000,000 from 49 to 54 (1 in 4) to 61 to 71 (1 in 32) and 95 to 102 (1 in 128). Bunched
ids read 46 to 57 times slower by id than by the walk at 100,000 rows and 33 to 84 at
1,000,000, the spread there the walk's, a few milliseconds over a bunched run, which took
about twice as long in some rounds as in others. `WALK_FACTOR` 64 still lies between the
two crossings, as at the gate, so it stays, and `BY_ID` with it; nothing in the code or the
tests changed with these numbers. Every other line is within the first runs' spread or
some 10% off it.

**Before step 3**, as section 16 asks: the estimate plan as built departs from what this
plan names of it in these places (its Implementation notes): an `Estimate` holds three
numbers (`rows`, `cost` and `values`, the last a set's size), boxed in a node with the rows
its read gathers as an `estimate::Note`; one table's read is estimated inside
`conditions::picked`, given a `choose::Guess`, from `index::Picked`'s new `reach` (the
conjuncts its ranges answer, its ranges, a unique whole key, a set), which is where this
plan's step 4 hands the pick; `Problem::step` already takes `force`, the reads a test
gives, and `costed_as` gives each step's numbers; the gather is `numbers::gather`, which
`join::read`, `block::one` and `write.rs`'s `read` call.

**Step 3: counts in a join** (29 November 2026).

- **Found first, before anything was built on it**: `Problem::step` costed a table's own
  read through `index::look_up` (its `shape`) while `join::steps` planned it through
  `pick_at` (its `walk`), and the two disagree, which section 17 had not run. A check that
  compared them over every join the suite plans failed in four oracles: a column's points
  met with a bound (`ix_id IN (7, 7, 1) AND 1e300 >= ix_id`, `IS NULL AND < 1`), which the
  walk answers whole and can read as no range at all, `shape` answering the points alone as
  one range or more; and row points, which the walk takes and `shape` never does (`w_ab`
  read where `shape` takes nothing, `jx_ix_n_i` where `shape` takes `jx_ix_i`). So the
  estimate costed another read than the plan made. With `Problem` costing the walk's pick
  everywhere, made reads aside, every test passed unchanged (1,301), so it was built so,
  as section 6 has it, and the check removed.
- `index::candidates(table, start, collations, conjuncts)`: each index the handle can open
  whose walk takes something, as a `Candidate` (its name, walk, ranges and whether it is a
  unique whole key), best first by `Rank`, a stable sort so that the first of equal ranks
  stays first; none where the read is a made one (`made_looked`, cut out of `made_pick`).
  `pick_at` takes `take`, the candidate the gather picked, its walk made again over the
  conjuncts it is given, else the first; a made read by the rule whatever `take` says.
  `answered_points` gives, for each conjunct a candidate answers, the column's points met,
  `None` for a bound.
- `plan/numbers.rs`: `OwnRead` (the index, the places of the conjuncts it answers and each
  one's points, its ranges, whether unique, its count) and `picks`, not inlined: for each
  table its own conjuncts' candidates, the table counted where `Choices::counted()` says
  (`Counts::Chosen`, at least `COUNTED_ROWS`; `Always`; `Never`), each range of a
  candidate that rules 3 and 4 let it counted (`count_of`, `note::counted`), and the pick:
  where counted, `Choices::picking()` `Pick::Chosen` and two candidates or more, the least
  of the read's cost and its filter's conjuncts' runs on the rows gathered, a count's rows
  or the guess by `estimate::weighed`, the first of equal costs; else the first, or
  `Pick::Nth(k)`'s. Only the candidates a choice needs are counted.
- `plan/choose.rs`: `COUNTED_ROWS` (1,000) and `COUNTED_RANGES` (8); `own_conjuncts`
  (placed at a table, waiting for nothing, reading that table and no other, so the same
  wherever it is in the loops); `Problem::new` takes the picks and `own_read(t)` gives
  them; `step` costs the own read by the pick (`reach_cost`, which `ranges_cost` now
  calls), a counted one as `read_cost` of its ranges and count, the held rows its count by
  `weighed_past`, and the rows passed on by `counted_rows`; a made read and no index as
  before. `Costed.unique` became `Costed.word`, `Word::Counted` its third word, written
  `counted` by `EXPLAIN ESTIMATE`.
- **Section 8 as built**: `counted_rows` gives the count times what the conjuncts at the
  place it does not answer weigh, a condition of a family the count holds weighing 1; for
  each answered point whose family has another at a table read before, the equality of its
  class that counts at this table (`counts_for_class`, cut out of `weight`, the classes of
  each position from `Problem::new`'s `classes`) weighs `1 / n` of its `n` points met.
  **A choice the plan left open**: a count of a walk that holds a bound of section 8's
  third row is not used for the rows passed on at all, whatever else the walk holds (the
  rows by today's weights), since the count holds the bound's cut, which the table read
  before already made. **And one reading of it**: the rows passed on are the step's,
  for a held read and a lookup alike, the lookup's own read and cost as before; "a lookup's
  rows are as today" was taken to mean its read's.
- `plan.rs`: `Choices` gains `counts: Option<Counts>` and `pick: Option<Pick>`,
  `Counts::{Chosen, Never, Always}`, `Pick::{Chosen, Rule, Nth(usize)}`, passed on by
  `for_subqueries`; `counted()` and `picking()`, the one place it is decided: nothing
  counted in the reference, `None` under an order, reads or lengths a test gives being
  `Never` and `Rule`. **A departure from section 12**: they are `Option`s, `None` the
  default, so that a test giving an order can also give `Some(Pick::Chosen)`, which a field
  defaulting to `Chosen` could not say.
- `join::read`: its lengths read where anything is counted too; the picks made once over
  the written layout's own conjuncts, again for the second layout only where its own
  differ (none in the suite); `steps` given the picks of the layout taken; and, under
  `cfg(test)`, each step read through an index over its own conjuncts asserted to read the
  index `problem.own_read` costed. `note::counted` and `note::counts`.
- Tests: `numbers` (`which_ranges_are_counted`: rule 2 at 999 and 1,000 rows, rule 3 at 8
  and 9 ranges, rule 4, rule 5 under the reference, each choice given and with
  `Counts::Always` given beside an order; `a_join_picks_its_tables_read_by_cost`: `a_v`
  (1 row) over `a_x` (5) by cost, the rule's `a_x` uncounted and under `Pick::Rule`,
  `Pick::Nth`; `a_joins_estimate_with_counts`: section 8's three rows, each in both
  orders, every line of `EXPLAIN ESTIMATE` whole for the point, every number by hand and
  checked as it first ran; `explain_is_as_it_was`); `join_order::the_lengths_a_plan_reads`
  with a line counted and one not; `join_oracle`'s check 6, every other statement under
  `Counts::Always` by cost and as each of its first four candidates against the order
  written (514 plans counted, 43 statements whose second candidate's plan differed, 850
  held). **Edited expectations**: none under the default choices. Mechanical: three
  `Choices` literals given `..Choices::default()`.
- **The stack** (advisor's advice, at this step rather than step 7): `depth` gains
  `counted_all`, after `bound_all`, a function of its own, its shapes on `c`, of two
  indexes that each answer `i = 0`, planned under `Counts::Always`, run, and planned under
  `EXPLAIN ESTIMATE`. **Found beside it, and older than this plan**: 16 levels of `IN`
  subqueries, each reading an indexed table, overflow the run on 448 KiB, counted or not,
  and on the code at `5ccf9f4` too (a scratch worktree, through `execute`; 15 levels pass,
  16 pass on 512 KiB): the existing shapes read tables with no index. The counted shape is
  15 deep for it. Every shape but the known one passes 10 runs on 448 KiB.

The checks passed: 1,305 tests of `db`, 128 of `sqlparse`; clippy and fmt clean.

**Step 4: the index of one table by cost** (29 November 2026).

- `conditions::picked(cx, table, source, filter, numbers)` now takes the planner's `Cx` and
  is fallible; `numbers` are the block's guess and length where it is estimated. After the
  rewrite it calls `by_cost`, which makes the candidates over the rewritten conjuncts and
  gives `pick_at` the index to take and the count: none, reading nothing, for a made read,
  no index, or, the block not estimated, where nothing can move the pick (one candidate,
  `Counts::Never`, or the rule by the choices); `Pick::Nth`'s candidate with nothing read;
  else the table's length (the one given, or one `index_len`) and `numbers::pick`, which
  `numbers::picks` now calls for each table of a join too (`Among`, the table's list,
  families and candidates). So section 5's table holds as written: one table of two
  candidates or more reads its length and, where counted, a count of each candidate's
  ranges; one candidate or none reads nothing unless estimated.
- The estimate of the read (`estimated`, given the count): a counted read gathers its
  count, `counted`; it keeps the count times the shares of the filter's conjuncts but those
  of a family a conjunct it answers is of, which the count stands for.
- `block::one` (both its paths) and `write.rs`'s `read` call it the same way; a grouping
  and a `SELECT DISTINCT` read in row id order by whatever index is picked, as before.
- Tests: `numbers::what_a_plan_of_one_table_reads` (one candidate nothing; two on a table
  a row short of `COUNTED_ROWS` one length and no count; at it one length and two counts;
  `EXPLAIN ESTIMATE` one length and the pick's count; a `DELETE` and an `UPDATE` as a
  query) and `one_table_picks_its_read_by_cost` (`a_v` and `a_x` either side of each
  other, the rule's under `Pick::Rule`, a tie to the rule where both reads cost the
  table's length, a correlated `EXISTS` in the filter tipping that tie by its runs on the
  rows gathered, a made read counting nothing, the `EXPLAIN ESTIMATE` text whole);
  `picking`'s helper plans every statement it pins again under `Counts::Always` and
  `Pick::Rule` and asserts the same plan; `oracle` (every other statement planned by cost
  and as each of its first four candidates, in row id order, against the scan by section
  9's rule: 2,275 plans, 305 statements whose second candidate's plan differed),
  `group_oracle` and `write_oracle` the same at `WALK_FACTOR` (76 statements of two
  candidates; 131 writes counted). The twins were not given a second index: `ix` has two
  of `i` already (`ix_i`, `ix_i_r_n`) and two of `n` (`ix_n_i`, `ix_i_r_n` beyond its
  first column), and one added would have changed what `join_oracle` and the others draw.
  **Edited expectations**: none. No length expectation of the suite moved: none counts a
  statement of one table with two candidates.
- `depth`'s counted shape of one table is counted now (its assertion that something was
  counted holds for every shape); 10 runs pass on 448 KiB, every shape but the known one.

The checks passed: 1,307 tests of `db`, 128 of `sqlparse`; clippy and fmt clean.

**Step 5: the index that holds the order** (29 November 2026).

- `conditions::picked` takes `tail`, a plain query's sort keys and window (`block::one`
  and `write.rs`'s `read` give it where both are; a grouping and a `DISTINCT` none), and
  `by_cost` returns a `Take`: the rule's; a candidate, with its count and, where it is read
  in its index's order as weighed, that read's estimate; or an index read whole in its
  order (`whole_read`: one unbounded range, every written conjunct its filter, which
  `order::access` reads `InIndexOrder` or `InReverseOrder` by `held` as before).
- **The weighing**, where the table is counted, the choices pick by cost and there is a
  read in an index's order (a candidate whose index holds the keys under the columns its
  ranges fix, `Candidate::fixed`, by `order::holds`; or an index that holds them with none
  fixed): each candidate costed as the executor reads it, in its order where it holds the
  keys and within the budget (`order::expected`: `end / share` rows by id, `share` the
  block's kept rows, the same by every read, over the rows the read holds; within where
  `end` and those rows times `WALK_FACTOR` are less than the table's length, the
  executor's two tests in `exec/order.rs`), past the budget sorted plus the table's length
  wasted first, else sorted (its estimate, `estimate_of`, cut out of `estimated` to take a
  candidate's reach); each whole read the same, past the budget a scan plus the length;
  the least, the first of equal costs, the candidates before the whole reads. A read in
  order costs `SEARCH` a range and `BY_ID` a row, and its filter's runs for its rows; its
  estimate gathers those rows (`guessed`) and keeps their share. A table not counted, or
  picked by the rule, keeps today's rule: the `WHERE`'s index, read in its order where it
  holds the keys, and with no `WHERE` index `for_the_order`, unchanged.
- **A choice the plan left open**: `Pick::Nth(k)` runs past the candidates into the whole
  reads, so that a test can force a read in an index's order (section 12's "forced"); a
  forced whole read past the budget is estimated as the scan the executor falls back to,
  plus the length.
- Tests: `numbers::the_index_that_holds_the_order` on `o` (1,000 rows, so counted by
  default): `o_v` read whole in order for `x > 40 ORDER BY v LIMIT 2` (317 against the
  sort's 1,100, the `EXPLAIN ESTIMATE` text whole); given 100,000 rows, `LIMIT 8` in order
  and `LIMIT 9` sorted, both within the budget, either side of the sort's cost; eight
  ranges of `x`, `LIMIT 1` in order and `LIMIT 2` sorted past the budget though cheaper;
  `x = 5` read through `o_xv`, which holds `v` under its fixed `x`, over `o_x` sorted;
  no `WHERE` index as before; the rule's when not counted. `order_oracle`: every statement
  with keys and a window planned by cost (given 100,000 rows, so that an ordered read is
  within the budget the planner sees) and as each of its first five reads at two factors,
  against the scan by its rules: the ordered read chosen over the rule's sort 9 times, the
  sort over the rule's ordered read once. **Edited expectations**: none.
- `depth`: 10 runs pass on 448 KiB, every shape but the known one.

The checks passed: 1,308 tests of `db`, 128 of `sqlparse`; clippy and fmt clean.

**Step 6: the measurement, part two** (29 November 2026). **The route, assumption 7's other
choice**: a choice is forced through `Choices`, which only the crate's tests can give
(`sql::create_plan_with`), so part two is an ignored test that prints,
`src/sql/tests/costs.rs` (`sql_costs_part_two`), not a scenario of the load tool; with it a
thread's switch, `estimate::SETS_OF_TEN` (`cfg(test)`), every set weighed as ten values, so
that the estimate plan's rule of a set can be timed against the one before it. It runs on a
`Magoi::local` system of the single shape in a release build, syncing on, the tables loaded
by `load_table` at 100,000 and 1,000,000 rows: `c` (`p` of 10 values, `q` of 1,000, `w` the
id, `z` 1 in the last tenth), `e` and `f` a tenth as long, `e2` a thousandth, `h` (`v` the
id, `g` of 100 values), `s999` and `s1000`, and, around `COUNTED_ROWS`, `ta<m>` (`p` and `q`,
an index on each) and `tb<m>` (`p`, `q`, `s` of twelve letters; an index on `p`, on `s`, TEXT
without a prefix, and on `(p, q)`, whose first column repeats) at 100, 300, 1,000 and 3,000
rows. Each statement is run each way, three rounds, each from its plan to its last row (a
count's cost in the time), the least kept: as chosen; by the rule; as each of its first
reads forced (`Pick::Nth`, nothing counted); for the tables around `COUNTED_ROWS` counted
whatever their length; for a join, each order with its reads chosen and with lookups; for
a set, as chosen with every set ten values. Run on the laptop server three times
(`~/db_work/db-counts`, `results/sql_costs_two_run1.txt` to `run3.txt`; the first before the
tables around `COUNTED_ROWS` and statement 5d were added, and with one transaction a size
where the later runs begin one for each run, untimed, as part one's review asked) and once
on the development PC (`sql_costs_two_pc.txt`, beside them). A row walked: 460 ns and 666 ns
on the server at the two sizes (326 and 449 on the PC).

The chosen plan against the fastest way, in rows walked, its least of three rounds (the
server's three runs, then the PC's):

| Statement | 100,000 rows | 1,000,000 rows |
| --- | --- | --- |
| 1a, `p = 3 AND q = 7`: `q`'s 0.1% by cost, `p`'s 10% by the rule | x1.03-1.05; x1.04 | x1.00-1.29; x1.02 |
| 1b, `p IN (1, 2, 3) AND q < 10`: `q`'s 1% | x1.00-1.01; x1.01 | **x2.22-2.71; x2.67** |
| 1c, the same, `q < 100` (10%) | x1.01; x1.02 | x1.00-1.06; x1.01 |
| 1d, the same, `q < 500` (50%) | x1.06; x1.04 | x1.02-1.13; x1.05 |
| 2a, `p = 3 ORDER BY w LIMIT 10`, the kept rows spread: `w` read in order | x1.01-1.02; x1.03 | x1.02-1.07; x1.02 |
| 2b, `z = 1 ORDER BY w LIMIT 10`, the kept rows at the far end | **x12.2-12.4; x11.8** | **x16.2-16.3; x10.0** |
| 2c, the same, `DESC`: the kept rows at the near end | x1.13-1.16; x2.07 | x1.39-1.53; x1.16 |
| 3a, 3b, a join of `c`'s range of 1,000 and of half | x1.00-1.01 | x1.00-1.03 |
| 4, `s1000`'s `p = 3 AND q = 7`, counted | x1.55-1.65; x1.53 | x1.55-1.71; x1.67 |
| 4, `s999`'s, not counted | **x5.3-7.1; x8.4** | **x5.4-8.3; x8.2** |
| 4, each joined to `e` | x1.00-1.07 | x1.00-1.04 |
| 5a to 5c, a set below, at and above its rule's edge | x1.00-1.02; x1.01-1.23 | x1.00-1.09; x1.00-1.01 |
| 5d, a set beside a short table (`e2`) | x1.01; x1.03 | x1.19-1.21; x1.00 |
| 6, a correlated `EXISTS` in a join | x1.00-1.01; x1.00 | x1.00-1.02; x1.00 |

The tables around `COUNTED_ROWS` (server run 2; runs 3 and the PC within some 20%), in rows
walked, the rule's read beside the chosen one, counted whatever the length, and the fastest
read forced:

| Rows | `ta`: rule; counted (`q`'s) | `tb`, `s`: rule (`p`'s); counted (`s`'s); `s` forced | `tb`, the rule right: rule; counted |
| --- | --- | --- | --- |
| 100 | 234; 193 | 260; 669; 390 | 303; 598 |
| 300 | 346; 198 | 443; 878; 492 | 339; 752 |
| 1,000 (counted by default) | 823; 227 | 1,046; 1,164; 628 | 439; 999 |
| 3,000 | 2,190; 341 | 2,784; 1,527; 776 | 572; 1,286 |

**Where the chosen plan was not the fastest**, with the numbers the planner had:

- **2b, the kept rows at the far end of the order**: `w` read in order is expected to read
  10 / 0.1, 100 rows by id (estimate 6,500 against the sort's 100,100 at 100,000 rows), and
  meets the rows only past nine tenths of the index: it gives up at the budget (`n / 64` by
  id), after about a scan's worth, and sorts. 12 times the sort at 100,000 rows, 16 at
  1,000,000. This is section 7's assumption that the kept rows are spread, bounded as it
  says: about a scan's worth, the most the budget lets it waste (190,000 rows walked at
  100,000 rows; 1,750,000 at 1,000,000).
- **1b at 1,000,000 rows**: `q < 10` holds 10,000 rows (counted), each read by its id
  (`10,000 * 64 < 1,000,000`), estimated at 640,100 against `p`'s 300,000 rows, walked,
  capped at the length, 1,000,300; it took 2.2 to 2.7 times `p`'s walk. A row by its id cost
  about 250 rows walked here, in a transaction of its own with the 16 MiB block cache
  holding a fraction of the table, where part one measured 61 to 102 in id order after an
  untimed walk. Not the count: the estimate's `BY_ID` and the executor's `WALK_FACTOR`, both
  64, are low for a table of 1,000,000 rows read cold. The count chose what the numbers
  said; at 100,000 rows the same choice was right (x1.00).
- **1d**, both sizes, 4 to 13%: two reads that both cost the table's length by the
  estimate (each over a sixty-fourth of the rows), `q`'s one range beating `p`'s three by
  200; the gathering of the index's ids, 50,000 against 30,000, is in no cost.
- **What a count costs where it changes nothing or the statement is short**: `s1000`, 1.5 to
  1.7 times the fastest read, the two INTEGER counts some 60 to 120 rows walked on a
  statement of about 110; 2c at 1,000,000 rows, 1.4 to 1.5; and `tb`, below.
- **`s999`, not counted**: the rule's `p` read 5 to 8 times the time of `q`'s.

**`COUNTED_ROWS` again.** A count of one INTEGER column pays at every size measured, from
100 rows (`ta`: 193 against the rule's 234 at 100 rows, 227 against 823 at 1,000). The dear
counts that part one left for this step (a TEXT index without a prefix, and an index whose
first column repeats) cost some 300 to 750 rows walked a statement in a transaction of its
own, more than the statement itself up to about 1,000 rows: at 1,000 rows, where the rule is
right, the plan by cost (the same read) took 999 to 1,016 against the rule's 439, and where
the rule is wrong 1,164 to 1,238 against its 1,046 (the right read alone, 628); at 3,000 rows
by cost won where the rule is wrong (1,468 to 1,527 against 2,784) and lost where it is
right (1,286 to 1,302 against 572). At 1,000 rows, then, counting is a gain on INTEGER
indexes and about even to a loss of 2.3 times on these.

**The estimate plan's two rules**: **a set sized by its subquery's estimate**: 5a to 5c chose
alike under either rule (their other order cost 4 to 10 times as much under both); 5d, where
`e2` is short, the estimate's rule read `e2` first and looked `c` up, the fastest, and ten
values made `c`'s read through the set first, 1.4 to 1.9 times slower at both sizes. **A
correlated subquery's runs**: in 6 the order chosen ran it for each joined row, the fastest,
and the other order, `e` first, 2.1 to 2.35 times slower, at both sizes.

**The gate** (put to you, 29 November 2026): `COUNTED_ROWS`, at 1,000 or another number, or a
threshold by the kind of index (a rule the plan does not have); whether the estimate plan's
two rules stand as built; and, beside them, what the measurement left for later: the far end
of 2b, which the plan accepted, and a row by its id at 1,000,000 rows (1b), which is
`WALK_FACTOR`'s and `BY_ID`'s, set at part one's gate. **Your decisions, the same day**, each
put with its other choices: **`COUNTED_ROWS` kept at 1,000** (the others: 100, or a
threshold by the kind of index); **the estimate plan's two rules stand as built** (the
other: revisit one); **the measurement kept**, `costs.rs` and `SETS_OF_TEN`, for the
statistics plan to time its choices the same way (the other: both deleted); and **the
estimate costing the plan's own pick on every table** (step 3's finding: the other was
the old `look_up` path on a table that is not counted, its join estimates exactly as
before). Nothing in the code or the tests changed with them.

**Step 7: the stack and the deliberate breaks** (29 November 2026). Section 11's phase,
`counted_all`, was built at step 3 (its notes) and measured after each step: every shape
but the known one passes 10 runs on 448 KiB after this step's breaks too, and `depth` on
the 1 MiB it runs on. The breaks, each made by a script (kept out of the repository), its
named tests run, the file put back byte for byte and its time touched, the tree compared
with a copy made before:

| Break | Failed | The plan named |
| --- | --- | --- |
| `index_count` gives the end position | `indexes` (4 tests); `numbers` (4) | as named |
| A count of an excluded bound taken as included (in `Ix::count` alone) | `indexes` (4); `numbers` (2) | as named |
| A table one row short of `COUNTED_ROWS` counted | `numbers` (2) | as named |
| A candidate of nine ranges counted | `numbers::which_ranges_are_counted` | as named |
| The reference counted | `numbers::which_ranges_are_counted` | as named |
| The candidates not in the rule's order | `numbers::the_index_that_holds_the_order`; `picking::the_rule`, `a_like_and_its_range` | as named |
| `Problem` costing the rule's candidate while `steps` plans the pick | `numbers` (2), by the check in `join::read` | as named |
| A counted point and its class's equality both dividing | `numbers::a_joins_estimate_with_counts`, both orders | `join_order` too, which passed: its tables are short and never counted |
| A bound's copy counted into the rows passed on | `numbers::a_joins_estimate_with_counts` | as named |
| The ordered read taken past the executor's budget | `numbers::the_index_that_holds_the_order` | `order_oracle`'s count too, which passed: it bounds the ordered reads chosen from below, and every plan's rows are right |
| The pick's filter made from what the first candidate answers | `oracle` | as named |
| A made read's index picked by a count of its template (`candidates` not refusing a made read) | `numbers::one_table_picks_its_read_by_cost` | `sub_oracle` too, which passed: its tables are short, and a made read is picked by the rule whatever is counted. The first run failed nothing: the test's made read had one candidate of constants, so nothing was counted either way; it was given two (`AND id > 0`) and the break made again |

**After a review of steps 3 to 7** (29 November 2026, an advisor's reading of the session's
work, before the gate):

- **A whole read past the budget could win section 7's weighing**: `by_cost` weighed it
  at its fallback, the scan the executor makes after about a scan's worth of reads by
  id, where section 7 takes a read in order only within the budget and assumption 6
  weighs no scan against an index. On `o`, `x IN` 25 values (not counted: 3,500 by the
  guess) `ORDER BY v LIMIT 20` read `o_v` whole at 2,000, which the executor gives up at
  once. Now a whole read past the budget is never weighed; a test's forced one is still
  estimated as that scan. `numbers::the_index_that_holds_the_order` holds the case (it
  failed with the old weighing put back, and passes); break 10 fails it still. The
  measurement's statements were not affected: their candidates have one range.
- **Two claims checked**: the second layout's own conjuncts never differ from the written
  layout's in the suite (a panic put in that branch, the 490 tests of `sql::` and the 68
  of `sqltest` run, none reached it, the panic taken out); and the stack's older overflow
  (16 levels of `IN` over an indexed table) on `5ccf9f4`, already in step 3's notes.

**Step 8: the guide, the rules files and the tidy-up** (29 November 2026), written before
step 6's gate is decided, at today's constants: where the gate moves `COUNTED_ROWS`, its
1,000 is quoted in `docs/client/sql.md` (the opening, section 3's `create_plan`, section
4's joins and "Reading through an index": "By cost", the order's index, `EXPLAIN`'s
`counted`, section 9), `.claude/rules/sql.md`, `CLAUDE.md` and `docs/remaining_work.md`.

- `docs/client/sql.md`: the opening (two indexes weighed by a count on a table of 1,000
  rows or more, the order's index beside them); section 3, what `create_plan` reads (a
  length where two indexes could read a table, or one holds its `ORDER BY` beside one;
  counts of ranges on a table of 1,000 rows or more, a search of the index that can read
  rows inside `tables`; a statement of one table with at most one index it could read
  through reads none); section 4, the joins' estimate with counts and what a plan of a
  join reads, "Reading through an index" (the rule on a shorter table, a new paragraph
  "By cost", the order's index weighed on a counted table with its example, the plan's
  text that changes with the counts, the word `counted`); section 9 (a choice by the size
  of a range comes off but for what section 15 leaves, which goes on with the estimate's
  leftovers); and the note that these claims were not run as snippets, the tests of
  `src/sql/tests/numbers.rs` holding each example and number. `docs/client/tables.md` and
  `.claude/rules/tables.md` have had `index_count` since step 1; `introduction.md` names
  nothing a plan reads.
- `.claude/rules/sql.md`: the plan among its plans; the lines of `sql.rs`, `plan.rs`
  (`Choices`), `plan/numbers.rs`, `plan/estimate.rs`, `plan/conditions.rs`,
  `plan/index.rs`, `plan/join.rs`, `plan/choose.rs`, `plan/order.rs`, `exec.rs` (`note`);
  the tests; the stack; "Adding a form of expression". `.claude/rules/load-tool.md` (part
  two is a test, not the scenario) and `client-guide.md` (the counts in the rows for
  `sql`). `CLAUDE.md`: the plan out of "Plans not built yet" and into its SQL layer line.
  `docs/remaining_work.md`: its opening, section 1, section 3 (the step 6 gate open),
  section 5's mentions of a count of a range, section 6 (the files on the laptop server),
  section 8's stage 5 and its point "The index is picked by rule, not by cost".
- Files touched were put back to CRLF after `cargo fmt`.

**After a second review** (29 November 2026, after the gate: an Opus agent's reading of
steps 3 to 8, at the user's word). No plan it ran gave wrong rows (some 700 statements on
tables of a counted length, in an index's order and its reverse, and writes with `ORDER
BY` and `LIMIT`, against the reference). What it found, each fixed at the user's word; the
first five are in the code, each with a test that fails with the old code put back (the
first four put back at once, then the fifth) and passes with the new:

- **An ordered read's word**: a candidate read in its index's order took the candidate's
  word, `counted`, for rows that are `order::expected`'s window over the share kept, where
  step 5's note and the guide say `guessed`. Now a read that stops early says `guessed`,
  and one that reads every row its ranges hold keeps their word.
  `numbers::the_index_that_holds_the_order`: `x = 5 ORDER BY v LIMIT 2` through `o_xv`, 2
  rows guessed; `x = 5 AND v > 0 ORDER BY v LIMIT 12`, its 10 rows counted.
- **What a plan of one table reads**: step 5 let one candidate that holds the keys reach
  the gather, so that a statement of one table with one index read a length and a count
  that could move nothing (the executor's budget alone decides whether it reads in
  order), against section 5's table and step 4's note. Now `by_cost` weighs only two reads
  or more, the candidates and the indexes read whole that hold the keys; one index that is
  a candidate and, read whole, holds the keys is two reads (`x > 5 ORDER BY x LIMIT 2`,
  weighed: a candidate of several ranges against the same index read whole).
  `numbers::what_a_plan_of_one_table_reads` holds both; the guide's sections 3 and 4 say
  "two reads to weigh".
- **A subquery under an order a test gives**: `for_subqueries` dropped the order and the
  lengths before `counted()` and `picking()` read them, so that a subquery was counted and
  picked by cost under a test's order or lengths (section 4, rule 5), unrecorded; it
  changed nothing in the suite, whose tables are short. Now it passes them on settled.
  `numbers::which_ranges_are_counted`: an uncorrelated `EXISTS` of `big` under each choice
  given counts nothing.
- **`order::expected`'s share**: the rows the block keeps, the pick's, could pass what a
  holding candidate's count found its ranges hold, so that the share passed 1 and the read
  was expected to read fewer rows than its window. The share is now no more than 1; an
  inline test in `plan/order.rs`, its first.
- **A holding candidate past the budget**: weighed as its read sorted and the table's
  length the executor wastes first, it was estimated without the length. Now its estimate
  is what it was weighed at: on `o`, `x IN` 25 values `AND v > 10 ORDER BY v LIMIT 20`
  through `o_v`, cost 2,100 where it was 1,100. **Left**: on a table not counted, or picked
  by the rule, a read that holds the keys is estimated sorted, within the budget or past
  it, the estimate plan's rule.
- **`picking`'s helper**: step 4's second plan of each pinned statement, under
  `Counts::Always` and `Pick::Rule`, was the same plan by construction (`Pick::Rule`
  returns before anything is counted, and `pick_at` takes the first candidate), as one
  under `Pick::Nth(0)` would be; it is taken out. Section 12's line, the first candidate
  the rule's pick of before, is held by `picking`'s plans, pinned before this plan and none
  edited (step 3's note). The oracles' comments now say that `Pick::Nth` on one table
  counts nothing.
- **Three oracles section 12 named that step 3 did not extend**: `sub_oracle` (its check
  4), `union_oracle` (its check 4) and `from_oracle` now plan every other statement under
  `Counts::Always`, by cost and as each of their first four candidates, against their
  references (`sub_oracle` with its check 2's exception; `from_oracle` the loops as written
  with the merges, failing only where the same plan by the rule failed), and assert they
  met counted reads and statements of two candidates (50 and 32; 89 and 93; 92 and 12, at
  the default seeds). A subquery's block, always estimated, counts its candidates however
  few, which no oracle held against a reference before.
- `.claude/rules/sql.md` (`plan.rs`, `plan/conditions.rs`, `plan/order.rs`, the tests) and
  `docs/client/sql.md` (sections 3 and 4, and the word of an ordered read) follow;
  `docs/remaining_work.md` gains the leftover of the estimate.

The checks passed: 1,309 tests of `db`, 128 of `sqlparse`; clippy and fmt clean; `depth`
10 runs on 448 KiB, every shape but the known one.
