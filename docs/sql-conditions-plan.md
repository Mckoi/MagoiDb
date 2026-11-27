# Conditions rewritten: design plan

This is a plan for rewriting a query's conditions in `db::sql` before its reads are
chosen: stage 1 of the order in `docs/remaining_work.md`, section 8 ("The order to take
them in"). Today a condition reaches an index only as it was written. Two that say the
same thing read differently, and a condition that follows from two others is never made.

```text
SELECT * FROM users WHERE id = 1 OR id IN (2, 3)

today                                with this plan
scan users                           search users
  filter: id = 1 OR id IN (2, 3)       index users_pkey: id = 1 OR id = 2 OR id = 3

SELECT * FROM users WHERE id = boss AND boss = 2

today                                with this plan
search users                         search users
  index users_boss: boss = 2           index users_pkey: id = 2
  filter: id = boss                    filter: id = boss AND boss = 2

  today's lines are `EXPLAIN`'s, run on 27 November 2026 (section 18); the lines beside
  them are what the rules of this plan give, written by hand, not run
```

**Status:** built, every step, on 27 November 2026 ([Implementation
notes](#implementation-notes)); a review the same day changed section 8's "never
evaluated" for joins (its last note, "After the review"). No question was put to you before it was written: every [assumption](#assumptions) is mine, each with its other choice.
You went through all seventeen the same day, question by question, and confirmed each
as written; with assumption 2 you asked for an entry in `docs/remaining_work.md`,
"`LIKE` exploits indexes when able", which is in its section 5. It is built before
`docs/sql-planner-form-plan.md`, by your answer to that plan's assumption 12.
Written against `e4579f5`, with the working tree's `docs/remaining_work.md` (its
section 8 gained the order this plan is a stage of, not yet committed). Section 18 says
what I read, what I ran and what I did not check.

In short:

1. **A rewrite of a block's conditions**, in a new module `plan/conditions.rs`, between
   the binding of a `WHERE`, an `ON` and a `HAVING` and the choice of a read (section
   3). It changes the list of conjuncts a read is chosen over, and nothing else of the
   plan.
2. **A test for two bound expressions being the same**, which the derived `==` is not,
   since it compares spans (section 4).
3. **An `OR` of one column is an `IN`**, and a condition common to every arm of an `OR`
   is taken out of it (section 5).
4. **Conditions on one column are met**: the points of every conjunct on it, cut by its
   bounds, so that `id = 1 AND id = 2` reads nothing (section 6).
5. **A BOOLEAN column is a point**: `WHERE active`, `NOT active`, `IS TRUE` and the
   rest, which only `active = TRUE` is today (section 7).
6. **Conditions inferred through an equality**: from `a = b` and a condition on `b`,
   the same condition on `a`, and from `a = b` and `b = c`, `a = c`; kept only where a
   read takes it, so that none is ever evaluated (section 8).
7. **The estimate counts a condition and its copies once** (section 9), with a gate for
   you: it can change the order of a join's loops.
8. **A `HAVING` on a key is a `WHERE`** (section 10).
9. **A switch for the tests**: `Choices` gains the rewrites, off for the reference, so
   that every oracle holds a statement rewritten against the same one left alone
   (section 14).
10. **No statement that runs today gives other rows, and none that runs today fails**
    (section 12). A statement that fails today may run: fewer rows are read.

Nine build steps: the switch and the test of sameness, a change of no behaviour; the
BOOLEAN column; conditions met; the `OR`; inferred conditions on one table and in
writes; inferred conditions in joins and the estimate; the `HAVING`; the stack and the
deliberate breaks; the guide and the tidy-up. Step 6 has a gate for you. Every step
that touches the planner stops and reports if a stack measurement that passes today
fails.

Nine things are easy to miss:

- **An inferred condition is never evaluated.** One that no index answers is dropped,
  not put in a filter, so it cannot raise an error or cost a comparison.
- **Sameness leaves spans out and nothing else**: `a = b` and `b = a` are different, and
  so is anything that holds a subquery. It may only err towards "different".
- **An equality carries a condition only in its own collation**: `a = b` in `binary`
  says nothing of `a = 'x'` in `nocase`. An INTEGER equal to a REAL carries nothing.
- **Nothing is carried from the query into an outer join's `ON`** (section 8, "What a
  scope sees"; section 17). The shape `u LEFT JOIN o ON o.user_id = u.id WHERE u.id =
  2` reads `orders` as it does today.
- **A common factor is taken out of an `OR` only where it cannot fail, or, on one
  table, stands first in every arm**: otherwise a statement could fail where today it
  runs.
- **A `HAVING` moves only where it compares a key in the key's collation**: a group of
  `'A'` and `'a'` under `nocase` shows one of them, and a `binary` comparison of it is
  not the same for both rows.
- **The text of an `EXPLAIN` shows the conditions as rewritten**: an `IN` where an `OR`
  was written, a condition nobody wrote on an `index` line.
- **The reference of every oracle has the rewrites off.** With them on in both, a wrong
  rewrite would be held against itself.
- **The join's estimate changes for statements nobody rewrote**: three equalities
  written in a ring count as two (section 9).

## 1. Terms

- **A block**: one `SELECT` with its tail, as `plan/query.rs` has it. **A conjunct**: an
  operand of a `WHERE`'s, an `ON`'s or a `HAVING`'s top `AND`, or the whole of one that
  is no `AND`.
- **A condition of constants** on a column: a conjunct that reads that column and
  nothing else of a row, of a form section 8 lists.
- **An equality**: a conjunct `a = b` of two bare columns, compared as two values of one
  type. **A class**: the columns a chain of equalities in one collation joins.
- **Inferred**: made by the rewrite, written by nobody. **A copy**: an inferred
  condition, the column of another put for its own. **A family**: a written condition
  and its copies.
- **A scope**: the conjuncts that are true together (section 8).
- **Usable**, **the walk**, **points**, **bounds**, **answered**, **the residual**: as in
  `docs/index-picking-plan.md`. **A run**, **a group**, **inside**, **a conjunct's
  place**, **held**, **looked up**, **a share**: as in `docs/sql-joins-plan.md`. **A
  made read**, **a captured value**: as in `docs/sql-subqueries-plan.md`.
- **The reference**: a statement planned with every table scanned and held
  (`Choices::scanned`), which the oracles hold a plan against.

## 2. What changes, and what does not

Changes:

- `src/sql/plan/conditions.rs`, new: the rewrite (sections 3, 5, 8 and 10).
- `src/sql/expr.rs`: `Bound::same` (section 4) and `Bound::fails` (section 5).
- `src/sql/plan/index.rs`: `usable_at` takes four forms of a BOOLEAN column (section
  7); `walk` meets a column's points (section 6); `pick_at` and `made_pick` are told
  which conjuncts are inferred, and leave those out of the residual (section 8).
- `src/sql/plan/query.rs`, `group.rs`, `write.rs`, `join.rs`: each calls the rewrite
  where it has its conjuncts (section 3); `join::Conjunct` gains whether it is inferred
  and its family; `join::steps` leaves out an inferred conjunct no read took.
- `src/sql/plan/choose.rs`: the two rules of section 9.
- `src/sql/plan.rs`: `Choices` gains the switch (section 14).
- The guide, the rules files, `docs/remaining_work.md` (section 15).

Does not change:

- `Node`, `Step`, `Reading`, `Access`, `Bound`: no field, no variant. A rewritten
  condition is a `Bound` of a form there is.
- The executor and the evaluator: nothing under `src/sql/exec/` and nothing of
  `expr/eval.rs`.
- The binder, the order of refusals, every error and its span.
- What a statement that runs today gives: its rows, and with an `ORDER BY` their order.
- Crossed bounds: `age > 50 AND age < 20` is one range of its index today, whose ends
  have crossed, and gave no rows when run (section 18). It stays so.
- A lookup's and a made read's templates: they take a column's first points as today.
- `tables`, `collections`, `magoi`, the stored formats, `sqlparse`.
- No new variant of `sql::Error`, no new constant an application sees.

## 3. Where the rewrite stands

A block's conditions are bound whole before any read is chosen, and each path then
splits its filter at the top `AND` and chooses over the list (`index::conjuncts`). The
rewrite works on that list, in four places:

| Path | Where | The list |
| --- | --- | --- |
| A plain query on one source | `query::planned`, before `index::pick` | the `WHERE`'s |
| An aggregate query or a `SELECT DISTINCT` on one source | `group::planned`, before `index::pick` | the `WHERE`'s, and the `HAVING`'s that move (section 10) |
| An `UPDATE` and a `DELETE` | `write.rs`, where the selection is picked over | the `WHERE`'s |
| A join | `join::planned`, after the `ON`s' and the `WHERE`'s conjuncts are listed and before `Problem::new` | each `ON`'s and the `WHERE`'s |

A subquery's block and an arm's go through `query::planned` or `join::planned`, so they
are rewritten as a statement's query is. A source that is not a table of the partition
(a system table, a subquery in `FROM`) is scanned: the rules of sections 5 and 10 still
apply to its conditions, and every inferred condition is dropped, since nothing answers
it. In the reference nothing is rewritten at all (section 14).

**The rules, in order**, over one list:

1. a `HAVING`'s conjuncts that move are put after the `WHERE`'s (section 10);
2. each conjunct that is an `OR` gives up its common factors, which take its place in
   the list, what is left of the `OR` after them (section 5);
3. each conjunct that is an `OR` of one column becomes an `IN` (section 5);
4. the classes are made, and the inferred conditions put after every written one
   (section 8).

Conditions are met (section 6) and a BOOLEAN column read (section 7) inside
`index::usable_at` and `index::walk`, when a read is chosen, not by a rule of the list.

**Two things the list keeps**, which the code after it rests on:

- **No conjunct is an `AND`** (`index::conjuncts`'s comment). A rule that makes an `AND`
  puts its operands in the list one by one.
- **A conjunct's place in the list is its name.** `Walk::answered`, `Looked::answered`
  and `join::steps` hold positions in the list a read was chosen over. So the rewrite
  runs before the list is handed to any of them, the inferred conditions are its last
  entries, and one number, how many were written, says which they are.

**One pass.** The rules run once, in the order above. A factor taken out of an `OR`
can leave an `OR` of one column, which rule 3 then takes; nothing a later rule makes is
given to an earlier one.

## 4. The same expression

`Bound`'s derived `PartialEq` compares spans, so two conditions written in two places
are never equal by it. `Bound::same(&self, other: &Bound) -> bool` compares everything
but spans:

- the same variant, the same operator, the same `By`s, the same collation of a `LIKE`,
  the same `negated`, the same function of a call, the same type of a `CAST`;
- a constant by `Value`'s `==`, which for two REALs is their bits;
- the operands in the order written: `a = b` is not the same as `b = a`, and `a AND b`
  not as `b AND a`;
- **different, always**: anything that holds a subquery (`Scalar`, `Exists`,
  `InSubquery`, `Quantified`, a row form with a subquery, a row's `Element`), and a
  `LIKE` whose pattern was not read when the plan was made.

It is a loop over two lists of its own, one push for each pair of operands, and does not
recurse (section 13). It may answer "different" for two expressions that are the same;
it must never answer "the same" for two that are not. Stage 3 of the order wants the
same test for a subquery, an aggregate and an alias written twice, and widens it then.

## 5. An `OR`

**A common factor.** For a conjunct that is an `OR`, read each arm as the operands of
its top `AND` (an arm that is no `AND` is one operand). An operand `f` of the first arm
is a factor if every other arm has an operand that is the same as `f` (section 4), and:

- `f` cannot fail, or
- the block has one source, and `f` is the first operand of every arm.

A factor is taken out: one operand the same as it leaves each arm, and `f` becomes a
conjunct of the block. The factors are looked for in the first arm's order and stand in
the list where the `OR` stood, in that order, with what is left of the `OR` after them:
so a row the factor refuses evaluates nothing of the `OR`, as today. If an arm is left
with no operand, the `OR` is true wherever the factors are and is dropped whole; else
the arms, each the `AND` of what it has left, are the `OR` again.

```text
(age = 30 AND name = 'a') OR (age = 30 AND name = 'c')
    age = 30 AND (name = 'a' OR name = 'c')          a factor
    age = 30 AND name IN ('a', 'c')                  and then an OR of one column
```

`(a AND b) OR (a AND c)` and `a AND (b OR c)` have the same value for every TRUE, FALSE
and NULL of `a`, `b` and `c`, and so do `a OR (a AND b)` and `a`: step 4 holds both by
their 27 and 9 rows. What differs is which operands are evaluated. Today each arm
evaluates its operands in order until it is decided; after, the factor is evaluated
first. Where the factor stands first in every arm, the rewritten form evaluates no
operand today's does not. Where it stands later, it is evaluated for a row whose
earlier operands were FALSE in every arm, which today never reach it: so such a factor
is taken only if it cannot fail. In a join the first place is not enough either: a
factor that reads fewer tables than its `OR` is placed at an earlier table of the loops,
and is evaluated there for outer rows that today never reach the `OR`. So in a join a
factor is taken only if it cannot fail.

**`Bound::fails`** says whether evaluating an expression can raise an error. It is
written at step 4 from a read of `expr/eval.rs`, one arm a variant, and answers "it
can" for every form it does not list. The forms expected to be listed as never failing,
none of which was checked against the evaluator (section 18): a constant, a column, a
captured value, `NOT`, `AND` and `OR`, a comparison, `BETWEEN`, `IN` of a list, `IS
NULL`, `IS TRUE` and the like, each over operands that cannot fail.

**An `OR` of one column.** A conjunct that is an `OR` whose every arm is one of

- `c = k` or `k = c`, `c` a bare column and `k` a constant,
- `c IN (k1, ...)`, not negated, every element a constant,

all on the same column `c`, becomes `c IN (...)`: the arms' constants in the order
written, each with the `By` its arm compared by, not negated, with the first arm's span.
An `IN`'s list already holds a `By` for each element, so the arms need not agree on
one.

The two have the same value for every row: `c = 1 OR c = NULL` and `c IN (1, NULL)` are
both TRUE for 1 and NULL for anything else. They evaluate alike too: from the left, to
the first that is equal. `index::usable_at` then takes the `IN` as it takes any, each
element in the column's order or not usable at all.

Not taken: an `OR` with an arm on another column, an arm that is a bound (`c < 5 OR c >
10`), and an `OR` nested in an arm (section 17).

## 6. Conditions on one column are met

Today `index::walk` takes, for each of an index's columns, the first conjunct written
that gives points, and leaves any other on that column in the filter:

```text
WHERE id = 1 AND id > 5                    WHERE id IN (1, 2, 3) AND id IN (2, 3, 4)
search users                               search users
  index users_pkey: id = 1                   index users_pkey: id = 1 OR id = 2 OR id = 3
  filter: id > 5                             filter: id IN (2, 3, 4)
```

With this plan, where the first conjunct that gives points on the column gives its own
(`Gives::Points`):

- **The points are those every such conjunct has**: each conjunct's points sorted and
  kept once in the column's order, as today, and then only the values all of them hold.
  Every one of those conjuncts is answered.
- **The points are cut by the column's bounds**: each bound on the column that leaves
  the filter when taken (`Gives::Lower`, `Upper` and `Both` of a conjunct whose `leaves`
  is set: not a `LIKE`'s, not a row bound's) drops the points outside it, and is
  answered. A point is never NULL but from `IS NULL`, and a bound keeps no NULL, so a
  NULL point is dropped by any bound.
- **No point left is a read of nothing**: the column's points are empty, `ranges` gives
  no range, and the access is `Access::Index` with no ranges, as `a IN ()` is today.
- **The 64 is counted after the points are met**, so a long `IN` cut to a few points
  can now be taken.

```text
WHERE id = 1 AND id > 5                    WHERE id IN (1, 2, 3) AND id IN (2, 3, 4)
search users                               search users
  index users_pkey: (no range)               index users_pkey: id = 2 OR id = 3
```

Row points (`Gives::RowPoints`) are taken as today, the first written, and a conjunct of
points on a column they hold stays in the filter. A `LIKE`'s bounds and a row bound cut
nothing and stay in the filter, as today. Where a column has no points the bounds are
taken as today, the tightest of each side, crossed or not.

A table with no index on the column is scanned as today: `WHERE note = 'a' AND note =
'b'` reads every row (section 17).

## 7. A BOOLEAN column

`index::usable_at` gains four forms, each over a bare BOOLEAN column of the table:

| Conjunct | Gives |
| --- | --- |
| `active` | the point TRUE |
| `NOT active` | the point FALSE |
| `active IS TRUE`, `active IS FALSE` | the point TRUE, the point FALSE |
| `active IS NOT TRUE`, `active IS NOT FALSE` | the points FALSE and NULL, TRUE and NULL |

Each leaves the filter when taken: a `WHERE` keeps a row where its conjunct is TRUE,
which is `active` for the rows whose value is TRUE and for no other, and likewise down
the table. `index::template` asks `usable_at` first, so a join's later table and a made
read take them too. Their share in the estimate stays what it is today, a half (section
17).

## 8. Inferred conditions

**What carries.** An **equality** is a conjunct `Bound::Compare` with `=`, a bare column
on each side, the two not the same column, compared by `By::Index`: two values of one
type, a TEXT pair in the collation it names. A **condition of constants** on a column
`p` is a conjunct of one of these forms, `p` a bare column:

- `p op k` or `k op p`, `op` one of `=`, `<`, `<=`, `>` and `>=`, `k` a constant or a
  captured value (`Bound::Outer`);
- `p BETWEEN k1 AND k2`, not negated, both constants;
- `p IN (k1, ...)`, not negated, every element a constant.

From an equality `p = q` and a condition of constants on `p`, the **copy** is that
condition with `q` in `p`'s place, and it is true of every row both are true of, where:

- the columns' type is not TEXT; or
- it is TEXT, and the equality's collation is the collation of every comparison in the
  condition.

Why: by `By::Index` two values are equal when the index's order holds them equal, which
for INTEGER, BOOLEAN and BLOB is the same value and for REAL the same bits
(`tables`' `total_cmp`). So anything true of `p` is true of `q`. For TEXT the two are
equal in one collation only, and a comparison in that collation cannot tell them apart;
one in another collation can. An INTEGER equal to a REAL (`By::Numbers`) is not an
equality here, and carries nothing (section 17).

**Classes.** In one scope, the equalities of one collation (for the other types, all of
them) join their columns into classes: `a = b` and `b = c` make `{a, b, c}`. Then:

- **each condition of constants on a member is copied to every other member**, by the
  rule above;
- **each pair of members with no equality written between them gets one**, `a = c`,
  compared as the class's equalities are;
- **a copy the scope already holds is not made**: one the same (section 4) as a
  conjunct of the scope, written or inferred.

An inferred condition takes the span of the condition it copies, an inferred equality
that of the first equality of its class. Neither is ever evaluated, so neither span is
ever shown.

**What a scope sees.** For one table there is one scope, the `WHERE`'s conjuncts. For a
join, by `Layout::inside`:

- **The block's scope** is the `WHERE`'s conjuncts and those of every `ON` that is
  inside no group. What it infers is a conjunct of the `WHERE` (`on: None`).
- **A group's scope**, one for each set of groups an `ON` is inside: the conjuncts of
  every `ON` inside exactly that set. A `LEFT` join's `ON` is alone in its; a `RIGHT`
  join's shares its with the `ON`s written before it that are inside nothing else. What
  it infers carries the `on` of the equality it came through, and `places` reads of
  that only what it is inside.

Inside a scope the inference is plain logic: the scope's conjuncts are true together,
or the row is not kept, or not matched. **No scope sees another's conjuncts.** A group's
`ON` does not see the `WHERE`: carrying `u.id = 2` into `ON o.user_id = u.id` is sound
only where the `WHERE`'s condition is evaluated before the group is entered, for every
order of the loops, and where it is not, a row the `WHERE` would later drop is filled
with NULLs where today it is matched, and a condition waiting for the group can then
fail where today it runs. That rule is left for the plan that makes an outer join an
inner one (section 17).

A condition the block's scope infers on a table an outer join fills waits for its
group, as a written one does, so no read takes it, and it is dropped.

**Kept only where a read takes it.** An inferred condition is never put in a filter:

- one table: `index::pick_at` and `made_pick` are given how many conjuncts were
  written; the walk takes an inferred one as it takes any, and the residual is made of
  the written conjuncts alone;
- a join: `join::steps` leaves an inferred conjunct out of a step's `filter` and
  `joining` and out of a fill's `before` and `after`. It is in the plan only as a range
  of a held read or a value of a lookup.

So an inferred condition changes which rows are read and never which are kept: every
written conjunct that is not answered is still evaluated. One consequence, in the
opening's second example: the best index may now be one an inferred condition answers,
and the written conditions it stood for stay in the filter.

A captured value copies as a constant does, into a made read's template: `o.user_id =
u.id AND u.id = outer(x)` gives `o.user_id = outer(x)`.

## 9. The estimate

`choose::Problem` multiplies, at each table, the shares of the conjuncts evaluated
there. Inferred conditions are more conjuncts over the same rows, so counted as
written they would be counted twice. Two rules, in `Problem::step` and `ranges_cost`:

1. **A condition and its copies count once, at the first of their tables the loops
   reach.** At a table, a condition of a family weighs its share if no other of its
   family is on a table read before, and 1 otherwise.
2. **Of the equalities of one class that join a table to those before it, one counts**,
   the one of least share; the others weigh 1. An inferred equality weighs what it
   would if written.

So the rows expected of an order that could be costed before are what they were, for a
statement with nothing inferred and no ring of equalities. Three things move:

- **an order that starts from a table an inferred condition narrows is costed with
  that range**, where before it was a whole table;
- **equalities written in a ring count as a tree**: `a.x = b.x AND b.x = c.x AND a.x =
  c.x`, written out, is three shares today and two with rule 2, with nothing inferred;
- **an `OR` of one column weighs as the `IN` it becomes**, its values over the column's,
  where an `OR` is a half.

Each can change the order of a join's loops or a read. Step 6 lists every expectation
of the tests that moved, and that is its gate.

No number is added and none is measured: `SEARCH`, `TRY`, `ROWS_A_VALUE` and the shares
of each form stay.

## 10. A `HAVING` on a key

In an aggregate query with a `GROUP BY`, a conjunct of the `HAVING` moves to the
`WHERE`, after its conjuncts, where:

- it reads one column `c` of the source's row, bare, and besides it constants and
  captured values: no aggregate, no subquery;
- it is a comparison, a `BETWEEN`, an `IN` of a list or an `IS NULL`, negated or not;
- `c` is a key: one of the `GROUP BY`'s keys is the bare column `c`;
- if `c` is TEXT, every comparison in the conjunct is in that key's collation.

Why: every row of a group is equal in `c` by the key's collation, so a condition that
looks at `c` only through that collation is the same for every row of the group, the
shown row among them. Taking the rows it refuses out before the grouping leaves the
groups it keeps whole and makes none of the others. In another collation it is not the
same for every row: a group of `'A'` and `'a'` under `nocase` shows the first met, and
`HAVING name = 'a'` in `binary` keeps the group or drops it by which that is.

A query with aggregates and no `GROUP BY` has one group, there even when no row is, and
nothing of its `HAVING` moves. The moved conjunct is then a condition of the `WHERE`
like any other: an index can answer it, and the other rules see it.

## 11. Writes

An `UPDATE`'s and a `DELETE`'s `WHERE` is picked over as a query's is, and takes every
rule but section 10's. A write gathers its rows before it writes any, so a read through
an index the statement changes is as safe as it is today (`halloween`).

## 12. What a statement gives

- **Its rows are the reference's**, wherever the reference runs without an error. Each
  rule changes which rows are read or how a condition is written, not which rows a
  condition keeps.
- **A statement that runs today runs.** Sections 5 to 10 each evaluate, for any row, no
  operand that is not evaluated today, unless it cannot fail: an `IN` evaluates as its
  `OR` did; a factor that can fail is taken only where it stood first already, on one
  table; an inferred condition is never evaluated; met points and a moved `HAVING` read
  fewer rows.
- **A statement that fails today may run**, where the row that raised the error is no
  longer read: `WHERE id = 1 AND id = 2 AND 1 / x = 1` reads nothing. The guide's
  section 5.6 already says which operands are evaluated is not promised.
- **With no `ORDER BY`, the order of the rows can change**, where a read changes, as it
  follows the plan today (`docs/remaining_work.md`, section 8's opening). A `LIMIT`
  alone still takes the rows of lowest id.
- **The text of an `EXPLAIN` changes** for every statement a rule fires on. It is not
  promised (`docs/sql-explain-plan.md`, assumption 13).

## 13. The stack

`Bound::same`, `Bound::fails` and every rule of `conditions.rs` are loops over lists of
their own and call nothing that recurses over an expression. No rule copies a tall
expression into several places: a factor is moved, not copied; a copy of section 8 is a
column and constants.

`depth` gains: an `OR` of 200 arms on one column; an `OR` of two arms, each the tallest
chain of `+` compared with a constant, the same in both, so that a factor is the
tallest expression and `same` walks it; a chain of 127 equalities over two columns; and
the `HAVING` of the tallest shapes there are, on a key. Measured on 448 and 416 KiB at
step 8. Steps 1 to 7 each run `depth` as it is on both sizes, and stop and report if a
shape that passes today fails.

## 14. Tests

**The switch.** `plan::Choices` gains `rewrites`, on by default; `Choices::scanned`,
the reference, has them off, and `for_subqueries` passes them on. A test may also turn
them off alone, with the reads chosen, to see a plan as it was.

What each oracle holds a rewritten plan against, as their headers say: `oracle`,
`order_oracle` and `group_oracle` run a statement on a twin with no index and hold its
rows to `model`'s reference evaluator, which is written apart from the layer and knows
no rewrite, and then hold the indexed twin's plans to that scan; `join_oracle` and
`sub_oracle` hold each plan to the statement scanned and held (`Reads::Held`), which
with this plan is not rewritten. `union_oracle`'s and `write_oracle`'s references were
not read (section 18).

**Rust** (`src/sql/tests/`):

- **`conditions`**, new, by hand: `same` over each form, spans apart, operands the other
  way round, a subquery; each form of section 5 and what it becomes, and each shape that
  is not taken; the factor rule's 27 and 9 rows, each row evaluated both ways from three
  BOOLEAN columns; a factor that can fail standing first, and standing second; each row
  of section 7's table by the rows read; section 6 by the plan and by `exec::note`'s
  counts (nothing read for no point); a copy for each form of section 8, and none across
  two collations, from an INTEGER to a REAL, or for a subquery; an inferred condition
  no index answers, absent from the plan; each scope of section 8 over `LEFT`, `RIGHT`
  and a `RIGHT` after an inner join, and nothing carried between them; section 10's four
  conditions, the `nocase` group of `'A'` and `'a'` among them, which must not move.
- **`picking`, `ranges`, `join_picking`, `join_order`, `sub_picking`**: the expectations
  the rules change, each listed in its step's report.
- **The oracles**: `oracle`, `order_oracle`, `group_oracle`, `join_oracle`, `sub_oracle`,
  `union_oracle` and `write_oracle` each run rewritten and hold the rows to their
  reference, as above. Their generators gain what makes a rule
  fire: `model`'s, an `OR` of points on one column, two conditions on one column, a
  column equal to a column, a bare BOOLEAN column and its `IS` forms; `join_oracle`'s,
  an equality of two sources with a condition of constants on one, in the `WHERE` and in
  an `ON` of each kind of join, and three sources joined in a chain; `group_oracle`'s, a
  `HAVING` on a key, in the key's collation and in another. Each oracle counts the
  statements each rule fired on and fails if a rule fired on none.
- **`halloween`, `atomic`, `write_oracle`**: an `UPDATE` and a `DELETE` whose `WHERE` a
  rule rewrites.
- **`depth`**: section 13.

**Script files**, in the folders there are: `select/where.sqltest` and
`joins/` for the rows of each rule's shapes; `select/aggregates.sqltest` for the
`HAVING`; `explain/single.sqltest`, `explain/joins.sqltest` and `explain/groups.sqltest`
for a plan of each rule, pinned with `@rows ordered`. The files of `explain/` whose
plans a rule changes are blessed again, each blessed line read before it is kept.

**Deliberate breaks**, each made, seen to fail a named test, and put back (step 8):

| Break | Fails |
| --- | --- |
| `same` compares nothing of a constant | `conditions`; `oracle` |
| A factor that can fail taken from the second place | `conditions`: a statement fails where the reference runs |
| A factor that can fail taken in a join, from the first place | `conditions`: the same, for an outer row the `OR` never reached |
| A factor put after its `OR` | `conditions`: a row the factor refuses fails in the `OR` |
| An emptied arm keeps its `OR` | `conditions`: the 9 rows |
| An `OR` over two columns made an `IN` of the first | `conditions`; `oracle` |
| The points of two conjuncts joined, not met | `picking`; `oracle` |
| A bound that stays in the filter cuts the points (a `LIKE`'s) | `conditions`; `oracle` |
| `active IS NOT TRUE` without its NULL point | `conditions`; `oracle` |
| A copy made across two collations | `conditions`; `oracle` |
| An inferred condition left in a filter | `conditions`: the plan |
| A group's scope sees the `WHERE` | `conditions`; `join_oracle` |
| A copy counted again in the estimate | `join_order` |
| A `HAVING` moved in another collation | `conditions`; `group_oracle` |
| A `HAVING` moved with no `GROUP BY` | `conditions`: the one group of no rows |
| The reference run with the rewrites on | a test of `support` that reads the reference's plan |

## 15. Documentation

- **`docs/client/sql.md`**: section 4, "Reading through an index": the table of forms
  an index answers (an `OR` of one column, a BOOLEAN column's forms), the rule of a
  column's points (met, not the first), a condition inferred through an equality and
  what it is not made across; the part on joins: the estimate's two rules; the part on
  aggregate queries: a `HAVING` on a key; the part on `EXPLAIN`: that a condition is
  shown as rewritten. Section 5.6 keeps its text, with `OR`'s factor beside it. Each
  claim run, or said not to be.
- **`.claude/rules/sql.md`**: this plan among its plans and its paths; a line for
  `plan/conditions.rs`; the lines of `plan/index.rs` (`usable`, `walk`), `plan/join.rs`
  and `plan/choose.rs`; the new tests; "Adding a form of expression" (its arms in
  `same` and `fails`, and whether it is a condition of constants).
- **`.claude/rules/client-guide.md`**: nothing new; its row for `sql` covers the forms
  an index answers and the estimate.
- **`CLAUDE.md`**: the plan in the line for `.claude/rules/sql.md`, and out of "Plans
  not built yet".
- **`docs/remaining_work.md`**: its opening and section 1; section 8's stage 1 and the
  points it names, each built or left; what section 17 leaves.

## 16. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo fmt`.
No step makes a commit.

1. **The switch and the test of sameness.** Section 14's `Choices`; `Bound::same`; an
   empty `conditions.rs` called from the four places of section 3. A change of no
   behaviour.
   - Tests: `conditions`, `same` alone.
   - Done when: the checks pass; no other test was edited; and `depth`, as it is, passes
     on 448 and 416 KiB as it does today, 10 runs of 10. If a shape that passes today
     fails, the step stops and reports.
2. **A BOOLEAN column.** Section 7.
   - Tests: `conditions`; `picking`; `oracle`'s generator.
   - Done when: the checks pass, and every expectation edited is listed in the report.
3. **Conditions met.** Section 6.
   - Tests: `conditions`; `picking`, `ranges`; `oracle`.
   - Done when: the checks pass; `WHERE id = 1 AND id = 2` reads no row, by
     `exec::note`'s counts; and every expectation edited is listed.
4. **The `OR`.** Section 5, with `Bound::fails`.
   - Tests: `conditions`; `oracle`, `write_oracle`.
   - Done when: the checks pass; the 27 and the 9 rows hold; and the report lists the
     forms `fails` takes as never failing, each with the function of `eval.rs` it was
     read from.
5. **Inferred conditions, on one table and in writes.** Section 8, one scope; section
   11.
   - Tests: `conditions`; `oracle`, `sub_oracle`, `write_oracle`, `halloween`, `atomic`.
   - Done when: the checks pass, and no plan of any test holds an inferred condition in
     a filter.
6. **Inferred conditions in joins, and the estimate.** Section 8's scopes; section 9.
   - Tests: `conditions`; `join_oracle`, `join_order`, `join_picking`, `outer`,
     `sub_sqlite`.
   - **A gate for you**: the report lists every test whose loops' order or read changed,
     with the two costs, and says for each which of section 9's three it came from. You
     decide whether the two rules stand as written.
7. **A `HAVING` on a key.** Section 10.
   - Tests: `conditions`; `group_oracle`; `aggregates`.
8. **The stack and the deliberate breaks.** Section 13's shapes; every break of section
   14.
   - Done when: the checks pass; `depth` passes on the 1 MiB it runs on; measured on 448
     and 416 KiB, 10 runs of 10, every shape that passes there today passes; and every
     break has been made and put back.
9. **The guide and the tidy-up.** Section 15, the guide's claims run,
   `docs/remaining_work.md`.

Built before `docs/sql-planner-form-plan.md` (stage 2), which cuts the functions this
plan adds its calls to: the calls then go with the half that chooses the reads, and the
classes of section 8 are that plan's "columns equal, or held to one value".

## 17. Later, and not part of this plan

Of the points `docs/remaining_work.md`, section 8, gives stage 1:

- **A `LIKE` that leaves the filter** where its stem's range is exact, and **one with no
  wildcard read as a point**: a `LIKE` compares character by character and an index
  whole strings, so both need a collation to say the two agree. Entered, at your word,
  in `docs/remaining_work.md`, section 5, "`LIKE` exploits indexes when able".
- **A call simplified** when only some of its arguments are constants.
- **`c = ALL (...)` read as a point**: a made read's form.

And what this plan's own rules stop short of:

- **The `WHERE` carried into an outer join's `ON`**, and an `ON` into the `WHERE` where
  the `WHERE` refuses the group's NULLs: with the outer join made an inner one, stage 3.
- **An equality of an INTEGER and a REAL** as a class, and one in `binary` carrying a
  condition in another collation.
- **`a = b` the same as `b = a`**, and two subqueries the same: stage 3's widening of
  `same`.
- **An `OR` of bounds as several ranges** (`c < 5 OR c > 10`), an `OR` of two columns
  (`docs/remaining_work.md`, "One index a query"), an `OR` nested in an arm.
- **A condition that is never true, with no index to say so**: `WHERE FALSE` scans
  every row today, and so does `note = 'a' AND note = 'b'` on a column with no index.
  It needs a read of nothing that is not an index's.
- **Crossed bounds** made a read of nothing when the plan is made.
- **Conditions met in a lookup's and a made read's templates**, whose values come
  later.
- **`a = b AND a IS NULL`**, which keeps no row, and the like: conditions weighed
  against each other.
- **A BOOLEAN column's share** in the estimate, a half as a bare column and ten rows to
  a value as `active = TRUE`: with the statistics of stage 5.
- **The classes kept for later stages**: which columns are equal or held to one value
  is what stage 3's proofs and stage 7's sort keys read.

## 18. What I checked

**Read:** `CLAUDE.md`; `docs/remaining_work.md`, its opening, sections 1, 3 in part, 5's
entries on SQL, 7's headings and 8 whole; `.claude/rules/sql.md` and `client-guide.md`;
`docs/sql-explain-plan.md` to its section 2 and from its section 11 to its assumptions,
for the form of a plan; `docs/client/sql.md`, section 5.6's first paragraph; in
`src/sql/`, whole: `expr.rs`, `plan/group.rs`, `plan/query.rs`; in part: `plan.rs` (its
types, not its dispatch or `Display`), `plan/join.rs` (`Layout`, `Conjunct`, `Place`,
`places`, `planned`, `steps`), `plan/index.rs` (`pick_at`, `made_pick`, `conjuncts`,
`Rank`, `Gives`,
`usable_at` to the row forms, `in_order`, `cut`, `Walk`, `walk`, `ranges`, `Operand`,
`Form`, `Template`), `plan/choose.rs` (`Problem`, `values`, `share`, `looked`,
`ranges_cost`, `step`, `costed`), `plan/order.rs` (`held`, `access`), `exec/order.rs`
to `in_order`, `exec/group.rs` to `Tail`, `expr/aggregate.rs`'s `Ordered`.

**Run:** `EXPLAIN` through the `sql` binary (`cargo build --release --bin sql`), on a
scratch database, 27 November 2026: `users (id INTEGER PRIMARY KEY, name TEXT, age
INTEGER, active BOOLEAN, boss INTEGER)` with indexes on `age`, `active` and `boss`,
`orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, total INTEGER, at INTEGER)`
with one on `(user_id, at)`, three rows each. Today's lines, as run:

- `WHERE FALSE`: `scan users`, `filter: FALSE`.
- `WHERE age > 50 AND age < 20`: `index users_age: age > 50 AND age < 20`, and the
  statement gave no rows.
- `WHERE id = 1 AND id > 5` and `WHERE id IN (1, 2, 3) AND id IN (2, 3, 4)`: as section
  6 shows them.
- `WHERE active`, `WHERE NOT active`, `WHERE active IS TRUE`: each a scan with the
  condition its filter; `WHERE active = TRUE`: `index users_active: active = TRUE`.
- `WHERE (age = 30 AND name = 'a') OR (age = 30 AND name = 'c')`: a scan, the whole
  `OR` its filter.
- `GROUP BY age HAVING age = 30`: `having age = 30` over `group by age` over `scan
  users`.
- `WHERE id = boss AND boss = 2`, `WHERE id = 1 OR id IN (2, 3)`, and `DELETE FROM
  users WHERE id = 1 OR id = 2` (`scan users` under `delete from users`): as the opening
  shows the first two.
- `users u LEFT JOIN orders o ON o.user_id = u.id WHERE u.id = 2`: `users` searched at
  the point, `orders` held with no condition of its own.
- `WHERE age < 20 OR age > 35`: a scan.

Searches: for `total_cmp` under `src/model/tables/` (a REAL's order, and so its
equality, is `total_cmp`'s: `index.rs`, `schema.rs`); `docs/client/tables.md` line 188
(two REALs are equal if their bits are). `git log -1 --format=%h` gave `e4579f5`.
Nothing was compiled for this plan but the `sql` binary as it is.

**Not checked:**

- **Which forms can fail when evaluated.** `expr/eval.rs` was not read. Section 5's
  list is an expectation; step 4 reads the evaluator and reports the list. A comparison
  holds a span, which the rules file says a form that can fail carries: if a comparison
  can fail, a factor is taken only from the first place, and the opening's kind of
  example still holds, since its factor stands first.
- **That every TEXT collation orders its values as one line**, so that two values equal
  in it compare alike with any third. An index is ordered by it, which is why I take it
  so; `tables::Collations` was not read.
- **That no conjunct is an `AND`** for every way a conjunct is made: `index::conjuncts`'s
  comment says the parser merges them, and the rules file that a row `=` is taken into
  the `AND` around it. An alias of an `AND` named as a conjunct was not tried.
- **`index::template`, `shape`, `look_up` and `best`** past their signatures: that a
  lookup takes an inferred equality as it takes a written one is from `steps`' call of
  `look_up` over the conjuncts at a table. Step 6 shows it.
- **`write.rs`** past the lines that call `selection_of` and `index::pick`.
- **How each oracle's generator is built**, and how `oracle` holds a plan to the scan
  beyond its three rules of errors (a plan never fails where the scan runs; where the
  scan fails, the plan fails with an error the reference gives, or gives the rows the
  reference keeps). That `join_oracle` and the others have the same rules was not read,
  nor what `union_oracle` and `write_oracle` hold a plan against: the headers of
  `oracle`, `order_oracle`, `group_oracle` and `sub_oracle` were read, and `join_oracle`'s
  `Choices`.
- **What `tables` reads for a range whose ends have crossed**: the statement gave no
  rows; whether an entry is read was not looked at.
- **The texts of the lines "with this plan"** in the opening and section 6: written by
  hand from `explain.rs`'s account in the rules file. How the writer shows an index read
  of no ranges was not looked up.
- **The stack.** Nothing was built. Each step measures.
- **SQLite**, which was not run: no rule here changes a statement's rows, so none is a
  choice of the dialect's meaning.

## Assumptions

**Mine.** Each was put to you on 27 November 2026, after the plan was written, question
by question, with its other choice beside it and an example of both, and you confirmed
every one as written. With assumption 2 you asked that what a `LIKE` could do with an
index be entered in `docs/remaining_work.md` ("`LIKE` exploits indexes when able", its
section 5). SQLite was not run for any: none changes a statement's rows.

1. **One plan for the five rules.** *Other choice:* the rules that touch one table first
   (sections 5 to 7), and inferred conditions with the estimate as a plan of their own.
2. **The `LIKE` points, a call simplified and `c = ALL` are left out** (section 17),
   though `docs/remaining_work.md` lists them in stage 1. *Other choice:* a `LIKE` with
   no wildcard as a point in `binary` alone, where a character and a string compare
   alike.
3. **The rewrite is a module of its own, called from four places.** *Other choice:*
   inside `index::pick_at` and `join::planned`, with no new module; the `HAVING` and the
   classes would then have no home.
4. **`same` compares operands in the order written**, and anything with a subquery is
   different. *Other choice:* `a = b` the same as `b = a` now.
5. **A common factor is taken where it cannot fail, or on one table stands first in
   every arm**, so that no statement fails where it runs today. *Other choice:* any
   common factor, as
   `docs/client/sql.md`, section 5.6, does not promise which operands are evaluated.
6. **An `OR` becomes an `IN` only where every arm is a point of one column.** *Other
   choice:* the arms on one column gathered and the rest left, `c = 1 OR c = 2 OR d =
   3` as `c IN (1, 2) OR d = 3`, which no index reads either way.
7. **A column's points are met inside the walk**, for a table read through an index.
   *Other choice:* a rule of the list that writes `id = 1 AND id = 2` as FALSE, with a
   read of nothing that needs no index (section 17).
8. **Crossed bounds stay one range.** *Other choice:* a read of nothing when the plan is
   made.
9. **An inferred condition is kept only where a read takes it.** *Other choice:* kept in
   the filter too, where it would refuse a row before a dearer condition is evaluated;
   it could then cost a comparison for each row and gain nothing.
10. **An equality carries a condition in its own collation only**, and an INTEGER equal
    to a REAL carries nothing. *Other choice:* `binary` carrying into every collation.
11. **A captured value copies as a constant does**, and a subquery's value does not.
    *Other choice:* constants alone.
12. **Equalities between the members of a class are inferred too** (`a = c`). *Other
    choice:* conditions of constants alone; the loops could then not go from `a`
    straight to `c` by a lookup.
13. **No scope sees another's conjuncts**: nothing goes from the `WHERE` into an outer
    join's `ON`. *Other choice:* the `WHERE`'s written conditions on tables read before
    the group, in every order the layout allows, carried in.
14. **The estimate's two rules** (section 9), decided at step 6's gate. *Other choice:*
    an inferred condition weighs 1 always, which never moves an estimate and never
    prices the read it opens.
15. **A `HAVING` moves only as section 10 has it.** *Other choice:* any conjunct that
    reads keys alone, with a rule for each form of expression over them.
16. **The script tests go in the folders there are.** *Other choice:* a folder of their
    own, `sqltests/conditions/`.
17. **The reference has the rewrites off.** *Other choice:* a second reference, scanned
    and rewritten, beside it.

## Implementation notes

### Before the build (27 November 2026)

Measured on the tree as `e4579f5` and the working tree's uncommitted documents had it,
before any edit: `cargo test` passes; `depth`, every shape but the known one (an alias of
a chain of `+` in an `ON`'s chain, `SQL_DEPTH_SKIP`), passes 10 runs of 10 on 448 and on
416 KiB.

### Step 1: the switch and the test of sameness (27 November 2026)

Built as sections 3, 4 and 14 have it, a change of no behaviour.

- **The switch**: `plan::Choices` gains `rewrites: Rewrites` (`On`, the default, and
  `Off`, a plan as it was before the rewrites), and `Choices::rewrites()`, on where the
  field is and the statement is not the reference (`Reads::Held`): every call site asks
  that one method, so that a plan of the reference is never rewritten whatever the field.
  `for_subqueries` passes the field on.
- **`Bound::same`** (`expr.rs`) and `same_row` for the row forms: a loop over a list of
  pairs of its own. Each node compares its own fields (the operator, each `By`, an
  `IN`'s per element, `negated`, the function, the type, a `LIKE`'s collation and its
  read pattern's parts, a constant by `Value`'s `==`) and its operands' counts before it
  pushes their pairs, so that lists of different lengths are never the same. Anything
  that holds a subquery (`Scalar`, `Exists`, `InSubquery`, `Quantified`, a row form's
  `InSubquery`, `Quantified` and `Element`) and a `LIKE` whose pattern is read for each
  row are never the same as anything, themselves included.
- **`plan/conditions.rs`**, empty of rules: `picked` (one source's `WHERE`: split into its
  conjuncts, `rewritten` over them, which gives how many were written, then
  `index::pick_at` for a table of the partition, else a scan of the written ones) and
  `joined` (a join's list of `Conjunct`s, through `&mut`), both `#[inline(never)]`, so
  that the planners whose frames sit under every level of subqueries hold no new local.
  Called from the four places of section 3: `query::planned` and `group::planned` (whose
  `scanned` became the `Choices`), `write.rs`'s `selection` (likewise), and
  `join::planned` before `Problem::new`.
- **`index::pick` is gone**: `pick_at(table, start, collations, conjuncts, written)`
  takes the list and how many of it were written, and `made_pick` the same; the residual,
  and the filter of a scan, are made of the first `written` alone. `join::steps` gives
  `pick_at` its list (every conjunct written, for now). The doc links that named `pick`
  name `pick_at`.
- **Tests**: `tests/conditions.rs`: `the_rewrites_are_on_but_in_the_reference`;
  `each_form_is_the_same_as_itself_written_again` (33 forms, each written twice as a
  select item, and against its clone); `forms_that_differ_are_not_the_same` (34 pairs:
  operands the other way round, a constant, an operator, a column, a REAL's zero's sign,
  a collation, `negated`, a type, a function, lists of other lengths both ways round,
  two forms; and 11 forms never the same, each subquery of each kind and a pattern of a
  column); `random_expressions_are_the_same_as_themselves` (`model`'s generator, seed
  401, 600 expressions of every type, each written twice: the same unless it holds a
  pattern read for each row; and wherever `same` says two expressions written apart are
  the same, their `Debug` forms but for spans are equal). Each assertion is made both
  ways round, and where `same` says yes, the `Debug` forms with spans cut out are
  compared.
- **No test's expectation was edited.** The ten literals of `Choices` in the tests gained
  `..Default::default()`, since the struct has a field more: `joins` (`given`),
  `join_oracle` (four), `join_order` (`chosen` and one in a test), `join_picking`,
  `sub_oracle` and `union_oracle`.
- **Checks**: `cargo test`, `cargo clippy --all-targets -- -D warnings` and `cargo fmt
  --check` pass. `depth`, as it is, every shape but the known one, passes 10 runs of 10
  on 448 and on 416 KiB, measured right after the calls were wired and again on the
  step's last tree.

### Step 2: a BOOLEAN column (27 November 2026)

Built as section 7 has it.

- **`index::usable_at`** takes a bare `Bound::Column`, a `Bound::Not` of one and a
  `Bound::IsBoolean` of one, each through `boolean_points`: the column the table's and of
  type BOOLEAN, the points of section 7's table, `leaves: true`. `template`, `shape` and a
  made read take them as they take any points; `choose::share` is untouched (a half).
  The module's documentation names the forms.
- **A choice the plan left open: the switch does not gate sections 6 and 7.** Section 3
  puts them in `usable_at` and `walk`, "not a rule of the list", and they change only
  which rows are read; `Rewrites::Off` turns off the rules of the list (sections 5, 8 and
  10), and the reference, which scans every table, reads through no index at all. A flag
  through `usable_at` and `walk` would have reached the walk a made read makes when it
  opens.
- **Tests**: `conditions`: `a_boolean_column_is_a_point` (each row of section 7's table
  on a table of three TRUE, two FALSE and four NULL: the index, the ranges, no filter,
  the rows by id exactly those kept, the reference's rows; and four forms not over the
  bare column, scanned). `oracle`: `with_a_boolean`, the oracle's own, adds one time in
  four a conjunct of `o` bare, under `NOT` or under `IS [NOT] TRUE` or `FALSE`, first or
  last; `Seen` counts the plans through an index whose first range starts at a BOOLEAN
  value with such a form in the `WHERE` (184 of 1,000) and those whose filter keeps none
  (172), each asserted above 100. It is not in the shared `conjunct`: drawn there, it
  shifted the random statements of the oracles that share it, and `write_oracle`'s count
  of writes read in an index's order fell to 7 of its 8, a coverage threshold, not a
  wrong row. `model`'s `E` gained `kind()`, for the test to read a conjunct's form.
  Scripts: `select/where.sqltest`, new, a file of the rules' shapes by their rows on a
  table with indexes and its twin with none (`a-boolean-column`); `explain/single`, a
  test of its own (`a-boolean-column`, three plans: a point, a point and a filter, two
  points). Blessed, and read line by line.
- **Expectations edited**: `picking`'s `the_forms_that_are_not_usable` lost `o`, `NOT o`,
  `o IS TRUE`, `o IS FALSE` and `o IS NOT TRUE` and gained `NOT (o IS TRUE)`; its
  `each_usable_form_and_its_ranges` gained those five and `o IS NOT FALSE`, each with its
  ranges on `t_o` and no filter.
- **Checks**: the three pass. `depth`, as it is, passes 10 runs of 10 on 448 and on 416
  KiB.

### Step 3: conditions met (27 November 2026)

Built as section 6 has it.

- **`index::walk`**: where the first conjunct written that gives points on a column gives
  its own, `met_points` takes every usable conjunct on the column: the points of each
  `Gives::Points`, sorted and kept once in the column's order, then only the values all
  of them hold (each list searched by the column's order); then each `Lower`, `Upper` and
  `Both` whose `leaves` is set drops the points outside it, a NULL point outside every
  bound and "after NULL" (`IS NOT NULL`'s) keeping every value that is not NULL. Every
  conjunct of points and every bound that cut is answered. The 64 is counted after. Row
  points first written are taken as before, and a `LIKE`'s bound and a row bound cut
  nothing. No point left gives a walk of one column of no points, so `ranges` gives no
  range, `Access::Index` with none, written `index <name>: nothing`.
- **`ranges_for` and `shape` are untouched, as section 2 has it**: `shape` takes one
  template of points a column and no bound beside it, so a made read's walk at run time
  meets nothing.
- **Tests**: `conditions`: `conditions_on_one_column_are_met` (eleven `WHERE`s on a
  table of six rows, each by the index read, its points, whether a filter is left, the
  rows read by id, which are exactly the ranges' rows, the rows kept and the reference's:
  two points that meet in none and a point outside a bound, which read nothing; two
  `IN`s; an `IN` cut by two bounds; a point and a `BETWEEN`; `IS NULL` against a bound and
  against `IS NOT NULL`; an `IN` with a NULL and `IS NOT NULL`; the point NULL with a
  filter; a `LIKE`'s bound cutting nothing; an `IN` of 65 cut by another to two; and a
  statement whose reference fails at a row that the met points do not read, which gives
  no row and reads none). `exec::note` gained, under `cfg(test)`, a count of each rule of
  this plan as it fires (`Rule`, `fired`, `rules`; `Rule::Met` for now, noted where a
  column's points met more than one conjunct), for the oracles. `oracle` counts the index
  plans `Met` fired on (173 of 1,000, asserted above 100); `ranges` the walks (56, above
  30), each held by its checks of the walk against the evaluator: the ranges hold the
  rows the walk describes, no row whose conjuncts are all TRUE is lost, every answered
  conjunct is TRUE for every row of the ranges. Scripts: `select/where`'s
  `conditions-on-one-column` (ten queries, on the indexed table and its twin);
  `explain/single`'s `conditions-on-one-column` (a read of nothing, two `IN`s met, points
  cut by a bound). Blessed, and read line by line.
- **Expectations edited**: `picking`'s `the_filter_left`: `c = 5 AND c > 1` and `c > 1
  AND c = 5` leave no filter, and `c = 5 AND c = 6` reads no range and leaves no filter
  (both were `c > 1` and `c = 6` kept); its comment says why.
  `between_in_and_several_ranges`: `a = 1 AND a > 0 AND b > ...` leaves no filter (it
  kept `a > 0`), and `c IN (1, 2) AND c = 2` reads the point 2 alone and leaves no filter
  (it read 1 and 2).
- **Checks**: the three pass; `WHERE id = 1 AND id = 2` reads no row, by `exec::note`'s
  counts. `depth`, as it is, passes 10 runs of 10 on 448 and on 416 KiB.

### Step 4: the `OR` (27 November 2026)

Built as section 5 has it.

- **`Bound::fails`** (`expr.rs`), a loop over a list of its own. The forms it takes as
  never failing, each over operands that cannot fail, and the function of
  `expr/eval.rs` each was read from:
  - a constant, a column and a captured value: `eval` returns each borrowed, before any
    function is called;
  - `NOT`: `not`, which gives the operand's truth reversed (`truth` only asserts, in a
    debug build, that the binder gave it a BOOLEAN or a NULL);
  - `AND` and `OR`: `logical`, whose only errors are its operands';
  - a comparison: `compare`, which raises only what `order` raises;
  - `BETWEEN`: `between`, the same, through `order` twice;
  - `IN` of a list: `in_list`, the same, through `order` for each element;
  - `IS [NOT] NULL`: `is_null`; `IS [NOT] TRUE` and `FALSE`: `is_boolean`; neither raises
    anything.

  **A comparison does not fail.** `order`'s one error, "values that do not compare", is
  raised where `Collations::compare` gives `None`: a TEXT pair by a collation the handle
  lacks, or two values of two types. The binder's `by` makes a `By::Index` only for two
  values of one type, TEXT always with a collation `collation` has checked the handle
  has, and `By::Numbers` only for an INTEGER and a REAL, which `order` compares itself;
  an untyped NULL meets `order`'s test for a NULL first. No test, script or reference
  evaluator produces the error (searched for its text). So the factor rule takes a
  comparison anywhere in the first arm, as the plan expected, and in a join.
- **`plan/conditions.rs`**: `rewritten` (one source) and `joined` (a join, each conjunct
  keeping its `on`, its reads found again by `reads_of`, which `joined` now takes the
  sources' starts for) run rule 2 and then rule 3 over each conjunct: `factored` (the
  arms' operands; each operand of the first arm in turn, taken where it cannot fail and
  every other arm has one the same, or on one source where it and the first of every
  other arm are the same and it is the first arm's first, among the operands not yet
  taken; one the same removed from each arm; the factors in the first arm's order, then
  the `OR` of what is left, dropped where an arm is left with nothing) and `one_column`
  (an `OR` whose every arm is `c = k`, `k = c` or `c IN (...)` of constants, one `c`:
  an `IN` of the arms' constants, each with its arm's `By`, at the first arm's span).
  `Rule::Factor` and `Rule::In` are noted as they fire.
- **A choice the plan left open: the factors are looked for in one pass over the first
  arm.** An operand the pass has gone by is not looked at again, even where a later
  factor taken from before it in another arm has made it first there: `(f AND g) OR (g AND
  f)`, `f` able to fail and `g` not, takes `g` and leaves `f` in both arms.
- **Tests**: `conditions`: `each_form_of_an_or` (28 shapes, each against the shape it
  becomes, conjunct by conjunct by `same`: sixteen rewritten, factors from each place,
  three arms, an arm left with nothing, factors that can fail first in every arm, an
  `OR` of one column of `=`, `IN`, a constant on the left, NULL, a REAL against an
  INTEGER column, an empty `IN`, a written collation, REAL and BOOLEAN; twelve left as
  written; a factor holding a subquery, never taken; and the reference and
  `Rewrites::Off`, which leave it as written);
  `the_factor_rule_holds_its_rows` (the 27 rows of `(o AND p) OR (o AND q)` against `o
  AND (p OR q)` and the 9 of `o OR (o AND p)` against `o`, each row evaluated by `eval`
  both ways, the plan's conjuncts against the reference's); `a_factor_that_can_fail`
  (first in every arm: taken, the reference's rows; second: not taken, and the row that
  never reached it runs; a factor before its `OR`, whose arms would fail at the row it
  refuses; in a join with an empty table, first in every arm and not taken, and one that
  cannot fail taken and placed at its table); `which_forms_can_fail` (16 forms never, 18
  that can). `oracle`: `or_conjunct` (two to four points of a column, an arm on another
  now and then; two arms with a common factor, a conjunct of the column or a random
  BOOLEAN that may fail, first or second; and `f OR (f AND x)`) and `with_an_or`, one
  time in four, the oracle's own; factors fired on 127 of 1,000 statements and `IN`s on
  88 (asserted above 50). `write_oracle` takes `with_an_or` after its `SET` is drawn:
  48 and 48 of 500 (above 20). Scripts: `select/where`'s `an-or` (nine queries);
  `explain/single`'s `an-or` (an `OR` of one column, a factor and the `IN` after it, a
  factor from the second place); `explain/writes`'s `a-write-rewritten` (a `DELETE` of an
  `OR` of points, an `UPDATE` with a factor). Blessed, and read line by line.
- **Expectations edited**: `picking`'s `the_forms_that_are_not_usable` lost `c = 1 OR c =
  2`, which `each_usable_form_and_its_ranges` gained, with its two ranges and no filter.
  No join test's order or read changed.
- **Checks**: the three pass; the 27 and the 9 rows hold. `depth`, as it is, passes 10
  runs of 10 on 448 and on 416 KiB.

### Step 5: inferred conditions, on one table and in writes (27 November 2026)

Built as section 8 has it for one scope, and section 11.

- **`plan/conditions.rs`**: `inferred(scope)`, over the conjuncts of one scope, gives
  `Inferences`: each condition inferred (`Inferred`, its bound and its `Kind`, `Copy {
  of, class }` or `Equality { class }`) and the class of each conjunct that is an
  equality, for step 6. An equality (`equality`) is `p = q` of two bare columns, not one,
  by `By::Index`; classes are joined per `By` in the order the equalities are written,
  members in the order first met. A condition of constants (`condition`) is section 8's
  three forms, a captured value as a constant in a comparison; it is copied (`moved`, the
  bare column put in its place) to every other member where the class is not TEXT
  (`By::Index(None)`) or every `By` of the condition is the class's; then an equality between
  each two members no written equality joins, either way round, at the span of the
  class's first; none the same (`same`) as a conjunct of the scope or one inferred before
  it. `rewritten` appends them after the written conjuncts, and gives the count written,
  so that `pick_at` and `made_pick` take them and the filter never holds one.
  `Rule::Inferred` is noted where any is made.
- **No plan of any test holds an inferred condition in a filter**: `picked` checks it,
  under `cfg(test)`, for every plan of one source every test makes (`kept_out`: no
  conjunct of the filter left is the same as an inferred one). Written first with a clone
  of the filter, that check overflowed `depth` on 448 and 416 KiB on "an alias of a chain
  of `+` in a WHERE's chain" (the derived `Clone` of a bound tree of some 250 levels,
  under the planner): it reads the filter by reference now, and `depth` passes as it did.
- **Writes** (section 11) take the rules through `write.rs`'s `selection`, which calls
  `picked` as a query does.
- **Tests**: `conditions`: `what_an_equality_carries` (`inferred` over 27 `WHERE`s as
  bound: a copy of each form, a REAL constant on an INTEGER class, a class of three
  with its unwritten equality, two classes; none for a NOT, a `<>`, an expression, `IS
  NULL`, a subquery, a non-constant bound, an `OR`, an INTEGER against a REAL, one the
  scope holds, a column against itself; two collations each way; the classes of the
  conjuncts and the kind of each inferred condition); `inferred_conditions_on_one_table`
  (the opening's `id = boss AND boss = 2`, read at `users_pkey`'s point with both written
  conditions kept, one row read by id; a copy no index answers, not in the plan; a copy
  `f_a` answers, its rows by id and the reference's; a captured value copied into a made
  read of `f_a`, the reference's rows; `Rewrites::Off` scanning);
  `no_copy_across_two_collations` (two binary columns equal in `nocase`: `s = 'x'` not carried, so the row of
  `'X'` is kept; equal in binary, carried, read through the other's index). `halloween`:
  `a_write_rewritten_through_the_index_it_changes` (an `UPDATE` read through `t_a` by a
  condition inferred, by an `OR` of points and by two `IN`s met, and a `DELETE` by a
  factor, by id and by a walk, each row moved once). `atomic`: three refusals whose
  `WHERE` is rewritten (an `OR` of keys, two `IN`s met, a factor), each changing nothing.
  `oracle`: `equality` (`id` and `i` either way round, `t` and `n` with a collation
  written, `i` and `r` now and then) and `with_an_equality`, one time in four with a
  conjunct on one of its columns; `oracle` takes it, and inferred conditions fire on 87
  of 1,000 statements (above 50), and `write_oracle` (58 of 500, above 20).
  `sub_oracle`: `with_an_equality` adds one to a subquery's `WHERE`, one time in two,
  beside the captured value it often holds; drawn by a second generator of its own
  (`extra`), so that every statement drawn before is drawn as it was (28 statements
  inferred in, above 20). Scripts: `select/where`'s `inferred-conditions` (six queries
  and a `DELETE`); `explain/single`'s `inferred-conditions` (the opening's example, a copy
  read through `users_boss`, and one through the primary key). Blessed, and read line by
  line.
- **A finding, not of this plan, not fixed**: drawn in `sub_oracle`'s own stream, the
  equalities shifted its statements onto one its check 1 fails on, the held reference
  (rewrites off) against its reference evaluator: `... FROM sc p JOIN sc m ON m.id = p.id
  AND m.n > SOME (...) AND ((NULL, substr(...), ...) = (upper('true'), substr(m.n,
  9007199254740993, -1), m.r))`. The binder folds the row's first pair, `NULL =
  upper('true')`, to a `Const(Null)` conjunct that reads nothing, which the joins plan
  places at the first table, so no pair is tried and the layer gives no row; the
  reference evaluates the `ON` from left to right, NULL not stopping its `AND`, and
  reaches the `substr` of a negative length. The rows agree (none); which operands are
  evaluated does not, as `docs/client/sql.md` section 5.6 allows, and the oracle's check
  holds the error exactly. The plan of the held reference is the joins plan's, untouched
  here (seen planned the same with the rewrites on, off and in the reference). Left for
  you: the reference could stop an `AND` at a constant NULL among the `ON`s, or the
  oracle could allow it.
- **Expectations edited**: none.
- **Checks**: the three pass; no plan of any test holds an inferred condition in a
  filter. `depth`, as it is, passes 10 runs of 10 on 448 and on 416 KiB.

### Step 6: inferred conditions in joins, and the estimate (27 November 2026)

Built as sections 8 and 9 have them. It stopped at the gate, the tests of the step not
yet written; what follows to "Your decision" is the gate's report as you had it.

- **What is built.** `join::Conjunct` gains `inferred`, `family` (the place of the
  written condition of constants it is or copies) and `class` (an equality's, written or
  inferred). `conditions::joined` runs rules 2 and 3 over each conjunct, then section 8's
  scopes: the block's (the `WHERE` and every `ON` inside no group, its inferences `on:
  None`) and one for each set of groups an `ON` is inside (`Layout::inside`), its
  inferences carrying the `on` of their class's first equality; each scope's inferences
  are appended after every written conjunct. `join::steps` leaves an inferred conjunct
  out of every `filter`, `joining`, `before` and `after`, and gives `pick_at` each
  table's list with the count written. `choose::Problem::weight` is section 9's two
  rules, in `step` and in `ranges_cost`: a condition of a family weighs 1 where another
  of its family is at a table read before, or earlier among the conjuncts weighed with
  it at one table (the plan leaves that case open: a written condition and its copy on
  one table would otherwise count twice); of the equalities of one class that join the
  table to those before it, the one of least share counts, the first of equal ones.
- **How the moved plans were found.** Every join planned by the whole suite (`cargo test
  -p db --lib`, the scripts among it) was written down, its order, its reads and its
  cost, by a test-only hook (`join.rs`'s `gate_dump`, with `choose.rs`'s `costed_as`,
  both temporary): on the committed tree `e4579f5` (built in a worktree of its own, since
  removed), at the end of step 5, and now. 4,548 plans are in both the committed tree's
  run and this one (the rest are `sub_oracle` statements whose text step 5's equalities
  changed, and `conditions`' own). Against the committed tree, 19 plans of 13 statements
  moved; one of them moved at step 2, the others at this step. 27 more plans kept their
  order and reads with another cost.
- **The moved plans.** 27 plans of 15 statements: the union of those that moved against
  the committed tree and against step 5 (statement 13's text is not drawn on the
  committed tree, since step 5 added an equality to it). "Looked up" lists the sources in
  the order written; costs are the estimate's, in rows walked: the committed tree's plan
  by the committed estimate, the plan now by this one, and the committed tree's plan
  costed by this one with its reads as they were (where the first table's access changed
  too, that figure keeps the new access of the first table, which `costed_as` cannot
  undo). Each was planned again with the rewrites off and on, and its estimate run again
  without the inferred conditions, without the classes, and without the copies on a
  source no read can take.

  | # | Test | Shape | Committed: order, looked up, cost | Now | Committed plan, costed now | Moved by |
  | --- | --- | --- | --- | --- | --- | --- |
  | 1 | `explain` `joins` | `t JOIN u ON u.k = t.a AND u.k > 1`, order given | [0, 1], none, 104.3 | [0, 1], `u`, 153 | 204.3 | `t.a > 1`, copied: `t` searched (2 rows) |
  | 2 | `join_oracle` | `jx s0 JOIN jx s1 ... WHERE s1.o = s0.o`, `FALSE < s1.o` | [0, 1], none, 1,110.7 | [0, 1], `s1`, 460 | 1,210.7 | `FALSE < s0.o`: `s0` searched, `s1` looked up |
  | 3 | `join_oracle` | `sc s0 JOIN jx s1 ON s1.i = s0.i AND 2 >= s1.i ...` | [0, 1], none, 110.3 | [0, 1], `s1`, 25.8 | 111.0 | copies onto `s0` (scanned, no index): `s1` looked up |
  | 4 | `join_oracle` | `ix s0 JOIN kx s1 ... RIGHT JOIN sc s2 ON ... TRUE >= s0.o` | [2, 0, 1], `s1`, 1.63e11 | [2, 1, 0], `s0`, 4.07e10 | 1.63e11 | `TRUE >= s1.o`, in the group's scope: `s1` first in the group |
  | 5 | `join_oracle` | four tables, `s1.i = s0.i`, `s0.i = s2.i`, order given | [2, 1, 3, 0], none, 240.9 | [2, 1, 3, 0], `s1`, 374.0 | 440.9 | `s2.i` bounds copied: `s2` searched (6 rows) |
  | 6 | `join_oracle` | `ix s0, jx s1 JOIN ix s2 ... JOIN ix s3 ON s3.i = s0.i ... WHERE s0.i = s1.i` | [0, 2, 1, 3], `s3`, 1,262.1 | [0, 3, 1, 2], `s2`, `s3`, 279.2 | 1,262.1 | copies: `s3` looked up by `s0`, `s2` by `s1` |
  | 7 | `join_oracle` | `kx s0 LEFT JOIN jx s1 ON 0 > s0.i AND s1.i = s0.i ...`, order given | [0, 1, 2, 3], none, 134.4 | [0, 1, 2, 3], `s1`, 173.4 | 226.6 | `0 > s1.i`, in the `LEFT` join's scope: held `s1` would be searched, so looked up |
  | 8 | `join_oracle` | `jx s0 JOIN jx s1 ON s1.o JOIN kx s2 ...` | [0, 2, 1, 3], `s1`, `s2`, `s3`, 51.0 | [0, 2, 1, 3], `s2`, `s3`, 161.0 | (no lookup of `s1` now) | step 2, `s1.o` a point: none of section 9's three (below) |
  | 9 | `join_oracle` | `kx s0, sc s1 JOIN sc s2 ON s2.b = s0.b ... WHERE s2.b IN (NULL, x'ff')` | [0, 1, 2], none, 1,000 | [1, 2, 0], `s0`, 1,000 | 1,100 | `s0.b IN (...)`, copied: `s0` looked up last |
  | 10 | `join_oracle` | `ix s0 CROSS JOIN jx s1 JOIN ix s2 ... WHERE s2.i <= -1 AND s2.i = s0.i`, order given | [3, 2, 0, 1], none, 227.6 | [3, 2, 0, 1], `s0`, 250.9 | 327.6 | `s0.i <= -1`: held `s0` would be searched, so looked up |
  | 11 | `joins` `system_tables_joined` | `system.tables t, system.columns c WHERE c.schema = t.schema ... t.schema = ''` | [0, 1], none, 57 | [1, 0], none, 43.2 | 57 | `c.schema = ''`, on a system table: never read, never evaluated |
  | 12 | `sub_oracle` ×7 | `ix p JOIN ix m ON m.id = p.id AND ... m.id IN ()`, order written | [0, 1], none, 24 | [0, 1], `m`, 0 | 0 | `p.id IN ()`: `p` reads nothing |
  | 13 | `sub_oracle` ×7 | `ix p JOIN ix m ON m.id = p.id AND m.id IN (7, 7, 1) ...`, order written | (step 5) [0, 1], none, 249.4 | [0, 1], `m`, 311 | 449.4 | `p.id IN (7, 7, 1)`: `p` searched at 2 points (24 rows) |
  | 14 | `sqltest` `joins` | `system.tables t JOIN system.columns c ... WHERE t.schema = ''` | [0, 1], none, 81.6 | [1, 0], none, 51 | 81.6 | as 11 |
  | 15 | `sqltest` `joins` | the same, three columns | [0, 1], none, 76 | [1, 0], none, 49 | 76 | as 11 |

- **By section 9's three causes.**
  - **The first, an inferred condition, moved every plan of this step**: 14 of the 15
    statements, all 26 of their plans. Run without the inferred conditions, each
    estimate gives back the plan of before (the committed tree's, or step 5's for 13);
    run without the classes, each gives the plan of now.
  - **The second, a ring of equalities, moved none.** No test's join has one: the
    estimate without the classes is the same for every plan the suite makes. Rule 2 has
    no evidence from the suite.
  - **The third, an `OR` of one column weighed as its `IN`, moved none**, at step 4 or
    since: no join plan of the suite moved between the committed tree and step 5 but 8.
- **Two things the table shows.**
  - **A copy nothing reads still narrows the estimate** (11, 14, 15). `c.schema = ''`
    is copied to `system.columns`, which no read can take (a system table is scanned),
    so it is dropped and never evaluated, as section 8 has it; but rule 1 counts a
    condition "at the first of their tables the loops reach", and weighs it at `c`. The
    estimate then has the loops start from `c` as if its rows were narrowed, which they
    are not. With such a copy left out of the estimate, the three plans are exactly as
    they were, with their costs. The plan reads both ways here: rule 1's words, or
    sections 3 and 8's "dropped, since nothing answers it".
  - **Five plans the estimate now prices higher** (1, 5, 7, 10, 13; each a SEARCH or
    two above the committed plan's cost): a copy makes a small table's read go through
    an index, which `pick_at` takes by its rank and not by a cost, so 2 to 24 rows are
    read through a search the estimate prices at 100; in 7 and 10 a held read would go
    so, and a lookup is taken instead. The same is true of a written condition today;
    the copies make it happen more often.
- **Not of section 9: a point that hides a lookup** (8, step 2). `s1.o` is now a point,
  so the best index for `s1`'s lookup by the rank is `jx_ix_o_t` (`o = TRUE AND t <
  'FALSE'`), which takes no outer value, and `look_up` keeps the best only if it takes
  one: the lookup through `s1.i` is no longer looked at, and the estimate's cost rises
  from 51 to 161. `look_up` ranks the indexes without regard to the outer values; a
  written `s1.o = TRUE` does the same today.
- **What the group scopes rest on**: of `join_oracle`'s 700 statements, 46 had a
  condition inferred, 26 of them with an outer join; each held its rows against the
  statement scanned and held. No conjunct inferred was in a filter in any plan the suite
  made (`kept_out`, under `cfg(test)`, for one source and for a join, the inferred
  conditions the same as one another scope wrote aside).
- **Checks at the gate**: `cargo clippy --all-targets -- -D warnings` and `cargo fmt
  --check` pass; `cargo test` passes but for `explain`'s `joins` (statement 1, its
  expectation not edited). `depth`, as it is, passes 10 runs of 10 on 448 and on 416 KiB.
  The tree holds temporary, test-only code for the measurement (`join.rs`'s `gate_dump`,
  `choose.rs`'s `costed_as`, `variant` and `gate_force`, `plan.rs`'s `SQL_FORCE_OFF`, and
  `Problem`'s `conjuncts` made visible), to be removed after your decision. The data is
  in the session's notes folder, `conditions-step6-gate-plans.txt`.
- **Your decision**: whether section 9's two rules stand as written. The other choices
  the table bears on: rule 1 weighing 1 for a copy no read takes (11, 14 and 15 then stay
  as they were); assumption 14's other choice, every inferred condition weighing 1, so
  that one never prices the read it opens (not measured: the runs above left the
  inferred conditions out of the estimate whole, its reads among them).

- **Your decision (27 November 2026)**: the two rules stand as written; the plans
  changing is expected.
- **After the gate.** The measuring code is gone (`gate_dump`, `costed_as`, `variant`,
  `gate_force`, `SQL_FORCE_OFF`, `Problem`'s `conjuncts` private again). Kept, under
  `cfg(test)`: `kept_out` over every join's steps and fills, and `exec::note`'s
  `estimated` and `estimates`, the estimate's cost of the loops each join settled on, for
  `join_order`.
- **Tests**: `conditions`: `each_scope_of_a_join` (seven plans by their text, the order
  given and the reads chosen: a `LEFT` join's `ON` alone, its copy onto the table before
  it never read and its copy onto its own table read; the `WHERE` carried into no `ON`,
  nor an `ON` into the `WHERE`; an inner join's `ON` and the `WHERE` one scope; a `RIGHT`
  join's `ON` alone and after an inner join, its copies onto the table it keeps never
  read). `outer`: nine cases more, the same scopes and three tables in a chain, their rows
  from SQLite 3.50.4 (through Python's `sqlite3`, 27 November 2026), each held, looked up
  and chosen in every order the runs allow, at both budgets. `join_order`:
  `the_estimate_counts_a_condition_once` (on tables with no index on the column, so that
  the reads are alike: `p.x = q.x AND p.x = 5` costs what it costs with the rewrites off,
  its copy weighing 1 at `q`, and more than with `q.x = 5` written; a ring of three
  equalities costs what the chain of two costs with its third inferred, less with the
  rewrites off where all three count, and the chain off is a product of two tables where
  `r` and `p` are read before `q`). `join_picking`: `an_inferred_condition_looked_up` (a
  lookup through `q_k` by `q.k = p.k`, inferred from `q.a = p.k AND q.a = q.k`, which
  without it is through `q_a`). `sub_sqlite`: four cases (a captured value copied into a
  join's later table and into one table's, and not out of a `LEFT` join's `ON`), their
  rows from SQLite. `join_oracle`: `with_equalities`, one time in two, a column equal to
  the same column of another source, a chain of three one time in three, a condition of
  constants beside it, in the `WHERE` or in the `ON` of an inner, a `LEFT` or a `RIGHT`
  join; drawn by a generator of its own, so that every join drawn before is drawn as it
  was; conditions inferred in 208 of 700 statements, 130 of them with an outer join
  (asserted above 100 and 50), each held to the reference. Scripts: `joins/outer`'s
  `inferred-conditions` (five statements, SQLite's rows), `explain/joins`'s
  `inferred-conditions` (a copy read at a held table, one inside a `LEFT` join's group,
  and the `WHERE` carried into no `ON`). Blessed, and read line by line.
- **Expectations edited**: `explain`'s `joins`: its case "held through an index of its
  own conjuncts", `ON u.k = t.a AND u.k > 1` with the reads chosen, now reads `t` through
  the copy `t.a > 1` and looks `u` up (statement 1 above); its statement is now `ON u.k =
  t.a AND u.k IS NOT NULL`, which infers nothing and is held through `u_k` as before, and
  the old statement is a case of its own with its new plan.
- **Checks**: the three pass. `depth`, as it is, passes 10 runs of 10 on 448 and on 416
  KiB.

### Step 7: a `HAVING` on a key (27 November 2026)

Built as section 10 has it.

- **`conditions::having`**, from `group::planned` after `tail` and before `picked`, where
  the rewrites are on and the query has a `GROUP BY`: each conjunct of the `HAVING` that
  `on_a_key` takes moves to the `WHERE`, after its conjuncts, and the rest stay
  (`having: None` where none does). `on_a_key`: a comparison (any of the six operators),
  a `BETWEEN`, an `IN` of a list or an `IS NULL`, negated or not, of one bare column of
  the source's row (a position below the row's width, not an aggregate's) against
  constants and captured values alone; a key of the `GROUP BY` that is that column bare;
  for a TEXT key, every `By` of the conjunct the key's collation. `Rule::Having` is noted
  as one moves. The rules of steps 4 and 5 then run over the whole list.
- **A choice the plan left open: a join's `HAVING` stays.** Section 3's table moves a
  `HAVING` on one source alone (`group::planned`); a join's grouping goes through
  `group::tail`, and its `HAVING` is left where it is.
- **A bug of the build, found by `group`'s `having`**: written first, `having` took the
  `HAVING` out before it looked for a `GROUP BY`, so a query with aggregates and no `GROUP
  BY` lost its `HAVING`; it looks first now.
- **Tests**: `conditions`: `a_having_on_a_key` (seven that move, each form, negated, a
  constant on the left, two keys, an aggregate beside it that stays, each by its read and
  the reference's rows; nine that stay: an aggregate, an expression, a column that is no
  key, two subqueries, a TEXT key compared in another collation and a key written in
  another, and a query with no `GROUP BY`; the `nocase` group of `'A'` and `'a'`, compared
  in `binary`, giving no row, where the same condition as a `WHERE` keeps `'a'`; the one
  group of a query with no `GROUP BY`; the rows read through the key). `group`:
  `a_having_on_a_key_moves` (through `users_city`, the groups the same; a statement whose
  other group's `sum` divides by zero runs, its rows never read, where the reference
  fails). `group_oracle`: `on_a_key`, drawn by a generator of its own, gives a query that
  has no `HAVING`, one time in two, one on a key's column, bare or for TEXT with a
  collation written, the key's or the other; `having_moves` works section 10 out again,
  and `reference` takes `moved`, reading the condition as a conjunct of the `WHERE` and
  dropping it from the groups; 64 plans moved one (asserted above 50).
- **`group_oracle`'s scan is the reference now.** It ran the statement on the twin with
  no index by `execute`, so with the rewrites on: a moved `HAVING` reads fewer rows there
  too, and a statement whose reference fails on a row the moved conjunct refuses ran (a
  `GROUP BY o HAVING o < FALSE` whose sort key's aggregate fails at a row). The scan is
  planned with `Reads::Held` now, the rewrites off, and held to the reference exactly;
  where it fails, the indexed twin's plan may give the rows of the reference with the
  failing rows skipped, as before, or those of the reference with the `HAVING` moved,
  with failing rows or without. Section 14's "a twin with no index" now means that twin
  planned as the reference.
- Scripts: `select/aggregates`'s `a-having-on-a-key` (five queries, the `nocase` group
  among them); `explain/groups`'s `a-having-on-a-key` (a key read through its index with
  an aggregate's conjunct left, and one in another collation left). Blessed, and read line
  by line.
- **Expectations edited**: none.
- **Checks**: the three pass. `depth`, as it is, passes 10 runs of 10 on 448 and on 416
  KiB.

### Step 8: the stack and the deliberate breaks (27 November 2026)

- **`depth`** gains section 13's shapes (`conditions()`): an `OR` of 200 points of one
  column, made an `IN`; an `OR` of two arms whose common factor is the tallest chain of
  `+` compared with a constant (124), which `same` walks and the rule takes out; 127
  equalities of two columns of two tables, a class, beside a condition copied through
  it; and a `HAVING` on a key of the tallest kinds, a constant folded from a chain of 126
  `+`, which moves, and a chain of 126 `+` over the key, which does not. Each gives at
  most one row, as `depth` asks of every shape. It passes on the 1 MiB it runs on.
- **Measured**: every shape but the known one passes 10 runs of 10 on 448 and on 416 KiB;
  the known one, an alias of a chain of `+` in an `ON`'s chain, still fails on 448 and
  passes on 512, as before the build.
- **The deliberate breaks**, each made by an exact replacement in a throwaway script, the
  tests named below run, and the file put back and checked byte for byte; then the whole
  suite:

  | Break | Failed |
  | --- | --- |
  | `same` compares nothing of a constant | `conditions`: `a_factor_that_can_fail`, `each_form_of_an_or`, `forms_that_differ_are_not_the_same`, `random_expressions_are_the_same_as_themselves`; `oracle` |
  | A factor that can fail taken from the second place | `conditions`: `a_factor_that_can_fail` (the reference runs, the plan fails), `each_form_of_an_or` |
  | A factor that can fail taken in a join, from the first place | `conditions`: `a_factor_that_can_fail` (the join with an empty table) |
  | A factor put after its `OR` | `conditions`: `a_factor_that_can_fail` (the row `o` refuses fails in the `OR`), `each_form_of_an_or`, `the_factor_rule_holds_its_rows` |
  | An emptied arm keeps its `OR` (the `OR` of the arms left) | `conditions`: `the_factor_rule_holds_its_rows` (the 9 rows), `each_form_of_an_or` |
  | An `OR` over two columns made an `IN` of the first | `conditions`: `each_form_of_an_or`; `oracle` |
  | The points of two conjuncts joined, not met | `picking`: `between_in_and_several_ranges`, `the_filter_left`; `oracle` |
  | A bound that stays in the filter cuts the points (a `LIKE`'s, and answered) | `conditions`: `conditions_on_one_column_are_met`; `oracle` |
  | `IS NOT TRUE` without its NULL point | `conditions`: `a_boolean_column_is_a_point`; `oracle` |
  | A copy made across two collations | `conditions`: `no_copy_across_two_collations`, `what_an_equality_carries`. Not `oracle` |
  | An inferred condition left in a filter | `conditions`: `inferred_conditions_on_one_table` |
  | A group's scope sees the `WHERE` | `conditions`: `each_scope_of_a_join`. Not `join_oracle` |
  | A copy counted again in the estimate | `join_order`: `the_estimate_counts_a_condition_once` |
  | A `HAVING` moved in another collation | `conditions`: `a_having_on_a_key`; `group_oracle` |
  | A `HAVING` moved with no `GROUP BY` | `conditions`: `a_having_on_a_key` (the one group, showing its first row) |
  | The reference run with the rewrites on | `conditions`: `the_rewrites_are_on_but_in_the_reference`, `each_form_of_an_or` (its reference's plan left as written) |

- **Three breaks needed a second pass.** "An inferred condition left in a filter" failed
  nothing at first: every inferred condition of the tests was either answered by the
  index picked or on a table scanned. `inferred_conditions_on_one_table` gained a table
  whose written condition picks the first of two equal indexes, so that the copy is not
  answered and must not be in the filter; it fails now. "A `HAVING` moved with no `GROUP
  BY`" as first written removed the test for the keys alone, and moved nothing, since a
  conjunct moves only onto a key; the break also lets an `IS NULL` move where there is no
  key, and fails. The third's text did not match the file, and was written again.
- **Two oracles section 14 names do not see their break.** `oracle` cannot see a copy
  made across two collations: a copy keeps its condition's `By`, and `model`'s two TEXT
  columns are of two collations, `t` binary and `n` `nocase`, so a wrong copy is never in
  the order of the other column's index and no read takes it. `join_oracle` cannot see a
  group's scope that sees the `WHERE`: a condition of constants is NULL for a row of
  NULLs, so a copy carried into an outer join's `ON` drops only rows the `WHERE` drops
  later; the reads change, the rows do not. `conditions` holds both by their plans.
- **Checks**: the three pass.

### Step 9: the guide and the tidy-up (27 November 2026)

- **`docs/client/sql.md`**, section 15's list: the opening paragraph (the conditions
  rewritten before the read is chosen), the run note and the plans that are the design;
  in section 4, "Reading through an index": the table of forms an index answers (a bare
  BOOLEAN column, `NOT` it, `IS [NOT] TRUE`/`FALSE`, an `OR` of points of one column),
  "No index answers", "An index's ranges" (a column's points met, cut by its bounds, a
  read of nothing), "What leaves the `WHERE`", and a new part, "The conditions are
  rewritten first" (an `OR` read as its `IN`, the factor and when it is taken, a condition
  inferred through an equality and what it is not made across, an inferred condition used
  only by a read and never evaluated, the reference with none); the `HAVING` bullet of
  aggregate queries (a `HAVING` on a key moved); the estimate's two rules in the part on
  joins; "shown as rewritten" in the part on `EXPLAIN`; section 5.6 with the factor
  evaluated before what is left of its `OR`; and section 9's entries. The join's
  `EXPLAIN` snippet gave new lines, written in as they came: `orders` read first (scanned,
  then searched once `orders_user` is made) and `users` looked up through its key, where
  `users` was scanned and `orders` held, the order step 6's estimate now chooses.
- **`docs/client/introduction.md`** section 4: a clause on the rewrite before the index
  is picked.
- **The guide's claims run.** The two snippets that changed, the join's `EXPLAIN` and a
  new one of the rewrite (an `OR` read as its `IN`, `id = 2` inferred through `id = boss`
  reading the key, `id = 1 AND id = 2` reading nothing, a `HAVING` on a key in the
  `WHERE`'s place), were pasted as written into a throwaway `examples/conditions_guide.rs`
  and run on a local system, then deleted with their data. The claims of prose that no
  snippet shows are held by the tests named in the steps above: the forms and the factor
  by `conditions` and `oracle`, the copies not made by `conditions`
  (`no_copy_across_two_collations`, `what_an_equality_carries`), the estimate's rules by
  `join_order`'s `the_estimate_counts_a_condition_once`, the order of evaluation by
  `a_factor_that_can_fail`, the `HAVING` by `a_having_on_a_key` and `group_oracle`; the
  guide's run note says so. The rows of `joins/outer.sqltest`'s `inferred-conditions`
  were run again on SQLite 3.50.4, as that file says of every test, and agree.
- **`.claude/rules/sql.md`**: the plan in its paths and list ("fourteen plans"); a line
  for `plan/conditions.rs`; the lines of `plan/index.rs` (`pick_at`, the BOOLEAN points,
  the points met), `plan/join.rs`, `plan/choose.rs` (`weight`), `plan/group.rs`,
  `plan.rs`'s `Choices`, `expr.rs` (`same`, `fails`), `exec`'s `note`; the tests;
  "Adding a form of expression"; the stack's paragraph; and `index::pick` named as
  `conditions::picked` where a query and a write are planned.
- **`.claude/rules/sqltest.md`** and **`docs/sqltest.md`** section 10: the files and
  cases of this plan in `select/`, `explain/` and `joins/`, and the count of tests, 534.
- **`.claude/rules/client-guide.md`**: nothing, as section 15 says.
- **`CLAUDE.md`**: the plan in the line for `.claude/rules/sql.md`; "Plans not built
  yet" names only `docs/sql-planner-form-plan.md`, with stage 1 built.
- **`docs/remaining_work.md`**: the opening; section 1 (one plan left); the last plan
  built; section 3 (the gate's answer); section 4's two findings (`sub_oracle`'s
  disagreement on a constant NULL in an `ON`, step 5; a point that hides a lookup, step 6);
  section 8's stage 1 built, with what it leaves (section 17 and the rest found in the
  build), and stage 2's switch built; and the entries the plan built or narrowed (nothing
  inferred, the BOOLEAN points, conditions met, the `OR`, the `HAVING`).
- **`docs/sql-planner-form-plan.md`**, not built: the names this plan changed under it,
  `index::pick` as `conditions::picked` (and `index::pick_at` where the recursion is
  counted), the rewrite of its section 4's third act, the switch of its section 7 and its
  build order (section 15) as built. Its "What I checked" keeps what was read when it was written, and the built
  plans keep `index::pick`, as history.
- **No test expectation was edited** in this step.
- **Checks**: the three pass.

### After the review (27 November 2026)

A review of the build, by the session that wrote the plan, found no wrong row (1,900
random joins of three tables against SQLite 3.50.4, 700 random statements against a
build of `e4579f5`) and two plans made much worse by one cause: **section 9 counted an
inferred condition at a table where nothing applied it.** Section 8 kept an inferred
condition "only where a read takes it"; where no index answered it, it was dropped, and
the table gave every row where the estimate had counted the condition's share.

| Statement, on `p` of 10,000 rows, `q` and `w` of 1,000, an index on `q.x` alone | `e4579f5` | As built | Now |
| --- | --- | --- | --- |
| `FROM p JOIN q ON p.x = q.x WHERE q.x = 5` | `q` held through `q_x`, 0.106 s | `q` looked up for each of 10,000 rows, 0.713 s | `p` filtered by `p.x = 5`, `q` looked up, 0.119 s |
| `FROM p, w, q WHERE p.x = q.x AND q.x = w.x` | 7.2 s | `w` held with no `joining`, a product of 10,000,000 pairs, not done in 120 s | `w` held, `joining: p.x = w.x`, 7.1 s |
| `FROM p JOIN q ON p.x = q.x JOIN w ON w.x = q.x WHERE w.x = 5` | 0.162 s | 0.774 s | 0.105 s |

The times are the `sql` tool's, a process a statement, on the development machine. The
gate's report had shown the first on system tables alone (its statements 11, 14 and 15).

- **Your decision (27 November 2026)**: of "evaluate it" and "weigh it 1", evaluate it.
- **What changed: in a join, an inferred condition at a table is applied there**
  (`join::steps`). A read takes it, as before, or it is a conjunct of the table's
  `filter` or `joining`, as a written one is. `pick_at` is given each table's list with
  the inferred conjuncts counted as written, so that one the index does not answer stays
  in the filter. It cannot fail: it is a comparison of columns, constants and captured
  values (`conditions::joined` asserts `!fails()` in a debug build), and it is evaluated
  after the written conjuncts of its list, for rows they kept.
- **Left out where it is implied** (`steps`' `implied`), by section 9's two rules read as
  what is applied: a copy where another of its family is at a table read before, or
  earlier in the list at this one (the equality that carries it is applied here); an
  equality that joins the table to those before it where another of its class, earlier in
  the list, does. Such a one is given to `pick_at` after the count, so that only a read
  takes it. Without this, `lookup t ... a = u.k` gained `filter: t.a > 1` in `explain`'s
  `joins`, a condition `u`'s read had applied.
- **Unchanged**: one table (`conditions::picked`), where no estimate counts anything and
  an inferred condition no index answers is still dropped; a fill's `before` and `after`,
  which hold no inferred condition (`kept_out` checks the fills of every join the tests
  plan), and which the estimate does not count; the scopes; section 9's rules.
- **Section 8's "Kept only where a read takes it" and section 12's "an inferred
  condition is never evaluated" hold for one table only.** In a join it is evaluated
  where it counts, and a statement that runs still runs: the condition raises nothing,
  and the rows it drops are rows the scope's written conjuncts drop.
- **Tests**: `conditions`: `an_inferred_condition_is_applied_where_it_counts` (four plans
  by their text, on columns with no index: a copy a filter of the table read first, and
  left out of a later one; an inferred equality the `joining` of a table held between the
  two it was inferred from, and left out where a written one joins the table; each
  statement's rows the reference's). `explain/joins`'s `inferred-conditions` gained a
  copy that filters the table read first. The join's `kept_out` now checks the fills
  alone.
- **The deliberate break**: every inferred conjunct taken as implied (the build's
  behaviour) fails `an_inferred_condition_is_applied_where_it_counts` and nothing else;
  none taken as implied failed `explain`'s `joins`, by the filter above, before `implied`
  was written.
- **Expectations edited**: none.
- **Also found, and fixed at your word the same day: `conditions::factored` cloned every
  arm of every `OR`** before it knew a factor was there, through `Bound`'s derived
  `Clone`, which recurses and copies a subquery's plan, against section 13's "a factor is
  moved, not copied". `depth` gained two shapes, an `OR` of two arms of the tallest
  chains of `+` with no factor (124), alone and innermost of 16 nested `EXISTS` (chains
  of 100): with the clone they overflowed 448 and 416 KiB. `factors` now finds the
  factors over the `OR` as it stands (a flag for each operand of each arm, the same one
  pass over the first arm), and `factored` takes the arms apart only once one is found,
  moving each operand: nothing is copied, and an `OR` with no factor is given back as it
  came. `conditions`' and the oracles' tests of the `OR` pass unchanged.
- **The point that hides a lookup (step 6), fixed at your word the same day.**
  `index::look_up` took the best index by the rank alone and was a lookup only if that
  one took an outer value, so a point of a constant on another index (`ON t.x = u.x AND
  t.flag`, or a written `t.flag = TRUE` before this plan) left the table held. `best`
  now puts, for `look_up`, an index whose walk takes an outer column's value before one
  that takes constants alone, then the rank; where none takes one, the best by the rank
  as before, and a made read's pick is unchanged. Whether the lookup or the held read is
  made, the estimate says, as before. `join_picking`'s
  `a_constant_point_does_not_hide_a_lookup` (the first of two equal indexes, a unique
  index of two points, a BOOLEAN column bare and under `IS NOT TRUE`: each looked up
  through the joining equality's index, the constants' conjuncts in its filter, the rows
  those of the order held; and the best by the rank where no index takes an outer
  value); it fails alone with the preference off. No expectation moved. The entry is
  gone from `docs/remaining_work.md`, section 4.
- **Checks**: `cargo test`, `cargo clippy --all-targets -- -D warnings` and `cargo fmt
  --check` pass; the 1,900 joins against SQLite and the 700 statements against `e4579f5`
  were run again on the change and agree. `depth`, every shape but the known one, the two
  new ones among them, passes 3 runs on 448 and on 416 KiB.
