# Sorts, rows and joins proved away: design plan

This is a plan for the first rewrites of `db::sql`'s pass: stage 3 of the order in
`docs/remaining_work.md`, section 8 ("The order to take them in"). Stage 2 gave the
planner a query bound and not yet read, a place between its two halves, and a short
list of facts about a block's rows. Here the facts are widened, and the pass uses them
to take out work that changes no row: a sort that sorts nothing, a `DISTINCT` over rows
that differ already, a `UNION` whose arms share no row, a subquery's sort that nothing
reads, an outer join whose table gives nothing, and an outer join that is an inner one.

```text
SELECT DISTINCT id, name FROM users ORDER BY id, name LIMIT 2      (id the primary key)

today                                   with this plan
limit 2                                 limit 2
  sort id, name COLLATE binary            sort id
    distinct by name COLLATE binary         search users
      scan users                              index users_pkey: all
                                              ids: index order

SELECT u.name FROM users u LEFT JOIN profiles p ON p.user_id = u.id   (user_id its key)

today                                   with this plan
join                                    scan users AS u
  scan users AS u
  fill with NULLs
    hold profiles AS p
      joining: p.user_id = u.id

SELECT * FROM users u LEFT JOIN orders o ON o.user_id = u.id WHERE o.total > 15

today                                   with this plan
join                                    join
  scan users AS u                         scan users AS u
  fill with NULLs                         hold orders AS o
    hold orders AS o                        filter: o.total > 15
      joining: o.user_id = u.id             joining: o.user_id = u.id
    after: o.total > 15                 (and `orders` may now be read first)

  today's lines are `EXPLAIN`'s, run on 28 November 2026 (section 23); the lines beside
  them are what the rules of this plan give, written by hand, not run
```

**Status:** written on 28 November 2026 and built the same day, every step (the
Implementation notes; its two gates' lists are there, both kept by you the same day). No question was put to you before
it was written: every [assumption](#assumptions) is mine, each with its other choice.
You went through all twenty the same day, question by question, the first before the
rest and then 2 to 4, since the plan's shape follows from them, each with its other
choice beside it and an example of both, and confirmed every one as written.
Written against `f7a9428` (stages 1 and 2 built). Section 23 says what I read, what I
ran and what I did not check. SQLite 3.50.4 was run for the two choices that change
what a statement gives (assumptions 3 and 4).

In short:

1. **More is known of a block's rows** (section 5): the columns its `WHERE` refuses the
   NULLs of, the columns held to one value and those equal to one another, whether a
   set of columns is a key of a join's rows, and whether one row at most reaches the
   tail.
2. **A wider test of two expressions being the same** (section 4), for two subqueries
   and for `a = b` against `b = a`; stage 1's test stays as it is.
3. **A block's tail does less** (sections 6 to 8): an aggregate written twice is
   computed once; a `DISTINCT` goes where the result rows differ already; sort keys go
   where they order nothing.
4. **A subquery loses what its holder does not read** (section 9): its sort keys, and
   under `EXISTS`, `IN`, `ANY` and `ALL` its `DISTINCT` and its plain `UNION`. Two
   uncorrelated subqueries that are the same are run once (section 10).
5. **A `UNION` whose arms cannot share a row is a `UNION ALL`** (section 11).
6. **A `LEFT` join whose table gives nothing is dropped** (section 12), and **an outer
   join whose NULLs the `WHERE` refuses is an inner join** (section 13), which frees
   its tables to be ordered with the rest.
7. **The `WHERE` reaches an outer join's `ON`** (section 14), stage 1's leftover: `u
   LEFT JOIN o ON o.user_id = u.id WHERE u.id = 2` reads `orders` at `user_id = 2`.
8. **A table written after a `LEFT` join can be read before it** (section 15), where
   the estimate says so. This and point 6 change the order of loops, and each has a
   gate for you.
9. **`Node`, the executor, the evaluator, the binder and `explain.rs` do not change.**
   Every rule edits a `Block` before its reads are chosen, and the plan it becomes is
   of a shape there is today.
10. **A switch of its own for the tests** (section 3), and **an oracle of its own**
    (section 19): the tables of the six oracles there are have no key, so no proof
    here can fire on them.

Nine build steps: the switch and the two tests of an expression, a change of no
behaviour; the facts; a block's tail; subqueries; compounds; outer joins dropped, made
inner, and the `WHERE` in an `ON`; a table moved across a `LEFT` join; the stack and
the deliberate breaks; the guide and the tidy-up. Steps 6 and 7 have a gate. Every step
that touches the planner stops and reports if a stack measurement that passes today
fails.

Twelve things are easy to miss:

- **Four rules give the same rows in another order** (section 17's table): a `DISTINCT`
  proved away, a sorted subquery in `FROM` whose sort is dropped, an outer join made
  inner, and a table moved. The first also changes which rows a `LIMIT` with no `ORDER
  BY` takes. The guide says none of these orders is promised; it also says what this
  build does, and those lines change.
- **Every oracle holds a plan to the reference's rows in order.** Where one of those
  four fired, the oracle compares as it compares a plain query whose order is not
  promised (section 19).
- **The six oracles' tables have no NOT NULL column**, so no unique set
  (`docs/sql-planner-form-plan.md`, step 6). The proofs are held by an oracle with
  tables of its own, and each rule counts the statements it fired on: a rule that
  fired on none fails its oracle.
- **A proof holds in one collation.** A unique index compares by its columns' own
  collations; a `DISTINCT`, a sort key and a `UNION` each by theirs. `name = 'x'` in
  `nocase` does not make `ORDER BY name` in `binary` a sort of equal values.
- **A unique index counts only where every column is NOT NULL**, as in stage 2, and a
  table an outer join fills is NULL in every column of a filled row.
- **"One row at most" has two meanings.** A `LIMIT 1` makes the result one row, and
  says nothing of the rows that reach the sort or the `DISTINCT`.
- **`min(a), min(a), name` shows the group's first row, not the row of the least `a`**:
  the row a group shows is decided by how many `min` and `max` were written, and stays
  so after the two are merged.
- **An outer join made inner must not evaluate a condition that can fail on more rows
  than the reference does.** A conjunct that waited for the group, and can fail, keeps waiting for
  the `ON` (section 13).
- **Marks set when a block was bound go stale.** An arm's `by_row_id` is set from its
  sources, its grouping and its `DISTINCT`; an arm whose `DISTINCT` or whose join is
  proved away is marked again.
- **A test's order of loops and its lengths name the sources as written.** A source is
  not dropped under them, and a second layout is taken only where the order given
  needs it.
- **Clearing an `EXISTS`'s sort keys before its read undoes stage 2's one departure**:
  such a subquery's read loses `ids: sorted`.
- **Removing a source moves every position after it.** It is `Bound::moved`'s first
  caller.

## 1. Terms

- **A block**, **a `Block`**, **the bind half**, **the read half**, **the pass**, **a
  fact**, **a position**: as in `docs/sql-planner-form-plan.md`. **A conjunct**, **an
  equality**, **a condition of constants**, **a class**, **a scope**, **inferred**,
  **a family**: as in `docs/sql-conditions-plan.md`. **A group**, **a fill**, **a
  run**, **inside**, **a conjunct's place**, **waits**: as in `docs/sql-joins-plan.md`.
  **An arm**, **given once**: as in `docs/sql-union-plan.md`. **Correlated**, **a
  capture**, **a made read**: as in `docs/sql-subqueries-plan.md`.
- **The block's scope**: its `WHERE`'s conjuncts and those of every `ON` inside no
  group. They are true of every row the block keeps.
- **A unique set**: columns no two rows are equal in, each compared by a stated
  collation, NULL equal to NULL (stage 2's).
- **Fixed**: a column that has one value in every row the block keeps. **Pinned**: a
  source of which one row at most goes with each value of a set of columns (section
  5). **A key**: a set of columns that pins every source.
- **Refuses the NULLs of** a set of columns: a conjunct that is never TRUE for a row
  in which all of them are NULL.
- **A holder**: the form a subquery stands in: a scalar subquery, `EXISTS`, `IN`,
  `ANY` or `ALL`, or `FROM`.
- **The reference**: a statement planned with every table scanned and held, nothing
  rewritten. **The sequence**: a statement's rows in the order it gives them.
- **Can fail**: `Bound::fails`, stage 1's.

## 2. What changes, and what does not

Changes:

- `src/sql/plan/proofs.rs`, new: the pass's rules (sections 6 to 13).
- `src/sql/plan/known.rs`: the facts of section 5.
- `src/sql/plan/block.rs`: `pass` is given the planner's `Cx` and calls the rules;
  `read_compound` has a pass of its own and marks its arms again; `finish_all` says
  what each subquery's holder reads (section 9).
- `src/sql/expr.rs`: `Bound::alike` and `Bound::refuses` (section 4).
- `src/sql/plan/join.rs`: `Conjunct` gains `waits`; `places` reads it; a second
  `Layout` (section 15). `src/sql/plan/choose.rs`: a conjunct is weighed where it is
  placed, by `reads` and `waits` together.
- `src/sql/plan/conditions.rs`: `joined` carries `waits` through its rules, and a
  group's scope is lent conditions of the block's (section 14); `inferred` in a form
  that notes nothing, for the facts.
- `src/sql/plan.rs`: `Rewrites` gains a value, and `Choices::proofs()` (section 3).
- `src/sql/exec.rs`: `note::Rule` gains a value for each rule, test-only as it is.
- The guide, the rules files, `docs/remaining_work.md` (section 20).

Does not change:

- `Node`, `Step`, `Reading`, `Access`, `Union`, `Group`, `Bound`: no field, no variant.
  `size_of::<Bound>()` stays 64.
- The executor and the evaluator: nothing under `src/sql/exec/` but `note`, and nothing
  of `expr/eval.rs`. `explain.rs`: no new line; the text of a plan changes because the
  plan does.
- The binder, the order of refusals, every error and its span, the numbering of
  parameters. A subquery's number can go (section 10); none is added.
- What a statement that runs today gives, as a set of rows, and with an `ORDER BY` in
  its order (section 17).
- The reference: nothing here runs where `Choices::scanned()` is set.
- The estimate's numbers. Two things are costed that were not (sections 13 and 15).
- An `UPDATE`'s and a `DELETE`'s own `WHERE` and tail. Their subqueries are blocks and
  take every rule.
- `tables`, `collections`, `magoi`, `sqlparse`, the stored formats.

## 3. Where the rules stand

```text
bind half  ->  Block
                 |
              the pass            sections 12, 13 (the joins), 6, 10, 7, 8, in that order
                 |
              finish              each subquery: section 9 by its holder, then its own
                 |                read half, pass included
              the read            stage 1's rewrite, with section 14; the loops, with
                 |                section 15
               Node
```

- **A block's pass** (`block::pass`, which does nothing today) runs the rules of one
  block, in this order: `LEFT` joins dropped (12); outer joins made inner (13);
  aggregates merged (6); subqueries the same given one number (10); `DISTINCT` proved
  away (7); sort keys dropped (8). The joins go first, since the facts the others read
  are of the block as it then is; `DISTINCT` before the sort keys, since a `DISTINCT`'s
  rows come in an order of their own. Where section 8 dropped a key, section 12 runs
  once more: a sort key may have been all that read a table.
- **A compound's pass**, new, in `read_compound` before its arms are read: section 11.
  Each arm's own pass runs when the arm is read, and the arm is then marked `by_row_id`
  again by `union::kept`'s rule: one source, no grouping, no `DISTINCT`.
- **A subquery's holder** is known where `finish_all` takes the blocks of the first
  subquery of a number, beside `existing`. Section 9's edits are made there, before the
  subquery's read half is called, so that every copy of the number takes the one plan
  and a row subquery's columns still share theirs.
- **Sections 14 and 15 are the read half's**: the first is a scope of stage 1's rewrite,
  the second a choice the estimate makes.
- **A write's expressions** go through `finish_exprs`, so their subqueries take section
  9 and their blocks every rule.

**The switch.** `Rewrites` gains `Conditions`: stage 1's rewrites alone, a plan as it
was before this stage. `Choices::proofs()` is true where `rewrites` is `On` and the
statement is not the reference; `Choices::rewrites()` is true for `On` and
`Conditions`. Every rule of this plan asks `proofs()`. So a test can hold a statement
with the proofs against the same one with stage 1 alone, read by the same index, and a
deliberate break can be told from stage 1's.

**Under a test's choices.** `LoopOrder::Given` and `Choices::lengths` name the sources
by their places as written. Under either, no source is dropped (section 12), and the
layout is the one written unless only the second allows the order given (section 15).
An outer join made inner allows every order it allowed before, so it is made all the
same.

**Each rule notes itself** (`exec::note::fired`), as stage 1's do.

## 4. Two tests of an expression

**`Bound::alike(&self, other: &Bound) -> bool`**: stage 1's `same` (everything but
spans), and besides:

- **a comparison and its mirror**: `a = b` and `b = a`, `a <> b` and `b <> a`, `a < b`
  and `b > a`, `a <= b` and `b >= a`, by the same `By`. For `=` and `<>` the operands
  are paired straight where the two left operands are of one form (and, for a column, a
  constant or a captured value, equal), crossed otherwise: one pairing is tried, never
  both, so the loop does not branch. Nothing else commutes: an `AND`'s operands stay in
  the order written, since it stops when decided.
- **two subqueries**, where they stand in the same form (`Scalar`, `Exists`,
  `InSubquery`, `Quantified`, and the row forms' `InSubquery` and `Quantified`), with
  the same `By`, operator and quantifier, the same captures (a column's position, a
  captured value's number, an alias's value alike), and blocks that are alike.
- **two blocks** (`Block::alike`, `Blocks::alike`): the same sources (a table of the
  partition or a system table, equal with its alias; a subquery in `FROM` is alike
  nothing), `starts` and `joined`; conjuncts pairwise alike with the same `on`; items
  alike with the same types; the same `distinct`; keys, aggregates and `HAVING` alike;
  sort keys alike with their collations and directions; the same window and
  `by_row_id`. A compound: arms pairwise, `once`, `by`, sort keys and window.

It is a loop over lists of pairs of its own, of expressions and of blocks, and does not
recurse. It may say two expressions that are the same are not; it never says two that
are not are. `same` is not changed, and stage 1's rules keep calling it: an `OR`'s
factor, a copy a scope already holds and `kept_out` see what they saw (`conditions`
asserts that `a = b` is not the same as `b = a`, and that a subquery is the same as
nothing).

**`Bound::refuses(&self, null: &dyn Fn(usize) -> bool) -> bool`**: whether it is never
TRUE for a row in which every column `null` names is NULL. A loop of its own, by form,
giving each node one of three answers: **NULL** (it is NULL for such a row, or raises
an error), **not TRUE**, **unknown**.

| Form | Answer |
| --- | --- |
| A column `null` names | NULL |
| Unary `-`, arithmetic, `CAST`, a call but `coalesce` and `nullif`: an operand NULL | NULL |
| A comparison, either operand NULL | NULL |
| `x BETWEEN l AND h`, negated or not, `x` NULL; not negated, `l` or `h` NULL | NULL; not TRUE |
| `x IN (list)`, `x` NULL, and the list not empty or the `IN` not negated | not TRUE |
| `x LIKE p`, negated or not, `x` or a pattern read for each row NULL | NULL |
| `x IS NOT NULL`, `x` NULL; `x IS TRUE`, `x` not TRUE; `x IS FALSE`, `x` NULL | not TRUE |
| `NOT x`, `x` NULL | NULL |
| `AND`, an operand NULL or not TRUE | not TRUE |
| `OR`, every operand NULL or not TRUE | not TRUE |
| `x IN (subquery)` not negated, `x op ANY (subquery)`: `x` NULL | not TRUE |
| Anything else: a constant, `IS NULL`, `coalesce`, `NOT IN (subquery)`, `ALL`, a subquery that captures the column, a row form | unknown |

It refuses where the answer is NULL or not TRUE. Raising an error counts as not TRUE:
a statement that fails today may run (section 17). The table is read from the guide's
section 5 and the rules file; step 1 reads `expr/eval.rs` for each line and reports
the table as built.

## 5. What is known of a block

`known.rs` keeps what it has. `Row` (a block's row before its items) is from now on of
the rows **the block keeps**, those its scope's conjuncts make TRUE, and gains:

- **Refused NULLs.** A column is never NULL where its schema says so and no outer join
  fills its source (stage 2's), or where a conjunct of the block's scope refuses the
  NULLs of that one column.
- **Fixed columns**, each with the collation it is fixed in: a column `c` of a
  conjunct `c = k` of the block's scope, `k` a constant that is not NULL or a captured
  value, compared as two values of one type (`By::Index`); and a column a class of the
  scope's equalities joins to a fixed one, in the class's collation.
- **Equal columns**: the classes of the block's scope, as stage 1 makes them
  (`conditions::inferred`, called in a form that notes no rule).
- **Pinned sources**, for a set `S` of columns with their collations. A source `T` is
  pinned where one of its unique sets has every column, in the set's collation,
  - in `S`, or fixed, or
  - equal by a class of the block's scope to a column of a source pinned already, or
  - for a `T` an outer join fills: held by a conjunct `T.c = e` of an `ON` inside only
    groups `T` is a member of, `e` reading no column of a source that is not pinned
    already and none of `T`.

  It is a loop that pins sources until none is added. `key(block, S)` is whether every
  source is pinned. Why: with `S`'s values given, the first source pinned has one row
  at most; each later one is held, column by column of a unique set, to values that
  are then given; a filled source that matches nothing gives its one row of NULLs.
- **`Row::unique`** for several sources: each unique set of each source that is a key,
  and stage 2's set (every source's first, joined) where every source has one.
- **`Row::single`**: one row at most reaches the grouping or the tail: `key(block, {})`,
  every source pinned by fixed columns alone. Stage 2 had this for one source, as
  `Known::one_row`'s third line, which now reads `single` and so holds for a join.

`Known` (a block's result rows) follows: a result column never NULL through a refused
NULL; a plain block's unique sets from `Row::unique`; and **the order of a `SELECT
DISTINCT`'s rows**, its result columns from the first, each in its `distinct`
collation, as the executor's map gives them (`exec/group.rs`, `Tail::Distinct`). For a
`SELECT DISTINCT` over a grouping that is the order, not the keys'.

The facts stay read from the schema and the block's shape: no row, no length. Each is
held as stage 2's are, by `support::check_known` against the rows the reference gives,
in every oracle and in the new one (section 19), which is the first whose tables have
a key.

## 6. An aggregate written twice

Two aggregates of a block are one where the function, `DISTINCT` inside and collation
are equal and the arguments alike (or both `count(*)`). The second and later go from
`Group::aggregates`, and every position after the source's columns is put through
`Bound::moved` in the items, the `HAVING` and the sort keys.

**The shown row stays.** `Group::shown` is settled by the binder from the aggregates as
written: the one `min` or `max` if exactly one was written, the same one written twice
counting twice. The rule keeps its answer and moves its place. So `SELECT min(a),
min(a), name` computes one `min` and still shows each group's first row.

```text
SELECT age, count(*), count(*) FROM users GROUP BY age HAVING count(*) > 1

today        aggregates: count(*), count(*), count(*)
with this    aggregates: count(*)
```

## 7. A `DISTINCT` proved away

A block's `distinct` is cleared where its result rows differ already:

- **no grouping**: the items that are bare columns, each with the collation the
  `DISTINCT` compares it by, are a key (`known::key`); or `Row::single`;
- **a grouping with a `GROUP BY`**: every key is a bare column and an item, compared by
  the `DISTINCT` in the key's collation (stage 2's unique set of a grouping);
- **a grouping with no `GROUP BY`**: always, since it gives one row.

A TEXT item's collation under `DISTINCT` is its sort key's (written, else the column's
own): one written apart from the column's own is no proof.

What follows is not small. The block is then a plain query: the tail reaches the read
(`order::access`, an index read in its order beside a `LIMIT`), the read may stop
early, the items are made for the window's rows alone, and the rows come as a plain
query's, not in the order of the result's columns (section 17). An arm of a compound is
marked `by_row_id` again (section 3).

## 8. Sort keys that order nothing

In this order, on a block's `order`:

1. **One row.** `Row::single`, or a grouping with no `GROUP BY`: every key goes.
2. **A fixed column.** A key that is a bare column fixed in the key's collation goes.
   (Beside a `LIMIT`, `order::access` does this today for the columns of the index
   read; this is for any block.)
3. **A key again.** A key alike an earlier key, in its collation, goes; so does a key
   that is a bare column of the class of an earlier key's column, in the class's
   collation. Its direction does not matter.
4. **Past a key.** Where the keys so far, bare columns each in its column's own
   collation, are a key of the block's rows, every later key goes. Under a grouping
   the keys so far are held against the grouping's keys instead: where each key of the
   `GROUP BY` is alike one of them in its collation, the later ones go.
5. **The order the rows come in.** Where the keys left are, in order and ascending,
   alike the first keys of the `GROUP BY` (a constant key passed over), each in its
   key's collation, and the block is no `SELECT DISTINCT`: all go. The same for a
   `SELECT DISTINCT` (after section 7 has left it one) against its first items in its
   `distinct` collations.

Rules 1 to 4 drop keys by which no two rows differ, so a stable sort gives the
sequence it gave. Rule 5 drops a sort of rows that come sorted.

**The rows still come as the sort took them.** Where a block of one source had keys and
has none left, and neither groups nor is a `SELECT DISTINCT`, it is marked `by_row_id`:
its read is in row id order, the order the sort read its rows in and left its ties in.
A join's rows come in the loops' order with or without the sort.

Descending keys that are the whole of the `GROUP BY` would be the groups read
backwards; that is a field of `Group` and a line of the executor, and is left (section
22).

```text
SELECT age, count(*) FROM users GROUP BY age ORDER BY age

today        sort age                   with this    group by age
               group by age                            aggregates: count(*)
                 aggregates: count(*)                  scan users
                 scan users
```

## 9. What a subquery's holder does not read

Applied to a subquery's blocks where `finish_all` takes them, before its read half:

| Holder | Its window | Goes |
| --- | --- | --- |
| `EXISTS` | none, or an offset of 0 | the sort keys; `distinct`; a compound's plain `UNION`s (`once` 0, `by` empty) |
| `EXISTS` | an offset above 0 | the sort keys |
| `IN`, `NOT IN`, `ANY`, `ALL`, of a value or of a row | none | the sort keys; `distinct`; a compound's plain `UNION`s |
| A scalar subquery | none | the sort keys |
| `FROM` | none | the sort keys, where the block around it has several sources or sort keys of its own, and neither groups nor is a `SELECT DISTINCT` (assumption 4) |
| Any, with a window not named above | | nothing |

Why: whether a row exists does not depend on the rows' order nor on which are equal,
and with an offset it depends on their count, which a `DISTINCT` changes. A set, a
least and a greatest are the same of rows given twice. A scalar subquery of two rows
is an error whatever their order. A window beside the keys makes the order decide the
rows. A subquery in `FROM` gives its rows to a block, and a group's shown row, a REAL
`sum` and the row a `DISTINCT` keeps follow the order they arrive in: under a grouping
or a `DISTINCT` its keys stay, so that the rule changes a sequence and never a value.

For a compound the same is done to its own sort keys, and with its plain `UNION`s gone
`existing` leaves out its arms' items, as it does today for a chain of `UNION ALL`:
`remaining_work.md`'s "`EXISTS` over a plain `UNION` not making its items". A block
under `EXISTS` whose `DISTINCT` went loses its items the same way, and then stops at
its first row, where today it reads every row.

A column of a row subquery (`RowForm::Element`) is left as written: its plan is shared
through an `Arc`, and it is one row at most.

**`EXISTS`'s keys go before its read**, where stage 2 left them until after it so that
no plan changed (`docs/sql-planner-form-plan.md`, step 4). Such a subquery's read
then asks nothing of its ids, where it was `ids: sorted`, and with a `LIMIT` no index is
read for the order. `block::an_exists_sort_keys_still_shape_its_read` is rewritten to say so.

## 10. A subquery written twice

Among the subqueries a block holds in its expressions (the roots `finish` walks), two
that are uncorrelated and alike (section 4) are given the first one's number. They
are then copies as an alias's are: `finish_all` reads the first of a number and gives
the others its plan, and the executor keeps an uncorrelated subquery's result by its
number, so it is run once.

```text
WHERE age > (SELECT min(total) FROM orders) AND id > (SELECT min(total) FROM orders)

today        subquery 1 and subquery 0, each run at most once
with this    subquery 0, run at most once; its second naming its number alone
```

The same form and the same `By` are part of being alike because the executor keeps one
result a number, in the form's kind: a set is held in its comparison's order. An error
raised inside the subquery carries the spans of the first.

Correlated ones are left: each is run for each row whatever its number (section 22).

## 11. A `UNION` proved a `UNION ALL`

In the compound's pass, for `once` above 0. Counting back from the last arm given
once: that arm leaves the set where

- **its own rows differ**: its `Known` has a unique set whose columns the compound
  compares by the same collations (`by`), or it gives one row at most; and
- **it shares no row with any arm before it**: for each, some result column `c` in
  which the two cannot be equal by `by[c]`.

`once` is lowered past each such arm, and stops at the first that fails; at 0, `by` is
emptied. Two arms cannot be equal in column `c` where each one's item is

- a constant that is not NULL, or
- a bare column, with the conditions of constants of its block's scope on it (`=`,
  `<`, `<=`, `>`, `>=`, `BETWEEN`, `IN` of constants, each compared in `by[c]`'s
  collation),

and the two sets of values, a point or the meet of the bounds, do not meet, by
`Collations::compare`. A column with no such condition has every value.

```text
SELECT 'u', id FROM users UNION SELECT 'o', id FROM orders
SELECT id FROM users WHERE id < 2 UNION SELECT id FROM users WHERE id >= 2

today        union, arms 1 to 2 given once
with this    union                              (no row is held to be compared)
```

The rows and their sequence are those of today: the first met of equal rows was the
one given, and no two are equal.

## 12. An outer join whose table gives nothing

A source `T` joined by `LEFT JOIN` is dropped from its block where

- **nothing reads it**: no column of `T` is read by an item, a conjunct of the `WHERE`
  or of another source's `ON`, a key of the grouping, an aggregate's argument, the
  `HAVING` or a sort key (`Bound::columns`, which counts a subquery's captures); and
- **it gives one row for each row around it**: `T` is pinned by the conjuncts of its
  own `ON` alone, every other source taken as given: a unique set of `T` has each
  column held by a conjunct `T.c = e` of that `ON`, in the column's own collation, `e`
  reading no column of `T` (section 5's third line).

Then each row of the rest has exactly one joined row, with `T`'s row or its NULLs, and
nothing looks at which. What is done:

- `T` leaves `sources`, `starts` and `joined`, and its `ON`'s conjuncts leave the
  list, a subquery in them with them, unread;
- every position after `T`'s columns is put through `Bound::moved`, in the items, the
  conjuncts, the grouping, the `HAVING` and the sort keys, an aggregate's place among
  them; each conjunct's `on` and `reads` are made again;
- repeated until no source goes; a block left with one source is read as a query of
  one source. Where it has no sort key, and neither groups nor is a `SELECT DISTINCT`,
  it is marked `by_row_id`: the loops read their first table in row id order. With
  sort keys it is not marked, so that an index can be read in its order beside a
  `LIMIT`, as for any query of one source.

`T` may be a subquery in `FROM`, whose `Known` gives its unique sets: `LEFT JOIN
(SELECT user_id, count(*) n FROM orders GROUP BY user_id) c ON c.user_id = u.id` with
no column of `c` asked for never runs the subquery.

Not dropped: under a test's order or lengths (section 3); a `RIGHT` join's group; a
table whose duplicates would not show for another reason (a `SELECT DISTINCT` around
it, an `EXISTS`): section 22.

## 13. An outer join made an inner one

An outer join's group `g` is given up, its `joined` made `Inner`, where a conjunct of
the block's scope reads a member of `g` and refuses the NULLs of every column of its
members (`Bound::refuses`): a row the group filled is kept by nothing. Repeated until
none changes: `a LEFT JOIN b ON .. LEFT JOIN c ON c.x = b.x WHERE c.y = 1` makes `c`
inner by the `WHERE`, and then `b` by `c`'s `ON`, which is by then of the block's
scope.

`Layout::of` then puts the join's table in a run with its neighbours, so the planner
orders it with them, and `places` puts each conjunct at a table where it waited for
the group. Both are what an inner join written so gets today.

**No condition that can fail is evaluated on more rows than the reference evaluates it
on.** As an outer join's, a conjunct that waits
for the group is evaluated on rows every conjunct of the `ON` made TRUE, and one of the
`ON` that reads only tables outside the group once for each outer row that reached it.
As an inner join's, each would be evaluated at its table, for every row read there. So
each conjunct that can fail (`Bound::fails`) and

- waited for `g`, or
- is of `g`'s `ON` and reads none of its members,

is given `waits`: the members of `g` and every source the `ON`'s conjuncts read.
`places` puts a conjunct at the latest of the sources it reads and waits for; it is
then a joining conjunct there, after the `ON`'s in the list's order. The estimate
weighs it at that place. A conjunct that cannot fail is free, and is the one an index
answers: `o.total > 15` in the opening is `orders`' own filter.

`waits` is carried through stage 1's rules: a factor taken out of an `OR` has its
`OR`'s.

**The estimate** costs the table as one of a run, where it cost the group after the
runs before it, with the rule that a group gives no fewer rows than reached it gone
for this join. That moves orders of loops. Step 6 lists every join plan of the suite
that moved, as stage 1's step 6 did, and that is its gate.

Left: a refusal by a conjunct inside another group (the join nested in a `RIGHT`
join's group); a conjunct that can fail read as its table's own (section 22).

## 14. The `WHERE` in an outer join's `ON`

Stage 1 gave each group's `ON` a scope that sees nothing of the `WHERE`
(`docs/sql-conditions-plan.md`, section 8, "What a scope sees"). Here a group's scope
is **lent** conditions of the block's scope:

- a condition of constants (stage 1's forms), of the block's scope,
- on a column of a source that is a member of no group and that every order the
  layout allows reads before every member of the group,
- for a scope of exactly one group.

Such a condition is evaluated at its source, before the group is entered, so every
row that reaches the group makes it TRUE. A copy of it through an equality of the
`ON` refuses no row of the group that the `ON` matched for a row that reached it, and
the fills are what they were. The copy is a conjunct of the `ON` (its `on` the
equality's, as stage 1's group inferences are), of the lent condition's family, so
the estimate counts it once. Nothing is inferred back onto the lent condition's
source that is not dropped as today (a conjunct that stands before the group is in no
fill).

```text
SELECT * FROM users u LEFT JOIN orders o ON o.user_id = u.id WHERE u.id = 2

today        hold orders AS o                 with this    hold orders AS o
               joining: o.user_id = u.id                     index orders_user: user_id = 2
                                                             joining: o.user_id = u.id
```

It asks `proofs()`, not `rewrites()`: under `Rewrites::Conditions` a plan is stage
1's.

## 15. A table moved across a `LEFT` join

`(a LEFT JOIN b ON p) JOIN c ON q` gives the rows of `(a JOIN c ON q) LEFT JOIN b ON
p` where `q` reads no column of `b`: the inner join keeps or multiplies a row of `a`
whatever `b` gave it. Read the second way, `c` can be the first table, or cut `a`'s
rows before `b` is looked up for each; it can also multiply them first. So it is a
choice, made by the estimate.

`join::read` makes a second `Layout` beside the one written: each table of a run
written after a `LEFT` join's table is put in the run before it, where

- it is joined by `JOIN` or a comma (a `CROSS JOIN` fixes its place, as today), and
- no conjunct of its own `ON` reads the `LEFT` join's table, and
- no `RIGHT` join is written in the block (`Layout::inside` reads the order written
  for one).

Conjuncts of the `WHERE` that read both wait for the group in either layout. The
sources, their positions and every expression are as written: a `Layout`'s segments
are reordered, nothing else. Where the second layout differs, `Problem` is made for
each, each one's best order costed, and the cheaper taken, the written one of equal
costs. With `LoopOrder::Written` the layout is the written one; with an order given,
the first of the two that allows it.

Step 7 lists every join plan of the suite that moved, and that is its gate. It is the
last rule built and rests on nothing after it: left out, sections 12 to 14 stand.

## 16. Writes

An `UPDATE`'s and a `DELETE`'s own `WHERE`, sort keys and window are not a block, and
are read as today. A subquery in any expression of a write, and an `INSERT`'s query,
are blocks: every rule applies. An `INSERT` from a query whose `DISTINCT` is proved
away inserts the same rows in another order, so they take other ids (section 17).

## 17. What a statement gives

- **Its rows are the reference's**, as a set with each row as often, wherever the
  reference runs without an error; and for an order of loops the reference cannot
  have (sections 12, 13 and 15), wherever both run, for a statement whose rows do not
  rest on their order. One that groups, is a `SELECT DISTINCT` or sums REALs over a
  join gives values that follow the loops, as it does today when the planner chooses
  another order (`docs/client/sql.md`, section 4, "The rows come in the loops'
  order").
- **A statement runs wherever its reference runs**, for the reference's order of
  loops, which is what the oracles hold. Each rule evaluates, for any row, no operand
  that can fail and that the reference does not evaluate: sections 6 to 12 only take
  evaluations away, and section 13 holds back each conjunct that can fail. A new order
  of loops (sections 13 and 15) evaluates other rows, as any change of the order does
  today.
- **A statement that fails today may run**: a sort key, an item under a `DISTINCT`, an
  `ON` of a dropped join or a subquery in it is no longer evaluated.
- **The sequence**, rule by rule:

| Rule | The sequence |
| --- | --- |
| An aggregate merged (6); sort keys dropped (8); a subquery's keys, `DISTINCT` and `UNION` under a holder but `FROM` (9); two subqueries one (10); `UNION` made `UNION ALL` (11); the `WHERE` in an `ON` (14) | The same |
| A `LEFT` join dropped (12) | The same where one source is left, but beside sort keys and a `LIMIT`, where it is a plain query's (an index read in its order, any of the rows that tie at the window's edge); with several left, the loops', chosen again |
| A `DISTINCT` proved away (7) | A plain query's: with no `ORDER BY`, the read's order, not the result's columns'; with one, ties as they were read; a `LIMIT` with no `ORDER BY` takes the rows of lowest id, not the first in the columns' order |
| A sorted subquery in `FROM` (9) | Ties of the sort around it, and the rows a join holds it in, no longer in the subquery's order; no value changes, since it is not done under a grouping or a `DISTINCT` |
| An outer join made inner (13); a table moved (15) | The loops' order, which the planner may now choose otherwise |

  With an `ORDER BY` whose keys leave no tie, every statement gives the sequence it
  gives today.
- **The text of an `EXPLAIN` changes** for every statement a rule fires on.

The guide promises none of the orders in the last three rows (`docs/client/sql.md`,
section 4: "no order is promised", "rows that tie in every key come in no promised
order", "the order is the planner's"). It also says what this build does, and those
lines are rewritten (section 20).

## 18. The stack

Every rule is a loop over lists of its own. `alike` pushes pairs of blocks to a list
and does not recurse into a subquery. `known::of` recurses once a level of subqueries
in `FROM`, as it does today, and the pass now calls it in the planner, under every
level of subqueries: `pass` is `#[inline(never)]`, holds little, and each rule is a
function of its own, so that `read_block`'s frame does not grow. A source dropped
moves expressions in place and clones none.

`depth` gains: 127 aggregates the same in a chain; an alias of the tallest item as a
`DISTINCT`'s item and as a sort key of a block whose keys go; two of the tallest
uncorrelated subqueries the same, alone and innermost of 16; an `EXISTS` of a
`DISTINCT` and of a plain `UNION` nested 16 deep; a `LEFT` join dropped whose `ON` is
the tallest chain, and one made inner under the tallest `WHERE`; a `UNION` of 2,000
arms each of another constant. Every step that touches the planner measures on 448
KiB, 10 runs of 10, and stops if a shape that passes today fails.

## 19. Tests

**An oracle of its own**, `proof_oracle` (`PROOF_ORACLE_SEED`, `PROOF_ORACLE_N`), on
tables of its own: a table with an INTEGER primary key, a NOT NULL TEXT column in
`nocase` with a unique index, a unique index on a nullable column, a unique index of
two NOT NULL columns, and columns with no index; a second table whose key is the
first's; a third with no key. It draws each rule's shape and beside it the shapes that
must not fire: the nullable unique column, the other collation, the table read by one
more expression, the `ON` that holds half a key, the conjunct that does not refuse a
NULL, the arms that meet in one value, the subquery correlated or of another `By`.
Each statement is run three ways: the reference; `Rewrites::Conditions`; and
`Rewrites::On` at the factors and reads the other oracles use.

- The rows of the three are one set, each row as often; for a statement whose values
  rest on the order of a join's loops (a grouping's shown column, a REAL `sum`, a
  `DISTINCT`'s kept row), where a rule changed the loops, the columns that do not.
- Where no rule of section 17's last three rows fired, `On` gives `Conditions`'
  sequence.
- Where one fired: with no window the set is enough; with a window, each row given is
  one of the rows of the statement without its window, the count is the window's, and
  the rows are in the order of the statement's sort keys.
- With the order of loops the reference has, `On` fails only where the reference
  fails; with an order chosen that it could not have, the rows are held wherever both
  run.
- Each rule's count (`note::rules`) is asserted above zero, and each shape that must
  not fire is asserted to have fired nothing.
- `check_known` on every statement, and `Facts::require` for every fact: never NULL,
  unique, one row and the order, with the new lines of section 5 each asserted of a
  statement.

**The oracles there are.** Each plans with `Rewrites::On`, so the rules that need no
key fire on them: aggregates merged and the sort by a grouping's keys in
`group_oracle`, a fixed sort key in `order_oracle`, a subquery's keys in `sub_oracle`,
outer joins made inner in `join_oracle`. Where a rule of the last three rows of
section 17 fired, each compares as `proof_oracle` does. `join_oracle` gains a fifth
check: the statement as the planner chooses it, proofs on, against the reference in
the order written, as sets, wherever both run, for a statement whose rows do not rest
on their order (as its third check has it). Its generator learns the second layout,
so that it gives orders only that one allows.

**By hand** (`src/sql/tests/proofs.rs`): `alike` over each form, mirrored and not, and
over subqueries and blocks, against `same`; `refuses`, each line of section 4's table
against the evaluator on a row of NULLs; each line of section 5 in `known`; each rule
by its plan's text and by `exec::note`'s counts of rows read and subqueries run, with
the shape beside it that must not fire; `min(a), min(a), name`'s shown row; an arm
marked again; a source dropped at each place among three, its positions moved, under
a grouping and with a subquery that captures a later source; `waits`, by a conjunct
that divides by a column of the group, run on rows where the division fails only for
rows the `ON` refuses; a lent condition, and the three it is not lent for; the second
layout chosen and not, by `note::estimates`.

**Against SQLite**: `sub_sqlite` and `outer` gain statements of sections 7, 9, 12 and
13 with the rows SQLite 3.50.4 gave, as sets.

**Script files**, in the folders there are (assumption 18): each rule's statements and
their rows in `select/` (its `distinct`, `order-by`, `group-by`, `aggregates` and
`union` files), `joins/` and `subqueries/`; each rule's plan pinned in
`sqltests/explain/`, the files there pinned again where a rule fires on them.

**Edited expectations.** Unlike stages 1 and 2, plans change. Each step lists the
tests whose expected plan or sequence it edited, with the rule that moved each; an
edit no rule accounts for stops the step.

**Deliberate breaks**, each made, seen to fail a named test, and put back (step 8):

| Break | Fails |
| --- | --- |
| A unique index with a nullable column counted in `key` | `known`; `proof_oracle` |
| A filled source pinned by the `WHERE` of another collation | `known`; `proof_oracle` |
| `refuses` answers NULL for `x IS NULL` | `proofs`; `proof_oracle`; `join_oracle` |
| `refuses` answers not TRUE for `NOT IN ()` | `proofs` |
| `alike` pairs `a < b` with `b < a` | `proofs` |
| Two subqueries of another `By` given one number | `proofs`; `proof_oracle` |
| A correlated subquery given another's number | `proofs`; `sub_oracle` |
| `shown` made again after aggregates are merged | `proofs`; `group_oracle` |
| A `DISTINCT` cleared by a `LIMIT 1`'s one row | `proofs`; `proof_oracle` |
| A `DISTINCT` cleared for a set in another collation | `proof_oracle` |
| A sort key dropped for a column fixed in another collation | `proofs`; `proof_oracle` |
| The sort dropped for a grouping's second key | `proofs`; `group_oracle` |
| A block whose keys all went not marked `by_row_id` | `proofs`, at a factor that reads by id |
| A scalar subquery's `DISTINCT` dropped | `proofs`; `sub_oracle` |
| A subquery's keys dropped beside its `LIMIT` | `proofs`; `sub_oracle` |
| An `EXISTS`'s `DISTINCT` dropped beside an `OFFSET 1` | `proofs` |
| `once` lowered past an arm that shares a row | `proofs`; `union_oracle` |
| `once` lowered past an arm with equal rows of its own | `proofs`; `proof_oracle` |
| An arm not marked again after its `DISTINCT` went | `union`, the row kept at three factors |
| A `LEFT` join dropped whose `ON` holds half a key | `proofs`; `proof_oracle` |
| A `LEFT` join dropped whose table a sort key reads | `proofs` |
| A source dropped and an aggregate's position not moved | `proofs`; `proof_oracle` |
| An outer join made inner by a conjunct inside another group | `proofs`; `join_oracle` |
| `waits` not given to a conjunct that can fail | `proofs`; `join_oracle`, a plan failing where the reference runs |
| A condition lent from a source read after the group | `proofs`; `join_oracle` |
| A table moved whose `ON` reads the `LEFT` join's table | `proofs`; `join_oracle` |

## 20. Documentation

- **`docs/client/sql.md`**: section 4, "The order of the rows" (a `SELECT DISTINCT`
  proved to give rows that differ is a plain query); the aggregate queries' tail (a
  sort by the keys is not made); "`SELECT DISTINCT`" (its order "in this build", "every
  select item is made for every row", and what it reads); the joins ("no table crosses
  an outer join", an outer join the `WHERE` refuses the NULLs of, a `LEFT` join
  dropped, where an `ON`'s conjunct that can fail is evaluated); subqueries (how often
  one runs: two the same once; `EXISTS`'s `DISTINCT`, "grouping, `HAVING`, `DISTINCT`
  and window are as written"; a subquery in `FROM`'s `ORDER BY`); compounds (a `UNION`
  that holds no row); "Reading through an index" ("an aggregate query and a `SELECT
  DISTINCT` give the same rows in the same order through an index as by a scan");
  section 5.6 and the table of what a `SELECT DISTINCT` evaluates; the list of what is
  not there (a `UNION` proved a `UNION ALL`, an outer join made an inner one, a
  `DISTINCT` proved away); the lines of an `EXPLAIN` where an example's plan moved.
  Each new claim is run as `.claude/rules/client-guide.md` says.
- **`.claude/rules/sql.md`**: this plan among its plans and its paths; a line for
  `plan/proofs.rs`; the lines of `plan/known.rs`, `plan/block.rs`, `plan/join.rs`,
  `plan/choose.rs`, `plan/conditions.rs`, `plan.rs` (`Rewrites`) and `expr.rs`
  (`alike`, `refuses`); the tests; "Adding a form of expression" (its arms in `alike`
  and `refuses`); "Adding an aggregate" (whether two of it merge); the stack.
- **`.claude/rules/client-guide.md`**: the rules of this plan among the changes that
  update `sql.md`.
- **`AGENTS.md`**: the plan in the line for `.claude/rules/sql.md`, and out of "Plans
  not built yet".
- **`docs/remaining_work.md`**: its opening and section 1; section 8's stage 3 and each
  point it names, built or left; "The planner's form", the facts left by stage 2;
  section 5's entries that name these rewrites.

## 21. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo
fmt`. No step makes a commit. Each step that touches the planner measures `depth` on
448 KiB, 10 runs of 10.

1. **The switch and the two tests.** `Rewrites::Conditions`, `Choices::proofs()`;
   `pass` given `Cx`, still doing nothing; `Bound::alike`, `Block::alike`,
   `Bound::refuses`; `note::Rule`'s new values.
   - Tests: `proofs`, for section 4's two.
   - Done when: the checks pass, no expectation was edited, and section 4's table is
     reported as `eval.rs` has it.
2. **The facts.** Section 5; `proof_oracle`'s tables and generator, running the
   reference and `check_known` alone.
   - Tests: `known`'s new lines; `proof_oracle`.
   - Done when: the checks pass, no plan changed, and each new fact was asserted of a
     statement.
3. **A block's tail.** Sections 6, 7 and 8; the oracles' comparison where a rule of
   section 17's last rows fired; the guide's lines on a `DISTINCT`'s order.
   - Tests: `proofs`; `proof_oracle` with `On`; `group_oracle`, `order_oracle`.
   - Done when: the checks pass, and every edited expectation is listed with its rule.
4. **Subqueries.** Sections 9 and 10; `existing`'s keys.
   - Tests: `proofs`; `sub_oracle`; `block`'s `EXISTS` test rewritten.
   - Done when: as step 3, and the subqueries run are counted by `exec::note` where a
     test counts them.
5. **Compounds.** Section 11; the arms marked again.
   - Tests: `proofs`; `union_oracle`; `union`'s row kept.
   - Done when: as step 3.
6. **Outer joins.** Sections 12, 13 and 14; `Conjunct::waits`; `join_oracle`'s fifth
   check.
   - Tests: `proofs`; `join_oracle`; `outer`.
   - Done when: as step 3. **Gate:** every join plan of the suite whose order of
     loops or reads moved, with what moved it, for you to keep or to change the rule.
7. **A table moved across a `LEFT` join.** Section 15.
   - Tests: `proofs`; `join_oracle` with orders of the second layout; `join_order`.
   - Done when: as step 3. **Gate:** as step 6's, for the second layout.
8. **The stack and the deliberate breaks.** Section 18's shapes; every break of
   section 19.
   - Done when: `depth` passes on the 1 MiB it runs on and on 448 KiB, 10 runs of 10,
     every shape that passes today; every break was made and put back, each file then
     compared with a copy made before.
9. **The guide, the rules files and the tidy-up.** Section 20.

Steps 3, 4 and 5 rest on steps 1 and 2 and not on each other. Step 6 rests on steps 1
and 2. Step 7 rests on step 6 for `waits` and the fifth check, and can be left out.

## 22. Later, and not part of this plan

Of what `docs/remaining_work.md`, section 8, gives stage 3:

- **An alias named twice evaluated once**, and any expression written twice. A value
  kept for a row must be made only when it is first asked for, or `x <> 0 AND n = 2`,
  `n` an alias of `10 / x`, fails where it runs today; so it is a place in the row, a
  rule for when it is emptied, a form of `Bound` and an arm of the evaluator. A plan
  of its own (assumption 9).
- **A correlated subquery written twice**, which is "A correlated subquery's result
  kept by its captured values" (`docs/remaining_work.md`, "Subqueries"): with it, two
  that are alike can share a number as the uncorrelated do.

And what this plan's own rules stop short of:

- **A grouping's rows read backwards** for `ORDER BY` of all its keys descending: a
  field of `Group` and a line of the executor. With stage 7.
- **A `RIGHT` join's group** dropped, lent to past one group, or crossed by a table;
  **an outer join made inner by a conjunct inside another group**.
- **A join dropped where its duplicates do not show**: under a `SELECT DISTINCT`, an
  `EXISTS` or an `IN`; and an inner join dropped, which needs a foreign key the schema
  does not have.
- **A conjunct that can fail read as its table's own** after its join is made inner:
  `WHERE o.total IN (SELECT ...)` is then a joining conjunct, and makes no read.
- **A proof across collations**: a value equal in `binary` is equal in every
  collation, and a set unique in `nocase` is unique in `binary`. Stage 1 left the same
  (its assumption 10).
- **A subquery in `FROM` alike another**, and two subqueries of two blocks.
- **A column of a row subquery**: its sort keys stay.
- **An `UPDATE`'s and a `DELETE`'s own tail**: a sort key on a fixed column without a
  `LIMIT`.
- **A grouping proved away**: `GROUP BY` of a key, one row a group.
- **An `EXISTS` of an aggregate query with no `GROUP BY` and no `HAVING`**, which is
  TRUE without a read.
- **Stage 1's rules seen by the pass**: a column fixed only once an `OR`'s factor is
  taken out is not fixed here, since that rewrite runs in the read half.
- **The facts' other users**: a `NOT IN` made a join wants both sides never NULL, and
  a subquery made a join a column that is a key: stage 6.

## 23. What I checked

**Read:** `AGENTS.md`; `docs/remaining_work.md`, its opening, section 1's first entries
and section 8 whole; `.claude/rules/sql.md`, whole, and `client-guide.md`;
`docs/sql-planner-form-plan.md`, whole; `docs/sql-conditions-plan.md`, to its section
4, sections 8 to 13, 17 and 18 and its assumptions; `docs/client/sql.md`, the lines on
the order of the rows, the aggregate queries' tail, `SELECT DISTINCT`, the joins, the
same rows as a scan, and section 5.6's first paragraph; in `src/sql/`, whole:
`plan/block.rs`, `plan/known.rs`, `plan/conditions.rs`, `plan/join.rs`, `plan/order.rs`,
`plan/group.rs`, `plan.rs`, `exec/group.rs`, `exec/union.rs`, `exec/order.rs`; in part:
`expr.rs` (`Bound`, `RowForm`, `Subquery`, `parts!`, `columns`, `moved`, `fails`,
`same`), `expr/aggregate.rs` (`Aggregate`, `Ordered`), `expr/bind.rs` (`aggregate`,
`exists`), `plan/union.rs` (`kept`), `exec.rs` (`note`), and the header of
`tests/join_oracle.rs`.

**Run**, 28 November 2026, at `f7a9428`:

- `cargo build --release --bin sql`, then `EXPLAIN` through it on a scratch database:
  `users (id INTEGER PRIMARY KEY, name TEXT, age INTEGER, boss INTEGER)` with an index
  on `age`, `orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, total INTEGER,
  at INTEGER)` with one on `(user_id, at)`, `profiles (user_id INTEGER PRIMARY KEY, bio
  TEXT)`, two or three rows each. Today's lines, as run:
  - `WHERE age = 30 ORDER BY age`: `sort age` over the index's point, `ids: sorted`;
    with `LIMIT 2`, no sort.
  - `GROUP BY age ORDER BY age`: `sort age` over `group by age`.
  - `ORDER BY id, name`: `sort id, name COLLATE binary` over a scan, with `LIMIT 2`
    too. `ORDER BY id LIMIT 2`: `index users_pkey: all`, `ids: index order`.
  - `id IN (SELECT user_id FROM orders ORDER BY at)` and `FROM (SELECT * FROM orders
    ORDER BY at) t`: `sort at` in each subquery. A correlated `EXISTS (... ORDER BY
    o.total)`: no sort line, `ids: sorted`.
  - `SELECT DISTINCT id, name FROM users`: `distinct by name COLLATE binary` over a
    scan; with `ORDER BY id LIMIT 2`, `sort id` over it.
  - `SELECT age, count(*), count(*) ... HAVING count(*) > 1`: `aggregates: count(*),
    count(*), count(*)`.
  - `SELECT 'u', id FROM users UNION SELECT 'o', id FROM orders`, and `id < 2` against
    `id >= 2` of one table: `arms 1 to 2 given once`.
  - `EXISTS (SELECT name FROM users UNION SELECT bio FROM profiles p WHERE p.user_id
    = u.id)`: both arms' `output` lines there. `EXISTS (SELECT DISTINCT o.total ...)`:
    a `distinct` line.
  - The two `(SELECT min(total) FROM orders)`: subquery 0 and subquery 1, each planned.
  - `SELECT age + 1 AS n ... WHERE n > 5 AND n < 100`: `filter: age + 1 > 5 AND age + 1
    < 100`.
  - The three statements of the opening, as written there, and `u LEFT JOIN o ... JOIN profiles p ON
    p.user_id = u.id` (`profiles` held after the fill), `... WHERE u.id = 2` (`orders`
    held with no condition of its own), `orders o RIGHT JOIN users u ... WHERE o.total
    > 15` (a fill, the conjunct `after`).
- SQLite 3.50.4, through Python's `sqlite3`, `EXPLAIN QUERY PLAN` and the rows, on
  `users` and `orders` of four rows:
  - `FROM (SELECT * FROM orders ORDER BY at) t`, alone, with a `WHERE`, with a
    `LIMIT 2`, under `GROUP BY` and under `DISTINCT`: the subquery's sort is made, and
    the rows come in its order (the `LIMIT` takes its first two).
  - The same subquery with `ORDER BY user_id` around it, joined to `users` on either
    side, and joined with a `LIMIT 2`: one sort or none; the subquery's is not made,
    and the join's `LIMIT` takes the rows of lowest id.
  - `id IN (SELECT user_id FROM orders ORDER BY at)`: SQLite makes the sort.
  - `SELECT DISTINCT id, name FROM users LIMIT 2`: a scan and nothing else; the rows
    of lowest id.
  - The sorted subquery under `GROUP BY user_id ORDER BY user_id`, joined to `users`
    under `GROUP BY u.id`, and under `DISTINCT ... ORDER BY`: its sort is not made, and
    the bare column `id` of each group is another row's than with the sort (1 and 2,
    where the subquery alone under `GROUP BY` gave 4 and 3).

Nothing was compiled for this plan but the `sql` binary as it is.

**Not checked:**

- **`expr/eval.rs`**, for section 4's table: that arithmetic, a `CAST` and every call
  but `coalesce` and `nullif` give NULL for a NULL operand is from the rules file
  ("Adding a function") and the guide; that a NULL `LIKE` operand is NULL from the
  rules file's line on `expr/like.rs`; `x IN ()` from its line on `eval.rs`. Step 1
  reads the evaluator.
- **`plan/choose.rs`**, past a search for where it reads `reads`, the segments and the
  groups: that a `Layout` whose segments are reordered by hand costs as section 15
  needs, and that `waits` can be read wherever `reads` is (`weight`, `step`), are
  expectations. `places` was read, and takes its groups and positions from the layout
  given.
- **`exec/join.rs`**: that a conjunct of a step's `joining` is evaluated after the
  step's `filter` and in the list's order is from the rules file and from `steps`.
- **Pinned sources inside a `RIGHT` join's group of several tables** (section 5): the
  argument was made for a `LEFT` join's table. `join_oracle` has no key; step 2's
  `proof_oracle` holds the rule by `check_known`, and it is cut back to `LEFT` joins
  if a case fails.
- **That every collation holds a value equal to itself, and orders its values as one
  line**, which section 11's meet of two sets of values needs; as stage 1 took it.
- **`Table`'s and `Source`'s `==`** as a test of two sources being one table:
  `Source` derives it; `tables::Table` was not read.
- **How the executor keeps a result by its number**: read in `exec/subquery.rs`'s
  header and by a search for `Kept`; that a number no subquery holds any more costs
  nothing was not read.
- **`explain.rs`**: that it writes a number's second naming as the number alone for
  two subqueries that were written apart, as it does for an alias's copies, is from
  the rules file.
- **Every oracle's comparison**: only `join_oracle`'s header was read. What each
  holds a sequence by, and how `order_oracle` holds ties at a `LIMIT`'s edge today,
  are step 3's to read before it changes them.
- **Which tests' expected plans move**: none was run against these rules. Steps 3 to
  7 list them.
- **`plan/write.rs`, `plan/query.rs`, `plan/index.rs`**: not read for this plan.
- **The stack**: nothing was built.
- **The lines "with this plan"**: written by hand from `explain.rs`'s lines as the
  runs above show them.

## Assumptions

**Mine.** None was put to you before the plan was written. Each has its other choice.
SQLite was run for 3 and 4, the two that change what a statement gives. Each was put
to you on 28 November 2026, after the plan was written, question by question, with
its other choice beside it and an example of both: 1 first, then 2 to 4, then the
rest four at a time. You confirmed every one as written. For 4 that is SQLite's rule
but under a grouping or a `DISTINCT`, where the sort stays; for 13, the second
layout costed, with step 7's gate; for 16, the oracle of its own, the twins as they
are.

1. **One plan for the stage**, its steps 3 to 7 each standing alone on steps 1 and 2.
   *Other choice:* three plans: the facts and a block's tail; subqueries and
   compounds; the joins.
2. **A statement runs wherever its reference runs, for the reference's order of
   loops**, which is what `waits` is for (section 13), and what stage 1 held to. *Other choice:* errors follow the plan, as
   `docs/client/sql.md`, section 5.6, allows: an outer join made inner places every
   conjunct as an inner join's, `waits` is not built, and a statement can fail where
   it runs today.
3. **A `DISTINCT` is proved away though the sequence changes**, and with it the rows a
   `LIMIT` with no `ORDER BY` takes. SQLite 3.50.4 does the same (a scan, the rows of
   lowest id). *Other choices:* only where the block has an `ORDER BY` and no window
   or keys that leave no tie, so that no sequence changes; or not at all.
4. **A subquery in `FROM` keeps its `ORDER BY` where it is the block's one source and
   the block has no `ORDER BY`, and loses it otherwise**, as SQLite 3.50.4 does; but
   under a grouping or a `DISTINCT` it stays, where SQLite drops it and a bare column
   of a group changes its value (section 23). *Other choices:* SQLite's rule whole;
   kept always, as today; dropped always, the order of a subquery in `FROM` promised
   to nobody.
5. **An `EXISTS`'s sort keys go before its read**, undoing stage 2's departure.
   *Other choice:* left as stage 2 has them, a read shaped by keys nothing evaluates.
6. **Under `EXISTS`, `IN`, `ANY` and `ALL` a `DISTINCT` and a plain `UNION` go too**,
   which `docs/remaining_work.md` names only for `EXISTS` over a `UNION`. *Other
   choice:* the sort keys and that one case alone.
7. **Two tests of sameness**: `same` as it is for stage 1's rules, `alike` for this
   plan's. *Other choice:* one test, widened: an `OR`'s factor that is a subquery
   written in each arm is then taken out, and `conditions`' assertions change.
8. **Two subqueries share a number only uncorrelated, in one block, in one form.**
   *Other choice:* correlated ones too, with the last run kept by its captured values,
   which is a point of its own in `docs/remaining_work.md`.
9. **An alias named twice is left out** (section 22). *Other choice:* built here, with
   its form of `Bound` and its arm of the evaluator.
10. **A join is dropped only where its `ON` pins its table**, and only a `LEFT` join.
    *Other choice:* also where the block gives each row once whatever the join
    multiplies (`SELECT DISTINCT`, an `EXISTS` around it), and a `RIGHT` join of two
    sources.
11. **An outer join is made inner by a conjunct of the block's scope alone.** *Other
    choice:* by one inside an enclosing group too.
12. **The `WHERE` is lent to one group's `ON`, as conditions of constants.** *Other
    choice:* left as stage 1 has it; or equalities lent too.
13. **A table crosses a `LEFT` join by a second layout the estimate costs**, with a
    gate. *Other choices:* left to stage 5, when the estimate has numbers; or the
    chooser taught to place a group anywhere in a run.
14. **Two arms are told apart by one column**, a constant or a column's conditions of
    constants. *Other choice:* constants alone, with no meeting of bounds.
15. **A switch of its own**, `Rewrites::Conditions`. *Other choice:* one switch for
    stages 1 and 3.
16. **An oracle of its own, with tables that have keys**; the twins stay as you kept
    them on 27 November. *Other choice:* the twins' `id` made NOT NULL, which
    `write_oracle` inserts NULLs into.
17. **No source is dropped under a test's order or lengths.** *Other choice:* the
    order and the lengths renumbered for the block as it then is.
18. **The script tests go in the folders there are.** *Other choice:* a folder of
    their own, `sqltests/proofs/`.
19. **A grouping read backwards is left** (section 22). *Other choice:* built here, a
    field of `Group`.
20. **A proof holds in one collation.** *Other choice:* `binary` into every collation,
    here and in stage 1's classes together.

## Implementation notes

**Before step 1** (28 November 2026): `cargo test`, clippy and `cargo fmt --check` passed
at `f7a9428` with this plan's edits to the docs in the tree; `depth` on 448 KiB passed 10
runs of 10, every shape but the known one ("an alias of a chain of `+` in an ON's chain",
left out of every measurement below by `SQL_DEPTH_SKIP`). SQLite through Python's
`sqlite3` is 3.50.4.

**Step 1** (the switch and the two tests). `Rewrites::Conditions`, `Choices::proofs()`
(on for `Rewrites::On` but in the reference) and `Choices::rewrites()` (on for `On` and
`Conditions`); `block::pass` given the choices, not inlined, calling `proofs::pass`, which
does nothing yet; `note::Rule` gained a value for each rule (`Merged`, `Distinct`, `Keys`,
`Holder`, `Shared`, `UnionAll`, `Dropped`, `Inner`, `Lent`, `Crossed`), its counts sized by
`note::RULES`, and the two oracles that zip their counts with `note::rules()` (`oracle`,
`write_oracle`) sized by it too, so that none is cut short. `Bound::alike`, a loop over
`expr::Alike`'s two lists, pairs of expressions and pairs of blocks, `block::alike_blocks`
taking a pair of blocks apart into pairs of expressions (`Block::alike`, `Blocks::alike`);
it takes `same_node` for every form it does not widen. `Bound::refuses`, a loop: the nodes
listed breadth first, each with the operands its answer reads after it, then answered
from the last to the first. The table as built, read from `eval.rs`, `like.rs` and
`cast.rs`, is the plan's with two lines made stronger: `x [NOT] IN (list)` with `x` NULL
is NULL for a list that is not empty (`in_list` returns NULL before it reads an element),
and not TRUE for an empty one not negated; and a `LIKE`'s escape read for each row is an
operand as its pattern is (`read_and_run` tests the three for NULL first). Every other
line is as the plan has it: arithmetic, unary `-`, `CAST` (`cast::value` gives NULL for
NULL) and every call but `coalesce` and `nullif` (`call` evaluates every argument, then
gives NULL for one NULL) give NULL for a NULL operand or raise what an operand raises; a
comparison's `order` gives NULL for either operand NULL; `BETWEEN` gives NULL for `x`
NULL, and not negated FALSE or NULL for a bound NULL; `IS NOT NULL`, `IS TRUE` and `IS
FALSE` as the table says; `NOT` NULL for NULL; `IN` of a subquery and `ANY` FALSE or NULL
for a NULL operand (`contains` and `quantified` run the subquery and never give TRUE for
NULL). Tests: `proofs` (the switch; each form alike itself; each mirror, and what is not
one; subqueries of each form and blocks of each part, against `same`; each line of the
table against the evaluator on rows NULL in its columns; 1,500 of `model`'s random
BOOLEAN expressions, each against a random set of columns NULL, held against the
evaluator on `model`'s rows). No expectation was edited. `depth` on 448 KiB: 10 runs of
10.

**Step 2** (the facts). `known.rs`: `Scope` reads a block's facts once (its layout, which
sources are filled, the conjuncts of its scope, each source's unique sets as positions of
the row), and gives `Row` (now `not_null`, `unique`, `fixed`, `classes` and `single`),
`pinned` and `key`; `known::row` and `known::key` build one. A column is never NULL where
its schema says so and nothing fills its source, or where a conjunct of the scope refuses
the NULLs of that one column (each conjunct asked of the columns it reads). Fixed: `c = k`
of the scope, either side, `k` a constant not NULL or a captured value, in the
comparison's collation; then carried through a class only where the class's collation is
the one it is fixed in (the plan said "in the class's collation": a column fixed in
`nocase` and equal to another in `binary` leaves the other one of several values, so the
two must be one collation). The classes are stage 1's, `conditions::classes`, a form of
`inferred`'s first half that infers and notes nothing; `inferred` now calls it. Pinned, as
section 5 has it, with one line more: a source is held by a conjunct `c = e` of the scope,
`e` reading no column of it and only columns of sources pinned already (the class rule's
generalisation, which the `ON` rule of a filled source already is); both sides of `a = b`
are read. `Row::unique` for several sources: each source's unique set that is a key, then
stage 2's joined set; `single` is `key` of no column. `Known`: `one_row` reads `single`;
the order of a `SELECT DISTINCT` is its result columns in its collations.

Expectations edited, all in `known`, each by a line of section 5: `a_joined_row`'s inner
join and `RIGHT` join gain `{q.id}` as a set (a key: `q.p_id = p.id` of the scope pins `p`,
and the `RIGHT` join's `ON`, inside a group `p` is a member of, pins it); its row's
`q.p_id` is never NULL (the inner join's `ON` refuses its NULLs) and its sets are `{q.id}`
and the joined one; `a_blocks_rows`' `SELECT DISTINCT n ... GROUP BY n` has the order of
its result column (it had none); `one_row_at_most`'s join with both sources fixed gives one
row (a statement beside it, one source not pinned, does not). No plan changed: nothing but
the tests reads `known` yet.

Tests: `known` (each line by hand: refused NULLs of a nullable and a filled column and not
by an `ON` inside a group; fixed columns, through a class and not in another collation, and
by a captured value; pinned sources by a `LEFT` join's `ON`, by an `ON`'s `c = e`, half a
key, a nullable unique index, a filled source by the `WHERE` in its set's collation and not
in another, by a class and by `c = e` of the scope, a `RIGHT` join both ways; a set in
another collation; the row's sets; one row of a join; a `SELECT DISTINCT`'s order, over a
join and a grouping); `proof_oracle` (`PROOF_ORACLE_SEED`, `PROOF_ORACLE_N`, 700 by
default), its tables and generator whole, each statement run as the reference and held by
`check_known`, and every check of section 19 run already (no rule fires yet, so `On` gives
`Conditions`' sequence); each new line of section 5 asserted of statements of its shape
(of 700: refused 13, pinned 7, equal 16, single 13, fixed 11, a `DISTINCT`'s order 6). The
six oracles' `check_known` holds the new facts on their tables too. `depth` on 448 KiB: 10
runs of 10.

**Step 3** (a block's tail). `proofs.rs`: `merged` (section 6: the aggregates kept, each
place after the row's columns moved by `Bound::moved` in the items, the `HAVING` and the
sort keys, `shown` keeping its answer at its new place), `distinct` (section 7, by
`Scope::key` of the bare-column items in the `DISTINCT`'s collations; one row is a key of
no column, so it needs no line of its own) and `keys` (section 8's five rules, then
`by_row_id` for one source with no key left, neither grouping nor `DISTINCT`), each not
inlined, in the pass's order; `Source::width`. `keys` keeps the places of the keys it
keeps and drops the others in place: built first keeping clones of the keys, `depth` on
448 KiB overflowed in planning "an alias inside a sort key's chain of `+`" (the derived
`Clone` of a key some 250 levels tall), 10 runs of 10; by places, it passes 10 of 10.

The oracles' comparison where a rule of section 17's last rows fired: `proof_oracle`'s
(section 19) and `group_oracle`'s. `group_oracle` plans the scan with the proofs as well as
the reference: the proofs' scan gives the reference's rows in its order, or, where a
`DISTINCT` was proved away, the same rows as a set and with a window as many rows, each
of the statement's rows without its window (its sort keys are no result columns, so their
order is not held there); it fails only where the reference fails, and ran where the
reference failed on 3 of 800 statements (a sort key dropped under a grouping of no `GROUP
BY` whose evaluation failed); the indexed twin is held against the proofs' scan as it was
against the reference. Of its 800: merged 91, a `DISTINCT` proved away 42, keys dropped
191. `order_oracle` counts its scans whose keys were dropped (99 of 800) and needed no
other change. `proof_oracle` with `On`: of 700, merged 104, `DISTINCT` 83, keys 160, and 83
compared as sets or by the window's rule.

Expectations edited, each with its rule: `block`'s halves (every statement whose read half
is held against the text at `5dcec8c`) are planned with `Rewrites::Conditions`, both the
read half and the whole plan, `plan::read_of` given the choices (the grouping's
`count(*)` written twice is merged, rule 6, and later rules would move more); `explain`'s
`SELECT DISTINCT a, b, b COLLATE binary AS bb FROM t ORDER BY a` is written `ORDER BY a
DESC`, so that it keeps its sort (ascending, `a` its first item, rule 8.5 dropped it);
`sqltests/explain/groups.sqltest`'s `a-having-on-a-key` has `aggregates: count(*)` once
(rule 6). The guide's lines on a `DISTINCT`'s order (`docs/client/sql.md`, section 4: the
order of the rows, and "A `DISTINCT` whose rows differ already is left out").

Tests: `proofs` (each rule by its plan's text, against `Conditions`' rows at the three
factors: aggregates merged, the row two `min` show and the place of one `max` moved, and
three that are not one; a `DISTINCT` proved away by a key with the read stopping at the
window (2 rows read by id), by one row, by a grouping, and four that are not, a `LIMIT 1`
among them; each of section 8's rules and six keys that stay; a block whose keys went
read in row id order through an index of another order, at a factor of 0).

**Step 4** (subqueries). Section 9: `proofs::Holder` (`Exists`, `Set` for `IN`, `NOT IN`,
`ANY` and `ALL` of a value or a row, `Scalar`, `From`, and `Kept` for a column of a row
subquery and for a subquery in `FROM` whose block reads it in its order) and
`proofs::unread`, which `block::finish_all` calls on the first of a number's blocks before
its read, where the choices say: `Slot::Boxed` holds its holder where it held whether it
was an `EXISTS`'s, and `finish` gives the holder of its subqueries in `FROM` beside them
(`From` where the block, after its pass, has several sources or sort keys of its own and
neither groups nor is a `SELECT DISTINCT`). Under `EXISTS` and a set, with no window (or
`EXISTS` with an offset of 0), a compound's plain `UNION`s go (`once` 0, `by` emptied)
and its arms' `DISTINCT`s with them, which the plan did not name: whether a row exists
and the set of values rest on neither. `existing` then leaves out the arms' items, as for
a chain of `UNION ALL`. Section 10: `proofs::shared`, after section 6, a walk of the roots
`finish` walks, an alias's value in a capture among them, gathering each uncorrelated
subquery still bound with its kind (`Scalar`, `Exists`, `IN`, a quantified comparison's
operator, quantifier and `By`, and the row forms'); sorted by number, each takes the
number of the first before it of its kind whose blocks are alike. The kind is not the
whole of section 4's `alike` of the two forms: an operand and `NOT` are left out, since
what the executor keeps by the number (a set, the edges) rests on the kind and its `By`
alone, so `x IN (s)` and `y NOT IN (s)` share one set.

Expectations edited, each with its rule: `subqueries::a_compound_as_each_form`'s `EXISTS
(SELECT 1 / 0 FROM b UNION SELECT y FROM b)` runs and gives every row (section 9: the
plain `UNION` goes, so its items are not made), and the error is held with
`Rewrites::Conditions`; `sqltests/subqueries/union.sqltest`'s `exists` likewise gives the
rows, its comment saying SQLite meets the item there; `block`'s test of the `EXISTS`
departure is `an_exists_sort_keys_go_before_its_read`: stage 1 alone as before, and with
the proofs the keys gone before the read (`Ids::Any` for the first statement, a scan for
the second, no index read for the order).

Tests: `proofs` (each holder by its plan's text against `Conditions`' rows as sets at the
three factors: an `EXISTS`'s keys and `DISTINCT`, an `EXISTS` over a plain `UNION`, an
`IN`'s keys, an `ALL`'s `DISTINCT` and keys, a scalar subquery's keys and not its
`DISTINCT`, a subquery in `FROM` beside a join; an `EXISTS` of a `DISTINCT` stopping at its
first row, by the rows read; what stays, five shapes; a scalar subquery of two equal rows
under `DISTINCT` and two under sort keys alone; two subqueries alike run once, 1 run where
`Conditions` makes 2, by `note::runs`; `IN` and `NOT IN` of one subquery sharing; four that
do not share: correlated, another `By`, another form, blocks not alike); `sub_oracle`
draws a sort key by `id DESC` in one subquery in three that has no `LIMIT` and is no
compound, by its second generator, its reference reading no sort key (no form it draws
rests on its order), and counts the statements a holder left something unread in (over
20 asserted); `proof_oracle` with `Holder` and `Shared` built (of 700: 27 and 4). `depth`
on 448 KiB: 10 runs of 10.

**Step 5** (compounds). `proofs::compound`, called by `block::read_compound` before its
arms are read, with the handle's collations: counting back from the last arm given once,
an arm leaves the set where `known::of_block` (now `pub(super)`) gives it one row or a
unique set every column of which the compound compares in the set's collation, and it
cannot meet each arm before it in some column (`Values`: every value; or a point, a
list of points and the bounds of the scope's `=`, `<`, `<=`, `>`, `>=`, `BETWEEN` and `IN`
of constants in the column's `by` collation, met as the plan says, a pair that does not
compare taken to meet). A bare column under a grouping of no `GROUP BY` has every value
(its group of NULLs over no row). `read_block` takes whether it reads an arm, and marks an
arm again after its pass by `union::kept`'s rule. No expectation was edited: no test's
compound had arms whose rows differ by a key.

Tests: `proofs` (four compounds made `UNION ALL`, the third arm of three alone among
them, by their plans' text and `Conditions`' sequence at three factors; four that stay:
arms meeting in one value, an arm's own rows repeating, conditions in `nocase` under a
compound of `binary`, the last arm repeating); `union`'s row kept, an arm on a table with
a key whose `DISTINCT` is proved away, its rows the scan's through an index at three
factors; `proof_oracle` with `UnionAll` built (51 of 700). `union_oracle` passes as it
was: its twins have no key, so no arm of it leaves the set (no arm's own rows are known to
differ), and the rule does not fire there. `depth` on 448 KiB: 10 runs of 10.

**Step 6** (outer joins). `proofs::dropped` (section 12; `droppable`, `drop_source`, the
source's unique sets read through `Scope::sets`, its `ON`'s `c = e` through
`known::column_equals`, now `pub(super)`), first in the pass and again where `keys` drops
a key; the source must be a member of its own group alone (a `LEFT` join inside a `RIGHT`
join's group stays), and is not dropped under an order or lengths given. `proofs::inner`
(section 13), after it: a group is made inner where a conjunct of the scope reads a member
and refuses the NULLs of every column of its members; each conjunct that can fail and
reads a member of the group from outside it, or is of the group's `ON` and reads none of
its members, gains `waits` (the members and every source the `ON`'s conjuncts read).
**A departure:** the plan said an outer join made inner allows every order it allowed, so
that it is made under a test's order too. That holds of a `LEFT` join (its table joins the
runs around it), not of a `RIGHT` one: its table, read first while outer, joins the end of
the run before it, so `a LEFT JOIN b ... JOIN c ... RIGHT JOIN d` given `[3, 2, 1, 0]`
failed `join::read`'s assertion that the order is one the runs allow (`join_oracle`'s
second check). Under `LoopOrder::Given` a group is made inner only where the new layout
allows the order given, and is kept outer otherwise. `join::Conjunct::waits`, with
`Conjunct::needs` (what it reads and waits for): `places` places a conjunct at the latest
of them all; `steps`' `is_own` takes no conjunct that waits, so that it is a joining one,
after the `ON`'s conjuncts of its place in the list's order; `choose::Problem::step`
weighs a conjunct by `needs` and takes one that waits as no table's own;
`conditions::joined` keeps an `OR`'s `waits` on its factors. Section 14: `conditions::joined`
takes `lend` (`Choices::proofs()`), and `conditions::lent` gives a scope of one group the
block scope's conditions of constants on a source that is a member of no group and in a
segment before every member's; each copy of one is of its family, its `on` the
equality's; `Rule::Lent` notes a copy of a lent condition.

Expectations edited, each with its rule: `conditions::each_scope_of_a_join` is planned with
`Rewrites::Conditions` (its statements are stage 1's scopes: one of them, `WHERE b.a_id =
1` over a `LEFT` join, is made inner by section 13, and `WHERE a.id = 2` is lent to the
`ON` by section 14); `sqltests/explain/joins.sqltest`'s `inferred-conditions` holds `orders`
through `index q_k: k = 1` (section 14) and its comment says so; `join_oracle`'s fourth
check (every order chosen is one the runs allow) is planned with `Rewrites::Conditions`,
since an outer join made inner frees its table, and the proofs' orders are held by its new
fifth check: the statement as the planner chooses it, the proofs on, its lengths read and
random, against the order written held, as sets, wherever both run, for a statement whose
rows do not rest on their order (of its 800: 680 held, 322 made inner; none lent or
dropped, its tables having no key and its `WHERE`s rarely a condition of a table before
the group's `ON`'s class). Its generator is unchanged: the second layout is step 7's.

Tests: `proofs` (a `LEFT` join dropped: the opening's second statement, last of three
under a grouping, in the middle of three with a subquery capturing the source after it, a
subquery in `FROM` never run; and not: no key, half of none, a sort key or the `WHERE`
reading it, a `RIGHT` join's group, a test's order; an outer join made inner: the opening's
third statement held at both orders, a chain of two, a `RIGHT` join, a division that waits
for the `ON` refusing the rows it fails on, run at both orders, two reads and three factors
with no error; and not: `IS NULL`, `coalesce`, a conjunct inside another group; the `WHERE`
lent: the opening's fourth, under lengths that make the lookup the read, stage 1 holding
`orders` whole; a `RIGHT` join's table lending to its one group's `ON` and nothing to the
`LEFT` join's `ON` inside two groups; not lent: an equality, a `<>`); `outer` (seven
statements of sections 12 to 14 with SQLite 3.50.4's rows, every order the written layout
allows, three reads and two budgets, and the planner's) and `sub_sqlite` (seven statements
of sections 7 and 9, with stage 1 alone too); `proof_oracle` with `Dropped`, `Inner` and
`Lent` built (62, 23 and 18 of 700). `depth` on 448 KiB: 10 runs of 10.

**Gate: the join plans that moved.** Every plan of the suite planned with the proofs and
holding a join, against the same statement with `Rewrites::Conditions` (a debug run that
planned each statement twice and logged the texts that differed, taken out after): 772
distinct, 706 of them on the oracles' random tables (`ix`, `jx`, `kx`, `sc`, `k1` to `k3`,
`m`). Of the other 66, 37 moved the order of the loops or a read, by rule:

- **A `LEFT` join dropped (section 12)**, the join a query of one source or of one table
  fewer (17): the opening's second statement (`proofs`), the three of `proofs`' test of
  section 12 at both orders, `known`'s `p LEFT JOIN s`, `p LEFT JOIN q ON q.id = p.n` and
  `... = p.n + 1`, `p LEFT JOIN ab ON` its key, `p LEFT JOIN s ... WHERE p.id = 3`, and
  `outer`'s three and `sub_sqlite`'s correlated count over `b LEFT JOIN c ON c.id =
  b.a_id`.
- **An outer join made inner (section 13)**, its table read first (9): `explain`'s
  `a JOIN b ON b.a_id = a.id RIGHT JOIN c ON c.b_id = b.id WHERE a.x = 10` (`c` first, now
  `a`), `joins`' `c.z AS w ... AND w > 6 LEFT JOIN c` and `... LEFT JOIN c ... WHERE c.z >
  6` (`b` first, now), `outer`'s `b RIGHT JOIN a ... WHERE b.y >= 200` (`b` first) and the
  chain of two `LEFT` joins (`b` first), and `depth`'s `t RIGHT JOIN u ON TRUE WHERE` its
  chain over `t.i` (`t` first).
- **The `WHERE` lent to an `ON` (section 14)**, a table held whole now looked up (11): the
  opening's fourth statement (three orders), `conditions`' `a LEFT JOIN b ON b.id = a.id
  WHERE a.id = 2` and `outer`'s `WHERE a.id = 1` (at both orders), `outer`'s `WHERE
  b.a_id = 1` made inner and lent (`a` searched, `b` looked up), and `proofs`' `RIGHT JOIN`
  that lends to its group (`users` looked up), each at two orders or three.

The other 29 differ in lines that are no read: a sort or a `DISTINCT` dropped, an
aggregate merged, a conjunct made a table's own filter or joining one (`WHERE b.y > 100`
over a `LEFT` join: `after:` becomes the table's filter), an `ON`'s division joining after
the `ON`'s conjunct. For you to keep or to change the rules (assumption 13's gate is step
7's). **Kept as built**, your decision of 28 November 2026, after the review, with each
gate's list and its risks put to you: the estimate's numbers are not measured, and an
order of loops it now chooses evaluates other rows.

**After step 6** (the advisor's reading, before step 7). `drop_source` moved each
conjunct's `on` and `reads` and not its `waits`, which section 13 fills before the second
`dropped` runs (after `keys` drops a key): `... LEFT JOIN profiles p ... LEFT JOIN profiles
q ON q.user_id = u.boss WHERE 10 / q.user_id > 0 ORDER BY u.id, p.bio` panicked in
`join::places` (an index out of bounds), and with a fourth source would have waited for the
wrong table. `waits` now moves with the rest; `proofs` holds that statement, and
`proof_oracle` draws its shape (a sort key on the table dropped, of no result column,
`Q::extra`), which fails without the fix. `droppable` returns at once for a block with no
`LEFT` join. `group_oracle`'s proofs' scan that runs where the reference fails is held to
have fired a rule that takes an evaluation away (stage 1's `HAVING` on a key among them).

**Step 7** (a table moved across a `LEFT` join). `join::Layout::crossed`, the second layout
as section 15 has it, one pass over the segments; `join::read` makes it with the proofs,
and for an order given that only it allows (so that the reference of such an order, every
table held, runs it: an order given is the tests' alone), costs each layout's best order
with its own `Problem` and takes the cheaper, the written one of equal costs; under
`LoopOrder::Written` the written layout; under an order given, the first that allows it.
`Rule::Crossed` notes the second taken. `proofs::inner`'s test of an order given asks
either layout. Lending stays on the written layout (a table moved earlier never puts a
lendable source after a group).

Expectations edited, each with its rule: `join_order::cross_join_and_outer_joins_hold_their_places`'
"no table crosses an outer join" holds with `Rewrites::Conditions`, and with the proofs `b`,
whose `ON` reads nothing of `c`, is read first (`["b", "a", "c"]`, section 15).

Tests: `proofs` (the second layout chosen, by the estimate under lengths given, against
stage 1's by `note::estimates` and by rows at three factors; of equal costs, the written;
none where the `ON` reads the `LEFT` join's table, for a `CROSS JOIN`, beside a `RIGHT`
join; an order given that the second layout alone allows, the reference's rows and the
proofs' alike at two reads); `join_oracle`'s generator works the second layout out again
(`Shape::crossed`) and, where it differs, draws an order of it two times in three by its
second generator, so that the statements are drawn as they were; its checks 1 and 2 hold
such an order (16 of 800); `proof_oracle` gives its crossing shape lengths that make the
second layout the cheaper, and counts what fired in the loops chosen (`Crossed` on 4 of
700). `depth` on 448 KiB: 10 runs of 10.

**Gate: the join plans the second layout moved.** Every plan of the suite that took the
second layout, logged from `join::read` in a debug run taken out after: 48, of which 45
are on the oracles' tables (`join_oracle`'s orders given and two of its orders chosen,
`proof_oracle`'s lengths given) and three are `proofs`' and `join_order`'s, written for it.
No pinned plan of the suite (by hand or in `sqltests/`) moved: with the lengths the tables
have, the written layout's order is never dearer there. For you to keep or to change the
rule. **Kept as built**, your decision of 28 November 2026, with its other choice (left to
stage 5, when the estimate has numbers) put to you again.

**Step 8** (the stack and the deliberate breaks). `depth` gained `k`, `t` with `id` its key
(one row), and eight shapes (`proofs()`): a chain of 127 `count(*)`, merged; an alias of the
tallest chain of `+` as a `DISTINCT`'s item and as a sort key, both proved away (`WHERE id
= 0` on `k`); two of the tallest uncorrelated scalar subqueries the same (124), alone and
innermost of 15 `EXISTS` (the parser's limit with the two inside); an `EXISTS` of a
`DISTINCT` and of a plain `UNION` nested 16 deep; a `LEFT` join dropped whose `ON` is a
chain of 126 `BETWEEN`; one made inner under a `WHERE` of a chain of 126 `+`, which can
fail and waits; and a `UNION` of 2,000 arms of constants and `k`'s key made a `UNION ALL`
(the rule counts back over every pair of arms; under a `LIMIT 1`, so that it gives one
row). Every shape runs to one row at most on `u` and `k`, which no write of the test
changes. `depth` passes on 1 MiB, and on 448 KiB 10 runs of 10, every shape but the known
one.

The deliberate breaks of section 19, each made by a script (each file copied, the break
written, the tests the plan names run, the copy put back and touched, the file then
compared with the copy: identical every time; the working tree compared whole after):

1. A unique index with a nullable column counted in `key`: `known` fails (four tests),
   `proof_oracle` fails.
2. A filled source pinned by the `WHERE` of another collation (made as: a fixed column of
   a filled source in any collation holding it): `known` fails; `proof_oracle` passes (its
   filled sources are pinned by their `ON`s, never by a `WHERE` in another collation).
3. `refuses` answers NULL for `x IS NULL`: `proofs` fails (the random expressions against
   the evaluator); `proof_oracle` and `join_oracle` pass: neither drew, on its seed, a
   statement whose rows the break changes (not looked into further).
4. `refuses` answers not TRUE for `NOT IN ()`: `proofs` fails (the table, the random
   expressions). Made first with a break that did not compile; made again.
5. `alike` pairs `a < b` with `b < a`: `proofs` fails.
6. Two subqueries of another `By` given one number: `proofs` and `proof_oracle` fail.
7. A correlated subquery given another's number: `proofs` fails; `sub_oracle` passes. Two
   correlated subqueries alike share a plan that reads each one's own captures, so the
   rows cannot change: the rule's must-not alone holds it.
8. `shown` made again after aggregates are merged: `proofs` and `group_oracle` fail.
9. A `DISTINCT` cleared by a `LIMIT 1`'s one row: `proofs` and `proof_oracle` fail.
10. A `DISTINCT` cleared for a set in another collation: `proof_oracle` fails.
11. A sort key dropped for a column fixed in another collation: `proofs` and
    `proof_oracle` fail.
12. The sort dropped for a grouping's second key: `proofs` fails; `group_oracle` passes:
    it drew, on its seed, no statement whose rows the break changes (not looked into
    further).
13. A block whose keys all went not marked `by_row_id`: `proofs` fails, at a factor of 0.
14. A scalar subquery's `DISTINCT` dropped: `proofs` fails; `sub_oracle` passes (it draws
    no `DISTINCT`).
15. A subquery's keys dropped beside its `LIMIT`: `proofs` fails; `sub_oracle` passes (it
    draws sort keys only where there is no `LIMIT`).
16. An `EXISTS`'s `DISTINCT` dropped beside an `OFFSET 1`: `proofs` fails.
17. `once` lowered past an arm that shares a row: `proofs` fails; `union_oracle` passes (as
    step 5 found, no arm of its twins leaves the set).
18. `once` lowered past an arm with equal rows of its own: `proofs` and `proof_oracle` fail.
19. An arm not marked again after its `DISTINCT` went: `union` fails, the row kept at three
    factors.
20. A `LEFT` join dropped whose `ON` holds half a key: `proof_oracle` fails, and `proofs`
    once it was given a table of a key of two columns (`pairs`), which it lacked.
21. A `LEFT` join dropped whose table a sort key reads: `proofs` fails.
22. A source dropped and an aggregate's position not moved: `proofs` and `proof_oracle`
    fail. Made first with a break that did not compile; made again.
23. An outer join made inner by a conjunct inside another group: `proofs` (four tests) and
    `join_oracle` fail.
24. `waits` not given to a conjunct that can fail: `proofs` fails; `join_oracle` passes: it
    drew no conjunct that fails on a row its `ON` refuses, on its seed.
25. A condition lent from a source read after the group (made as: lent from any source):
    nothing fails, as the advisor's reading foresaw. An `ON` sees only the sources written
    before it, so a lent condition reaches a group's `ON` only through a class of its own
    equalities, whose columns are of sources read before the group or of its members, and
    a member's condition in the scope refuses its NULLs and makes the join inner first:
    the test of where the source stands decides nothing that a statement can show. It is
    kept as a guard of the rule's reading.
26. A table moved whose `ON` reads the `LEFT` join's table: `join_oracle` fails; `proofs`
    passes. Its case of an `ON` that reads the table (through `coalesce`, which keeps the
    join outer) is one where the crossed plan gives the same rows (the `ON`'s conjunct waits
    for the group in either layout) and the estimate does not take it.

No test was bent to make a named oracle fail.

The script files (section 19), in the folders there are, each expectation blessed and read
line by line: `select/aggregates` (`an-aggregate-written-twice`), `select/distinct`
(`a-distinct-proved-away`), `select/order-by` (`keys-that-order-nothing`),
`select/group-by` (`a-sort-by-the-keys`), `select/union` (`a-union-that-holds-no-row`),
`joins/outer` (`the-proofs-joins`, SQLite's rows), `subqueries/exists`
(`what-exists-does-not-read`), `subqueries/in` (`what-in-does-not-read`),
`subqueries/from` (`a-sorted-subquery-in-from`); and each rule's plan pinned in
`explain/single`, `groups`, `subqueries`, `union` and `joins` (`the-proofs`,
`a-union-proved-a-union-all`): 14 tests.

**Step 9** (the guide, the rules files and the tidy-up). `docs/client/sql.md`: the order of
the rows (a `SELECT DISTINCT` proved to give rows that differ is a plain query), the
aggregate queries' tail (a sort that orders nothing is not made; an aggregate written twice
computed once), "`SELECT DISTINCT`" (left out where its rows differ already, and what it
then reads and gives), the joins (a table read across a `LEFT` join, an outer join the
`WHERE` refuses the NULLs of an inner one and where a conjunct that can fail is then
evaluated, a `LEFT` join dropped, the `WHERE` reaching an `ON`), subqueries (what `EXISTS`,
`IN`, `ANY`, `ALL` and a scalar subquery leave out, two the same run once, a subquery in
`FROM`'s `ORDER BY`), compounds (a `UNION` that can hold no row a `UNION ALL`), "Reading
through an index", section 5.6 (work that orders or keeps nothing, and its errors, not done;
what a `SELECT DISTINCT` evaluates), and section 9's list of what is not there. Each new
claim was run in a throwaway example on a `Magoi::local` system, then deleted, with the
guide's `EXPLAIN` snippets as written (the conditions' three, and the join's before and
after its index): every one held. No snippet of the
guide changed: none of its plans holds a rule's shape. `.claude/rules/sql.md`: the plan
built, a line for `plan/proofs.rs`, the lines of `plan/known.rs`, `plan/block.rs`,
`plan/join.rs`, `plan/choose.rs`, `plan/conditions.rs`, `plan.rs`, `expr.rs` and `exec.rs`'s
`note`, the tests, "Adding a form of expression" (its arms in `alike` and `refuses`),
"Adding a function" (one that does not give NULL for NULL out of `refuses`' calls),
"Adding an aggregate" (whether two merge), and the stack. `.claude/rules/client-guide.md`:
the proofs among the changes that update `sql.md`. `.claude/rules/sqltest.md`: the script
tests added and edited, 548 tests. `AGENTS.md`: no plan left to build. `docs/remaining_work.md`:
its opening and section 1, section 8's stage 3 built, "The planner's form" (the pass's rules,
`Bound::moved`'s callers, the facts built), and the entries of section 5 this plan built or
narrowed (a plain `UNION` that holds less, `EXISTS` over a plain `UNION`, a subquery written
twice, a sort inside a subquery, ways of reading a join, a join that gives nothing, work a
grouping does not need, a sort that sorts nothing, the `WHERE` carried into an `ON`). The
tidy-up: the dead-code allowances this work had made (on `note::Rule`, `known.rs` whole,
`conditions::classes`, `alike`, `refuses`, `Refusal`, and stage 2's on `Bound::moved`) taken
out or narrowed to what only the tests call (`known::key`, `Block::alike`, `note::RULES`);
`block.rs`'s and `expr.rs`'s comments that still said the pass did nothing or `moved` had
no caller. `cargo test`, clippy and `cargo fmt --check` pass; `depth` on 448 KiB, 10 runs of
10.

**The review** (28 November 2026: one Fable agent, reading the work and probing a debug
`sql` binary on scratch databases, each finding against a twin statement written so that
the rule cannot fire, and 108 statements against SQLite 3.50.4). Six findings, judged
one by one:

1. **A `DISTINCT` proved away changed values, not only the sequence** (fixed). Nothing
   guarded a block whose rows' order reaches a value of what holds it. `SELECT g, name
   FROM (SELECT DISTINCT code, g, name FROM t) s GROUP BY g`, `code` unique and NOT NULL,
   showed each group's first row in row id order (`a`), where the reference's `DISTINCT`
   gives them in `code`'s (`c`). `SELECT DISTINCT s FROM w UNION SELECT s COLLATE nocase
   FROM e`, `s` unique in `binary` and holding `b` and `B`, kept `b` where the reference
   keeps `B`, the arm marked `by_row_id` again. Both break section 17's first bullet,
   and neither is the window's change that assumption 3 accepted.
2. **A sort of a subquery in `FROM` went where a grouping two blocks up reads its
   order** (fixed). Section 9's holder was decided by the block around alone. In `SELECT
   g, name FROM (SELECT * FROM (SELECT * FROM t ORDER BY code) s ORDER BY s.g) q GROUP BY
   g` the middle block sorts, so the inner sort went, and the middle's stable sort no
   longer left its ties in `code`'s order: `(1, 'a')` for the reference's `(1, 'c')`.
   SQLite 3.50.4 gives `(1, 'a')` too, but section 9 says the rule "changes a sequence
   and never a value", and section 17's table that no value changes.
3. **The guide overclaimed for an outer join made inner** (fixed, the guide). "Fails
   only where it failed as an outer join" and "no conjunct that can fail is evaluated on
   a row it was not before" are false. A conjunct of the `ON` on the table alone is the
   table's filter, and a new read of the table (through an index a conjunct of the
   `WHERE` now answers) reaches rows the outer join's lookup never touched. `SELECT a.id
   FROM a LEFT JOIN b ON b.id = a.id AND 10 / b.y > 0 WHERE b.z = 1` fails, where the same
   statement kept outer looks `b` up by its key and runs. The reference fails too (it
   evaluates the filter on every row of `b`), so section 17's guarantee holds; `waits`
   covers the `WHERE`'s conjuncts and an `ON`'s that read only the tables before it. The
   guide now says that, and that another order of the loops (one chosen, or a `RIGHT`
   join's table no longer first) makes which conjunct fails follow the plan, as in any
   join. `proofs`' test of section 13 pins such a statement: the plan and the reference
   both fail.
4. **Weak tests** (fixed where a test could hold more; else said here).
   - `join_oracle`'s fifth check asserted only where both plans ran. It now also plans
     with the proofs and the loops as written, and asserts that this runs wherever the
     reference runs and gives its rows (248 statements at its seed). That found at once
     a statement that fails where the reference runs: a `RIGHT` join made inner is read
     in its written layout, its table after those before it, where the reference reads
     it first. In `(s0 LEFT JOIN s1 ON CAST(CAST(s0.r AS INTEGER) AS BOOLEAN) AND ...)
     RIGHT JOIN s2 ON ... WHERE s2.r < s1.i AND ...`, both joins made inner, the cast
     waits for `s1` and is evaluated on pairs of `s0` and `s1` before any row of `s2`
     filters them. That is a new order of loops, which section 17 already gives up ("A
     new order of loops (sections 13 and 15) evaluates other rows"), so the check passes
     over plans where a `RIGHT` join was made inner. To hold that diagnosis rather than
     take it, the check also plans with the proofs in the reference's own order of loops,
     given, and asserts the same wherever the reference runs: 343 statements, 62 of them
     a `RIGHT` join made inner with no `LEFT` join beside it, every one runs and gives the
     reference's rows. So the statement that failed as written runs in the reference's
     order: the failure was the new order, not `waits`. Break 24 (`waits` not given)
     still passes `join_oracle` at its seed, as step 8 found: it draws no conjunct that
     fails on a row its `ON` refuses. `proof_oracle`'s header says the same of its
     written order. The step 6 departure keeps a `RIGHT` join made inner only where the
     order given allows it; under `LoopOrder::Written` it takes the new written layout,
     as the plan has it.
   - The fifth check's two counters of lent and dropped joins, never asserted and 0,
     went: its tables have no key that is NOT NULL, and `proof_oracle` holds both.
   - Its fourth check, the orders chosen against a layout, stays stage 1's. With the
     proofs the layout is another, and working it out again (which joins were made
     inner, which table dropped, the second layout) would read it from the planner. The
     fifth check holds the orders the proofs choose by their rows.
   - `proof_oracle`'s lines of section 5 counted where any fact of a kind was asserted.
     Each now counts where the fact it names is known of the statement (`known::of`):
     the first column never NULL, the first column alone unique, one row, a `SELECT
     DISTINCT`'s order. All six still count on seeds 11, 222 and 3333 at 3,000
     statements each.
   - Left: `group_oracle`'s window branch for a `DISTINCT` proved away checks the count
     and the rows, not their order; the breaks of step 8 that did not fail every named
     test are as step 8 lists them; `conditions::lent`'s `segment(source) <
     first_member`, which the reviewer read as never false for a source an `ON` can
     see, is kept as a guard that costs nothing.
5. **`dropped` marked `by_row_id` with several sources left** (fixed). It was inert
   (`join::read` reads no such field), but section 12 says "a block left with one
   source", and now so does the code.
6. **The stack.** The pass now reads `Scope::of`, and `known::of`'s recursion, at every
   level that has a sort, a `DISTINCT` or a `LEFT` join, and `depth`'s nested `FROM`
   shape had none. `depth` gained "subqueries in FROM nested, each sorted, a DISTINCT and
   a LEFT join", 16 deep.

**The fix of 1 and 2.** A new field, `Block::ordered`: the order of the block's rows
reaches a value of what holds it. Where the proofs are on, it is set before the block's
pass, two ways.

- By `proofs::unread`, for a subquery in `FROM` whose block groups, is a `SELECT
  DISTINCT` or is `ordered` itself (`Holder::Ordered`, which leaves nothing out; for a
  compound, each of its arms).
- By `proofs::ordered_arms`, after `proofs::compound`, for each arm given once whose own
  rows the arm does not prove to differ in the compound's collations (`own`, the test
  `compound` already made). Of two such rows equal in them, the first met is kept.

On an `ordered` block `distinct` does nothing, and `finish` holds the block's subqueries
in `FROM` as `Ordered`, so they keep their sort keys and the mark passes down through any
number of blocks. `alike_block` compares the field. The other rules are left as they
were. The sort keys' rules keep the sequence. The join rules (12, 13, 15) change the
order of the loops, and section 17 already lets the values of a statement whose rows rest
on their order follow the loops.

**What the guard costs, and what it leaves.** It is coarse: a `DISTINCT` or a sort in
`FROM` under any grouping or `DISTINCT` stays, though no value there may rest on the
order (`SELECT count(*) FROM (SELECT DISTINCT id, x FROM t) s GROUP BY x` keeps its
`DISTINCT`), as section 9 already had it for a sort; narrowing it to the groupings that
show a row, sum a REAL or keep one of rows equal in a collation is left. And a `LIMIT` with
no `ORDER BY` around a `DISTINCT` proved away still takes other rows (`SELECT name FROM
(SELECT DISTINCT code, name FROM t) s LIMIT 1` gives `a` where the reference gives `c`):
assumption 3 accepted that, and the guard leaves it.

**A further departure from SQLite, kept by you.** Assumption 4 keeps a sort under a
grouping or a `DISTINCT`, where SQLite drops it. Now the sort also stays two or more
blocks under one, through blocks that sort the rows or join them, and in `FROM` of an arm
of a plain `UNION` that can hold two rows equal in its collations. The other choice was
SQLite's: values that follow the inner sort's removal. Put to you after the review, with
the reviewer's statement (`(1, 'c')` here, `(1, 'a')` in SQLite), and kept as built on 28
November 2026.

Tests:

- `proofs`' `an_order_that_reaches_a_value_is_kept`: the reviewer's three statements,
  the `UNION`'s arm through a subquery in `FROM`, and a compound in `FROM` under a
  grouping, each against the reference at three factors; beside them, the shapes where
  the rules still fire.
- `proof_oracle`'s `ordered` shapes, on `k4`, a TEXT key holding `b`, `B`, `a` and `A`,
  with the twins where the rules fire.
- Two script tests: `select/distinct`'s `a-distinct-whose-order-decides-a-value` and
  `subqueries/from`'s `a-sort-whose-order-decides-a-value`, 550 tests in all. They and
  the by-hand test hold the guide's two new examples, run as written there (the `UNION`
  of `w` and `e`, and the nested sort, on the tests' tables of those names); no throwaway
  example was run for them.

The breaks: each of the four parts taken out alone (`distinct`'s test, `finish`'s,
`ordered_arms`, `unread`'s mark) failed all four named tests: the by-hand test,
`proof_oracle` at its seed and at seed 11, and the script tests.

Documentation:

- The guide (`docs/client/sql.md`): "`SELECT DISTINCT`" and a subquery in `FROM` say
  where each is kept; the joins section and section 5.6 say what an outer join made
  inner evaluates.
- `.claude/rules/sql.md`: the lines of `plan/block.rs` and `plan/proofs.rs`, the tests
  and the stack.
- `.claude/rules/sqltest.md`: the two tests.
- `AGENTS.md` and `docs/remaining_work.md`: the departure above, beside the gates.

`cargo test`, clippy and `cargo fmt --check` pass; `depth` on 448 KiB, 10 runs of 10.
