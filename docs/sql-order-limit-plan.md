# `ORDER BY`, `LIMIT` and `OFFSET`: design plan

This is a plan for running `ORDER BY`, `LIMIT` and `OFFSET` in `db::sql`: step 2 of
the order in `docs/remaining_work.md`, section 7. A query gets all three, and so do an
`UPDATE` and a `DELETE`, whose tail the writes plan left for this step. The layer
gains a sort, a read that stops early, and a rule for when an index already holds the
order a statement asks for.

```text
SELECT name FROM users WHERE city = 'Leeds' ORDER BY joined DESC LIMIT 10
                                                     index ix (city, joined)

  read    ix's range for city = 'Leeds', backwards, each row by its id
  stop    after 10 rows: nothing is sorted, and no id is gathered
  unless  the filter keeps few rows: past n / 16 rows read, the statement starts
          again, reads the range the cheapest way, and sorts
```

**Status:** built, all eight steps (25 November 2026); the
[Implementation notes](#implementation-notes) give each step's report, the choices the
plan left open and the deliberate breaks. At its step 4 gate you kept the budget at
`n / WALK_FACTOR` (25 November 2026). Every [assumption](#assumptions) answered
(25 November 2026): twelve confirmed as written, and one changed (13: no new folder of
script files, the cases put into the folders that are there). Written against
`4510513` with a clean working tree, 25 November 2026. Section 20 says what I read and
what I did not check.

What came from the earlier plans and from `docs/remaining_work.md`:

- **Section 7, step 2**: "The planner and the executor. `Ids::InIndexOrder` is there
  for an index to give the order and for a read that stops early, built by no plan;
  the executor has no sort. A wide range read in the index's order is a search for
  every row, which the choice weighs against sorting the result."
- **The writes plan** (`docs/sql-writes-plan.md`, section 10 and assumption 7, which
  you confirmed): a write's `ORDER BY` and `LIMIT` are refused until this step, a
  `LIMIT` alone included, and "Step 2 settles the order of a read and lifts both
  together".
- **The parser** (`docs/sqlparse.md`): an `ORDER BY` item is `expr [ASC | DESC]`; a
  `LIMIT` is `LIMIT expr [OFFSET expr]`; on a write an `ORDER BY` needs a `LIMIT`.
  There is no `NULLS FIRST`, no `LIMIT a, b`, and none is added.
- **The index-picking plan** (section 14): "`ORDER BY` and `LIMIT` on
  `Ids::InIndexOrder`: the order is there, and a read that can stop early".

**Two things in those did not hold as written**, and the plan says so where it
departs:

- **"The planner and the executor" is not quite all of it.** An index is read
  forwards only: `tables::Tx::index_range` gives an iterator with no way back. So
  `ORDER BY k DESC LIMIT 10`, the commonest use of the three together, needs either
  a backward read below the layer or every slot of the range read first. I recommend
  two small calls, one in `collections` and one in `tables` (section 10, assumption
  12). Everything else is the layer's, and nothing else waits for those calls.
- **"The same rows as a scan"** (the index-picking plan, section 9; the guide's
  `sql.md`, section 4) cannot hold to the letter once a `LIMIT` cuts through rows
  that tie in the `ORDER BY`. Section 13 restates it.

In short:

1. **`ORDER BY` sorts by the order an index of `tables` keeps**, through
   `Collations::compare`, so the layer still has one order: NULL first ascending,
   REAL by `total_cmp`, TEXT by a collation. `DESC` is the exact reverse, NULLs last
   (section 4).
2. **A sort key** is an expression over the table's columns, or the alias of a select
   item. A bare integer, a column's position elsewhere, is refused (section 3).
3. **`LIMIT` and `OFFSET` are INTEGER constants, settled when the plan is made**:
   negative or NULL is `Invalid` (section 5).
4. **A `LIMIT` with no `ORDER BY` takes rows in row id order**, in a query and in a
   write, by a scan and through an index alike. That is how I read "settles the
   order of a read" (section 6, assumption 6).
5. **A statement with a tail runs as a pipeline**: read, filter, sort keys, sort,
   window, and only then the outputs or the assignments, for the window's rows alone
   (section 7).
6. **Without a `LIMIT` a statement always sorts.** Every row is read anyway, so the
   cheapest read and a sort in memory is the choice, and an index's order is not
   used.
7. **With a `LIMIT`, an index that holds the order is read in it, and the read stops
   early**, under a budget of rows read by id. Past the budget the statement starts
   again and sorts. This is the weighing step 2 asks for, done by the executor,
   which can count, and not by the planner, which reads no row (sections 8 and 9).
8. **An index can be picked for the order alone**, when the `WHERE` gives the planner
   nothing: `SELECT ... ORDER BY k LIMIT 10` reads ten rows (section 11).
9. **`UPDATE` and `DELETE` take the same tail** in their gather (section 12).
10. **Rows that tie in every sort key come in no promised order**, and a tie at a
    `LIMIT`'s edge is the one place where two plans may keep different rows.

Eight build steps: the sort; `LIMIT` and `OFFSET`; the writes; an index that holds the
order, with the budget; an index for the order alone; the backward read; the random
tests; the guide and the tidy-up.

Twelve things are easy to miss:

- **An alias can now be named outside the select list.** The guide says "a select
  item's alias names the result's column and nothing else". In an `ORDER BY`, a bare
  name finds an alias before a column: `SELECT a + 1 AS a FROM t ORDER BY a` sorts by
  `a + 1`.
- **`COLLATE` now changes something outside a comparison.** `ORDER BY name COLLATE
  nocase` sorts by `nocase`. The guide's section 5.3 says it "changes nothing" there.
- **`ORDER BY ?` orders nothing.** A parameter is a value, never a column's name or
  its position. A key that folds to a constant is dropped from the plan.
- **An output that fails on a row outside the window is not raised.** The outputs
  are evaluated last, for the rows returned. A sort key that fails on any row the
  filter keeps is raised, whatever the window.
- **A `LIMIT` alone through an index reads every slot of its ranges**, to sort the
  ids, though it reads only the rows it returns. That is the price of the same rows
  by any access.
- **A sort holds whole rows**, each with its large values read, until it ends: the
  outputs are made after it. With a `LIMIT` it holds at most offset plus count rows.
- **An `OFFSET` is not free.** The rows it skips are read, filtered and, in a sort,
  keyed. `OFFSET 100000` reads a hundred thousand rows to throw them away.
- **`UPDATE ... ORDER BY k LIMIT 5` with ties at the fifth row** writes five rows,
  and which of the tied ones is not promised. A unique column as the last key settles
  it.
- **The index picked by the `WHERE` wins over one that holds the order.** `WHERE a >
  5 ORDER BY b LIMIT 10` with an index on each column reads `a`'s range and sorts.
  Without a count of a range the planner cannot tell which is better (assumption
  10).
- **A handle that lacks an index's prefix function** now fails on `ORDER BY k LIMIT
  10` with no `WHERE`, where a sort would run: the known limit of the index-picking
  plan's section 6, reached by a new road.
- **`exec::run_with` and `exec::insert` name every field of the nodes they take
  apart**, and `picking`'s tests cut the plan's `Debug` form at `, access: `, `,
  filter: ` and `, output: `. The new fields go after the ones there (section 14).
- **`INSERT INTO t SELECT ... ORDER BY x` inserts in that order**, so the new rows'
  ids rise with `x`, and a later scan shows it. Nothing promises it.

## 1. Terms

- **The tail**: the `ORDER BY`, `LIMIT` and `OFFSET` of a statement.
- **A sort key**, or key: one item of an `ORDER BY`, bound: a value for each row, the
  collation it is compared by if it is TEXT, and a direction.
- **The window**: the rows from `offset` on, `count` of them at most.
- **The rows wanted**, `w`: `offset + count`, saturating: how many rows the filter
  must keep before nothing after them can be in the window.
- **A tie**: two rows equal in every sort key, in each key's order.
- **The sort path**: the rows read whichever way is cheapest, then sorted.
- **The index path**: the rows read in an index's order, with no sort.
- **An index holds the order**: its ranges, read in turn, give the rows in the order
  of the keys (section 8).
- **The budget**: how many rows the index path may read by id before it gives up
  (section 9).
- **A fixed column**: a column of an index that every range of a plan holds to one
  point.
- **The twins**, **the oracle**, **the reference**: as in
  `docs/index-picking-plan.md`, section 9, and `src/sql/tests/oracle.rs`.

## 2. What changes, and what does not

Changes:

- The planner binds the tail and decides what it asks of the read (`plan/order.rs`,
  new; section 14).
- `Node::Query`, `Node::Update` and `Node::Delete` gain two fields, the keys and the
  window. `Ids` gains `InReverseOrder`.
- The executor gains the pipeline, the sort and the budget (`exec/order.rs`, new),
  and every read can be told to stop.
- `check_parts` in `plan/query.rs` loses its last two refusals, and `plan/write.rs`
  loses `check_order_limit`.
- `tables` gains `Tx::index_range_rev` and `View::index_range_rev`, and `collections`
  gains `FixedList::range_rev` (section 10).
- `Ids::Sorted` and `Ids::InIndexOrder`, which no plan asks for today, are asked for.

Does not change:

- The grammar and the AST (`Query::order_by`, `Query::limit`, `Limit`,
  `OrderByItem`, `SortOrder`, and the same fields of `Update` and `Delete`).
- `index::pick`, its rule and its ranges. The order is decided after it, from what it
  returns.
- `sql::Error`: no new variant, so `.claude/rules/sqltest.md`'s "Adding a variant of
  `sql::Error`" does not apply.
- `prepare`, `create_plan` and `execute`: their signatures stay. `create_plan` still
  reads no row.
- `ResultSet`: a query's rows are now in the order asked for, and that is all.
- A statement with no tail: it is planned and run exactly as today, by the same code.
- The batch calls of `tables`, the merge, the log and every stored byte.
- The script format: `@rows ordered` is there already (`docs/sqltest.md`, section 4).

## 3. A sort key

An item of an `ORDER BY` is `expr [ASC | DESC]`. What `expr` may be:

| The item | What it sorts by |
| --- | --- |
| An integer literal alone (`ORDER BY 2`, `ORDER BY (2)`) | Refused: `Unsupported`, `a column's position in ORDER BY`, at the literal |
| A bare name with no qualifier (`ORDER BY n`) | The select item whose alias it finds; else the column it finds |
| Anything else (`ORDER BY t.n`, `ORDER BY a + b`, `ORDER BY name COLLATE nocase`) | The expression, bound against the source's columns as a select item is |

- **A position is refused, not run and not ignored** (assumption 3). In most SQL
  `ORDER BY 2` sorts by the second result column. Here every expression has a type
  and nothing else in the dialect reads a number as a name, so a position would be a
  rule of its own; and taken as the expression it is, it would sort by a constant,
  which orders nothing and looks like a bug in the caller's query. Parentheses leave
  no node (`docs/sqlparse.md`), so `(2)` is the same literal. `1 + 1` and `-1` are
  expressions, and constants.
- **An alias is found first** (assumption 2). The name is looked for among the
  aliases the select items give with `AS`, by the rule of names (`names::find`: a
  quoted name exactly; an unquoted one by its spelling, then by one match without
  regard to ASCII case). One match: the key is that item's expression, with its type
  and its collation, so `SELECT name COLLATE nocase AS n ... ORDER BY n` sorts by
  `nocase`. Several: `Ambiguous`, at the name. None: a column of the source, by the
  same rule, and `NoColumn` if that finds nothing.
- **An alias is seen only as the whole item.** In `ORDER BY n + 1`, `n` is a column.
  A qualified name (`t.n`) is always a column.
- **An item with no alias has no name to find**: `SELECT a + 1 FROM t ORDER BY a + 1`
  binds `a + 1` a second time, which gives the same value.
- **A write has no select items**, so every name in its `ORDER BY` is a column of the
  target.
- **Any type is a key**: the five, and an untyped NULL. A key has one type, so the
  question of an INTEGER against a REAL does not arise.
- **The collation of a TEXT key** is the comparison's rule (the guide, section 5.3)
  with one operand: a written `COLLATE`, else the column's own if the key is a
  column, else `binary`. A collation the handle lacks is `NoCollation`, at the item.
  The binder gains a call that gives it from a `Typed`, whose `collation` is private
  to `expr/bind.rs` today; the planner keeps each aliased item's `Typed` until the
  `ORDER BY` is bound, rather than bind the item's expression again, which would
  take a parameter's number twice.
- **A key that folds to a constant is dropped** from the plan once it is bound and
  checked: `ORDER BY 'x'`, `ORDER BY ?`, `ORDER BY 1 + 1`. One that fails to fold
  (`ORDER BY 1 / 0`) stays, and fails when a row reaches it, as everywhere. A
  statement whose keys are all dropped has no `ORDER BY`.

## 4. The order

- **Two rows are compared key by key**, left to right, and the first key that differs
  decides. A key's values are compared by `tables::Collations::compare` with the
  key's collation: the order an index keeps, and the one the evaluator compares by
  (`docs/sql-expressions-plan.md`, section 6). So an index can hold an `ORDER BY`'s
  order exactly, and the layer still has no second order to drift.
- **Ascending**: NULL first; INTEGERs as numbers; REALs by `f64::total_cmp`, so
  `-0.0` before `0.0`, a NaN with its sign set first of the numbers and one with it
  clear last; BOOLEAN `FALSE` first; BLOBs as bytes; TEXT by the collation. Under
  `nocase`, `'a'` and `'A'` tie.
- **`DESC` is the exact reverse** of that key's ascending order: NULL last
  (assumption 1). It is what reading an index backwards gives.
- **Ties come in no promised order** (assumption 4). In this build the sort is
  stable over rows read in row id order, so the sort path gives ties by row id; the
  index path gives them as the index has them. A statement that needs one order
  names a unique column as its last key.
- **Nothing is compared twice for a row**: each key's value is computed once for each
  row, before the sort.

## 5. `LIMIT` and `OFFSET`

`LIMIT count [OFFSET offset]`: each an expression.

- **Bound against no columns**, as a value of `VALUES` is: a column's name is a
  `Name` error.
- **An INTEGER**: another type is `Type`, with `what` `` `LIMIT` takes an INTEGER ``
  or `` `OFFSET` takes an INTEGER ``, at the expression.
- **Settled when the plan is made** (assumption 5). A parameter has its value then,
  and a constant folds. The plan holds two numbers:
  - a value below zero is `Invalid`, at the expression;
  - a NULL, typed or not (`LIMIT NULL`, `LIMIT ?` given `Value::Null`), is `Invalid`;
  - an expression that cannot be computed (`LIMIT 1 / 0`) is `Evaluation`, at the
    form that fails, **from `create_plan`**. No row reaches a `LIMIT`, so there is
    no later moment that belongs to it, and the statement fails however many rows
    the table has.
- **`LIMIT 0` reads nothing**, whatever the `OFFSET`: no row, no filter. The count
  is tested before `w`, which is the offset then. A query gives its columns and no
  rows. A write still makes its batch call, empty, so that `BuildWithRows` does not
  depend on the count (the writes plan, section 12).
- **The rows wanted**, `w`, is `offset + count`, saturating at `u64::MAX`.
- **An `OFFSET` past the last row** gives no rows.

## 6. A `LIMIT` with no `ORDER BY`

The writes plan refused it: "which rows it takes would be the order of the read,
which differs between a scan and an index and changes as the table grows. Step 2
settles the order of a read and lifts both together."

**I recommend: the rows come in row id order** (assumption 6). A statement with a
`LIMIT` and no sort key keeps the `w` rows of lowest id that its `WHERE` keeps.

- **By a scan** that is the order of the read, and the read stops at `w` rows kept.
- **Through an index** the plan asks for `Ids::Sorted`, which the executor has run
  since the index-picking plan and its tests prove against the scan: every range's
  ids gathered and sorted, the rows read in id order, by id or by a walk, and the
  read stopped at `w` kept.
- **A system table** gives its rows in its module's order, and stops.
- **So the rows are the same by any access**, and the guide's "the same rows as a
  scan" stands for it, for a write as for a query: `DELETE FROM t WHERE old LIMIT
  1000` deletes the same thousand rows whichever index its `WHERE` picks.
- **What it costs through an index**: every slot of the ranges, 8 or 16 bytes each,
  whatever the count; then only the rows up to the last one kept.
- **What it does not mean**: a row's id is not its age. Ids are leased to a handle in
  runs of 256 (`LEASE_IDS`), so two clients' rows interleave by run.
- **A statement with no tail** is as today: no order is promised, and the read is
  `Ids::Any`.

The other choices: the first rows of whichever read the plan makes, promising
nothing, which stops without gathering an id; or that for a query, and a write's
`LIMIT` refused unless it has an `ORDER BY`.

## 7. How a statement with a tail runs

```text
read (the access)  ->  filter  ->  sort keys  ->  sort  ->  window  ->  outputs
                                                                        or assignments
                                                                        or the row's id
```

**The sort path**, for a statement with keys:

1. Each row the access reads goes to the filter. A row it keeps has each key
   evaluated, left to right, and is held with its keys, its id and its values.
2. With no `LIMIT`, every such row is held and then sorted, by a stable sort.
3. With a `LIMIT`, at most `w` rows are held at a time, in a heap ordered by the
   keys and then by the order the rows arrived, so that it gives exactly what the
   stable sort followed by a cut would give.
4. The window: the first `offset` rows are dropped, and `count` kept.
5. For each row of the window, in order: a query's outputs are evaluated; an
   `UPDATE`'s assignments; a `DELETE` takes the id.

**The index path** (section 9) and **a `LIMIT` alone** (section 6) skip steps 2 and
3: the rows arrive in order, the first `offset` kept are dropped, and the read stops
at `w`.

**What is evaluated, and for which rows:**

| | The filter | The keys | The outputs, or the assignments |
| --- | --- | --- | --- |
| The sort path | Every row the access reads | Every row the filter keeps | The window's rows |
| The index path, and a `LIMIT` alone | The rows read until `w` are kept | None | The window's rows |

- **An error ends the statement with nothing**, as now. A write's errors all come in
  its gather, before its one call on `tables`.
- **An output is evaluated only for a row that is returned** (assumption 7). So
  `SELECT 1 / a FROM t ORDER BY a DESC LIMIT 1` runs on a table that holds a zero
  somewhere below the top.
- **Which error a statement raises** can differ between the two paths, since the
  index path evaluates fewer rows. The guide's rule 7 already says not to rely on
  it.
- **Memory**: a sort holds each kept row whole, its large values read, until it
  ends; with a `LIMIT`, at most `w` rows. The result is held whole afterwards, as
  now.
- **The read under a sort is `Ids::Sorted`** where it is through an index, so that
  ties come by row id from a scan and an index alike. It costs a sort of the ids, and
  nothing else: `Sorted` and `Any` read the same rows.

## 8. An index that holds the order

Asked only of a statement with sort keys and a `LIMIT`, on a table of the partition,
after `index::pick` has run. Let the access be the ranges of an index on columns `c1
.. cn`.

1. **Every key is a bare column**: its bound is `Bound::Column`, by name or through
   an alias. A TEXT key is compared by the column's own collation.
2. **Drop** each key on a fixed column (every range holds it to one point, so it is
   the same in every row, or ties in its collation), whatever its direction, and
   each column named a second time.
3. **The keys left have one direction.**
4. **The keys left are, in order, the index's columns that follow its fixed ones**:
   the first of them, or the first two, and so on.

Then the plan asks for the index's order: `Ids::InIndexOrder` for ascending keys,
`Ids::InReverseOrder` for descending. If step 2 leaves no key, every row ties, and
the statement is a `LIMIT` alone (section 6).

With an index on `(a, b, c)`:

| `WHERE` | `ORDER BY` | Held |
| --- | --- | --- |
| `a = 1` | `b` | Yes |
| `a = 1` | `b, c` | Yes |
| `a = 1` | `a DESC, b` | Yes: `a` is fixed |
| `a = 1 AND b > 5` | `b DESC` | Yes, backwards |
| `a > 0` | `a, b` | Yes |
| `a IN (1, 2)` | `a, b` | Yes: the ranges are in the index's order |
| `a IN (1, 2)` | `b` | No: `a` is not fixed |
| `a = 1` | `c` | No: `b` lies between |
| `a = 1` | `b, c DESC` | No: two directions |
| `a = 1` | `b COLLATE nocase`, `b` a `binary` column | No: another order |
| `a = 1` | `b + 0` | No: not a column |
| `a = 1` | `b, d` | No: `d` is not in the index |

**Why it is right.** The ranges of a plan never overlap and are in the index's order
(the index-picking plan, section 4), and an index holds its rows by `(c1, .., cn)`
and then the row id. The fixed columns are equal in every row of the ranges, so the
rows are ordered by the columns after them. NULLs need nothing: an index holds NULL
first, which is the ascending order of section 4, and a range that leaves the NULLs
out does so because its `WHERE` is not TRUE of them.

**Not in this build**: an index that holds only the first keys, with a sort inside
each group; and the keys past every column of a unique index, which order nothing
(`ORDER BY id, name` on a primary key `id`). Both are in section 19.

## 9. The budget

The cost that step 2 names: a row read by its id is a search of the rows record,
about 24 entries read to return one by the count of its turns and about 40 rows
walked as the index-picking plan's step 3 measured it. A wide range read in the
index's order is that for every row, many scans' worth. A sort reads the rows the
cheapest way, by a walk if they are many, and then sorts what it holds.

**Without a `LIMIT` the sort always wins or draws.** Every row the ranges hold must
be read either way. If they are few, both reads are searches and the sort is of a few
rows; if they are many, the walk is far cheaper than the searches. So a statement
with no `LIMIT` never takes the index path, and section 8 is not asked of it.

**With a `LIMIT` the index path can stop**, and that is all it has over the sort:

- `ORDER BY k LIMIT 10` on 100,000 rows with nothing left in the filter: ten
  searches, against a walk of 100,000 rows and a heap.
- The same with a filter that keeps one row in a thousand: 10,000 searches to find
  ten rows, some four scans' worth.

The planner cannot tell these apart: it reads no row, and has no count. The executor
can count as it goes. So:

1. `n` is the table's rows, by `Tx::index_len`. If `w` rows by id would already be
   past the budget (`by_id(w, n, factor)` is false), take the sort path at once.
2. Otherwise read in the index's order: each range's ids as `index_range` gives
   them, or `index_range_rev` backwards, each row by `Tx::get`, then the filter. No
   id is gathered. Stop at `w` rows kept, or at the end of the ranges: the kept rows
   are in order, and the window is cut from them.
3. If the rows read reach the budget first (`by_id(read, n, factor)` turns false),
   **give up and start again on the sort path**: the same ranges read as
   `Ids::Sorted`, the filter, the keys, the heap.

- **The budget is `n / WALK_FACTOR` rows read by id**: the same test, with the same
  number, that already decides between a read by id and a walk (`exec::by_id`). It
  says: stop searching once the searches cost about what reading the table would.
- **The worst case** is a statement that reads the whole budget and then sorts. For
  100,000 rows that is 6,250 searches thrown away: about 1.5 scans by the count of a
  search's turns, about 2.5 by the measured 40. It is bounded, and it is the price of
  not knowing.
- **Starting again reads the budget's rows twice**, the second time in a walk, where
  they cost a sixteenth of a scan: small beside the searches already spent, and much
  simpler than carrying on from where the index read stopped (section 19).
- **Nothing is evaluated twice that could differ**: the filter gives the same value
  for a row both times, an error would have ended the statement the first time, and
  the outputs wait for the window.
- **`WALK_FACTOR` is 16 and still not measured** (the index-picking plan, assumption
  3). This plan leans on it harder. Step 4 reports a first look on the development
  PC, and the number is decided from the second machine, as throughput decisions
  are.
- **The tests set the factor** through `exec::run_with`, as now: 0 never gives up,
  `u64::MAX` always sorts, and a number between puts the budget where a test wants
  it.

## 10. Reading an index backwards

`ORDER BY k DESC` through an index needs the ranges last to first, and each range's
ids last to first. `Tx::index_range` returns `IndexRows`, a boxed forward iterator
over `FixedList::range`, whose `FixedIter` reads forward in pieces of 4,096 bytes.

**I recommend two calls below the layer** (assumption 12):

- **`collections::FixedList::range_rev(s, range)`**: the elements of a range of
  indexes, last to first, read backward in the same pieces. Whether it is a second
  iterator type or a direction inside `FixedIter` is the build's choice; `FixedIter`
  has one buffer, filled forward.
- **`tables::Tx::index_range_rev(table, index, from, to)`**, and the same on `View`:
  `index_range`'s bounds with the same meaning, its ids in the reverse order. `Ix`
  finds the two positions as `range_as` does, and reads between them backwards. It
  returns `IndexRows`, so no type changes.

A backward read gives ties as the index has them, reversed: the row id descending.

**The other choice** changes nothing below: the layer gathers each range's ids and
goes through them backwards. The rows are still read only until the window is full,
but every slot of the ranges is read first. For the last ten of a million rows that
is 8 or 16 MB of slots a query, where the call reads one piece.

Either way this is one step of the build, and nothing else waits for it: the sort,
the window and the ascending index path need nothing below the layer. Until it is
built, a descending `ORDER BY` sorts.

## 11. An index for the order alone

`index::pick` is called only with a `WHERE`, and returns a scan when no conjunct is
usable. For a statement with sort keys and a `LIMIT`, on a table of the partition,
whose access would be the scan:

- **Candidates**: each index of `Table::indexes()` the handle can open (`can_open`,
  as `pick` asks), whose first columns are the keys, in order, by section 8's four
  rules with no column fixed.
- **The best**: the fewest columns, then the order of `Table::indexes()`.
- **The access**: that index whole, one range from `Unbounded` to `Unbounded`, with
  `Ids::InIndexOrder` or `Ids::InReverseOrder`, and the whole `WHERE`, if there is
  one, as the filter.
- **If the budget runs out**, the sort path of a whole index is the scan: the
  executor reads the rows record, not every slot of the index first.

So `SELECT * FROM events ORDER BY at DESC LIMIT 10` with an index on `at` reads ten
rows. `SELECT * FROM events WHERE kind = 'x' ORDER BY at DESC LIMIT 10`, `kind` not
indexed, reads backwards through `at` until ten rows pass, and gives up for a scan
and a sort if `'x'` is rare.

**When the `WHERE` picked an index that does not hold the order, it is kept**
(assumption 10), and the statement sorts. The planner has no way to weigh the range
of one index against the order of another; a count of a range would give it one
(section 19).

**A known limit, inherited** (the index-picking plan, section 6): a handle that has a
collation's name but not the prefix function an index was built with cannot open the
index, and the layer cannot see that. Such a statement fails with
`tables::Error::NoCollation`, as `Db`, where a sort would have run.

## 12. Writes

`UPDATE t SET ... [WHERE ...] [ORDER BY ...] LIMIT count [OFFSET offset]`, and the
same tail on `DELETE`. The parser already requires the `LIMIT` after an `ORDER BY`.

- **The gather takes the pipeline of section 7.** It ends with the window's rows:
  for an `UPDATE` each row's id and its assignments, evaluated against the row as
  read; for a `DELETE` each id. Then the one batch call, as now.
- **`rows_changed`** is the rows of the window.
- **A sort key names the target's columns.** There is no select list, and so no
  alias.
- **A `LIMIT` alone** takes the rows of lowest id (section 6).
- **Ties at the window's edge**: which of them are written is not promised.
- **The Halloween rule is untouched**: the read, the sort and the window are all
  over before the first edit.
- **An `Evaluation` error in a sort key changes nothing**: it is in the gather.
- **`LIMIT 0`** gathers nothing and makes the empty batch call.
- **`check_order_limit` goes**, and with it the rule that a write's tail is refused
  first.
- **The source query of an `INSERT`** is planned and run as a query, so it has its
  tail from step 1 on. Its rows are inserted in the order it gives them.

## 13. The oracle, restated

The index-picking plan's section 9 says: where the scan runs without an error, the
index plan gives the same rows. With a tail, the scan's result is the reference:
every row the `WHERE` keeps, sorted by a stable sort from row id order, then cut.

- **No `LIMIT`**: the same rows, in the order of the keys. Rows that tie are the same
  rows, in any order.
- **A `LIMIT`, no key**: the same rows in the same order, by any access. An index
  plan evaluates the filter only for rows the scan also evaluates (those of its
  ranges, up to the last row kept), so it never fails where the scan runs.
- **Keys and a `LIMIT`**: the window's rows have the reference's keys, position for
  position. A row that ties with no row outside the window is in both. Among rows
  that tie across the window's edge, any may be kept.
- **With a total order**, a unique column as the last key, every plan gives the
  reference's rows in the reference's order.
- **Errors.** The sort path evaluates the filter and the keys for every row; the
  index path stops. So the index path can give rows where the sort path fails, as an
  index plan could before. With a total order it never fails where the sort path
  runs: it evaluates the filter for a subset of the rows, and the outputs for the
  same rows. With ties at the edge it can, if the tied row it keeps fails in an
  output.
- **A write** is the same with "the rows written" for "the rows".

The random tests append `id` to every `ORDER BY` for a row-for-row check, and a test
of its own holds the looser rule for ties.

**The guide's promise** ("The same rows as a scan, for every query a scan runs
without an error", and the same of a write's `WHERE`) gains: "but which of the rows
that tie at a `LIMIT`'s edge".

## 14. The plan and the executor

**`plan.rs`**:

```rust
Node::Query  { source, access, filter, output, order: Vec<Key>, window: Option<Window> }
Node::Update { table, access, filter, set, order: Vec<Key>, window: Option<Window> }
Node::Delete { table, access, filter, order: Vec<Key>, window: Option<Window> }

/// A sort key: its value for a row, the collation a TEXT one is compared by, and
/// whether it is `DESC`.
struct Key { value: Bound, collation: Option<String>, descending: bool }

/// `LIMIT count OFFSET offset`, settled when the plan is made.
struct Window { offset: u64, count: u64 }

enum Ids { Any, Sorted, InIndexOrder, InReverseOrder }
```

The new fields come after the old, so that the tests' cuts of the `Debug` form
(`picking`'s `access` and `filter` helpers) stand. A plan with no tail shows `order:
[], window: None`.

**What a plan asks of the ids**, where its access is an index:

| The statement has | `ids` |
| --- | --- |
| No tail | `Any`, as today |
| Keys, no `LIMIT` | `Sorted` |
| A `LIMIT`, no key | `Sorted` |
| Keys and a `LIMIT`, and the index holds the order | `InIndexOrder` or `InReverseOrder` |
| Keys and a `LIMIT`, and it does not | `Sorted` |

`Ids::InIndexOrder` loses its `expect(dead_code)`; `Sorted` has none.

**`plan/order.rs`**, new: the keys (section 3), the window (section 5), whether an
index holds the order (section 8), and the index for the order alone (section 11).
Its entry is called by `query::checked`, `write::update` and `write::delete` after
the `WHERE` is bound and `index::pick` has run. The keys are bound with the
statement's binder; the `LIMIT` and the `OFFSET` with a second one, made after it
with no columns and the same `Uses`, so that the parameters are still numbered in the
order of the text. `plan/index.rs` gives it what it
needs to see of an access: which columns the ranges fix, and `can_open`.

**The order of refusals**, for a query: the parts not run, in the order written
(`check_parts`, now without the tail); the forms of the expressions, in the select
items, the `WHERE`, the `ORDER BY` items, the `LIMIT` and the `OFFSET`, a position
among them at its item; the table; the select items; the `WHERE`; each key, left to
right; the `LIMIT`; the `OFFSET`; a value no parameter used. For a write the same,
with its assignments where the select items stand.

**`exec.rs`** is 391 lines, so the new code goes in **`exec/order.rs`**:

- The pipeline of section 7, called by `query`, `update` and `delete` when the node
  has a tail; a node with none takes today's path.
- The sort, the heap and the comparison of two rows' keys.
- The budget of section 9, which is above `read`: it needs the keys, and `read` knows
  only an access.
- **`read`'s `each` says whether to go on** (`ControlFlow<()>`, or the like), and
  every read obeys: the scan, a system table, by id, the walk, and in the index's
  order.
- **`read_index` keeps `InIndexOrder` strict**, as `oracle` and `reads` assert it
  (the index's key, then the row id), and gains `InReverseOrder`, its mirror. A plan
  that asks for either is run by the budget, which calls `read` with that value and
  then, if it gives up, with `Sorted`.
- `exec::insert` runs its source query through the same entry as a query, in place
  of taking the node apart.

**Errors.** No new variant:

| Error | From |
| --- | --- |
| `Unsupported` | A position in `ORDER BY`; a form of expression not run, in a key, a `LIMIT` or an `OFFSET` |
| `Name` | `NoColumn`, `NoTable` (a qualifier), `Ambiguous` (two aliases, or two columns), `NoCollation` |
| `Invalid` | A `LIMIT` or an `OFFSET` below zero, or NULL; two collations written in one key's comparison |
| `Type` | A `LIMIT` or an `OFFSET` that is not an INTEGER; an operand inside a key |
| `Evaluation` | A key, for a row the filter keeps; a `LIMIT` or an `OFFSET`, when the plan is made |
| `Parameter` | As in a query |
| `Db` | As now; `NoCollation` from an index the handle cannot open |

**What `sql` names of `tables`**, added: `Tx::index_range_rev`.

## 15. The source

| File | Change |
| --- | --- |
| `src/sql/plan.rs` | `Key`, `Window`, the two fields of three nodes, `Ids::InReverseOrder` |
| `src/sql/plan/order.rs` | New: the keys, the window, an index that holds the order, the index for the order alone |
| `src/sql/plan/query.rs` | `check_parts` and `check_forms`; the aliased items kept for the keys; the call |
| `src/sql/plan/write.rs` | `check_order_limit` removed; the forms of the tail; the call |
| `src/sql/plan/index.rs` | The fixed columns of an access, and `can_open`, visible to `order.rs` |
| `src/sql/expr/bind.rs` | The collation of one TEXT operand, for a key |
| `src/sql/exec.rs` | `read` that can stop; `InReverseOrder`; the calls into `exec/order.rs` |
| `src/sql/exec/order.rs` | New: the pipeline, the sort, the heap, the budget |
| `src/sql.rs` | The module's documentation |
| `src/collections/fixed_list.rs` | `range_rev` |
| `src/model/tables/index.rs`, `handle.rs` | `Ix::range_rev`; `Tx::index_range_rev`, `View::index_range_rev` |

Nothing in `sqlparse`, `magoi`, the merge or the stored formats.

## 16. Tests

**The layer** (`src/sql/tests/`, on the simulated cluster), new topics:

- **`order`**: each type's order against `reference_cmp`, NULLs and both
  directions; two and three keys; the collation of a key (written, the column's,
  `binary`, and one the handle lacks, with `Collations::without`); an alias found
  before a column, two aliases `Ambiguous`, an alias inside an expression not seen,
  an alias that carries a `COLLATE`, an aliased parameter used once; a position
  refused at its literal, in parentheses too; constant keys dropped, read from the
  plan's `Debug` form; a key that fails; ties in row id order by a scan and through
  an index; a system table; a dropped and an added column; a large value as a key;
  `create_plan` reading no row.
- **`limit`**: 0, 1, the row count, one past it; an `OFFSET` at each edge; `w`
  saturating; a value below zero, NULL, typed NULL, of another type, a column's
  name, a parameter, a fold that fails (from `create_plan`); a `LIMIT` alone in row
  id order by a scan and through each index, with `ids: Sorted` in the plan, at a
  factor of 0 and of `u64::MAX`; the read stopping, by a count of what `Tx::rows`
  gave, as `reads` counts a walk; a filter's error past the last row kept not
  raised; an output's error outside the window not raised, and one inside raised; a
  key's error outside the window raised.
- **`held`**: every row of section 8's table and of section 11, from the plan's
  `Debug` form; a statement with no `LIMIT` never asking for the index's order; an
  index the handle cannot open passed over; the rows read by id counted, exactly
  `w` with no filter left; the budget at its edge, one row either side, by a factor
  the test sets; a statement that gives up returning the sort's rows, none twice;
  `w` past the budget going straight to the sort; several ranges; NULLs in the key;
  backwards over several ranges.
- **`order_oracle`**: `oracle`'s twins and `model`'s rows. Random `WHERE`s as
  `oracle` makes them, random keys (an index's columns in order, other columns,
  `model`'s random expressions, both directions, a written collation now and then),
  with and without a random `LIMIT` and `OFFSET`. The reference is `model`'s
  evaluator and a sort the test writes with `reference_cmp`. With `id` as the last
  key: the scan's twin gives the reference's rows in its order, or the same error;
  the indexed twin gives the scan's, at a factor of 0, of `u64::MAX` and of
  `WALK_FACTOR`, by section 13's rule where the scan fails. Without it: section 13's
  rule for ties.
- **`write_oracle` and `write_model`**, extended: an `UPDATE` and a `DELETE` with a
  `LIMIT` alone, and with keys, a `LIMIT` and an `OFFSET`; the same rows written by
  the scan's twin and the indexed one, and by the model.
- **`update`, `delete`, `insert`**: each tail's form, `rows_changed`, the plan's
  `Debug` form; an `INSERT`'s source with a tail, and the ids its rows take.
  **`atomic`**: a key that fails at the last row changes nothing. **`halloween`**:
  `UPDATE t SET k = k + 100 ORDER BY k LIMIT 3` through the index on `k`.
- **`oracle` and `reads`**: `InReverseOrder` beside `InIndexOrder` in the reads each
  runs on every index plan, in the reverse of the index's order.
- **`depth`**: the tallest expressions as a key, a `LIMIT` and an `OFFSET`, of a
  query, a write and a source query, on 448 and 384 KiB.

**Below the layer**: in `collections`' `fixed`, `range_rev` against `range`
reversed over random ranges, lengths across a piece's edge, the pieces it reads, and
an error that ends it; in `tables`' `indexes`, `index_range_rev` against
`index_range` reversed for random bounds, both forms of slots, on a `Tx` and a
`View`.

**Tests that pin the refusal today, rewritten**: `sqltests/refused/query.sqltest`
(four places), `sqltests/refused/writes.sqltest` (the tests `order-by-and-limit` and
`order-by-and-limit-come-first`, and two lines of a source query),
`src/sql/tests/pipeline.rs` (`UPDATE users SET a = 1 LIMIT 1`) and
`src/sql/tests/system.rs` (two cases).

**The script files.** No new folder (assumption 13, your decision): each case goes
into the folder it belongs to, in a new file where the subject is new and in the file
that is there where it adds to one. So `folders!` is unchanged, and so is the list of
folders in `docs/sqltest.md`, section 10, but for what each row says its folder holds.
Every result of a statement with an `ORDER BY` is under `@rows ordered`.

| File | New | What goes in it |
| --- | --- | --- |
| `select/order-by.sqltest` | Yes | The order of each type, NULLs, both directions, several keys, aliases, a constant key, ties by a scan |
| `select/limit.sqltest` | Yes | The counts and offsets, the row id order of a `LIMIT` alone, each refusal of a value with its span, what is evaluated for which rows |
| `select/system.sqltest` | No | A system table with an `ORDER BY` and a `LIMIT` |
| `compare/collations.sqltest` | No | The collation of a sort key: written, the column's, `binary`, through an alias |
| `compare/types.sqltest`, `compare/numbers.sqltest` | No | The order of the REALs at their edges (`-0.0`, the NaNs by `@insert`), where the comparisons of those values are |
| `params/params.sqltest` | No | `LIMIT ?` and `OFFSET ?`, their numbering after the `WHERE`'s, `ORDER BY ?` ordering nothing |
| `index/order.sqltest` | Yes | Section 8's table by its rows, on tables with a key and an index of two columns; section 11's; a `LIMIT` alone through an index giving the scan's rows |
| `writes/update.sqltest`, `writes/delete.sqltest` | No | Each tail on the statement, read back; `@changed` |
| `writes/insert.sqltest` | No | A source query with a tail |
| `refused/query.sqltest` | No | What is still refused: a position, and the order of refusals with the tail in it |
| `refused/writes.sqltest` | No | The same for a write |
| `grammar/` | No | Nothing: the tail parses there already |

- **A script cannot see a plan**, so `index/order.sqltest` holds the rows alone; the
  `ids` a plan asks for is `held`'s, in Rust.
- **A file holds a few dozen tests at most** (`.claude/rules/sqltest.md`). The fullest
  of these today is `writes/insert.sqltest`, with 15; a file that would pass the rule
  is split in its own folder.
- **No other file should change**: none has a tail but to be refused. Step 1 reports
  any that does.

**Deliberate breaks**, each made, seen to fail a named test, and put back (the file
touched after):

- NULLs put last ascending; `DESC` leaving NULLs first; the second key ignored; a
  TEXT key compared by `binary` whatever its collation.
- An alias looked for after the columns; an alias's `COLLATE` dropped.
- The heap's order of arrival left out; the window one row early and one late at
  each edge; the offset taken after the count.
- The outputs evaluated for every row; the read not stopped at `w`.
- A `LIMIT` alone through an index read as `Any`.
- An index taken as holding the order with a column between skipped, with two
  directions, with a written collation, and with a first column of several points.
- The ranges read backwards in forward order; each range backwards but the ranges
  forwards.
- A budget that never runs out; a statement that gives up and keeps the rows it had.
- An index the handle cannot open picked for the order.
- `range_rev` one slot off at a piece's edge.

## 17. Documentation

- **`docs/client/sql.md`**:
  - The opening and section 4's `SELECT`: the syntax line, rows for the three parts,
    aliases in `ORDER BY`, the order of refusals, what a sort costs and holds, and
    "No order is promised" rewritten: none without an `ORDER BY`; row id order with a
    `LIMIT` alone; ties.
  - "Reading through an index": an index that holds the order, the budget, the index
    for the order alone, the plan's `Debug` form with `order`, `window` and the four
    `ids`, and the promise restated (this plan's section 13).
  - The writes: the tail on `UPDATE` and `DELETE`, and the order an `INSERT`'s source
    gives.
  - Section 5.3: a `COLLATE` in a sort key, and where the order of each type is
    said. Section 5.6: what is evaluated for which rows.
  - Section 9: what is still not done. Section 10: rule 7, and a rule to name a
    unique column last where the rows must be the same every time.
  - Every snippet run, as `.claude/rules/client-guide.md` says.
- **`docs/client/tables.md`**: `index_range_rev`. **`docs/client/collections.md`**:
  `range_rev`.
- **`docs/client/introduction.md`**, section 4: its lines on `db::sql`, if they list
  what a query has.
- **`.claude/rules/sql.md`**: this plan among its paths and its plans; the tail
  among what the layer runs; `plan/order.rs`, `exec/order.rs`, the nodes' fields,
  the four `Ids`; `Tx::index_range_rev` among what `sql` names; the new tests;
  "Adding a statement" (a statement that reads rows takes the tail's pipeline).
- **`.claude/rules/tables.md`** and **`collections.md`**: the two calls and their
  tests.
- **`.claude/rules/sqlparse.md`**: its line on what `db::sql` refuses ("a write's
  `ORDER BY` and `LIMIT` among it").
- **`.claude/rules/sqltest.md`** and **`docs/sqltest.md`**: what `select/`, `index/`,
  `compare/`, `params/`, `writes/` and `refused/` now hold (no folder is added), and
  the count of tests.
- **`CLAUDE.md`**: the `sql.md` line of "Three kinds of work", the lines on
  `.claude/rules/sql.md` and `sqlparse.md` under "Architecture", and "Plans not built
  yet".
- **`docs/remaining_work.md`**: sections 1 and 5, and section 7's step 2.
- **`src/sql.rs`**: the module's documentation.

## 18. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo
fmt`. No step makes a commit.

1. **The sort.** A query's `ORDER BY`: the keys, aliases, the position refused, the
   collation; `Key` and the nodes' `order`; the pipeline with its sort, the read
   under it `Sorted`; the outputs after it. `LIMIT` is still refused.
   - Tests: `order`; `select/order-by.sqltest`, and the sort keys' cases in
     `select/system.sqltest` and `compare/`; the refusals of `ORDER BY` rewritten.
   - Done when: the checks pass, and `SELECT name FROM system.tables ORDER BY name
     DESC` gives its rows in order in a script file.
2. **`LIMIT` and `OFFSET`.** The window, settled in the planner; the heap; a read
   that can stop; a `LIMIT` alone in row id order.
   - Tests: `limit`; `select/limit.sqltest`, and the tail's parameters in
     `params/params.sqltest`; the refusals of `LIMIT` rewritten.
   - Done when: the checks pass, and `SELECT * FROM t WHERE a > 0 LIMIT 3` gives the
     same three rows by a scan and through an index on `a`.
3. **The writes.** The tail on `UPDATE` and `DELETE`; `check_order_limit` removed.
   - Tests: the tail in `update`, `delete`, `insert`, `atomic` and `halloween`;
     the tail's cases in `writes/update.sqltest`, `delete.sqltest` and
     `insert.sqltest`; `refused/writes.sqltest` rewritten.
4. **An index that holds the order, forwards, with the budget.** Section 8 for
   ascending keys, `InIndexOrder` asked for, section 9.
   - Tests: `held` for ascending keys; `index/order.sqltest`.
   - Done when: the checks pass, `SELECT * FROM t WHERE a = 1 ORDER BY b LIMIT 10` on
     an index `(a, b)` shows `ids: InIndexOrder`, and its test counts ten rows read.
   - **A gate for you**: the report gives, on a table of some tens of thousands of
     rows on the development PC, the time of `ORDER BY k LIMIT 10` by the index path
     and by the sort, and of the worst case, a filter that keeps nothing, with the
     budget and with the sort alone. It is a first look. You decide whether the
     budget stays at `n / WALK_FACTOR`, takes a number of its own, or waits for a
     run on the second machine.
5. **An index for the order alone.** Section 11.
   - Tests: its part of `held` and of `index/order.sqltest`.
6. **Backwards.** `range_rev`, `index_range_rev`, `InReverseOrder`, descending keys
   in sections 8 and 11.
   - Tests: the two below the layer; `held`, `oracle` and `reads` with the reverse.
   - Done when: the checks pass, and `ORDER BY k DESC LIMIT 10` with an index on `k`
     counts ten rows read.
7. **The random tests.** `order_oracle`, `write_oracle` and `write_model` extended,
   `depth`.
   - Done when: the checks pass and every deliberate break has been made and put
     back.
8. **The guide and the tidy-up.** Section 17, the guide's snippets run, the list of
   what `src/sql/` names of `tables`, `docs/remaining_work.md`.

## 19. Later, and not part of this plan

- **A count of a range** (the index-picking plan, section 14), so that the planner
  can weigh the `WHERE`'s index against the one that holds the order, and the
  executor can skip an index path it can see is too wide.
- **The order as a line of the picking rule**: of two indexes the `WHERE` ranks
  alike, the one that holds the order.
- **An index that holds the first keys**, with a sort inside each group of rows equal
  in them.
- **Keys past a unique index's columns** dropped, where none of the columns is NULL.
- **Carrying on in place of starting again**: everything the index path has not yet
  read sorts after everything it has, so the rest could be read by a walk, sorted,
  and put after the rows already kept.
- **An index path without a `LIMIT`**, for a result read as the caller asks: with
  the first rows wanted first, the index's order pays.
- **Ties settled**: the row id as a last key of every sort, and the index path
  taken only where the index gives ties that way.
- **`NULLS FIRST` and `NULLS LAST`**, a position in `ORDER BY` if you want one, and
  `LIMIT a, b`: each is the grammar's first.
- **Indexes in descending order**, which need `tables` first
  (`docs/remaining_work.md`, section 7, "Outside the order").
- **A sort larger than memory.**
- **A read of chosen columns**, so that a sort does not hold the large values it
  does not sort by (the expressions plan, section 18).
- **A key compared without finding its collation by name each time** (the same
  section).
- **`DISTINCT`, `GROUP BY` and aggregates** (step 4 of the order): their `ORDER BY`
  sorts the rows they make, not the table's, so the keys are then bound against the
  result. This plan's keys are bound against the source.
- **`@plan` in the script files**, so that a script can assert `ids`.
- **A scenario in the load tool**, and `WALK_FACTOR`'s number from the second
  machine.

## 20. What I checked

**Read:** `CLAUDE.md`; `docs/remaining_work.md`, whole; `.claude/rules/sql.md`,
`tables.md`, `sqlparse.md`, `sqltest.md`, `client-guide.md`, `collections.md` and
`model.md`; `docs/sql-writes-plan.md`, its opening, sections 1 to 4 and 10 to 20 and
its assumptions; `docs/index-picking-plan.md`, its opening, sections 4 and 6 to 15
and its assumptions; `docs/client/sql.md`, section 4 as far as the writes, section
5.3, and sections 9 and 10; `src/sql/plan.rs`, `plan/query.rs`, `plan/write.rs`,
`exec.rs` and `expr.rs`, whole; in `expr/bind.rs`, `Typed`, `Origin`, `Binder`,
`bind`, `column`, `collate`, `by`, `collation` and `fold`; in `sqlparse/src/ast.rs`,
`Query`, `Select`, `Limit`, `SelectItem`, `OrderByItem`, `SortOrder` and `Ident`; in
`sqlparse/src/parser.rs`, `parse_limit` and `parse_order_by_item`; in
`src/model/tables/handle.rs`, `index_from`, `index_range`, `index_len`, `index_at`,
`get` and `rows`; in `index.rs`, `len`, `at`, `range`, `range_as`, `compare_value`
and `IndexRows`; in `src/collections/fixed_list.rs`, `get`, `iter`, `range` and
`FixedIter`; `Collations::compare`'s signature; in `src/sql/tests/`, `picking`'s two
helpers that cut the `Debug` form, and `oracle`'s head, `access_of` and
`in_index_order`.

**Run:** searches only. `ORDER BY` and `LIMIT` in `sqltests/`, `src/sql/tests/` and
`src/sqltest/` (the tests section 16 lists as pinning the refusal); `InIndexOrder`
in `src/` (the plan, the executor, `oracle.rs` and `reads.rs`); `@rows ordered` in
`docs/sqltest.md` (there already). `git log -1 --format=%h` gave `4510513`. Nothing
was compiled.

**Not checked:**

- **What other databases do**, which is from memory and not looked up: that SQLite
  and PostgreSQL find an output's alias before a column for a bare name in `ORDER
  BY`, and only there; that SQLite and MySQL put NULLs first ascending and
  PostgreSQL and Oracle last; that SQLite reads a negative `LIMIT` as no limit and
  PostgreSQL refuses it; that PostgreSQL reads `LIMIT NULL` as no limit.
- **The cost of a search against a walk**, in numbers: the 24 and the 40 are the
  index-picking plan's, and `WALK_FACTOR` is still the unmeasured 16. Step 4 takes a
  first look.
- **How `FixedIter` is best read backwards**: I read its one buffer and its `next`,
  not `Reader::read_vec` below it.
- **How the binder answers a column's name bound against no columns**, with a
  qualifier (`LIMIT t.a`): the writes plan left the same unchecked for `VALUES`, and
  its step found the answer; I did not look it up.
- **That `insert_rows` gives a batch's rows rising ids in the batch's order**:
  section 12 says an `INSERT`'s source with an `ORDER BY` shows in the ids. Step 3
  runs it.
- **The Rust tests that read the `Debug` form of an `Update` or a `Delete`** whole:
  two new fields at the end may change their text. Step 1 or 3 reports each.
- **How `picking` and the walk in `plan/index.rs` best show the fixed columns** to
  `order.rs`: `Walk` has `points`; I did not read `pick`'s body, nor `can_open`'s.
- **`src/sql/tests/model.rs`, `write_model.rs` and `write_oracle.rs`**, past
  `.claude/rules/sql.md`'s account of them: section 16 has them extended.
- **`docs/client/sql.md`** outside the sections named, and
  `docs/client/introduction.md`, `tables.md` and `collections.md`, for what section
  17 says of them.
- **That the heap of section 7 is as simple as it reads**: a bounded heap that
  equals a stable sort and a cut needs the order of arrival in its comparison. The
  `order_oracle` test against a plain sort is the check.
- **Whether a system table's read gains anything by stopping**: its rows are made
  from the schemas before the first is given.
- **`.claude/rules/sqltest.md` and `docs/sqltest.md`**: the first I read with its
  long lines cut short, and the second I only searched, for `@rows ordered` and the
  table of expectations. Section 16's files rest on that, and on the names and the
  counts of tests of the files in the folders it adds to: I did not read those files,
  so where a case best sits inside each is the build's to find.
- **`docs/sql-expressions-plan.md`**, past its headings: its sections 6 and 18 I
  know from `.claude/rules/sql.md` and `docs/remaining_work.md`.

## Assumptions

You answered all thirteen on 25 November 2026, each put to you as a question with its
other choices. Twelve are **confirmed** as written. One you changed afterwards, marked
**(decided)** with what you chose: 13. The plan above builds what you chose. None is
open.

1. **NULLs come first ascending and last descending**, the index's order, and
   nothing in the dialect moves them. *Other choice:* NULLs last ascending. An index
   then holds the order of a column only where no row of the ranges is NULL, which
   the planner cannot know for a column that allows it.
2. **A bare name in `ORDER BY` finds a select item's alias before a column**, as the
   whole item only, and the key takes the item's `COLLATE`. *Other choices:* a
   column first, then an alias; or no alias at all, as in a `WHERE`.
3. **A bare integer in `ORDER BY` is refused** (`Unsupported`). *Other choices:* it
   is the position of a result column, as in most SQL; or it is the constant it
   reads as, and orders nothing.
4. **Ties come in no promised order.** *Other choice:* the row id is the last key of
   every sort, and an index is read in its order only where it gives ties that way
   (forwards, with every column of the index among the keys or fixed), so that a
   statement gives the same rows by every plan, at the price of most index paths.
5. **A `LIMIT` and an `OFFSET` are settled when the plan is made**: below zero or
   NULL is `Invalid`, and one that cannot be computed is `Evaluation` from
   `create_plan`. *Other choices:* NULL means no limit, which suits `LIMIT ?` with a
   count the caller may not have; a failing one is `Invalid`; or the plan holds the
   expressions and `execute` evaluates them, so that `Evaluation` stays an error of
   the run alone.
6. **A `LIMIT` with no `ORDER BY` takes rows in row id order**, in a query and in a
   write: how I read "Step 2 settles the order of a read" (the writes plan, section
   10). *Other choices:* the first rows of whichever read the plan makes, nothing
   promised, which is cheaper through an index and gives a write different rows by
   different plans; or that for a query, with a write's `LIMIT` refused unless it has
   an `ORDER BY`.
7. **The outputs and the assignments are evaluated for the window's rows alone**,
   after the sort, which holds whole rows. *Other choice:* the outputs are evaluated
   for every row before the sort, which then holds results in place of rows: less
   memory where the outputs are small, and an error for a row that is never
   returned.
8. **A statement with no `LIMIT` always sorts**, and an index's order is used only
   with one. *Other choice:* the index path whenever the ids gathered are few; it
   saves a sort of a few rows.
9. **The index path has a budget of `n / WALK_FACTOR` rows read by id, and starts
   again on the sort path past it.** *Other choices:* no budget, so that `WHERE rare
   ORDER BY k LIMIT 10` can cost many scans; the index path only where no filter is
   left; or a number of its own, measured at step 4.
10. **The index the `WHERE` picked is kept when another holds the order.** *Other
    choice:* with a `LIMIT`, the index that holds the order first, and the `WHERE`'s
    index with a sort when its budget runs out: better when the `WHERE` keeps most
    rows, and a wasted budget when it keeps few.
11. **An index is picked for the order alone** when the `WHERE` gives the planner
    nothing, with a `LIMIT` (section 11). *Other choice:* not in this build, and
    `ORDER BY k LIMIT 10` with no `WHERE` scans and sorts.
12. **A descending order is read through two new calls below the layer**,
    `FixedList::range_rev` and `index_range_rev`, against "The planner and the
    executor". *Other choices:* the layer gathers a range's ids and goes through them
    backwards, reading every slot of the ranges; or a descending `ORDER BY` always
    sorts.
13. **(decided) No new folder of script files**: the cases go into the folders that
    are there, as each belongs (section 16's table). *Other choice, as first written
    and first confirmed:* one folder, `order/`, with four files.

## Implementation notes

Built on 25 November 2026, all eight steps, against `4510513` with the working tree as
the plan left it. The steps share one pipeline, so they were built together and checked
as a whole: `cargo test` (948 tests of the library, 269 script tests), `cargo clippy
--all-targets -- -D warnings` and `cargo fmt --check` pass, the files back in CRLF. No
commit was made.

### What each step built

1. **The sort.** `plan/order.rs` (`check_forms`, `keys`, `alias_of`), `Key` and the
   nodes' `order`, `Typed::key_collation`, and in `exec/order.rs` the sort path: each
   kept row keyed, held, sorted; the read under it `Sorted` through an index. The
   outputs are made after the sort, for the rows returned. Script cases in
   `select/order-by.sqltest`, `select/system.sqltest` (`SELECT name FROM system.tables
   ORDER BY name DESC` gives its rows in order), `compare/collations`, `compare/types`
   and `compare/numbers`; the refusals of `ORDER BY` rewritten.
2. **`LIMIT` and `OFFSET`.** `window` and `settle` in the planner, `Window`, the heap,
   `read`'s `each` returning `ControlFlow<()>` in every read (the scan, a system table, by
   id, the walk, the index's order), a `LIMIT` alone (`first`) in row id order, `Sorted`
   through an index. `SELECT * FROM t WHERE a > 0 LIMIT 3` gives the same three rows by
   a scan and through an index on `a` (`limit`, and `select/limit.sqltest`).
3. **The writes.** `check_order_limit` removed; `tail_of` in `plan/write.rs`; `update`
   and `delete` take their rows through `exec::taken`, the window's alone.
4. **An index that holds the order, with the budget.** `held`, `access`, `in_order` and
   the give-up in `rows`. `SELECT * FROM t WHERE a = 1 ORDER BY b LIMIT 10` on an index
   `(a, b)` shows `ids: InIndexOrder`, and `held::the_budget` counts the rows read by id:
   exactly `w` with no filter left. **The gate** is below.
5. **An index for the order alone.** `for_the_order`.
6. **Backwards.** `FixedList::range_rev`, `Ix::range_rev`, `Tx::index_range_rev` and
   `View::index_range_rev`, `Ids::InReverseOrder` in `read_index` (the ranges last to
   first, each backwards), descending keys in `held` and `for_the_order`. `ORDER BY k
   DESC LIMIT 10` with an index on `k` reads ten rows by id (the same count in
   `the_budget`, backwards).
7. **The random tests.** `order_oracle` (new), `write_oracle` and `write_model`
   extended, `depth`; the deliberate breaks, below.
8. **The guide and the tidy-up.** `docs/client/sql.md`, `tables.md`, `collections.md`
   and `introduction.md`; `.claude/rules/sql.md`, `tables.md`, `collections.md`,
   `sqlparse.md` and `sqltest.md`; `docs/sqltest.md`; `CLAUDE.md`;
   `docs/remaining_work.md`; `src/sql.rs`'s documentation.

### The step 4 gate: a first look, and your decision

On the development PC, release build, a local system in the single shape, a table of
50,000 rows (`k` a permutation of the ids, indexed; `f` 0 in every row), each statement
run seven times, the median:

| Statement | Read | Time |
| --- | --- | --- |
| `ORDER BY k LIMIT 10` | the index path, `InIndexOrder` | 0.18 ms |
| `ORDER BY k + 0 LIMIT 10` | the sort alone (a scan) | 21.1 ms |
| `ORDER BY k DESC LIMIT 10` | the index path, `InReverseOrder` | 0.18 ms |
| `WHERE f = 1 ORDER BY k LIMIT 10` | the budget spent (3,125 rows by id), then the sort | 68.9 ms |
| `WHERE f = 1 ORDER BY k + 0 LIMIT 10` | the sort alone | 24.7 ms |

The worst case throws away about 44 ms, 1.8 scans' worth: a row read by id cost about
14 µs here, some 33 rows walked, between the plan's 24 and 40. That is inside the plan's
estimate of 1.5 to 2.5 scans. The choice was whether the budget stays at `n /
WALK_FACTOR`, takes a number of its own, or waits for a run on the second machine.
**Your decision** (25 November 2026): it stays at `n / WALK_FACTOR`, as built. The
example that timed it was a throwaway, deleted after the run.

### The choices the plan left open, and where the build departs

- **The messages**: `` `LIMIT` takes an INTEGER `` (`Type`), `` `LIMIT` is below zero ``
  and `` `LIMIT` is NULL `` (`Invalid`), the same for `OFFSET`; `a column's position in
  ORDER BY` (`Unsupported`) at the literal, whose span takes in the parentheses of
  `(2)`.
- **The aliases**: an item named with `AS` keeps its `Typed` (`order::Alias`), and its
  output is given a clone of the bound value, only when the query has an `ORDER BY`. An
  alias is found by spelling, then, unquoted, without regard to ASCII case; several of
  either are `Ambiguous` (two items `AS k`, or `AS Ab` and `AS aB` for `ab`).
- **The fixed columns**: `index::pick` returns a `Picked`, its `fixed` the positions of
  the index's columns whose walk took exactly one point, in place of showing the `Walk`
  to `order.rs`. Rule 4 of section 8 is built as: the keys left are, in order, the first
  of the index's columns that are not fixed. A column of one point after one of several
  (`a IN (1, 2) AND b = 3`) is fixed too, which the rule allows: every range holds it.
- **Every key fixed**: the plan's keys are emptied and the read is `Sorted`, a `LIMIT`
  alone, as section 8 says.
- **The budget's test**: before the index path, `by_id(w, n, factor)`; after each row
  read, the read gives up if `by_id(seen + 1, n, factor)` is false, unless that row
  filled the window. Giving up over an index read whole (section 11) sorts by a scan;
  over ranges, it reads them again as `Sorted`, by id or by a walk as `by_id` says.
- **`LIMIT 0`** returns before anything is read, `index_len` included; a write still
  makes its empty batch call.
- **The heap** is a `BinaryHeap` of entries ordered by the keys, then by the order of
  arrival, the greatest popped once it holds more than `w`. A sort with no `LIMIT`
  holds every row in the same heap, which a stable sort would equal.
- **`FixedIter` has a direction** in place of a second type: `range_rev` returns a
  `FixedIter` that reads each piece ending where the last began.
- **`exec::insert`** runs its source query by `query(tx, &node, factor)`, the query's own
  entry.
- **Counting the rows read**: the plan's tests count "what `Tx::rows` gave, as `reads`
  counts a walk", but the reads of a statement are inside the executor; `exec::note` is a
  test-only, thread-local count of rows read by id (`get`) and given by `Tx::rows` (a
  scan or a walk), which `order`, `limit` and `held` take.
- **The random tests**: `order_oracle` takes from the scan's plan whether its keys all
  fold away, since the executor then runs a `LIMIT` alone, which stops the `WHERE` early;
  its check of ties uses a reference without outputs, since a tied row the index keeps
  in place of another may give its outputs where the other's fail. `write_oracle`'s
  `Tail` and `taken` are `write_model`'s too; `write_oracle` runs 400 statements, not
  300, to keep its counts of what it saw with half of them given a tail, and runs the
  index's plan at `WALK_FACTOR` as well.
- **The script files**: `index/order.sqltest`'s table has keys unique at every window's
  edge, since ties come in no promised order, and a small table never takes the index
  path (the budget, `n / 16`, is below the rows wanted), so its last test grows a table
  to 128 rows by `INSERT ... SELECT`. The files hold 31 tests more, 269 in all; no
  folder was added.
- **Not built from section 16**: "an error that ends it" for `range_rev`. Nothing in the
  tests' support makes a read fail inside an iteration, and the forward iterator has no
  such test either.
- **`depth`**: the tallest expressions as a sort key, a `LIMIT` and an `OFFSET` of a
  query, an `UPDATE`, a `DELETE` and a source query pass on 1 MiB, 448 and 384 KiB (three
  runs each); 320 KiB overflows in the parser, as before.

### The deliberate breaks

Each made, the tests of `sql`, `collections::tests::fixed` and
`model::tables::tests::indexes` run, the file written back (so that cargo builds it
again). Every one failed a named test; the main ones:

| Break | Failed |
| --- | --- |
| NULLs put last ascending | `order::each_type_in_both_directions_and_several_keys`, `held` (three), `order_oracle`, `write_oracle`, `write_model`; `select/order-by`, `compare/types::reals-sorted`, `index/order` |
| `DESC` leaving NULLs first | The same, and `select/order-by::integers-and-reals` |
| The second key ignored | `order` (two), `held` (three), `order_oracle`, `write_oracle`, `write_model`; `select/order-by::several-keys` |
| A TEXT key compared by `binary` whatever its collation | `order::the_collation_of_a_key`, `order_oracle`, `write_oracle`; `compare/collations::the-collation-of-a-sort-key`, `select/order-by::ties`, `writes/` |
| An alias looked for after the columns | `order::aliases`; `select/order-by::an-alias-before-a-column` |
| An alias's `COLLATE` dropped | `compare/collations::the-collation-of-a-sort-key` at first; `order::aliases` once its rows were changed to tell the two orders apart |
| The heap's order of arrival left out | `order` (three, `ties_by_row_id_by_a_scan_and_through_an_index` among them), `order_oracle`; `select/` |
| The window one row early at each edge | `limit::the_window_at_its_edges`, `held` (two), `update`, `order_oracle`, `write_oracle`, `write_model`; `select/`, `index/`, `params/`, `writes/` |
| The window one row late at each edge | Twenty-one Rust tests and four folders |
| The offset taken after the count | `limit::the_window_at_its_edges`, `held` (two), `order_oracle`, `write_oracle`, `write_model`; four folders |
| The outputs evaluated for every row | `limit::what_is_evaluated_for_which_rows`, `limit::the_read_stops_at_the_rows_wanted`, `held::the_budget`, `order_oracle`; `select/limit` |
| The read not stopped at `w` | `limit` (two); `select/limit` |
| A `LIMIT` alone through an index read as `Any` | `limit::a_limit_alone_takes_the_rows_of_lowest_id_by_any_access`, `update`, `delete`, `order_oracle`, `write_oracle` |
| Held with a column between skipped | `held::section_8s_table`, `held::an_index_for_the_order_alone` |
| Held with two directions | `held::section_8s_table`, `order_oracle` |
| Held with a written collation | `held::section_8s_table`, `held::an_index_for_the_order_alone` |
| Held with a first column of several points | `held` (three) |
| The ranges read backwards in forward order | `held` (four), `oracle`, `reads::the_two_reads_agree`, `order_oracle`, `write_oracle`; `index/order` |
| Each range backwards but the ranges forwards | `held` (three), `oracle` |
| A budget that never runs out | `held::the_budget` |
| A statement that gives up keeping the rows it had | `held::the_budget`, `order_oracle`; `index/order::a-table-large-enough-for-the-index-path` |
| An index the handle cannot open picked for the order | `held::an_index_for_the_order_alone` |
| `range_rev` one slot off at a piece's edge | `fixed::range_rev_reads_backward_in_the_same_pieces` |

### The guide

`docs/client/sql.md`'s five snippets, the new one of "Sorting and the window" among
them, were compiled and run as written, in order, on a local system (a throwaway
example, deleted after the run). `tables.md` and `collections.md` gained no snippet.

### The review

One reviewer (Fable), read-only, on the working tree, with a differential probe of its
own (about 180,000 statements on a scratch copy, every plan against the sort cut by
hand at four factors): no wrong result found. Its findings, and what was done:

- **Fixed**: `ORDER BY -9223372036854775808` was refused as a column's position, since
  the parser makes that one negative number a literal; it is now a negation, as `-1`
  is, and a constant (`order::positions_and_constant_keys`,
  `select/order-by.sqltest::a-constant-key`).
- **Fixed, the documentation**: `index_range_rev` reads "in the same pieces" (it reads
  pieces that end where the last began, which match `index_range`'s only for a whole
  number of pieces), in `docs/client/tables.md` and its rustdoc; in `docs/client/sql.md`,
  `ORDER BY k LIMIT 10` reading ten rows holds on a table of more than 160 rows, a
  qualifier in a `LIMIT` is `NoTable`, and an `ORDER BY` whose keys all fold away leaves
  `ids: Any`.
- **Fixed, the tests**: `held::section_8s_table` pins a column of one point after one of
  several as fixed (`a IN (0, 1) AND b = 'c'`, held for `ORDER BY a, c` and backwards,
  not for `ORDER BY c`); `limit`'s documentation no longer claims to test `w`
  saturating, which no pair of `i64` values reaches.
- **A departure, recorded here**: section 3 puts `NoCollation` "at the item". For a
  written `COLLATE` the binder refuses it first, at the collation's name, as in a
  comparison; only a column's collation the handle lacks is refused at the item.
- **Declined**: the index path gives up when its ranges end exactly where the budget
  does, and reads the same rows again to sort them. The rows are right, and the cost is
  at most the budget's rows read again, inside the worst case section 9 states;
  telling the two apart needs the read to look one row ahead.
