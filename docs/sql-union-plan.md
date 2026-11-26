# `UNION` and `UNION ALL`: design plan

This is a plan for running compound queries in `db::sql`: step 7 of the order in
`docs/remaining_work.md`, section 7. A compound query is two `SELECT`s or more joined by
`UNION` or `UNION ALL`, with one `ORDER BY` and one `LIMIT` after the last. The parser has
taken one since the grammar was written (`Query.compounds`); the layer refuses it,
`Unsupported`, `UNION`, wherever a query stands.

```text
SELECT name, city FROM customers WHERE city = ?
UNION
SELECT name, city FROM suppliers WHERE city = ?
UNION ALL
SELECT name, 'archive' FROM archived
ORDER BY name LIMIT 20

  each SELECT            an arm: planned as a query of its own with no tail, its index
                         picked by its own WHERE, its rows read in row id order
  the result's columns   the first arm's names; each one type across the arms; a TEXT
                         one's collation settled as a comparison of the arms' would be
  UNION                  the rows of the first two arms, each given once: a row equal to
                         one already given is dropped (as DISTINCT compares rows)
  UNION ALL              the third arm's rows, every one
  ORDER BY name LIMIT 20 over the rows given, `name` the result column: 20 rows held
```

**Status:** built, every step (26 November 2026); the Implementation notes give each
step's report. Four questions were put to you before it was written, on 26
November 2026, and it is written to your answers ([assumptions](#assumptions) 1 to 4).
Twenty more assumptions are mine, each listed with its other choice: you went through
them all the same day, question by question, and confirmed each as written (5 to 24).
Written against
`cb57484`, 26 November 2026. Section 17 says what I read, what I ran and what I did not
check.

What came from `docs/remaining_work.md`, section 7, step 7, is one line: "`UNION` and
`UNION ALL`. `INTERSECT` and `EXCEPT` are refused by the parser." The aggregates plan's
section 20 adds that the plain form "compares result rows as `DISTINCT` does". Both hold.
Nothing in the grammar changes: `sqlparse`'s code is not touched.

In short:

1. **An arm is a query with no tail.** Each `SELECT` is planned by the code that plans a
   query today, given no `ORDER BY` and no `LIMIT`: its tables, joins, `WHERE`, grouping,
   `DISTINCT`, subqueries and index are its own (section 5).
2. **The result's columns**: as many in every arm, else `Invalid`. Named by the first arm.
   Each of one type across the arms, an untyped NULL fitting any, else `Type`: an INTEGER
   across from a REAL is refused (assumption 1). A TEXT column's collation is settled over
   the arms as a comparison settles it: a written `COLLATE` wins, else the columns' own,
   which must agree (assumption 2; section 4).
3. **A chain applies from left to right**, so the rows of every arm up to the one after
   the last plain `UNION` are given once, and the rows of the arms after it are appended
   whole (section 3).
4. **Equal rows are `DISTINCT`'s equal rows** (`Ordered`): NULL equals NULL, TEXT by the
   column's collation, the row kept the first met (section 3).
5. **The rows come arm by arm**, each arm's in its own order, a row of a plain `UNION` at
   its first appearance. So a `LIMIT` with no `ORDER BY`, an `EXISTS` and a correlated
   `IN` stop reading when they have what they need (sections 3 and 6, assumption 5).
6. **A sort key of the compound is any expression over the result columns**, which go by
   the first arm's names (assumption 3). `LIMIT` and `OFFSET` as a query's (section 5).
7. **A compound stands wherever a query does**: a statement, an `INSERT`'s source, a
   subquery of every form, correlated or not, and a subquery in `FROM` (section 7).
8. **One new node**, `Node::Union`, beside `Node::Query` and `Node::Join`, whose `Debug`
   forms are untouched. **No new error variant, no new constant, nothing in `tables`, no
   change to the parser** (section 9).
9. **The script tests go in the folders that are there** (assumption 4).

Five build steps: an arm planned without a tail, a change of no behaviour; a compound
planned and run; compounds in subqueries and writes; the oracle, the stack and the
deliberate breaks; the guide and the tidy-up. No step has a gate for you, but three stop
and report if a stack measurement that passes today fails (steps 1, 2 and 4).

Fourteen things are easy to miss:

- **`a UNION ALL b UNION c` drops the duplicates of all three**, and `a UNION b UNION ALL
  c` appends every row of `c`: the operators apply from left to right.
- **A plain `UNION` drops equal rows of one arm too**: `SELECT a FROM t UNION SELECT a
  FROM t WHERE FALSE` is `SELECT DISTINCT a FROM t`'s rows.
- **Two NULLs are equal** for a `UNION`, as for `DISTINCT`, and **`-0.0` is not `0.0`**,
  as for `DISTINCT`: SQLite gives one row for the two zeros.
- **`SELECT 1 FROM t UNION SELECT 1.0 FROM t` is a `Type` error**: write a `CAST`.
- **`SELECT name FROM a UNION ALL SELECT title FROM b`** is `Invalid` where `name` is
  `nocase` and `title` `binary`, though a `UNION ALL` compares nothing: the column would
  have no one collation for whatever reads it next. `COLLATE` on either arm settles it.
- **The first arm names the columns**: `SELECT a AS n FROM t UNION SELECT b FROM u ORDER
  BY b` is `NoColumn`, and so is `ORDER BY a` there, and `ORDER BY t.a` is `NoTable`:
  SQLite takes all three.
- **`ORDER BY n + 1` and `ORDER BY lower(name)` run**, where SQLite and PostgreSQL refuse
  an expression.
- **A result column named by its text is named in quotes**: after `SELECT a + 1 FROM t
  UNION ...`, the key is `ORDER BY "a + 1"`; `ORDER BY a + 1` is `NoColumn`. An alias is
  the plain way.
- **Two result columns of one name are `Ambiguous` when a sort key names one**, as two
  aliases are; SQLite takes the first.
- **An arm has no `ORDER BY` and no `LIMIT`**: `SELECT a FROM t ORDER BY a UNION ...` and
  `(SELECT ...) UNION (SELECT ...)` are parse errors, as in SQLite. A subquery in `FROM`
  is how an arm is cut: `SELECT * FROM (SELECT a FROM t ORDER BY a LIMIT 3) x UNION ALL
  ...`.
- **With no `ORDER BY` a plain `UNION`'s rows are not sorted**: they come as first met.
  SQLite's come sorted, and `SELECT DISTINCT`'s here come in the order of their columns.
  None of the three is promised. **With a `LIMIT` that changes the rows, not only their
  order**: over `a` of 3, 1, 3, NULL and NULL, `SELECT a FROM t UNION SELECT b FROM u LIMIT
  2` gives 3 and 1 here, where SQLite gave NULL and 1, and where `SELECT DISTINCT a FROM t
  LIMIT 2` here gives NULL and 1 (assumption 5).
- **An aggregate in the compound's `ORDER BY` is `Invalid`**, whatever the arms are.
- **A scalar subquery that is a `UNION ALL` of two arms of one row each is an error**,
  two rows; as a plain `UNION` of two equal rows it is one.
- **A correlated compound captures once for all its arms**: the arms share the captured
  values, and it is run for each row as any correlated subquery is.

## 1. Terms

- **A compound query**, or **a compound**: a `Query` whose `compounds` is not empty.
  **An arm**: one of its `SELECT`s, the first included. **Its operators**: the `UNION` or
  `UNION ALL` before each arm but the first.
- **A plain `UNION`**: one written without `ALL`.
- **The once arms**: the arms up to and including the one after the last plain `UNION`;
  none for a chain of `UNION ALL` alone. Their rows are given once. **The appended arms**:
  the rest.
- **The result row**: a row an arm gives, one value for each result column. **The tail**:
  the compound's `ORDER BY`, `LIMIT` and `OFFSET`.
- **A subquery**, **correlated**, **a capture**, **a run**, **the reference**: as in
  `docs/sql-subqueries-plan.md`, section 1. **A sort key's collation**, **the window**: as
  in `docs/sql-order-limit-plan.md`, sections 3 and 5.

## 2. What changes, and what does not

Changes:

- `plan/query.rs`: `check` lets a compound through and walks each arm; planning one
  `SELECT` takes the tail it is given, which for an arm is none; a compound goes to a new
  file, `plan/union.rs`.
- `plan.rs`: `Node::Union`, and `Node::output` for it.
- The executor: a new file, `exec/union.rs`, and the arm in `query_each`.
- `expr/bind.rs`: a `Place` for the compound's sort keys; `Around` lent to each arm in
  turn; `exists` for a compound.
- `plan/choose.rs`: the length a compound in `FROM` is taken to have.
- The nine tests that pin `Unsupported`, `UNION` (section 11).

Does not change:

- **`sqlparse`**: no keyword, no node, no field, no line of `parser.rs`. Every statement
  parses as today, and its stack test is not run again. `docs/sqlparse.md` changes only
  where it says what the layer runs.
- `sql::Error`, `NameError` and `ParameterError`: no new variant. `prepare`,
  `create_plan` and `execute`; `ResultSet`.
- A statement with no `UNION`: its plan, its plan's `Debug` form, its rows, its errors and
  the numbers of its parameters. `Node::Query` and `Node::Join` are untouched.
- `Bound` and its 64 bytes; `Subquery` and `Derived`, but for the comments that say what
  node one holds; `eval.rs`; `exec/subquery.rs`: a compound's node runs through
  `query_each` as any subquery's does.
- `plan/index.rs`, `plan/join.rs`'s loops, `plan/order.rs`'s rules, `plan/write.rs`,
  `params.rs` (its walk already goes through `compounds`), `names.rs`.
- Every number: `WALK_FACTOR`, `HOLD_BYTES`, `SEARCH`, `SET_VALUES`, `UNCOUNTED_ROWS`.
- `tables`, `collections`, the merge, the log and every stored byte. The script format,
  and `folders!` in `src/sqltest.rs`.

## 3. The rows

**The grammar**, as it is (`docs/sqlparse.md`):

```
query := select (UNION [ALL] select)* [ORDER BY ...] [LIMIT ... [OFFSET ...]]
```

A `select` ends at its `HAVING`. The list is flat: there are no parentheses around an arm,
so there is one reading, from left to right.

**The rows of a chain.** `x UNION ALL y` is the rows of `x` and then the rows of `y`. `x
UNION y` is those rows, each given once. Read from left to right, with `x` the chain so
far:

| The chain | Its rows |
| --- | --- |
| `a UNION ALL b` | Every row of `a`, then every row of `b` |
| `a UNION b` | The rows of `a` and `b`, each once |
| `a UNION ALL b UNION c` | The rows of `a`, `b` and `c`, each once: the last `UNION` drops the duplicates the `UNION ALL` kept |
| `a UNION b UNION ALL c` | The rows of `a` and `b`, each once, then every row of `c`, those equal to a row of `a` or `b` too |

So one number says it: the once arms are the first `k`, `k` the place after the last plain
`UNION`; a row of them is given unless it equals a row already given; a row of an appended
arm is always given. SQLite 3.50.4 gave the rows of the table's last two lines (section
17).

**Equal rows.** Two result rows are equal when each pair of values is, as a `SELECT
DISTINCT`'s are (`docs/sql-aggregates-plan.md`, section 11; `aggregate::Ordered`): NULL
equals NULL; TEXT by the result column's collation (section 4); a REAL by the index's
order, in which `-0.0` is not `0.0`; no two types meet, since a column has one. **The row
kept** of equal ones is the first met: of `Ann` and `ANN` under `nocase`, the spelling of
the earlier arm, and within an arm of the row read first.

**The order with no `ORDER BY`.** The rows come arm by arm in the order written, each
arm's rows in the order that arm gives them, a once arm's row at its first appearance.
An arm on one table gives its rows in row id order whatever its access (section 5); an
arm that groups or is a `SELECT DISTINCT`, in the order it gives today; an arm that is a
join, in the order of its loops, which follows the plan. The guide promises no order
without an `ORDER BY`, as for every query (assumption 5).

**The tail** applies to the rows so given: sorted by the keys, ties in the order given,
then cut to the window. A `LIMIT` with no `ORDER BY` takes the first rows given, and the
read stops there: an arm past the window's end is not read at all, and no subquery of it
is run. `LIMIT 0` reads nothing.

**What is held in memory**: for a plain `UNION`, every distinct row of the once arms,
until the last of them ends; under an `ORDER BY`, the rows the sort holds (with a `LIMIT`,
the rows wanted at most). Outside the budget of held tables, as a `DISTINCT`'s rows and a
sort's are.

## 4. The result's columns

Settled when the plan is made, once every arm is planned.

**How many.** Every arm gives as many columns as the first, `*` and `t.*` counted as the
columns they give. An arm that does not is `Invalid`, `the SELECTs of a UNION give
different numbers of columns`, at the name of that arm's first table in `FROM` (for a
subquery there, its alias: `query::table_span`): the tree gives a `SELECT`, a `*` and the
word `UNION` no span, and every arm has a first table (as an `INSERT`'s width is refused
at its target's name). "An arm's first table's name" below is that span. The first arm that differs from the
first is the one refused.

**Their names** are the first arm's result columns' names, by today's rule: an alias as
written, else a column's stored name, else the item's text. A later arm's names and
aliases name nothing outside their arm. Two result columns can have one name.

**Their types** (assumption 1). For each column, from left to right, over the arms from
left to right:

- The column's type is that of the first arm whose item has a type. An item of no type, an
  untyped NULL, fits any column.
- A later arm's item of another type is `Type`, `the SELECTs of a UNION give a column
  values of one type`, `found` the column's type and the item's, at the item's span, or
  for a column of `*` or `t.*` at the name of that arm's first table.
- Nothing converts: an INTEGER across from a REAL is that error. `CAST(a AS REAL)` in the
  arm is the conversion.
- A column no arm types has no type, as `SELECT NULL` has none today.

**Their collations** (assumption 2), for a TEXT column. Each arm's item has an origin, as
a comparison's operand has (`bind::Origin`): a written `COLLATE`, a column's own, or none.
Over all the arms together, as `Binder::collation` settles two operands:

| The arms' items | The column's collation |
| --- | --- |
| One or more written `COLLATE`s, all of one name | That name, whatever the other arms' columns have |
| Two written `COLLATE`s of different names | `Invalid`, `two collations written for one column of a UNION`, at the second's name |
| None written; the columns' own, all of one name | That name |
| None written; two columns' own of different names | `Invalid`, `a column of a UNION from columns of different collations: write COLLATE`, at the later arm's item, or its first table's name |
| None written and no column: strings, parameters, expressions | None: `binary` wherever it is compared |

It is the same for a `UNION ALL`, where nothing is compared (the third choice of the
question put to you: the column would otherwise carry no collation, silently, to a sort
key, an `IN` or a query around a subquery in `FROM`).

**Where the collation is used.** A plain `UNION` compares each TEXT column by it,
`binary` for none. A sort key that is the column takes it as a column's own. A compound
that is a subquery hands it on in `Planned.origins`, as a query does: to `IN` and a
quantified comparison (`Binder::compared`), to a row subquery, and to a subquery in
`FROM`'s columns (`query::derived`). **A collation the handle lacks** is `NoCollation`
where it is first compared: for a plain `UNION`, at the first arm's item (its first
table's name for `*`), as a `SELECT DISTINCT`'s is; for a sort key, at the key.

**The order of these refusals**: every arm planned whole first, from left to right, each
with its own refusals in today's order; then the counts, the first arm that differs; then
each column from left to right, its types and then its collation; then the tail.

## 5. Planning

**The walk that reads nothing** (`query::check`). For a compound: each arm in the order
written, its parts (in `FROM`, each source, a subquery there checked whole, and a `FULL
JOIN`) and then its forms (`check_forms`), as a query's are today; then the tail's forms.
For a query of one `SELECT` that is today's order. The refusal of `UNION` goes.

- **The tail's place** is new, `Place::CompoundOrder`: an aggregate in a sort key of a
  compound is `Invalid`, `an aggregate function in the ORDER BY of a UNION`, at the call,
  whether or not an arm groups. A column's position is `Unsupported` as everywhere
  (`check_position`). The `LIMIT` and the `OFFSET` are `Place::Window`, as today.
- **`check` still gives one `grouped`**, the first `SELECT`'s, so that its five callers
  (`query`, `Plans::subquery`, `derived`, `write::insert` and the walk) do not change. The
  compound's planner asks `check_forms` again for each arm; it reads nothing and cannot
  fail there. A `HAVING` on an arm that groups nothing is refused by that arm's walk.

**An arm planned without a tail** (step 1, a change of no behaviour). Five functions take
a `&Query` and read `query.select`, `query.order_by` and `query.limit` from it:
`query::checked_with_spans`, `join::planned`, `group::planned`, `group::tail` and
`Made::new`. They take instead a `SELECT` and the tail it is planned with:

```rust
/// One `SELECT` and the tail it is planned with: a query's own, or none for an arm of a
/// compound.
pub(super) struct Block<'q> {
    pub(super) select: &'q Select,
    pub(super) order_by: &'q [OrderByItem],
    pub(super) limit: Option<&'q Limit>,
}
```

`checked_with_spans` keeps its signature and its callers: for a query of one `SELECT` it
makes the block of the whole query and calls the function that was its body; for a
compound its first lines hand on with one plain `return union::planned(...)`, so that its
frame, which sits under every level of a subquery, holds nothing more (section 8).

**A compound** (`plan/union.rs`, `planned`, not inlined), given what `checked_with_spans`
is given:

1. **Each arm**, from left to right: `check_forms` for its `grouped`, then the block's
   planner with no tail. What comes back is a `Planned`: a `Node::Query` or a `Node::Join`
   with no keys and no window, its `origins` and its `spans`.
   - **One `Around` for all the arms.** `Around` is taken by value today; it gains a call
     that lends it again for a shorter time, and each arm is given the loan. So the arms of
     a compound that is a subquery capture through the one `Capturing` of the query around
     it: a value two arms name is captured once, the `Bound::Outer` numbers are one
     numbering, and the subquery's `captures` are the compound's.
   - **The choices** a test gives (`Choices`) reach an arm as they reach a subquery
     (`for_subqueries`): the reads, and the order chosen or as written; an order given and
     the lengths given are for a statement of one `SELECT`.
   - **An arm's read is in row id order.** An arm that is a `Node::Query` with no grouping
     and no `DISTINCT` has its access put through `group::in_row_id_order`: `Ids::Sorted`
     in place of `Ids::Any`. So the row a plain `UNION` keeps of equal ones, and the rows a
     `LIMIT` with no `ORDER BY` takes, are the same by an index and by the scan of the
     reference (assumption 6). A grouped arm reads so already; a join's rows follow its
     loops, as today.
2. **The result's columns**, section 4: the counts, then each column's type and collation.
   `by`, for a compound with a plain `UNION`: each column's collation, `binary` for a TEXT
   one with none, checked against the handle; empty for a chain of `UNION ALL` alone.
3. **The sort keys**, by a binder that has no columns and one alias for each result
   column: the alias's name the column's name, its value `Bound::Column(i)`, the column of
   the result row, with the column's type and its collation's origin. The part is
   `Part::Having`, which finds an alias, and the binder groups nothing. Then
   `order::keys`, as it is: a key that is a bare name is the alias's value whole; inside
   any other key a name finds an alias too, there being no column before it; a key that
   folds to a constant is checked and left out.
   - **A name no result column has** is `NoColumn` (a qualified one `NoTable`), or, in a
     compound that is a subquery, what the query around it finds, as a name in any
     subquery's sort key is.
   - **Two result columns of one name** are `Ambiguous` at the key that names one
     (`alias_index`), as two aliases are (the subqueries plan's assumption 27).
   - **A column of no type** is a key of NULLs; inside an expression it is an untyped
     NULL, which it is for every row.
   - **`typed.key_collation`** gives a TEXT key its collation: a `COLLATE` written in the
     key, else the column's settled one, else `binary`.
4. **The window**, by `binder.without_columns()` and `order::window`, as a query's:
   settled now, a NULL or a number below zero `Invalid`.
5. **The node** (section 9), and for `Planned`: `origins`, each column's settled collation
   as an `Origin` (the first written one, else the column's own, else `None`); `spans`,
   for each column the span of the item that gave it its type, the first arm's for a
   column of no type, `None` where that item is a column of `*` or `t.*`.

**An arm's index** is picked as a query's is, by its own `WHERE` (`index::pick`, a made
read, a join's lookups). Nothing of the tail reaches an arm: no index is picked for the
compound's order, and no `LIMIT` is carried into an arm (section 16).

## 6. Running

`exec/union.rs`, called from `query_each` by one plain `return` at its top, before the
arms for `Node::Join` and `Node::Query`:

```text
LIMIT 0                       nothing is read
for each arm, in order        query_each(arm), in the compound's own Env
  a once arm's row            dropped if the rows seen hold one equal to it; else kept
                              among them, and given on
  an appended arm's row       given on
  after the last once arm     the rows seen are dropped
a row given on
  no keys, no window          to `each`, which can stop the read
  no keys, a window           counted: past the offset to `each`; the read stopped when
                              the window is full
  keys                        held with its keys' values (`order::Held`); when the last
                              arm ends, the window's rows to `each`
```

- **The rows seen** are a `BTreeSet` of `Ordered` rows by `by`. A row is cloned into it
  when kept: a plain `UNION` holds each distinct row there until the once arms end.
- **Every arm runs in the `Env` the compound is run in**: the same captured values, the
  same `Subqueries`. So a correlated compound is run for each row of the query around it
  through `Runner::run`, as any correlated subquery is, and an uncorrelated one at most
  once a statement, kept by its number: `exec/subquery.rs` is not changed. No arm goes
  through `Runner::derived`, whose rows are kept for the statement with no captured value.
- **Stopping**: when `each` answers `Break`, or the window is full, the arm in hand stops
  its read (`query_each`'s `each` does) and no later arm is started.
- **An error** in an arm ends the compound with no rows, as a query's does.
- **A sort key** is evaluated against the result row, in the compound's `Env`.
- **Each arm has its own budget of held tables** (`limits.budget`), one arm's dropped
  before the next is read, as each run of a subquery has its own (assumption 7).
- **`exec::note`** counts what the arms read, as it does today.

## 7. Where a compound stands

Everywhere a `Query` is planned, since each goes through `checked_with_spans`:

| Where | What it takes of the compound | Changed |
| --- | --- | --- |
| A statement | Its rows; the result's names and types from `Node::output` | `exec::run_held`'s arm, `Node::output` |
| `INSERT INTO t ... query` | The same, each result column's type checked by `check_stored`, at `spans` | Nothing |
| A scalar subquery | One column; a second row given is its error | Nothing |
| `IN (subquery)`, `op ANY` and `op ALL` | One column, compared by its type and `origins[0]` | Nothing |
| A row subquery, and `IN` and the quantified comparisons of rows | As many columns as the row; the pairs' types and collations from `output` and `origins` | Nothing |
| `EXISTS` | Whether a row is given | `Binder::exists` |
| A subquery in `FROM` | Its columns: the names, the types (one of no type `Invalid`, as today) and the collations | `choose::derived_length` |

- **`EXISTS`** leaves a query's select items and sort keys out of its plan today, but for
  a `SELECT DISTINCT`'s. For a compound: the sort keys always; and, where it has no plain
  `UNION`, each arm's select items by today's rule for that arm. Where it has one, the
  items decide which rows are equal, so they stay (assumption 8). SQLite 3.50.4 does the
  same: an item that overflows under `EXISTS` is not met in either arm of a `UNION ALL`,
  and is `integer overflow` under a plain `UNION` (section 17). Today's `if let` skips
  any other node in silence: it becomes a `match` that names all three.
  - **The arms' rows are then of no one length**: an arm whose items are left out gives
    empty rows, a `SELECT DISTINCT` arm its own. Nothing reads them: `once` is 0, the keys
    are gone, and the window counts rows. The compound's own `output` is left as it is,
    for its names, and the executor asserts no width.
- **`derived_length`**, the rows a subquery in `FROM` is taken to give, has an
  `unreachable!` a compound would reach. For a compound: the sum of its arms' lengths by
  today's rule (1 for an aggregate query with no `GROUP BY`, else `UNCOUNTED_ROWS`),
  saturating, or the `LIMIT`'s count if that is less (assumption 9). Not measured, as
  `UNCOUNTED_ROWS` is not.
- **A correlated compound** in a `WHERE` costs its arms' reads for each row. Nothing is
  kept between runs, as for any correlated subquery.
- **An `UPDATE` and a `DELETE`** take a compound only inside a subquery of an expression.
- **A compound that reads the table a write changes** sees it as the statement found it,
  as any query in a write does (the writes plan's section 3).

## 8. The stack

- **The parser** is not touched: its margin and its test stand as they are.
- **`Node`** gains one variant of one box (section 9), so that its derived `Debug`,
  `Clone` and `PartialEq` hold one slot more. Those frames are on the stack once a level
  of a subquery, not once a level of an expression; a compound adds a level of `Node`, its
  arm's, at each level of a subquery that is one.
- **Planning** gains frames between a subquery and its arm: `union::planned`, then the
  block's planner. `checked_with_spans` hands a compound on by a plain `return`, so that a
  query of one `SELECT` plans through the frames of today. The shape that overflows today
  on 448 KiB (an alias of the tallest item named in the tallest `ON`, below
  `join::planned`'s frame, which you kept as it stands) is the one to watch: step 1 changes
  what `join::planned` is given.
- **Running** gains `exec/union.rs`'s frame and a second `query_each` at each level.
- **A chain of arms is flat**: a loop in the parser, in the walk, in the planner and in
  the executor, and a `Vec` in the plan. The parser caps no chain's length.

`depth` gains: a compound as each of 16 nested scalar subqueries, as each of 16 nested
subqueries in `FROM`, and as each of 16 nested `IN`s that name the statement's column; the
tallest expression (a chain of 126 `+`) as a second arm's item, as a second arm's `WHERE`
and as the compound's sort key; an alias of the tallest item named in the compound's sort
key (the bound tree copied in); and a chain of 2,000 arms, parsed, planned, formatted,
cloned, compared, dropped and run.

Steps 1, 2 and 4 run `depth` on 448 and 416 KiB against what passes there today. **If a
shape that passes today fails**, the step stops and reports what overflows before anything
is changed to fit. The remedies, in the order I would try them: the work moved out of the
frame that grew, into a function not inlined; the block passed by reference where it is
passed by value. Not a larger stack without your word.

## 9. The plan and the executor

**`plan.rs`**:

```rust
/// A compound query (`docs/sql-union-plan.md`): the rows of its arms in turn, those of
/// the first `once` given once, then sorted by `order` and cut to `window`.
Union(Box<Union>),
```

```rust
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Union {
    /// Each `SELECT`'s plan in the order written, a [`Node::Query`] or a [`Node::Join`]
    /// with no sort key and no window; every one gives a row of `output`'s length, but
    /// under `EXISTS`, where the items of a chain of `UNION ALL` alone are left out.
    pub(super) arms: Vec<Node>,
    /// How many of the first arms' rows are given once: those up to the arm after the
    /// last plain `UNION`; 0 for a chain of `UNION ALL` alone.
    pub(super) once: usize,
    /// The collation each result column is compared by, as a `DISTINCT`'s; empty where
    /// `once` is 0.
    pub(super) by: Vec<Option<String>>,
    /// The result columns: the first arm's names, the types of section 4, each value the
    /// column of the result row.
    pub(super) output: Vec<Output>,
    /// The sort keys, bound against the result row.
    pub(super) order: Vec<Key>,
    pub(super) window: Option<Window>,
}
```

`Node::output` gives a compound's `output`. `Node::Query`'s and `Node::Join`'s fields and
`Debug` forms are as today, so no test that reads a plan is edited. Four comments say "a
`Node::Query` or a `Node::Join`" of a node that may now be a compound, and are corrected:
`Planned`'s, `Derived.node`'s and `Rows::Query`'s in `plan.rs`, and `Subquery.node`'s in
`expr.rs`.

**Every `match` on a query's node** takes the third variant: `Node::output`,
`exec::run_held`, `exec::query_each`, `choose::derived_length` and `Binder::exists`
(section 7). `exec/group.rs`'s `query` is given a `Node::Query` or a `Node::Join` alone,
by `query_each`, and keeps its `unreachable!`.

**`plan/query.rs`**: `check` and `check_parts`; `Block`; `checked_with_spans`'s hand-on.
**`plan/union.rs`**: section 5. **`plan/group.rs`**, **`plan/join.rs`**: the block in place
of the query. **`expr/bind.rs`**: `Place::CompoundOrder` and its text; `Around`'s loan; a
constructor of a result column's `Typed` (its `collation` is private to the file);
`exists`. **`exec.rs`**: the two arms. **`exec/union.rs`**: section 6.
**`plan/choose.rs`**: `derived_length`.

**Errors.** No new variant:

| Error | From |
| --- | --- |
| `ParseError` | As today: an arm with an `ORDER BY` or a `LIMIT`, a parenthesised arm, `INTERSECT`, `EXCEPT`, `UNION DISTINCT` |
| `Invalid` | Section 4's three texts; section 5's aggregate in a sort key; an arm's own |
| `Type` | Section 4's, at the item or the arm's first table |
| `Name` | `NoColumn`, `NoTable` and `Ambiguous` in a sort key; `NoCollation` |
| `Unsupported` | A column's position in the compound's `ORDER BY`, as everywhere; `UNION` no more |
| `Evaluation` | An arm's, and a sort key's, when a row reaches it |

`Unsupported`'s `span` is still `None` for a whole statement and for `SELECT *, *`;
`error.rs`'s comment loses `UNION`.

**Built for a rewrite to come** (the subqueries plan, section 15): nothing here goes
against its six points. A compound that is a subquery is bound before a read is chosen,
reads the query around it through its captures alone, and is run in `exec/subquery.rs`
alone.

## 10. The promise, the reference and the oracle

**The reference** of a statement is the subqueries plan's (section 13): every table of
every query scanned, every later table of a join held (`Choices::scanned`). For a
compound: each arm so read, and section 3's rows made of them.

**The promise**: a compound gives the rows its reference gives, where the reference runs
without an error; and with no join in an arm, in the same order. It holds because an arm
is a query, whose promise is the plans' before this one; because an arm on one table
gives its rows in row id order by any access; and because the rows seen, the sort and the
window read only the rows the arms give, in the order given.

**What may differ from the reference**, as it may today: with a join in an arm, the order
of the rows with no `ORDER BY`, and so the row a plain `UNION` keeps of equal ones that
differ in spelling, and the rows a `LIMIT` alone takes; and which error is raised.

**The oracle** (`union_oracle`, section 11) holds a compound against something written
apart: each arm run as a statement of its own, which the oracles before this one hold,
and the compound's rows made from those by a few lines of the test: appended, dropped by
a comparison written in the test, sorted and cut.

## 11. Tests

**The layer** (`src/sql/tests/`), two new topics and the topics that are there:

- **`union`**, new, by hand:
  - Section 3's table, each chain of two and of three arms, with rows that repeat inside
    an arm and across arms; NULLs; a chain of `UNION ALL` alone; one of twelve arms.
  - The order with no `ORDER BY`, and the row kept under `nocase`, each by an index and by
    a scan.
  - Section 4: the counts, with `*` and `t.*`; the names; each pair of types, an untyped
    NULL in each place, a column no arm types; every line of the collations' table, over
    two arms and over three (a column's, a column's and a written one in each order); each
    refusal's text and span, at an item and at a first table's name; the order of the
    refusals across arms.
  - The tail: a key that is a result column, an expression over two, a `COLLATE`, `DESC`,
    a quoted name of a column named by its text, a constant; `Ambiguous`, `NoColumn`,
    `NoTable`; an aggregate, a position; `LIMIT` and `OFFSET` with and without keys;
    `LIMIT 0`; a parameter in an arm, in a key and in the `LIMIT`, numbered by the text.
  - What is read (`exec::note`): a `LIMIT` with no key that the first arm fills reads
    nothing of the second and runs none of its subqueries; `LIMIT 0` reads nothing.
  - Arms of every kind: a join, a `GROUP BY`, a `SELECT DISTINCT`, a system table, a
    subquery in `FROM`, a subquery in a `WHERE`.
  - The plan: `once` for each chain; an arm's `Ids::Sorted`; the `Debug` form of a
    statement with no `UNION` unchanged (no expectation edited in `picking`, `reads`,
    `oracle`, `join_picking`, `sub_picking`).
- **`union_oracle`**, new (`UNION_ORACLE_SEED`, `UNION_ORACLE_N`): random compounds of two
  to five arms over `oracle`'s twins, each arm a query of `model`'s expressions with a
  `WHERE` an index answers or not, operators mixed, a tail of result columns and
  expressions over them, a window. Three checks: the reference against section 10's
  oracle; each plan at the factors 0, 16 and `u64::MAX` against the reference, rows and
  order; and the same compound as a subquery in `FROM` and as an `IN`'s subquery against
  its rows.
- **`subqueries`**, **`correlated`**, **`derived`**, **`quantified`**, **`rows`**: a
  compound as each form of subquery; a correlated one, both arms naming the outer row,
  against the same statement with the outer values written in; a value two arms name
  captured once (the plan's `captures`); the runs counted, once a statement uncorrelated
  and once a row correlated; `EXISTS` over a `UNION ALL` whose item would fail (no error)
  and over a plain `UNION` (the error); a scalar's second row.
- **`sub_oracle`**: a compound of two of its subqueries among its forms, in its generator,
  its writer and its reference.
- **`sub_sqlite`**: the statements of section 17 whose rows do not depart, with the rows
  SQLite 3.50.4 gave, each with an `ORDER BY` of every column.
- **`insert`**, **`sub_writes`**, **`write_oracle`**, **`halloween`**, **`atomic`**: an
  `INSERT` from a compound, one that reads its target among them; a type refused at the
  item that gave the column its type; an arm that fails at its last row changes nothing.
- **`join_order`**, **`join_budget`**: a join in an arm planned by its own lengths; each
  arm's budget its own.
- **`types`**: section 4's types for every pair. **`params`**: numbering across arms.
- **`depth`**: section 8's shapes.
- **Three tests that pin the refusal** are rewritten: `joins.rs` (line 332),
  `subqueries.rs` (457) and `system.rs` (453), each to what the statement gives now.

**The script files**, in the folders that are there (assumption 4):

| File | New | What goes in it |
| --- | --- | --- |
| `select/union.sqltest` | Yes | Section 3's chains; NULLs; the names; the tail, each kind of key, the window; arms that group, are `DISTINCT`, join |
| `compare/types.sqltest` | No | Section 4's types, each refusal |
| `compare/collations.sqltest` | No | Section 4's table, the row kept, a sort key's collation |
| `logic/null.sqltest` | No | NULLs equal for a `UNION`, an untyped NULL across from a column |
| `subqueries/union.sqltest` | Yes | A compound as each form, correlated and not, in `FROM`, nested |
| `subqueries/writes.sqltest`, `writes/insert.sqltest` | No | An `INSERT` from a compound; one that reads its target |
| `index/keys.sqltest` | No | An arm through an index against the same statement on a table with none |
| `system/tables.sqltest` | No | A compound of system tables |
| `params/params.sqltest` | No | Parameters across arms and in the tail |
| `grammar/select.sqltest` | No | The parse errors: an arm with an `ORDER BY`, a parenthesised arm, `INTERSECT` |
| `refused/query.sqltest`, `refused/writes.sqltest` | No | The six cases of `Unsupported`, `UNION` rewritten: where one pinned the order of refusals, a `FULL JOIN` or a `REGEXP` stands in its place; the new refusals and their order |

A case sorts its rows unless the order is what it is about.

**Deliberate breaks**, each made, seen to fail a named test, and put back (the file
touched after):

- `once` counted to the last plain `UNION`'s left arm, not its right; `once` the whole
  chain where its last operator is `ALL`; the rows seen not dropped after the once arms,
  so that an appended arm's row is dropped.
- Rows compared by `binary` whatever `by` says; the later of equal rows kept; two NULLs
  taken as different.
- A column's type taken from the first arm though it is an untyped NULL; an INTEGER let
  through across from a REAL; the counts compared after the types (an index out of range,
  or the wrong refusal).
- A written `COLLATE` in a later arm passed over for the first arm's column; two columns'
  collations that differ let through under `UNION ALL`; `origins` given as the first
  arm's, so that an `IN` around the compound compares by the wrong collation.
- The window applied to each arm; a `LIMIT` with no key not stopping the read (by the rows
  counted); `LIMIT 0` reading.
- An arm's access left `Ids::Any` (the row kept differs between the factors).
- Each arm given an `Around` of its own, so that two arms' captures share a number; the
  arms run with no captured values.
- `EXISTS` leaving the items out under a plain `UNION`; `derived_length`'s arm left out
  (a panic in `join_order`).
- The sort keys bound against the first arm's columns, not the result row; an aggregate
  let into a key.
- `check` not walking a later arm's forms (a `REGEXP` there not refused).

## 12. The source

| File | Change |
| --- | --- |
| `src/sql/plan/query.rs` | `check`, `check_parts`; `Block`; the hand-on to `union`; its documentation's order of refusals |
| `src/sql/plan/union.rs` | New: section 5 |
| `src/sql/plan.rs` | `Node::Union`, `Union`, `Node::output`; the module's line |
| `src/sql/plan/group.rs`, `src/sql/plan/join.rs` | A block in place of a query |
| `src/sql/plan/choose.rs` | `derived_length` |
| `src/sql/expr/bind.rs` | `Place::CompoundOrder`; `Around`'s loan; a result column's `Typed`; `exists` |
| `src/sql/exec.rs` | `run_held`'s and `query_each`'s arms; the module's documentation |
| `src/sql/exec/union.rs` | New: section 6 |
| `src/sql/error.rs` | The comment on `Unsupported`'s span |
| `src/sql.rs` | The module's documentation |
| `src/sql/expr.rs` | The comment on `Subquery.node` |
| `src/sql/tests.rs`, `src/sql/tests/` | Section 11 |
| `sqltests/` | Section 11's table |

Nothing in `sqlparse/src/`, `tables`, `collections`, `magoi`, `src/sql/names.rs`,
`params.rs`, `result.rs`, `expr/eval.rs`, `exec/subquery.rs`, `exec/group.rs`,
`exec/order.rs`, `exec/join.rs`, `plan/index.rs`, `plan/order.rs`, `plan/write.rs`,
`src/sqltest.rs`, the merge or the stored formats, unless a step's report says why.

## 13. The estimate

One line is new: the length a compound in `FROM` is taken to have (section 7). A compound
after `IN` is a set of `SET_VALUES` when the plan is made, as any subquery is. The planner
weighs nothing else of a compound: each arm is planned for itself, and the order of the
arms is the order written.

## 14. Documentation

- **`docs/client/sql.md`**:
  - Section 4, a part of its own, "`UNION` and `UNION ALL`": sections 3 and 4 of this
    plan, the tail's keys, where a compound stands, what is held in memory, what is read
    and when a read stops; a snippet, run. The result's columns paragraph; "Refused"
    (line 224) and the order of refusals; "Subqueries", "what a subquery may be" (line
    563) and `EXISTS`'s items.
  - Section 3's table of errors (line 143): `UNION` out of `Unsupported`'s span.
  - Section 9 (line 1987): `UNION` out of what it does not do, and a line "More of
    compounds" with section 16's list. Section 10: rules on an arm's `ORDER BY` (write a
    subquery in `FROM`), on `UNION` against `UNION ALL` where no duplicate can be (the
    plain one holds every row), and on a `CAST` or a `COLLATE` where arms disagree.
- **`docs/client/introduction.md`**, its line on what `db::sql` runs (line 534): `UNION`
  out of what is not there.
- **`docs/sqlparse.md`**: its opening paragraph on what `db::sql` runs. Nothing in the
  dialect's description.
- **`docs/sqltest.md`**, section 10: the two new files in their folders' rows.
- **`.claude/rules/sql.md`**: this plan among its plans and its paths; `error.rs`'s line;
  `plan/query.rs`'s line (`Block`, `check` over the arms); `plan/union.rs` and
  `exec/union.rs`; `Node::Union`; the new tests; "Adding a statement" (a statement that
  holds a query takes a compound with it); the stack's new measurement.
- **`.claude/rules/sqlparse.md`**: the Project paragraph's list of what the layer refuses.
- **`.claude/rules/sqltest.md`**: the new files and the count of tests.
- **`.claude/rules/client-guide.md`**: "a rule of compounds" in its row for `sql`.
- **`CLAUDE.md`**: the plan in the line for `.claude/rules/sql.md`, and out of "Plans not
  built yet".
- **`docs/remaining_work.md`**: its opening and section 1, section 7's step 7, what
  section 16 leaves in section 5, and section 16's reads in section 8 under a heading of
  their own.

## 15. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo fmt`.
No step makes a commit.

1. **An arm planned without a tail.** Section 5's `Block`: the five functions take a
   `SELECT` and a tail. `UNION` is refused as today.
   - Tests: none new.
   - Done when: the checks pass; no test and no script file was edited; and `depth`, as it
     is, passes on 448 and 416 KiB as it does today, 10 runs of 10, the shape that
     overflows on 448 overflowing still and passing on 512. If a shape that passes today
     fails, the step stops and reports what overflows before anything is changed to fit
     (section 8).
2. **A compound planned and run.** Sections 3 to 6 and 9: `check`, `plan/union.rs`,
   `Node::Union`, `exec/union.rs`, `Place::CompoundOrder`, and every `match` of section
   9, so that no place a compound can reach panics.
   - Tests: `union`; `types`; `params`; the three Rust tests and the six script cases that
     pin the refusal, rewritten; `select/union.sqltest`, `compare/`, `logic/null.sqltest`,
     `system/tables.sqltest`, `params/params.sqltest`, `index/keys.sqltest`, `grammar/`,
     `refused/`.
   - Done when: the checks pass; no test of a plan's `Debug` form was edited; `SELECT a
     FROM t UNION ALL SELECT b FROM u LIMIT 3`, on a `t` of five rows, reads three rows
     and none of `u`, by the rows counted; and `depth`, as it is, passes on 448 and 416
     KiB as it does today. If a shape that passes today fails, the step stops and reports.
3. **Compounds in subqueries and writes.** Section 7 held by tests: every form, correlated
   and not, in `FROM`, in an `INSERT`.
   - Tests: `subqueries`, `correlated`, `derived`, `quantified`, `rows`, `sub_oracle`,
     `sub_sqlite`, `insert`, `sub_writes`, `write_oracle`, `halloween`, `atomic`,
     `join_order`, `join_budget`; `subqueries/union.sqltest`, `subqueries/writes.sqltest`,
     `writes/insert.sqltest`, `refused/writes.sqltest`.
   - Done when: the checks pass; a correlated compound whose two arms name one outer
     column shows one capture; and two breaks of section 11's seventh line have each
     failed `sub_oracle`.
4. **The oracle, the stack and the deliberate breaks.** `union_oracle`; `depth`'s new
   shapes; every break of section 11 not yet made.
   - Done when: the checks pass; `union_oracle` has run 10,000 compounds on three seeds;
     `depth` passes on the 1 MiB it runs on; measured on 448 and 416 KiB, 10 runs of 10,
     every shape that passes there today passes, the new ones too; and every break has
     been made and put back. If a shape that passes today fails, the step stops and
     reports what overflows before anything is changed to fit.
5. **The guide and the tidy-up.** Section 14, the guide's snippet run,
   `docs/remaining_work.md`.

No step measures a speed: the plan adds no number, and an arm's read is a query's.

## 16. Later, and not part of this plan

- **`INTERSECT` and `EXCEPT`**, and `UNION DISTINCT` as a spelling: the parser's first.
  Both compare rows as a plain `UNION` does, and `INTERSECT` binds tighter than `UNION`.
- **Parenthesised arms**, and with them an arm's own `ORDER BY` and `LIMIT`: the grammar's
  first. A subquery in `FROM` does it today.
- **A column's position as a sort key** (`ORDER BY 1`), refused everywhere today, and the
  most asked for on a compound, whose columns have no good names.
- **A sort key that names a later arm's column**, `t.a`, or an item's expression as
  written, as SQLite takes them.
- **An INTEGER across from a REAL made a REAL**, as PostgreSQL has it: with a rule for
  where the layer converts without a `CAST`.
- **The tail carried into the arms**: under `UNION ALL` with keys and a `LIMIT`, each arm
  needs its first `offset + count` rows by the keys alone, and an arm whose index holds
  the order can be read in it and merged, so that no arm is read whole.
- **A `WHERE` around a compound in `FROM` carried into its arms**, with the subqueries
  plan's merging of a subquery in `FROM` (its section 20), which views need.
- **`OR` read as a `UNION` of two index reads** (index picking, section 14): with a
  compound's node there is something to rewrite it to.
- **A plain `UNION` that holds less**: rows hashed; the rows seen not cloned; one too
  large for memory; a `UNION` proved a `UNION ALL` where the arms cannot share a row.
- **`EXISTS` over a plain `UNION` not making its items** where no window counts the rows:
  whether a row exists does not depend on which are equal.
- **An estimate of a compound's rows**, for a subquery in `FROM` and a set.
- **`VALUES` as an arm**, with `VALUES` as a query; **`WITH`**, and a recursive one, whose
  body is a `UNION ALL`.

## 17. What I checked

**Read:** `CLAUDE.md`; `docs/remaining_work.md`, whole; `.claude/rules/sql.md`,
`sqlparse.md`, `sqltest.md` and `client-guide.md`; `docs/sql-row-values-plan.md` to its
section 3 and from its section 8 to its assumptions, for the form of a plan; in
`sqlparse/src/`, `ast.rs`'s `Query`, `CompoundSelect`, `Select` and `TableRef`, and
`parser.rs`'s `parse_query`; in `src/sql/`, whole: `plan.rs`, `plan/query.rs`,
`plan/group.rs`, `plan/order.rs`, `exec.rs`, `exec/group.rs`, `exec/order.rs`,
`exec/subquery.rs` and `error.rs` to `NameError`; in part: `plan/join.rs`'s `planned`,
`plan/write.rs` to `delete`, `plan/choose.rs`'s `derived_length`, `params.rs`'s walk
(which goes through `compounds` already), `expr.rs`'s `Subquery` and `Capture`,
`expr/aggregate.rs`'s `Ordered`, and in `expr/bind.rs` `Place`, `Typed`, `Origin`,
`Alias`, `alias_index`, `Part`, `Around`, `Enclosing`, `Plans`, `Capturing`, the binder's
constructors and `part`, `resolve`, and from `subquery` to `collation`; the headings of
`docs/client/sql.md`, its lines that name `UNION` and its section 9; the names of the
script files and the lines of `refused/query.sqltest` that pin `UNION`.

**Run:** a search for `UNION`, `compound`, `INTERSECT` and `EXCEPT` over the repository:
nine places assert `Unsupported`, `UNION` (five in `refused/query.sqltest`, at lines 38,
77, 229, 238 and 241; one in `refused/writes.sqltest`, line 92; and the three Rust tests
of section 11). A search for every `match` on `Node::Query` and `Node::Join` outside the
tests: the five of section 9, and `exec/group.rs`'s. A search for `query.select`,
`query.order_by` and `query.limit` in `plan/`: the five functions of section 5. `git log
-1 --format=%h` gave `cb57484`. Nothing was compiled.

**Run against SQLite** (3.50.4, through Python 3.14's `sqlite3`, 26 November 2026; `t
(id, a, s COLLATE nocase, r)` of (1, 3, 'B', 1.0), (2, 1, 'a', 2.5), (3, 3, 'b', NULL),
(4, NULL, NULL, NULL) and (5, NULL, 'A', 3.0); `u (id, b, x, q)` of (1, 1, 'A', 1.0), (2,
2, 'b', 2.0), (3, NULL, 'c', NULL) and (4, 3, 'B', 3.0); the script is not in the
repository):

- **The chains**: `a UNION b` gave NULL, 1, 2 and 3, one NULL, sorted; `UNION ALL` the
  nine rows, `t`'s and then `u`'s; `a UNION ALL b UNION SELECT 9 ...` the five distinct
  values; `a UNION b UNION ALL SELECT 3 FROM u` the four and then four 3s.
- **The columns**: two arms of different widths are `SELECTs to the left and right of
  UNION do not have the same number of result columns`; the names are the first arm's
  (`one`, not `two`); `SELECT * FROM t UNION SELECT * FROM u` runs.
- **The types**: any mix runs: INTEGER with TEXT in one column; `SELECT 1 ... UNION SELECT
  1.0 ...` one row, 1.0; `SELECT 0.0 ... UNION SELECT -0.0 ...` one row. All three depart
  here (assumption 1, and `DISTINCT`'s equality).
- **The collations**: the leftmost arm whose column has one. `s UNION x` compared by
  `nocase` (four rows), `x UNION s` by `binary` (six), `x UNION s COLLATE nocase` by
  `binary` still, `'A' UNION s` by `nocase`. Departs here (assumption 2): the second and
  third are refused or go by the written one.
- **`ORDER BY`**: the first arm's alias; a later arm's column name (`b`); the first arm's
  column under its alias (`a`); `t.a`; a position; an expression written as an item is (`a
  + 1` after `SELECT a + 1`). Refused, `1st ORDER BY term does not match any column in
  the result set`: `n + 1`, `abs(n)`, `id`, `count(*)`. A key's `COLLATE` is taken.
- **An arm's tail**: `ORDER BY clause should come after UNION not before`, the same for
  `LIMIT`; a parenthesised arm is a syntax error.
- **Where it stands**: after `IN`; in `FROM`; correlated in a subquery in `FROM` of a
  scalar subquery (which this layer refuses: a subquery in `FROM` sees nothing outside);
  correlated under `EXISTS`; as a scalar subquery, a plain `UNION` of two equal rows
  giving one.
- **The window**: `LIMIT 2` of a plain `UNION` takes the first two of the sorted rows,
  NULL and 1, where this plan takes the first two met, 3 and 1.
- **`EXISTS`** (a second run, `t (a)` of 1 and 2, `u (b)` of 1): `EXISTS (SELECT
  abs(-9223372036854775808) FROM u UNION ALL SELECT b FROM u)` is TRUE, and so with the
  arms the other way round; with a plain `UNION` it is `integer overflow`. As assumption
  8 has it.

**Not checked:**

- **The SQL standard's own text**, and PostgreSQL, which was neither read nor run: what is
  said of it (names only in a compound's `ORDER BY`, an INTEGER across from a REAL made
  numeric) is from memory.
- **What `Node::Union`, the block and the new frames cost the stack.** Nothing was built.
  Steps 1, 2 and 4 measure.
- **That a binder of no columns and one alias a result column binds a sort key as section
  5 says.** Read, not run: `resolve` finds an alias for a bare name that is no column
  where `may_alias` is set, which `Part::Having` sets; `order::keys` looks among the
  aliases first. That a qualified name there is `NoTable` rests on the binder going by a
  name no qualifier can be.
- **That `Around` can be lent to each arm in turn** as the borrow checker has it:
  `Around::Query` holds a `&mut dyn Enclosing`, lent again as `shorten` moves it.
- **That an arm's `Planned` needs nothing of the tail but its keys and window**: read in
  `checked_with_spans`, `group::tail` and `join::planned`; `order::access` returns the
  access as picked where there is neither.
- **`plan/join.rs` past `planned`, `plan/index.rs`, `expr/eval.rs`, `exec/join.rs`**, and
  the bodies of the tests named in section 11: how `oracle`'s twins and `model`'s
  generator are shared with a new oracle, and how `sub_oracle` takes a new form.
- **The parse errors' texts** for an arm with a tail and a parenthesised arm:
  `sqlparse/tests/parse.rs` holds them (lines 2997 to 3008); not run.
- **`docs/client/sql.md`'s text**, past its headings, its section 9 and the lines that
  name `UNION`.

## Assumptions

**Decided by you, 26 November 2026**, before the plan was written, each with what SQLite
3.50.4 gave beside it:

1. **Each result column is of one type across the arms, or an untyped NULL**: an INTEGER
   across from a REAL is `Type`. *Other choices:* the INTEGER made a REAL, as PostgreSQL
   has it; any mix, as SQLite runs it.
2. **A TEXT result column's collation is settled as a comparison settles it**, under
   `UNION ALL` too: a written `COLLATE` wins, two written that differ and two columns'
   that differ are `Invalid`. *Other choices:* the leftmost arm's that has one, as SQLite;
   the rule for a plain `UNION` and no collation, with no refusal, under `UNION ALL`.
3. **A sort key of a compound is any expression over the result columns**, named by the
   first arm. *Other choices:* a bare name alone, as the SQL standard has it; SQLite's (a
   name of any arm, `t.a`, an item's expression as written, and no other expression).
4. **The script tests go in the folders that are there**: two new files (`select/union`,
   `subqueries/union`) and cases in the files that are there. *Other choice:* a folder of
   their own.

**Mine.** Each was put to you on 26 November 2026, question by question, with its other
choice beside it, an example of both and what SQLite 3.50.4 gave where it was run, and
you confirmed every one as written.

5. **With no `ORDER BY`, the rows come as first met**, arm by arm, so that a read can stop
   early. It decides rows as well as their order: a `LIMIT` with no `ORDER BY` takes the
   first rows met (3 and 1 in section 17's run), where SQLite took the first of the
   sorted rows (NULL and 1), and where a `SELECT DISTINCT ... LIMIT` in this layer takes
   the first in the order of its columns. *Other choice:* a plain `UNION`'s rows in the
   order of their columns, as a `SELECT DISTINCT`'s come here and as SQLite's came: one
   rule with `DISTINCT` and SQLite's rows under a `LIMIT`, every once arm read whole
   before a row is given (so no early stop for a `LIMIT`, an `EXISTS` or a correlated
   `IN`), and no clone of a row kept.
6. **An arm on one table is always read in row id order** (`Ids::Sorted`). *Other choice:*
   only where the compound has a plain `UNION` or a tail, `Ids::Any` for a bare chain of
   `UNION ALL`: the ids of that one case not sorted.
7. **Each arm has its own budget of held tables.** *Other choice:* one budget a compound,
   an arm's held bytes counted against the next though they are dropped.
8. **`EXISTS` leaves the arms' items out only where the compound has no plain `UNION`**,
   as SQLite 3.50.4 ran. *Other choices:* never, so that `EXISTS (SELECT 1 / 0 FROM t UNION ALL ...)` fails
   where `EXISTS (SELECT 1 / 0 FROM t)` does not; or also under a plain `UNION` with no
   window (section 16).
9. **A compound in `FROM` is taken to have the sum of its arms' lengths.** *Other choice:*
   `UNCOUNTED_ROWS` whatever its arms.
10. **Equal rows are `DISTINCT`'s**: `-0.0` is not `0.0`, where SQLite gives one row.
    *Other choice:* the two zeros equal for a `UNION` alone, two rules of equality.
11. **A collation is settled over all the arms together**, so that a `COLLATE` written in
    the third arm settles two columns that differ in the first two. *Other choice:* arm by
    arm from the left, each pair as a comparison, which refuses them before it reads the
    third.
12. **A mismatch between arms is refused at the later arm's item, or at the name of that
    arm's first table**, with no span added to the tree. *Other choice:* a span for the
    word `UNION` in `sqlparse` (`CompoundSelect.span`), a change to the parser under its
    stack margin of about 7 KB.
13. **The refusals' texts**: section 4's three and section 5's one. *Other choice:* the
    comparison's own two texts for the collations.
14. **Two result columns of one name are `Ambiguous` where a sort key names one.** *Other
    choice:* the first, as SQLite takes it.
15. **A name in the compound's sort key that no result column has is looked for in the
    query around a subquery**, as any subquery's sort key's is. *Other choice:* `NoColumn`
    there, the result columns being all a compound's tail sees.
16. **An aggregate in a compound's sort key is `Invalid`**, with a text of its own.
    *Other choice:* the text a plain query's has, `an aggregate function in the ORDER BY
    of a query that groups nothing`, which is wrong where the arms group.
17. **A compound is one new node**, `Node::Union`, boxed, its arms whole plans. *Other
    choice:* the arms as sources of a `Node::Query` (`Source::Union`), which would give a
    compound the tail's index path and change `Node::Query`'s every reader.
18. **Planning one `SELECT` takes a `Block`**, a `SELECT` and a tail. *Other choice:* each
    arm copied into a `Query` of its own with an empty tail, a clone of its tree at every
    plan.
19. **`check` gives the first `SELECT`'s `grouped`** and the compound's planner walks each
    arm again. *Other choice:* `check` giving one for each arm, and its five callers
    changed.
20. **A test's choices reach an arm as they reach a subquery**: no order and no lengths
    can be given for an arm. *Other choice:* `Choices` holding a list, one entry an arm.
21. **A plain `UNION` keeps its rows in a `BTreeSet`**, compared value by value, a clone
    of each kept row: no hashing, as groups and `DISTINCT` have none.
22. **Nothing of the tail reaches an arm**: no index for the order, no `LIMIT` carried in.
    *Other choice:* under `UNION ALL`, each arm planned with the keys and `LIMIT offset +
    count`, a sixth build step (section 16).
23. **The tests' choices**: two topics of their own (`union`, `union_oracle`); a compound
    added to `sub_oracle`'s forms; `sub_sqlite` held to SQLite's rows where they do not
    depart. *Other choice:* `sub_oracle` left as it is, a correlated compound held by hand
    alone.
24. **No gate for you and no speed measured**: the plan adds no number. *Other choice:* a
    step on the laptop server before the guide, a plain `UNION` timed against `SELECT
    DISTINCT` and `UNION ALL` over the same rows, reported at a gate.

## Implementation notes

### Step 1: an arm planned without a tail (26 November 2026)

Built as section 5 has it. `plan/query.rs` has `Block` (a `SELECT`, its `ORDER BY` and
its `LIMIT`, `Copy`, passed by value) and `planned`, the body `checked_with_spans` was,
which `checked_with_spans` now calls with `Block::of(query)`; `join::planned`,
`group::planned`, `group::tail` and `Made::new` take the block or its `SELECT`. `UNION`
is refused as before.

- **Checks**: `cargo test`, `cargo clippy --all-targets -- -D warnings` and `cargo fmt
  --check` pass. No test's expectation and no script file was edited.
- **One edit to a test, for the measurement**: `depth`'s `run_all` reads two more
  variables, `SQL_DEPTH_EXACT=<name>` (the shape of that name alone) and
  `SQL_DEPTH_SKIP=<name>` (every shape but it). A stack overflow ends the process at the
  first shape that overflows, so with the known shape failing on 448 KiB nothing after
  it was measured there; unset, the test runs as before.
- **The stack**, measured before the step and after it, the same both times: every
  shape but the known one (an alias of a chain of `+` in an `ON`'s chain) passes 10
  runs of 10 on 448 and on 416 KiB; the known one fails on 448 and 416 and passes on
  512.

### Step 2: a compound planned and run (26 November 2026)

Built as sections 3 to 6 and 9 have it.

- **The planner**: `query::check` walks each arm's parts and forms and gives the
  compound's tail `Place::CompoundOrder`; `check_parts` takes a `SELECT`.
  `checked_with_spans` hands a compound on to `union::planned` (`plan/union.rs`, not
  inlined) by a plain `return` before it makes the block. `union::planned` plans each
  arm through `query::planned` with no tail and `Around::lend`, then the counts, then
  each column (`settled`: the type, then `collation` over all the arms), `by` for a plain
  `UNION` (`compared_by`, `NoCollation` at the first arm's item), then the sort keys by
  `Binder::joined` of no columns and one `Alias` a result column
  (`Typed::result_column`), `Part::Having`, `order::keys` and `order::window`. The four
  texts are constants of `plan/union.rs` (`COUNTS`, `TYPES`, `WRITTEN`, `OWN`), and
  `plan::union` is `pub(super)` for the tests that name them.
- **`Around::lend`** reborrows the `&mut Uses` or the `&mut dyn Enclosing` for the arm;
  the borrow checker took it as written (section 17's open point).
- **The executor**: `exec/union.rs`, `rows` and `arms`. Its `each` is a
  `&mut dyn FnMut`: `query_each` runs a compound through `union::rows`, which runs each
  arm through `query_each` again, and with a generic `each` the two would instantiate
  each other without end.
- **`EXISTS`** is a `match` that names the three nodes; today's rule moved into a
  function, `existing`, which a compound with no plain `UNION` applies to each arm.
- **`derived_length`** sums the arms' lengths (assumption 9). It is reached by step 3's
  tests.
- **Every place a compound reaches**: `Node::output`, `exec::run_held`,
  `exec::query_each`, `choose::derived_length` and `Binder::exists`; a search for
  `Node::Query`, `Node::Join` and `.output()` outside the tests found no other `if let`,
  `let ... else` or `_ =>` a compound reaches (`exec/subquery.rs`'s row width reads
  `output()`, which a compound has).
- **Tests**: `union`, new (eleven tests: the chains, the row kept by an index and by a
  scan at three factors, the counts and names, the types of every pair, the
  collations' table over two and three arms, the order of refusals, the tail, the
  parameters, what is read, arms of every kind, the plan); `types` gained
  `a_compounds_columns_for_every_type` and `params`
  `parameters_across_the_arms_of_a_compound`. The three Rust tests that pinned
  `Unsupported`, `UNION` now hold the rows: `joins` (24 rows), `subqueries` (the `IN`'s
  three ids) and `system` (a compound of `system.tables` is its rows). Scripts:
  `select/union.sqltest`, new (8 tests); a test each in `compare/types`,
  `compare/collations`, `logic/null`, `index/keys`, `params/params`, `system/tables`,
  `grammar/select` and `refused/query`; the six cases of `refused/` rewritten, each
  where it pinned an order with a `FULL JOIN` or a `REGEXP` in a later arm in its place,
  and `SELECT * FROM t UNION SELECT * FROM t ORDER BY 1` now the position's refusal. The
  blessed steps were read line by line.
- **Checks**: the three pass. No test of a plan's `Debug` form was edited. `SELECT a
  FROM t UNION ALL SELECT b FROM u LIMIT 3` on a `t` of five rows walks three rows and
  none of `u` (`a_limit_alone_stops_the_read`).
- **The stack**: as before the step: every shape but the known one passes 10 runs of 10
  on 448 and 416 KiB; the known one fails on 448 and 416 and passes on 512.

### Step 3: compounds in subqueries and writes (26 November 2026)

No code changed: section 7 held as step 2 built it. Tests only.

- **`sub_oracle`**: a subquery whose item is columns (a scalar's column, `IN`, a
  quantified comparison, `EXISTS`, the forms over a row) is a compound one time in four:
  a second arm of the same item by the same alias under `UNION` or `UNION ALL`, with a
  `WHERE` of its own generated as the first's, either correlated or both (`Arm`,
  `G::arm_filter`, the writer's second `SELECT`). The reference's `run` gives the first
  arm's rows and then the second's, stops where `each` does, and passes over a plain
  `UNION`'s row whose item's columns equal one given (NULL equal to NULL, `=` by the
  column's collation). On its seed: 612 runs of a plain `UNION`, 596 of a `UNION ALL`,
  1,196 correlated and 312 with both arms correlated, each asserted above 10.
- **The two breaks of section 11's seventh line**, each made and put back (the file
  copied to the scratchpad first, restored byte for byte, touched): the arms run with no
  captured values (`exec/union.rs` given `Env { outer: &[] }`) failed `sub_oracle` with an
  index out of bounds in `plan/index.rs`; each arm numbering its captures afresh
  (`Capturing`'s keys cleared before each arm is lent, so the second arm's first capture
  is `Outer(0)` too) failed it with `values that do not compare`, the second arm's `m.id`
  read as the first arm's `m.r`.
- **By hand**: `subqueries` (`a_compound_as_each_form`: a scalar of a plain `UNION` of two
  equal rows, the error of a `UNION ALL` of them at the subquery, `EXISTS` over a `UNION
  ALL` whose item would fail and over a plain `UNION` where it does, `IN` and `NOT IN`
  with a NULL, `> ALL` and `= ANY`, a row, one run a statement); `correlated` (both arms
  naming `a.id`, against the statement with the values written in for each row; one
  capture, `[Capture::Column(0)]`, for the column both arms name and two for two, the
  second arm's `Outer(1)`; three runs for three rows; `EXISTS`); `derived` (names,
  settled collations, the column of no type at the first arm's item, nested, joined,
  run once); `quantified` (three compounds, uncorrelated and correlated, against
  `EXISTS`); `rows`; `insert` (the type at the item that gave it, the width at the
  target's name, the compound's own refusal first); `sub_writes`, `halloween` and
  `atomic`; `join_order` (`choose::lengths` of a compound in `FROM`: 2,000, 1,001, 5 and
  3,000; a join of one; a join in an arm ordered by its own estimate where the statement
  was given the order `[1, 0]`); `join_budget` (two arms each holding `b` under a budget
  of `b`'s bytes read 2 × (3 + 4) rows).
- **`write_oracle`** gained `an_insert_from_a_compound_of_random_wheres`: an `INSERT INTO
  sc` from a compound of two of `oracle`'s random `WHERE`s on `ix`, at the three factors,
  against the reference's rows (170 statements ran, 81 of them a plain `UNION`).
- **`sub_sqlite`** gained `compounds_as_sqlite_gave_them`: 17 queries and 4 writes run
  through SQLite 3.50.4 (Python 3.14's `sqlite3`, the script in the scratchpad, not in
  the repository). Left out, as a departure: an `IN` of a `nocase` column against a
  compound's `binary` one, which SQLite compares by the left one's and this dialect
  refuses. The dialect needs an alias on a subquery in `FROM`; SQLite gave the same rows
  with it.
- **Scripts**: `subqueries/union.sqltest`, new (7 tests); a test each in
  `subqueries/writes`, `writes/insert` and `refused/writes` (the walk over the arms before
  the target, then the target, then the compound's refusals, then its width and types).
  The blessed steps were read line by line.
- **Checks**: the three pass.

### Step 4: the oracle, the stack and the deliberate breaks (26 November 2026)

- **`union_oracle`**, new (`UNION_ORACLE_SEED`, default 1,126; `UNION_ORACLE_N`, default
  300). A compound of two to five arms of one to three result columns, each standing for a
  column of `model`'s `COLUMNS` of its type and collation and aliased by its name in the
  first arm; an arm's item the column, an untyped NULL one time in eight, or `model`'s
  expression of the column's type under a `COLLATE` of its collation for TEXT (one whose
  type `model::type_of` says is another, as `NULL - 1` is, is the column instead), one arm
  drawn for each column holding the column itself so that every column is typed; each
  arm's `WHERE` `oracle`'s `random_where`; the operators mixed; up to two keys, a result
  column or `model`'s expression over the result columns, `DESC` one time in three; a
  window one time in two, `LIMIT 0` among them. The oracle is section 10's: each arm by
  `model::reference`, appended, a plain `UNION`'s once arms' rows dropped by
  `reference_cmp` in each column's collation, the keys evaluated by `model::eval` over the
  result row, a stable sort, the window. Where an arm fails alone, the reference must fail
  with its error, or with an error at a key, or with a window give rows. Found while
  building it: a sort key that folds to a constant orders nothing and is left out, so a
  window with such a key stops the read as one with no key does; the oracle takes that.
  Each plan chosen on `ix` at the factors 0, 16 and `u64::MAX` gives the reference's rows
  and order; the compound in `FROM` its rows and order; after `IN` (of a row for two
  columns or more) the rows of `sc` equal to one of its rows. 10,000 compounds on each of
  three seeds (1,126, 7 and 20,261,126) pass: some 7,150 ran a seed, 2,900 had an arm
  that failed, 5,300 a plain `UNION`, 4,400 keys, 3,800 a window, 7,100 an arm read through
  an index, and about 100 failed at a key exactly as the oracle said.
- **`depth`'s shapes** (section 8), `unions()`: compounds as scalar subqueries nested 16
  deep each naming the statement's column, in `FROM` nested 16 deep, after `IN` nested 16
  deep naming the statement's column; a chain of 127 `+` as a second arm's item, 126 in a
  second arm's `WHERE`, 127 as the compound's sort key, and an alias of one named in the
  sort key's chain; and a chain of 2,000 arms. Each reads `u`, which no write of the test
  changes, and gives one row. The alias shape: a compound's sort key names a result
  column, whose value is `Bound::Column(c)`, so the item's tree is not copied in as section
  8 thought; the shape stands as a tall item and a tall key together.
- **The stack, and what was changed to fit** (section 8's remedies; no shape that passed
  before failed at any step, and no stack was made larger). With the code of step 2, the
  three nested shapes overflowed: on 448 and 416 KiB, and the scalar one and the one after
  `IN` on 512 too, all in planning. Measured by the address of a local in each frame along
  one level, in a debug build: a level of a plain scalar subquery is some 19.9 KB of
  planner stack and a compound's was 31.4 KB, `union::planned`'s frame some 7 KB (every
  value of the rest of the plan a slot of its own, `Planned` 416 bytes, `Node` 368) and the
  function that planned one arm some 4 KB more. `union::planned` now holds the loop over
  the arms alone, what is done with an arm is `kept`'s (given it by reference, so that no
  copy of the arm's `Result<Planned, Error>` is in the loop's frame), and the rest
  `finished`'s, each not inlined: a level some 21 KB, the deepest capture of the scalar
  shape 405,792 bytes below `run_all` against 429,088 before. It then overflowed in the
  run: a level of the plain shape there is some 21.0 KB and the compound's was 26.6 KB,
  since the compound's own `query_each` frame (~2 KB) stayed under its arms' and
  `union::rows` held every path's values (~1 KB). `Runner::run_captured`
  (`exec/subquery.rs`, which section 12 listed as untouched) now hands a compound straight
  to `union::rows`, and `rows` only picks among `arms`, `first` and `sorted`, each not
  inlined. With that, measured 10 runs of 10 on 448 and on 416 KiB: every shape but the
  known one passes, the new ones too; the known one fails on 448 and 416 and passes on 512,
  as before. Clippy's `question_mark` refused two hand-written `match`es kept to save a slot
  a level; with `?` the three nested shapes pass 10 runs on 448 KiB, so `?` stayed.
- **A shape section 8 did not list**: compounds nested 16 deep through the sort key, each
  compound's key a scalar subquery that is the next. Planned, it fits; run, it overflowed
  on 448 KiB, where the same statement with no `UNION` passes on 416: a level of the run
  was some 25 KB, the sort key's subqueries evaluated under `union::rows`, `sorted`,
  `arms`, the arm's read and four closures. `sorted` now has a loop over the arms of its
  own, one closure taking a row once (`fresh`, the comparison with the rows seen) and then
  its keys (`keyed`), the window given by `window`, each not inlined; `arms`' closure
  leaves the comparison to `fresh` too. It then passes 10 runs on 448 and 416 KiB, with
  the others.
- **Measuring aids in `depth`**: besides step 1's `SQL_DEPTH_EXACT` and `SQL_DEPTH_SKIP`
  (now a list separated by `|`), `SQL_DEPTH_TRACE=1` prints each phase as it starts (parse,
  plan, the two `Debug` forms, clone, run), which is how the overflow above was placed.
- **The deliberate breaks of section 11**, each made in the working tree from a copy in
  the scratchpad, its tests run, the file put back byte for byte and touched (a script,
  not in the repository); every one failed a named test:

  | Break | Failed |
  | --- | --- |
  | `once` counted to the last plain `UNION`'s left arm | `union`: the chains, the plan, the collations, the row kept, the tail, arms of every kind, the types |
  | `once` the whole chain where the last operator is `ALL` | `union`: the chains, the plan, arms of every kind |
  | the rows seen kept for the appended arms | `union`: the chains, arms of every kind |
  | rows compared by `binary` whatever `by` says | `union`: the chains, the collations, the row kept |
  | the later of equal rows kept | `union`: the chains, the collations, the row kept, a `LIMIT` alone |
  | two NULLs taken as different | `union`: the chains, the types, the tail |
  | a column's type taken from the first arm though it is an untyped NULL | `types::a_compounds_columns_for_every_type`, `union` (seven) |
  | an INTEGER let through across from a REAL | `union`: the types, the order of refusals |
  | the counts compared after the types | `union`: the columns, the order of refusals |
  | a later arm's written `COLLATE` passed over for the first arm's column | `union`: the collations, the order of refusals |
  | two columns' collations that differ let through | `derived::a_compound_in_from`, `union`: the collations, the order of refusals |
  | `origins` the first arm's | `union`: the collations (the `IN` around the compound) |
  | the window applied to each arm | `union`: a `LIMIT` alone, the tail, the plan, the order of refusals |
  | a `LIMIT` with no key not stopping the read | `union::a_limit_alone_stops_the_read` (the rows counted) |
  | `LIMIT 0` reading | `union::a_limit_alone_stops_the_read` |
  | an arm's access left `Ids::Any` | `union`: the row kept (at the factor 0), `union_oracle` |
  | `EXISTS` leaving the items out under a plain `UNION` | `subqueries::a_compound_as_each_form` |
  | `derived_length`'s arm left out | `join_order::a_compound_in_the_estimate` (a panic) |
  | the sort keys bound against the first arm's columns | `union` (six) |
  | an aggregate let into a sort key | `union`: the order of refusals |
  | `check` not walking a later arm's forms | `union`: the order of refusals |
  | the arms run with no captured values (step 3) | `sub_oracle` |
  | each arm numbering its captures afresh (step 3) | `sub_oracle` |

  Two are not quite as section 11 words them: "the later of equal rows kept" holds the once
  arms' rows and gives them after the last once arm, the later replacing the earlier in
  its place; and "two columns' collations that differ let through under `UNION ALL`" lets
  them through under a plain `UNION` too, the two being one check.
- **`NoCollation`** (section 4), which no test reached: `union::a_collation_the_handle_lacks`
  plans on a handle without `nocase` (`Db::with_collations`): at the first arm's item for a
  plain `UNION`, at the first table's name for `*`, at a sort key; a `UNION ALL` with no
  key runs.
- **Checks**: the three pass.

### Step 5: the guide and the tidy-up (26 November 2026)

- **`docs/client/sql.md`**: section 4 has a part of its own, "`UNION` and `UNION ALL`"
  (the rows of a chain, equal rows and the row kept, an arm, the result's columns, their
  types and collations, the tail over the result row, the order of the rows, what is read
  and what is held, where one stands, `EXISTS` over one, the order of refusals, the plan's
  `Debug` form) and a snippet, compiled and run as written in a throwaway example after
  the quick start, then deleted; the result's columns paragraph, "Refused", the order of
  refusals, "Subqueries" (a subquery may be a compound) and `EXISTS`'s items point to it;
  section 3's table has no `UNION` in `Unsupported`'s span; section 9 lost `UNION` and
  gained "More of compounds" (section 16's list); section 10 rules 30 to 32 (an arm cut by
  a subquery in `FROM`; `UNION ALL` where the arms cannot share a row; a `CAST` or a
  `COLLATE` where the arms disagree, and an `ORDER BY` where the order or a `LIMIT`'s rows
  matter).
- **`docs/client/introduction.md`**, **`docs/sqlparse.md`** (its opening paragraph) and
  **`docs/sqltest.md`** (section 10's rows for `select/` and `subqueries/`); `src/sql.rs`'s
  module documentation (the plan among its plans, the row values plan too, which it had
  left out, and a paragraph on compounds). What the guide says of PostgreSQL (a sort key
  that is an expression refused, an INTEGER across from a REAL made a REAL) is from memory,
  as section 17 says, and the guide says it was not run.
- **The rules**: `.claude/rules/sql.md` (this plan among its plans and paths; `error.rs`,
  `plan.rs`, `plan/query.rs`, `plan/union.rs`, `choose.rs`, the binder's, `exec/union.rs`
  and the tests; "Adding a statement"; the stack's measurement and its new aids),
  `sqlparse.md`, `sqltest.md` (the files, 494 tests) and `client-guide.md` ("a rule of
  compounds"); `CLAUDE.md` (the plan in the line for `.claude/rules/sql.md`, none left in
  "Plans not built yet"); `docs/remaining_work.md` (its opening, section 1, section 3, what
  section 16 leaves in section 5, section 7's step 7, and section 16's reads in section 8
  under "Compounds").

### The review (26 November 2026)

One reviewer (a Fable agent, read-only, given the plan, the base commit and the files, and
none of the implementer's conclusions) read the planner, the executor, every diff and the
tests, ran the suite and the lints, and ran some 70 statements of its own in a copy of the
tree. It found no wrong row, order, column or panic. Its five findings, each judged and
reproduced where it could be:

1. **The guide and a script comment said SQLite raises `division by zero` under a plain
   `UNION`.** True: SQLite's `1 / 0` is NULL (run again here: `EXISTS (SELECT 1 / 0 FROM b
   UNION SELECT y FROM b)` is 1). Section 17's evidence was `abs(-9223372036854775808)`,
   which is `integer overflow` there under a plain `UNION` and not under `UNION ALL`
   (run again, it holds). Fixed: the guide and `subqueries/union.sqltest` say so.
2. **A result column whose collation a `COLLATE` settled was "written" in the tail and "a
   column's own" outside.** Reproduced first, by a test that failed: `SELECT s AS n, x AS
   m FROM t, u WHERE t.id = u.id UNION ALL SELECT x COLLATE nocase, x FROM u ORDER BY n =
   m` ran, `n`'s written `nocase` winning over `m`'s `binary`, where the same comparison
   over the compound in `FROM` is `Invalid`; and two written in the first arm were refused
   at the first arm's `binary`, not at the key. Section 4 says "a sort key that is the
   column takes it as a column's own", so the tail's aliases now carry `Origin::Column`
   of the settled name: inside a key the comparison of two such columns is `Invalid`, `two
   columns of different collations compared`, at the key, as over the compound in `FROM`;
   a bare key sorts as before. `union::a_text_columns_collation_is_settled_over_the_arms`
   holds it, and the guide says it.
3. **`union_oracle` took any rows where an arm failed and there was a window.** True by
   reading. A break that swallows an arm's error under keys and a window was caught by
   another of its checks (a key's error), so the gap did not show on its own. Fixed:
   `Expected::ArmFails` carries the rows the arms before the failing one gave, and rows
   are taken only where no key reads a column, filling the window and beginning with the
   window of those rows. 10,000 compounds on each of three seeds pass with it.
4. **`rows` and `arms` in `exec/union.rs` lacked the `#[inline(never)]` their documentation
   claims.** Fixed (no effect on a debug build).
5. **Lesser.** `kept` takes the arm from a `&mut Result` by leaving an error that nothing
   reads: kept, its comment now says why (an `Option` around it would be a second slot of
   416 bytes in the frame under every level). `system`'s compound compared the rows in the
   order as built, which no `ORDER BY` promises: it now sorts both. Section 11's
   collations over three arms with the written one in each place: two cases added (in the
   first arm and in the second).

The checks pass after the fixes. Measured again on the final tree: every `depth` shape but
the known one passes 10 runs of 10 on 448 and on 416 KiB, and the known one fails on 448
and 416 and passes on 512, as before the plan; `union_oracle` passes 10,000 compounds on
each of the seeds 1,126, 7 and 20,261,126.
