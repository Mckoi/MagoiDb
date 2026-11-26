# Joins: design plan

This is a plan for running joins in `db::sql`: step 5 of the order in
`docs/remaining_work.md`, section 7. A query's `FROM` takes several tables: the comma
form, `CROSS JOIN`, `[INNER] JOIN ... ON`, `LEFT [OUTER] JOIN ... ON` and `RIGHT [OUTER]
JOIN ... ON`. Everything a query on one table has runs over the joined rows: the
`WHERE`, aggregates and `GROUP BY`, `SELECT DISTINCT`, `ORDER BY` and `LIMIT`.

```text
SELECT u.name, count(*) FROM orders o JOIN users u ON u.id = o.user_id
WHERE u.country = 'NZ' GROUP BY u.name
        indexes: users_country (country), orders_user (user_id), users_pkey (id)
        lengths, read when the plan is made: orders 100,000, users 1,000

  the order  users, then orders: the planner's choice, by its estimate
  users u    read through users_country, country = 'NZ', in row id order
  orders o   for each row of u: the range user_id = u.id of orders_user,
             made from that row when the plan runs, its rows read by id
  joined     [o's columns ..., u's columns ...]: the order written, whatever the loops
  group      by u.name, over the joined rows, as on one table
```

**Status:** built, every step, on 25 November 2026 (the [Implementation notes](#implementation-notes)); at step 8's gate, on 26 November 2026, you set `SEARCH` at 100 and `TRY` at 0.3, as measured. Its first sixteen [assumptions](#assumptions) were
put to you on 25 November 2026, with three questions your answers raised, and the
plan was written again to the nineteen decisions the same day. Nine more assumptions,
which the decisions brought with them, were then put to you and confirmed as written.
None is open. Written against `82cd48f`, 25 November 2026. Section 21 says what I read, what I ran and what I did
not check.

What came from the earlier plans and from `docs/remaining_work.md`:

- **Section 7, step 5**: "inner and cross joins first (the comma form among them),
  then `LEFT`. ... One table is assumed in two places, `Binder` ... and
  `names::qualifier` ..., and both become a list of sources. A join that looks up an
  index for each outer row needs something new in the executor: ranges made when the
  plan runs, from values the plan does not hold."
- **The aggregates plan** (`docs/sql-aggregates-plan.md`, section 20): "A grouped
  query over several tables binds its keys and arguments against step 5's list of
  sources; the group row is then the joined row and the aggregates."
- **The layer's plan** (`docs/sql-layer-plan.md`, section 8 and assumption 15): a
  column and an index's column are each a row of a system table "so that a later
  query can join and filter them", and `schema` holds the empty string and not NULL
  because "a join cannot compare" NULLs.
- **The parser** (`docs/sqlparse.md`): `FROM item, item`, and in an item `table
  join*`, a join being `[INNER] JOIN t ON e`, `LEFT | RIGHT | FULL [OUTER] JOIN t ON
  e` or `CROSS JOIN t`. All of it parses. Nothing in the grammar changes: there is no
  `USING`, no `NATURAL`, no parenthesised join, and no join in a write.

**Five things in those did not hold as written**, and the plan says so where it
departs:

- **"One table is assumed in two places" is not the whole list.** Besides `Binder`
  and `names::qualifier`: `index::usable` and `index::pick` read `columns[c]` with a
  position in the row as a position in the table; `query::items` names a column
  item with no alias by `names::column`, without looking at its qualifier;
  `query::Made` holds one span for `*`; `exec/group.rs` makes the row of the one
  group over no rows from `source.columns().len()`; and `exec::taken`, `exec::Read`
  and `order::rows` carry one `Source` and a row's id (sections 15 and 16).
- **"Ranges made when the plan runs" need the walk split in two.** What an index
  answers, which conjuncts leave the filter and the limit of 64 ranges are settled
  with the plan, as now, since they decide what is in the filter. Only the values
  wait for a row: their cuts, their order, the tightest of several bounds (section 9).
- **"A join that looks up an index for each outer row" is not always the cheaper
  read.** A table of ten rows is tried faster from memory than through ten thousand
  searches. The planner estimates both reads from the tables' lengths, and the
  numbers it weighs with are put to you at a gate (section 10).
- **The oracle of the index-picking plan does not carry over as it is.** It compares
  an index's plan with a scan that evaluates the `WHERE` in the order written. A join
  cannot evaluate in that order: a conjunct on the first table of the loops has to
  run before the second is read. And with the order of the loops chosen, there is
  not one reference but one for each order (sections 5 and 12).
- **The grammar's nesting and the flat reading stop agreeing once `RIGHT` runs.**
  `FROM a, b RIGHT JOIN c ON e` joins `c` to `b` alone by the grammar, and to `a` and
  `b` together by the flat reading, and the two give different rows. The plan takes
  the flat reading, which is what SQLite gave (section 3, assumption 20).

In short:

1. **`FROM` is read as a flat list of sources**, each a table of the partition or a
   system table, joined to everything written before it: with no condition (a comma,
   `CROSS JOIN`), by an `ON` (`JOIN`), or by an `ON` that keeps the rows with no
   match, its own side's (`RIGHT JOIN`) or the other's (`LEFT JOIN`). `FULL` stays
   refused (section 3).
2. **The joined row is the sources' columns side by side, in the order written**,
   whatever the order of the loops. `Bound::Column` is a position in it, so `Bound`
   gains no variant and the evaluator does not change (section 3).
3. **A name finds its column among the sources.** `t.c` finds the source that goes
   by `t`; a bare `c` finds the one column of that name in any source, and a name two
   sources have is `Ambiguous`. Two sources cannot go by one name (section 4).
4. **The planner chooses the order of the loops.** `FROM` is cut at each `LEFT` and
   `RIGHT` join into runs of inner-joined tables. The planner orders the tables of a
   run; no table crosses an outer join; and a table written after `CROSS JOIN` stays
   after the tables written before it (section 6).
5. **It chooses by an estimate**, from each table's length, read when the plan is
   made, and assumed shares for each form of conjunct. There are no statistics
   (section 10).
6. **Every conjunct is evaluated as soon as the tables it reads have their rows**,
   in the order of the loops, wherever it is written. An outer join changes when
   that is, and what the conjunct may do (section 5).
7. **A later table is read in one of two ways**: **held**, read once into memory and
   tried row by row for each outer row; or **looked up**, through an index whose
   ranges are made from the outer row. A held table that does not fit a byte budget
   is **read again** for each outer row in place of held (sections 8 and 9).
8. **A range's value is a constant or a bare column of an outer table.** The same
   cuts, walk and ranges as now, with the values put in when the plan runs. A NULL
   value reads nothing (section 9).
9. **The rows of a join come in the order of the loops**, each table's rows by row
   id: every index read in a join is `Ids::Sorted`. For one order of the loops, every
   read gives the same rows in the same order (section 7).
10. **`LEFT JOIN` and `RIGHT JOIN`** are one thing, a **group**: the tables an outer
    join fills with NULLs when no combination of their rows matches. A `LEFT` join's
    group is its table. A `RIGHT` join's is every table written before it, and its
    own table runs first (section 11).
11. **The tail, aggregates and `DISTINCT` take joined rows where they took a table's
    rows.** A group's shown row is a joined row (section 13).
12. **A one-table query is planned and run by the code of today**, its plan's `Debug`
    form unchanged. A join is a node of its own (section 15).
13. **The script tests have a folder of their own**, `sqltests/joins/` (section 17).

Ten build steps: the sources, the names and joins by held rows; the reference and
the random test; lookups; `LEFT` and `RIGHT`; the tail, aggregates and `DISTINCT` over
a join; the byte budget; the order and the reads chosen; the measurement, with a gate
for you; the stack and the deliberate breaks; the guide and the tidy-up.

Thirty things are easy to miss:

- **The order written is not the order run.** `FROM orders o JOIN users u ON u.id =
  o.user_id WHERE u.name = 'Ann'` and the same query written `FROM users u JOIN
  orders o ...` are one plan: the planner starts from whichever table it estimates
  cheaper (assumption 1).
- **The order of a join's rows follows the plan**, and the plan follows the
  statement, the indexes and the tables' lengths. With no `ORDER BY`, the rows a
  `LIMIT` alone takes, a tie in a sort, a group's shown row and a REAL `sum` can all
  change when a table grows or an index is made. Write an `ORDER BY` (assumption 27).
- **A conjunct is not evaluated in the text's order across tables**, and which of
  two failing conjuncts raises its error follows the plan too. `WHERE b.k = 1 AND 10
  / a.x > 0` can divide for a row of `a` before any row of `b` is tried (assumption
  7).
- **`CROSS JOIN` holds an order.** `FROM a CROSS JOIN b` reads `a` outside `b`,
  always. It is the one way to fix an order by hand, and it takes no `ON`: the
  condition goes in the `WHERE` (assumption 18).
- **No table crosses an outer join.** `FROM a LEFT JOIN c ON ... JOIN d ON d.x = a.x`
  reads `d` after `c`, however good a start `d` would make. SQLite, run here, moved
  it (assumption 19).
- **`SELECT * FROM a, b` now runs**, and gives every row of `a` with every row of
  `b`, `a`'s columns first whichever table the loops start from. Today it is
  `Unsupported`.
- **A comma and a `WHERE`, and a `JOIN` and its `ON`, are one plan**, where no outer
  join is written after them. `FROM a, b WHERE b.k = a.k` and `FROM a JOIN b ON b.k =
  a.k` are planned alike.
- **An `ON` written before a `RIGHT JOIN` drops nothing of the `RIGHT` join's
  table.** `FROM a JOIN b ON b.a_id = a.id AND a.x = 20 RIGHT JOIN c ON c.b_id = b.id`
  keeps every row of `c`: `a.x = 20` only decides which rows of `a` and `b` it finds.
  In the `WHERE` it would drop rows.
- **`FROM a, b RIGHT JOIN c ON ...` fills `a` with NULLs too**, where a row of `c`
  finds no match: the comma is a join like any other (assumption 20).
- **`a RIGHT JOIN b` keeps its columns in the order written**: `a`'s first, NULL
  where a row of `b` found none.
- **A NULL matches nothing.** `ON b.k = a.k` keeps no row where either is NULL, and
  the dialect has no test of equality that takes two NULLs as equal: write `OR (b.k
  IS NULL AND a.k IS NULL)`, which no index answers.
- **Two columns of different collations cannot be compared**, as on one table:
  `a.name = b.name` with one `binary` and one `nocase` is `Invalid` until a `COLLATE`
  is written. And a written collation that is not the looked-up column's own leaves
  no index to answer the conjunct.
- **`u.id = o.user_id + 1` is not looked up.** A range's value from an outer row is a
  bare column. An expression stays in the filter, and the table is held (assumption
  9).
- **An INTEGER column joined to a REAL one is looked up**, through the cut the
  index-picking plan made for constants, taken for each outer row.
- **`a LEFT JOIN b ON b.k = a.k AND a.x = 10` keeps every row of `a`**: `a.x = 10`
  decides only whether a row of `a` finds matches. In a `WHERE` it would drop rows.
- **`a LEFT JOIN b ON ... WHERE b.y > 100` drops the rows with no match**: the
  `WHERE` sees their NULLs. And `WHERE b.id IS NULL` keeps only them, though `id` is
  `NOT NULL` in `b`.
- **`count(*)` over an outer join counts the row of NULLs**; `count(b.id)` does not.
- **A held table is in memory, up to a budget.** Past it the statement does not
  fail: the table is read again for each outer row, which is slow (assumption 13).
- **A join with no index on the joined column tries every pair.** 10,000 rows
  against 10,000 held rows is 10^8 evaluations of the condition. An index on the
  column is the cure in this plan (assumption 11).
- **A table is read only when a row reaches it.** If the first table of the loops
  gives no row, the second is never read, and a conjunct on it that would fail does
  not.
- **Making a plan reads a length for each table of a join**, and still no row. A
  one-table plan reads nothing, as now.
- **A table with no index has no length the planner can read**, and is taken to
  have 1,000 rows (assumption 21).
- **`SELECT a.id, b.id ...` gives two columns named `id`**, as two items of one name
  do today.
- **`ORDER BY id` is `Ambiguous`** when two tables have an `id` and no item is
  aliased `id`. With `a.id AS id` it finds the alias, as the whole key; `ORDER BY id +
  0` is still `Ambiguous`, since inside a key a column is looked for first. SQLite
  does the same, run here.
- **A table called `tables` and `system.tables` both go by `tables`.** Joined, one
  needs an alias.
- **A wrong table in a later join is refused before a wrong column in the select
  list**: every table is found before anything is bound.
- **Parameters are numbered in the order of the text**, whatever the loops: the
  select items, then each `ON` from left to right, then the `WHERE`.
- **A `LIMIT` with no `ORDER BY` stops the loops** once the window is full, and takes
  the first rows of the loops' order. A held table is still read whole.
- **A script file's rows with no `ORDER BY` pin the order the planner chose**, so the
  gate's numbers can move an expectation. The files of `joins/` sort, or fix the
  order with `CROSS JOIN`, wherever the order is not what the case is about.
- **`Binder::column` is touched**, and the binder is on the stack once a level of the
  expression. The depth test is run again on 448 and 416 KiB (section 17).

## 1. Terms

- **A source**: one table of `FROM`, as written: a table of the partition or a system
  table, and the name it goes by, its alias or else its stored name. A table written
  twice is two sources. The plan says **table** for a source where nothing rests on
  the difference.
- **The order written**: the sources from left to right in the text. **The order of
  the loops**: the order they are read in, the outermost first.
- **The joined row**: the values of one row of each source, side by side in the
  order written; for a source in a group with no match, NULLs in its columns.
- **A source's start**: the position of its first column in the joined row.
- **An outer source**, for a source: one before it in the order of the loops. **An
  outer row**: one combination of rows of the outer sources.
- **An outer join**: a `LEFT` or a `RIGHT` join. **An inner join**: a comma, a `JOIN`
  or a `CROSS JOIN`.
- **A group**: the sources an outer join fills with NULLs. A `LEFT` join's is its
  table; a `RIGHT` join's is every source written before its table.
- **A match**, of a group for an outer row: a combination of rows of the group's
  sources that every conjunct inside the group keeps.
- **A run**: the sources the planner may order among themselves: the first source,
  or the first after an outer join's table, and each source joined after it by an
  inner join, up to the next outer join. An outer join's table is in no run.
- **A conjunct**: an operand of the top `AND` of a `WHERE` or of an `ON`, or the whole
  of it.
- **A conjunct is inside a group** if it is of an `ON` and helps decide the group's
  matches: the group of its own join, if that is an outer join, and the group of
  every `RIGHT` join written after it. A `WHERE`'s conjunct is inside none.
- **A conjunct's place**: where in the loops it is evaluated (section 5). At a
  source's own place it is **own** if it reads that source alone, and **joining** if
  it also reads an outer one.
- **Held**, **looked up**, **read again**: the reads of a later source (sections 8
  and 9).
- **An outer column**, for a source: a bare column of an outer source.
- **The loops' order**: joined rows ordered by the row of the first source of the
  loops, then the second's, and so on; a table of the partition's rows by row id, a
  system table's as its module gives them.
- **A table's length**: how many rows it has, as the planner reads it (section 10).
- **The reference**, for an order of the loops: the statement run in that order with
  every table scanned and held (section 12). **The twins**, **the oracle**: as in
  `docs/index-picking-plan.md`, section 9.
- **The tail**, **the window**, **the group row**, **the shown row**: as in the
  order-and-limit and aggregates plans. A group row's group is a `GROUP BY`'s, and
  not the group of this plan; the text says which where both are near.

## 2. What changes, and what does not

Changes:

- `check_parts` in `plan/query.rs` loses two refusals, `a join` and `a second table
  in FROM`, and gains one, `FULL JOIN`. A subquery in `FROM` is refused wherever it
  stands.
- The binder binds against a list of sources. `names` finds a qualifier among the
  names the sources go by, and a bare column among all their columns.
- The planner gains `plan/join.rs` (the sources, the runs and groups, each
  conjunct's place) and `plan/choose.rs` (the lengths, the estimate, the order and
  each read). `plan/index.rs` takes a table's start, lets a usable conjunct's value
  be an outer column, and keeps a walk's shape apart from its values.
- `plan.rs` gains `Node::Join`. The executor gains `exec/join.rs`, the loops.
- `exec/order.rs` and `exec/group.rs` take their rows from whichever read the node
  has: a table's, or a join's.
- `create_plan`, for a join, reads the length of one index of each table.
- For the tests, the planner takes what to choose in place of choosing, and
  `exec::run_with` takes the byte budget beside the factor (section 10).
- `src/sqltest.rs` gains a line in `folders!`, for `sqltests/joins/`.

Does not change:

- The grammar and the AST. `sqlparse` is not touched.
- `Bound` and `expr/eval.rs`: a joined row is a row.
- `sql::Error`, `NameError` and `ParameterError`: no new variant, so
  `.claude/rules/sqltest.md`'s "Adding a variant of `sql::Error`" does not apply.
- `prepare`, `create_plan` and `execute`, in what they take and give; `ResultSet`;
  `Params`.
- A query on one table, an `UPDATE` and a `DELETE`: planned and run by the code of
  today, `order::access` and the index path included, and reading nothing when
  planned. `Node::Query` keeps its fields and its `Debug` form.
- The rule of the pick for one table (the index-picking plan, section 6), the cuts,
  the ranges of a walk and the limit of 64.
- `tables`, `collections`, the merge, the log and every stored byte. The layer names
  nothing new of `tables`: a length is `Tx::index_len`, which is there.
- The script format.

## 3. `FROM`: the sources and the joined row

`FROM` is read from left to right into a flat list of sources: each item's table,
then its joins in order, then the next item.

| Written | The source is joined to everything written before it |
| --- | --- |
| `, t` | With no condition |
| `CROSS JOIN t` | With no condition, and `t` is read after all of it (section 6) |
| `[INNER] JOIN t ON e` | By `e`: an inner join |
| `LEFT [OUTER] JOIN t ON e` | By `e`, keeping each combination before it that finds no row of `t` |
| `RIGHT [OUTER] JOIN t ON e` | By `e`, keeping each row of `t` that finds no combination before it |
| `FULL [OUTER] JOIN` | `Unsupported`, `FULL JOIN`, at the join's table (assumption 6) |
| `(query) AS t`, anywhere | `Unsupported`, `a subquery in FROM`, as now |

- **A source** is a table of the partition, found by `names::table`, or a system
  table, by `names::system_table`, as the one table of a query is today. The same
  table can be written twice, with an alias.
- **The first source** has nothing before it.
- **The flat reading and the grammar.** In the grammar a join belongs to its item:
  `FROM a, b LEFT JOIN c ON e` joins `c` to `b` alone, and then `a` to the result. The
  flat list joins `c` to `a` and `b` together.
  - For an inner or a `LEFT` join whose `e` reads only `b` and `c`, the two give the
    same rows. Where `e` reads `a`, the grammar's reading has no answer and the flat
    one has: so an `ON` after a comma can name a table before the comma, as SQLite
    lets it (assumption 3).
  - **For a `RIGHT` join the two differ.** `FROM a, b RIGHT JOIN c ON c.b_id = b.id`
    by the grammar is every row of `a` with every row of `c`, matched to `b` or not:
    `a` is never NULL. By the flat reading it is every row of `c`, with the pairs of
    `a` and `b` it matches, or NULLs for both. SQLite gave the flat reading's rows: 8
    on the tables of section 21, where the grammar's reading has 12. The plan takes
    the flat reading here too (assumption 20).
- **The joined row**: the columns of the first source written, then the second's,
  and so on, whatever order the loops run in. A source's columns are those
  `Source::columns()` gives now.
- **`*`** is every column of the joined row, in order. **`t.*`** is the columns of
  the source that goes by `t`. A column item with no alias is named by its column's
  stored name, found through its source.
- **No limit on the number of sources** (assumption 15). The loops do not recurse,
  and the search for an order is bounded (section 10).

## 4. Names

The rule of names (`docs/sql-layer-plan.md`, section 4) is unchanged. What it is
applied to changes.

- **A source goes by** its alias, or else its stored name: `tables` for
  `system.tables`. With an alias, its stored name finds nothing, as now.
- **Two sources cannot go by one name.** A source whose name equals an earlier
  one's without regard to ASCII case, quoted or not (the rule of a new name,
  `names::taken`), is `Invalid`, `two tables of one name in FROM: give one an alias`,
  at its alias, or at its name if it has none. It is found when the tables are, before
  anything is bound (assumption 5).
- **`t.c` and `t.*`**: the qualifier is found among the names the sources go by, by
  the rule: none is `NoTable`. Then `c` among that source's columns, as now.
- **A bare `c`**: among the columns of every source, by the rule over all of them.
  A column spelled exactly as written is taken, and two sources that have one are
  `Ambiguous`. With none spelled so, an unquoted name takes the one column that
  matches without regard to ASCII case, and several, in one source or in two, are
  `Ambiguous`. None is `NoColumn` (assumption 4).
- **An alias of a select item** is found where it is found today, by the same two
  rules: first as a whole sort key; after a column in a `GROUP BY`, a `HAVING` and
  inside a sort key. `Ambiguous` among the columns is not passed over to reach an
  alias. An `ON` finds no alias, as a `WHERE` finds none.
- **An `ON` sees the sources written before its table, and its table.** A name of a
  source written later is `NoTable` with a qualifier and `NoColumn` without
  (assumption 2). This is by the order written, and the order of the loops does not
  enter into it. The select items, the `WHERE` and everything after see every source.

## 5. `ON`, and where a conjunct belongs

**An `ON`** is an expression over the sources it sees: BOOLEAN or an untyped NULL,
else `Type`, `` `ON` takes a BOOLEAN ``, at the expression. It takes no aggregate
(`Invalid`, by the walk, in `Place::Elsewhere`, with the text a `GROUP BY` gives
today: assumption 16) and no subquery (`Unsupported`, as everywhere).

**The order of refusals**, which is the order of the text but for the tables:

1. The parts of the query the layer does not run, in the order written: in `FROM`,
   each source's table and kind of join; then `UNION`.
2. The forms of its expressions, by the walk: the select items', each `ON`'s in
   order, the `WHERE`'s, and on as now.
3. Every table, from left to right; then a second source of one name.
4. The select items, each `ON` from left to right, the `WHERE`, each key of the
   `GROUP BY`, the `HAVING`, each sort key, the `LIMIT` and the `OFFSET`, bound in
   that order. So a bare `?` takes its number in the order of the text.

Nothing of the order of the loops is chosen until all of this has passed.

**Inside a group, or not.** Once bound, the `WHERE` and each `ON` are split at their
top `AND`. What a conjunct may do rests on which groups it is inside (section 1):

| The conjunct is of | It is inside |
| --- | --- |
| The `WHERE` | No group |
| An inner join's `ON` | The group of every `RIGHT` join written after it |
| A `LEFT` join's `ON` | Its join's group, and the group of every `RIGHT` join written after it |
| A `RIGHT` join's `ON` | Its join's group, and the group of every `RIGHT` join written after it |

- **With no outer join**, no conjunct is inside anything: the `WHERE` and every `ON`
  say the same thing, and the plan does not tell them apart.
- **A conjunct inside a group decides which rows of the group match**, and never
  drops an outer row.
- **A conjunct not inside a group, which reads a table of it, is a filter on the
  joined row**: it sees the group's rows or its NULLs, and can drop either.

**A conjunct's place** is the first place in the loops where every table it reads
has its row as the conjunct must see it:

- **A table in a group the conjunct is not inside**: once that group is finished,
  its rows in place or its NULLs; the outermost such group, where groups nest. The
  conjunct **waits for** the group.
- **Any other table**: at the table's own place in the loops.
- **If that is before the first table of the innermost group the conjunct is
  inside** (it reads no table of that group), it is evaluated when an outer row
  reaches the group: **before** the group.
- **A conjunct inside no group that reads no column** is at the first table of the
  loops.

What a conjunct reads is found by a walk of its `Bound` that keeps a list of its own
and does not recurse: the sources it reads, from the positions it holds.

**When a conjunct is evaluated:**

| The conjunct | Evaluated |
| --- | --- |
| At the first table of the loops | For each row read, as a `WHERE` is today: what the index's ranges leave of it |
| Own, at a later table | For each of the table's rows: once when the table is held, for each row a lookup reads, and for each row of each read when it is read again |
| Joining | For each outer row and each of the table's rows tried with it |
| Before a group | For each outer row that reaches the group, before its first table is tried |
| Waiting for a group | For each joined row once the group is finished, its rows or its NULLs in place |

- **Within one line of the table, the conjuncts are evaluated in the order written**,
  each `ON`'s before the `WHERE`'s, and stop at the first that is not TRUE, as an
  `AND` does.
- **Only a conjunct at a table's own place filters that table's rows or makes its
  ranges.** One that waits for a group does neither (section 11).

**This is a rule of the dialect, not only of the plan** (assumption 7): a conjunct is
evaluated when its tables have rows, not where it stands in the text. It decides
which error a statement raises when two conjuncts would fail, and whether one is
raised at all: `WHERE b.k = 1 AND 10 / a.x > 0` fails on a row of `a` whose `x` is 0
even if no row of `b` has `k = 1`, where `a` is read first. Since the planner chooses
which is read first, it is the plan that decides. The guide's section 5.6 says so.

## 6. The order of the loops

**What is fixed.** `FROM` is read from left to right, and each thing written adds to
the loops so far:

| Written | The loops |
| --- | --- |
| A run | Its tables, after everything so far, in an order the planner chooses |
| `LEFT JOIN t` | `t`, after everything so far. Its group is `t` |
| `RIGHT JOIN t` | `t`, before everything so far. Its group is everything so far |

| Written | The loops, outermost first | The groups |
| --- | --- | --- |
| `a, b JOIN c ON ...` | `a`, `b` and `c`, in any order | None |
| `a JOIN b ON ... LEFT JOIN c ON ... JOIN d ON ..., e` | `a` and `b` in either order; `c`; `d` and `e` in either order | `c` |
| `a JOIN b ON ... RIGHT JOIN c ON ...` | `c`; `a` and `b` in either order | `a` and `b` |
| `a LEFT JOIN b ON ... RIGHT JOIN c ON ... JOIN d ON ...` | `c`; `a`; `b`; `d` | `b`, inside `a` and `b` |
| `a RIGHT JOIN b ON ... RIGHT JOIN c ON ...` | `c`; `b`; `a` | `a`, inside `b` and `a` |

- **No table crosses an outer join** (assumption 19). The tables written before one
  are ordered among themselves, and so are those written after it up to the next.
  SQLite, as I recall its documentation and did not look it up, says the same of
  its outer joins; run, it moved an inner-joined table across a `LEFT` join
  (section 21).
- **`CROSS JOIN t` keeps `t` after every table written before it** (assumption 18).
  It does not end a run: a table written after `t` is still free. `FROM a CROSS JOIN
  b JOIN c ON ...` can start from `c`, and SQLite, run here, did. `FROM a CROSS JOIN b
  CROSS JOIN c` fixes all three.
- **A group's tables are next to each other in the loops**, a group is inside
  another or apart from it, and no two start at one table. That follows from the
  table above, and the executor rests on it.

**What is chosen**: the order of each run's tables, and each later table's read,
by the estimate of section 10.

**The rows' order.** A join's rows come in the loops' order (assumption 8). So:

- **For one order of the loops, every read gives the same rows in the same order**
  (section 7).
- **Between two orders, the rows are the same and their order is not.** Without an
  `ORDER BY`, everything that depends on the order rows arrive in follows the plan:
  the rows a `LIMIT` alone takes, a tie in a sort, a group's shown row, the first of
  equal rows a `DISTINCT` keeps, a REAL `sum`.
- **The plan follows the statement, the indexes and the tables' lengths**
  (assumption 27). A statement that gave its rows in one order can give them in
  another once a table has grown. No order was ever promised without an `ORDER BY`;
  with one table the order was still the same from run to run, and with a join it is
  the same only while the plan is.

## 7. How a join runs

```text
for each row of the first table of the loops its conjuncts keep   (a scan, or an index)
  for each row of the second that joins it                 (held, looked up, read again)
    for each row of the third ...
      the joined row -> the outputs, or the sort, or the groups
```

- **The first table of the loops** is read as a one-table query reads its table:
  `index::pick` over the conjuncts at it, a scan with none, and a system table by a
  scan. Its rows are not held.
- **Each later table** is held or looked up (sections 8 and 9), and is first read
  when the first outer row reaches it. A table no row reaches is not read.
- **Every read gives a table's rows in row id order**: a scan does; a held table
  keeps the order it was read in; a table read again is read the same way each
  time; an index's ids are sorted before their rows are read (`Ids::Sorted`), for
  the first table, for a held read through an index and for each lookup. So for one
  order of the loops the joined rows come in the same order by any read.
- **A group** is run by section 11: a flag for each, and its NULLs.
- **No recursion in the number of sources.** Each later table's rows for the outer
  row in hand are a list, the held rows or the rows one lookup read, or an open read
  of the table; and the loops are a position in each.
- **The joined row is one buffer**: each source's values written at its start, so
  that `eval` reads it as any row.
- **Memory**: each held table, up to the budget; the rows of one lookup at a time;
  and what the tail or the grouping holds, as now.

## 8. A later source, held

The table is read once, when the first outer row reaches it, and the rows its own
conjuncts keep are held in memory in row id order. For each outer row, each held row
is tried against the joining conjuncts.

- **How it is read**: as a one-table query with its own conjuncts as the `WHERE`.
  `index::pick` chooses an index if constants answer one, with `Ids::Sorted`, and
  what the ranges leave filters the rows; else a scan. A system table is scanned.
- **Its own conjuncts are evaluated once for each row**, not once for each outer
  row.
- **What it costs**: one read of the table, and for each outer row one evaluation
  of the joining conjuncts for each held row. With `N` outer rows and `M` held rows
  that is `N * M` evaluations, whatever the condition.
- **Every table can be read this way**, whatever its conjuncts: a cross join, a
  condition no index answers, `a.x < b.y + 1`. It is the reference's read (section
  12).

**The budget, and a table read again** (assumption 13):

- **`HOLD_BYTES`** is the most a statement's held tables take together, 64 MiB
  (assumption 24). The executor counts each held row as it is kept: a fixed number
  for each value, and the bytes of a TEXT or a BLOB.
- **Past the budget**, the table being read is not held: the rows kept of it so far
  are dropped, and it is **read again** for each outer row, by the same read, each
  row tried against its own conjuncts and then the joining ones, and nothing kept.
- **The tables held before it stay held.** A table reached later is held if it fits
  in what is left.
- **The rows and their order are the same**: a read again gives the table's rows in
  row id order, as the held rows were.
- **What it costs**: `N` reads of the table. The statement runs, slowly, where
  holding the table would have taken the memory.
- **The planner predicts it** from the table's length (section 10), so that an order
  which would read a large table again and again weighs what it costs. The executor
  decides, by the bytes.
- **What the budget does not count**: the rows of one lookup, the rows a sort or a
  grouping holds, and the result. They are as they are for one table.

## 9. A later source, looked up

For each outer row the planner's chosen index is read at ranges made from that row,
and the rows of the ids it gives are read and tried.

**A usable conjunct**, restated (the index-picking plan, section 3): a conjunct at
the table's own place that compares one column of the table with **a constant that is
not NULL, or an outer column**, in the order the column's index keeps.

| Form | The value may be an outer column |
| --- | --- |
| `c = v`, `c < v`, `c <= v`, `c > v`, `c >= v`, either way round | Yes |
| `c BETWEEN v AND w` | Each of `v` and `w` |
| `c IN (v, ...)` | Each element |
| `c IS NULL`, `c IS NOT NULL` | No value |
| `c LIKE pattern` | No: a constant pattern, as now |

- **An outer column is a bare column** of an outer source: `u.id = o.user_id`. An
  expression over outer columns is not a value: `u.id = o.user_id + 1` stays in the
  filter (assumption 9). A bare column cannot fail, so making a range evaluates
  nothing that could.
- **Which source is outer is the order of the loops'**, not the order written: in
  `u.id = o.user_id` either column can be the value, as the loops run.
- **"In the order the column's index keeps"** is the rule of today (`in_order`): the
  comparison's `By` is the column's own collation for TEXT, or the two are an
  INTEGER and a REAL. So a join of two `nocase` columns is looked up; one compared
  under a written `COLLATE binary` is not.
- **The first table of the loops has no outer column**, so its usable conjuncts are
  those of today, and `index::pick` gives it what it gives now.
- **A conjunct that waits for a group is not usable** for a table of the group
  (section 11).

**The walk in two halves.** Today `walk` and `ranges` are given values. For a later
table they are split:

- **The shape, made with the plan**: for each index the handle can open, which
  conjuncts give points on its first columns and which give bounds on the next, as
  the walk decides now; which of them are answered and leave the filter; the rank.
  All of it reads the conjuncts' forms and the table's handle, and no value.
- **The limit of 64 ranges** is checked with the plan. A column's points are counted
  as now where every value is a constant, and by the number of its values, before
  NULLs and equal ones are dropped, where one is an outer column.
- **The values, put in for each outer row**: each value is the constant or the outer
  row's column. Then the same code as now: `cut` (an INTEGER column against a REAL
  value, and the reverse), `gives`, a column's points sorted and kept once, the
  tightest of several bounds, and `ranges`.
- **A NULL value** makes a comparison or a `BETWEEN` that is never TRUE, and the
  conjunct has left the filter: the lookup reads nothing for that outer row. A NULL
  element of an `IN` is dropped, as now.
- **A value whose cut is not `At`** gives no point for `=` and `IN`, and a bound for
  the others, as now: an INTEGER column joined to a REAL `1.5` finds nothing by `=`.

**Which index**: among the table's indexes, by the rank of today, over the table's
own and joining conjuncts together. Whether the table is then looked up through it
or held is section 10's choice.

**How a lookup reads**: the ranges' ids are gathered and sorted, and their rows read
each by its id, or by one walk of the table from the first to the last, as `by_id`
says, with the factor of today. The table's length is read once a statement, not
once a lookup. Each row is then tried against what the ranges leave: the own
conjuncts, then the joining ones, in the order written.

## 10. Choosing the order and the reads

The planner chooses two things: the order of each run's tables, and for each later
table whether it is held or looked up. It chooses by an estimate of what each
choice reads. Nothing here is measured yet, and no statistics are kept: every number
is an assumption, named, and the estimate is a function of the lengths and the
numbers that a test can call with any lengths.

**A table's length**, read when the plan is made, in the transaction the plan is
made in (assumption 17):

| The table | Its length |
| --- | --- |
| A table of the partition with an index the handle can open | `Tx::index_len` of the first such index: every row of a table is in each of its indexes |
| A table of the partition with none | `UNCOUNTED_ROWS`, 1,000 (assumption 21) |
| A system table | The rows its module makes from the schemas, counted |

- **A plan of a join reads one length for each table**, and no row. `create_plan`
  reads them too, so the plan it gives is the plan `execute` would run.
- **The plan is made for each run of the statement**, as now, so the lengths are the
  transaction's own, its uncommitted rows counted.

**The share of rows a conjunct keeps**, by its form (assumption 22). `values(c)` is
how many values a column is taken to have: the table's length where `c` is the one
column of a unique index, and otherwise a tenth of it (`ROWS_A_VALUE`, 10), and at
least 1.

| The conjunct | The share kept |
| --- | --- |
| `c = v`, `v` a constant | `1 / values(c)` |
| `c = d`, columns of two tables | `1 / max(values(c), values(d))` |
| `c IN (n values)` | `n / values(c)`, at most 1 |
| `c IS NULL` | `1 / values(c)` |
| `c IS NOT NULL` | 1 |
| `c < v` and the other three | 1/4 |
| `c BETWEEN v AND w`, and a `LIKE` with a stem | 1/16 |
| Anything else | 1/2 |

**The rows a table gives for one outer row**: its length times the share of every
conjunct at its place. A read through a unique index with a point on every column
gives at most one row for each range. The rows that reach the next table are the
outer rows times that; after a group, never fewer than reached it.

**What a read costs**, in rows walked (assumption 23):

| The read | Its cost |
| --- | --- |
| A scan | The table's length |
| An index's ranges, read once | `SEARCH` for each range, and for the rows: `BY_ID` each, or the table's length if that is less |
| The first table of the loops | Its scan, or its ranges |
| A later table, held | Its scan or its ranges once; then `TRY` for each held row, for each outer row |
| A later table, looked up | For each outer row: its ranges |
| A later table, read again | For each outer row: its scan or its ranges |

- **`BY_ID`** is `WALK_FACTOR`, 16: the number the executor already crosses from
  reading by id to walking at, by your decision at the order-and-limit plan's gate.
- **`SEARCH`** is built at 0 and **`TRY`** at 1: a search costs nothing and a held
  row tried costs a row walked, both of which favour a lookup. Step 8 measures them,
  and you decide them there.
- **A table is predicted to be read again**, not held, where the rows its own
  conjuncts are estimated to keep, at `ROW_BYTES` (128) each, pass `HOLD_BYTES`
  (assumption 24).

**The read of a later table**: looked up, if an index answers a conjunct with an
outer column and the lookup's cost is no more than the cost held; else held
(assumption 10).

**The order of a run**, given what is before it in the loops:

- **A run of up to `EXACT_TABLES` (8) tables**: the order of the least cost, found
  over every subset of the run, the least cost of each subset kept (assumption 25).
- **A longer run**: at each place, the table that adds the least cost.
- **A tie** goes to the order written.
- **Each run is ordered for its own cost**, the runs taken in the order of the
  loops, and each given the rows estimated to reach it (assumption 26).
- **A `CROSS JOIN`'s table** is placed only after every table written before it.

**What this gets wrong, and is accepted**: a column's values are a guess, so a
table whose rows are nearly all of one value is weighed as though they were spread;
a unique index of several columns counts for nothing until every column has a
point; and a table with no index has no length. Statistics are in
`docs/remaining_work.md`, section 5.

**For the tests**, and for no caller outside the crate (assumption 28):

- **The planner takes its choices**: the order `Chosen`, `Written` (each run as
  written) or `Given`; the reads `Chosen`, `Held` (every table scanned and held: the
  reference of that order) or `Lookups` (a lookup wherever an index answers); and
  the lengths read or given.
- **`exec::run_with` takes the byte budget beside the factor**: 0 reads every later
  table again, and `u64::MAX` holds every one.
- **The estimate is a function of its own**, from the sources, the conjuncts' places,
  the lengths and the numbers to an order and its reads, which reads nothing.

## 11. Outer joins: `LEFT` and `RIGHT`

**A group** is the tables an outer join fills with NULLs. For each outer row that
reaches it, its matches are joined to the outer row. If there is none, the outer row
is kept once, with NULL in every column of every table of the group, a `NOT NULL`
column included.

| Written | The group | The outer rows |
| --- | --- | --- |
| `... LEFT JOIN t ON e` | `t` | Each combination of the tables before it |
| `... RIGHT JOIN t ON e` | Every table written before `t` | Each row of `t` |

- **A `RIGHT` join is a `LEFT` join with its sides changed over**, and its columns
  left where they were written. Where one table is written before it, it is exactly
  that. Where several are, they are one group: a row of `t` with no match gets NULLs
  for all of them at once.
- **A group's matches are decided by the conjuncts inside it**, and by nothing else
  (section 5):
  - one before the group (`a.x = 10` in a `LEFT` join's `ON`; `1 = 0`) is evaluated
    for the outer row first. If it is not TRUE, the outer row has no match, and the
    group's tables are not tried for it;
  - one at a table's own place filters the table's held rows, or the rows a lookup
    reads, and a usable one makes a lookup's ranges, exactly as with no outer join;
  - an inner join's `ON` written before a `RIGHT` join is inside the `RIGHT` join's
    group: it decides which combinations match, and drops no row of the `RIGHT`
    join's table.
- **A conjunct that waits for the group** (from the `WHERE`, or from a later join's
  `ON`) is evaluated on the joined row, once the group's rows or its NULLs are in
  place. It can drop a match, and it can drop the row of NULLs. A match it drops is
  still a match: no row of NULLs takes its place.
- **Groups nest.** `a LEFT JOIN b ON p RIGHT JOIN c ON q` is `c` outermost, and for
  each row of `c` the group of `a` and `b`, in which each row of `a` has its own
  group of `b`. A row of `a` with NULLs for `b` can still be a match of `c`: `q` sees
  the NULLs, since it waits for `b`.
- **The joined row keeps the outer row's place** in the loops' order.
- **When a group's tables are first read**: by the first outer row that passes the
  conjuncts before the group. If they refuse every outer row, the group's tables are
  never read, and their own conjuncts are never evaluated. The reference does the
  same.
- **In the loops**, a group is a flag: cleared when an outer row reaches its first
  table, set when a combination passes its last table's conjuncts. When the first
  table has no more rows and the flag is clear, the NULLs go in and the loops go on
  from after its last table, once.

**Five pushes that would be wrong**, each a deliberate break in section 17:

1. **A conjunct not inside a group filtering the rows of one of its tables, or
   making its ranges.** `a LEFT JOIN b ON b.k = a.k WHERE b.id IS NULL` would then
   find no row of `b` at all, and give every row of `a`.
2. **A conjunct inside a group, reading only tables outside it, filtering those
   tables.** `a LEFT JOIN b ON b.k = a.k AND a.x = 10` would then drop the rows of `a`
   whose `x` is not 10.
3. **A conjunct that waits for a group evaluated before its NULLs are in place**, or
   not evaluated for the row of NULLs. `WHERE b.y > 100` would then keep the rows
   with no match.
4. **An inner join's `ON`, written before a `RIGHT` join, taken with the `WHERE`.**
   `a JOIN b ON b.a_id = a.id AND a.x = 20 RIGHT JOIN c ON c.b_id = b.id` would then
   drop the rows of `c` whose match has another `x`, where SQLite gave them with
   NULLs.
5. **A group of several tables filled with NULLs one table at a time.** `a JOIN b ON
   ... RIGHT JOIN c ON ...` would then give a row of `c` with a row of `a` and NULLs
   for `b`.

What is right, and done: a conjunct that reads only tables outside every group is
evaluated at its table, before any group is reached. And a later inner join's `ON`
that reads a group's columns makes that later table's ranges from them: a NULL finds
nothing.

A `WHERE` that no row of NULLs can pass makes an outer join an inner one. The plan
does not notice (section 20).

## 12. What is evaluated, and the oracle

**The reference, for an order of the loops**, is the statement run in that order
with every table scanned and held, under no budget: no index, no lookup. It evaluates
each conjunct as section 5's table says, and it is what the random tests write
apart, as plain loops.

**There is not one reference for a statement.** Two orders evaluate a conjunct for
different rows, in a different order, so they can raise different errors, and one
can fail where the other gives rows.

**The promise, for one order.** Where the reference of the order runs without an
error, every plan in that order gives the same rows in the same order.

It holds because every other read evaluates each conjunct for a subset of the rows
the reference evaluates it for, or for the same rows again:

- The first table through an index: the answered conjuncts are not evaluated, and
  the rest for the rows the ranges give.
- A table held through an index's constant ranges: the same.
- A table looked up: its own conjuncts for the rows a lookup reads, which are among
  the rows the reference holds; its joining conjuncts for the pairs the ranges give;
  the answered ones not at all; and a range's value is a constant or a column.
- A table read again: its own conjuncts for the rows the reference evaluates them
  for, once for each outer row in place of once.

So a plan never fails where its order's reference runs. Where the reference fails,
a plan may fail, with that error or another, or give rows: the index-picking plan's
section 9, unchanged.

**The promise, between orders.** Where the references of two orders both run, they
give the same rows, each as many times, in their own orders. The planner's choice
of order is therefore never a choice of rows, where no error is in question.

**With every table held and no index picked, a plan is its order's reference.** The
random test then holds it to the reference written apart exactly: the same rows in
the same order, or the same error at the same span.

**What is evaluated, and for which rows**, after the conjuncts:

| | For |
| --- | --- |
| A plain query's outputs | The window's joined rows |
| Its sort keys | Every joined row the conjuncts keep |
| A group's keys and arguments | Every joined row the conjuncts keep |
| The `HAVING`, and the rest of an aggregate query or a `DISTINCT` | As the aggregates plan's section 12 has it |

## 13. The tail, aggregates and `DISTINCT` over a join

Each takes joined rows where it took a table's rows, and nothing else of it changes.

- **A sort key, a key of a `GROUP BY`, an aggregate's argument and a select item**
  are bound against the joined row, by section 4's names.
- **`ORDER BY`** sorts the joined rows the conjuncts keep, by the heap of today, ties
  in the loops' order.
- **`LIMIT` alone** takes the first rows of the loops' order, and the loops stop
  when the window is full. `LIMIT 0` reads nothing.
- **No index is read in the order of a join's sort keys** (assumption 12):
  `order::access` is not called for a join, nothing is picked for an order, and the
  order of the loops is chosen for cost alone.
- **An aggregate query**: the group row is the joined row's columns, then the
  aggregates, so an aggregate's position follows the last source's last column. A
  group's first row is its first joined row in the loops' order. The one group over
  no rows has NULL in every column of every source.
- **`SELECT DISTINCT`** keeps the first of equal result rows in the loops' order. A
  column of `*` whose collation the handle lacks is `NoCollation` at its table's name.

## 14. Writes

- **`INSERT INTO t SELECT ... FROM a JOIN b ...`** runs: the source is a query. It can
  read `t` itself, since an `INSERT` gathers every row before it writes one.
- **`UPDATE` and `DELETE`** take one table, and the grammar has no `UPDATE ... FROM`
  or `DELETE ... USING`. Nothing of them changes.

## 15. The plan and the executor

**`plan.rs`**: a join is a node of its own, so that `Node::Query` is not touched.

```rust
/// A query on several sources (`docs/sql-joins-plan.md`): the joined rows its steps
/// give, in the loops' order, then as a `Query`: `output`, `order`, `group` and
/// `distinct` bound against the joined row.
Join {
    /// The sources in the order of the loops, the outermost first.
    steps: Vec<Step>,
    /// The groups the outer joins fill with NULLs.
    fills: Vec<Fill>,
    output: Vec<Output>,
    order: Vec<Key>,
    window: Option<Window>,
    group: Option<Group>,
    distinct: Option<Vec<Option<String>>>,
},
```

```rust
struct Step {
    source: Source,
    /// Where its columns start in the joined row, which is in the order written.
    start: usize,
    read: Reading,
    /// The conjuncts at this source that read it alone, and those that read outer
    /// ones too: whole, as a held read evaluates them.
    own: Option<Bound>,
    joining: Option<Bound>,
}

/// A group: the steps `first..=last`.
struct Fill {
    first: usize,
    last: usize,
    /// The conjuncts inside it that read none of its tables: for the outer row.
    before: Option<Bound>,
    /// The conjuncts that wait for it: for the joined row, its rows or its NULLs.
    after: Option<Bound>,
}

enum Reading {
    /// Read once and held, or past the budget read again: a scan, or constant
    /// ranges, and what they leave of `own`. The first step's, whose rows are not
    /// held.
    Held { access: Access, filter: Option<Bound> },
    /// Ranges made for each outer row, and what they leave of `own` and `joining`.
    Lookup { index: String, shape: Shape, own: Option<Bound>, joining: Option<Bound> },
}
```

The exact shapes are the build's. What is fixed: a one-table query's node and its
`Debug` form are as today; the first step is read as a one-table query's source; a
join's `Debug` form shows the order of the loops and each read; an `INSERT`'s source
is a `Node::Query` or a `Node::Join`; and no `Bound` variant is added.

**`plan/join.rs`**, new: the sources found and named; the binder made over them; each
`ON` bound; the runs and the groups; each conjunct's place for an order; then the
rest of the query as `plan/query.rs` and `plan/group.rs` do it for one table, with
the joined row's columns. `query::checked` goes there when `FROM` has more than one
source.

**`plan/choose.rs`**, new: the lengths read; the shares, the rows and the costs of
section 10; the order of each run and each step's read; and the choices a test gives
in place of them.

**`plan/query.rs`**: `check_parts` and `check_forms` as section 5 has them; `items`
and `all` over the sources; `Made`'s span for `*` one for each source.

**`plan/index.rs`**: `usable` and `pick` take the source's start and its columns, and
the outer sources' columns for an outer column's type; `Usable`'s values a constant
or an outer column; the walk's shape (`Shape`) apart from its values, with a function
that puts an outer row's values in and gives `Vec<Range>`. For values that are all
constants the result is the ranges of today, by the same code.

**`expr/bind.rs`**: `Binder` holds the sources (the name each goes by, its start and
its columns) and how many of them the part bound now sees; `column` finds a
qualifier's source, or a bare name among the sources seen; `Part::On`, which takes
no aggregate and finds no alias. An aggregate's position is still the number of
columns bound against, plus its place. `bind` itself is not touched.

**`names.rs`**: `qualifier` among several names, giving which; a bare column among
several sources' columns; a source's name against the earlier ones.

**`expr.rs`**: the positions a `Bound` reads, by a walk that does not recurse.

**`exec/join.rs`**, new: the loops of section 7, each later step held, read again or
looked up, the bytes held counted, each group's flag and its NULLs, each joined row
given to a function that can stop the read. **`exec.rs`**: a `Node::Join`'s arm;
`run_with`'s budget. **`exec/order.rs`** and **`exec/group.rs`**: the rows from a
table's read or a join's; the width of the row of NULLs from the node.

**Errors.** No new variant:

| Error | From |
| --- | --- |
| `Unsupported` | `FULL JOIN`; `a subquery in FROM` |
| `Invalid` | `two tables of one name in FROM: give one an alias`; an aggregate in an `ON` |
| `Type` | `` `ON` takes a BOOLEAN `` |
| `Name` | `NoTable` for a qualifier no source seen goes by; `NoColumn`; `Ambiguous` for a bare name two sources have |
| `Db` | A failed read of a table's length, when the plan is made |

## 16. The source

| File | Change |
| --- | --- |
| `src/sql/plan.rs` | `Node::Join`, `Step`, `Fill`, `Reading`; the choices a test gives |
| `src/sql/plan/join.rs` | New: a join planned |
| `src/sql/plan/choose.rs` | New: the lengths, the estimate, the order and the reads |
| `src/sql/plan/query.rs` | `check_parts`, `check_forms`; the items over several sources; the call into `join.rs` |
| `src/sql/plan/group.rs` | The rest of a grouped query given the sources' columns |
| `src/sql/plan/index.rs` | A source's start; an outer column as a value; the shape apart from the values |
| `src/sql/plan/write.rs` | A source query that is a join |
| `src/sql/expr/bind.rs` | The sources; `column`; `Part::On` |
| `src/sql/expr.rs` | The positions a `Bound` reads |
| `src/sql/names.rs` | A qualifier and a bare column among several sources |
| `src/sql/exec.rs`, `exec/order.rs`, `exec/group.rs` | The rows from either read; the budget |
| `src/sql/exec/join.rs` | New: the loops |
| `src/sql.rs` | The module's documentation |
| `src/sqltest.rs` | `joins` in `folders!` |

Nothing in `sqlparse`, `tables`, `collections`, `magoi`, `src/sql/params.rs`,
`src/sqltest/`, the merge or the stored formats.

## 17. Tests

**The layer** (`src/sql/tests/`), new topics:

- **`joins`**: a cross join by a comma and by `CROSS JOIN`; an inner join by `ON` and
  by a `WHERE`, the same plan; three and four tables; a table joined to itself; a
  system table joined to a system table and to a table of the partition; `*`, `t.*`
  and the result's names and types, two columns of one name among them, and the
  columns in the order written under a `Given` order that is not; an `ON` of each
  form section 5's table places; the loops' order with no `ORDER BY`, by every read;
  a later table read once (`exec::note`) and not at all when no row reaches it;
  parameters numbered through the items, the `ON`s and the `WHERE`; the refusals of
  sections 3 and 5 with their spans, and their order.
- **`join_names`**: section 4, line by line: a qualifier by the rule (quoted, another
  case), an alias hiding the stored name, two sources of one name, `Ambiguous` for a
  name two tables have, an exact spelling in one table taken over another case in a
  second, an alias as a whole sort key before an `Ambiguous` column, `Ambiguous`
  inside a key, an `ON` that names a later table, an `ON` after a comma that names
  the table before it.
- **`join_picking`**: each step's read from the plan's `Debug` form, with the reads
  `Lookups`: held by a scan, held through constant ranges, looked up; each usable
  form with an outer column; the ranks with outer columns (a unique index with a
  point on every column first); constants and outer columns in one walk; an
  expression over outer columns not usable; collations, and a written `COLLATE`;
  INTEGER against REAL; the 64 with an outer column in an `IN`; an index the handle
  cannot open; a NULL outer value reading nothing (`exec::note`); the two readings
  of `by_id` in a lookup; the same conjunct looked up from either side, as the order
  is given.
- **`outer`**: section 11: no match, several matches, a NULL in the joined column;
  a conjunct before a group, at a table of it, and waiting for it; a `WHERE` on a
  group's table; `IS NULL` on a `NOT NULL` column; a `RIGHT` join of one table, and
  of two with every column NULL at once; an inner `ON` before a `RIGHT` join; a
  comma before one; `LEFT` then `RIGHT`, `RIGHT` then `RIGHT`, `RIGHT` then `LEFT`,
  a chain of two `LEFT` joins, and an inner join after each; `count(*)` and
  `count(b.c)`; held, looked up and read again; and each case that has one against
  the rows SQLite gave (section 21), written into the test.
- **`join_order`**: the runs and the groups of each written form of section 6's
  table; `CROSS JOIN` keeping its table after those before it and no other; no table
  crossing an outer join. And the estimate, as a function given lengths: the
  opening's query starting from `users`, at its lengths and with them changed
  over; its join with no `WHERE` starting from `users` at its lengths and from
  `orders` with them changed over; a
  small table held and a large one looked up; a table predicted to be read again
  put outermost; a tie to the order written; a run of `EXACT_TABLES` and of one
  more; the share of each form. And the lengths: one `index_len` for each table and
  no row read when a join is planned, nothing read for one table, a table with no
  index, a system table.
- **`held`**, extended, or a topic beside it: the budget. At 0 every later table
  read again, at `u64::MAX` none, and at a number between the table that passes it
  read again and the one before it held; the same rows in the same order each way.
- **`join_oracle`**: on `oracle`'s tables, each also under two other names so that
  two or three can be joined, and a table joined to itself: random joins of two to
  four sources, each kind of join, `ON`s and a `WHERE` of usable conjuncts (constants
  and outer columns), others, and `model`'s random BOOLEANs over the joined columns;
  a share with a tail, a share grouped or `DISTINCT`. Against a reference written
  apart, which takes an order of the loops: plain loops over each table's rows in
  row id order, section 5's places for that order, the groups' NULLs, `model`'s
  evaluator, and for the rest `order_oracle`'s and `group_oracle`'s references. Four
  checks:
  1. A random order the runs allow, the reads `Held`, against the reference of that
     order: exactly, rows, order and errors.
  2. The same order with the reads `Lookups` and `Chosen`, at three factors and
     three budgets, against the first wherever the first runs: the same rows in the
     same order.
  3. The order `Chosen` against the order `Written`, both `Held`, wherever both run:
     the same rows, each as many times. For a statement whose result does not rest
     on the order of its rows: no `LIMIT`, and of the grouped ones those that show
     only keys, `count`, an INTEGER `sum`, `min` and `max`.
  4. Every order `Chosen`, under random lengths given, is one the runs allow.

**The layer, extended:**

- **`types`**: an `ON` for every type.
- **`picking`**, **`held`**, **`order`**: untouched in what they have, and they are
  the check that a one-table plan's `Debug` form did not move.
- **`aggregates`**, **`group`**, **`distinct`**: a grouped and a `DISTINCT` join by
  hand: the shown row a joined row, the one group over no rows NULL across both
  tables, an aggregate's position after the last table's columns.
- **`insert`**: a source query that is a join, and one that reads its own target.
- **`params`**: one `Prepared` join with two sets of values, a parameter in an `ON`.
- **`system`**: the two cases that pin a join and a second table refused, rewritten
  to run; `system.columns` joined to `system.tables` on the schema and the name.
- **`depth`**: the tallest expression the types pass as an `ON`, and as a `WHERE`
  over two tables. On 448 and 416 KiB, 10 runs of 10.

**Tests that pin the refusal today, rewritten.** By a search for `a join` and `a
second table in FROM`:

| File | Expectations |
| --- | --- |
| `sqltests/refused/query.sqltest` | 5: `a second table in FROM` 3, `a join` 2 |
| `sqltests/refused/writes.sqltest` | 1 |
| `sqltests/writes/insert.sqltest` | 1 |
| `src/sql/tests/system.rs` | 2 |

Two of them name a table that is not there (`u`), and become `NoTable`, or a case of
the order of refusals with `FULL JOIN` in the join's place. `FROM t JOIN t u ON
TRUE, t v` now runs. The cases of `sqltests/grammar/select.sqltest` that hold a join
are `@parse` alone, and stand.

**The script files.** A folder of their own, `sqltests/joins/` (assumption 14), with
its line in `folders!`; and cases in the folders whose expectations a join changes.

| File | New | What goes in it |
| --- | --- | --- |
| `joins/inner.sqltest` | Yes | Each kind of inner join, several tables, a table joined to itself, `*`, names and `Ambiguous`, a NULL in a joined column, a join on a `nocase` column and two collations refused |
| `joins/outer.sqltest` | Yes | Section 11, each line: `LEFT`, `RIGHT`, the two together, the NULLs through each form |
| `joins/order.sqltest` | Yes | `CROSS JOIN` fixing the rows' order; a join looked up and held giving the same rows; an INTEGER joined to a REAL; the zeros and a NaN joined |
| `joins/tail.sqltest` | Yes | A join with `GROUP BY`, each aggregate, `DISTINCT`, `ORDER BY`, `LIMIT` and `OFFSET` |
| `joins/system.sqltest` | Yes | The system tables joined |
| `params/params.sqltest` | No | A parameter in an `ON`, numbered in the order of the text |
| `writes/insert.sqltest` | No | A source query that is a join |
| `refused/query.sqltest`, `refused/writes.sqltest` | No | `FULL JOIN`, a subquery in a join, and their place in the order |
| `grammar/` | No | Nothing: all of it parses there already |

A case sorts its rows, or fixes the order with `CROSS JOIN`, unless the order the
planner chooses is what it is about: step 8's numbers can change that order.

**Deliberate breaks**, each made, seen to fail a named test, and put back (the file
touched after):

- A bare name two tables have taken from the first; a qualifier found by the stored
  name under an alias; an `ON` seeing a later table.
- A conjunct evaluated at the last table of the loops for every joined row; an
  inner `ON`'s conjunct on an outer table left at the join.
- Section 11's five wrong pushes, one at a time; a group's row of NULLs given beside
  its matches; a `NOT NULL` column of the row of NULLs given a value; a match that a
  waiting conjunct drops replaced by a row of NULLs.
- A NULL outer value read as a point; an answered conjunct kept in the filter (a
  count, by `exec::note`) and an unanswered one dropped; a lookup's ids left
  unsorted; the first table left `Ids::Any`.
- An outer column read from the wrong start; a source's values written at its place
  in the loops in place of its start; a usable conjunct taken on an expression over
  outer columns; the 64 counted after equal values are dropped.
- A held table read for each outer row under no budget; a table past the budget
  still held; a table read though no row reaches it.
- A table moved across an outer join; a `CROSS JOIN`'s table placed before one
  written before it; a tie given to the order not written; a length read for a
  one-table plan.
- An aggregate's position counted from the first table's columns; the one group over
  no rows NULL in the first table's columns alone.
- A `LIMIT` alone not stopping the loops; `LIMIT 0` reading a table.

## 18. Documentation

- **`docs/client/sql.md`**:
  - The opening and section 4: a new part, "Joins", before "Reading through an
    index": the kinds, the flat reading, the joined row and `*`, `LEFT` and `RIGHT
    JOIN`, that the planner chooses the order and what it chooses by, `CROSS JOIN`
    to fix one, held, looked up and read again and what each costs, the rows' order
    and that it follows the plan; the list of what is refused, and the order of
    refusals.
  - "Reading through an index": an outer column as a value, a NULL value, the read of
    a later table, the lengths a plan reads, `HOLD_BYTES`, and the promises of
    section 12.
  - Section 5.6: when a conjunct is evaluated (section 5's table), that the plan
    decides which error is raised, and what is evaluated for which rows.
  - Section 6, Names: section 4.
  - Section 7: the system tables joined, with a snippet.
  - Section 9: what is still not done (section 20's first lines). Section 10: rules
    on an `ORDER BY` wherever the order matters, on an index for the joined column,
    on a `WHERE` after an outer join, on `CROSS JOIN`, and on aliases for two tables
    of one name.
  - Every snippet run, as `.claude/rules/client-guide.md` says.
- **`docs/client/introduction.md`**, section 4 and its line "there is no join";
  **`docs/client/tables.md`**, section 10's line on joins.
- **`docs/sqltest.md`**, section 10: the folder `joins/`, and what `params/`,
  `writes/` and `refused/` hold.
- **`.claude/rules/sql.md`**: this plan among its plans; joins among what the layer
  runs; `plan/join.rs`, `plan/choose.rs` and `exec/join.rs`; the binder's sources;
  the walk's shape and values; the planner's choices and the budget, for the tests;
  the new tests; "Adding a statement" and "Adding a form of expression" where they
  name `usable`.
- **`.claude/rules/sqlparse.md`**, **`sqltest.md`** and **`client-guide.md`**: their
  lines on what `db::sql` refuses, on the folders, and on what updates `sql.md` (the
  estimate's numbers and `HOLD_BYTES` among the limits and defaults).
- **`CLAUDE.md`**: the `sql.md` line of "Three kinds of work", the lines on
  `.claude/rules/sql.md` and `sqlparse.md` under "Architecture", and "Plans not built
  yet".
- **`docs/remaining_work.md`**: sections 1, 3 and 5, and section 7's step 5.

## 19. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo
fmt`. No step makes a commit. Until step 7 the order is each run as written, and
from step 3 a later table is looked up wherever an index answers: the planner's
`Written` and `Lookups`.

1. **The sources, the names, and joins by held rows.** The binder and `names` over a
   list of sources; `check_parts`; `Node::Join`; `plan/join.rs` with section 5's
   places; `exec/join.rs` with every later source held by a scan; cross and inner
   joins of a plain query with no tail; `sqltests/joins/` and its line. Until their
   steps, `check_parts` refuses, as `Unsupported` at the second source's table,
   `LEFT JOIN` and `RIGHT JOIN` (to step 4) and `a join with DISTINCT, GROUP BY,
   ORDER BY or LIMIT` (to step 5); a select item's aggregate on a join is refused
   with the last, once `check_forms` has found it. The texts go when their steps are
   built.
   - Tests: `joins`, `join_names`; `types`; the refusals rewritten;
     `joins/inner.sqltest`.
   - Done when: the checks pass, no test of a one-table plan's `Debug` form was
     edited, and `SELECT t.name, c.name FROM system.tables t JOIN system.columns c
     ON c.table_name = t.name AND c.schema = t.schema` runs in a script file.
2. **The reference and the random test.** `join_oracle` for inner and cross joins in
   the order written: the reference written apart, and the plan with everything
   held against it. The first table through `index::pick`, and a later one held
   through constant ranges, each against the plan with no index.
   - Done when: the checks pass, and the two section 5 breaks have each failed
     `join_oracle`.
3. **Lookups.** An outer column as a value; the walk's shape apart from its values;
   `Reading::Lookup`; the reads a test gives.
   - Tests: `join_picking`; `join_oracle`'s second check at three factors.
   - Done when: the checks pass, `FROM orders o JOIN users u ON u.id = o.user_id`
     shows a lookup of the primary key and its test counts one row of `users` read
     by id for each order, and every plan `picking`, `ranges` and `oracle` make is
     as before.
4. **`LEFT` and `RIGHT` joins.** Section 11: the groups, the places of section 5 in
   full, `Fill`, held and looked up.
   - Tests: `outer`; `join_oracle` with outer joins; `joins/outer.sqltest`.
   - Done when: the checks pass, and each query of section 21's `RIGHT` runs gives
     the rows SQLite gave.
5. **The tail, aggregates and `DISTINCT` over a join.** Section 13, and an
   `INSERT`'s source.
   - Tests: the extended `aggregates`, `group`, `distinct`, `insert`, `params` and
     `system`; `join_oracle`'s shares with a tail and a grouping;
     `joins/tail.sqltest`, `joins/system.sqltest` and the cases in the other folders.
6. **The budget.** Section 8: the bytes counted, a table read again, `run_with`'s
   budget.
   - Tests: the budget's cases; `join_oracle`'s second check at three budgets.
   - Done when: the checks pass, and the plan's opening query gives the same rows in
     the same order at a budget of 0 and of `u64::MAX`.
7. **The order and the reads chosen.** Section 10 and the rest of section 6:
   `plan/choose.rs`, the lengths, the estimate, the search, `CROSS JOIN`, the order a
   test gives.
   - Tests: `join_order`; `join_oracle`'s first check on random orders, and its
     third and fourth; `joins/order.sqltest`.
   - Done when: the checks pass; the opening's join with no `WHERE` starts from
     `users` at its lengths and from `orders` with them changed over, and with its
     `WHERE` from `users` both ways; no expectation of steps 1 to
     6 changed but by a sort or a `CROSS JOIN` added to it, each listed in the
     report; and `create_plan` on one table reads nothing.
8. **The measurement.** A throwaway example, release build, a local system in the
   single shape, on the development PC and on the laptop server: what a row walked,
   a row read by its id, a search of an index and a held row tried each cost, from
   `N` rows joined to a table of `M` on its unique key, looked up and held, for `M`
   from 10 to 100,000 and `N` of 1,000 and 100,000 where a run ends in reasonable
   time; and the same join with no index, and with a table read again.
   - **A gate for you**: the report gives the times, the `SEARCH` and `TRY` they
     come to on each machine, the `M` at which the two reads cross beside the `M` at
     which the built numbers cross them, and which of the step's joins would change
     order or read under the measured numbers. You decide `SEARCH` and `TRY`;
     whether any share, `ROWS_A_VALUE`, `HOLD_BYTES` or `ROW_BYTES` moves; and
     whether statistics or the index made for a statement
     (`docs/remaining_work.md`, section 5) is planned next.
9. **The stack and the deliberate breaks.** `depth`; every break of section 17 not
   yet made.
   - Done when: the checks pass, `depth` passes on 448 and 416 KiB, and every break
     has been made and put back. If `depth` fails on 448 KiB, the step stops and
     reports what overflows before anything is changed to fit.
10. **The guide and the tidy-up.** Section 18, the guide's snippets run,
    `docs/remaining_work.md`.

## 20. Later, and not part of this plan

`docs/remaining_work.md`, section 5, has the first three as entries of their own, by
your decisions of 25 November 2026.

- **Statistics for the estimate**: how many values a column or an index's first
  columns have, a table's length where it has no index, a row's size; where they
  are kept and how they are kept current. They replace `ROWS_A_VALUE`, the shares
  and `ROW_BYTES`.
- **`FULL JOIN`**, which you want in time. Both sides keep their rows with no match:
  the loops of a `LEFT` join, and then the rows of the group's side that matched
  nothing, which needs the matched rows marked, so a table read by lookups has to
  be read once more for them.
- **An index made for a statement**: the held rows in an ordered map by the joined
  column (`aggregate::Ordered` compares as an index does), so that a join with no
  index is a search of memory for each outer row, where today it tries every pair;
  and the same map in place of lookups once they have read a share of the table.
- **A table moved across an outer join** where none of its conjuncts reads the
  group, as SQLite does.
- **An expression over outer columns as a range's value** (`u.id = o.user_id + 1`),
  which can fail for an outer row whose lookup finds nothing, so the promise of
  section 12 would need an exception. **A `LIKE` whose pattern is an outer column**
  (the functions plan, section 16).
- **Lookups kept by their values**, so that a thousand orders of one user read the
  user once.
- **A join's sort keys read in the first table's index order**, with a `LIMIT` that
  stops the loops, and the order of the loops chosen with the `ORDER BY` in mind.
- **An outer join made an inner one** where the `WHERE` refuses its NULLs, which
  would also free its tables to be ordered.
- **A held table of the columns the query names alone**, with a read of chosen
  columns (the expressions plan, section 18), so that a large value nothing names is
  not read or counted.
- **A read of an index alone**, where its columns are all a source gives.
- **A join through the order of two indexes**, merged, with no search for each row.
- **A way to see a plan from SQL**, and **`@plan` in the script files**; **a
  scenario in the load tool**.
- **Subqueries** (step 6 of the order): a correlated subquery's outer columns come
  through the list of sources, and `IN (SELECT ...)` reads through an index with the
  values put into a shape when the plan runs.
- **`UPDATE ... FROM` and `DELETE ... USING`**, `USING`, `NATURAL` and parenthesised
  joins: the grammar's first. **`IS NOT DISTINCT FROM`**, for a join that takes two
  NULLs as equal, the same.

## 21. What I checked

**Read:** `CLAUDE.md`; `docs/remaining_work.md`, its opening and sections 1 to 3 and
7; `.claude/rules/sql.md`, `tables.md` and `client-guide.md`;
`docs/sql-aggregates-plan.md`, its opening, sections 1 to 4 and 12 to 21 and its
assumptions; `docs/sqlparse.md`'s grammar and the lines a search for `JOIN` showed;
`src/sql/plan.rs`, `plan/query.rs`, `plan/group.rs`, `plan/index.rs`,
`plan/order.rs`, `exec.rs`, `exec/order.rs`, `exec/group.rs`, `names.rs` and
`expr/bind.rs`, whole; in `sqlparse/src/ast.rs`, `Query`, `Select`, `FromItem`,
`TableRef`, `Join` and `JoinKind`; the signatures of `tables::Tx`'s `table`, `rows`,
`get`, `index_range`, `index_range_rev` and `index_len`; the order-and-limit plan's
step 4 and its gate. For the rewrite: `src/sql.rs`'s `prepare`, `create_plan` and
`execute` (a plan is made with the transaction and the parameters, by `execute`
too, each time a statement runs); `index::Rank`; `exec::by_id` and `WALK_FACTOR`;
the opening of `src/sql/system.rs` and the signature of `SystemTable::rows`;
`folders!` in `src/sqltest.rs`.

**Run:** searches for `join` and `second table in FROM` in `docs/`, `.claude/rules/`,
`src/sql/`, `src/sqltest/` and `sqltests/` (section 17's table, each file's
expectations counted by hand; `docs/client/sql.md` lines 205 and 1297,
`introduction.md` line 531 and `tables.md` line 563 are the ones to rewrite); a
search of `src/model/tables/` for a count of a table's rows, which found
`index_len` and nothing for a table with no index. `git log -1 --format=%h` gave
`82cd48f`. Nothing was compiled.

**Run against SQLite** (3.50.4, through Python's `sqlite3`, 25 November 2026; three
tables `a`, `b` and `c` of a few rows; the scripts are not in the repository):

- **Two tables of one name**: `FROM a, a` and `FROM a x JOIN b x` are accepted until
  a name is used: `SELECT count(*) FROM a, a` gave 9 and `SELECT 1 FROM a x JOIN b x
  ON 1 = 1` ran, and `SELECT *`, `a.id` and `id` each gave `ambiguous column name`.
- **A name two tables have**: `ambiguous column name`, in a select item, an `ON`, a
  `GROUP BY` and a `HAVING`; and for `name` against `Name`, since SQLite's names
  have no case. `SELECT a.id, b.id ... ORDER BY id` is ambiguous too. With `a.id AS
  id`, `ORDER BY id` sorts by the alias, and `ORDER BY id + 0`, `GROUP BY id` and
  `HAVING id > 0` are ambiguous.
- **A table under an alias**: `SELECT a.id FROM a AS t` is `no such column`.
- **An `ON` naming a table to its right**: accepted, for an inner join and for a
  `LEFT` join (`FROM a JOIN b ON c.b_id = b.id JOIN c ON b.a_id = a.id`).
- **An `ON` after a comma naming the table before it**: accepted, and for a `LEFT`
  join it gave the flat reading's rows (`FROM a, b LEFT JOIN c ON c.b_id = b.id AND
  a.id = 1`: `c` matched for `a.id = 1` alone, NULLs for the other rows of `a`).
- **`*`**: the tables' columns in the order written; `b.*, a.*` in the order asked.
  Two result columns named `id`.
- **`LEFT JOIN`**: NULLs for no match; an `ON` conjunct on the left table keeps
  every left row; a `WHERE` on the right table drops the rows of NULLs; `WHERE b.id
  IS NULL` keeps them alone; `ON 1 = 0` and `ON NULL` give every left row with
  NULLs; two `LEFT` joins in a chain, and a `LEFT` then an inner join; `count(*)` 1
  and `count(b.id)` 0 for a row with no match.
- **A NULL in a joined column** matches nothing.
- **An aggregate in an `ON`**: `misuse of aggregate function`.
- **`SELECT DISTINCT a.name ... ORDER BY b.y`**: accepted.
- **`FULL` joins** run. `JOIN` with no `ON`, and `CROSS JOIN` with one, are accepted,
  which this dialect's grammar refuses.

And for the rewrite, on `a (id, x)` of 3 rows, `b (id, a_id, y)` of 4 and `c (id,
b_id, z)` of 4, two rows of `c` matching no row of `b`:

- **`a RIGHT JOIN b ON b.a_id = a.id`**: every row of `b`, `a`'s columns first and
  NULL for the row of `b` with no match; `count(*)` 4 and `count(a.id)` 3.
- **`a JOIN b ON b.a_id = a.id RIGHT JOIN c ON c.b_id = b.id`**: every row of `c`,
  with NULLs for `a` and `b` both where it matched nothing.
- **An inner `ON` before a `RIGHT` join**: with `AND a.x = 20` in the first `ON`,
  the row of `c` whose match has another `x` came back with NULLs, not dropped:
  section 11's fourth push.
- **A `RIGHT` join's `ON` on its own table** (`AND c.z = 8`): every row of `c` kept,
  the others with NULLs. **A `WHERE` on the group** (`WHERE a.x = 10`) dropped the
  rows of NULLs, and `WHERE a.id IS NULL` kept them alone.
- **`a LEFT JOIN b ON ... AND b.y > 100 RIGHT JOIN c ON c.z = 9`**: the one row of
  `c` with `z = 9` joined to every row of `a`, each with its match in `b` or NULLs;
  the other rows of `c` with NULLs for both.
- **`a RIGHT JOIN b ON ... RIGHT JOIN c ON ...`**, then with an inner and a `LEFT`
  join after the first: the rows section 11 gives.
- **`FROM a, b RIGHT JOIN c ON c.b_id = b.id`**: 8 rows, NULLs for `a` and `b` on the
  rows of `c` with no match: the flat reading, where the grammar's has 12. `FROM a
  CROSS JOIN b RIGHT JOIN c ...` gave the same.
- **The order of the tables**, by `EXPLAIN QUERY PLAN`: `FROM a JOIN b ON b.a_id =
  a.id` and `FROM a, b WHERE ...` showed `SCAN b` then `SEARCH a USING INTEGER
  PRIMARY KEY`, and gave their rows in `b`'s order. `FROM a CROSS JOIN b` showed
  `SCAN a` then `SEARCH b USING AUTOMATIC COVERING INDEX (a_id=?)`: the order held,
  and the index made for a statement of assumption 11. `FROM a CROSS JOIN b JOIN c
  ON ... WHERE ... AND c.id = 2` started from `c`: a `CROSS JOIN` fixes its two
  sides and not what is written after it. `FROM a, b, c` with `c.id = 2` started
  from `c`.
- **Across an outer join**: `FROM a LEFT JOIN c ON c.b_id = a.id JOIN b ON b.a_id =
  a.id` showed `SCAN b` first: SQLite moved `b` before `a`, across the `LEFT` join.
  This plan does not (assumption 19).

**Not checked:**

- **What other databases do, SQLite aside**, none of it looked up. From memory:
  PostgreSQL refuses two tables of one name in `FROM`, an `ON` that names a later
  table, and an `ON` after a comma that names the table before it, and reads a
  comma as binding more loosely than a `JOIN`, which is the grammar's nesting of
  section 3.
- **Every number of section 10.** The shares, `ROWS_A_VALUE`, `UNCOUNTED_ROWS`,
  `SEARCH`, `TRY`, `ROW_BYTES`, `HOLD_BYTES` and `EXACT_TABLES` are mine, chosen to
  be plain. I ran no join through them but the opening's, by hand. With its
  `WHERE`, `users` first costs some 1,760 rows walked and `orders` first more than
  100,000; with the lengths changed over, some 162 against 17,000, so the constant
  on `users` starts the loops there either way. With no `WHERE`: 161,000 from
  `users` against 1.7 million, and with the lengths changed over 116,000 against
  17,000 from `orders`. Step 8 measures two of the numbers.
- **That the least cost of each subset of a run is the least cost of the run.** The
  rows that reach a table are the same by any order of the tables before it, but
  for the cap of one row a range of a unique index, so it is close to exact and not
  exact.
- **What one read of a table's length costs**: `Tx::index_len`, by its body, is the
  length of the index's list. **And what it does for an index the handle cannot
  open**: it goes through `index_in` with the handle's collations, so the planner
  asks only of an index it would let a query read.
- **That the planner has the schemas in hand** to count a system table's rows where
  it counts them, with no read it does not already make.
- **That several reads of `Tx::rows` can be open at once**, which a table read
  again inside another needs: by its signature it takes `&self`.
- **That `walk` splits cleanly into a shape and its values.** I read it: the points
  conjunct taken, the conjuncts answered and what `gives` returns for an operator
  each depend on the conjunct's form alone, a NULL constant aside (not usable today;
  a NULL outer value reads nothing instead). The limit of 64 is the one place the
  values decide the shape, and section 9 counts before they are known.
- **How the binder best holds the sources**, and what `column` then adds to its
  frame. `bind` is not touched; step 9 measures.
- **How `exec/order.rs` and `exec/group.rs` best take rows from either read.** Both
  call `read` with a function for each row today; `order::rows`' index path is a
  one-table query's alone.
- **The joined row made without copying a held row's values for each outer row.**
  `eval` takes one slice, so a held row's values are written into the buffer; a large
  TEXT value is then copied for each pair it is tried in, unless the build moves it
  in and out.
- **`src/sql/tests/oracle.rs`, `model.rs`, `order_oracle.rs` and `group_oracle.rs`**,
  past `.claude/rules/sql.md`'s account of them: how `join_oracle` takes their
  tables, generator and references is the build's to find.
- **`plan/write.rs`**, for what an `INSERT`'s source needs of a second kind of node:
  `.claude/rules/sql.md` says it reads the query's `output` and its spans.
- **`docs/client/sql.md`'s text**, past its headings and the lines the search showed.
- **`docs/sqltest.md`**, past its headings: that a script's setup takes several
  tables is from the files there, which do.

## Assumptions

**Decided by you, 25 November 2026.** The first sixteen are the plan's first
assumptions, in their order; 17 to 19 are questions your answer to the first raised.
"As planned" is the choice the plan already had.

1. **The planner chooses the order of the tables.** Your decision, as SQLite does.
   The plan had the order written.
2. **An `ON` sees the tables written before it and its own.** As planned. SQLite
   lets an `ON` name a table to its right.
3. **`FROM` is a flat list: an `ON` after a comma sees the tables before the
   comma.** As planned, and as SQLite ran it.
4. **A bare name is found among all the tables by the rule of names**: an exact
   spelling in one table is taken over another case in a second. As planned. SQLite
   calls any two `Ambiguous`.
5. **Two tables that go by one name are refused when the plan is made.** As planned.
   SQLite accepts them until a name is used.
6. **`RIGHT JOIN` runs; `FULL JOIN` stays refused.** Your decision: `RIGHT` is in
   this plan, and `FULL` is wanted in time and entered in `docs/remaining_work.md`.
   The plan had both refused.
7. **A conjunct is evaluated at the last table it reads**, in the order of the
   loops, and the reference follows the same rule. As planned, restated for a chosen
   order: which error is raised follows the plan.
8. **A join's rows come in the order of the loops**, each table by row id: every
   index read in a join is `Ids::Sorted`. Your decision, over the order written kept
   by a sort, and over no fixed order.
9. **A range's value from an outer row is a bare column.** As planned.
10. **Held or looked up by the estimate**, with numbers built to favour a lookup and
    decided at step 8's gate. Your decision. The plan had one number, `HOLD_ROWS`.
11. **No index is made for a statement**: a join with no index for its column tries
    every pair. As planned; the limit and what would lift it are entered in
    `docs/remaining_work.md`, by your decision.
12. **No index is read in the order of a join's sort keys.** As planned.
13. **A held table is held up to a budget of bytes**, counted when the statement
    runs and predicted when it is planned; past it the table is read again for each
    outer row. Your decision. The plan had it held whole.
14. **A new folder of script files, `sqltests/joins/`.** Your decision. The plan had
    new files in `select/` and `index/`.
15. **No limit on the number of tables in `FROM`.** As planned; the search for an
    order is exact up to a number of tables and greedy past it.
16. **An aggregate in an `ON` is `Invalid` with the text an aggregate in a `GROUP BY`
    has**, `an aggregate function outside a select item, HAVING and ORDER BY`. As
    planned.
17. **The planner weighs one order against another by the tables' lengths**, read
    when the plan is made. Your decision, over a rule from the statement and the
    indexes alone; statistics for better estimates are entered in
    `docs/remaining_work.md`.
18. **`CROSS JOIN` holds the order written**: its table is never moved before the
    tables written before it. Your decision, as SQLite does.
19. **No table crosses an outer join.** Your decision. The question said SQLite
    documents this, which was from memory and not looked up; SQLite, run, crossed
    one.

**Brought by those decisions, and confirmed by you as written, 25 November 2026.**
Each was mine, and was put to you with its other choices, which are kept here.

20. **A comma before a `RIGHT JOIN` is a join like any other**: `FROM a, b RIGHT JOIN
    c ON ...` fills `a` and `b` both with NULLs, as SQLite gave. It follows from 3
    and 6 together, but the question on 3 said the two readings give the same rows,
    which is no longer so. *Other choice:* the grammar's nesting for a `RIGHT` join
    after a comma, `a` never NULL, and then an `ON` after a comma that names the
    table before it refused for a `RIGHT` join.
21. **A table with no index is taken to have 1,000 rows** (`UNCOUNTED_ROWS`), since
    `tables` has a length only through an index. *Other choice:* a length kept by
    `tables` for every table, which is a stored format and a call new in `tables`,
    and is entered with the statistics.
22. **The shares of section 10's table, and ten rows to a value** (`ROWS_A_VALUE`).
    *Other choice:* other numbers. None is measured, and none can be without
    statistics.
23. **`BY_ID` is `WALK_FACTOR`; `SEARCH` is built at 0 and `TRY` at 1**, until step
    8. *Other choice:* numbers from the order-and-limit plan's measurement set now.
24. **`HOLD_BYTES` is 64 MiB for a statement's held tables together, and the
    prediction takes 128 bytes a row** (`ROW_BYTES`). The budget does not count a
    lookup's rows, the tail's or the result. *Other choices:* another size; a budget
    for each table; a budget that takes in all a statement holds.
25. **A run of up to eight tables is ordered exactly** (`EXACT_TABLES`), a longer one
    greedily. *Other choice:* another number; eight is 2,048 reads of the estimate
    at most.
26. **Each run is ordered for its own cost**, in the order of the loops. *Other
    choice:* every run's order chosen together, which multiplies the search.
27. **The plan follows the tables' lengths, so everything that follows the plan can
    change as a table grows**: the order of rows with no `ORDER BY`, the rows a
    `LIMIT` alone takes, a group's shown row, a tie, and which error is raised. It
    follows from 1, 8 and 17, but the question on 8 called the order "fixed for a
    statement and a schema", which 17 made untrue. *Other choices:* the order chosen
    from the statement and the indexes alone (the other answer to 17); or the result
    sorted to the order written wherever it differs (the other answer to 8).
28. **Nothing outside the crate can give the planner an order or a read**, and a
    plan's `Debug` form is the one way to see what it chose. `CROSS JOIN` is the way
    to fix an order from SQL. *Other choice:* a statement that shows a plan, which
    is the grammar's first.

## Implementation notes

Built on 25 November 2026 on `82cd48f`, with the plan's own working-tree changes to
`CLAUDE.md`, `.claude/rules/sql.md` and `docs/remaining_work.md`. Nothing was committed.

**How it was built.** The code of steps 1 to 7 was written as one piece, since every
step rests on the same three structures (the binder's sources, the conjuncts' places,
the loops of `exec/join.rs`), and the planner chose the order and the reads from the
first run of a test; the tests were then added step by step, each step's topic run as it
was written, and the whole suite, clippy and `cargo fmt` once all seven were in. So the
temporary refusals of step 1 (`LEFT JOIN`, `RIGHT JOIN`, and `a join with DISTINCT,
GROUP BY, ORDER BY or LIMIT`) were never added, and no expectation of steps 1 to 6 was
written under the order written and then changed by step 7: each was written under the
planner's choices, sorted, pinned as a set, or fixed by `CROSS JOIN` where the order is
not what the case is about.

**Step 1: the sources, the names, and joins by held rows.**
- `expr/bind.rs`: `Scope` (the name a source goes by, its start, its width); `Binder`
  holds the sources and how many the part bound now sees (`see`); `Binder::new` is one
  source, as before, and `Binder::joined` several; `Part::On` takes no aggregate and
  finds no alias. `column` calls `position`, a function of its own and
  `#[inline(never)]`, so that `column`'s frame is as it was: a qualifier by
  `names::qualifier` among the names the sources it sees go by, then the column among
  that source's columns; a bare name by `names::column_among` over the columns of the
  sources it sees. `without_columns` keeps the names with no columns, so that `LIMIT t.a`
  is still `NoColumn`, not `NoTable`. An aggregate's position is still the number of
  columns bound against, now the joined row's.
- `names.rs`: `column_among` (two columns spelled as written `Ambiguous`, which in one
  table cannot happen, so that for one source it is `column`), and `qualifier` giving
  which source.
- `plan/query.rs`: `flat` (FROM as the flat list, a `FULL` join `None`); `check_parts`
  over it (each source's table, then its kind); `check_forms` walks each `ON` in
  `Place::Elsewhere` after the select items; `sources` (every table from left to right,
  then two sources of one name by `names::taken`, `Invalid` at the alias or the name);
  `checked_with_spans`, which sends several sources to `plan/join.rs`; `items` and `all`
  over a list of `Star`s (a source as `*` reads it), a column item named by the column
  its bound value is, so that a qualified one takes its own source's stored name.
- `Made` records each result column's span, `None` for `*`'s, and `write.rs`'s
  `output_spans`, which divided `*`'s columns evenly among the wildcard items, is gone:
  with `b.*, s.*` of different widths it would have put a type error at the wrong item
  (`insert::a_source_query_that_is_a_join`).
- `plan.rs`: `Node::Join`, `Step`, `Reading`, `Fill`, and `Choices` with `LoopOrder`
  and `Reads`; `plan_with`, and `sql::create_plan_with` under `cfg(test)`.
  `Node::output`, for an `INSERT`'s source of either kind.
- Tests: `joins`, `join_names`, `types::an_on_for_every_type`; `system`'s two cases
  rewritten (a `FULL JOIN` refused; the comma and `JOIN ... ON 1 = 1` of two system
  tables run, and `system.columns` joined to `system.tables` on the schema and the name);
  `refused/query.sqltest` (its five, a `FULL JOIN` or a subquery in a join in each
  place, the parts before the names), `refused/writes.sqltest` (its one, with the target
  `nope` so that the source's part comes first) and `writes/insert.sqltest` (its one,
  now `Ambiguous` for `name`, and the same statement qualified, which runs).
  `joins/inner.sqltest`, and `the-system-tables-joined` there runs the step's statement.
  No test of a one-table plan's `Debug` form was edited.

**Step 2: the reference and the random test** (`join_oracle`). Three tables with
`oracle`'s indexes, their names made the table's (an index's name is the database's),
and one with none, each of 6 of `model`'s rows; 500 random joins of two to four
sources, each aliased so that a table joins itself; each kind of join; conjuncts of an
outer column (a column against the same column of another source, an INTEGER against a
REAL, a `BETWEEN` and an `IN` with an outer column among their values, an expression over
one, the two TEXT columns made to agree by a `COLLATE`), `oracle`'s conjuncts with
constants, and `model`'s random BOOLEANs, their columns spread over the sources seen;
the conjuncts split at their top `AND` as the parser merges them. `model` gained
`K::Field` (a column of a source: its text, its place in the joined row, its column of
`COLUMNS`) and `E::visit`, `qualify`, `rename`, `conjuncts` and `fields`.
- The reference works out each conjunct's place again (section 5), apart from
  `plan/join.rs`, and runs plain loops that recurse, every later table held whole at the
  first outer row that reaches it, the groups by section 11.
- **For the tail it departs from the plan**: in place of `order_oracle`'s and
  `group_oracle`'s references, which are written over `model`'s one table, it runs the
  same tail on a table of the joined rows in the loops' order (`jr<n>`, made, read and
  dropped), the one-table layer that those oracles hold to their references; the join's
  text and the table's are written so that every span is the same (a field `s0.i` is the
  column `s0_i`, and the table's `FROM` padded to the join's `FROM` and `WHERE`). Where
  the loops run, the join is held to it exactly; where they fail, a query with no tail to
  the first output that fails before the loops' error, else that error (with no tail a
  join's outputs are made as each row comes, as for one table, which `exec.rs` does); a
  `LIMIT` alone to the loops' error; any other tail to an error the loops or the tail's
  expressions raise for the rows the loops gave first.
- The four checks of section 17, and a fifth: where nothing fails, the rows against
  `FROM` folded from left to right and then the `WHERE`, as a set, which rests on no
  place. The run: 472 of 500 ran, 3,365 rows; 28 failed; 579 plans with a lookup and 331
  with a group; 8,496 runs of check 2; 210 of check 3 and 209 folds; 152 grouped or
  `DISTINCT`, 150 with another tail; each kind of join over 100 times.
- The first table through `index::pick` and a later one held through constant ranges
  are among check 2's reads (`Lookups` and `Chosen` hold a table through an index of its
  own conjuncts wherever no outer column is answered). Section 5's two breaks were made at
  step 9.

**Step 3: lookups.** `plan/index.rs`: `usable_at` and `pick_at`, a table's columns
starting at `start` in the row the conjuncts read (`usable` and `pick` are the first at
0, unchanged); `Operand`, `Form` and `Template`, a usable conjunct before an outer row's
values are in (`Form::Gives` for one whose values are constants, made by `usable_at`, so
that it is exactly what one table makes); `template` (a comparison, a `BETWEEN` or an
`IN` with a bare column of another source as a value, in the column's order; a NULL
constant leaves it not usable, an `IN`'s NULL constant is left out); `Shape` and `shape`,
the walk's choices over the forms alone, a column's points counted after equal ones are
dropped where all are constants and by its values where one is an outer column; `Looked`
and `look_up`, the best index by `Rank` over the own and joining conjuncts together;
`ranges_for`, which puts an outer row's values in (`instantiate`: a NULL in a comparison
or a `BETWEEN` reads nothing, an `IN`'s NULL is dropped) and runs today's `walk` and
`ranges` over the templates taken, so that the values are cut, sorted and kept once by
the same code; the walk cannot stop at the 64, since the shape counted no fewer. The
step's statement: `join_picking::a_null_outer_value_and_the_two_reads` plans `FROM
orders o JOIN users u ON u.id = o.user_id` as a lookup of `users_pkey` and counts one
row of `users` read by id for each of the five orders. `picking`, `ranges` and `oracle`
pass unchanged.

**Step 4: `LEFT` and `RIGHT` joins.** `plan/join.rs` (`Layout`, `Segment`, `Group`,
`Layout::inside`, `places`, `Fill`) and `exec/join.rs` (a flag a group, set before its
waiting conjuncts are evaluated; the row of NULLs given once from a frame of its own,
the waiting conjuncts of the group and of each group around it that ends where it does,
the inner first). The `outer` test holds 29 statements to the rows SQLite 3.50.4 gave on
the tables of section 21 (`a` 3 rows, `b` 4, `c` 4, two of `c` matching nothing), run
here through Python's `sqlite3` and written into the test by a script, as a set: every
case of section 21, including the 8 rows of `FROM a, b RIGHT JOIN c` and the `RIGHT`
runs; each in every order its layout allows, held, looked up and with the reads chosen,
at budgets of 0 and of `HOLD_BYTES`. `joins/outer.sqltest` has 26 of them, blessed and
each row read against SQLite's.

**Step 5: the tail, aggregates and `DISTINCT` over a join.** `plan/group.rs`'s
`tail`, the keys, the `HAVING`, the sort keys and the window apart from the read, which
`planned` (one source) and `plan/join.rs` both call. `exec.rs`: `Input` (a source, its
access and its filter; or a join's steps and fills) and `input_rows`, which
`exec/group.rs` takes in place of `read` and from which it makes the one group over no
rows the joined row's width of NULLs; `order::joined`, a join's rows with a tail (`LIMIT
0` reads nothing, a `LIMIT` alone stops the loops, keys through `Held`). Tests:
`aggregates::aggregates_over_a_join` (an aggregate at `Column(5)` after `a`'s 2 columns
and `b`'s 3), `group::a_grouping_over_a_join`, `distinct::distinct_over_a_join`,
`insert::a_source_query_that_is_a_join`, `params::a_join_with_two_sets_of_values`;
`joins/tail.sqltest`, `joins/system.sqltest`, and tests in `params/params.sqltest` and
`writes/insert.sqltest`.

**Step 6: the budget.** `exec::HOLD_BYTES`, 64 MiB; `exec::join::held_bytes`, a value
`size_of::<Value>()` bytes and a TEXT or a BLOB its bytes besides; a table past what is
left drops what it kept and is read again (`Held::Again`), the bytes of the tables held
before it kept. **`exec::run_with` keeps its signature** (26 callers in the tests) and
`run_held(tx, plan, factor, budget)` is new beside it, where the plan had the budget
added to `run_with`. Tests: `join_budget` (0, `u64::MAX`, `b`'s bytes exactly and one
byte fewer, by `exec::note`; a lookup's rows not counted; the opening's query at both
budgets in both orders with every read).

**Step 7: the order and the reads chosen.** `plan/choose.rs`: `lengths`
(`exec::note::length` counts each `index_len` for the tests), `Problem` (each
conjunct's share, and whether it is placed at a table, which is the same for every order
the layout allows), `step` (a table's cost at its place, the rows it gives, and whether
it is looked up), `costed`, `reads`, `order` (each segment in the order of the loops; a
run by `exact` over its subsets, the least cost kept for each and of equal costs the
order first in the order written, or by `greedy` past `EXACT_TABLES`); costs in `f64`.
The estimate reads nothing. Tests: `join_order` (section 6's table of layouts and
`allows`; the opening's query: with its `WHERE` from `users` at its lengths and changed
over, and with none from `users` and from `orders` changed over, `orders` and then
`users` looked up; a small table held and a large one looked up; a table predicted to be
read again put outermost; ties to the order written; runs of `EXACT_TABLES` and of one
more; each share of section 10's table through `choose::share_of`; one length for each
table with an index, none for a table with none or a system table, none for one table
and none when the order and the reads are given); `join_oracle`'s checks 3 and 4;
`joins/order.sqltest`. Two of the cases the step's tests first had did not hold, and
were the estimate's and not the build's: with `SEARCH` 0 and `TRY` 1, two tables held
one after the other cost the same in either order (a scan of each and `TRY` for each pair),
so that a table of fewer rows is not put first by itself, and a tie goes to the order
written; and `FROM a CROSS JOIN b JOIN c ON ... AND c.id = 2` ties `c` first with `a`
first, so the case that shows `c` starting the loops adds `WHERE a.id = c.id`, a lookup
of `a`. And `create_plan` on one table reads nothing (`join_order::the_lengths_a_plan_reads`).

**Step 8: the measurement, and the gate.** A throwaway example (`examples/join_measure.rs`,
deleted from the repository after the runs; a copy stays on the laptop server, in
`~/db_work/db-joins/examples/`), release build, a local system in the single shape, on the
development PC and on the laptop server (`~/db_work/db-joins`, a fresh copy; its output in
`~/db_work/results/join_measure.txt`). Tables `m<M>` of `M` rows on
their primary key, `x<M>` the same rows with no index, and `o<N>_<M>` of `N` rows whose `k` is a
key of `m<M>`, spread; each join `CROSS JOIN`ed so that `o` is outside. Looked up: `WHERE m.id =
o.k`; held: `WHERE m.id = o.k + 0`, which no lookup takes (each pair evaluates the `+ 0` too);
no index: `x`. Nothing outside the crate can choose a read, so the reads were made by the
statements, and each plan's read printed beside its time. The best of three runs (one past
10^7 pairs; none past 2 × 10^8). The unit costs on `m100000`:

| | Dev PC | Laptop server |
| --- | --- | --- |
| A row walked (`Tx::rows`) | 206 ns | 275 ns |
| A row read by its id (`Tx::get`) | 11.6 µs, 56 rows walked | 20.1 µs, 73 rows walked |
| A search of the index for one key (`Tx::index_range`) | 15.2 µs, 74 rows walked | 30.2 µs, 110 rows walked |

The joins, in seconds, and on the server what a lookup cost for each outer row and what a held
row tried cost, in rows walked (the dev PC's in brackets):

| N | M | Looked up | Held | No index | A lookup | A held row tried |
| --- | --- | --- | --- | --- | --- | --- |
| 1,000 | 10 | 0.020 (0.011) | 0.0014 (0.0010) | 0.0013 | 70 (51) | 0.40 (0.38) |
| 100,000 | 10 | 1.92 (1.20) | 0.13 (0.10) | 0.12 | 69 (57) | 0.38 (0.38) |
| 1,000 | 100 | 0.018 (0.012) | 0.0088 (0.0070) | 0.0078 | 64 (56) | 0.31 (0.33) |
| 100,000 | 100 | 1.85 (1.08) | 0.85 (0.64) | 0.77 | 66 (52) | 0.30 (0.30) |
| 1,000 | 1,000 | 0.024 (0.013) | 0.082 (0.058) | 0.073 | 87 (63) | 0.30 (0.28) |
| 100,000 | 1,000 | 2.36 (1.35) | 8.16 (6.29) | 7.29 | 85 (65) | 0.30 (0.30) |
| 1,000 | 10,000 | 0.034 (0.022) | 0.80 (0.66) | 0.73 | 123 (108) | 0.29 (0.32) |
| 100,000 | 10,000 | 3.33 (2.53) | - | - | 120 (122) | - |
| 1,000 | 100,000 | 0.055 (0.035) | 8.27 (7.48) | 7.60 | 198 (170) | 0.30 (0.36) |
| 100,000 | 100,000 | 5.60 (3.10) | - | - | 203 (149) | - |

A table past the budget, 250,000 rows of 240 bytes inline (`w`), read again for each of 4 outer
rows: 2.9 s on the server (2.5 on the PC), 2,326 ns a row walked and tried, against 2,245 for a
scan of `w` alone: a table read again costs its scan for each outer row, as section 10 has it.

For the gate (the user's):
- **`TRY`, a held row tried, measured about 0.3 rows walked** on both machines and at every
  `M`; built at 1. **`SEARCH`, a search, about 110 rows walked on the server** and 74 on the PC
  on a table of 100,000 rows, less on small ones (the lookup of a key in a table of 10 rows,
  search and row together, is some 65 to 70); built at 0. And a row read by its id measured 73
  rows walked on the server (56 on the PC), where `BY_ID` is `WALK_FACTOR`, 16, the user's
  decision at the order-and-limit plan's gate, which this step does not reopen.
- **Where the two reads cross**: measured, between `M` = 100 and 1,000 on both machines (a
  lookup some 65 to 90 rows walked an outer row against a held table's 0.3 `M`: about `M` =
  230 on the server, 200 on the PC). Under the built numbers they never cross: a lookup's cost,
  `min(BY_ID × rows, M)` an outer row with `SEARCH` 0, is never more than a held table's `TRY ×
  M`, so every join an index answers is looked up, and the joins of `M` = 10 and 100 were looked
  up at 14 and 2 times the cost of holding (the server's 1.92 s against 0.13).
- **What would change under the measured numbers**: with `SEARCH` at 100 (or 70) and `TRY` at
  0.3, set for a run and put back, the step's joins of `M` = 10 and 100 are held and the rest
  looked up, at both `N`, as the times say they should be; and no expectation of the tests
  changes (`join_order`, `join_budget`, `joins`, `outer`, `join_oracle` and `sqltests/joins/`
  pass under both).
- **The rest is the user's** too: whether a share, `ROWS_A_VALUE`, `HOLD_BYTES` or `ROW_BYTES`
  moves (nothing here measured them; and the estimate predicts a table read again from its own
  rows alone, as section 10 has it, where the executor charges every held table to one budget,
  so a second table of 40 MiB after a first is read again where it was priced as held), and whether statistics or the index made for a statement
  (`docs/remaining_work.md`, section 5) is planned next: the join with no index on `M` =
  100,000 took 7.6 s for 1,000 outer rows where the lookup took 0.05.

**The user's decision at the gate**, 26 November 2026: `SEARCH` 100 and `TRY` 0.3, the measured
numbers, in place of the built 0 and 1. The rest of the gate's questions were not taken up, and
stay as built. With them the whole suite passes unchanged (`cargo test`, 1,049 tests); the
step's joins of `M` = 10 and 100 are now held, as the times say they should be, and the rest
looked up. `plan/choose.rs`'s two constants, `docs/client/sql.md` ("A later table is looked up or
held"), `.claude/rules/sql.md`, `CLAUDE.md` and `docs/remaining_work.md` say so.

**Step 9: the stack and the deliberate breaks.** `depth` gained seven shapes: as an `ON`, a
chain of 127 `BETWEEN`, `NOT` nested 63 deep, a chain of 126 `+`, unary `-` nested 62 deep in a
`LEFT` join's; as a `WHERE` over two tables, a chain of 127 `=` and of 127 `BETWEEN`, and a chain
of 126 `+` that waits for a `RIGHT` join's group; each counts its rows, since the writes before
it add rows to `t`. On 448 and on 416 KiB, 10 runs each pass (25 November 2026). Every break of
section 17 was made, seen to fail the test named, and put back, the file touched after, by a
script (each break a replacement in the source, the test run, the file written back): 33 breaks,
each failing as wanted.
- A bare name two tables have taken from the first; a qualifier found by the stored name under
  an alias; an `ON` seeing a later table: `join_names`.
- A conjunct evaluated at the last table of the loops; an inner `ON`'s conjunct on an outer table
  left at its join's table: `join_oracle` (the errors of check 1).
- Section 11's five pushes, a group's row of NULLs beside its matches, a `NOT NULL` column of the
  row of NULLs given a value, and a match a waiting conjunct drops replaced by a row of NULLs:
  `outer` (`each_case_against_sqlite`, and `the_row_of_nulls_keeps_its_place` and
  `a_dropped_match_and_a_group_never_read` for three of them).
- A NULL outer value read as a point, an answered conjunct kept in the filter (in the plan's
  read: `the_rank_and_one_walk`), an outer column read from the wrong start, the 64 counted after
  equal values are dropped: `join_picking`. An unanswered conjunct dropped, a lookup's ids left
  unsorted, a usable conjunct taken on an expression over outer columns: `join_oracle`. The first
  table left `Ids::Any`: `joins::every_index_read_is_sorted`, added for it, after **the executor
  was made to follow the plan's `Ids`** (it had sorted every read's ids whatever the plan said, so
  that the break could not be seen): a read of a join sorts its ids for `Ids::Sorted` and for a
  walk, as `exec::read_index` does.
- A source's values written at its place in the loops: `joins` (ten of its tests).
- A held table read for each outer row under no budget, and a table read though no row reaches
  it: `joins::a_later_table_is_read_once_and_not_when_no_row_reaches_it`; a table past the budget
  still held: `join_budget`.
- A table moved across an outer join, a tie given to the order not written, a length read for a
  one-table plan: `join_order`; a `CROSS JOIN`'s table placed before one written before it:
  `join_oracle`'s check 4 (`join_order`'s case of it ties the two orders under the built numbers,
  so the order written is kept either way).
- An aggregate's position counted from the first table's columns, and the one group over no rows
  NULL in the first table's columns alone: `aggregates::aggregates_over_a_join`.
- A `LIMIT` alone not stopping the loops, and `LIMIT 0` reading a table:
  `joins::a_limit_stops_the_loops`, added for them.

**Step 10: the guide and the tidy-up.** `docs/client/sql.md`: the opening, section 1, section
4's statement and table, its refusals and their order, a part "Joins" before "Reading through an
index" (the kinds, the flat reading, the joined row, names, `ON`, outer joins, the order of the
loops and what it is chosen by, `CROSS JOIN`, the reads and what they cost, the rows' order, the
tail, parameters, the plan's `Debug` form, and a snippet), two bullets of "Reading through an
index" (an outer column as a value, a NULL one, the promises), `INSERT`'s query, section 5.6 (a
conjunct's place), section 6, section 7 (the system tables joined, with a snippet), section 9 and
rules 15 to 19 of section 10; both snippets were run as written in a throwaway example on a local
system, and deleted. `docs/client/introduction.md` (section 4 and section 8's line) and
`tables.md` (section 10's line). `docs/sqltest.md` section 10 (`joins/`, and what `params/`,
`writes/` and `refused/` hold). `.claude/rules/sql.md`, `sqlparse.md`, `sqltest.md` and
`client-guide.md`; `CLAUDE.md`; `docs/remaining_work.md` (sections 1, 3, 5 and 7); `src/sql.rs`'s
module documentation.

**Choices the plan left to the build**, besides those above:
- `Step`'s read holds `joining` beside its filter in both forms (`Reading::Held { access,
  filter, joining }`, `Reading::Lookup { index, values, filter, joining }`), and no separate
  `own`: a held table's own conjuncts are its filter, made by `pick_at`.
- `Fill` holds positions in the loops (`first..=last`); the executor finds the groups that start
  and end at each step from them, those that end at one step the inner first.
- The estimate's `step` takes, for a later table, the cheaper of a lookup (when the best index
  over its own and joining conjuncts has an outer value) and holding (or reading again past the
  prediction), a lookup at no more than holding, as section 10 says; each read's rows given are
  the table's length times the shares of the conjuncts its ranges answer, capped by the ranges for
  a unique index with a point on every column; the rows the table gives, by the shares of every
  conjunct at it.
- A conjunct at a table, before a group or waiting for one, is so in every order the layout
  allows, so the estimate works it out once, from the order written.
- With no tail, a join's outputs are made as each joined row comes, as one table's are; with one,
  after the window, as one table's.
- `INSERT`'s spans for a type error are recorded where the items are made (`Made::spans`), and
  `write.rs`'s `output_spans` is gone.

**Before the review**, three tests were added for what the checks did not pin:
`join_picking::an_index_the_handle_cannot_open` now has a table whose one index leads with the
joined column and holds a `nocase` one, under a handle that lacks `nocase` (held, its length not
read, and `NoCollation` for `SELECT DISTINCT *` and `h.*` at the name of the table that has the
column), and breaking `can_open` in `look_up` and in `choose::lengths` each fails it;
`joins::which_error_follows_the_order_of_the_loops` runs section 5's example, `WHERE b.k = 1 AND
10 / a.x > 0`, in both orders (the division with `a` first, no rows and `a` never read with `b`
first).

**The review** (one agent, read-only, given the plan, `CLAUDE.md` and `.claude/rules/sql.md`).
It found no wrong result, panic or wrong error; it ran 10,600 random joins against SQLite 3.50.4
in a copy of the repository, by every order and read, with no difference. Its findings, and what
was done:
- **`join_oracle`'s reference works out places by the same construction as `plan/join.rs`**, so
  that a misreading shared by both would pass checks 1 and 2. Fixed in part: the fold, which
  rests on no place, now covers the groupings whose rows do not rest on their order too (keys,
  `count`, an INTEGER `sum`, `min` and `max`, none of the `nocase` column), through the one-table
  query over the folded rows. The places stay worked out alike: the rule is section 5's, and the
  fold, `outer`'s SQLite rows and the review's run are the readings apart from it.
- **Check 3 compared the order chosen mostly with itself** (with every table of 6 rows, 182 of
  227 chosen orders were the order written), and took no grouping. Fixed: the order chosen is
  planned under random lengths, the statements whose order differs are counted and must pass 40
  (62 of 267 in the run), and the groupings above are among them, as section 17 asks.
- **The guide said a join's plan reads a length for each table**, where a table with no index
  the handle can open has none read, and a system table's rows are made to count them. Fixed in
  `docs/client/sql.md`.
- **Read again is predicted for each table, and the budget is shared.** As section 10 has it;
  put to the gate above.
- **The executor calls `index::ranges_for`, planner code, for each outer row, and
  `plan/choose.rs` names `exec`'s `HOLD_BYTES`, `WALK_FACTOR` and `note`**; and a lookup finds
  its index by name for each outer row. Declined: both are inside `sql`, which `CLAUDE.md`'s
  rule of layers does not split, and the shared code is what makes a lookup's ranges those of
  one table; the search by name is among a table's few indexes, beside a read of the index for
  each outer row.
- **A held row is copied into the joined row for each pair tried.** Declined, as the plan's
  section 21 foresaw: `eval` takes one slice, and the copy is in the measured `TRY`.

**The checks at the end**: `cargo test` (the `db` library's 1,049 tests and the doc tests),
`cargo clippy --all-targets -- -D warnings` and `cargo fmt --check` pass; `depth` on 448 and 416
KiB, 10 runs each; the files are CRLF.
