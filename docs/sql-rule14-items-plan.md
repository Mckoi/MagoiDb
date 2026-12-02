# A select item's subquery under rule 14, by the index that holds the keys: design plan

A follow-up to `docs/sql-ordered-reads-plan.md` (stage 7), from its gate 2. Stage 6's rule
14 (`docs/sql-subquery-joins-plan.md`) made no subquery of a block of one table with sort
keys and a `LIMIT` a join; stage 7 lifted it (its section 13), and gate 2 then held a
subquery in a select item to the window: never made a join where the block sorts whatever,
else asked with the window's rows. That fixed four losses (up to 787 times) and lost one
win, 4.7 times, where an index holds the keys but the window is past the executor's budget
for one table. This plan takes that win back with one heuristic.

```text
SELECT o.id, (SELECT count(*) FROM inner_t i WHERE i.q = o.id) FROM outer_t o
ORDER BY o.s LIMIT 1000
  outer_t: 10,000 rows, an index on s; inner_t: 10,000 rows, no index on q

                       part seven B (before gate 2)   gate 2 (now)       this plan
the item               made a join                    a run each row     made a join
the block              loops in order through         one table          loops in order
                       outer_t_s, the set held                           (as before gate 2)
rows walked            1,388,379 (not analysed)       6,578,350          about 1.4 million,
                       1,483,364 (analysed)           6,987,257          to be measured
against the rule
as it was              x0.21                          x1.00
```

**Status:** written on 1 December 2026 against the working tree (stage 7 built, not yet
committed). **Not built.** Reviewed on 1 December 2026 (section 10): recommended to skip
rather than build as a standalone heuristic. Its [assumptions](#assumptions) are open: each
gives the other choice. **Left unbuilt at the new-reads plan's gate 1** (2 December 2026, the
user's decision): its part A ran this plan's case with every way one plan, so it does not
decide it; entered in `docs/remaining_work.md`, section 8, "What stage 8 leaves".

## 1. What goes wrong today

`sub::decided` asks the rule of a block rule 14 is of (one source, sort keys, a window)
through `sub::runs_in_order`, which answers with the rows a read in the keys' order may
read, or `None` where "the block sorts whatever is done". Gate 2's `item_asked` then makes
a select item's subquery a join only where that answer is some: with `None` it is never
made (`Asked::Runs`, `item_asked` `None`).

`runs_in_order`'s answer is the executor's test for one table: an index that holds the keys
(`holders`), and the window within its budget, `order::expected`'s `within`, `end * by_id <
length && rows * by_id < length`, `by_id` the estimate's price of a row by id (`BY_LENGTH`,
64 a row up to 300,000 rows). On `outer_t`'s 10,000 rows a window of 157 rows or more is
past it; on a table of 2,000 rows, 32 (by hand, and run: the item is made at `LIMIT 31` and
not at `LIMIT 32`, the block's plan reading `p_a` in its order at both).

That test is right for the block as it stands, one table whose read the executor gives up
on. It is not the test the block faces once the item is a join. Then the block is two
sources, the table and the set held, and `ordering::best` weighs the loops read in the
keys' order against the same loops sorted, by cost: and the loops sorted look the set up
for every row of the table. Part seven B's numbers, at `LIMIT 1000`:

| | Estimate | Measured |
| --- | --- | --- |
| The join read in order (`gives up after: 4000 rows of outer_t`) | 375,274 | 1,388,379 |
| The same join sorted (as estimated for keys `u`, no index) | 3,021,250 | 12,962,587 |
| The item run for each of the window's rows (the rule as it was) | 10,010,024 | 6,440,774 |

So `ordering::best` takes the read in order, and the item made a join is 4.7 times cheaper
than its runs; but `runs_in_order` never lets the item be made.

## 2. The heuristic

For a select item's subquery of rule 14's block, ask whether an index holds the keys, not
whether the read is within the executor's budget:

- **An index holds the keys** (any `holder` of `runs_in_order`, under the columns its ranges
  fix): the item asked with the window's rows (`Asked::InOrder(count)`), as gate 2 asks it
  where the read is within the budget. Made where the stage 6 rule says so: in the rule's
  first case (no index answers the correlation) where the window is at least `SET_MAKING`.
- **No index holds them**, or the block groups, is `ordered`, or is under the heuristic's
  switch off: as gate 2 has it (never made where the block sorts whatever; a `SELECT
  DISTINCT`'s as any block's).
- **A conjunct of the block left holding a subquery** (one no mark made a join): no item
  made. A join with such a conjunct is read in order only by section 6's second fallback,
  so the join would sort and look the set up for every row, the loss gate 2 fixed. Section
  13 holds the conjuncts to the same rule.

The conjuncts are untouched: past the budget they are asked as any block's, as now.

**Why it is safe, by hand.** The join is made, then turned away from its read in order by
`ordering::best`'s margin, only where `EXPECTED_TIMES` times the window's rows, read by id
and each looking the set up, pass the same loops sorted: on `outer_t`, `4W(64 + 301) >
10,000 * 301 + 10,000`, a window past about 2,070 rows, a fifth of the table (`301` the
estimate's lookup of a set of 1,000 rows, `HOLD` 0.3 a row tried). There the join sorts and
costs what it measured at keys `u`, about 13.0 million rows walked, whatever the window;
the item's runs cost the window times one run, 6,440 measured: 13.3 million at 2,070 rows.
So at the edge the two are about even, and past it the join is the cheaper. The lookup of a
held set measured about four times its estimate (1,300 against 301), which moves the edge,
not the evenness: the read in order is taken on the estimate, and costs the window's rows
times the measured lookup, still a fraction of the runs. The measurement holds this
(section 5).

## 3. The code

- **`sub::runs_in_order`** returns what it found apart: `InOrderRuns { held: bool, n:
  Option<f64> }` (or an enum `Sorts`, `Held`, `Within(f64)`), `held` where any holder holds
  every key, `n` as today. Not inlined, as now; nothing more is cloned or walked.
- **`sub::decided`**: `asked` from `n` as today. `item_asked` gains the case `(true,
  Asked::Runs)` with `held` and the switch on: `Some(Asked::InOrder(count))`. The marks are
  sorted conjuncts first where `held` too, not only where `asked.in_order()`, so that every
  conjunct is decided before an item; and an item is passed over where a conjunct of the
  block still holds a subquery (`Bound::holds_subquery` over `block.conjuncts`, the one
  walk `every_conjunct` uses).
- **The switch**: `InOrder::items_held`, in `ALL`, off in `NONE`, decided in
  `Choices::in_order()` as the plan's others are. Off, every plan is gate 2's.

No executor change: the join and its read in order are stage 7's.

## 4. Tests

- **`in_order::rule_14_lifted`**: on `p` (2,000 rows, `p_a`) and `q` (1,000 rows, no index
  on `a`), `SELECT p.a, p.id, (SELECT max(q.c) FROM q WHERE q.a = p.b) FROM p ORDER BY p.a
  LIMIT 40`: the item made a join, the plan reading `p_a` in its order, the rows the rule's
  as it was by the rule of ties; with `items_held` off, not made. `LIMIT 5` (within the
  budget) and `ORDER BY p.c` (no holder) as gate 2's. The same at `LIMIT 40` with a conjunct
  left holding a subquery (`AND p.id NOT IN (SELECT q.c FROM q WHERE q.a > p.b)`, no
  correlating equality): not made.
- **`subjoin_oracle`'s section 13 check**: its windows (`LIMIT 1` to `5` on `k1`) stay
  within the budget, so a second generator (`support`'s rule: drawn apart, so that the
  statements drawn before are drawn as they were) draws windows of 40 to 400 on a table of
  2,000 rows, each as chosen at the four factors and under the one-row budget, and with the
  switch off, against the reference.
- **Deliberate breaks**: the switch's case asked with `n` in place of the window; the
  conjunct check removed; the marks left unsorted where `held` (with a test whose item is
  numbered before its conjunct, if one can be written; else listed as covered by
  `CHECK_UNDO` alone).
- **`depth`**: a pass of the deepest shape with the heuristic taken (scalar subqueries
  nested, each a window past the budget), on 448 KiB, as stage 7's step 12 ran.

## 5. The measurement and the gate

`tests/costs.rs`' part seven B, rule 14's scalar form (`SQL_COSTS_B=rule14
SQL_COSTS_FORMS=scalar`), its windows widened to 1, 10, 100, 1,000, 2,500 and 5,000 (a
`SQL_COSTS_LIMITS` list, the four new ones run only for the scalar form, so that the other
forms are run as before), and a way more, `items held off`. On the laptop server at
100,000 rows, not analysed and analysed (about 10 minutes, part B's scalar run took 4), and
at 1,000,000 rows for `LIMIT 1000` and `2500` alone (the rule's forced ways past the
cutoff run once).

**Gate** (yours): the heuristic kept where its window past the budget (keys `s`, `LIMIT`
1,000, 2,500 and 5,000) is cheaper than gate 2's or within 1.2 times of it, and nothing
within the budget moves; else dropped, or held to a window no more than a share of the
table (the edge section 2 works out), a number set from the measurement.

## 6. The stack

`runs_in_order` gains a flag and `decided` a check over the block's conjuncts, the walk
`every_conjunct` already makes: neither recurses, and `decided` sits under every level of
subqueries as it does. The `depth` pass of section 4 holds it.

## 7. Documentation

- `docs/client/sql.md`: rule 14's paragraph (a subquery in a select item, where an index
  holds the keys, asked with the window's rows whatever the window; never made where a
  condition is left holding a subquery).
- `.claude/rules/sql.md`: `plan/sub.rs`'s line (`item_asked`, `held`), the status, and this
  plan in `paths`.
- `docs/remaining_work.md`: section 1, and "What stage 7 leaves", the blind spot's item
  case taken (the conjuncts' left).
- `AGENTS.md`: "Plans not built yet", and the plan in the `sql.md` line.

## 8. Build order

1. **The switch, the code and the tests** (sections 3 and 4), with the deliberate breaks.
2. **The measurement and the gate** (section 5).
3. **The guide, the rules files and the tidy-up** (section 7), the gate's decision in each.

## 9. Later, and not taken

- **The conjuncts' blind spot**: an `EXISTS` at `LIMIT 10` 18.7 times and a `NOT IN` at
  `LIMIT 1` 3.9 times the rule as it was, where the set made turns the read in order away
  (`docs/remaining_work.md`, "What stage 7 leaves"). The block's read and its subqueries
  decided together would take both; this plan takes only the item's case.
- **The join priced, not ruled**: two runs to make the set and the window's rows times a
  lookup of the set, against the window's rows times a run. It gives the same answers on
  part seven B's cases, needs `decided` to price a join it has not made, and rests on the
  lookup of a held set, measured four times its estimate.
- **A held set's lookup priced as measured** (about 1,300 rows walked against the
  estimate's 301 for a set of 1,000 rows), which this plan's edge rests on.

## 10. Review (1 December 2026)

**Recommendation:** do not build this plan; leave the gap in `docs/remaining_work.md` and
spend the effort on the deeper fixes below.

1. **Narrow payoff.** The heuristic helps only a narrow band of queries: one table, `ORDER BY`
   on an indexed column with a `LIMIT` past the one-table executor budget (`length / 64`, about
   1.56 % of the table) and below the join's ~20 % margin cutoff, with a correlated scalar
   subquery in a select item whose correlation has no index on the inner table and with no
   conjunct left holding a subquery — recovering one ~4.7 times win.
2. **Regression hole on `OFFSET` and selective unindexed `WHERE`.** Section 2's "Why it is
   safe, by hand" assumes `OFFSET = 0` and no selective unindexed `WHERE`. Today,
   `sub::runs_in_order`'s `within` check uses `end = offset + count`, which blocks large-offset
   queries. Dropping `within` and checking only `held` and `window.count >= SET_MAKING` opens
   three losses:
   - `ORDER BY o.s LIMIT 10 OFFSET 5000` on 10,000 rows (`held` true, `count = 10 >= 2`) makes
     the item a `LEFT JOIN`; `ordering::best` sees `end = 5010`, turns away the ordered read,
     and sorts the full `10,000 x 10,000` nested-loop join (about 13 million rows walked
     against ~64,000 for 10 runs, ~200 times slower — the failure mode gate 2 fixed).
   - Even where `ordering::best` takes the ordered read (`OFFSET 1000 LIMIT 5`), a join probes
     the held set for all `offset + count` rows (1,005), whereas an unjoined select item runs
     only `count` (5) times (~40 times slower).
   - A selective unindexed `WHERE` can likewise push `ordering::best` past its margin so the
     join sorts every kept row instead of running the item `LIMIT` times.
3. **Patches a symptom of two deeper causes** already in `docs/remaining_work.md`:
   - Held sets are probed by nested loop (`O(N * G)`) rather than hashed or indexed (`O(1)` a
     probe); once held sets are indexed or hashed, the nested-loop cliff largely disappears.
   - `sub::decided` decides subqueries before `ordering::best` chooses the block's read — the
     same blind spot behind the larger 18.7 times (`EXISTS`) and 3.9 times (`NOT IN`) conjunct
     losses, which this plan leaves untouched.
4. **Disproportionate ceremony.** Although the code change in `src/sql/plan/sub.rs` is small
   (~30 lines), the plan adds another `InOrder` switch (`items_held`), another `subjoin_oracle`
   generator, deliberate breaks, stack-depth runs, a 100,000 / 1,000,000-row benchmark and
   gate, and updates across four documentation files for a narrow heuristic likely to be
   superseded by held-set indexing or joint planning.

**If built anyway:** guard section 2 against `OFFSET` (require `window.offset == 0`, or bound
`offset` relative to `count`) and add `OFFSET` and selective unindexed `WHERE` cases to
section 5's measurement before opening a gate.

## Assumptions

**Mine.** Each has its other choice. None is confirmed yet.

1. **A select item's subquery alone**; the conjuncts' test stays the executor's budget.
   *Other choice:* the conjuncts asked the same way, past the budget with `n` the window
   (their losses have another cause, section 9).
2. **The test is a holder, not a price**: an index that holds the keys is enough.
   *Other choice:* the join priced against the runs (section 9's second point).
3. **No item made where a conjunct is left holding a subquery.** *Other choice:* made
   anyway, the join then read in order only by the same loops sorted, where they are within
   `SAME_LOOPS_TIMES`.
4. **Behind a switch**, `InOrder::items_held`, on by default, kept or dropped at a gate
   after a measurement. *Other choice:* no switch and no gate, the tests alone.
5. **Measured at 100,000 rows, and at 1,000,000 for two windows.** *Other choice:* 100,000
   rows alone, as gate 2's rerun was.
6. **One plan, its own file**, though it is stage 7's follow-up. *Other choice:* a section
   added to `docs/sql-ordered-reads-plan.md`, which is built and history.

## Implementation notes

None yet.
