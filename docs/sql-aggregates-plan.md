# Aggregates, `GROUP BY`, `HAVING` and `DISTINCT`: design plan

This is a plan for running aggregate functions, `GROUP BY`, `HAVING` and `SELECT
DISTINCT` in `db::sql`: step 4 of the order in `docs/remaining_work.md`, section 7.
A query on one table gains groups: its rows gathered by the values of some
expressions, a value computed over each group, groups filtered, and equal result
rows given once.

```text
SELECT city, count(*) AS n, max(joined) FROM users WHERE country = 'UK'
GROUP BY city HAVING n > 10 ORDER BY n DESC LIMIT 5
                                                     index ix (country)

  read     ix's range for country = 'UK', its rows in row id order
  group    by city, in city's collation: one group row for each group,
           [the columns of its shown row ..., count(*), max(joined)]
  having   n > 10, for each group row
  tail     the group rows sorted by n and cut to 5, then the outputs
```

**Status:** built, every step, on 25 November 2026 (its [Implementation
notes](#implementation-notes)). Every [assumption](#assumptions) answered (25 November 2026):
twelve confirmed as written, seven decided otherwise or added (1, 3, 12, 14, 20, 21
and 22, each as SQLite has it, run here), one withdrawn (2, which the answer to 1
made moot), and two carried from the functions plan (9 and 10). The sections below
build what you chose. Written
against `5b3436a`, 25 November 2026, and rewritten the same day after your answers.
Section 21 says what I read, what I ran and what I did not check.

What came from the earlier plans and from `docs/remaining_work.md`:

- **Section 7, step 4**: "Aggregates, `GROUP BY`, `HAVING` and `DISTINCT`, on one
  table, with step 3's functions and step 2's sort."
- **The functions plan** (`docs/sql-functions-plan.md`, section 7 and assumption 14,
  which you confirmed): the five names (`count`, `sum`, `avg`, `min`, `max`), what
  each takes and gives, `DISTINCT` inside one, and no scalar `min` or `max`. "Where
  an aggregate may stand, what it does to the select items beside it, and `GROUP BY`
  are step 4's."
- **The order-and-limit plan** (`docs/sql-order-limit-plan.md`, section 19):
  "`DISTINCT`, `GROUP BY` and aggregates: their `ORDER BY` sorts the rows they make,
  not the table's, so the keys are then bound against the result."
- **The parser** (`docs/sqlparse.md`): `SELECT [DISTINCT | ALL]`, `GROUP BY expr,
  ...`, `HAVING expr` (accepted without a `GROUP BY`), `name([DISTINCT] expr, ...)`
  and `name(*)` all parse. Nothing in the grammar changes.

**Three things in those did not hold as written**, and the plan says so where it
departs:

- **"With step 2's sort" is the sort and not its planning.** The heap and the order
  (`Held`, `Order` in `exec/order.rs`) are reused as they are. But `order::access`,
  `held` and `for_the_order` take a sort key that is a column for the order of the
  table's rows, and an aggregate query's keys order its groups. So its tail does
  not go through `order::access`, and the sort is split from the read it is written
  around (sections 10, 13 and 15).
- **"The outputs are evaluated for the window's rows alone"** (the order-and-limit
  plan, assumption 7, confirmed) cannot hold for `SELECT DISTINCT`: which rows are
  equal is a question about the outputs, so they are made for every row before the
  sort (section 11).
- **"An INTEGER sum outside `i64` is `integer overflow`"** (the functions plan,
  section 7) left open which sum. You chose the final one, so that a sum does not
  depend on the order of its rows (section 4, assumption 8).

In short:

1. **An aggregate query** is one with a `GROUP BY`, or an aggregate in a select
   item. Its rows are gathered into groups, and everything after the `WHERE` is
   computed from a **group row** for each group: the columns of the row the group
   shows, then its aggregates (section 3).
2. **The five aggregates**, as the functions plan settled them, each with `DISTINCT`
   allowed inside (section 4).
3. **An aggregate stands in a select item of a query, and in the `HAVING` and the
   `ORDER BY` of an aggregate query**, and nowhere else. Anywhere else it is
   `Invalid`, found by the walk that reads nothing (section 5).
4. **A group is the rows equal in every key**, by the order an index keeps, a TEXT
   key by a collation: NULLs are one group, and `-0.0` and `0.0` are two (section
   6).
5. **A column outside an aggregate is taken from the row the group shows**: its
   first row, the row of lowest id; or, in a query with exactly one `min` or `max`,
   the row that holds it. SQLite takes it from some row. Nothing is refused for not
   being grouped (section 7).
6. **A select item's alias is found in a `GROUP BY`, a `HAVING` and inside a sort
   key**, a column first, and stands for its item (sections 6, 9 and 10).
7. **`HAVING` keeps the groups it makes TRUE**, and is refused on a query that is
   not an aggregate query (section 9).
8. **The tail sorts and cuts the group rows** (section 10).
9. **`SELECT DISTINCT` gives equal result rows once**, equal by each column's
   collation; a sort key is that of the row kept, the first read (section 11).
10. **The rows under a grouping are read in row id order**, so that a group's first
    row, a REAL sum, and so the result of every query, are the same by a scan and
    through an index, row for row and in the same order (sections 12 and 13).
11. **`Bound` gains no variant** and the evaluator does not change: an output, a
    `HAVING` and a sort key of an aggregate query are ordinary bound expressions
    over the group row, in which a column of the table keeps its position (section
    15).

Seven build steps: one group with `count` and `sum`; the other aggregates and
`DISTINCT` inside one; `GROUP BY` with the tail; `HAVING`; `SELECT DISTINCT`; the
random tests and the stack; the guide and the tidy-up.

Twenty things are easy to miss:

- **`SELECT name, max(joined) FROM users GROUP BY city` gives the name of the row
  that holds the largest `joined`**, as SQLite does. Add a second `min` or `max`
  anywhere in the query, the same one written again in a `HAVING` included, and
  `name` is the first row's (assumption 21).
- **Which row a group shows is settled**: with no `min` or `max`, the row of lowest
  id, by any access. SQLite's depends on its plan (run here: `Bob` through an index,
  `Ann` without).
- **Each group holds a whole row**, its large values read, until the read ends.
- **`SELECT name, count(*) FROM t` over no rows gives `NULL, 0`**, for a `NOT NULL`
  column too: the one group has no first row.
- **`SELECT count(*) FROM t` reads every row**, each large value with it, as a scan
  does. No aggregate is answered from an index in this plan (assumption 15).
- **`SELECT a FROM t ORDER BY max(a)` is still refused**, now as `Invalid`: an
  aggregate in a sort key does not make an aggregate query, and nor does a `HAVING`.
- **`SELECT count(*) FROM nope` is now `NoTable`**, where it was `Unsupported`, `an
  aggregate function`.
- **`WHERE count(*) > 1` changes its error**, from `Unsupported` to `Invalid`: it is
  not something a later plan runs.
- **`sum` over no rows is NULL, not 0**, and `count` over no rows is 0.
- **With no `GROUP BY`, an empty table gives one row; with one, none.** `SELECT
  count(*) FROM t` on no rows is `0`; `SELECT count(*) FROM t GROUP BY a` is no
  rows.
- **`GROUP BY name` on a `nocase` column makes `Ann` and `ANN` one group**, and
  `SELECT name` shows the spelling of the group's shown row.
- **`-0.0` and `0.0` are two groups**, as `-0.0 = 0.0` is FALSE (the guide, section
  5.3). NULLs are one group, though `NULL = NULL` is not TRUE.
- **A bare name finds an alias by two rules**: a name that is a whole sort key
  finds the alias first; everywhere else an alias is found (inside a sort key's
  expression, in a `GROUP BY`, in a `HAVING`) a column is found first. All as SQLite
  ran here. And the second is new for a plain query too: `ORDER BY n + 1`, `NoColumn`
  today, finds the alias `n` (assumption 22).
- **`max(name)` has no collation**, as a scalar function's result has none: the
  largest is found by the column's collation, and `ORDER BY max(name)` then sorts by
  `binary`. Write `COLLATE`.
- **A `LIMIT` does not stop the read** of an aggregate query: the last row can start
  a group or change a sum. `LIMIT 0` still reads nothing.
- **`SELECT DISTINCT` evaluates every output for every row** the `WHERE` keeps, so
  an output that fails on a row outside the window is now raised.
- **`SELECT DISTINCT a FROM t ORDER BY b` runs**, and places each `a` by the `b` of
  the row kept for it, the row of lowest id: rows equal in `a` can differ in `b`.
- **There is no hashing.** A collation is a comparison alone, so groups are found by
  comparing: a row costs about `log g` comparisons of its keys among `g` groups.
- **The guide's "Not `max(id) + 1`"** (section 4, on making keys) says "there are no
  aggregates". There will be; it still is not a way to make a key, since a read is
  not guarded.
- **`Binder::call` and `Binder::column` are touched**, and a call is on the stack
  once a level of nested calls. The depth test is run again on 448 and 384 KiB
  (section 17).

## 1. Terms

- **An aggregate**: a call of `count`, `sum`, `avg`, `min` or `max`. Its **argument**
  is an expression over the table's columns, or `*`.
- **An aggregate query**: a query with a `GROUP BY`, or an aggregate in a select
  item. Any other query is **plain**.
- **A group key**, or key: one expression of a `GROUP BY`, bound: a value for each
  row, and the collation it is compared by if it is TEXT.
- **A group**: the rows the `WHERE` keeps that are equal in every key. With no key,
  all of them, and one group even of no rows.
- **A group's first row**: the first of its rows read, which is its row of lowest
  id (section 12).
- **A group's shown row**: the row its columns are taken from: its first row; or,
  in a query with exactly one `min` or `max`, the row that holds it (section 7).
- **The group row**: the values of the group's shown row, in the order of the
  table's columns, then the group's aggregates' results in the order written. The
  select items, the `HAVING` and the sort keys of an aggregate query are bound
  against it. For the one group of no rows, the columns are all NULL.
- **The source row**: a row of the table, what a plain query's expressions are bound
  against, and an aggregate's argument, a key and the `WHERE`.
- **The result row**: the outputs of one row. `SELECT DISTINCT` compares result rows.
- **The tail**, **the window**, **the rows wanted**, **a tie**: as in
  `docs/sql-order-limit-plan.md`, section 1.
- **The twins**, **the oracle**, **the reference**: as in
  `docs/index-picking-plan.md`, section 9, and `src/sql/tests/oracle.rs`.

## 2. What changes, and what does not

Changes:

- `check_parts` in `plan/query.rs` loses three refusals: `DISTINCT`, `GROUP BY` and
  `HAVING`.
- The walk for unsupported forms (`check_supported`) is told where it stands. An
  aggregate passes in a select item, and in the `HAVING` and the `ORDER BY` of an
  aggregate query, and is `Invalid` elsewhere, and inside another aggregate; a
  `HAVING` on a plain query is `Invalid` too.
- The table of functions says which aggregate a name is (`Named::Aggregate` holds
  it), with its count of arguments and its types.
- The binder binds an aggregate where one may stand, as a position after the
  table's columns, and finds a select item's alias in a `GROUP BY`, a `HAVING` and
  inside a sort key's expression. The last changes a plain query too: `ORDER BY n +
  1` finds the alias `n`, where it is `NoColumn` today.
- `Node::Query` gains what a grouping is and whether the query is `DISTINCT`
  (section 15).
- The planner gains `plan/group.rs`, the executor `exec/group.rs`, and `expr/` one
  file, the aggregates' states.
- `exec/order.rs`: the sort of a list of rows is split from the read of the table.

Does not change:

- The grammar and the AST.
- `Bound` and `expr/eval.rs`: a group row is a row, and a position in it is a
  `Bound::Column`.
- `sql::Error` and `NameError`: no new variant, so `.claude/rules/sqltest.md`'s
  "Adding a variant of `sql::Error`" does not apply.
- `prepare`, `create_plan` and `execute`; `ResultSet`; `Params`. `create_plan`
  still reads no row.
- The order of binding: every expression is bound once, in the order written.
- A plain query, an `UPDATE` and a `DELETE`: planned and run by the same code as
  today, `order::access` and the index path included, but for the alias inside a
  query's sort key.
- `index::pick`, its rule and its ranges: the `WHERE` of an aggregate query picks an
  index as any `WHERE` does.
- `tables`, `collections`, the merge, the log and every stored byte. The layer names
  nothing new of `tables`.
- The script format.

## 3. An aggregate query

A query is an aggregate query if either of these holds, found by reading the
statement alone (assumption 12, as SQLite has it):

- it has a `GROUP BY`;
- a select item holds an aggregate.

A `HAVING`, or an aggregate in a sort key, does not make one: on a plain query each
is refused (section 5).

```text
read -> WHERE -> groups -> HAVING -> [outputs, DISTINCT] -> sort -> window -> outputs
  source rows  |  group rows
```

- **Everything up to the groups sees source rows**: the `WHERE`, the keys, and each
  aggregate's argument.
- **Everything after sees group rows**: the `HAVING`, the select items and the sort
  keys. A column of the table named there is the shown row's (section 7).
- **With no `GROUP BY` there is one group**, of every row the `WHERE` keeps, and it
  is there even when no row is: `SELECT count(*), sum(a) FROM t WHERE FALSE` is one
  row, `0, NULL` (assumption 18).
- **With a `GROUP BY` a group has at least one row**, so no rows give no groups.
- **A `GROUP BY` needs no aggregate**: `SELECT city FROM users GROUP BY city` is an
  aggregate query, one row for each city.
- **The result's columns** are named and typed as a plain query's: an item with no
  alias by its text, so `count(*)` is the column `count(*)`.

## 4. The aggregates

From the functions plan's section 7, which you confirmed, with what it left open:

| Aggregate | Takes | Gives |
| --- | --- | --- |
| `count(*)` | | INTEGER, never NULL: the rows of the group |
| `count(x)` | Any type | INTEGER, never NULL: the rows whose `x` is not NULL |
| `sum(x)` | INTEGER or REAL | `x`'s type: the sum of the `x` that are not NULL; NULL if there is none |
| `avg(x)` | INTEGER or REAL | REAL: their sum divided by their number; NULL if there is none |
| `min(x)`, `max(x)` | Any type | `x`'s type: the first and the last of the `x` that are not NULL, in the order of a sort key; NULL if there is none |

- **One argument each**, any expression over the table's columns, a constant
  included (`count(1)`, `sum(2)`). `*` is `count`'s alone.
- **NULLs are passed over** by all but `count(*)`.
- **An untyped NULL is taken**, as everywhere: `count(NULL)` is 0, `sum(NULL)` and
  `min(NULL)` are untyped NULLs, `avg(NULL)` a REAL NULL.
- **`sum` of INTEGERs is exact** (assumption 8). The sum is kept in an `i128`, which
  no number of `i64`s can overflow, and one outside `i64` when the group ends is
  `Evaluation`, `integer overflow`, at the call. So `sum` over `i64::MAX`, `1` and
  `-1` is `i64::MAX`, whatever order they are read in.
- **`sum` of REALs** adds in the order the rows are read, row id order (section 12).
  An infinity and a NaN go through as in arithmetic. It never fails.
- **`avg`** is the sum divided by the number of values, as REALs. Of INTEGERs the sum
  is the exact one, made a REAL before the division, so `avg` never overflows.
- **`min` and `max`** compare by `Collations::compare`, the order of a sort key
  (`docs/sql-order-limit-plan.md`, section 4): a REAL by `total_cmp`, a NaN
  included; TEXT by the argument's collation as a sort key's is found
  (`Typed::key_collation`: written, else the column's, else `binary`). Of values that
  tie (`'a'` and `'A'` under `nocase`) the one read first is given.
- **A TEXT result has no collation** (assumption 13), as a scalar function's has
  none.
- **`DISTINCT` inside** (`count(DISTINCT x)`) is the aggregate over the values that
  differ in that same order: TEXT by the argument's collation, a REAL by its bits'
  order. It is allowed in all five, and changes nothing in `min` and `max`.
- **An aggregate is never folded**: `count(1)` is not a constant.
- **Each aggregate written is computed**, the same one written twice twice. An alias
  names one without writing it again (`count(*) AS n ... HAVING n > 10`).

**What a call of an aggregate is refused for, in this order**, where it may stand
(section 5):

| Refusal | Error | At |
| --- | --- | --- |
| `f(*)` for another than `count` | `Invalid`, `` `*` as the argument of a function that is not `count` `` (the text there today) | The call |
| The wrong number of arguments | `Invalid`: `` `count` takes one argument or `*` ``, `` `sum` takes one argument `` and the like | The call |
| An argument of a type it does not take | `Type`: `` `sum` takes a number ``, `` `avg` takes a number `` | The argument |
| A TEXT argument whose collation the handle lacks, where one is needed (`min`, `max`, a `DISTINCT`) | `Name`, `NoCollation` | The argument |

The number of arguments is checked before the argument is bound, as a scalar call's
is.

## 5. Where an aggregate may stand

| Place | An aggregate there |
| --- | --- |
| A select item of a query | Runs |
| A `HAVING` of an aggregate query | Runs |
| An `ORDER BY` item of an aggregate query | Runs |
| An `ORDER BY` item of a plain query | `Invalid`, `` an aggregate function in the `ORDER BY` of a query that groups nothing `` |
| A query's `WHERE` | `Invalid`, `` an aggregate function in `WHERE` `` |
| An aggregate's argument | `Invalid`, `an aggregate function inside an aggregate function` |
| A `GROUP BY` item; a `LIMIT` or an `OFFSET`; every expression of an `UPDATE` or a `DELETE`; a value of `VALUES` | `Invalid`, `` an aggregate function outside a select item, `HAVING` and `ORDER BY` `` |

- **Each at the aggregate's call**, the inner one for a nested pair.
- **A `HAVING` on a plain query** is `Invalid`, `` `HAVING` in a query with no
  `GROUP BY` and no aggregate in its select items ``, at its expression: by the
  same walk, in the `HAVING`'s place in the order written. So `SELECT a FROM t
  HAVING count(*) > 1` is that refusal, as in SQLite.
- **By the walk** (assumption 11), which reads nothing and runs before the table is
  looked for, as it refuses an aggregate today. So the order of refusals keeps its
  shape: the parts of a query, then the forms in the order written, a misplaced
  aggregate among `REGEXP` and the subqueries; then the names. `SELECT * FROM nope
  WHERE count(a) > 1` is still the aggregate's refusal, and `SELECT count(a) FROM
  nope` is now `NoTable`.
- **The walk goes into an aggregate's argument** as into a scalar call's, so a
  subquery or a `REGEXP` inside one is refused first, as inside any form.
- **The source query of an `INSERT`** is a query: its select items take aggregates,
  and its `HAVING` and `ORDER BY` do when it is an aggregate query.
- **The walk also says whether it met an aggregate in a select item**, which is how
  the planner knows an aggregate query before it binds anything.

## 6. `GROUP BY`

`GROUP BY expr, expr, ...`: each an expression over the table's columns.

- **Any expression, of any type**: a column, `lower(name)`, `a / 10`, `name COLLATE
  nocase`. Not an aggregate (section 5), and nothing else in the dialect is refused
  there.
- **A bare integer is refused** (assumption 3): `Unsupported`, `a column's position
  in GROUP BY`, at the literal, as in an `ORDER BY`. SQLite runs it.
- **A bare name finds a column of the table first, then a select item's alias**
  (assumption 3, as SQLite has it; the reverse of an `ORDER BY`, where the alias is
  first, in SQLite too). The alias is found by the rule of names (several that
  match are `Ambiguous`, where SQLite takes the first), anywhere in the item's
  expression, and stands for its select item's value: `SELECT a / 10 AS decade,
  count(*) FROM t GROUP BY decade` groups by `a / 10`, and `GROUP BY decade + 1` by
  `a / 10 + 1`. A qualified name is always a column. A name that finds neither is
  `NoColumn`.
- **An alias of an item that holds an aggregate** is `Invalid`, section 5's last
  text, at the name: found by the binder, since which of a column and an alias a
  name is needs the table.
- **Two rows are in one group when every key is equal**, by `Collations::compare`
  with the key's collation: the order an index keeps and a sort uses, so the layer
  still has one order (assumption 4).
  - NULL equals NULL here: the rows whose key is NULL are one group.
  - REALs by `total_cmp`: `-0.0` and `0.0` are two groups, and a NaN groups with a
    NaN of the same bits.
  - A key has one type, so an INTEGER against a REAL does not arise.
- **A TEXT key's collation** is a sort key's rule (assumption 5): a written
  `COLLATE`, else the column's own if the key is a column, else `binary`. A collation
  the handle lacks is `NoCollation`, at the key.
- **A key that is a constant** (`GROUP BY 'x'`, `GROUP BY ?`) is kept: every row has
  it, so it divides nothing, and the query still has a `GROUP BY`, so no rows give
  no groups.
- **A key written twice** is two keys, the second adding nothing.
- **The order of the groups** with no `ORDER BY` is not promised (assumption 6). In
  this build they come in the order of their keys, key by key, ascending, NULL
  first. A `LIMIT` with no `ORDER BY` takes the first groups of that order, by any
  access: the parallel of a plain query's row id order.

## 7. A column outside an aggregate

In a select item, a `HAVING` or a sort key of an aggregate query, a column of the
table, anywhere outside an aggregate, is **the value of that column in the group's
shown row** (assumption 1, as SQLite has it). Nothing is refused for not being
grouped, and no expression is compared with a key.

**The shown row** of a group (assumption 21):

- in a query with exactly one `min` or `max` among its aggregates, the row that
  holds that least or greatest value: the first read of rows that tie, and the
  group's first row if every value is NULL;
- in any other query, the group's first row: the row of lowest id the `WHERE` keeps.

On `users (id, name, city, joined)` with the rows `(1, Ann, Leeds, 300)`, `(2, Bob,
Leeds, 100)`, `(3, Cy, York, 200)`, `(4, Dee, Leeds, 400)`:

| Query | Result | The row shown |
| --- | --- | --- |
| `SELECT city, count(*) FROM users GROUP BY city` | `(Leeds, 3)`, `(York, 1)` | The first |
| `SELECT name, count(*) FROM users GROUP BY city` | `(Ann, 3)`, `(Cy, 1)` | The first |
| `SELECT name, max(joined) FROM users GROUP BY city` | `(Dee, 400)`, `(Cy, 200)` | The `max`'s |
| `SELECT name, min(joined), max(joined) FROM users GROUP BY city` | `(Ann, 100, 400)`, `(Cy, 200, 200)` | The first: two of them |
| `SELECT *, count(*) FROM users` | `(1, Ann, Leeds, 300, 4)` | The first |
| `SELECT name, count(*) FROM users WHERE joined > 999` | `(NULL, 0)` | None |

- **The row is the same by a scan and through any index** (section 12). SQLite gives
  no such rule for the first row: run here, the second query gave `Bob` through an
  index and `Ann` without one.
- **"Exactly one" counts the aggregates written** in the select items, the `HAVING`
  and the `ORDER BY`. The same `max` written twice is two, and the first row is then
  shown: write it once and name it by its alias (`max(joined) AS m ... HAVING m >
  100`). `count`, `sum` and `avg` do not count, so `SELECT name, count(*),
  max(joined)` shows the `max`'s row. A `DISTINCT` inside the `min` or `max` changes
  nothing.
- **With several `min` and `max`** SQLite showed the row of the last one written, in
  six runs here. The plan shows the first row (section 20).
- **A key shown is the shown row's too**: `SELECT city` above is the column of that
  row, which every row of the group equals in the key's collation. It matters only
  where equal values differ: under `nocase`, or a collation an application added.
- **An expression of columns is computed from the shown row**: `SELECT upper(name),
  a + b`. One that fails there fails the statement, if the group is in the window
  (section 10).
- **`*` and `t.*`** are their columns (assumption 16), each the shown row's.
- **The one group of no rows shows no row**: every column is NULL, whatever its type
  and a `NOT NULL` on it, and an expression of them is evaluated on those NULLs.
  SQLite gives the same.

## 8. Binding

Every expression is bound once, in the order written, by the binder a plain query
uses, against the table's columns. Two things are added for an aggregate query:

- **An aggregate**, where one may stand, is bound to a position after the table's
  columns: the first written to position `n`, of a table of `n` columns, the next to
  `n + 1`. Its argument is bound against the table's columns alone. So a bound
  expression of a select item, a `HAVING` or a sort key reads a group row, and one
  with no aggregate in it reads a source row just as well: a column keeps its
  position in both.
- **A select item's alias**, for a bare name that is no column, in a `GROUP BY`, a
  `HAVING` and a sort key: the name stands for the item's bound value, which is
  copied in, not bound again. So a parameter in the item is used once, and a bare
  `?` in it takes one number.
- **An alias is found inside an aggregate's argument too**, in a `HAVING` and a sort
  key (`SELECT a AS x ... HAVING sum(x) > 40`), as SQLite finds it. There, and in a
  `GROUP BY`, the item may hold no aggregate, so that its value reads a source row:
  one that does is `Invalid`, at the name, with section 5's text for the place (`an
  aggregate function inside an aggregate function`, or the last). The binder finds
  it, since the walk reads no alias.

The order of a query's refusals, after the walk and the table: the select items;
the `WHERE`; the keys, left to right; the `HAVING`; the sort keys; the `LIMIT` and
the `OFFSET`; a value no parameter used.

## 9. `HAVING`

- **A BOOLEAN over the group row**, or an untyped NULL, else `Type`, `` `HAVING`
  takes a BOOLEAN ``, at the expression.
- **A group is kept when it is TRUE**, as a `WHERE` keeps a row: FALSE and NULL drop
  it.
- **Only on an aggregate query** (assumption 12, as SQLite has it). With no `GROUP
  BY` that is a query with an aggregate in its select items, whose rows are one
  group: `SELECT count(*) FROM t HAVING count(*) > 5` gives one row or none. On a
  plain query it is `Invalid` (section 5): `SELECT a FROM t HAVING TRUE`, and `SELECT
  a FROM t HAVING count(*) > 1` too.
- **An aggregate can stand in the `HAVING` alone**: `SELECT city FROM t GROUP BY city
  HAVING max(joined) > 100` computes `max(joined)` and shows only `city`.
- **A column there is the shown row's**, as in a select item: `HAVING name > 'B'`
  tests the group's shown row.
- **A bare name finds a column of the table first, then a select item's alias**
  (assumption 20, as SQLite has it), anywhere in the expression, an aggregate's
  argument included: `HAVING n > 10` for `count(*) AS n`. A `WHERE` still finds no
  alias.
- **It is not moved into the `WHERE`**: `HAVING city = 'Leeds'` filters groups, and
  reads no index (section 20).

## 10. The tail of an aggregate query

- **A sort key that is a bare name alone** is found as now
  (`docs/sql-order-limit-plan.md`, section 3): first among the select items'
  aliases, and that item's expression, type and collation are the key's. Anything
  else is bound against the group row: `ORDER BY count(*) DESC`, `ORDER BY city`,
  `ORDER BY max(a) - min(a)`, and `ORDER BY name`, the shown row's.
- **Inside a sort key's expression a bare name finds a column first, then a select
  item's alias** (assumption 22, as SQLite has it): `ORDER BY n + 1` and `ORDER BY
  -n` for `count(*) AS n`. That plan found an alias only as the whole key, so this
  is new, and for a plain query too: `SELECT a + b AS s FROM t ORDER BY s * 2`. An
  `UPDATE` and a `DELETE` have no alias to find.
- **An aggregate in a sort key alone** joins the group row, as one in the `HAVING`
  does.
- **A position is refused**, and a constant key dropped, as now.
- **The order** is section 4 of that plan, unchanged: `Collations::compare`, NULL
  first ascending, `DESC` the exact reverse.
- **Ties** come in the order the groups had before the sort, their keys' order: the
  sort is stable. So every tie is settled, though not as a promise.
- **`LIMIT` and `OFFSET`** are settled when the plan is made, as now, and cut the
  group rows. `LIMIT 0` reads nothing, an aggregate query with no `GROUP BY`
  included: it gives no row.
- **The outputs are made for the window's groups alone** (assumption 19), as a plain
  query's are for the window's rows. The `HAVING` and the sort keys are evaluated for
  every group.
- **Nothing of the tail reaches the read.** An aggregate query reads every row its
  `WHERE` keeps, whatever its tail, and no index is picked for an order (section
  13).

## 11. `SELECT DISTINCT`

`SELECT DISTINCT items ...`: the result rows that differ, each once.

- **Two result rows are equal when every column is**, by `Collations::compare`, as
  two rows of a group are equal in their keys: NULL equals NULL, `-0.0` is not
  `0.0`.
- **A TEXT column's collation** is its select item's as a sort key's would be: a
  written `COLLATE`, else the column's own for an item that is a column, else
  `binary`. So `SELECT DISTINCT name` on a `nocase` column gives `Ann` and `ANN`
  once, in the spelling of the row of lowest id. A collation the handle lacks is
  `NoCollation`, at the item.
- **On a plain query and on an aggregate query alike**: on the second it compares
  the outputs of the groups the `HAVING` keeps.
- **The outputs are made for every row** (or every group) the query keeps, before
  the sort and the window. An output that fails on any of them ends the statement.
- **A sort key is any expression a query's may be** (assumption 14, as SQLite has
  it), bound as without the `DISTINCT`: against the source row, or the group row of
  an aggregate query, an alias first. It is evaluated for **the row kept**: of
  equal result rows, the first read, which is the row of lowest id, or for an
  aggregate query the first group in its keys' order. So `SELECT DISTINCT a FROM t
  ORDER BY b` places each `a` by the `b` of its row of lowest id. Section 12's read
  order is what makes that one answer by any access.
- **The order with no `ORDER BY`** is not promised; in this build, the order of the
  result's columns, left to right, ascending. A `LIMIT` alone takes the first rows
  of it.
- **`SELECT ALL`** is the default written out, and changes nothing.
- **`DISTINCT` on a query whose rows cannot be equal** (it selects a unique column
  that is not NULL) still compares them: nothing is proved away (section 20).

## 12. How it runs

**An aggregate query**:

1. The rows are read by the access, in row id order, and each goes to the `WHERE`.
2. For a row it keeps: each key is evaluated, left to right, then each aggregate's
   argument, in the order the aggregates were written. The row's group is found by
   its keys; if there is none, one is made, and it keeps this row whole as its
   shown row. Each aggregate's state takes its argument; in a query with one `min`
   or `max`, a row whose argument becomes the group's least or greatest takes the
   shown row's place.
3. When the read ends, each group gives its group row: its shown row's values, and
   each aggregate's result. An INTEGER `sum` outside `i64` fails here.
4. The group rows, in the order of their keys, go to the `HAVING`.
5. Those it keeps are sorted by the sort keys if there are any, by the stable sort
   and the heap a plain query uses, and cut to the window.
6. The outputs of each group row of the window are the result.

**`SELECT DISTINCT`** puts a stage after the `WHERE` of a plain query, or after step
4: the outputs of each row; a result row equal to one already held is dropped, and
for one that is new the sort keys are evaluated, from the same source or group row.
Then the rows held, in the order of their columns, are sorted by those keys and cut
to the window.

**What is evaluated, and for which rows:**

| | The `WHERE` | Keys and arguments | The `HAVING` and sort keys | The outputs |
| --- | --- | --- | --- | --- |
| An aggregate query | Every row read | Every row kept | Every group | The window's groups |
| `SELECT DISTINCT`, plain | Every row read | | The sort keys: the row kept of each result row | Every row kept |
| `SELECT DISTINCT`, aggregate | Every row read | Every row kept | The `HAVING`: every group; the sort keys: the group kept of each result row | Every group kept |

- **The read is in row id order** (assumption 7): a scan is; through an index the
  plan asks for `Ids::Sorted`. What depends on the order rows arrive in is so the
  same by any access: a group's shown row, and every column taken from it; a REAL
  `sum` and `avg`, since adding REALs in another order can give other bits; the one
  `min` and `max` give among ties; and which of two equal result rows a `DISTINCT`
  keeps. It costs a sort of the ids an index gives, as a sort's read does.
- **An error ends the statement with nothing**, as now. Which error a statement
  raises when two rows would fail is that of the first row read, and in a row the
  first expression in the order above.
- **Groups are found by comparison**: an ordered map from a group's keys to its
  state, ordered by `Collations::compare` in each key's collation. That is why the
  groups come out in the order of their keys.
- **Memory**: for each group, until the read ends, its keys, its shown row whole,
  with each large value read, and its states: one value for a `min` or a `max`, and
  for a `DISTINCT` inside an aggregate every value of the group that differs.
  `SELECT DISTINCT` holds every result row that differs. No other row is held.
- **The shown row is held though no column is asked for** in this build: `SELECT
  count(*) FROM t GROUP BY city` keeps a row a city. Leaving it out is a later
  saving (section 20).

## 13. Reading

- **The `WHERE` picks an index as now**, by `index::pick`, with the rule unchanged.
  What is left is the filter.
- **The ids are `Ids::Sorted`** for an aggregate query and for `SELECT DISTINCT`,
  never `Any`, `InIndexOrder` or `InReverseOrder`.
- **`order::access` is not called for them**, for two reasons. An aggregate query's
  sort keys order groups: `ORDER BY name` there is the shown row's `name`, and
  `held` would read it as the table's rows' order, which an index on `name` holds.
  And a plain `SELECT DISTINCT`'s keys do order rows, but its read must be in row id
  order, so that the row kept is the same by any access, and its window counts rows
  that differ, not rows read: an index read in the keys' order that stops at the
  window would be wrong on both counts. Nor is an index picked for the order alone
  (`for_the_order`).
- **A system table** is scanned, as now: `SELECT count(*) FROM system.tables` runs.
  Its first row is the first in its module's order.
- **No aggregate reads an index in place of the rows** (assumption 15): not
  `count(*)` from `Tx::index_len`, not `min` and `max` from an index's ends. Section
  20, and `docs/remaining_work.md`, section 5.

**The oracle, restated.** The index-picking plan's section 9: where the scan runs
without an error, the index plan gives the same rows. For an aggregate query and for
`SELECT DISTINCT` it holds with nothing taken away: **the same rows in the same
order**, ties at a `LIMIT`'s edge included, since both plans give the groups the
same rows in the same order and everything after is one code path. An index plan
evaluates the `WHERE` for a subset of the rows the scan does, and everything else
for the same rows, so it never fails where the scan runs.

The guide's promise ("the same rows as a scan ... but which of the rows that tie at
a `LIMIT`'s edge") keeps its exception for a plain query alone.

## 14. Writes

- **`INSERT INTO t SELECT city, count(*) FROM u GROUP BY city`** runs: the source is
  a query, planned and run as one. Its result columns are checked against the
  target's as now, each at its select item, and its rows are inserted in the order
  it gives them.
- **`INSERT INTO t SELECT DISTINCT ...`** runs too.
- **`UPDATE` and `DELETE` do not change**, but in the error of an aggregate in one
  (section 5).
- **`INSERT INTO t SELECT max(id) + 1, ... FROM t`** now runs, and is not a safe way
  to make a key: two transactions from one head read the same `max`, and the read is
  not guarded. A unique key refuses the second commit; with none, both go in. The
  guide's "Making keys" says so.

## 15. The plan and the executor

**`plan.rs`**: `Node::Query` gains two fields, after the ones there, so that the
tests' cuts of the `Debug` form stand:

```rust
/// The grouping of an aggregate query: `output`, `order` and its own `having` are
/// then bound against the group row, the source's columns and then the aggregates.
group: Option<Group>,
/// `SELECT DISTINCT`: the collation each result column is compared by. `order` is
/// bound as without it, and evaluated for the row kept.
distinct: Option<Vec<Option<String>>>,
```

```rust
struct Group {
    /// Each key's value for a source row, and a TEXT key's collation.
    keys: Vec<GroupKey>,
    /// In the order written: the group row is the shown row, then these.
    aggregates: Vec<Aggregate>,
    /// The one `min` or `max` among them whose row is shown, if there is exactly one.
    shown: Option<usize>,
    /// BOOLEAN or an untyped NULL, over the group row.
    having: Option<Bound>,
}

struct Aggregate {
    function: AggregateFn,      // Count, Sum, Avg, Min, Max
    arg: Option<Bound>,         // over the source row; None for count(*)
    distinct: bool,
    collation: Option<String>,  // min, max and DISTINCT of TEXT
    span: Span,                 // sum can fail
}
```

The exact shapes are the build's. What is fixed: a plain query's node is as today
(`group` and `distinct` both `None`), an `INSERT`'s source is still a `Node::Query`
with its `output`, and no `Bound` variant is added.

**`plan/group.rs`**, new: an aggregate or a `DISTINCT` query planned: the items,
the `WHERE` through `query::selection_of`, the keys, the `HAVING`, the sort keys
through `order::keys`, the window through `order::window`; `index::pick` for the
`WHERE`, and the access made `Ids::Sorted`. `query::checked` calls it for an
aggregate or a `DISTINCT` query and keeps its own path for a plain one.

**`plan/query.rs`**: `check_parts` without the three refusals; `check_forms` over
the `GROUP BY` and the `HAVING` too, in the order written, each expression with the
place it stands in; the aliased items kept whenever a `GROUP BY`, a `HAVING` or an
`ORDER BY` could name one, where today they are kept for an `ORDER BY` alone.

**`plan/order.rs`**: `check_forms` says which place a key stands in (an aggregate
query's `ORDER BY` takes an aggregate; a plain query's and a write's do not). `keys`
finds a whole-key alias first, as now, and binds the rest with a binder that has
been given the aliases, so that a name inside a key finds a column and then an
alias; a write gives it none. `access`, `held` and `for_the_order` are not touched:
an alias copied into a plain query's key leaves no bare column, so `held` reads it
as any expression.

**`expr/bind.rs`**:

- `check_supported` takes the place it is called for, and gives back whether it met
  an aggregate there. Each entry of its list carries its place, so that an
  aggregate's argument is walked as "inside an aggregate". It still does not recurse.
- `Binder` gains two things a caller may give it: a list to put aggregates in, with
  the number of the table's columns before them; and the aliased items, for a bare
  name that is no column. `bind` itself is not touched.
- `call` binds an aggregate where the list is given: `*`, the count, the argument
  (bound with the list put aside), its type, its collation; it pushes the aggregate
  and gives its position, with the aggregate's type and no collation. With no list
  an aggregate is refused, as today.
- `column`, where it finds no column for an unqualified name and aliases are given,
  finds the alias by the rule of names and gives a copy of its item's bound value,
  with the item's type and collation. `Typed` gains what that copy needs. Where no
  aggregate may stand (a key, an aggregate's argument), an alias of an item that
  holds one is refused there.

**`expr/func.rs`**: `Named::Aggregate(AggregateFn)`; each aggregate's count of
arguments, the texts of its refusals, what it takes and gives.

**`expr/aggregate.rs`**, new: an aggregate's state as plain code over values: begin,
take a value, end; the set of values a `DISTINCT` keeps.

**`exec/group.rs`**, new: section 12's steps 1 to 4 and the `DISTINCT` stage.
**`exec/order.rs`**: `sorted` split in two, the read with its filter, and the sort
of rows already made (`Order`, `Entry` and `Held` as they are), which `exec/group.rs`
calls. **`exec.rs`**: `query` takes the new fields and goes to `exec/group.rs` when
either is set.

**Errors.** No new variant:

| Error | From |
| --- | --- |
| `Unsupported` | `a column's position in GROUP BY` |
| `Invalid` | An aggregate where none may stand (four texts), an alias of one among them; a `HAVING` on a plain query; `*` in an aggregate that is not `count`; the number of arguments |
| `Type` | An aggregate's argument; `` `HAVING` takes a BOOLEAN `` |
| `Name` | `NoCollation` for a key, a `DISTINCT` column, or an aggregate's argument; `Ambiguous` for a name of a `GROUP BY`, a `HAVING` or a sort key that matches several aliases |
| `Evaluation` | `integer overflow`, of a `sum`, at the call |

## 16. The source

| File | Change |
| --- | --- |
| `src/sql/plan.rs` | `Node::Query`'s two fields; `Group`, `GroupKey`, `Aggregate` |
| `src/sql/plan/group.rs` | New: an aggregate or a `DISTINCT` query planned |
| `src/sql/plan/query.rs` | `check_parts`, `check_forms`; the aliases kept; the call into `group.rs` |
| `src/sql/plan/order.rs` | `check_forms`' place; `keys` given the aliases |
| `src/sql/plan/write.rs` | The place given to each `check_supported` |
| `src/sql/expr/bind.rs` | The walk's places; an aggregate bound; an alias found |
| `src/sql/expr/func.rs` | The aggregates' rows of the table |
| `src/sql/expr/aggregate.rs` | New: the states |
| `src/sql/exec.rs`, `exec/order.rs` | The new fields; the sort split from the read |
| `src/sql/exec/group.rs` | New: grouping, `HAVING`, `DISTINCT` |
| `src/sql.rs`, `src/sql/expr.rs` | The modules' documentation |

Nothing in `sqlparse`, `tables`, `collections`, `magoi`, `src/sql/params.rs`,
`src/sqltest/`, the merge or the stored formats.

## 17. Tests

**The layer** (`src/sql/tests/`), new topics:

- **`aggregates`**: each aggregate over no rows, one row, NULLs alone and NULLs
  among values; each type of argument; `sum` at `i64`'s two edges, a running sum
  that passes them and comes back, and one that ends outside; a REAL `sum` with an
  infinity and a NaN; `avg` of INTEGERs whose sum is outside `i64`; `min` and `max`
  of each type against `reference_cmp`, of TEXT under each collation and a written
  `COLLATE`, of ties; `DISTINCT` inside each; the refusals of section 4 with their
  spans and their order; the name by the rule (`COUNT`, `"count"`, `"COUNT"`); a
  result column's name and type; a column beside an aggregate with no `GROUP BY`,
  the shown row's, and NULL over no rows for a `NOT NULL` column.
- **`group`**: one key and several; a key of each type; the NULL group; `-0.0` and
  `0.0`; a key under `nocase` and the spelling shown; an expression as a key; a
  `GROUP BY` with no aggregate; section 7's table row by row; the first row the row
  of lowest id whatever order the rows were inserted in, by a scan and through an
  index at both factors; the row of one `min` and of one `max`, of ties the first
  read, of NULLs alone the first row, with `count` beside it, with a second `min` or
  `max` in the select list, in a `HAVING` and in a sort key, and the same one written
  twice; `*` and `t.*`; a constant key over no rows; a key named by
  an alias, alone and inside a larger key, a column before an alias of its name, an
  alias of an aggregate refused, a bare `?` in an aliased item numbered once; an
  alias inside an aggregate's argument, and one of an aggregate refused there; the
  order of the groups; the tail (a sort key that is a key, an aggregate, an alias, a
  column of the shown row; ties; the window); `HAVING` in each form of section 9, an
  alias in it and a column before the alias; a `HAVING` and an `ORDER BY` aggregate
  refused on a plain query; section 5's table with spans; `create_plan` reading no
  row and `LIMIT 0` reading none (`exec::note`).
- **`distinct`**: rows equal and not, by each type and each collation; NULLs; the
  row kept; with a `GROUP BY`; a sort key outside the select list, taken from the
  row kept (the lowest id; for an aggregate query the first group); an alias as a
  sort key (`SELECT DISTINCT a + 1 AS x ... ORDER BY x DESC`); the window; an output
  that fails on a row outside the window raised.
- **`group_oracle`**: on `oracle`'s twins, random aggregate queries: a random
  `WHERE` of usable conjuncts and `model`'s random BOOLEANs, none to two keys
  (columns and `model`'s typed expressions), select items of aggregates over typed
  expressions and of columns outside them, half with a `HAVING` that compares an
  aggregate or a column with a constant, some `DISTINCT`, a random `ORDER BY`, a
  window. Against a reference written apart: `model`'s evaluator, groups found by
  comparing every row with every group's first by `reference_cmp`, each group's
  first row its row of lowest id, its shown row by section 7's rule, aggregates in
  plain Rust, a stable sort; for a
  `DISTINCT`, the first of equal result rows in the order read kept, with its own
  sort keys. The scan against the reference: the same rows in the same order, or the
  same error at the same span. The index plan at three factors against the scan:
  the same rows in the same order (section 13).

**The layer, extended:**

- **`types`**: a row for each aggregate, for every type of its argument, against a
  rule the test writes; `HAVING` for every type.
- **`picking`**: an aggregate query's access from the plan's `Debug` form: the
  `WHERE`'s index with `ids: Sorted`; a scan with keys and a `LIMIT` that an index
  holds the order of, still a scan, for an aggregate query and for a `DISTINCT`.
- **`reads`**: by id and by a walk give an aggregate query the same result.
- **`insert`**: a source query with a `GROUP BY`, and one with `DISTINCT`; the type
  of a result column refused at its select item.
- **`order`**: an alias inside a sort key's expression, in a plain query and in an
  aggregate query; a column before an alias of its name there, and the alias before
  the column as the whole key; several aliases that match; the plan's `Debug` form of
  a key made from an alias; `held` not taking such a key for a column.
- **`params`**: one `Prepared` aggregate query with two sets of values.
- **`system`**: its three rows that pin `DISTINCT`, `GROUP BY` and `HAVING` refused
  on a system table, rewritten: `SELECT DISTINCT *` and `SELECT * ... GROUP BY
  name` now run; `SELECT * ... HAVING 1 = 1` is the `HAVING`'s refusal on a plain
  query. And `count(*)` over each system table.
- **`depth`**: an aggregate whose argument is the tallest expression the types
  pass; 127 `+` of `count(*)`; the tallest expression as a key and as a `HAVING`; an
  alias of the tallest item named in a key and in a `HAVING`; each with `DISTINCT`.
  On 448 and 384 KiB, 10 runs of 10.

**Tests that pin the refusal today, rewritten.** By a search for `aggregate`,
`DISTINCT`, `GROUP BY` and `HAVING`:

| File | Expectations |
| --- | --- |
| `sqltests/refused/query.sqltest` | 19: `DISTINCT` 2, `GROUP BY` 3, `HAVING` 1, an aggregate 13 |
| `sqltests/refused/writes.sqltest` | 9: an aggregate 8, `DISTINCT` 1 |
| `sqltests/params/params.sqltest` | 1 |
| `sqltests/writes/insert.sqltest` | 1 |
| `src/sql/tests/system.rs` | 3 |
| `src/sql/tests/functions.rs` | 2: an aggregate refused before the table |

Where a case used an aggregate only as "a form the layer refuses", it takes
`REGEXP` or a subquery in its place. Where it pinned the order of refusals, it is
written again for section 5: a misplaced aggregate before the table, a placed one
after it.

**The script files.** No new folder (assumption 17), as you decided for the last two
plans: new files in the folders that are there.

| File | New | What goes in it |
| --- | --- | --- |
| `select/aggregates.sqltest` | Yes | Each aggregate, over no rows and some; `DISTINCT` inside; one group; a column beside an aggregate; names and types of the columns |
| `select/group-by.sqltest` | Yes | Keys, an alias as a key, a column of the shown row, the row of one `min` or `max`, `HAVING` and an alias in it, the tail over groups |
| `select/distinct.sqltest` | Yes | `SELECT DISTINCT`, its sort keys, with a `GROUP BY` |
| `select/system.sqltest` | No | `count(*)` and a `GROUP BY` over a system table |
| `select/order-by.sqltest` | No | An alias inside a sort key's expression, a column before it |
| `logic/null.sqltest` | No | NULL through each aggregate; the NULL group; a `HAVING` that is NULL; the columns of the one group of no rows |
| `arithmetic/functions.sqltest` | No | `sum` at its edges and its overflow; `avg` |
| `compare/collations.sqltest`, `numbers.sqltest` | No | A group, a `DISTINCT`, `min` and `max` by a collation; the zeros and NaNs as groups |
| `index/keys.sqltest` | No | An aggregate query through an index, giving the scan's rows in the scan's order, a column of the shown row among them |
| `params/params.sqltest` | No | A parameter in a key, an aggregate's argument and a `HAVING`, in the order written |
| `writes/insert.sqltest` | No | A grouped source query, and a `DISTINCT` one |
| `refused/query.sqltest`, `refused/writes.sqltest` | No | Section 5's refusals and their place in the order |
| `grammar/` | No | Nothing: all of it parses there already |

A test pins the order of groups only where an `ORDER BY` gives it (`@rows
ordered`), since no order is promised without one.

**Deliberate breaks**, each made, seen to fail a named test, and put back (the file
touched after):

- `count(x)` counting NULLs; `sum` over no rows giving 0; `avg` dividing by the rows
  and not the values; an INTEGER `sum` checked at each addition; `min` keeping the
  last of ties; `DISTINCT` inside compared by `binary` on a `nocase` column.
- NULL keys made a group each; a key compared by `binary` under `nocase`.
- A group's last row kept as its first; the first row taken before the `WHERE`; the
  columns of the one group of no rows not NULL.
- The row of one `min` or `max` not shown; the last of ties shown; the `min`'s row
  shown beside a second `max`; `count` counted among the `min` and `max`.
- An alias found before a column inside a sort key's expression; an alias of an
  aggregate let through inside an aggregate's argument.
- No row for one group over no rows; a row for a `GROUP BY` over no rows.
- An aggregate bound to a position among the table's columns; an aggregate's
  argument reading the group row.
- An alias found before a column in a `GROUP BY` or a `HAVING`; an aliased item
  bound again where its alias is named (a bare `?` then takes a second number); a
  `HAVING` let through on a plain query; an aggregate in a plain query's `ORDER BY`
  making it an aggregate query.
- The `HAVING` keeping a NULL; the `HAVING` run before the groups end.
- The read left `Ids::Any` (the first row, and a REAL `sum`, through an index then
  differ from the scan's on rows made for it).
- An aggregate query's tail sent through `order::access`; a plain `SELECT
  DISTINCT ... ORDER BY k LIMIT n` sent through it, on an index that holds `k`.
- `DISTINCT` after the window; a `DISTINCT`'s sort key taken from the last of equal
  rows, not the first.
- The walk letting an aggregate through in a `WHERE`, in an aggregate, in a write.
- `LIMIT 0` reading the table.

## 18. Documentation

- **`docs/client/sql.md`**:
  - The opening and section 4: aggregate queries (what makes one, the group row,
    one group over no rows), `GROUP BY` and its aliases, a column outside an
    aggregate and the row a group shows, by section 7's rule, `HAVING`, `SELECT DISTINCT`,
    the order of groups, what is read; the list of what is refused; the order of
    refusals; where an alias is found, and by which rule; "Making keys" on `max(id)
    + 1`.
  - A new section 5.10, Aggregates, after 5.9, so that no section referred to
    elsewhere changes its number: this plan's sections 4 and 5. Section 5.9's line
    that the five names are refused.
  - Section 5.3: a group, a `DISTINCT` and `min` and `max` among what a collation
    changes; an aggregate's result has none. Section 5.6: what is evaluated for
    which rows (section 12's table).
  - "Reading through an index": the row id order under a grouping, and the promise
    of section 13.
  - Section 9: what is still not done (section 20's first lines). Section 10: rules
    on a column beside an aggregate, on `sum` over no rows, on `nocase` groups, and
    on `max(id) + 1`.
  - Every snippet run, as `.claude/rules/client-guide.md` says.
- **`docs/client/introduction.md`**, section 4: its lines on `db::sql`, if they list
  what is refused.
- **`docs/sqltest.md`**, section 10: what `select/`, `logic/`, `arithmetic/`,
  `compare/`, `index/`, `params/`, `writes/` and `refused/` hold.
- **`.claude/rules/sql.md`**: this plan among its paths and its plans; aggregate
  queries among what the layer runs; `plan/group.rs`, `expr/aggregate.rs` and
  `exec/group.rs`; the walk's places; the binder's aggregates and aliases; the new
  tests; "Adding a statement" and "Adding a form of expression" where they name the
  walk; a new "Adding an aggregate".
- **`.claude/rules/sqlparse.md`** and **`sqltest.md`**: their lines on what `db::sql`
  refuses and on the folders. **`.claude/rules/client-guide.md`**: aggregates and
  grouping among what updates `sql.md`.
- **`CLAUDE.md`**: the `sql.md` line of "Three kinds of work", the lines on
  `.claude/rules/sql.md` and `sqlparse.md` under "Architecture", and "Plans not
  built yet".
- **`docs/remaining_work.md`**: sections 1, 3 and 5, and section 7's step 4.

## 19. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo
fmt`. No step makes a commit.

1. **One group.** The aggregates' rows of the table; the walk's places and section
   5's refusals; an aggregate bound to its position; `Node::Query`'s `group`;
   `exec/group.rs` for one group, with its shown row (the first, at this step) and
   the NULLs of no rows; the `WHERE`'s index read as `Ids::Sorted`, which the first
   row and a REAL `sum` need from the start; `count(*)`, `count(x)` and `sum`.
   `GROUP BY`, `HAVING` and
   `DISTINCT` are still refused, and so is an aggregate in an `ORDER BY`. A tail
   runs over the one group row.
   - Tests: `aggregates` for the three; `types`; the refusals of `an aggregate
     function` rewritten; `select/aggregates.sqltest`.
   - Done when: the checks pass, and `SELECT name, count(*), sum(length(name)) FROM
     system.tables` runs in a script file.
2. **The other aggregates.** `avg`, `min`, `max`, and `DISTINCT` inside each of the
   five; the row one `min` or `max` shows.
   - Tests: the rest of `aggregates`; `logic/null`, `arithmetic/functions` and
     `compare/` cases.
3. **`GROUP BY`, with the tail.** The keys, a select item's alias among them; the
   ordered map; the sort split from its read; sort keys and the window over group
   rows; an aggregate in an `ORDER BY`; an alias inside a sort key's expression, in a
   plain query too.
   - Tests: `group` but its `HAVING`; `order`; `picking` and `reads`;
     `select/group-by.sqltest`, `index/keys.sqltest`, `params/params.sqltest`; the
     refusals of `GROUP BY` rewritten.
   - Done when: the checks pass, and `SELECT city, name, count(*) FROM t WHERE a > 0
     GROUP BY city ORDER BY count(*) DESC, city LIMIT 3` gives the same three rows in
     the same order by a scan and through an index on `a`.
4. **`HAVING`.** On an aggregate query, an alias found after a column; refused on a
   plain query.
   - Tests: its part of `group`; `types`; its cases in `select/group-by.sqltest`
     and `logic/null.sqltest`; the refusals of `HAVING` rewritten.
5. **`SELECT DISTINCT`.** The stage, the columns' collations, the sort keys of the
   row kept; `Node::Query`'s `distinct`.
   - Tests: `distinct`; `select/distinct.sqltest`; `insert` and
     `writes/insert.sqltest`; the refusals of `DISTINCT` rewritten.
6. **The random tests and the stack.** `group_oracle`; `depth`.
   - Done when: the checks pass, `depth` passes on 448 and 384 KiB, and every
     deliberate break has been made and put back. If `depth` fails on 448 KiB, the
     step stops and reports what overflows before anything is changed to fit.
7. **The guide and the tidy-up.** Section 18, the guide's snippets run,
   `docs/remaining_work.md`.

**No step has a gate for you**: nothing here is decided by a measurement. Step 6's
gate is a test.

## 20. Later, and not part of this plan

- **Joins** (step 5 of the order). A grouped query over several tables binds its
  keys and arguments against step 5's list of sources; the group row is then the
  joined row and the aggregates.
- **`count(*)` with no `WHERE` from `Tx::index_len`**, for a table that has an index;
  **`min` and `max` from an index's ends**, which the backward read of the
  order-and-limit plan makes one row each. Each is a rule of its own in the planner
  (assumption 15; `docs/remaining_work.md`, section 5).
- **A `GROUP BY` an index holds the order of**: the groups come one after another,
  so no map is held and a `LIMIT` can stop the read. It needs the weighing of the
  index path, and a count of a range.
- **A shown row not held** where no column of it is asked for, and held as the
  columns asked for alone where some are; with **a read of chosen columns** (the
  expressions plan, section 18), so that `count(*)` does not read each row's large
  values.
- **The row shown with several `min` and `max`**: SQLite's was that of the last one
  written, in the runs here (section 21); and an aggregate written twice counted
  once, which needs the test below.
- **A refusal, or a warning, for a column that is not grouped**, as this plan first
  had it, which needs a test for two expressions being the same.
- **An aggregate written twice computed once.**
- **A `HAVING` on keys alone moved into the `WHERE`**, where an index can answer it.
- **A `DISTINCT` proved away**, where a unique column that is not NULL is among the
  items.
- **A position in `GROUP BY`**, with one in `ORDER BY`.
- **More aggregates**: `total`, `group_concat` or `string_agg`, `bool_and` and
  `bool_or`, a variance; `count(DISTINCT a, b)`; `FILTER (WHERE ...)`, which the
  grammar lacks.
- **Aggregates an application adds**, with functions it adds (the functions plan,
  section 16).
- **A grouping larger than memory.**
- **A hash of a key**, which a collation would have to give: a function beside its
  comparison, as the prefix and the end functions are.
- **Window functions** (`OVER`), `ROLLUP`, `CUBE` and `GROUPING SETS`: the grammar's
  first.
- **`UNION`** (step 7), whose plain form compares result rows as `DISTINCT` does.
- **`@plan` in the script files**, and **a scenario in the load tool**.

## 21. What I checked

**Read:** `CLAUDE.md`; `docs/remaining_work.md`, whole; `.claude/rules/sql.md`,
`sqlparse.md`, `sqltest.md` and `client-guide.md`; `docs/sql-functions-plan.md`, its
opening, sections 1 to 17 and its assumptions; `docs/sql-order-limit-plan.md`, its
opening, sections 1 to 7, 12, 13 and 18 to 20 and its assumptions;
`src/sql/plan.rs`, `plan/query.rs`, `plan/order.rs`, `plan/write.rs`, `exec.rs`,
`exec/order.rs`, `expr.rs`, `expr/bind.rs`, `expr/func.rs`, `names.rs`, whole; in
`params.rs`, `value`, `check_used` and `Uses`; in `error.rs`, `Error` and
`NameError`; the head of `expr/eval.rs` and `eval`; in `sqlparse/src/ast.rs`,
`Query`, `Select`, `SelectItem`, `OrderByItem`, `Limit`, `ExprKind::Function` and
`FunctionArgs`; `docs/sqlparse.md`'s grammar and the paragraph under it;
`Collations::compare`, `compare_text` and `stem_end` in
`src/model/tables/schema.rs`; the public calls of `tables::Tx` by name;
`sqltests/refused/query.sqltest` and `refused/writes.sqltest`, whole; the outline
of `src/sql/tests/model.rs`; the headings of `docs/client/sql.md`.

**Run:** searches. `aggregate`, `DISTINCT`, `GROUP BY`, `HAVING` and the five
names with `(` in `sqltests/`, `src/sql/` and `src/sqltest/` (section 17's table,
each file's expectations counted by hand); the same words in `docs/client/sql.md`
(lines 189 to 207, 534, 885, 911 and 1095 are the ones to rewrite); the tables of
`docs/sqltest.md`'s sections 4, 6 and 10, by a search that cut its long lines, the
rows of `select/` and `index/` among them. `git log -1 --format=%h` gave `5b3436a`.
Nothing was compiled.

**Run against SQLite** (3.50.4, through Python's `sqlite3`, 25 November 2026, for
the assumptions you answered "as SQLite has it"; the scripts are not in the
repository):

- **A column outside an aggregate**: never refused, taken from a row of the group.
  Which row depended on SQLite's plan (`SELECT name, count(*) ... GROUP BY city`:
  one name through an index, another with `NOT INDEXED`); with one `min` or `max`,
  the row that holds it, the first by row id of ties, with `count(*)` beside it and
  with the `max` in a `HAVING` alone; with two of them, the row of the last written
  (`min, max` and `max, min`, and two `max`, each way); with every value NULL, a row
  of the group, and not its first. A column in a `HAVING` and an `ORDER BY` too. Over
  no rows with no `GROUP BY`, every column NULL, a `NOT NULL` one included. A `GROUP
  BY` with no aggregate runs.
- **A `GROUP BY` name**: a column first (`SELECT b AS a ... GROUP BY a` groups by
  the column), then a select item's alias, inside a larger expression too; `GROUP
  BY 1` and `GROUP BY (1)` a result column's position, out of range an error, `1 +
  0` a constant; an alias of an aggregate an error; of two aliases alike, the first.
- **An `ORDER BY` name**: the alias first as the whole item (`SELECT b AS a FROM t
  ORDER BY a` sorts by `b`), the column inside an expression (`ORDER BY a + 0`) and
  when qualified; and inside an expression an alias where no column has the name
  (`ORDER BY x + 1`, `ORDER BY n + 1` and `ORDER BY -n` for `count(*) AS n`).
- **An alias inside an aggregate's argument**: found (`a AS x ... HAVING sum(x) >
  40`, `ORDER BY sum(x)`); of an aggregate, `misuse of aliased aggregate`.
- **A `HAVING`**: an alias found, a column first. On a query with no `GROUP BY` and
  no aggregate in its select list, `HAVING clause on a non-aggregate query`, with an
  aggregate in the `HAVING` too; an aggregate in the `ORDER BY` of such a query,
  `misuse of aggregate`.
- **`SELECT DISTINCT a FROM t ORDER BY c`**: accepted, each `a` placed by the `c` of
  its first row by row id, in three orders and under a `GROUP BY`; a `DISTINCT` on a
  `nocase` column keeps the first spelling by row id.
- **`*` in an aggregate query**: its columns. **`count(*)` over no rows**: one row,
  0.
- **An output that fails on a group outside a `LIMIT`** (`abs` of the smallest
  INTEGER): raised in one of four queries, so SQLite gives no rule (assumption 19).

**Not checked:**

- **What other databases do, SQLite aside**, none of it looked up, and so none of
  it asserted above. From memory, as the assumptions were first weighed by:
  PostgreSQL refuses a column that is not grouped; its `sum` of 64-bit integers
  gives a wider type; it wants a `SELECT DISTINCT`'s sort keys in the select list.
  Of SQLite, from memory and not run: its `sum` of INTEGERs raises an overflow, and
  its `total` gives a REAL.
- **That `Typed` can be copied for an alias** with no more than a clone of its
  private `Origin`: it is not `Clone` today. I read the two types, not what else
  rests on them.
- **That an aggregate's position after the table's columns disturbs nothing that
  reads a `Bound::Column`** outside `eval`: `index::pick` and `order::held` do, and
  neither is given a group row's expression (the `WHERE` and a key hold no
  aggregate; `order::access` is not called). The build confirms it.
- **How `call` and `column` best take the list and the aliases**, and what they add
  to the binder's frames. `bind` is not touched; step 6 measures.
- **That an ordered map over `Collations::compare` is as simple as it reads**: the
  comparison needs the collations and each key's collation's name, as `Entry` in
  `exec/order.rs` carries its `Order`. `group_oracle`'s reference, which compares
  every row with every group, is the check.
- **`src/sql/tests/oracle.rs`, `order_oracle.rs`, `types.rs` and `depth.rs`**, past
  `.claude/rules/sql.md`'s account of them: how `group_oracle` best takes `oracle`'s
  twins and `model`'s generator is the build's to find.
- **`src/sql/tests/system.rs` and `functions.rs`**, past the lines the search
  showed.
- **The rest of `expr/eval.rs`**: section 15 says it does not change, which rests
  on `eval` taking any slice of values as its row, as its head shows.
- **`docs/client/sql.md`'s text**, past its headings and the lines the search
  showed, and `docs/client/introduction.md`, for what section 18 says of them.
- **Where each script case best sits** inside the files section 17 adds to: I read
  the two `refused/` files, and the others' names.
- **That `exec::insert` and `write.rs`'s `output_spans` need nothing** for a grouped
  source: both read `output` alone, by what I read of them.
- **The frames `Node::Query`'s two fields add** where a node is taken apart by
  value (`exec::run_with`, `exec::insert`).
- **The Rust tests that read a plain query's `Debug` form whole**: two fields at its
  end, `group: None, distinct: None`, change its text. `picking`'s cuts at `, access:
  `, `, filter: ` and `, output: ` stand; a test that compares to the end, or cuts at
  `, window: `, does not. Step 1 reports each.

## Assumptions

You answered them on 25 November 2026, each put to you as a question with its other
choices. Twelve are **confirmed** as written. Seven are marked **(decided)** with
what you chose, each "as SQLite has it", which I ran on SQLite 3.50.4 (section 21):
1, 3, 12 and 14, and 20, 21 and 22, follow-ups those runs raised. One, 2, is
**withdrawn**: your answer to 1 left it nothing to decide. Two, 9 and 10, are
**carried** from the functions plan's assumption 14. None is open.

1. **(decided) A column outside an aggregate is taken from the row the group
   shows**, its first row, the row of lowest id (but see 21), and nothing is refused
   for not being grouped: SQLite's reading, with the row fixed where SQLite's
   depends on its plan. *As first
   written, and first confirmed:* such a column refused, `Invalid`, unless it stood
   inside an expression written again as it is in the `GROUP BY`. You changed it
   when the alias inside a larger key showed what that rule cost: a test for two
   expressions being the same, keys bound where first written, and one expression
   bound twice. What is given up is a refusal that catches mistakes.
2. **(withdrawn) What "the same expression" is.** Nothing compares two expressions
   now. *As confirmed before 1 changed:* the same tree, names found by the rule of
   names, a bare `?` never the same.
3. **(decided) A bare name in a `GROUP BY` finds a column first, then a select
   item's alias**, anywhere in the item's expression, as SQLite does; a bare integer
   is refused, as a position is in an `ORDER BY` (your answer to the follow-up:
   SQLite runs it). *As first written:* columns alone. One difference from SQLite
   stays: several aliases that match are `Ambiguous`, the layer's rule of names,
   where SQLite takes the first.
4. **A group is the rows equal by the index's order**: NULLs one group, `-0.0` and
   `0.0` two, a NaN by its bits. *Other choice:* the zeros one group, which is a
   second notion of equal in the layer, beside the comparison's.
5. **A TEXT key groups by a sort key's collation rule**, and a `SELECT DISTINCT`
   column by its item's; the spelling shown is the row of lowest id's. *Other
   choice:* always by `binary`, so that `nocase` never merges groups and nothing is
   chosen.
6. **The groups' order with no `ORDER BY` is not promised**; a `LIMIT` alone takes
   the first in the keys' order, and `SELECT DISTINCT`'s the first in its columns'.
   *Other choices:* the keys' order promised without a `LIMIT` too, which a later
   way of grouping would have to keep; or the order the groups were first met in,
   row id order, the nearer parallel to a plain `LIMIT`, at the price of a second
   structure beside the map.
7. **Rows under a grouping are read in row id order** (`Ids::Sorted` through an
   index), so that a query gives the same result by any access, a group's first row
   and the last bit of a REAL sum included. *Other choice:* `Ids::Any`, the cheaper
   read, with the first row, a REAL `sum` and a tie's winner free to differ between
   plans.
8. **`sum` of INTEGERs is exact**, kept in an `i128`, and fails only if the sum
   itself is outside `i64`; `avg` of INTEGERs divides that exact sum. *Other
   choices:* checked at each addition, which fails on a running sum that would come
   back, and depends on the order of the rows; or a REAL once it overflows.
9. **(carried) `avg` is always a REAL**, of INTEGERs too, and `sum` keeps its
   argument's type: the functions plan's section 7. *Other choice, if you open it
   again:* `avg` of INTEGERs an INTEGER, the fraction dropped.
10. **(carried) The five aggregates and no others**, each taking `DISTINCT`, and no
    scalar `min` or `max`: the same section. *Other choices, if you open it again:*
    `DISTINCT` in `count` alone; or more from section 20's list.
11. **A misplaced aggregate is `Invalid`, found by the walk** before the table, with
    section 5's texts. *Other choices:* kept `Unsupported`, `an aggregate function`,
    as today; or found by the binder, in the order written among the names, after
    the table.
12. **(decided) Only a `GROUP BY` or an aggregate in a select item makes an
    aggregate query**, as in SQLite: a `HAVING` on any other query is `Invalid`, and
    so is an aggregate in its `ORDER BY`. *As first written:* each made the query an
    aggregate query of one group, as standard SQL reads a `HAVING`.
13. **`min` and `max` of TEXT give a value with no collation**, following the
    functions plan's assumption 8. *Other choice:* their result carries the
    argument's, so that `ORDER BY max(name)` sorts as `max` chose; `coalesce` and
    the rest would then want the same.
14. **(decided) A `SELECT DISTINCT`'s sort key is any expression, evaluated for the
    row kept**, the first read of equal result rows, as SQLite gave in every run:
    with assumption 7 that is the row of lowest id, one answer by any access. The
    outputs are still made for every row. *As first written:* sort keys made from
    the select items alone, and an `ORDER BY` of anything else refused.
15. **No aggregate is answered from an index.** `count(*)` reads every row. *Other
    choice:* a step in this plan for `count(*)` with no `WHERE` through
    `Tx::index_len`, and for `min` and `max` of an indexed column through the
    index's ends. Confirmed, with the shortcuts noted in `docs/remaining_work.md`,
    section 5, as you asked.
16. **`*` in an aggregate query is its columns**, as SQLite expands it: with
    assumption 1 as decided, each the shown row's. *Other choice:* `*` refused there
    outright.
17. **No new folder of script files**: three new files in `select/`, and cases in
    the folders that are there. *Other choice:* a folder `group/`.
18. **One group over no rows with no `GROUP BY`, and no group with one**; `LIMIT 0`
    reads nothing in either. With assumption 1 as decided, the columns of that one
    group are NULL, as SQLite gives them. *Other choice:* no row over no rows.
19. **An aggregate query's outputs are made for the window's groups alone**, the
    `HAVING` and the sort keys for every group. *Other choice:* the outputs for
    every group, as a `DISTINCT` must, so that one rule covers both. Confirmed after
    a run showed SQLite has no rule here (section 21).
20. **(decided) A bare name in a `HAVING` finds a column first, then a select item's
    alias**, anywhere in the expression, as SQLite does: asked as a follow-up to 3.
    *As first written:* no alias in a `HAVING`.
21. **(decided) In a query with exactly one `min` or `max`, a group shows the row
    that holds it**, as SQLite does; with none or several, its first row. *Other
    choices:* always the first row, as the rewrite first had it, which pairs a
    `max` with another row's columns; or SQLite's reading of several too, the row of
    the last one written. Of ties the first read is shown, and of values all NULL
    the first row: mine, where SQLite gave another row of the group.
22. **(decided) Inside a sort key's expression a bare name finds a column first,
    then a select item's alias**, as SQLite does, in a plain query too; a name that
    is the whole key still finds the alias first. *As built by the order-and-limit
    plan (its assumption 2):* an alias found as the whole key only, so `ORDER BY n +
    1` was `NoColumn`.

## Implementation notes

Built on 25 November 2026, every step, on `5b3436a` with the plan's own working-tree
changes to `CLAUDE.md` and `docs/remaining_work.md`. No step had a gate. Nothing was
committed.

**How it was built.** The code of steps 1 to 5 was written as one piece, since the five
share the walk's places, the binder's parts and the executor's stages; their tests were
then added area by area (`aggregates`, `group`, `distinct`, the extended topics, the
script files), the layer's tests run after each area; clippy and `cargo fmt` were run
once all the tests were written, and again at the end. Step 6 (`group_oracle`, `depth`,
the deliberate breaks) and step 7 (the guide and the tidy-up) followed in order. The
checks at the end: `cargo test` (the `db` library's 1,003 tests and the doc tests),
`cargo clippy --all-targets -- -D warnings` and `cargo fmt --check` pass.

**Steps 1 and 2: the aggregates over one group.** `AggregateFn` and `Named::Aggregate`
in `expr/func.rs`; the walk's `Place` (`Aggregates`, `Where`, `PlainOrder`, `Elsewhere`)
in `check_supported`, which now gives whether it met an aggregate; `Binder::aggregate`,
bound to `Bound::Column(columns + place)`; `expr/aggregate.rs` (`Aggregate`, `Ordered`,
`State`); `exec/group.rs`. The step's statement, `SELECT name, count(*),
sum(length(name)) FROM system.tables`, runs in `select/aggregates.sqltest`
(`on-a-system-table`: `'columns', 4, 33`).

**Steps 3 and 4: `GROUP BY`, the tail and `HAVING`.** `plan/group.rs`; the binder's
`Part` and its aliases, found by `column` after a column; `order::keys` taking the
aliases from the binder; the sort split from the read in `exec/order.rs` (`Held<T>`,
`key_values`). The step's statement runs in `index/keys.sqltest`
(`an-aggregate-query-through-an-index`) and in `group::the_read`: the same three rows in
the same order by a scan and through the index, at both factors.

**Step 5: `SELECT DISTINCT`.** The `distinct` field, each column's collation found as
the item is bound, and `Tail::Distinct` in `exec/group.rs`.

**Step 6: the random tests and the stack.** `group_oracle`: 800 statements on
`oracle`'s twins (`model::rows`, 60 rows, seed 4242), 589 aggregate queries and 211
plain `SELECT DISTINCT`s; 336 with `DISTINCT`, 302 with a `HAVING`; the scan against the
reference every time, 160 of them the same error (69 a `sum`'s overflow, the rows of
`model` holding the edges of `i64`); 315 read through an index, each at three factors
against the scan, 5 giving rows where the scan failed. The review found its first
reference wrong in the order of errors: it evaluated every row's `WHERE` before any
row's keys, where the executor (and section 12) takes each row in turn, so it agreed
at seed 4242 by luck and failed at 6 of seeds 1 to 20. The reference now makes one pass
over the rows in the executor's order, a grouped query's select items can be
expressions of the shown row (so that an output fails, for the window's groups alone),
and the comparisons hold at seeds 1 to 40 (3 of them miss only the counts the test
asserts at its end, tuned to seed 4242); `group::the_error_of_the_first_row_read` pins
the order by hand. `depth`: eleven new shapes, each also under `DISTINCT` (an aggregate's
argument of the tallest `+`, `BETWEEN` and unary `-`, a chain of 127 aggregates, the
tallest key and `HAVING`, an alias of the tallest item named in a key, a `HAVING` and a
sort key, and, found by the review, an alias of the tallest item named inside a tall
sort key, key and argument). The last two make a bound tree about twice as tall as the
parser lets an expression be, since an alias's bound value is copied in: 10 runs on 448
KiB and 10 on 416 KiB pass, every one, and on 384 KiB the derived `Clone` of such a plan
overflows, which only the depth test calls (with that clone left out, 384 and 352 KiB
pass); 320 KiB overflows, as before. `aggregates::a_collation_the_handle_lacks` pins `NoCollation` where an aggregate
query and a `DISTINCT` need a collation: at the argument of `max` and of a `DISTINCT`, at
a key, at an item, and for `*` and `t.*` at the table's name and the qualifier.

**Step 7.** The guide (`docs/client/sql.md`: the opening, the errors, section 4's
syntax, refusals and their order, "Aggregate queries", "`SELECT DISTINCT`", "Reading
through an index", "Making keys", sections 5.3, 5.6 and 5.9, a new section 5.10,
sections 9 and 10; `introduction.md` and `tables.md` where they list what `db::sql`
runs); every snippet of `sql.md` run as written through a throwaway example on
25 November 2026, the two new ones among them. `docs/sqltest.md` section 10,
`.claude/rules/sql.md`, `sqlparse.md`, `sqltest.md` and `client-guide.md`, `CLAUDE.md`,
`docs/remaining_work.md`, and the module documentation of `src/sql.rs` and
`src/sql/expr.rs`.

**Choices the plan left to the build:**

- **Where the types live.** `Group.keys` are `Key`s, never `descending`; there is no
  `GroupKey`. `Aggregate` is in `expr/aggregate.rs`, not `plan.rs`, so that the binder,
  which makes it, names nothing of the planner. `Alias` moved from `plan/order.rs` to
  `expr/bind.rs` with `alias_of`, and the binder holds the aliases: `items` pushes them
  (with whether binding the item pushed an aggregate), and `Part` says where an alias
  and an aggregate are found. `Typed` and `Origin` are `Clone`; `Typed` stays three
  words.
- **Groups found by comparison**: a `BTreeMap` keyed by `Ordered` (the values and their
  collations), which carries a reference to the collations as `Entry` does; a
  `DISTINCT` inside an aggregate keeps a `BTreeSet` of `Ordered`, and `min` and `max`
  keep none, since it changes nothing there.
- **A REAL `sum` starts from `-0.0`**, so that `sum` of `-0.0` alone is `-0.0`, as the
  sum of an `f64` iterator gives in Rust.
- **A `HAVING` on a query that groups nothing is refused before its forms are walked**:
  `SELECT a FROM t HAVING b REGEXP 'x'` is the refusal of the `HAVING`.
- **An aggregate in the `ORDER BY` of a write** takes the text of every expression of a
  write, `` outside a select item, `HAVING` and `ORDER BY` ``, as section 5's table gives it.
- **The collation of a `*` column in a `SELECT DISTINCT`** that the handle lacks is
  `NoCollation` at the table's name (or the `t` of `t.*`): `*` has no span of its own.
- **The cases for `picking` and `reads`** (an aggregate query's access from the plan's
  `Debug` form, no index for the order, the two reads giving one result) are in
  `group::the_read` rather than in those files.
- **The tests whose `Debug` form changed**: `select::the_plans_debug_form` (two),
  `order::positions_and_constant_keys`, `limit::values_refused_when_the_plan_is_made` and
  `insert::a_source_query_with_a_tail`, each given `group: None, distinct: None`.
- **The tests that pinned the refusals**, rewritten: `refused/query.sqltest`,
  `refused/writes.sqltest`, `params/params.sqltest`, `writes/insert.sqltest`,
  `system::every_other_form_of_query_is_refused` (and `count_over_each_system_table`,
  new), `functions::the_name_by_the_rule`. 345 script tests, 28 new.

**The deliberate breaks**, each made, seen to fail the named test, and put back (the file
written again): `count(x)` counting NULLs, `sum` over no rows 0, `avg` by the rows, no row
for one group of no rows (`aggregates::each_over_no_rows_one_row_and_nulls`); an INTEGER
`sum` checked at each addition (`aggregates::sum_is_exact_whatever_the_order`); `min`
keeping the last of ties, `DISTINCT` inside by `binary`
(`aggregates::min_and_max_by_a_collation_and_of_ties`); NULL keys a group each, a key by
`binary` under `nocase`, a row for a `GROUP BY` over no rows (`group::the_keys`); the last
row kept as the first, the row of one `min` or `max` not shown, the first of several
shown, the read left `Ids::Any` (`group::the_row_a_group_shows`); the first row taken
before the `WHERE`, the columns of no rows not NULL, `count` among the `min` and `max`
(`aggregates::a_column_beside_an_aggregate`, whose case for the last was tightened first:
its `min` stood on the first row anyway); the last of ties shown
(`group::the_row_of_one_min_or_max`); an alias before a column inside a sort key
(`order::an_alias_inside_a_sort_key`) and in a key, an alias of an aggregate inside an
aggregate (`group::aliases`); an aggregate bound among the columns
(`aggregates::a_result_columns_name_and_type`); an argument reading the group row
(`aggregates::against_the_values_read`); a `HAVING` on a plain query, an aggregate in a
plain query's `ORDER BY` making it an aggregate query, the `HAVING` keeping a NULL
(`group::having`); an aggregate query's tail and a plain `SELECT DISTINCT ... ORDER BY k
LIMIT n` through `order::access` (`group::the_read`); `DISTINCT` after the window, a sort
key of the last of equal rows (`distinct::sort_keys_of_the_row_kept`); the walk letting an
aggregate through in a `WHERE` and inside another
(`aggregates::the_refusals_and_their_order`, whose case for the second was moved onto a
missing table, so that the walk's refusal comes before the table's) and in a write
(`sqltest::refused`); `LIMIT 0` reading the table (`group::the_tail`); an aliased item
bound again where its alias is named, its expression kept in the `Alias` for the break
(`group::aliases`, its bare `?` then wanting a second value); and the `HAVING` run on a
group's first row as it is made, the group dropped if that is not TRUE (`group::having`).
The two of several edits were made from copies in the scratchpad and put back from
them.
