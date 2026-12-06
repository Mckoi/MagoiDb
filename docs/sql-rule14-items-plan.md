# A select item's subquery under rule 14, made a join with its set keyed: design plan

This plan follows on from `docs/sql-ordered-reads-plan.md` (stage 7), from its gate 2, and
rests on `docs/sql-new-reads-plan.md` (stage 8), section 4.

Rule 14's block is a query of one table with sort keys and a window (`ORDER BY` and `LIMIT`).
Where that block sorts whatever is done, gate 2 never makes a subquery in its select items a
join. Made into a join, its set was tried row by row for every outer row before the sort:
787 times slower than running the subquery for each row of the window, at `LIMIT 1`. Since
stage 8, the set is held keyed, so a probe costs about one row read.

Planned on 10,000-row tables, the join that the item makes now reads 20,000 rows from the
tree at every window planned, 1 to 2,500 rows. Running the subquery for each row of the window reads 10,000 rows
for each of those rows. This plan first measures whether that holds in time, on the laptop
server. Then, as gate 1 decides, it lifts gate 2's rule for the item, with a price where a
probe for every kept row would cost more than the window's runs.

```text
SELECT o.id, (SELECT count(*) FROM inner_t i WHERE i.q = o.id) FROM outer_t o
ORDER BY o.u LIMIT 10
  outer_t, inner_t: 10,000 rows each, not analysed; no index on u, none on q

                     today (gate 2's rule)           the item made, the set keyed
the item             run for each of the 10 rows     a set grouped by q, held keyed
the block            outer_t scanned and sorted      outer_t scanned, a probe a row, sorted
rows read            110,000                         20,000
  at LIMIT 1000      about 10 million (by hand)      20,000
```

These are rows read from the tree on the simulated cluster, not times (section 12); a probe
and the sort read no row.

**Status:** rewritten on 5 December 2026 at the user's word, around the keyed set. It
replaces the first version of 1 December 2026, which made the item a join only where an
index holds the keys. Section 12 keeps that version's record, its review and the check
against the code that led to this rewrite. Its twelve [assumptions](#assumptions) were
confirmed by the user as written the same day, after a review of the rewrite whose four
watch-outs are folded into sections 2 to 4 (section 12). **Built by 6 December 2026, its four
steps**: gate 1 took the rule and section 3's price, the set's making at 4.0 times its read
(`ITEM_SET_MAKING`), and the price within the budget too; gate 2 kept `InOrder::items_sorted`
on by default as built (the user's decisions; its Implementation notes).

## 1. What happens today

`sub::decided` asks a block that rule 14 is of (`rule_14`: one source, sort keys, a window)
through `sub::runs_in_order`. That function gives the rows a read in the keys' order may
read: `EXPECTED_TIMES` (4) times what `order::expected` expects, where an index holds the
keys within the executor's budget. That budget is `end * by_id < length`, `end` being the
window's `wanted()` (offset plus count) and `by_id` being `BY_LENGTH`'s 64 up to 300,000
rows. The function gives `None` where the block groups, is a `SELECT DISTINCT`, is `ordered`,
or no index holds the keys within the budget: "the block sorts whatever is done".

A select item's subquery is then asked through `item_asked`:

- **Read in order** (`Asked::InOrder(n)`): asked with the window's count,
  `Asked::InOrder(count)`. In the rule's first case, where no index answers the correlation,
  it is made where the count is at least `SET_MAKING` (2). Where an index answers the
  correlation, on a table analysed, it is weighed by `indexed_takes` with the set priced
  keyed (`Says::Keyed`, `NewReads::rule_keyed`). It is made only once every conjunct's set
  stands.
- **Sorts whatever is done** (`Asked::Runs`): never made, but in a `SELECT DISTINCT`, which
  makes its items for every row and so is asked as any block's.
- **Without the heuristic** (`InOrder::runs_expected` off): the rule's first case alone.

Gate 2 chose the second case (1 December 2026) from part seven B at 10,000 outer rows. The
scalar item, keys `u` (no index), correlated by `q` (no index), made into a join, was 787
times the runs at `LIMIT 1` and 167 times at `LIMIT 10`. Its set was tried for every outer row
before the sort: 13 million rows walked, against 17,000 and 75,000 for the runs.

Since stage 8 (`docs/sql-new-reads-plan.md`, section 4, on since its gate 1 on 2 December
2026), a later held step is keyed by the equalities that join it: `Reading::Held`'s `keyed`,
read by `exec/join.rs`' `probe`. The estimate prices it in `plan/choose.rs`:
- a probe at `KEY · log2 S` rows walked;
- the key at `KEY · S · log2 S`, made once;
- each row held at `HOLD`;
- each row a probe matches, tried at `TRY`.

`KEY` is 0.1 and has not been measured; `HOLD` is 0.25 and `TRY` 0.3.

Planned again on 5 December 2026 (section 12), the item made into a join is keyed across its
`LEFT` join (`keyed by: s0.q = o.id`), and `ordering::best` sorts it rather than reading it in
order. It did so at every window planned: keys `s` (an index) at 100 to 2,500 rows, keys `u` at
1 to 1,000. Within the budget (`LIMIT 100` and 156 on keys `s`), today's defaults already make
the item and take this sorted keyed join, with no price on its probes.

## 2. Step 1: the measurement, first

Part eight's `eight_rule14` (`src/sql/tests/costs.rs`, `sql_costs_part_eight`,
`SQL_COSTS_EIGHT=rule14`) is widened. The planner does not change: `Weigh::Always` makes every
candidate, the item among them, as the probe of section 12 did.

**Ways**, each recorded with its plan's shape (sorted, or read in order, and how far):
- **as chosen**: today's defaults;
- **item made**: `weigh: Some(Weigh::Always)`;
- **item made, keys off**: the same with `NewReads { keyed: false, ..NewReads::ALL }`;
- part eight's ways for rule 14 as they are (`keys off`, `rule as it was`, `runs expected off`).

**A baseline for each case**: the same statement without its item (`SELECT o.id FROM outer_t o
ORDER BY ... LIMIT ...`), as chosen. Two differences are then the two sides any price
compares, measured:
- the join's side: item made − baseline;
- the runs' side: as chosen − baseline.

**Cases**, each the scalar item `(SELECT count(*) FROM <inner> i WHERE i.<column> = o.<outer
column>)`:

- **A. The plan's own case.** `outer_t` and `inner_t` (`load_seven_b`); keys `s` (an index)
  and `u` (none); correlated by `q` (no index) and `r` (an index); windows 1, 2, 4, 10, 100,
  1,000, 2,500 and 5,000. The rule makes the item from a count of 2 (`SET_MAKING`), so 2 and 4
  measure its edge. The windows come from a new `SQL_COSTS_LIMITS` list, read for this group
  alone, so that the other forms run as before.
- **B. An offset.** `LIMIT 10 OFFSET n / 20` and `LIMIT 1000 OFFSET n / 20` (half of
  `outer_t`), keys `s` and `u`, correlated by `q`. This is the first version's review's case.
- **C. A selective condition no index answers.** `WHERE o.v = 3` (a tenth), `LIMIT 10` and
  `1000`, keys `s` and `u`, correlated by `q`.
- **D. A long outer table and a short inner one.**
  - `lines` (`n` rows) against `short_t`, `n / 1,000` rows. `eight_rule14` adds `short_t`
    after `load_seven_b` and before `analyze_six`, so that the analysed pass includes it: its
    `q` is a spread of `lines`' ids, with no index on it.
  - The item is `(SELECT count(*) FROM short_t t WHERE t.q = l.id)`. It is correlated on
    `l.id`, which no two rows share, so `Runner::answers` keeps no answer that another row
    takes and every row of the window runs.
  - Sorted by `l.v` (no index: the block sorts) and by `l.at` (`lines_at` holds it: within
    the budget at these windows), `LIMIT 10` and `1000`.

**Sizes.** `SQL_COSTS_ROWS=100000`, not analysed and analysed: `outer_t` and `inner_t` 10,000
rows each, `lines` 100,000, `short_t` 100. Then `1000000` for case A at `LIMIT 1000` and 5,000
(keys `s` and `u`, correlated by `q`) and for case D: `outer_t` and `inner_t` 100,000 rows
each, `lines` 1,000,000 and `short_t` 1,000.

These run on the laptop server, which is the target hardware. A way past 20 times the fastest
is stopped (`SQL_COSTS_CAP=20`), and a way whose plan an earlier way ran is not run again
(`form_six`).

**Recorded beside the times:** a probe's cost as measured. A statement of the set alone
(`SELECT q, count(*) FROM inner_t GROUP BY q`) is timed too, and the probe's cost is (item made
− baseline − the set alone) over the rows the block keeps, from keys `u` only, where the
baseline also scans and sorts. That number is for `KEY`, not set here (section 11).

### Gate 1 (the user's decision), its criteria set before the numbers

"Past the budget" means a case whose recorded plan as chosen does not make the item; by the
arithmetic, keys `u` at every window, and keys `s` from 157 rows at 10,000 and from about 1,563
at 100,000, though a condition's share can move that edge (case C). "Within the budget" means a
case whose plan as chosen makes the item, through `Asked::InOrder(count)`.

The criteria below are read in order, and the first that holds decides. Criteria 1 to 3 count
only the cases the rule would make: correlated by `q`, at counts of `SET_MAKING` or more.
`Weigh::Always` also makes the cases correlated by `r`, which the rule weighs by `indexed_takes`
(analysed) or refuses (not analysed). Those are measured to see where the join wins, and at step
3 `indexed_takes`' verdict under the heuristic is checked against them.

1. **Withdraw the plan** where the item made, keyed, is no faster than as chosen in at least
   half of case A's cases past the budget at windows of 10 or more, keys `s` and `u`. The entry
   in `docs/remaining_work.md` then says why.
2. **The rule alone** (step 2 without section 3's price) where the item made is faster than as
   chosen, or within 1.2 times of it, in every counted case past the budget, cases B, C and D
   included.
3. **The rule and the price** where a counted case past the budget loses by more than 1.2 times;
   case D is the one expected to. Section 3's price is checked by hand against that case's two
   measured sides before it is built.
4. **The price within the budget too** where the path built today (case A at up to 156 rows on
   keys `s`, and case D sorted by `l.at`) loses by more than 1.2 times against the runs read in
   order (part eight's `rule as it was` way gives them). This is assumption 5's other choice.
   `decided` runs before `ordering::best`, so within the budget it cannot know whether the
   join will be read in order (about `EXPECTED_TIMES` times the window's rows probed) or
   sorted (`K` probed). The price there must not charge `K` probes to a join read in order,
   such as case D sorted by `l.at` at `LIMIT 10`, which makes the 100-row set once and probes
   about 10 rows. So the criterion first reads, from the recorded plans, whether the loss was
   a sorted join near the budget or a join read in order, and the price's form within the
   budget follows from that.

## 3. The heuristic (step 2, as gate 1 decides)

**Asked.** A select item's subquery of rule 14's block that sorts whatever is done, the block
neither grouping nor `ordered` (a `SELECT DISTINCT` is asked as any block's, as today), is
asked with the window's rows, `Asked::InOrder(count)`, as gate 2 asks it within the budget:
- in the rule's first case it is made where the count is at least `SET_MAKING`;
- where an index answers the correlation, on a table analysed, it is weighed by
  `indexed_takes` with the set priced keyed.

A conjunct left holding a subquery does not stop it: the block sorts either way, and that
conjunct runs for every row that reaches it whether or not the item is a join.

**Priced** (only where gate 1's criterion 3 holds). Once the item's set is read, the join is
kept where

```text
SET_MAKING · C + KEY · S · L + HOLD · S + K · (KEY · L + TRY) <= W · R,   L = log2 max(S, 1)
```

- `C` is the set's estimated cost, its read of the inner table;
- `S` is its estimated rows;
- `K` is the rows the block keeps, which reach the join before the sort (the block's
  estimate, as `runs_for` costs it);
- `W` is the rows its items are made for (`runs_for` of the item: the window's rows);
- `R` is a run's estimated cost, `estimate::of` of the subquery's own plan, taken before the
  set is applied. A scalar's grouped set matches one row a key, hence the one `TRY`;
- `L` floors `S` at one row, as `indexed_takes` does (`set.max(1.0).log2()`), so that an
  estimate under one row gives no negative logarithm.

The price moves the rule's edge above `SET_MAKING`. On two tables of 10,000 rows, not
analysed (`S` guessed at 1,000), with `C = R`, the set's making alone equals the runs at a
count of 2. The key, the hold and the probes take the break-even to a count of about 4, by
hand; step 1's windows of 2, 4 and 10 show whether that matches the time.

Where the price fails, the set is undone as a set past `HOLD_BYTES` is undone. Where any
number is not estimated (a NaN, under choices that estimate nothing), it is not priced and is
taken as the rule says.

**Within the budget**, the path built today is left as it is, unless gate 1's criterion 4
holds; then the same price applies there, `K` the rows it keeps.

## 4. The code

- **The switch.** `InOrder::items_sorted`: on in `ALL`, off in `NONE`, decided in
  `Choices::in_order()` as the others are. Off, every plan is gate 2's.
- **`sub::decided`.** `item_asked`'s arm `(true, Asked::Runs)`, for a block with no grouping,
  not `ordered` and not a `SELECT DISTINCT`, with the switch on, gives
  `Some(Asked::InOrder(count))` and marks the item to be priced. `runs_in_order` does not
  change; the block's grouping and `ordered` are read from the block, since `None` does not
  say which.
- **`sub::item_priced`**, not inlined (it sits under every level of subqueries).
  - **Before `apply`**, on the block as it is, `K`, `W` and `R` are worked out: `K` and `W`
    through `runs_for`, from the block's numbers, gathered once and kept in `ruled` where the
    rule did not already gather them; `R` from the subquery's plan. After `apply`, the block
    holds the set as a source, which `ruled` does not count until the set is kept, so
    `runs_for` (a `Problem` that reads a length for each source) would read past
    `ruled.lengths`.
  - **After `block::read_derived`**, where `past` is worked out, the price is checked with the
    set's `S` and `C`. A set it refuses is undone by `undo`: the item's is the last set
    applied, and an item's is never among a conjunct's `applied_all`.
- **No executor change.** The join, its key, its probes and the sort are stage 8's.

## 5. Tests

- **`in_order::rule_14_lifted`**, on `p` (2,000 rows, an index `p_a`) and `q` (1,000 rows,
  none on `a`):
  - `item("c", 5)`, a block that sorts (no index of `c`), is made with the switch on and not
    made with it off;
  - `item("a", 40)`, an index past the budget (2,000 / 64 is 31 rows), is made;
  - `item("c", 1)`, under `SET_MAKING`, is not made;
  - the price: against a table of 5 rows, `LIMIT 2`, `K` = 2,000 rows times a probe of about
    0.53 is about 1,060, past `W · R` = 10, so it is refused, worked by hand in the test.

  Each case's rows are held against the rule as it was, by the rule of ties.
- **`subjoin_oracle`'s section 13 blocks.** Its tables are short, so its blocks sort whatever
  is done, and its items are among the candidates. The statements are drawn as before, now
  checked with `items_sorted` off as well.
- **Deliberate breaks:**
  - `K` taken as `W` (the probes for the window alone);
  - the price's undo skipped;
  - a grouping block let in;
  - the switch's case asked with `wanted()` in place of the count.
- **`depth`.** A pass of scalar items nested, each of a block that sorts with its item made,
  on 448 KiB.
- **Scripts.** One statement in `sqltests/explain/` pinning the sorted keyed join. A pinned
  plan that moves stops step 2 and is listed.

## 6. Step 3: the measurement again, and gate 2

Step 1's cases are run again with these ways: as chosen (the heuristic on), `items_sorted` off
(gate 2's rule) and item made.

**Gate 2** (the user's decision). The heuristic stays on by default where no case past the
budget is slower than with it off by more than 1.2 times, and the windows of `SET_MAKING` or
more gain. Otherwise it is dropped, or a margin on the price is set from the numbers.

## 7. The stack

`decided` holds one more flag and one call that is not inlined. The price reads numbers and
recurses over nothing. `depth`'s pass (section 5) holds it.

## 8. Documentation

- `docs/client/sql.md`: rule 14's paragraph. A block's select item that sorts whatever is done
  is made a join by the rule with the window's rows (and priced, if built). The sentence on
  787 times is rewritten as of the key.
- `.claude/rules/sql.md`: `plan/sub.rs`' line (`item_asked`, `items_sorted`, `item_priced`),
  `Choices`' list of `InOrder`, and the status.
- `docs/remaining_work.md`: section 1; section 3 (the assumptions); "What stage 7 leaves" (the
  blind spot's item case, taken); "What stage 8 leaves".
- `AGENTS.md`: "Plans not built yet", or the last built.

## 9. Build order

1. **The measurement** (section 2), `src/sql/tests/costs.rs` alone, then gate 1.
2. **The switch, the code and the tests** (sections 3 to 5) as gate 1 decides, with the
   deliberate breaks; a pinned plan that moves is listed.
3. **The measurement again**, then gate 2 (section 6).
4. **The guide, the rules files and the tidy-up** (section 8), each with the gates' decisions.

## 10. Beyond the planner

- **Large values by reference** (`docs/sql-server-plan.md`, section 7). `block::refer` gives a
  BLOB column's large values by reference only from a `Node::Query` of one table. With the item
  made into a join, the statement's bare BLOB items are loaded whole, as every item made a join
  is today.
- **Memory** (`docs/sql-stop-plan.md`). The set held, and its key, count against
  `sql::Limits`' memory. The runs hold only the answers kept by their captured values
  (`Runner::answers`, up to `KEPT_RUNS`).

## 11. Later, and not taken

- **A grouping block's and an `ordered` block's items**, past the budget.
- **The conjuncts' blind spot**: the set made turns the read in order away (part seven B, before
  the key: an `EXISTS` at `LIMIT 10` 18.7 times and a `NOT IN` at `LIMIT 1` 3.9 times). The
  block's read and its subqueries decided together would see it.
- **The runs priced with the answers kept** (`Runner::answers`), as for `Weigh::Chosen`
  (`docs/remaining_work.md`, "What stage 8 leaves").
- **`KEY` measured**: step 1 records a probe's cost, but setting `KEY` belongs to the new
  reads' numbers.

## 12. History

**The first version** (1 December 2026, from stage 7's gate 2) made the item a join only where
an index holds the keys past the executor's budget (`InOrder::items_held`). It measured one
case in part seven B at `LIMIT 1000`, keys `s`, correlated by `q`, the set tried row by row.

| | Estimate | Measured |
| --- | --- | --- |
| The join read in order (`gives up after: 4000 rows of outer_t`) | 375,274 | 1,388,379 |
| The same join sorted (as estimated for keys `u`, no index) | 3,021,250 | 12,962,587 |
| The item run for each of the window's rows | 10,010,024 | 6,440,774 |

It argued by hand that `ordering::best` would keep the join read in order up to a window of
about 2,070 rows, the lookup of a set of 1,000 rows priced at 301 (`TRY` 0.3 a row tried) and
measured at about 1,300.

**Its review** (1 December 2026) recommended skipping it:
1. A narrow payoff: one 4.7-times win.
2. Losses at an `OFFSET` and under a selective condition no index answers. At `LIMIT 10
   OFFSET 5000` the join sorted would walk some 13 million rows against 64,000 for 10 runs;
   at `OFFSET 1000 LIMIT 5`, about 40 times.
3. A symptom of two deeper causes: held sets probed row by row, and a block's subqueries
   decided before its read.
4. Too much ceremony for a narrow heuristic.

**Left unbuilt at the new-reads plan's gate 1** (2 December 2026, the user's decision). Part
eight A ran rule 14's forms again with the key. In 20 of the 24 scalar cases every way was one
plan, this case among them (6.7 and 7.0 million rows walked): no way made the item past the
budget.

**Checked against the code** (5 December 2026). The code was as the first version described
it, but the set had since been keyed. A throwaway test, removed after, planned and ran the case
on 10,000-row tables, not analysed, with an index on `outer_t.s` and none on `inner_t.q`:

| Case | Today (as chosen) | Item made, keyed | Item made, keys off |
| --- | --- | --- | --- |
| keys `s`, `LIMIT 100` and 156 (within the budget) | the keyed join, sorted | sorted | read in order, `gives up after` 4× |
| keys `s`, `LIMIT 157` and 1,000 | runs | sorted | read in order |
| keys `s`, `LIMIT 2500` | runs | sorted | sorted |
| keys `u`, `LIMIT 1`, 10 and 1,000 | runs | sorted | sorted |
| rows read, keys `u`, `LIMIT 10` | 110,000 | 20,000 | 20,000 |
| rows read, keys `u`, `LIMIT 1` | 20,000 | 20,000 | 20,000 |
| rows read, keys `s`, `LIMIT 10 OFFSET 5000` | 110,000 | 20,000 | 20,000 |

So the holder test no longer separated anything: keyed, the item's join is one plan whether or
not an index holds the keys. The review's first deeper cause was built, and its losses had been
priced with the probe that walked the set. The user had the plan rewritten around the key, the
same day.

**A review of the rewrite** (5 December 2026) recommended confirming all twelve assumptions as
written, and the user confirmed them. Each of its four watch-outs was checked against the code
and folded in:
1. `item_priced` works out `K`, `W` and `R` before `apply` (section 4): after it, `runs_for`
   would read a length for the set that `ruled` does not hold yet.
2. Gate 1's criterion 4 tells a join read in order from one sorted before it prices `K`
   probes within the budget (section 2).
3. The price floors `S` in its logarithm and moves the rule's edge to a count of about 4 on
   equal tables (section 3).
4. The measurement's file is `src/sql/tests/costs.rs`, and `short_t` is made before
   `analyze_six` (section 2).

## Assumptions

**Mine.** Each has its other choice. **All twelve confirmed by the user as written, 5
December 2026**, on a review of the rewrite that recommended each (section 12).

1. **The measurement first**, with `Weigh::Always` as the way that makes the item, so step 1
   changes `src/sql/tests/costs.rs` alone; gate 1 decides whether anything is built. *Other choice:*
   the switch built first and measured after, as the first version had it.
2. **The items of a block that sorts whatever is done, but a grouping one's and an `ordered`
   one's**; a `SELECT DISTINCT`'s asked as any block's, as today. *Other choice:* a grouping
   and an `ordered` block's items too.
3. **Asked with the window's count**, every case of the rule as within the budget. *Other
   choice:* with `wanted()`, the offset and the count.
4. **The price as section 3 writes it**, if gate 1 asks for one. *Other choice:* the probes
   alone against the runs, `K · KEY · log2 S <= W · R`, or the estimate's weighing
   (`Weigh::Chosen`).
5. **Priced past the budget alone**; within it the path built today stands, unless gate 1's
   criterion 4. *Other choice:* priced within the budget too, from the start.
6. **A conjunct left holding a subquery does not stop the item.** *Other choice:* no item made
   then, as the first version had it.
7. **Behind a switch**, `InOrder::items_sorted`, on by default, kept or dropped at gate 2.
   *Other choice:* no switch, the tests alone.
8. **Measured at 100,000 rows, not analysed and analysed, and at 1,000,000 for case A's two
   windows and case D.** *Other choice:* 100,000 rows alone.
9. **`short_t` added by `eight_rule14` alone**, so that the other parts load as before.
   *Other choice:* in `load_seven_b`.
10. **Large values by reference lost where the item is made**, as every item made a join loses
    them today. *Other choice:* no item made past the budget where the block's items name a
    BLOB column bare.
11. **Script tests in the folders there are** (`sqltests/explain/`). *Other choice:* a folder
    of their own.
12. **One plan, this file rewritten**, its history in section 12. *Other choice:* a new file,
    this one withdrawn.

## Implementation notes

**Step 1: the measurement** (5 December 2026), section 2, `src/sql/tests/costs.rs` alone.
`eight_rule14` takes `SQL_COSTS_RULE14`, its cases (`forms`, `a`, `b`, `c`, `d`; every one by
default): `forms` part eight's five other forms as before (1, 10 and 1,000 rows, part eight's
ways), the scalar item moved to case A; `a` to `d` the item's cases (`item_cases`), each with
part eight's ways and `item made` and `item made, keys off` (`Weigh::Always`, keyed and not),
and beside it its baseline and, where the block sorts with no index, the set alone, each as
chosen and measured once by its text. Case A's windows are `SQL_COSTS_LIMITS` (default
`1,2,4,10,100,1000,2500,5000`) and its correlations `SQL_COSTS_BY` (default `q,r`), new.
`load_short` adds `short_t` (`n / 1,000` rows, `q` a spread of `lines`' ids, a primary key on
`id`, none on `q`) after `load_seven_b` and before the analysis. Each way's plan is recorded by
`shape_of` from its `EXPLAIN` lines: read in order (its `gives up after` line, or `ids: index
order`) or sorted, and the item a join (`keyed by:` or not) or run. `measure_six` and
`measure_six_within` give back what each way took (`Took`, its least time or the cap it was
stopped past; a way of the same plan its first's), which `print_sides` reads for each case's
line at the end: within or past the budget (whether the plan as chosen makes the item), as
chosen, the item made, rule 14 as it was, the two sides and a probe's cost.

The shapes were first checked on the development PC, planned and not run (`SQL_COSTS_SKIP`),
against section 12's table, which they match: keys `s` at 100 rows the keyed join sorted as
chosen, at 157 and 1,000 the runs, keys off read in order; keys `u` the item made sorted,
`keyed by: s0.q = o.id`. One thing section 12 did not list: at windows of 2 to 10 rows on keys
`s`, the defaults make the item and read the join in order (`gives up after` 4 times the
window), as gate 2's rule within the budget says.

Run on the laptop server, `SQL_COSTS_CAP=20`, the cutoff 20 s: 100,000 rows, cases A to D, not
analysed and analysed (37 minutes); 1,000,000 rows, case A at 1,000 and 5,000 by `q` and case
D, both (13 minutes). Output in `~/db_work/results/rule14-items-step1-100k.txt` and
`-1m.txt` there. Rows walked of `lines`; "x" is the item made over as chosen; the analysed pass
within some 10% of the other but in case D by `l.at` at 1,000,000 rows, whose read of `lines` by
id varied (its baseline 444,195 and 613,973), its figure after the slash where it differs. The
join's side of keys `s` holds the block's change too, from a read in order to a scan and a sort;
keys `u`'s and case D by `l.v`'s are the item's alone.

| Case (by `q`) | Budget | As chosen | Item made | x | Join's side | Runs' side |
| --- | --- | --- | --- | --- | --- | --- |
| A, keys `u`, `LIMIT 1` | past | 17,917 | 59,300 | 3.31 / 3.41 | 49,366 | 7,983 |
| A, keys `u`, `LIMIT 2` | past | 25,241 | 59,154 | 2.34 / 2.35 | 48,753 | 14,839 |
| A, keys `u`, `LIMIT 4` | past | 40,967 | 59,921 | 1.46 / 1.50 | 49,220 | 30,266 |
| A, keys `u`, `LIMIT 10` | past | 85,688 | 63,314 | 0.74 / 0.72 | 52,059 | 74,432 |
| A, keys `u`, `LIMIT 100` | past | 747,733 | 62,061 | 0.08 | 49,590 | 735,262 |
| A, keys `u`, `LIMIT 1000` | past | 7,512,727 | 66,940 | 0.01 | 52,614 | 7,498,400 |
| A, keys `u`, 2,500 and 5,000 | past | 19,852,788, stopped | 66,746, 69,162 | 0.00 | about 51,000 | |
| A, keys `s`, `LIMIT 1` | past (a count of 1) | 7,981 | 35,989 | 4.51 / 4.77 | 35,850 | 7,841 |
| A, keys `s`, 2, 4, 10, 100 | within | the item made | | 1.00 | | |
| A, keys `s`, 1,000, 2,500, 5,000 | past | 7,438,930 to stopped | 66,350 to 69,350 | 0.01 to 0.00 | | |
| A at 1,000,000 rows, keys `s` 5,000, keys `u` 1,000 and 5,000 | past | stopped past 23.8 million | 604,282 to 659,840 | under 0.03 | | |
| A at 1,000,000 rows, keys `s`, `LIMIT 1000` | within | the item made, sorted (599,094) | | 1.00 | | |
| B, `OFFSET 5000`, keys `s` and `u`, `LIMIT 10` | past | 87,863 | 65,154 | 0.74 to 0.77 | 51,125 | 73,834 |
| B, the same, `LIMIT 1000` | past | 7,492,387 | 66,539 | 0.01 | | |
| C, `v = 3`, keys `s` and `u`, `LIMIT 10` | past | 77,246 | 46,509 | 0.56 to 0.62 | 43,570 | 74,308 |
| C, the same, `LIMIT 1000` | past | 7,402,829 | 47,880 | 0.01 | | |
| D, by `l.v`, `LIMIT 10` | past | 116,249 | 213,657 | 1.84 / 1.83 | 99,561 | 2,153 |
| D, by `l.v`, `LIMIT 1000` | past | 229,128 | 236,875 | 1.03 | 96,808 | 89,061 |
| D at 1,000,000 rows, by `l.v`, `LIMIT 10` | past | 1,175,171 | 1,910,922 | 1.63 / 1.64 | 838,973 | 103,222 |
| D at 1,000,000 rows, by `l.v`, `LIMIT 1000` | past | 1,825,406 | 1,992,639 | 1.09 / 1.12 | 775,488 | 608,255 |
| D, by `l.at`, 10 and 1,000, both sizes | within | the item made | | 1.00 | | |

A probe's cost, (item made − baseline − the set alone) over the rows the block keeps: 1.7 to
2.4 rows walked on `outer_t` against a set of 10,000 rows (1.75 to 1.94 at 1,000,000 rows, a set
of 100,000), 0.77 to 1.04 on `short_t`'s set of 100 and 1,000, and 5.7 to 7.1 in case C, whose 1,000
rows kept bear the key's making alone. The set alone: 31,829 / 34,298 rows walked for `inner_t`'s
10,000 rows (3.2 to 3.4 times its read), 329,227 / 336,192 for 100,000, 350 / 374 for
`short_t`'s 100, 1,848 / 1,960 for its 1,000. A run of the item by `q`: some 7,350 to 8,000 rows
walked, against the 10,000 its estimate gives. The probe's cost holds the key's making too: case
A's remainder less case C's (keys `u`, 20,229 − 5,677 at `LIMIT 10`, 20,785 − 5,895 at 1,000;
18,519 − 6,190 analysed) over the 9,000 rows more is 1.4 to 1.65 a probe, which leaves some
4,000 to 4,600 for the key of the set's 10,000 rows.

Correlated by `r` (an index answers it; the rule weighs these by `indexed_takes`, analysed, and
refuses them not analysed), the item made loses at every window below 2,500 rows: 5.2 to 111
times the runs at 1 to 10 rows (keys `u`, which sort, 5.2 to 6.0), 3.9 to 10 at 100, 1.43 to 1.53 at 1,000; it wins at 2,500
(0.78 to 0.81) and 5,000 (0.44 to 0.46). For step 3's check of `indexed_takes`.

**Within the budget, against rule 14 as it was** (criterion 4), the path built today:
- **A, keys `s`, a count of 2:** the join read in order (`gives up after: 8 rows`), 35,315 /
  38,649 against the runs read in order, 15,295 / 16,080: 2.31 / 2.40 times. At a count of 4,
  1.18 / 1.21; at 10, 0.48 / 0.50; at 100, 0.08.
- **D, by `l.at`, `LIMIT 1000` at 100,000 rows** (the budget 1,562 rows): the keyed join
  sorted, 237,691 / 249,426 against 130,898 / 141,957, 1.82 / 1.76 times. The same join read in
  order, as `keys off` plans it (`gives up after: 4000 rows`), took 59,359 / 63,823. Planned again on the
  development PC with the read in order forced (`InOrder { margin: false, ..ALL }`), the keyed
  join read in order is estimated 64,623 against the sorted one's 133,338, yet
  `ordering::best` takes the sorted one under its margin: stage 7's weighing, not this plan's. At 1,000,000 rows the keyed join is read in order
  (634,080 against 1,001,354), and at `LIMIT 10` it wins at both sizes (0.73 to 0.79).

**Section 3's price checked by hand against case D's two sides** (criterion 3), `KEY` 0.1,
`HOLD` 0.25, `TRY` 0.3, `C` and `R` the scan of `short_t`, `S` as estimated (the plan's `held
and keyed` line: 10 rows guessed at 100,000, 100 at 1,000,000; `q` has no index, so analysed
too), `K` every row of `lines`:
- 100,000 rows: `2 · 100 + 0.1 · 10 · 3.32 + 0.25 · 10 + 100,000 · (0.332 + 0.3)` = 63,406,
  against `W · R` = 1,000 at `LIMIT 10`, refused (measured 99,561 against 2,153), and 100,000 at
  `LIMIT 1000`, kept (measured 96,808 against 89,061: the item made 1.03 times as chosen).
- 1,000,000 rows: `2 · 1,000 + 0.1 · 100 · 6.64 + 25 + 1,000,000 · (0.664 + 0.3)` = 966,477,
  against 10,000, refused (838,973 against 103,222), and 1,000,000, kept (775,488 against
  608,255: 1.09 / 1.12 times as chosen, within 1.2).

Within the budget, with `K` the rows a join read in order probes (`EXPECTED_TIMES` times the
window): keys `s` at a count of 2, `20,000 + 997 + 250 + 8 · 1.297` = 21,257 against `W · R` =
20,000, refused, and at 4 (1.18 / 1.21 measured) kept; case D by `l.at` at `LIMIT 1000`, the
sorted join's 63,406 against 100,000, kept: the price does not cure that loss, whose cost is
the scan and the sort, which section 3 does not count.

The same price on case A's edge, keys `u` by `q` (`C = R` = 10,000, `S` guessed 1,000 analysed
or not, `K` 10,000): 34,212, so the join is kept from a count of 3.4, where measured (the join's
side some 49,000 to 53,000, a run some 7,500) it wins from about 6.5 to 7. A count of 4 would make a
join measured 1.46 / 1.50 times as chosen. With a probe priced about as measured (1.30 against
1.4 to 1.65), the gap, 34,212 priced against some 50,000, is nearly all the set's making: 31,829
/ 34,298 measured against `2 · C` = 20,000, 3.2 to 3.4 times its read. That is where a margin
would go. The edge itself is not measured between counts of 4 and 10.

**Gate 1, read against its criteria**, as put to the user. Counted: by `q`, at a
count of 2 or more.
1. Not met: past the budget at windows of 10 or more, the item made is faster in every one of
   case A's cases (0.74 down to under 0.01).
2. Not met: past the budget, keys `u` at counts of 2 and 4 (2.34, 1.46 / 1.50) and case D by
   `l.v` at `LIMIT 10` (1.84 and 1.63) lose by more than 1.2 times.
3. Met: those cases lose by more than 1.2 times, case D as expected. Section 3's price
   refuses case D at `LIMIT 10` and keeps it at 1,000 at both sizes, but on case A it keeps the
   join from a count of about 3.4, a count of 4 among them.
4. Its condition holds too (criteria 2 and 3 are each other's complement, so 4 is read as an
   addition to 3, as section 3 and assumption 5 write it): within the budget a join read in
   order at a count of 2 loses 2.31 / 2.40 times, which the price refuses, and a sorted keyed
   join near the budget 1.82 / 1.76, which the price keeps, the sort being the loss.

**Gate 1, the user's decisions** (5 December 2026):
1. **Criterion 3: the rule and section 3's price**, with the set's making priced at 4.0 times
   its read (`C`) in `item_priced` alone, for the 3.2 to 3.4 measured, so that a count of 4
   loses no 1.5 times at gate 2; `SET_MAKING` stays 2 everywhere else. On case A's edge the
   price is then 54,213 against `W · R` = 10,000 a row of the window: refused at 4 and 5, kept
   from 6.
2. **Criterion 4 taken, behind `InOrder::items_sorted`:** within the budget the same price,
   `K` the rows `runs_in_order` gives (`n`, the rows the read in order may read). Keys `s` at
   counts of 2 and 4 are then refused (41,257 and 41,267 against 20,000 and 40,000) and case D
   by `l.at` at `LIMIT 10` kept (431 against 1,000).
3. **The finding on `ordering::best`** (case D by `l.at` at `LIMIT 1000`, the keyed join sorted
   over the same join read in order) is left out of this plan and entered in
   `docs/remaining_work.md` at step 4.
4. **Step 3 measures case A** (100,000 rows, keys `u`, by `q`) at counts of 5, 6 and 8 as well,
   to see the edge.

**Step 2: the switch, the code and the tests** (5 and 6 December 2026), sections 3 to 5 as
gate 1 decided. `plan.rs`: `InOrder::items_sorted`, on in `ALL`, off in `NONE`, decided in
`Choices::in_order()` with the others. `plan/sub.rs`:
- **`decided`** gives `item_asked` and, beside it, whether the item is priced and with what `K`
  (`Probes`): where the block sorts whatever is done (`Asked::Runs`), not a `SELECT DISTINCT`,
  not grouping and not `ordered`, with the switch, `Asked::InOrder(count)` and
  `Probes::Kept`; within the budget (`Asked::InOrder(n)`), with the switch, `Probes::Read(n)`;
  off, gate 2's arms as they were.
- **`item_priced`**, not inlined, runs under the rule alone, after `takes_with` keeps the item
  and before `apply`: the block's numbers gathered into `ruled` if the rule did not gather
  them, `item_rows` (new, the rows the block keeps and the rows its items are made for, which
  `runs_for` now calls for an item) for `K` and `W`, and `R` the subquery's plan's estimated
  cost. It gives an `ItemPrice`, whose `keeps` checks section 3's price, the set's making at
  `ITEM_SET_MAKING` (4.0, gate 1) times `C`, once `read_derived` has read the set (its
  estimate, `S` and `C`); a NaN among the five numbers keeps the set. A set it refuses is
  undone where a set past `HOLD_BYTES` is (`refused` beside `past`).
- No executor change.

Tests:
- **`in_order::rule_14_lifted`**, its items' table, each case with the switch on and off and
  the rows held against the rule as it was. Sorted by `c` (no index): refused at 6 rows and
  made at 7, not made at either with the switch off. Through `p_a` within the budget: 1 not
  made; 2 and 4 refused (gate 2's rule made both); 5 made. 40, past the budget: made, and not
  with the switch off. A `SELECT DISTINCT`: made. A grouping block: never made. Against `r`, of
  5 rows, at `LIMIT 5`: refused, though `Weigh::Always` makes it. Each price is worked by hand
  in the test's comment from the planner's estimates (checked against its `EXPLAIN ESTIMATE`).
  Last, under choices that estimate nothing (an order and reads given, no lengths), nothing is
  priced: `LIMIT 1 OFFSET 50` not made, `LIMIT 2 OFFSET 50` made.
- **`subjoin_oracle`'s section 13 blocks**, also checked with `items_sorted` off, where no item
  is made.
- **`depth`**: `items_statements` and `items_all`, a pass of its own after `new_reads_all`.
  Scalar items nested 15 deep through an `IN`, each level a block of `ct` sorted by `a.j + 0`,
  its one item correlated by `j` and made a join (asserted: 15 made).
- **`sqltests/explain/subjoins.sqltest`**: `an-item-of-a-block-that-sorts`, a setup of 20 rows
  (`sorted`). At `LIMIT 5` the keyed join sorted is pinned; at `LIMIT 4` the price refuses it
  (88.7 against 100 and 80, by hand), so the item runs for each row.

No pinned plan moved: the whole suite passed with the planner changed and the tests as they
were.

**The stack** (section 7): `decided` holds the item's price besides (`priced`, `price`, the
set's estimate, `refused`) and a call that can fail, `item_priced(..)?`, whose result is a slot
of its own in a debug build; `item_priced` and `item_rows` are not inlined. The new shape passed
10 runs of 10 on 448 KiB. The whole run on 448 KiB (the known shape skipped) overflowed in 2 of
31 runs: one untraced, whose shape and phase are not known, and one traced in a `clone` phase,
its shape not captured. No depth shape's plan differs with `items_sorted` on and off
(all planned both ways, none moved), and `clone` is the derived `Clone` of a finished plan,
which `decided` is not under; but the untraced one may have been in planning, where the shape
nearest the edge, "a keyed hold nested in its key's value", runs `decided` at each of its 8
levels. Run to attribute it (6 December 2026, after step 3), on 448 KiB: that shape alone, 50
runs of 50 passed (traced once, to see it run, its 8 levels and its three phases); traced
full runs keeping each overflow's shape and phase, 40 of 40 passed. No run was made without
the change to compare, so the untraced overflow stays unattributed.
No overflow was found in planning, so `decided`'s frame was left as it is (the user's word at
gate 2: shrunk only if one landed there).

Departures from section 5:
- **The cases at 6 and 7 rows** stand in for `item("c", 5)`, which the 4.0 of gate 1 refuses
  (6,020 against 5,000).
- **The table of 5 rows is asked at `LIMIT 5`, not 2**, so that `K` taken as `W` (break 1)
  would keep it (21.75 against 25).
- **The grouping block is sorted by its `count(*)`.** Sorted by its key, the proofs drop the
  sort and the block is no rule 14 block.
- **The case where nothing is estimated** is added because the price masks break 4. `W` is
  the window's rows, so whatever count the rule is asked with, the price refuses a window of
  1, and only where nothing is priced does the count decide.
- **`subjoin_oracle`'s statements, drawn as before at windows of 1 to 5 rows, make no item a
  join**: on its tables of 6 to 10 rows the price refuses them all (0 of 200). Its items are
  therefore drawn again by a generator of their own (seed `0x4954_454d_5331`, 100 statements),
  a scalar item first and windows of 5 to 10 rows: 100 ran, 21 items made, no wrong rows.

Deliberate breaks, each run against `rule_14_lifted` and restored:
1. `K` taken as `W`: caught, `LIMIT 6` made.
2. The price's undo skipped: caught, `LIMIT 6` made.
3. A grouping block let in: caught, the grouping made.
4. The switch's case asked with `wanted()` in place of the count: caught, `LIMIT 1 OFFSET 50`
   made where nothing is estimated.

**Step 3: the measurement again** (6 December 2026), section 6. `eight_rule14`'s item ways now
take `items sorted off` (`InOrder::items_sorted` off, gate 2's rule) besides step 1's, and
`SQL_COSTS_AGAIN` runs step 3's three alone (as chosen, `items sorted off`, `item made`);
`print_sides` writes as chosen over the switch off beside the rest. Its first column, which
step 1 called "within" or "past" the budget, says whether the plan as chosen makes the item;
the files of this run still print it "within" (made) or "past" (run), renamed "made" and "run"
after. Run on the laptop server,
`SQL_COSTS_CAP=20`: 100,000 rows, cases A to D, case A at counts of 1, 2, 4, 5, 6, 8, 10, 100,
1,000, 2,500 and 5,000 (gate 1's decision 4 among them), not analysed and analysed (7 minutes);
1,000,000 rows, case A at 1,000 and 5,000 by `q` and case D, both (4 minutes). Output in
`~/db_work/results/rule14-items-step3-100k.txt` and `-1m.txt` there. "x" is as chosen over the
switch off, not analysed / analysed:

| Case | As chosen | x |
| --- | --- | --- |
| A, keys `u`, by `q`, counts 1 to 5 | refused, as off | 1.00 |
| A, keys `u`, by `q`, a count of 6 | made | 1.09 / 1.17 |
| A, keys `u`, by `q`, 8 and 10 | made | 0.87, 0.72 / 0.91, 0.76 |
| A, keys `u`, by `q`, 100 | made | 0.08 / 0.09 |
| A, keys `s` and `u`, by `q`, 1,000 to 5,000 | made | 0.01 to under 0.01 |
| A at 1,000,000 rows, keys `s` 5,000, keys `u` 1,000 and 5,000 | made | under 0.03 (off stopped past 23 million) |
| A, keys `s`, by `q`, 2 and 4, within the budget | refused | 0.42, 0.84 / 0.38, 0.75 |
| A, keys `s`, by `q`, 5 to 100, within the budget | made, as off | 1.00 |
| A, by `r`, up to 2,500 | refused, as off | 1.00 |
| A, by `r`, 5,000 | refused / made (`indexed_takes`) | 1.00 / 0.43, 0.44 |
| B, `LIMIT 10 OFFSET 5000`, keys `s` and `u` | made | 0.75 / 0.77 to 0.79 |
| B, `LIMIT 1000 OFFSET 5000` | made | 0.01 |
| C, `v = 3`, `LIMIT 10` and 1,000 | made | 0.58 to 0.62 / 0.59, 0.64; 0.01 |
| D, by `l.v`, `LIMIT 10`, both sizes | refused, as off | 1.00 |
| D, by `l.v`, `LIMIT 1000` | made | 0.98 / 0.97; 1.14 / 1.13 at 1,000,000 rows |
| D, by `l.at`, 10 and 1,000, both sizes | made, as off | 1.00 |

The edge measured: the item made against its runs, keys `u` by `q`, crosses between counts of
6 and 8 (made 53,221 / 64,428 at 6 against the runs' 48,852 / 55,226; at 8, 53,706 / 64,869
against 61,933 / 71,091), so about 7; the price keeps it from 6, as gate 1 worked it. The two
cases that pay a little are that count of 6 (1.09 / 1.17) and case D by `l.v` at `LIMIT 1000` on
1,000,000 rows (1.14 / 1.13), where the price kept it at 968,477 against 1,000,000.
Correlated by `r`, analysed, `indexed_takes` keeps the join at 5,000 rows and refuses it at
2,500, where it would have won 0.76: a gain missed, no loss. Case D by `l.at` at `LIMIT 1000`
is the keyed join sorted with the switch on and off, the finding gate 1 left out of this plan.

**Gate 2, read against its criterion**: no case past the budget is slower than with the switch
off by more than 1.2 times (the most 1.17); the windows of `SET_MAKING` or more gain from a
count of 8, stand from 2 to 5, and pay a little in those two cases. A margin of 5.0 on the
set's making past the budget alone was offered (a count of 6 refused, 7 kept); within the budget
it would refuse keys `s` at a count of 5, which the join wins.

**Gate 2, the user's decision** (6 December 2026): `InOrder::items_sorted` stays on by default as
built, `ITEM_SET_MAKING` 4.0. Every case meets the 1.2 times bar, and a margin of 5.0 past the
budget and 4.0 within it, to flip a count of 6 (1.09 / 1.17), is not worth the constant and the
tests it moves. The stack's attribution was to be finished first (above).

**Step 4: the guide, the rules files and the tidy-up** (6 December 2026), section 8.
- **`docs/client/sql.md`:** rule 14's paragraph. A select item's subquery of a query that sorts
  whatever is done is asked with the window's rows and made a join where its price keeps it
  (the price written out, `ITEM_SET_MAKING`, the edge at 6 rows of 10,000 and the gains
  measured). The 787 times is now the join probed row by row before the set was keyed. Within
  the budget, the same price with the rows the read in order may read.
- **`.claude/rules/sql.md`:** the status; `Choices`' `InOrder`; `plan/sub.rs`' line
  (`item_asked`, `items_sorted`, `item_priced`, `ItemPrice`, `ITEM_SET_MAKING`,
  `subjoin_oracle`'s second generator); the `costs` line's variables; the stack's new shape and
  the runs on 448 KiB.
- **`docs/remaining_work.md`:**
  - the header;
  - section 1, the plan built, moved to the top;
  - section 3;
  - "What stage 7 leaves", the item's case taken;
  - "What stage 8 leaves";
  - a new "What the select item's plan leaves": gate 1's `ordering::best` finding, the probe's
    and the key's measured costs for `KEY`, the gain `indexed_takes` misses at 2,500 rows, the
    price's edge, and section 11's items.
- **`AGENTS.md`:** "Plans not built yet", none, this plan the last built.

**A review of the built work** (6 December 2026), its findings judged and three taken:
- **The switch stands only where the set is keyed.** `decided` took `items_sorted` alone, so
  with `NewReads::keyed` off (part eight's `keys off` and `plan off` ways, and choices that
  give an order or reads and `InOrder` too, whose new reads are `NewReads::NONE`) a sorted
  block's item was made an unkeyed join, tried row by row, and priced as a keyed one: stage
  7's gate 2's 787 times. Now
  `items_sorted && new_reads().keyed`, as `takes_with`'s `rule_keyed && keyed`. With keys off
  each item is made as with the switch off: `rule_14_lifted` checks every case so, and its
  unestimated case gives `NewReads::ALL` (its order and reads given took the set unkeyed).
  Broken on purpose (the guard taken out): caught, `LIMIT 7` made with keys off.
- **No length read for a block not estimated.** `item_priced` gathered the block's numbers
  before it read the run's cost, which is not estimated there, so the price kept the set all
  the same; it now returns `None` there first, as the places that gather keep their conditions
  (`.claude/rules/sql.md`, `plan/numbers.rs`). No plan moves, and no test sees it: nothing
  counts the lengths read, so neither a test nor a deliberate break holds it.
- **`item_rows` not inlined**, as the stack's note above said it was.
- **The stack again**, `decided`'s frame changed by the two fixes (the keyed guard, and the
  price an `Option`): on 448 KiB, "items: a block that sorts, its item made, nested" and "new
  reads: a keyed hold nested in its key's value" each passed 10 runs of 10 alone (each traced
  once, to see it run its three phases), and the whole run (the known shape skipped) 5 of 5.
- Not taken: the stack's count, already 2 of 31 runs here. Left, and entered in
  `docs/remaining_work.md`: the review's observation, not checked here, that a second item's
  `K` takes the first item's set, kept, as a source of the block, whose rows `choose.rs` may
  count as more than one a key, so more rows than the block keeps; the price would then be
  stricter, not looser.
