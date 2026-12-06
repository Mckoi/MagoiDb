# A filter's conjuncts that cannot fail first: implementation plan

A filter (a `WHERE`, an `ON`, a `HAVING`) takes its conjuncts in the order written today, and a
row stops at the first that is not TRUE (`exec::keeps`). So a conjunct written first is evaluated
for every row, however costly, even where a cheap comparison written after it would have turned
the row away; and a conjunct written first that can fail raises its error on rows a later one
would have turned away. This plan moves the conjuncts that cannot fail ahead of those that can,
which keep the order written.

```text
  WHERE body LIKE '%needle%' AND kind = 3          the LIKE on every row
  WHERE kind = 3 AND body LIKE '%needle%'          as evaluated: the LIKE on the rows of kind 3

  WHERE 10 / x = 2 AND x <> 0                      today: divides by zero on a row whose x is 0
  WHERE x <> 0 AND 10 / x = 2                      as evaluated: never divides by zero
```

**Status:** written on 6 December 2026 against `33025e3`. **Built, its four steps, the same
day** ([Implementation notes](#implementation-notes)): gate 1 decided by you (the estimate follows
the order, and the reads it moves are kept); step 4 measured on the laptop server, where the
three cases of section 10 are within noise or faster, and four more, added to find the rule's
cost (a cheap call keeping one row written before conjuncts that cannot fail and keep every
row), are 1.02 to 1.8 times as long, the most where those are an `IN` of 100 values; gate 2
decided by you: the switch stays on by default, as built. You decided one point
before it was written: SQLite's order is not emulated (SQLite 3.50.4 keeps the order written but
for a conjunct that holds a correlated subquery, which it evaluates last: section 13) **(decided)**.
The rule itself is the recommendation you asked a plan for, after three choices were put to you:
the order written as today, any order the estimate prefers, or this one. You confirmed all twelve
[assumptions](#assumptions) as written the same day, the rule among them, so none is open.

In short:

1. **The conjuncts that cannot fail go first**, in the order written; then those that can, in the
   order written (section 2). "Cannot fail" is `Bound::fails` as it is: a constant, a column, a
   captured value, a comparison, `BETWEEN`, `IN` of a list, `IS`, `NOT`, `AND` and `OR`, over
   operands that cannot fail.
2. **It adds no error** (section 3): a conjunct that can fail is reached by no row it was not
   reached by before, so a statement that runs today still runs, and one that fails gives an
   error the order written gives for some row. Every promise the layer makes of errors stands.
3. **Ordered once, where the conditions are rewritten** (section 5), so that every read, place,
   key, known value and estimate after it derives from the one list.
4. **The estimate follows the order** (section 7): a conjunct that holds a subquery is priced on
   the rows the conjuncts now before it keep. Only plans of statements with such a conjunct can
   move, and a gate looks at them.
5. **Behind `Choices::filter_order`**, on by default (section 8). The tests that hold an exact
   error, or a plan's text pinned before, run with it off; the oracles hold the default to the
   rule of section 3.

Eight things are easy to miss:

- **Positions are taken from the list.** `KeyPart::conjunct` and `Known::Joining` name a conjunct
  by its place among a step's `joining` conjuncts, and `explain.rs` reads them there; the
  inferred conditions' families name the written condition they copy by its place. Ordering after
  any of these is made would point them at the wrong conjunct.
- **`pick_at` is told how many conjuncts are written**; the inferred ones after them only a read
  takes. The order moves only the written ones, among themselves.
- **The estimate prices conjuncts in turn** (`estimate::evaluated`, from `choose.rs` and
  `conditions.rs`), so it must see the order the executor runs, or it prices a plan nobody runs.
- **`Bound::fails` becomes load-bearing.** A form it wrongly calls safe would now be moved ahead of
  a guard and add an error. A test holds it against the evaluator (section 9).
- **Values do not change.** A select item `10 / x = 2 AND x <> 0` still divides; an `AND` inside an
  `OR`'s arm is a value, not a filter. Only a filter's top-level conjuncts move.
- **A held table's own filter still runs whole before its joining conjuncts**, when the table is
  first read; the two lists are ordered each on its own.
- **An alias of `a AND b`, and a merged item that is an `AND`, is one conjunct** (known issue,
  `docs/remaining_work.md`, section 4). It moves whole, and can fail where any part can.
- **Expected errors change.** Found so far: `sqltests/arithmetic/operators.sqltest:128` (`WHERE 10
  / x = 2 AND x <> 0`, `division by zero`) and `sqltests/index/keys.sqltest:333` (`WHERE 1 / (id -
  3) = 1 AND (id = 4 OR FALSE)`), both of which will run. The search covered single-line `WHERE ...
  AND` in the scripts only: not `ON`, `HAVING`, statements over several lines, or
  `src/sql/tests/`.

## 1. Terms

- **A conjunct**: an operand of a filter's top `AND`, as `index::conjuncts` gives them (a row `=`
  split into its pairs by the binder, nested `AND`s merged by the parser).
- **Can fail**: `Bound::fails` is true. **Cannot fail**: it is false.
- **A list**: the conjuncts one filter of the plan evaluates together, in turn: a table's
  filter (a query's, an `UPDATE`'s, a `DELETE`'s, a fallback's), a join step's own filter, its
  `joining` conjuncts, an outer join's fill (`before`, `after`), a `HAVING`.
- **The order evaluated**: the order of a list in the plan, which the executor takes in turn and
  `EXPLAIN` writes.

## 2. The rule

In every list, the conjuncts that cannot fail come first, in the order written, and then those that
can, in the order written. Inferred conditions (`docs/sql-conditions-plan.md`), which cannot fail,
keep their place after the written ones.

| Statement | Today | With the plan |
| --- | --- | --- |
| `WHERE 10 / x = 2 AND x <> 0`, a row whose `x` is 0 | divides by zero | runs |
| `WHERE x <> 0 AND 10 / x = 2` | runs | runs |
| `SELECT 10 / x = 2 AND x <> 0 FROM t`, the same row | divides by zero | divides by zero: a value |
| `WHERE body LIKE '%a%' AND kind = 3` | the `LIKE` on every row | on the rows of kind 3 |
| `WHERE (SELECT ...) > 0 AND x = 1` | the subquery for every row | for the rows where `x = 1` |
| `WHERE 10 / x = 2 AND abs(y) > 0` | in the order written | the same: both can fail |
| `WHERE 1 / (id - 3) = 1 AND id = 4` by a scan | fails at row 3 | runs, as the read of `id`'s index does today |
| `ON 10 / (t.x - u.y) > 0 AND t.k = u.k`, `t` held and not keyed | divides on every pair tried | on the pairs whose `k`s are equal, as when keyed today |
| `HAVING sum(x) / count(*) > 2 AND max(y) IS NOT NULL` | in the order written | `max(y) IS NOT NULL` first |

A guard written first works as before. A guard written after what it guards now works too. Two
conjuncts that can both fail stay as written: the statement's author orders them, as today.

Every other rule of `docs/client/sql.md`, section 5.6 stands: where a join places a conjunct, what a
read through an index evaluates, an `OR`'s factor, a subquery run when its conjunct is reached.

## 3. Why it adds no error

Take any conjunct `F` that can fail, in any list. Before `F` in the order written stand some
conjuncts; in the order evaluated, before `F` stand all of those that cannot fail (moved to the
front) and all of those that can (their order kept), and perhaps some more that cannot fail. So
the conjuncts before `F` now include every conjunct before it then, and a row reaches `F` only if
every one of them is TRUE: **every row that reaches `F` now reached it before.** The same holds of
every expression inside `F`.

So:

- **A statement that runs today runs**: no conjunct that can fail is evaluated on a row it was not
  evaluated on before. A conjunct that cannot fail raises nothing wherever it is.
- **A statement that fails gives an error the order written gives for some row**: if row `r` fails
  at `F`, every conjunct before `F` was TRUE for `r`, so `r` reaches `F` in the order written too,
  with the same error at the same span. Whether the first row that fails is the same row can
  change, as it already can by the plan.
- **The rows are the same**: a filter keeps a row exactly where every conjunct is TRUE, in any
  order.
- **Every guarantee built on the order holds**, since each says a conjunct that can fail sees no
  row it did not see: a read through an index evaluates only its ranges' rows; an `OR`'s factor
  that can fail is taken out only where it is first in every arm; a merged subquery's `WHERE`
  before the conditions around it; an outer join made inner keeping a conjunct that can fail after
  its `ON`'s; a conjunct that can fail waiting for a subquery made a join. Each conjunct that can
  fail keeps every conjunct it had before it.

## 4. What it does not touch

- **Values**: select items, sort keys, a `LIMIT`, assignments, and an `AND` inside a value or inside
  an `OR`'s arm keep left to right, as section 5.6 says.
- **Where a conjunct is placed**: a join's places, a held table's own filter before its joining
  conjuncts, what waits for an outer join's rows. Only the order inside each list changes.
- **What a read takes**: the ranges an index answers, a lookup's values, a key, a known value.
- **The executor**: `exec::keeps` takes a list in turn, as today.

## 5. In the planner

**One function, `conditions::evaluation_order`**, a stable partition of a list of written conjuncts
by `Bound::fails`: those that cannot fail, then those that can, each in their order. It is applied
once, under `Choices::filter_order()`, whether or not the rewrites are on. Both places below run in
the read half, after the pass, the merges of subqueries in `FROM` and `sub::decided` (from
`block.rs`' `one`, `join::read` and `write.rs`' `read`), so the list is final when it is ordered,
and the pass's rules that ask what is written before a conjunct that can fail (`proofs.rs`,
`sub.rs`) see the order written, as today:

- **One source**: in `conditions::rewritten`, on the written conjuncts after `factored` and before
  the inferred ones are made, so that `written`, the families and `pick_at`'s residual derive from
  it. The early return under `rewrites: false` orders the list too.
- **A join**: in `conditions::joined`, on the block's written conjuncts after `factored` and before
  the scopes and inferences, so that the places (`join::places`), each step's own and joining
  lists, `KeyPart::conjunct`, `Known::Joining`, the fills and `join::readings`' `implied` derive
  from it. The same where the rewrites are off.
- **A `HAVING`**: where its list is made (`conditions::having`, `from.rs`' merge of a grouping), its
  own list.
- **Writes**: an `UPDATE`'s and a `DELETE`'s `WHERE` go through `conditions::picked`, and take it
  with no more.

`join::and` stays a plain join in the order given, since the `OR`'s arms and the binder's filter in
`block.rs` (split again before the rewrite) go through it too.

**To check while building**, each a place where the list's order may decide more than the
evaluation: anything that reads a conjunct's place in the block's list as "written before"
(`choose::weight`'s family rule and "the first of equal ones", `join::readings`' `implied`,
`conditions::lent`'s "after its own", the proofs' `WHERE` lent to an `ON`); and `index::walk` and
`look_up`, where a `LIKE`'s stem (which can fail) and comparisons of one column would change places.
A stable partition keeps every pair of conjuncts that cannot fail in its order, the equalities and
their families among them, so I expect none to move a plan but through the estimate; the step's
report lists any plan whose text moves beyond a filter's order.

**`EXPLAIN`** writes each list in the order evaluated, as it writes the plan. `explain_round`
plans a plan's text again: the order is a partition already made, which a second partition leaves
as it is.

**An assertion**, in a debug build where a plan is finished and in `support::check_text`: under the
switch, no list of written conjuncts holds one that cannot fail after one that can. A place that
builds a filter and was missed fails it.

## 6. In the executor

Nothing changes. `keeps` and `keeps_nested` take a list in turn.

## 7. The estimate

`estimate::evaluated` prices each conjunct for the rows that reach it, those the conjuncts before
it in its list keep. It is called from `choose.rs` and `conditions.rs` (with the conjuncts' costs
that `merged.rs` and `numbers.rs` make too) over lists of places made from the block's list, so it
sees the order evaluated once section 5 is built. `conjunct_cost` is not zero only for a conjunct that holds a subquery, so **only statements
with such a conjunct are priced again**, each lower or the same: the subquery is now priced on the
rows that the conjuncts that cannot fail keep.

What that can move: a join's order and its reads where a step holds such a conjunct; a choice
between reads of one table where a filter holds one (`by_cost`); and `Weigh::Chosen`, a test's
choice, which compares a block's cost with and without a subquery made a join. My reading is that
stage 6's defaults (`sub::rule_takes`, `indexed_takes`, the select item's price) price a run of the
subquery for every outer row and read no filter's order, so that no join is made or undone by it;
step 2 checks that.

## 8. The switch

`Choices::filter_order: Option<FilterOrder>`, with `FilterOrder::Written` (today's) and
`FilterOrder::CannotFailFirst`, decided in one place, `Choices::filter_order()`: what a test gave,
else `CannotFailFirst`. Under `Written` nothing of this plan runs, the estimate included.

## 9. Tests

On the simulated cluster.

- **The order**: each list of section 1, its plan's text, for lists of conjuncts that all cannot
  fail, that all can, and mixed; an alias of an `AND` moving whole; the inferred ones after the
  written; a keyed hold with a joining conjunct that can fail written before its key's equality,
  the key's part and a known value pointing at the right conjuncts.
- **The errors**: each row of section 2's table, and each in an `ON` (inner, and an outer join's
  own), a `HAVING`, an `UPDATE`'s and a `DELETE`'s `WHERE`, a lookup, a held table keyed and not, a
  merged subquery's `WHERE` with a condition around it, and an outer join made inner; with the
  switch off, each as today.
- **Values**: the same conjuncts as a select item, unchanged.
- **`Bound::fails` against the evaluator**: over `model`'s generator, every expression the layer
  binds whose `fails()` is false evaluated over every row of its table raises nothing. A property
  test, `cfg(test)`, of its own seed.
- **The oracles**: each check that holds an exact error or the reference's order of evaluation
  (`model`, `oracle`'s scan, `group_oracle`'s scan, `order_oracle`, `write_model`, `write_oracle`,
  `union_oracle`, `sub_oracle`'s reference check, and `join_oracle`'s where the loops fail) runs
  with `FilterOrder::Written`, through `create_plan_with` where it plans through `create_plan`
  today; and each adds a run with the default, held to section 3's rule: where the reference runs,
  the same rows; where it fails, an error the reference gives for some row, or the reference's rows
  passing over the rows whose filter fails (the shape `oracle`'s `fits` already has for index
  plans). The references do not order conjuncts themselves: the layer decides on bound and folded
  expressions, which the reference does not see (a constant call folded is a constant, and cannot
  fail).
- **Pinned text**: `block`'s plans against `AT_HEAD` with `Written`; the `sqltests/explain/` files
  re-blessed, and the old `@columns` lines put back where the bless rewrites them.
- **The script files**: the two expectations above rewritten, each beside its new twin written the
  other way round; new cases in the folders there are (`logic/`, `arithmetic/operators`, `joins/`,
  `select/group-by`, `writes/`, `explain/`).
- **`depth`** on 448 KiB, with `evaluation_order` not inlined if it sits under every level of
  subqueries.

**Deliberate breaks**, each seen to fail a named test: the partition reversed (those that can fail
first); the order applied after `KeyPart::conjunct` is taken; the order left out of
`conditions::rewritten`'s return under `rewrites: false`; the order left out of a `HAVING`;
`Bound::fails` answering false for arithmetic.

## 10. Build order

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`,
the files converted back to CRLF, and a report. No step makes a commit.

1. **The order** (sections 5 and 8): the function, its calls, the switch, the assertion,
   `EXPLAIN`; the tests of the order, the errors and values, `Bound::fails`' property test, the
   script files, `block` and the pinned `explain/` files; `depth`. The estimate follows the order
   with no more code (section 7), since its lists are made from the list ordered.
2. **What the estimate moved** (section 7), a report: every plan of the tests and the script files
   that moves beyond a filter's order, against the same build under `FilterOrder::Written`, and
   whether stage 6's defaults read the order.
   - *Gate 1, yours:* keep it, or build a second order for the estimate alone, the order written
     (assumption 6's other choice). If a plan makes or undoes a subquery's join, that plan is
     measured on the laptop server first.
3. **The oracles** (section 9) and the deliberate breaks.
4. **Measurement and documentation** (section 11). On the laptop server, 1,000,000 rows: a filter of
   conjuncts that all cannot fail (the same plan, the same time, within noise); `body LIKE '%x%'
   AND kind = 3` with `kind` keeping 1%; a correlated scalar subquery written before a comparison
   keeping 1%.
   - *Gate 2, yours, only if a case is slower by more than 2%.*

## 11. Documentation

- `docs/client/sql.md`, section 5.6: the filter's paragraph (left to right "and those at one place
  go in the order written" becomes this rule, with its forms, and "as SQLite's does" kept for the
  stop at the first conjunct not TRUE alone); the example of a scan failing at row 3 where the read
  of the index does not, which no longer differs (one whose condition can fail, such as a `LIKE`'s
  stem, in its place); "an `OR`'s common factor is evaluated before what is left of the `OR`", and a
  row `=`'s pairs in a filter, checked against the rule; the join paragraph's example of a joining
  conjunct written before a key's equality; the table of `EXPLAIN`'s lines, the `filter:` and
  `joining:` lines in the order evaluated. The dialect still promises nothing of which operands
  are evaluated; the guide says what this build does.
- `.claude/rules/sql.md`: `evaluation_order`, the switch, the assertion, and that the references
  hold the default by section 3's rule.
- `AGENTS.md` and `docs/remaining_work.md`: section 8's open question and its entry "A filter's
  conjuncts are evaluated as written" closed; what section 12 leaves entered.

## 12. Later

To be entered in `docs/remaining_work.md` when the plan is built.

- **Those that cannot fail ordered by what they keep**, the fewest rows first, by the guess's
  shares: a few comparisons a row, against a plan's text that would follow the statistics.
- **`Bound::fails` widened**: calls and operators that cannot fail for the types the binder lets
  through, so that more conjuncts move under the same rule. A candidate found at gate 1: a row
  form (`RowForm`'s comparison, `BETWEEN` and `IN` of a list) over operands that cannot fail,
  which touches `factored` and the known values too.
- **An alias of an `AND` split into its parts** (`docs/remaining_work.md`, section 4), so that its
  parts move each on its own.
- **A lookup step's own filter and its joining conjuncts as one list**, both evaluated for the
  same rows, so that a joining conjunct that cannot fail goes before an own one that can.
- **Values**: an `AND` in a select item or in an `OR`'s arm in the same order. It adds no error by
  the same argument, but section 5.6 promises values left to right.

## 13. What I checked

- **SQLite 3.50.4**, run on 6 December 2026 over `t (x, y)` with rows `(1, 5)` and `(2, the least
  INTEGER)`: `WHERE abs(y) > 0 AND x = 1` fails (`integer overflow`), so plain conjuncts keep the
  order written; `WHERE (SELECT abs(t.y) FROM one) > 0 AND x = 1` gives row 1, so a conjunct that
  holds a correlated subquery is taken after the others; with a function of its own that logs each
  call, a call written before a comparison is taken first. `WHERE (SELECT abs(min(y)) FROM t) > 0
  AND x = 1` fails (`integer overflow`), so an uncorrelated subquery is not moved after the
  comparison. Not emulated, by your decision.
- **This layer at `33025e3`** (the debug `sql` binary): `WHERE (SELECT abs(t.y) FROM one) > 0 AND x
  = 1` fails `integer overflow at byte 30`, its `EXPLAIN` `filter: (subquery 0) > 0 AND x = 1`, the
  subquery run for each row; `WHERE x = 1 AND abs(y) > 0` runs.
- **Read**: `exec::keeps`, `passes` and `keeps_nested`; `join::and` and its seventeen callers;
  `KeyPart` and `Known::Joining`; `conditions::rewritten` and `joined`, and their callers in the
  read half; `estimate::evaluated` and its
  callers; `Bound::fails` and its thirteen uses; how `oracle`, `model` and the other oracles compare
  errors; section 5.6 of the guide.
- **The pinned plans**: `sqltests/explain/` has 115 `filter:`, `joining:` and `having:` lines, 16
  of them with more than one conjunct, of which two would change by my reading
  (`b LIKE 'ab%' COLLATE nocase AND r > 0.5`, and the `NOT (id IN (1, 2) OR a IS NULL)` of a
  filter of three).
- **Not checked**: the order built; any measurement; which plans the estimate moves; whether
  anything named in section 5's "To check" moves a plan; the script files beyond the search above.

## Assumptions

**Decided by you, 6 December 2026:** SQLite's order is not emulated.

**Confirmed by you as written**, 6 December 2026, in one answer (a review's recommendation of each,
with its reason), each with its other choice:

1. **The rule: those that cannot fail first, the rest in the order written.** *Other choices:* the
   order written, as today; or any order the estimate prefers, as PostgreSQL and SQL Server do,
   where a statement's errors then follow its estimate and, with no `CASE` in the dialect, a guard
   cannot be written.
2. **Filters only**: a `WHERE`, an `ON`, a `HAVING`. *Other choice:* every `AND`, values too, which
   section 5.6 would no longer describe as left to right.
3. **Those that cannot fail keep the order written among themselves.** *Other choice:* ordered by
   the share each keeps, which makes a plan's text follow the statistics.
4. **`Bound::fails` as it is.** *Other choice:* widened first (section 12).
5. **Ordered once, where the conditions are rewritten** (section 5). *Other choice:* each filter
   ordered as it is built, at some seventeen places, every position taken after.
6. **The estimate follows the order** (section 7), decided again at gate 1. *Other choice:* the
   estimate kept on the order written, by a second order made for it alone, pricing a plan the
   executor does not run.
7. **`EXPLAIN` writes the order evaluated.** *Other choice:* the order written, which would no
   longer be the order run.
8. **Each list on its own**: a held table's own filter before its joining conjuncts, a lookup's own
   before its joining, as placed today. *Other choice:* a lookup step's two lists as one (section 12).
9. **An alias of an `AND` moves whole.** *Other choice:* split into its parts first, which changes
   the plans of such statements (section 12).
10. **A switch, on by default, off for the exact checks**, the default held by section 3's rule.
    *Other choice:* the references order conjuncts themselves, which cannot see what the binder
    folds.
11. **The guide says what this build does; the dialect promises nothing more.** *Other choice:*
    the rule promised by the dialect.
12. **The script cases in the folders there are.** *Other choice:* a folder of their own,
    `sqltests/filters/`.

## Implementation notes

**Step 1: the order** (6 December 2026), sections 5 and 8. `plan.rs`: `FilterOrder` (`Written`,
`CannotFailFirst`), `Choices::filter_order`, decided in `Choices::filter_order()` (what a test
gave, else `CannotFailFirst`), passed on by `for_subqueries`. `plan/conditions.rs`:
`evaluation_order`, generic over a list's items (a `Bound` or a join's `Conjunct`), a stable
partition by `Bound::fails` that moves each conjunct and clones none, leaves a list already in
the order as it is, and is not inlined; called in `rewritten` and in `joined`, each after
`factored` and before the inferences, and in each one's early return under `rewrites: false`
(`joined` takes `(rewrites, lend)` as a pair); `having_ordered`, a `HAVING`'s own list, called
in `block::one` after `having` (whatever the rewrites say) and in `join::read` after `joined`.
`exec.rs`: `note::Rule::Ordered`, fired where a list moved. The executor and `explain.rs` are
unchanged: `EXPLAIN` writes the lists as the plan holds them, and `explain_round` passes.

**The assertion, a departure from section 5.** Built first as the plan has it, a walk of the
finished plan in `plan_with` (a debug build, under the switch): it failed
`from::an_and_that_is_a_conjunct_is_taken_in_turn` on a plan that was right. A filter that is
one conjunct which is itself an `AND` (an alias of `a AND b`, here the alias of two merges, a
merged item, a factor), left alone where a read answers the others, is an `AND` in the plan,
which a walk cannot tell from a list of two conjuncts; nor, in a join's step, a written
conjunct from an inferred one, which keep their place after the written (`readings` puts the
inferred ones nothing implies in a step's lists). So the assertion is made where each list is
made and its written conjuncts are known (`conditions::in_order_evaluated`, a debug build):
in `picked` over the written conjuncts after `rewritten`, in `join::read` over the block's
written conjuncts after `joined`, and in `having_ordered`; `support::check_text`, which does
not know the choices a plan was made with, has none. A place that builds a filter apart from
those is caught by the tests (the breaks, step 3), not by the assertion; entered in
`docs/remaining_work.md`, section 8, "What the filter-order plan leaves".

**To check while building** (section 5): `choose::weight`'s family rule and "the first of equal
ones", `join::readings`' `implied` and `lent` move nothing, as the plan expected: a stable
partition keeps the equalities and conditions of constants in their order. `index::walk`,
`pick_at`, `merged::read`, `index::look_up` and `join::key_part` do move plans, by taking
conjuncts in turn, and a read so moved can add an error that the read as written would not
meet: step 2's report.

Tests: `src/sql/tests/filter_order.rs`, new, 11 tests (section 9's list, and a read the order
moves, step 2's report): the switch; one
table's filter (all that cannot fail, all that can, mixed, a `LIKE`, a subquery; with the
rewrites, without and in the reference; as written with the switch off; a value as written);
an alias of an `AND`, whole beside a conjunct and its parts alone; section 2's table, one
table's rows and by the scan and the key; a `HAVING` (one table with a `GROUP BY` and without,
the rewrites on and off, a join's); a join's lists (a table's own, its joining ones, an outer
join's own on either side, `before:` and `after:`, a held table not keyed, the inferred after
the written); a keyed hold whose joining conjunct that can fail is written before its key's
equality (`KeyPart::conjunct` 0 with the switch and 1 without, its value, the rows of the
reference both ways) and a lookup's own and joining lists; an `UPDATE` and a `DELETE`; a merged
subquery's `WHERE` before a condition around it and an outer join made inner; and `Bound::fails`
against the evaluator (`what_cannot_fail_raises_nothing`, 1,500 expressions of `model`'s
generator, its own seed, 916 that cannot fail, each run over the 30 rows with no error, and 584 that can). Scripts: `arithmetic/operators`' and `index/keys`' two
expectations rewritten, each beside its twin the other way round and a case of two that can
fail; new tests in `logic/truth`, `joins/inner`, `select/group-by`, `writes/update`,
`writes/delete`, `explain/single`, `explain/joins` (a step's lists and a fill's `before:` and
`after:`) and `explain/groups` (a `HAVING`), read line by line; `explain/single`'s two pinned
filters re-blessed (the two the plan found, `@columns` lines untouched); 761 script tests.
Expectations edited: `join_reads::a_value_that_leaves_the_filter_and_one_that_stays` (its
joining line and its lookup's index line, `b = p.y AND a = p.x + 1`: the first statement is now
evaluated as the second); `conditions::conditions_on_one_column_are_met`'s reference as written;
`block`'s `stage_1` as written. `depth` on 448 KiB: every shape but the known one (an alias of a chain of `+` in an `ON`'s chain,
which overflows there as before) passes 10 runs of 10; `evaluation_order` is not inlined.

**Step 2: what the estimate and the order moved** (6 December 2026), a report. Under `cfg(test)`,
`SQL_FILTER_ORDER_REPORT=<file>` had `plan_with` (`report_moved`, removed after the review,
below) plan every statement whose choices leave the
order to the default again under `Written`, and write whether the two texts are the same, the
same but for the order of a list's conjuncts (`filter:`, `joining:`, `before:`, `after:`,
`having`, `keyed by:`), the same but for their estimates, or moved beyond that. The run: every
test of `db` but `depth` and `costs`, and the script files, the oracles converted (step 3), so
that each statement of theirs planned with the default is in it: 192,680 plans, 180,979 the
same, 11,128 moved in a list's order alone, 351 in their estimates alone, 222 beyond (54
statements, 18 and 36).

- **The estimate alone**: every one a statement with a conjunct that holds a subquery, now
  priced on the rows the conjuncts that cannot fail keep: of the block estimates, 326 lower, 161
  the same, and one higher, a plan that moved too (below). No join's order or read moved by it.
- **Beyond the order**, each by a planner that takes the conjuncts in turn, which section 5
  expected only through the estimate:
  - a lookup's or a key's value from another equality of one column: `s1.i = s0.i` now before
    `s1.i = s0.i + 1`, which can fail, so `look_up` and `key_part` take it, a lookup through
    another index (`jx_ix_i_r_n` for `jx_ix_i`), and a join in its keys' order then read
    otherwise (`in order: the first 1 of 2 keys` gone, `gives up after: 18 rows` become 14):
    14 of the 36, the oracles' random joins and `join_reads`' two;
  - one table's read where a row form moved: `Bound::fails` does not list a row comparison, a
    row `IN` or a row `<>`, so they can fail and go after the comparisons, and the walk and the
    pick take another index or other ranges: `index ix_n_i` read through `n IN (' 1', '1e999')`
    in place of the row `IN`'s points; `index ix_o_t: o = FALSE AND t = '_b'` become `nothing`;
    `index ix_r: nothing` (an empty row `IN`) become `r IS NULL`, which reads the NULLs; a
    merged read (`all of:`) of two indexes become one of three, its estimate 188 to 560 (the one
    higher above): the merge takes candidates in the order of the conjuncts; 16 of the 36, the
    oracles' random statements;
  - a made read's value: `index ix_id, made when the read opens: id = (subquery 0)` become
    `id = outer(id)`, the captured value's equality first; 6 of the 36, one of them
    (`a > ALL (subquery 0) AND a < 4`, `sub_picking`'s) the order of its line alone;
  - a lookup's index line and a key's `keyed by:` in the new order of their equalities, and a
    skip's budget (`gives up after: 18 values of o` become 4) by a subquery's conjunct priced on
    fewer rows.
- **No subquery made a join, and none undone**, in any plan of the run; stage 6's defaults
  (`sub::rule_takes`, `indexed_takes`, `item_priced`) call no `estimate::evaluated` and read no
  filter's order. So nothing was measured on the laptop server before gate 1. *Wrong in its
  reason, the review found* (below): `sub::runs_for`, which gives `indexed_takes` and
  `many_values` the rows a conjunct's runs are made for, read the list in the order written;
  since `sub::decided` is asked before the list is ordered, both runs priced the same written
  list, which is why nothing moved.
- **Section 3 holds over one read, and a read the order moves can add an error.** Its argument
  takes the rows a list is evaluated on as given; a read the order changes reaches other rows.
  `filter_order::a_read_the_order_moves`: with an index on `r`, `WHERE 10 / x = 2 AND (i, r) IN
  () AND r IS NULL` reads `nothing` as written (the walk meets the empty row `IN` first) and
  runs; in the order evaluated `r IS NULL` comes first, the walk takes it, and the read meets a
  row whose `x` is 0 and divides. A scan divides either way, so what holds is the layer's
  promise against a scan with the conjuncts as written: a query never fails where that scan
  runs. The oracles hold the default to a scan as written, so they do not see it; the guide's
  section 5.6 now says so. Found by a review of this report before gate 1.

*Gate 1, yours:* keep the estimate following the order (as built), or build a second order for
the estimate alone, the order written (assumption 6's other choice). The moves through the walk,
the pick, the merge, the lookups and the key are not the estimate's, and a second order for it
would not undo them; they are a choice of their own, put beside it: keep them (as built, the
promise against a scan as written), or have the reads choose over the conjuncts as written, the
filters that are left then put in the order evaluated, so that the read is what it was and
section 3 holds of the plan as chosen too (a change in `pick_at`, `merged::read`, `look_up` and
`key_part`'s callers, or the order applied after the read as assumption 5's other choice has it),
or list the row forms in `Bound::fails` (section 12's widening), which takes away the cases
found here but not the lookups' and keys' choice between two equalities of one column.

**Gate 1, decided by you** (6 December 2026), in one answer:

1. **The estimate keeps following the order, as built** (assumption 6 as written): it prices the
   plan the executor runs and needs no second order; step 2's report found it lowered 326
   blocks' estimates and raised none of its own (the one higher was a merged read the order
   moved), and moved no join's order, read or subquery's join.
2. **The reads the order moves are kept, as built**: the promise is against a scan with the
   conjuncts as written, as `docs/client/sql.md` section 5.6 and the oracles already have it,
   not against the read an earlier plan happened to choose (which statistics or another index
   can change as well). Choosing the reads over the order written would bring back the two
   orders and the many places assumption 5 set aside, and undo reads the order makes better
   (`s1.i = s0.i` taken before `s1.i = s0.i + 1` for a lookup or a key, `id = outer(id)` before
   `id = (subquery 0)` for a made read).
3. **`Bound::fails` is left as it is** (assumption 4): listing the row forms would not change
   the promise, since the lookups and keys still move, and touches `factored` and the known
   values. A row form over operands that cannot fail is entered as a candidate under section
   12's widening, and in `docs/remaining_work.md`.

No code changed at the gate.

**Step 3: the oracles and the deliberate breaks** (6 December 2026, built before gate 1, since
neither of its choices changes them). Every check that holds an exact error or the reference's
order plans with `FilterOrder::Written` (`support::written`, `support::execute_written`):
`model` (its `layer`), `oracle`'s scans (and the index plan as made), `group_oracle`'s scan and
scan with the proofs, `order_oracle`'s scans, `join_oracle`'s first check and the tail's table
of joined rows, `sub_oracle`'s first, `union_oracle`'s reference, `write_oracle`'s runs, and
`write_model` one statement in two (a run changes the table, so each statement runs once).
Each adds the default, held to section 3: `model` by `model::fits` (the reference's rows, an
error the reference gives for some row, or the rows passing over those whose filter fails),
over its statements and over 400 filters of two to four conjuncts drawn by a generator of their
own (`FILTER_ORDER_SEED`), 30 of which gave otherwise; `oracle` the plan as chosen, by its
rule for an index's plan, which is section 3's; `group_oracle`, `order_oracle`, `join_oracle`,
`sub_oracle` and `union_oracle` their other plans, by the rules they held them to already (the
`HAVING`s `group_oracle` draws cannot fail); `write_oracle` the scan's twin and the index's in
the default at two factors, a scan now allowed the rows whose `WHERE` is TRUE where the
reference fails (9 such runs); `write_model` likewise (2 runs by a scan). The other oracles hold
the layer against the layer, both in the default.

Deliberate breaks, each built in a target directory of its own and run on `filter_order` and
the script files, then put back:

1. The partition reversed (those that can fail first): the assertion fails every `filter_order`
   test but the switch's and the property test, and eleven script folders.
2. The order applied after `KeyPart::conjunct` is taken (a held step's `joining` reversed after
   its key's parts are found): `a_keyed_hold_and_a_lookup` (the part's value is the division),
   `a_joins_lists`, `a_merged_subquery_and_an_outer_join_made_inner`, and `sqltest::subqueries`
   (`a key's part is an equality`, unreachable), `compare`, `joins` and `explain`.
3. The order left out of `rewritten`'s return under `rewrites: false`: the assertion in
   `picked` fails `one_tables_filter_in_the_order_evaluated`, `an_alias_of_an_and_moves_whole`
   and `section_twos_table`, each under the reference's choices.
4. The order left out of a `HAVING`: `a_having` (its `having` line), `sqltest::select`
   (`select/group-by`'s new test) and `sqltest::explain` (`explain/groups`'); no assertion,
   since `having_ordered`'s own is the one left out.
5. `Bound::fails` answering false for arithmetic: `what_cannot_fail_raises_nothing` (`(i *
   9007199254740993) / (- 9223372036854775807)`, called safe, overflows), the other eight
   `filter_order` tests but the switch's (an arithmetic moved ahead of what guards it), and six
   script folders (`arithmetic`, `writes`, `joins`, `select`, `index`, `explain`).

**Step 4: the measurement** (6 December 2026), section 10's three cases and four more, on the
laptop server: part nine of `src/sql/tests/costs.rs` (`sql_costs_part_nine`), a table `f` of
1,000,000 rows with its key's index alone, so that every way reads it whole, and `g`, as long, its
key's index alone, which the correlated subquery looks up once a run. Each case run as chosen and
as written (`FilterOrder::Written`), the two taking turns, nine rounds after one untimed run
each, timed from the plan to the last row; both run even where the plan is the same (part six's
`measure_six` runs a plan once). A row walked: 1.37 µs. Each way gave as many rows as the other.

| Case | The filter as evaluated | Chosen | As written | Chosen over written (least, median) |
| --- | --- | ---: | ---: | --- |
| a: every conjunct cannot fail | `kind = 3 AND x > 10 AND y <> 0`, the same plan | 1,446 ms | 1,435 ms | 1.008, 0.998 |
| b: a `LIKE` before a comparison keeping 1% | `kind = 3 AND body LIKE '%x%'` | 1,384 ms | 3,028 ms | 0.457, 0.468 |
| c: a correlated scalar subquery before a comparison keeping 1% | `kind = 3 AND (subquery 0) > 0` | 2,660 ms | 88,381 ms | 0.030, 0.032 |
| d: a call keeping one row before two comparisons keeping every row | `y > 0 AND kind >= 0 AND abs(x) = 5` | 1,539 ms | 1,474 ms | 1.044, 1.054 |
| e: as d, before an `IN` of 100 values, a `BETWEEN` and a TEXT comparison under `nocase`, each keeping every row | `kind IN (0, ..., 99) AND y BETWEEN ... AND body COLLATE nocase > '0...0' AND abs(x) = 5` | 2,475 ms | 1,390 ms | 1.781, 1.679 |
| f: e's `IN` alone | `kind IN (0, ..., 99) AND abs(x) = 5` | 2,187 ms | 1,362 ms | 1.606, 1.559 |
| g: e's TEXT comparison alone | `body COLLATE nocase > '0...0' AND abs(x) = 5` | 1,553 ms | 1,510 ms | 1.029, 1.082 |

Run again: a (21 rounds) 1.009 and 0.9995; d (21 and 15 rounds) 1.023 and 1.056, 1.009 and
1.059; e 1.726 and 1.652.

- **a**: the same plan both ways, as section 10 expected; the difference changes sign between the
  least and the median, within noise. Ordering a list already in order costs one look at each
  conjunct's `fails()` when the plan is made.
- **b**: the `LIKE` (a text of 100 bytes, `'%x%'`) on the 1% of rows that `kind = 3` keeps: 2.2
  times as fast; what is left is the scan.
- **c**: the subquery run for 10,000 rows in place of 1,000,000: 33 times as fast.
- **d to g**, not the plan's, added to find what the rule costs (d first, then e to g at a
  review's word, since d alone made the cost look bounded): a conjunct that can fail, cheap and
  keeping almost nothing, written first, behind conjuncts that cannot fail and keep every row.
  Those now run for every row the call written first turned away, so the cost is theirs, and it
  grows with what they are: two integer comparisons 2 to 6% (d), a TEXT comparison of some 41
  characters under `nocase` 3 to 8% (g), an `IN` of 100 constants 1.6 times as long (f), all of
  them 1.7 (e). An `IN` of a list is evaluated element by element (`eval::in_list`), here some
  50 comparisons a row.
- **What would take the cost away.** Section 12's first entry (those that cannot fail ordered
  among themselves by what they keep) does not reach it. Leaving a conjunct that cannot fail
  where it was written, after one that can, would: that adds no error either (section 3 covers
  any order in which those that can fail keep their order and those that cannot only move
  earlier), but wherever a rule leaves one so it loses the guard written after what it guards
  (`10 / x = 2 AND x <> 0`), so it would need a price (what each costs and keeps) and would make
  which guard works follow it. Apart from the rule, an `IN` of constants searched in its list
  sorted once when the plan is made would cut f's and e's cost wherever such an `IN` stands.

Nothing was changed for the measurement but the test; the planner and the executor are as step 3
left them.

*Gate 2, yours* (cases d to g are slower by more than 2%; the plan's three cases are not): keep
the switch on by default as built, with the cost entered in `docs/remaining_work.md` (and the
`IN` searched sorted there as a remedy of its own); or make `FilterOrder::Written` the default,
giving up cases b and c and the guard, and turning back the scripts' rewritten expectations, the
re-blessed `explain/` lines and the guide's section 5.6; or a price that leaves a costly
conjunct that cannot fail after a cheap one that can, planned first, trading the guard where it
does.

**Gate 2, decided by you** (6 December 2026): **the switch stays on by default, as built**
(the first choice). A filter whose conjuncts all cannot fail costs nothing (case a), and the
cases where the order matters gain most (b and c), with the guard written after what it guards
working. With ordinary comparisons the cost is modest even in the case made to find it, 2 to 8%
on a scan (d, g); most of e's and f's comes from `eval::in_list` searching 100 elements in turn,
which a search of a list of constants sorted takes away wherever an `IN` stands, entered in
`docs/remaining_work.md` as work of its own, rather than a price in the rule that would make
which guard works follow the statistics (the third choice) or the order written that gives up b,
c and the guard (the second). No code changed at the gate.

**After the review** (6 December 2026), a review of the whole work after gate 2, its findings
checked against the code and all fixed at your word:

1. **A subquery's runs priced in the order written.** `sub::decided` is asked before
   `conditions::rewritten` and `joined` order the list, and `sub::runs_for` took the rows
   reaching a conjunct's subquery as the block's rows over the shares of it and every conjunct
   written after it; in the order evaluated, a conjunct that cannot fail written after it runs
   before it, so its runs were priced too many, against gate 1's decision that the estimate
   follows the order evaluated (an `EXISTS`, `NOT EXISTS`, `IN` or `NOT IN` weighed by
   statistics, made a set where it would not be written the other way round). Fixed:
   `runs_for` takes the order (`Choices::filter_order()`) and, in the order evaluated, leaves
   out of the shares after it the conjuncts that cannot fail at its place
   (`written_places`, as `waiting` beside it). The report run again over the tests and the
   script files: no plan moved beyond step 2's (its one new entry the later
   `a_read_the_order_moves`'s), so no statement of theirs stands where it decides; a test of
   its own, `widened::the_runs_in_the_order_evaluated` (an `IN` written before `c = 7`, which
   no read answers: the runs, as written the other way round; as written, the set), which
   fails with `runs_for` on the order written. Step 2's claim corrected above.
2. **The report's hook removed** (`report_moved` and its call in `plan_with`), its job done:
   the only read of the environment in the planner, and planning every statement twice it
   failed the tests that count what a plan reads.
3. **`Known::Joining` tested**: `a_keyed_hold_and_a_lookup` claimed a lookup's known value
   pointing at its conjunct, but its lookup's value was an outer column, which leaves the
   filter. A case added, `u.k = t.k + 1` written before `u.y <> t.x`: `Joining(1, Right)` in the
   order evaluated, `Joining(0, Right)` as written, the rows of the reference both ways.
4. **Nits**: `evaluation_order` returns at once for a list of fewer than two (no look at
   `fails()`, no allocation); a comment in `conditions::estimate_of` said the filter is in the
   order written; `write_model` and `write_oracle` ask `filter_order()` and not whether the field
   is `None`; and `docs/client/sql.md`, section 5.6, says that a part of constants that succeeds
   is folded and is then a constant, which cannot fail.
