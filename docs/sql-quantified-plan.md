# `ANY`, `ALL` and `SOME`: design plan

This is a plan for running quantified comparisons in `db::sql`: step 8 of the order in
`docs/remaining_work.md`, section 7. `x op ANY (subquery)`, `x op SOME (subquery)` and
`x op ALL (subquery)`, for each of the six comparison operators, wherever an expression
stands, in a query and in a write, uncorrelated or correlated. The grammar comes first:
`sqlparse` has no node for one today.

```text
SELECT name FROM products p
WHERE price > ALL (SELECT price FROM products WHERE category = 'basic')
  AND stock < ANY (SELECT threshold FROM alerts a WHERE a.product_id = p.id)
        indexes: products_price (price)

  the ALL's subquery   uncorrelated: run once, when the read of products opens. Four
                       things of its values are kept: the least, the greatest, whether
                       a NULL was among them, and whether it gave a row
  products p           read through products_price from the greatest value up, that
                       value excluded; every row if the subquery gave no row; no row
                       if it gave a NULL. The conjunct leaves the filter
  the ANY's subquery   correlated: run for each row the first conjunct keeps, until a
                       threshold above the row's stock is met
```

**Status:** built, every step, 26 November 2026; the Implementation notes give each step's report, the two stack gates and what you decided at them. Before that: written, not built. Two questions were put to you before it was written, on 26
November 2026, and it is written to your answers ([assumptions](#assumptions) 1 and 2).
Sixteen more assumptions are mine, each listed with its other choice: you went through
them all the same day, question by question, and confirmed each as written (3 to 18).
Written against
`bf87294`, 26 November 2026. Section 17 says what I read, what I ran and what I did not
check.

What came from `docs/remaining_work.md`, section 7, step 8:

- **The grammar first**: `ANY` and `SOME` are not keywords, `ALL` is, and no node of the
  tree holds a quantified comparison; whether the two words become reserved was left open.
- **What they mean**: SQLite has none of the three, so the SQL standard sets it, as
  PostgreSQL has it. The subquery has one column, compared as `x = c` would be.
- **What is built for it**: `= ANY` is `IN (subquery)` and `<> ALL` is `NOT IN`; "the
  others can take the kept set (`eval::Set`)", `x > ANY` comparing with the least value and
  `x > ALL` with the greatest.
- **Reading through an index**: `= ANY` as `IN`'s set does; the others "one range from the
  set's greatest or least value, made when the read opens, as a scalar subquery's value
  makes one, and kept in the filter where the set held a NULL".
- **Then** the guide, script tests in `sqltests/subqueries/`, `sub_oracle` and `depth`. Row
  values need row values in the grammar first.

**Four things in those lines did not hold as written**, and the plan says so where it
departs:

- **Two of the twelve are not a comparison with the least or the greatest value.** `x =
  ALL (...)` and `x <> ANY (...)` ask whether every value equals `x`, and whether some value
  differs from it. Both are answered from the least and the greatest together (section 4).
- **The set is not what the other ten need.** They need four things: the least value, the
  greatest, whether a NULL was among the values, and whether there was a row. Those are
  gathered in one pass with nothing sorted, and a subquery of a million rows keeps two
  values, not a million (section 6, assumption 7).
- **A NULL in the set does not call for the filter.** For `ALL`, a NULL among the values
  means the conjunct is TRUE for no row, so the read reads nothing. For `ANY`, a NULL
  changes a FALSE into a NULL and no row kept. The range is exact either way, and the
  conjunct leaves the filter, as a comparison with a scalar subquery's value does
  (section 7, assumption 10).
- **The case that needs care is the subquery of no rows.** `x > ALL (...)` over no rows is
  TRUE for every row, a row whose `x` is NULL included. A read "from the greatest value"
  has no value to read from, and must read every row. Today a template's values give a
  bound or make the read read nothing; this needs a third outcome (section 7).

In short:

1. **The grammar**: after a comparison operator, `ALL`, or a bare `any` or `some` followed
   by `(`, starts a quantified comparison, which takes `(SELECT ...)`. `ANY` and `SOME`
   are not reserved: they stay names everywhere else (assumption 1). `SOME` is `ANY`
   (section 3).
2. **The values** are the standard's: `ANY` is TRUE if the comparison is TRUE for some
   value, `ALL` FALSE if it is FALSE for some value; over no rows `ANY` is FALSE and `ALL`
   TRUE, whatever `x`; otherwise a comparison that is NULL makes the answer NULL
   (section 4).
3. **`= ANY` and `<> ALL` are bound to the `IN` that runs today**, and so read through an
   index, are weighed and are tested as `IN (subquery)` and `NOT IN (subquery)` are
   (section 5).
4. **The other ten are one new form**, `Bound::Quantified`. Uncorrelated, its subquery is
   run at most once a statement and four things kept; correlated, it is run each time, and
   stops as soon as the answer is decided (section 6).
5. **Eight of the ten read through an index**: a bare column, one of `<`, `<=`, `>` and
   `>=`, and an uncorrelated subquery give one bound on the column, made when the read
   opens (section 7).
6. **No new error variant, no new constant, nothing in `tables`.** A statement with no
   quantified comparison is parsed, planned and run as today, but one: `x = any(1)`, a
   call of a function named `any`, is now a parse error (section 3).
7. **The script tests go in `sqltests/subqueries/`** (assumption 2).

Six build steps: the grammar; the values; the reference and the random test; reading
through an index; the stack and the deliberate breaks; the guide and the tidy-up. No step
has a gate for you, but two stop and report if a stack measurement that passes today fails
(steps 1 and 5).

Fourteen things are easy to miss:

- **`x > ALL (...)` over no rows is TRUE, for a NULL `x` too**, and `x > ANY (...)` over no
  rows is FALSE. A `WHERE price > ALL (SELECT ...)` whose subquery finds nothing keeps
  every row.
- **`x > ALL (...)` keeps no row once the subquery gives a NULL**, as `NOT IN` does: it is
  FALSE where a value decides it and NULL everywhere else. Add `WHERE c IS NOT NULL`
  inside.
- **`x <> ANY (...)` is not `x NOT IN (...)`.** It is TRUE if some value differs from `x`,
  so over two different values it is TRUE for every `x` that is not NULL. `NOT IN` is `<>
  ALL`.
- **`x = ALL (...)` is TRUE only if every value equals `x`**: over no rows, or over rows
  that all hold the one value.
- **`SOME` leaves no trace**: the tree and the plan hold `ANY`.
- **`any` and `some` are still names.** `SELECT any FROM some WHERE any = 1` parses as
  today. Only a bare `any` or `some` directly after a comparison operator and directly
  before `(` is the quantifier; quoted, it is a name there too.
- **`x = ANY (1, 2)` is a parse error**, ``expected `SELECT` ``: there is no list form.
  Write `IN (1, 2)`.
- **`x = ANY ((SELECT ...))` is a parse error too**, where `IN ((SELECT ...))` is an `IN`
  of the subquery (assumption 4).
- **The quantifier stands on the right only.** `ANY (SELECT ...) = x` does not parse.
- **A plan shows `= ANY` as `InSubquery`**, and `<> ALL` as `InSubquery` negated: the
  `Debug` form does not say which was written.
- **A quantified comparison's type error is the comparison's**: `` `>` takes two values
  of one type ``, at the whole form, for `= ANY` too (not `IN`'s text).
- **An uncorrelated one reads its whole subquery, once**, even where the first value would
  decide every row: what it keeps has to serve every row. A correlated one stops when
  decided.
- **The subquery is run even where `x` is NULL**, since whether it gives a row decides
  between NULL and the answer over no rows, as for `IN`.
- **A read made from the least or the greatest value runs the subquery when the read
  opens**, whether or not a row would have reached it: the subqueries plan's one exception
  to the promise, again (section 9).

## 1. Terms

- **A quantified comparison**: `x op ANY (subquery)`, `x op SOME (subquery)` or `x op ALL
  (subquery)`. **The operand**: `x`. **The quantifier**: `ANY` or `ALL`. **The operator**:
  one of `=`, `<>` (or `!=`), `<`, `<=`, `>`, `>=`.
- **The values**: the values of the subquery's one column, over its rows.
- **The edges**: what an uncorrelated quantified comparison keeps of its values: the least
  and the greatest that are not NULL, in the comparison's order; whether a NULL was among
  them; whether there was a row.
- **Decided**: an `ANY` is decided once a comparison is TRUE, an `ALL` once one is FALSE.
- **A subquery**, **the query around it**, **correlated**, **uncorrelated**, **a capture**,
  **a run**, **a set**, **a made read**, **a read opens**, **the reference**: as in
  `docs/sql-subqueries-plan.md`, section 1. **A usable conjunct**, **a template**: as in
  its section 8 and the joins plan's section 9.

## 2. What changes, and what does not

Changes:

- `sqlparse`: a variant of `ExprKind` and a small enum beside it; the Pratt loop looks for
  a quantifier after a comparison operator; `docs/sqlparse.md`.
- The walk for unsupported forms goes into a quantified comparison: its operand, then its
  subquery, checked whole. It counts as a subquery in a `LIMIT` or an `OFFSET`.
- The binder binds it: `= ANY` and `<> ALL` to `Bound::InSubquery`, the other ten to a new
  variant, `Bound::Quantified`.
- The evaluator gains one form, and `Subqueries` two calls. `exec/subquery.rs` gains the
  edges, kept by the subquery's number, and the correlated run that stops when decided.
- `plan/index.rs` gains a form beside `Value` and `Set`, and a third outcome of a
  template's values: no bound from it. `plan/choose.rs` gains a line of shares.
- `params.rs`'s walk numbers the parameters of its operand and its subquery.

Does not change:

- `sql::Error`, `NameError` and `ParameterError`: no new variant, so
  `.claude/rules/sqltest.md`'s "Adding a variant of `sql::Error`" does not apply.
- `prepare`, `create_plan` and `execute`; `ResultSet`.
- A statement with no quantified comparison: its tree, its plan, its plan's `Debug` form,
  its rows and the numbers of its parameters. The one exception is in the parser: `x op
  any(...)` and `x op some(...)`, calls of functions of those names directly after a
  comparison operator, which no function of the layer answers to (they are `NoFunction`
  when planned today).
- No keyword is added. `Keyword`, the lexer and its tokens are untouched.
- The three forms of subquery, a subquery in `FROM`, the scopes and the captures; how an
  `IN`'s set is kept, read and weighed; `SEARCH`, `SET_VALUES` and every other number.
- `tables`, `collections`, the merge, the log and every stored byte. The script format, and
  `folders!` in `src/sqltest.rs`.

## 3. The grammar

```
expr := ... | expr compare quantifier "(" query ")"
compare    := "=" | "<>" | "!=" | "<" | "<=" | ">" | ">="
quantifier := ANY | SOME | ALL
```

**Where it is recognised.** In the Pratt loop (`parse_subexpr_at_depth`), when an infix
operator that is one of the six comparisons has been taken, and before its right operand
is parsed:

| The next tokens | It is |
| --- | --- |
| The keyword `ALL` | The quantifier, always: `ALL` is reserved, and nothing else can stand there |
| A bare `any` or `some`, in any ASCII case, and then `(` | The quantifier, always (assumption 1) |
| A bare `any` or `some`, and then anything else | A name, as today: `x = any`, `x = some.c` |
| `"any"` or `"some"`, quoted | A name, as today: `x = "any"(1)` calls a function |

- **After the quantifier**: `(`, then a query, which starts with `SELECT`, then `)`. So `x
  = ALL 1` is ``expected `(`, found `1` ``, and `x = ANY (1, 2)` and `x = ANY ((SELECT a
  FROM t))` are ``expected `SELECT`, found ...``, at the token after the parenthesis.
  `EXISTS` reads its parenthesis the same way (assumption 4).
- **Its precedence is its operator's.** The quantified comparison is built where the
  binary comparison would be, with the same left operand: `a + 1 > ALL (...)` is `(a + 1)
  > ALL (...)`, `a = b > ANY (...)` is `a = (b > ANY (...))`, `a = b = ANY (...)` is `(a =
  b) = ANY (...)`, and `NOT a = ANY (...)` is `NOT (a = ANY (...))`. It is then a left
  operand like any other: `a = ANY (...) AND b`, `a = ANY (...) IS TRUE`.
- **Only after a comparison**: `a + ALL (...)` and `a LIKE ANY (...)` are the errors they
  are today. There is no `NOT` form; write `NOT (a = ANY (...))`.
- **An assignment's `=` is not a comparison**: it is taken by `parse_assignment`, not by
  the loop, so `UPDATE t SET a = ALL (SELECT ...)` and `SET a = ANY (SELECT ...)` stay the
  errors they are today, and `SET a = b = ANY (SELECT ...)` sets `a` to the quantified
  comparison.
- **The words are tested through `at_word`** with `peek_at(1)` for the parenthesis, as
  every contextual word is (`.claude/rules/sqlparse.md`, "Identifiers"), and where a name
  could stand too the bare word before `(` is always the word, with no falling back, as
  `IF` and `COLUMN` are.

**The tree.**

```rust
/// `left op ANY (subquery)`, `left op SOME (subquery)` or `left op ALL (subquery)`.
/// `op` is one of the six comparisons, never arithmetic. `SOME` is `ANY`.
Quantified {
    left: Box<Expr>,
    op: BinaryOp,
    quantifier: Quantifier,
    subquery: Box<Query>,
},

pub enum Quantifier { Any, All }
```

- **Its span** runs from its left operand's start to the closing parenthesis.
- **`Expr` stays 96 bytes**: two boxes and two bytes, less than `Like` holds.
- **Its subquery goes through `parse_subquery`**, so it takes a level of
  `MAX_SUBQUERY_DEPTH` and `SUBQUERY_DEPTH_COST` levels of `MAX_EXPR_DEPTH`, as every
  subquery does. No right operand is parsed, so no level is taken for one.
- **Its height** is one more than the taller of its left operand and its subquery
  (`node_height`, the operator blamed), as an `InSubquery`'s is.
- **The branch in the loop is one call** to a function of its own (`parse_quantified`),
  with the test for a quantifier in another: `parse_subexpr_at_depth` is on the stack
  once a level of nesting.

**What the parser does not check**, as for `IN`: the number of the subquery's columns, and
what the operand is.

## 4. The values

The comparison `x op v` is made for each value `v`, three-valued, as `x op v` is anywhere
(the expressions plan, section 5): NULL where `x` or `v` is NULL.

| | TRUE | FALSE | NULL |
| --- | --- | --- | --- |
| `x op ANY (...)` | The comparison is TRUE for some value | It is FALSE for every value, or there is no row | Otherwise: none is TRUE, and one is NULL |
| `x op ALL (...)` | It is TRUE for every value, or there is no row | It is FALSE for some value | Otherwise: none is FALSE, and one is NULL |

- **Over no rows `ANY` is FALSE and `ALL` is TRUE, whatever `x` is**, a NULL `x` too.
- **A NULL `x`**, over a row or more, is NULL.
- **`SOME` is `ANY`.**
- **`x = ANY (...)` is `x IN (...)`, and `x <> ALL (...)` is `x NOT IN (...)`**: the table
  above gives the subqueries plan's section 4 for those two, line for line.

**From the edges.** For a `x` that is not NULL and values of which one is not NULL at
least, each of the other ten is decided by the least value, the greatest, or both:

| Written | Decided | When |
| --- | --- | --- |
| `x < ANY`, `x <= ANY` | TRUE | `x <` the greatest, `x <=` the greatest |
| `x > ANY`, `x >= ANY` | TRUE | `x >` the least, `x >=` the least |
| `x <> ANY` | TRUE | `x <>` the least, or `x <>` the greatest |
| `x < ALL`, `x <= ALL` | FALSE | Not `x <` the least, not `x <=` the least |
| `x > ALL`, `x >= ALL` | FALSE | Not `x >` the greatest, not `x >=` the greatest |
| `x = ALL` | FALSE | `x <>` the least, or `x <>` the greatest |

Not decided: NULL if a NULL was among the values, else FALSE for `ANY` and TRUE for `ALL`.
With NULLs alone among the values nothing decides, and the answer is NULL.

- **`x <> ANY` and `x = ALL` need no count of the values.** If two values differ, `x`
  differs from one of the least and the greatest; if all are one value, the least is the
  greatest.
- **The order is the comparison's** (section 5): TEXT by its collation, so the least and
  the greatest of `'b'`, `'A'` under `nocase` are `'A'` and `'b'`; an INTEGER `x` against
  REAL values, and the reverse, by the order the evaluator compares the two by, as an
  `IN`'s set is searched today.

Never folded when the plan is made, whatever the operand.

## 5. Binding

- **Where it stands**: wherever an expression's subquery stands (the subqueries plan,
  section 3): a select item, a `WHERE`, an `ON`, a key, a `HAVING`, a sort key, an
  argument, an operand, and the values, assignments, `WHERE` and sort keys of a write. In a
  `LIMIT` or an `OFFSET` it is `Unsupported`, `a subquery in LIMIT or OFFSET`, at the
  form.
- **The order**: the operand is bound first, then the subquery is planned, as for `IN`.
  The walk checks them in that order too.
- **One column**, else `Invalid`, `a subquery of more than one column after ANY or ALL`,
  at the whole form.
- **The comparison** is the one `x op c` would make, `c` being the subquery's select
  item: the types by the rule of the operator, an INTEGER against a REAL as numbers, and
  TEXT by the collation rule with the item as the right operand, its collation the one a
  sort key of it would take (the subqueries plan's assumption 12). Two types that do not
  compare are `Type`, with the operator's own text (`` `>` takes two values of one type
  ``), at the whole form (assumption 6).
- **Its type** is BOOLEAN.
- **Names and captures** are a subquery's: the operand is an expression of the query
  around the subquery; the subquery finds outer names and captures them as section 5 and 6
  of the subqueries plan have it. The form's columns are its operand's and its subquery's
  captures (`Bound::operands`, `Bound::captures`), so that a conjunct that holds one is
  placed at its tables.
- **An aggregate** in the operand is placed by the walk as in any operand: `HAVING
  count(*) > ALL (SELECT ...)` runs. One inside the subquery is the subquery's.

**What it is bound to.**

| Written | Bound to |
| --- | --- |
| `x = ANY (...)`, `x = SOME (...)` | `Bound::InSubquery`, not negated |
| `x <> ALL (...)`, `x != ALL (...)` | `Bound::InSubquery`, negated |
| The other ten | `Bound::Quantified` |

The two that are `IN` keep the quantified comparison's own refusals: the column count's
text above, and the type's `` `=` takes two values of one type `` and `` `<>` takes two
values of one type ``, not `IN`'s. Everything after the binder treats them as the `IN`
they are (assumption 5).

## 6. How one runs

**`= ANY` and `<> ALL`** run as `IN (subquery)` and `NOT IN (subquery)` do today. Nothing
is added.

**The other ten, uncorrelated**: the subquery is run when the evaluation of an expression
first reaches the form (lazily, the subqueries plan's assumption 4), or when a read made
from it opens (section 7). Every row is read, once a statement, and the edges are kept by
the subquery's number:

```rust
/// What an uncorrelated quantified comparison keeps of its subquery's values.
struct Edges {
    /// The least and the greatest that are not NULL, by the comparison's order: `None`
    /// for no such value.
    ends: Option<(Value, Value)>,
    /// Whether a NULL was among them.
    null: bool,
    /// Whether the subquery gave a row.
    rows: bool,
}
```

- **One pass, nothing sorted, nothing else held**: each value is compared with the two
  ends in hand, by the order `Set::of` sorts by (the collation of the comparison for TEXT,
  the values' own type otherwise).
- **The answer for a row** is section 4's "From the edges": no rows first, then a NULL
  `x`, then the decision, then the NULL. Two comparisons at most.
- **`x` is evaluated once**, before the subquery is run, and the subquery is run even
  where `x` is NULL.

**The other ten, correlated**: run each time the form is evaluated, nothing kept. The rows
are folded by section 4's first table, and the run stops as soon as the answer is known:

| | The run stops |
| --- | --- |
| `ANY` | At the first value whose comparison is TRUE |
| `ALL` | At the first value whose comparison is FALSE |
| A NULL `x` | At the first row: the answer is NULL |

**The two ways give the same answer**: the edges are a shorter way to the fold's result,
by section 4. Section 13's tests hold one against the other.

**In a write**, as any subquery (the subqueries plan, section 12): every run is over
before the first row is written, so one that reads the target sees it as the statement
found it.

## 7. Reading through an index

**`c = ANY (subquery)`**, not correlated, is a set: read as `c IN (subquery)` is, by the
rule of the set, and kept in the filter. Nothing is added.

**A usable conjunct, new**: `c op ANY (subquery)` and `c op ALL (subquery)` where `c` is
a bare column of the table, `op` is one of `<`, `<=`, `>` and `>=`, the subquery is
uncorrelated, and the comparison is in the order the column's index keeps (`in_order`).
Eight forms. It gives one bound on its column, lower for `>` and `>=`, upper for `<` and
`<=`, known with the plan; the bound's value is known when the read opens, from the edges:

| The conjunct | The edges | The read |
| --- | --- | --- |
| `c > ANY`, `c >= ANY` | A value | From the least: excluded, included |
| `c < ANY`, `c <= ANY` | A value | To the greatest: excluded, included |
| Any `ANY` | No value: no row, or NULLs alone | Nothing: it is TRUE for no row |
| `c > ALL`, `c >= ALL` | A value, and no NULL | From the greatest: excluded, included |
| `c < ALL`, `c <= ALL` | A value, and no NULL | To the least: excluded, included |
| Any `ALL` | A NULL among the values | Nothing: it is TRUE for no row |
| Any `ALL` | No row | **No bound from it**: it is TRUE for every row, a NULL `c` too |

- **The bound is made as a constant's is**: the value cut to the column's type (an INTEGER
  column against a REAL value, and the reverse, by the index-picking plan's section 5),
  then the tightest bounds of the column, then the ranges. It is a made read
  (`Access::Made`), `Sorted` under a tail and a grouping, never in the index's order.
- **It leaves the filter** when the walk takes it, as `c > (scalar subquery)` does: by
  the table, the rows of the range are exactly the rows the conjunct is TRUE for
  (assumption 10).
- **No bound from it** is new. A template's values today give a bound, or a conjunct that
  is never TRUE (`Made::Nothing`). An `ALL` over no rows gives neither: its template is
  left out of the walk for this read, and the read is the ranges the other templates make,
  or, with none, every row (`Made::Scan`, which only a set makes today; its three readers,
  in `exec.rs` and `exec/join.rs`, take it as it is). The conjunct has left the filter, and
  rightly: it is TRUE for every row.
- **In the rank** it counts as a comparison with a scalar subquery's value: one bound, no
  point, and not counted in the 64.
- **In a join** it is a template that waits for the read and does not read the joined
  row: a later table is held through the made read, made once, when the first row of the
  loops reaches it, as for a scalar subquery's value.
- **In a write's `WHERE`** it is picked as in a query's.

**Not usable**, and so in the filter: a correlated one; an operand that is not a bare
column; `c = ALL (...)` and `c <> ANY (...)`; `c <> ALL (...)`, as `NOT IN` is.

## 8. The estimate

| The conjunct | The share kept |
| --- | --- |
| `c = ANY (...)` | As `c IN (subquery)`: `SET_VALUES / values(c)`, at most 1 |
| `c op ANY (...)`, `c op ALL (...)`, `op` one of `<`, `<=`, `>`, `>=`, uncorrelated | 1/4, as a comparison with a value |
| Any other quantified comparison | 1/2: "anything else" |

A made read from the edges costs an index's ranges read once, as one from a scalar
subquery's value does. What the subquery costs to run is not weighed, as for every
subquery. No number is new.

## 9. The promise, the reference and the oracle

**The reference** of a statement is the subqueries plan's (section 13): every table of
every query scanned and held, each subquery run where an expression's evaluation reaches
it. A quantified comparison in it is section 4's first table, folded over every value.

**The promise** is that plan's, with its one exception, which this plan meets again: a
plan that makes a range from the edges runs the subquery when the read opens, where the
reference runs it when a row first reaches its conjunct. If no row does, and the subquery
fails, the plan fails where the reference gives its rows.

It holds otherwise because the ranges section 7's table makes hold exactly the rows the
conjunct is TRUE for, the three cases without a value among them, and because `= ANY` and
`<> ALL` are the `IN` the subqueries plan already holds to it.

## 10. The stack

Nothing recurses that did not: a quantified comparison is a subquery in an expression, and
nests 16 deep at most, by the parser. But two enums grow by a variant, and in a debug
build each variant adds to the frames of the derived `Debug`, `Clone` and `PartialEq`:

- **`ExprKind`**, in `sqlparse`, whose margin on 448 KiB is about 7 KB of 427
  (`.claude/rules/sqlparse.md`, "The margin in bytes"). Step 1 runs
  `deepest_inputs_fit_on_a_1_mib_stack` on 448 KiB, 10 runs of 10, with the quantified
  shapes added. It passes there today.
- **`Bound`**, in `db::sql`, which stays 64 bytes (`tests/subqueries.rs` asserts it; by my
  count `Quantified` holds two bytes more than `InSubquery`, inside its padding). Step 5
  runs `depth` on 448 and 416 KiB against what passes there today: every shape but the
  alias of the tallest item named in the tallest `ON`, which overflows on 448 KiB today
  and which you kept as it stands.

**If a shape that passes today fails**, the step stops and reports what overflows before
anything is changed to fit. The remedies, in the order I would try them: the new branch's
work moved out of the frame that grew; then, in `sqlparse`, the quantified comparison
taking an extra level with `descend`. Not a larger stack, and not a lower
`MAX_EXPR_HEIGHT` without your word.

## 11. The plan and the executor

**`expr.rs`**: one variant.

```rust
/// `operand op ANY (subquery)` or `operand op ALL (subquery)`, each value of the
/// subquery's one column compared with the operand by `by`. Never `= ANY` or `<> ALL`,
/// which are `InSubquery`.
Quantified {
    operand: Box<Bound>,
    op: CompareOp,
    all: bool,
    subquery: Box<Subquery>,
    by: By,
    span: Span,
},
```

Its arms in `captures` and `operands` (the two that have a wildcard or would compile
without it are section 13's breaks), and in `bind.rs`'s `foldable`.

**`expr/bind.rs`**: the walk's arm (the operand pushed, then the subquery) and the form in
its test for a subquery in a window; `Binder::bind`'s arm, one call to `quantified`, which
binds the operand, plans the subquery, checks the one column, finds `by` with the
operator's text, and makes one of the two variants. `in_subquery` and it share what they
share.

**`expr/eval.rs`**: `Edges`; one form more in `eval`, one call; two calls more in
`Subqueries`:

```rust
/// The edges of an uncorrelated quantified comparison's subquery, by `by`: run when
/// first asked for, and kept.
fn edges(&self, subquery: &Subquery, by: &By, row: &[Value], env: &Env<'_>) -> Fails<Rc<Edges>>;

/// `x op ANY (subquery)` or `x op ALL (subquery)` for `row`, `x` evaluated: `how` is
/// the operator, the quantifier and `by` together.
fn quantified(&self, subquery: &Subquery, x: &Value, how: &How<'_>, span: Span,
    row: &[Value], env: &Env<'_>) -> Fails<Option<bool>>;
```

The operator, the quantifier and `by` travel as one value: `contains` takes seven
arguments with `self`, which is as many as clippy allows.

**`exec/subquery.rs`**: `Kept::Edges`; `edges`; `quantified`, from the edges where the
subquery is uncorrelated and by the fold that stops where it is correlated.

**`plan/index.rs`**: a form beside `Value` and `Set`, the subquery, the operator, the
quantifier and `by`; its arms in `has_outer` (no), `waits` (yes), `gives_points` (no) and
`bounds`; `template` takes the eight forms; `instantiate` gives it its bound from the
edges, and gains the third outcome, which `ranges_for` leaves out of the walk.

**`plan/choose.rs`**: `share`'s line for the eight forms.

**`params.rs`**: the walk's arm, which its `match` without a wildcard asks for.

The exact shapes are the build's. What is fixed: no variant of `sql::Error`; a plan with
no quantified comparison has the `Debug` form of today; `Bound` stays 64 bytes; `= ANY`
and `<> ALL` are `InSubquery` in a plan.

**Errors.** No new variant:

| Error | From |
| --- | --- |
| `ParseError` | ``expected `(` `` after `ALL`; ``expected `SELECT` `` after the parenthesis; the depth limits' two texts |
| `Unsupported` | `a subquery in LIMIT or OFFSET`, at the form |
| `Invalid` | `a subquery of more than one column after ANY or ALL`, at the form |
| `Type` | The operator's text, at the form, for `x` and the subquery's column |

**Built for a rewrite to come** (the subqueries plan, section 15): nothing here goes
against its six points. A quantified comparison's subquery is bound before a read is
chosen, reads the query around it through its captures alone, and is run in
`exec/subquery.rs` alone. A pass that makes `EXISTS` and `IN` joins can take `> ANY` and
`> ALL` with them.

## 12. The source

| File | Change |
| --- | --- |
| `sqlparse/src/ast.rs` | `ExprKind::Quantified`, `Quantifier` |
| `sqlparse/src/parser.rs` | The test for a quantifier and `parse_quantified`, from the Pratt loop |
| `sqlparse/tests/parse.rs` | `render`'s row; the cases of section 13; the stack test's shapes |
| `src/sql/expr.rs` | `Bound::Quantified`; `captures`, `operands` |
| `src/sql/expr/bind.rs` | The walk; `quantified`; `foldable` |
| `src/sql/expr/eval.rs` | `Edges`; the form; `Subqueries::edges` and `quantified` |
| `src/sql/exec/subquery.rs` | The edges kept; the two ways of section 6 |
| `src/sql/plan/index.rs` | The form of a template; the bound from the edges; no bound from it |
| `src/sql/plan/choose.rs` | The share |
| `src/sql/params.rs` | The walk's arm |
| `src/sql.rs` | The module's documentation |

Nothing in `sqlparse/src/lexer.rs`, `tables`, `collections`, `magoi`, `src/sql/names.rs`,
`src/sql/plan/query.rs`, `plan/join.rs`, `plan/order.rs`, `plan/group.rs`,
`plan/write.rs`, `exec.rs`, `exec/join.rs`, `src/sqltest.rs`, the merge or the stored
formats, unless a step's report says why.

## 13. Tests

**The parser** (`sqlparse/tests/parse.rs`), by tree shape and by message and span:

- Each of the six operators (and `!=`) with `ANY`, `SOME` and `ALL`, in any case of the
  words; `SOME` giving `ANY`'s tree; the span.
- The precedences of section 3, each pinned, with `NOT`, `AND`, `IS TRUE`, `COLLATE` on
  the operand, and a chain.
- `any` and `some` as names: a column, a table, an alias, `x = any`, `x = some.c`, `x =
  "any"(1)`, a function `any(1)` anywhere but after a comparison.
- The errors: `x = ALL 1`, `x = ANY (1, 2)`, `x = ANY ()`, `x = ANY ((SELECT a FROM t))`,
  `x = any(1)`, `x + ALL (SELECT ...)`, `ANY (SELECT ...) = x`, `x = ALL`.
- An assignment: `SET a = ALL (SELECT ...)` and `SET a = ANY (SELECT ...)` the errors of
  today, and `SET a = b = ANY (SELECT ...)` a quantified comparison assigned.
- The limits: nested 16 deep and 17, and a chain to the height limit; the same in the
  limits tests of the schema statements, the data statements and the held queries, as far
  as each takes a shape of expression; its deepest forms in
  `deepest_inputs_fit_on_a_1_mib_stack`.

**The layer** (`src/sql/tests/`), a new topic and the topics that are there:

- **`quantified`**, new: each of the twelve by hand, over the cases of section 4: decided,
  not decided, a NULL `x`, a NULL among the values with and without a value that decides,
  NULLs alone, no rows; each type; an INTEGER against REALs and the reverse; TEXT under
  `nocase`, where the least and the greatest are the collation's; `SOME`; in each place of
  the subqueries plan's section 3 and in each write; the plan of `= ANY` equal to `IN`'s
  and of `<> ALL` to `NOT IN`'s, by their `Debug` forms; an uncorrelated one run once
  (`exec::note`), and not at all behind an `AND` that is FALSE or over an empty table; a
  correlated one stopping at the value that decides it, by the rows read; the refusals,
  their texts, spans and order; nested three deep.
- **`quantified`**, the two ways: each of the ten, correlated, against the same statement
  with the outer column's value written in as a constant, row by row.
- **`quantified`**, written out: for each of the twelve in a `WHERE`, the rows kept are
  those of the same statement written with `EXISTS` (`EXISTS (SELECT 1 FROM s WHERE x op
  c)` for `ANY`, `NOT EXISTS (SELECT 1 FROM s WHERE (x op c) IS NOT TRUE)` for `ALL`).
- **`sub_picking`**: the eight usable forms' access from the plan's `Debug` form; each row
  of section 7's table by the rows read (`exec::note`), with a column of points before it
  and with none; an INTEGER column against REAL values at a cut; the conjunct out of the
  filter; the forms not usable; under a tail, a grouping, an `UPDATE` and a `DELETE`; at a
  join's first table and a held one.
- **`sub_oracle`**: the form in its generator, its writer and its reference, each
  operator and both quantifiers, uncorrelated and correlated, nested, in every place it
  generates a subquery. The reference folds section 4's first table over every value,
  three-valued, and knows nothing of edges. All three of its checks: the scanned plan
  against the reference; the chosen plan and every usable read made, at the factors and
  budgets it runs, against the first; each correlated one run again with its captured
  values as constants.
- **`sub_sqlite`**: SQLite has no quantifier, so some ten statements written with
  `EXISTS` and `IN`, with the rows SQLite 3.50.4 gave, beside the quantified statement
  that must give the same rows here. Not with `min` or `max`: `x > (SELECT max(c) ...)`
  is NULL over no rows, where `x > ALL (...)` is TRUE, and passes over a NULL among the
  values, where `ALL` does not.
- **`types`**: each form for every type of `x` and of the subquery's column.
- **`params`**: a parameter in the operand and in the subquery, numbered by the text.
- **`correlated`**: the captures in the plan's `Debug` form; a conjunct that holds one
  placed at its table in a join, by every order, and waiting for an outer join's group.
- **`join_order`**: an order of two tables that turns on the share of `c > ALL (...)`
  being 1/4 and not 1/2.
- **`halloween`**, **`atomic`**: an `UPDATE` whose `WHERE` holds `> ALL` of a subquery
  that reads the target; one that fails at the last row.
- **`depth`**: quantified comparisons nested as deep as the parser takes, uncorrelated and
  each naming the statement's column; the tallest expression as an operand; each in a
  write.
- **`picking`**, **`ranges`**, **`oracle`**, **`join_picking`**, **`subqueries`**:
  untouched: the check that nothing else moved.

**The script files**, in the folders that are there (assumption 2):

| File | New | What goes in it |
| --- | --- | --- |
| `subqueries/quantified.sqltest` | Yes | The twelve forms; every case of NULL and of no rows; `SOME`; each type, collations, an INTEGER against REALs; in each clause; nested |
| `subqueries/correlated.sqltest` | No | Each quantifier naming an outer column; in a join and an aggregate query |
| `subqueries/index.sqltest` | No | Each row of section 7's table by its rows, against the same statement on a table with no index |
| `subqueries/writes.sqltest` | No | A quantified comparison in each write, reading the target |
| `logic/null.sqltest` | No | The quantifiers' NULLs beside `IN`'s |
| `params/params.sqltest` | No | A parameter on each side |
| `grammar/select.sqltest` | No | The forms that parse; `any` and `some` as names; the parse errors |
| `refused/query.sqltest`, `refused/writes.sqltest` | No | The column count, the types, a `LIMIT`, and their place in the order of refusals |

A case sorts its rows unless the order is what it is about.

**Deliberate breaks**, each made, seen to fail a named test, and put back (the file touched
after):

- `ANY` over no rows given TRUE; `ALL` over no rows given FALSE, and given NULL for a NULL
  `x`; a NULL among the values ignored; `x <> ANY` answered as `NOT IN`; `x = ALL` decided
  by the least alone; `>` answered with `>=`'s edge; the least and the greatest taken in
  `binary` under `nocase`.
- An uncorrelated one run for each row; a correlated one's edges kept after its first run;
  a correlated `ALL` not stopping at its first FALSE (by the rows read); the subquery not
  run for a NULL `x`.
- The walk not going into the form's subquery (a `REGEXP` inside not refused), and the
  form passed in a `LIMIT`; `Bound::captures` leaving it out, so that a conjunct is placed
  before its table; `Bound::operands` leaving its operand out; `params.rs`'s arm leaving
  out the subquery.
- An `ALL` over no rows reading from a bound, and reading nothing; an `ALL` with a NULL
  reading its range; an `ANY` of NULLs alone reading every row; the bound included where
  it is excluded; the conjunct kept out of the filter where its template was not taken;
  the share left at a half.
- In the parser: `any (` after `+` read as the quantifier; a quoted `"any"` read as the
  quantifier; the quantified comparison built with the right operand's power, so that `a =
  b > ANY (...)` groups to the left.

## 14. Documentation

- **`docs/sqlparse.md`**: the grammar of section 3 among the operators, on the levels of
  `=` and of `<`; `ANY` and `SOME` in the list of words that are not reserved, with their
  one position; "Departures from SQLite", a row: SQLite has no quantified comparison, and
  reads `x = any(1)` as a call. Its opening paragraph on what `db::sql` runs.
- **`.claude/rules/sqlparse.md`**: the Project paragraph; the contextual words; a
  convention for the form (where the loop looks, that `SOME` is `ANY`, that the branch is
  one call); the sizes and the measurement of step 1.
- **`docs/client/sql.md`**: section 4, "Subqueries": the fourth form, its values by
  section 4's first table, what is kept, when each is run and when a correlated one
  stops; "Reading through an index": the eight forms and section 7's table, and `= ANY` as
  the set; section 5.2 and 5.3: the NULLs, the types and the collation; 5.6; section 9: the
  three words out of what it does not do (line 1731), with the list form and row values in
  their place; section 10: rules on `ALL` over no rows, on `ALL` and `<> ALL` over a NULL,
  and on `<> ANY` against `NOT IN`. Every snippet run, as `.claude/rules/client-guide.md`
  says.
- **`docs/client/introduction.md`**, section 4, if its line on what SQL runs names the
  forms.
- **`docs/sqltest.md`**, section 10: `quantified.sqltest` in the row of `subqueries/`.
- **`.claude/rules/sql.md`**: this plan among its plans; the form, `Edges`, the two
  variants it binds to, the form of a template and the third outcome; the new tests;
  "Adding a form of expression"; the stack's new measurement.
- **`.claude/rules/client-guide.md`**: "the three forms" in its row for `sql`.
- **`AGENTS.md`**: the plan in the line for `.claude/rules/sql.md`, and "Plans not built
  yet".
- **`docs/remaining_work.md`**: its opening, sections 1 and 7's step 8, and section 8
  where it lists what a subquery costs.

## 15. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo fmt`.
No step makes a commit.

1. **The grammar.** Section 3, in `sqlparse`, with its tests and `docs/sqlparse.md`. In
   `db`, only what the new variant makes the compiler ask for: the walk refuses the form
   as `Unsupported`, `a quantified comparison`, at the form, until step 2; `params.rs`'s
   arm; the binder's arm to `refused`.
   - Tests: the parser's of section 13; `grammar/select.sqltest`.
   - Done when: the checks pass; no test that parsed a statement before was edited; and
     `deepest_inputs_fit_on_a_1_mib_stack` passes on 448 KiB, 10 runs of 10, with the new
     shapes. If it fails there, the step stops and reports what overflows (section 10).
2. **The values.** Sections 4 to 6: the walk, the binder, `Bound::Quantified`, the two
   bound to `InSubquery`, the evaluator, the edges, the two ways; in a query and in a
   write. Step 1's refusal goes.
   - Tests: `quantified`; `types`; `params`; `correlated`; `halloween`, `atomic`;
     `subqueries/quantified.sqltest`, `correlated.sqltest`, `writes.sqltest`,
     `logic/null.sqltest`, `params/params.sqltest`, `refused/`.
   - Done when: the checks pass; `Bound` is 64 bytes; no test of a plan's `Debug` form was
     edited; and sixteen quantified comparisons nested, each naming the statement's
     column, plan and run on the depth test's thread.
3. **The reference and the random test.** `sub_oracle`'s generator, writer and reference,
   its first and third checks; `sub_sqlite`.
   - Done when: the checks pass, and three breaks of section 13's first line have each
     failed `sub_oracle`.
4. **Reading through an index.** Section 7 and 8: the form of a template, the bound from
   the edges, no bound from it, the share.
   - Tests: `sub_picking`; `sub_oracle`'s second check; `join_order`;
     `subqueries/index.sqltest`.
   - Done when: the checks pass; `SELECT * FROM products WHERE price > ALL (SELECT price
     FROM products WHERE category = 'basic')` shows a made read of the index on `price`,
     and its tests count the rows above the greatest value read by id and no other, every
     row where no product is `basic`, and none where a `basic` price is NULL; and every
     plan `picking`, `ranges`, `oracle`, `join_picking` and `sub_picking` made before is
     as before.
5. **The stack and the deliberate breaks.** `depth`; every break of section 13 not yet
   made.
   - Done when: the checks pass; `depth` passes on the 1 MiB it runs on; measured on 448
     and 416 KiB, 10 runs of 10, every shape that passes there today passes, the new ones
     too; and every break has been made and put back. If a shape that passes today fails,
     the step stops and reports what overflows before anything is changed to fit.
6. **The guide and the tidy-up.** Section 14, the guide's snippets run,
   `docs/remaining_work.md`.

No step measures a speed: the plan adds no number, and a made read from the edges is a
made read from a scalar subquery's value, which the subqueries plan's step 7 timed.

## 16. Later, and not part of this plan

- **Row values**: `(a, b) = ANY (SELECT x, y ...)`, which is the grammar's first.
- **A list or an array after the quantifier**: `x = ANY (1, 2)`, `x > ALL (?)`. The
  standard has neither; PostgreSQL has the array.
- **`x = ANY ((SELECT ...))`**, the doubled parentheses `IN` takes.
- **`c = ALL (...)` read as a point**, where the edges are one value and no NULL.
- **The edges from an index's two ends**: `x > ALL (SELECT c FROM t)` with an index on
  `t.c` needs the index's last entry, whether its first is a NULL, and whether `t` has a
  row, not a read of `t`. With "Aggregates answered from an index"
  (`docs/remaining_work.md`, section 5).
- **A correlated one's edges as a bound** at a later table of a join, and **its result
  kept by its captured values**: the subqueries plan's section 20, for every form.
- **A quantified comparison made a join**: `> ANY` a semi-join and `> ALL` an anti-join
  with its NULLs and its empty case kept, in the pass of `docs/remaining_work.md`, section
  5, "Correlated subqueries made joins".
- **An uncorrelated `ANY` that stops reading when every row is decided**: it cannot know
  that before the rows are read.

## 17. What I checked

**Read:** `AGENTS.md`; `docs/remaining_work.md`, whole; `docs/sql-subqueries-plan.md`, its
opening and sections 1 to 21 and its first six assumptions; `.claude/rules/sql.md`,
`sqlparse.md` and `client-guide.md`; `docs/sqlparse.md`, whole; in `sqlparse/src/`,
`ast.rs`'s `ExprKind`, `parser.rs` to `Boxes` and from `parse_subexpr` to `parse_cast`
with `peek_at` and `at_word`, and the `keywords!` list; in `src/sql/`, `expr.rs`,
`exec/subquery.rs`, `expr/eval.rs` to `is_true` and from `like` on, `expr/bind.rs`'s
walk, `bind`, `compare`, and from `like` to `foldable`, `plan/index.rs` from `Operand` to
`instantiate` with the opening of `made_pick` and `walk`, `plan/choose.rs`'s `share` and
`ranges_cost`, and `params.rs`'s walk of expressions; the outline of
`src/sql/tests/sub_oracle.rs` and of `sqlparse/tests/parse.rs`; `plan/index.rs`'s `walk`;
the headings of `docs/client/sql.md`; `sqltests/grammar/select.sqltest`'s opening, which
holds parse errors beside the forms that parse.

**Run:** a search for `ANY`, `SOME` and `ALL` in the guide, the rules, `docs/sqltest.md`,
`sqltests/` and the parser's tests (the guide's line 1731 is the one that names them; the
rest are `UNION ALL` and `SELECT ALL`); a search, without regard to case, for `any` and
`some` used as a name in `sqltests/`, `sqlparse/tests/`, `src/sql/` and `docs/client/`:
none; a search for the readers of `Made::Scan` (three). `git log -1 --format=%h` gave
`bf87294`. Nothing was compiled.

**Run against SQLite** (3.50.4, through Python 3.14's `sqlite3`, 26 November 2026; `a (id,
x)` of 10, 20 and NULL, `b (id, y)` of 10, 15 and NULL, `e` empty; the script is not in
the repository):

- `x = ANY (SELECT ...)`, `x < SOME (SELECT ...)` and `x > ANY (SELECT ...)` are `near
  "SELECT": syntax error`, so `any (` and `some (` are read as calls; `x > ALL (SELECT
  ...)` is `near "ALL": syntax error`.
- `any` and `some` are names there: a table `"any"` with a column `"some"` is read by
  `SELECT some FROM "any"` and `SELECT some FROM any AS some`. `all` is not.
- `x IN (SELECT y FROM b)` gave 1, NULL, NULL for 10, 20 and NULL, and `NOT IN` 0, NULL,
  NULL; over `e`, 0 and 1 for every `x`, the NULL one too: what section 4 gives `= ANY`
  and `<> ALL`.

**Read of PostgreSQL** (its "Subquery Expressions" page, current version, fetched 26
November 2026; PostgreSQL itself was not run, and none is installed here):

- `ANY`: "The result is 'false' if no true result is found (including the case where the
  subquery returns no rows)", and null "if there are no successes and at least one
  right-hand row yields null for the operator's result".
- `ALL`: "'true' if all rows yield true (including the case where the subquery returns no
  rows)", and "NULL if no comparison with a subquery row returns false, and at least one
  comparison returns NULL".
- "SOME is a synonym for ANY. IN is equivalent to = ANY." "NOT IN is equivalent to <>
  ALL." The subquery "must return exactly one column".
- Its key words appendix lists `ALL` and `ANY` as reserved in PostgreSQL and in SQL:2023,
  SQL:2016 and SQL-92. `SOME`'s row was past what the fetch returned.

**Not checked:**

- **The SQL standard's own text**, and any database run: section 4 rests on PostgreSQL's
  page and on SQLite's `IN`.
- **Doubled parentheses and a `NOT` form in PostgreSQL**: its page says only "a
  parenthesized subquery".
- **That `Bound` stays 64 bytes** with `Quantified`: by my count of `InSubquery`'s fields
  plus two bytes.
- **What the new variants cost the stack**, in `sqlparse` and in the layer. Nothing was
  built. Steps 1 and 5 measure.
- **That the least and the greatest by a value's own order are the edges an operand of
  the other numeric type needs** (an INTEGER `x` against REALs): it rests on what
  `Set::contains`'s search rests on today, that the two orders agree, zeros' signs and
  NaNs included. `sub_oracle` and `quantified` hold it.
- **How `instantiate`'s third outcome is best shaped**, and whether `Made::Scan`'s
  readers need a word changed. `walk` passes over a `None` in its list as a conjunct that
  is not usable, which I read; that nothing else rests on a template taken with the plan
  giving its bound when the read opens, I did not trace.
- **`src/sql/tests/depth.rs`, `join_order.rs`, `sub_picking.rs` and `sub_sqlite.rs`**,
  beyond `.claude/rules/sql.md`'s account: how each takes its new cases.
- **`docs/client/sql.md`'s text**, past its headings and line 1731;
  `docs/client/introduction.md`'s section 4.
- **How the parser's limits tests and its stack test take a new shape**: I read their
  names and the list of wrappers, not their bodies.

## Assumptions

**Decided by you, 26 November 2026**, before the plan was written:

1. **`ANY` and `SOME` are not reserved.** After a comparison operator, a bare `any` or
   `some` followed by `(` is always the quantifier. *Other choices:* the quantifier only
   when `SELECT` follows the parenthesis, so that nothing that parses today changes and `x
   = ANY (1, 2)` is refused later, as an unknown function; or both words reserved, as the
   standard has them.
2. **The script tests go in `sqltests/subqueries/`**: a new file `quantified.sqltest` and
   cases in the files that are there. *Other choice:* a folder of their own.

**Mine.** Each was put to you on 26 November 2026, question by question, with its other
choice beside it, and you confirmed every one as written.

3. **`SOME` is parsed to `ANY`'s tree**, as `ISNULL` is to `IS NULL`'s. *Other choice:* a
   third quantifier in the tree, which nothing would read.
4. **The quantifier takes `(SELECT ...)` and nothing else**: `ANY ((SELECT ...))` is a
   parse error, as `EXISTS ((SELECT ...))` is. *Other choice:* the doubled parentheses
   read as the subquery, as `IN` reads them (SQLite's reading of `IN`; it has no
   quantifier to compare).
5. **`= ANY` and `<> ALL` are bound to `Bound::InSubquery`**, so that the set, its read
   through an index, its share and their tests serve them with nothing added, and a plan's
   `Debug` form does not say which was written. *Other choice:* all twelve in the new
   variant, with the set's code reached from both.
6. **The refusals' texts**: the type's is the operator's own (`` `>` takes two values of
   one type ``), for `= ANY` too; the column count's is `a subquery of more than one
   column after ANY or ALL`, for `SOME` too. *Other choice:* `IN`'s two texts for the two
   that are `IN`.
7. **An uncorrelated one keeps the edges, not the set**: the least, the greatest, whether
   a NULL was seen, whether there was a row, gathered in one pass. *Other choice:* the set
   as `remaining_work.md` has it, which sorts every value and holds each once, and needs
   no new thing kept.
8. **An uncorrelated one reads its whole subquery, once; a correlated one stops when
   decided**, and at the first row for a NULL `x`. *Other choice:* the correlated one
   gathering its edges at each run, one way in place of two, which reads every row of
   every run.
9. **The subquery is run even where `x` is NULL**, as `IN`'s is. *Other choice:* NULL at
   once, which is wrong over no rows.
10. **The eight usable forms leave the filter**, as a comparison with a scalar subquery's
    value does. *Other choice:* kept in the filter, as a set and a `LIKE` are, which costs
    two comparisons a row read and asks nothing of the range but that it hold the rows;
    its share would then need a line of its own in `ranges_cost`, as a set's has.
11. **`c = ALL (...)` and `c <> ANY (...)` are never read through an index.** *Other
    choice:* `= ALL` as a point where the edges are one value (section 16).
12. **The shares**: 1/4 for the eight usable forms, 1/2 for the rest, `IN`'s for `= ANY`.
    None is measured, as the other shares are not.
13. **An `ALL` over no rows gives no bound, and one with a NULL, or an `ANY` with no
    value, reads nothing**: section 7's table. *Other choice:* none that gives the rows.
14. **The quantifier stands on the right, after a comparison, and there is no `NOT`
    form.** *Other choice:* none in the standard.
15. **A quantified comparison has its operator's precedence**, `<` tighter than `=`, as
    the binary comparison has in this dialect (SQLite's levels).
16. **The texts of the parse errors** are the parser's ordinary ones (``expected `(`,
    found ...``, ``expected `SELECT`, found ...``). *Other choice:* a message of its own
    for `ANY (1, 2)` that names `IN`.
17. **Between steps 1 and 2 the layer refuses the form** as `Unsupported`, `a quantified
    comparison`. It is in no test after step 2.
18. **The tests' choices**: a topic of its own in `src/sql/tests/` (`quantified`), the
    form added to `sub_oracle` and not given an oracle of its own, and `sub_sqlite` held
    to SQLite's rows for the statements written out.

## Implementation notes

### Before the build

Measured on `bf87294` with the working tree as the plan found it, 26 November 2026: `cargo
test` passed (1,100 tests of `db`); `deepest_inputs_fit_on_a_1_mib_stack` passed 10 runs of
10 on 448 KiB; `depth` passed 10 runs (a run being the whole test once) on 448 and on 416 KiB with the one known shape
(the alias of the tallest item named in the tallest `ON`) left out, and that shape overflowed
on 448 KiB, as the subqueries plan records. Today's errors for the inputs the plan keeps were
read from the parser before it changed: `SET a = ALL (...)`, `x + ALL (...)`, `x LIKE ALL
(...)` and `x = ALL (...)` were ``expected an expression, found `ALL` ``; `SET a = ANY
(...)`, `ANY (...) = x`, `x LIKE ANY (...)` and `x = ANY (...)` ``expected an expression,
found `SELECT` ``; `x = any(1)` parsed, a call.

### Step 1: the grammar

`ExprKind::Quantified { left, op, quantifier, subquery }` and `Quantifier { Any, All }` in
`ast.rs`; `Expr` is still 96 bytes. In `parser.rs`, `comparison` (the six, from
`infix_binding_power`), `Parser::keyword_operator_power`, `quantifier_at`, `word_at` (which
`at_word` now calls, so the two words are still tested by the contextual words' one test)
and `parse_quantified`. In `db`, what the compiler asked for: `params.rs`'s arm, the
binder's arm to `refused`, and the walk's refusal, `Unsupported`, `a quantified comparison`.

**The stack gate, and a departure from section 3.** Built as section 3 has it, the test for
a quantifier and the call of `parse_quantified` a branch of the Pratt loop after the
comparison was taken, `deepest_inputs_fit_on_a_1_mib_stack` failed 8 runs of 10 on 448 KiB.
Each case run alone, three times, on a throwaway filter: four shapes that passed before
failed, one or two runs of three each, and no new one did: the subqueries in `FROM` nested
16 deep with 31 nested `CAST`s at the bottom, as a view's query and as an `INSERT`'s, over
plain and over qualified tables. `parse_subexpr_at_depth` is on that path once for each
`CAST`, so the branch's slots in its frame are paid some 31 times, and the margin there was
some 4 KB (`.claude/rules/sqlparse.md`, "The margin in bytes"). The step stopped and
reported, with the first of section 10's remedies tried: the loop as it was, and the
quantified comparison found and parsed as a keyword operator is: `keyword_operator_power`,
now a method, gives a comparison followed by a quantifier its comparison's left power, and
`parse_keyword_operator` hands it on with a plain `return self.parse_quantified(...)`,
which writes into its own return slot. With it the four shapes passed 10 runs (a run being the whole test once) alone,
and the whole test, the new shapes in it, 10 runs (a run being the whole test once) on 448 KiB. **You kept it** (26
November 2026), and the steps went on. The grammar, the trees and every message are as
section 3 has them.

**Tests.** In `sqlparse/tests/parse.rs`: `render`'s row (`(Gt All a [s])`);
`quantified_comparisons` (the seven spellings of the six operators with `ANY`, `any`,
`SOME`, `sOmE`, `ALL` and `all`, the span, the parts; comments between the words; a `UNION`,
a join and a tail in the subquery; a select item, a call's argument, an `ON`, a `HAVING`
and a sort key); `quantified_comparison_precedence` (section 3's cases, chains of
quantified comparisons, `IS`, `IN`, `BETWEEN` and `COLLATE` around one, one inside
another's subquery, and an operator after one taking it whole, as after an `IN`: `a = ANY
(...) < c` is `(a = ANY (...)) < c`, which section 3 does not name); `any_and_some_are_names`;
`quantified_comparison_errors` (section 13's errors, the errors of before after `+`, `LIKE`,
`IN`, `NOT` and an assignment's `=`, and `SET a = b = ANY (...)` parsed). The limits: two
kinds more in `subquery_depth_is_limited`, the chains in
`long_operator_chains_are_an_error_not_a_stack_overflow` (127 quantified comparisons, as
an `IN` of a subquery takes), a quantified comparison of every clause in
`height_is_counted_through_subqueries`, and the nest and the chain in `assert_limits_in`
(so in the schema and data statements) and `limits_in_held_queries`. The stack test gained
quantified comparisons nested 16 deep through `WHERE`s and select items, through the second
`SELECT` of a `UNION`, a chain of 127, the tallest operand, and one under 15 subqueries in
`FROM`; and the nest and the chain in every wrapper. `grammar/select.sqltest` gained four
tests: the forms, the names, and the errors of section 13.

### Step 2: the values

The walk takes the form (its operand pushed, then its subquery, checked whole; a subquery in
a `LIMIT` or an `OFFSET`), and step 1's refusal went. `Binder::quantified` binds the operand,
then plans the subquery through `Binder::compared`, which `in_subquery` now calls too (one
column, the comparison by `by` with the item's collation, the subquery numbered); the
comparison's text comes from `comparison`, which `compare` calls too. `= ANY` and `<> ALL`
are made `Bound::InSubquery`; the other ten `Bound::Quantified`. In `expr/eval.rs`: `How`
(the operator, the quantifier and `by`, with `decides` and `undecided`, which the
correlated fold and the edges share), `Edges` (`take`, `rows`, `null`, `ends`, `answer`, by
section 4's "From the edges"), the form, and `Subqueries::edges` and `quantified`. In
`exec/subquery.rs`: `Kept::Edges`, `edges` (every row, kept by the subquery's number) and
`quantified` (from the edges where uncorrelated; else a run that stops at the first value
that decides, or at the first row for a NULL operand).

**The stack gate again, and a departure from section 11.** Built with the variant section
11 sketches, `Bound::Quantified { operand, op, all, subquery, by, span }`, `depth` with its
new shapes passed on 1 MiB, and on 448 and 416 KiB failed 3 runs of 3. Each shape alone on
448 KiB: three that passed before failed, every time, and no new one: an alias of the
tallest chain of `+` copied into a `WHERE`, into a sort key, and into a key and a `HAVING`,
bound trees of some 250 levels. Each phase of the first, run alone on its own thread of 448
KiB (a throwaway test): parsing, planning, `{:?}`, `{:#?}` and the run fit, and the derived
`Clone` of the plan overflowed (so did the comparison and the drop, which clone first). The
derived traits of `Bound` keep a slot in their frame for each field of each variant, and
that frame is on the stack once a level: the variant's six fields cost the 250 levels more
than the margin left. The step stopped and reported, with a remedy tried: the variant
holds its parts boxed whole, `Bound::Quantified(Box<Quantified>)`, `expr::Quantified` a
struct of the six (its operand and subquery not boxed again), so that its arm holds one
slot. With it every shape of `depth` but the known one passed 10 runs (a run being the whole test once) on 448 and on
416 KiB, the new ones among them, and the known one still overflowed on 448 and passed on
512. **You kept it** (26 November 2026). `Bound` is still 64 bytes.

**Tests.** The topic `quantified`, new: the twelve by hand (section 4's first table worked
out for six operands over five groups, no rows, two values, one value twice, a value and a
NULL, NULLs alone: 60 values, each checked uncorrelated and correlated); `SOME`, `some` and
`!=`; the types (an INTEGER against REALs and the reverse, TEXT under `nocase` where the
edges differ from `binary`'s, a written `COLLATE`, BLOB, BOOLEAN, an untyped NULL's column,
the refusals' texts and spans); each place an expression stands and each write; `= ANY`
and `<> ALL` planned as `IN` and `NOT IN` (`Debug` forms without spans equal); how often it
is run and how far a correlated run reads, by `exec::note` (an uncorrelated one once, not at
all behind a FALSE `AND` or over an empty table, every row of it; a correlated one stopping
at the deciding value, at the first row for a NULL operand); the refusals and their order;
nested three deep; the ten correlated against the same statement with the outer row's values
written in, 300 rows; the twelve against the same statement written with `EXISTS`, 120
statements. `types` gained `every_quantified_comparison_for_every_type`; `params` one with a
parameter on each side; `correlated` one (the captures, the `Debug` form, a conjunct placed
at its tables in every order and read, waiting for a `LEFT JOIN`'s NULLs); `halloween` an
`UPDATE` whose `>= ALL` reads the target, and a correlated one that would change one row,
not twenty, had it seen its own writes; `atomic` an `UPDATE` and a `DELETE` whose
quantified comparison fails at the last row. `depth` gained `ANY` and `ALL` nested 16 deep,
uncorrelated, naming the statement's column, as a select item, an `ALL`'s operand a chain of
126 `+`, and an `UPDATE` and a `DELETE` of them nested 16 deep; all pass on 1 MiB. The
scripts: `subqueries/quantified.sqltest`, new (eleven tests: the twelve forms, every case of
NULL and of no rows, `SOME`, each type, the collations, each clause, nested), and a test
each in `subqueries/correlated`, `subqueries/writes`, `logic/null`, `params/params`,
`refused/query` and `refused/writes`. The refusals' expectations were blessed and read line
by line; every row was written by hand from section 4's table.

### Step 3: the reference and the random test

`sub_oracle`: `Form::Quantified { x, c, op, word }` in the generator (each of the six
operators; `ANY`, `SOME` and `ALL`, `ALL` one time in two; a column against itself, or an
INTEGER one against the REAL one one time in three; as a conjunct, `NOT` before it one time
in five, nested as the other forms are, and as a select item one time in three where a
statement has one), the writer (`x op word (SELECT c ...)`, its span the whole form's), and
the reference (`Reference::quantified`: section 4's first table folded over every value,
three-valued, knowing nothing of edges; an uncorrelated one's values read whole and kept, a
correlated one read until a value decides it or, for a NULL operand, the first row, as the
layer reads it, so that an error in a later row is where the layer meets it). The roll of a
conjunct went from ten to thirteen, so that `model`'s conjuncts keep the share that makes
some statements fail (with twelve, ten of seed 4's 250 statements failed, where the test
asks for more than ten). It counts what it met and asserts each case more than ten times: on the default
seed 3,027 quantified comparisons evaluated, 1,101 over no rows, 96 of a NULL operand, 23
left NULL by a NULL value, 1,447 decided by a value. The first and third checks pass on the
default seed and seeds 1 to 8, and so does the whole test once step 4's reads were built. `sub_sqlite`: `quantified_comparisons_as_sqlite_wrote_them`,
eleven statements in a `WHERE` and three select items, each beside the text SQLite 3.50.4
ran (`EXISTS`, `NOT EXISTS ... IS NOT TRUE`, `IN`, `NOT IN`, and for a select item's three
values a `CASE` of two `EXISTS`), and the rows it gave, written in (run 26 November 2026,
the script in the scratchpad, not kept).

**Breaks of section 13's first line**, each made, run, and put back byte for byte: `ANY`
over no rows given TRUE; a NULL among the values ignored; `>`'s `ANY` answered with `>=`'s
edge (in `Edges::answer`). Each failed `sub_oracle`, and `quantified::the_twelve_by_hand`,
`correlated_against_the_values_written_in`, `the_same_rows_as_with_exists`, `some_is_any...`
and `sub_sqlite::quantified_comparisons_as_sqlite_wrote_them`.

### Step 4: reading through an index

`index::Form::Quantified { subquery, op, all, by }`: `template` takes the eight forms
(uncorrelated, a bare column of the table, one of `<`, `<=`, `>`, `>=`, in the order the
column's index keeps), `leaves: true`; `has_outer` no, `waits` yes, `gives_points` no,
`bounds` by its operator. `instantiate` gives an `Instance`: `Usable`, `Never` (what `None`
was) or `Always`, the third outcome, which `ranges_for` puts in the walk as a `None`, a
conjunct no index answers. From the edges: over no rows `Never` for `ANY` and `Always` for
`ALL`; `Never` for an `ALL` over a NULL and an `ANY` of NULLs alone; else the least for `>`
and `>=` of `ANY` and `<` and `<=` of `ALL`, the greatest for the others, through the cut
and `gives` a constant takes. `Made::Scan`'s three readers took the new outcome as it was.
`choose::share` gives the eight forms a quarter.

**Tests.** `sub_picking`: `quantified_comparisons_read_from_their_edges` (the eight, and
`SOME`, by their `Debug` form and by the rows read by id, the range's rows and no other;
each row of section 7's table; an `ALL` over no rows keeping a row NULL in its column; a
column of points before it on `(k, b)`, over no rows the points' ranges whole; beside a
bound of its own column, the other bound alone; an INTEGER column against REAL values at a
cut; the forms not usable; under a tail and a grouping, sorted; an `UPDATE` and a
`DELETE`); `a_quantified_comparison_at_each_step_of_a_join` (the first table's made read, a
later table held through one, and a later table's lookup with a bound from the edges, each
the same rows held, looked up and chosen, at both factors); `the_openings_statement` (95
rows above the greatest `basic` price read by id and no other; every row by a scan with no
`basic` product; none read with a `basic` price NULL). `join_order`: eight shares in
`the_share_of_each_form`, and an order of two tables that turns on the quarter (held at
1,500,000 rows, read again at a half). `sub_oracle`'s second check now meets made reads from
the edges on `ix`. `subqueries/index.sqltest` gained a test of ten statements on `p` and on
its twin `q`. Every plan `picking`, `ranges`, `oracle`, `join_picking` and `sub_picking`
made before is as before: their tests pass unchanged.

### Step 5: the stack and the deliberate breaks

**The stack.** `depth`'s new shapes (step 2's) pass on the 1 MiB it runs on. Measured with
every step built, each shape but the known one (the alias of the tallest item in the
tallest `ON`) passes 10 runs (a run being the whole test once) on 448 and on 416 KiB, the quantified ones among them, and
the known one still overflows on 448 KiB and passes on 512 (a throwaway `SQL_DEPTH_SKIP` let
the rest run past it; taken out after). The parser's stack test passes 10 runs (a run being the whole test once) on 448
KiB with its new shapes (step 1).

**The deliberate breaks**, each made alone, its tests run, and the file put back byte for
byte and touched (a script in the scratchpad, not kept); step 3's three are above:

| Break | Failed |
| --- | --- |
| `ALL` over no rows given FALSE | `quantified::the_twelve_by_hand` and four more of the topic, `sub_sqlite`, `params`, `sub_picking`, `sub_oracle` |
| `ALL` over no rows given NULL for a NULL `x` | `quantified::the_twelve_by_hand`, `how_often...`, `the_same_rows_as_with_exists`, `sub_oracle` |
| `x <> ANY` answered as `NOT IN` (bound to `InSubquery`) | `quantified::the_twelve_by_hand`, `eq_any_is_in...`, `sub_sqlite`, `sqltest::subqueries`, `sub_oracle` |
| `x = ALL` decided by the least alone | `quantified::the_twelve_by_hand`, `the_types_and_the_collations`, `sub_oracle` |
| The edges taken in `binary` under `nocase` | `quantified::the_types_and_the_collations`, `sqltest::subqueries` (not `sub_oracle`, which compares a column with itself and met no such pair) |
| An uncorrelated one run for each row | `quantified::how_often_it_is_run_and_how_far_it_reads` |
| A correlated one's edges kept after its first run | `quantified::correlated_against_the_values_written_in`, `correlated::a_quantified_comparison`, `params`, `sub_sqlite`, `sub_oracle` |
| A correlated `ALL` not stopping at its first FALSE | `quantified::how_often_it_is_run_and_how_far_it_reads`, by the rows read |
| The subquery not run for a NULL `x` | `quantified::the_twelve_by_hand` and three more, `correlated::a_quantified_comparison`, `sub_oracle` |
| The walk not going into the form's subquery | `quantified::the_refusals_and_their_order`, `sqltest::refused` |
| The form passed in a `LIMIT` | `quantified::the_refusals_and_their_order`, `sqltest::refused` |
| `Bound::captures` leaving it out | `correlated::a_quantified_comparison`, `sub_sqlite` |
| `Bound::operands` leaving its operand out | `correlated::a_quantified_comparison`, `sub_picking::a_quantified_comparison_at_each_step_of_a_join`, `sub_sqlite` |
| `params.rs`'s arm leaving out the subquery | At the first try, nothing: `params::parameters_in_a_quantified_comparison` numbered the same either way, the subquery's `?` the last bare one. It gained a bare `?` after the subquery's, and then failed |
| An `ALL` over no rows reading from a bound (after NULL) | `sub_picking::quantified_comparisons_read_from_their_edges`, `the_openings_statement`, `sqltest::subqueries` |
| An `ALL` over no rows reading nothing | the same; `sub_oracle` on seeds 3 and 4, not on the default seed or seeds 1 and 2 |
| An `ALL` with a NULL reading its range | `sub_picking::quantified...`, `sqltest::subqueries`, `sub_oracle` |
| An `ANY` of NULLs alone reading every row | `sub_picking::quantified...`, `sqltest::subqueries` (not `sub_oracle` on the default seed: the third outcome and the `ANY` of no value are held by `sub_picking` and `index.sqltest`, and by `sub_oracle` only on some seeds) |
| The bound included where it is excluded | `sub_picking` (three tests), `sqltest::subqueries`, `sub_oracle` |
| The conjunct kept out of the filter where its template was not taken | `sub_picking::quantified_comparisons_read_from_their_edges` (a case added for it before the break: `k = (SELECT min(x) ...) AND a > ALL (...)`, read through `t_k`, the comparison in the filter) |
| The share left at a half | `join_order::the_share_of_each_form`, `held_looked_up_and_read_again` |
| The parser: `any (` after `+` read as the quantifier | `any_and_some_are_names`, `quantified_comparison_errors` |
| The parser: a quoted `"any"` read as the quantifier | `any_and_some_are_names` |
| The parser: the quantified comparison built at `=`'s level, so that `a = b > ANY (...)` groups to the left | `quantified_comparison_precedence` |

### Step 6: the guide and the tidy-up

`docs/client/sql.md`: section 4's "Subqueries" (the two rows of the table, a paragraph on the
quantified comparisons, the column count's and the type's refusals, when each is run and what
is kept, where a correlated one stops, the plan's `Debug` form, two lines added to its
snippet), "Reading through an index" (two rows of the table, and what a bound from the edges
reads, the three cases without a value among them), sections 5.2, 5.3 and 5.6, section 9 (the
three words out of what it does not do, the list form, an array, the doubled parentheses, `=
ALL` as a point and the edges from an index's ends in their place) and section 10 (rules 24 to
26). The snippet of "Subqueries", with the quick start before it, was run as a throwaway
example, deleted after, and gave what the guide shows. `docs/client/introduction.md`'s
section 4 names no form, and is as it was. `docs/sqlparse.md` (step 1, and its opening on what
`db::sql` runs, which was older than the joins); `docs/sqltest.md` section 10;
`.claude/rules/sql.md`, `sqlparse.md`, `sqltest.md` and `client-guide.md`; `AGENTS.md`;
`docs/remaining_work.md` (its opening, sections 1 and 7's step 8, and a point in section 8);
the module documentation of `src/sql.rs`, `expr/eval.rs` and `exec/subquery.rs`. The script
files: 431 tests, 22 of them new.

### The review

One reviewer, given the plan and the working tree, probed some 120 pairs of `Edges::answer`
against the correlated fold (NaNs of both signs, the infinities, both zeros, `i64`'s ends, REALs
past 2^53, NULLs), some 190 made reads against an unindexed twin (the third outcome beside
points, a bound, a set, in joins of every kind, under a grouping and a tail), 86 statements
against SQLite 3.50.4's `EXISTS` rewrites (four differed, each the dialect's `0 > -0.0`), 49
parser inputs for their errors and spans, and `sub_oracle` on seeds 9 to 20, and found no wrong
result, error, span or panic. Two findings:

- **A chain of quantified comparisons through the operand cost far more stack than a chain of
  `IN`**, accepted and fixed. Section 10 counted the subquery's nesting, 16 deep, and not the
  operand's, which the parser lets go to 127 (`b >= ANY (...) >= ANY (...) ...`, BOOLEAN at each
  level). Probed on the public API, 127 of them planned on 384 KiB but not 320 (an `IN` chain
  on 192), and copied in through an alias, 126 and 126, overflowed in `create_plan` on 448, 512
  and 576 KiB, and fitted from about 704. `depth` had no such shape. Measured here: the box held
  the subquery by value, so `expr::Quantified` was 528 bytes, held in a slot of
  `Box<Quantified>::clone` and again of `Quantified::clone` at every level of the derived
  `Clone`, as of the other derived traits; and `Binder::quantified` built it in its own frame.
  The fix keeps step 2's decision, the parts boxed out of `Bound`'s arm, and makes the box
  small: `Bound::Quantified { operand: Box<Bound>, rest: Box<Quantified> }`, so that the derived
  traits go down the operand as they go down an `IN`'s, and `Quantified` holds the operator,
  the quantifier, the subquery boxed, `by` and the span, 56 bytes; the binder builds the node in
  `quantified_bound`, not inlined. `depth` gained the two shapes, a chain of 127 `ANY` and an
  alias of a chain of 127 `ALL` copied into a `WHERE`'s chain; both pass 3 runs of 3 on 448
  and on 416 KiB (the alias one overflows on 384, as the `+` ones do), and every shape but the
  known one 10 runs on each. The plan's `Debug` form now shows `Quantified { operand, rest:
  Quantified { op, all, subquery, .. } }`; the guide says so.
- **The third outcome in a join was not pinned by a test that sees the plan**, accepted:
  `sub_picking::a_quantified_comparison_at_each_step_of_a_join` gained an `ALL` over no rows
  held through a made read (every row of `t`) and in a lookup (the points' ranges whole), and
  an `ALL` over a NULL in a lookup and an `ANY` of NULLs alone at the first table (no row),
  each by its plan and its rows. Of the breaks of section 7's table, it fails three; the
  fourth, an `ALL` over no rows reading after NULL, needs a NULL in the column, which `t` has
  not, and fails the one-table test.

The reviewer could not make the breaks again or run the guide's snippet, and did not run the
parser's stack test on 448 KiB; those are this build's, above.

