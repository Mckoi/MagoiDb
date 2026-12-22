# A subquery in `FROM` read as its rows are made: implementation plan

A subquery in `FROM` that is not merged into the query around it is run whole, and its rows are kept in memory to the
statement's end, before the query around it sees the first. Where the subquery is what that query reads first, nothing
needs them kept: each row is used once, in the order it is made. This plan hands each on as it is made.

```text
  SELECT * FROM (SELECT * FROM f UNION ALL SELECT * FROM f) s LIMIT 10        f of 200,000 rows

  today:            400,000 rows made and held, 59 MB, then 10 given      223 ms
  with this plan:   10 rows made and given, nothing held                    0.1 ms
```

**Status:** written on 22 December 2026 against `c96b5b6` and **built the same day**, its four steps
([Implementation notes](#implementation-notes)); its gate kept the limit of two (your decision, 22 December 2026). You confirmed all ten
[assumptions](#assumptions) as written the same day. It takes up what you left for later on 28 November 2026 (assumption 22 of
`docs/sql-from-merge-plan.md`), the entry "A subquery in `FROM` is read whole" of `docs/remaining_work.md`, section 8.

In short:

1. **Two places read such a subquery first**: a query whose one source it is, and a join whose loops start from it. Both
   take its rows as they come, where the query around runs once a statement (section 1).
2. **A `LIMIT` with no `ORDER BY` stops holding its rows too** (section 2). Without this,
   `(SELECT ... LIMIT 900000) s LIMIT 1` would still read 900,000 rows. A statement's own `LIMIT` gains the same.
3. **No row changes, nor their order, and no plan moves.** Only errors can differ, and only towards fewer: a statement
   that stops early no longer meets an error in a row it never needed (section 5).
4. **At most two subqueries hand their rows on at a time**, because each open one keeps its frames on the stack; past two,
   a subquery is held as today (section 4).

I built a prototype in a copy of the tree. Every SQL test passes on it but the one that pins the bytes held, which are
meant to move (section 7).

Seven things are easy to miss:

- **The rows are pushed and the loops pull.** `query_each` calls a closure with each row, while a join asks its first
  step for the next one. The loops have to be entered once for each row pushed (section 3).
- **A batched lookup outlives a row.** It gathers outer rows over many calls, so what is gathered when the subquery ends
  must still be served, and an error in the subquery must wait for the rows gathered before it.
- **"First" is a place in the loops, not a property of the subquery.** The fallback of a join read in order can start from
  a subquery that the first attempt held as a later step. Rows already kept are read, not made again.
- **"Runs once" belongs to the block that reads the subquery**, not to the one it was planned in: `sub::copy_of` moves a
  subquery already planned out of a correlated block, which runs often, into a set's, which runs once.
- **Rows can go uncounted.** A sort or a grouping stops counting its rows when it hands them over, which is right when the
  receiver takes them all at once and wrong when it takes them one at a time (section 2).
- **An error can be caught, and the subquery then run again.** A key's or a lookup's value that fails is set aside, and its
  conjunct evaluates it once more where a row reaches it (`Loops::probe`, `index::known_values`). Nothing is kept of a run
  that fails, so the subquery inside is run afresh. My first assertion that none is made twice panicked there (section 3).
- **Two budgets can be open at once.** Each block has 64 MiB for its join's held tables. The subquery's were let go of
  before the query around held its own; now both can be in use, three at most with section 4's limit.

## 1. Which subqueries

A subquery that stays is a grouping, a `DISTINCT`, one with a `LIMIT`, a compound, or one the merge refuses.

| Where it stands | Its rows |
| --- | --- |
| The one source of a block that runs once | Handed on |
| The first step of the loops of a block that runs once | Handed on |
| A later step of the loops | Held, as today: they are read again for each outer row |
| In a block run for each row (a correlated subquery's) | Held, as today: every run reads them |
| The third or deeper of those open at a time | Held, as today (section 4) |

A block runs once if it is the statement's own, an uncorrelated subquery's, a subquery in `FROM`'s, or an arm of a
compound that does. `block::read` is told this already (`once`).

**What each form gains.** All lose the second copy, and in a join the third: `Loops::open` clones the kept rows whole.

| The subquery | Still holds | Stops when the query around does |
| --- | --- | --- |
| `UNION ALL`; a `LIMIT` with no sort; one the merge refuses, if plain | Nothing | Yes |
| A plain `UNION` | The rows seen, to compare | Yes |
| A grouping, a `DISTINCT`, a sort | Its groups or rows, until it gives them | No: it reads everything first |

## 2. Rows given as they come

**A `LIMIT` alone.** `order::first`, and the part of `order::joined` with no keys, fill a `Vec` with the window and return
it. Both become a count around the read: skip `offset` rows, give each of the next `count` on, stop after the last. They
are called from `exec::taken` and `query_each`, as `union::first` already does for a compound. `UPDATE` and `DELETE` with
a `LIMIT` alone come through `taken` too; they still gather everything before their one call on `tables`.

**Rows handed on are counted until they are taken.** `Held::window_rows` and `group`'s `Tail::finish` return a `Vec` and
drop its `Charge`. A new `memory::Handed` holds the rows and their charge, and gives back each row's bytes as it gives the
row. The four loops that hand such rows on use it: `taken`, `query_each`'s join, `group::query` and `union::window`. A
statement that only gathers what it is given peaks where it did. One whose items run a subquery that holds rows, over a
sort, now counts what is left of the sort beside them: memory it took before, uncounted.

## 3. Handing the rows on

- **The plan** says whether it may: `Derived` gets `once: bool`, set on each source of a block in `block::read_own`, where
  the block's own `once` is known. It is set there and not where the subquery is planned, for the reason above. The `Debug`
  form does not show it.
- **The runner** gets `Subqueries::derived_each(&self, derived, each: &mut dyn FnMut(Vec<Value>) -> ...)`:
  1. rows kept already: read from what is kept;
  2. `once` is false, or two are open: `derived`, as today, then read from what it kept;
  3. else the subquery run, each row given to `each`, nothing kept.

  A trait object, as `union::Each` is, because `read` and `query_each` would otherwise instantiate each other without end.
  A compound goes straight to `union::rows`, as in `run_captured`. No borrow of what the runner keeps is held across `each`.
- **One source**: `exec::read`'s arm for `Source::Derived` calls it. Filters, sorts and groupings above need no change.
- **A join**: `Loops::run` looks at the first step's source. For a subquery it calls a new `Loops::passed`, not inlined:
  - for each row, the first step's cursor is that one row (`Stream::One`), and `frames` runs until its list is empty;
  - `frames` says whether `each` stopped it, and that is passed back, so that a `LIMIT` stops the subquery;
  - rows gathered for a batch stay gathered from one row to the next, and are served once the subquery ends;
  - an error, the subquery's or the loops', takes `run`'s present path: with rows gathered, it is kept, they are served,
    and it is then raised.

  No group of an outer join starts at the first step, since the side the join keeps is read before it; a debug assertion
  holds this, and held over some 6,000 joins read from a subquery in the prototype's tests.
- **Never made twice.** A debug build keeps the number of each subquery whose run ended with no error, stopped early or not,
  and asserts that it is not asked for again. One whose run failed may be: `b.x = a.y + (SELECT max(1 / x) FROM (... LIMIT
  5) s)`, a key over a zero, runs it twice and gives the error, as today. Under a lookup it can be run for each outer row,
  where today the kept rows were read again for each.

**`EXPLAIN`.** The line `subquery 0, in FROM, run once and held` becomes `subquery 0, in FROM, run once, its rows read as
they are made` where the subquery is read first and `once` is set. It cannot show the limit of two, which depends on what
is open when the statement runs. Five tests that pin the line change: `a-subquery-in-from` and `carried-in` of
`sqltests/explain/subqueries.sqltest`, and one each in `block`, `explain` and `proofs`.

**The planner does not change.** A subquery is costed as one run, as today, with no price for holding or for stopping.

## 4. The stack

Today a subquery's frames are gone before the query around evaluates anything. Now they lie beneath it: beneath its
filter, its items, and every subquery those run, which may themselves read from a subquery in `FROM`. So the depth of
`FROM` and the depth of expressions add up, where before the deeper of the two counted.

The runner counts those open. Least stack that runs each shape, in KiB (a debug build, in steps of 64, Windows' own),
each nested as deep as the parser takes:

| Shape | Today | At most 1, 2, 3 | 4 | 8 | No limit |
| --- | ---: | ---: | ---: | ---: | ---: |
| `LIMIT`s nested in `FROM` | 320 | 320 | 320 | 320 | 320 |
| The same, each joined to a table | 448 | 320 | 320 | 320 | 320 |
| `UNION ALL`s nested | 384 | 384 | 384 | 384 | 384 |
| `DISTINCT`s nested | 320 | 320 | 320 | 320 | 320 |
| `LIMIT`s nested, and correlated subqueries nested in the outermost item | 448 | 448 | **512** | **512** | **640** |
| Scalar subqueries nested, each over three `LIMIT`s in `FROM` | 384 | 384 | 448 | 448 | **576** |

The joined shape needs less than today even at 1, because `Loops::passed` is called from `run`, above the four frames
(`frames`, `enter`, `cursor`, `open`) the subquery is run from now.

448 is what the layer holds itself to. Statements run on far more (the server's threads have 2 MiB), so this protects the
margin and not a statement known to fail. Up to 3 shows no cost, but steps of 64 hide how near it is to one, so I
propose 2. The price of a low number is small: three subqueries nested in `FROM`, none of which merges, are rare, and the
third is only as slow as today.

## 5. What a statement gives

- **The same rows, in the same order.** The subquery makes its rows in the order it did, and the loops take them in it.
- **An error the statement does not reach is not raised.** `SELECT * FROM (SELECT 1 / x FROM t LIMIT 900) s LIMIT 3` fails
  today for any zero in the first 900 rows; it will fail only for one in the first 3. A grouping, a `DISTINCT` or a sort
  still meets every row. SQLite 3.50.4 does the same for a `LIMIT` and a `UNION ALL`, and goes further for a `DISTINCT`,
  which it also stops early.
- **No statement gains an error**: every expression is evaluated on the rows it was, or on the first of them.
- **Which error comes first can change**, where both the subquery and the query around fail: the first met, row by row, and
  no longer the subquery's always. `docs/client/sql.md`, section 5.6, promises neither.
- **Memory** (`Limits::memory`): less, but for two shapes I know of, so a statement run close to its limit could be stopped
  where it was not. One is section 2's, rows now counted that were not. In the other the subquery's own read holds rows
  while it runs (a join's index read alone): they now stand beside what the query around holds, and not beside the
  subquery's kept rows, and where the outer rows are the wider that can come to more. I measured neither.
- **Held tables**: up to three budgets of 64 MiB in use at once along `FROM`, where today there was one at a time.

## 6. Tests

- **`memory`**: the least bytes, as the prototype gave them:

  | Statement | Today | With this plan |
  | --- | ---: | ---: |
  | `SELECT id FROM n LIMIT 1000` | 3,840 | 1,920 |
  | `SELECT n.id FROM n, m LIMIT 50` | 6,400 | 1,600 |
  | `SELECT s.id, s.k FROM (SELECT DISTINCT id, k FROM n) s` | 7,680 | 3,840 |
  | `SELECT count(*) FROM (SELECT DISTINCT id, k FROM n) s, m` | 7,968 | 4,064 |

  The other 16 stay. New: a sorted subquery whose rows are taken one at a time, under a query that holds nothing, which
  only `Handed` counts.
- **A batched lookup under a subquery.** No test reaches it today: of some 9,000 subqueries handed on in the suite, none
  fed a batch. Rows equal to the unbatched ones for a `LIMIT` and a `UNION ALL`, stopped at 1, 15, 16, 17, 112, 113, 150
  and 199 rows, and failing from 200 on by a division by zero in row 200; and with no error and no `LIMIT` around, over 7,
  48, 300 and 600 rows, the only ones that end with rows still gathered. The prototype passes all of these.
- **How much is read** (`note`): one row for `LIMIT 1` over each form that holds nothing; an arm past the window not run.
- **Runs**: once for each row of section 1's table; a subquery first in a fallback's loops and later in those given up, its
  rows kept and not kept; one in an uncorrelated subquery named twice; one a correlated subquery made a set carries with it.
- **Errors**: section 5's statements, each way round, and beneath an uncorrelated `EXISTS`, `IN` and scalar; and section 3's,
  a subquery that fails under a held table's key and under a lookup's value.
- **Scripts**: the error not reached, and one still reached through a grouping and a sort, in `subqueries/from`; a `LIMIT`
  over a compound in `subqueries/union`; the line, read first, later and in a correlated subquery, in `explain/subqueries`.
- **`stop`**: the flag set at each look, under each form handed on.
- **The oracles**: a thread's number in place of the limit of two (0 is today's way). `from_oracle`, `join_oracle`,
  `sub_oracle` and `union_oracle` run each statement that has a subquery in `FROM` at 0 and at 2, for the same rows; where
  0 fails, 2 may run.
- **`depth`** on 448 KiB: the six shapes of section 4.

**Deliberate breaks**, each seen to fail a named test: rows gathered for a batch not served at the end; the stop not passed
back; an error raised before the rows gathered; `once` taken as true; the rows kept passed over; `Handed` without its
charge; no limit on those open.

## 7. What I measured

On the development PC, release builds of today's tree and the prototype, `f` of 200,000 rows (four columns, one TEXT), the
least of 5 runs, and the peak counted for `Limits::memory`. The prototype ran with a limit of 4; only the last row, the one
nested past two, depends on it.

| Query over the subquery | Today | | Prototype | |
| --- | ---: | ---: | ---: | ---: |
| `count(*)` of `f`, no subquery | 77 ms | 0 MB | 76 ms | 0 MB |
| `LIMIT 200000`, counted | 146 | 29.4 | 110 | 0 |
| `LIMIT 200000`, `LIMIT 10` around | 115 | 29.4 | 0.0 | 0 |
| `UNION ALL`, counted | 283 | 58.8 | 217 | 0 |
| `UNION ALL`, `LIMIT 10` around | 223 | 58.8 | 0.1 | 0 |
| `UNION ALL`, joined to 100 held rows | 537 | 117.6 | 467 | 0.01 |
| `UNION ALL`, joined to `f` by its key | 620 | 117.6 | 542 | 0 |
| `UNION ALL`, joined, `LIMIT 10` around | 369 | 117.6 | 83 | 0 |
| `DISTINCT` of 200,000, counted | 280 | 16.6 | 256 | 16.6 |
| Grouped into 200,000, summed | 402 | 64.0 | 392 | 64.0 |
| Sorted, counted | 490 | 39.6 | 468 | 39.6 |
| A statement's own `LIMIT 200000` | 108 | 29.4 | 110 | 29.4 |
| Four `LIMIT`s nested, counted | 331 | 117.6 | 202 | 0 |
| The same with a limit of 2 | | | 271 | 58.8 |

The last three forms of subquery that hold their rows gain little here: their own map or sort is the peak. In a join they
lose both copies (section 6's last case). The 2 ms on a statement's own `LIMIT` is within the noise.

**The prototype's tests**, with a limit of 2 and the assertion that none is made twice: 797 passed, those of
`magoidb::sql`, the script files and `depth`, with only the test of the bytes `memory` pins left out. With `EXPLAIN`'s new
line put in, the tests section 3 names fail by that line, and no other. `depth` also passed twice on 448 KiB with a limit
of 4, without the new shapes.

## 8. Build order

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`, the files converted back
to CRLF, and a report. No step makes a commit.

1. **Rows given as they come** (section 2): a `LIMIT` alone, `Handed`; their cases in `memory`, `limit` and `stop`. Worth
   having alone.
2. **The rows handed on** (sections 3 and 4): `once`, `derived_each`, one source, the loops, `EXPLAIN`; the batch, runs,
   errors and reads of section 6; `depth` with its new shapes, 10 runs on 448 KiB. `server/` built once and its tests run.
   - *Gate, yours, only if* a shape overflows on 448 KiB with a limit of 2.
3. **The oracles and the deliberate breaks** (section 6).
4. **Measurement and documentation.** On the laptop server, section 7's table at 1,000,000 rows as part eleven of
   `src/sql/tests/costs.rs`, limits of 0 and 2 in one binary, taking turns.
   - *Gate, yours:* the limit of two, and whether to go on if a case is slower by more than 2%.

**Documentation**, in step 4:

- `docs/client/sql.md`: "A subquery in `FROM` that stays" and "What a subquery costs" (section 4, "Subqueries"); what is
  counted in `memory` (section 3); that each block has a 64 MiB limit of its own, several in use at once; the line in
  `EXPLAIN`; and an example of an error not reached in section 5.6.
- `.claude/rules/sql.md`: `derived_each`, `Loops::passed`, `Handed`, the limit and its reason; `depth`'s new shapes; this
  plan in its `paths`.
- `AGENTS.md`, and `docs/remaining_work.md`: the entry closed, and section 9 entered.

## 9. Later

- **A subquery first in a correlated block**, which stays held. Where the correlated subquery stops early and runs once or
  twice, making the rows each time would be cheaper; that needs a price.
- **The loops' order weighed with this in mind**: a large `UNION ALL` first now costs no memory, and later still does.
- **A `LIMIT` around carried into the subquery**, so that a sort or a grouping in it keeps fewer rows.
- **A `DISTINCT` that gives each row when first met**, as SQLite does. Its rows come in the order of their columns today
  (`docs/client/sql.md`, section 4), which this would change where no key asks for an order.
- **A sort's rows freed as they are taken**: they are, but the `Vec` that held them is not until the last.

## 10. What I checked

- **Read**: `exec.rs`, `exec/join.rs`, `order.rs`, `group.rs`, `union.rs`, `subquery.rs` and `memory.rs`; `block.rs`'s read
  half, `sub.rs`'s copies and sets, `batch_first`; every use of `Derived` outside the tests.
- **SQLite 3.50.4**, by `EXPLAIN QUERY PLAN`: a subquery read first is a `CO-ROUTINE`, one read later is `MATERIALIZE`d; and
  the errors of section 5. In a correlated subquery it uses a co-routine too.
- **Run on the prototype**: sections 4, 6 (`memory`'s table and the batch) and 7.
- **Not checked**: anything on the laptop server; the process's real memory, as only what is counted was measured; the
  fallback that starts from a subquery, for which I know of no test; `server/`; and the prototype was not put through
  clippy.

## Assumptions

**Confirmed by you as written**, all ten, on 22 December 2026. Each with its other choice:

1. **Both places, one source and the first of the loops** (section 1). *Other choice:* one source alone, which leaves the
   join's loops untouched and most of the memory where it is.
2. **Only where the block around runs once.** *Other choice:* in a correlated subquery too, as SQLite does, its rows made
   again at each run.
3. **A `LIMIT` alone gives its rows as they come, for every statement** (section 2). *Other choice:* only inside `FROM`,
   which needs a second path and leaves a statement's own `LIMIT` holding its rows twice.
4. **An error in a row not reached is not raised** (section 5). *Other choice:* none that keeps the early stop.
5. **At most two open at a time**, decided again at step 4's gate. *Other choices:* three, which showed no cost either in
   steps of 64 KiB; or no limit, and 640 KiB in place of 448 as what `depth` holds.
6. **The limit is a count when the statement runs**, so `EXPLAIN` may say "as they are made" of a third that is held.
   *Other choice:* decided in the plan, which `EXPLAIN` could show, but which cannot bound subqueries nested in expressions.
7. **The planner's costs stay as they are.** *Other choice:* a price for rows held, which would move loop orders.
8. **`EXPLAIN` says which way a subquery is read** (section 3). *Other choice:* the line as it is, now untrue.
9. **No switch in `Choices`**, only the number a test sets, since no plan differs. *Other choice:* a switch, as the filter's
   order has.
10. **The scripts go in the folders there are**, `subqueries/` and `explain/` (section 6). *Other choice:* a folder of their
    own.

## Implementation notes

**Step 1: rows given as they come** (22 December 2026), section 2. `order::as_they_come` says whether a statement's tail
is a `LIMIT` alone and `order::Cut` counts its window, for `exec::taken`, `query_each`'s join and `union::first`;
`order::first` and the keyless half of `order::joined` are gone. `memory::Handed` is in the four loops section 2 names.

- **A departure from the prototype**: a read in an index's order keeps its present path though it has no sort key. An
  `EXISTS` has its sort keys cleared once its read is chosen, and such a read has a budget and a fallback. The prototype
  gave its rows as they came, with neither. `limit::a_read_in_order_whose_keys_are_cleared_keeps_its_budget` holds it.
- **A statement's own `LIMIT`, too, now raises the first error met** row by row: with a `WHERE` and an item that both
  fail, the item of an earlier row comes before the `WHERE` of a later one (`limit::the_first_error_met_is_raised`).
  `order_oracle`'s reference had the old order and met no such statement; it has the new one, and a test of its own draws
  4,000 statements with a `LIMIT` alone, some of which only the new order answers.

**Step 2: the rows handed on** (22 December 2026), sections 3 and 4, as written: `Derived::once`, `derived_each`,
`Loops::passed`, `subquery::OPEN` (2), and `EXPLAIN`'s line. What the plan left open, or got wrong:

- **The assertion that none is made twice is let go of by any subquery's error**, not by its own alone (`Runner::failed`).
  Inside a key's value that fails, a subquery in `FROM` can end well and the expression around it fail; the key's error is
  caught, and the subquery is then asked for again. The prototype's assertion would have panicked.
  `from_rows::run_again_after_an_error_that_is_caught` holds it.
- **The five tests section 3 names** failed by `EXPLAIN`'s line, and no other; `carried-in` pins it twice.
- **`depth`** has the six shapes. No shape overflowed on 448 KiB with a limit of 2, so the step's gate did not arise: the
  whole run passed 10 times of 10, and 3 of 3 again after step 4.
- `server/` builds, and its tests pass.

Tests: `src/sql/tests/from_rows.rs` (10), and cases in `memory`, `limit`, `stop`, `depth` and three script files. The rows
and the errors those scripts give as SQLite 3.50.4's were run on it.

**Step 3: the oracles and the breaks** (22 December 2026). `support::run_both` runs a query's plan as built and, where it handed
rows on, again with every subquery held: the same rows in the same order wherever the second runs. In the default seeds
it compared 3,469 runs in `from_oracle`, 3,515 in `join_oracle`, 446 in `union_oracle` and 29 in `sub_oracle`, and found no
difference. No oracle drew a statement that runs only because an error is not reached; `from_rows` and the scripts hold
those. `join_oracle`'s other two tests draw no subquery in `FROM`.

The breaks, the plan's seven and two more, each in a copy of the tree, each seen to fail:

| Break | Named tests that failed |
| --- | --- |
| Rows gathered for a batch not served at the end | `from_rows::what_is_gathered_when_the_subquery_ends_is_served`, alone |
| The stop not passed back | `from_rows::how_much_is_read`, `an_error_not_reached` and one more, `from_oracle`, `join_oracle`, `sqltest::subqueries` |
| An error raised before the rows gathered | `from_rows::a_batched_lookup_over_a_subquery_that_stops_or_fails`, alone |
| `once` taken as true | `from_rows::run_once_in_every_place`, `carried_into_a_set`, `from_oracle`, `sqltest::explain` |
| The rows kept passed over | `from_rows::first_in_a_fallback_and_later_in_the_loops_given_up`, alone |
| `Handed` without its charge | `memory::what_is_left_of_the_rows_handed_on_is_counted`, `each_holder_of_rows_is_counted` |
| No limit on those open | `from_rows::no_more_than_two_are_open`, alone |
| A read in an index's order given as it comes | `limit::a_read_in_order_whose_keys_are_cleared_keeps_its_budget`, alone |
| An error that does not let go of the assertion | `from_rows::run_again_after_an_error_that_is_caught`, alone |

**Step 4: the measurement** (22 December 2026), on the laptop server, a release build of the tests, 1,000,000 rows, 7 runs
each way taking turns (`sql_costs_part_eleven` of `src/sql/tests/costs.rs`, new; `~/db_work/from-rows-eleven.sh`, results
in `results/from-rows/`). *Before* is the same queries on `c96b5b6`, a build of its own run between this one's groups, the
least of 14. *Held* is this build with a limit of 0, *handed on* with 2. Least times, in ms, and the most bytes counted for
`Limits::memory`, in MB:

| Query over the subquery | Before | Held | | Handed on | | Handed on / held |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| a. `count(*)` of `f`, no subquery | 871 | 870 | 0 | 876 | 0 | 1.007 |
| b. `LIMIT 1000000`, counted | 1,430 | 1,365 | 147 | 1,188 | 0 | 0.870 |
| c. `LIMIT 1000000`, `LIMIT 10` around | 1,220 | 1,177 | 147 | 0.2 | 0 | 0.000 |
| d. `UNION ALL`, counted | 2,704 | 2,820 | 294 | 2,408 | 0 | 0.854 |
| e. `UNION ALL`, `LIMIT 10` around | 2,334 | 2,377 | 294 | 0.3 | 0 | 0.000 |
| f. `DISTINCT`, counted | 3,208 | 3,241 | 83 | 3,021 | 83 | 0.932 |
| g. Grouped into 1,000,000, summed | 6,684 | 6,842 | 352 | 6,704 | 352 | 0.980 |
| h. Sorted, counted | 6,340 | 6,224 | 230 | 5,429 | 230 | 0.872 |
| i. `UNION ALL`, joined to 100 held rows | 4,902 | 4,963 | 294 | 4,636 | 0.01 | 0.934 |
| j. `UNION ALL`, joined to `f` by its key | 5,739 | 5,645 | 294 | 5,457 | 0 | 0.967 |
| k. `UNION ALL`, joined, `LIMIT 10` around | 3,634 | 3,338 | 294 | 923 | 0 | 0.276 |
| l. Four `LIMIT`s nested, counted | 2,731 | 2,462 | 588 | 2,113 | 294 | 0.858 |
| m. A statement's own `LIMIT 1000000` | 1,252 | 1,168 | 147 | 1,186 | 147 | 1.015 |

- **No case is slower by more than 2%**, against held or against before. *a* and *m* have no subquery, so both ways run
  the same code: their 0.7 and 1.5% are the noise. *d* and *g* held came out 4.3 and 2.4% above before, so both builds ran
  them again in turn, 5 runs each way (`results/from-rows/from-rows-dg.log`): level, *d* 2,697 and 2,715 held against
  2,666 and 2,724 before, *g* 6,669 and 6,701 against 6,683 and 6,650. *d* handed on was 0.88 and 0.92 times as long as held in those.
- **Held bytes are this build's.** Before the plan *i*, *j* and *k* should have held 588 (not measured here:
  section 7's 117.6 at 200,000 rows, five times over), since a join copied the kept rows; with a limit of 0 it no longer
  does.
- *k* still takes 0.9 s: the plan holds `f`, keyed by `id`, and so reads it whole once before the first row (`EXPLAIN`, at
  100,000 rows). A lookup for ten rows would be far less, but the planner prices the loops as if every row were wanted;
  its costs stay as they were (assumption 7).
- *l* holds the third and the fourth subquery, as the limit of two has it.

**Gate**: the limit of two **kept, and the plan accepted as built** (your decision, 22 December 2026). No case was slower by
more than 2%.
