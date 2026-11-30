# `EXPLAIN`: design plan

This is a plan for showing a statement's plan as text in `db::sql`: the first point of
`docs/remaining_work.md`, section 8 ("A way to see a plan comes first"), and the
`EXPLAIN` of `docs/sql-layer-plan.md`, section 15. Today the one view of a plan is the
`Debug` form of what `sql::create_plan` returns, which shows positions where a reader
wants names, and which no statement can ask for.

```text
EXPLAIN SELECT u.name, o.total FROM users u JOIN orders o ON o.user_id = u.id
WHERE o.total > 100 ORDER BY o.total DESC LIMIT 10

plan (TEXT), a row a line
---------------------------------------------------------
limit 10
  sort o.total DESC
    join
      scan users AS u
      lookup orders AS o
        index orders_user, for each outer row: user_id = u.id
        filter: o.total > 100
output: name TEXT = u.name, total REAL = o.total

  limit, sort, join      the plan's operations, the last applied first, each one's input
                         indented under it
  scan, lookup           how each table is read, in the order of the loops
  index, filter, output  a line with a colon is a detail of the line above it; every
                         expression is written as SQL, with names
```

**Status:** built, every step, on 27 November 2026 ([Implementation
notes](#implementation-notes)). Four questions were put to you before it was written, on 27
November 2026, and it is written to your answers ([assumptions](#assumptions) 1 to 4).
Twenty-two more assumptions are mine, each listed with its other choice: you went
through them all the same day, question by question, and confirmed each as written (5
to 26). Written against `320eac1`, 27 November 2026. Section 16 says
what I read, what I ran and what I did not check.

In short:

1. **A statement**, `EXPLAIN <statement>`, in the grammar: `EXPLAIN` a contextual word at
   a statement's start, and one new variant, `Statement::Explain` (section 3;
   assumptions 1, 5 to 8).
2. **Its result is one TEXT column, `plan`, a row a line** (assumption 2; section 8).
3. **A Rust call**: `Plan` gains a `Display` form, the same lines joined by line feeds, so
   `sql::create_plan(...)?.to_string()` is the text of any statement's plan (section 8).
4. **The text is the plan as made** (assumption 3): every read, the loops' order, the
   filters, grouping, sort, window, subqueries and writes. No number of the planner's is
   shown and nothing is run. `Node` and every `Debug` form stay as they are.
5. **Every expression is written as SQL, with names** (section 5): a column by its name,
   a source by its alias, a parameter by its value, a comparison of TEXT with the
   collation it was settled to, a subquery by its number, its plan written once.
6. **`EXPLAIN` runs nothing** (section 7): it makes the plan `execute` would run and
   writes it. No row is read, no subquery run, and an explained write writes nothing.
7. **Two things are kept that are not kept today** (section 9): a source's alias, inside
   `Source`, shown by no `Debug` form (assumption 9), and a flag on `Plan` that says it is
   an `EXPLAIN`'s (assumption 10).
8. **The text is for reading and is not promised**: every item of
   `docs/remaining_work.md`, section 8, will change it. What is promised is the column
   and that each row is a line (assumption 13).
9. **The script tests take a folder of their own**, `sqltests/explain/`, and pin a plan
   with the `@rows ordered` and `@bless` there are: no new directive (assumptions 1 and
   4).

Six build steps: the grammar; the alias kept, a change of no behaviour; the writer and
`Display`; the statement run; the stack and the deliberate breaks; the guide and the
tidy-up. No step has a gate for you, but steps 1, 2, 4 and 5 stop and report if a stack
measurement that passes today fails.

Twelve things are easy to miss:

- **`EXPLAIN` needs the statement's parameters**, since a parameter's value and type are
  planned in: a missing value is `Parameter`, as for the statement, and the text shows
  the value, not `?`.
- **A plan depends on the tables' lengths** where it holds a join: the same `EXPLAIN`
  gives other lines once a table has grown (the joins plan, assumption 21).
- **What is decided when a statement runs is not in the text** (section 6): whether rows
  are read by id or by a walk, an index read in order that gives up and sorts, a held
  table read again past 64 MiB, whether an `IN`'s set is read as points or by a scan.
- **A made read shows what its ranges will be made from**, not the ranges: `user_id =
  outer(u.id)`, `c IN (subquery 2)`.
- **A range is a place in the index's order, not a comparison**: `c > NULL` is every row
  after the NULLs, which an index holds first; it is not SQL's `c > NULL`, which is NULL.
- **A filter is what the ranges left**: a conjunct the index answers is on the `index`
  line and not on the `filter` line, but a `LIKE`, a row `BETWEEN` and a set, which are
  on both.
- **A constant is the folded one**: `WHERE a = 1 + 2` shows `a = 3`, and a sort key that
  folds to a constant is not there at all.
- **`SELECT *` shows every column** on the `output` line, by name.
- **Under `EXISTS` there is no `output` line**: the plan dropped the items.
- **An explained statement that the planner refuses gives that statement's error**, its
  span in the whole text, the word `EXPLAIN` included. No text is made of a refusal.
- **`EXPLAIN` of a schema statement gives lines too** (`create table users`), and of a
  statement `IF NOT EXISTS` finds there, `nothing`.
- **`explain` is still a name everywhere but a statement's first word**: `SELECT explain
  FROM explain` parses, as it does in SQLite.

## 1. Terms

- **The text**: a plan written as lines. **A line**: its indentation, two spaces a
  level, and what it says; it holds no line break.
- **An operation line**: a step of the plan (`limit`, `sort`, `join`, `scan`). Its
  **input** is the lines indented under it. **A detail line**: a line with a colon after
  its first word or words, which says more of the line it is indented under (`filter:`,
  `index ...:`, `output:`).
- **A block**: the lines of one query's plan, a `Node::Query`, a `Node::Join` or a
  `Node::Union`: a statement's query, an arm, a subquery.
- **The writer**: the code that makes the text from a `Node`.
- **A scope**: for a block, what a position in its row is called, and what its captured
  values are (section 5).
- **A subquery**, **correlated**, **a capture**, **a made read**, **the rule of the
  set**: as in `docs/sql-subqueries-plan.md`. **An arm**: as in
  `docs/sql-union-plan.md`. **A step**, **a fill**, **held**, **looked up**: as in
  `docs/sql-joins-plan.md`.

## 2. What changes, and what does not

Changes:

- `sqlparse`: the word `EXPLAIN` at a statement's start, `Statement::Explain`, the
  parser's dispatch, its tests and its stack test (section 3).
- `db::sql`: a new module, `explain.rs`, the writer; `Plan`'s `Display` and its flag;
  `plan_with` sees through an `EXPLAIN`; the executor gives the text as rows; `Source`
  keeps an alias (sections 8 and 9).
- The guide, the parser's page, the rules files (section 13).

Does not change:

- `Node`, `Step`, `Reading`, `Access`, `Bound` and every `Debug` form: no field, no
  variant. The some 40 test files that read a plan's `Debug` form are not edited
  (assumption 22).
- What any statement that runs today gives, its rows, its errors and their spans.
- `execute` is still `create_plan` and then the executor.
- `tables`, `collections`, `magoi`, the stored formats, the planner's choices and its
  numbers, `src/sqltest/` (its `folders!` gains a line).
- No new variant of `sql::Error`, no new constant an application sees.

## 3. The grammar

`EXPLAIN <statement>`, where `<statement>` is any statement but another `EXPLAIN`.

- **A contextual word** (assumption 5): `EXPLAIN` is not reserved. It is the word only
  as a statement's first token, written bare, without regard to ASCII case, through
  `eat_word`. No name can stand there, so the bare word is always the word, as `VIEW` is
  after `CREATE`. `"explain" SELECT ...` is ``expected a statement, found `"explain"` ``,
  as any name there is today.
- **`EXPLAIN EXPLAIN SELECT ...` is a parse error** (assumption 7): the word is taken
  once, and the dispatch then finds a name, ``expected a statement, found `EXPLAIN` ``.
- **`EXPLAIN QUERY PLAN` is not taken** (assumption 6): ``expected a statement, found
  `QUERY` ``.
- **The tree**: `Statement::Explain(Box<Statement>)`, never holding another `Explain`.
  `Statement` stays 384 bytes. `ast.rs`'s line "No statement holds another" becomes "but
  `EXPLAIN`, which holds the statement it explains" (assumption 8).
- **Spans** are of the whole text, as they are: the statement inside is parsed from the
  same source, so nothing is shifted.
- **The frame.** `parse_statement` sits above the deepest recursion of a query, with
  about 7 KB to spare on 448 KiB (`.claude/rules/sqlparse.md`, "The margin in bytes"),
  and a `Statement` held by value in it costs about a kilobyte an arm. So: the word is
  eaten before the `match`, a flag in the frame; the `match` and its one `?` stay as
  they are; and the box is made after them by a function of its own, not inlined, which
  takes the statement and returns it boxed in `Statement::Explain`. Step 1 measures; if a
  shape that passes today fails on 448 KiB it stops and reports before anything is
  changed to fit.
- **Tests** (`sqlparse/tests/parse.rs`): `render_statement`'s row (`Explain <the
  statement's>`); `EXPLAIN` before each kind of statement, in any case, with and without
  a `;`; the three errors above, `EXPLAIN` alone and `EXPLAIN ;`, each with its span;
  `explain` as a column, a table, an alias and a function's name; and the stack test's
  queries held a fourth time, under `EXPLAIN`, beside a statement's, a view's and an
  `INSERT`'s. `EXPLAIN` holds no expression of its own, so it has no place in
  `SCHEMA_WRAPPERS` or `DATA_WRAPPERS`.

SQLite 3.50.4 reads `EXPLAIN` as a statement's prefix too, but its bare `EXPLAIN` gives
the bytecode, in eight columns, and `EXPLAIN QUERY PLAN` the plan, in four (`id`,
`parent`, `notused`, `detail`); `EXPLAIN EXPLAIN SELECT 1` is a syntax error there, and
`explain` a name (section 16). The spelling and the result here are PostgreSQL's shape,
as you chose (assumption 2): a row for `docs/sqlparse.md`'s table of departures.

## 4. The lines

A statement's text is its lines from the top. An operation's input is indented under it,
so the plan reads from the last thing done to the first: the reads are the innermost
lines. A line is there only when the plan has its part.

**A query's block** (`Node::Query`, `Node::Join`), outermost first:

| Line | From | Says |
| --- | --- | --- |
| `limit <count>`, `limit <count> offset <offset>` | `window` | The window, as settled |
| `sort <key>, ...` | `order` | Each key its expression, `COLLATE <c>` for a TEXT key, ` DESC` if descending |
| `distinct`, `distinct by <column> COLLATE <c>, ...` | `distinct` | `SELECT DISTINCT`; each TEXT result column with the collation it is compared by |
| `having <expression>` | `group.having` | Over the group row |
| `group`, `group by <key>, ...` | `group` | One group, or the keys; under it `aggregates: <call>, ...` and, where `shown` is set, `shows: the row of <call>` |
| The read, or `join` | `source` and `access`, or `steps` | Below |
| `output: <name> <TYPE> = <expression>, ...` | `output` | At the block's own indentation, after its other lines; `NULL` for a column of no type; left out where the plan has no outputs |

`having` is a detail of `group` in the tree but is written above it, as an operation,
since it applies to the groups `group` makes.

**A read of one source:**

| Line | From | Says |
| --- | --- | --- |
| `scan <source>` | `Access::Scan` | Every row, in row id order |
| `search <source>` | `Access::Index`, `Access::Made` | Through an index; its details below |
| `index <name>: <ranges>` | `Access::Index` | Section 6. `index <name>: nothing` for no ranges, `index <name>: all` for the whole index |
| `index <name>, made when the read opens: <conditions>` | `Access::Made` | The templates, as conditions (section 6) |
| `ids: sorted`, `ids: index order`, `ids: reverse index order` | `Ids` | No `ids` line is `Ids::Any` |
| `filter: <expression>` | `filter` | What the ranges left of the `WHERE` |

`<source>` is a table's stored name, `system.<name>` for a system table, or `(subquery
<n>)` for a subquery in `FROM`; then ` AS <alias>` where the statement gave one (section
9). A subquery in `FROM` has its block under the line, after a line `subquery <n>, in
FROM, run once and held`.

**A join** is `join`, and under it its steps in the order of the loops, the outermost
first:

| Line | From | Says |
| --- | --- | --- |
| `scan <source>`, `search <source>` | The first step | As a read of one source |
| `hold <source>` | A later step, `Reading::Held` | Read once and held; its `index` line if it is read through one, its `filter:`, and `joining: <expression>` |
| `lookup <source>` | `Reading::Lookup` | `index <name>, for each outer row: <conditions>`, `filter:`, `joining:` |
| `fill with NULLs` | A `Fill` | The steps `first..=last` indented under it; `before: <expression>` and `after: <expression>` |

Fills nest as the groups do: a fill inside another is indented under it.

**A compound** (`Node::Union`):

```text
limit 20
  sort name COLLATE nocase
    union, arms 1 to 2 given once by name COLLATE nocase, city COLLATE binary
      arm 1
        search customers
          index customers_city: city = 'Leeds'
        output: name TEXT = name, city TEXT = city
      arm 2
        ...
      arm 3
        ...
output: name TEXT, city TEXT
```

`union all` for a chain with no plain `UNION`. Each arm is a block with its own `output`
line; the compound's `output` gives names and types alone, its values being the result
row's columns.

**A subquery of an expression** has its block under the line that first names it,
indented a level below that line and before the line's other lines, after a header:
`subquery <n>, run at most once` for an uncorrelated one, `subquery <n>, run for each
row` for a correlated one. Its number is `Subquery.id`, from 0. A subquery is written
once: named again (a row subquery's other columns, an alias's value copied), it is its
number alone (assumption 18).

**The writes:**

```text
update orders                          delete from users
  set: total = 0.0                       scan users
  search orders                            filter: name LIKE 'a%' COLLATE nocase
    index orders_user: user_id = 3

insert into orders                     insert into orders
  values: 2 rows                         columns: id = #1, user_id = #1, total = #2, at = NULL
  row: 1, 3, 10.5, NULL                  scan users
  row: 2, 3, 0.5, NULL                   output: id INTEGER = id, "1.0" REAL = 1.0
```

- `update <table>`: `set: <column> = <expression>, ...`, then the read as a query's, its
  `limit` and `sort` above it.
- `delete from <table>`: the read, likewise.
- `insert into <table>`: for `VALUES`, `values: <n> rows` and a `row:` line for each of
  the first 8, a value for each column of the table in order (assumption 20); for a
  query, `columns:`, each column of the table with the number of the result column it
  takes, from 1, or `NULL`, and then the query's block.

**The schema statements** (assumption 25):

```text
create table users                     create index orders_user on orders (user_id, at)
  column: id INTEGER NOT NULL          create unique index u_name on users (name)
  column: name TEXT COLLATE nocase     drop index orders_user on orders
  index: users_pkey PRIMARY KEY (id)   drop table users
  index: users_name_key UNIQUE (name)  nothing
```

Every name is the stored one, an invented key's name among them. `nothing` is
`Node::Nothing`.

**Names in a line.** A name is written bare if it is an ASCII letter or `_` followed by
ASCII letters, digits and `_`, else in double quotes with `""` for a quote. A reserved
word used as a name is so written bare, and the line does not parse: the text reads as
SQL and is not promised to be it.

## 5. Expressions

A `Bound` is written as the dialect would write it, by a scope that turns positions into
names.

**The scope of a block:**

| Row | A position is written |
| --- | --- |
| One source | The column's name, bare |
| A join's row | `<source>.<column>`, the source its alias, else its name; the source found by `start` |
| A group row | A column of the shown row as above; a position past them, its aggregate as a call: `count(*)`, `sum(o.total)`, `count(DISTINCT a)` |
| A compound's result row | The result column's name |
| An `INSERT`'s `VALUES` | No column: a row is bound against none |

Two sources of one block that would be written alike (a table joined to itself with no
alias cannot be: the binder refuses two sources of one name) do not arise; two result
columns of one name in a compound are written by the name both, as the statement had
them.

**A captured value**, `Bound::Outer(k)`, is written `outer(<what it captures>)`: the
subquery's `captures[k]` written in the scope of the block around it, a `Capture::Column`
by its name there, a `Capture::Alias` as its expression, and a `Capture::Outer` as that
block's own captured value, so that a name two levels out reads `outer(outer(a.id))`.
`OUTER` is reserved, so no column and no function is written so (assumption 18).

**The forms:**

| Form | Written |
| --- | --- |
| `Const` | A literal: `NULL`, `5`, `-5`, `1.0` (a REAL by `{:?}`, so always a point or an exponent; `NaN`, `-NaN`, `inf`, `-inf`), `TRUE`, `'it''s'`, `x'0aff'`. A TEXT past 64 characters or a BLOB past 64 bytes is cut there and followed by `...`; a control character in a TEXT is written `\u{..}` (assumption 17) |
| `Not`, `Negate` | `NOT x`, `-x` |
| `Logical` | `a AND b AND c`, `a OR b` |
| `Compare`, `Arithmetic` | `l = r`, `l + r` |
| `Between`, `In` | `x [NOT] BETWEEN low AND high`, `x [NOT] IN (e, ...)` |
| `IsNull`, `IsBoolean` | `x IS [NOT] NULL`, `x IS [NOT] TRUE` |
| `Cast`, `Call` | `CAST(x AS INTEGER)`, `lower(name)`, the function's name from `FUNCTIONS` |
| `Like` | `v [NOT] LIKE p [ESCAPE e]`; a pattern read when the plan was made is written back from its parts, with `\` its escape where a literal is `%`, `_` or `\` |
| `Scalar`, `Exists`, `InSubquery`, `Quantified` | `(subquery 3)`, `EXISTS (subquery 3)`, `x [NOT] IN (subquery 3)`, `x > ALL (subquery 3)` |
| `Row` | `(a, b) < (1, 2)`, `(a, b) BETWEEN (..) AND (..)`, `(a, b) IN ((1, 2), (3, 4))`, `(a, b) IN (subquery 3)`, `(a, b) >= ANY (subquery 3)`; a row subquery's column `(subquery 3).2`, its number from 1 |

- **Collations.** A comparison of TEXT is written with the collation it was settled to,
  always, as `COLLATE <c>` after its left operand: `name COLLATE nocase = 'ann'`, `s
  COLLATE binary < t`. A `BETWEEN` or an `IN` whose pairs share one collation has it on
  the operand; else each bound or element has its own. A `LIKE` has it after the
  pattern, and `nullif` on its first argument. An INTEGER against a REAL has no mark: the
  operands' types say it. Shown only where it is not `binary`, a comparison written
  `COLLATE binary` on a `nocase` column would read as `nocase`'s (assumption 16).
- **Parentheses** stand only where the dialect's precedence needs them
  (`docs/sqlparse.md`, "Expressions"), so `a + 1 > 5` and `(a OR b) AND c`.
- **The writer does not recurse over an expression.** A bound tree is some 250 levels
  tall where an alias is copied into a tall expression (`.claude/rules/sql.md`, "The
  stack"). It works from a list of its own, of expressions with the binding power they
  stand under and pieces of text to put after them, as `check_supported` walks. It
  recurses once a block inside a block: subqueries nest 16 deep.
- **The text is linear in the plan**: each subquery's block once; an expression once for
  each place the bound tree holds it. A captured alias's expression is written at each
  naming of it, which the statement's own text bounds.

## 6. Ranges, made reads and what is decided later

**A range** of `Access::Index` is two bounds, each a key of the index's first columns. It
is written as conditions on those columns, joined by `AND`; several ranges are joined by
` OR `, each in parentheses if it has an `AND`:

- The columns on which both keys hold one value, both included: `<column> = <value>`
  each.
- Then the next column's bounds, where a key ends there: `<column> > v`, `>= v`, `< v`,
  `<= v`, one or both.
- A value that is NULL, the point an `IS NULL` gives: `<column> IS NULL`, not `= NULL`.
- A key that goes on past that column, a row bound's (keyset paging): the columns from
  there as a row, `(a, b) > (1, 2)`.
- A lower bound that excludes NULL, which the planner puts where a range has no lower
  bound of its own, is `<column> > NULL`: the rows after the NULLs.

So `index t_c: c = 5`, `index t_cd: c = 5 AND d >= 1 AND d <= 9`, `index t_c: c = 1 OR c
= 2 OR c = 3`, `index t_c: c > NULL AND c < 10`.

**A made read's and a lookup's templates** are written as the conjuncts they came from,
on the table's column, joined by `AND`: a `Form::Gives` as its range would be (row
points as `(a, b) IN ((1, 2), ...)`); `Compare` as `user_id = u.id`; `Between`, `In` and
`Value` with each operand a constant, an outer column by its name in the joined row,
`outer(...)` for a captured value or `(subquery <n>)`; `Set` and `RowSet` as `c IN
(subquery <n>)`; `Quantified` as `c > ALL (subquery <n>)`.

**What the text does not show**, since the plan does not hold it (assumption 21):

| Decided when the statement runs | By |
| --- | --- |
| Rows read by id, or by a walk of the rows record | `ids * WALK_FACTOR < rows` |
| An index read in its order that gives up and sorts | The budget, `n / WALK_FACTOR` |
| A held table read again for each outer row | `HOLD_BYTES` |
| A set read as points, or the table scanned | The rule of the set, `n * SEARCH < length` |
| A quantified comparison's bound: a range, nothing, or every row | The subquery's values |
| Whether an uncorrelated subquery runs at all | Whether an expression reaches it |
| `LIMIT 0` reading nothing | The executor |

Nor the planner's own numbers: the lengths it read, the shares and the costs it weighed
(section 15). The guide's part on `EXPLAIN` lists these.

## 7. What `EXPLAIN` does

`execute` of an `EXPLAIN` plans the statement inside as `create_plan` would, and gives
the text of that plan.

- **Every error of the planner is the statement's**: a name, a type, a refusal, a
  parameter with no value or a value not used, each with its span in the whole text.
  `EXPLAIN COMMIT` is `Unsupported`, as `COMMIT` is.
- **Nothing is run** (assumption 12). The planner reads what it reads today, the schemas
  and, for a join, the tables' lengths; no row is read, no subquery is run, no index
  range is opened, and a write, a schema statement among them, changes nothing.
  `ResultSet::rows_changed` is 0.
- **So nothing that only a run finds is found**: an explained `SELECT 1 / 0 FROM t`
  gives its plan, and an explained `INSERT` that would break a unique key gives its
  plan.
- **The result**: one column, `plan`, of type TEXT; a row a line, in order; the lines
  exactly `Display`'s.
- **It stands only as a statement**: not a subquery, not an `INSERT`'s source.

## 8. The calls

- **`impl fmt::Display for Plan`**: the text, its lines joined by a line feed, none after
  the last. `create_plan(tx, &prepared, &params)?.to_string()` (assumption 24). The plan
  of an `EXPLAIN` is written as the plan of the statement inside.
- **`Plan`'s `Debug` form** is as it is; the plan of an `EXPLAIN` is `Explain(<the
  node's>)`.
- **`sql::create_plan`** of an `EXPLAIN` gives the plan of the statement inside, marked;
  `execute` gives its lines. Nothing else in the public API changes: `Prepared`,
  `Params`, `ResultSet` and `Error` are as they are.

## 9. The plan and the source

**The alias** (assumption 9). `Source::Table(Table)` and `Source::System(SystemTable)`
gain a second field, the alias as written, `Option<Box<str>>`; `Derived` holds its alias
already. `Source`'s `Debug` form is written by hand and shows the name alone, so no
`Debug` form changes. `Source` derives `PartialEq`, so two plans that differ only in an
alias are no longer equal. There are 32 places in 9 files that name the two variants
(`exec.rs`, `exec/join.rs`, `exec/order.rs`, `plan.rs`, `plan/choose.rs`,
`plan/group.rs`, `plan/join.rs`, `plan/query.rs`, `tests/join_order.rs`); each takes a
`_` or the alias. `Node::Query` and `Step` hold a `Source` by value, so each grows by 16
bytes, and with them the frames of `Node`'s derived traits: step 2 measures `depth` and
stops if a shape that passes today fails. If it does, the other choice of assumption 9
is the way back.

**The flag** (assumption 10). `Plan(pub(super) Node)` becomes `Plan(pub(super) Node,
pub(super) bool)`, the second true for an `EXPLAIN`'s; the 31 uses of `plan.0` and
`Plan(` in 13 files stand or take a `false`.

**The planner.** `plan_with` looks through the wrapper before its `match`: one `let`
that gives the flag and the statement inside, and then everything as today, on the
statement inside (`Params::uses_of` among it, so `params.rs` is not touched). No call of
`plan_with` by itself: its frame sits above the whole planner.

**The executor.** `run_held` returns `explain::result(&plan.0)` before its `match` where
the flag is set.

**The writer**, `src/sql/explain.rs`: `lines(&Node) -> Vec<String>`, `result(&Node) ->
ResultSet`, and what they are made of: a function a kind of node, the scope, the
expression writer (section 5), the ranges and the templates (section 6). It names `plan`
and `expr` and reads nothing of a transaction: an index's columns come from
`Table::indexes`, which the `Table` in a `Source` or a `Target` gives.

| File | Change |
| --- | --- |
| `sqlparse/src/ast.rs` | `Statement::Explain`; the comment on `Statement` |
| `sqlparse/src/parser.rs` | `parse_statement`; the function that boxes |
| `sqlparse/tests/parse.rs` | Section 3's tests |
| `src/sql/explain.rs` | New: sections 4 to 6 |
| `src/sql/plan.rs` | `Plan`'s flag, `Display`, its `Debug`; `Source`'s alias; `plan_with`; the module's documentation ("Adding a statement": its lines) |
| `src/sql/plan/query.rs`, `plan/join.rs`, `plan/group.rs`, `plan/choose.rs` | The alias, where a `Source` is made or matched |
| `src/sql/exec.rs`, `exec/join.rs`, `exec/order.rs` | `run_held`'s return; a `_` where a `Source` is matched |
| `src/sql.rs` | `mod explain`; the module's documentation; `create_plan`'s |
| `src/sql/expr.rs` | "Adding a form of expression": its text |
| `src/sql/tests.rs`, `src/sql/tests/` | Section 11 |
| `src/sqltest.rs` | A line in `folders!` |
| `sqltests/` | Section 11's table |

Nothing in `sqlparse/src/lexer.rs` (no keyword is added), `tables`, `collections`,
`magoi`, `src/sql/params.rs`, `names.rs`, `result.rs`, `error.rs`, `expr/bind.rs`,
`expr/eval.rs`, `exec/subquery.rs`, `exec/group.rs`, `exec/union.rs`, `plan/index.rs`,
`plan/order.rs`, `plan/union.rs`, `plan/write.rs`, `plan/schema.rs`, `src/sqltest/`,
the merge or the stored formats, unless a step's report says why.

## 10. The stack

Three frames sit where the margin is small, and a fourth is new:

- **`parse_statement`** (section 3): step 1 runs the parser's stack test on 448 KiB, 10
  runs of 10, the queries under `EXPLAIN` among its inputs.
- **`Node`'s derived traits**, 16 bytes larger a `Source` (section 9): step 2 runs
  `depth` on 448 and 416 KiB, 10 runs of 10.
- **`plan_with` and `run_held`**, each with one value more: step 4, the same.
- **The writer**: no recursion over an expression, one level a nested block. Step 5 adds
  a phase to `depth`, the text made of every shape's plan (`SQL_DEPTH_TRACE` names it
  `explain`), and each shape under `EXPLAIN` run through `execute`, and measures on 448
  and 416 KiB.

At each, every shape that passes today must pass, and the shape that overflows on 448
KiB today (an alias of the tallest item in the tallest `ON`) may overflow still. If a
shape that passes today fails, the step stops and reports what overflows before anything
is changed to fit.

## 11. Tests

**Rust** (`src/sql/tests/`):

- **`explain`**, by hand, the lines asserted whole: each line of section 4's tables; each
  `Ids`; a range of each shape of section 6; a made read and a lookup of each `Form`; a
  join with a fill inside a fill; a group with and without keys, a shown row, a
  `HAVING`; `DISTINCT`; a compound, `union all` and a plain one; a subquery of each
  form, correlated and not, one named twice written once, a subquery in `FROM`; captures
  one and two levels out, a captured alias; each write and each schema statement,
  `nothing`; a constant cut at 64, a control character, a name that needs quotes; an
  alias and none.
- **`explain`, through `execute`**: the column's name and type; the rows equal
  `Display`'s lines; nothing read, by `exec::note`'s counts (no row by id, none by
  `Tx::rows`, no subquery run); an explained `INSERT`, `UPDATE`, `DELETE`, `CREATE
  TABLE` and `DROP TABLE` leave the table and the catalog as they were, and
  `rows_changed` is 0; an explained `SELECT 1 / 0 FROM t` gives a plan; a parameter's
  value shows, one missing and one unused are `Parameter`; a refusal has the statement's
  span, past the word; `create_plan` of an `EXPLAIN` and of its statement give the same
  text.
- **`explain_round`**, the writer held against the parser and the binder, which were
  written apart: for `model`'s random typed expressions `E` over its table, the text `W`
  of `SELECT E FROM t`'s output is planned again as `SELECT W FROM t`; its text is `W`
  again, and the two statements give the same rows or the same error. Skipped, and
  counted: an expression whose text holds a cut constant, a NaN or an infinity, or a
  control character. This holds the names, the parentheses, the collations, the
  literals and a `LIKE`'s pattern written back.
- **The oracles write every plan they make** (`oracle`, `order_oracle`, `group_oracle`,
  `join_oracle`, `sub_oracle`, `union_oracle`, `write_oracle`): no panic, no empty text,
  no line with a line break, and each index named on an `index` line is one the `Debug`
  form names, and the reverse.
- **`depth`**: section 10.
- **`types`, `params`**: nothing new but `params`' case of a value under `EXPLAIN`.

**Script files:**

| File | Holds |
| --- | --- |
| `explain/single.sqltest` | A scan; each kind of range; `ids`; a `LIKE`'s stem; a filter left; the order read from an index |
| `explain/joins.sqltest` | Each reading; the loops' order after a table grows; a fill; `CROSS JOIN` |
| `explain/subqueries.sqltest` | Each form; correlated and not; a made read; a subquery in `FROM` |
| `explain/groups.sqltest` | `group`, `having`, `distinct`, `shows` |
| `explain/union.sqltest` | A plain chain, `union all`, the tail |
| `explain/writes.sqltest` | Each write and each schema statement; a write explained and the table read after it |
| `grammar/statements.sqltest` | `EXPLAIN` before each statement; the parse errors |
| `refused/` (each file) | A refused statement explained: the statement's error and span |
| `params/params.sqltest` | A value shown; a missing one |

A plan is pinned with `@rows ordered`, each line a TEXT value, its indentation inside the
quotes, and written the first time by `@bless`, each blessed line read before it is
kept. A join's setup gives its tables the lengths its plan rests on.

**Deliberate breaks**, each made, seen to fail a named test, and put back (step 5):

| Break | Fails |
| --- | --- |
| The executor runs the statement inside | `explain`: a write explained changes a row |
| A join's column named from the wrong `start` | `explain`; `explain/joins` |
| ` DESC` dropped from a key | `explain`; `explain/single` |
| A subquery's block written at every naming | `explain`: written once |
| Parentheses dropped | `explain_round` |
| A comparison's collation dropped | `explain_round` |
| `outer(...)` written as the bare name | `explain`: captures |
| The alias dropped from a source | `explain`; `explain/joins` |
| A range's excluded bound written as included | `explain`; `explain/single` |
| The flag dropped by `plan_with` | `explain`, through `execute`: the rows are the statement's |

## 12. The estimate

Nothing. No choice of the planner changes, no constant is added, and no speed is
measured: making the text reads no row.

## 13. Documentation

- **`docs/client/sql.md`**:
  - Section 3, the calls: `create_plan`'s row (a `Display` form, the text; "no other
    call yet" goes), and `execute`'s (an `EXPLAIN`).
  - Section 4, a part of its own, "`EXPLAIN`": what it does and does not run; the result;
    sections 4 to 6 of this plan as tables of the lines; the table of what is decided
    when a statement runs; that the text is for reading and changes with the planner; a
    snippet, run, of a join explained before and after an index is made. The lines that
    say a plan's `Debug` form shows the index a query reads point to it.
  - Section 9: `EXPLAIN` out of what it does not do (line 2186), and "a way to see ... a
    plan from SQL" out of "More of joins" (line 2166); a line for what section 15 leaves.
- **`docs/client/introduction.md`**, section 4: its line on what `db::sql` runs.
- **`docs/sqlparse.md`**: "Statements" (`EXPLAIN`, and that it holds a statement); the
  contextual words (`EXPLAIN`, at a statement's start); a row of "Departures from
  SQLite" (bytecode and `EXPLAIN QUERY PLAN` there; one TEXT column here, `EXPLAIN QUERY
  PLAN` an error).
- **`docs/sqltest.md`**: section 4, how a plan is pinned; section 10, the folder's row.
- **`.claude/rules/sql.md`**: this plan among its plans and its paths; `explain.rs`;
  `plan.rs`'s line (`Plan`'s flag and `Display`, `Source`'s alias); the new tests;
  "Adding a statement" (its lines in `explain.rs`, its file in `sqltests/explain/`),
  "Adding a form of expression" (its text, its precedence, its row in `explain_round`);
  the stack's new measurements.
- **`.claude/rules/sqlparse.md`**: the Project paragraph; "no statement holds another";
  `parse_statement`'s dispatch; the contextual words; the stack test's fourth holder.
- **`.claude/rules/sqltest.md`**: the folder, its files and the count of tests.
- **`.claude/rules/client-guide.md`**: "the lines of an `EXPLAIN`" in its row for `sql`.
- **`AGENTS.md`**: the plan in the line for `.claude/rules/sql.md`, and out of "Plans not
  built yet"; the `Commands` block needs nothing.
- **`docs/remaining_work.md`**: its opening and section 1; section 8's first paragraph;
  what section 15 leaves, in sections 5 and 8.

## 14. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo fmt`.
No step makes a commit.

1. **The grammar.** Section 3, in `sqlparse` and `docs/sqlparse.md`. In `db::sql`,
   `plan_with` refuses the new variant, `Unsupported`, `EXPLAIN`, so that the crate
   builds.
   - Tests: section 3's; one Rust test and one case of `refused/` that pin the refusal,
     to be rewritten at step 4.
   - Done when: the checks pass; no other test was edited; and the parser's stack test
     passes on 448 KiB, 10 runs of 10, as it does today. If it fails, the step stops and
     reports what overflows before anything is changed to fit.
2. **The alias kept.** Section 9's `Source`: a change of no behaviour.
   - Tests: none new.
   - Done when: the checks pass; no test's expectation was edited (a `match` on a
     `Source` may take a `_`); and `depth`, as it is, passes on 448 and 416 KiB as it
     does today, 10 runs of 10. If a shape that passes today fails, the step stops and
     reports.
3. **The writer.** Sections 4 to 6: `explain.rs`, `Display` for `Plan`. `EXPLAIN` is
   refused still.
   - Tests: `explain` by hand, `explain_round`, the oracles' check.
   - Done when: the checks pass; `explain_round` has run 10,000 expressions on three
     seeds; and every line of section 4's tables is asserted by a test.
4. **The statement run.** Sections 7 to 9: `Plan`'s flag, `plan_with`, `run_held`.
   - Tests: `explain` through `execute`; `sqltests/explain/` and the cases of
     `grammar/`, `refused/` and `params/`; step 1's two refusals rewritten.
   - Done when: the checks pass; an explained `DELETE FROM t` leaves `t`'s rows, by a
     read after it; and `depth`, as it is, passes on 448 and 416 KiB as it does today. If
     a shape that passes today fails, the step stops and reports.
5. **The stack and the deliberate breaks.** Section 10's phase and shapes; every break of
   section 11.
   - Done when: the checks pass; `depth` passes on the 1 MiB it runs on; measured on 448
     and 416 KiB, 10 runs of 10, every shape that passes there today passes, with its
     text made and under `EXPLAIN`; and every break has been made and put back. If a
     shape that passes today fails, the step stops and reports.
6. **The guide and the tidy-up.** Section 13, the guide's snippet run,
   `docs/remaining_work.md`.

## 15. Later, and not part of this plan

- **The planner's numbers in the text**: the lengths it read, each step's rows expected
  and its cost, the orders it weighed. The planner would keep them in the plan
  (assumption 3's second choice).
- **`EXPLAIN ANALYZE`**: the statement run, with the rows read by id and walked, the
  subqueries run and what each run-time choice of section 6 came to, for each line.
  `exec::note`'s counts are test-only today.
- **The plan as rows of columns** (an id, a parent, an operation, a detail), for a tool
  to read; and SQLite's spelling, `EXPLAIN QUERY PLAN`.
- **A plan made without values**, a parameter shown as `?`: with plans kept across
  values (the expressions plan, section 18).
- **A call that runs a plan made by `create_plan`** (the layer's plan, section 15).
- **The tests of a plan's `Debug` form moved to the text**, where the text says what
  they assert.
- **`@plan` in the script files**, lines written bare (assumption 1's third choice), and
  a way to turn picking off for one query.
- **A name written in quotes where it is a reserved word**, so that every line of an
  expression parses.

## 16. What I checked

**Read:** `AGENTS.md`; `docs/remaining_work.md`, whole as `320eac1` has it (the working
tree's copy gained edits that are not this plan's while it was written, of which the
headings were read: its sections keep their numbers); `.claude/rules/sql.md`,
`sqlparse.md`, `sqltest.md` and `client-guide.md`; `docs/sql-union-plan.md` to its
section 1 and from its section 12 to its assumptions, for the form of a plan;
`docs/sql-layer-plan.md`, section 15's lines on `EXPLAIN`; `docs/sql-test-suite-plan.md`,
section 14; `docs/sqltest.md`, sections 3 to 5; `docs/sqlparse.md` from "Reserved words"
to its end; `docs/client/sql.md`, section 3 and section 9; in `sqlparse/src/`,
`ast.rs`'s `Statement`, `lexer.rs`'s keyword list, `parser.rs`'s `parse_statement` and
`at_word`, `word_at`, `eat_word` and `expect_word`; in `src/sql/`, whole: `sql.rs`,
`plan.rs`, `expr.rs`, `result.rs`, `tests/support.rs`; in part: `exec.rs`'s `run`,
`run_with` and `run_held`, `params.rs`'s `parameters`, `plan/index.rs`'s `Limit`,
`Gives`, `RowPoints`, `RowBound`, `Usable`, `Operand`, `Form` and `Template`,
`expr/aggregate.rs`'s `Aggregate`, `expr/func.rs`'s `Function` and `AggregateFn`,
`expr/like.rs`'s `Part` and `Pattern`, `tests/picking.rs` to its first test;
`model/tables.rs`'s `Table`.

**Run:** searches for `EXPLAIN` and `@plan` over the repository (no code names either;
the plans' "later" lists do); for `create_plan` and a plan's `Debug` form in the tests
(119 places in 41 files, `sql.rs` and `plan.rs` among them); for `Source::Table(` and `Source::System(` (32 places in 9
files); for `plan.0` and `Plan(` (31 in 13); for `Statement::` in `params.rs`, `exec.rs`,
`expr/bind.rs` and `src/sqltest/` (`params.rs`'s one `match` alone). `git log -1 --format=%h`
gave `320eac1`. Nothing was compiled.

**Run against SQLite** (3.50.4, through Python 3.14's `sqlite3`, 27 November 2026; `users
(id INTEGER PRIMARY KEY, name TEXT COLLATE nocase, city TEXT, UNIQUE (name))`, `orders
(id INTEGER PRIMARY KEY, user_id, total, at)` with an index on `(user_id, at)`, no rows;
the script is not in the repository):

- **The two forms**: `EXPLAIN QUERY PLAN` gives `id`, `parent`, `notused`, `detail`;
  bare `EXPLAIN` gives `addr`, `opcode`, `p1`, `p2`, `p3`, `p4`, `p5`, `comment`, 14 rows
  for a query on one table.
- **Its lines**: `SEARCH users USING INDEX sqlite_autoindex_users_1 (name=?)`; `SCAN
  users`; for the join of this plan's first example `SCAN o` and `SEARCH u USING INTEGER
  PRIMARY KEY (rowid=?)`, the alias and not the table's name; `CORRELATED SCALAR SUBQUERY
  1` and `LIST SUBQUERY 1`, each with its reads under it by `parent`; `USE TEMP B-TREE
  FOR GROUP BY`; `MERGE (UNION)` with `LEFT` and `RIGHT`; an `UPDATE`, an `INSERT ...
  SELECT` and a `DELETE` each give the read's line. A constant shows as `?`.
- **Other statements**: `EXPLAIN QUERY PLAN CREATE TABLE z (a)` gives no rows.
- **The word**: `EXPLAIN EXPLAIN SELECT 1` and `EXPLAIN QUERY PLAN EXPLAIN QUERY PLAN
  SELECT 1` are `near "explain": syntax error`; `SELECT explain FROM (SELECT 1 AS
  explain)` runs.

**Not checked:**

- **The parse errors' texts** of section 3: written from `parse_statement`'s last arm
  (`unexpected("a statement", ...)`), not run.
- **Every `match` on `Statement` and on `Node`**: the counts were taken together over
  the crate, and only `plan.rs`'s, `exec.rs`'s `run_held` and `params.rs`'s were read.
  The compiler finds the rest at steps 1 and 4.
- **PostgreSQL**, which was neither read nor run: that its `EXPLAIN` gives one text
  column, a row a line, is from memory.
- **What the alias in `Source`, the flag and the word cost the stack.** Nothing was
  built. Steps 1, 2, 4 and 5 measure.
- **That every position of every row can be named from the node alone**: read for
  `Node::Query`, `Node::Join`, `Group` and `Union` in `plan.rs`; not read in the binder,
  where an `EXISTS`'s dropped outputs, a `DISTINCT`'s sort keys and an `UPDATE`'s `SET`
  are bound. That a `Capture` resolves through the scopes as section 5 says is from
  `expr.rs`'s comments.
- **Where the binder has the alias in hand when it makes a `Source`**: `plan/query.rs`
  and `plan/join.rs` were not read past the rules file's account of them.
- **The shapes of ranges the planner makes**, beyond `Range`'s two bounds and the rules
  file's account of `ranges`: that section 6's four cases cover them, a row bound's and
  joint row points' among them, is not checked. Step 3's oracle check would show one the
  writer cannot place; such a range is then written as its two keys.
- **That a written expression parses and binds to itself** for every form: section 5's
  rules are designed, not run. `explain_round` is what holds them, and it covers what
  `model` generates: no subquery, no row value, no aggregate.
- **The parser's precedence table**, taken as `docs/sqlparse.md` gives it, not read in
  `parser.rs`.
- **`exec::note`'s counters**, named from the rules file, not read.
- **How `sqltests/` writes a TEXT value that begins with spaces**: `docs/sqltest.md`,
  section 5, gives `'...'`; no file was written.
- **`docs/client/sql.md`'s text**, past sections 3 and 9.

## Assumptions

**Decided by you, 27 November 2026**, before the plan was written:

1. **A statement and a Rust call**, and no new directive in the script files: a plan is
   pinned with `@rows ordered`. *Other choices:* a Rust call only, `sqlparse` untouched
   and a `@plan` directive for the scripts; or all three.
2. **`EXPLAIN <statement>`, one TEXT column, a row a line**, nesting by indentation.
   *Other choices:* `EXPLAIN QUERY PLAN` with SQLite's four columns, as SQLite 3.50.4
   gave; one row holding the whole text.
3. **The plan as made**: nothing run, no number shown, `Node` and its `Debug` form
   unchanged. *Other choices:* the planner's numbers too, kept in the plan; a run with
   counts too (section 15 has both).
4. **The script tests take a folder of their own**, `sqltests/explain/`. *Other choice:*
   the folders that are there.

**Mine.** Each was put to you on 27 November 2026, question by question, with its other
choice beside it, an example of both and what SQLite 3.50.4 gave where it was run, and
you confirmed every one as written; assumption 9 first, with what it costs.

5. **`EXPLAIN` is a contextual word**, the word only as a statement's first token.
   *Other choice:* reserved, so that a column named `explain` is quoted; SQLite lets it
   be a name.
6. **`EXPLAIN QUERY PLAN` is a parse error.** *Other choice:* a second spelling of the
   same statement, for text written for SQLite.
7. **`EXPLAIN EXPLAIN` is a parse error**, as in SQLite. *Other choice:* the plan of an
   `EXPLAIN`, which is its statement's.
8. **`Statement::Explain(Box<Statement>)`**, the one statement that holds another.
   *Other choice:* `parse` returning the statement and a flag beside it, a change to
   every caller of `sqlparse::parse` and to `Prepared`.
9. **A source's alias is kept in `Source`**, shown by no `Debug` form, and the text
   names a source by it, as SQLite's does (`SCAN o`). *Other choice:* nothing kept: a
   source by its stored name, and two of one name in a block told apart as `orders` and
   `orders#2` in the order written. No type changes and step 2 goes; the text of a table
   joined to itself is harder to read against its statement. Your answer 3 was given on
   the words "`Node` and its `Debug` form do not change": the alias keeps them to the
   letter (no field of `Node`, no `Debug` form), but `Node` grows by 16 bytes and two
   plans that differ only in an alias stop being equal: put to you first, with that
   said, and confirmed.
10. **A flag on `Plan`**, and no variant of `Node`. *Other choice:* `Node::Explain(Box<
    Node>)`, an arm in every `match` on `Node` and a slot in its derived traits' frames.
11. **`EXPLAIN` takes the statement's parameters**, and shows their values. *Other
    choice:* none, since a parameter's type comes from its value; it waits for plans made
    without values (section 15).
12. **Nothing is run**: no subquery, uncorrelated ones included, so a made read shows
    what its ranges are made from. *Other choice:* the uncorrelated subqueries run, as a
    read that opens would run them, and the ranges shown; an `EXPLAIN` could then fail
    as a run fails, and cost what the subqueries cost.
13. **The text is not promised**, the column and the row a line are. *Other choice:* a
    grammar of the lines kept from version to version, which the query optimization work
    would break at each step.
14. **The lines of section 4**: the last operation first, each one's input indented
    under it, details with a colon, `output` last at its block's indentation. *Other
    choices:* the first operation first, in the order a row meets them; SQLite's words
    (`SCAN`, `SEARCH ... USING INDEX`).
15. **Expressions as SQL with names**, parenthesised by the dialect's precedence. *Other
    choice:* each `Bound`'s `Debug` form, positions and all, which is no writer to build
    and little better than today.
16. **A comparison of TEXT always shows its collation.** *Other choice:* only where it is
    not `binary`, shorter, and wrong to the eye for a `COLLATE binary` written on a
    `nocase` column.
17. **A TEXT constant is cut at 64 characters and a BLOB at 64 bytes.** *Other choice:*
    whole, so that a parameter of 16 MiB is a line of 16 MiB.
18. **A subquery's block stands under the line that first names it, once**, and a
    captured value is written in place, `outer(...)`. *Other choices:* every subquery's
    block after its query's `output` line; captures listed on the subquery's header and
    named by number.
19. **A range is written as conditions on the index's columns**, `> NULL` for a start
    after the NULLs. *Other choice:* its two keys as an interval, `[5, 1] .. (5, 9]`,
    exact and harder to read.
20. **The first 8 rows of a `VALUES` are shown.** *Other choices:* the count alone; every
    row, a line each for an `INSERT` of 100,000.
21. **What a run decides is not marked on the lines**; the guide lists it (section 6).
    *Other choice:* a note on each read it touches (`by id or a walk, decided when it
    runs`), on nearly every `search` line.
22. **The tests that read a plan's `Debug` form stay as they are.** *Other choice:* moved
    to the text in this plan, some 40 files (section 15).
23. **The tests' choices**: a round trip over `model`'s expressions; the oracles write
    every plan; the rest by hand. *Other choice:* a reference writer of plans written
    apart, a second writer to keep.
24. **`Display` on `Plan` is the Rust call.** *Other choice:* `sql::explain(tx,
    &prepared, &params) -> Result<String, Error>` beside it, one call for two.
25. **A schema statement is explained too**, a line for each thing it would make. *Other
    choices:* `Unsupported`; no rows, as SQLite 3.50.4 gave for `CREATE TABLE`.
26. **No gate for you and no speed measured.** *Other choice:* a gate after step 3, the
    text of a dozen statements put to you before the statement is built on it.

## Implementation notes

### Before the build (27 November 2026)

Measured on the tree as `320eac1` and the working tree's uncommitted edits had it, before
any edit: the parser's stack test passes 10 runs of 10 on 448 KiB (its stack set by a
throwaway edit of `deepest_inputs_fit_on_a_1_mib_stack`'s `1 << 20`, put back after
each measurement); `depth`, every shape but the known one (an alias of a chain of `+` in
an `ON`'s chain, `SQL_DEPTH_SKIP`), passes 10 runs of 10 on 448 and on 416 KiB.

### Step 1: the grammar (27 November 2026)

Built as section 3 has it.

- **`sqlparse`**: `Statement::Explain(Box<Statement>)`, last of the variants, and the
  comment on `Statement`. `parse_statement` eats the word with `eat_word("EXPLAIN")`
  before its `match`, a flag in its frame; the `match` and its one `?` are as they were,
  and after the end of input `explained`, a free function marked `#[inline(never)]`,
  boxes the statement. `lib.rs`'s line on what `parse` parses names it.
- **Tests** (`sqlparse/tests/parse.rs`): `render_statement`'s row (`Explain <the
  statement's>`); `explain_before_each_statement` (`EXPLAIN` before each of the sixteen
  shapes of statement, in four spellings with comments and line breaks, with and
  without a `;`; the spans of the statement inside are of the whole text; `Statement` is
  384 bytes, asserted); `explain_errors` (a second `EXPLAIN` in two cases,
  `EXPLAIN QUERY PLAN`, the word quoted, `EXPLAIN` alone, `EXPLAIN ;`, a second
  statement after it, the word after a statement's end, each with its span);
  `explain_is_a_name_elsewhere` (a column, a table, an alias and a function, under
  `EXPLAIN` too). The stack test holds every query a fourth time, under `EXPLAIN`.
- **`db::sql`**: `plan_with` refuses the new variant, `Unsupported`, `EXPLAIN`, with no
  span, pinned by `tests/explain.rs`'s `explain_is_refused` and a case of
  `sqltests/refused/statements.sqltest`, both to be rewritten at step 4.
- **`docs/sqlparse.md`**: the grammar's `[EXPLAIN]`, a paragraph under "Statements", the
  word among the contextual words, and a row of "Departures from SQLite".
- **Checks**: `cargo test`, `cargo clippy --all-targets -- -D warnings` and `cargo fmt
  --check` pass; no other test was edited. The parser's stack test, its queries under
  `EXPLAIN` among them, passes 10 runs of 10 on 448 KiB.

### Step 2: the alias kept (27 November 2026)

Built as section 9 has it, a change of no behaviour.

- `Source::Table(Table, Option<Box<str>>)` and `Source::System(SystemTable,
  Option<Box<str>>)`, the alias as written; `plan/query.rs`'s `source` takes the alias
  `sources` has in hand. The writes' sources in `exec.rs` (`UPDATE`, `DELETE`) take
  `None`. Every other place that names the two variants takes a `_` or `..`: `plan.rs`
  (`name`, `columns`, the `Debug` form, which shows the name alone as before),
  `plan/query.rs`, `plan/join.rs`, `plan/group.rs`, `plan/choose.rs`, `exec.rs`,
  `exec/join.rs`, `exec/order.rs` and `tests/join_order.rs`.
- **Checks**: the three pass; no test's expectation was edited. `depth`, every shape but
  the known one, passes 10 runs of 10 on 448 and on 416 KiB, as before the step.

### Step 3: the writer (27 November 2026)

Built as sections 4 to 6 have it: `src/sql/explain.rs` (`lines`, `result`), and
`Display` for `Plan` in `plan.rs`. `EXPLAIN` is refused still.

- **The writer**: a `Writer` holds the lines and the numbers of the subqueries written;
  a function a kind of node (`node`, `query`, `tail`, `one`, `access`, `join`, `step`,
  `union`, `insert`, `templates`), each block's `Scope` (the names of its row's
  positions; a group row's aggregates over the row it reads; its captures and the scope
  around it), and the expression writer, `run`, a loop over a list of `Item`s that does
  not recurse: a form's pieces are pushed in its place (`form`, `row_form`), a captured
  value `outer(...)` and a group row's aggregate are pushed in the scope they are
  written in, and a subquery is named when the loop reaches it, so that the first
  naming is the first in the text. A subquery's block is written under the line that
  names it first (`Text::first`), after its header; the writer recurses once a block.
  Ranges are written by `range_conditions` (the shared values first, then each key's
  rest, a row where it goes on past a column; a key the shared values cover whole that
  excludes its place gives its last value as a bound, which no plan the tests made
  needed).
- **Choices the plan left open**: a join's `ids:` line is written for its first step,
  a read of one source as the table says, and not for `hold` (the table names its
  `index` line, `filter:` and `joining:`); a fill's `before:` comes before its steps and
  its `after:` after them, both at its detail level; `distinct by` and the `union` line's
  `by` list the TEXT columns alone, `distinct` and `given once` alone where none is;
  `values: 1 row` for one; a `CREATE TABLE`'s index is `PRIMARY KEY`, `UNIQUE` (a key's),
  `UNIQUE INDEX` or `INDEX`; an aggregate's collation is written inside its call where it
  compares (`min`, `max`, `DISTINCT`): `min(b COLLATE nocase)`; a REAL NaN with its sign
  set is `-NaN` (`0.0 / 0.0` folds to one on the development PC).
- **A departure, found by `explain_round`**: `nullif`'s collation is written on its
  second argument, not its first (section 5). On the first it is the collation, and for
  an untyped NULL the type, of what `nullif` gives, so that `nullif(NULL, nullif(NULL,
  CAST(b AS TEXT)))` was written `nullif(NULL, nullif(NULL COLLATE binary, ...))` and
  planned again to `nullif(NULL COLLATE binary, ...)`. On the second it settles the
  comparison alone.
- **A finding, not fixed: a NULL folded from a typed expression is written `NULL`.** The
  binder folds `CAST(NULL AS REAL)`, and any constant expression that gives NULL, to
  `Bound::Const(Null)`, and the plan keeps no type for it (`Bound` does not change:
  section 2). So `floor(CAST(NULL AS REAL) / i)` is written `floor(NULL / i)`, which is
  refused (`floor` takes a REAL; `NULL / i` is an INTEGER). The values are the same,
  NULL either way; the text alone loses the type. `explain_round` counts such an
  expression apart (its `W` refused with a `Type` error and holding `NULL`) and fails on
  any other refusal. The other choice is a typed NULL kept in the plan and written
  `CAST(NULL AS REAL)`: a change to `Bound` or to the binder's folding. Put to you after
  the build, and left as it is (your decision, 27 November 2026).
- **Tests**: `tests/explain.rs` by hand (`display_is_the_lines`, `a_read_of_one_table`,
  `groups_and_distinct`, `joins`, `compounds`, `subqueries`, `writes`,
  `schema_statements`, `expressions_and_literals`), every text asserted whole: each line
  of section 4's tables, each `Ids`, a range of each shape of section 6, a made read of
  each `Form` (`Gives`, `Value`, `Between` and `In` with a subquery's value, `Set`,
  `RowSet`, `Quantified`) and a lookup of `Gives`, `Compare`, `Between` and `In` with an
  outer column, a fill inside a fill with its `before` and `after`, captured values one
  and two levels out and a captured alias, a subquery named twice written once, a row
  subquery's columns, each write and schema statement, a constant cut at 64, a control
  character, names that need quotes, an alias and none. `tests/explain_round.rs`
  (`EXPLAIN_ROUND_SEED`, `EXPLAIN_ROUND_N`, 600 a seed by default): seeds 301, 302 and
  303, 10,000 expressions each: 9,954, 9,960 and 9,951 held, 44, 34 and 47 skipped (a
  NaN or an infinity), 2, 6 and 2 typed NULLs. The seven oracles call
  `support::check_text` on every plan they make (the scan plans of `order_oracle`,
  `union_oracle` and `write_oracle` among them); `model::setup` is `pub(super)` for
  `explain_round`.
- **Checks**: the three pass.

### Step 4: the statement run (27 November 2026)

Built as sections 7 to 9 have it.

- **`Plan(Node, bool)`**, the flag true for an `EXPLAIN`'s; its `Debug` form
  `Explain(<the node's>)` where it is set, as before where it is not; `Display` writes
  the node's text either way. `plan_with` looks through the wrapper in one `let` before
  `params.uses_of`, so the statement inside is numbered and planned as it is alone; the
  dispatch's arm for an `EXPLAIN` inside an `EXPLAIN`, which the parser never makes, is
  `Unsupported`, `EXPLAIN of an EXPLAIN`. `run_held` returns `explain::result(&plan.0)`
  before its `match` where the flag is set. The tests that make a `Plan` by hand
  (`join_oracle`, `oracle`, `sub_picking`) take `false`.
- **Tests**: `tests/explain.rs`'s `explain_gives_the_lines` (the column and its type,
  the rows the `Display` lines, `create_plan` of the `EXPLAIN` and of its statement the
  same text and, but for spans, the same plan), `explain_runs_nothing` (no row by id or
  walked and no subquery run, by `exec::note`, for queries with subqueries of each kind,
  a subquery in `FROM`, a join, a tail, `SELECT 1 / 0`, each write and each schema
  statement; every table and the system tables read the same after them; an explained
  `DELETE FROM w` leaves `w`'s row, read after it; `SELECT 1 / 0` and a key broken refused
  when run), `explain_refuses_as_its_statement` (a name, a type and an aggregate refused
  at their spans in the whole text, `EXPLAIN COMMIT` and `ALTER TABLE` as without the
  word, `EXPLAIN EXPLAIN` a parse error, parameters shown, missing and unused, a schema
  statement's value unused); `params`' case of values under `EXPLAIN`.
  `sqltests/explain/` (`single`, `joins`, `subqueries`, `groups`, `union`, `writes`, 19
  tests, each plan blessed and read line by line against sections 4 to 6), a line in
  `folders!`; `grammar/statements` (`EXPLAIN` before each kind, the word as a name, the
  four parse errors); `refused/` (each file, a refusal explained); `params/params` (a
  value shown, one missing, one unused). Step 1's two refusals are rewritten: the Rust
  test is gone, and the case of `refused/statements` is a test of its own, the statements
  the layer does not run explained. 520 script tests.
- **`explain/joins`, the plan after a table grows**: the plan's "the loops' order after
  a table grows" could not be shown with tables of a size the suite takes: with both
  scanned the planner's cost of either order is the same (each table read, then `TRY`
  for each pair), and a lookup over a non-unique index wins over a hold only past some
  900 rows. What the test shows is the read: `q` of 16 rows is held, and once grown to
  128 by `INSERT ... SELECT` it is looked up through its key (`ON q.id = p.k`, one outer
  row). Growing `q` to 256 rows in one test made its commit fail, `BaseTooOld`, on the
  simulated cluster.
- **Checks**: the three pass. `depth`, as it is, passes 10 runs of 10 on 448 and on 416
  KiB, every shape but the known one.

### Step 5: the stack and the deliberate breaks (27 November 2026)

- **`depth`**: a phase `explain` in `run_all`, the text of each shape's plan made after
  its two `Debug` forms (`written`, a function of its own, not inlined); and, after
  `run_all` on the same thread, `explain_all`, which runs each shape under `EXPLAIN`
  through `execute` (trace `explain run`), its rows the text and none changed, with
  `run_all`'s variables read by `left_out`. It passes on the 1 MiB it runs on.
- **Measured**: on Windows a thread's stack is rounded up to a multiple of 64 KiB
  (`.claude/rules/sqlparse.md`), so 416 and 448 KiB are one size, and the runs are
  pooled. As built, every shape but the known one passes 60 runs (40 on 448 and 20 on
  416 KiB); the known one fails on 448, five of five, and passes on 512, as before.
- **Before that, two arrangements of the test failed, the product unchanged since step
  4** (where every shape passed 10 runs on each size): with the text made and the
  statement run under `EXPLAIN` both inside `run_all`, "an alias of a chain of ALL in a
  WHERE's chain" overflowed in the `clone` phase, 7 runs of 10 on 448 KiB and 8 of 10
  on 416: `run_all`'s frame, which sits under every phase, had grown by the new phases'
  values (a `Prepared`, a `ResultSet`, the text). With the two in functions of their
  own called from `run_all`, "compounds as scalar subqueries nested, each naming the
  statement's column" overflowed in `explain run` about one run in twelve (55 of 60
  passed; alone, 25 of 30), and passed 40 of 40 with the plan and the run made
  separately in that function rather than through `execute`: planned under the helper's
  frame and `execute`'s, it is within about a frame of the edge on 448 KiB. With
  `explain_all` a pass of its own, whose frame is smaller than `run_all`'s, the
  statement under `EXPLAIN` is planned at no more depth than when it runs, and section
  10 holds as written. Both shapes are among those `.claude/rules/sql.md` names as
  nearest the edge; the committed `depth.rs` with the product of this step passed 20
  runs of 20 on 448 KiB.
- **Every break of section 11 was made, seen to fail and put back**, each by an exact
  replacement reversed, the file checked back byte for byte, then the whole suite run:
  the executor running the statement inside (`explain`: `explain_runs_nothing`,
  `explain_gives_the_lines`, `explain_refuses_as_its_statement`); a join's columns named
  from the wrong start (`explain`: `joins`, `subqueries`; `explain/joins`, five tests);
  ` DESC` dropped (`explain`: three tests; `explain/single`); a subquery's block written
  at every naming (`explain`: `subqueries`); parentheses dropped and a comparison's
  collation dropped (`explain_round`, each); `outer(...)` written as the bare name
  (`explain`: `subqueries`); the alias dropped from a source in `plan/query.rs`
  (`explain`: four tests; `explain/joins`); a range's excluded bound written as included
  (`explain`: five tests; `explain/single`, three); the flag dropped by `plan_with`
  (`explain`: `explain_gives_the_lines`). `explain/joins` gained `a-right-join`, whose
  loops read its tables in another order than written, so that a source named from the
  wrong start shows in a script.
- **Checks**: the three pass. 521 script tests.

### Step 6: the guide and the tidy-up (27 November 2026)

- **`docs/client/sql.md`**: its opening; section 3's rows for `execute` (an `EXPLAIN`)
  and `create_plan` (its `Display` form, the text; "no other call yet" gone); section 4,
  a part of its own, "`EXPLAIN statement`" (what it runs and does not, the result, the
  refusals and parameters, a table of the lines, how expressions and ranges are written,
  the table of what is decided when a statement runs, that the text is not promised, and
  a snippet of a join explained before and after an index is made, run as written in a
  throwaway example on a local system and deleted); "Reading through an index"'s `Debug`
  form points to the text; section 9: `EXPLAIN` out of what it does not do, "a way to see
  ... a plan from SQL" out of "More of joins", and a line for what section 15 leaves.
- **`docs/client/introduction.md`** section 4; **`docs/sqltest.md`** (section 4, how a plan
  is pinned; section 10, the folder's row, and the `index/` row's pointer to it).
- **The rules files**: `.claude/rules/sql.md` (the plan among its plans and paths,
  `explain.rs`, `plan.rs`'s flag, `Display` and alias, `sql.rs`, the tests, "Adding a
  statement", "Adding a form of expression", the stack), `sqlparse.md` (the Project
  paragraph, the statement that holds another, `parse_statement`, the contextual words,
  the stack test's fourth holder, `Statement`'s size asserted), `sqltest.md` (the folder,
  its files, 521 tests), `client-guide.md` (the lines of an `EXPLAIN` in the row for
  `sql`); `AGENTS.md` (the plan in the line for the SQL layer; "Plans not built yet",
  none); `docs/remaining_work.md` (its opening, section 1, section 3's finding of the
  typed NULL, sections 5 and 8). The code's own: `sql.rs`'s module documentation and
  `create_plan`'s, `plan.rs`'s "Adding a statement" and `expr.rs`'s "Adding a form of
  expression".
- **Checks**: the three pass.

### After the build: the review (27 November 2026)

One reviewer read the working tree against `320eac1` and ran some 125 statements through
a throwaway test. Each finding taken was first reproduced by a test that failed, then
fixed:

- **A line could hold a line break** (fixed): `name` quoted a name but wrote a control
  character as it was, so `SELECT a +⏎ 1 FROM t` (a result column named by its text) gave
  a line with a line feed in it, and so did an alias, a table's name and the `distinct by`
  line: a row that was not a line, which section 1 promises. A control character in a name
  is now written `\u{..}`, as in a TEXT literal. Test: `names_hold_no_line_break`, through
  `Display` and through `execute`.
- **The text grew exponentially** (fixed): a captured alias's expression was written at
  each naming, and where it named an alias captured from further out, that one's again,
  so that ten namings a level of `SELECT m0 + ... AS m1 FROM w WHERE EXISTS (...)` gave
  1.2 MB of text at five levels for a statement of 480 bytes. Section 5's "the
  statement's own text bounds" it was wrong. Now, inside a captured alias's expression,
  an alias it captures in turn is written whole the first time and `outer(...)` after
  (`run`, by its scope and number); at its own naming a captured alias is still its
  expression, as section 5 has it. Test: `an_alias_captured_through_levels` (the text of
  three namings over two levels whole; ten namings over twelve levels under four times
  the statement's length).
- **An `output` line under `EXISTS`** (fixed): a chain of `UNION ALL` under `EXISTS` makes
  no items, and its arms had no `output` line, but the compound still wrote one. It is
  left out where no arm makes items. The test of a compound as a subquery in `subqueries`
  changed so.
- **A made read's row bound was written as its conjunct** (fixed): `a = (SELECT ...) AND
  (c, id) > (2, 3)` on an index of `(a, c)` wrote `(c, id) > (2, 3)` on the `index` line,
  where the walk reads `c >= 2` (its `row_place` cuts the key to the run of the index's
  next columns, the cut bound included). `templates` now cuts as the walk does, for a made
  read and a lookup alike: section 6's "a `Form::Gives` as its range would be". Two cases
  in `subqueries`.
- **Docs** (fixed): the guide said that a `LIKE`'s stem, a row `BETWEEN` and a set stay in
  the filter; a row's upper bound and a row bound the index cuts do too.
  `.claude/rules/sqltest.md` still said a script cannot see a plan.
- **Declined**: `check_text` compares the sets of index names, not the reads they stand
  on; a multiset would differ where a subquery copied with an alias is named several
  times in the `Debug` form and written once in the text, and the by-hand texts pin each
  read's index. A subquery copied through a captured alias has its block under the line
  that first names it, which may be deep in a correlated subquery of the block that owns
  it: that is section 4's rule as written.
- **Checks**: the three pass; `explain_round` as before on its three seeds of 10,000;
  `depth`, every shape but the known one, 50 runs on 448 and 416 KiB.
