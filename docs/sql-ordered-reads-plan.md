# An order read, not sorted: design plan

Stage 7 of the order in `docs/remaining_work.md`, section 8: the places where `db::sql`
reads every row a statement's `WHERE` keeps and sorts or groups them, though an index
holds the order asked for and a `LIMIT` wants only the first of them. One table has had
this since `docs/sql-order-limit-plan.md` (an index that holds the keys, read in its
order, with a budget), weighed since `docs/sql-counts-plan.md` and
`docs/sql-heuristics-plan.md`. This plan takes it to the five places the stage names: a
join, a read whose ranges are made when it opens, an index that holds only the first
keys (and a read that gives up), a compound's arms, and a grouping.

```text
SELECT u.name, o.at FROM users u JOIN orders o ON o.user_id = u.id
ORDER BY u.id LIMIT 2
  users: 10,000 rows, a primary key on id; orders: 1,000,000 rows, 100 a user,
  an index on (user_id, at)

today                                         with this plan
limit 2                                       limit 2
  sort u.id                                     sort u.id
    join                                          join
      (users and orders, read as the                gives up after: 4 rows of users, ...
       estimate has them cheapest)                  search users AS u
                                                      index users_pkey: all
                                                      ids: index order
                                                    lookup orders AS o
                                                      index orders_user: user_id = u.id
every joined row made and given to the        one row of users by id, one search of
sort, 1,000,000 of them, 2 kept               orders_user, 2 rows of orders by id: some
                                              370 rows walked, by hand

  today's shape is as `EXPLAIN` printed it on a scratch database of 3 rows a table
  (section 22); the lengths, the plan's text and its numbers are by hand (a row by id
  64 at 10,000 rows and 90 at 1,000,000, a search 130)
```

**Status:** written on 30 November 2026 against `847f31e`. **Built, every step (30 November and 1 December 2026), its two gates decided by you**: the Implementation notes. It was
written with no question asked first: its twenty [assumptions](#assumptions) each give
the other choice. **All twenty are confirmed by you as written** (30 November 2026,
after the two reviews and the heuristics below; you gave them as a review's
recommendation of each, with its reason): none is open. A review, which you gave the same day,
found eight faults and eight points to tighten; I checked each against the source, all
held, one wider than it said, and the plan is changed for every one (section 22, "After
the review"; assumptions 4 and 7 changed, 20 added). You then said, of these plans in
general, that a heuristic is welcome where measured methods differ by scenario, and asked
for this plan to use them: five are written in, each with a starting number that is not
measured, a row of the measurement and a question at a gate (section 18, "The
heuristics"; assumptions 4, 8, 9, 10, 15 and 16 changed). A second review, of the
heuristics, found five things to tighten; all five held against the source and are in
(section 22, "After the second review"; no assumption changed). Section 22 says what I
read, what I ran and what I did not check.

In short:

1. **One question, asked of every read** (section 3): which of a block's keys a read
   gives its rows in the order of. `order::held` answers it for one index of one table
   today; it learns the classes of equal columns (`ORDER BY o.user_id` under `o.user_id =
   u.id`) and to say how many of the first keys it holds.
2. **A join read in its keys' order** (sections 4 to 6): the loops give their rows in the
   first table's order, so with that table read through an index that holds the keys, a
   `LIMIT` stops the loops and nothing is sorted. The chooser keeps, beside the cheapest
   loops, the cheapest that hold the keys, costed at the rows a `LIMIT` stops at, and
   takes them with the margin, the budget and a fallback, as one table's ordered read is
   taken.
3. **Keys past the first table** (section 7): past keys that are a key of the first
   table's rows, the next table's, looked up in its index's order.
4. **An index that holds the first keys** (section 8): read in its order, the rows of
   each run of equal first keys sorted by the rest.
5. **A made read in its index's order** (section 9): "the latest order of each user"
   reads one row.
6. **Carrying on** (section 10): a read of one table that gives up keeps the rows it has
   and reads only the rest.
7. **The tail carried into a compound's arms** (section 11): under `UNION ALL` with keys
   and a `LIMIT` each arm is asked for its own first rows by the keys.
8. **A grouping read in its keys' order** (section 12): the groups come one after
   another, no map is held and a `LIMIT` stops the read; and the groups read backwards
   for an `ORDER BY` of every key descending.
9. **Stage 6's rule 14** (section 13), which waited for this stage: a block of one table
   with keys and a `LIMIT` may have its subqueries made joins, weighed by the runs it
   may make before it stops.
10. **Five heuristics, three new numbers** (section 18). Where the estimate cannot price
    a case, a rule judges it by a number in place of leaving it out: a second fallback
    for a join whose conjunct holds a subquery (`SAME_LOOPS_TIMES`), a wider margin on a
    guessed length (`ON_A_GUESS`), a made read weighed by statistics, a lookup out of id
    order priced by the table's length (`OUT_OF_ORDER`), and rule 14 by the runs
    expected. Each number starts unmeasured; one part of `tests/costs.rs` and two gates
    set them and decide what is on by default.

Thirteen build steps (section 20). Every section is behind a switch of its own, off in
the reference, and a step that moves a plan the suite pins stops and lists it.

Thirteen things are easy to miss:

- **The estimate prices no sort.** A sort costs nothing in rows walked; all an order read
  has over a sort is that it stops. So it is taken only with a `LIMIT`, and its whole
  case is the cut: the cost of the loops at the rows they are expected to read.
- **A cut does not reach a held table.** `estimate::block` cuts a join's whole cost by
  `needed / rows`, the one read of a held table with it, which is paid before the first
  joined row. Loops that stop after two rows and hold 1,000,000 are not cheap.
  `Costed` says what part of a step is paid whatever the loops read (section 5).
- **The cheapest loops for every row are not the cheapest for the first two.** For every
  row a table is often cheaper held than looked up; under a cut the lookup wins. So the
  rest of the loops after the ordering table is chosen under the cut, not copied from
  the cheapest order.
- **The join's executor reads no `Ids`.** `Loops::ids` gathers and sorts whatever a
  step's access says, and `join::steps` wraps the first table's access in
  `group::in_row_id_order`. Both learn the index's order.
- **Each table's read is picked once for every order** (`numbers::picks`), and a test
  asserts each step reads the index the estimate costed. The ordering index is a pick
  of its own, costed and then planned through, not a read put in afterwards.
- **Equal under `=` is tied under the sort, within one type.** A comparison of two
  values of one type is `Collations::compare` in its collation (`eval::order`,
  `By::Index`), the function a sort key and an index compare by, REALs by `total_cmp`.
  So a class of equal columns, which holds one collation, may stand one column for
  another in a key. An INTEGER compared with a REAL (`By::Numbers`, where `0 = 0.0`) is
  no class (`docs/sql-conditions-plan.md`, section 17), and none is made here.
- **A tie can become a value.** `(SELECT o.id ... ORDER BY o.at DESC LIMIT 1)` gives the
  lowest id of the tied rows by a sort and the highest by the index read backwards.
  The guide promises no order of ties, a constant in place of the captured value reads
  backwards today, and SQLite 3.50.4 does the same (section 15).
- **A fallback of a join is a second list of reads.** It holds each conjunct again, and
  a conjunct holds its subquery's whole plan (`Box<Subquery>`), as a step holds a
  subquery in `FROM`'s: copied at every level of a nest, plans double a level. So the
  fallback holds no source, and where a conjunct holds a subquery the second list is
  not made: the loops fall back on themselves, sorted, where a heuristic allows
  (sections 6 and 16).
- **A read made when it opens can turn out a scan.** `index::ranges_for` answers
  `Made::Scan` where its walk takes nothing: a set too large to read, or an `ALL` over
  no rows, with nothing else in the walk. One table has a sort path to turn to; a
  join's loops do not, so their reads in order take a template that never drops out
  (section 7).
- **A guess that is wrong is wrong every time.** The budget and the fallback bound what
  a wrong guess costs one run, but the same statement wastes its budget on every run.
  So a read weighed on a guessed length must clear a wider margin; and the length
  that matters is a run's, which the read's `Word` does not speak of (section 8).
- **Fixed in a key's collation is not fixed in the index's.** `c = 'x' COLLATE nocase`
  on a `binary` column makes a key on `c` in `nocase` constant, and leaves the index
  holding `'X'` before `'x'`: the key is dropped, the index's column is not passed
  over (section 3).
- **An arm marked `by_row_id` undoes its order.** `block::read_block` marks every arm
  of one table after its pass, and `block::one` ends with `group::in_row_id_order` for
  it; an arm given a tail is not marked.
- **The oracles hold ties exactly.** `join_oracle`'s reference is the tail over the
  joined rows in the loops' order, each table in row id order, and `union_oracle`'s a
  stable sort. Both take `order_oracle`'s rule of ties for the statements this plan
  reads in order (section 17).

## 1. Terms

- **The order plan**, **the counts plan**, **the heuristics plan**, **the proofs plan**,
  **the subquery joins plan**, **the union plan**: `docs/sql-order-limit-plan.md`,
  `docs/sql-counts-plan.md`, `docs/sql-heuristics-plan.md`, `docs/sql-proofs-plan.md`,
  `docs/sql-subquery-joins-plan.md`, `docs/sql-union-plan.md`. **The ordered read**,
  **the sorted read**, **the margin**, **the budget**, **the fallback**, **a candidate**,
  **picked by cost**: the counts plan's and the heuristics plan's, for one table.
  **A class**, **the scope**, **fixed**, **a key of the rows**: `plan/known.rs`'s. **The
  loops**, **a step**, **held**, **looked up**, **a run**, **a layout**: the joins
  plan's. **A made read**: the subqueries plan's.
- **The keys asked**: a block's sort keys as the proofs leave them, with its window; or a
  grouping's keys (section 12). **The end**: the window's offset and count, the rows
  wanted.
- **Holds** (of a read and keys): the read gives its rows in the keys' order. **Holds
  the first `h`**: in the order of the first `h` keys.
- **The ordering table**, **the ordering index**: the first table of loops that hold
  keys, and the index it is read through.
- **Loops in order**: loops whose ordering table is read in its index's order. **The
  cheapest loops sorted**: today's choice, with its sort.
- **Paid whole**: the part of a step's cost that does not depend on how many outer rows
  reach it: a held table's one read.
- **A run of rows**: consecutive rows equal in the keys a read holds. (A run of tables
  is always "a run of the loops".)

## 2. What changes, and what does not

Changes:

- `order::held`: classes, and how many keys are held (section 3).
- The join's chooser, its plan and its executor: an ordering table, the cut, the budget
  and the fallback (sections 4 to 7).
- One table's ordered read: an index that holds the first keys, a made read, carrying on
  (sections 8 to 10). An `UPDATE` and a `DELETE` with keys and a `LIMIT` read through
  the same functions and take sections 8, 9 and 10 with them.
- A compound whose arms are all appended: each arm gets a tail (section 11).
- A grouping of one table with a `LIMIT`: a read in its keys' order, and its groups read
  backwards (section 12).
- `sub::marked`'s rule 14 (section 13).
- A join's estimate under a `LIMIT` with no sort key, in a compound so cut, or under an
  `EXISTS`: its held tables' reads no longer cut (section 5).
- `EXPLAIN`'s text, `docs/client/sql.md`, the rules files.

Does not change:

- What a statement gives, but for which of tied rows a window takes, the order of ties,
  and which statements fail (section 15). A grouping gives its rows as today, row for
  row.
- A statement with no `LIMIT`: it sorts, whatever holds its keys (assumption 2).
- The reference (`Choices::scanned`), and every plan made with this plan's switch off.
- `tables`. Nothing is asked of it: `index_range`, `index_range_rev`, `get` and the
  statistics are enough.
- The prices. `EXPECTED_TIMES`, `by_id`, `search` and the shares are read as they are.
- The one-table read on a table not picked by cost, but for a made read (section 9).

## 3. The order asked, and the order a read gives

**Asked.** A block with sort keys and a window, no grouping and no `SELECT DISTINCT`,
asks for its keys and its end. The keys are those the proofs leave (`proofs::keys` has
dropped a fixed key, a key again, a key of the class of an earlier one, keys past a key
of the rows). A block with no window asks nothing.

**Given by one index.** `order::held(index, columns, fixed, keys)` keeps its four rules
(the order plan's section 8) and gains two:

1. Every key held is a bare column, a TEXT one compared by the column's own collation.
2. A key on a fixed column, and a column named a second time, are dropped. A key is
   also dropped where the scope fixes its column in the key's collation (`Row::fixed`),
   so that the rule does not rest on the proofs having run.
3. The keys held have one direction.
4. They are, in order, the first of the index's columns that are not fixed. An index's
   column is fixed only where every range holds it to one point, as today: the walk's
   points are cut in the column's own collation, the order the index holds it in. A
   column the scope fixes in another collation is not passed over.
5. **A key stands for its class.** A key whose column is not the index's, or not the
   table's, is read as any column of its class that is, where the class's collation is
   the key's. The classes are the scope's (`known::Scope`: the `WHERE` and each `ON`
   inside no group), so an equality inside an outer join's `ON`, which does not hold of
   the group's row of NULLs, stands for nothing. A key of the class of an earlier key
   is dropped by rule 2.
6. **It says how many.** Where rule 1, 3 or 4 fails at a key, the keys before it are
   held: `held` gives `h`, the length of the first run of `keys`, as given, whose every
   key is held or dropped, and the direction, in place of all or nothing. It counts
   the dropped keys with the held: the executor compares the first `h` of the plan's
   keys to find a run's end, and a dropped key is equal in every row. (Counting only
   the keys left would be wrong with the proofs off: `WHERE a = 1 ORDER BY a, b, c`
   on an index of `b` has one key left held, and the first one key of the plan is
   `a`.) `h` of 0 is today's `None`; every key, at least one of them held, is today's
   `Forward` or `Backward`; every key dropped is `Ties`.

**Why a class is sound.** Two columns of one class are equal in every row the block
keeps, by `Collations::compare` in the class's collation, which is what the sort and the
index compare by. A row's place among rows sorted by one is its place sorted by the
other. The key's collation must be the class's, and the index's column's own collation
the key's (rule 1), so all three orders are one.

**Given by loops.** The loops give every joined row made from one row of their first
table together, and those of the next row after them. So loops whose first table is
read in an index's order give the joined rows in the order of that index's columns, by
any steps after it, held or looked up, a group's NULLs included (a group gives its rows,
or its one row of NULLs, while the outer row is in hand). Past the first table's keys
the order is each later step's own, for one outer row (section 7).

**Who asks.** `held` has three callers, and each says what it does with a count:

- `order::holds`, which `conditions::by_cost` calls for each candidate and each index
  read whole: every key, or with section 8 the first `h`.
- `order::access`, which settles a pick's `Ids`: the index's order where every key is
  held, or where the pick's `Then` says how many are (section 8); else sorted. A read
  that was not weighed holds every key or none, as today.
- `order::for_the_order`, the rule's index for the order alone: only an index that
  holds every key, as today.

The scope's classes and fixed columns are read once from the block
(`known::Scope::of`) by `block::one` and `join::read` before they take it apart, and
handed down as two lists; `held` reads no block.

## 4. A join read in its keys' order

**The ordering table and index.** For each layout the chooser costs (the written one,
and with the proofs the crossed one), each table `t` that the layout allows first (a
table of the first segment's run that `may_place` allows with none before it, or the
first segment's one table), and each index `x` of `t` the handle can open:

- `t`'s read through `x` over its own conjuncts: `x`'s candidate among
  `index::candidates` over them, its ranges and the columns they fix; or, where `x`
  takes nothing, `x` read whole.
- `held(x, ...)` of the keys asked, by section 3's six rules, the keys of other tables
  read through their classes. It must hold at least one key.
- Where `t`'s own read is a made one, `index::candidates` gives none: the one ordering
  index is then the made read's own, by section 9, and only where it can never turn
  out a scan (section 7, "Never a scan": its walk takes a template that never drops
  out).

Each such `(t, x)` whose index holds every key is a way to read the join in order.
One that holds only the first keys goes on through section 7 or section 8, or is no
way at all.

**The pick.** `numbers::picks` gives each table one read over its own conjuncts, the
same in every order. The ordering index is a second pick of `t` (`numbers::ordering`):
`x`'s walk over the same own conjuncts, its ranges counted where the table is counted,
its rows from statistics where it is analysed, as any candidate's are. The loops in
order are costed by a `Problem` whose pick of `t` is that one, and `join::steps` is
given the same picks, so the assertion that a step reads the index the estimate costed
holds as it stands.

**The plan.** `steps` leaves the first table's access as the pick made it where the
loops are in order: `Access::Index` with `Ids::InIndexOrder` or `Ids::InReverseOrder`,
not wrapped in `group::in_row_id_order`. Where `x` takes none of `t`'s conjuncts it is
no candidate, and `index::pick_at` given its name falls back to the first candidate or
a scan: `steps` makes that read itself, the index whole (one range, unbounded, as
`conditions::whole_read` does for one table), every conjunct at `t` its filter. The
node says the loops hold their keys (section 14).

**The executor.**

- `Loops::open`, for the first step and an access in an index's order: a new
  `Stream::InOrder`, each range's ids in turn as `index_range` gives them (the ranges
  last to first through `index_range_rev` backwards), each row by `get` as it comes,
  no id gathered: what `exec::read_index` does for one table. It counts the rows it
  reads.
- `order::joined`, where the node says every key is held: no `Held`. It counts the rows
  the loops give, drops the first `offset`, and stops the loops at the end.
- Where the loops' count of rows read at the first step reaches the budget before the
  window is full, they stop, and the fallback is run in their place (section 6).

A block that runs for each row (a correlated subquery's that is a join) is read the
same way; its first step may be a made read in order (section 9).

## 5. What it costs, and when it is taken

**Paid whole.** `Costed` gains `whole`, the part of `cost` that does not depend on the
outer rows: for a held table its read once, its filter's runs and its hold
(`read_once + filtering + hold`); nothing for a table looked up, read again for each
outer row, or first. Everything else `Problem::step` costs is linear in the outer rows
it is given (`tries`, `joined`, a lookup's and a read again's whole cost), and so is
what `costed_as` adds for a fill's conjuncts.

**The loops at `r` rows.** For loops `L` whose ordering read holds `H` rows (its count,
its statistics or its estimate: the first step's `gathered`), reading `r` of them:

```text
cost(r) = s + by_id(n) * r + (r / H) * (filter + sum of (cost_i - whole_i)) + sum of whole_i
  s        the ordering read's searches, one for each range
  n        the ordering table's length
  filter   what the first step's filter costs on all H rows (its subqueries' runs)
  i        each step after the first
```

The first step reads by id, in the index's order, never by a walk. Everything a later
step pays for each outer row is paid for the share of the first table's rows read.

**The rows expected.** With `R` the rows the join gives (the cheapest order's costing;
it is the same in every order but for two bounds, a group's and a unique lookup's):
`r = end * H / R`, at least 1 and no more than `H` (`.max(1.0).min(H)`: `f64::clamp`
panics where `H` is below 1); `H` where `R` is 0; and where `H` is 0 the read holds
nothing, `r` is 0 and no share is taken (`r / H` would be a NaN, which
`estimate::sound` refuses). The joined rows are taken as spread evenly over the first
table's rows, as the ordered read of one table takes the kept rows as spread. Unlike
`order::expected`, the share is not held to 1: a join gives many rows for one of its
first table's.

**The rest of the loops.** After `t`, each run is ordered by the search there is
(`exact` over its subsets, `greedy` past `EXACT_TABLES`), `t` taken as read before it,
and given, as the rows that reach it, the first step's kept rows times `r / H` in
place of all of them. Since every cost but `whole` is linear in those rows, the search
then counts each step at `whole_i + (r / H) * (cost_i - whole_i)`, chooses held or
looked up by the same count, and scales a fill's conjuncts, with no second search
written: `cost(r)` above is what `costed_as` gives for those rows, the first step
priced by id. So a table that is cheaper held for every row is looked up where the
loops are expected to stop early (assumption 6), and a step's `for N outer rows` in
`EXPLAIN ESTIMATE` is the rows expected.

**The bar** is the cost of the cheapest loops sorted, today's choice, uncut: a sort
reads every row.

**Taken** where `cost(r) < bar`, and, the margin, `cost(min(H, EXPECTED_TIMES * r)) <=
bar`. Of several ways, the least `cost(r)`; of equal ones the first table in the order
written, then the first index in the schema's order; the written layout before the
crossed one.

**With guessed numbers** the loops in order are weighed all the same (assumption 5). A
join's order is always chosen by its estimate, guesses and all; the margin and the
budget bound what a wrong guess costs, and the fallback is the plan that would have run.

**The estimate of the block** is `cost(r)`, its rows the window's.

**Every cut leaves it whole.** `Estimate` gains `whole`, what a run pays whatever it
reads of its rows (beside `once`, which is paid once a statement), and the three cuts
there are leave it: `estimate::block`'s for a `LIMIT` with no sort key,
`estimate::compound`'s over its arms, and `estimate::under_exists`'s to one row, which
today cuts `cost - once`, a held table's read with it. That moves the numbers `EXPLAIN
ESTIMATE` writes for a join with a held table under a `LIMIT` alone or an `EXISTS`;
such a join's own loops stay chosen as today (assumption 7). Where it is a subquery,
its cost is read by the block around it (`estimate::conjunct_cost`, stage 6's
weighing), whose choice may move: step 1 lists each plan that does.

## 6. The budget and the fallback

- **The budget**: `EXPECTED_TIMES` times the rows expected, rounded up, at least 1,
  counted in rows the first step reads, before its filter. The margin has already said
  that the loops at that many rows cost no more than the bar.
- **The fallback**: the cheapest loops sorted, the plan this block has today: its own
  reads and fills, held in the node beside the loops in order. Past the budget the
  executor drops what it has, runs those loops and sorts (assumption 4). It holds, for
  each of its steps, the place among the loops' steps of its source and its own
  `Reading`: no source is held twice, a subquery in `FROM`'s plan among them (a set of
  stage 6 is one), and `Loops` reads its steps through a borrowed view of source,
  start and read, made for either list.
- **Not where a conjunct holds a subquery.** A `Reading`'s filter is a copy of its
  conjuncts, and a conjunct's subquery is its whole plan. Two lists would hold it
  twice, and a join in order nested in a conjunct of a join in order four times. So
  where a conjunct of the block holds a subquery (`Bound::holds_subquery`, which
  `sub::copy_of` asks for the same reason), or the conjuncts are past section 16's
  measure, no second list is made, and the loops have the second fallback below or
  are not read in order.
- **The worst case** is the budget's work and then the fallback: no more than twice the
  bar as estimated.
- **Nothing is evaluated twice that could differ**: a conjunct gives the same value for
  a row both times, an error would have ended the statement the first time, the
  outputs wait for the window.
- **Under the factor of a run** (`Factor::Measured`) the budget is the plan's alone,
  not the lesser of it and `n / factor` as one table's is: a join's bar is often more
  than a scan of its first table, and a budget past `n / factor` rows is then right.
- **Under a factor a test gives** (`Factor::Fixed`): the budget is the ordering table's
  length over the factor, so that 0 never gives up and `u64::MAX` gives up before the
  first row; `order::budget::one_row()` gives up after one, as it does for one table.

**The same loops, sorted: a second fallback.** Where the second list cannot be made, the
loops in order can fall back on themselves: the same steps, the first read again with
its ids sorted (its ranges as `Ids::Sorted`, a scan for an index read whole), each
lookup of a chain read `Ids::Sorted` again (section 7: in its index's order it would
pay `OUT_OF_ORDER` for every outer row, for an order the sort no longer needs), and a
sort. It needs no second list and takes a conjunct's subquery. Its worst case is not
bounded by the bar: with a `WHERE` that a later table answers through an index, the
loops in order start from the keys' table and the cheapest loops sorted from the other,
and the same loops read to their end cost many times the bar (`ORDER BY o.at DESC
LIMIT 10` under `u.city = 'X'`, by hand: 164,000 rows walked expected in order, 650,000
sorted from `users`, over 100,000,000 for the loops from `orders` read whole).

So it is taken by a heuristic (assumption 4): only where those loops, read to their
end, cost no more than `SAME_LOOPS_TIMES` times the bar. They are costed uncut by
`costed_as`, each table held or looked up as it was chosen under the cut, a chain's
lookups priced sorted: the loops the fallback runs, not the ones cheapest for every
row. The worst case is then the
budget's work and `SAME_LOOPS_TIMES` bars, where the second list's is two bars.

- `SAME_LOOPS_TIMES` starts at 2, not measured: a join that gives up then costs three
  times the sort at most. Part seven's far end sets it at gate 1 (section 18).
- Where the cheapest loops sorted start from the keys' table, as in the opening, the
  same loops read to their end cost about the bar, and the heuristic takes every such
  join. It turns away the join above, whose loops read whole cost 150 bars.
- The loops are run a second time from their start: a conjunct's subquery is run again
  for the budget's rows, its answers kept by its number.

## 7. Keys past the first table

`ORDER BY u.id, o.at LIMIT 10`: `users_pkey` holds the first key and no more.

- **Where the keys held so far are a key of the rows so far.** The first table's keys
  held, with its fixed columns, name every column of a unique set of it
  (`Scope::sets`), each in its own collation. Each of its rows is then alone in those
  keys, and the order of the joined rows past them is the order the next step gives
  its rows in for one outer row.
- **The next step is a lookup read in its index's order.** The table at the second
  place, looked up through an index `y`; its fixed columns are those its templates hold
  to one value for an outer row (an `=` of a value; not a list, a set or a bound);
  `held(y, ...)` of the keys left, by section 3's rules, forward or backward as those
  keys ask, whatever the first table's direction.
- **And so on**, to the third place where the second's keys held, with what its lookup
  fixes, are a key of its rows.

**Never a scan.** `index::ranges_for` answers `Made::Scan` where its walk takes nothing,
and `Loops::cursor` and `Loops::open` then scan, in row id order. Three forms of
template can drop out of a walk when the read opens: a set whose points cost more than
a scan (`Form::Set`), a row set the same (`Form::RowSet`), and an `ALL` over no rows,
which is TRUE for every row (`Form::Quantified`, `Instance::Always`). Each is the last
thing its walk takes (`index::shape`: a set, and a column's bounds, end the walk, and
`walk` takes a column's points before anything after it), so one that drops out
strands nothing: the ranges without it are wider and in the same order, and it stays
in the filter or is true of every row. What is left to refuse is a walk that takes
nothing else. So a lookup, and a join's first step that is a made read (section 9),
is read in its index's order only where its walk takes a template that is none of the
three: a point, or a bound that is no `ALL`'s (`o.at > u.since`). Such a template
always gives its range or makes the read read nothing, and is never left out, so the
walk is never empty. A chain's lookup, whose fixed columns are points, always passes;
with a set or an `ALL` after them it is still read in order.

**The lookup's index.** `index::look_up` gives one index, the best by its rank, and
`join::steps` reads that one. A chain needs the index that holds the keys: of
`(user_id, status)` and `(user_id, at)`, equal in rank, the first in the schema is the
rule's. `look_up` gains `take`, an index's name, as `pick_at` has, and gives that index
where it too takes an outer value; a chain names it to `steps`, and the `Problem` that
costs the chain looks the table up through it, so that the estimate and the plan read
one index (assumption 20).

`Reading::Lookup` gains `ids`, `Ids::Sorted` as today or the index's order, and
`Loops::cursor` gives such a lookup a `Stream::InOrder`. A chain forces its tables'
places and their lookups in the search of section 5; what is after the chain is
ordered as there.

**Priced by the table's length.** A lookup in its index's order reads its rows by id out
of id order, which gate 1 of the heuristics plan measured four times dearer past the
block cache where the ids of one value are many (its decision 9), and no dearer within
it. So for one outer row it is priced

```text
search * ranges + by_id(n) * OUT_OF_ORDER.at(n) * rows
```

with no cap at the table's length. `choose::read_cost` caps a read's rows at `length`
because ids sorted are read by one walk where they are many; a read in an index's
order never walks, as section 5 prices the first step. `OUT_OF_ORDER` is a function of
the table's length as `BY_LENGTH` is: 1 up to 300,000 rows and 4 from 1,000,000, to
start, from that one measurement of another read. Part seven times a lookup in order
against the same lookup sorted at 1, 10, 100 and 1,000 rows an outer row, at each
length, and gate 2 sets the function or leaves the chain out (assumption 8). A chain
is then one more way with a cost, taken where it is the least.

## 8. An index that holds the first keys

`ORDER BY age, name LIMIT 10` with an index on `age`: read in `age`'s order, the rows
of each run of one age sorted by `name`, and stopped at the end of the run in which
the window fills.

- **The stage** is over the tail's input, one table's read or a join's loops: each row's
  values of the keys held are compared with the run's; when they differ the run is
  sorted by every key (a stable sort, so its ties stay in the order read), given to the
  window, and the read stops if the window is full. A run is read to its end, but
  held in an `order::Held` of the rows the window still wants, so that a run of any
  length holds no more than the window.
- **Rows expected**: those of section 5, or `order::expected`'s for one table, and one
  run more: the rows a value of the columns held.
- **A run's length, read or guessed** (assumption 9). Where the columns held are the
  first `k` of the index and the table is analysed, a run is the rows a value
  (`R / V(i, k)`); where they are a key of the table's rows, one row. Else it is the
  estimate's guess, `ROWS_A_VALUE` (10), and a status column's run of 200,000 rows is
  expected as ten. The budget and the fallback bound what that costs one run; the
  same statement would still waste its budget every time it runs. So a read whose
  run's length is the guess is taken only with a wider margin: its cost at
  `EXPECTED_TIMES` times the rows expected no more than `ON_A_GUESS` times the bar,
  where a run's length read needs no more than the bar.
- **Which it is, is asked of the run**, not of the read's `Word`. `read.gathered.word`
  says where the rows the ranges hold came from, and a run's length has another
  source: a counted range on a table not analysed is `Counted`, its run guessed, and
  an index read whole on a table analysed is `Guessed` (`by_cost`'s `whole`), its run
  read. The weighing takes the run's length with where it came from, statistics, a
  key of the rows, or the guess, and `ON_A_GUESS` reads that.
- `ON_A_GUESS` starts at a quarter, not measured: a wrong guess then wastes a quarter
  of the sort it falls back on, at most, each run. Part seven runs it on a table not
  analysed, runs of 10 and of 10,000, and gate 1 sets it.
- **The fallback** is as for a read that holds every key.

For one table the count of keys held is in the read's `Then` (section 14). Only a
weighed read has one, and only with the heuristics plan's section 6 on
(`Tuning::ordered`: `by_cost` makes `Weighed::InOrder` nowhere else), so this section
needs it on; a read the rule picked, not weighed, holds every key or none, as today.

## 9. A made read in its index's order

`order::access` gives a made read `Ids::Sorted` whatever its keys (the subqueries plan's
assumption 18). With keys and a window it now asks `held` of the made read's index,
the fixed columns those its templates hold to one value when the read opens
(`index::made_fixed`: an `=` of a constant, a captured value or an uncorrelated scalar
subquery), and where the index holds every key the read is `Ids::InIndexOrder` or
`Ids::InReverseOrder`.

- **Weighed where its table is analysed** (assumption 10). A made read is picked by the
  rule (the counts plan's assumption 4), and its ranges are not known when the plan is
  made; but on a table analysed the rows they hold are, as its estimate has them
  (`Guess::analysed_rows`: the rows a value of the columns its templates hold to
  points). Then it is weighed against itself sorted, as a holding candidate is: the
  rows expected are `order::expected`'s, it is read in order only within the margin,
  and its budget is the lesser of the executor's and `EXPECTED_TIMES` times those
  rows, held in the access. A user of 50,000 orders under a filter that keeps one in
  a thousand is then read sorted from the start, where the rule would read 1,562 rows
  by id first.
- **Where it is weighed.** `conditions::by_cost` answers `Take::Rule` at once for a made
  read: `index::candidates` gives none (`made_looked` is tried first), and nothing
  after that line runs. The weighing is a branch of its own in `conditions::picked`,
  for a pick that is `Access::Made` under a tail of keys and a window whose index
  holds the keys. Where its block gives it no numbers (`block::one` passes none for a
  statement's own block outside `EXPLAIN ESTIMATE`: an uncorrelated scalar subquery's
  value in a `WHERE` makes such a read) and the choices read statistics
  (`Choices::analysed()` is not `Ignored`), it gathers the table's length and
  statistics itself, as `by_cost` gathers for a table picked by cost. So `create_plan`
  of such a statement reads a length and statistics where it read none: the tests that
  pin what a plan reads (`numbers::what_a_plan_of_one_table_reads`, `statistics`' reads
  by `note::statistics`) are run with such a read and listed where they move, and
  `docs/client/sql.md` says so.
- **On a table not analysed** it is read as the rule's ordered read on a table not
  picked by cost: the executor's budget, `n / factor` rows by id, then the same ranges
  sorted. Either way it cannot read past its ranges, so at worst it reads by id in the
  index's order the rows the sorted read would have read by id in id order.
- **The executor**: `order::rows` takes `Access::Made` beside `Access::Index`. The
  ranges are made once (`exec::made`); `Made::Nothing` gives no row and `Made::Scan`
  (a set too large to read as ranges) the sort path. The fallback reads the same access
  with `Ids::Sorted` by a parameter of the read: no template is cloned for a run.
- **In a join**, the first step's made read in order is `Stream::InOrder` over the
  ranges made for the run, and only where its walk takes a template that never drops
  out (section 7, "Never a scan"): the loops have no sort path to turn to when the
  read turns out a scan.

"The latest order of each user", `(SELECT o.total FROM orders o WHERE o.user_id = u.id
ORDER BY o.at DESC LIMIT 1)` with an index on `(user_id, at)`, reads one row of the
user's orders where it reads and sorts them all.

## 10. Carrying on

A read of one table in an index's order that reaches its budget starts again: the
fallback reads every row, the budget's among them. Everything the index path has not
read sorts after, or ties with, everything it has. So:

- `order::in_order` gives, when it gives up, the rows it has taken, how many it kept,
  and the ids it read (no more than the budget).
- The fallback reads as today, passing over those ids among the ids it gathers, before
  their rows are read (in a walk, before its filter), and its rows go after those
  taken. Its window is what is left: an offset of `offset - kept`, no less than 0, and
  a count of `count` less the rows taken.
- With section 8, the rows of the run in hand are not final: the ids passed over are
  those read before that run began.

What it saves is the budget's rows read again, the filter evaluated again on them, a
subquery's runs with it, and their place in the heap. A join's fallback starts again:
its joined rows carry no id to pass over.

## 11. The tail carried into a compound's arms

Today nothing of a compound's tail reaches an arm: each arm is read whole and
`union::sorted` holds every row.

**The rule.** In `block::read_compound`, after `proofs::compound` (which may have
proved a `UNION` a `UNION ALL`), where:

- every arm is appended (`once` is 0), and none is `ordered` (an arm of a compound
  whose own order reaches a value: section 15),
- the compound has sort keys and a window,
- every key is a bare column of the result row,
- and in every arm the item at each key's column holds no subquery and is within
  `MERGE_NODES` and `MERGE_HEIGHT`, measured before anything is cloned,

each arm is given a tail of its own before it is read: for each key, the arm's item at
that column, in the key's collation and direction; and the window of no offset and the
compound's end. It is then a block with keys and a window as any other: its pass drops
the keys that order nothing, and its read is the ordered read, loops in order, or a
sort that holds `end` rows.

- **A key whose item is a constant in the arm is left out of it** (`SELECT 1 AS k, x
  ... UNION ALL SELECT 2, x ... ORDER BY k, x`): `order::keys` never leaves a constant
  among a block's keys, and neither `proofs::keys` nor `held` expects one. The arm's
  rows tie in that key. An arm whose every key is a constant gets the window alone,
  and gives its first `end` rows in row id order, as a `LIMIT` alone does.
- **The arm is not marked `by_row_id`.** `block::read_block` sets the mark on every arm
  of one table after its pass; it sets it only on an arm with no sort key of its own.

The compound still sorts what its arms give, at most `end` rows an arm, and cuts its
window. Nothing is merged (assumption 12).

**Why the rows are right.** A row in the compound's window has fewer than `end` rows
before it among all the arms' rows, so fewer than `end` before it in its own arm, by
the same keys: the arm's cut keeps it. Among ties an arm's cut and the compound's sort
may take other rows than today (section 15).

**A key's collation** is the one the compound settled for the column. Where it is not
the arm's column's own, no index of that arm holds it, and the arm sorts in it.

A plain `UNION`'s arms are not given a tail: an arm's first `end` rows can be `end`
copies of one.

## 12. A grouping read in its keys' order

**The read.** A block of one table with a `GROUP BY`, a window, no sort key left by the
proofs, no `SELECT DISTINCT` and its groups not read backwards (below: the proofs empty
the sort keys for that too) asks for its grouping's keys, ascending, in the order
written, constants passed over. An index holds them where `held` holds every one of
them forward and the index has no column after them that is not fixed: fixed by its
ranges, in the column's own collation (section 3's rule 4), since a column fixed only
in another collation still orders the rows of a group. Then:

- the groups come one after another, in the order of their keys, which is the order
  the map gives them in;
- the rows of a group come in row id order, as an index holds its rows by its columns
  and then the id, so a group's shown row, a REAL `sum` and every other thing the
  order of the rows reaches are today's.

So a statement that gives rows today gives the same rows, row for row (assumption 13).
One that fails today on a group past the window, in its `HAVING` or where an INTEGER
`sum` ends, gives rows: section 15's third exception.

**The executor** (`exec/group.rs`): the read in the index's order; a group begun at the
first row whose keys differ from the group's in hand, by `Ordered`'s comparison; the
group ended, its `HAVING` evaluated, counted, and past the offset its outputs made;
the read stopped at the end. No map is held.

**Weighed** as the ordered read is, in `conditions::by_cost`, the tail the grouping's
keys and the window: the rows expected are the groups wanted over the share the
`HAVING` keeps (a half a conjunct, as `estimate::stages` has it), times the rows a
group; the margin, the budget and the fallback (the cheapest read sorted, grouped by
the map from the start) as there. Taken only where the table is picked by cost and the
heuristics plan's section 6 is on (the read's budget and fallback are its `Then`).
The groups are the block's estimate's (`estimate::stages`: the product of the keys'
values, no more than the rows kept), and the rows a group the rows kept over them.
They are a number read where the keys are the index's first `k` columns and the table
is analysed, `V(i, k)`, one number for the keys together in place of the product, or
where the keys are a key of the rows: the read is then taken by the margin. Else each
key's values are the guess, `ROWS_A_VALUE` rows a value, and the product of several
soon gives every group one row: the read is taken by section 8's wider margin,
`ON_A_GUESS`, asked of the groups and not of the read's `Word` (assumption 9).

The plan is a `Node::Query` with a `group` whose access is in an index's order, which
no plan has today (`block::one` reads every grouping in row id order).

**The groups read backwards.** `ORDER BY` of every key of the grouping, all descending,
is still a sort (the proofs plan's section 22). `proofs::keys` drops such keys and sets
`Group::backward`, and `exec/group.rs` gives the map's groups last to first. The
groups differ in their keys, so it is the sort's sequence exactly. Only the map's
path reads it: a grouping read in its keys' order is ascending, and `block::one` asks
for none where `backward` is set (assumption 14). `block::alike_block` compares
`backward` with the rest of a grouping, so that two subqueries that differ in it are
not taken for one.

## 13. Stage 6's rule 14

`sub::marked` marks no subquery of a block of one table with sort keys and a window
(rule 14, the subquery joins plan's assumption 11: "until stage 7 lets a join read its
keys in an index's order"). The join it would make sorts every row where the block
read its keys' index and stopped.

With section 4 it need not, and without an index that holds the keys it never mattered.
`sub::marked` marks such a block's subqueries by its other rules, and `sub::decided`,
where the subquery's plan is read, tells two cases apart.

**The block sorts whatever is done.** No index of its table holds every key asked
(`order::holds`, over the block's own conjuncts), or it groups, is a `SELECT DISTINCT`
or is `ordered`. It reads every row its `WHERE` keeps, today and after, so the rule
guards nothing: it is lifted outright, and the block's subqueries are weighed as any
block's, by stage 6's rule and the heuristics plan's two widenings, a run for every
row (`sub::runs_for` as it stands).

**An index holds the keys.** The block may read in order and stop, and then it runs a
subquery only for the rows it reads. So every case of the rule is asked with `n`, the
outer rows a run is made for, as the rows the read in order may read: `EXPECTED_TIMES`
times `order::expected`'s rows, no more than its ranges hold. The margin's rows, not
the rows expected: a set made needlessly costs one read of its table, and runs left in
place when the read gives up cost one for every row.

- *No index answers the correlation* (the rule's first case). A run reads the
  subquery's table, and making the set reads it `SET_MAKING` times over (2, the
  heuristics plan's). The set is made where `n` is at least `SET_MAKING`; for an
  `EXISTS` and a `NOT EXISTS`, whose run stops at the first row it finds, where `n` is
  at least `SET_MAKING` times the rows a run is estimated to find, at least one.
- *An index answers it* (the heuristics plan's section 8 (a)): its own test, `S * TRY +
  SET_MAKING * L / n` no more than a run, with this `n`.
- *An `EXISTS` whose outer columns are no key* (its (b)): `MANY_VALUES`, no more than
  this `n`.

And only where no conjunct of the block would be left holding a subquery: a join with
one is read in order only by section 6's second fallback, which is not known here, and
a join that sorts every row is what rule 14 was for. `sub::decided` takes its marks one
at a time, each set applied and read before the next is asked, so the test is in two
parts:

- **Before any is applied**: every conjunct of the block that holds a subquery
  (`Bound::holds_subquery`: an uncorrelated one, and one no mark names, among them) is
  a marked candidate that the rule, asked with `n`, takes. Else none of the block's
  subqueries is made a join.
- **After**: a set read and found past what a held table may hold (`held_bytes`) is
  undone, as today, and so is each set applied to the block before it, the last first,
  by the `undo` there is, its notes put back. `decided` keeps what it applied for
  that.

A subquery in a select item is no conjunct: it is weighed with this `n` and is neither
counted in the first part nor undone in the second.

Two things the test does not see. It runs before the block's conjuncts are rewritten
(`conditions::rewritten` is the read's), so an index that holds the keys only through
an inferred condition is missed, and the block is taken for one that sorts. And the
read it is weighed for may not be the one taken: where the margin turns the ordered
read away the block sorts, `n` was too few, and runs are left in place that a set
would have beaten, as today. It is built behind its switch and decided at gate 2 from
the measurement (assumption 15).

## 14. The plan, the switch and `EXPLAIN`

**The plan.**

- `Node::Join` gains `keys_held: Option<Box<KeysHeld>>`: how many of its keys the loops
  hold, the budget, and the fallback: a second list of reads (each with the place of
  its source among the steps) and fills, or the same loops sorted, which holds
  nothing. `None` is a join as today. Boxed, one slot in the derived traits (section
  16); where it stands among the fields is settled at step 2 against the tests that
  cut a node's `Debug` form.
- `Reading::Lookup` gains `ids`.
- `Then` (`Access::Index`'s) gains `held`, the keys its read holds, every one where
  the read holds them all. `Access`'s `Debug` form is written by hand and stays so.
- `Group` gains `backward`.
- `Access::Made` gains `budget`, a weighed made read's (section 9), `None` for the
  rule's; its `Debug` form, written by hand, leaves it out where there is none.
- `Node::Query` gains nothing: its access says the order, its `then` the rest.
- **A count of keys held is of the node's `order`**, and `block::existing` clears that
  list for a subquery under `EXISTS` once its read is chosen (with stage 1's rewrites
  alone; with the proofs the keys are gone before). It sets each count to 0 with the
  keys it clears, a join's and a `Then`'s: no key is left, the read holds them all,
  and its budget and fallback stand. A count left at 1 over no key would be read past
  the list's end.

**The switch.** `Choices::in_order: Option<InOrder>`, a struct of one field a section
as `Tuning` is (`joins`, `chains`, `runs`, `made`, `carried`, `arms`, `groups`,
`sorted_blocks`), one a heuristic (`same_loops`, `guesses`, `made_weighed`,
`out_of_order`, `runs_expected`), and `margin` (off: a read in order is taken wherever
the keys allow, the first way, nothing weighed, for the tests), with `InOrder::ALL` and
`InOrder::NONE`. A heuristic's field off leaves its section as it is without the
heuristic (section 18). `Choices::in_order()` is the one place it is decided: `NONE`
for the reference, and under an order, reads or lengths a test gives unless the test
says otherwise. `for_subqueries` passes it on settled. Under `NONE` every plan is the
plan before this one.

**`EXPLAIN`.** The `sort` line stays, as it does for one table read in order.

- A join in order: under `join`, `gives up after: N rows of <table>, then:` and the
  fallback's steps as any join's, or `then: the same loops, sorted`; the first step's
  `ids: index order` or `ids: reverse index order`; a lookup's the same line where it
  has one.
- A made read with a budget: `gives up after: N rows, then: its ranges, sorted`.
- An index that holds the first keys: under the `sort` line, `in order: the first K of
  M keys`.
- A grouping in order: the read's `ids: index order` and its `gives up after` line
  under `group by`; `group by ..., last first` for the groups read backwards.
- A compound's arm with a tail: its `limit` and `sort` lines, as a block's.
- `EXPLAIN ESTIMATE`: the block's estimate is the read's as weighed; a step's `for N
  outer rows` is the rows expected.

## 15. What a statement gives

The same rows as today, with three exceptions, each already true of one table's
ordered read:

- **Ties.** Which rows of equal keys a window takes, and their order, follow the read.
  The guide says so (`docs/client/sql.md`: equal keys "come in no promised order"; the
  order plan's assumption 4). The new reads widen where it shows: a join, a compound's
  arms, and a made read.
- **A tie that becomes a value.** A scalar subquery with keys and `LIMIT 1` whose tied
  rows differ in the item gives another of them: the lowest id by the sort, the highest
  by the index read backwards. The same subquery with a constant for the captured value
  gives that today. SQLite 3.50.4, run on 30 November 2026: `SELECT id FROM orders
  WHERE user_id = 1 ORDER BY at DESC LIMIT 1` over two rows tied on `at` gave the
  lower id with no index, the higher with an index on `(user_id, at)`, and the higher
  as a correlated subquery (assumption 3).
- **A statement that failed may give rows.** A row the read never reaches is not
  evaluated, so a conjunct, a key or an item that fails on it does not fail the
  statement.

**Under `Block::ordered`** (the order of the block's rows reaches a value of what holds
it) none of this plan's reads is taken: the block sorts as today. The one-table ordered
read under such a block stays as `docs/sql-from-merge-plan.md` left it.

A grouping read in its keys' order gives the rows of a statement that gives rows
today exactly, and the third exception is its only one; the groups read backwards
give today's rows, and today's failures.

## 16. The stack

- `Node::Join`'s field is boxed; `Reading::Lookup`'s `ids` and `Group::backward` are a
  byte in variants already boxed or wide.
- **The fallback's reads hold each conjunct a second time.** `join::steps` is called
  twice over the same conjuncts, each call cloning a bound into its place. A bound
  holds a subquery's finished plan whole (`Box<Subquery>`; `Bound::nodes` counts it
  as one node, so the measure does not see it), and `steps` clones each step's
  source, a subquery in `FROM`'s plan with it. Held twice at each level of a nest,
  plans would double a level, and the derived `Clone` overflow on 448 KiB. So: the
  second list is made only where no conjunct holds a subquery; it holds no source
  (section 6); and before the second call the conjuncts are measured within
  `MERGE_NODES` and `MERGE_HEIGHT`, as `sub::copy_of` measures a block. Nothing in it
  then holds a plan. Where it is not made, section 6's second fallback holds nothing
  at all.
- **Every walk of a plan's expressions goes through the fallback**: `block::node_parts`
  (which `estimate::subquery_costs` shares), `block::is_finished`, `block::existing`,
  `conditions::kept_out` under `cfg(test)`, and `explain.rs`. They find no subquery
  there, and a debug build asserts it.
- The new frames (`Stream::InOrder`, the run's stage, the grouping's loop) are under a
  subquery's run at every level: each is a function of its own, not inlined, holding a
  loop.
- `depth` gets a shape a new path: a join in order with its fallback, a made read in
  order, a compound's arms with tails, a grouping in order, each nested as deep as
  `SQL_DEPTH_NEST` allows, run on 448 KiB; what overflows is listed at step 12, not
  hidden by a deeper stack.

## 17. Tests

- **`order_oracle`**: an index that holds the first keys and the carry-on, each forced
  by the switch, at factors 0 and `u64::MAX` and under `budget::one_row()`, by its rule
  of ties.
- **`join_oracle`**, a sixth check: each `(t, x)` the keys allow, forced (`margin` off),
  with every chain, against the reference of the order written, by `order_oracle`'s
  rule of ties: the window's rows have the reference's keys place by place, and a row
  that ties with none outside the window is among them. At the three factors and under
  `one_row`, so that every fallback is read. Its generator draws keys on an indexed
  column of a first table, through a class, past a unique column, and across each kind
  of join.
- **`union_oracle`**: every compound with keys and a window, its arms with tails and
  without (`arms` off), by the rule of ties.
- **`group_oracle`**: a grouping in order against the map's, exactly, rows and order;
  the groups read backwards against the sort, exactly.
- **`sub_oracle`**: a made read in order, by the rule of ties. **`sub_sqlite`**: a row
  it pins that a tie moves is listed, not blessed, with what SQLite gives.
- **`subjoin_oracle`**: section 13's blocks, rewritten and not.
- **The review's cases**, each a test of its own: an `ALL` over no rows, and a set too
  large to read, alone in a lookup's and a made first step's walk (no read in order),
  and after a point or beside a plain bound (read in order, the rows right either way);
  `WHERE a = 1 ORDER BY a, b, c LIMIT 5` on an index of `b` with the proofs off (the
  count held is 2, and the runs are `b`'s); `GROUP BY a ORDER BY a DESC LIMIT 2` with
  an index on `a` (read backwards from the map, no read in order); a compound whose arm
  gives a constant for a key, and one whose every key is a constant; an arm of an
  `ordered` compound (no tail); `EXISTS (... ORDER BY ... LIMIT ...)` over a join in
  order and over an index that holds the first keys, under `Rewrites::Conditions`
  (run, and its text written); a join in order whose `FROM` holds a subquery, its plan
  held once; `GROUP BY b` with an index on `(b, c)` and `c = 'x' COLLATE nocase` on a
  `binary` column (the map); a carry-on with an offset past the rows kept.
- **The heuristics**, each with its field on and off, and at its number's two sides:
  a join whose conjunct holds a subquery, its loops read whole within
  `SAME_LOOPS_TIMES` bars (in order, falling back on itself under `one_row`, the
  subquery's answers kept, a chain's lookups sorted in the fallback) and past them
  (sorted); a run and a group on a table not analysed, within `ON_A_GUESS` of the bar
  and past it, and the same analysed; a made read analysed, its budget the lesser, and
  turned away by the margin; a chain priced at 300,000 rows and at 1,000,000; rule
  14's three cases at an `n` on each side, a block no index holds the keys of, and one
  a conjunct would be left in. The oracles run with every heuristic's field on, and
  `join_oracle`'s generator draws a conjunct that holds a subquery.
- **The second review's cases**: a counted range on a table not analysed that holds
  the first keys (`Counted`, the wider margin), and an index read whole on a table
  analysed (`Guessed`, the margin); a `GROUP BY` of two columns on a table not
  analysed (the wider margin); a lookup in order of more rows than a walk of its
  table would cost, priced without the cap; a block of two conjunct subqueries, one a
  candidate and one not (neither made a join), and two candidates the second undone
  past `held_bytes` (both undone, the block as it was: `CHECK_UNDO`); a made read at a
  statement's top level, outside `EXPLAIN ESTIMATE`, weighed, and the length and
  statistics it reads counted by `note`.
- **Tests of their own** (`tests/in_order.rs`, and `tests/ordered.rs` for one table):
  each rule of section 3 as a table of cases; the cost of section 5 worked by hand
  from the prices; the margin taking and turning away; the budget; the fallback read;
  `note::take` showing the rows read by id stop at the window; the estimate's text.
- **`explain`**, `explain_round` and `support::check_text`: each new line.
- **Script files**, in the folders there are: `joins/order.sqltest` and
  `joins/tail.sqltest`, `select/order-by.sqltest`, `select/union.sqltest`,
  `select/group-by.sqltest`, `subqueries/`, `index/order.sqltest`, and
  `explain/joins.sqltest`, `single.sqltest`, `union.sqltest`, `groups.sqltest`,
  `subqueries.sqltest`. The suite's tables are short, so its plans move little; each
  one a step moves is listed.
- **The deliberate breaks** (step 12): the class left out of rule 5's collation test; a
  run flushed one row early; the budget counted in joined rows; an arm's cut one row
  short; a group ended on the row after; the fallback's ids not passed over; the count
  held taken of the keys left; `existing` leaving a count; a walk of an `ALL` alone let
  into a lookup in order; `ON_A_GUESS` asked of a number read; the same loops' cost
  taken under the cut. Each must fail a test.

## 18. The measurement and the gates

Part seven of `tests/costs.rs` (`sql_costs_part_seven`), run by hand on the laptop
server as the parts before it, on `users` and `orders` at 100,000 and 1,000,000 rows,
analysed and not: each statement as chosen, with the section off, and with the read in
order forced.

- **A**, before gate 1: a join with keys on the first table, at `LIMIT` 1, 10 and 1,000,
  the joined rows spread, at the near end and at the far end of the order (the
  fallback); with a `WHERE` on the other table keeping 1 in 10 and 1 in 1,000; the same
  joins with a conjunct that holds a subquery, at the far end, their loops read whole
  costing 1, 2, 4 and 8 bars (`SAME_LOOPS_TIMES`); an index that holds the first keys,
  runs of 10 and of 10,000, on a table analysed and on one not, where the guess is
  right and where it is wrong (`ON_A_GUESS`); a made read under a captured value, 10
  and 1,000 rows a value, its filter keeping every row and one in a thousand, analysed
  and not; the carry-on at the far end.
- **B**, before gate 2: a lookup in its index's order against the same lookup sorted,
  at 1, 10, 100 and 1,000 rows an outer row, at each length (`OUT_OF_ORDER`); a
  compound of two and of eight arms; a grouping in order, groups of 1, 100 and 10,000
  rows, analysed and not; section 13's five forms at `LIMIT` 1, 10 and 1,000, where an
  index holds the keys and where none does, with an index answering the correlation
  and with none.

**The heuristics.** Each judges a case the estimate cannot price exactly, by a number,
in place of leaving the case out. A number that is new is a starting value, not
measured: its rows of part seven set it, and its gate keeps it, changes it or drops
its rule.

| Heuristic | Section | The case it judges | Number, to start | Set by | Gate |
| --- | --- | --- | --- | --- | --- |
| The same loops, sorted, as a fallback | 6 | A join whose second list cannot be made | `SAME_LOOPS_TIMES`, 2 | A, the far end | 1 |
| A wider margin on a guess | 8, 12 | A run's or a group's length not read | `ON_A_GUESS`, a quarter | A and B, not analysed | 1, 2 |
| A made read weighed by statistics | 9 | Whether its ranges pay read in order | `EXPECTED_TIMES`, 4, as it is | A | 1 |
| A lookup out of id order, by length | 7 | A chain's lookups past the block cache | `OUT_OF_ORDER`, 1 to 300,000 rows, 4 from 1,000,000 | B | 2 |
| Rule 14 by the runs a block may make | 13 | A set against a few runs | `SET_MAKING`, 2, and `MANY_VALUES`, as they are | B | 2 |

Each has a field of its own in `InOrder` (section 14). With it off its section is as
it would be with no heuristic: no join in order where a conjunct holds a subquery; a
run's and a group's length read only; a made read not weighed; a lookup in order
priced as any lookup; rule 14 lifted only for the rule's first case where an index
holds the keys. So a gate can drop a heuristic and keep its section.

**Gate 1** (after step 6): sections 4 to 6 and 8 to 10 on by default or not, each;
`EXPECTED_TIMES` kept for the join or a number of its own; `SAME_LOOPS_TIMES`,
`ON_A_GUESS` and the made read's weighing. **Gate 2** (after step 11): sections 7, 11,
12 and 13, each; `OUT_OF_ORDER`; `ON_A_GUESS` for a grouping; rule 14's `n`. A section
or a heuristic a gate drops stays built behind its switch, and is entered in
`docs/remaining_work.md`.

## 19. Documentation

- `docs/client/sql.md`: the order of the rows and ties (a join, a compound, a
  subquery); what a join reads under keys and a `LIMIT`, and how the loops are chosen
  then; a compound's arms ("nothing of the tail reaches an arm" goes); a grouping with
  a `LIMIT`; the made read; what a statement that failed may give; the five heuristics
  and their numbers (`SAME_LOOPS_TIMES`, `ON_A_GUESS`, `OUT_OF_ORDER`); each new line
  of `EXPLAIN`. `introduction.md` section 4 if a public call changes (none is planned).
- `.claude/rules/sql.md`: the status, `plan/order.rs`, `plan/choose.rs`,
  `plan/join.rs`, `exec/join.rs`, `plan/group.rs`, the `Choices` paragraph, and its
  `paths`.
- `.claude/rules/client-guide.md`: this plan's rules in the `sql` row.
- `AGENTS.md`: the plan in the `sql.md` line, and "Plans not built yet".
- `docs/remaining_work.md`: section 8's stage 7 and each point it names, section 3
  (the assumptions and the gates), and what section 21 leaves.

## 20. Build order

1. **The question.** `order::held`'s rules 5 and 6; `Choices::in_order`; `Costed::whole`,
   `Estimate::whole` and the three cuts that leave it. The numbers of `EXPLAIN
   ESTIMATE` for a join with a held table under a `LIMIT` alone or an `EXISTS` move,
   and are listed. A subquery's estimate is
   one of them, and it feeds the block around it (`estimate::conjunct_cost`, stage 6's
   weighing), so a plan may move too: each that does is listed, and the step stops
   there.
2. **A join in order**, keys on the first table: the pick, the search of section 5, the
   node, `Stream::InOrder`, `order::joined`, the budget and both fallbacks
   (`SAME_LOOPS_TIMES`), `EXPLAIN`, the walks of section 16, `join_oracle`'s sixth
   check.
3. **A made read in order**, for one table and as a join's first step, weighed where
   its table is analysed.
4. **An index that holds the first keys**, for one table and a join, with `ON_A_GUESS`.
5. **Carrying on.**
6. **The measurement, A, and gate 1.**
7. **Keys past the first table**, with `OUT_OF_ORDER`.
8. **A compound's arms.**
9. **A grouping in order**, and the groups read backwards.
10. **Rule 14**, its two cases.
11. **The measurement, B, and gate 2.**
12. **The stack and the deliberate breaks.**
13. **The guide, the rules files and the tidy-up.**

Step 1 rests on nothing. Steps 2 to 5 rest on it, and 3, 4 and 5 on nothing of 2 but
its `Stream::InOrder`. Steps 7 and 10 rest on 2; 8 on 2 and 3 only for what an arm then
reads; 9 on 1. Each of 3, 4, 5, 7, 8, 9 and 10 can be left out alone.

## 21. Later, and not part of this plan

- **An order read with no `LIMIT`**, which waits for a read of an index alone (stage 8,
  "Every column of a row is read").
- **The arms merged**: each arm read in its order and the least row taken, so that the
  compound reads `end` rows in all and holds none. And a plain `UNION`'s arms.
- **A grouping in order**: over a join; descending (the rows of a group then come last
  first, which a shown row and a REAL `sum` see); through an index with columns after
  the keys, where nothing reads the order within a group; a `SELECT DISTINCT` the
  same way.
- **A made read that holds only the first keys**, and one weighed on a table not
  analysed.
- **A join in order whose conjuncts hold a subquery, past `SAME_LOOPS_TIMES`.** It
  needs the two lists of reads to share their conjuncts (a filter as places in one
  list, or a subquery held by an `Arc`, as a row subquery is).
- **A join's fallback carried on**, and its loops sorted within runs past a chain.
- **A `LIMIT` with no sort key**: its loops chosen under the cut (assumption 7).
- **Rule 14 where a conjunct is left holding a subquery**, and where an index holds the
  keys only through an inferred condition; the block's read and its subqueries decided
  together, so that `n` is the rows of the read taken.
- **A heuristic told how ids lie**: `OUT_OF_ORDER` and the ordering read's `by_id`
  price ids as spread, where an index whose order is the ids' reads them as a walk
  does (`docs/remaining_work.md`, "The index is picked by rule, not by cost").
- **A chain through a held table**, its rows held in the keys' order; and a join
  through the order of two indexes (stage 8).
- **Where a lookup's outer rows come in its index's order**, told from rows at random
  (the heuristics plan's gate 2).
- **Ties settled**, an index in descending order, `NULLS FIRST` (the order plan's
  section 19).
- **A read in order under `Block::ordered`**, where the tie does not reach the value.
- **`Known::order` for a plain block**: the order its read gives, known only once the
  read is chosen, for a block around it to read.

## 22. What I checked

**Read:** `AGENTS.md`; `docs/remaining_work.md`, sections 2, 3 in part and 8 whole;
`.claude/rules/sql.md`; `docs/sql-order-limit-plan.md`, sections 4, 8, 9 and 19 and its
assumptions; `docs/sql-heuristics-plan.md` to its section 2, its sections 6 and 16 and
the head of its assumptions and notes; the passages of the conditions, counts,
estimate, proofs, union and subquery joins plans that name stage 7. Of the source,
whole: `plan/order.rs`, `plan/choose.rs`, `plan/group.rs`, `exec/order.rs`,
`exec/join.rs`, `exec/union.rs`, `exec/group.rs`; in part: `plan.rs` (the nodes and the
choices), `plan/conditions.rs` (`picked`, `by_cost`), `plan/index.rs` (to `pointed_of`),
`plan/join.rs` (`read`, `steps`), `plan/block.rs` (`Block`, `read_compound`,
`read_block`, `one`), `plan/estimate.rs` (`Estimate`, `block`, `compound`),
`plan/known.rs` (`Known`, `Row`, `of_block`), `plan/proofs.rs` (`keys`), `plan/sub.rs`
(`marked`), `plan/from.rs` (`mark`), `plan/union.rs` (to `planned`), `exec.rs` (the
reads), `expr/eval.rs` (`compare`, `order`), `expr/aggregate.rs` (`Ordered`), and the
heads of `tests/ordered.rs` and `tests/join_oracle.rs`.

**Ran**, 30 November 2026, the `sql` binary built in release at `847f31e`, on a scratch
database (`users` of `id`, `name`, `age` with an index on `age`; `orders` of `id`,
`user_id`, `at`, `total` with an index on `(user_id, at)`; three rows each), `EXPLAIN`
of fourteen statements, one of them refused (`ORDER BY 2`, a column's position). What the
others showed of today: a join with keys and a `LIMIT` is
`sort` over `join`, its first table scanned; the correlated `ORDER BY o.at DESC LIMIT
1` is a made read of `orders_user`, `ids: sorted`, under a `sort`; a `UNION ALL` with
keys and a `LIMIT` reads each arm with no tail; `GROUP BY age LIMIT 2` scans, and with
`ORDER BY age DESC` sorts; `ORDER BY age, name LIMIT 2` scans and sorts where `ORDER BY
age LIMIT 2` reads `users_age` in its order; a block of one table with keys, a `LIMIT`
and a correlated `EXISTS` keeps the subquery run for each row. And SQLite 3.50.4 (the
Python module's), the three statements of section 15.

**After the review** (30 November 2026). You gave a review of the plan: eight faults
(its section 1) and eight points to tighten (its section 2). I read the code each
names: `plan/index.rs` (`Made`, `instantiate`, the end of `ranges_for`, `look_up`),
`plan/block.rs` (`alike_block`, `existing`, `read_block`'s mark), `plan/numbers.rs`
(`picks`, `OwnRead`), `plan/estimate.rs` (`under_exists`), `plan/sub.rs` (`copy_of`,
the head of `decided`), `plan/proofs.rs` (`ordered_arms`) and `expr.rs` (how a `Bound`
holds a subquery, `nodes`). Every one held, and the plan is changed for each:

- *An `ALL` over no rows is a scan too* (its 1). So is a row set. I first refused the
  three forms outright; reading `shape` and `walk` since, each is the last thing its
  walk takes and `Made::Scan` comes only where the walk takes nothing else, so the
  rule is now exact: a template in the walk that never drops out (section 7, "Never a
  scan"; first written as points on the index's first column, widened by the second
  review's note).
- *`Group::backward` against the grouping in order*, and `alike_block` (its 2):
  section 12.
- *The count `held` gives is of the keys as given* (its 3): section 3, rule 6.
- *`read_block` marks an arm `by_row_id` after its pass* (its 4), and *a constant item
  as an arm's key*, and an `ordered` arm (its 5): section 11.
- *`existing` clears the keys a count is of* (its 6): section 14. The counts go to 0
  and the read keeps its budget and fallback.
- *A subquery in `FROM` cloned into the fallback* (its 7). It is wider than the review
  has it: a conjunct holds its subquery's plan by a `Box`, and `Bound::nodes` counts it
  as one node, so the measure I had would not have seen it either. The fallback holds
  no source, and no second list is made where a conjunct holds a subquery (such a join
  was then not read in order at all; since your note it has the second fallback)
  (sections 6, 16 and 21; assumption 4).
- *A column after a grouping's keys fixed in another collation* (its 8). The same
  fault was in section 3 for any index: I had the scope's fixed columns passed over in
  an index. They drop a key and nothing else (rules 2 and 4).
- Of its section 2: the search run again with the rows that reach the second step
  scaled, `H` of 0 and the clamp (section 5); `under_exists` and `Estimate::whole`
  (section 5, assumption 7); a whole read made by `steps` (section 4); the lookup's
  index named (section 7, assumption 20); the budget alone under `Factor::Measured`
  (section 6); a run held within the window (section 8); the carry-on's window and its
  ids passed over before their rows are read (section 10); rule 14's two tests more
  and where they are asked (section 13); and a grouping that failed past its window
  (sections 12 and 15).

**After your note on heuristics** (30 November 2026). I read `plan/index.rs`'s `shape`,
`walk` and `Template` (what a walk takes, and in what order), and `plan/sub.rs`'s
`rule_takes`, `runs_for`, `indexed_takes` and the head of `many_values` (what `n` is
and where it is read). Five heuristics are written in (section 18), and two things
that are not heuristics changed with them: the set and `ALL` rule became exact, and
rule 14 is lifted outright where the block sorts whatever is done. Of the four I
offered you, the fourth was the exact rule; the made read weighed by statistics and
the lookup priced by the table's length are two I had not offered. No number of the
five is measured: each starting value is named as one where it stands.

**After the second review** (30 November 2026), of the heuristics: five points and a
note. I read `plan/sub.rs`'s `decided` whole for the fourth; the rest I had read
(`conditions::by_cost`'s `in_order` and `whole`, `choose::read_cost`, `index::shape`,
`index::candidates`, `block::one`). All five held:

- *`Word::Guessed` is the wrong flag* (its 1): the read's `Word` is of the rows its
  ranges hold, not of a run's length or a grouping's groups. `ON_A_GUESS` is asked of
  those (sections 8 and 12), and section 12's groups are `estimate::stages`', the
  product of the keys' values, where I had "a tenth of the table's rows".
- *The second fallback with a chain* (its 2): its lookups sorted (section 6).
- *`OUT_OF_ORDER` with no cap at the table's length* (its 3): section 7.
- *A conjunct left behind where a block has several* (its 4): `decided` applies its
  marks one at a time, so the test is before any is applied and again after one is
  undone (section 13).
- *A made read never reaches the weighing* (its 5): `by_cost` answers at once where
  there are no candidates, and a top-level block gives no numbers. The weighing is a
  branch of `picked`, which gathers; a plan then reads what it did not (section 9).
- Its note, that points on the first column also shut out a plain bound there, which
  can never be a scan: the rule is now any template that never drops out (section 7).

**Not checked:** nothing of this plan was compiled or run. Every number in it is by
hand, from the prices in `plan/choose.rs`. I did not read `explain.rs`,
`plan/numbers.rs`' `pick`, `plan/sub.rs`' rule and its costs under a window, or
`exec/subquery.rs`: what sections 13 and 14 say of them is from the rules file and
their callers. Whether a
join's rows are the same in every order but for the two bounds (section 5) is from
`costed_as`, not measured. Whether `Node::Join`'s new field moves a test's cut of a
`Debug` form is left to step 2. I did not look for a row of `sub_sqlite` that a tie
moves.

## Assumptions

**Mine.** Each has its other choice. You confirmed all twenty as written on 30 November
2026, in one answer, given as a review's recommendation of each with its reason, after
the two reviews and the heuristics had changed 4, 7, 8, 9, 10, 15 and 16 and added 20:
each was confirmed in the form it has below. None is open.

1. **One plan for the stage**, its sections built behind switches and kept or dropped at
   two gates. *Other choice:* two plans, one table's reads (sections 8 to 10) and the
   join first, the compound, the grouping and rule 14 after.
   **Confirmed by you as written, 30 November 2026.**
2. **An order is read only with a `LIMIT`.** It answers the open question of
   `docs/remaining_work.md`, section 8, as the order plan's assumption 8 did for one
   table. *Other choice:* without one too, where the rows are few.
   **Confirmed by you as written, 30 November 2026.**
3. **Ties stay unpromised for the new reads**, a scalar subquery's tied value among
   them, and no new read is taken under `Block::ordered`. SQLite 3.50.4 gives a tie as
   its index has it (section 15). *Other choices:* a read in order only where the keys
   are a key of the rows, so that no tie shows; or the made read alone held to that.
   **Confirmed by you as written, 30 November 2026.**
4. **A join's fallback is the cheapest loops sorted**, a second list of reads in the
   plan, which holds no source; and where a conjunct of the block holds a subquery,
   the same loops sorted, by a heuristic: taken where those loops read whole cost no
   more than `SAME_LOOPS_TIMES` (2 to start) bars. *Other choices:* no join read in
   order where a conjunct holds a subquery; or the same loops sorted as the one
   fallback, taken only where they cost no more than the bar (section 6).
   **Changed after the review:** as first written the second list was of steps, their
   sources and every conjunct's subquery copied. **Changed after your note on
   heuristics:** it then read no such join in order, now the first other choice.
   **Confirmed by you as written, 30 November 2026.**
5. **A join is weighed with whatever numbers its estimate has**, guessed ones too.
   *Other choice:* only where the ordering table is counted or analysed.
   **Confirmed by you as written, 30 November 2026.**
6. **The rest of the loops is chosen under the cut.** *Other choice:* the cheapest
   order's, kept.
   **Confirmed by you as written, 30 November 2026.**
7. **Every cut leaves a held table's read whole**: a `LIMIT` with no sort key, a
   compound's and an `EXISTS`'s. The estimate's number changes; such a join's own
   loops do not. *Other choices:* its loops chosen under the cut too, which moves
   plans the suite pins; or only loops in order priced so, the three cuts left as they
   are. **Changed after the review:** as first written, a `LIMIT` alone, and
   `under_exists` not read.
   **Confirmed by you as written, 30 November 2026.**
8. **Keys past the first table are in this plan**, a lookup in its index's order priced
   by the table's length (`OUT_OF_ORDER`, 1 to 300,000 rows and 4 from 1,000,000 to
   start), set at gate 2. *Other choices:* priced as any lookup; or left for later.
   **Changed after your note on heuristics:** it was priced as any lookup.
   **Confirmed by you as written, 30 November 2026.**
9. **A read that holds the first keys, and a grouping in order, fire on a guessed
   length too, by a wider margin** (`ON_A_GUESS`, a quarter of the bar to start); on a
   number read (statistics, or a key of the rows), by the margin. *Other choices:* only
   on numbers read; or on the guess by the same margin. **Changed after your note on
   heuristics:** they fired only on numbers read.
   **Confirmed by you as written, 30 November 2026.**
10. **A made read is weighed where its table is analysed**, against itself sorted, and
    read by the rule where it is not. *Other choice:* never weighed. **Changed after
    your note on heuristics:** it was never weighed.
    **Confirmed by you as written, 30 November 2026.**
11. **A read of one table that gives up carries on.** *Other choice:* left as it is,
    starting again.
    **Confirmed by you as written, 30 November 2026.**
12. **A compound's arms are each cut, and not merged**; only for keys that are bare
    result columns and items that hold no subquery. *Other choice:* the arms merged in
    this plan.
    **Confirmed by you as written, 30 November 2026.**
13. **A grouping is read in order only where it gives today's rows**: one table, an
    index of exactly its keys in the order written, forward. *Other choice:* any index
    that starts with the keys, the row a group shows then following the index.
    **Confirmed by you as written, 30 November 2026.**
14. **The groups are read backwards** for every key descending, by the map alone.
    *Other choice:* left.
    **Confirmed by you as written, 30 November 2026.**
15. **Rule 14 is lifted outright where the block sorts whatever is done, and by the
    runs the block may make where an index holds its keys**, every case of the rule
    asked with those runs; behind its switch, decided at gate 2. *Other choices:* lifted
    for the rule's first case alone where an index holds the keys; or it stays, and is
    entered in `docs/remaining_work.md`. **Changed after your note on heuristics:** it
    was the first other choice.
    **Confirmed by you as written, 30 November 2026.**
16. **Three new numbers, each a heuristic's, each a starting value not measured**
    (`SAME_LOOPS_TIMES`, `ON_A_GUESS`, `OUT_OF_ORDER`), set at the gates from part
    seven; the join's margin and budget are `EXPECTED_TIMES`'s unless gate 1 gives the
    join a number of its own. *Other choice:* no heuristic built until its number is
    measured. **Changed after your note on heuristics:** the plan set no constant.
    **Confirmed by you as written, 30 November 2026.**
17. **The measurement is a part of `tests/costs.rs`**, run by hand on the laptop
    server, as parts two to six are.
    **Confirmed by you as written, 30 November 2026.**
18. **The script cases go in the folders there are**, joins' in `joins/`.
    **Confirmed by you as written, 30 November 2026.**
19. **`Node::Query` gains no field**: what a read of one table holds is in its `Then`.
    *Other choice:* one boxed field on both nodes, the same struct.
    **Confirmed by you as written, 30 November 2026.**
20. **A chain names its lookup's index** (`index::look_up` given `take`), costed and
    read through it. *Other choice:* a chain only where the rule's lookup index holds
    the keys. **Added after the review.**
    **Confirmed by you as written, 30 November 2026.**

## Implementation notes

**Step 1: the question** (30 November 2026). `plan.rs`: `Choices::in_order: Option<InOrder>`,
`InOrder` a struct of section 14's fourteen fields with `ALL` and `NONE`, and
`Choices::in_order()` the one place it is decided (`NONE` in the reference and under an
order, reads or lengths a test gives, unless the test gives it; else `ALL`), passed on
settled by `for_subqueries`. `plan/order.rs`: `held` gives a `Holding` (`count`, the keys'
first run held or dropped, and `descending`, `None` where every one of them is dropped) by
section 3's six rules, over a table whose columns start at `start` in the row the keys
read, and `Facts`, the scope's classes and fixed columns (`known::facts`, read by
`block::one` before it takes the block apart, `Scope::of`'s two lists). `holds`, `access`
and `for_the_order` read every key or none, through `Holding::every`, as before. `conditions::picked`
and `by_cost` take the facts; a write passes none (it has no block). `plan/estimate.rs`:
`Estimate::whole`, and `block` (given the join's `whole`), `compound` and `under_exists` each
cut what is past `once` and `whole`; `Estimate`'s `Debug` form leaves `whole` out where it is
0, so that the forms the tests cut are as they were. `plan/choose.rs`: `Costed::whole` (a held
table's `read_once + filtering + hold`, 0 for the first table, a lookup and a table read
again) and `Costing::whole`, their sum.

Choices the build made: **the scope's classes and fixed columns go with `InOrder::joins`**
(section 14 names no field for section 3; its case is a join's), so that under `NONE`
`held` is the four rules of before; and **`Estimate::whole` is not under a switch**, as
step 1 has it: the numbers move under `NONE` too.

What it moved: nothing the suite pins (1,395 lib tests pass as before). The numbers move
as section 5 says, by hand on a scratch database of three rows a table: `EXPLAIN ESTIMATE
SELECT u.name, o.at FROM users u, orders o WHERE o.total = u.age LIMIT 2` gives `2 rows,
cost 6` where it gave `cost 3`, and a block with an `EXISTS` over such a join `cost 20`
where it gave `10`; no plan of the suite moved through `estimate::conjunct_cost`.

Tests: `in_order` (new): `the_rules_of_held`, a table of 24 cases (rules 1 to 4 as before,
rule 6's counts where rule 1, 3 or 4 fails at a key, rule 2's scope, the review's `WHERE a =
1 ORDER BY a, b, c` on an index of `b` with the proofs off giving 2, rule 5 within one table,
in `nocase` over a `binary` column and through another table's column); `a_key_through_its_class`
(`WHERE a = b ORDER BY b LIMIT 3` read whole through `t_a` in its order, a scan under
`NONE`); `a_key_the_scope_fixes_with_the_proofs_off` (`WHERE b = 3 ORDER BY b, a DESC LIMIT
1` under `Rewrites::Conditions` read backwards through an index of `a`); and
`a_held_tables_read_is_left_whole` (a crossed join's estimate whole, under a `LIMIT` alone
and under `EXISTS`, worked from `HOLD` and `TRY`).

**Step 2: a join in order** (30 November 2026), sections 4 to 6, the keys on the first table.
`plan/ordering.rs` (new): the ways (`best`: for each layout weighed, each table it allows
first, `Problem::firsts`, each index the handle can open that `order::held` says holds every
key, through `numbers::ordering`, the second pick), each weighed (`weighed`: `H` the first
step's rows, `r` the end over the share of the joined rows, the rest ordered by
`Problem::order_from` and costed by `Problem::costed_cut` under the cut, the margin at
`EXPECTED_TIMES` times `r`), the least of those taken, and `SAME_LOOPS_TIMES` (2, not
measured) with `same_loops_within`. `plan/choose.rs`: `Costed::filter` (the first step's
filter's runs), `Cut`, `costed_cut`, `first`, `order_from` and `firsts`. `plan/join.rs`:
`read` hands the decision to `ordered_loops` and the fallback to `fallback_of`, each a
function of its own handing back a box (`Taken`, `KeysHeld`), so that `read`'s frame holds
one slot for each; `steps` became `readings`, which takes the conjuncts and sources by
reference, clones no source (each moved into its step: before, `steps` cloned each, a
subquery in `FROM`'s plan with it), and reads the first table in the way's index's order
(its pick's access, or the index whole with every conjunct at it its filter).
`plan.rs`: `Node::Join::keys_held: Option<Box<KeysHeld>>`, before `estimate` (no test cuts a
join's `Debug` form), `KeysHeld` (`count`, `budget`, `fallback`), `Fallback::Loops { steps:
Vec<Fell>, fills }` and `Fallback::Same`, `Fell` (`source`, a place among the loops' steps,
and `read`). `exec/join.rs`: `View` (a step's source, start, read and whether it is read in
its index's order), `views`, `rows_viewed` (the first step's budget, and whether the loops
gave up), `Stream::InOrder` over `InOrder` (each range's ids in turn, by `index_range` or
`index_range_rev`, each row by id as it comes), and `Loops::in_order`, the read of an index
in its order: in that order, or for the same loops sorted a scan of an index read whole, or
its ranges' ids sorted. `exec/order.rs`: `joined` takes the node's `KeysHeld`;
`loops_in_order` counts the window, and past the budget (`first_budget`: the plan's under
`Factor::Measured`, the first table's length over a test's factor, one row under
`budget::one_row()`) reads the fallback and sorts. `block::existing` sets the count to 0 with
the keys it clears; `node_parts` walks the second list, asserting in a debug build that it
holds no subquery; `explain.rs` writes `gives up after: N rows of <table>, then:` under `join`
and the fallback's steps (no estimate lines) or `the same loops, sorted`.

Choices the build made: **loops in order only under `Reads::Chosen`**, and under an order a
test gives (`Written`, `Given`) only its first table weighed first, its order kept; **with
the margin off the same loops sorted are taken without the heuristic** ("nothing weighed");
**`ordering::WAY`**, a thread's switch for the tests, forces the `k`th way with the margin
off; **the first step's estimate under the cut** reads `r` rows and keeps its kept rows'
share, so that `EXPLAIN ESTIMATE` writes the rows expected; **`known::facts_asked`** reads the
scope's facts only for a block with keys or a grouping and a window.

The stack: on 448 KiB "subquery joins: `EXISTS` nested, each naming the one around it" (15
deep, every level a set) overflowed the run, the loops' frames grown by the views and the
budget; with `views` and `Loops::in_order` functions of their own and the budget packed in
two words it passes. "An alias of a chain of `+` in an `ON`'s chain" overflows on 448 KiB, as
it does at `847f31e` (run in a worktree of it): the known one. Every other shape passes on
448 KiB, and every shape on 512.

What it moved: nothing the suite pins (1,404 lib tests pass), its joins short.

Tests: `in_order`: `a_join_read_in_its_keys_order` (the plan's text whole, its estimate worked
from `SEARCH_BY_LENGTH` and `BY_ID`, 6 rows by id against the sort's rows; factors 0 and
`u64::MAX`, the one-row budget's fallback read, `note::take` each; backwards through an index
of `at`; `NONE` sorted), `the_margin_turns_a_join_away` (and with the margin off taken, the
same rows), `the_same_loops_sorted` (the second fallback, its rows at three budgets; with
`same_loops` off sorted), `a_join_in_order_under_exists` (the count 0 under stage 1's rewrites,
run with the one-row budget). `join_oracle`: the sixth check is a test of its own,
`a_join_in_its_keys_order_gives_what_its_reference_gives` (the file has a check 6 already, the
counts plan's): 400 joins by a generator of its own, keys on an index's first columns of the
first source, a third through an equality from another source, a quarter a key past them, a
quarter a conjunct that holds a subquery; each of three ways forced, at factors 0,
`WALK_FACTOR`, `u64::MAX` and the one-row budget, against the reference's plan (every table
scanned and held, the order written) without the window, by `order_oracle`'s rule of ties: 4,467
runs, 204 statements in order (46 on the same loops), 100 by a second or third way, 602
fallbacks read, every one of the 24 indexes first. Script files: `explain/joins.sqltest`'s
`a-join-in-its-keys-order` and `joins/order.sqltest`'s, a table of 64 users and 640 orders.

**Step 3: a made read in order** (30 November 2026), section 9, for one table and as a join's
first step. `plan.rs`: `Access::Made::budget: Option<u64>`, its `Debug` form leaving it out
where there is none. `plan/index.rs`: `made_fixed` (from the index's first column, each
column an `=` of a constant, a captured value, an outer column or an uncorrelated scalar
subquery gives one point on), `never_scans` (a template other than a set, a row set and an
`ALL`) and `Order::Budget`. `plan/order.rs`: `access` takes `made` (the section's switch) and
reads a made read in its index's order where `held` says the index holds every key under
its fixed columns, sorted where the weighing said so, with its budget where it gave one.
`plan/conditions.rs`: `made_numbers`, before the pick takes the conjuncts (the made read's
index and whether it holds the keys; its numbers, the block's, or gathered where the block
gives none and the choices read statistics; its conjuncts' shares and costs), and
`made_weighed`, after it (its rows by its statistics, or left to the rule; `order::expected`'s
rows within the executor's budget, else sorted; within the margin a budget of
`EXPECTED_TIMES` times them, else sorted; its estimate the read in order's).
`exec/order.rs`: `made_in_order` (its ranges made once; none, no row; a scan, the sort path;
else `in_order` with the lesser of the two budgets, and past it the same ranges sorted).
`plan/ordering.rs`: `First::Made`, a made first table weighed through its own index where
`never_scans` and its index holds the keys, its pick the rule's; `plan/join.rs`'s `readings`
plans it `Access::Made` in that order; `exec/join.rs`'s `Loops::made_in_order` reads the
ranges made for the outer row in hand by `Stream::InOrder`, whose ranges became a `Cow`.
`explain.rs`: `gives up after: N rows, then: its ranges, sorted`.

Choices the build made: **a made read the weighing gives no rows from statistics for** (no
points it holds to, or none analysed) is left to the rule, read in order with the
executor's budget; **its set counted as as many ranges as it holds**, as the estimate takes
one; and **with the made read off, a join's made first table is no way**.

What it moved: one test of the suite, `sub_picking::a_made_read_under_a_tail_a_grouping_and_a_write`,
which pinned the subqueries plan's assumption 18 (never in the index's order): `WHERE a IN
(SELECT x FROM v) ORDER BY a LIMIT 3` is now `made t_a InIndexOrder` (with the section off,
sorted, the same rows), and `DELETE ... WHERE id IN (SELECT x FROM v) ORDER BY id LIMIT 1`
`made t_pkey InIndexOrder`. `partition_tests::local::on_local_threads` failed once in a
full run and passed three times alone: a flake under load, outside the layer.

Tests: `in_order`: `a_made_read_in_its_index_order` (the latest order of each user, backwards
through `orders_user`, 200 rows by id and 200 walked against the sort's 2,200; factors 0 with
the one-row budget and `u64::MAX`), `a_made_read_weighed_by_statistics` (analysed, its budget
of 4 written; on `big`, two users of 1,000 orders, under a filter the guess keeps one in 200
of, sorted, and with the weighing off in order, the same rows; at the top level the length
and statistics it reads, by `note`, one each more than with the weighing off) and
`a_join_whose_first_step_is_a_made_read` (a correlated subquery that is a join read in
order, with the margin off, its rows at the one-row budget; a set alone in its walk, no
read in order).

**Step 4: an index that holds the first keys** (30 November 2026), section 8, for one table
and a join, with `ON_A_GUESS`. `plan.rs`: `Then::held`. `plan/order.rs`: `Holding::columns`
(the index's first columns the held keys cover with its fixed ones), `holds_first`,
`ON_A_GUESS` (a quarter, not measured) and `run_length` (one row where the columns are a key
of the table's rows, a unique index of NOT NULL columns among them; the rows a value of them
by the statistics; else `ROWS_A_VALUE`, no more than the table); `access` reads in the
index's order a pick whose `Then` holds as many keys as `held` gives. `plan/conditions.rs`:
`by_cost` weighs, beside each candidate and each index read whole that holds every key, each
that holds the first keys (`Weighed::InOrder::held`): its rows expected and one run more,
within the executor's budget, within the margin where the run's length was read and else,
with the heuristic, `ON_A_GUESS` times the bar; `whole_runs` the same for a read no index
takes a conjunct of, against the scan; `WholeRuns::picked` makes its pick, its fallback the
same index's ids sorted. `plan/ordering.rs`: a way may hold the first keys (`First::Index`
carries its `Holding`), its rows expected one run more of the first table, its margin the
wider on a guessed run; `Way::held` is `KeysHeld::count`. `exec/order.rs`: `Runs`, each run
of rows equal in the keys held kept in a `Held` of the rows the window still wants, sorted
and given when the next run begins, the read stopped once the window is full; `in_runs` for
one table, and `loops_in_order` for a join. `block::existing` sets a `Then`'s `held` to 0 with
the keys it clears. `explain.rs`: `in order: the first K of M keys` under the `sort` line.

Choices the build made: **a read no index takes a conjunct of is weighed too**
(`whole_runs`): section 8's own example, `ORDER BY age, name LIMIT 10` on an index of `age`
and no `WHERE`, reaches no `by_cost`, which answers the rule where there is no candidate;
it is weighed against the scan as `by_cost` weighs a holding candidate, where the choices pick
by cost and read numbers. **With the margin off, one table's first read that holds the first
keys is taken whatever it costs**, as a join's way is, so that the tests can force it.

What it moved: nothing the suite pins (1,410 lib tests pass). `order_oracle` gained the forced
runs, and with them a rule: a read that holds the first keys may give rows where every
reading fails (a key that fails on a row it never reaches), section 15's third exception,
counted (8 of 800 statements) and not compared.

Tests: `in_order`: `an_index_that_holds_the_first_keys` (on 8,000 rows, runs of 4: guessed,
past `ON_A_GUESS`, sorted; analysed, in order, its text whole, 5 rows by id, its rows at three
budgets; with the section off sorted; a candidate `a > 100` holding the first key, `DESC`; on
20,000 rows a guessed run taken by the wider margin, and with the heuristic off sorted),
`the_first_keys_past_a_fixed_one` (the review's case in its shape: the scope fixes `c`, the
proofs off, `keyed_b` holds 2 of 3 keys against `keyed_c`'s range; under `EXISTS` the count
0, run) and `a_join_that_holds_the_first_keys` (`users_pkey` holding `u.id` of `u.id,
o.total`, each user's orders a run of joined rows, at three budgets). `order_oracle`: every
statement with keys and a window planned with the margin off, run where it holds the first
keys (251 of them) at factors 0 and `u64::MAX` and under the one-row budget, by its rule of
ties.

**Step 5: carrying on** (30 November 2026), section 10. `plan.rs`: `Access::Index::carry` and
`Access::Made::carry`, set by `order::access` on a read in an index's order where the
section is on (`InOrder::carried`); the `Debug` form leaves the flag out, so that the forms
the tests cut stand. `exec.rs`: `read_passing` (a scan's rows, and an index's ids as they are
gathered, passed over where given) and `read_index`'s `passed`. `exec/order.rs`: `in_order`
gives `GaveUp` (the rows it took, how many it kept, the ids it read) where it gives up;
`in_runs` the same, its ids those read before the run in hand began (`Runs::begins`,
`in_hand`, `given`); `carried_on` reads the fallback for what is left of the window, passing
over those ids, the rows taken first; `rows` and `made_in_order` carry on where the access
says.

Choices the build made: **the flag in the access** (the plan names the switch and not where
the executor reads it): a read in order the rule picked has no `Then` to hold it, and every
read in order of one table gives up, the rule's after `n / factor` rows; and **a join's
fallback starts again**, as section 10 has it (its joined rows carry no id).

What it moved: one test of the suite, `held::the_budget`, whose last read (`k IN (8, 9, 40,
41) AND f = 0 ORDER BY k LIMIT 1` at a factor of 30) read three rows by id and then the four
ids gathered walked, rows 8 to 41 (3 by id, 34 walked); it now passes over the three and
reads the one left by id (4, 0). The `Debug` form first wrote `carry: true` on every read in
order, which ten tests cut; it is left out.

Tests: `in_order::a_read_that_gives_up_carries_on` (on `big`, analysed, three statements, one
that holds every key backwards under a filter, one that holds the first keys, one with no
`WHERE`, each with an offset, at the default and with the margin off, at factor 0 with the
one-row budget, `u64::MAX` and the table's factor with it, against the sort; the run in hand
read again, nothing passed over, 8,001 rows by id at a factor of 0 either way; a read the rule
picked, its fallback its own range sorted, 400 by id carried on where it read 401 starting
again; an offset past the rows kept). `order_oracle` runs every statement with keys and a
window with the margin off at factors 0 and `u64::MAX` and under the one-row budget, the
carry-on with it.

**Before step 6: what the advisor's review of steps 1 to 5 found** (30 November 2026). Fixed:
`whole_runs` returned a read that holds the first keys where an index held every key,
before `order::access` reached `for_the_order` (now `None` there); a block of one table that
is `ordered` now reads with `InOrder::NONE` (`block::read_own`), so that none of the plan's
reads is taken under it (section 15); part seven's `orders` gained indexes on `far`, `d10`
and `d1000`, so that their shares are counted or analysed and only their place in the order
is against the read. Tests added: `in_order::the_cases_of_the_reviews` (an index of `(a)`
never weighed against `(a, b)`, which holds every key; an `ALL` over no rows alone in a
made first step's walk, no read in order, and after a point, in order; a join in order
whose `FROM` holds a subquery, its plan held once; a counted range on a table not
analysed, the wider margin turning it away, analysed taken) and the script case
`explain/subqueries.sqltest`'s `a-made-read-in-order`. Owed, not built before gate 1:
`sub_oracle` draws no `ORDER BY` in a subquery, so it meets no made read in order (section
17); the same loops past `SAME_LOOPS_TIMES` with the heuristic on, sorted, has no case of
its own (a shape the margin takes whose same loops cost past two bars was not found); the
1, 2, 4 and 8 bars of part seven's subquery joins were not built as a ladder (below).
`depth` passes every shape but the known one ten times on 448 KiB.

**Step 6: the measurement, part seven A** (30 November 2026). `tests/costs.rs`'
`sql_costs_part_seven`, ignored, run by hand on the laptop server in a release build
(`~/db_work/db-ordered`, a copy of the working tree): `SQL_COSTS_DIR=<dir> cargo test
--release -p db --lib sql_costs_part_seven -- --ignored --nocapture`, `SQL_COSTS_ROWS`
(default `100000,1000000`, the orders), `SQL_COSTS_ONLY` (`guessed`, `analysed`). Its tables
(`load_seven`): `users` of `n / 100` rows; `orders` of `n`, 100 a user spread over the table,
`far` 1 for the last hundredth of the users, `d10` and `d1000` 0 one time in 10 and in 1,000,
an index on `(user_id, at)`, `at`, `far`, `d10`, `d1000`; `runs` of `n`, `r10` and `r10k` in
runs of 10 and 10,000, `x` a shuffle; `made` of `n`, `g10` and `g1000` of 10 and 1,000 rows a
value, an index on each with `at`. Each statement as chosen, with its section or heuristic
off, forced (the margin off), and with the plan off, three rounds, the least in rows walked
(a row walked 0.48 to 0.71 µs). Results: `~/db_work/results/sql_costs_seven.txt`.

| Statement | 100,000 guessed | 100,000 analysed | 1,000,000 guessed | 1,000,000 analysed |
| --- | --- | --- | --- | --- |
| Join, near, `LIMIT 1`: chosen / plan off | 496 / 4,935,915 | 458 / 5,238,808 | 474 / 48,676,431 | 511 / 49,290,007 |
| Join, near, `LIMIT 10` | 935 / 4,957,220 | 1,400 / 5,323,184 (forced 996) | 885 / 48,697,656 | 1,282 / 49,241,957 (forced 968) |
| Join, near, `LIMIT 1000` | 49,936 / 4,790,680 | 54,366 / 5,366,906 | 48,600 / 49,449,517 | 47,020 / 48,917,886 |
| Join, the far end (`far = 1`) | 94,443 sorted (forced 2,014,185) | 99,672 sorted (forced 323,860) | 2,809,443 in order / 923,906 | 1,098,175 in order / 909,442 |
| Join, `d10 = 0` | 1,193 / 568,268 | 1,165 / 553,281 | 1,126 / 5,753,319 | 922 / 5,946,717 |
| Join, `d1000 = 0` | 10,055 sorted (forced 5,479) | 10,559 sorted (forced 5,992) | 441,826 sorted (forced 269,191) | 420,495 sorted (forced 272,716) |
| Join with a subquery, near | 1,111 / 4,949,901 | 1,596 / 5,421,256 | 1,377 / 99,336,761 | 1,475 / 102,007,406 |
| Join with a subquery, the far end | 97,458 sorted (forced 737,484) | 99,722 sorted (forced 495,928) | 968,625 sorted (forced 52,402,004) | 926,449 sorted (forced 45,269,002) |
| First keys, runs of 10 | 1,258 / 116,127 | 1,238 / 119,636 | 1,213 / 1,147,136 | 1,128 / 1,131,603 |
| First keys, runs of 10,000 | 127,744 in order / 117,248 | 121,422 sorted (forced 205,964) | 1,376,737 in order / 1,156,679 | 1,144,199 sorted (forced 449,013) |
| Made read, 10 a value | 13,171 / 60,234 | 14,637 / 64,728 | 14,305 / 59,169 | 13,666 / 55,449 |
| Made read, 10 a value, 1 in 1,000 kept | 61,537 / 60,053 | 69,763 / 64,886 | 60,860 / 58,618 | 56,783 / 56,270 |
| Made read, 1,000 a value | 14,093 / 4,724,957 | 14,430 / 5,037,656 | 15,447 / 28,916,721 | 12,918 / 28,525,853 |
| Made read, 1,000 a value, 1 in 1,000 kept | 4,769,624 / 4,691,418 | 5,150,715 / 5,071,832 | 30,956,402 / 30,566,639 | 25,208,415 / 26,160,724 |
| Carry-on, the far end: carried / started again | 50,448 / 50,226 | 51,422 / 50,738 | 429,753 / 426,870 | 407,692 / 406,665 |

Read off the runs:

- **A join in order** near the start of its order reads 500 to 1,500 rows walked where the
  sort reads 5 to 49 million: 3,500 to 100,000 times less, `LIMIT 1000` 100 to 1,000 times,
  as chosen within 1.4 of forced. Under `d10 = 0` 500 to 6,400 times less.
- **The far end**: the margin turns it away at 100,000 rows; at 1,000,000 it is taken and
  gives up, 3.06 times the sort not analysed and 1.21 analysed. The budget's 400 users'
  lookups cost about 4,700 rows walked each where the estimate prices a row of a lookup at
  `BY_LENGTH`'s 90: past the block cache a row at random costs 470 to 720 (the heuristics
  plan's part five), which its gate 2 reversed for lookups. So the worst case was the
  budget's work at about twice the sort, and then the sort.
- **`d1000`**: the margin turns away a read in order that is 1.5 to 1.8 times faster, its
  lookups and rows by id cheaper than priced (in cache at 100,000 rows; at 1,000,000 one
  user's orders a hundredth of the table apart).
- **A conjunct that holds a subquery**: the same loops sorted as the fallback, near the
  start 3,000 to 86,000 times less than the sort; at the far end not taken (chosen within 2%
  of the sort), forced 5 to 55 times the sort. The ladder of 1, 2, 4 and 8 bars was not
  built: `SAME_LOOPS_TIMES` is not measured.
- **The first keys held**: runs of 10, guessed (the guess right), taken by `ON_A_GUESS`, 100
  to 1,000 times less than the sort; runs of 10,000 guessed (the guess wrong) taken and
  giving up, 1.09 times the sort at 100,000 rows and 1.19 at 1,000,000; analysed, turned away
  by the margin, where forced is 1.7 times dearer at 100,000 rows and 2.55 times cheaper at
  1,000,000 (one run's 10,000 ids lie side by side, so their rows by id cost a walk's, not 90
  each).
- **A made read**: 4 times less at 10 rows a value, 350 to 2,200 times at 1,000; under a
  filter that keeps one in 1,000 within 1.17 of the sort either way, the weighing (analysed:
  `gives up after: 4000 rows`) and without it.
- **The carry-on**: within 1% either way: the budget's rows are a few hundredths of what the
  fallback reads.

**Gate 1, put to you on 30 November 2026**, each with its numbers above and its other
choices:

1. **Sections 4 to 6, a join in its keys' order, on by default**, `EXPECTED_TIMES` (4) its
   margin and budget. *Other choices:* its own number, 2 (the far end's waste at 1,000,000
   rows about halved, `d1000` turned away all the same); off.
2. **`SAME_LOOPS_TIMES` kept at 2, the heuristic on**, unmeasured as a ladder. *Other
   choices:* 1; the heuristic off (no join in order where a conjunct holds a subquery,
   losing the near case's 86,000 times).
3. **Section 8 on, `ON_A_GUESS` kept at a quarter.** *Other choices:* a half (more guessed
   runs taken); the guess never taken (`guesses` off: runs of 10 not analysed sorted, 1,000
   times dearer).
4. **Section 9 on, the made read's weighing on.** *Other choices:* the weighing off (the rule
   in order wherever the index holds the keys, within 1.17 of the sort at worst here);
   section 9 off.
5. **Section 10 on.** *Other choice:* off; it saved nothing measurable here and costs
   nothing measurable.
6. **Found, not in the plan: a lookup of loops in order priced as a row at random** (the
   probe's price past the block cache), so that the far end's budget is priced as it
   costs. *Other choice:* left in `docs/remaining_work.md`.
7. **Found, not in the plan: rows by id in an index's order priced by how its ids lie**
   (runs of 10,000 2.55 times cheaper in order than priced; `d1000` 1.5 to 1.8), the plan's
   section 21 "A heuristic told how ids lie". *Other choice:* left in
   `docs/remaining_work.md`, as section 21 has it.
8. **The build's choices kept**: `whole_runs` (a read no index takes a conjunct of weighed
   against the scan), the `carry` flag in the access, the scope's facts with `joins`.
   *Other choices:* each undone.

**Gate 1, decided by you on 30 November 2026**, each put with its numbers and other choices,
four at a time:

1. **Sections 4 to 6 on by default**, `EXPECTED_TIMES` (4) the join's margin and budget.
2. **`SAME_LOOPS_TIMES` kept at 2, the heuristic on**, its number a starting value, not
   measured as a ladder.
3. **Section 8 on, `ON_A_GUESS` kept at a quarter.**
4. **Section 9 on, the made read's weighing on.**
5. **Section 10 on.**
6. **A lookup of loops in order priced as a row at random: left for later**, entered in
   `docs/remaining_work.md`, section 8, "Joins".
7. **Rows by id priced by how an index's ids lie: left for later**, as section 21 has it,
   entered in `docs/remaining_work.md`, section 8, "One table: the index and the rows", with
   the gate's numbers.
8. **The build's choices kept**: `whole_runs`, the `carry` flag in the access, and the scope's
   facts with `InOrder::joins`.

**Step 7: keys past the first table** (30 November 2026), section 7, behind
`InOrder::chains`, priced by `OUT_OF_ORDER` where `InOrder::out_of_order`. `index.rs`:
`look_up` gains `take` and `best` `only`, so that a chain's lookup is the index that holds
its keys where it too takes an outer value. `plan/choose.rs`: `OUT_OF_ORDER` (1 up to
300,000 rows, 4 from 1,000,000), `Problem::chains` and `Problem::chain`; `step` makes a
link a lookup through its index, priced, where the flag says, `search * ranges + by_id(n) *
OUT_OF_ORDER.at(n) * rows` with no cap at the length; `order_from` takes a prefix, the first
table and the chain's links each at its place. `plan/order.rs`: `is_key`. `plan/ordering.rs`:
`Link`, `chain_of`, `Way::chain`; `best` weighs a chain beside each index that holds the
first keys, where the loops' order is the chooser's, `weighed` its prefix and links; the
ways ranked by `Rank`, the keys a way leaves last. `plan.rs`: `Reading::Lookup::ids`, its
`Debug` form by hand, leaving sorted ids out. `plan/join.rs`: `InOrderAt` into `readings`,
each link looked up through its index, its ids in that index's order; `ordered_loops`'
problem chains the links unpriced, so that the same loops' heuristic prices them sorted.
`exec/join.rs`: `View::of` takes a lookup in order as in order, and `Loops::cursor` reads it
by `Stream::InOrder` (sorted under the same loops' fallback, whose views are not in order).
`explain.rs`: a lookup in order writes `ids: index order` or `ids: reverse index order`
under its index line; a sorted lookup writes nothing, as before.

Choices the build made:

- **What is a key**: `order::is_key` takes a unique index of the table whose every column is
  NOT NULL and among the first index columns the read holds (the keys held and the columns
  fixed before them), the rule `known.rs` has for a unique set of a table, rather than
  `Scope::sets`, which the plan names: the sets a chain needs are a table's own. A column
  has one collation, its index's too, so "each in its own collation" holds by the schema.
- **The next table**: the first of the first segment's run, in the order written, that may
  be placed there (a `CROSS JOIN`'s after its run's earlier ones), looked up over the
  conjuncts that wait for nothing, stand in no group's `ON` and read it and the tables placed
  alone; through the first of its indexes in the schema's order that `look_up` takes with an
  outer value, never makes a scan and holds the next keys. A chain that does not reach every
  key is no way; the read that holds the first keys (section 8) stands beside it.
- **Only under the chooser's order**: no chain where a test gives the loops.
- **The margin off**: a chain ranks before the read of the same index that holds the first
  keys, so that the first way holds every key it can (`Rank`'s last place, the keys a way
  does not hold).

Tests: `in_order::a_chain_past_the_first_table` (`customers`, `code` NOT NULL and unique:
`ORDER BY c.code, o.at LIMIT 5` as a chain, its estimate worked by hand, one customer and
five orders read by id, its rows the sort's at the three factors and under the one-row
budget; each link its own direction, `c.code DESC, o.at`; a conjunct that holds a subquery,
the same loops sorted as the fallback, the chain's lookup sorted in them; `c.name`, not a
key, no chain; the section off, no chain), `a_chain_priced_by_the_tables_length` (lengths
given, priced by `Tuning::ALL`: at 300,000 rows of `orders` the heuristic changes nothing,
at 1,000,000 it turns the chain away for the read that holds the first key, off the chain
stays), `a_chains_lookup_is_not_capped` (the second review's: a chain's ten rows by id in a
table of 400 priced past a walk of it, where `read_cost` caps the same read sorted).
`join_oracle`'s sixth check gains a third generator, one time in three keys past a unique
column (`s0.id`, NOT NULL in that check's tables, then a later source's column after the
first of one of its indexes, equal to the first source's): 95 of its plans hold a chain, each
against the reference. Script files: `explain/joins.sqltest` and `joins/order.sqltest`,
`a-chain-past-the-first-table` (setup `chain`).

What it moved: no plan of the suite. `OUT_OF_ORDER` is a starting value; part seven B
(step 11) times a lookup in order against the same lookup sorted.

**Step 8: a compound's arms** (30 November 2026), section 11, behind `InOrder::arms`.
`plan/union.rs`: `tails`, not inlined, called by `block::read_compound` after
`proofs::compound` and `proofs::ordered_arms`: where every arm is appended (`once` 0),
none is `ordered` and none has a tail of its own, the compound has keys and a window, each
key is a bare result column (`Bound::Column`), and in every arm the items at the keys'
columns hold no subquery and are within `MERGE_NODES` and `MERGE_HEIGHT` (measured before
anything is cloned), each arm is given those items as its keys, in the compound's
collations and directions, an item that is a constant (`Bound::is_const`) left out, and the
window of no offset and the compound's end. `block::read_block` marks an arm `by_row_id`
only where it has no sort key after its pass. Nothing else changed: an arm is then a block
with a tail as any other, its pass, its read and its `EXPLAIN` lines its own, and
`exec/union.rs` sorts what the arms give as before.

Choices the build made: **an arm with a tail of its own** (none can be written: an arm is a
bare `SELECT`) is left as it is, the compound given no tails; **the window's end** is the
compound's `offset + count`, saturating.

Tests: `in_order::a_compounds_tail_carried_into_its_arms` (on `big` and `wide`: `ORDER BY k
DESC LIMIT 3` over `UNION ALL`, each arm read backwards through its index, three rows by id
each where the plan off walks both tables whole, the same rows at the test's factors and
under the one-row budget; a key whose item is a constant left out of an arm; every key a
constant, the window alone, three rows walked an arm; no tail under a plain `UNION`, a key
that is an expression, in `FROM` of a `SELECT DISTINCT` (an `ordered` compound), under
`EXISTS`, and with the section off). `union_oracle`: where check 2's plan gives an arm a
tail (`has_tails`), its rows and check 4's are held by the rule of ties (`by_ties`), and
the compound planned with `arms` off gives the reference's rows exactly; 19 of its 223
compounds that ran were given tails (all its rows exact as it happens, 38 rows tied with
one outside the window). Script files: `explain/union.sqltest` and `select/union.sqltest`,
`a-tail-carried-into-the-arms`; `select/union.sqltest`'s `the-window`, whose second
statement is now given tails, gives its rows as before.

What it moved: no plan of the suite (its compounds have a plain `UNION` or no window, but
`the-window`'s, whose rows it pins and not its plan).

**Step 9: a grouping in order** (30 November 2026), section 12, behind `InOrder::groups`.
`plan.rs`: `Group::backward`, its `Debug` form by hand, leaving it out where it is not set.
`proofs::keys` takes the switch: keys left that are every key of the `GROUP BY` (a constant
passed over), in order and all descending, are dropped and `backward` set; `alike_block`
compares it. `block::one`: `grouped_keys` (a `GROUP BY`, a window, no sort key left, no
`SELECT DISTINCT`, not backward, every key a bare column of the source) gives
`conditions::picked` a new last argument, `Groups`; a read taken becomes an
`Access::Index` in the index's order with its `Then`. `conditions.rs`: `Groups`,
`GroupsRead`, `group_holders` (every key held forward under the columns the ranges fix,
every column after them fixed), `groups_weighed`, `groups_read` (the weighing) and
`by_groups` (no index takes a conjunct: the indexes read whole against the scan); where an
index takes one, `by_cost` weighs it after its pick, by the ranges counted (`Of::groups`,
its holders counted among the reads to weigh, so that the numbers are read).
`exec/group.rs`: `groups_in_order` (a group ended at the first row of the next, its
`HAVING` evaluated, the read stopped at the window's end; past the budget, rows read before
the filter, `None`), `mapped` (the map, backwards where set, and the `HAVING`), the map's
gathering shared (`Gathered::begun`, `take`, `ended`, `arguments`). `explain.rs`: `group by
..., last first`.

Choices the build made:

- **A group's length**: one row, of a key of the rows (`order::is_key` of the columns the
  read covers); else, the table analysed, the rows a value of the columns the read covers,
  times the share its filter keeps (built first as a count of groups, capped at the rows
  kept, which under a narrow range gave a group one row and its budget too few: changed
  after the advisor's review before step 11); else the rows kept over the product of the
  keys' values, the guess, under `ON_A_GUESS`.
- **The rows expected**: the groups wanted over the share the `HAVING` keeps, times the
  rows a group, and one row more, the first of the next group, which ends the last.
- **The bar and the fallback**: the cheapest candidate read sorted; where no index takes a
  conjunct, the scan, and the fallback the same index read whole, its ids sorted, a scan's
  worth (as `whole_runs` has it). A made read is never weighed.
- **The budget** counts rows read before the filter, as one table's read in order does,
  beside the executor's own, `n / factor` by id.
- **Where it is weighed**: by `by_cost` where an index takes a conjunct, so that the ranges
  counted are its numbers and nothing is counted twice; by `by_groups` where none does; one
  weighing (`groups_read`) for both.

Tests: `in_order::a_grouping_read_in_its_keys_order` (on `big`: not analysed, turned away by
`ON_A_GUESS`, taken with the margin off; analysed, `GROUP BY a LIMIT 3` reads 13 rows by id
where the map reads 8,000, its plan pinned, the map's rows at the test's factors and under
the one-row budget; a `HAVING`, and a range of the `WHERE` with an offset; an index with a
column after the keys never read so; the groups read backwards against the sort; a `sum`
outside `i64` in a group past the window, which the map fails on, not ended; the review's
column fixed only in another collation, the map). `group_oracle`: a new test,
`a_grouping_in_its_keys_order_gives_what_the_map_gives`, statements of its own generator
keyed on an index's columns with a window (299 statements, 143 read in order, 715 runs,
each exactly the map's rows, 3 where the map failed; 91 read backwards, exactly the sort's);
the main test counts the scans with the proofs read backwards (3). Script files:
`explain/groups.sqltest` and `select/group-by.sqltest`, `a-grouping-in-its-keys-order`
(setup `runs`, 4,096 rows, analysed).

What it moved: three pinned plans, each an `ORDER BY` of a grouping's one key descending,
now `group by ..., last first` with no sort: `explain::groups_and_distinct`,
`sqltests/explain/groups.sqltest`'s `groups`, and `proofs::sort_keys_that_order_nothing`'s
case `GROUP BY age ORDER BY age DESC`, moved from the cases not proved to those proved (a
case of two keys, the first alone descending, in its place). No rows moved.

The stack: with steps 7 to 9, `depth`'s "subquery joins: EXISTS nested, each naming the one
around it (15)" overflowed 448 KiB in its run (its sets are groupings, so `group::query`
sits under every level, and a join's `Loops::cursor` too). The grouping's work moved into
`group::grouped`, not inlined (the read in order, its fallback's access and input), and a
lookup's stream into `Loops::looked_up`, not inlined; every shape but the known one then
passes three runs on 448 KiB.

**Step 10: rule 14** (30 November 2026), section 13, behind `InOrder::sorted_blocks` (the
rule lifted) and `InOrder::runs_expected` (the heuristic). `plan/sub.rs`: `rule_14`;
`marked` marks a block rule 14 is of where `sorted_blocks` is on; `runs_in_order`, not
inlined, the rows a read in the keys' order may read (`EXPECTED_TIMES` times
`order::expected`'s rows, no more than the ranges hold, the least of the reads that hold
every key within the executor's budget, over the block's numbers gathered there), `None`
where the block sorts whatever is done; `takes_with`, the rule's test (`rule_takes`, then
`indexed_takes` or `many_values`) asked with that `n` where there is one, a candidate the
rule keeps outright made only where `n` is at least `SET_MAKING`, for an `EXISTS` and a `NOT
EXISTS` times the rows a run is estimated to find (the subquery's plan's estimate, at least
one); `every_conjunct`, the test before any set is applied (each conjunct holding a subquery
a marked candidate, made of a copy of its mark's copy, that the rule keeps); `undo_every`;
`decided`: where an index holds the keys, the test (with the heuristic every case asked
with `n`, `Asked::InOrder`; without it the rule's first case alone, `Asked::FirstCase`, a set
made where no index answers the correlation and nothing weighed by statistics, as section
18 has it: built first as nothing made, changed after the advisor's review before step 11),
and a conjunct's candidate not made after all, or its set undone, every conjunct's set
applied before it undone too, the last first, its notes put back, and nothing more made.

Choices the build made:

- **A read past the executor's budget sorts**: an index that holds the keys but whose read
  in order would pass `n / factor` rows by id is no case 2; the block is taken as one that
  sorts, and lifted outright.
- **The holds** of a candidate are the guess's (the shares of the conjuncts its ranges
  answer), not counted: `sub::decided` runs before the block's read, and counting there
  would count again what the read counts.
- **An item's subquery** is weighed with `n` and made or not alone, as the plan has it; the
  marks stand conjuncts first, so an item is never made before every conjunct is.

Tests: `in_order::rule_14_lifted` (on `p`, 2,000 rows, and `q`, 1,000: a block that sorts
whatever, lifted outright, its `IN` made a join; an `EXISTS` under an index that holds the
keys at `LIMIT 5`, `n` 40 past twice the ten rows a run finds, made, and at `LIMIT 1`, `n`
8, not; with `runs_expected` off, the rule's first case, both; a conjunct that would be left
holding a subquery, none made; two candidates, the second's set past the bound on a held
table, both undone, `CHECK_UNDO`; each statement's rows those of the rule as it was, by the
rule of ties, its keys tying). `sub_joins::what_turns_a_subquery_away`: its rule 14 case
kept with `sorted_blocks` off. `subjoin_oracle`: a test of its own,
`section_13s_blocks_give_the_references_rows`, a block of `k1` alone with keys that order
every row and a window, one or two subqueries of its forms, as chosen at three factors, the
table's and under the one-row budget, the rule as it was and the heuristic off, each the
reference's sequence (200 statements, 32 made joins); its tables are short, so the block
sorts whatever is done there, and `rule_14_lifted` holds the other case.

What it moved: that one case of `sub_joins` (`ORDER BY u.id LIMIT 2` over `EXISTS`, now
made a join, a sort of its few rows); no other plan of the suite.

**Before step 11: the advisor's review of steps 7 to 10** (30 November 2026). Part seven B
as first written could not set `OUT_OF_ORDER`: `lines.at` was the id, so a key's rows in
`(k, at)` order were in id order, and `LIMIT 10` let the chain read 10 rows where the
lookup sorted read all; its groupings were all side by side, and every rule-14 form
correlated on a key. Fixed in B before it ran (below). Two changes to the build, recorded
under steps 9 and 10: a group's length from statistics, and `runs_expected` off as the
rule's first case. Tests added: `in_order::a_chain_of_two_links` (`cc`, `oo`, `ii`: one
customer, three orders, four items by id, every link in its index's order) and
`in_order::a_grouping_of_two_keys_on_a_guess` (`GROUP BY a, b` not analysed, taken by
`ON_A_GUESS`, never with the heuristic off). Owed then, both added at step 12: `sub_oracle`
meeting a made read in order, and the same loops past `SAME_LOOPS_TIMES`.

**Step 11: the measurement, part seven B** (30 November 2026). `tests/costs.rs`:
`load_seven_b`, `seven_b`, `TableSeven`; `sql_costs_part_seven` runs A, B or both
(`SQL_COSTS_SEVEN`) and B's groups (`SQL_COSTS_B`: `chains`, `arms`, `groups`, `rule14`).
Its tables: `lines` of `n` rows, keys `k1` to `k1000` of 1 to 1,000 rows each spread, `at` a
shuffle of the ids, an index on each key with `at` and on `at`; `c1` to `c1000`, each key's
table, `code` a shuffle, NOT NULL and unique; `grouped`, groups of 1, 100 and 10,000 rows
side by side and of 100 and 10,000 spread; `outer_t` and `inner_t` of `n / 10`, `s` indexed
and `u` not, `r` indexed and `q` not, `k` two rows a value. Statements: the chain at 1, 10,
100 and 1,000 rows an outer row under a window of 10,000 rows (whole outer rows), as chosen,
with the chain off, `OUT_OF_ORDER` off, the lookups sorted forced (the chain off, the margin
off), forced, and the plan off; a compound of 2 and of 8 arms, `ORDER BY k LIMIT 10`; the
five groupings `LIMIT 10`; section 13's five forms and an `EXISTS` on no key, at `LIMIT` 1,
10 and 1,000, keys `s` and `u`, correlated by `r` and `q`, as chosen, the rule as it was, its
heuristic off, forced and the plan off. Run on the laptop server, release build, at 100,000
and 1,000,000 rows, not analysed and analysed: `~/db_work/results/sql_costs_seven_b.txt`
(finished 1 December 2026, 01:32). At 1,000,000 rows rule 14 was left out (its forced ways
past the cutoff took most of the 100,000 rows' 3½ hours): the run was stopped at its first
statement there and started again with `SQL_COSTS_B=chains,arms,groups`. In rows walked (a
row walked some 0.58 µs), the least of three runs, a way past 20 s run once; "x" is against
the fastest way of the statement.

**Chains** (`LIMIT 10000`, whole outer rows). The way chosen, against the fastest:

| Rows an outer row | 100,000, not analysed | 100,000, analysed | 1,000,000, not analysed | 1,000,000, analysed |
| --- | --- | --- | --- | --- |
| 1 | chain, x1.01 | chain, x1.00 | first key, lookups sorted, x1.40 (the chain x1.00) | first key, lookups sorted, x1.44 |
| 10 | chain, x1.00 | chain, x1.00 | first key, lookups sorted, x1.12 | first key, lookups sorted, x1.00 |
| 100 | sorted, x9.74 | chain, x1.00 | first key, lookups sorted, x1.00 | first key, lookups sorted, x1.14 |
| 1,000 | sorted, x9.85 | lookups sorted, x1.00 | sorted, x92 | first key, lookups sorted, x1.04 |

The plan off (the whole join sorted) is 3 to 12 times the chain wherever it runs. The misses
not analysed are the bar's: the loops sorted are estimated at the guess's 10 rows a value
(716,000 and 1,031,000 rows walked) where they hold 100 and 1,000 (4.3 and 290 million), so
the chain, within 10 % of the bar, is turned away; analysed, each is taken or the way taken
is within 1.44 of the fastest. `OUT_OF_ORDER`: at 100,000 rows a lookup in its index's order
and the same lookup sorted cost the same (within 3 %). At 1,000,000 rows the same plan run
as two ways differs by up to three times (`chosen` and `lookups sorted, forced`, one plan:
38.4 and 50.5 million at 1 a row analysed, 9.5 and 26.1 at 10), the slow ways run once;
best against best, the chain's lookups in order cost 0.7 to 1.9 times the same lookups
sorted (median about 1.1), and where `OUT_OF_ORDER` off took the chain it was up to 4.5
times the way chosen (10 a row, analysed), where at 1 a row not analysed the chain was 1.4
times faster.

**A compound's arms** (`ORDER BY k LIMIT 10`): 130 and 33 times faster than the arms read
whole at 100,000 rows (2 and 8 arms), 1,288 and 355 times at 1,000,000; chosen every time.

**A grouping** (`LIMIT 10`), the way chosen against the fastest:

| Groups | 100,000, not analysed | 100,000, analysed | 1,000,000, not analysed | 1,000,000, analysed |
| --- | --- | --- | --- | --- |
| `g1`, a row a group | map, x489 (in order turned away on a guess) | in order, x1.07 | in order, x1.00 (the map x3,940) | in order, x1.15 (noise: 712 and 621) |
| `g100` | map, x1.01 (in order x1.14) | map, x3.89 (in order turned away by the margin) | in order, x1.13 | in order, x1.00 (the map x35) |
| `g10k` | map, x1.00 (in order x1.17) | map, x1.01 (in order x1.55) | in order, x1.11 | map, x1.00 (in order x1.55) |
| `g100s`, spread | map, x1.02 (in order x1.20) | map, x3.20 (turned away by the margin) | in order, x1.16 | in order, x1.00 (the map x30) |
| `g10ks`, spread | map, x1.00 (in order x1.19) | map, x1.00 (in order x1.50) | in order, x1.16 | map, x1.00 (in order x1.77) |

On a guess the groups are one guess for all five: at 100,000 rows `ON_A_GUESS` (a quarter of
the bar) turned all five away, `g1`'s 489 times with them; at 1,000,000 all five were
within it and taken, `g1` 3,940 times faster and the four of large groups 1.11 to 1.16 times
slower. Read in order where the groups are large, the read costs at most 1.2 times the map
when it runs to its end and 1.8 forced past its budget: the loss is bounded, the gain not.
Analysed at 100,000 rows, `g100` and `g100s` read in order were 3.9 and 3.2 times faster
than the map, turned away by the margin (`EXPECTED_TIMES` times their rows past the bar).

**Rule 14** (100,000 rows, 144 statements: 72 not analysed and 72 analysed, alike), the way
chosen against the rule as it was: 42 statements 1.5 times faster or more (an `IN` correlated
by `q` 110 times, an `EXISTS` 53, a `NOT IN` 5 to 48, a `NOT EXISTS` 3), 12 slower:

| Statement (analysed; not analysed alike) | Chosen against the rule as it was |
| --- | --- |
| scalar item, keys `u` (sorted whatever), by `q` (no index), `LIMIT 1` | x787 |
| the same, `LIMIT 10` | x167 |
| the same, `LIMIT 1000` | x2.0 |
| scalar item, keys `s` (an index), by `q`, `LIMIT 1` | x5.75 (`LIMIT 10` x0.75, `LIMIT 1000` x0.21) |
| `EXISTS`, keys `s`, by `q`, `LIMIT 10` | x18.7 |
| `NOT IN`, keys `s`, by `q`, `LIMIT 1` | x3.9 |

Correlated by `r` (an index answers it), every form is within noise (at most 1.36 on a few
hundred rows walked). A scalar item is made for the window's rows alone; made a join of a
block that sorts whatever, its set is probed for every outer row before the sort (13 million
rows walked against 17,000 at `LIMIT 1`, 75,000 at `LIMIT 10`). The two conjuncts' losses are
section 13's own blind spot: the set made, the join is weighed again and its read in order
turned away, and it sorts. `runs_expected` (the heuristic) moves two statements: on, it keeps
`EXISTS`, keys `s`, by `q`, `LIMIT 1` at x1.03 where off it is x12.8; off, `NOT EXISTS` there
is 3.1 times faster than on.

**Step 12: the stack and the deliberate breaks** (30 November 2026), built while part B ran.
`depth` gains a pass of its own, `in_order_all` (`in_order_statements`, on `ct`, forced in
order, the margin off, each asserted to read in an index's order, run under the one-row
budget, then under `EXPLAIN ESTIMATE`): a join read in its keys' order nested 15 deep; a made
read, scalar subqueries each correlated on the one around it, 11 deep (the parser takes 12;
12 overflow the run on 448 KiB with the plan's sections on and with them off; an `IN` in their
place was kept by its operand too and ran again for every row); a compound whose arms take
its tail, 13 deep; and a grouping read in its keys' order, 12 deep. **Listed, not hidden**:
14 levels of the compound overflow the run on 448 KiB, where with `InOrder::arms` off 14 pass
and 15 overflow (an arm read under its tail goes through `exec::order::rows` and its read in
order, where an arm with none reads plainly); moving the index path out of `rows`
(`exec::order::index_order`, not inlined) did not win the level back, and is kept, since
`rows` sits under a subquery's run at every level. 13 levels of the grouping overflow, where
with the map 12 already do. Every shape but the known one passes three runs on 448 KiB.

The deliberate breaks, each applied alone and the tests of `in_order` run (a script of the
session's, each file restored and touched after; the sources compared whole after):

| Break | Caught by |
| --- | --- |
| The class left out of rule 5's collation test | `the_rules_of_held`, with a case added: a class in another collation than the key's (`place` checks a column's collation, so a class of TEXT columns hid the break) |
| A run flushed one row early | `an_index_that_holds_the_first_keys`, `the_first_keys_past_a_fixed_one`, `a_join_that_holds_the_first_keys`, `a_chain_past_the_first_table` |
| The budget counted in joined rows | `a_join_read_in_its_keys_order`, `a_chain_past_the_first_table`, `a_chain_of_two_links` |
| An arm's cut one row short | `a_compounds_tail_carried_into_its_arms` |
| A group ended on the row after | `a_grouping_read_in_its_keys_order`, `a_grouping_of_two_keys_on_a_guess` |
| The fallback's ids not passed over | `a_read_that_gives_up_carries_on` |
| The count held taken of the keys left | `the_first_keys_past_a_fixed_one` |
| `existing` leaving a count | `the_first_keys_past_a_fixed_one` |
| A walk of an `ALL` alone let into a lookup in order | `a_join_whose_first_step_is_a_made_read` |
| `ON_A_GUESS` asked of a number read | `a_grouping_read_in_its_keys_order`, `the_first_keys_past_a_fixed_one` |
| The same loops' cost taken under the cut | `the_same_loops_past_their_times`, the test owed since step 5, added here: a join whose conjunct holds a subquery, `ORDER BY o.at DESC LIMIT 3`, its cut within the bar, its same loops read whole past two bars, sorted; with the margin off in order, the sort's rows |

`sub_oracle` gains a test of its own, `made_reads_in_order_give_the_scans_rows` (check 5):
scalar subqueries drawn apart, correlated on the first column of an index of `ix` and sorted
by its next, `LIMIT 1`, under a condition of their own, as chosen and forced at three factors
and under the one-row budget, against `sc` scanned and held, by the rule of ties (the item the
key: the sort leaves equal keys in row id order and the index in the order of its later
columns, so the first row of a tie differed where the item was another column); 200
statements, each read in order.

**The review of steps 7 to 10** (30 November 2026), a review of the working tree by the user's
reviewer while part B ran, each finding checked against the code and the plan first:

- **A chain's link that ends it hid a later index** (section 7). `chain_of` took the first
  index of a table that held a key past those held, and where that index neither finished
  the keys nor held a key of its table the chain ended there, though a later index of the
  same table would carry it on. A link is now an index that does one or the other
  (`goes_on`). Test: `a_chain_passes_over_a_link_that_ends_it` (`(user_id, at)` made
  before `(user_id, at, id)`).
- **Groups read backwards met another failure** (section 15: "today's failures").
  `exec::group::mapped` reversed the groups before their `HAVING`, so a `HAVING` that fails
  in two groups failed at the last first. The `HAVING` now runs in the map's order and the
  groups kept are reversed after. Test: `groups_read_backwards_fail_as_sorted`.
- **A grouping in order evaluated the arguments of the row past its window.**
  `groups_in_order` evaluated a row's aggregate arguments before it knew whether the row
  began a group past the window. The group before is now ended first and the arguments
  evaluated once, for a row gathered (evaluated in each arm of the `match`, a second slot in
  the read's closure overflowed the grouping nested 12 deep on 448 KiB). Test:
  `a_grouping_in_order_stops_before_the_next_groups_arguments` (`sum(10 / c)`, the next
  group's first row `c = 0`, which the map fails on: section 15's third exception).
- **The same loops' heuristic was asked of the cheapest way alone** (section 6). Where a
  join has no second list, `join::ordered_loops` asked `same_loops_within` of the way
  `best` took, so one past it hid another within it, and `best` ran even with
  `InOrder::same_loops` off. Now `ordered_loops` returns before `best` with the fallback
  off, and `best` passes `same` to `weighed`, which asks the heuristic of each way (the
  same loops costed as the fallback reads them: each chain's lookup sorted); a debug
  assertion in `ordered_loops` holds the way taken to it. No plan of the suite moved.
- **A fallback of an index read whole read its ids sorted** (sections 8 and 12).
  `WholeRuns::picked` and `GroupsRead::picked` give a `Then` of one range unbounded at
  both ends; `exec::order::index_order` and `exec::group::grouped` read it as the index's
  ids sorted, every id gathered and sorted, where the heuristics plan's whole read past its
  budget scans. Both now scan (`join::is_whole`), the rows in row id order as the ids
  sorted give them, and `EXPLAIN` writes `scan <table>` under `gives up after` in place of
  the index line and `ids: sorted` (`explain/groups.sqltest`'s case and the guide's lines
  changed with it). `a_read_that_gives_up_carries_on`'s reads after the first: a scan of
  8,000 rows, where it was 8,000 rows by id; `a_grouping_in_order_stops_before_the_next_
  groups_arguments` pins the grouping's: one row by id, then the scan.
- **`known::of_block`** gives no order for groups read backwards. A guard: a probe of a
  subquery in `FROM` grouped `ORDER BY a DESC` (read last first) under an outer `ORDER BY`,
  a `DISTINCT` and an `IN` gave the reference's rows with the guard and without it.
- **A tie with the bar.** `groups_read` and `whole_runs` took a read in order whose cost
  equalled the bar; they now take it only cheaper (`cost < bar`), as `by_cost` and
  `ordering::weighed` do.
- **Rule 14's items** (section 13: an item "neither counted in the first part nor undone
  in the second"). The review read `sub::decided`'s stop at the first conjunct's set
  undone as leaving an item marked after it unweighed, against that sentence. Kept: once
  the conjuncts' sets are undone the block holds its subqueries in conjuncts again, and
  section 13 makes no join of such a block ("only where no conjunct of the block would be
  left holding a subquery"; its first part makes none of the block's subqueries a join
  where a conjunct fails, items among them), so after an undo no item is made either, as
  before any is applied. Weighing them there also read `ruled` and `weighed` numbers of
  the sets just undone. What changed: since `undo` pops the block's last source, an
  item's set applied between two conjuncts' would have been popped in a conjunct's place,
  so such a block's marks are sorted, the conjuncts first (an item is a scalar). The marks
  came conjuncts first in every case tried (the `WHERE`'s subqueries are numbered before
  the items'), so the sort is a guard. Test: `rule_14_lifted` with an item beside its two
  conjuncts undone, nothing made a join and the block as it was (`CHECK_UNDO`).
- **Not changed: the budget at the range's end.** A read that has read its budget gives
  up before the next row, though that row would have been the end: one table's read in
  order does so too (the heuristics plan), knowing the end takes a read the budget does
  not allow, and a budget of 0 must give up before the first row. The rows are the same.
- **Comments.** `sub_oracle`'s check 5 and step 12's note gave a REAL key's `-0.0` and
  `0.0` as the reason the item is the key; the sort and the index both order REALs by
  `total_cmp`, and the reason is equal keys: the sort leaves them in row id order, the
  index in its later columns' order. The check compares the rows plainly again (it passes
  with REALs compared by their bits). `join_oracle`'s plans with a chain, 95 at step 7,
  were 48 by the review's run (the later steps' fixes moved its plans) and are 49 with the
  link's fix.

The review's reading of the scalar item measured 785 times slower (step 11) goes to gate 2:
an item is made for the window's rows alone, so asked with `n`, the rows read, the rule
makes its set where one run of the subquery was all the block needed.

Each new test fails with its fix undone (a script of the session's, each file restored and
touched after): the link (`goes_on` always true), the `HAVING` (the groups reversed before
it), the arguments (evaluated before the group is known), the items (made after the undo,
the review's reading). Every `depth` shape but the known one passes three runs on 448 KiB.

Part B's binary on the server was built before this review: its numbers stand but for a
read that gives up, whose fallback of an index read whole now scans (cheaper), and a join
with no second list, whose ways are now each weighed by the same loops' heuristic. A gate 2
run again starts from a binary synced after it.

**Gate 2** (1 December 2026), your decisions on part seven B (step 11's notes):

- **Sections 7, 11 and 12 kept on**: chains, a compound's arms, a grouping in its keys'
  order and its groups read backwards.
- **`OUT_OF_ORDER` lowered to 2 from 1,000,000 rows** (1 up to 300,000, as before; it was 4,
  a starting value): your reasoning, that at 2 a chain stopping inside its first outer row
  (a `LIMIT` no more than the rows a value) still wins, saving an outer row and a search,
  and one of two outer rows or more (every `LIMIT 10000` case of part seven B) does not,
  the first key held with its lookups sorted keeping the protection against the 4.5 times
  case that 1 would risk. `a_chain_priced_by_the_tables_length` now holds both: `LIMIT 5`,
  ten orders a customer by the guess, the chain at 1,000,000 rows, its lookup priced twice;
  `LIMIT 25`, the first key held.
- **A grouping on a guess weighed against the bar itself** (`order::ON_A_GUESS_GROUPED`, 1,
  beside `ON_A_GUESS`'s quarter, which runs keep): a wrong guess costs at most about 1.2
  times the map, a right one thousands of times less. `a_grouping_read_in_its_keys_order`:
  not analysed, `GROUP BY a LIMIT 3` is now taken, with the heuristic off never.
- **Section 13 kept on, a select item's subquery by the window**: of rule 14's block, where
  it sorts whatever (no index holds its keys within the budget, `Asked::Runs`), never made a
  join; where an index holds them, asked with the window's rows (`Asked::InOrder(count)`)
  in place of the rows the read may read: it is made for the window's rows alone
  (`sub::decided`'s `item_asked`). Its conjuncts keep `n` as built. Found after (the
  advisor's check of the decision's premise): a `SELECT DISTINCT` makes its items for every
  row it reads (`Tail::Distinct`), so its are asked as any block's (kept so by your
  decision, 1 December 2026), as before the gate (one
  ordered by a later column, `ORDER BY p.c DESC`, had its item made before and not after);
  and without `runs_expected` an item is asked as the conjuncts, the rule's first case. An
  item named by a sort key is no candidate (its subquery stands twice). `rule_14_lifted`
  gains four cases: an item of a block that sorts, not made; of a block read in order at
  `LIMIT 1`, not made (1 is under `SET_MAKING`); at `LIMIT 5`, made; of a `SELECT
  DISTINCT`, made; each against the rule as it was. Each fails with its rule undone (the
  sorted block's item asked as before; the read in order's asked with `n`; the `DISTINCT`'s
  never made). Timed again (1 December 2026, the laptop server, the tree with the review's
  fixes and gate 2, `SQL_COSTS_B=rule14 SQL_COSTS_FORMS=scalar SQL_COSTS_ROWS=100000`, a
  filter of forms added to `tests/costs.rs` for it; `~/db_work/results/
  sql_costs_seven_b_scalar.txt`): the chosen way against the rule as it was, not analysed
  and analysed alike:

  | Scalar item | Part seven B | Again |
  | --- | --- | --- |
  | keys `u`, by `q`, `LIMIT 1` | x785 | x1.00 |
  | keys `u`, by `q`, `LIMIT 10` | x173 | x1.00 |
  | keys `u`, by `q`, `LIMIT 1000` | x2.0 | x1.00 |
  | keys `s`, by `q`, `LIMIT 1` | x5.7 | x1.00 |
  | keys `s`, by `q`, `LIMIT 10` | x0.77 | x0.75 to 0.81 |
  | keys `s`, by `q`, `LIMIT 1000` | x0.21 | x1.00 |
  | by `r`, each | 0.99 to 1.27 | 0.97 to 1.20 (a few hundred rows walked) |

  The four losses are gone and the win at `LIMIT 10` kept; the win at `LIMIT 1000` (4.7
  times) is lost: there section 13's test finds no read in order within the budget and
  takes the block for one that sorts whatever, so the item is never made, where made it read in
  order after all. That is section 13's blind spot again (the block's read and its
  subqueries not decided together), entered in `docs/remaining_work.md`. `subjoin_oracle`'s section 13 check made 15 joins where it
  made more than 20: its bar is now 10 (an item of a block that sorts is made no more).

What gate 2 left (the bar's guess of rows a value, section 13's set that turns the read in
order away, a grouping's margin, `OUT_OF_ORDER`'s noisy run) is entered in
`docs/remaining_work.md`, section 8, "What stage 7 leaves", with section 21.

**Step 13: the guide, the rules files and the tidy-up** (1 December 2026). `docs/client/sql.md`:
the numbers (`OUT_OF_ORDER` 2 and what was measured; `SAME_LOOPS_TIMES` and `ON_A_GUESS` with
their measurements, "not yet measured" gone), a grouping on a guess weighed as a number is
(`ON_A_GUESS_GROUPED`), its fallback the scan where the index is read whole, and rule 14's
block's items (never made a join where it sorts, else by the window, and none after an undo).
`AGENTS.md`: "Plans not built yet" is none, this plan the last built. `.claude/rules/sql.md`:
the status, `Choices`' `in_order`, `plan/group.rs` (a grouping read in its keys' order),
`plan/choose.rs` (a chain's lookup priced by `OUT_OF_ORDER`), `plan/order.rs`
(`ON_A_GUESS_GROUPED`) and `plan/sub.rs` (`item_asked`). `.claude/rules/client-guide.md`: the
plan's rules in the `sql` row. `docs/remaining_work.md`: sections 1 and 8's stage 7 marked
built, and "What stage 7 leaves", section 21's points and gate 2's. The suite on the final
tree: the lib tests and the 68 script folders pass, `clippy` and `fmt` are clean, and every
`depth` shape but the known one passes three runs on 448 KiB.
