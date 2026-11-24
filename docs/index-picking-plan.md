# Index picking: design plan

This is a plan for the second section of the query planner in `db::sql`: a query on one
table whose `WHERE` names an indexed column is read through that index. The conjuncts
of the `WHERE` that an index can answer become bounds of `tables::Tx::index_range`, and
the rest stay as a filter on the rows the ranges give. `tables` does not change.

```text
WHERE a = 5 AND b > 2 AND c + 1 = d        index ix (a, b)

  a = 5, b > 2   --> ranges of ix: from Excluded([5, 2]) to Included([5])
  c + 1 = d      --> the residual filter, on the rows of the ranges
```

**Status:** built, all seven steps (24 November 2026); the Implementation notes at the
end give each step's report. Every assumption confirmed (23 November 2026). Written against `4abdb22` with the working tree of 23 November
2026. Section 15 says what I read and what I did not check.

What came from you (23 November 2026):

- **Index picking**: `WHERE` conjuncts become `index_range` bounds, with the rest kept
  as a residual filter.
- **Every index plan returns the same rows as the same query through the scan**, tested
  as the model-against-implementation tests in the repo are.
- **The `Debug` form of `create_plan`'s `Plan`** is how tests assert which index was
  picked.
- **The evaluator must agree with the index's order** (collations, REAL by
  `total_cmp`), settled "in A, before any index is used".
- **Sorting the row ids is optional**: some plans want a sorted set of ids and others
  do not need one. Of the rules I put to you, you chose the one where a plan states a
  need and the executor is free where it states none.
- **A wide range is read by a walk**, which I put to you and you took.

Everything else is mine, and what you would want to decide is listed as fourteen
[assumptions](#assumptions), each with the other choice. **You confirmed all
fourteen** the same day, two of them (2 and 3) after they were changed with you.

**How I read "A".** As the expressions plan (`docs/sql-expressions-plan.md`), the
section before this one. It settled the agreement: its section 6 and assumptions 7 and
8, which you confirmed. Two values of one type are compared by
`tables::Collations::compare`, which is the index's own `compare_value` under a
collation's name, so the layer has no second order to drift; and
`compare::comparisons_give_what_the_index_gives` checks each of `=`, `<`, `<=`, `>`,
`>=` against `index_range` for every type and both collations. Three things it left
are settled here, **in build step 1, a gate that wires nothing into the planner**:

- **An INTEGER against a REAL** is the evaluator's own order
  (`integer_against_real`), which no index keeps. Section 5 turns the constant into a
  place in the column's order.
- **A written `COLLATE` other than the column's** compares by an order the column's
  index does not keep. Such a conjunct never becomes a bound (section 3).
- **The bound shapes the picker makes were never checked**: keys of an index's first
  columns, NULLs left out of a range with no lower bound, both forms of slots. Step 1
  checks each against the evaluator through direct `index_range` calls.

You confirmed this reading (23 November 2026).

In short:

1. **One index a query, picked by rule** from the table's schema: no row is read to
   pick it, and `create_plan` still reads none.
2. **A conjunct is usable** if it compares one column of the table with a constant in
   the order that column's index keeps: `=`, `<`, `<=`, `>`, `>=`, `BETWEEN`, `IN`,
   `IS NULL`, `IS NOT NULL`.
3. **An index's shape**: points on its first columns, then at most one range on the
   next. Each combination of points is one range of `index_range`.
4. **The conjuncts the ranges answer exactly leave the filter.** The others stay, in
   the order written.
5. **A plan says what it needs of the row ids**: a sorted set, the index's order, or
   nothing. Every plan of this build needs nothing, and the executor then counts the
   ids: a few rows are read each by its id, in the index's order, and many are sorted
   and read by one walk of the rows record, in row id order (sections 7 and 8).
6. **The scan stays the oracle**: the same rows for every query the scan runs without
   an error.

Seven build steps: the gate (the bounds and the cut, against the evaluator); the thin
slice (one index, comparisons, the residual); the walk for a wide range; `BETWEEN`,
`IN` and several ranges; INTEGER against REAL switched on; the random tests; the guide
and the tidy-up.

Eleven things are easy to miss:

- **A result's order depends on how many rows matched.** A query that finds few rows
  through an index gives them in the index's order; one that finds many, in row id
  order; so the same query can change its order as the table grows. No order is
  promised, as before.

- **A wide range is not read row by row.** A row read by its id is a binary search of
  the rows record, some twenty entries read to return one, so `WHERE a > 0` on an
  indexed `a` read that way would cost many scans. The executor counts the ids it
  gathered and reads many of them by one walk of the record (section 8). The plan
  still names the index, and does not say which read was used. The number that
  decides, 16, is not measured (assumption 3).
- **A NULL constant is never a key.** `index_range` takes a NULL in a key and finds the
  rows that hold NULL, so `a = ?` given NULL as a bound would return the `IS NULL`
  rows. Such a conjunct stays in the filter (section 3).
- **A range with no lower bound starts after the NULLs**: an index holds NULL first,
  and `a < 5` is not TRUE of a NULL.
- **A query that fails through the scan can give rows through an index**, since fewer
  rows are evaluated. The expressions plan said so (its assumption 15); section 9 has
  the exact rule the tests hold.
- **An index the handle cannot open is passed over.** `tables` opens an index with the
  collation of every one of its columns, so `WHERE a = 1` through an index on `(a, n)`
  would fail on a handle that lacks `n`'s collation, where the scan runs.
- **`n COLLATE nocase = 'a'` on a `binary` column uses no index**, and neither does
  `a + 0 = 5`, `a <> 5`, `NOT a = 5`, `a = b` or `a = 1 OR a = 2`.
- **A system table has no index**, and is always scanned.
- **`compare::comparisons_give_what_the_index_gives` loses its scan side** once a
  query picks an index: it would compare an index with itself. It is rewritten
  (section 11).
- **The plan's `Debug` form changes**: `Scan` becomes `Query`, with an `access`.
- **`UPDATE` and `DELETE` will inherit the picking**: it lives in the executor's read,
  which they are to take.

## 1. Terms

- **Conjunct**: an operand of the `WHERE`'s top `AND`, or the whole `WHERE` if it is
  not an `AND`. The parser merges parenthesised `AND`s into one list, so an operand is
  never itself an `AND`.
- **Usable conjunct**: one that section 3 turns into points or a bound on a column.
- **Point**: a value a column must equal. **Bound**: a lower or an upper limit on a
  column, included or excluded.
- **Range**: a pair of `std::ops::Bound<Vec<Value>>`, the two arguments of
  `Tx::index_range`.
- **Residual**: the filter evaluated for each row the ranges give.
- **Access**: how a query's rows are read: the scan, or ranges of one index.
- **Cut**: a constant's place in a column's order (section 5).

## 2. What changes, and what does not

The query's form, names, types, parameters, errors and result are the expressions
plan's, unchanged. `sql::Error` gains nothing. Three things change:

- **The planner** picks an access after it binds the `WHERE` (section 6).
- **The plan** holds the access, and its `Debug` form shows it (section 7).
- **The executor** reads by the access (section 8).

`tables` is used through three more public calls, `Tx::index_range`, `Tx::index_len`
and `Tx::get`, and gains none (assumption 14).

## 3. Usable conjuncts

A conjunct is usable on column `c` when it is one of these, `k` a `Bound::Const` that
is not NULL, and every `By` it holds (one for a comparison, two for a `BETWEEN`, one
for each element of an `IN`) is the column's order:

| Conjunct | Gives |
| --- | --- |
| `c = k`, `k = c` | A point |
| `c < k`, `c <= k`, `c > k`, `c >= k`; with `k` on the left, the operator reversed | A bound |
| `c BETWEEN k1 AND k2` | A lower and an upper bound, both included |
| `c IN (k1, k2, ...)`, every element a constant | A point for each element that is not NULL |
| `c IS NULL` | The point NULL |
| `c IS NOT NULL` | The lower bound "after NULL" |

- **The column's order.** For `By::Index(collation)`: the collation is the column's
  own (for a column that is not TEXT, `None`). An index of `tables` is always in its
  columns' collations: the layer refuses a key column with another `COLLATE`. For
  `By::Numbers`: section 5's cut, proven in step 1 and switched on in step 5. One
  element of an `IN` in another order (`s IN ('a', 'b' COLLATE nocase)`) keeps the
  whole `IN` in the filter.
- **A constant is a `Bound::Const`**: a literal, a parameter, or an expression the
  binder folded. One that failed to fold (`a = 1 / 0`) is not, and stays in the filter
  to fail when a row reaches it.
- **A NULL constant** makes a comparison or a `BETWEEN` not usable: its value is NULL
  for every row, and the filter drops them. A NULL element of `IN` is left out of the
  points: `c IN (1, NULL)` is TRUE exactly where `c = 1` is. `c IN ()`, or a list of
  NULLs alone, gives no points, so no range and no row (assumption 8).
- **Not usable**: `<>`; `NOT` of anything, `NOT BETWEEN` and `NOT IN`; `OR`; two
  columns compared; a column inside arithmetic, a `CAST` or a `COLLATE` that changes
  its order; a bare BOOLEAN column (`WHERE flag`), `IS TRUE` and `IS FALSE`
  (assumption 6).

Recognising a conjunct is one `match` on the conjunct's own node and its operands'
nodes: nothing recurses, so the stack of the expressions plan's section 12 is not
touched.

## 4. An index's shape

For an index on columns `c1 .. cn`, walk them in order:

1. **If the column has a conjunct that gives points**, take the first written. The
   column has those points; go on to the next column.
2. **Else if it has conjuncts that give bounds**, take the tightest lower one and the
   tightest upper one, compared by `Collations::compare` in the column's collation,
   an excluded bound tighter than an included one of the same value. Stop.
3. **Else stop.**

The index is a candidate if the walk took anything. Its **ranges**: for each
combination `P` of one point from each column that has them, in the index's order with
equal points (by the column's order) kept once:

| The next column has | `from` | `to` |
| --- | --- | --- |
| No bound | `Included(P)` | `Included(P)` |
| A lower bound `lo` | `Included(P + [lo])` or `Excluded(P + [lo])` | `Included(P)`, or `Unbounded` if `P` is empty |
| An upper bound `hi` | `Excluded(P + [NULL])` | `Included(P + [hi])` or `Excluded(P + [hi])` |
| Both | As the lower | As the upper |

- **A key of an index's first columns** is what `index_range` takes: `Included(P)` as
  the end is after the last row whose first columns are `P`, and `Excluded(P + [NULL])`
  as the start is after the last row whose next column is NULL. I read `Ix::compare`
  for this; step 1 proves it.
- **`IS NOT NULL`** is the lower bound `Excluded(P + [NULL])`, the loosest there is.
- **Bounds that cross** (`a > 5 AND a < 3`) need nothing: `index_range` gives no rows
  when the end is before the start.
- **The ranges never overlap, and are in the index's order.** A column's points are
  kept once by the column's order (`'a'` and `'A'` are one point under `nocase`) and
  sorted by it, so two combinations differ in a column, and every range lies inside
  the rows that hold its combination. The executor relies on this: it removes no
  id that comes twice (section 8).
- **At most 64 ranges.** An `IN` whose points would take the product past 64 is not
  taken, and the walk stops at its column (assumption 10).

**What leaves the filter.** A conjunct the walk took, when the ranges hold everything
it says: the points conjunct of each column, the conjunct of each bound taken. A
`BETWEEN` leaves only if both its bounds were the tightest. Every other conjunct stays:
the usable ones on a column that already had its points or its bounds, the ones past
the column where the walk stopped, and the ones not usable. The residual is those that
stay, in the order written: none is no filter, one is that conjunct, more an `AND`
(assumption 5).

## 5. An INTEGER against a REAL

`int_col > 1.5` and `real_col = 5` compare by `By::Numbers`, and an index's key refuses
a value of the other type. The constant is turned into a **cut**: its place among the
values of the column's type, in the evaluator's order.

```rust
enum Cut {
    At(Value),      // equal to this value of the column's type
    Before(Value),  // above every value below this one, and below it
    After(Value),   // above this value, and below every value above it
}
```

A constant of the column's own type is `At` itself, so every usable conjunct goes
through one path:

| Operator | `At(v)` | `Before(v)` | `After(v)` |
| --- | --- | --- | --- |
| `=`, an element of `IN` | The point `v` | No point | No point |
| `<` | To `Excluded(v)` | To `Excluded(v)` | To `Included(v)` |
| `<=` | To `Included(v)` | To `Excluded(v)` | To `Included(v)` |
| `>` | From `Excluded(v)` | From `Included(v)` | From `Excluded(v)` |
| `>=` | From `Included(v)` | From `Included(v)` | From `Excluded(v)` |

**An INTEGER column and a REAL `r`:**

| `r` | Cut |
| --- | --- |
| A NaN with its sign clear, or `r >= 2^63` | `After(i64::MAX)` |
| A NaN with its sign set, or `r < -2^63` | `Before(i64::MIN)` |
| `-0.0` | `Before(0)`: the INTEGER 0 is the positive zero |
| Whole | `At(r as i64)` |
| With a fraction, above zero | `After(trunc(r))` |
| With a fraction, below zero | `Before(trunc(r))` |

**A REAL column and an INTEGER `i`:** let `f` be `i as f64`, the nearest REAL. By
`integer_against_real(i, f)`: equal is `At(f)` (0 gives the positive zero); `i` above
`f` is `After(f)`; `i` below `f` is `Before(f)`. Past 2^53 the nearest REAL is one of
the two neighbours of `i`, so no step to the next REAL is needed.

**The cut is defined by one property, and tested by it**: for every value `x` of the
column's type and each of the five operators, `x` is inside the bounds the cut gives
(in the column's own order) exactly when the evaluator says `x op k` is TRUE. The
tables above are how I expect the code to read; the property is what is checked, over
the edges of `compare.rs` and their neighbours.

*The other choice* is to leave the index unused for these (assumption 7). `real_col >
5` with an integer literal is common enough that I would not.

## 6. Picking

After the `WHERE` is bound, for a table of the partition with a filter:

1. **Candidates**: each index of `Table::indexes()` whose TEXT columns' collations the
   handle has (`Collations::contains`), and whose walk took something.
2. **The best**, by the first of these that differs:
   1. A unique index with points on every column: each range holds at most one row,
      NULL points aside.
   2. More columns with points.
   3. The range on the next column: both bounds, then one, then none.
   4. Fewer columns in the index.
   5. The order of `Table::indexes()`.
3. **No candidate**: the scan, with the whole filter.

The rule reads the table's handle and the handle's collations, nothing else. An index
column is matched to its position among `Table::columns()` by its stored name; a
dropped column is in neither list, and `tables` refuses to drop a column an index
names.

**Known limit.** A handle that has a collation's name but not the prefix function an
index was built with cannot open that index, and the layer cannot see it through the
public API: the query fails with `tables::Error::NoCollation` where a scan would run.
The same handle cannot insert into the table either.

## 7. The plan

```rust
/// A query on one source: its rows read by `access`, those whose filter is TRUE
/// kept, and the outputs of each made a result row.
Node::Query {
    source: Source,
    access: Access,
    filter: Option<Bound>,   // the residual, for an index
    output: Vec<Output>,
}

enum Access {
    /// Every row, in row id order.
    Scan,
    /// The rows of these ranges of the index of this stored name.
    Index { index: String, ranges: Vec<Range>, ids: Ids },
}

struct Range {
    from: std::ops::Bound<Vec<Value>>,
    to: std::ops::Bound<Vec<Value>>,
}

/// What the plan needs of the row ids the ranges give.
enum Ids {
    /// Nothing: the executor reads the rows whichever way is cheaper, and their
    /// order is whichever that gives.
    Any,
    /// A sorted set: the rows come in row id order.
    Sorted,
    /// The index's order: the rows come in it, each read by its id, and no id is
    /// held.
    InIndexOrder,
}
```

`Node::Scan` is renamed, since it no longer always scans. The derived `Debug` form
names the index, every range, and what is done with the ids:

```text
Query { source: Table("t"), access: Index { index: "t_pkey", ranges: [Range { from:
Included([Integer(5)]), to: Included([Integer(5)]) }], ids: Any }, filter: None,
output: [..] }
```

`Access::Index` with no ranges is a query that reads nothing (`a IN ()`).

**What a plan asks** (assumption 2, your choice of 23 November 2026). A plan states a
need only when something in it has one, and the executor is free where it states none:

- **`Any`**: every index plan of this build. Nothing in a query on one table with a
  `WHERE` needs the ids one way or the other.
- **`Sorted`**: for a plan that joins sets of ids, which wants them sorted to merge:
  two indexes for one `AND`, or several for an `OR` (section 14). No query asks for
  it yet.
- **`InIndexOrder`**: for an `ORDER BY` the index answers, and a `LIMIT` that can stop
  early (section 14). No query asks for it yet.

The executor runs all three, and the tests run each on every index plan (section
11), so that the two a later section will ask for are already proven against the
scan.

## 8. The executor

`exec::scan` takes the access, so that `UPDATE` and `DELETE` get it with the scan:

- **`Access::Scan`**: as today.
- **`Access::Index`, `InIndexOrder`**: `Tx::index_range` for each range in turn, and
  `Tx::get` for each id as it comes. The rows are in the index's order: the ranges
  are in it, and so are the ids of each.
- **`Access::Index`, `Sorted`**: `Tx::index_range` for each range, the ids of all of
  them gathered and sorted; then the rows of those ids, read one of the two ways
  below. The rows are in row id order.
- **`Access::Index`, `Any`**: the ids of every range gathered, as they come, and
  counted. If they are few (the test below), `Tx::get` for each in the order
  gathered: nothing is sorted, and the rows are in the index's order. If they are
  many, they are sorted and read by a walk, and the rows are in row id order. The
  sort is done only for the walk, which is the one thing here that needs it.

Either way each row is given to the filter and the outputs with its id, as the scan
gives it, and an id whose row the table lacks is `tables::Error::Malformed`. **No id
comes twice**, sorted or not: the ranges of a plan never overlap (section 4), and a
row has one place in an index. A read that sorts asserts it in a debug build, and
removes nothing.

**Reading the rows of `m` gathered ids** in a table of `n` rows, for `Any` and for
`Sorted`. `n` is `Tx::index_len` of the index: every row of a table is in each of its
indexes.

- **By id**, when `m * WALK_FACTOR < n`: `Tx::get` for each id.
- **By a walk**, otherwise: `Tx::rows` from the first id, forward until the last is
  passed, keeping each row whose id is among the `m` and passing over the others.

A table's rows are one record of entries of varying length, in row id order, with
nothing that maps an id to its place. `Tx::get` is therefore a binary search of the
record's bytes: up to `log2(bytes) + 1` turns, each reading the whole entry it lands
in, and each `get` starting again from the whole record. For 100,000 rows of 100 bytes
that is about 24 entries read to return one, so reading most of a table by id costs
many scans. A walk reads each row once, as the scan does, and reads no row before the
first id or after the last. `WALK_FACTOR` is 16: about the turns of a search, so that
reading by id never costs much more than the walk it was chosen over. It is not
measured (assumption 3).

Both reads give the same rows and evaluate the filter for the same rows, so section 9
holds of either, and the plan's `Debug` form does not say which was used.
`exec::run_with` takes the factor, for the tests; `run` passes `WALK_FACTOR`.

**What each gives.**

| `ids` | Order of the rows | Ids held | A wide range |
| --- | --- | --- | --- |
| `Any` | The index's if few, row id if many | All, eight bytes each | A walk |
| `Sorted` | Row id | All | A walk |
| `InIndexOrder` | The index's | None | A search for every row |

With `Any`, a result's order depends on how many rows the ranges held, so the same
query can give its rows in another order after the table grows. No order is promised.
`InIndexOrder` on a wide range is the slow case of assumption 3: a later section that
asks for it will have to weigh that against sorting the result.

**What a query costs.** The planner: the schema, as today. An index plan: two searches
of the index for each range, each probing a row at every step through the
transaction's cache of probed rows; the slots of the ranges; and the index's length,
unless the plan asks for the index's order. Then by id: for each row found, a search of the rows record and the
record of each large value it has. Or by a walk: one search, and the rows record from the first id
to the last, with the large values of every row on the way, kept or passed over, as
a scan reads them.

## 9. The scan as the oracle

- **If the scan runs without an error**, the index plan gives the same rows, each as
  many times: in the scan's order where its ids were sorted (asked for, or chosen for
  a walk), and in the index's order where they were not.
- **If the scan fails**, the index plan either fails, with an error the scan's
  evaluation gives for some row (not always the first), or gives rows: exactly the
  rows whose `WHERE` is TRUE, none of them a row that fails.
- **An index plan never fails where the scan runs.** The rows of the ranges are rows
  for which every conjunct taken is TRUE, a taken conjunct cannot fail (a column and a
  constant), and the residual keeps the others in the order written: for a row of the
  ranges, the scan evaluates the same conjuncts in the same order to the same stop.

## 10. The source

- `src/sql/plan/index.rs`, new: `Cut`, the recognition of a usable conjunct, the walk
  of one index, the ranges, the rule, and the residual. Its entry is one function from
  the table, the collations and the bound filter to an `Access` and a residual.
- `src/sql/plan.rs`: `Node::Query`, `Access`, `Range`, `Ids`.
- `src/sql/plan/query.rs`: the call, after the `WHERE` is bound.
- `src/sql/exec.rs`: the read by an access: the ids, `WALK_FACTOR` and the choice
  between the two reads, the walk, and `run_with`.
- `src/sql/expr/eval.rs`: `holds` and `integer_against_real` visible to the planner.
- `src/sql.rs`: the documentation.
- `src/sql/tests/`: section 11.

The layer still names `sqlparse`, `model::tables` and `magoi` alone, and of `tables`
only what is `pub`.

## 11. Tests

In `src/sql/tests/`, on the simulated cluster, rows through `tables::Tx::insert`.

- **`ranges`** (step 1, the gate). The functions of `plan/index.rs` called directly,
  with no planner: random sets of usable conjuncts on tables of every type and both
  collations, indexes of one to three columns in both forms of slots (`with_prefix`,
  `without_prefix`), NULLs in every column. The ids of `index_range` over the ranges
  made, against the rows of `Tx::rows` for which the evaluator's `is_true` holds of
  the conjuncts taken. Later steps add their forms to it.
- **`cut`** (step 1, the gate). Section 5's property, over the edges of
  `compare::integer_against_real_is_a_total_order` and each one's neighbours on both
  sides, for both column types and the five operators: first on values in memory,
  then through `index_range` on an INTEGER index and a REAL one.
- **`picking`**. A table of cases, each a schema, a `WHERE` and the access wanted, read
  from the plan's `Debug` form by a helper that cuts out its `access`: each row of
  section 3's table and each form that is not usable; a constant on the left; a
  parameter, and a NULL one; each line of section 6's rule and each tie; `ids: Any` in every plan; the
  collation cases; an index the handle cannot open, with `Collations::without`; a table with a
  dropped column and an added one; a table created, given rows and given an index in
  one transaction (on a table of the base, a build beside rows is `BuildWithRows`); an
  `IN` with one element in another collation; a system table; the 64 ranges;
  `create_plan` reading no row.
- **`oracle`**. Twin tables of `model`'s columns, one with indexes and one with none,
  given the same rows, each with an `id` column the results are compared by. Random
  `WHERE`s made of usable conjuncts, others, and a random expression of `model`'s
  generator, each run on both twins and through `model`'s reference evaluator, which
  is written apart: section 9's rule, row for row (assumption 12). On the indexed
  twin each plan is run with each value of `ids`, set by the test in the plan the
  planner made, through `exec::run_with`: `Sorted` by id always (a factor of 0) and by
  a walk always (the largest), both in the scan's order; `InIndexOrder`, in the order
  of the index's key and then the row id, by a sort the test writes with
  `reference_cmp`; `Any` with a factor of 0, in that same order, and with the
  largest, in the scan's; and `Any` with `WALK_FACTOR`, in one of the two.
- **`reads`** (step 3). The choice at its edge (`m * 16` against `n`, one id, no id,
  a table of one row); the two reads against each other on a table with gaps in its
  ids (rows deleted), ids at both ends, and large values; and a walk that reads no
  row before the first id or after the last, by a count of what `Tx::rows` gave.
- **`model` stays as it is**, table and both tests: its table has no index, so its
  queries scan, and its two checks are stricter than an index plan allows (the same
  error at the same span; `WHERE e`, `WHERE NOT e` and `WHERE e IS NULL` failing
  together, which an index on one of the three would break). Its generator and its
  reference are made visible to `oracle`.
- **`compare::comparisons_give_what_the_index_gives`**, rewritten: the query runs on a
  twin table with no index, so that it is still the scan against `index_range`.
- **`select::the_plans_debug_form`**, rewritten for `Query` and `access`.
- **Script files**, `sqltests/index/`: queries on tables with a primary key, a unique
  key and an index of two columns, each form of section 3, checked by their rows. A
  script cannot see a plan (`@plan` is not built), so these hold results alone. No
  existing file should change: none uses `@rows ordered`, and the one file with both
  a key and an `Evaluation` error (`transactions/one-client.sqltest`) fails in a query
  with no `WHERE`. Step 2 reports any that does.

**Deliberate breaks**, each made, seen to fail a test, and put back (the file touched
after): an included bound made excluded, and the reverse; the NULLs let into a range
with no lower bound; a NULL constant taken as a point; a constant on the left with the
operator not reversed; a written collation other than the column's taken, in a
comparison and in one element of an `IN`; a conjunct
past the walk's stop taken; a conjunct not taken dropped from the residual; a `BETWEEN`
dropped when one bound was not the tightest; a NULL element of `IN` taken as a point;
the points of a column not kept once (`a IN (1, 1)`, and `'a'` with `'A'` under
`nocase`), with ids sorted and not; the points of an `IN` left in the order written;
`Sorted` read without the sort; `InIndexOrder` read after one; `Any` walking ids it
did not sort; a walk that keeps a row whose id
was not gathered, one that starts past the first id, and one that stops before the
last; a cut rounded the wrong way, at a
fraction, at `-0.0` and past 2^53; an index the handle cannot open picked.

## 12. Documentation

- `docs/client/sql.md`: where it says no index is used (the opening, the note on
  errors beside "a later build that reads by an index", and "what it does not do"); a
  new part on which conjuncts use an index, the rule, the order of rows (still not
  promised), how a wide range is read and what each read costs, and the plan's
  `Debug` form.
- `docs/client/introduction.md`, section 4, if its line on `db::sql` says a query
  scans.
- `.claude/rules/sql.md`: this plan among its paths, `plan/index.rs`, `Node::Query`
  and `Access`, `Tx::index_range`, `Tx::index_len` and `Tx::get` among what the layer
  names, `WALK_FACTOR` and `run_with`, the new
  tests, and "Adding a form of expression" (whether the form is usable).
- `.claude/rules/sqlparse.md` and `CLAUDE.md`: where they say index picking is not
  built or not planned.
- `docs/sqltest.md` and `.claude/rules/sqltest.md`: the folder `index/`.
- `docs/remaining_work.md`: the item, and section 14's list.

## 13. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo
fmt`. No step makes a commit.

1. **The gate.** Nothing a query can reach.
   - Code: `plan/index.rs` with `Cut`, the recognition of the comparisons, `IS NULL`
     and `IS NOT NULL`, the walk, and the ranges.
   - Tests: `ranges` and `cut`.
   - Done when: the checks pass, and the report says the ranges agree with the
     evaluator for every type, both collations, both forms of slots and keys of one to
     three columns, and the cut for both pairs of INTEGER and REAL. If they do not, the
     build stops here and the disagreement is put to you.
2. **The thin slice.** `Access`, `Node::Query`, the rule, the residual, and the
   executor reading every plan's rows in the index's order, each by its id (what
   `Ids::InIndexOrder` will be; the field comes with step 3).
   - Tests: `picking` and `oracle` for these forms; the two rewrites; the breaks that
     apply.
   - Done when: the checks pass, and `SELECT * FROM t WHERE id = 5` on a primary key
     shows `t_pkey` in its plan.
3. **`Ids` and the walk.** The three values, every plan made with `Any`; the ids
   gathered and counted; `WALK_FACTOR`, the choice, the sort, the walk, `run_with`.
   - Tests: `reads`, `ids: Any` in `picking`, and `oracle` with each value of `ids`.
   - Done when: the checks pass, and the report gives the time of one wide query
     (`a > 0` on every row of a table of some thousands) by id, by a walk and by the
     scan, on the development PC: a first look at the factor, not a decision.
4. **`BETWEEN`, `IN` and several ranges.** The points of an `IN`, kept once and in the
   index's order, the product and its limit.
5. **INTEGER against REAL.** `By::Numbers` usable, through step 1's `Cut`.
   - Tests: both column types in `picking` and `oracle`.
6. **The random tests.** `oracle` with `model`'s generator and reference, whole; the
   script files.
   - Done when: the checks pass and every deliberate break has been made and put back.
7. **The guide and the tidy-up.** Section 12, the guide's snippets run, and the list of
   what `src/sql/` names of `tables`.

## 14. Later, and not part of this plan

- **A count of a range.** `Ix::range` finds the positions of a range's two ends before
  it reads a slot, so `tables` could give a range's size for two searches (the
  expressions plan said it has no estimate: it has the parts of one). The executor
  counts the ids after it has read them, which is enough to choose a read. A count
  before would let the planner pick between two indexes by cost, at the price of the
  planner reading rows.
- **A walk that skips.** A walk passes over every row between the first id and the
  last, and reads each one's large values. For ids in a few far clusters, a walk of
  each cluster, or a search that starts where the last ended, would read less; the
  second needs a call in `tables`.
- **`ORDER BY` and `LIMIT` on `Ids::InIndexOrder`**: the order is there, and a read
  that can stop early, since no id is gathered. A wide range read that way is a search
  for every row, which the choice will have to weigh against sorting the result.
- **`OR` as several ranges**, of one index or of several, and two indexes for one
  `AND`. A plan that joins the ids of two indexes asks for `Ids::Sorted`.
- **A bare BOOLEAN column, `IS TRUE` and `IS FALSE`** as points.
- **A prefix of text** (`LIKE 'ab%'`), when `LIKE` is built.
- **A read of the index alone**, when its columns are all the query names.
- **`@plan`** in the script files, and a way to turn picking off for one query.
- **A scenario in the load tool**, on the second machine, which would give
  `WALK_FACTOR` its number.

## 15. What I checked

**Read:** `docs/sql-expressions-plan.md`, whole; `.claude/rules/sql.md` and
`tables.md`; `docs/remaining_work.md`; `src/sql/plan.rs`, `plan/query.rs`, `exec.rs`,
`expr.rs`; in `expr/bind.rs`, `Typed`, `Origin`, `compare`, `logical`, `by`,
`collation`, `fold` and `foldable`; in `expr/eval.rs`, `eval` to `between`; in
`tables`, `Tx::index_from`, `index_range`, `index_len`, `index_at`, `get` and `rows`,
`index_in`, `values_in` and `live_values` in `handle.rs`, `Shape::get`, `scan` and
`find` in `store.rs`, the documentation of `DelimitedList::search_by` and `iter_from`
in `collections/delimited.rs`, and `Ix::of`, `check_key`,
`row_key`, `target`, `compare`, `search`, `range`, `range_as`, `compare_value` and
`prefix` in `index.rs`; the public calls of `Column` and `Index` in `schema.rs`;
`ExprKind::Logical` in `sqlparse/src/ast.rs`; `src/sql/tests/compare.rs`, whole, the
plan's `Debug` test in `select.rs`, and the outline of `model.rs` and `support.rs`.

**Run:** searches only (`@rows ordered` in `sqltests/`: none; `@error Evaluation`
there, in three files, one of which has a key; `index` in `docs/client/sql.md`).
Nothing was compiled.

**Not checked:**

- What `Tx::get` for each row costs against a walk and against the scan, in numbers.
  The count of turns is from `DelimitedList::search_by`'s documentation; `WALK_FACTOR`
  is set from it, and step 3 takes a first measurement.
- How the layer makes a `tables::Error::Malformed` (section 8 uses it for an id with no
  row).
- How `model.rs`'s generator and reference are shaped past their outline: section 11
  has `oracle` use both.
- The Rust tests of `src/sql/tests/` that query a table with a key and assert an order
  of rows. Any such query that finds a few rows through an index now gives them in
  the index's order, so some may change; steps 2 and 3 report each, and it is
  rewritten to compare without regard to order.
- `docs/client/introduction.md` section 4 and `docs/sqltest.md`, for what section 12
  says of them.
- That a prefixed index with a NULL first in a key searches as section 4 needs: read
  in `Ix::compare` and `prefix`, not run. Step 1 runs it.

## Assumptions

You confirmed all fourteen on 23 November 2026: 2 and 3 after they were changed with
you, as each says, and the other twelve as written. Each is what the plan above
builds, with the other choice that was put to you. None is open.

1. **"A" is the expressions plan, which settled the comparison, and step 1 is a gate**
   for what it left. Confirmed.
2. **A plan states what it needs of the row ids, and the executor is free where it
   states nothing** (`Ids`, section 7). Confirmed, and yours: I had every plan sort,
   you asked for the sort to be optional, and of three rules you chose this one.
   Every plan of this build states nothing. *Other choices, not taken:* every plan
   sorts until a later section gives a reason not to; or the planner skips the sort
   only where the schema proves the rows few (a unique index matched whole).
3. **Picking is by rule, any bound makes an index a candidate, and the executor reads
   many rows by a walk** in place of one search each (section 8). Confirmed: I put
   the walk to you after you asked what made a wide range slow, and you took it. The
   factor, 16, is mine and not measured. *Other choices, not taken:* accept the slow
   case; an index only for a point on its first column or a range with both bounds;
   or `tables` gains a count of a range first (section 14).
4. **The rule's order** is section 6's: a unique index matched whole, more points,
   the better range, fewer columns, the order defined. *Other choice:* the primary key
   first whenever it is a candidate.
5. **A conjunct the ranges answer leaves the filter.** *Other choice:* keep the whole
   `WHERE` as the residual: every row of the ranges is checked again, a wrong bound
   that is too wide is hidden rather than caught, and the oracle of section 9 is
   weaker for it.
6. **The usable forms are section 3's**, with `IS NULL` and `IS NOT NULL`, without
   `OR`, `<>` and a bare BOOLEAN column. *Other choice:* comparisons alone first.
7. **An INTEGER against a REAL uses the index, through the cut.** *Other choice:* the
   index unused for them, and step 5 dropped. Confirmed as written.
8. **A comparison with a NULL constant stays in the filter**, and picks no index.
   *Other choice:* a plan that reads nothing, as `a IN ()` gives.
9. **A written `COLLATE` other than the column's keeps its conjunct out of the
   bounds.** There is no other choice that returns the scan's rows.
10. **At most 64 ranges.** *Other choice:* another number, or one `IN` at most.
11. **`Node::Scan` becomes `Node::Query` with an `Access`**, and tests read the index
    from the derived `Debug` form. *Other choice:* a second node, `IndexRead`, beside
    `Scan`.
12. **The oracle is a twin table with no index.** *Other choice:* a switch that turns
    picking off, test-only or public; a public one is the start of a hint.
13. **One index a query.** *Other choice:* none in a first build.
14. **`tables` does not change.** *Other choice:* a public check that a handle can open
    an index, which would close section 6's known limit.

## Implementation notes

### Step 1: the gate

`src/sql/plan/index.rs`: `conjuncts` (the operands of the top `AND`), `Cut` (`Cut::of`,
section 5's two tables as `integer_cut` and `real_cut`), `Limit` (a value and whether
it is included; NULL for "after NULL"), `Gives` (`Points`, `Lower`, `Upper`, `Both`),
`gives` (an operator and a cut, section 5's first table), `Usable` and `usable` (section
3: one `match` on the conjunct and its operands' nodes; the comparisons with a constant
on either side, `IS NULL` and `IS NOT NULL`, and already `BETWEEN` and `IN`, which no
test reaches until step 4), `Walk` and `walk` (section 4: the first points conjunct
of a column, its points sorted and kept once by `Collations::compare`; else the
tightest bounds, the first written of equal ones; `answered`, the conjuncts that
leave the filter), and `ranges` (section 4's table). `By::Numbers` is recognised
behind a constant, `NUMBERS`, false until step 5. `plan.rs` gained `Range`. Nothing
outside the tests calls the module yet; it carries `allow(dead_code)` outside the
tests, to come off in step 2.

**Tests.** `cut` (three tests): section 5's property in memory, 17,080 checks: every
INTEGER of the edges of `compare::integer_against_real_is_a_total_order` and the whole
REALs among them, each with its neighbours out to two on both sides, against every
REAL of the edges and the INTEGERs among them, each with its neighbours by
`next_up`/`next_down` out to two, for each of the five operators, and the reverse pair;
`x` inside the bounds by the column's own order (`i64::cmp`, `f64::total_cmp`) against
`is_true` of `x op k` compared `By::Numbers`. The cuts at the edges, pinned (`-0.0`,
the NaNs, ±2^63, the fractions on both sides of zero, 2^53 + 1, `i64::MAX` against
2^63). The same property through `index_range`, 890 checks: a table with an INTEGER
column and a REAL one, each with an index in both forms of slots, the walk of one
usable conjunct and its ranges against the rows whose `is_true` holds.
`compare::edges` is the edges list, moved out of the total-order test for this.

`ranges`: 6 tables of every type (TEXT in `binary` and in `nocase`), 4 random
indexes each of one to three columns in a random form of slots (`with_prefix`,
`without_prefix`, or the default), 60 rows each with NULLs in every column and values
whose prefix is all zeros as a NULL's is (`i64::MIN`, the REAL of all one bits, `''`,
an empty BLOB) and values whose first eight bytes are equal; 60 random `WHERE`s an
index, bound by the binder (`support::bind_where`), each a point or one or two bounds
on the index's columns, with constants on both sides and through parameters, and up
to two other conjuncts, usable or not (`<>`, `NOT`, `OR`, `= NULL`, a `COLLATE` other
than the column's). For every walk: the rows of the ranges are exactly those the walk
describes, each point and bound checked with `is_true`; every row for which every
conjunct is TRUE is among them; every conjunct that leaves the filter is TRUE for each
of them; no id comes twice, and the ids are in the index's order. One run: 1,120
walks (468, 371 and 281 on indexes of one, two and three columns; 699 prefixed, 421
not), 320 `WHERE`s that took nothing, 20,605 rows read, 128 walks with points and a
bound, 115 with a NULL point, 156 with both bounds, 106 with "after NULL", 918 that
left a conjunct in the filter.

**The gate passes.** The ranges agree with the evaluator for every type, both
collations, both forms of slots and keys of one to three columns, NULLs and the
all-zero prefixes included; the cut agrees for both pairs of INTEGER and REAL. Section
15's last item is settled: a prefixed index with a NULL first in a key searches as
section 4 needs (`Excluded(P + [NULL])` and `Excluded([NULL])` as a start).

### Step 2: the thin slice

`plan.rs`: `Node::Scan` became `Node::Query { source, access, filter, output }`, and
`Access` (`Scan`, `Index { index, ranges }`) came beside `Range`. `plan/index.rs`:
`pick`, the entry (the candidates the handle can open, `Rank` with section 6's five
lines as the fields of a derived `Ord`, the first of equal ones kept, the residual);
`can_open` (`Collations::contains` for every TEXT column of the index, not only those
the walk took). `plan/query.rs` calls `pick` for a table of the partition with a
`WHERE`; a system table, and a query with no `WHERE`, get `Access::Scan`. `exec.rs`:
`read` (the scan's `scan`, renamed, since it reads by an access) takes the access, and
for an index reads each range's ids in turn and each id's row by `Tx::get` as it
comes, in the index's order.

**A choice the plan left open**: section 15's "how the layer makes a
`tables::Error::Malformed`" for an id with no row. Its key is the table's rows record,
made in `exec.rs` from the layout `tables` documents for its keys
(`[table u32][kind u8][part u24][low u64]`, the kind of a rows record 2), since
`tables::rows_key` is `pub(crate)` and assumption 14 keeps `tables` as it is. The layer
now names `magoi::RecordKey` and `Table::id` for it.

**Tests.** `picking` (eight tests): each usable form of section 3's table (all but
`BETWEEN` and `IN`) with the ranges it gives, a constant on the left, folded
constants, a parameter and a NULL one; 26 forms that use no index, each a scan with
the whole filter; the filter left (one conjunct, several in the order written, the
tightest bounds, an excluded bound over an included one, the first of equal bounds, a
column with points keeping its bounds, the first of two points conjuncts, bounds that
cross); each line of the rule and each tie, on six tables; an index the handle cannot
open (`Collations::without`), a scan that runs; a dropped column and an added one; a
table made, given rows and given an index in one transaction; a system table; and
`create_plan_opens_no_index` (below). `oracle`: the twins `ix` (eight indexes: one to
three columns, every type, both collations, both forms of slots, one unique) and `sc`
(none), 40 rows of `model`'s generator (`model::rows` now takes the count), 800 random
`WHERE`s of one to four conjuncts, most on one index's columns, with zero to two of
`model`'s random outputs; the scan against `model::reference`, and the index plan
against the scan by section 9's rule, in the index's order (the index's columns by
`reference_cmp`, then the row id). One run: every index picked (from 9 times for
`ix_i_r_n` to 178 for `ix_i`), 74 scans, 661 index plans that ran and gave 4,091
rows, 65 that failed as the scan did. `model`'s generator, reference, `COLUMNS` and
writer are `pub(super)`; `reference_cmp` moved from the table model's test support to
`crate::test_support`, as both the table model's tests and these use it.

**Rewritten**: `select::the_plans_debug_form` (`Query` and `access: Scan`, and a table
with a key whose `WHERE id = 5` shows `k_pkey` and its range: the step's "done when");
`compare::comparisons_give_what_the_index_gives` (the queries run on `u`, a twin with
no index, given the same rows). No other test changed, and no script file: the
suite's 62 tests pass as they were.

**Section 6's known limit, pinned** (`picking::create_plan_opens_no_index`): a handle
that has `nocase` without its prefix function picks a prefixed index on a `nocase`
column, and the query fails with `tables::Error::NoCollation` where a scan runs. That
the plan is made at all shows `create_plan` opens no index.

**The deliberate breaks** of section 11 are made in step 6, once every test is in (as
the expressions plan did), rather than step by step.

### Step 3: `Ids` and the walk

`plan.rs`: `Ids` (`Any`, `Sorted`, `InIndexOrder`), a field of `Access::Index`; `pick`
makes every plan with `Any`. `InIndexOrder` is built by no plan, and carries
`expect(dead_code)` outside the tests, which set it. `exec.rs`: `WALK_FACTOR` (16),
`run` is `run_with(tx, plan, WALK_FACTOR)`; `read_index` (`InIndexOrder` reads each id
by `Tx::get` as `index_range` gives it; `Sorted` and `Any` gather the ids of every
range and count them, read `Tx::index_len` only if they gathered one, and sort only for
`Sorted` or for a walk, with the debug assertion that no id comes twice); `by_id` (`ids
* factor < rows`, `saturating_mul`); `walk` (from `Tx::rows(table, first)`, each row
whose id is the next wanted given, the others passed over, ended as soon as the last
is given, and `Malformed` for an id it passes or never meets); `get` (`Malformed` for
an id with no row).

**Tests.** `reads` (four tests): the choice at its edge (`1 * 16` against 17 and 16,
`2 * 16` against 33 and 32, a table of one row, the factors 0 and `u64::MAX`); the
choice seen in the order of the rows, in a table of 48 rows whose `a` falls as the row
id rises (two rows by id in the index's order, three by a walk in row id order), one
id, no id, and a table of one row under every `Ids` and three factors; the two reads
against each other and against the scan on a table of 90 rows with every third
deleted, its first and last read, and large TEXT and BLOB values; and `walk` called on
a counting iterator over `Tx::rows`: from the first id to the last and none past it,
over four spreads of ids, the rows between passed over, and `Malformed` for a deleted
id in the middle, at the end, and past the last row. `picking` and `select` show
`ids: Any`. `oracle` runs each plan of the planner six ways (`Sorted` with 0 and with
`u64::MAX`, in the scan's order; `InIndexOrder`, in the index's; `Any` with 0, in the
index's, with `u64::MAX`, in the scan's, and with `WALK_FACTOR`, in one of the two),
after checking that the planner asked for `Any`.

**A first look at the factor**, on the development PC, release build, a throwaway
test since deleted: `SELECT id FROM t WHERE a > 0` on every row of a table of
(INTEGER, INTEGER, a 60-byte TEXT), committed, on the simulated cluster, three rounds
in new transactions, the first round cold:

| Rows | By id | By a walk | The scan |
| --- | --- | --- | --- |
| 2,000 | 587, 114, 121 ms | 3.5, 3.0, 3.3 ms | 3.4, 3.1, 3.2 ms |
| 8,000 | 2,787, 587, 579 ms | 14, 30, 14 ms | 14, 14, 23 ms |

A row read by its id costs about 40 rows walked once warm (114 ms against 3 ms; 580
against 14), not the 16 to 24 that section 8 reckoned from the turns of a search. With
`WALK_FACTOR` at 16, the read by id at the edge (`m = n / 16`) costs up to about 2.5
times a walk of the whole table. The walk costs what the scan costs. Not a decision:
`WALK_FACTOR` stays 16, as assumption 3 has it, until the load tool's scenario on the
second machine (section 14) gives it a number.

### Step 4: `BETWEEN`, `IN` and several ranges

No code changed: step 1 built the recognition of both, the points of a column sorted
and kept once by the column's order, the product of the points and its limit, and the
`BETWEEN` that leaves only with both its bounds. This step tested them.

**Tests.** `picking::between_in_and_several_ranges`: `BETWEEN` (its bounds crossed
too), `IN` sorted, kept once (`c IN (1, 1)`; `'a'` and `'A'` under `nocase`, the first
kept; under `binary`, `'B'` before `'a'`), a NULL element left out, `IN ()`, `IN
(NULL)` and `IN (NULL, NULL)` as no ranges; four ranges of two `IN`s in the index's
order whatever the order written; points and a lower or an upper bound, a NULL point
and a `BETWEEN`; twelve forms that use no index (`NOT BETWEEN`, a NULL bound, a bound or
an element not a constant, one element in another collation, a `COLLATE` on the
operand, a constant as the operand); a `BETWEEN` left in the filter when one of its
bounds, or neither, was the tightest, and taken whole with a looser bound beside it;
the first points conjunct taken, an `IN` before an `=`; and the limit (64 ranges of one
`IN`, 65 a scan, 128 elements of which 64 differ, 8 by 8 on two columns, 8 by 9 the
second `IN` left in the filter and the walk stopped, 64 points and a bound). `ranges`
generates `IN` of zero to four elements with NULLs and ties, and `BETWEEN`, among the
points and bounds, and `NOT BETWEEN`, `NOT IN` and an element in another collation
among the others: one run, 1,127 walks, 91 of several ranges and 52 of none, all
agreeing. `oracle` generates `BETWEEN` and `IN` (NULLs among their constants), `NOT
BETWEEN` and `NOT IN`: one run, 74 plans of several ranges and 32 of none, all as the
scan.

### Step 5: INTEGER against REAL

`plan/index.rs`: the switch `NUMBERS` removed, so `By::Numbers` is the column's order
for an INTEGER or a REAL column, its constant placed by step 1's `Cut`.

**Tests.** `picking::an_integer_against_a_real`: 22 cases, each with no filter left:
`c = 1.5` and `c = -0.0` read nothing; the fractions on both sides of zero, `-0.0` and
`0.0`, `1e300` and `-1e300` against an INTEGER column; `BETWEEN 0.5 AND 2.5`; an `IN`
whose REAL elements with a fraction give no point; against a REAL column, `5`, `0` (the
positive zero), 2^53 + 1 (`=` reads nothing, `<` is up to and with 2^53, `>=` after
it), and an `IN` of both types. `ranges` and `oracle` compare a number column with the
other type's constants one time in three: one run of `ranges`, 185 walks that answered
a conjunct by `By::Numbers` among 1,130, all agreeing; `oracle`, now 1,000 queries,
all as the scan.

### Step 6: the random tests and the script files

`oracle` whole: one conjunct in five is a random BOOLEAN of `model`'s generator, three
levels deep, which can fail. One run: 1,000 queries, 175 scans, 744 index plans that
ran (3,355 rows) and 81 that failed as the scan did, and 22 where the scan failed and
the index plan gave rows, each within section 9's rule (exactly the rows whose `WHERE`
is TRUE, none whose outputs fail); 78 plans of several ranges and 51 of none.

**The script files**, `sqltests/index/` (listed in `folders!`), 12 tests, each
expectation written by hand from sections 3 to 5 and passing at its first run:
`keys.sqltest` (a primary key, a unique key on a `nocase` column and an index of two
columns over eight rows with NULLs: each form of section 3, constants on the left,
`BETWEEN` crossed, `IN` with repeats, NULLs and none, points on the first column and
ranges on the second, the filter left, forms that use no index, NULL constants and a
NULL parameter, a table made and indexed in one transaction, and
`the-index-reads-fewer-rows-than-the-scan`: `WHERE 1 / (id - 3) = 1 AND id = 4` gives
row 4 through the key, and the same `WHERE` with `(id = 4 OR FALSE)` fails at row 3);
`numbers.sqltest` (a REAL index with both zeros, a NaN, `-inf` and 2^53, and each number
type against the other). The suite went from 180 tests to 192. No other file changed,
as section 11 expected.

**Deliberate breaks**, each made, the SQL tests and the script suite run (`cargo test
-p db --lib sql`), the file put back byte for byte and touched, by a script; every one
failed tests, and both files were the same as their backups at the end:

| Break | Caught by |
| --- | --- |
| An included bound made excluded (the upper) | `cut` (through the index), `oracle`, `picking` (three), `ranges`, `index/keys`, `index/numbers` |
| An excluded bound made included (the lower) | `cut`, `oracle`, `picking` (five), `ranges`, `reads` (two), `index/`, `select/query` |
| The NULLs let into a range with no lower bound | `cut`, `oracle`, `picking` (three), `ranges`, `index/` |
| A NULL constant taken as a point | `oracle`, `picking` (three), `ranges`, `index/keys` |
| A constant on the left with the operator not reversed | `oracle`, `picking` (three), `ranges`, `index/keys` |
| A written collation other than the column's taken, in a comparison | `oracle`, `picking::the_forms_that_are_not_usable`, `ranges`, `index/keys` |
| The same, in one element of an `IN` | `oracle`, `picking` (two) |
| A conjunct past the walk's stop taken | `oracle`, `ranges` |
| A conjunct not taken dropped from the residual | `oracle`, `picking` (two), `index/keys` |
| A `BETWEEN` dropped when one bound was not the tightest | `picking::between_in_and_several_ranges` alone (below; now the rule) |
| A NULL element of `IN` taken as a point | `oracle`, `picking`, `ranges` |
| The points of a column not kept once (`a IN (1, 1)`, `'a'` with `'A'`) | `oracle` (the debug assertion of a sorted read, and rows twice unsorted), `picking`, `ranges`, `index/` |
| The points kept once by their bits alone (`'a'` with `'A'` under `nocase` twice) | `picking`, `index/keys` |
| The points of an `IN` left in the order written | `oracle`, `picking` (two), `ranges`, `index/` |
| `Sorted` read without the sort | `oracle`, `reads::the_two_reads_agree` |
| `InIndexOrder` read after one (gathered and sorted) | `oracle` |
| `Any` walking ids it did not sort | `oracle`, `reads::the_choice_in_the_order_of_the_rows`, `index/` |
| A walk that keeps a row whose id was not gathered | `oracle`, `picking`, `reads` (two), `index/` |
| A walk that starts past the first id | `oracle`, `picking` (two), `reads` (two), `index/`, `select/query` |
| A walk that stops before the last id | `oracle`, `picking` (two), `reads` (three), `index/`, `select/query` |
| A cut rounded the wrong way at a fraction | `cut` (all three), `oracle`, `picking`, `ranges`, `index/numbers` |
| A cut rounded the wrong way at `-0.0` | `cut` (all three), `oracle`, `picking`, `ranges` |
| A cut rounded the wrong way past 2^53 | `cut` (all three), `oracle`, `picking`, `index/numbers` |
| An index the handle cannot open picked | `picking::an_index_the_handle_cannot_open` |

**Found by the breaks: a bound left in the filter is always implied.** Dropping a
`BETWEEN` whose other bound was not the tightest changes no rows, and only the plan's
`Debug` form in `picking` sees it. The ranges hold the tightest lower bound and the
tightest upper one on their column, each exact (a cut is exact), so every looser bound
on that column, a `BETWEEN`'s or a comparison's, is TRUE for every row the ranges give
(none of which is NULL there), and the filter evaluates it to TRUE every time.

**Your decision (24 November 2026): every bound on the range's column leaves the
filter**, the looser ones and a `BETWEEN` whose bounds were not both the tightest
included. This departs from section 4's "What leaves the filter", which kept them.
`walk` now answers every conjunct on that column; the tracking of which conjunct gave
each bound is gone. A bound on a column with points is no part of a range and still
stays (`a = 1 AND a > 7` is FALSE for every row). Tests: `picking::the_filter_left` and
`between_in_and_several_ranges` rewritten (the looser bounds and the `BETWEEN`s leave;
a bound on a points column stays while those on the range's column leave), and two
steps in `index/keys.sqltest` (`the-filter-left`); `ranges` checks the rule as it stands,
each answered conjunct TRUE for every row of the ranges (one run: 898 walks left
something in the filter, against 940 before). The break at its edge, bounds on a
column with points dropped too, failed `oracle`, `picking` (two) and `ranges`, and was
put back byte for byte.

### Step 7: the guide and the tidy-up

`docs/client/sql.md`: the opening, section 1's line on how a query reads, `create_plan`
in section 3 (no index opened; the `Debug` form shows the index), section 4's cost and
order of rows, a new part of section 4, "Reading through an index" (the usable forms
as a table, what a constant is, the column's order, what no index answers, an index's
ranges and the 64, the rule, what leaves the `WHERE`, how the rows are read and what
each read costs, the same rows as a scan, the plan's `Debug` form, the known limit),
section 5.6 (a query through an index evaluates fewer rows, with the example), and
section 9. Its three snippets were run as written in a throwaway example on a
`Magoi::local` system, with five claims of the new text beside them (the quick start's
query read through `users_name_key`; the `Debug` form of `WHERE id = 5` and of `IN ()`;
section 5.6's example; the known limit, the query and an insert both
`NoCollation`), then the example and its data were deleted.
`docs/client/introduction.md` (section 4's paragraph on `db::sql`, and what is not there),
`docs/client/tables.md` (what it does not do), `docs/sqltest.md` (the folder
`index/`), `docs/remaining_work.md` (the item, now among what is built, with section
14's list), `src/sql.rs`'s documentation, `CLAUDE.md` (the plan out of "Plans not
built yet", the sqlparse line, the client line), and the rules files `sql.md`,
`sqlparse.md` and `sqltest.md`.

**What `src/sql/` names of `tables` and `magoi`**, each checked against its
declaration, every one `pub`: the expressions plan's list, with `Table::id`,
`Tx::get`, `Tx::index_range` and `Tx::index_len` added, and `magoi::RecordKey` (for the
key of a `Malformed`, step 2). Nothing `pub(crate)`.

At the end: 802 tests of the library, 115 of the parser and the doc tests pass;
clippy with `-D warnings` and `cargo fmt --check` are clean; the files are CRLF.

### After a review

A reviewer of another model read the work on 24 November 2026, against the code and
by probes on a copy of the repository, and found no case where an index plan gives
other rows than the scan, or fails where it runs. It found three gaps in the tests,
each a change to the code that every test passed, and four smaller things; all fixed:

- **The 64 on a column that is not the index's last.** A walk that went on past an
  `IN` over the limit, in place of stopping, passed: every case put the `IN` on the
  last column reached. `picking::between_in_and_several_ranges` now has an index on
  `(a, b, c)`, with `a IN (65 values) AND b = 5` a scan and `a = 1 AND b IN (65 values)
  AND c = 3` one range with both the `IN` and `c = 3` left in the filter, and three
  such queries against the scan on 280 rows.
- **A `BETWEEN` whose bounds are in two orders** (`s BETWEEN 'a' AND 'B' COLLATE
  nocase`). Its high bound checked in the low bound's order passed. `picking` has four
  such forms, a written collation on either bound, and `ranges` generates one among
  its other conjuncts.
- **The order of the rule's second and third lines.** `Rank`'s `points` and `range`
  swapped passed: no case had one index with more points and another with the better
  range. `the_rule` has `a = 1 AND b = 2 AND c > 1 AND c < 5` on `g`, `g_ab` over
  `g_ac`.
- **The key of the `Malformed` for an id with no row**, and `exec::get`'s path for one,
  were not checked: a key of another kind, and `get` giving an empty row, passed.
  `reads` now asserts the key, `tables::rows_key` of the table, and the reason, through
  the walk and through `get` (now `pub(super)` for it).
- **Smaller**: `bind_where` moved from `support.rs` to `ranges.rs`, its one user, as
  `CLAUDE.md`'s test layout says; the guide's "What it costs" reads the index's length
  only if the ranges gave an id; `.claude/rules/sqlparse.md` names this plan as how far
  the layer is built. Not in the notes before: section 10's `holds` stays private to
  the evaluator, since `gives` writes section 5's table itself.

Each of the five changes, made again after the fixes, failed a test (`picking`'s
`between_in_and_several_ranges`, `the_rule`, `ranges`, `reads`), and the files were put
back byte for byte.

**Two behaviours the reviewer named, as the plan has them, unchanged:** an `IS NULL`
point counts toward "a unique index with points on every column", though a unique
index holds any number of NULLs (section 6 writes "NULL points aside"); and a walk that
gives no ranges (`a IN ()`) is not preferred over another index's.
