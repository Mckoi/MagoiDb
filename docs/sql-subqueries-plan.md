# Subqueries: design plan

This is a plan for running subqueries in `db::sql`: step 6 of the order in
`docs/remaining_work.md`, section 7. A query can stand inside an expression, as a value
(`(SELECT ...)`), under `EXISTS` and after `IN`, and in `FROM`, where a table stands. It
can name the columns of the query around it. It runs in a query and in a write.

```text
SELECT u.name, (SELECT count(*) FROM orders o WHERE o.user_id = u.id) AS n
FROM users u
WHERE u.id IN (SELECT user_id FROM orders WHERE total > 100)
        indexes: users_pkey (id), orders_user (user_id)

  the IN's subquery  uncorrelated: run once, when the read of users opens; its
                     values kept as a set
  users u            read through users_pkey, one point for each value of the set, if
                     those searches cost less than a scan; else scanned. Either way
                     the IN stays in the filter
  the select item    correlated: it captures u.id, and is run for each row of the
                     result; orders is read through orders_user at the one point
                     user_id = the captured value, made when that read opens
```

**Status:** built on 26 November 2026, every step (the [Implementation
notes](#implementation-notes) give each step's report). At its step 7 gate you kept `SEARCH`
and `SET_VALUES` as built for now, to revisit after or during the query optimization work
(`docs/remaining_work.md`, section 8), and planned none of section 20's first four next (26
November 2026); its step 8 found one shape
of the depth test overflowing on 448 KiB and stopped there for you, and you kept it as it
stands (26 November 2026). Three questions
were put to you before it was written, on 26 November 2026, and it is written to your
answers ([assumptions](#assumptions) 1 to 3). Twenty-three more assumptions are mine,
each listed with its other choice and with what SQLite gave where I ran it: you went
through them all the same day and confirmed each as written (4 to 23 and 26 to 28). Two
decisions of yours came after it was written and changed it: a `WHERE` finds a select
item's alias, as SQLite's does, in every query (assumption 25); and no subquery is made
a join here, the build keeping the way open (assumption 24). One came after it was built,
from the review: a name in a subquery's `ON` of a table written after it is the error it is
in a query of its own, not looked for outside (the Implementation notes, "The review"). Written against `d32e6e5`, 26 November 2026.
Section 21 says what I read, what I ran and what I did not check.

What came from the earlier plans and from `docs/remaining_work.md`:

- **Section 7, step 6**: "uncorrelated ones first (a scalar subquery, `IN (SELECT ...)`,
  `EXISTS`), then correlated ones, then a subquery in `FROM`. A correlated subquery sees
  the columns of the query around it, through step 5's list of sources. `IN (SELECT
  ...)` has its values only once the subquery has run, so it reads through an index with
  step 5's ranges made when the plan runs. A subquery in `FROM` puts a query where a
  table stands, as a view will."
- **The joins plan** (`docs/sql-joins-plan.md`, section 20): "a correlated subquery's
  outer columns come through the list of sources, and `IN (SELECT ...)` reads through an
  index with the values put into a shape when the plan runs."
- **The writes plan** (`docs/sql-writes-plan.md`, section 18): "a write whose `WHERE`
  holds a subquery, with joins and subqueries."
- **The parser** (`docs/sqlparse.md`): `(query)` as a value, `EXISTS (query)`, `expr
  [NOT] IN (query)`, and `(query) [AS] alias` in `FROM`, the alias required. All of it
  parses. `a IN ((SELECT ...))` is an `IN` of the subquery, not of a list of one value.
  Subqueries nest 16 deep at most (`MAX_SUBQUERY_DEPTH`). Nothing in the grammar
  changes.

**Six things in those did not hold as written**, and the plan says so where it departs:

- **"Through step 5's list of sources" is not how an outer column reaches a
  subquery.** The joined row is one row of one query. A subquery has a row of its own,
  and is run by the evaluator, which is given one row. An outer column is **captured**:
  its value is taken from the row of the query around the subquery when the subquery
  is run, and the subquery reads it by its place among the values captured. What step
  5 gives is the finding of the name: the binder of the query around it, with the
  sources its part sees (sections 5 and 6).
- **The evaluator cannot run a query.** `eval` takes an expression, a row and the
  collations: no transaction. It is also called when the plan is made, to fold
  constants and to settle a `LIMIT`, where `create_plan` promises that no row is read.
  So `eval` takes an environment in place of the collations, and what runs a subquery
  is in it; a subquery is never folded, and a `LIMIT` takes none (sections 7 and 11).
- **"Step 5's ranges made when the plan runs" are made for each outer row of a join's
  later table.** A one-table query, and a join's first table, have ranges of constants
  alone, made with the plan. `WHERE id IN (SELECT ...)` on one table, and `WHERE
  o.user_id = u.id` inside a correlated subquery on one table, are the common cases,
  and both need ranges made when the read opens. That is a new access (section 8).
- **A range made from a subquery's value breaks the index-picking plan's promise** in
  one case: the subquery is run to make the range, where a scan would run it only when
  a row reaches its conjunct. If no row does, and the subquery fails, the index's plan
  fails where the scan gives no rows. The joins plan left a range's value a bare column
  to keep that promise. This plan takes the exception, and states it (section 13,
  assumption 6).
- **"`IN (SELECT ...)` reads through an index" has no number of values when the plan
  is made**, and the limit of 64 ranges is checked with the plan. The set can hold a
  hundred thousand values, each a search of the index. Whether the set's ranges are
  read is decided when the read opens, from the number of values and the table's
  length (section 8, assumption 7).
- **A bare `?` is numbered in the order bound**, which was the order of the text until
  now. A subquery in `FROM` has to be planned before the select items written before
  it, since they name its columns. So a bare `?` is numbered by where it stands in the
  text, by a pass before anything is bound (section 3, assumption 19).

**And one earlier decision is reversed**, by yours of 26 November 2026. The expressions
plan's section 3 has "A select item's alias names the result's column and nothing else:
the `WHERE` cannot use it", and the joins plan gave an `ON` the same rule. A `WHERE` and
an `ON` now find a select item's alias, after a column, as SQLite's do: in a subquery,
and in a statement's own query, where such a name is `NoColumn` today (section 5,
assumptions 25 to 28).

In short:

1. **Three forms in an expression**: a scalar subquery, the value of its one column
   for its one row, NULL for no row, an error for more than one; `EXISTS`, TRUE or
   FALSE; and `x [NOT] IN (subquery)`, three-valued as `IN` of a list is (section 4).
2. **A subquery stands wherever an expression stands**, in a query and in a write,
   but in a `LIMIT` or an `OFFSET` (section 3).
3. **A name not found in a subquery is looked for in the query around it**, and so on
   outwards: what a name written in the subquery's place would find there, its columns
   and then its aliases. A subquery that names one is **correlated** (section 5).
4. **An outer column is captured**, and an outer alias's value. `Bound` gains a variant for a captured value and
   three for the forms; a subquery's plan is an ordinary plan of a query, held where
   the subquery stands (section 6).
5. **A subquery is run when an expression that holds it is evaluated**, and not before:
   an uncorrelated one at most once a statement, its result kept; a correlated one
   each time, nothing kept (section 7).
6. **A read's ranges can be made when the read opens**, from a captured value, an
   uncorrelated scalar subquery's value, or an uncorrelated `IN`'s set. This is what
   gives a correlated subquery its lookup, on one table or in a join (section 8).
7. **A subquery in `FROM` is a source**, as a table and a system table are: its rows
   are its query's result, made at most once a statement, its columns named and typed
   by its result columns. It has no index and sees nothing outside itself (section 10).
8. **A write takes subqueries** in its values, its assignments and its `WHERE`. It
   gathers before it applies, so a subquery that reads the target sees the table as
   the statement found it (section 12).
9. **A query with no subquery that runs today is planned and run as today**, its
   plan's `Debug` form unchanged (section 15).
10. **The script tests have a folder of their own**, `sqltests/subqueries/` (section
    17).
11. **A `WHERE` and an `ON` find a select item's alias**, in every query, a column
    first, as SQLite's do: the one change here to a query with no subquery, and only
    to one that is refused today (section 5).

Nine build steps: an alias in a `WHERE`, and uncorrelated subqueries evaluated in the
filter; the reference and the random test; ranges made when a read opens; correlated subqueries; writes; a
subquery in `FROM`; the measurement, with a gate for you; the stack and the deliberate
breaks; the guide and the tidy-up.

Twenty-nine things are easy to miss:

- **A correlated subquery is run once for each row that reaches it.** In a `WHERE`
  that is every row the conjuncts before it keep; in a select item, every row of the
  result. 100,000 rows are 100,000 runs.
- **Each run is a read of the subquery's table.** With an index on the column
  compared with the outer column it is one search; with none it is a scan of the
  table for each outer row. An index on that column is the cure in this plan, as for a
  join (assumption 5).
- **Nothing is kept between the runs of a correlated subquery**: not its result for
  the same outer value, and not a table it holds. A join inside one holds its later
  tables again in each run.
- **A subquery is not turned into a join.** `WHERE id IN (SELECT user_id FROM orders)`
  runs the subquery and looks its values up; `WHERE EXISTS (SELECT 1 FROM orders o
  WHERE o.user_id = u.id)` is run for each row of `u`. The planner does not reorder
  across a subquery's edge. Write the join where its order matters. A pass that makes
  the join is expected later, and section 15 says what the build keeps for it
  (assumption 24).
- **A subquery that no row reaches is not run**, and does not fail. `WHERE FALSE AND
  x = (SELECT ...)` runs nothing, and so does any subquery over an empty table.
- **But a subquery whose value makes a range of an index is run when that read
  opens**, whether or not a row would have reached it. If it fails, the statement
  fails, where a scan of an empty table would have given no rows (assumption 6).
- **A scalar subquery of more than one row is an error**, when it is run, at the
  subquery: write a `LIMIT 1`, with an `ORDER BY` that says which row. SQLite takes the
  first row (assumption 3).
- **A scalar subquery of no rows is NULL**, and so `x = (SELECT ...)` keeps no row
  then.
- **`x NOT IN (SELECT ...)` keeps no row once the subquery gives a NULL**: it is
  FALSE where `x` is found and NULL everywhere else. Add `WHERE c IS NOT NULL` inside,
  or write `NOT EXISTS`.
- **`x IN (SELECT ...)` over no rows is FALSE, and `NOT IN` TRUE, for a NULL `x`
  too**, as `x IN ()` is.
- **`EXISTS` does not make its subquery's select items**, nor its sort keys, so
  nothing in them fails. They are still bound: a name that is not there is refused
  (assumption 11).
- **A name is the subquery's own first.** `(SELECT id FROM b WHERE b.a_id = a.id)`
  gives `b.id`. A subquery's alias hides an outer table of that name, and a select
  item's alias in the subquery is found before an outer column.
- **A `WHERE` and an `ON` find a select item's alias now**, in a statement's own
  query too: `SELECT y AS x FROM b WHERE x > 150` runs, where it is `NoColumn` today.
  A column of that name is found first, so no statement that runs today changes
  (assumption 25).
- **A subquery sees an alias of the query around it only where a name in its place
  would.** `SELECT id AS k FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.a_id = k)`
  finds `k`; `SELECT id AS k, (SELECT ... WHERE b.a_id = k) FROM a` is `NoColumn`,
  since a select item does not see another's alias. Both as SQLite ran (assumption
  28).
- **An aggregate in a subquery is the subquery's.** One whose argument reads only
  columns of the query around it, `(SELECT sum(a.x) FROM b)`, is refused: SQLite makes
  it an aggregate of the outer query, which turns the outer query into an aggregate
  query (assumption 9).
- **A subquery in an `ON` sees what the `ON` sees**: the tables written before its
  join's table, and that table. SQLite lets it name a later one.
- **A subquery in the `HAVING` or a select item of an aggregate query reads the row
  its group shows**, for an outer column that is not a key: the dialect's rule for a
  column outside an aggregate.
- **`LIMIT (SELECT ...)` is refused.** A window is settled when the plan is made, and
  making a plan reads no row. SQLite runs it (assumption 10).
- **A subquery in `FROM` is run whole, into memory**, before a row of it is used, and
  is not counted in the 64 MiB of held tables. `SELECT * FROM (SELECT * FROM big) t
  WHERE t.id = 5` reads all of `big`: the outer `WHERE` is not carried inside
  (assumption 15).
- **A subquery in `FROM` has no index.** Joined to a table it is held and tried row
  by row, or it is the outer side and the table is looked up.
- **A subquery in `FROM` does not see the tables beside it**, as in SQLite, nor
  anything outside itself, where SQLite lets one inside a correlated subquery name
  the outer query (assumption 14).
- **Its columns are its result's.** An expression with no `AS` is named by its text
  and needs quotes to be named (`t."x + 1"`); two columns of one name are `Ambiguous`
  when named, where SQLite takes the first; and an untyped NULL column is refused
  (assumption 16).
- **A column of a subquery in `FROM` keeps its collation**: `(SELECT name FROM b) t`
  compares `t.name` as `b.name` is compared.
- **`x IN (SELECT c ...)` compares as `x = c` would**: two columns of different
  collations are `Invalid` until a `COLLATE` is written. A scalar subquery's value has
  no collation, as a call's has none (assumption 12).
- **`UPDATE t SET x = (SELECT max(x) FROM t)` sees `t` as the statement found it**,
  for every row: the gather reads everything before the first row is written.
- **An uncorrelated subquery's result is in memory for the statement**: a set of a
  million values is a million values, outside the budget of held tables.
- **An `IN` of a subquery is not taken out of the filter** by the index that reads
  its set, as a `LIKE` is not: each row read is still tested against the set, which
  is a search of memory.
- **A read whose ranges are made when it opens is never read in the index's order**:
  `(SELECT total FROM orders o WHERE o.user_id = u.id ORDER BY created DESC LIMIT 1)`
  reads the user's orders and sorts them (assumption 18).
- **Making a plan still reads no row.** A subquery is planned with the statement, and
  a join inside one reads its tables' lengths, as any join does.

## 1. Terms

- **A subquery**: a query written inside a statement's query or write. **The query
  around it**: the query or write whose expression or `FROM` holds it. **The
  statement's query**: the outermost.
- **A scalar subquery**: `(SELECT ...)` as a value. **An `EXISTS`**, **an `IN`'s
  subquery**: the other two forms in an expression. Together, **an expression's
  subquery**. **A subquery in `FROM`**, or **a derived source**: `(SELECT ...) AS t`
  where a table stands.
- **A scope**: the sources one query's part sees, as the binder holds them
  (`docs/sql-joins-plan.md`, section 4). A subquery has its own scope, and the scopes
  of the queries around it, the nearest first.
- **An outer column**, for a subquery: a column of a query around it that the
  subquery names. (The joins plan's "outer column", a column of an earlier table of
  the loops, is called **a column of the loops** here where both are near.)
- **Correlated**: a subquery that names an outer column, or holds a subquery that
  names a column outside both. **Uncorrelated**: one that names none.
- **A capture**: an outer column's value as a subquery is given it when it is run.
  **The captured values**: all of a subquery's, in the order first named.
- **A run** of a subquery: its plan executed once, with one set of captured values.
- **A set**: the values an uncorrelated `IN`'s subquery gave, held for the statement.
- **A made read**: a read of an index whose ranges are made when the read opens, from
  values the plan does not hold (section 8). **A read opens** when its first row is
  asked for: at the start of a one-table query or of a run of a subquery, and for a
  later table of a join when the first row of the loops reaches it.
- **The reference**: the statement run with every table of every query scanned and
  held, and each subquery run where the evaluation of an expression reaches it
  (section 13). **The twins**, **the oracle**: as in `docs/index-picking-plan.md`,
  section 9.
- **A source**, **the joined row**, **a conjunct's place**, **held**, **looked up**,
  **the loops**: as in the joins plan. **The tail**, **the window**, **the group row**,
  **the shown row**: as in the order-and-limit and aggregates plans.

## 2. What changes, and what does not

Changes:

- The walk for unsupported forms loses four refusals (`a subquery`, `EXISTS`, `IN
  (subquery)`, `a subquery in FROM`) and goes into a subquery, checking it as a query.
  It gains two (section 3).
- The binder binds the three forms. It plans a subquery through the planner, which it
  is given, and it holds the binder of the query around it, to find outer columns.
- `Bound` gains four variants: a captured value and the three forms. `Bound::columns`
  reports the columns a subquery captures.
- `eval` takes an environment where it took the collations: the collations, the
  captured values, and what runs a subquery. Every call of `eval`, `is_true` and
  `keeps` changes with it.
- The executor gains the running of a subquery, and the results kept for a statement.
- `plan.rs` gains an access whose ranges are made when the read opens, and a third
  kind of source. `plan/index.rs`'s templates take two more values and a set.
- `Params` numbers a bare `?` by the text.
- A `WHERE` and an `ON` find a select item's alias, in every query: the binder's
  `Part::Where` and `Part::On`, and the aliased items kept whenever there is one.
- `src/sqltest.rs` gains a line in `folders!`, for `sqltests/subqueries/`.

Does not change:

- The grammar and the AST. `sqlparse` is not touched.
- `sql::Error`, `NameError` and `ParameterError`: no new variant, so
  `.claude/rules/sqltest.md`'s "Adding a variant of `sql::Error`" does not apply.
- `prepare`, `create_plan` and `execute`, in what they take and give; `ResultSet`.
- A statement with no subquery that runs today: its plan, its plan's `Debug` form,
  its rows, their order and the numbers of its parameters. Of those refused today,
  one changes: `NoColumn` for an alias named in a `WHERE` or an `ON`, which now runs.
- The rule of the pick, the cuts, a walk's ranges and the limit of 64 for values the
  plan holds; the order of a join's loops and how it is chosen; the groups of an outer
  join; the tail and the grouping.
- `tables`, `collections`, the merge, the log and every stored byte. The layer names
  nothing new of `tables`.
- The script format.

## 3. Where a subquery stands

| Place | An expression's subquery |
| --- | --- |
| A select item, a `WHERE`, an `ON`, a key of a `GROUP BY`, a `HAVING`, a sort key | Runs |
| An argument of a call or of an aggregate, an operand of any form | Runs |
| A value of `VALUES`, an assignment of an `UPDATE`, the `WHERE` and a sort key of an `UPDATE` or a `DELETE` | Runs (section 12) |
| A select item, a `WHERE` and so on of another subquery | Runs, to the parser's depth of 16 |
| A `LIMIT` or an `OFFSET`, of a query, a write or a subquery | `Unsupported`, `a subquery in LIMIT or OFFSET`, at the subquery (assumption 10) |

A subquery in `FROM` stands where a table stands in a query's `FROM`: alone, after a
comma, and as the table of any join. A write's target is a table.

**What a subquery may be**: a query the layer runs. `UNION` in one is refused as it is
in a statement's query, and `FULL JOIN`. It takes its own `WHERE`, `GROUP BY`, `HAVING`,
`DISTINCT`, `ORDER BY`, `LIMIT` and `OFFSET`, joins and subqueries.

**The order of refusals.** A subquery is checked whole, its parts and then its forms,
at the place it stands in the walk of the query around it. So, reading nothing:

1. The parts of the statement's query, in the order written: in `FROM`, each source's
   table, **a subquery there checked whole in its place**, and its kind of join; then
   `UNION`.
2. The forms of its expressions, in the order of today: the select items', each
   `ON`'s, the `WHERE`'s, the `GROUP BY`'s, the `HAVING`'s, the `ORDER BY` items', the
   `LIMIT`'s and the `OFFSET`'s. **An expression's subquery is checked whole where the
   walk meets it**, before the operands written after it.
3. Then names and types, as the binder reaches them: every table of the statement's
   query from left to right, **a subquery in `FROM` planned whole in its place among
   them**; then a second source of one name; then the select items, each `ON`, the
   `WHERE`, each key, the `HAVING` and each sort key, bound from left to right, **an
   expression's subquery planned whole when the binder reaches it**: its tables, then
   its own expressions in this same order. Then the `LIMIT` and the `OFFSET`.

So a form the walk refuses is refused before any name, anywhere in the statement, and
a table that is not there in a subquery of the `WHERE` is refused after a column that
is not there in a select item.

**An aggregate** is placed as today, a query at a time: one inside a subquery does not
make the query around it an aggregate query, and the subquery's own `WHERE` refuses
one as any `WHERE` does. The walk gives the place to each subquery's parts as it gives
it to a statement's.

**Two refusals are new.** The walk's: `a subquery in LIMIT or OFFSET`. The binder's,
since only names say what an argument reads: an aggregate that reads only the query
around it (section 11), `Invalid`, as the binder's other refusals of an aggregate are.

**Parameters.** A bare `?` takes the number after the largest so far **in the
statement's text**. Today that is the order bound, and `Params::value` gives the next
number as it is called. With a subquery in `FROM` bound before the select items, the
two orders part. So the numbers are settled once, before anything is bound, by a pass
over the statement that collects every parameter with its span and numbers them in the
order they start; `Params::value` then finds a parameter's number by its span. Every
statement that runs today numbers as it does today (assumption 19). A parameter in a
subquery is bound once, when the subquery is planned, whatever the number of its runs.

## 4. The three forms

**A scalar subquery**, `(SELECT ...)`:

- **One column.** A subquery of another number is `Invalid`, `a subquery of more than
  one column where a value stands`, at the subquery, when the plan is made. `*` counts
  as the columns it gives.
- **Its type** is its column's, none for an untyped NULL. It has no collation: a
  comparison with it takes the other operand's, or `binary` (assumption 12).
- **Its value**, when it is run: for one row, that row's value; for no row, NULL; for
  more than one, `Evaluation`, `a subquery of more than one row where a value stands`,
  at the subquery (assumption 3). The run reads until a second row is given, and stops
  there.
- **As a select item with no alias** it is named by its text, parentheses included,
  as any expression is.

**`EXISTS (SELECT ...)`**:

- **BOOLEAN, never NULL**: TRUE if the subquery gives a row. `NOT EXISTS` is `NOT` of
  it, as the parser has it.
- **Any number of columns.** The select items are bound and typed, and never
  evaluated; nor are the sort keys. The `WHERE`, a grouping, a `HAVING`, a `DISTINCT`
  and the window are as written: `EXISTS (SELECT 1 FROM t LIMIT 0)` is FALSE, and with
  `OFFSET 5` it asks for a sixth row (assumption 11).
- **The run stops at the first row.**

**`x [NOT] IN (SELECT ...)`**:

- **One column**, else `Invalid`, `a subquery of more than one column after IN`, at
  the subquery.
- **The comparison** is the one `x = c` would make, `c` being the subquery's select
  item: the types by the rule of `=` (`Type`, `` `IN` takes values of one type ``, at
  the whole form), an INTEGER against a REAL as numbers, and TEXT by the collation
  rule with the item as the right operand, its collation the one a sort key of it
  would take from a column or a written `COLLATE` (assumption 12).
- **Its value** is `IN` of a list's (the expressions plan, section 5): TRUE if `x`
  equals a value; else NULL if `x` is NULL or a value is; else FALSE. Over no rows it
  is FALSE whatever `x` is. `NOT IN` is its negation, NULL staying NULL.
- **What is evaluated.** `x`, once. Then the subquery is run even where `x` is NULL,
  since whether it gives a row decides between NULL and FALSE. A correlated one stops
  at the first equal value, or for a NULL `x` at the first row.
- **A set** (an uncorrelated one): the values are held in the order of the comparison,
  each once, with whether a NULL was among them, and `x` is found by a search. An
  INTEGER `x` against a set of REALs, and the reverse, is found by the order the
  evaluator compares the two by.

None of the three is folded when the plan is made, whatever its operands.

## 5. Names: the scopes

A subquery's binder holds its own scope, and the binder of the query around it.

| The name | Where it is looked for, in order |
| --- | --- |
| `t.c` | The subquery's sources that go by `t`, by the rule of names; if none goes by `t`, the sources the query around it sees, and so on outwards. The first query with a `t` decides: `c` is a column of that source or `NoColumn` |
| A bare `c` | The columns of the subquery's sources (`Ambiguous` for two); if none, the subquery's aliases, in a part that finds them; if none, the same two of the query around it, as a name written in the subquery's place would find them: its columns (`Ambiguous` for two), then its aliases; and so on outwards |
| Found nowhere | `NoTable` for a qualifier, `NoColumn` for a bare name, at the name, as today |

**Where a select item's alias is found**, in any query, a subquery or a statement's
own:

| The part | A bare name that is no column of the query |
| --- | --- |
| A select item | Finds no alias: an item does not see another's, as in SQLite |
| **A `WHERE`, an `ON`** | **Finds an alias: new** (assumptions 25 and 26) |
| A key of a `GROUP BY`, a `HAVING`, inside a sort key | Finds an alias, as today |
| A whole sort key | Finds an alias before a column, as today |
| A `LIMIT`, an `OFFSET` | Finds none, as today, and as in SQLite |
| A write's own expressions | There is no select list |

- **A column first**, as in the parts that find an alias today, and as SQLite ran:
  `SELECT y AS id FROM b WHERE id = 2` compares `b.id`. So a statement that runs today
  binds as it does today, and the only statements that change are `NoColumn` today.
- **By the rule of today** (`alias_of`): the alias spelled as written, else unquoted
  the one that matches without regard to ASCII case; two of one name are `Ambiguous`,
  where SQLite, run, took the first (assumption 27).
- **The alias's bound value is copied in**, with its type and its collation, as in a
  key: the item is not bound again, a parameter in it is bound once, and a subquery
  in it keeps its identity. So `SELECT id AS k FROM t WHERE k = 5` is the conjunct `id
  = 5`, and an index answers it; the item's expression is evaluated for the `WHERE`,
  and again for the output of each row kept.
- **An alias that holds an aggregate** is `Invalid` in a `WHERE` and an `ON`, with the
  text an aggregate written there has, at the name. SQLite, run: `misuse of
  aggregate`.
- **An `ON` sees every alias**, of an item that reads a table written after it too:
  the alias is a name of the query, not of a table. SQLite, run, did the same.

**What a query around a subquery offers**: what a name written in the subquery's place
would find.

- **Its columns**: those of the sources its part sees. In an `ON` that is the sources
  up to the join's table (`Binder::see`); anywhere else, all of them. In a write, the
  target's columns; in a value of `VALUES`, nothing.
- **Its aliases, where that part finds them**: for a subquery in its `WHERE`, an `ON`,
  a key, its `HAVING` or a sort key; not for one in a select item (assumption 28).
  SQLite, run, did exactly this: `WHERE EXISTS (SELECT 1 FROM b WHERE b.a_id = k)`
  found the alias `k`, and the same subquery as a select item did not.
- **Not its aggregates written out**: `count(*)` inside a subquery is the subquery's
  (section 11). An alias that holds one is found where the part may bind an
  aggregate, a `HAVING` or a sort key of an aggregate query.
- **The subquery's own names come first**, its columns and then its aliases, so an
  alias in its `FROM` hides an outer table of that name, and its own column or alias
  an outer one. SQLite, run, did the same in a `WHERE`, an `ON`, an `ORDER BY`, a
  `GROUP BY` and a `HAVING`.
- **The outer column's type and collation** come with it: `b.name = a.name` in a
  subquery is compared as it would be in a join.
- **Nesting.** A subquery two deep that names a column of the statement's query makes
  the subquery between them capture it too (section 6).
- **A subquery in `FROM` has its own scope and none around it** (section 10).

## 6. Captures

An outer column is not a position in the subquery's row. It is bound to
`Bound::Outer(k)`, the `k`th of the subquery's captured values, and the subquery's
plan says where each comes from in the query around it:

```rust
/// Where a captured value comes from, in the query around the subquery.
enum Capture {
    /// The column at this position of its row.
    Column(usize),
    /// Its own captured value of this number: a name of a query further out.
    Outer(usize),
    /// An alias of its own: the item's bound value, evaluated for its row.
    Alias(Bound),
}
```

- **A column captured twice is one capture**, and an alias named twice. The order is
  the order first named.
- **When a subquery is run**, each capture is read from the row in hand and the
  captured values of the query around it, and the values are given to the run. Only
  the values named are copied, not the row.
- **An alias's value is taken then too**: its expression is evaluated once for each
  run, before the run reads anything, whether or not the run comes to read it. So an
  outer alias that fails, fails the run. This is the rule, the reference's as much as
  a plan's (section 13), so that every captured value is in hand when a run starts
  (assumption 28).
- **The row in hand** is whatever row the expression that holds the subquery is
  evaluated for: a source's row, a joined row, or a group row, whose first columns are
  the shown row's. A column's capture is a column's position, never an aggregate's;
  an alias's value can read an aggregate's, where its part may.
- **`Bound::columns()`**, which the joins plan's places read, gives the positions a
  subquery captures, an alias's value's among them, with those the expression names
  itself. So a conjunct that holds
  `EXISTS (SELECT 1 FROM orders o WHERE o.user_id = u.id)` reads `u`, and is evaluated
  at `u`'s place in the loops, or waits for `u`'s group. A conjunct that holds only
  uncorrelated subqueries reads nothing, and is placed as a constant conjunct is.
- **A subquery is correlated if it has a capture.** One that holds a correlated
  subquery whose captures are all its own columns is not.
- **An alias copied** (the aggregates plan, section 10) copies the item's bound value,
  the subquery in it with the same identity, so that an uncorrelated one named twice
  is run once.

**The plan of a subquery** is the plan of a query: a `Node::Query` or a `Node::Join`,
made by the code that plans a statement's query, with `Bound::Outer` among its
expressions and, where an index answers, a made read (section 8).

## 7. How a subquery runs

**`eval` takes an environment.**

```rust
/// What an expression is evaluated in.
struct Env<'a> {
    collations: &'a Collations,
    /// The captured values of the query being run: none for the statement's.
    outer: &'a [Value],
    /// Runs a subquery, and keeps what an uncorrelated one gave.
    subqueries: &'a dyn Subqueries,
}
```

- **The evaluator stays apart from the transaction**: it is not generic, and a form is
  still a function pointer and one call. What runs a subquery is a trait object the
  executor gives, which holds the transaction, the limits and the results kept.
- **When the plan is made** (`Binder::fold`, the window's `settle`), the environment
  has nothing that runs a subquery. Nothing folded holds one, and a `LIMIT` takes none.
- **`Bound::Outer(k)`** is `outer[k]`, borrowed, as a column is borrowed from the row.

**Lazily** (assumption 4). A subquery is run when the evaluation of an expression
reaches it, by the order of evaluation of today: after the operands written before
it, and not at all where `AND`, `OR`, `BETWEEN`, `IN` or `coalesce` stop first. The one
exception is a made read (section 8).

**How often** (assumption 5):

| The subquery | Is run | What is kept |
| --- | --- | --- |
| Uncorrelated, scalar | At most once a statement | Its value |
| Uncorrelated, `EXISTS` | At most once | TRUE or FALSE |
| Uncorrelated, `IN` | At most once | The set |
| Correlated | Each time it is evaluated | Nothing |
| In `FROM` | At most once (section 10) | Its rows |

- **Once a statement**, wherever it stands: an uncorrelated subquery inside a
  correlated one is run once, not once for each run of the one around it.
- **What is kept is in memory**, and is not counted in `HOLD_BYTES`.
- **A run that fails** fails the statement, at the error's own span, inside the
  subquery.

**A run** executes the subquery's node as a statement's query is executed, on the same
transaction, with the same factor and the same budget of held tables for itself, and
its own captured values. It gives its rows to the form, which can stop it:

| The form | Asks for |
| --- | --- |
| Scalar | Two rows at most: the second is the error |
| `EXISTS` | One row, its outputs not made |
| `IN`, correlated | Rows until one equals `x` |
| `IN`, uncorrelated | Every row |

A query with no sort and no grouping gives its rows as it reads them, so stopping it
stops its read. One that sorts or groups reads everything first, as today.

**No recursion is added in the number of rows**, but one is in the depth of
subqueries: a run is the executor called from the evaluator, 16 deep at most (section
14).

## 8. Ranges made when a read opens

**A usable conjunct**, restated (the index-picking plan, section 3; the joins plan,
section 9): a conjunct at a table's own place that compares one column of the table,
in the order the column's index keeps, with a value that is:

| The value | Known |
| --- | --- |
| A constant that is not NULL | With the plan |
| A bare column of an earlier table of the loops | For each row of the loops |
| **A captured value** (`Bound::Outer`) | When the read opens |
| **An uncorrelated scalar subquery** | When the read opens: it is run then, if it has not been |
| For `IN`: a list of those, or **an uncorrelated subquery's set** | When the read opens: the same |

| Form | The value may be one of the three new kinds |
| --- | --- |
| `c = v`, `c < v`, `c <= v`, `c > v`, `c >= v`, either way round | A captured value or a scalar subquery |
| `c BETWEEN v AND w` | Each of `v` and `w` |
| `c IN (v, ...)` | Each element |
| `c IN (subquery)`, not negated | The set |
| `c IS NULL`, `c IS NOT NULL`, `c LIKE pattern` | No: as now |

- **A correlated subquery is not a value.** It is run for each row, so it stays in
  the filter. So is an expression over captured values, as an expression over columns
  of the loops is (the joins plan, assumption 9).
- **A captured value cannot fail when a read opens**: it is in hand when the run
  starts, a column's value copied or an alias's already evaluated. A subquery can.

**A made read.** Where a value is one of the three, the plan holds the index and the
templates of the joins plan in place of ranges, and the ranges are made when the read
opens: for a one-table query and for a join's first table at the start of the run; for
a later table held, when the first row of the loops reaches it; for a later table
looked up, for each row of the loops, as now.

```rust
/// A range's value before the read opens.
enum Operand {
    Const(Value),
    /// The column at this position of the joined row, as today.
    Outer(usize),
    /// The captured value of this number.
    Captured(usize),
    /// An uncorrelated scalar subquery's value.
    Scalar(Box<Subquery>),
}
```

- **A lookup of today keeps its `Debug` form.** `Operand::Const` and `Outer` and
  `Form::Compare`, whose value is a position of the joined row, stay as they are. A
  comparison with a captured value or a scalar subquery is a form beside `Compare`,
  and a set a form beside `In`.
- **`Template::has_outer` comes to mean "reads the joined row"**, where today it
  means "is not all constants". A later table of a join whose values are captured or
  a scalar subquery's alone is held through a made read, made once, when the first
  row of the loops reaches it, and not looked up for each row.

- **The shape is made with the plan**, as for a lookup: which conjuncts the walk
  takes, which leave the filter, the rank, the 64. The values are put in when the
  read opens, and then the code of today: the cut, a column's points sorted and kept
  once, the tightest bounds, the ranges.
- **A NULL value** in a comparison or a `BETWEEN` reads nothing, as in a lookup; an
  `IN`'s is dropped. A value whose cut is not `At` gives no point, as now.
- **A one-table query whose values are all constants** is planned as today, with
  ranges in its plan: `Access::Index`, its `Debug` form unchanged.

**A set** (assumption 7):

- **It gives points on its column**: one for each value, NULLs dropped, each cut to
  the column's type.
- **It stays in the filter**, as a `LIKE` does, so that not reading its ranges loses
  nothing.
- **The walk stops at its column.** No column of the index after it is walked, so
  nothing rests on its points having been read.
- **Whether its ranges are read is decided when the read opens.** With `n` ranges in
  all (the points before it times its values) and a table of `length` rows: if `n *
  SEARCH < length`, the ranges are read. If not, the set's column is left out: the
  ranges are those of the columns before it, or, with none, the table is scanned.
  `SEARCH` is the estimate's, 100 rows walked, measured at the joins plan's step 8.
- **The limit of 64 does not count it.** The 64 is checked with the plan over the
  values the plan can count, as now.

**Which index**: by the rank of today, over the conjuncts at the table's place. A
captured value and a scalar subquery's count as a constant does. **A set's column
counts as a range of both bounds, not as points**, and never makes a unique index
whole: its ranges may not be read at all, so an index with a constant's point is
taken before one that starts with a set. `a IN (subquery) AND b = 5` reads the index
on `b`, or one on `(b, a)`, before one on `a`.

**The ids.** A made read's ids are gathered and read by id or by a walk, as `by_id`
says. Under a tail or a grouping they are `Sorted`. A made read is never
`InIndexOrder` or `InReverseOrder`, whatever the keys and the `LIMIT` (assumption 18).

**What this gives a correlated subquery.** `(SELECT count(*) FROM orders o WHERE
o.user_id = u.id)` is a one-table query with a conjunct `user_id =` a captured value:
a made read of `orders_user`, one range, made at the start of each run. In a join
inside a subquery, a captured value serves the first table and the later ones alike.

## 9. The estimate

The estimate of the joins plan (`plan/choose.rs`) orders the tables of each query's
own `FROM`, and nothing more. It does not weigh a subquery.

| The conjunct | The share kept |
| --- | --- |
| `c = v`, `v` a captured value or a scalar subquery | `1 / values(c)`, as for a constant |
| `c IN (subquery)` | As an `IN` of `SET_VALUES` (10) values: `10 / values(c)`, at most 1 |
| `c < v` and the other three, `c BETWEEN v AND w`, with such values | 1/4 and 1/16, as for constants |
| `EXISTS`, and anything else that holds a subquery | 1/2: "anything else" |

- **A made read's cost** is an index's ranges read once, with a set taken as
  `SET_VALUES` ranges.
- **What a conjunct costs to evaluate is not weighed**: one that runs a correlated
  subquery for each row costs a query each time, and the estimate counts it as any
  conjunct. A table is not moved to make such a conjunct run for fewer rows.
- **A subquery in `FROM`** has the length of section 10.
- **Inside a subquery**, a join is ordered as any join is, with one difference the
  code of today does not have: its first table can have a made read from captured
  values, which costs what a lookup costs.
- **`SET_VALUES`** is mine and unmeasured, as the shares are (assumption 17).

## 10. A subquery in `FROM`

`FROM (SELECT ...) AS t` is a source: a third kind, beside a table of the partition
and a system table.

- **Its name** is its alias, which the grammar requires. Two sources of one name are
  refused as today, a subquery's alias against a table's name too.
- **Its columns** are its query's result columns, in order:

| Of a column | It is |
| --- | --- |
| Its name | The result column's: the stored name of a column item, an alias as written, else the item's text |
| Its type | The result column's. An untyped NULL column is `Invalid`, `a column of no type in a subquery in FROM: write a CAST`, at its select item |
| Its collation, for TEXT | The item's, as a sort key of it would take: written, else its column's, else none, which compares as `binary` |
| NOT NULL | Never |

- **Two columns of one name** are allowed, as two result columns are. `*` gives both;
  naming one is `Ambiguous` (assumption 16). SQLite, run, took the first.
- **It sees nothing outside itself**: not the sources beside it in `FROM` (there is
  no `LATERAL`), and not the query around a subquery it stands in (assumption 14). Its
  binder has no binder around it, so such a name is `NoTable` or `NoColumn`.
- **So it is uncorrelated, and is run at most once a statement**: when its source is
  first read. Its rows are kept in memory for the statement, outside `HOLD_BYTES`, as
  a system table's rows are made whole (assumption 15).
- **Its rows come in its query's order**: with an `ORDER BY` inside, sorted. What the
  query around it then does with that order is the rule of today for a source's rows:
  a one-table query with no tail gives them as read; a join, in the loops' order.
- **It is read by a scan**, as a system table is: it has no index and no row ids.
  `index::pick` is not asked. As a later table of a join it is held, the rows its own
  conjuncts keep counted against the budget as any held table's; past the budget it
  is read again from the rows kept, which costs no run.
- **Its length, for the estimate**: `UNCOUNTED_ROWS` (1,000); or its `LIMIT`'s count,
  if that is less; or 1 for an aggregate query with no `GROUP BY` (assumption 17).
- **Nothing is carried in or out.** The `WHERE` of the query around it filters its
  rows after they are made; it is not merged into the query around it.
- **Everything else is a source's**: `*` and `t.*`, a join of any kind, a grouping,
  `DISTINCT` (each column's collation as above), the tail, an `INSERT`'s source.
- **A view** will stand here: a name that gives a query in place of a table, planned
  as this source is.

## 11. Aggregates and the tail

- **A subquery in an aggregate query.** In a select item, a `HAVING` or a sort key it
  is evaluated for a group row; its captures are columns of the shown row. In a key of
  the `GROUP BY` or an aggregate's argument, for each source row. In the `WHERE`, as
  in any query.
- **An aggregate inside a subquery** belongs to the subquery: it makes the subquery
  an aggregate query, and its argument can read the subquery's columns and outer ones
  together (`sum(b.y * a.rate)`).
- **One whose argument reads outer columns and none of the subquery's** is `Invalid`,
  `an aggregate in a subquery that reads only the query around it`, at the call, when
  its argument is bound (assumption 9). `count(*)` and an argument of constants are
  the subquery's.
- **An outer aggregate cannot be written inside a subquery**, though an outer alias
  that holds one can be named there (section 5): `HAVING 2 = (SELECT
  count(*) FROM b WHERE b.y > count(*))` is the subquery's own aggregate in its own
  `WHERE`, `Invalid` as today. SQLite refused it too.
- **A subquery's tail** is run as written: `(SELECT y FROM b ORDER BY y DESC LIMIT
  1)`, read in the index's order where the keys and the `LIMIT` are held by an index
  and the read is not a made one.
- **The window of every query is settled when the plan is made**, a subquery's too,
  so its `LIMIT` and `OFFSET` take constants and parameters, no column of any query,
  and no subquery.
- **What is evaluated for which rows** is the rule of today, with a subquery inside
  an expression run when that expression is: a plain query's outputs for the window's
  rows alone, so a correlated subquery in a select item is run for the window's rows
  alone; a sort key for every row kept.

## 12. Writes

| The statement | A subquery in |
| --- | --- |
| `INSERT ... VALUES` | A value: uncorrelated, since a value sees no column |
| `INSERT ... SELECT` | The source query, as any query |
| `UPDATE` | An assignment, the `WHERE`, a sort key: it sees the target's columns |
| `DELETE` | The `WHERE`, a sort key: the same |

- **A write gathers and then applies** (the writes plan, section 3): every row is
  read and every expression evaluated before the one batch call. So every subquery of
  a write has run, for the last time, before the first row is written, and one that
  reads the target sees it as the statement found it. `DELETE FROM t WHERE x = (SELECT
  max(x) FROM t)` and `UPDATE t SET x = (SELECT max(x) FROM t)` need no care.
- **A refused write changes nothing**, as today: a subquery that fails, fails in the
  gather.
- **An `UPDATE`'s or a `DELETE`'s `WHERE`** takes the picking a query's does, a made
  read included: `DELETE FROM t WHERE id IN (SELECT ...)`.
- **An assignment's type** is checked against its column as today: a scalar
  subquery's type is its column's.
- **The order of refusals** is the writes plan's, with a subquery checked whole where
  the walk meets it, and planned whole where the binder does.

## 13. What is evaluated, the reference and the oracle

**The reference** of a statement is the statement run with every table of every
query, the statement's and each subquery's, scanned, and every later table of a join
held: no index anywhere. Each subquery is run where an expression's evaluation
reaches it, an uncorrelated one once, its captures taken as section 6 has it, an outer
alias's value evaluated when the run starts. For a join, the reference is of an order
of the loops, as in the joins plan, and of the order of each subquery's own loops.

**The promise**, restated. Where the reference runs without an error, every plan of
the same orders gives the same rows in the same order, **but for this**:

- **A plan that makes a range from a subquery's value runs that subquery when the
  read opens.** The reference runs it when a row first reaches its conjunct. If none
  does, and the subquery fails, the plan fails where the reference gives its rows.
  Where the subquery runs, the two agree.

It holds otherwise because:

- A made read from captured values evaluates nothing that can fail, and its ranges
  hold the rows the conjunct keeps, as a lookup's do.
- A made read from a scalar subquery's value, once the subquery has run, is a read of
  constants.
- A set's ranges hold every row whose column equals a value of the set, and the `IN`
  stays in the filter: it is evaluated for a subset of the rows the reference
  evaluates it for.
- A subquery's run is a plan of its own, to which the same promise applies, with its
  captured values as constants.

**Where the reference fails**, a plan may fail with that error or another, or give
rows: the index-picking plan's section 9, unchanged.

**A statement's result does not depend on how often a subquery is run.** A subquery
reads and never writes, and the transaction's tree does not change while a statement's
rows are read. So running an uncorrelated subquery once is the same as running it for
every row, where it does not fail.

## 14. The stack

Three things recurse on the depth of subqueries, 16 at most by the parser, each on top
of the recursion on an expression's height the layer already has:

- **The planner.** The binder meets a subquery and calls the planner, whose frames
  (`query::checked_with_spans`, and for a join `join::planned`) then sit inside the
  binder's, and bind the subquery's expressions.
- **The executor.** `eval` meets a subquery and calls the executor, whose frames (a
  query's, a join's loops, a grouping's) sit inside the evaluator's.
- **The derived `Debug`, `Clone` and `PartialEq`** of `Bound`, which now holds a plan,
  and of `Node`, which holds `Bound`s.

The parser counts a subquery's height in the height of the expression that holds it
(`MAX_EXPR_HEIGHT`, 128), and a subquery nested through an expression takes three
levels of `MAX_EXPR_DEPTH`, so the tallest expression and the deepest nesting are not
reached together. What a level of subquery costs each of the three is not known.

- **Step 1 checks early**: sixteen scalar subqueries nested, each naming a column of
  the statement's query, planned, formatted, cloned, compared and run on the depth
  test's 1 MiB thread.
- **Step 8 measures**: the depth test's new shapes (section 17) on 448 and 416 KiB,
  where it passes today.
- **If it does not fit**, the step stops and reports what overflows. The remedies, in
  the order I would try them: the planner's and the executor's entry for a subquery
  made functions of their own, not inlined, with their large values boxed; then a
  limit of the layer's on nesting below the parser's 16, `Unsupported` (assumption
  20). Not a larger stack.

## 15. The plan and the executor

**`expr.rs`**: four variants, and `Bound` stays 64 bytes.

```rust
/// The captured value of this number, of the query being run.
Outer(usize),
/// `(subquery)` as a value.
Scalar(Box<Subquery>),
/// `EXISTS (subquery)`.
Exists(Box<Subquery>),
/// `operand [NOT] IN (subquery)`, compared by `by`.
InSubquery {
    operand: Box<Bound>,
    subquery: Box<Subquery>,
    by: By,
    negated: bool,
    span: Span,
},
```

```rust
/// A subquery of an expression: its plan, and what it takes from the query around it.
struct Subquery {
    /// Its number among the statement's subqueries: what a result kept is kept by.
    id: usize,
    /// A `Node::Query` or a `Node::Join`.
    node: Node,
    captures: Vec<Capture>,
    span: Span,
}
```

**`plan.rs`**:

```rust
/// In `Access`: the rows of the ranges of this index that `values` make when the read
/// opens.
Made { index: String, values: Vec<Template>, ids: Ids },

/// In `Source`: a subquery in `FROM`, by the name it goes by.
Derived(Derived),

struct Derived {
    name: String,
    columns: Vec<Column>,
    /// Its number among the statement's subqueries, and its plan.
    id: usize,
    node: Box<Node>,
}
```

The exact shapes are the build's. What is fixed: no variant of `sql::Error` is added;
a plan with no subquery has the `Debug` form of today; a subquery's plan shows where
it stands in the `Debug` form of the plan around it, with its captures and its access,
so that the tests read a subquery's index from it; `Bound` stays 64 bytes; and
`Reading::Held` and the first step of a join take `Access::Made` as they take
`Access::Index`.

**`expr/bind.rs`**: the walk goes into a subquery by calling the check of a query,
which it is given, and `Place::Window`, a `LIMIT`'s and an `OFFSET`'s, which takes no
subquery and no aggregate. The binder is given a planner of subqueries (a trait
object, so that it stays not generic) and, for a subquery, the binder around it. Three
forms more in `bind`'s `match`, each one call. `column`: the search outwards after its
own columns and aliases, in a function of its own, not inlined, as `position` is. The
captures of the query being bound, and its count of subqueries. `Part::Where` and
`Part::On` find an alias, and take no aggregate, an alias of one included. In
**`plan/query.rs`**, `Made` keeps the aliased items whenever an item has an alias, not
only for a query with a key, a `HAVING` or an `ORDER BY`.

**`expr/eval.rs`**: `Env`; `eval`, `is_true` and each form's function take it; four
forms more, each one call.

**`plan/query.rs`**: `check` and `check_parts` over subqueries; `sources` plans a
subquery in `FROM`; `checked_with_spans` takes the binder around it, for a subquery;
the one column a scalar and an `IN` want. **`plan/join.rs`**, **`plan/choose.rs`**: a
derived source; the first step's made read; the shares of section 9.

**`plan/index.rs`**: `Operand` as above, and two forms beside `Compare` and `In`;
`usable_at` and `template` take the three new values; `Template::has_outer` as
section 8 has it; a set's place in the rank; `pick_at` gives `Access::Made` where a
value waits for the read; `ranges_for` takes the captured values and what runs a
subquery, and the rule of the set.

**`plan/order.rs`**: `access` over a made pick; `Place::Window` for the window's
forms. **`plan/write.rs`**: `update` and `delete` are given the statement's text and
the choices, which only `insert` has today: a subquery's planner needs both (a
subquery in `FROM` names a column by its text). Otherwise the walk's places and what
the binder is given.

**`params.rs`**: the numbers settled by the text; `value` by a parameter's span.

**`exec.rs`** and **`exec/`**: the environment in place of the collations through
every read, filter, key, output and assignment; `exec/subquery.rs`, new: a run, the
four forms' use of its rows, the results kept by `id`, and the trait object the
evaluator calls. A made read where `read` and `read_index` and the loops' `open` read
an index. A derived source where a system table's rows are made.

**Built for a rewrite to come** (your instruction, 26 November 2026, assumption 24).
This plan runs a correlated subquery once for each row that reaches it, and makes no
subquery a join. A pass over the plan that does, where it can and where it is cheaper,
is expected later (`docs/remaining_work.md`, section 5, "Correlated subqueries made
joins"). It is not built here, and nothing here is built against it. Six things the
build keeps, each of which a step's report says it kept:

- **Binding is finished before a read is chosen.** A query's sources, its select
  items, its conjuncts (each `ON`'s and the `WHERE`'s, split at their top `AND`), its
  grouping, its tail and its captures are all bound and in hand before `index::pick`,
  the order of the loops or a made read is settled, and nothing chosen about a read
  goes back into a bound expression. `join::planned` is in that shape today. So a pass
  can later stand between the two, take a query and the subqueries bound in it, and
  hand what it makes to the code that chooses the reads, with nothing bound again.
- **A correlating conjunct stays a conjunct until then.** `o.user_id = u.id` in a
  subquery is a `Bound::Compare` of a column and a `Bound::Outer` among the subquery's
  conjuncts, and becomes a made read only when the reads are chosen. It is what a
  join would take as its joining conjunct.
- **The captures are the one road in.** A subquery reads the query around it through
  `Bound::Outer(k)` and its `captures` alone, a made read's `Operand::Captured(k)`
  being the same number. A rewrite puts what `captures[k]` holds, a column or an
  alias's value, where `Outer(k)` stands: one walk of a `Bound` that maps its positions and its captures,
  written once in `expr.rs`, which does not recurse, as `columns` does not.
- **The executor knows a subquery in one place.** `exec/subquery.rs` and the trait
  object the evaluator calls are all that run one. No read, loop, sort or grouping
  rests on a correlated subquery being run once for each row.
- **The tests say which of them hold a result and which hold the way.** `sub_oracle`'s
  first and third checks, `sub_sqlite` and the script files hold a statement's rows to
  the reference, which says nothing of how a subquery is run: a rewrite must pass them
  unchanged. The counts by `exec::note` in `subqueries`, `correlated` and
  `sub_picking` (one run for each row, the rows a run reads) hold this plan's way, and
  each says so in its comment: a rewrite changes those and nothing else.
- **The guide promises the result, not the way.** That a correlated subquery is run
  for each row, what a run reads and that a subquery no row reaches is not run are
  written as what the planner does now and what it costs, beside the reads of a join,
  not among the rules of expressions. The rules are section 4's values and section
  13's promise. A join made of a subquery would read the subquery's table whether or
  not a row reached it, which is assumption 6's exception again, and would give its
  rows in another order, which follows the plan as a join's does.

**Errors.** No new variant:

| Error | From |
| --- | --- |
| `Unsupported` | `a subquery in LIMIT or OFFSET` |
| `Invalid` | `an aggregate in a subquery that reads only the query around it`; `a subquery of more than one column where a value stands`; `a subquery of more than one column after IN`; `a column of no type in a subquery in FROM: write a CAST` |
| `Type` | `` `IN` takes values of one type ``, at the form, for `x` and the subquery's column |
| `Evaluation` | `a subquery of more than one row where a value stands`, at the subquery |
| `Name` | As today, at the name, found in no scope; `Ambiguous` for a column two columns of a derived source have |

Gone: `Unsupported` `a subquery`, `EXISTS`, `IN (subquery)` and `a subquery in FROM`.

## 16. The source

| File | Change |
| --- | --- |
| `src/sql/expr.rs` | Four variants of `Bound`; `Subquery`, `Capture`; `columns` over captures |
| `src/sql/expr/bind.rs` | The walk into subqueries; `Place::Window`; the three forms; the scopes and the captures; an alias in a `WHERE` and an `ON` |
| `src/sql/expr/eval.rs` | `Env`; the four forms |
| `src/sql/plan.rs` | `Access::Made`; `Source::Derived`; the planner of subqueries the binder is given |
| `src/sql/plan/query.rs` | A query checked and planned as a subquery; a derived source |
| `src/sql/plan/index.rs` | The three values and the set; a made pick; the ranges made |
| `src/sql/plan/join.rs`, `plan/choose.rs` | A derived source; a made read at any step; the shares |
| `src/sql/plan/order.rs`, `plan/group.rs`, `plan/write.rs` | The window's place; a made pick under a tail and a grouping |
| `src/sql/params.rs` | Numbers by the text |
| `src/sql/exec.rs`, `exec/join.rs`, `exec/order.rs`, `exec/group.rs` | The environment; a made read; a derived source |
| `src/sql/exec/subquery.rs` | New: runs, and the results kept |
| `src/sql.rs` | The module's documentation |
| `src/sqltest.rs` | `subqueries` in `folders!` |

Nothing in `sqlparse`, `tables`, `collections`, `magoi`, `src/sql/names.rs` beyond a
lookup of a column among a derived source's, `src/sqltest/`, the merge or the stored
formats.

## 17. Tests

**The layer** (`src/sql/tests/`), new topics:

- **`subqueries`**: each form by hand, uncorrelated: a scalar of one row, of none, of
  two (the error and its span), with `LIMIT 1`; its type and a select item's name;
  `EXISTS` over rows, none, `LIMIT 0` and an `OFFSET`, its select items not evaluated;
  `IN` and `NOT IN` over every case of section 4's value (found, not found, a NULL
  `x`, a NULL value, no rows), each type, an INTEGER against REALs, each collation;
  a subquery in each place of section 3's table; run once (`exec::note`) and not at
  all behind an `AND` that is FALSE, an `OR` that is TRUE, a `coalesce` and an empty
  table; the refusals and their order, with spans; nested three deep.
- **`sub_names`**: section 5, line by line: the subquery's own column first, its alias
  hiding an outer table, its select item's alias before an outer column in each part,
  its `WHERE` and its `ON`s among them; an outer alias found from a `WHERE`, an `ON`,
  a key, a `HAVING` and a sort key and not from a select item, a column of the outer
  query before it, its value taken once a run and failing the run; an outer alias of
  an aggregate; an outer aggregate written out not found; `Ambiguous` in the subquery
  not passed outwards, a qualifier found two queries out, an `ON`'s subquery seeing what the `ON`
  sees and no more.
- **`correlated`**: each form naming an outer column; the captures in the plan's
  `Debug` form, one for a column named twice; a column of a query two out; run once
  for each row that reaches it and for the window's rows alone in a select item
  (`exec::note`); in an aggregate query, a key and the shown row; a conjunct holding
  one placed at its table in a join, by every order, and waiting for an outer join's
  group; the aggregate that reads only the query around it refused; outer types and
  collations.
- **`sub_picking`**: the access from the plan's `Debug` form: a captured value, a
  scalar subquery and a set, in each usable form; `Access::Index` unchanged for
  constants; the rank and the 64 with them; a set stopping the walk and staying in
  the filter; the rule of the set at its edge, by the rows read (`exec::note`), both
  sides, with a column before it and with none; a NULL value reading nothing; a
  correlated subquery and an expression over a captured value not usable; a made read
  under a tail, a grouping, an `UPDATE` and a `DELETE`; at a join's first table, a
  held one and a looked-up one.
- **`derived`**: section 10: the columns' names, types and collations; two columns of
  one name; the untyped column refused; nothing outside it seen; run once, and not
  when no row reaches it; its order kept by a one-table query; joined each way, held
  and past the budget; grouped, `DISTINCT`, with a tail; nested 16 deep; as an
  `INSERT`'s source; a subquery in `FROM` of a subquery of an expression.
- **`sub_writes`**: section 12: each place; a subquery reading the target, in the
  `WHERE` and in an assignment, against the rows worked out by hand; a refused
  statement changing nothing; the plan's `Debug` form.
- **`sub_oracle`**: on `oracle`'s twins and `join_oracle`'s tables: random statements
  with one to three subqueries, of each form, uncorrelated and correlated, nested to
  three, in a select item, a `WHERE`, an `ON`, a key, a `HAVING` and a sort key, their
  own `WHERE`s of usable conjuncts (constants, captured values, scalar subqueries,
  sets), others, and `model`'s random BOOLEANs; a share in `FROM`; a share of writes.
  Against a reference written apart: `model`'s evaluator with the three forms, a
  subquery run over the rows in memory by plain loops, lazily, an uncorrelated one
  once. Three checks:
  1. Every query scanned and held, against the reference: exactly, rows, order and
     errors.
  2. The plan chosen, and with every usable read made, at three factors and two
     budgets, against the first wherever the first runs: the same rows in the same
     order; but where the plan fails inside a subquery that makes a range and the
     first never ran that subquery, which is counted, and must happen.
  3. Each correlated subquery of a statement that ran, run again as a statement with
     its captured values written in as constants, for each outer row: the same value.
- **`sub_sqlite`**: some thirty statements against the rows SQLite 3.50.4 gave,
  written into the test, for what the two dialects share: the three forms' values and
  NULLs, the names of section 5, a subquery in each clause, the writes of section 12.

**The layer, extended:**

- **`types`**: each form for every type of `x` and of the subquery's column.
- **`params`**: a `Prepared` with a parameter in a subquery of each kind, two sets of
  values; a bare `?` in a select item before one in a subquery in `FROM`, numbered by
  the text; every numbering the tests have today unchanged.
- **`picking`**, **`held`**, **`order`**, **`joins`**, **`join_picking`**: untouched
  in what they have: the check that a plan with no subquery did not move.
- **`system`**: its one case that pins a subquery in `FROM` refused, rewritten to run;
  a system table in a subquery of each form.
- **`functions`**: its case of a subquery inside a call, rewritten.
- **`halloween`**: `UPDATE t SET x = (SELECT max(x) FROM t) + 1`, and a `DELETE`
  whose `IN` reads the target through the index it deletes from.
- **`atomic`**: a subquery that fails at the last row of an `UPDATE`.
- **`depth`**: scalar subqueries, `EXISTS` and `IN` nested as deep as the parser
  takes, uncorrelated and each naming the statement's column; subqueries in `FROM` 16
  deep; the tallest expression inside the deepest subquery that leaves room for it,
  and as the operand of an `IN`; each in a write too.

**Tests that pin the refusal today, rewritten.** By a search for the four texts:

| File | Expectations |
| --- | --- |
| `sqltests/refused/query.sqltest` | 8: `a subquery in FROM` 3, `a subquery` 3, `EXISTS` 1, `IN (subquery)` 1 |
| `src/sql/tests/functions.rs` | 1 (`a subquery`, inside a call) |
| `src/sql/tests/joins.rs` | 1 (`a subquery in FROM`) |
| `src/sql/tests/system.rs` | 1 (`a subquery in FROM`) |

Where one pinned the order of refusals, a `FULL JOIN`, a `UNION` or a `REGEXP` stands
in the subquery's place, or inside the subquery, which pins that the walk goes in.

**An alias in a `WHERE` and an `ON`** (section 5). Two tests pin `NoColumn` today and
are rewritten to run: `group.rs` ("A `WHERE` finds no alias") and `join_names.rs` ("An
`ON` finds no alias"). A search of `sqltests/` for `NoColumn` showed no script case
that pins it. New cases, in the topics that are there:

- **`select`**, **`names`**: an alias in a `WHERE`, by the rule of names (quoted,
  another case); a column of the name first; two aliases of one name `Ambiguous`; an
  alias of an aggregate `Invalid`, at the name; a select item not finding another's;
  a `LIMIT` finding none; the result against the same statement with the expression
  written out; a write, which has no alias to find.
- **`join_names`**: an alias in an `ON`, of an item on an earlier table, on the
  join's own and on a later one; in a `LEFT` join's `ON`.
- **`picking`**, **`join_picking`**: `WHERE k = 5` and `ON b.a_id = k`, `k` a column's
  alias, answered by the index the column's own name would be; the plan's `Debug`
  form the same as with the column written.
- **`params`**: a parameter in an aliased item named in the `WHERE`, bound once.
- **`model`** or **`oracle`**: a share of the random `WHERE`s written through an
  alias of one of their operands, against the same reference.
- **`depth`**: an alias of the tallest item named in the tallest `WHERE` and `ON`,
  where the bound tree is about twice as tall as the parser lets an expression be,
  as it is for a sort key today.
- **Script files**: `select/query.sqltest` and `joins/inner.sqltest`, in the folders
  that are there, since this is a clause of a query and not a subquery.
- **Breaks**: an alias found before a column in a `WHERE`; an alias found by a select
  item; an aliased item bound again where it is named (a bare `?` then takes a second
  number); an outer alias found from a select item's subquery; an outer alias's value
  evaluated only when the run reads it.

**The script files.** A folder of their own, `sqltests/subqueries/` (assumption 2),
with its line in `folders!`.

| File | New | What goes in it |
| --- | --- | --- |
| `subqueries/scalar.sqltest` | Yes | A scalar subquery in each clause; no row, two rows; its type and name; nested |
| `subqueries/exists.sqltest` | Yes | `EXISTS` and `NOT EXISTS`; `LIMIT 0`; the select items not evaluated |
| `subqueries/in.sqltest` | Yes | `IN` and `NOT IN`, every case of NULL, each type, collations, an INTEGER against REALs |
| `subqueries/correlated.sqltest` | Yes | Each form naming an outer column; the names of section 5; in a join, an outer join and an aggregate query |
| `subqueries/index.sqltest` | Yes | Each made read by its rows, against the same statement on a table with no index |
| `subqueries/from.sqltest` | Yes | Section 10: columns, names, order, joins, grouping, nesting |
| `subqueries/writes.sqltest` | Yes | Section 12, with `@changed` and the rows after |
| `subqueries/system.sqltest` | Yes | The system tables in subqueries of each kind |
| `params/params.sqltest` | No | Parameters in subqueries, numbered by the text |
| `logic/null.sqltest` | No | The three forms' NULLs beside the other forms' |
| `refused/query.sqltest`, `refused/writes.sqltest` | No | The two new refusals, the column counts, and their place in the order |
| `grammar/` | No | Nothing: all of it parses there already |

A case sorts its rows unless the order is what it is about.

**Deliberate breaks**, each made, seen to fail a named test, and put back (the file
touched after):

- A scalar subquery of two rows given its first; of no rows given an error; `EXISTS`
  making its select items; `NOT IN` over a NULL given TRUE; `IN` over no rows given
  NULL for a NULL `x`.
- An uncorrelated subquery run for each row (a count, by `exec::note`); a correlated
  one's result kept after its first run; a subquery run before a row reaches it.
- An outer column found before the subquery's own; an outer alias found; a capture
  read from the subquery's row; a column two queries out read from the query between;
  `Bound::columns` leaving out a capture, so that a conjunct is placed before its
  table.
- An aggregate inside a subquery making the outer query an aggregate query.
- A set's `IN` taken out of the filter; the walk going on past a set's column; the
  set's ranges read past the rule's edge, and not read below it; a NULL captured
  value read as a point; a made read's ids left unsorted under a tail.
- A subquery in `FROM` run twice; seeing the table beside it; its column given
  `binary` in place of its item's collation.
- A bare `?` numbered in the order bound; a parameter of a subquery bound at each run.
- A subquery that fails in a write's gather letting the batch call run; a made read
  left out of an `UPDATE`'s `WHERE`.

## 18. Documentation

- **`docs/client/sql.md`**:
  - The opening and section 4: a new part, "Subqueries", after "Joins": the three
    forms and their values, where one stands, a subquery in `FROM` and its columns,
    correlated and uncorrelated, when and how often each is run and what that costs,
    what is kept in memory, the index that cures a correlated one; the refusals, and
    the order of refusals. How often a subquery is run is written as what the planner
    does now, not as a rule of the dialect (section 15, "Built for a rewrite to
    come").
  - "Reading through an index": the three new values, a made read, the set and its
    rule, that an `IN` of a subquery stays in the filter, and the one exception to the
    promise.
  - "The writes": subqueries in each, and that they see the table as the statement
    found it.
  - Section 5: the forms' types, NULLs and collations beside `IN` of a list (5.2,
    5.3); 5.6, when a subquery is run and what is evaluated for which rows; 5.7, a
    bare `?` numbered by the text; 5.10, an aggregate inside a subquery.
  - Section 6, Names: section 5 of this plan. Section 4's line that "the `WHERE`
    cannot use" an alias, and every other place a search for it shows: where an alias
    is found, by section 5's table. Section 7: a snippet over the system tables.
  - Section 9: subqueries out of what it does not do, and in their place section 20's
    first lines. Section 10: rules on an index for a correlated subquery's column, on
    `NOT IN` and NULL, on `LIMIT 1` with an `ORDER BY` in a scalar subquery, and on a
    join where the order matters.
  - Every snippet run, as `.claude/rules/client-guide.md` says.
- **`docs/client/introduction.md`**, section 4 and its line "subqueries, `UNION` or
  views".
- **`docs/sqltest.md`**, section 10: the folder `subqueries/`, and what `refused/`
  holds.
- **`.claude/rules/sql.md`**: this plan among its plans; subqueries among what the
  layer runs; the four variants, `Env`, `exec/subquery.rs`, `Access::Made`,
  `Source::Derived`, the scopes and the captures; the new tests; "Adding a statement"
  and "Adding a form of expression", where a form's operand can be a subquery and a
  usable form's value one of the new kinds; the stack's new measurement.
- **`.claude/rules/sqlparse.md`**, **`sqltest.md`** and **`client-guide.md`**: their
  lines on what `db::sql` refuses, on the folders, and on what updates `sql.md` (the
  rules of subqueries, `SET_VALUES`).
- **`AGENTS.md`**: the `sql.md` line of "Three kinds of work", the lines on
  `.claude/rules/sql.md` and `sqlparse.md` under "Architecture", and "Plans not built
  yet".
- **`docs/remaining_work.md`**: sections 1, 3 and 5, and section 7's step 6.

## 19. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo
fmt`. No step makes a commit.

1. **An alias in a `WHERE` and an `ON`; and uncorrelated subqueries, evaluated in the
   filter.** First, and apart from subqueries: section 5's table for a query's own
   aliases, with its tests of section 17, and nothing else changed. Then the walk into
   subqueries and its two new refusals; the three forms in the binder, the planner it is given;
   `Subquery`; `Env` through the evaluator and the executor; `exec/subquery.rs` with
   the results kept; the numbers of parameters by the text; `sqltests/subqueries/`
   and its line. Until their steps: a name of the query around a subquery is not
   found (to step 4); a subquery in a write and one in `FROM` stay `Unsupported` (to
   steps 5 and 6), with their texts of today.
   - Tests: the alias's (section 17); `subqueries`; `types`; `params`; the refusals
     rewritten; `subqueries/scalar.sqltest`, `exists.sqltest` and `in.sqltest`.
   - Done when: the checks pass; of the tests that ran a statement before, only the
     two that pin `NoColumn` for an alias were edited; no test of a plan's `Debug` form
     was edited; no test's parameter changed its number; and sixteen scalar subqueries nested plan
     and run on the depth test's thread (section 14).
2. **The reference and the random test.** `sub_oracle`'s first check, for
   uncorrelated subqueries in a query: `model`'s evaluator with the three forms.
   - Done when: the checks pass, and three breaks of section 17's first two lines
     have each failed `sub_oracle`.
3. **Ranges made when a read opens.** `Access::Made`; a scalar subquery's value and a
   set as a usable conjunct's value, on one table and at each step of a join; the
   rule of the set; the shares.
   - Tests: `sub_picking` for the two; `sub_oracle`'s second check;
     `subqueries/index.sqltest`.
   - Done when: the checks pass; `SELECT * FROM users WHERE id IN (SELECT user_id
     FROM orders WHERE total > 100)` shows a made read of the primary key and its
     test counts one row of `users` read by id for each value; the same statement with
     the set past the rule's edge counts a scan; and every plan `picking`, `ranges`,
     `oracle` and `join_picking` make is as before.
4. **Correlated subqueries.** The scopes and the search outwards; the captures and
   `Bound::Outer`; `Bound::columns` and a conjunct's place; a captured value as a
   usable conjunct's value; the aggregate that reads only the query around it.
   - Tests: `sub_names`, `correlated`; `sub_picking` for a captured value;
     `sub_oracle` with correlated subqueries, and its third check;
     `subqueries/correlated.sqltest`.
   - Done when: the checks pass; the opening's select item shows a made read of
     `orders_user` and its test counts, for each row of the result, the rows of that
     user's orders read by id and no other; and the report says, point by point, how
     section 15's "Built for a rewrite to come" was kept.
5. **Writes.** Section 12.
   - Tests: `sub_writes`; `halloween`, `atomic`; `sub_oracle`'s share of writes;
     `subqueries/writes.sqltest`.
6. **A subquery in `FROM`.** Section 10: the source, its columns, its rows kept, its
   reads in a one-table query and in a join, its length.
   - Tests: `derived`; `system`; `sub_oracle`'s share in `FROM`; `sub_sqlite`;
     `subqueries/from.sqltest` and `system.sqltest`.
   - Done when: the checks pass, and `SELECT t.name, c.n FROM system.tables t JOIN
     (SELECT table_name, count(*) AS n FROM system.columns GROUP BY table_name) c ON
     c.table_name = t.name` runs in a script file.
7. **The measurement.** A throwaway example, release build, a local system in the
   single shape, on the development PC and on the laptop server: `users` of 1,000 and
   100,000 rows and `orders` of ten times as many.
   - The opening's `IN`, with its set of 10 to 100,000 values, by its made read and by
     a scan: where the two cross, beside where `n * SEARCH = length` puts it.
   - A correlated `EXISTS` and a correlated scalar `count(*)`, each against the join
     that gives the same rows, with the index and with none.
   - An uncorrelated scalar subquery in a `WHERE`, against the same statement with
     its value written in.
   - **A gate for you**: the report gives the times on each machine and the crossing.
     You decide whether the rule of the set keeps `SEARCH` or takes a number of its
     own; whether `SET_VALUES` moves; and whether one of section 20's first four is
     planned next.
8. **The stack and the deliberate breaks.** `depth`; every break of section 17 not
   yet made.
   - Done when: the checks pass, `depth` passes on 448 and 416 KiB, 10 runs of 10,
     and every break has been made and put back. If `depth` fails on 448 KiB, the
     step stops and reports what overflows before anything is changed to fit.
9. **The guide and the tidy-up.** Section 18, the guide's snippets run,
   `docs/remaining_work.md`.

## 20. Later, and not part of this plan

- **A correlated subquery's result kept by its captured values**, so that a thousand
  orders of one user run the user's subquery once; and **a held table kept between
  the runs** of a correlated subquery, where its read names no captured value.
- **A subquery made a join**, by a pass over the plan: `IN (SELECT ...)` and `EXISTS`
  as a join that keeps each outer row once, so that the planner orders across the
  subquery's edge and can start from the subquery's table. Expected, by your word of
  26 November 2026, and entered in `docs/remaining_work.md`, section 5; section 15
  says what this build keeps for it.
- **A subquery in `FROM` merged into the query around it**, or the `WHERE` around it
  carried inside, so that `SELECT * FROM (SELECT * FROM big) t WHERE t.id = 5` reads
  one row; and its rows not held where it is the first table of the loops. Views will
  want this.
- **A made read in the index's order**: the keys and a `LIMIT` held by an index whose
  first columns have one captured point each, read forwards or backwards under the
  budget, so that "the latest order of each user" reads one row.
- **An estimate of the rows a query gives**, for a subquery in `FROM`'s length and a
  set's size; and **what a conjunct costs to evaluate** weighed in the order of the
  loops. With the statistics of `docs/remaining_work.md`, section 5.
- **A subquery in `FROM` that names the query around a subquery it stands in**, as
  SQLite runs; and `LATERAL`, which is the grammar's first.
- **An aggregate of the query around a subquery** (`(SELECT sum(a.x) FROM b)` as
  SQLite reads it), and an outer aggregate or alias named inside a subquery.
- **A correlated subquery as a range's value** at a later table of a join (`b.k =
  (SELECT max(k) FROM c WHERE c.a = a.id)`), run for each row of the loops.
- **`LIMIT (SELECT ...)`**, which needs a window settled when the statement runs.
- **A set, a subquery in `FROM` and a sort larger than memory.**
- **Row values**, `(a, b) IN (SELECT x, y ...)`, `ANY`, `ALL` and `SOME`: the
  grammar's first.
- **Views** (the next of the order's subqueries), **`UNION`** (step 7), in a subquery
  too.
- **A way to see a plan from SQL**, and **`@plan` in the script files**.

## 21. What I checked

**Read:** `AGENTS.md`; `docs/remaining_work.md`, sections 1 to 3 and 7, and the
entries of section 5 by their headings; `.claude/rules/sql.md`, `sqlparse.md`,
`sqltest.md` and `client-guide.md`; `docs/sql-joins-plan.md`, its opening, sections 1
to 3, 7 to 10 and 12 to 21, its assumptions and the first steps of its Implementation
notes; in `sqlparse/src/ast.rs`, `Query`, `Select`, `TableRef`, `Join` and `ExprKind`;
`src/sql/plan.rs`, `plan/query.rs`, `plan/join.rs`, `exec.rs`, `exec/join.rs`,
`exec/group.rs`, `expr.rs`, `expr/bind.rs` and `params.rs`, whole; `plan/index.rs`,
its opening, `pick_at` and everything from `Operand` on; `plan/write.rs` to `tail_of`;
`plan/choose.rs`, `lengths` and `Problem` to `step`; `expr/eval.rs` to `in_list`;
`names::find`; the opening of `src/sql/tests/depth.rs`; `folders!` in
`src/sqltest.rs`; the guide's headings and its lines 205 to 222 and 1465 to 1482.

**Run:** searches for `subquer`, `EXISTS` and `correlat` in `src/sql/`, `src/sqltest/`,
`sqltests/`, `docs/client/`, `docs/sqltest.md` and every plan in `docs/` (section 17's
table, each file's expectations counted by hand; `docs/client/sql.md` lines 215 to
218, 398, 1468 and 1479 and `introduction.md` line 534 are the ones to rewrite); a
list of every call of `eval`, `is_true` and `keeps` outside the tests (20, in
`exec.rs`, `exec/join.rs`, `exec/order.rs`, `exec/group.rs`, `expr/bind.rs` and
`plan/order.rs`). `git log -1 --format=%h` gave `d32e6e5`. Nothing was compiled.

**Run against SQLite** (3.50.4, through Python 3.14's `sqlite3`, 26 November 2026;
`a (id, x, name)` of 3 rows, `b (id, a_id, y, name COLLATE NOCASE)` of 4 with a NULL
`a_id`, `e` empty; the script is not in the repository):

- **A scalar subquery**: of several rows, the first (`(SELECT y FROM b ORDER BY id)`
  gave 100); of none, NULL; of two columns, `sub-select returns 2 columns - expected
  1`; its column named by its text, an inner `AS` not showing.
- **`IN`**: 1, 1 and NULL for `x` of 10, 20 and NULL against values holding a NULL;
  `NOT IN` 0, 0 and NULL; over no rows 0 and 1 for every `x`, the NULL one too; two
  columns refused; `(1, 2) IN (SELECT 1, 2)` ran, which this dialect's grammar does
  not take.
- **`EXISTS`**: 0 over no rows, 1 over a row of NULL, 0 with `LIMIT 0`, 0 with `LIMIT
  1 OFFSET 9` over four rows; `EXISTS (SELECT abs(-9223372036854775807-1) FROM b)`
  gave 1, with no overflow, where the same call in a `WHERE`'s scalar subquery that a
  row reached raised `integer overflow`; `EXISTS (SELECT nope FROM a)` is `no such
  column`.
- **Laziness**: that overflowing subquery raised nothing behind `0 AND`, nothing over
  the empty table `e`, and nothing in a scalar subquery whose `WHERE` kept no row.
- **An aggregate of the outer query**: `SELECT (SELECT count(a.x) FROM b) FROM a` gave
  one row, 2, and `sum(a.x)` one row, 30: the outer query became an aggregate query.
  `sum(a.x + b.y)` gave a row for each row of `a`. `HAVING 2 = (SELECT count(*) FROM b
  WHERE b.y > count(*))` is `misuse of aggregate`.
- **Names**: `(SELECT id FROM b WHERE b.a_id = a.id ...)` gave `b`'s `id`; a
  subquery's alias `x` was found before `a.x` as a whole sort key, inside `x + 0`, in
  a `GROUP BY` and in a `HAVING`; an outer alias (`id AS k`, then `b.a_id = k`) is `no
  such column`; `FROM b AS a` inside hid the outer `a`; a subquery in an `ON` named a
  table written after it. In a subquery's `WHERE` and in its `ON`, the alias was found
  too: `(SELECT b.y AS x FROM b WHERE x > 150 ...)` under a query on `a` gave 200 for
  every row of `a`, `b.y` compared and not `a.x`.
- **An alias in a `WHERE` and an `ON`**, after your decision: `SELECT y AS x FROM b
  WHERE x > 150` ran, by any case of `x`; `SELECT y AS id FROM b WHERE id = 2`
  compared the column `id`; `count(*) AS n ... WHERE n > 0` is `misuse of aggregate`;
  `SELECT y AS x, x + 1` and `LIMIT x` are `no such column`; of two aliases `x` the
  first was taken; `ON b.a_id * 10 = k` found `a.x AS k`, and `ON k > 150` found `b.y
  AS k` of the table being joined; an alias of a scalar subquery ran in a `WHERE`;
  `UPDATE b SET y = y WHERE x > 1` is `no such column`.
- **An outer alias in a subquery**: `SELECT id AS k FROM a WHERE EXISTS (SELECT 1 FROM
  b WHERE b.a_id = k)` found `k`, for `id + 0 AS k` too, and so did a subquery in an
  `ORDER BY` and in a `HAVING`; the same subquery as a select item is `no such column:
  k`; `id AS y` named in a subquery on `b`, which has a `y`, compared `b.y`.
- **A subquery in a `GROUP BY`, a sort key and an aggregate's argument**, and
  `LIMIT (SELECT 2)`: all ran.
- **A subquery in `FROM`**: two columns of one name came back as `id` and `id:1`, and
  `t.id` took the first; an untyped NULL column ran; an expression's column was named
  by its text and found as `t."x + 1"`; `FROM a, (SELECT y FROM b WHERE b.a_id =
  a.id) t` is `no such column: a.id`; the same subquery inside a correlated subquery
  of `a` ran; its `ORDER BY` kept its order through a one-table query; an alias the
  same as a table's name ran; two of one alias were `ambiguous` at `*`.
- **Collations**: `t.n = 'ann'` matched `'ANN'` where `n` is a `NOCASE` column of the
  subquery, and not where it is `name || ''`; `'ann' IN (SELECT name FROM b)` gave 1
  (the item's `NOCASE`), and `a.name IN (SELECT name FROM b)` did not match (`a.name`'s
  own first); `(SELECT name FROM b WHERE id = 1) = 'ann'` gave 0 either way round: a
  scalar subquery carried no collation.
- **Writes**: `UPDATE a SET x = (SELECT max(y) FROM b WHERE b.a_id = a.id) WHERE id
  IN (SELECT a_id FROM b)`, `DELETE FROM a WHERE x = (SELECT max(x) FROM a)` and
  `INSERT INTO e VALUES (7, (SELECT max(id) FROM a))` each ran as section 12 has it.

**Not checked:**

- **What other databases do, SQLite aside**, none of it looked up. From memory:
  PostgreSQL and the standard make a scalar subquery of more than one row an error,
  refuse two columns of one name in a subquery in `FROM` only when one is named, and
  read an aggregate of outer columns alone as the outer query's.
- **What a level of subquery costs the stack**, in the planner, the executor and the
  derived traits. Nothing was built. Step 1 checks it and step 8 measures it.
- **That `eval`'s frames do not grow** when the collations become an environment: the
  argument is still one pointer, and I did not measure.
- **That `Bound` stays 64 bytes** with `InSubquery`: by my count of its fields it is
  as large as `Compare`, which fits.
- **How the binder best holds the binder around it and the planner it is given**,
  with the lifetimes those need, and what `column` then adds to its frame.
- **That a run can stop a query that sorts or groups early**: I assumed not, and that
  a query with no tail and no grouping can, since `input_rows` and `read` take a
  callback that answers `ControlFlow` today.
- **That the pass which numbers parameters reaches every expression of every
  statement the layer runs.** I listed them from the AST and did not write the walk.
- **`plan/order.rs`, `plan/group.rs`, `exec/order.rs`, `plan/choose.rs` past `step`,
  `expr/eval.rs` past `in_list`, `system.rs` and `names.rs` past `find`**, beyond
  `.claude/rules/sql.md`'s account of them. How `order::access` takes a made pick,
  and how a derived source's rows are best kept beside a system table's, are the
  build's to find.
- **`src/sql/tests/model.rs`, `oracle.rs` and `join_oracle.rs`**: how `sub_oracle`
  takes their generator, their reference and their tables.
- **Every number**: `SET_VALUES`, the share of `EXISTS`, a subquery in `FROM`'s
  1,000 rows, and whether `SEARCH`, measured for a lookup in a join, is the right
  number for the rule of the set. Step 7 measures the last.
- **`docs/client/sql.md`'s text**, past its headings and the lines the searches
  showed; `docs/sqltest.md`, past `.claude/rules/sqltest.md`'s account of it.

## Assumptions

**Decided by you, 26 November 2026**, before the plan was written:

1. **Subqueries run in writes too**: a value of `VALUES`, an assignment, and the
   `WHERE` and sort keys of an `UPDATE` and a `DELETE`. *Other choice:* queries only.
2. **A new folder of script files, `sqltests/subqueries/`.** *Other choice:* the
   folders that are there.
3. **A scalar subquery of more than one row is an error**, when it is run. *Other
   choice:* its first row, as SQLite gave.

**Mine.** Each was put to you with this plan, and you confirmed every one as written on
26 November 2026, question by question, with its other choice beside it.

4. **A subquery is run when an expression that holds it is evaluated**, by the order
   of evaluation of today, and not at all where nothing reaches it. SQLite, run, did
   the same. *Other choice:* every uncorrelated subquery run when the statement
   starts, which is simpler to say and runs what nothing needs.
   **Confirmed by you as written, 26 November 2026.**
5. **An uncorrelated subquery is run at most once a statement and its result kept, in
   memory, outside `HOLD_BYTES`; a correlated one is run each time and nothing is
   kept.** *Other choices:* a correlated one's results kept by its captured values
   (section 20); the results kept counted in the budget.
   **Confirmed by you as written, 26 November 2026.**
6. **A subquery whose value makes a range of an index is run when that read opens**,
   the one exception to the promise that a plan never fails where a scan runs.
   *Other choice:* no range from a subquery's value, so that `WHERE id IN (SELECT
   ...)` and `WHERE id = (SELECT ...)` always scan, which is not what step 6 of the
   order asks.
   **Confirmed by you as written, 26 November 2026.**
7. **The rule of the set**: an `IN` of a subquery stays in the filter, the walk stops
   at its column, and its ranges are read only where `n * SEARCH < length`, decided
   when the read opens. *Other choices:* a fixed number of values, as the 64 is; the
   ranges always read.
   **Confirmed by you as written, 26 November 2026.**
8. **A subquery sees what a name written in its place would find in the queries
   around it, the nearest first, after its own columns and aliases; and in an `ON`
   only what the `ON` sees.** SQLite, run, agreed but in one place: it let an `ON`'s
   subquery name a table written after the `ON`, as it lets an `ON`. *Other choice:*
   an `ON`'s subquery seeing every table, which the joins plan's assumption 2 decided
   against for an `ON`. (The plan first had a subquery's `WHERE` finding no alias and
   looking outside for the name; your decision 25 replaced that, and 28 is what it
   brought for an outer alias.)
   **Confirmed by you as written, 26 November 2026**: an `ON`'s subquery sees what the
   `ON` sees.
9. **An aggregate in a subquery whose argument reads only the query around it is
   refused**, `Invalid`, by the binder. SQLite makes it the outer query's aggregate. *Other choices:* as
   SQLite, which needs an aggregate found in a subquery to change the plan of the
   query around it; or the subquery's own, which would give other rows than SQLite
   for the same text, silently.
   **Confirmed by you as written, 26 November 2026.**
10. **A subquery in a `LIMIT` or an `OFFSET` is `Unsupported`.** SQLite runs it.
    *Other choice:* a window settled when the statement runs, which changes the
    order-and-limit plan's section 5 and what `create_plan` can refuse.
    **Confirmed by you as written, 26 November 2026.**
11. **`EXISTS` evaluates neither its subquery's select items nor its sort keys.**
    SQLite, run, raised nothing from a select item. *Other choice:* the first row's
    outputs made, so that an error in them shows.
    **Confirmed by you as written, 26 November 2026.**
12. **`x IN (SELECT c ...)` compares as `x = c` would, the item's collation counting
    as an operand's; a scalar subquery's value has no collation.** SQLite, run, gave
    a scalar subquery none, and for `IN` took `x`'s and then the item's. Ours differs
    where both are columns of different collations: `Invalid`, as `=` is. *Other
    choice:* `x`'s collation alone for `IN`.
    **Confirmed by you as written, 26 November 2026.**
13. **The three texts of section 4's refusals, and `Invalid` for a wrong number of
    columns**, when the plan is made. *Other choice:* other texts.
    **Confirmed by you as written, 26 November 2026.**
14. **A subquery in `FROM` sees nothing outside itself.** SQLite, run, refused the
    table beside it and ran one that named the query around a subquery it stood in.
    *Other choice:* as SQLite, which makes a subquery in `FROM` correlated, run for
    each run of the subquery around it.
    **Confirmed by you as written, 26 November 2026.**
15. **A subquery in `FROM` is run whole at most once a statement, its rows kept in
    memory outside `HOLD_BYTES`, and nothing is carried into it or out of it.** *Other
    choices:* its rows counted in the budget; merged into the query around it
    (section 20).
    **Confirmed by you as written, 26 November 2026.**
16. **Its columns**: two of one name allowed and `Ambiguous` when named; an untyped
    NULL column `Invalid`; a TEXT column's collation its item's. SQLite, run, took the
    first of two and named the second `id:1`, and ran an untyped column. *Other
    choices:* two of one name refused when the plan is made, as two tables of one name
    are; an untyped column kept as an untyped NULL wherever it is named.
    **Confirmed by you as written, 26 November 2026.**
17. **The estimate's numbers**: a subquery in `FROM` taken to have 1,000 rows, its
    `LIMIT` if less, 1 for one group; an `IN` of a subquery weighed as an `IN` of ten
    values (`SET_VALUES`); `EXISTS` keeping half; and what a conjunct costs to
    evaluate not weighed. None is measured. *Other choice:* an estimate of the rows a
    query gives (section 20).
    **Confirmed by you as written, 26 November 2026.**
18. **A made read is never read in the index's order.** *Other choice:* in this plan,
    for an index whose first columns each have one captured point (section 20's
    fourth).
    **Confirmed by you as written, 26 November 2026.**
19. **A bare `?` is numbered by where it stands in the text, by a pass before
    anything is bound.** No statement that runs today changes. *Other choice:* the
    order bound, a subquery in `FROM`'s parameters then numbered before the select
    items'.
    **Confirmed by you as written, 26 November 2026.**
20. **The layer nests subqueries as deep as the parser, 16.** If step 8 shows it does
    not fit the stack the layer is measured on, a lower limit of the layer's is put
    to you there.
    **Confirmed by you as written, 26 November 2026.**
21. **A correlated subquery, and an expression over captured values, is never a
    range's value.** *Other choice:* section 20.
    **Confirmed by you as written, 26 November 2026.**
22. **A run has the statement's budget of held tables for itself**, each run of each
    subquery, so a statement's held tables together can pass 64 MiB while a subquery
    runs inside a join. *Other choice:* one budget a statement, which a subquery
    deep in a join would find spent.
    **Confirmed by you as written, 26 November 2026.**
23. **For the tests, the planner's choices** (`Choices`, the joins plan's assumption
    28): `reads` is taken by every query of a statement, so that `Held` is the
    reference; `order` `Written` and `Chosen` by every query, `Given` and the lengths
    given by the statement's query alone.
    **Confirmed by you as written, 26 November 2026.**

**Decided by you, 26 November 2026**, after the plan was written:

24. **No subquery is made a join in this plan, and the build keeps the way open for a
    pass that will**: correlated subqueries will probably go through an optimizer on
    the plan at some point. Section 15's "Built for a rewrite to come" is what the
    implementor keeps, and the idea is entered in `docs/remaining_work.md`, section
    5. *Other choice, which I offered and you declined:* the rewrite as a step of this
    plan.
25. **A `WHERE` finds a select item's alias, as SQLite's does**, in every query, a
    subquery's and a statement's own. Your decision, which reverses the expressions
    plan's section 3 ("the `WHERE` cannot use it"): you said that rule was wrong and
    should not have been agreed to. I had put it to you for a subquery's `WHERE` alone
    and recommended refusing the name; the plan had it looked for outside.

**Brought by decision 25, mine, and confirmed by you as written the same day:**

26. **An `ON` finds an alias too**, of any select item, as SQLite ran. *Other choice:*
    a `WHERE` alone, an `ON` staying as the joins plan has it.
    **Confirmed by you as written, 26 November 2026.**
27. **How it is found**: a column first, as SQLite ran; two aliases of one name
    `Ambiguous`, where SQLite took the first; one that holds an aggregate `Invalid`,
    as SQLite's `misuse of aggregate`; none found by a select item or a `LIMIT`, as in
    SQLite. All but the second are SQLite's; the second is the rule a key, a `HAVING`
    and a sort key have today. *Other choice:* the first of two, as SQLite.
    **Confirmed by you as written, 26 November 2026**: `Ambiguous` everywhere, over the
    first of two as SQLite has it, which I had recommended.
28. **A subquery sees an alias of the query around it where a name in its place would
    find one**, as SQLite ran, and the alias's value is taken when the subquery is
    run, once a run, whether or not the run reads it. *Other choices:* no outer alias
    in a subquery (`NoColumn`), which keeps a capture a bare column and departs from
    SQLite; or the alias's expression copied into the subquery and evaluated where it
    is read, which a made read cannot take as a value that cannot fail.
    **Confirmed by you as written, 26 November 2026.**

## Implementation notes

### Step 1: an alias in a `WHERE` and an `ON`; uncorrelated subqueries in the filter

Built on 26 November 2026, with more than the step asked for: the search outwards and the
captures (step 4's code) and the writes' plumbing (step 5's) went in with it, since the
binder, the `Env` and the executor's runner had to take their final shape anyway; their
tests are their steps'.

- **An alias in a `WHERE` and an `ON`**: `Part::Where` and `Part::On` find an alias
  after a column, an alias of an aggregate refused with the part's own text (the
  binder's `refusal`, "an aggregate function in `WHERE`" for a `WHERE`, `OUTSIDE` for an
  `ON`); `Made` keeps every aliased item. The search for a name is `Binder::resolve`, a
  function of its own, not inlined: a column, then an alias where the part finds one,
  then the query around it through `Around::Query`'s `Enclosing`.
- **The shapes**: the statement's state is `params::Uses`, which gained the numbers of
  the bare `?`s by the text (`Params::uses_of`, one walk with a list of its own) and the
  count of subqueries (`next_subquery`). The planner's context is `plan::Cx` (the
  transaction, the text, the values, the choices), which is the trait object `Plans`
  the binder plans a subquery through; `Choices::for_subqueries` drops a given order
  and lengths. A binder holds `Around` (the statement's uses, or the query around it)
  and the planner; `Around::shorten` lets a binder live for less than what is around it.
  A planned query is `plan::Planned`: its node, each result column's collation
  `Origin` and its item's span. The executor's `exec::query_each` gives a query's rows
  to a callback that can stop them, and `exec/subquery.rs`'s `Runner` is the
  `Subqueries` trait object of every `Env`; `Kept` holds an uncorrelated subquery's
  value, `EXISTS` or set by its number.
- **`EXISTS`**: its plan's outputs and sort keys are dropped when it is bound, the
  outputs kept for a `SELECT DISTINCT`, whose rows they decide (the plan left that
  case unsaid).
- **Spans**: a refusal "at the subquery" of an `IN`'s is at the whole form, since the
  AST gives a subquery no span of its own.
- **Tests edited that ran a statement before**: `group.rs` and `join_names.rs` (the two
  of section 17), and one the plan's search missed, the script case
  `an-alias-names-the-column-and-nothing-else` of `select/query.sqltest`, which pinned
  `NoColumn` for `WHERE n = 1` and now runs (renamed
  `a-where-finds-an-alias-after-a-column`). The refusals rewritten: five of
  `refused/query.sqltest` (a `REGEXP`, a `FULL JOIN`, a `UNION` and a position in
  `GROUP BY` inside the subquery), and `functions.rs`'s. No test of a plan's `Debug`
  form and no parameter's number changed.
- **Tests**: `subqueries` (each form, the places, the runs counted, the refusals and
  their order, nesting, `size_of::<Bound>() == 64`), `types`
  (`every_subquery_form_for_every_type`), `params` (an alias's parameter bound once,
  parameters in each kind of subquery), the alias's in `names`, `join_names`,
  `picking` and `join_picking`, `subqueries/scalar.sqltest`, `exists.sqltest` and
  `in.sqltest`, and the two refusals in `refused/`. Sixteen scalar subqueries nested,
  each naming the statement's column, plan and run in `depth` on 1 MiB, and passed on
  448 and 416 KiB at a first try.

### Step 2: the reference and the random test

`sub_oracle` (built after steps 3 to 6, so that it holds them all): a small language of
the test's own over `model`'s expressions (`X`: a `model` conjunct, a comparison of a
column with a scalar subquery or with an outer column, `EXISTS`, `IN`, a select item's
scalar), on `oracle`'s twins of 24 of `model`'s rows. One to three subqueries a
statement, nested to three, each with `oracle`'s usable conjuncts, `model`'s random
BOOLEANs, comparisons with a captured value and subqueries of its own; one in two
correlated, one or two queries out. Shares: a subquery in `FROM` as the statement's
source, a join of the twin to itself with the conjuncts in the `ON`, `DELETE` and `UPDATE
... SET i = (scalar)`. The reference runs every query over the rows in memory by plain
loops, lazily, an uncorrelated subquery once and its result kept, and its comparisons
through `model`'s evaluator on literals with the column's collation. The three checks
are the plan's: 250 statements, of which about 225 run and 25 fail alike, about 40 times
the exception of assumption 6 (planted one statement in twenty, a scalar subquery of every
row in an index's range behind a conjunct no row passes), and about 100 values of
correlated select items run again with their captured values written in; about 15
seconds. `SUB_ORACLE_SEED` and `SUB_ORACLE_N` change the seed and the count; seeds 1 to 8
and 10 to 29 were run besides the one kept.

- **Where it departs from section 17**: no key of a `GROUP BY`, `HAVING` or sort key holds
  a subquery here (the reference has no grouping); those places are the topic tests'
  (`correlated`, `sub_names`, `subqueries`) and the script files'. A join's share is of
  the twin to itself, `p` and then `m`, the order of the loops written for both checks,
  since the promise is of one order; its reference evaluates the conjuncts that read no
  row first, as a join places them at its first table (`docs/sql-joins-plan.md`, section
  5), which seed 3 showed: the first reference had them in the order written.
- The three breaks the step asks for were made with the others, at step 8.

### Step 3: ranges made when a read opens

- `Access::Made { index, values, ids }`; `index::Operand` gained `Captured(k)` and
  `Scalar(subquery)`, and `Form` gained `Value { op, value, by }` (a comparison with one
  of them) and `Set { subquery, by }`, beside `Compare` and `In`, so that a lookup of today
  keeps its `Debug` form. `Template::has_outer` reads the joined row; `Template::waits` is
  a value known when the read opens.
- `pick_at` asks `made_pick` first: only where a conjunct's template waits does it rank
  the indexes by the shapes of `look_up` (`index::best`, shared), and only where the best
  takes a waiting template is the access made; otherwise the pick of today runs as it
  did. A set's column counts as a range of both bounds, ends the walk and is not counted
  in the 64; the set keeps its conjunct in the filter (`leaves: false`).
- When the read opens, `index::ranges_for` (now of the joined row and an `Env`, giving
  `Made::Nothing`, `Scan` or `Ranges`) puts the values in, runs a scalar subquery or a set
  through the `Env`'s `Subqueries` (the trait's `set`), and reads the table's length only
  for a set: its points are taken where `n * SEARCH < length`, else its column is left
  out, the table scanned where nothing is left. `exec::made` serves a one-table read and
  a join's held step; a lookup's cursor calls `ranges_for` for each outer row.
- `order::access` makes a made read `Sorted` under a tail, its keys kept;
  `group::in_row_id_order` the same. `plan/choose.rs`: `SET_VALUES` (10), the shares of
  section 9, and a set taken as `SET_VALUES` ranges in a read's cost.
- Tests: `sub_picking` (each form, the rank, the 64, the rule at its edge both sides, a
  column before the set, a NULL value, what is not usable, a tail, a grouping, the
  writes, each step of a join), `subqueries/index.sqltest`, and `sub_oracle`'s second
  check. Done when: the opening's `IN` is a made read of `users_pkey`, counted at one row
  of `users` by id for each value (two, on 1,000 users) and a scan past the rule's edge;
  no expectation of `picking`, `ranges`, `oracle` or `join_picking` changed (`oracle` and
  `join_picking` gained an arm each for the new variant in a `match` of theirs).

### Step 4: correlated subqueries

Its code went in with step 1: `Binder::resolve` and the `Enclosing` the query around a
subquery is (`Capturing`: the parent binder, the captures, a key each so that a column, an
alias or an outer value named twice is one capture); `Bound::Outer`; `Capture::Column`,
`Outer` and `Alias`, the alias's value evaluated when the run starts
(`Runner::captured`); `Bound::columns` over the captures, an alias's value's included;
`Bound::reads_outer` and the refusal `ONLY_AROUND`, when an aggregate's argument is bound.

- Tests: `sub_names`, `correlated`, `sub_picking`'s captured value, `sub_oracle` with
  correlated subqueries and its third check, `subqueries/correlated.sqltest`. Done when:
  the opening's select item is a made read of `orders_user` with no filter left, one
  capture, counted at each user's 20 orders by id and no other row (60 rows by id, and the
  users' range of 3 rows by a walk).
- **Built for a rewrite to come**, point by point. (1) Binding is finished before a read
  is chosen: a query's items, `ON`s, `WHERE`, grouping and tail are bound, with their
  subqueries planned, before `index::pick`, the loops' order or a made read; nothing
  chosen about a read goes back into a bound expression. (2) `o.user_id = u.id` in a
  subquery is a `Bound::Compare` of a column and a `Bound::Outer` among its conjuncts until
  `pick_at` makes it a template. (3) A subquery reads the query around it through
  `Bound::Outer(k)` and `Subquery::captures` alone, `Operand::Captured(k)` the same number;
  the walk that maps them is not written, having no caller, but `Bound::captures` and
  `Bound::operands`, the non-recursive parts it would stand on, are. (4) The executor runs
  a subquery in `exec/subquery.rs` alone, through the `Subqueries` trait object of each
  `Env`; nothing in the reads, the loops, the sorts or the grouping rests on how often one
  runs. (5) The checks of results (`sub_oracle`'s first and third, `sub_sqlite`, the
  script files) say nothing of the way; the counts by `exec::note::runs` and
  `exec::note::take` in `subqueries`, `correlated`, `derived` and `sub_picking` say in
  their module comments that they hold this plan's way. (6) The guide's part is step 9's.

### Step 5: writes

Its code went in with step 1: `write::update` and `delete` take the planner's `Cx`, with
the statement's text and choices, and each write's gather runs under a `Runner` of its
own, dropped before the batch call. Tests: `sub_writes`, `halloween`
(`a_subquery_reads_the_target_as_the_statement_found_it`, its `DELETE` read through the
index it deletes from, 300 rows so that the set's two points are read), `atomic`,
`sub_oracle`'s writes, `subqueries/writes.sqltest`.

- **A departure from SQLite, found by `sub_sqlite`'s run**: `UPDATE a SET x = (SELECT
  sum(o.x) FROM a o WHERE o.id <> a.id)` gives 50, 80 and 130 in SQLite, whose subquery
  reads the rows the statement has already written, and 50, 40 and 30 here, every row as
  the statement found it (section 12). It is written into `subqueries/writes.sqltest` and
  the guide, and left out of `sub_sqlite`.

### Step 6: a subquery in `FROM`

- `Source::Derived(Box<Derived>)` (its alias, its columns, its number, its node).
  `query::sources` plans one in its place (`derived`), with nothing around it and the
  statement's uses, and `check_parts` checks it whole where the walk meets it. A column
  is its result column's name and type; a TEXT one takes its item's collation as a
  `Column::collate`, or none: a stored table's TEXT column always has one, so
  `Binder::column_typed` reads a column with none as having no origin, and `*`'s origins
  likewise. A qualified name is found among a source's columns by `names::column_among`,
  so that two of one name are `Ambiguous` (for a table the two lookups agree).
- `Runner::derived` (the trait's `derived`) runs it once a statement, when it is first
  read, and keeps its rows by its number; `exec::read` and a join's `open` read them from
  what is kept, a held one read again past the budget at no run. `choose::lengths` gives
  it 1 for one group, else `UNCOUNTED_ROWS` or its `LIMIT` if less.
- Tests: `derived`, `system` (`system_tables_in_subqueries`; its pinned refusal rewritten
  with a `FULL JOIN` inside the subquery), `joins` (a `UNION` inside), three cases of
  `refused/query.sqltest`, `sub_oracle`'s share, `sub_sqlite`, `subqueries/from.sqltest`
  and `system.sqltest`. Done when: step 6's statement runs in `from.sqltest`
  (`a-system-table-joined-to-a-grouped-one`).

### Step 7: the measurement, and the gate

A throwaway example (`examples/sub_measure.rs`, deleted from the repository after the runs;
a copy stays on the laptop server, in `~/db_work/db-subqueries/examples/`), release build, a
local system in the single shape, on the development PC and on the laptop server (its output
in `~/db_work/results/sub_measure.txt`). `users<U>` of 1,000 and 100,000 rows on their
primary key; `orders<U>` of ten times as many, order `i` of user `i % U + 1` and of total
`i`, with indexes on `user_id` and on `total`; `bare1000`, the orders of 1,000 users with no
index. The best of three runs. A row walked: 253 ns on the PC, 346 on the server.

**The opening's `IN`**, `SELECT count(*) FROM users<U> WHERE id IN (SELECT user_id FROM
orders<U> WHERE total <= n)`, a set of `n` values, against the same with `id + 0`, which is
no range's value and scans; the set's subquery alone timed apart. In seconds, the server's
(the PC's in brackets), and what a point of the made read cost, the set's subquery left out,
in rows walked:

| U | n | The set alone | Made read | Scan | A point |
| --- | --- | --- | --- | --- | --- |
| 100,000 | 10 | 0.0005 (0.0002) | 0.0010 (0.0005) | 0.0430 (0.0294) | 144 (122) |
| 100,000 | 100 | 0.0029 (0.0015) | 0.0083 (0.0044) | 0.0490 (0.0330) | 154 (115) |
| 100,000 | 300 | 0.0087 (0.0045) | 0.0246 (0.0122) | 0.0582 (0.0367) | 153 (102) |
| 100,000 | 999 | 0.0293 (0.0150) | 0.0833 (0.0409) | 0.0836 (0.0487) | 156 (103) |
| 100,000 | 1,000 | 0.0307 (0.0155) | 0.0810 (0.0464) | 0.0835 (0.0474) | scanned |
| 100,000 | 10,000 | 0.315 (0.149) | 0.382 (0.186) | 0.352 (0.186) | scanned |
| 1,000 | 10 to 1,000 | | as the scan | | scanned |

At 1,000 values and past, the rule (`n * 100 < length`, an edge at 1,000 values here and at
10 on 1,000 users) scans, and the two columns are one read. **The crossing**: on the server
the made read of 999 values and the scan cost the same, 0.083 s, so the rule's edge is where
the two cross; on the PC the made read is still 16% cheaper at 999, and the crossing is at
about 1,050. A point costs some 145 to 155 rows walked on the server and 100 to 120 on the PC:
a search of the index and a row read by its id, as a lookup's.

**Correlated subqueries against the joins that give the same rows**, in seconds, the
server's (the PC's): `EXISTS` against `count(DISTINCT u.id)` of the join, a scalar `count(*)`
against `count(*)` of the join.

| U | Index on `user_id` | `EXISTS` | Its join | `count(*)` | Its join |
| --- | --- | --- | --- | --- | --- |
| 1,000 | yes | 0.035 (0.018) | 0.161 (0.084) | 0.164 (0.083) | 0.157 (0.081) |
| 1,000 | no | 0.192 (0.135) | 0.257 (0.129) | 3.43 (2.52) | 0.256 (0.127) |
| 100,000 | yes | 8.35 (4.03) | 35.8 (17.9) | 37.0 (17.8) | 35.7 (17.7) |

With the index, a correlated subquery costs what the join costs (a lookup for each user),
and `EXISTS`, which stops at its first row, less than a join that keeps every pair to count
them. With none, the correlated `count(*)` scans `orders` for each user, 10^7 rows walked,
13 times the join, which holds `orders` and tries each pair at about 0.3 a row; `EXISTS`
stops early and stays near the join.

**An uncorrelated scalar subquery in a `WHERE`**, `total > (SELECT max(total) - d FROM
orders)`, against its value written in, both through `orders_total`: on 1,000,000 orders,
0.592 s against 0.0029 for a range of 100 rows (0.436 against 0.0016 on the PC), and 1.34
against 0.67 for every row. The difference is the subquery's own query, a scan of the orders
for `max`, run once; the made read adds nothing to the range.

**For the gate (the user's)**: whether the rule of the set keeps `SEARCH` (100) or takes a
number of its own: measured, the crossing is at the rule's edge on the server and a little
past it on the PC. Whether `SET_VALUES` (10) moves: nothing here measures it, as it weighs a
set in the estimate's order of a join's tables, not a read. Whether one of section 20's
first four is planned next: a subquery made a join pays where the correlated column has no
index (13 times here); a correlated result kept by its captured values would pay where outer
rows repeat a value. Built as `SEARCH` and `SET_VALUES` are, the gate left open; steps 8 and
9 went on. **Passed** on 26 November 2026: you kept both numbers as built for now, to revisit
after or during the query optimization work (`docs/remaining_work.md`, section 8), which lists
section 20's first four too; none is planned next.

### Step 8: the stack and the deliberate breaks

**The stack.** `depth` gained the subqueries of section 17: scalar subqueries, `EXISTS` and
`IN` nested 16 deep, each uncorrelated and each naming the statement's column; subqueries in
`FROM` 16 deep; a chain of 124 `+` inside four subqueries, and of 126 as an `IN`'s operand; an
`UPDATE` and a `DELETE` of subqueries nested 16 deep; and an alias of the tallest item (126
`+`) named in the tallest `WHERE` and `ON` (126 more), a bound tree of some 250 levels. On 1
MiB all pass. **On 448 KiB the test fails, and the step stopped there** as it says, nothing
changed to fit: one shape overflows, the alias of the tallest item named in the tallest `ON`
(`SELECT v.i + v.i ... AS k FROM u v JOIN u ON k + u.i ... = u.i`), in the planner (a
throwaway probe ran each phase on its own thread: planning overflows, and the run, which plans;
`{:?}`, `{:#?}`, the clone, the comparison and the drop of the plan fit), and passes on 512
KiB, 10 runs of 10. Without it every shape passes 10 runs of 10 on 448 and on 416 KiB,
every subquery shape among them, so sixteen nested subqueries fit the stack the layer is
measured on. The shape is not a subquery's: it is the alias in an `ON` of step 1, whose copy
of the item doubles the tree's height, planned below `join::planned`'s frame, which is larger
than `query::checked_with_spans`' (the same alias in a one-table `WHERE` fits). For the user:
keep the shape and the measurement as they stand, or give it a remedy (a shorter chain in the
test, which only the test makes; or a smaller frame for `join::planned`). **Kept as it stands**,
by your decision of 26 November 2026: the shape stays in `depth`, which passes on the 1 MiB it
runs on and fails when measured on 448 KiB; the chain is not shortened and `join::planned`'s
frame not made smaller.

**The deliberate breaks**, each made, seen to fail the tests named, and put back byte for
byte, the file touched after (a script in the scratchpad, not kept):

| Break | Failed |
| --- | --- |
| A scalar subquery of two rows given its first | `subqueries::a_scalar_subquery`, `sub_oracle` |
| Of no rows given an error | `subqueries::a_scalar_subquery` |
| `EXISTS` making its select items | `subqueries::exists` |
| `NOT IN` over a NULL given TRUE | `subqueries::in_a_subquery`, `sub_oracle` |
| `IN` over no rows given NULL for a NULL `x` | `subqueries::in_a_subquery` |
| An uncorrelated subquery run for each row | `subqueries::how_often...`, `derived::run_once...` |
| A correlated one's result kept after its first run | `correlated::each_form...`, `sub_oracle` |
| A subquery run before a row reaches it (an `AND` evaluating every operand) | `subqueries::how_often...` |
| An outer column found before the subquery's own | `sub_names::the_subquerys_own_names_first` |
| An alias found before a column | `names::a_where_finds...`, `sub_names::an_outer_alias` |
| An alias found by a select item | `names::a_where_finds...`, `sub_names::an_outer_alias` |
| An outer alias found from a select item's subquery | `sub_names::an_outer_alias` |
| An outer alias's value evaluated only when the run reads it | `sub_names::an_outer_alias` |
| A capture read from the subquery's row | `correlated::each_form...`, `correlated::the_captures` |
| A column two queries out read from the query between | `correlated::the_captures`, `sub_names::ambiguous...` |
| `Bound::columns` leaving out a capture | `correlated::a_conjunct_in_a_join` |
| An aggregate inside a subquery making the outer query an aggregate query | `subqueries::the_refusals_and_their_order` |
| A set's `IN` taken out of the filter | `sub_picking::the_rule_of_the_set_at_its_edge`, `sub_oracle` |
| The walk going on past a set's column | `sub_picking::the_rank_and_the_64` |
| The set's ranges read past the rule's edge, and not below it | `sub_picking::the_rule_of_the_set_at_its_edge` |
| A NULL captured value read as a point | `sub_picking::a_null_value_reads_nothing` |
| A made read's ids left unsorted under a tail | `sub_picking::a_made_read_under...` |
| A subquery in `FROM` run twice | `derived::run_once...` |
| Its column given `binary` in place of its item's collation | `derived::its_collations` |
| A bare `?` numbered in the order bound | `derived::nested...`, `sqltest::params` (not `params`, whose cases number alike either way) |
| A subquery that fails in a write's gather letting the batch call run | `sub_writes::a_refused_write...`, `atomic::a_subquery...` |
| A made read left out of an `UPDATE`'s `WHERE` | `sub_writes::the_plan`, `sub_picking::a_made_read_under...` |

The first try of four of them showed gaps, each closed before the break was made again: the
set's `leaves` was read by nothing (the break is in `shape`, which keeps a set out of
`answered`); no test had a point on the column after a set's (`the_rank_and_the_64` gained
`k IN (SELECT ...) AND b = 4`); no table of `sub_picking` held a NULL in an indexed column
(`a_null_value_reads_nothing` gained one, with a captured NULL); and no `LIMIT` alone read a
set of two points (`a_made_read_under...` gained one on `orders`).

**Not made**, three, each with no path in the code to break without building one: an aliased
item bound again where it is named (an alias holds its bound value, not its expression); a
parameter of a subquery bound at each run (a run takes a plan, whose parameters are
constants); and a subquery in `FROM` seeing the table beside it (its binder is made in
`query::sources`, before the binder of the query it stands in).

### Step 9: the documentation

Each file section 18 names: `docs/client/sql.md` (a part "Subqueries" after "Joins", with a
snippet; "Reading through an index", the writes, sections 5.2, 5.3, 5.6, 5.7, 5.10, 6, 7 (a
snippet over the system tables), 9 and the rules), `docs/client/introduction.md` section 4,
`docs/sqltest.md` section 10 (`subqueries/` and what `refused/` holds), `.claude/rules/sql.md`,
`sqlparse.md`, `sqltest.md` and `client-guide.md`, `AGENTS.md` and `docs/remaining_work.md`
(sections 1, 3 and 5, and section 7's step 6); and the module documentation of `src/sql.rs` and
`src/sql/exec.rs`. Both snippets of the guide were run as `.claude/rules/client-guide.md` says,
each in a throwaway example deleted after, and gave what the guide shows.

One departure from SQLite the build found, and the guide, `sqltests/subqueries/writes.sqltest`
and `docs/remaining_work.md` section 3 say: an `UPDATE` whose subquery reads the table it writes
sees the table as the statement found it (section 12), so `UPDATE a SET x = (SELECT sum(o.x) FROM
a o WHERE o.id <> a.id)` over 10, 20 and 30 gives 50, 40 and 30, where SQLite 3.50.4 reads the
rows it has already written and gives 50, 80 and 130. You accepted it on 26 November 2026, as the
SQL standard has it.

The script files: `subqueries/`, 29 tests in eight files, and tests added to `select/query`,
`joins/inner`, `logic/null`, `params/params` and `refused/` (each file); 408 tests in all.

### The review

One reviewer, given the plan and the working tree, ran some 130 statements as throwaway script
files and the findings against SQLite 3.50.4. Four findings:

- **An `ON` inside a group that names an alias of a later table dropped rows**, fixed. `SELECT
  c.x AS z ... FROM a LEFT JOIN b ON b.k = a.k AND z < 50, c` placed the conjunct at `c`, after
  the group's match was decided, so a row of `a` that matched nothing was dropped where it
  should have kept its NULLs; the same through a subquery that captures the alias, and with
  `RIGHT JOIN`. Section 5's "An `ON` sees every alias" was checked against SQLite on an inner
  join only, where the conjunct is a `WHERE`'s. Now `join::planned` refuses, at the `ON`, an
  `ON` inside a group (an outer join's own, or one written before a `RIGHT JOIN`: `Layout::inside`)
  whose bound value reads a table written after it: `Invalid`, `an ON of an outer join, or
  inside one, that reads a table written after it` (`join::AFTER_ON`). SQLite, run, refuses all
  five shapes the tests hold (`ON clause references tables to its right`) and runs an inner
  join's that no `RIGHT JOIN` follows, as the layer does. Tests:
  `join_names::an_outer_joins_on_reads_no_later_table` (five shapes; it fails with the check
  taken out) and a pair added to `an_on_finds_a_select_items_alias`, and
  `joins/outer.sqltest`'s `an-on-reads-no-later-table`; the guide's "Joins" says so. It
  narrows assumption 26 (an `ON` finds an alias, of an item on a later table too) to an `ON`
  outside every group. The depth test's shapes were measured again after it: every shape but
  the known one passes 3 runs of 3 on 448 and on 416 KiB, and the known one still overflows on
  448 and passes on 512; `sub_oracle` passes on seeds 1 to 8.
- **In a subquery's `ON`, a name of a later table of the subquery's `FROM` was looked for
  outside**; changed by your decision of 26 November 2026. As built, `(SELECT count(*) FROM c
  JOIN b ON b.a_id = x / 10 JOIN a d ON d.id = b.a_id)` under a query on `a` compared the
  outer `a.x`, 4, 2 and 0, where SQLite 3.50.4 takes `d.x` and gives 6 for each row; it
  followed the joins plan's rule (an `ON` sees the sources up to its table; its assumption 2)
  and this plan's scopes (a name not found is looked for outside), as a lexical scope would,
  but the same `ON` at the top is `NoColumn`, so wrapping a query in a subquery could change
  what a name means. Qualified, `d.x` was `NoTable`, or the outer `d`'s where a query around
  goes by `d`. Put to you with three choices (as built; the error it is at the top; SQLite's,
  the later table's column), you chose the second. `Binder::resolve` now looks outside only
  for a name that no source written after the `ON` has (`Binder::later_has`: a qualifier one
  of them goes by, or a bare name a column of one of them has), so `x` is `NoColumn` and
  `d.x` `NoTable`, whether or not a query around goes by `d`, and from a subquery in that
  `ON` too; a name none of them has is looked for outside as before. It narrows section 5
  (a name not found is looked for outside) for an `ON`. Pinned in
  `sub_names::ambiguous_qualifiers_and_what_an_on_sees`, which held the four as built and now
  holds the refusals, a name the later table lacks still found outside, and the conjunct
  written in the later table's `ON` giving SQLite's 6; the guide's "Subqueries" says so.
  Measured again after it: every shape of the depth test but the known one passes 3 runs of
  3 on 448 and on 416 KiB, the known one overflows on 448 and passes on 512, as before, and
  `sub_oracle` passes on seeds 1 to 6.
- **A lookup that takes a set re-cuts it for each outer row**, not changed: `ranges_for` reads
  `Tx::index_len` and sorts and dedups the set's points again for each outer row of a join. A
  run's searches (`n * SEARCH`) outweigh the sort; kept as it is.
- **`expr` and `plan` name each other** (a subquery holds a `plan::Node`, the binder calls
  `plan::query::check`), not changed: inside `sql`, so not against the layering rule, and the
  `Plans` trait keeps the binder from planning itself.

What the reviewer ran and found right: the three-valued logic of every form, correlated and not;
some 40 made reads against the same statement on a table with no index; the scopes, the
captures (two deep, from joined rows, from NULL-filled rows, from group rows), what is kept,
writes whose subqueries read the target, the parameters' numbers, a subquery in `FROM`'s
columns, and no reachable panic.
