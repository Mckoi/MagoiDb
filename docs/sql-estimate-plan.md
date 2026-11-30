# An estimate of any query: design plan

This is the first of three plans for stage 5 of the order in `docs/remaining_work.md`,
section 8 ("Numbers for the planner"). The second is `docs/sql-counts-plan.md` (a count of
a range, and the index picked by cost) and the third `docs/sql-statistics-plan.md`
(statistics and `ANALYZE`); each rests on this one.

Today the planner's estimate exists only while a join's order is chosen, and is then
thrown away. A subquery in `FROM` is taken to have 1,000 rows whatever it is, a set ten
values, and a conjunct that runs a subquery for each row is weighed as a comparison is.
Here **every subquery's plan carries an estimate** of the rows it gives and what one run
of it costs; the block around it reads that number where it read a constant; a conjunct
that runs a correlated subquery **costs a run for each row that reaches it**; and
**`EXPLAIN ESTIMATE`** writes a plan with its numbers, which is how the two plans after
this one are checked.

```text
SELECT * FROM users u
  WHERE u.age = 30 AND EXISTS (SELECT 1 FROM orders o WHERE o.total = u.id)
  users: 100,000 rows, an index on age; orders: 50,000 rows, no index on total

EXPLAIN, today and with this plan           EXPLAIN ESTIMATE, with this plan
search users AS u                           search users AS u
  index users_age: age = 30                   index users_age: age = 30
  filter: EXISTS (subquery 0)                 filter: EXISTS (subquery 0)
    subquery 0, run for each row                subquery 0, run for each row
      scan orders AS o                            scan orders AS o
        filter: total = outer(id)                   filter: total = outer(id)
                                                    estimate: 50000 rows read (guessed), 10 kept, cost 5000
                                              estimate: 10 rows read (guessed), 5 kept, cost 50260

  the left lines are `EXPLAIN`'s on a scratch database of four users (section 15); the
  lengths and every number are by hand, from the rules of this plan, `SEARCH` at 100 and
  `BY_ID` at 16
```

**Status:** written on 28 November 2026, and **built** the same day, every step, after the counts plan's steps 1 and 2 (its Implementation notes, below); you kept its rules as built at both its gates the same day. It was first written as one
plan for the whole stage with the two after it. You were asked that day about the five
assumptions that set its reach and **decided three plans**, written and built in the
order this one, the count, the statistics; of this plan's, you confirmed assumption 1
(`EXPLAIN ESTIMATE`, and `EXPLAIN` unchanged) as written, and then 2 (`SET_VALUES`
goes), 3 (which blocks are estimated) and 12 (its rules timed with the counts plan).
The other [assumptions](#assumptions), 4 to 11, each with its other choice, you
approved together as written the same day. No assumption is open. You also decided that
day that the counts plan's steps 1 and 2 (the count, and the constants measured and
set) are built before this plan's step 1 (section 13). Written against `240f101` (stages 1 to 4 built). Section 15 says what I read,
what I ran and what I did not check.

In short:

1. **An `Estimate`** (section 5): the rows a plan is expected to give and what one run
   costs, in rows walked, kept in `Node::Query`, `Node::Join` and `Union`.
2. **From today's numbers.** The lengths and the shares are the ones `plan/choose.rs`
   has, and the constants are as the counts plan's step 2 gate leaves them, which is
   built first (section 13). This plan reads no new number; the two after it do.
3. **The planner gathers before it estimates** (section 3): a block's lengths are read
   into one `Numbers`, and the estimate is a function that reads nothing. The plans after
   this one add counts and statistics to the same gather.
4. **What a read costs is one function** (section 4), which a join's estimate and a
   block's share.
5. **Every subquery's block is estimated; a statement's own is not**, but under `EXPLAIN
   ESTIMATE`. So a statement on one table reads nothing when it is planned, as today.
6. **A subquery in `FROM` that stays, a compound and a set are sized by their estimates**
   (section 6). The 1,000 rows, the sum of a compound's arms' lengths and `SET_VALUES`
   go.
7. **A conjunct that runs a correlated subquery costs a run for each row that reaches
   it** (section 7), so the order of the loops is chosen with it in mind.
8. **`EXPLAIN ESTIMATE <statement>`** (section 8) writes `EXPLAIN`'s lines and an
   `estimate:` line under each read and each block. `EXPLAIN` alone writes what it
   writes today.
9. **No pick changes.** One table's index is the rule's, as today; `docs/sql-counts-plan.md`
   changes that.

Five build steps: the numbers kept in a plan and `EXPLAIN ESTIMATE`, which moves no
plan; the estimate used for a subquery in `FROM`, a compound and a set, with a gate; what
a subquery costs, with a gate; the stack and the deliberate breaks; the guide and the
tidy-up. Every step that touches the planner stops and reports if a stack measurement
that passes today fails.

Eight things are easy to miss:

- **A top block of one table still reads nothing.** `tests/join_order.rs` asserts it. A
  subquery's block of one table does now read its table's length, once a statement, to
  be estimated.
- **Numbers kept in a `Node` would make two plans unequal** that read alike. An
  `Estimate` compares equal to any other, and goes last in its node, so that the tests'
  cuts of a `Debug` form stand.
- **A subquery is read before the block around it chooses its reads** (`block::finish`,
  then `one` or `join::read`), so its estimate is there when it is asked for. Nothing has
  to be planned twice.
- **An uncorrelated subquery costs its run once**, whatever the order of the loops. Only
  a correlated one moves an order.
- **A filter stops at its first conjunct that is not TRUE** (`exec::keeps`), so a
  conjunct is paid for only by the rows the conjuncts before it keep.
- **A block that stops early costs less than its read**: under `EXISTS`, a scan that
  keeps ten rows is expected to stop a tenth of the way through. A correlated `EXISTS`
  was measured cheaper than the join of the same rows (the subqueries plan's step 7).
- **`SEARCH` is read when a statement runs too**: the rule of an `IN`'s set
  (`index::ranges_for`) decides by the set's real size. This plan changes only what the
  plan takes a set's size to be before it is made.
- **On a few rows the guesses are silly.** A table of six rows is taken to have one value
  a column (a tenth of its length, and at least 1). The suite's plans that move at steps
  2 and 3 move for such numbers, and the gates list them.

## 1. Terms

- **A block**, **the bind half**, **the read half**, **the pass**: as in
  `docs/sql-planner-form-plan.md`. **A conjunct**, **a family**, **a class**: as in
  `docs/sql-conditions-plan.md`. **A run**, **a group**, **a conjunct's place**, **held**,
  **looked up**, **a share**, **a weight**, **rows walked**: as in `docs/sql-joins-plan.md`
  and `plan/choose.rs`. **A walk**, **a range**, **the rule** (of picking), **answered**:
  as in `docs/index-picking-plan.md`. **A made read**, **a set**, **the rule of the set**,
  **correlated**: as in `docs/sql-subqueries-plan.md`. **The reference**: as in
  `docs/sql-proofs-plan.md`.
- **An estimate**, of a query: the rows it is expected to give and what one run of it is
  expected to cost, in rows walked.
- **Estimated**, of a block: its plan holds an estimate.
- **The numbers**: what a plan was made with (`Numbers`): here the lengths.
- **The gather**: the one place the planner reads a number.
- **The constants**: `SEARCH`, `TRY`, `BY_ID`, `ROWS_A_VALUE`, `UNCOUNTED_ROWS`,
  `ROW_BYTES`, `HOLD_BYTES`, `EXACT_TABLES`, and `SET_VALUES` until step 2.

## 2. What changes, and what does not

Changes:

- `src/sql/plan/numbers.rs`, new: `Numbers` and the gather (section 3).
- `src/sql/plan/estimate.rs`, new: `Estimate`, the estimate of a block and of a compound
  (section 5), a conjunct's cost (section 7).
- `src/sql/plan/choose.rs`: the cost of a read as one function (section 4); `Problem`
  given the `Numbers`, a conjunct's cost in `step`, and `costed` giving the rows beside
  the cost; `derived_length` and `SET_VALUES` go (step 2).
- `src/sql/plan/block.rs`: `read_block` is told whether its block is estimated, and
  `one` and `join::read` make the estimate.
- `src/sql/plan.rs`: `Node::Query`, `Node::Join`, `Union` and `Step` gain an estimate,
  last; `Plan`'s flag becomes three-valued.
- `sqlparse/`: the contextual word `ESTIMATE`, and `Statement::Explain`'s form.
- `src/sql/explain.rs`: the `estimate:` lines, written only where asked.
- The guide, the rules files, `docs/sqlparse.md`, `docs/remaining_work.md` (section 12).

Does not change:

- What a statement gives, as a set of rows, and with an `ORDER BY` in its order (section
  9).
- The index of any read, a lookup's and a made read's among them: the rule's.
- The executor, the evaluator, the binder, the pass and its rules, `Bound` (64 bytes
  still), the order of refusals, every error and its span.
- The text of an `EXPLAIN` of a statement whose plan does not move.
- The reference, and a plan made under an order and reads given by a test: no length is
  read for it and it holds no estimate. Under lengths given, the estimate is made from
  them.
- What a top block of one table reads when it is planned: nothing.
- The shares, `ROWS_A_VALUE`, and every constant but `SET_VALUES`.
- `tables`, `collections`, `magoi`, the stored formats.

## 3. What the planner reads, and when

```text
bind half -> Block -> pass -> gather -> estimate -> Node
                               |
                               reads: lengths, as `choose::lengths` does today
```

- **The gather** is one function of `plan/numbers.rs`, not inlined, a loop over a block's
  sources. It gives a `Numbers`: for each source its length, read as today
  (`Tx::index_len` of the first index the handle can open, `UNCOUNTED_ROWS` for a table
  with none, a system table's rows counted, a subquery in `FROM`'s from its estimate at
  step 2). `choose::lengths` becomes it.
- **The estimate reads nothing**, as the joins plan has it (its section 10): `Problem`,
  the cost of a read and the estimate of a block are functions of the sources, the
  conjuncts, the `Numbers` and the constants, which a test can call with any numbers.
- **When a block is gathered for:**

| The block | Its lengths |
| --- | --- |
| A join | Read, as today |
| One table, estimated | Read: one `index_len` |
| One table, not estimated | Not read, as today |
| Any block under lengths given by a test | The lengths given |
| Any block of the reference, or under an order and reads given with no lengths | Not read, as today, and the block is not estimated |

- **Which blocks are estimated** (assumption 3): every block of a subquery, of any kind
  and at any depth, and every block of a statement under `EXPLAIN ESTIMATE`; but none of
  the reference, and none planned under an order and reads a test gives without lengths,
  which reads no length today (`tests/join_order.rs` asserts it). A
  statement's own top block is not estimated otherwise: nothing would read the number.
  `block::read`, `read_compound` and `read_block` pass the flag down, as they pass `arm`
  and `once`.
- **`note::length()`** counts each length read, as today. A statement whose subquery is a
  block of one table reads one more than it did.
- **The plans after this one** put counts (`docs/sql-counts-plan.md`) and statistics
  (`docs/sql-statistics-plan.md`) in the same `Numbers`, read by the same gather.

## 4. What a read costs

One function of `choose.rs`, which `Problem::step` calls today in two forms (a scan's
length, and `ranges_cost`) and which a block's estimate now calls too:

| The read | Its cost, in rows walked |
| --- | --- |
| A scan | The table's length |
| An index's ranges, read once | `SEARCH` for each range, and for the rows it gathers: `BY_ID` each, or the table's length if that is less |
| A made read | The same, a set taken as that many ranges (section 6) |

**The rows a read gathers**, as `ranges_cost` has them today: one a range for a unique
index with a point on every column; else the length times the weight of each conjunct the
ranges answer. The function takes the rows as an argument, so that the plans after this
one can hand it a count or a statistic in their place.

Nothing here changes a number the estimate gives today. It is cut out so that one table's
block, which has no `Problem`, costs its read by the same rule.

## 5. An estimate of any query

```rust
/// What a plan is expected to give and to cost: a note on the plan, not part of what it
/// reads. Equal to any other, so that two plans that read alike are equal.
#[derive(Debug, Clone, Copy)]
pub(in crate::sql) struct Estimate {
    /// The rows one run gives.
    pub(in crate::sql) rows: f64,
    /// What one run costs, in rows walked.
    pub(in crate::sql) cost: f64,
}
```

`Node::Query`, `Node::Join` and `Union` each hold one, their last field. A `Step` holds
the rows its read gathers, the rows it passes on and its cost; `Node::Query` holds the
rows its read gathers beside its estimate. A block that is not estimated holds
`Estimate::NONE` (NaNs), which nothing reads and `EXPLAIN ESTIMATE` never meets. A plan
copied for a second naming of one subquery (`block::finish`) carries its estimate with
it.

**The rows of a block**, in the order it is run:

| Part | Rows after it |
| --- | --- |
| One table | The rows its read gathers (section 4), or the length for a scan, times the share of each conjunct left in the filter |
| A join | The rows `Problem::costed` reaches after its last table: it returns them beside the cost |
| A grouping with keys | No more than before it, and no more than the product of the values of its keys where each is a bare column (`Problem::values`' rule: the length for the one column of a unique index, else a tenth of it, at least 1) |
| A grouping with no key | 1 |
| A `HAVING` | A half for each conjunct, as "anything else" |
| A `SELECT DISTINCT` | As a grouping by its items |
| A `LIMIT` | No more than its count, after its offset |

One table's shares are `Problem::share`'s, by a `Problem` of one source: a family and a
class weigh as they do in a join.

**The rows of a compound**: the sum of its arms', a plain `UNION`'s too (an upper bound:
nothing estimates the rows two arms share), then its `LIMIT`.

**The cost of a block**: its reads (section 4 for one table, `Problem::costed` for a
join), and what its conjuncts cost to evaluate (section 7; nothing until step 3). A sort,
a grouping and the outputs are not costed: every plan of a block makes the same ones.
Where the block stops early, its cost is cut:

| The block | Its cost |
| --- | --- |
| Under `EXISTS`, or with a `LIMIT` and no sort key, grouping or `DISTINCT` | Its cost times the rows it needs (1, or the window's end) over the rows it is estimated to give, and no more than its cost |
| A correlated quantified comparison | Its whole cost: where it stops is not known |
| Anything else | Its whole cost |

**The cost of a compound**: the sum of its arms'.

**A read whose block is run under `EXISTS`** has had its outputs and sort keys dropped
when it is estimated (`block::existing`); the estimate is made after.

## 6. Who reads an estimate

Built at step 2, with a gate.

- **A subquery in `FROM` that stays** has its estimate's rows as its length, where
  `derived_length` gave 1,000 (`UNCOUNTED_ROWS`), its `LIMIT` if less, 1 for a grouping
  with no key, and for a compound the sum of its arms' lengths. What stage 4 carried into
  it is then in its length: `(SELECT user_id, count(*) FROM orders WHERE user_id = 2
  GROUP BY user_id)` is one row, not 1,000.
- **A set** (`c IN (subquery)`, and a row set) is weighed as an `IN` of its subquery's
  estimated rows, and no more than the values of the subquery's item where that is a bare
  column; its made read is costed as that many ranges. `SET_VALUES` goes (assumption 2).
  The rule of the set, when the read opens, is unchanged: it reads the set's real size.
- **A conjunct that holds a correlated subquery** costs by it (section 7).
- **`EXPLAIN ESTIMATE`** (section 8).
- **The plans after this one, and stages 6 to 8** (section 14).

An uncorrelated scalar subquery, an `EXISTS` and a quantified comparison are weighed as
today (a value, a half, a quarter): their estimates are written by `EXPLAIN ESTIMATE` and
add their cost once to the block's.

## 7. What a subquery costs

Built at step 3, with a gate. Today a conjunct that runs a correlated subquery for each
row is weighed as a comparison is: a share and no cost.

- **A conjunct's cost** is the sum of the costs of one run of each correlated subquery it
  holds, found by a walk of its operands (`Bound::parts`, a loop). A conjunct that holds
  none costs nothing, as today: comparisons are not costed (assumption 5). An
  uncorrelated subquery runs once whatever the order, and costs its block once, in the
  block's estimate alone.
- **It is paid for each row that reaches the conjunct**: the rows its step gives, times
  the weight of each conjunct before it in its list, since the executor takes a filter's
  conjuncts in turn and stops at the first that is not TRUE.

| Where the conjunct is evaluated | The rows that reach it |
| --- | --- |
| The filter of a first table, or of a held table (evaluated once, when it is held) | The rows the read gathers |
| The filter of a looked-up table | Those, for each outer row |
| A joining conjunct | The rows the table gives for each outer row after its filter, for each outer row |
| A fill's `before` | The rows that reach the group |
| A fill's `after` | The rows that leave it |

- **`Problem::step` adds it to the step's cost**, so an order that brings fewer rows to
  the conjunct is cheaper, and the chooser finds it. The conjunct's share stays what it
  is, and its place is `join::places`' still.
- **A correlated subquery in a select item, a key or a sort key** costs a run for each
  row that reaches the block's tail, in the block's estimate. It moves no order: every
  order brings the same rows there.
- **The order of a filter's conjuncts is not changed.** Putting the cheapest first is
  section 14's.

## 8. `EXPLAIN ESTIMATE`

```text
EXPLAIN ESTIMATE SELECT * FROM users u JOIN orders o ON o.user_id = u.id WHERE u.age = 30

join
  search users AS u
    index users_age: age = 30
    ids: sorted
    estimate: 10 rows read (guessed), 10 kept, cost 260
  lookup orders AS o
    index orders_user, for each outer row: user_id = u.id
    estimate: for 10 outer rows, 1 rows read each (guessed), 1 kept, cost 1080
  estimate: 5 rows, cost 1340
output: ...

  by hand, from this plan's rules, for 100,000 users and 50,000 orders: an order's user
  is taken to be one of 100,000, so half a row a lookup, written rounded up
```

- **Grammar**: `ESTIMATE` is a contextual word after `EXPLAIN`.
  `Statement::Explain(Box<Statement>)` becomes `Statement::Explain { estimate: bool,
  statement: Box<Statement> }`, built by `explained` still, its frame holding one more
  flag. `EXPLAIN ESTIMATE EXPLAIN ...` does not parse, as `EXPLAIN EXPLAIN` does not.
- **The plan is the plan `EXPLAIN` gives**, with every block estimated. `Plan`'s flag
  becomes `Explain::{No, Plan, Estimate}`; `plan_with` sees through either form as it
  sees through `EXPLAIN` today.
- **The lines**: every line of `EXPLAIN`, and an `estimate:` line as the last line under
  each read (a `scan`, a `search`, a `lookup`, a `hold`), under each `join`, each
  `subquery <n>` and each compound. A read's says the rows read, where the number came
  from, the rows kept and the cost; a lookup's and a held table's say the outer rows
  too. A block's says its rows and its cost.
- **Where a number came from** is one word: `guessed` (a share or a length taken), or
  `unique` (one row a range). The plans after this one add `counted` and `statistics`.
- **Numbers** are written as whole numbers, rounded up, with no separator.
- **`EXPLAIN` alone is unchanged**, line for line.
- **A schema statement and a write** under `EXPLAIN ESTIMATE` give `EXPLAIN`'s lines, the
  read of an `UPDATE` or a `DELETE` with its `estimate:` line.
- **It runs nothing**, an uncorrelated subquery included, and reads what `create_plan`
  reads and a length for each block of one table.
- **The text is not promised**, as `EXPLAIN`'s is not.

## 9. What a statement gives

- **Its rows are what it gives today**, as a set with each row as often, and with an
  `ORDER BY` whose keys leave no tie, in the same sequence.
- **A join's order of loops can change** where it holds a subquery in `FROM` that stays,
  a compound, a set, or a conjunct with a correlated subquery. With no `ORDER BY` the
  sequence, the rows a `LIMIT` alone takes, a group's shown row and which error is raised
  follow the loops, as they do today (`docs/client/sql.md`, section 4, promises none).
- **Every other statement has the plan it has today.**

## 10. The stack

The gather is a function of its own, not inlined, a loop over the block's sources; the
cost of a read, a conjunct's cost and the estimate of a block are loops over lists of
their own. Nothing recurses over an expression: a conjunct's cost walks `Bound::parts`
with a list, and reads the estimate its subquery already holds. An `Estimate` is two
`f64`s, `Copy`, in the nodes and not in `Bound`.

`read_block`'s frame, under every level of subqueries, gains one flag. A block of one
table now calls `Tx::index_len` from under that recursion, as a join does today.

`depth` gains a phase after `explain_all`, in a function of its own: each shape under
`EXPLAIN ESTIMATE` through `execute`. `run_all`'s frame is not touched. Every step
measures on 448 KiB, 10 runs of 10, and stops if a shape that passes today fails.

## 11. Tests

**By hand** (`src/sql/tests/estimates.rs`):

- Section 4's table against `Problem`'s costs of today for `join_order`'s statements: the
  function cut out gives the numbers it gave.
- Section 5's tables, each row, by the estimate a plan holds, with lengths given: one
  table by a scan, by ranges, by a unique key; a join; a grouping by a unique column, by
  another, by an expression, with no key; a `HAVING`; a `DISTINCT`; a `LIMIT` with an
  offset; a compound of each kind with a `LIMIT`; the three rows of the cut for a block
  that stops early.
- Which blocks are estimated: a top block of one table reads nothing and holds
  `Estimate::NONE`; its subquery reads one length; under `EXPLAIN ESTIMATE` every block
  is.
- An `Estimate` equal to any other; a plan against its clone; the `Debug` form's last
  field.
- Section 6: a subquery in `FROM` that stays (a grouping, a `DISTINCT`, a `LIMIT`, a
  compound, one with a condition carried in), a set and a row set, each by the join
  order and the reads it gives against the plan with `Rewrites` and lengths that pin it;
  the rule of the set unchanged when the read opens, by `note`'s counts.
- Section 7's table, each row by `note::estimates`; an order of loops that moves for a
  correlated `EXISTS`; an uncorrelated one moving nothing; a subquery in a select item.
- `EXPLAIN ESTIMATE`: every line of section 8 whole, for a statement of each kind of
  node; `EXPLAIN` of the same statements as today; nothing read by id or walked, and no
  subquery run.

**The oracles there are** run every plan against the reference already; the plans that
move at steps 2 and 3 are held by them. `support::check_text` is called on the text of
`EXPLAIN ESTIMATE` too (no empty text, no line break in a line). `explain_round` is not
given it: its lines are not statements.

**`sqlparse`** (`sqlparse/tests/parse.rs`): `EXPLAIN ESTIMATE` by its tree before each
statement (`explain_before_each_statement` with the flag, `Statement` still 384 bytes),
`estimate` a name anywhere else, the errors with their spans, the stack test's queries
under `EXPLAIN ESTIMATE`.

**Script files**, in the folders there are (assumption 6):
`sqltests/explain/estimates.sqltest`, pinned with `@rows ordered`; the grammar's in
`sqltests/grammar/`.

**Edited expectations.** Step 1 moves no plan and edits three kinds of expectation, found
by a search today: `Statement::Explain`'s shape in the parser's tests; the two whole
`Debug` forms of a `Node::Query` in `tests/select.rs` (lines 162 and 181), which gain the
field (`tests/pipeline.rs`'s two are a `DropTable`'s and one form against another, and
stand); and the lengths `tests/block.rs` counts (lines 470 and 541), where a subquery of
one table now reads its length. Steps 2 and 3 move plans: a join that holds a subquery in
`FROM`, a compound or a set (`tests/join_order.rs`'s compound, `tests/sub_picking.rs`'s
sets by `SET_VALUES`, `tests/derived.rs`, `sqltests/explain/subqueries.sqltest`), and one
with a correlated subquery in a conjunct. Each step lists every expectation it edited
with the rule that moved it; an edit no rule accounts for stops the step.

**Deliberate breaks**, each made, seen to fail a named test, and put back (step 4):

| Break | Fails |
| --- | --- |
| The cost of a read's rows not capped at the table's length | `estimates`; `join_order` |
| A top block of one table estimated | `join_order`, the lengths a plan reads |
| A subquery's block not estimated | `estimates`, a `NONE` read |
| An `Estimate` compared by its numbers | `estimates`, a plan against its clone made with other lengths |
| The `LIMIT` not cutting an estimate's rows | `estimates` |
| A grouping with no key given its rows | `estimates` |
| A block under `EXISTS` costed whole | `estimates` |
| A subquery in `FROM` that stays taken as 1,000 rows | `estimates`; `join_order` |
| A set weighed as ten values | `estimates`; `sub_picking` |
| A correlated subquery's cost left out of a step | `estimates` |
| An uncorrelated subquery's cost paid for each row | `estimates` |
| A conjunct paid for by rows an earlier conjunct refuses | `estimates` |
| `EXPLAIN` writing an `estimate:` line | `explain`; `sqltests/explain/` |
| `EXPLAIN ESTIMATE` running an uncorrelated subquery | `estimates`, `note`'s runs |

## 12. Documentation

- **`docs/client/sql.md`**: its opening and section 3, the calls (`EXPLAIN ESTIMATE`
  through `execute`; what `create_plan` reads); section 4: the joins (the estimate's
  numbers, and that a conjunct with a correlated subquery costs a run a row), the
  subqueries (a set's size, a subquery in `FROM`'s length, a compound's), "`EXPLAIN`"
  (`EXPLAIN ESTIMATE` and its lines); the table of what decides each read
  (`SET_VALUES`); section 9, the list of what it does not do (the numbers in an
  `EXPLAIN`, an estimate of a compound's rows and of a subquery that stays, what a
  subquery costs come off; what section 14 leaves goes on). Each new claim is run as
  `.claude/rules/client-guide.md` says.
- **`docs/sqlparse.md`**: `EXPLAIN ESTIMATE`, the contextual word.
- **`.claude/rules/sql.md`**: this plan among its plans; lines for `plan/numbers.rs` and
  `plan/estimate.rs`; the lines of `plan/choose.rs`, `plan/block.rs`, `plan.rs`
  (`Estimate`, `Plan`'s flag), `explain.rs`; the tests; "Adding a form of expression"
  (its share, and its operands in `parts!` serving a conjunct's cost); the stack.
- **`.claude/rules/sqlparse.md`**, **`client-guide.md`** (the row of its table for `sql`).
- **`AGENTS.md`**: the plan out of "Plans not built yet"; the Architecture list's line
  for the SQL layer.
- **`docs/remaining_work.md`**: its opening and section 1; section 3, the gates; section
  8's stage 5, and of its points "What a subquery costs is not weighed", "An estimate of
  a compound's rows", the estimate of a subquery that stays (stage 4's leftover) and the
  numbers in an `EXPLAIN`, built or left.

## 13. Build order

**Before step 1, the counts plan's steps 1 and 2** (your decision, 28 November 2026):
`Tx::index_count`, and the measurement of `WALK_FACTOR`, `BY_ID`, `SEARCH` and a count on
the laptop server, with its gate. They rest on nothing of this plan. Built first, the
two gates below show plans moved under the constants as measured and set; built after,
a constant you change at that gate could move the same plans again, and they would be
pinned twice. This plan's steps then come, and the counts plan's steps 3 to 8 after
them.

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo fmt`.
No step makes a commit. Each step that touches the planner measures `depth` on 448 KiB,
10 runs of 10.

1. **The numbers kept in a plan, and `EXPLAIN ESTIMATE`.** `Numbers` and the gather;
   the cost of a read as one function; `Estimate` in the nodes; `plan/estimate.rs` with
   section 5; the flag down `read_block`; the parser's `ESTIMATE`; `explain.rs`'s lines.
   Nothing reads an estimate but the text.
   - Tests: `estimates`, for sections 4, 5 and 8; `sqlparse`'s; the script file.
   - Done when: the checks pass, no plan moved and no text of an `EXPLAIN` changed, and
     the expectations edited are those section 11 names for this step, each listed.
2. **The estimate used.** Section 6; `derived_length` and `SET_VALUES` go.
   - Tests: `estimates`; `join_order`; `sub_picking`; the oracles.
   - Done when: every edited expectation is listed with its rule. **Gate:** every plan of
     the suite that moved, with the numbers on each side, for you to keep or to change
     the rule.
3. **What a subquery costs.** Section 7.
   - Tests: `estimates`; `sub_oracle`; `join_oracle`.
   - Done when: as step 2. **Gate:** as step 2.
4. **The stack and the deliberate breaks.** Section 10's phase; every break of section
   11.
   - Done when: `depth` passes on the 1 MiB it runs on and on 448 KiB, 10 runs of 10,
     every shape that passes today; every break was made and put back, each file then
     compared with a copy made before.
5. **The guide, the rules files and the tidy-up.** Section 12.

Step 2 and step 3 each rest on step 1 alone; either can be left out.

**What the two gates show, and do not.** Each lists the plans of the suite that moved,
on tables of a few rows, where the guesses are at their worst. Neither is a measurement:
this plan has no run on the laptop server. Its two rules are timed there with the counts
plan's choices (that plan's section 9, part two: a set at the edge of its rule, and a
correlated subquery placed early and late in a join), and that plan's last gate can send
either rule back (assumption 12).

## 14. Later, and not part of this plan

**The two plans after this one.** `docs/sql-counts-plan.md` puts counts in the `Numbers`,
hands section 4's function a count in place of a share, and picks an index by its cost.
`docs/sql-statistics-plan.md` puts statistics there, and replaces `Problem::values`'
guess. Each adds its word to an `estimate:` line.

**What stages 6 to 8 call.** Stage 6 (subqueries made joins) weighs a subquery left as it
is against the join by `Estimate::cost` and section 7's rows that reach it. Stage 7 (an
order read, not sorted) reads the rows a `LIMIT` stops at. Stage 8 (new reads) costs each
new read by section 4's function.

Of what `docs/remaining_work.md` gives stage 5 or tags with it, and this plan leaves:

- **The cheapest conjunct first** in a filter ("A filter's conjuncts are evaluated as
  written"): section 7 gives a conjunct its cost; the order evaluated is the open
  question of section 8 there, and changes which error a statement raises.
- **A merge into a block run for each row** (stage 4's leftover): the estimate of the
  subquery kept is now there; the estimate of the merged block against it, and the rule,
  are stage 6's.
- **`EXPLAIN ANALYZE`**: the statement run, each line with what it read beside what was
  estimated. `exec::note`'s counts are test-only still.

And what this plan's own rules stop short of:

- **The rows two arms of a `UNION` share**, and the groups of a key that is no bare
  column.
- **A sort's cost**, and a grouping's.
- **Where a correlated quantified comparison stops.**
- **An uncorrelated `EXISTS` weighed by its rows**: TRUE for every row where its block is
  estimated to give one.
- **A cost for every form of expression**, a comparison's and a function's among them.
- **The numbers as columns**, for a tool to read.

## 15. What I checked

**Read:** `AGENTS.md`; `docs/remaining_work.md`, its opening, sections 1 to 3, section 5's
SQL entries, section 6 and section 8 whole; `.claude/rules/sql.md`, `sqlparse.md`,
`client-guide.md` and `load-tool.md`, whole; `docs/sql-from-merge-plan.md`, to its section
2 and from its section 10 to its assumptions, for the form of a plan;
`docs/sql-joins-plan.md`, section 10; `docs/sql-subqueries-plan.md`, sections 9 and 10;
`docs/sql-explain-plan.md`, section 15; in `src/sql/`, whole: `plan/choose.rs`,
`plan/order.rs`; in part: `plan/index.rs` (`pick_at`, `made_pick`, `Rank`, `ranges`,
`shape`, `Looked`, `look_up`, `best`), `plan/join.rs` (`read` from the choice of the
loops, `steps`), `plan/block.rs` (`one`), `exec.rs` (its opening, `read_index`, `by_id`,
`walk`, `note`), `tests/join_order.rs` (`the_lengths_a_plan_reads`).

**Run**, 28 November 2026:

- `git log -1 --format=%h` gave `240f101`. The `sql` binary in `target/debug/`, built
  that day at 20:39 and not rebuilt, on a scratch database: `users (id INTEGER PRIMARY
  KEY, name TEXT, age INTEGER, city TEXT)` with an index on `age` and one on `city`,
  `orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, total INTEGER, at INTEGER)`
  with one on `(user_id, at)`, four and six rows. `EXPLAIN` gave:
  - The opening's statement: `search users AS u`, `index users_age: age = 30`, `filter:
    EXISTS (subquery 0)`, `subquery 0, run for each row`, `scan orders AS o`, `filter:
    total = outer(id)`.
  - The same `EXISTS` in a join's `WHERE` (`FROM orders o JOIN users u ON u.age =
    o.total`): `scan orders AS o`, then `hold users AS u` with the `EXISTS` its filter.
  - `id IN (SELECT user_id FROM orders)`: `index users_pkey, made when the read opens`,
    and the `IN` kept in the filter.
  - A grouping in `FROM` joined to `users`: `scan users AS u`, then `hold (subquery 0) AS
    t`, `subquery 0, in FROM, run once and held`.
  - A join on `o.user_id = u.id` under `u.age = 30`: `search users` by `users_age`, `hold
    orders` (on these few rows; section 8's lines are for the lengths it names).
- Searches: `Statement::Explain(Box<Statement>)` and `explained` in `sqlparse/src/`; four
  whole-form `assert_eq!` of a `Debug` form in `src/sql/tests/`, opened: two of a
  `Node::Query` (`select.rs`), one of a `DropTable` and one of two forms against each
  other (`pipeline.rs`); 42 patterns of `Node::Query {` and none of `Step {`;
  `note::lengths()` asserted in `join_order.rs` and twice in `block.rs`.

Nothing was compiled for this plan.

**Not checked:**

- **That a block of one table can be weighed by a `Problem` of one source**: `share_of`
  makes one for the tests; that `weight`'s family and class rules give 1 for nothing
  there was read, not run.
- **Where the read half has a read's answered conjuncts in hand.** `conditions::picked`
  gives the access and the filter left; that the estimate can tell which conjuncts the
  ranges answered (those not in the filter, less the inferred ones only a read takes)
  without `pick_at` returning more was not read: `plan/conditions.rs` was not opened.
- **`explain.rs`**, `plan/union.rs`, `plan/group.rs`, `exec/`: not read for this plan.
  Where an `estimate:` line goes in the `Writer`, and that a compound's node has a place
  for one, are from the rules file.
- **Every test that compares two plans with `==`.** An `Estimate` equal to any other is
  meant to keep them; none was read for it.
- **The tests that cut a `Debug` form** (by `contains` or a split): a field added last is
  meant to leave them; the 61 files that format one were not read. And what
  `tests/block.rs` counts at lines 470 and 541: the assertions were found, their
  statements not read.
- **Which plans of the suite move at steps 2 and 3**: found by a search for a subquery in
  `FROM`, a set and a correlated subquery in the tests, not by a run.
- **The cut for a block that stops early**: the rule is mine; the subqueries plan's step
  7 measured a correlated `EXISTS` cheaper than the join, and nothing more exact.
- **`Statement`'s size with the flag**: taken to stay 384 bytes, the flag beside a box.
- **The stack**: nothing was built.
- **Every `estimate:` line and every number in this plan**: by hand.
- **PostgreSQL's `EXPLAIN (COSTS)`** (assumption 1): from memory, not looked up.

## Assumptions

**Decided by you**, 28 November 2026, each put with its other choices:

- **Three plans for the stage**, written and built in the order this one, the count, the
  statistics. The plan as first written was one, in three parts.
- **The counts plan's steps 1 and 2 are built before this plan's step 1** (section 13),
  at my suggestion: the count, and the constants measured and set, so that this plan's
  gates show plans moved under them.

1. **The numbers are written by `EXPLAIN ESTIMATE`, and `EXPLAIN` is unchanged.**
   Confirmed as written. *The other choices were:* the numbers in every `EXPLAIN`, every
   pinned text then holding numbers that move with the data and the constants; or
   `EXPLAIN (COSTS) ...`, as I recall PostgreSQL spells an option (not looked up).

**Mine.** Each has its other choice. Assumptions 2, 3 and 12 were put to you on 28
November 2026 and confirmed. The rest, 4 to 11, you approved together as written the
same day, at your word and without their being put one by one.

2. **`SET_VALUES` goes**, a set sized by its subquery's estimate. You kept it at the
   subqueries plan's step 7 gate to revisit with this work. **Confirmed by you as
   written**, 28 November 2026, put with an example. *The other choice was:* kept as the
   size where the estimate rests on guesses alone.
3. **A subquery's block is always estimated; a statement's own top block only under
   `EXPLAIN ESTIMATE`.** **Confirmed by you as written**, 28 November 2026, after you
   asked for each choice's gains and costs: this one keeps a plain statement of one table
   reading nothing when planned, at the price of a flag passed down the read half and an
   empty estimate nothing may read. *The other choice was:* every block, one rule and no
   flag, a length read at every `execute` for every table a statement names (a cost not
   measured).
4. **An `Estimate` is equal to any other**, and is in the `Debug` form, last. *Other
   choices:* compared by its numbers; or kept beside the plan, outside `Node`.
5. **Comparisons are not costed**, only correlated subqueries. *Other choice:* a cost
   for every form, for the order of a filter's conjuncts later.
6. **The script tests go in the folders there are**: `sqltests/explain/` and
   `sqltests/grammar/`. *Other choice:* a folder of their own, `sqltests/estimates/`.
7. **A block that stops early is costed by the share of its rows it needs** (section 5).
   *Other choice:* its whole cost, until a measurement gives the rule.
8. **A plain `UNION`'s rows are the sum of its arms'**, an upper bound. *Other choice:*
   the largest arm's, a lower one.
9. **An uncorrelated `EXISTS`, scalar subquery and quantified comparison keep today's
   shares** (section 6). *Other choice:* weighed by their estimates here.
10. **This plan reads no new number**: counts and statistics are the plans after it.
    *Other choice:* the count of a range built here, before the estimate is used.
11. **What is left** is section 14's list. *Other choice:* any of it built here.
12. **This plan's rules are not measured here**: its gates list moved plans, and the
    counts plan's step 6 times a set and a correlated subquery on the laptop server.
    **Confirmed by you as written**, 28 November 2026. *The other choice was:* a
    measurement step of this plan's own, after step 3, on tables of 100,000 rows, before
    the counts plan is begun.

## Implementation notes

**Before step 1** (28 November 2026): the counts plan's steps 1 and 2 were built first, as
section 13 has it (`tables::Tx::index_count`; the load tool's `sql-costs`, run on the
laptop server; that plan's Implementation notes). Its gate was asked once this plan's step
1, which moves no plan, was built, and decided before step 2: `WALK_FACTOR` 64 and `BY_ID`
the same number, `SEARCH` 100. So this plan's gates show plans moved under the constants
as set. SQLite was not needed: nothing here is a question of semantics.

**Step 1** (the numbers kept in a plan, and `EXPLAIN ESTIMATE`).

- `sqlparse`: `Statement::Explain { estimate, statement }`; `ESTIMATE` a contextual word
  eaten by `parse_statement` right after `EXPLAIN`, a second flag in its frame, and the
  statement boxed by `explained(statement, estimate)`, not inlined. Tests:
  `explain_before_each_statement` with the flag under three spellings (`Statement` still
  384 bytes), `explain_estimate_errors`, `estimate_is_a_name_elsewhere`, and the stack
  test's queries held a fifth time, under `EXPLAIN ESTIMATE` (10 runs on 448 KiB pass).
  `docs/sqlparse.md` has the word.
- `plan.rs`: `Plan(Node, Explain)`, `Explain::{No, Plan, Estimate}`, its `Debug` form
  `ExplainEstimate(...)`; `Cx::estimate`, set under `EXPLAIN ESTIMATE`; and
  `Choices::estimates()`, false for the reference and for an order and reads given with no
  lengths (section 3's table). `block::read`, `read_compound` and `read_block` pass
  `estimated` beside `once`; `finish_all` reads every subquery with it set.
- `plan/numbers.rs`: `Numbers` and `gather`, `choose::lengths` moved there whole, with
  `derived_length`.
- `plan/choose.rs`: `read_cost(length, ranges, rows)` (a scan where `ranges` is `None`) and
  `gathered(length, answered, ranges, unique)`, the one function of section 4, which
  `ranges_cost` calls: the join's numbers are what they were (`join_order`'s
  `note::estimates` unchanged). `Guess` (the sources, starts, lengths and collations:
  `values`, `share`, `length`), cut out of `Problem`, which holds one, so that a block of
  one source makes its own and weighs its conjuncts as a join does (section 5). `Costed`
  gains the rows a step's read gathers, whether they are one a range and whether it is read
  for each outer row; `costed_as(order, reads)` gives each step with the outer rows that
  reach it and the rows after the last table, the reads a test gives forced (`step`'s
  `force`), and `costed` is it.
- `plan/estimate.rs`: section 5 as written, but where these notes say.
- `index::Picked` gains `reach` (`Reach`: the places of the conjuncts its ranges answer,
  its ranges, a unique whole key, a made read's set) and `read`; `conditions::picked` is
  given a `Guess` where its block is estimated and makes the read's estimate there, where
  the rewritten conjuncts, their families (which `rewritten` now gives, a copy's the place
  of what it copies) and what the pick answered are all in hand. Section 15's open
  question ("where the read half has a read's answered conjuncts in hand") is settled so:
  the pick says which places it answered.
- `block::one` gathers its source's length where estimated (one `index_len`, or the
  length a test gives) and estimates the block: the read's rows and cost, the rows kept by
  every conjunct the read answers and leaves, the tail by section 5's table; a scan that
  `order::access` replaces by an index read whole for the order is costed as that read.
  `join::read` estimates its loops as read (`costed_as`) and gives each `Step` its
  `Stepped`. `write.rs`'s `read` estimates an `UPDATE`'s and a `DELETE`'s read under
  `EXPLAIN ESTIMATE` (section 8 asks for their line, so `Node::Update` and `Node::Delete`
  hold an estimate too, which section 2 did not list).
- `explain.rs`: `lines(node, estimates)` and `result(node, estimates)`; the `estimate:`
  lines as section 8 has them. Where the plan left the words open: a read of one source
  says `<r> rows read (<from>), <k> kept, cost <c>`, `<k>` being the rows its block gives
  (after its tail), as the opening's example has it; a later step of a join
  `for <o> outer rows, <r> rows read each (<from>), <k> kept, cost <c>` where it is looked
  up or held past the budget, and `... <r> rows held (<from>) ...` where it is held; a
  `join` and a compound `<n> rows, cost <c>`. A schema statement has none, nor a block
  not estimated.
- **The order of `existing` and the estimate**: a block under `EXISTS` is estimated when
  it is read, with its select items (`proofs::unread` drops its sort keys and a
  `DISTINCT` before the read, not its items), so `estimate::under_exists` runs before
  `block::existing` and takes out what `existing` then drops, each correlated subquery of
  an item, and of a sort key where no window is, a run for each row given, before the cut.
  Section 5 has the estimate made after `existing`; this gives the same number for a block
  of one source or a join. A compound's arms keep what their items cost (found by the
  review of this build, after step 4).
- Tests: `estimates` (`a_read_costs_one_function`, `one_table`, `the_tail`, `a_join`,
  `compounds`, `a_block_that_stops_early`, `which_blocks_are_estimated`,
  `an_estimate_equals_any_other`, `explain_estimate_lines`,
  `explain_estimate_runs_nothing`), every number by hand from the rules and checked as it
  first ran; `support::check_text` also writes each plan with its numbers: the same lines
  and an `estimate:` line of whole numbers, which every oracle's plans now meet;
  `sqltests/explain/estimates.sqltest` (5 tests, blessed and read line by line) and two
  tests in `sqltests/grammar/statements.sqltest`.
- **Edited expectations**, more than section 11 named: the whole `Debug` forms of a plan in
  `tests/select.rs` (2, as named), and in `delete.rs` (3), `update.rs` (3), `limit.rs`,
  `order.rs`, `group.rs` and `insert.rs` (one each), which compare the form whole or by its
  end through a helper the plan's search for `assert_eq!` of a `Debug` form did not find:
  each gained `estimate: NONE`, its new last field, and nothing else. The two lengths
  `tests/block.rs` counts did not change: both subqueries there are joins, which read
  their lengths already. Mechanical: `explain::lines` and `result` take the flag
  (`support`, `block`, `explain`, `explain_round`), `Plan(.., Explain::No)` for `false`
  (`join_oracle`, `oracle`, `sub_picking`), and `join_order`'s compound test reads its
  lengths through `numbers::gather`. No plan moved; no text of an `EXPLAIN` changed. The
  checks passed, 1,290 tests.

**Step 2** (the estimate used). A subquery in `FROM` is as long as its estimate's rows,
rounded up, in `numbers::gather`; where its plan holds none (the reference)
`derived_length`, the old rule. `Estimate` gains a third number, `values`: how many values
its first result column holds, its rows and no more than the column's values where it is
a bare column of the block's row (a compound's, its arms' summed), which is a set's size
(`estimate::set_size`); a row set's is its rows (`row_set_size`). `Guess::share` weighs `c
IN (subquery)` and a row set by them, and a made read is costed as that many ranges, in a
join (`ranges_cost`) and on one table (`conditions::estimated`, from `Reach`'s set).
`SET_VALUES` is gone. **A departure**: a set whose subquery is not estimated, in the
reference alone (whose blocks never are, section 3), is weighed as ten values
(`estimate::UNESTIMATED_SET`): the reference orders its loops by the estimate all the same,
and some number must stand there.

**The gate.** Two plans of the suite moved, each by section 6's rule for a subquery in
`FROM` (by the loops' cost the estimate settled on, `note::estimates`, worked again
through `EXPLAIN ESTIMATE` under each rule):

| Where | Before | After |
| --- | --- | --- |
| `sqltests/explain/subqueries.sqltest`, `carried-in`: `t JOIN (SELECT k, count(*) AS n FROM u GROUP BY k) d ON d.k = t.a WHERE t.a = 2` | `d` first, 1,000 rows guessed, 10 kept by the inferred `d.k = 2`; `t` held; 1,008 | `d` is one row (`u` has two, `k` one value); `t` first (2 rows), `d` held; 3.6, a tie with `d` first, to the order written. The inferred `d.k = 2` is gone from `d`'s filter: `t.a = 2` at a table read before implies it |
| `tests/from.rs`, `conditions_carried_in`: `users u JOIN (SELECT user_id, count(*) AS n FROM orders GROUP BY user_id) t ON t.user_id = u.id WHERE t.user_id = 2` | `t` first, 1,000 rows guessed, 10 kept; `users` held through `users_pkey: id = 2`, the condition inferred from what was carried; 1,120 | `t` is one row; `users` looked up by its key for its one outer row, 105 against the held read's 105.3; 106 |

The first was blessed again. The second's assertion was of the inferred condition read
through `users`' key: it now asserts the chosen plan's lookup and asserts that line under
the order written. The estimate's own expectations of step 1 that held a subquery in
`FROM` (`estimates`' `explain_estimate_lines`, `estimates.sqltest`'s `subqueries`) were
edited by the same rule. Nothing else moved: `sub_picking`'s sets, which section 11 expected
to, pin what the executor reads, not the plan's choice; and `join_order`'s compound in
`FROM` is of tables with no index, `UNCOUNTED_ROWS` each, so its estimate is the old sum.
Found beside the gate: the opening's claim that `(SELECT user_id, count(*) FROM orders
WHERE user_id = 2 GROUP BY user_id)` is one row does not follow from section 5's rules,
which give the fewer of the rows read and the key's values; a key held to one value by the
`WHERE` counted as one group is left (`docs/client/sql.md`, section 9). Tests:
`a_subquery_in_from_sized_by_its_estimate` and `a_set_sized_by_its_estimate`, the latter
with the rule of the set at run time by `note`'s counts. **Kept as built**, your decision of
28 November 2026.

**Step 3** (what a subquery costs). `estimate::subquery_costs` (one run of each correlated,
or uncorrelated, subquery a list of expressions holds, once by number, a walk of
`Bound::parts` with a list of its own, a row subquery's columns one run), `conjunct_cost`,
and `evaluated` (each conjunct's cost for the rows the conjuncts before it in its list
keep). `Problem` holds each conjunct's cost and whether any is not 0 (`costly`), and
`step` adds the runs: a first table's filter, and a held table's own filter once, on the
rows the read gathers; a held table's joining conjuncts on the rows it gives each outer
row, for each outer row; one held past the budget its filter for each outer row; a
looked-up table its filter on each lookup's rows and its joining conjuncts on those it
keeps, for each outer row. A fill's `before` and `after` are costed in `costed_as` on the
rows that reach and leave the group. On one table, `conditions::estimated` costs the
filter's conjuncts in their order. The tail's correlated subqueries are costed in
`estimate::block` (a key or an aggregate's argument for each row grouped, a `HAVING` for
each group, a sort key for each row sorted, a select item for each row given, each row a
`DISTINCT` compares); and a block that runs once a statement adds its uncorrelated
subqueries' runs, once each. **Departures**: a fill's costs are in the estimate of the
loops chosen, not in the search for them, which weighs a step at a time; an uncorrelated
subquery inside a block run for each row is in no block's cost (it runs once a statement,
and the block's cost is a run's); a subquery in `FROM`'s own run is in no cost.

**The gate.** No plan of the suite moved. Three estimates of this plan's own tests
changed by the rule: `explain_estimate_lines`' correlated `EXISTS` at `p` (4 rows, a run
costing 4: cost 4 to 20), `a_set_sized_by_its_estimate`'s blocks (the set's subquery's scan
of 200 rows once), and `estimates.sqltest`'s `EXISTS` (104 to 108). Tests:
`what_a_subquery_costs_where_it_is_evaluated` (each row of section 7's table by
`note::estimates`, the conjuncts before one refusing rows, an uncorrelated one costing
nothing there) and `an_order_chosen_with_a_subquery_in_mind` (a correlated `EXISTS` moving
the loops from `a` first, 22,510 with its runs and 2,510 without, to `b` first and `a`
looked up, 9,410 and 7,410; the uncorrelated one not; a select item's runs, and under a
`LIMIT` the window's alone). **Kept as built**, your decision of 28 November 2026, with
step 2's gate.

**Step 4** (the stack and the deliberate breaks). `depth` gains `estimate_all`, after
`explain_all`, a function of its own: each shape under `EXPLAIN ESTIMATE` through
`execute`. `SQL_DEPTH_TRACE` now prints each shape's name too. **The measurement stopped
the step once**: built as section 5 has it, the estimate's numbers inline in the nodes
(`Node` 424 bytes), "an alias of a chain of ALL in a WHERE's chain"
overflowed on 448 KiB in the `clone` phase (1 run of 3, then 3 of 6), where a copy of
`240f101` built beside it passed 10 of 10: the derived `Clone` holds a node at every
level of the 127 subqueries. The numbers moved into `estimate::Note`, boxed (`Node` 392
bytes), with the rows a read gathers inside it, so that a node holds one word for them; a
`Union` keeps its `Estimate` inline, being boxed itself, and a `Step` its `Stepped`, in a
`Vec`. That passed 68 runs of 70 on 448 KiB (every shape but the known one, "an alias of a
chain of `+` in an ON's chain", left out of every measurement here), where the copy of
`240f101` passed 30 of 30; the two failures were not traced, and the trace of a shape's
name, first put in `run_all`'s frame, had moved to a function of its own, not inlined
(`trace_shape`), for the last 30. So `Node::Query`'s and `Node::Join`'s `group` is boxed
too (`Option<Box<Group>>`, its `Debug` form unchanged): some 128 bytes inline, held at every
level as the note was. `Node` is 272 bytes, less than at `240f101`, and `depth` passed
50 runs of 50 on 448 KiB, and on 1 MiB. Neither box changes a plan or a number.

The deliberate breaks, each made, its tests run, the file put back byte for byte and
touched (a script, kept out of the repository):

| Break | Failed | The plan named |
| --- | --- | --- |
| A read's rows not capped at the table's length | `estimates` (6 tests) | `join_order` too, which passed: its lengths keep the rows under the length |
| A top block of one table estimated | `join_order::the_lengths_a_plan_reads`; `estimates` | as named |
| A subquery's block not estimated | `estimates` (6) | as named |
| An `Estimate` compared by its numbers, and a `Note` (which nodes compare through) | `estimates::an_estimate_equals_any_other`, each, the second by a plan made with other lengths | as named |
| The `LIMIT` not cutting an estimate's rows | `estimates` (5) | as named |
| A grouping with no key given its rows | `estimates` (3) | as named |
| A block under `EXISTS` costed whole | `estimates` (4) | as named |
| A subquery in `FROM` taken as 1,000 rows | `estimates` (2); `from::conditions_carried_in` | `join_order` too, which passed (its compound's arms are 1,000 rows each either way) |
| A set weighed as ten values | `estimates::a_set_sized_by_its_estimate` | `sub_picking` too, which passed (it pins the executor's reads) |
| A correlated subquery's cost left out of a step | `estimates` (2) | as named |
| An uncorrelated subquery's cost paid for each row | `estimates` (3) | as named |
| A conjunct paid for by rows an earlier conjunct refuses | `estimates::what_a_subquery_costs_where_it_is_evaluated` | as named |
| `EXPLAIN` writing an `estimate:` line | `explain` (4); `sqltests/explain/` | as named |
| `EXPLAIN ESTIMATE` running its statement | `estimates::explain_estimate_runs_nothing` | as named |

**Step 5** (the guide, the rules files and the tidy-up). `docs/client/sql.md`: the opening,
section 3 (`execute` and `EXPLAIN ESTIMATE`; what `create_plan` reads: lengths, and no
longer "no index opened", which a join's lengths had already made untrue), section 4 (the
joins' estimate with a subquery's runs and a subquery in `FROM`'s length; a subquery's
cost; a compound's length; a set's size; `EXPLAIN ESTIMATE` and its lines, with section
8's example under `BY_ID` 64), section 9 (what was built off the list, section 14's
leftovers on it), and the note that these claims were not run as snippets: the tests above
hold every line and number; `introduction.md` section 4. `docs/sqlparse.md`;
`.claude/rules/sql.md` (this plan among its plans, `plan/numbers.rs` and
`plan/estimate.rs`, the lines of `plan.rs`, `block.rs`, `choose.rs`, `conditions.rs`,
`index.rs`, `join.rs`, `explain.rs` and `exec.rs`, the tests, adding a form of expression,
`depth`'s trace), `sqlparse.md`, `client-guide.md`, `sqltest.md`; `AGENTS.md`;
`docs/remaining_work.md` (its opening, sections 1 and 3, section 6's files on the laptop
server, section 8's stage 5 and its points, built or left). The files touched were put
back to CRLF after `cargo fmt`. `cargo test`, `cargo clippy --all-targets -- -D warnings`
and `cargo fmt --check` pass: 1,294 tests of `db`, 128 of `sqlparse`.


**After the review** (29 November 2026, at your word: a review of the session's work by a
second agent, its five findings fixed).

- **A scan the order's index takes the place of lost its filter's cost**: `block::one`
  and `write.rs`'s `read` set the read's cost to the index read whole, so a correlated
  subquery in the filter was paid for nowhere (`SELECT * FROM u WHERE EXISTS (...)` cost
  3,405 on the reviewer's tables, and 228 with `ORDER BY age LIMIT 5`); a subquery of that
  shape was under-costed in the block around it. `estimate::Read::through_whole_index`
  moves the read's cost from the scan's to the index's and keeps the filter's.
- **An `UPDATE`'s assignments were costed nowhere**: `write.rs`'s `read` is given the
  `SET`'s values; an uncorrelated subquery in one costs its run once, a correlated one a
  run for each row written (`block::write_estimate`'s `per_row`).
- **A NaN in an `estimate:` line was written `0`**, which `support::check_text` could not
  tell: `explain::number` refuses a number that is not finite and at least 0 in a debug
  build, so every test that writes a plan's text with its numbers would find one. None was
  found.
- **The lengths a test gives reached a subquery in `FROM`**, read with the choices of the
  block it stands in, so a block of one table took the first of them for its own:
  `block::read_derived`, not inlined, reads it with the lengths left out. Only a test gives
  lengths.
- **`sql-costs` measured its cached counts with a cache warmed by thousands of earlier
  keys, and read the crossing's ids by id before walking them**: each cached call now runs
  in a transaction of its own, begun untimed, its cache empty as a plan's first count finds
  it; and each read of the crossing follows a whole walk, not timed, so that both start
  from the same blocks. Run again on the laptop server: the cached counts dearer, by id
  some 5% dearer against the walk at 100,000 rows, and `WALK_FACTOR` 64 standing (the
  counts plan's notes, "Measured again after the review").
- Tests: `what_the_review_found` (the three estimates and the lengths of a subquery in
  `FROM`) and `a_nan_in_an_estimate_line_is_refused`; each failed with its fix undone, and
  passed with it. No other expectation changed, and no plan moved.

**After the verification** (29 November 2026, at your word: the review's fixes verified by
a third agent, its five findings fixed).

- **`sql-costs`' cached lines timed a check of the schema**: a transaction's first call
  reads and checks its table's schema, which the uncached lines, a round in one
  transaction, paid once, and a plan's count never pays. Each cached call now reads the
  index's length untimed first (`fresh`), as a plan's gather does. Run again on the laptop
  server: an INTEGER count with the cache costs 3 to 8 rows walked more than without it at
  100,000 rows, not 20, and the rest as before (the counts plan's notes).
- **A NaN made in an estimate could pass for a block not estimated**, NaN being that
  mark: a NaN in a block's rows made `Note::of` give `Note::NONE`, and a step's or a
  read's cost its `NONE`, so its line was dropped unseen. Every number is now
  `estimate::sound` where it is made (`Note::of`, `Note::joined`, `Stepped::sound`,
  `Read::sound`, `compound`, `under_exists`, `through_whole_index`): a NaN or a number below
  0 refused in a debug build. **And a statement could make an infinity**: a join of 110
  tables of 1,000 rows (1,000^110 is past an `f64`), which `EXPLAIN ESTIMATE` refused in a
  debug build. Each number is held to `estimate::MOST`, 10^18, and the loops' search and
  `costed_as` hold their rows and costs to it, so that a table that keeps none of what
  reaches it gives 0, not an infinity times 0, a NaN.
- **`read_derived` took the lengths out of the choices**, and so changed what they say of
  the blocks inside a subquery in `FROM`: under an order, reads and lengths given its
  block was no longer estimated, and under lengths alone a subquery in `FROM` inside it
  was merged. Now the choices go in whole and `Cx::in_from` says their lengths are not the
  block's own (`Cx::lengths`, the one place a given length is taken), and a join inside
  reads its own lengths where it is estimated, whatever order and reads are given. A given
  order still reaches a subquery in `FROM`, as it has since the from-merge plan, so a test
  that gives one its join does not allow fails there; that is left as it was.
- **A compound's sort keys were costed nowhere**: `estimate::compound` adds a run of each
  correlated subquery of its keys for each row sorted, every row of its arms, and each
  uncorrelated one once where the compound runs once. Under `EXISTS`, which drops a
  compound's keys, its estimate is made again with none.
- **An uncorrelated subquery inside a correlated one was in no cost** (a departure of
  step 4, above): `estimate::subquery_costs`' uncorrelated walk enters each correlated
  subquery's plan (`block::node_parts`), at any depth, and adds each uncorrelated one it
  finds once. It enters no uncorrelated one, whose cost holds its own, and no subquery in
  `FROM`, whose run was still in no cost (step 4's other departure; costed after, below).
- Tests: `what_the_verification_found` (a compound's keys, under `EXISTS` too; an
  uncorrelated subquery one and two correlated levels down, and one inside a subquery in
  `FROM` left out; the choices inside a subquery in `FROM`, for a block of one table and a
  join), `a_join_of_many_tables_holds_its_numbers`, `a_nan_made_in_an_estimate_is_refused`
  and `a_nan_made_in_a_step_is_refused`. Eleven deliberate breaks, each failing its test,
  the file put back after. No other expectation changed, and no plan moved. `depth`
  passes 10 runs on 448 KiB, every shape but the known one; the checks passed, 1,300
  tests.

**A subquery in `FROM`'s run** (29 November 2026, at your word, after the verification:
step 4's other departure, which changed no plan choice, only the numbers, taken back).
A subquery in `FROM` is run once a statement and its rows held (`Runner::derived`), and
its run, which was in no cost, is paid once: `estimate::derived_costs`, added where a
block of one source or a join runs once (`block::one`, `join::read`), and by the walk of
`subquery_costs` for one inside a correlated subquery. `Estimate` gains `once`, what is
paid once a statement however few rows are wanted (an uncorrelated subquery's run and a
subquery in `FROM`'s, added by `Estimate::pay_once`), which `under_exists` and a
compound's `LIMIT` now leave whole: before, a block under `EXISTS` cut an uncorrelated
subquery's run with its scan, made whole before its first row. Changed expectations, all
by the rule: `explain_estimate_lines`' join of a grouped subquery, cost 7 to 13 (`q`'s
scan, 6), the same in `sqltests/explain/estimates.sqltest` (`subqueries`, `orders`'
scan), and `what_the_verification_found`'s subquery in `FROM` inside a correlated one,
its run of 400 now paid once. Test: `a_subquery_in_from_costs_its_run_once` (one source,
a `LIMIT`, a join, under `EXISTS`, an uncorrelated subquery's run whole under `EXISTS`,
a compound's `LIMIT`); six deliberate breaks, each failing its test, the file put back
after. No plan moved. `depth` passes 10 runs on 448 KiB, every shape but the known
one; the checks passed, 1,301 tests.
