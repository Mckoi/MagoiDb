# Heuristics for the planner's choices: design plan

A review of stages 3 to 6 of the order in `docs/remaining_work.md`, section 8, found eight
places where one constant or one rule stands for cases that the laptop server's
measurements showed to behave differently (the review's report, given by you on 29 November
2026). This plan takes six of them, the report's points 1 to 3, 6 and 8 and two of point
4's three, each a rule the planner or the executor can apply from what it already reads,
or from one fact `tables` adds. It leaves points 5 and 7 and the third of point 4, with the
reasons (section 16). Each rule is measured on the laptop server and kept or
dropped at a gate, and each reverses a decision made at an earlier gate, named in the
[assumptions](#assumptions).

```text
SELECT * FROM c WHERE z = 1 ORDER BY w LIMIT 10
  c: 100,000 rows; z = 1 on 10,000 of them, all in the last tenth of the ids;
  an index on z and one on w; counted (the counts plan's step 6, statement 2b)

today, as run                                 with this plan
w read in its order, 100 rows by id expected  the same
gives up after 1,562 rows by id (n / 64)      gives up after 400 (4 times the expected)
then w read whole and sorted: a scan          then z's index, sorted: its 10,000 ids walked
190,000 rows walked, 12 times the fastest     about 37,000, some 2.4 times the fastest

  today's numbers are the counts plan's step 6, measured; the plan's are by hand
  (section 6), at a row by id of 52 to 57 rows walked and 4 times the expected
```

**Status:** written on 30 November 2026 against `83bb340`, and **being built**: step 1 built
and step 2's measurement run the same day, gate 1 put to you and decided the same day (the
Implementation notes); steps 3 and 4 built the same day, step 4's moved plans decided by
you the same day, and a review of steps 1 to 4 the same day, its findings fixed (the
Implementation notes, "After the review of steps 1 to 4"); steps 5 to 10 built the same day,
step 7's (a) scored first against the subquery joins plan's step 5 results, step 9's
measurement of the choices (part six) run on the laptop server and gate 2 put to you and
decided the same day, and step 11's guide and rules written with its decisions: **built**
(the Implementation notes); a review of steps 5 to 11 the same day, its findings fixed
("After the review of steps 5 to 11"). Its fifteen
assumptions were put to you the same day and confirmed as written; a second review the
same day, which you gave after, changed six of them in substance (3, 5, 7, 9, 10 and 12),
and you confirmed each as changed the same day, so none is open; the wording of 4's other
choice changed too. A third review, the same day, closed loopholes in 6, 7, 9, 10 and 12
without changing what any of them chooses, but for one change to 7 that you decided the
same day: a holding candidate past the budget is read sorted. Each change is marked in the
[assumptions](#assumptions). Section 17 says what I read, what I ran and what I did not
check, and which of the review's claims I checked.

In short:

1. **A walk bounded by its ids** (section 3): the executor reads gathered ids one by one
   only where they cost less than the walk it would make, which passes the rows between
   the first id and the last, not the table. Bunched ids were measured 33 to 84 times
   slower by id than by the walk. No plan changes; a read of a few ids side by side may
   walk, which the measurement times first.
2. **A row by id priced by the table's length** (section 4): `WALK_FACTOR` and `BY_ID`
   become one function of the table's length, interpolated between lengths measured. Statement 1b of the
   counts plan's step 6 (1,000,000 rows) read by id at 2.2 to 2.7 times the walk.
3. **A search priced by what it reads** (section 5): `tables` says how a search of an
   index reads rows; a search that does costs its probes; a count is priced apart; and a
   candidate is counted where its count's price, `COUNT_TIMES` over, is within the table's
   length, in place of `COUNTED_ROWS`. Not counting
   `s999` made it 5.3 to 8.4 times slower; counting `tb` at 1,000 rows was up to 2.3 times.
4. **An ordered read taken only with a margin, giving up sooner, onto the cheapest read
   sorted** (section 6). Statement 2b: 12 to 16 times the fastest.
5. **Two fixes of the weighing** (section 7): a held row's cost, and a table picked by
   cost only where every candidate has a number of its own. 7a of the statistics
   plan: 1.22 times.
6. **More subqueries made joins** (section 8): an aggregate, an `IN` and a `NOT IN` where
   an index answers the correlation, by a bound on the set's rows and a run's cost from
   statistics (an aggregate's set won 6.4 to 16 times; an `IN`'s or a `NOT IN`'s is taken
   only where a run reads the whole table or the item is analysed); an `EXISTS` and a `NOT
   EXISTS` whose outer columns have many values by statistics (not measured).
7. **A merge into a block run for each row** where an index then answers its correlation,
   stage 6 reading past that index so that it makes the sets it made (section 9). Not
   measured.
8. **The plan sets no constant** (section 10): two parts of `tests/costs.rs`, two gates.

Eleven build steps: the walk; the measurement of the parts, with its gate; a row by id by
length; a search by what it reads, and counting by it; the ordered read; the two fixes;
the subqueries; the merge; the measurement of the choices, with the last gate; the stack
and the deliberate breaks; the guide and the tidy-up. Each step is its own, kept or
dropped at the gates; a step that moves a plan the suite pins stops and lists it.

Ten things are easy to miss:

- **Three of the report's mechanisms do not hold as written.** The walk already starts at
  the first id and stops at the last (`exec::walk`): only the test that chooses it is
  blind. Capping 2b's budget at the alternative's cost changes nothing there, since that
  cost was estimated at 100,100, a walk of the whole table, about today's budget; what
  bounds 2b is the fallback and a budget tied to the read's own expected rows. And
  `(few, many)`, the index that searched dear, has a prefix: what makes a search dear is
  a comparison its prefix does not settle, not the want of a prefix.
- **The planner and the executor read the same numbers.** `WALK_FACTOR` is the test of a
  read by id in `exec.rs` and in `exec/join.rs` (`Loops::ids`, a lookup's and a held
  table's), the ordered read's budget and `order::expected`'s; `BY_ID` the estimate's
  (`choose::read_cost`, and `conditions::by_cost`, which prices an ordered read itself);
  `SEARCH` the same two's and the set's rule at run time (`index::ranges_for`, which has
  no table or statistics). Each becomes one function, or a price the plan carries, or a
  plan expects one read and gets another.
- **The span is an upper bound.** Ids leased in runs of 256 and rows deleted leave gaps,
  so the rows a walk passes are at most the span. A walk the rule then takes never passes
  more rows than the reads by id would have cost.
- **The estimate cannot see the span.** A read of bunched ids is still estimated as
  spread, as 2b's alternative was. Section 6's fallback is what bounds that.
- **Nothing tells the SQL layer the block cache's size** (16 MiB by default, a setting of
  the block servers): `magoi` gives it no number. So the length's tiers are by rows,
  measured on the scenario's tables, and a wider row passes the cache sooner.
- **A count is not two searches' price.** A count of an INTEGER index measured 0.6 to 0.8
  of one search, and `2 * SEARCH` is four times that: priced so, no one multiplier could
  count `ta` at 100 rows and leave `tb` at 1,000. A count is priced by a function of its
  own.
- **The suite's tables are short.** A rule that counts or prices a short table can move a
  plan the suite pins (`sqltests/explain/`, `join_order`, `picking`); each step lists the
  ones it moves, and every new path is forced by a test's choice.
- **A fallback is part of the plan**, so `EXPLAIN` writes it, and a field of `Node`'s goes
  last and boxed (the stack).
- **Statistics are of the columns an index starts with.** Section 8's rules read them and
  fire on nothing not analysed: the guess, a tenth of the length, gives `u.g` of 10
  values 10,000 at 100,000 rows, and would rewrite the very case check (3) of the subquery
  joins plan guards (the runs 4 to 141 times faster).
- **A merge into a block run for each row hands stage 6 a block an index answers**, and
  whether stage 6 will make a set is not known when the block's pass runs (its equalities
  are found after the block is read). So stage 6's rule (1) reads past the merged tables'
  reads, and makes the sets it made before (section 9).

## 1. Terms

- **The counts plan**, **the statistics plan**, **the subquery joins plan**, **the
  from-merge plan**, **the proofs plan**: `docs/sql-counts-plan.md`,
  `docs/sql-statistics-plan.md`, `docs/sql-subquery-joins-plan.md`,
  `docs/sql-from-merge-plan.md`, `docs/sql-proofs-plan.md`. **A candidate**, **the pick**,
  **counted**, **the ordered read**, **the sorted read**: the counts plan's. **Analysed**,
  **the rows a value**, `R`, `V(i, k)`: the statistics plan's. **A set**, **the rule**
  (of stage 6), **checks (1) to (3)**: the subquery joins plan's section 9 as its step 5
  gate left it. **A walk**, **by id**, **rows walked**, **a share**, **held**, **looked
  up**: as in the plans before.
- **The span** of gathered ids: the last less the first, and one.
- **A probe**: a comparison inside a search of an index that reads the slot's row, as
  `tables`' comparator does where the prefixes do not settle it.
- **Fresh**: a transaction's first reads of a table, as a statement planned and run alone
  meets it; **warm**: after a walk of the table in the same process.
- **A fallback**: the read an ordered read hands over to when it gives up.
- **The parts** (of the measurement): what one read, one search or one hold costs, at
  step 2. **The choices**: the statements, each run as chosen and each other way, at step 9.

## 2. What changes, and what does not

Changes:

- The executor's test of a read by id (sections 3 and 4).
- `WALK_FACTOR` and `BY_ID`, one function of the table's length (section 4).
- A search's cost, and so a lookup's, a range's, a count's and the set's rule (section 5).
- Which candidates are counted (section 5).
- The ordered read's budget and what it hands over to (section 6).
- A held table's cost, and an analysed table's pick (section 7).
- Which correlated subqueries are made joins (section 8).
- Which subqueries in `FROM` are merged (section 9).
- `tables` gains one public call (section 5); the plan's text gains one line (section 6).

Does not change:

- **The rows a statement gives**, as a set with each row as often, and in the same
  sequence under an `ORDER BY` whose keys leave no tie (section 11).
- Any stored format, log entry or merge.
- The reference (`Choices::scanned`), which scans, holds and rewrites nothing.
- What any plan before this one promises in `docs/client/sql.md`, but the numbers it
  quotes (section 14).

## 3. A walk bounded by its ids

Today (`exec.rs`, the gather of an index's ids, and `exec/join.rs`'s `Loops::ids`, a
lookup's and a held table's read through an index): `by_id(ids, length, factor)`, read by
id where `ids * factor < length`; else sorted and walked by `Tx::rows` from the first id,
stopping at the last (`walk`, and `Stream::Walk` in a join). The walk passes the live rows
between the two, not the table. A read whose ids are bunched in one run of the table reads
them by id where a walk of that run costs a fraction of it: 46 to 57 times slower at 100,000
rows and 33 to 84 at 1,000,000 (the counts plan's part one, measured again after its
review).

With this plan both read `by_id(ids, length.min(span.saturating_add(factor)), factor)`, the
span found while the ids are gathered (their least and greatest; under `Ids::Any` they are
not sorted before the test), and a walk's start, its search of the rows record, priced as
one row by id: so one id, or a few far apart, is still read by id, and two or more side by
side are walked. Nothing timed a walk of fewer than some hundreds of ids, and in a join a
lookup gathers a few ids for each outer row, often side by side (a user's orders written
together), where a walk would now start for each outer row: part five times 1 to 64 ids side
by side each way, alone and inside a lookup, and gate 1 keeps the start's price or moves it.
So:

| Ids gathered | Today | With this plan |
| --- | --- | --- |
| 1 of 100,000 | by id | by id (`64 < 65`) |
| 1,000 of 100,000, spread | by id (`64,000 < 100,000`) | by id: their span is the table |
| 1,000 of 100,000, one run | by id | a walk of about 1,000 rows (`64,000 >= 1,064`) |
| A lookup's 3 ids side by side, for each outer row | by id | a walk of 3 rows (`192 >= 67`) |
| 1,000 in two runs at the table's two ends | by id | by id: their span is the table (left: "No walk that skips", section 16) |

Factor 0 reads every id by id (`ids * 0 < span`) and `u64::MAX` walks (`ids * factor`
saturates at `u64::MAX`, never below the length the test takes), so the tests' forcing
stands. Nothing of the planner changes: the estimate still prices the read as spread
(section 6 says what bounds that).

## 4. A row by id priced by the table's length

`WALK_FACTOR` is 64 (the counts plan's step 2 gate, 28 November 2026) and `BY_ID` with it.
Measured, a row by id in id order against a walk:

| Rows | Spread ids cross one walk at | A row by id, in rows walked |
| --- | --- | --- |
| 100,000 | 1 in 55 | 52 to 57 at every spacing |
| 1,000,000, warm | 1 in 85 to 90 | 49 to 102 by spacing |
| 1,000,000, fresh (1b) | about 1 in 250 | about 250 |

and at random (`Tx::get`): 47 to 54 rows walked at 100,000 rows, 498 to 720 at 1,000,000,
where the 16 MiB block cache misses. One number fits the first row and not the others.

With this plan, `choose::by_id(rows)` gives the rows walked a row by id costs in a table of
`rows` rows, and `exec::factor(rows)` the executor's factor, both from one table in
`plan/choose.rs` (`BY_LENGTH`: the lengths measured and a factor at each), interpolated
between them on the logarithm of the length and flat below the least and past the greatest,
so that one row more never moves a factor by a step (assumption 3). Its numbers are set at
step 2's gate from fresh ones. Every place that reads `BY_ID` or `WALK_FACTOR` reads the
function: `choose::read_cost` (a range's rows, and a lookup's through `ranges_cost`),
`conditions::by_cost`'s ordered read (`in_order`, which prices by `BY_ID` and `SEARCH`
itself), `order::expected`'s budget, the test in `exec.rs` and in `exec/join.rs` (section
3), and the ordered read's give-up (`exec/order.rs`, section 6). `Read::factor` and the
loops' factor become a `Factor`, `Measured` or `Fixed(u64)`, so that the tests' 0 and
`u64::MAX` still force each read and `run` reads the function.

By hand, 1b at 1,000,000 rows with a factor of 250 there: `q < 10`'s 10,000 ids cost
2,500,000 by id against a walk of the table, so the plan and the executor both walk them, as
the fastest way did; at 100,000 rows nothing moves.

## 5. A search priced by what it reads

`SEARCH` is 100 rows walked for every index (the joins plan's step 8; kept at the counts
plan's step 2 gate). Measured (the counts plan's part one, rows walked):

| Search | 100,000 rows | 1,000,000 rows |
| --- | --- | --- |
| The INTEGER key, `few`, `many` (a prefix, one column) | 48 to 63 | 82 to 178 |
| `t`, TEXT, no prefix (as `CREATE INDEX` makes one) | 1,610 to 1,788 | 13,658 to 15,292 |
| `(few, many)`, a point on each: a prefix, its first column repeating | 1,014 to 1,167 | 12,226 to 16,015 |
| A count of the INTEGER key, `few`, `many`, the cache of probed rows on, fresh | 50 to 58 | 73 to 102 |
| A count of `t` or of `(few, many)`, the same | 659 to 1,105 | 11,186 to 28,247 |

The prefix rules (`model/tables/index.rs`): a slot holds the row id, and in an index with a
prefix 8 bytes of its first column's value before it. Equal prefixes settle an INTEGER, a
REAL or a BOOLEAN first column (but all zeros: a NULL, the lowest INTEGER); otherwise the
comparator reads the slot's row. So a probe is a row read at random, and:

| The index and the key searched for | Probes |
| --- | --- |
| No prefix (a TEXT or BLOB index `CREATE INDEX` makes) | every step: `ceil(log2 n)` |
| A prefix, its first column INTEGER, REAL or BOOLEAN, a key of that column alone | none |
| A prefix, and a key past the first column, or a TEXT or BLOB first column | the steps among the rows of one value: `ceil(log2(rows a value))` |

`n` is the index's length; the rows a value of the first column are `R / V(i, 1)` where the
table is analysed. Not analysed they are the guess, `ROWS_A_VALUE` (10), so such a key is
priced at 4 probes whatever the length: an underestimate (`(few, many)` at 100,000 rows has
1,000 rows a value, 10 probes), better than none, which `ANALYZE` corrects; gate 1 may take
`ceil(log2 n)` there instead. By hand at 100,000 rows, a probe at 52, analysed: `t` `100 +
17 * 52`, about 980 (measured 1,610 to 1,788); `(few, many)` `100 + 10 * 52`, about 620
(1,014 to 1,167). Within a factor of 2, where 100 is 10 to 18 times off at 100,000 rows and
more than 100 times at 1,000,000; step 2 measures the probe's cost, which may be dearer than
a row by id.

- **`tables` says it** (assumption 4): `Table::search_reads(index, columns)`, a
  `SearchReads` of the table's three rows (`None`, `AmongOneValue`, `Every`) for a search
  of a key of `columns` columns, from the stored definition, its prefix decided. `columns`
  is the key a search compares: the columns with points, one more for a bound on the next,
  and a row bound's columns.
- **The cost**: `choose::search(table, index, columns, rows)`, `SEARCH` (now the price of
  a search its prefix settles, measured 48 to 63 rows walked at 100,000 rows: gate 1 sets
  it) and the probes at `choose::probe(rows)`, a function of the length as `by_id` is.
  Read wherever `SEARCH` is: `read_cost`'s search a range, `ranges_cost`'s lookup for each
  outer row, `conditions::by_cost`'s ordered read, and the set's rule when the plan is made
  and when the read opens. The read opening has neither the table nor its statistics
  (`index::ranges_for` takes the index, the columns and the length, and runs for each outer
  row of a lookup), and a made read of one table is planned with no length read
  (`conditions::picked` takes the rule for it). So the plan carries what the search reads
  in a set's template (`Form::Set` and `Form::RowSet`, the only templates whose rule reads a
  search's price when the read opens; a lookup's price is the planner's alone): its
  `SearchReads`, and the rows a value of the first column where the plan gathered
  statistics, else the guess, left out of the template's `Debug` form, written by hand as
  `Then`'s is, so that the forms the picking tests cut stand. `ranges_for` works the price
  out from the length it reads already for the set's rule: no read more
  when the plan is made, and the length as it is when the read opens. A lookup through a
  TEXT index then costs about 10 times what it did at 100,000 rows, and a
  join that looked a TEXT key up may hold it instead.
- **A count's price**: a function of its own, `choose::count(...)`: a search for each
  bounded end of each range (an end left open searches nothing, as `Ix::count` has it),
  less what the two share. A count of an INTEGER index measured 0.6 to 0.8 of one search,
  and of `t` or `(few, many)` about one (the rows its comparisons read being its cost).
  Part five measures it beside the search, and gate 1 sets it.
- **What is counted** (assumption 5): a candidate the counts plan's section 4 lets through
  (ranges of constants, at most `COUNTED_RANGES`, no unique whole key) is counted where
  `COUNT_TIMES` times its count's price is no more than the table's length;
  `COUNTED_ROWS` goes. At the measured prices and `COUNT_TIMES` 2, a count of an INTEGER
  column (some 40 to 60 rows walked) is made from tables of about a hundred rows, and one
  of `t` (about 600 at 1,000 rows) from some thousands. The measured break-even (the counts
  plan's step 6): `ta` paid from 100 rows (193 against 234); `tb` lost at 1,000 rows either
  way (999 against 439 where the rule is right, 1,164 against 1,046 where it is wrong) and
  at 3,000 won only where the rule is wrong (1,527 against 2,784; 1,286 against 572 where
  it is right). Step 2 extends `ta` and `tb` to 10,000 and 30,000 rows; gate 1 checks that
  one `COUNT_TIMES` counts `ta` from 100 rows and leaves `tb` at 1,000, and where none does,
  assumption 5's other choice (two lengths, by what a search reads) is put to you.
- **Which tables are picked by cost** (assumptions 5 and 9): today a table is picked by
  cost where it is counted (by its length, every candidate) or analysed. Counting by
  candidate, a table is picked by cost, and weighs section 6's ordered read, where every
  candidate has a number of its own: its count, a unique whole key, statistics with an
  entry for its index (section 7), or a guess `COUNTED_RANGES` forces where the candidate's
  price would have let one of its ranges be counted (as on a counted table today; on a
  table too short to count, candidates of nine ranges are guesses and send it to the rule,
  as today). A candidate
  left uncounted by its count's price alone, with no statistics, sends the table to the
  rule: a count is never weighed against the guess its price kept from being counted (on
  `tb` at 1,000 rows, `p`'s count against `s`'s guess of 10 rows would take `s` whatever it
  holds).

The two searches of a count and of its read are made once each, as today; the cache of
probed rows still serves the second.

## 6. The ordered read: its margin, its budget and its fallback

Today: where `conditions::by_cost` weighs a read in an index's order against the `WHERE`'s
candidates (one table, keys and a `LIMIT`, counted), it takes it where `order::expected`'s
rows (`end / share`) cost less and lie within the executor's budget, `n / WALK_FACTOR` rows
by id. The executor (`exec/order.rs`, `in_order`) reads in order and keeps the window; past
the budget it gives up and starts again on the sort path over the same ranges, or a scan
for an index read whole. 2b's kept rows lay past nine tenths of the order: it spent the
budget, about a scan's worth, then scanned (the counts plan's section 7 accepted this, and
its step 6 gate left it).

With this plan, where the weighing runs (section 5's tables picked by cost):

- **The margin**: the ordered read is weighed as today, and taken only where its cost at
  `EXPECTED_TIMES` times its expected rows, no more than the rows its ranges hold (a
  candidate that holds the order cannot read past them), is no more than the cheapest read
  sorted: the cost `in_order` gives at those rows, its searches and its filter's runs among
  it, so that a TEXT index's dear searches and a filter's correlated subquery are weighed as
  well as the rows by id. So it is never taken where reading past its expected rows would
  cost more than the read it was weighed against; near the break-even the sort is taken, where a budget cut to
  the alternative's cost would give up on about a third of reads whose kept rows are spread
  (`LIMIT 10` of a tenth: expected 100, a spread of some 30). By hand, 2b: 4 times 100 rows
  by id at 64 and one search, about 25,700, against `z`'s read sorted, 100,100: taken. `x = 5 ORDER BY v LIMIT 2`
  through `o_xv`, whose ranges hold 10 rows: its worst is those 10 read in order, no more
  than the same read sorted: taken, as pinned.
- **The budget**: the lesser of `n / factor(n)` (today's) and `EXPECTED_TIMES` times
  `order::expected`'s rows. With `EXPECTED_TIMES` at 4 and kept rows spread, the read passes
  its budget only where its first `end` kept rows lie past four times where they are
  expected: for 10 rows of a share of a tenth, less than once in a million by the binomial;
  for one row (`LIMIT 1`), once in 55. The margin keeps what it can waste within the read it
  was weighed against.
- **The fallback**: the cheapest read sorted among every candidate the weighing costed, the
  ordered candidate itself sorted among them (its own ranges, today's fallback, where it is
  the cheapest), with its own filter (the conjuncts its ranges do not answer); for an index
  read whole, the cheapest candidate sorted.
- **The pick carries its order**: today `order::access` reads any index that holds the
  keys in its order, whatever the weighing chose, and a holding candidate past the budget
  is costed so, a scan's worth wasted (the counts plan's second review made its estimate say
  so). With the margin a holding candidate can be picked sorted: `Picked` then says so
  (`in_order: false`, set by `by_cost`), and `order::access` leaves it `Ids::Sorted`. A
  holding candidate past the budget is then read sorted from the start, its waste gone from
  its read and from its cost (your decision, 30 November 2026):
  `numbers::the_index_that_holds_the_order`'s `x IN` 25 values `AND v > 10 ORDER BY v LIMIT
  20` through `o_v` costs 1,100 where it is pinned at 2,100, and step 5 lists it and every
  pick the lower cost moves. A read a test forces (`Pick::Nth`) is read as `order::access`
  reads it today, as a fixed factor keeps today's budget.
- **Nothing else**: where no weighing ran (the rule's index for the order, `for_the_order`,
  on a table not picked by cost), the budget, the fallback and `order::access` are today's.

Under `Factor::Fixed(f)`, a test's, the budget is today's, `n / f`: 0 never gives up and
`u64::MAX` gives up at once, and the fallback is read whenever the read gives up, so that the
tests force each path. `order::expected`'s test of the budget reads the same budget, so the
plan never takes an ordered read it expects to give up. By hand, 2b at 100,000 rows: a
budget of 400 rows by id (the lesser of 1,562 and `4 * 100`), about 21,000 to 23,000 rows
walked, then `z`'s 10,000 ids, walked as one run from the first (as they were in the fastest
way), about 15,500: some 37,000 against 190,000, about 2.4 times the fastest where it was
12. At 1,000,000 rows, 400 by id at 250 and the run of 100,000 ids: about 1.9 times, where it
was 16. 2a (spread) and 2c (the near end) stop within the budget as today.

The `Then` (the budget and the fallback) is held in `Access::Index` beside `ids`, boxed
(section 12), and the executor's `rows` takes it in place of the same ranges. `Access`'s
`Debug` form is written by hand, leaving out a `Then` that is not there, so that every plan's
form the tests cut, and the index lines `support::check_text` reads from it, are as they
were. Its filter is a `Bound` that can hold a subquery, so every walk of a plan's
expressions goes through it: `block::is_finished` and `node_parts` (which
`estimate::subquery_costs` shares), `conditions::kept_out` and `explain.rs`. An `UPDATE` and
a `DELETE` with keys and a `LIMIT` read through the same path and take it too. `EXPLAIN`
writes it under the read: `gives up after: 400 rows, then: index c_z: z = 1`, the
fallback's index and ranges as any read's, its filter on a line after; `EXPLAIN ESTIMATE`
adds nothing (the estimate is the ordered read's, as weighed).

## 7. Two fixes of the weighing

**A held row's cost.** A later table held is read once and costs `TRY` for each pair of
held row and outer row (`choose.rs`), and nothing for holding its rows. In the statistics
plan's 7a (100,000 orders, 5 rates, analysed) both orders cost 250,000, and the order written
held `orders`: 1.22 times the other (holding 5 rows). With this plan a held table also costs
`HOLD` rows walked a row it holds, paid once; step 2 measures holding apart (100,000 rows
of `orders`' width against 5), and the step is built only if the measurement shows a cost
(the gate). By hand at any `HOLD` above 0, 7a holds `rates`. **And, beside it** (assumption
8), a table read again past `HOLD_BYTES` pays `TRY` for each of its rows tried against the
outer row, as a held one does: the statistics plan's 7b (1,000,000 orders, one rate), where
the read again cost 1,000,000 against the lookup's 1,000,100 and was 1.57 to 1.59 times
slower. Both move plans of statements not analysed.

**An analysed table's pick.** The statistics plan's assumption 8 picks an analysed table by
cost, counted or not, and takes any record: a table analysed while empty, or whose
candidates' indexes were built after its analysis, is picked by cost on the guesses alone
(left for you after its second review). With this plan it is picked by cost only where
every candidate that is not counted and no unique whole key has an entry in statistics that
hold rows (`R > 0`), section 5's rule; else as a table not analysed. One index built after
`ANALYZE` beside one analysed sends the table to the rule, where "an entry for a
candidate's index" would have weighed the old index's numbers against the new one's guess.

## 8. More subqueries made joins

The rule (the subquery joins plan's step 5 gate, 29 November 2026) takes a candidate where
(1) no index answers the correlation, (2) the block can keep more than one row, and (3) for
`EXISTS` and `NOT EXISTS` the outer columns hold a unique set of the block's rows and an
`EXISTS` is under no `LIMIT` without sort keys. Scored against step 5's measurement it took
the faster way in 126 of 149 statements, its 23 misses all where an index answers. This
plan widens it twice, each only where statistics say, so that it never fires where it could
only guess.

**(a) An aggregate, an `IN` and a `NOT IN` where an index answers the correlation.** Its
runs each search the index and read the rows a value, by id or by a walk; the set reads its
table once and is held, its rows tried for each outer row (an anti-join's and an
aggregate's set is always the inner side, and an `IN`'s is where the outer table is held).
So the set wins where its tries and its one read, shared among the outer rows, cost less
than a run. For a subquery of one table (of several, one table's statistics bound
nothing), kept, beside (2), where

```text
S * TRY + L / n <= search(index, k, L) + min((R / V) * by_id(L), L)
```

- `S`, a bound on the set's rows, by its form: an aggregate's set is grouped by the
  correlating columns (`grouped_of`), so `S = V`; an `IN`'s and a `NOT IN`'s is `SELECT
  DISTINCT` of the item and those columns (`set_of`), so `S` is the lesser of `L` and `V`
  times the item column's values, by the statistics of an index of the table that starts
  with it, else `L`.
- `V`, the values of the correlating index's first `k` columns by its statistics as
  analysed (`Statistics::values`), the index's collation the equalities'; `L`, the table's
  live rows, and `R` the rows the analysis saw (the statistics plan's `R`). A run reads the
  rows a value as analysed, `R / V`, as the planner takes them already (the statistics
  plan's assumption 3). The set's bound grows with the table: `V`, and the item's values,
  each times `L / R` where the table has grown, `S` no more than `L`. On a table just
  analysed `L` is `R`; with `L` for `R` on a table grown tenfold, the set would be taken ten
  times too small and a run ten times too dear.
- `n`, the outer rows a run is made for, by where the subquery stands. In a conjunct: the
  block's estimate of the rows reaching it; where the block has a window and no sort keys,
  and neither groups nor is a `SELECT DISTINCT` (each of which reads every row before its
  window, `exec/group.rs`), no more than the window's end (its offset and count) over the
  share the conjunct and those after it keep, since the runs stop when the window is full.
  In a select item: the rows the items are made for, under a window its end, with sort keys
  or without (`exec/order.rs` makes the outputs for the window's rows alone), and under a
  grouping its groups. The set is joined for every row either way.

On step 5's tables (`V` by their making, since nothing was analysed; `o.v`, the item of its
`IN` and `NOT IN`, has 3 values and no index):

| Case | Form | Set: `S * TRY + L / n` | A run | Taken | Measured |
| --- | --- | --- | --- | --- | --- |
| 1,000 users x 100, many values (`uid`) | aggregate | 300 + 100 | 100 + 100 * 64 | the set | the set won 16 times |
| The same | `IN`, `NOT IN` | 30,000 + 100 (`S = L`) | 100 + 100 * 64 | the runs, today's way | the set won 5.1 to 12 times |
| The same, `o.v` analysed through an index | `IN`, `NOT IN` | 900 + 100 | 100 + 100 * 64 | the set | as above |
| The same, under `LIMIT 10` | each | from 300 + 10,000 | 100 + 100 * 64 | the runs | the runs won 1.5 to 3.3 times |
| 1,000 x 100, few values (`f`, 10) | aggregate | 3 + 100 | 100 + a walk of 100,000 | the set | the set won 6.7 times |
| The same | `IN`, `NOT IN` | 30,000 + 100 | 100 + a walk of 100,000 | the set | the set won 4.6 times |
| The same, under `LIMIT 10` | each | at most 30,000 + 10,000 | 100 + a walk of 100,000 | the set | the set won 4.8 to 6.9 times |
| 100,000 x 10, many values | each | from 30,000 + 10 | 100 + 10 * 250 | the runs | the set held, `n` values for `n` rows: not run |
| 100,000 x 10, few values | aggregate | 3 + 10 | 100 + a walk of 1,000,000 | the set | `count`'s set won 6.4 to 6.7 times |
| The same | `IN`, `NOT IN` | 300,000 + 10 | 100 + a walk of 1,000,000 | the set, undone past `HOLD_BYTES` | made none, its rows estimated past it |
| Any, under `WHERE u.id = 7` | each | | | the runs, by (2) | even, or the runs 1.3 to 1.5 times |

So on these tables an aggregate's set is taken wherever it won; an `IN`'s or a `NOT IN`'s
where a run reads the whole table anyway (few values), or where the item is analysed through
an index; and where neither, they keep today's runs, which lost 5 to 12 times. The bound by
`V` alone, which this plan first had, was no bound for them: with `o.f` of 10 values and an
item of 50,000, the set can hold 500,000 rows. **First**, before it is built, the rule is
scored against step 5's saved results (`~/db_work/results/sql_costs_four_run1a.txt` to
`run3.txt`), to the gate's own bar: never slower than today by more than a tenth on any
statement it moves.

**(b) `EXISTS` and `NOT EXISTS` whose outer columns are no key but have many values.** Check
(3) wants the outer columns a key, so that answers kept by their values would never be
taken again; a column of 10 values runs ten times and wins 4 to 141 times. Between the two
lies a column such as `orders.user_id` of 50,000 users: no key, and its values overflow the
1,024 answers kept (`KEPT_RUNS`), so that nearly every row runs, each a read of the
subquery's table where no index answers. With this plan (3) also takes outer columns of one
table whose values, by the statistics of an index of that table that starts with them, in
the equalities' collations, are at least `MANY_VALUES` (4 times `KEPT_RUNS` to begin, set at
the last gate), no more than the block's estimate of the rows reaching the conjunct. The
values are as analysed (`Statistics::values`), not those a grown table is taken to have
(`Guess::values`, the live length over the rows a value): `u.g`, 10 values analysed at
1,000 rows, would be taken to have 10,000 at 1,000,000, and pass. Never the guess, which
would give `u.g` 10,000 values (the opening's list). Step 5 measured nothing between a key
and 10 values: step 9's part adds an outer table of 100,000 rows whose correlated column has
500, 5,000 and 50,000 values.

**What a plan reads.** `n` is the block's estimate, and (b) reads the outer table's
statistics. A block that is not estimated today (the statement's own, outside `EXPLAIN
ESTIMATE`) gathers its numbers for this only where a candidate needs (a) or (b): an index
answers its correlation, or (3) finds no key. So `create_plan` of such a statement reads a
length and statistics where it read none; `docs/client/sql.md` section 3 says so, and step 7
lists the tests that pin what a plan reads and moves (`join_order::the_lengths_a_plan_reads`,
`numbers::what_a_plan_of_one_table_reads`, `statistics`' reads by `note::statistics`,
`estimates`' blocks estimated), each run with such a subquery added.

What the two leave is the subquery joins plan's section 21 and section 8 of
`docs/remaining_work.md`: an index made for a held set, which would make (a)'s quadratic
case cheap, and the semi-join's group.

## 9. A merge into a block run for each row

The from-merge plan's assumption 5 (confirmed by you on 28 November 2026): nothing is merged
into a block run for each row, so that a subquery in `FROM` inside a correlated subquery is
made once and kept for every run. Its second other choice is this section: merged there
where an index then answers a condition that reads a captured value.

What stage 6 leaves of the case: under `EXISTS (SELECT 1 FROM (SELECT * FROM orders WHERE
status = 'open') o WHERE o.user_id = u.id)` the subquery is not merged, no index answers
`o.user_id = u.id` on its held rows, and where `u.id` is a key the rule makes it a set: read
`orders` once, joined, which beat runs through an index (`EXISTS` through `oi_uid` at 1,000
users by 1.2 times; at 100,000 users the set took 11.7M and 23.7M rows walked where the runs
through `oi_uid` took 22M to 70M). It stays run for each row, each run trying every held row,
where the rule turns it away: one outer row (`WHERE u.id = 7`, check (2)), a `LIMIT` without
sort keys, or outer columns no key (check (3)). There a run through `orders_user` reads a
user's few orders where a run through the held rows tries them all, and with one outer row
the subquery is made, a read of `orders`, for one search's worth.

Whether stage 6 will make a set is not known when the block's own pass runs: `sub::marked`,
before it, checks only the first rules of the subquery joins plan's section 4, and
`candidate`, which finds the equalities check (3) reads, runs after the block is read
(`block::read_marked`, then `sub::decided`). So the merge is made on the block's own facts,
and stage 6 is made blind to it:

- `from::step`'s test of `once` is widened: a block that runs for each row also merges a
  subquery its rules let through (the from-merge plan's section 5, rules 3 to 11,
  unchanged) where, merged, the read of one of the subquery's tables takes an index for a
  captured value: the rule a made read is picked by (`index::made_looked`, which reads
  nothing), over that table's conjuncts of the block's scope, takes an index whose walk
  takes an equality to a captured value (`c = outer(...)`), one the handle can open in the
  equality's collation; none of the subquery's own conjuncts can fail; and the merged block
  stays within `MERGE_NODES`. The pick is asked, not whether some index could answer: a made
  read's pick prefers no captured value, so with an index on `status` first in the schema
  `status = 'open'` would take it, and each run would read every open order where it had
  the held rows; and `o.name = u.name COLLATE nocase` beside a `binary` index on `o.name`
  takes no index for the captured value at all.
- The tables it brings are marked on the block, a flag a source (`Block::merged_runs`),
  kept in step by every later change of its sources (a later merge, `proofs::drop_source`);
  `Rule::FromMergedRun` counts the merge for the tests alone. `block::read_marked`, which
  holds the block and the plan it read, works out rule (1) (`answers_correlation`) passing
  over the reads of marked sources, and hands the answer to `sub::decided` in `Marked`
  beside the copy. Nothing is added to `Node`, `Source` or `Step`.
- So where stage 6 made a set of the block as it was, it still does, over the merged block,
  which reads the subquery's tables straight into the set where before the subquery was made
  and the set then made from it. Where it made none (a rule of its section 4 or a check
  turns it away, or `HOLD_BYTES` undoes it), the block runs through the index.

The two conditions keep stage 6's copy as it was: `copy_of` refuses a block with a conjunct
that can fail, and one past `MERGE_NODES`; merged, the subquery's conjuncts are the
block's, so a merge that brought one that can fail, or passed the budget, would lose a set
the block had. A candidate's rule 8 (every captured value one side of a correlating
equality) is not touched: a subquery in `FROM` captures nothing, being made once a
statement. Else nothing is merged there, as today. A conjunct with a captured value carried
into a subquery that stays (the from-merge plan's section 18) is left. Step 9 measures the
three shapes the rule turns away and the plain case (a key's `EXISTS`, which must stay a
set), merged and not, each with and without an index on `status` beside the user's, at
1,000 and 100,000 users.

## 10. The constants, and the measurements

The plan sets no constant: each is built at a value given at a gate, measured on the laptop
server in a release build, as the counts plan's part two was (`tests/costs.rs`, ignored,
`SQL_COSTS_DIR`, on a `Magoi::local` system of the single shape).

**Part five, the parts** (step 2), at 100,000, 300,000, 1,000,000 and 3,000,000 rows, each
line fresh and warm, three rounds, the least and greatest:

| Line | Sets |
| --- | --- |
| Spread ids by id against a walk, 1 in 4 to 1 in 512, and bunched in one run | `BY_LENGTH`; checks section 3 |
| 1 to 64 ids side by side, by id and by a walk, alone and in a lookup for each outer row | the price of a walk's start (section 3) |
| A row at random by `Tx::get` | `choose::probe` |
| A search of an INTEGER index, of `t` and of `(few, many)`, a key of one column and of two, and a count of each beside it | `SEARCH`, the probes, a count's price |
| `ta` and `tb` (the counts plan's) at 100 to 30,000 rows, the rule, counted and the right read forced | `COUNT_TIMES` |
| Holding 5 rows and 100,000 of `orders`' width, read once beside the same read not held | `HOLD`, and whether section 7's first fix is built |

**Gate 1**, after step 2: step 1 kept, or the walk's start priced again; the lengths and
factors of `BY_LENGTH`; `SEARCH`, the probe and a count's price; `COUNT_TIMES`, or two
lengths (assumption 5's other choice) where no one number counts `ta` from 100 rows and
leaves `tb` at 1,000; `HOLD` (or the fix dropped); `EXPECTED_TIMES` and `MANY_VALUES` to
build with; and which of steps 3 to 8 are built.

**Part six, the choices** (step 9): the counts plan's part two (statements 1 to 6, `ta`,
`tb`, `s999`, `s1000`), the statistics plan's part three (7a to 7g), the subquery joins
plan's part four with every table analysed and with an index on `o.v`, section 8 (b)'s
outer table, and section 9's three shapes and the plain case; each run as chosen, by the
rule and as before this plan (a test's choice that turns each section off), and each other
order and read forced; 2b's shape with its kept rows at the far end, the middle and spread,
at `EXPECTED_TIMES` 2, 4 and 8; and an ordered read near the break-even (its alternative
within 1.5 times its expected cost), its kept rows spread, taken and turned away by the
margin.

**Gate 2**, after step 9: every statement where the chosen plan was not the fastest, with
the numbers the planner had; each section kept or taken out; `EXPECTED_TIMES` and
`MANY_VALUES`.

## 11. What a statement gives

- **Its rows are what it gives today**, as a set with each row as often, and under an
  `ORDER BY` whose keys leave no tie in the same sequence: each section changes a read, an
  order of the loops or a block's form, never what a row is.
- **With no `ORDER BY`**, the sequence, the rows a `LIMIT` alone takes and a group's shown
  row may change, as they follow the plan already: a walk gives row id order where reads
  by id under `Ids::Any` gave the index's (section 3); a merge into a block run for each
  row reads its rows in the merged read's order (the from-merge plan's assumption 2).
- **Under an `ORDER BY` with ties**, a fallback (section 6) gives ties in row id order, as
  today's sort path does after giving up.
- **Errors**: which conjunct fails first follows the plan, as it does today.

## 12. The stack

`depth` gains a phase after `forced_all`, a function of its own: on `c`, the shapes of
`counted_all` planned with every section on (a TEXT index among `c`'s, so that a search is
priced by its probes); an ordered read with its `Then`, 15 subqueries nested, each run with
a budget that forces the fallback; and `EXISTS` nested 15 deep through a subquery in `FROM`
merged into each run (section 9). Each planned, written, run and planned under `EXPLAIN
ESTIMATE`. Every shape but the known one is to pass 10 runs of 10 on 448 KiB after each step
that touches the planner. The `Then` is boxed in `Access::Index`, which every level of
subqueries holds; the new functions are loops over lists of their own, and none recurses
over an expression.

## 13. Tests

Each section is on by default and off in the reference and under an order, reads or lengths
a test gives (assumption 13): `Choices::tuning: Option<Tuning>`, a set of the sections
(`Tuning::ALL`, `Tuning::NONE`, or one taken out), decided by `Choices::tuned()` alone and
settled by `for_subqueries`, as the plans before decided theirs. The executor's span
(section 3) has no switch: the tests force it by the factor.

- **Section 3** (`tests/reads.rs`, `join_picking.rs`, `held.rs`): one run of ids walked
  where by id before, its rows by `note::walked` and `note::by_id`; one id by id; spread
  ids by id as before; two runs at the two ends by id; a lookup's ids side by side walked
  for each outer row, and a held table's index read; factors 0 and `u64::MAX` in both
  places; a table with gaps of deleted rows.
- **Section 4** (`tests/reads.rs`, `numbers.rs`): the factor at and between measured
  lengths, read by id and walked either side; the estimate's `BY_ID` the executor's at
  each; `order::expected`'s budget and `conditions::by_cost`'s ordered read at each.
- **Section 5** (`tables/tests/indexes.rs`; `numbers.rs`): `search_reads` for each row of
  its table, against the rows the comparator reads (a counter of its reads, `cfg(test)`,
  beside the cache of probed rows), and the key's columns counted for a bound and a row
  bound; a search's and a count's price by hand for each kind, a count open at one end; a
  lookup through a TEXT index weighed against a held table, either side; the price in a
  made read's template the one `ranges_for` reads; which candidates are counted, either
  side of `COUNT_TIMES`, by `note::counts`, for an INTEGER index and a TEXT one; a table
  with a candidate uncounted by its price alone picked by the rule, and one of ten rows
  whose two candidates pass `COUNTED_RANGES` picked by the rule; a made read's price worked
  out from the length its read opens with, the plan reading none.
- **Section 6** (`numbers.rs`, `order.rs`): the margin, a read taken and turned away either
  side of it, `o_xv`'s pinned read kept, and the margin over a TEXT index's searches and over
  a filter that runs a correlated subquery; a holding candidate the margin turns away, and
  one past the budget, read sorted, not in its order; the budget the lesser of its two; the fallback the
  cheapest read sorted, the ordered candidate itself where it is; the far end's rows read by
  `note::by_id` and `note::walked`; the rule's ordered read (no weighing) as today;
  `Factor::Fixed` 0 and `u64::MAX` with a `Then`; a `Then` whose filter holds a subquery,
  finished, costed and written; an `UPDATE` and a `DELETE` with keys and a `LIMIT`; the text
  whole. `order_oracle` plans every statement with keys and a window once more with a
  budget of one row (`BUDGET`, a thread's switch, `cfg(test)`), so that every fallback it
  meets is read, against its reference.
- **Section 7** (`join_order.rs`, `statistics.rs`): 7a's shape holds the shorter table;
  7b's looks up; a table analysed while empty, and one with an index built after `ANALYZE`
  beside one analysed, picked by the rule.
- **Section 8** (`sub_joins.rs`): each row of (a)'s table with statistics given
  (`Analysed::Given`), either side of the inequality, and not analysed as today; each
  form's bound (an aggregate's by `V`, an `IN`'s by `V` times its item's values, by `R` with
  the item not analysed); a subquery of two tables not taken; `n` under a window, its offset
  among it, and not cut under a grouping or a `SELECT DISTINCT`; a select item's `n` the
  window's end under sort keys; a grown table's bound and
  run, `L` beside `R`; (b) at `MANY_VALUES` and one below, a key, a column not analysed as today, and
  `u.g` on a grown table not taken; what a plan reads with each; `subjoin_oracle` with
  statistics given on a share of its statements, against its reference.
- **Section 9** (`from.rs`, `sub_joins.rs`): each shape merged into a run and not; the plain
  case made a set over the merged block, by `note` and its text; a subquery with a conjunct
  that can fail, one past `MERGE_NODES`, one whose equality is in a collation its index is
  not, and one whose made read an index of constants takes, not merged into a run; the marks kept through a later merge and a dropped source; `from_oracle` and
  `sub_oracle` plan a share again with the section on, against their references.
- **The oracles**: `oracle`, `join_oracle`, `order_oracle`, `group_oracle`, `sub_oracle`,
  `union_oracle`, `from_oracle`, `subjoin_oracle` and `write_oracle` plan their statements
  with `Tuning::ALL` and `Tuning::NONE` at three factors, and with `Factor::Measured`.
- **The breaks** (step 10), each with the tests that should fail: the span from the table's
  length; the span one short; the span in `exec.rs` but not in `Loops::ids`; the walk's
  start not priced; the executor's factor not the estimate's at a length; the probes of a
  prefixed INTEGER key of one column counted; a count priced as two searches; a count
  weighed against a guess its price kept from being counted; the margin left out; the
  fallback the same ranges; `order::access` reading a sorted pick in its order; the margin
  of rows by id alone; the budget without `EXPECTED_TIMES`; the fallback's filter the
  ordered read's; `HOLD` paid for each outer row; a table with one candidate's entry missing
  picked by cost; (a) not analysed; an `IN`'s set bounded by `V`; `n` cut under a grouping;
  a run's rows a value from the live length; (b) on `Guess::values`;
  stage 6's rule (1) reading a marked table's read; a merge into a run where no index
  answers, or where its index is in another collation, or where the made read's pick takes
  an index of constants.

## 14. Documentation

- `docs/client/sql.md`: section 4's "Reading through an index" (a walk bounded by its ids;
  a row by id by the table's length, in place of 64, `n / 64` and "a table of more than 640
  rows"; a search by what it reads; what is counted, in place of 1,000 rows, and which
  tables are picked by cost; the ordered read's margin, budget and fallback, its line in
  `EXPLAIN`); the joins (a lookup's ids walked, a held row's cost, a table read again, a
  lookup through a TEXT index); section 3's `create_plan` (what is counted, and the length
  and statistics a statement with a correlated subquery now reads); the subqueries made
  joins (section 8's two rules, statistics needed); the merges (into a block run for each
  row); section 9's list.
- `docs/client/tables.md`: `Table::search_reads` and `SearchReads` in the table of a
  table's calls, and a paragraph in section 5 with the prefix rules; section 9, part five's
  numbers.
- `.claude/rules/sql.md`: this plan among its plans and in its paths; the lines of
  `exec.rs`, `exec/join.rs`, `exec/order.rs`, `plan.rs` (`Choices::tuning`,
  `Access::Index`'s `Then`), `plan/choose.rs`, `plan/numbers.rs`, `plan/conditions.rs`,
  `plan/order.rs`, `plan/index.rs`, `plan/sub.rs`, `plan/from.rs`, `explain.rs`; the tests;
  the stack.
- `.claude/rules/tables.md`: the call. `CLAUDE.md`: the plan out of "Plans not built yet".
  `docs/remaining_work.md`: section 1, section 6's files on the laptop server, and section
  8's points this plan takes.

## 15. Build order

1. **The walk bounded by its ids** (section 3), in `exec.rs` and `exec/join.rs`, with its
   tests. Lists every test whose counts of rows read by id and walked it moves (`reads.rs`'
   edges, `correlated.rs`, `held.rs`, `join_budget.rs`, `join_picking.rs`,
   `sqltests/index/order.sqltest`, among those to look at). Nothing of the planner; gate 1
   keeps it or prices the walk's start again.
2. **The measurement, part five** (section 10), and **gate 1**.
3. **A row by id by the table's length** (section 4), at gate 1's numbers. Lists every plan
   the suite pins that moved.
4. **A search by what it reads, a count's price, and what is counted** (section 5):
   `tables`' call first, with its tests, then the prices, the price carried in a made
   read's templates, the rule of counting and of the tables picked by cost. Lists the moved
   plans.
5. **The ordered read** (section 6): the margin, the budget, the fallback, the pick's
   order, its text, `BUDGET` and `order_oracle`'s run. Lists every plan the suite pins that
   moved, the holding candidate past the budget read sorted among them.
6. **The two fixes** (section 7), the first only if gate 1 kept it. Lists the moved plans.
7. **The subqueries** (section 8): (a)'s scoring against step 5's saved results first,
   reported before anything is built on it; then (a), then (b); and what a plan reads,
   listed.
8. **The merge into a block run for each row** (section 9), the mark and stage 6's rule
   (1) reading past it together.
9. **The measurement, part six** (section 10), and **gate 2**.
10. **The stack and the deliberate breaks** (sections 12 and 13).
11. **The guide, the rules files and the tidy-up** (section 14); files put back to CRLF
    after `cargo fmt`.

Every step that touches the planner runs `depth` on 448 KiB and stops if a shape that
passes today fails. Steps 3 to 8 each stand alone: one dropped at a gate leaves the others.

## 16. Later, and not taken

**Of the report's eight, not taken here**, each with the reason:

- **The answers of a correlated subquery not kept where its captured columns are a key of
  the block's rows** (the report's 4.3). The report says such a cache never hits. It does:
  an alias named twice evaluates its subquery twice for each row under one number, and a
  block that itself runs for each outer row meets the same captured values again in each
  run. You also chose to keep answers for every correlated subquery, with this as its
  other choice (the subquery joins plan's assumption 15, 29 November 2026), and nothing
  measured the cost of a key made and missed against a run.
- **The number of values kept for a column of few values, the rows a value for one of many,
  as a table grows** (the report's 5). The statistics plan's step 4 ran its grown tables:
  14 of 14 chose the fresh analysis's plan with the rows a value kept, and you kept it
  twice (its assumption 3, 28 November 2026, and its gate, 29 November). Its numbers are
  off for a status (7a's rows kept 2,000 where 20,000), and no measured plan turned on
  them. A rule by `V / R` would also have to place columns between the two ends. Section
  8 (b) reads the values as analysed, so that it does not lean on either.
- **`Block::ordered` set only where the block around reads the order** (the report's 7).
  It is a guard of what a statement gives, not of speed, and nothing measured what it
  costs. The report's list of what reads the order is short of it: by
  `expr/aggregate.rs`, `min` and `max` keep the first of equal values (a REAL's `0.0` and
  `-0.0`, a TEXT in a collation other than `binary`); a REAL `sum` and `avg` follow the
  order they add in; a group's key, and a `DISTINCT`'s or a plain `UNION`'s row, show the
  first of values equal but not alike (the same two); a group's shown row is a row's. The
  proofs plan's review left it so, and you kept the departure it rests on (its assumption
  4) on 28 November 2026.

**Found by the second review and left**: a set over a subquery in `FROM` is made from that
subquery's rows, made first: stage 6's copy holds it already read (`copy_of`: "tables and
subqueries in `FROM` read already"), so `orders` is held as the subquery and then as the
set. The copy given with the subquery still bound would let the set's block, which runs
once, merge it. Section 9 takes the case where an index answers; the rest is entered in
`docs/remaining_work.md`.

**Left by this plan**: the estimate told how ids lie (a read of bunched ids is priced as
spread, section 6 bounding it); the block cache's size given to the SQL layer; a walk that
skips between far runs of ids ("No walk that skips"); a probe of a NULL or of the lowest
INTEGER, whose prefix is all zeros, priced as none; an index made for a held set (section
8); section 8 (a) for a subquery of several tables, and (b) by a count of the values in
place of statistics; a merge into a block run for each row where the index answers a range,
not an equality.

## 17. What I checked

Read: the counts plan's Implementation notes (parts one and two, both gates, its reviews),
the statistics plan's section 8, assumptions, step 4 gate and second review, the subquery
joins plan's step 5 measurement and gate and assumption 15, the from-merge plan's
assumption 5, the proofs plan's review and its fix of `Block::ordered`, and
`docs/remaining_work.md`, section 8. In the code: `exec.rs` (`by_id`, the gather, `walk`,
which stops at the last id), `exec/order.rs` (`rows`, `in_order`: the window kept until
the budget, then the same ranges sorted or the scan), `plan/sub.rs` (`rule_takes`),
`exec/subquery.rs` (`KEPT_RUNS`, answers by number and key), `model/tables/index.rs`
(the prefix rules and the comparator), `model/tables/schema.rs` (`Index::has_prefix`, public:
the prefix as defined, decided on a stored index), and `magoi`, which has no setting of the
block cache.

**The second review** (30 November 2026, given by you). Checked against the code and taken:
`set_of`'s set is `SELECT DISTINCT` of the item and the correlating columns, and
`grouped_of`'s groups by those columns alone (`sub.rs`); `marked` runs before the subquery
is read and `candidate` after (`block::read_marked`, `sub::decided`), and `copy_of` refuses
a conjunct that can fail and a block past `MERGE_NODES`; `exec/join.rs`'s `Loops::ids` makes
the same test and walks; `conditions::by_cost` prices an ordered read by `SEARCH` and `BY_ID`
itself (`choose::gathered` reads neither); `index::ranges_for` has neither the table nor
statistics; `Guess::values` takes the analysed rows a value over the live length;
`numbers::pick`'s `counted` is one flag for the table; `Index::has_prefix` is public (this
plan had it wrong). Taken on its word: the spread of the reads to a window's rows near the
break-even (some 30 for 10 rows of a tenth), and that a step of `BY_LENGTH` would move a
plan at its edge (by construction). Not so: it read the step 5 table's `LIMIT 10` column for
`oi`, many values, as the set winning; the table reads `runs 1.5`, `runs 3.3` and `runs
2.8`, the runs winning, as this plan had it. Its `n` was right all the same: the window's
end, and over the share.

**The third review** (30 November 2026, given by you, which agreed the step 5 reading).
Checked against the code and taken: `order::access` gives any index that holds the keys
`Ids::InIndexOrder` with a window, whatever `by_cost` weighed (`plan/order.rs`); a grouping
and a `SELECT DISTINCT` read every row before their window (`exec/group.rs`); the `Rule`
counts are kept for the tests alone (`exec.rs`, `note`); `answers_correlation` reads a plan's
made reads and lookups alone. Taken by reasoning: the grown table's `R` and `V` (the
planner already keeps the rows a value as analysed); the guess `COUNTED_RANGES` forces on a
short table; the made read planned with no length, whose read opens with one; the index's
collation for section 9. Found while taking it: `made_looked` falls back to the pick of
constants where the best index takes no captured value, and a made read's rank prefers none
(`best`'s `outer_first` off, `plan/index.rs`), so section 9 asks the pick; the outputs are
made for the window's rows (`exec/order.rs`), so a select item's `n` is the window's; and
only a set's template reads a search's price when the read opens.

Not checked: nothing was built or timed; every number "by hand" is from the measurements
above and the rules of this plan. Step 5's saved results on the laptop server were not
read (step 7 scores them). Which plans of the suite each section moves was not run. The
binomial bounds of section 6 are by hand. SQLite was not run: no section changes what a
statement gives.

## Assumptions

**Mine.** Each has its other choice; those that reverse an earlier decision of yours name
it. Each was put to you on 30 November 2026, four at a time (1 to 4, 5 to 8, 9 to 12, 13 to
15), with its other choices beside it and an example, and you confirmed every one as
written. The second review the same day changed 3, 5, 7, 9, 10 and 12 in substance, each
marked **changed after the second review**, and the wording of 4's other choice; those six
were put to you again the same day, each with its first form among the other choices, and
you confirmed every one as changed.

1. **One plan for the seven parts** (sections 3 to 9), each built, measured and kept or
   dropped at a gate. *Other choice:* a plan a part, in the order of their measured payoff.
   **Confirmed by you as written, 30 November 2026.**
2. **The executor's test reads the span, a walk's start priced as one row by id**
   (section 3), in `exec.rs` and `exec/join.rs`. Reverses nothing: the counts plan's part
   one left the bunched ids for its step 6, which left them. *Other choice:* left as today.
   **Confirmed by you as written, 30 November 2026.**
3. **A row by id priced by the table's length, interpolated between lengths measured
   fresh.** Reverses `WALK_FACTOR` and `BY_ID` as one number, 64, at every length (the
   counts plan's step 2 gate, 28 November 2026, kept after its review). **Changed after the
   second review**: interpolated on the logarithm of the length, where it was steps, which
   at an edge would move the factor from 64 to 250 for one row more. *Other choices:* steps
   by length, as first confirmed; kept at 64; warm numbers; or by rows times `ROW_BYTES`
   against a block cache of 16 MiB, a constant of the SQL layer.
   **Confirmed by you as changed, 30 November 2026.**
4. **`tables` gains `Table::search_reads` and `SearchReads`.** *Other choice:* the SQL
   layer reads `Index::has_prefix()`, public already, and works out the comparator's rule
   itself. **Confirmed by you as written, 30 November 2026**; its other choice reworded after
   the second review, which found `has_prefix` public.
5. **A candidate counted where `COUNT_TIMES` times its count's price, a function of its
   own, is within the table's length**, one rule for every kind of index. Reverses
   `COUNTED_ROWS` kept at 1,000 (the counts plan's step 2 gate, 28 November 2026, and its
   step 6 gate, 29 November, where "a threshold by the kind of index" was the other choice).
   **Changed after the second review**: a count priced apart from a search, where it was two
   searches, which overpriced an INTEGER count fourfold so that no one number could count
   `ta` at 100 rows and leave `tb` at 1,000; and gate 1 puts the first other choice to you
   where one number still cannot. *Other choices:* two lengths, one for indexes whose search
   reads rows; or kept.
   **Confirmed by you as changed, 30 November 2026.**
6. **`SEARCH` priced by the probes**, for the estimate and the set's rule both, the price
   carried in the plan for the read that opens. Reverses `SEARCH` kept at 100 for every index
   (the counts plan's step 2 gate). *Other choice:* the probes read for counting alone,
   `SEARCH` left for lookups and ranges. **Confirmed by you as written, 30 November 2026.**
   **Refined after the third review**, its choice the same: the plan carries what a
   search reads, and the read that opens works its price out from the length it reads.
7. **The ordered read taken only with a margin, its budget the lesser of today's and
   `EXPECTED_TIMES` times its expected reads, and its fallback the cheapest read sorted, the
   ordered candidate itself among them.** Reverses 2b as the counts plan's section 7
   accepted it and its step 6 gate left it. **Changed after the second review**: the margin
   (`EXPECTED_TIMES` times the expected reads, no more than the ranges hold, within the
   cheapest read sorted) in place of the alternative's cost in the budget, which near the
   break-even cut the budget to about the expected reads and gave up on some third of reads
   of spread rows; and today's budget under a test's fixed factor. *Other choices:* the
   budget the least of three with no margin, as first confirmed; the fallback alone; or the
   budget alone.
   **Confirmed by you as changed, 30 November 2026.**
   **Refined after the third review**, its choice the same: the margin weighs the ordered
   read's whole cost at those rows, searches and filter among it, and a holding candidate
   picked sorted stays sorted (`order::access` reads the pick's order); and, your decision
   the same day, a holding candidate past the budget is read sorted, no scan's worth
   wasted, which reverses the counts plan's second review's costing of that waste and
   moves its pinned cost from 2,100 to 1,100.
8. **A held row's cost, and the read again's `TRY`, taken together.** The second you left
   for a later plan at the statistics plan's step 4 gate (29 November 2026), since it moves
   plans of statements not analysed; it is one formula with the first. *Other choices:*
   the held row alone; or neither. **Confirmed by you as written, 30 November 2026.**
9. **A table picked by cost only where every candidate has a number of its own** (its count,
   a unique whole key, statistics with an entry for its index that hold rows, or a guess
   `COUNTED_RANGES` forces); else the rule. Narrows the statistics plan's assumption 8
   (approved by you, 28 November 2026), as its second review left for you. **Changed after
   the second review**: every candidate, where it was "a candidate's index", and the counted
   table under the same rule, so that a number is never weighed against a guess. *Other
   choices:* an entry for a candidate's index, as first confirmed; or any record, as built.
   **Confirmed by you as changed, 30 November 2026.**
   **Refined after the third review**, its choice the same: a guess `COUNTED_RANGES` forces
   counts as a number only where the candidate's price would have let it be counted.
10. **Stage 6's rule widened by statistics alone** (section 8), (a) for a subquery of one
    table, its set bounded by form. Reverses the rule as its step 5 gate decided it (29
    November 2026) where a table is analysed. **Changed after the second review**: an
    `IN`'s or a `NOT IN`'s set bounded by its item's values times `V`, or the table's rows
    where the item is not analysed, where it was `V`, which bounds an aggregate's set alone;
    on step 5's tables those two then take the set only with few values or the item
    analysed, and keep the runs that lost 5 to 12 times with many; `n` under a window its
    end over the share; and (b) by the values as analysed. *Other choices:* `IN` and `NOT IN`
    left out of (a); by the guess as well; or left.
    **Confirmed by you as changed, 30 November 2026.**
    **Refined after the third review**, its choice the same: `n` not cut by a window under a
    grouping or a `SELECT DISTINCT`, and a select item's `n` the rows its items are made
    for; a grown table's run by the rows a value as analysed, its set's bound grown with the
    table.
11. **`MANY_VALUES` built at 4 times `KEPT_RUNS`**, set at gate 2. *Other choice:*
    `KEPT_RUNS` itself. **Confirmed by you as written, 30 November 2026.**
12. **A merge into a block run for each row where an index then answers an equality to a
    captured value, none of the subquery's conjuncts can fail and the merged block is within
    `MERGE_NODES`; stage 6's rule (1) reads past the merged tables' reads.** Reverses the
    from-merge plan's assumption 5 (confirmed by you, 28 November 2026), whose second other
    choice this is. **Changed after the second review**: stage 6's decision cannot be known
    before the block's pass, so the merge is made on the block's own facts and stage 6 made
    blind to it, where it waited on stage 6; the set it makes is then over the merged
    block. *Other choices:* as decided; merged wherever an index answers, stage 6 seeing the
    index (the set lost where it was made); or merged always, with the measurement as the
    gate.
    **Confirmed by you as changed, 30 November 2026.**
    **Refined after the third review**, its choice the same: the index openable and in the
    equality's collation and taken by the made read's pick, not only able to answer; and
    the mark kept on the block, rule (1) worked out in `read_marked`.
13. **One switch for the sections, `Choices::tuning`, each section able to be taken out
    alone**, off in the reference and under a test's order, reads or lengths. *Other
    choice:* a switch of its own for each section. **Confirmed by you as written, 30
    November 2026.**
14. **What is left is section 16's list**, the report's 4.3, 5 and 7 among it, entered in
    `docs/remaining_work.md`. *Other choice:* any of it built here. **Confirmed by you as
    written, 30 November 2026.**
15. **The measurements are two ignored parts of `tests/costs.rs`**, as the plans before
    measured theirs. *Other choice:* a scenario of the load tool. **Confirmed by you as
    written, 30 November 2026.**

## Implementation notes

**Step 1: the walk bounded by its ids** (30 November 2026), as section 3 has it. `exec.rs`:
`Span` (the least and the greatest of the ids, taken as they are gathered, unsorted under
`Ids::Any`) and `Span::walked(rows, factor)`, the rows a walk of them costs, `rows.min(span
+ factor)`, the span the last less the first and one, the walk's start priced as one row by
id; `read_index` and `exec/join.rs`'s `Loops::ids` (a lookup's ids and a held table's read
through an index) both test `by_id(ids, span.walked(length, factor), factor)`. `by_id` is
unchanged, and so is the ordered read's give-up in `exec/order.rs` (section 6's, step 5).
Nothing of the planner changed.

What it moved: one test of the suite, `reads::the_choice_in_the_order_of_the_rows`, whose
two rows read by id lay side by side (`2 * 64 >= 2 + 64`), now walked; rewritten with the
two at the table's two ends (read by id, their span the table), three walked, and two side
by side walked, each by `note::take`. No other count of rows read by id or walked moved
(`reads.rs`' edges, `correlated.rs`, `held.rs`, `join_budget.rs`, `join_picking.rs`,
`sqltests/index/order.sqltest` among them), no plan, and every oracle passed: the full
suite, 1,361 tests of the crate and the rest, on the development PC.

Tests: `reads::the_span_of_the_ids` (`Span::walked` of none, one id, three taken out of
order, the two ends, the table's cap; one id by id, two side by side walked, a thousand in
one run walked and spread by id; factors 0 and `u64::MAX` each way) and
`reads::a_walk_bounded_by_its_ids` (a table of 1,000 rows less two deleted: one run of 100
walked as before, one run of 10 walked where it was read by id, one id by id, ten spread by
id, four at the two ends by id, two ids with a gap of two deleted rows between walked over
the two rows left, each by `note::take` under `Sorted` and `Any`, and factors 0 and
`u64::MAX`, the rows the scan's); `join_picking::a_lookups_ids_side_by_side_walked` (a
lookup of each user's three orders written together walked, 3 rows each, where it read
them by id; spread, by id; a held table's read through an index, three side by side walked
and spread by id; factors 0 and `u64::MAX`; the rows those of the order held).

`docs/client/sql.md`, section 4's "How the rows are read", says it (the rest of the guide is
step 11's).


**Step 2: the measurement, part five** (30 November 2026). `tests/costs.rs`'
`sql_costs_part_five`, ignored, run by hand on the laptop server in a release build
(`~/db_work/db-heuristics`, a copy of the working tree; its `costs.rs` lacks a later fix for
clippy, the same behaviour): `SQL_COSTS_DIR=<dir> cargo test --release -p db --lib
sql_costs_part_five -- --ignored --nocapture`, `SQL_COSTS_ROWS` (default
`100000,300000,1000000,3000000`), `SQL_COSTS_OPS` (calls a mean line, 2,000),
`SQL_COSTS_ONLY` (`small`, `random`, `search`, `side`, `crossing`, `passes`, `lookup`,
`hold`). Fresh: a transaction of its own, begun and an index's length read in it untimed;
warm: in the round's transaction after an untimed walk of the whole table. Three rounds,
the least and greatest, in rows walked of the table measured (a row walked 0.42 to 0.73
µs). Its tables: `c` as the counts plan's part one's (`id`, `few` of 100 values at random,
`many` distinct, `t` twelve letters, an index on each and on `(few, many)`), `g` (`rK` the
id over `K`, `K` 1 to 64, an index on each) and `go` (1,000 outer rows), `orders` (part
three's width), `rates` (5 rows) and `one` (1 row); `ta` and `tb` of part two at 100 to
30,000 rows in a system of their own. Results in `~/db_work/results/`:
`sql_costs_five_small.txt` (`ta`, `tb`), `_100000.txt`, `_300000.txt`, `_1000000.txt`,
`_3000000.txt` (every group but `small` and `passes`), and, run again after the first
reading, `_short.txt` (rows at random, searches and counts at 1,000 to 30,000 rows) and
`_passes_hold.txt` (1b's ids, and holding with one outer row, at 100,000 to 3,000,000).

**A row by id, ids spread in id order** (`Tx::get` of 1 row in 4 to 1 in 512, against one
walk from the first to the last), fresh; warm within a few per cent of it at every size:

| Rows | A row by id, in rows walked (1 in 4 .. 1 in 512) | Crosses one walk at | Bunched: by id over the walk |
| --- | --- | --- | --- |
| 100,000 | 56 .. 61 | 1 in 58 | 33 to 58 |
| 300,000 | 64 .. 72 | 1 in 66 | 54 to 68 |
| 1,000,000 | 50 .. 225, dearer as the ids thin | about 1 in 90 | 18 to 93 |
| 3,000,000 | 62 .. 225 | about 1 in 107 | 31 to 108 |

**1b's ids** (`i % 1000 < 10`, ten runs of ten every 1,000 rows): by id in the index's order
(by the value, then the id: ten passes over the table, as `Ids::Any` reads them) against
the same by id sorted and a walk, rows walked a row kept: 54 / 52 / 95 at 100,000 rows, 393
to 473 / 91 to 100 / 102 to 109 at 1,000,000, 429 to 478 / 102 to 112 / 104 to 111 at
3,000,000. So 1b's 250 a row (the counts plan's step 6) was the order of the reads, ten
sparse passes, not the factor: sorted, a row by id costs about the crossing.

**A row at random** (`Tx::get`), fresh: 14 to 22 at 1,000 rows, 20 to 28 at 3,000, 27 to 39
at 10,000, 37 to 53 at 30,000, 58 to 99 at 100,000, 70 to 147 at 300,000, 530 to 720 at
1,000,000, 1,100 to 4,100 at 3,000,000 (warm 1,100 to 1,400): past the 16 MiB block cache a
row at random is 6 to 13 times a row by id in id order.

**Searches and counts**, fresh, the cache of probed rows off (with it on, `t`'s and `(few,
many)`'s 0.55 to 0.7 of these below 1,000,000 rows, about the same above); warm within 10%:

| Rows | INTEGER key, `few`, `many`, `(few, many)` by `few` | its count | `t`, TEXT, no prefix (probes) | `(few, many)`, both (probes) | per probe |
| --- | --- | --- | --- | --- | --- |
| 1,000 | 11 | 8.5 | 289 (10) | 122 (4) | 28 |
| 3,000 | 17 | 14 | 476 (12) | 238 (5) | 38 to 44 |
| 10,000 | 19 to 29 | 15 to 23 | 700 (14) | 390 (7) | 49 to 53 |
| 30,000 | 36 to 41 | 28 to 32 | 1,090 (15) | 665 (9) | 70 |
| 100,000 | 68 to 84 | 53 to 58 | 1,988 to 2,051 (17) | 1,319 to 1,343 (10) | 113 to 125 |
| 300,000 | 119 to 142 | 72 to 85 | 2,764 to 2,866 (19) | 3,386 to 3,646 (12) | 140 to 280 |
| 1,000,000 | 99 to 164 | 56 to 65 | 15,221 to 15,559 (20) | 12,635 to 13,875 (14) | 760 to 920 |
| 3,000,000 | 138 to 169 (`few`); 640 to 890 (the key, `many`) | 77 to 81; 590 to 820 | 36,089 to 84,950 (22) | 25,962 to 29,185 (15) | 1,600 to 1,800 |

The probes are `ceil(log2 n)` for `t` and `ceil(log2(n / 100))` for `(few, many)` (100
values of `few`), and none for a key of `few` alone through `(few, many)`, as section 5's
table has them. A probe costs one to two rows at random. A count of an INTEGER index is
0.45 to 0.85 of its search below 3,000,000 rows; of `t` or `(few, many)` about one search.
At 3,000,000 rows a search of distinct keys misses the block cache, 640 to 890.

**Runs of ids side by side** (`k` from a random place, by id against one walk), by id over
the walk: one id 0.64 to 1.16 (a walk of one costs a row by id and a little), two 0.91 to
1.59, four 0.37 to 3.05, eight 1.15 to 5.7, 64 1.9 to 28; at 1,000,000 rows and more a walk
of up to eight is about even with reading them by id, and past it the walk wins. **In a
lookup for each of 1,000 outer rows**, rows walked an outer row, by id / walked / as step 1
chose: at 100,000 rows one id 132 / 151 / 131 and two 187 / 151 / 152, the walk 1.2 to 12.5
times cheaper from two on; at 1,000,000 and 3,000,000 rows the two are even up to four, the
walk 1.3 to 3.9 times cheaper from eight (each line run by id first: the same read differs
by up to a third between its lines). A lookup's outer row costs about a search and a row
at random (532 to 578 at 1,000,000 rows, 1,253 to 1,642 at 3,000,000), not the crossing.

**Holding**, rows walked a row of `orders`: read alone 0.97 to 1.45; `orders` outer and
`rates` held (5 tries a row, of `rates`' width) 1.80 to 2.43; `rates` outer and `orders`
held (5 tries a row, of `orders`' width) 2.04 to 2.92; `one` outer and `orders` held (one
try a row) 1.33 to 1.58. Each try clones the held row (`exec/join.rs`), so the tries are
told apart by the one outer row: a try 0.19 to 0.29 (of either width, within 0.04), and
holding a row 0.18 to 0.31 (0.29 to 0.31 at 100,000 rows, 0.18 to 0.19 at 1,000,000 and
3,000,000).

**`ta` and `tb`**, rows walked, counted / by the rule / the right read forced:

| Rows | `ta`, 4c | `tb`, 4d (`s` right) | `tb`, 4e (the rule right) |
| --- | --- | --- | --- |
| 100 | 241 to 272 / 266 to 271 / 163 | 925 to 1,400 / 455 to 523 / 442 | 1,058 to 1,134 / 516 to 542 / 451 |
| 300 | 342 to 351 / 642 to 666 / 241 | 1,462 to 1,523 / 779 to 814 / 765 | 1,203 to 1,272 / 530 to 542 / 523 |
| 1,000 | 324 to 329 / 1,351 to 1,421 / 217 | 1,795 to 1,820 / 1,672 to 1,677 / 913 | 1,381 to 1,451 / 576 to 589 / 576 |
| 3,000 | 381 to 420 / 2,866 to 2,996 / 262 | 1,810 to 1,826 / 3,518 to 3,656 / 853 | 1,361 to 1,407 / 598 to 637 / 598 |
| 10,000 | 517 to 522 / 6,926 to 7,079 / 435 | 2,360 to 2,437 / 9,268 to 10,460 / 1,205 | 2,518 to 2,600 / 1,233 to 1,277 / 1,231 |
| 30,000 | 1,398 to 1,448 / 20,486 to 20,565 / 1,281 | 3,009 to 3,166 / 27,435 to 27,735 / 1,534 | 4,086 to 4,133 / 2,438 to 2,524 / 2,419 |

So counting pays on `ta` from 300 rows (even at 100) and on `tb` from 3,000 (a loss of up
to 2.6 times at 100 and 300, even at 1,000), and where the rule is right (4e) its counts are
cost at every size, 1.7 to 2.4 times.

**What the plan had wrong, read off the runs:**

- **Section 4's opening and its 1b**: the crossing at 1,000,000 rows is about 90, not 250;
  at 90, 1b's 10,000 ids are still read by id (`900,000 < 1,000,000`), so step 3 as written
  does not change 1b. What made 1b dear is the reads' order (above).
- **A lookup's rows are rows at random**, which section 4 prices as rows by id in id order:
  the same below 300,000 rows (58 to 70 against 58 to 66), 6 to 13 times more past the
  block cache.
- **A search is not one price at every length**: 11 rows walked at 1,000 rows to 120 to
  160 at 1,000,000 for a search its prefix settles, and the probes from 28 to 1,800.
  `SEARCH` at 100 and a probe priced flat below 100,000 rows would price a count of `t` at
  1,000 rows at some 1,200 where it costs 285, and of an INTEGER index at 80 where it costs
  8.5; with `SEARCH` at 100 no one `COUNT_TIMES` counts `ta` at 100 rows and leaves `tb` at
  1,000 (it would have to be at most 1.25 and above 2.8).

**Gate 1, put to you on 30 November 2026**, each with its numbers above and its other
choices:

1. **Step 1**: kept, the walk's start priced as one row by id (a walk of one id costs a row
   by id and a little; from two side by side the walk is no dearer at any size, and from
   four to 64 up to 28 times cheaper). *Other choices:* the start priced at two rows by id;
   dropped.
2. **`BY_LENGTH`** (a row by id in id order; the executor's factor and the estimate's
   `BY_ID`): 58 at 100,000 rows, 66 at 300,000, 90 at 1,000,000, 107 at 3,000,000, as
   measured, flat outside. *Other choices:* 64 up to 300,000 rows (58 and 66 measured
   either side), so that no short table's number moves, then 90 and 107; kept at 64.
3. **`SEARCH` and the probe**: each a function of the length as `BY_LENGTH` is, from the
   table above (a search its prefix settles 11 at 1,000 rows, 17 at 3,000, 24 at 10,000,
   38 at 30,000, 75 at 100,000, 130 at 300,000 and 1,000,000, 750 at 3,000,000; a probe 28,
   40, 50, 70, 115, 140, 800, 1,700), a count 0.8 of the search and the probes of one
   search a range end. *Other choices:* `SEARCH` kept at 100 and the probe by length; both
   by length past 100,000 rows alone, flat below.
4. **`COUNT_TIMES`**: 4, with the prices of 3 (it counts `ta` from 100 rows, where a count
   costs some 9 to 17, and leaves `tb` at 1,000, its count of `s` 285 times 4 past 1,000,
   counting it from about 2,000; any number from 3.5 to 11 passes the check). *Other
   choices:* two lengths by what a search reads (assumption 5's other choice), which the
   prices of 3's first other choice would need; `COUNTED_ROWS` kept.
5. **`HOLD`**: 0.25 a row held, and section 7's first fix built (`TRY` kept at 0.3, measured
   0.17 to 0.29). *Other choices:* 0.3; the fix dropped.
6. **`EXPECTED_TIMES` 4 and `MANY_VALUES` 4,096 to build with**, gate 2 setting them.
7. **Steps 3 to 8 all built.**
8. **Found, not in the plan: a lookup's rows priced as rows at random** (by the probe's
   function, a row at random), in place of `BY_LENGTH`. *Other choice:* as section 4 has
   it, left in `docs/remaining_work.md`.
9. **Found, not in the plan: `Ids::Any` read by id in id order** (the ids sorted before they
   are read by id, as `Ids::Sorted` reads them; the rows of a statement with no `ORDER BY`
   then come in row id order where they came in the index's), which makes 1b's reads 4
   times cheaper at 1,000,000 rows. *Other choice:* left in `docs/remaining_work.md`.

**Gate 1, decided by you on 30 November 2026**, each put with its numbers and other choices,
four at a time:

1. **Step 1 kept**, the walk's start priced as one row by id.
2. **`BY_LENGTH`: 64 up to 300,000 rows, then 90 at 1,000,000 and 107 at 3,000,000**,
   interpolated on the logarithm of the length, flat past 3,000,000: no short table's
   number moves (58 and 66 were measured at 100,000 and 300,000). Your note for gate 2: at
   90, 1b's 10,000 ids of 1,000,000 (1 in 100) still fall on the side of reading by id
   (`900,000 < 1,000,000`); part six is to show whether 1b is still slow fresh at 1,000,000
   rows, and whether the fresh numbers at 1,000,000 and 3,000,000 are above this crossing.
3. **`SEARCH` and the probe each a function of the length**, from the measured table, a
   count 0.8 of a search and one search's probes a bounded end.
4. **`COUNT_TIMES` 4.**
5. **`HOLD` 0.25**, section 7's first fix built, `TRY` kept at 0.3.
6. and 7. **Steps 3 to 8 all built**, `EXPECTED_TIMES` 4 and `MANY_VALUES` 4,096 until gate
   2 sets them.
8. **A lookup's rows priced as rows at random** (the probe's function of the length) in
   place of `BY_LENGTH`, built with step 3: a departure from section 4.
9. **`Ids::Any` read by id in id order**, the ids sorted before they are read by id as
   `Ids::Sorted` reads them, built with step 3: a departure from section 3 and section 11's
   "the sequence ... may change" (a statement with no `ORDER BY` read by id now gives its
   rows in row id order).

**Step 3: a row by id priced by the table's length** (30 November 2026), at gate 1's
numbers, with its decisions 8 and 9. `plan.rs`: `Tuning` (`lengths`, a field a section as
each is built; `Tuning::ALL`, `Tuning::NONE`) and `Choices::tuning`, decided by
`Choices::tuned()` alone (`NONE` in the reference and under an order, reads or lengths a
test gives, unless it gives the tuning), settled by `for_subqueries`; `Numbers::tuning`,
set by the gather from the choices, so that every estimate reads it through the numbers
(`Guess::tuning`). `plan/choose.rs`: `ByLength` (a table of lengths and prices, the price
interpolated on the logarithm of the length, flat outside), `BY_LENGTH` (64 to 300,000
rows, 90 at 1,000,000, 107 at 3,000,000), `AT_RANDOM` (64 to 100,000 rows, 70 at 300,000,
600 at 1,000,000, 1,250 at 3,000,000, the rows at random measured, warm, no less than the
price of before on a short table), `by_id(tuning, length)`, `at_random(tuning, length)`,
`factor(rows)` (the executor's, `BY_LENGTH` rounded), `read_cost` taking the tuning, and
`lookup_cost` (a lookup's ranges for one outer row, its rows at random), which
`ranges_cost` and `reach_cost` take where told the read is a lookup's. `order::expected`
takes the factor of the length; `conditions::by_cost`'s ordered read prices its rows by
`by_id`; `estimate::Read::through_whole_index` takes the tuning. `exec.rs`: `Factor`
(`Measured`, `Fixed(u64)`, `From<u64>` a fixed one), `run` measured, `run_with` and
`run_held` a test's factor; `read_index`, `Loops::ids` and the ordered read's give-up read
`factor.at(length)`. Decision 9: `read_index` and `Loops::ids` sort the ids gathered
whichever read, so that `Ids::Any` reads by id in row id order (`Loops::ids` lost its
order, every join read being sorted already).

Choices the build made: **`AT_RANDOM` no less than 64 up to 100,000 rows** (the rows at
random measured 14 to 58 there, below the price of before), so that, as gate 1 decided of
`BY_LENGTH`, no short table's number moves; and **decision 8 under the section's switch**,
`Tuning::lengths`, with `BY_LENGTH`. `WALK_FACTOR` stays 64, the fixed factor a test gives
to read as before.

What it moved: no plan the suite pins, every table of the suite being short (both tables
64 there) and every test that gives lengths planning with the section off. Three tests of
decision 9, each a read by id under `Ids::Any` that came in the index's order:
`reads::the_choice_in_the_order_of_the_rows` (two rows at the two ends by id now `[0,
191]`), `oracle::an_index_plan_gives_what_the_scan_gives` (`Any` by id and at
`WALK_FACTOR` now row id order alone), and `from::an_ordered_block_of_one_table_reads_in_row_id_order`,
whose plan without the merges gave the index's row by id and now gives the reference's: the
mark of the from-merge plan's assumption 23 now matters only where a block's index is read
in its order. Tests: `lengths` (new: the two tables at and between the lengths measured and
flat outside, rising by no step; the executor's factor the estimate's rounded, `Factor`;
the executor's choice either side of the factor at 1,000,000 and 300,000 rows; a read's
estimate at 100,000, 1,000,000, 2,000,000 and 3,000,000 rows on and off, and off by
default under lengths given; a lookup's rows at random at 1,000,000 rows on and off, and
the lookup still taken over holding there) and `plan::order`'s `the_budget_by_the_length`.
The estimate's row by id is `BY_LENGTH` rounded, as the executor's factor is, so that the
plan never takes an ordered read the executor gives up on (100.7 against 101 at 2,000,000
rows). `depth` on 448 KiB, every shape but the known one: 10 runs of 10 pass.

**Step 4: a search priced by what it reads, a count's price, and what is counted** (30
November 2026), at gate 1's numbers, in four parts, the suite run after each.

- **`tables`**: `Table::search_reads(index, columns)` and `SearchReads` (`None`,
  `AmongOneValue`, `Every`), from the stored index's prefix and its first column's type;
  `index::compared_rows` (`cfg(test)`), a count of the rows the comparator reads.
  `docs/client/tables.md` has the call and a paragraph in its section 5.
- **The prices** (`plan/choose.rs`): `SEARCH_BY_LENGTH` (11 at 1,000 rows, 17, 24, 38, 75,
  130 at 300,000 and 1,000,000, 750 at 3,000,000), `PROBE` (28, 40, 50, 70, 115, 140, 800,
  1,700), `COUNT_SHARE` (0.8), `Searched` (what a search reads and the rows a value of the
  index's first column), `probes`, `search(tuning, searched, length)` (`SEARCH` where the
  section is off), `searched`, `count`, `rows_a_value` (cut out of `Guess`), and
  `Guess::searched` and `Guess::search` (the rows a value as analysed, else
  `ROWS_A_VALUE`). `read_cost` and `lookup_cost` take one search's price; every place that
  costs a read computes it from the index and the key's columns: `Reach::columns`,
  `OwnRead::columns`, `Looked::columns` (its points and one for a bound; since the review,
  a row set's run and a row bound's key as the walk cuts it), and
  `index::key_columns` of a candidate's ranges (the most of any bounded end's key).
  `Tuning::searches` is the section's switch.
- **The set's rule when the read opens**: `Template::search`, what a search of a set's or
  a row set's index reads (`None` where the section is off: the rule then at `SEARCH`), its
  `Debug` form written by hand without it; `index::price_sets`, called by
  `conditions::picked` for a made read and by `join::read` for a held made read and a
  lookup, where the section is on; `ranges_for` prices the rule by it at the length it
  reads (`set_search`).
- **Counting**: `numbers::COUNT_TIMES` (4) and `numbers::counting`, the one place that
  decides which candidates are counted and whether the table is picked by cost (section 5):
  where the section is on and the choices count by it, a candidate is counted where the
  counts plan's rules 3 and 4 let it and four times its count's price (`count_price`: its
  ranges, a point's two ends one search's probes) is within the length; the table is
  picked by cost where every candidate has a number of its own (counted, a unique whole
  key, statistics with an entry for its index that hold rows, or a candidate of too many
  ranges whose one range's count would have been within the length); with the section off,
  or `Counts::Always`, as the counts plan had it. `numbers::pick` returns whether the table
  is picked by cost, and `conditions::by_cost` weighs the ordered read by it in place of
  its own test; its early return to the rule now also passes a table where nothing is
  counted but statistics are read.

Choices the build made: **a search flat at 11 below 1,000 rows** (`SEARCH_BY_LENGTH`'s
least), so that every estimate of the suite's short tables fell by 89 a range; **a count's
price of a range with two different bounded ends, or one**, two searches' probes or one's,
not measured (gate 1's note); **a unique whole key a number of its own**, as section 5 has
it, so that a table whose candidates are all unique whole keys is picked by cost even when
empty; **section 7's second fix built here**, since section 5's rule is the same one
(step 6 has the first alone, and that test); and **`AT_RANDOM` a table of its own** beside
`PROBE` (step 3), though gate 1's question 8 called a lookup's row "the probe's function":
a probe measured one to two rows at random (115 at 100,000 rows against 58), and
`AT_RANDOM` floored at 64 keeps a short table's lookups as they were. Put to you with the
moved plans: keep `AT_RANDOM`, or price a lookup's rows by `PROBE`.

**Plans the suite pins that moved**, put to you: each test's pin is edited to the new plan so
that the suite runs, pending your decision (putting one back is a small edit). Plans 1 and
2 moved because two of gate 1's answers meet on a short table: a search fell from 100 to 11
rows walked (decision 3) while a row by id stayed at 64 (decision 2), so that a search,
about 1.5 rows by id before, is now about a sixth of one; the short run measured a row at
random at 14 to 53 rows walked below 100,000 rows, and no crossing there. Plan 2 is likely
to move again at step 5: section 6 reads a holding candidate past the budget sorted, and
`o_v` sorted would cost 11 + 1,000, below `x`'s 1,275.

1. `numbers::the_index_that_holds_the_order`: `SELECT * FROM o WHERE x = 5 AND v > 0 ORDER
   BY v LIMIT 12` on `o` (1,000 rows) read `o_xv` in its order (100 + 640) and now reads
   `o_x` sorted (11 + 640 = 651): `o_xv`'s key of two columns costs 11 and 4 probes of 28.
2. The same test: `x IN (25 values) AND v > 10 ORDER BY v LIMIT 20` read `o_v` in its
   order past the budget (2,100, the waste costed) and now reads `x`'s 25 ranges sorted
   (25 searches of 11 and the length, 1,275).
3. `picking::the_rule`: `u2`'s `a = 1 AND b = 2` (two unique indexes, `u2_a` and
   `u2_ab`) read `u2_ab` by the rule and now `u2_a` by cost, every candidate a unique whole
   key (11 against 11 and 4 probes); the test reads the rule by `Pick::Rule` and pins the
   chosen pick beside it. Put back by the review: the 4 probes were the bug of its item 1.
4. `statistics::an_analysed_short_table_is_picked_by_cost`: `p` not analysed (200 rows)
   read `p_c` by the rule and now `p_d` by its count (2 rows against 50).

Moved without a plan moving: every estimate of a short table (`SEARCH` 100 to 11, and
probes on `(c, d)` keys): `statistics` (16 lines, each checked against the prices, e.g.
`(c, d)` analysed 11 + 6 probes of 28 + 200 = 379), `estimates` (2), `numbers` (1),
`sub_joins::weighed_by_the_estimate` (four costs, every decision the same),
`sqltests/explain/estimates.sqltest` (9 `cost` numbers, blessed and diffed: nothing else
changed); what is counted on a table of 999 rows (`numbers::what_a_plan_of_one_table_reads`:
`narrow` and `short` now counted, two ranges and one); and the rule of the set when the read
opens, now a search of 11 on a short table (`sub_picking::the_rule_of_the_set_at_its_edge`
pinned the rule at `SEARCH`, 100: it plans with the section off now). The tests that read
what statistics give plan with nothing counted (`statistics::uncounted`), a count now
standing on their short tables; `numbers::which_ranges_are_counted` holds the counts plan's
rules with the section off.

Tests: `tables::tests::indexes::a_search_reads_rows_as_search_reads_says` (each row of
section 5's table against the comparator's reads); `searches` (new: the prices by hand;
counting either side of `COUNT_TIMES` and gate 1's check, `ta` counted from 100 rows and
`tb` left at 1,000, counted at 3,000; a candidate past `COUNTED_RANGES` beside a counted
one on 1,000 rows and on 10; a lookup through a TEXT index against holding, either side, on
and off; a made read planned reading no length of its table, its template priced and,
off, not); `sub_picking::the_rule_of_the_set_priced_by_its_search` (18 values read as
ranges at 200 rows, 19 scanned; both scanned off; the template's `Debug` form without the
price). `depth` on 448 KiB, every shape but the known one: 10 runs of 10 pass.

**Not done in step 4, and outstanding:** section 13's oracle item (every oracle under
`Tuning::ALL` and `Tuning::NONE`, and with `Factor::Measured`) is not built, so the reach of
steps 3 and 4 beyond the pinned plans is unmeasured: most tests that pin a join's order or
reads give lengths or an order, which turns the sections off. Section 13's tests of the
key's columns for a bound and for a row bound (written after the review), and gate 1's
check on 4e (counted at 3,000 rows where the rule is right), are not written. `docs/client/sql.md` still gives 1,000 rows
(`COUNTED_ROWS`), a search of 100 and a lookup's row of 64 in about a dozen places (step
11). **For step 9**: `tests/costs.rs`' `once` runs a plan with `WALK_FACTOR`, now
`Factor::Fixed(64)`, not the factor of the length a run takes past 300,000 rows: part six,
and gate 1's note on 1b, need it run with `Factor::Measured`.

**Step 4's moved plans and `AT_RANDOM`, decided by you on 30 November 2026**, each put with
its numbers and other choice: plans 1, 3 and 4 kept; plan 2 kept for now, to be looked at
again at step 5, whose holding candidate read sorted is likely to move it; `AT_RANDOM` kept,
a table of its own beside `PROBE`, for a lookup's row. You stopped the build there: steps 5
to 11 are not built.

**After the review of steps 1 to 4** (30 November 2026, a code review you passed on): each
finding checked against the code and fixed, the suite run after each.

1. **A search among one value's rows priced past the whole index** (`choose::probes`): the
   rows a value, the guess of 10 or statistics of a table that shrank, were not held to the
   table's length, so that on a table of fewer than 10 rows a search among one value's rows
   took more probes than one at every step. They are now no more than the length. This was
   the whole of plan 3's move: on the empty `u2` both searches cost 11, and the first of
   equal costs is the rule's, `u2_ab`, as before step 4, so plan 3 is back as it was and
   `picking::the_rule` pins the rule's pick as chosen too. On a `u2` of 100 rows
   (`searches::unique_keys_by_the_length`) `u2_a` is picked by cost, 11 against 11 and 4
   probes. No other pin moved, `estimates.sqltest` included.
2. **The key's columns of a row set, a row bound and a row `BETWEEN`** (`index::shape`,
   `Looked::columns`, `index::price_sets`): `Looked::columns` took a set's and a bound's key
   as one column past the points, so that a row set or a row bound on `(a, b)` was priced
   as a search of `a` alone, without its probes; and `price_sets` took a row set's key to
   its last column in the index, past a gap the read does not search (`(a, b)` on `(a, c,
   b)`). `shape` now gives the key's columns as the walk and `ranges_for` make them: a
   set's one column past the points, a row set's run of the index's columns from the
   points that are the row's (`run_of`), a row bound's key cut to its run as `row_place`
   cuts it, a row `BETWEEN`'s wider side; `price_sets` the same run from the points its
   templates give. No pin moved. Section 13's tests of the key's columns are written
   (`searches::the_key_columns_of_a_bound_a_row_and_a_set`, through `index::look_up`).
3. **A plan and its `EXPLAIN ESTIMATE` picking apart under `Counts::Never`**
   (`numbers::counting`): with nothing counted and no statistics, `conditions::by_cost`
   returns to the rule reading no length, but under `EXPLAIN ESTIMATE`, given numbers, it
   reached `counting`, which took a table whose candidates are all unique whole keys as
   picked by cost. Under `Counts::Never` a table not analysed is now picked by the rule
   there too (only a test gives `Counts::Never`; `searches::unique_keys_by_the_length`).
   `counting` also picks no table of no candidates by cost, which its callers never ask.
   Not taken: the review's point that `join::read`'s `needs_lengths` does not ask whether
   statistics are read, as `by_cost`'s return now does. That condition is the statistics
   plan's, which kept a join that needs no length reading nothing, before this plan; a
   test's statistics reach a join under an order and reads given only where it is
   estimated or gives lengths. Left so by your decision the same day.
4. **A count read for nothing** (`numbers::pick`): a table `counting` left to the rule
   still had the rule's candidate counted, and a plan of one table not estimated dropped
   the count (`tb1000`'s `p`, one count; up to eight for a list). A candidate is now
   counted only where the table is picked by cost or the caller keeps the count
   (`Among::keep`: a join, whose loops are costed by it, and an estimated block). Step 4's
   note above, the rule's candidate counted as "the one a choice needs", now holds under
   `EXPLAIN ESTIMATE` alone: `searches::which_candidates_are_counted_by_price` pins no count
   for `tb100` and `tb1000` planned, and one under `EXPLAIN ESTIMATE`, the same index.
5. **The factor worked out for each row** (`exec/order.rs`'s `in_order`): once a read now.

The small ones: `reads.rs`' comment on `Ids::Any` (its ids sorted, decision 9);
`order::the_budget_by_the_length` through `choose::by_id`, with 2,000,000 rows, between the
measured lengths, where the rounding shows (101, not 100.7); and section 7's second fix
tested (`searches::an_analysed_table_by_cost_where_every_candidate_has_a_number`: an
analysed table picked by cost, one analysed while empty and one whose index was built after
`ANALYZE` picked by the rule, each where by cost would pick the other). **For step 9**,
beside `once`: `costs.rs`' `once_five` and `lookups_five` also run at `WALK_FACTOR`
(`Factor::Fixed(64)`); part five's results were measured so and stand, and part six's runs
past 300,000 rows need `Factor::Measured`. The suite (1,375 lib tests), clippy and fmt pass;
`depth` on 448 KiB, every shape but the known one: 10 runs of 10 pass. Nothing is committed.

**Step 5: the ordered read** (30 November 2026), as section 6 has it, at gate 1's
`EXPECTED_TIMES` of 4. `plan.rs`: `Tuning::ordered`, the section's switch; `Then` (the
budget, the fallback's index, ranges and filter) in `Access::Index`'s new `then`, boxed,
`Access::index` (one with none), and `Access`'s `Debug` form by hand, a `then` written only
where there is one. `plan/index.rs`: `Order` on `Picked` (`Held`, as before the plan;
`Sorted`; `Then`). `plan/conditions.rs`: `by_cost` gives the take and the fallback
(`Weighed`: `Held`, `Sorted`, `InOrder { budget, fallback }`): each candidate read sorted
first (`sorted_reads`), the cheapest of them the margin's bar; a holding candidate in its
order within the budget taken only where its cost at `EXPECTED_TIMES` times its expected
rows, no more than its ranges hold (`reading`: its searches, those rows by id and its
filter's runs for them), is no more than the bar, else read sorted; one past the budget read
sorted, its waste gone; a whole read the same, never past the budget; `picked` makes the
fallback's ranges and filter by `pick_at` of the fallback candidate over a clone of the
conjuncts, made only where there is a fallback. `plan/order.rs`: `EXPECTED_TIMES`, and
`access` reads the pick's order (`Order::Sorted` stays `Ids::Sorted`) and keeps a `Then`
only with `InIndexOrder` or `InReverseOrder`. `exec/order.rs`: under `Factor::Measured` the
read gives up past the lesser of `n / factor(n)` and the `Then`'s budget, under a fixed
factor past `n / f` alone, and either way reads the `Then`'s ranges sorted with its filter
where there is one, today's fallback where not; `budget`, a thread's switch of the tests
(`one_row`, `set`), gives up after one row whatever the factor. `block::access_parts` walks
the `Then`'s filter (so `is_finished`, `node_parts` and `estimate::subquery_costs` reach
it), and `conditions::kept_out` checks it. `explain.rs`: `fallback`, after the read's
filter.

Choices the build made, put to you with the moved plans:

- **The fallback on a tie of costs is the ordered candidate's own ranges**, not the first of
  equal costs: no second walk, and today's fallback where nothing is cheaper.
- **`EXPLAIN`'s text**: `gives up after: <n> rows, then:` and under it the fallback's
  `index` line, `ids: sorted` and its `filter:`, written after the read's own filter, where
  section 6 had one line (`gives up after: 400 rows, then: index c_z: z = 1`): each `index`
  line starts as any read's, which `support::check_text` reads the indexes by.
- **One candidate that holds the keys and no index read whole is weighed** where the section
  is on, in its order against itself sorted, so that a plan and its `EXPLAIN ESTIMATE`
  agree: such a plan reads its length and its count where the counts plan's second review
  had it read nothing.
- **`BUDGET` is the executor's** (`exec::order::budget`), whatever the factor, not a budget
  the plan carries: `order_oracle` runs at fixed factors, under which a plan's budget is not
  read.
- **The budget at least one row.**
- **`Node` 280 bytes** (`Access` 56 to 64, the boxed `Then`); `depth` passes.

**Plans the suite pins that moved**, each pin edited so that the suite runs, pending your
decision:

1. `numbers::the_index_that_holds_the_order`: `x IN (51, .., 58) ORDER BY v LIMIT 1` on `o`
   read `o_v` in its order (expected 12.5 rows by id, 11 + 800) and now `o_x` sorted (88 +
   1,000): at four times its rows, 50, the read in order costs 3,211, past the sort.
2. The same test, step 4's plan 2, as step 4 expected: `x IN (25 values) AND v > 10 ORDER BY
   v LIMIT 20` read `x`'s 25 ranges sorted (1,275) and now `o_v` sorted from the start (11 +
   1,000), its waste gone.
3. The same test's two texts pinned whole (`x > 40 ... LIMIT 2` through `o_v`, `x = 5 ...
   LIMIT 2` through `o_xv`) gain their fallbacks (`o_x: x > 40` after 14 rows; `o_xv: x = 5`
   itself after 8).
4. `numbers::what_a_plan_of_one_table_reads`: `SELECT * FROM p WHERE x = 5 ORDER BY v LIMIT
   2` (one candidate, `p_xv`, that holds the keys) reads its length and a count, where it
   read nothing (the third choice above); with the section off, nothing.
5. `held::several_ranges_nulls_and_backwards`: on `r` (200 rows), the reads in `r_ab`'s
   order past the budget (5 by id at 64 against 200 rows) are now sorted from the start;
   `held.rs` plans with the section off, since it holds the order-and-limit plan's index
   path, and the section's reads are held by `ordered` and `numbers`.

No script of `sqltests/` moved.

Tests: `ordered` (new): the far end, `z = 1` on the last 600 of 1,000 rows, `c_w` in its
order giving up after 14 rows onto `c_z` sorted, its text whole, 14 by id and 600 walked
against the section off's 15 and the scan's 1,000, factors 0 and `u64::MAX`, the one-row
budget; the margin either side (`LIMIT 2` taken, `LIMIT 3` turned away), the only
candidate `p_zw` in its order within it (falling back onto itself) and sorted past it, rows
at three factors each way; a filter that runs a correlated subquery, taken in order by the
margin, its budget the lesser (40 against `n / 64`, so 15 rows by id), the fallback's filter
holding the subquery, finished, costed, written and read; the rule's ordered read and a
forced one as before; an `UPDATE` and a `DELETE` with keys and a `LIMIT` through a
fallback. `order_oracle` plans every statement with keys and a window by cost with every
section on and runs it at `WALK_FACTOR`, at the length's factor and at 0 under the one-row
budget, and the default plans at the length's factor too (800 statements: 18 plans with a
fallback, each read). Not written of section 13's list: the margin over a TEXT index's
searches (on one table every read weighed pays the same searches in the shapes tried) and
`depth`'s phase (step 10). The suite (1,380 lib tests) and clippy pass; `depth` on 448 KiB,
every shape but the known one: 10 runs of 10 pass.

**Step 6: the held row's cost** (30 November 2026), at gate 1's `HOLD` of 0.25 (the second
fix, an analysed table's pick, was built with step 4). `Tuning::holds`, `choose::HOLD`, and
in `Problem::step`: a held table pays `HOLD` for each row it holds, once, and a table read
again past `HOLD_BYTES` pays `TRY` for each of its rows tried against each outer row, as a
held one does (assumption 8).

**Plans the suite pins that moved**, each a tie or a near tie on tables of 2 to 20 rows
broken toward holding the shorter table, each pin edited (the scripts blessed and read line
by line), pending your decision:

1. `sqltests/explain/estimates.sqltest`, `a-join`: `users` (4 rows by `users_age`) first
   holding `orders`' 6 rows, 29, is now `orders` first holding `users`' 4, 30 against 30.5.
2. `sqltests/explain/joins.sqltest`, `the-plan-after-a-table-grows` (its first plan): `p` by
   `p_pkey` first holding `q`'s 16 rows, now `q` scanned and `p`'s one row held.
3. The same file, `held`: `p` scanned holding `q`'s rows of `q.n > 'a'`, now `q` scanned and
   filtered holding `p`'s 2.
4. The same file, `the-proofs`, its two plans of the same shape, the same way.
5. `numbers::a_join_picks_its_tables_read_by_cost`, under the default choices: `a` (by
   `a_x`) first holding `b`'s 12 rows, 61 against 61, now `b` first holding `a`'s 5, 63
   against 64; `a` read by the rule either way.
6. `block::several_sources_bound`'s join that groups: `b` first holding `a` where `a` came
   first; its test pins the planner's text at `5dcec8c`, so its stage 1 plans with
   `Tuning::NONE` now.

Tests: `join_order::a_held_rows_cost` (7a, analysed: `orders` first holding `rates`' 5 rows,
the written order with the section off; 7b at 1,000,000 rows: `orders` looked up, read again
with the section off).

**Step 7, (a) scored first** (30 November 2026), as section 8 asks before anything is built
on it: the rule of (a) at gate 1's prices (a search of an INTEGER key by `SEARCH_BY_LENGTH`,
a row by id by `BY_LENGTH`, `TRY` 0.3), `V` by the tables' making as if analysed (`uid`, a
user's; `f`, 10), `S` an aggregate's `V` and an `IN`'s or a `NOT IN`'s `L` (`o.v` has no
index), `n` the outer rows, under `LIMIT 10` the window (a select item) or the window over
the conjunct's share (taken at 1, 0.5 and 0.1: no decision moved), and each run on one
outer row turned away by check (2); against the subquery joins plan's step 5 results
(`~/db_work/results/sql_costs_four_run1a.txt`, `run1b`, `run2` and `run3`). It takes 14
statements today's rule runs whose set was measured: `count` of many values at 1,000 x 10
and 1,000 x 100, and `count`, `IN` and `NOT IN` of few values at each size and under `LIMIT
10`; and at 100,000 x 10 `IN` and `NOT IN` of few values, whose sets the 64 MiB bound
undoes (none made), so that their plans do not move. Each was faster made a set, 2.1 to 17 times (set over runs 0.06 to
0.47): none slower, the gate's bar met. It keeps the runs of the rest, among them `IN` of
many values, where the set won 2.1 to 11 times (0.47, 0.09) and lost 1.85 times (`NOT IN`
at 1,000 x 10), as section 8's table has it. So (a) is built as written.

**Step 7: more subqueries made joins** (30 November 2026), as section 8 has it, (a) after its
scoring above. `Tuning::subjoins`, the section's switch. `plan/sub.rs`: `rule_takes` says
`Says::Yes`, `No`, `Indexed` (an aggregate, an `IN` or a `NOT IN` turned away by check (1)
alone) or `NoKey` (an `EXISTS` or a `NOT EXISTS` turned away by check (3)'s key alone);
`decided` weighs the last two by statistics where the section is on, the block's numbers
gathered then and only then (`numbers::gather` of its sources, kept for its later marks, a
set kept given its rows): `runs_for` (`n`: in a conjunct the block's rows over the share of
it and of those after it, under a window with no sort key, grouping or `SELECT DISTINCT`
the window's end over that share; in an item the block's rows past its grouping and
window, under a `SELECT DISTINCT` every row), `indexed_takes` ((a): one table, its made
read's index, `k` its first columns the correlating keys cover, the table's statistics read
where the choices read them, `V`, `R`, `L`, the set's bound by its form, each number of
values grown by `L / R` where the table grew, `S` no more than `L`, against a search of
`k` columns and `R / V` rows by id), `many_values` ((b): the outer columns one table's, each
in its equality's collation, an index of it whose first columns they are, its values as
analysed, no more than `n`, at least `MANY_VALUES`). `Made` keeps the correlating keys and
an `IN`'s item (`keys`, `item_key`). `MANY_VALUES` 4,096 (`KEPT_RUNS` times 4).

Choices the build made: **`n` in a conjunct the rows over the share of it and of every
conjunct after it in the list**, its place in a join's loops not worked out; **a
subquery's table's statistics read only where the choices read every table's**
(`Analysed::Read`): a test's `Given` is the statement's sources', so (a)'s tests run
`ANALYZE`; **(b)'s values no more than `n` read as their lesser** (`min(values, n) >=
MANY_VALUES`).

What it moved: nothing the suite pins (1,386 lib tests pass), its tables not analysed where
an index answers a correlation or a key is missing. Tests: `widened` (new): (a)'s
aggregate on `o` (100 values, taken) and `q` (every value, the runs), not analysed and with
the section off the runs, `LIMIT 1` (one row, the runs) and `LIMIT 2` (the set), a
subquery of two tables not taken; an `IN` and a `NOT IN` bounded by their item's index (`oa`,
taken) and by the table (`ob`, the runs), a window that cuts `n` (`LIMIT 1`, the runs), its
offset among it (`LIMIT 1 OFFSET 50`, the set), a `SELECT DISTINCT`'s window cutting
nothing (the set); a table grown fivefold since its analysis (the set before, the runs
after); (b) at `MANY_VALUES`, one below, not analysed, a grown table's values as analysed,
the section off, and an `EXISTS` under a `LIMIT` with no sort key; what a plan reads, more
for (a) and (b), none more for an `EXISTS` an index answers or with the section off; the
rows of each set made against the reference at three factors. `subjoin_oracle` plans a
third of its statements, drawn by a generator of its own, in a transaction where `ANALYZE`
ran, against the reference (300 statements: 51 made joins there and not without
statistics, every one the reference's rows). Not written of section 13's list: `n` at a
join's conjunct, and (b) on tables a real `ANALYZE` gave 4,096 values (given statistics
stand in).

The suite (1,386 lib tests) and clippy pass; `depth` on 448 KiB, every shape but the known one: 10
runs of 10 pass.

**Step 8: the merge into a block run for each row** (30 November 2026), as section 9 has
it. `Tuning::runs`, the section's switch. `plan/from.rs`: `step` merges a subquery in
`FROM` into a block that runs for each row where `mergeable` (section 5's rules, unchanged)
and `answered_in_runs` let it: none of the subquery's conjuncts can fail; the block's
conjuncts, the subquery's and the block's items within `MERGE_NODES`; and, for one of the
subquery's tables, `index::made_looked` (now `pub(in crate::sql)`) over its conjuncts of the
scope (the subquery's own on it alone, and the block's that read the subquery alone with
its items put in, `Bound::placed` and folded) takes an index whose walk takes an equality
to a captured value (`Form::Value` of `=` and `Operand::Captured`), which `template` makes
only where the index is in the equality's collation. `Block::merged_runs` (and
`merged_run`), a flag a source, set for the tables such a merge brings, kept in step by a
later merge (spliced) and by `proofs::drop_source`; `Rule::FromMergedRun` notes the merge
(in place of `FromMerged`). `plan/sub.rs`: `answers_past_merged`, rule (1) passing over the
reads of the marked tables (`answers_where`, by each read's start in the row), worked out
by `block::read_marked` from the plan it read and the copy its block handed back, and
handed to `decided` in `Marked`'s copies (`(id, copy, answers)`); `rule_takes` reads it.
`answers_correlation` is the tests' alone now.

Choices the build made: **`MERGE_NODES` over the block's conjuncts and items and the
subquery's conjuncts together**, before the merge; **the block's conjuncts that read the
subquery alone** (in its scope, none inside an outer join's group) are the ones put in, a
conjunct reading another source too taking no part in the pick; **rule (1) worked out from
the copy the block hands back**, whose sources the plan's steps match by their starts.

What it moved: one test of the suite, `from::nested_and_inside_a_subquery`, whose scalar
`(SELECT count(*) FROM (SELECT * FROM orders WHERE total > 5) t WHERE t.user_id = u.id)` now
merges the subquery into each run, through `orders_user` (5 runs, where 5 runs and the
subquery made once were 6); with the section off as before. That is the from-merge plan's
assumption 5 reversed, as assumption 12 has it.

Tests: `runs` (new): the plain case, a key's `EXISTS`, merged and still made a set, which
now reads `orders` itself; the three shapes the rule turns away (one outer row, a `LIMIT`
with no sort key, outer columns no key, and a `NOT EXISTS` of them) merged and read through
`orders_user`; not merged: a conjunct that can fail, one past `MERGE_NODES` (an `IN` of
1,100 values), an equality in `nocase` beside a `binary` index, and a made read whose pick
takes `p_k` for `k = 1`; merged: the equality in `binary`, and `p2`, its index on `name`
first; two subqueries merged into one run in two rounds, the set still made; each statement's
rows against the reference at three factors, with the section on and off.
`subjoin_oracle` writes a third of its statements again, drawn by a generator of its own,
each inner table a subquery in `FROM`, under the default and with the section off, against
the reference of the same text (300 statements: 78 merged into a run). `from_oracle` counts
the new rule among those that fire, and `sub_oracle` counts it (none of its shapes meets
it). Not written of section 13's list: the marks kept through a dropped source (no shape
found that drops a source after the merge).
The suite (1,394 lib tests) and clippy pass; `depth` on 448 KiB, every shape but the known one: 10
runs of 10 pass.

**Step 9: the measurement, part six** (30 November 2026). `tests/costs.rs`'
`sql_costs_part_six`, ignored, run by hand on the laptop server in a release build
(`~/db_work/db-heuristics`, the tree copied before each run): `SQL_COSTS_DIR=<dir> cargo test
--release -p db --lib sql_costs_part_six -- --ignored --nocapture`, `SQL_COSTS_ROWS` (parts two
and three, the ordered reads, the outer table; default `100000,1000000`), `SQL_COSTS_USERS`
(part four and the merges; default `1000,100000`), `SQL_COSTS_ONLY` (`two`, `three`,
`four`, `ordered`, `outer`, `runs`), `SQL_COSTS_CUTOFF` (a way past it run once, 20 s),
`SQL_COSTS_BUDGET` (a way whose estimate passes it not run, 3e9 rows walked; part four's
and the outer table's). Each statement run as chosen, as before the plan (every section off,
at `WALK_FACTOR`), with a section taken out where it is the one the statement turns on, and
each other order, read or form forced, at the factor of the length; three rounds, the least
and greatest in rows walked of the table measured, each way with the cost its plan was
estimated at. Run by `~/db_work/heuristics-six.sh` and, after the review below,
`heuristics-six-c.sh`; results in `~/db_work/results/sql_costs_six_<group>_<size>.txt` (the
first run's `ordered`, `two` and `three` at 1,000,000 rows kept as `*_first.txt`).

A review of the first results (given by you in this session, from an advisor) found three
gaps, each fixed before the second run: the outer table's runs were past the budget at
5,000 and 50,000 values, so `t` is 2,000 rows and a column of 2,000 values is added (more
than the 1,024 answers kept, fewer than `MANY_VALUES`); every ordered read and every lookup
measured read its rows in id order (`m.w` and `c.w` the id), so `m` gains a shuffled column,
`r`, with its own far end; and the cause of two joins slower than before was a hand
calculation, so each way's estimate is printed and a join's ways include section 4 off.

**Where the plan's choice was not the fastest, or slower than before** (chosen / before /
the fastest way, over the fastest's least):

| Statement | Rows | Chosen | Before | The planner's numbers, and why |
| --- | --- | --- | --- | --- |
| 2b (`z = 1` at the far end, `ORDER BY w LIMIT 10`) | 100,000 | 2.24 | 11.97 | the read in order gives up after 400 rows by id and falls back onto `z`: the fastest reads `z` sorted at once (15,900); at `EXPECTED_TIMES` 2 it is 1.65, at 8 3.49 |
| The same | 1,000,000 | 1.13 | 16.25 | at 2: 1.0 to 1.07; at 8: 1.28 |
| The same in a shuffled order (`r`) | 1,000,000 | 1.18 | 9.48 | at 2: 1.13; at 8: 1.56 |
| Near the break-even, spread, `LIMIT n / 800`, in id order | 100,000 / 1,000,000 | 2.25 / 2.14 | 1.00 / 1.00 | the margin turns away a read in order expected at 80,100 against `spread`'s sorted 100,075 (at 4, 2 or 8 alike): its 1,250 rows by id came in id order, some 40 to 50 rows walked each, not 64 or 90 |
| The same in a shuffled order | 100,000 / 1,000,000 | 2.07 / **1.00** | 1.01 / **7.96** | at 1,000,000 rows the rows at random past the block cache cost 6,000 rows walked each: the margin's choice is the fastest by 8 times; at 100,000 rows, in the cache, it costs 2 |
| 3b, a wide join, `c` and `e` | 1,000,000 | **3.83** | 1.03 | section 4 off: 1.01. `e` first, `c` looked up, estimated 306,593,945 (each lookup of `c` 10 rows guessed, each a row at random at 600, gate 1's decision 8) against `c` first's 70,499,991; measured 6.6M against 25.3M: `e.k`'s values come in order, so `c`'s rows are read in id order, about 130 rows walked a lookup |
| 7d, a range of users and their orders | 1,000,000 | **1.49** | 1.00 | section 4 off: 1.04; the same cause, `orders` looked up from `users`' range |
| 7e, `kinds` and `orders` by a skewed column | 1,000,000 | 1.11 | 1.00 | section 4 off: 1.03; `orders` held where it was looked up, the same cause |
| 8 (b), `EXISTS` and `NOT EXISTS` on `c2000` (2,000 values) | 100,000 | **8.09** / 8.05 | the same plan | the rule's runs, the values past the 1,024 answers kept and below `MANY_VALUES` (4,096): the set is 8 times faster |
| `IN`, many values, `oi`, `LIMIT 10`, `o.v` analysed through `oi_v` | 1,000 x 100 | **1.63** | 1.00 | (a) takes the set, `S` 3,000 (1,000 values times 3), `n` the window over the conjunct's share; the runs stop at 10 rows |
| `NOT IN`, the same | 1,000 x 100 | **3.27** | 1.00 | the same |
| `EXISTS` and `IN`, many values, `oi` | 1,000 x 10 and x 100 | 1.21 to 2.28 | the same plan | the rule keeps the runs (an `EXISTS` (a) does not take; an `IN` whose set, 3,000 rows, costs more by (a) than a run), where the set won 1.2 to 2.3 times, as section 8's scoring found |
| The short tables of part two (`4`, `4c` to `4e`, `ta` and `tb` of 100 to 3,000 rows) | | 1.04 to 2.35 | 1.0 to 5.66 | statements of 150 to 1,500 rows walked, where the fastest way is mostly a forced read that counts nothing: the count's own cost, mostly as before; better than before for `s999` (1.50 against 5.66), `ta300` (1.42 against 2.56) and `tb1000`'s rule right (1.04 against 2.33) |
| 7g, a rare value | 1,000,000 | 1.23 to 1.33 | 1.05 to 1.17 | a statement of some 400 rows walked |

**Where the plan's choice was the fastest, or near it, and faster than before**: 2b and its
middle at 1,000,000 rows (1.13 to 1.18 against 15.5 to 17.1); 7a at 100,000 rows (1.00
against 1.22, section 7's held row); 7b at 1,000,000 rows (1.00 against 1.61, section 7's
read again); 7c at 1,000,000 rows (1.00 against 1.12); 8 (b) on `c5000` and `c50000` (1.00,
the runs 13 to 16 times slower) and on `c500` (the runs kept, 1.00, the set 10 times
slower); part four at 1,000 users, (a): `count` of many values through `oi` (1.00 against
2.22 at x 10 and 17.0 at x 100), `NOT IN` of many values (1.00 against 5.36), `count` and
`IN` of few values under `LIMIT 10` (1.00 against 6.83 and 4.56); section 9 at 1,000 users:
one outer row 1.00 against 7.32, a `LIMIT` with no sort key 1.00 against 2.05, outer columns
no key 1.00 against 1.12, the plain case still a set (1.02 against 1.00, now over `orders`
itself), `orders_s` (its index on `status` first) not merged, as before; at 100,000 users
one outer row 1.00 against 254, a `LIMIT` 1.00 against 81, the plain case 1.00 against 1.01
(each about 9.7e8 rows walked: the set held and tried for each user, the index made for a
held set left for later); the rest of parts two and three within 1.1 of before.

Not run: section 9's outer columns no key and `orders_s` at 100,000 users (the runs a scan
of 60,000 held rows for each of 100,000 users, hours a way), stopped by hand; part four at
100,000 users run on `oi` alone (`SQL_COSTS_FORMS=, oi`, the statements (a) changes; `o`'s
four first in `sql_costs_six_four_100000_o.txt`) and at x 10 alone, stopped before x 100.
At 100,000 x 10, (a): `IN`, `NOT IN` and `count` of few values 1.00 to 1.04 against 4.83 to
6.47 before, and under `LIMIT 10` 1.00 to 1.02 against 5.14 to 8.12; `EXISTS` and `IN` of
many values kept as runs, as before (1.67 to 1.93; the set wins, as the scoring found);
statements of one outer row 1.0 to 1.6 on some 500 to 1,500 rows walked.

**Gate 2, put to you on 30 November 2026**, each with its numbers above:

1. **`EXPECTED_TIMES` 2**, where it is 4: the far end better at every size and order (1.65
   against 2.24 at 100,000 rows, 1.00 to 1.13 against 1.13 to 1.18 at 1,000,000), spread
   the same, the break-even turned away at 2 as at 4. *Other choices:* kept at 4; section 6
   taken out.
2. **A lookup's rows priced by `BY_LENGTH`**, gate 1's decision 8 reversed (as section 4 had
   it): 3b 3.83, 7d 1.49 and 7e 1.11 at 1,000,000 rows are as before with section 4 off,
   whose lookups' rows come in the index's order; nothing measured where a lookup's rows lie
   at random past the cache. *Other choices:* kept at random (`AT_RANDOM`), left in
   `docs/remaining_work.md`; section 4 taken out.
3. **`MANY_VALUES` 1,024**, `KEPT_RUNS` (assumption 11's other choice): at 2,000 values the
   rule kept the runs and the set was 8 times faster. *Other choice:* kept at 4,096.
4. **(a)'s set priced at its making too**: under `LIMIT 10` the `IN` and `NOT IN` it took
   at 1,000 x 100 with the item analysed ran 1.63 and 3.27 times before's (the set's read
   and its `DISTINCT` some twice the rows it reads, where (a) prices them once). *Other
   choices:* kept as built; `IN` and `NOT IN` left out of (a) under a window.
5. **Sections 3, 5, 7 and 9 kept as built**, and every plan the suite pins that steps 5, 6
   and 8 moved, and the departures of steps 5, 8 and 10 (the fallback's lines in `EXPLAIN`,
   the one-row budget the executor's, a tie of the fallback its own, `depth`'s `ct` and its
   14 levels).

**Gate 2, decided by you on 30 November 2026**, the first four put with their numbers and
other choices (the fifth stated with them, no other choice asked for):

1. **`EXPECTED_TIMES` kept at 4.**
2. **A lookup's rows priced by `BY_LENGTH`**, gate 1's decision 8 reversed: `AT_RANDOM`,
   `at_random` and `lookup_cost` are gone, and `ranges_cost` and `reach_cost` price a
   lookup's rows as any read's by id (`choose::by_id`), their `lookup` parameter dropped.
   `lengths::the_estimate_prices_by_the_length` pins it (20 lookups of 10 rows at 90 at
   1,000,000 rows: 20,600, where it was 122,600). No other pin moved.
3. **`MANY_VALUES` `KEPT_RUNS`** (1,024): `widened::exists_whose_outer_columns_have_many_values`
   at 1,024 and 1,023.
4. **(a)'s set priced at its making**: `sub::SET_MAKING` (2), the set's one read counted
   twice, `S * TRY + 2 L / n`; `widened::an_aggregate_where_an_index_answers` now takes the
   set under `LIMIT 4` and not `LIMIT 3` (where it was `LIMIT 2` and `LIMIT 1`).
5. As stated.

After them: the suite (1,391 lib tests and the parser's), clippy and fmt pass; `depth` on
448 KiB, every shape but the known one: 10 runs of 10. Part six was not run again with
them: the three joins of decision 2 were measured with section 4 off (each within 1.04 of
the fastest), whose lookups price their rows at 64, where `BY_LENGTH` gives 90 at 1,000,000
rows; the two `LIMIT 10` statements of decision 4 and the 2,000 values of decision 3 are
taken the other way by the formulas as decided, worked out from the printed estimates. The
laptop server's leftover processes and the temporary clusters of the runs stopped by hand
were removed.

**Step 10: the stack and the deliberate breaks** (30 November 2026). **The stack**:
`depth` gains `tuned_all`, after `forced_all`, on a table of its own, `ct` (2,048 rows,
`i = 0` in all but the last eighth, an index on `i`, on `(i, j)` and on the TEXT `t`, no
prefix, so that a search is priced by its probes), where section 12 had `c`: `c`'s three rows
take no ordered read (a window past its budget) and growing `c` would multiply the run of
`counted_all`'s correlated nest. Its shapes: subqueries nested 15 deep, each of three
candidates, `t` among them; an ordered read nested **14** deep, each level read in `(i,
j)`'s order with its fallback (asserted), run under the one-row budget, so that every level
gives up and reads its fallback; and `EXISTS` nested 15 deep, each through a subquery in
`FROM` merged into its runs (asserted); each planned as chosen, written, run and planned
under `EXPLAIN ESTIMATE`. The ordered read nested 15 deep overflows the run on 448 KiB
(with section 6 on, 1 run of 3); planned with section 6 off in this build it overflows too,
3 runs of 3, so the depth is the read that gives up and sorts, not the fallback (not
measured at `e6e93d6`): 14, the depth that passes, is the shape. Every shape but the known
one passes 10 runs of 10 on 448 KiB.

**The breaks**, each applied alone, its tests run, the file restored and touched
(`src/` compared with a copy taken before, identical after); all 25 caught, two of them
only by a test written after the first run:

| Break | Caught by |
| --- | --- |
| The span from the table's length (`exec.rs`) | `reads::the_choice_in_the_order_of_the_rows`, `a_walk_bounded_by_its_ids` |
| The span one short | `reads::the_span_of_the_ids`, `a_walk_bounded_by_its_ids` |
| The span in `exec.rs` but not in `Loops::ids` | `join_picking::a_lookups_ids_side_by_side_walked` |
| The walk's start not priced | `reads::the_span_of_the_ids`, `a_walk_bounded_by_its_ids` |
| The executor's factor not the estimate's at a length (a tenth more) | `lengths` (two), `plan::order::tests::the_budget_by_the_length` |
| The probes of a prefixed INTEGER key of one column counted | `searches` (three), `sub_picking`, `tables::tests::indexes` |
| A count priced as two searches | `searches::a_search_and_a_count_by_hand`, `which_candidates_are_counted_by_price` |
| A count weighed against a guess its price kept from being counted | `searches` (two) |
| The margin left out | `ordered::the_margin` |
| The fallback the same ranges | `ordered` (three) |
| `order::access` reading a sorted pick in its order | `ordered::the_margin` |
| The margin of rows by id alone | `ordered::the_fallbacks_filter_and_the_margins_searches` (written after) |
| The budget without `EXPECTED_TIMES` | `ordered` (four) |
| The fallback's filter the ordered read's | `ordered::the_fallbacks_filter_and_the_margins_searches` (written after) |
| `HOLD` paid for each outer row | `join_order::a_held_rows_cost` |
| A table with one candidate's entry missing picked by cost | `searches::an_analysed_table_by_cost_where_every_candidate_has_a_number` |
| (a) not analysed (a tenth of the length for its values) | `widened::an_aggregate_where_an_index_answers` |
| An `IN`'s set bounded by `V` | `widened::an_in_bounded_by_its_items_values` |
| `n` cut under a grouping | `widened::an_in_bounded_by_its_items_values` |
| A run's rows a value from the live length | `widened::a_grown_table` |
| (b) on `Guess::values` | `widened::exists_whose_outer_columns_have_many_values` |
| Stage 6's rule (1) reading a marked table's read | `runs::the_plain_case_still_a_set`, `two_merged_into_one_run` |
| A merge into a run where no index answers | `runs::what_is_not_merged_into_a_run` |
| ... where its index is in another collation | `runs::what_is_not_merged_into_a_run` |
| ... where the made read's pick takes an index of constants | `runs::what_is_not_merged_into_a_run` |

The first run caught neither of those two: on the suite's tables of 1,000 rows (a row by id
64, a walk of the table 1,000) every shape where the margin's searches tip it, or where the
ordered read answers a conjunct its fallback does not, was past the budget. The test
written after gives `s` 100,000 rows and exact statistics (`Analysed::Given`), so that the
budget is 1,562 rows: `s_zw` in its order under `z = 1` falls back onto `s_x`, whose filter
`z = 1` the ordered read's (`x = 0`) would leave out, giving the row of least `w` of `x = 0`
whatever its `z`; and the same through `s_tw`, a TEXT key, is turned away by its searches,
where rows by id alone would take it.

In the build of this step `.claude/rules/sql.md`, `.claude/rules/tables.md`, `CLAUDE.md`,
`docs/client/sql.md`, `docs/client/tables.md` and `docs/remaining_work.md` were written at
the build's numbers (step 11's documentation), `EXPECTED_TIMES` 4 and `MANY_VALUES` 4,096
until gate 2, whose decisions (above) were written into them then: `MANY_VALUES` 1,024 and
(a)'s `2 L / n`. The suite (1,390 lib tests and the parser's), clippy and fmt pass, the files
CRLF.

**After the review of steps 5 to 11** (30 November 2026, a code review you passed on): each
finding judged against the code, the real ones fixed, each fix held by a test that fails
with the fix taken out (eight deliberate breaks, each caught).

- **(a)'s set bounded past the index's columns, and in another collation** (`indexed_takes`):
  `k` counted every correlating column of the index's first ones, and `S` took `V` of them,
  where the set is grouped, or made distinct, by every key: correlated by `uid` and `v` on an
  index of `uid` alone, `S` was `uid`'s values and the set taken too small. And no key's
  collation was read: an equality in a collation other than its column's, which a walk does
  not take, counted among the `k`, and an `IN`'s item compared in `binary` took the values
  of an index in `nocase`. Now `Made::keys` and `item_key` keep each equality's collation;
  the `k` columns are those a key answers in the column's collation, and `S` is `V` times
  the values of each other key and of the item, each by an index that starts with it in its
  column's collation, else `L` (a widening of the review's fix, which took `L` for any key
  past the `k`: on `oa`, `v` bounded by `oa_v`, the set is still taken).
  `widened::a_key_past_the_index_or_in_another_collation`.
- **(b)'s outer column named twice** (`many_values`): two equalities on one outer column
  pushed it twice, so the index's first two columns were read for one, and an index of it
  alone was never read. Each column once. `widened::exists_of_one_outer_column_twice`.
- **The rows a run is made for** (`runs_for`): a select item under a `SELECT DISTINCT` was
  made for every row the block read, where with a grouping it is made for each group past
  its `HAVING`, before the rows are made distinct; and a conjunct's rows were the block's
  rows over the shares of it and the conjuncts after it, where the block's rows come of
  statistics, a count or a unique key a read answers by, not of those shares (an analysed
  `uid = 1` of 7.5 rows taken as 75). Now the item's rows are the tail's stages past the
  grouping with no `DISTINCT` or window under a `DISTINCT`, and a conjunct's no more than
  the most rows a step of the loops gives, its outer rows times what its read gathers.
  `widened::the_rows_a_run_is_made_for` (the `DISTINCT` of its item alone, which no key
  proves away). A `LIMIT 0` reads nothing, so `n` there decides nothing: left.
- **The merge into a run measured as `copy_of` measures** (`answered_in_runs`): it counted
  the block's conjuncts and items, not its keys, aggregates' arguments, `HAVING` and sort
  keys, and before its items were put in, so a merge within its count could pass
  `MERGE_NODES` merged and lose the set stage 6 made; and a conjunct of the block naming an
  item that can fail fails once merged, which `copy_of` refuses too. Now every root of
  `sub::roots` with each item it names put in, and no conjunct naming an item that can
  fail. `runs::what_is_not_merged_into_a_run`'s two new shapes, each a set as before.
- **A source dropped after a merge into a run**: `runs::a_source_dropped_after_a_merge_into_a_run`
  (written first without an equality joining the two tables, rule 12 refused the candidate
  and the break went uncaught; now it is caught).
- **Section 13's oracle item**, outstanding since step 4: `oracle`, `join_oracle`,
  `group_oracle`, `sub_oracle`, `union_oracle`, `from_oracle`, `subjoin_oracle` and
  `write_oracle` run each statement's default plan under `Factor::Measured` and plan it
  with `Tuning::NONE` at three factors (`join_oracle`, `from_oracle` and `subjoin_oracle`
  the default at three factors too, which they ran at one), against each one's check; a
  half of `subjoin_oracle`'s and of `write_oracle`'s index test, and a third of its
  inserts, by a generator of their own (`support::TUNED_SEED`), so that each draws its
  statements as before; each counts what it ran. No run disagreed with a reference. The
  oracles take some 30% longer (`sub_oracle` 49%, whole).
- **The comments and documents** gate 2 left behind: `Tuning::lengths`' and
  `EXPECTED_TIMES`' doc comments, `widened`'s costs at `2 L / n`, `.claude/rules/sql.md`'s
  gate 2 and step 7, and step 10's note above; `docs/client/sql.md` gives the set's bound,
  `n` and the merge into a run as they now are.

Still not written of section 13's list: `n` at a join's conjunct. The suite (1,395 lib
tests and the parser's), clippy and fmt pass; `depth` on 448 KiB, every shape but the known
one: 10 runs of 10; the files CRLF.
