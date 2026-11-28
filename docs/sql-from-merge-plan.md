# A subquery in `FROM` merged into the query around it: design plan

This is a plan for the next rewrites of `db::sql`'s pass: stage 4 of the order in
`docs/remaining_work.md`, section 8 ("The order to take them in"). Today a subquery in
`FROM` is run whole into memory and scanned, and nothing of the query around it reaches
inside. Here a subquery that only picks rows and columns is **merged**: its tables stand
in the block around it, where the planner picks their indexes and orders their loops
with the rest. One that cannot be merged (it groups, is a `SELECT DISTINCT`, has a
`LIMIT`, or is a compound) has the conditions on its columns **carried in**.

```text
SELECT * FROM (SELECT * FROM orders) t WHERE t.id = 3

today                                        with this plan
scan (subquery 0) AS t                       search orders AS t
  subquery 0, in FROM, run once and held       index orders_pkey: id = 3
    scan orders
  filter: id = 3

SELECT u.name, t.total FROM users u
  LEFT JOIN (SELECT * FROM orders WHERE total > 5) t ON t.user_id = u.id

today                                        with this plan
join                                         join
  scan users AS u                              scan users AS u
  fill with NULLs                              fill with NULLs
    hold (subquery 0) AS t                       hold orders AS t
      subquery 0, in FROM, run once and held       filter: t.total > 5
        scan orders                                joining: t.user_id = u.id
          filter: total > 5
      joining: t.user_id = u.id

SELECT u.name, t.n FROM users u
  JOIN (SELECT user_id, count(*) AS n FROM orders GROUP BY user_id) t
  ON t.user_id = u.id WHERE u.id = 2

today                                        with this plan
join                                         join
  scan (subquery 0) AS t                       scan (subquery 0) AS t
    subquery 0, in FROM, run once and held       subquery 0, in FROM, run once and held
      group by user_id                             group by user_id
        aggregates: count(*)                         aggregates: count(*)
        scan orders                                  search orders
    filter: t.user_id = 2                              index orders_user: user_id = 2
  hold users AS u                                      ids: sorted
    index users_pkey: id = 2                     filter: t.user_id = 2
    joining: t.user_id = u.id                  hold users AS u
                                                 index users_pkey: id = 2
                                                 joining: t.user_id = u.id

  today's lines are `EXPLAIN`'s, run on 28 November 2026 (section 19), the `output`
  lines left out; the lines beside them are what the rules of this plan give, written
  by hand from the plans of the same statements written without the subquery, which
  were run
```

**Status:** written on 28 November 2026, and built the same day, every step; its gate at
step 3 kept by you, and its section 8 made to hold by a filter taken in turn, at your
word (the Implementation notes). No question was put to you before
it was written: every [assumption](#assumptions) is mine, each with its other choice.
You went through all twenty-two the same day, question by question, 1 and 22 first,
since they say how far the plan reaches, and then the rest four at a time, each with
its other choice beside it and an example, and confirmed every one as written. For 22
you asked that what it leaves be written into `docs/remaining_work.md` as work to do
later, and it is. A twenty-third was added afterwards, at your word, from a check of
five of them (assumption 23).
Written against `f1215e4` (stages 1 to 3 built). Section 19 says what I read, what I ran
and what I did not check. SQLite 3.50.4 was run for the choices that change what a
statement gives or how often it reads (assumptions 2 to 5 and 7) and for what it
carries in (14 and 15).

In short:

1. **A step of the pass, after the proofs** (section 3): for each subquery in `FROM` of
   a block, merge it or carry conditions into it. Where one was merged the proofs run
   again on the block as it then is, and the step again, until none is.
2. **A subquery is merged where it is one plain block** (section 5): no grouping, no
   `DISTINCT`, no window, no compound; its `ORDER BY` gone already by stage 3's rule, or
   moved to the block around where that block reads it alone.
3. **Its tables take its place among the sources** (section 6), its conjuncts stand in
   the block's list, and each column of it named in the block becomes its select item.
4. **Across an outer join** (section 7) it must be one table, and where the join fills
   it with NULLs each item named must be a bare column, which is NULL in a filled row
   as the subquery's column was.
5. **An item is copied where its column is named** (section 4), by a walk of its own,
   under a budget of nodes and of height: nested subqueries multiply copies.
6. **No condition that can fail is evaluated on more rows than the reference evaluates
   it on** (section 8): the subquery's conjuncts stand first, and a conjunct of the
   block that can fail waits for all of the subquery's tables, by stage 3's `waits`.
7. **Not merged into a block that is run for each row** (section 5): a subquery in
   `FROM` is made once a statement even inside a correlated subquery, and merged there
   its tables would be read at every run.
8. **Conditions are carried into a subquery that stays** (section 9): a copy of each
   condition on its columns alone, written or inferred through an equality, put in its
   `WHERE`, its `HAVING` or each arm of its compound. The original stays where it is.
9. **`Node`, the executor, the evaluator, the binder and `explain.rs` do not change.**
   Every rule edits a `Block` before its reads are chosen.
10. **A switch of its own for the tests** (section 3), and **an oracle of its own**
    (section 15).
11. **A block whose order reaches a value reads in row id order** where it is one
    table with no sort key (section 3): the order a scan gives, where today it follows
    its index.

Seven build steps: the switch, the walk and the step's place, a change of no behaviour;
a merge into a block of one source; a merge into a join, with a gate; conditions
carried in; inferred conditions carried in; the stack and the deliberate breaks; the
guide and the tidy-up. Every step that touches the planner stops and reports if a stack
measurement that passes today fails.

Twelve things are easy to miss:

- **A column of the subquery is a position; its item is a tree.** Naming `t.x` twice
  copies the item twice, and sixteen nested subqueries each naming the one below twice
  copy it 65,536 times. Section 4's budget refuses the merge first.
- **A subquery in `FROM` runs once a statement, wherever it stands.** Inside a
  correlated subquery it is still made once and kept by its number. So "merged" is not
  always less work, and a block run for each row merges nothing.
- **The holder is not known when the pass runs.** `finish` works it out after the pass
  today. The step works it out itself, from the block as the proofs left it, and
  applies stage 3's `unread` before it tests anything.
- **A constant item is not NULL in a filled row.** `u LEFT JOIN (SELECT user_id, 1 AS
  one FROM orders) t` gives `one` NULL for a user with no order; with `1` put where
  `t.one` is named it would give 1.
- **An `ON` cannot hold a join.** `FROM` is a flat list, and a `LEFT` join's group is
  its one table. So a subquery joined by `LEFT JOIN` merges only where it is one table.
- **A `WHERE` condition on a filled subquery is not carried in.** `u LEFT JOIN t ON ..
  WHERE t.x IS NULL` asks for the users with no row of `t`; carried inside, a user whose
  rows all have an `x` would lose them, be filled, and pass.
- **The condition carried in stays outside too.** Taken out of the block it would take
  with it the facts the proofs read and the conditions stage 1 infers from it for the
  tables beside the subquery.
- **Under a `DISTINCT`, a `UNION` or a grouping a condition goes in only in their
  collation.** Of `a` and `A`, equal in `nocase`, the subquery keeps the first met;
  `t.s = 'A'` in `binary` carried inside would keep the other.
- **The subquery's `ORDER BY` becomes the block's** where the block reads the subquery
  alone and has none, as stage 3 left it there (its assumption 4): the rows still come
  in that order.
- **A merged block may be a join of more than eight tables**, which `EXACT_TABLES`
  hands to the greedy chooser; and its held tables count against `HOLD_BYTES`, where a
  subquery's kept rows did not.
- **A test's order of loops and its lengths name the sources as written.** Nothing is
  merged under them, as stage 3 drops no source under them.
- **`merged` is taken.** `proofs::merged` and `note::Rule::Merged` are stage 3's
  aggregate written twice. This plan's code says `from`.

## 1. Terms

- **A block**, **the bind half**, **the read half**, **the pass**, **a position**: as
  in `docs/sql-planner-form-plan.md`. **A conjunct**, **an equality**, **a condition of
  constants**, **a class**, **a scope**, **inferred**: as in
  `docs/sql-conditions-plan.md`. **A group**, **a fill**, **a run**, **inside**, **a
  conjunct's place**, **waits**: as in `docs/sql-joins-plan.md`. **The block's scope**,
  **a key**, **refuses the NULLs of**, **a holder**, **the reference**, **the
  sequence**, **can fail**, **ordered**: as in `docs/sql-proofs-plan.md`. **An arm**,
  **given once**: as in `docs/sql-union-plan.md`. **A capture**, **correlated**: as in
  `docs/sql-subqueries-plan.md`.
- **The subquery**, `t`: a subquery in `FROM` (`Source::Derived`), still bound. **Its
  block**, `S`: the one block it is, where it is no compound. **The block around it**,
  `B`: the block it is a source of.
- **Merged**: `t` gone from `B`'s sources, `S`'s sources in its place, `S`'s conjuncts
  in `B`'s list, and each column of `t` that `B` names replaced by `S`'s select item.
- **Carried in**: a copy of a conjunct of `B` put among the conditions of the
  subquery, the conjunct left where it is.
- **Names**, of an item: a `Bound::Column` of `t`'s column among the operands of an
  expression of `B`, or a capture of it by a subquery of `B`.
- **Plain**, of a block: no grouping, no `distinct`, no window.
- **Filled**: `t` is a member of a group, so an outer join can give its row as NULLs:
  `t` is joined by `LEFT JOIN`, or is written before a `RIGHT JOIN`. **`t`'s groups**:
  the groups it is a member of.
- **Runs once**: a block that is evaluated at most once for a statement: the
  statement's own, an uncorrelated subquery's, a subquery in `FROM`'s. A correlated
  subquery's block, and each arm of its compound, runs for each row.

## 2. What changes, and what does not

Changes:

- `src/sql/plan/from.rs`, new: the step (section 3), the merge (sections 5 to 8) and
  what is carried in (section 9).
- `src/sql/plan/block.rs`: `pass` is a loop of the proofs and the step, and is told
  whether its block is an arm and whether it runs once; `read`, `read_compound` and
  `read_block` pass that down; `finish`'s rule for a subquery in `FROM`'s holder
  becomes a function the step calls too; and `pass` ends by marking an `ordered` block
  of one table (section 3).
- `src/sql/expr.rs`: `Bound::placed`, and the measures `nodes`, `height` and `named`
  (section 4).
- `src/sql/plan/conditions.rs`: a form of `inferred` that notes nothing, and the
  scopes of `joined` as a function the step can call (section 9, step 5).
- `src/sql/plan.rs`: `Rewrites` gains a value, and `Choices::merges()` (section 3).
- `src/sql/exec.rs`: `note::Rule` gains `FromMerged` and `Carried`, test-only as it is.
- The guide, the rules files, `docs/remaining_work.md` (section 16).

Does not change:

- `Node`, `Step`, `Reading`, `Access`, `Union`, `Group`, `Bound`, `Block`, `Conjunct`,
  `Derived`: no field, no variant. `size_of::<Bound>()` stays 64.
- The executor and the evaluator: nothing under `src/sql/exec/` but `note`, and nothing
  of `expr/eval.rs`. `explain.rs`: no new line; the text of a plan changes because the
  plan does.
- The binder, the order of refusals, every error and its span, the numbering of
  parameters, a subquery in `FROM`'s columns, names, types and collations. A subquery's
  number can go; none is added.
- A subquery in `FROM` that is not merged: made once a statement, kept by its number,
  outside `HOLD_BYTES`, scanned.
- What a statement that runs today gives, as a set of rows, and with an `ORDER BY` in
  its order (section 13).
- The reference: nothing here runs where `Choices::scanned()` is set.
- The estimate's numbers. A merged table is costed as any table of a join is.
- An `UPDATE`'s and a `DELETE`'s own `WHERE` and tail, which are no block.
- `tables`, `collections`, `magoi`, `sqlparse`, the stored formats.

## 3. Where the step stands

```text
bind half  ->  Block
                 |
              the pass  --+   the proofs (stage 3's rules, as they are)
                 |        |   the step: each subquery in FROM merged, or carried into
                 |        +-- again, where one was merged
              finish          each subquery left: its own read half, its pass included
                 |
              the read
```

- **`block::pass`** becomes a loop: `proofs::pass`, then `from::step`, which says
  whether it merged a subquery; if it did, both again. Each merge takes one subquery
  out of the statement, so the loop ends. Where the step merges nothing the proofs ran
  once, as today, and every plan no rule of this plan fires on is the plan of today.
- **The proofs go first**, because the holder is read from the block as they leave it
  (a `DISTINCT` proved away, sort keys dropped, a `LEFT` join dropped or made inner),
  and because a join they make inner is then merged as an inner one (section 7).
- **The proofs go again after a merge**, because the block has new sources and new
  conjuncts: a `LEFT` join to a merged table may now be dropped, a sort key fixed by
  the subquery's `WHERE` may go.
- **The step**, for each subquery in `FROM` of the block, in the order written:
  1. its holder, by the rule `finish` has today (`Ordered`, `From` or `Kept`), now a
     function of the block (`block::holder_in_from`);
  2. `proofs::unread` by that holder: its sort keys go under `From`, and under
     `Ordered` it is marked. `finish_all` calls it again when the subquery is read, by
     the block as it ends, and leaves out no more than that holder allows;
  3. the merge, where section 5 says; else
  4. what section 9 carries in.
- **The subquery's own pass is not run first.** The step looks at the subquery as it
  was bound, less what `unread` took. A subquery that only its own pass would make
  plain (a `DISTINCT` over a key) stays (assumption 6). A subquery left is read by
  `finish` as today, and its own pass, this step included, runs then: after anything
  was carried into it.
- **Nothing recurses.** A subquery in `FROM` of a merged subquery is a source of the
  block from then on, and the next round of the loop looks at it.
- **Last, the mark.** When the loop ends, a block marked `ordered` that has one
  source, no grouping, no `distinct` and no sort key is marked `by_row_id`, where
  `Choices::merges()` says: whether a merge left it so or it was written so
  (assumption 23). Its read is then in row id order (`group::in_row_id_order`: an
  index's ids sorted, a scan as it is), which is the order a scan gives and the
  reference has. Today such a block's read is asked nothing of its ids and gives an
  index's order where it reads by id, and a grouping further out shows a row by it
  (section 19). Every other `ordered` block is read in a stated order already: a
  grouping's and a `SELECT DISTINCT`'s rows in row id order, a sort's and a bare
  `LIMIT`'s with their ids sorted, a join's each for its order of loops, and an arm by
  `read_block`'s mark. One is left: a sort beside a `LIMIT` that an index holds, whose
  ties follow the index (section 18).
- **`pass` is told two things** it cannot read from the block, by `read_block`:
  whether the block is an arm of a compound (it is told today), and whether it runs
  once. `finish_all` knows the second where it reads a subquery: one with captures runs
  for each row, and so does each arm of its compound; a subquery in `FROM`, an
  uncorrelated subquery and the statement's own query run once.

**The switch.** `Rewrites` gains `Proofs`: stages 1 and 3 alone, a plan as it was
before this stage. `Choices::merges()` is true where `rewrites` is `On` and the
statement is not the reference; `Choices::proofs()` is true for `On` and `Proofs`;
`Choices::rewrites()` for those and `Conditions`. The step asks `merges()`, for the
merge and for what is carried in. So a test can hold a statement with this plan against
the same one with stage 3 alone, and a deliberate break can be told from stage 3's.

**Under a test's choices.** `LoopOrder::Given` and `Choices::lengths` name the sources
by their places as written. Under either nothing is merged (assumption 19); conditions
are still carried in, which moves no source.

**Each rule notes itself** (`exec::note::fired`): `Rule::FromMerged` for each subquery
merged, `Rule::Carried` for each subquery a condition went into.

## 4. An item put where its column is named

`Bound::moved` puts a position through a function. A merge needs more: a column of the
subquery becomes an expression.

**`Bound::placed(&mut self, column: &dyn Fn(usize) -> Placed<'_>)`**, with `Placed`
either `Column(usize)` or `Value(&Bound)`. It reaches what `moved` reaches, and changes
it in place:

- a `Column(p)` among its operands becomes `Column(q)`, or a clone of the value;
- a subquery's `Capture::Column(p)` becomes `Capture::Column(q)`, or
  `Capture::Alias(value)` where the value is no bare column, as `moved` makes of a
  captured value put back (`moved_capture`); an alias's value in a capture is walked;
- a row subquery's captures as `moved` does them, its columns sharing one `Arc` after;
- a subquery's own expressions are not touched, and neither is a value it has put in:
  the values it is given are over the block's row already.

It is a loop over a list of its own and does not recurse. `moved` with no `outer` is
`placed` with no value, and may be written as a call of it.

**A form left with constants alone is folded.** The binder leaves no form whose
operands are all constants: it evaluates one when the plan is made and keeps the value,
or leaves it to fail at a row where it fails (`fold`). A constant item put in place
makes such forms: with `1 AS one`, `t.one = 1` is `1 = 1` and `c = t.one + 1` is `c = 1
+ 1`. Each is folded by the binder's rule, from the constant put in up to the first
form that has another operand, so that `c = 2` is a condition an index answers, `1 = 1`
is a constant conjunct, and neither can fail. One that fails when folded is left as it
is, to fail at a row, as the binder leaves it.

**Three measures**, each a loop: `Bound::nodes()`, how many nodes it has, a subquery
counted as one; `Bound::height()`, the levels of its tallest path; and
`Bound::named(&self, out)`, each column it names with the depth it stands at in the
tree, a capture at depth 0.

**The budget.** Before a merge changes anything it counts, over every naming of a
column of `t` whose item is neither a bare column nor a constant:

- the nodes copied: the item's `nodes()`, once for each naming. A merge that would copy
  more than `MERGE_NODES` (1,024) is not made;
- the height: the depth the naming stands at, and the item's own height. A merge that
  would leave a tree taller than `MERGE_HEIGHT` (128, the height the parser lets an
  expression be written) is not made.

A bare column and a constant are put in place with no copy, and count nothing. So a
merge never makes a tree taller than a statement could write, and sixteen nested
subqueries add 16,384 nodes at most. The same budget holds for the copies section 9
carries in, counted for each block a copy goes into, each arm of a compound its own:
the nodes of the copies, each condition whole with its items in place, and the height
of each. So what is carried into a compound grows with its arms, which the statement
wrote, and into no arm past the budget. Neither number is measured (assumption 9).

**An item that holds a subquery is not put in place** where the block names it: the
subquery is not merged (assumption 8). Its copies would share one number, and a
correlated one would run once for each naming. An item the block does not name may
hold anything: it is dropped with the subquery, unread.

## 5. Which subquery is merged

A subquery `t` in `FROM` of `B` is merged where all of these hold:

| | Rule | Why |
| --- | --- | --- |
| 1 | `Choices::merges()`; no order and no lengths given by a test | Section 3 |
| 2 | `B` runs once | Its tables would be read at every run, where its rows are made once today (assumption 5) |
| 3 | It is one block, `S`, not a compound | A compound's rows are not a join's (section 9 carries into its arms) |
| 4 | `S` is plain: no grouping, no `distinct`, no window | Each decides its rows before the block around sees them |
| 5 | `S` has no sort key left after `unread`; or its holder is `Kept` and `B` is no arm of a compound | Section 6, "Its sort keys" |
| 6 | `S` has no `RIGHT` join; and where `t` is joined by `LEFT` or `RIGHT JOIN`, `S` has one source | Section 7 |
| 7 | Where `t` is joined by `RIGHT JOIN` and `S` has a conjunct, no `RIGHT JOIN` is written after `t` | Section 7, "Where its conjuncts stand" |
| 8 | Where `t` is filled: every item named anywhere but in a conjunct inside every one of `t`'s groups is a bare column of `S`'s row | Section 7, "A filled row" |
| 9 | Every item `B` names is a bare column, a constant, or an expression that holds no subquery | Section 4 |
| 10 | The copies are within the budget | Section 4 |
| 11 | `S` has no conjunct that reads no column and is not a constant, once folded | Section 8 |

Not asked: what `B` is. It may group, be a `SELECT DISTINCT`, have a window, be an arm
of a compound, hold other subqueries, join `t` to anything.

`S`'s sources may be tables, system tables and subqueries in `FROM`, which the next
round looks at. Rule 5's holder is stage 3's: under `From` (`B` joins `t` or sorts, and
neither groups nor is a `SELECT DISTINCT`) the keys went with `unread`; under `Ordered`
(`B` groups, is a `SELECT DISTINCT` or is ordered) they stay, and a subquery with keys
there is not merged, so that its order still reaches the values it reached (stage 3's
assumption 4 and its review). A subquery with no key merges under any holder
(assumption 4).

What is done for a subquery that fails a rule:

| Fails | Done |
| --- | --- |
| 1 (the switch off) | Nothing: the plan of stage 3 |
| 1 (a test's order or lengths), 2, 5 to 11 | Conditions carried in, where `S` has no window |
| 3 | Conditions carried into each arm |
| 4, a grouping or a `distinct` | Conditions carried in |
| 4, a window | Nothing |

## 6. What a merge does

`t` stands at place `w` of `B`'s sources, its columns from `s` in `B`'s row, `n` of
them. `S` has `k` sources and a row of `m` columns.

- **The sources.** `S`'s sources take `t`'s place, in their order. `S`'s first takes
  how `t` was joined; the others keep how they are joined. `starts` is made again.
- **`S`'s expressions** are put through `moved`, each position `p` to `s + p`: its
  conjuncts, the items `B` names, its sort keys.
- **`B`'s expressions** are put through `placed`: a position before `s` stays; a column
  of `t` becomes `S`'s item for it; a position after `t`'s columns moves by `m - n`,
  an aggregate's place after the row among them. In the items, the conjuncts, the keys
  of the grouping, each aggregate's argument, the `HAVING` and the sort keys. A form
  a constant item leaves with constants alone is folded (section 4).
- **The conjuncts.** `S`'s go at the head of `B`'s list, in `S`'s order: before every
  conjunct of `B` (section 8). An earlier `ON` of `B` can read `t` through an alias,
  so no later place in the list is before every reader. A conjunct's place in the
  loops is by what it reads, and the list's order decides only which of two at one
  place is evaluated first. An `ON`'s conjunct of `S` keeps its source, now at its
  new place; a
  `WHERE`'s is given the `on` section 7 says. In `B`'s own, an `on` after `w` moves by
  `k - 1`; `reads` is made again (`conditions::reads_of`); a place a conjunct waits for
  moves likewise, and `w` itself becomes every place of `S`'s sources. Section 8 adds
  to `waits`.
- **Its sort keys.** Where `S` has keys left and rule 5 let it through, `B` has none,
  reads `t` alone and is no arm: they become `B`'s `order`, moved as above. The rows
  come in the order they came in: the subquery sorted its rows and the block gave them
  as read; now the block sorts them, by the same keys, after its own `WHERE`. A
  `LIMIT` of `B` then takes the first of that order, as it did.
- **What a merged source goes by**, for the text of an `EXPLAIN` alone (the alias a
  `Source::Table` and a `Source::System` hold): where `S` has one source, `t`'s alias,
  so that the block's expressions read as they were written (`t.total > 5`); where it
  has several, each its own name, or `<t's alias>_<its name>` where a source of `B`
  goes by that name already, without regard to case, numbered `_2` on past a name
  taken (assumption 21).
- **What goes.** `t`'s `Derived` and its number; each item of `S` that `B` does not
  name, a subquery in it with it, unread; `S`'s `ordered` mark.
- **`B`'s marks.** `by_row_id` is left as it is: an arm's is made again after the pass
  (`read_block`), and one stage 3 set says what it said. `ordered` is `B`'s own.

A block of one source whose subquery had one source is a block of one source, read by
`block::one`: an index for its `WHERE`, the tail reaching the read. Any other is read
by `join::read`.

```text
SELECT t.total FROM (SELECT * FROM orders WHERE total > 5) t
  WHERE t.user_id = 1 ORDER BY t.at LIMIT 1

today                                        with this plan
limit 1                                      limit 1
  sort at                                      sort at
    scan (subquery 0) AS t                       search orders AS t
      subquery 0, in FROM, run once and held       index orders_user: user_id = 1
        scan orders                                ids: index order
          filter: total > 5                        filter: total > 5
      filter: user_id = 1
```

## 7. Outer joins

`FROM` is a flat list (`docs/sql-joins-plan.md`, section 3): a `LEFT` join's group is
its one table, a `RIGHT` join's is everything written before it. A merge must leave a
list that reads as the statement did.

**Where the subquery may hold a join.** Where `t` is the first source, or joined by a
comma, `CROSS JOIN` or `JOIN`, `S`'s sources stand in a row in the list: `x JOIN (a
JOIN b ON r) t ON q` is `x JOIN a ON q JOIN b ON r`, since `r` reads `a` and `b` alone
and `q` is placed by what it reads, wherever it is written. A `LEFT` join inside `S`
keeps its group, its one table. Where `t` is written before a `RIGHT JOIN`, all of
`S`'s sources are members of that join's group, as `t` was. Not merged:

- a subquery joined by `LEFT` or `RIGHT JOIN` that holds a join: its `ON` would have to
  hold the join;
- a subquery that holds a `RIGHT JOIN`: its group is everything before it in `S`, and
  in `B`'s list it would be everything before it in `B`.

Stage 3 runs first: where the `WHERE` refuses the NULLs of a `LEFT`-joined subquery,
the join is inner by the time the step looks, and a subquery that holds a join merges.

**Where its conjuncts stand.** A conjunct of `S`'s `WHERE` must be evaluated inside
exactly `t`'s groups: for a row of `t` an outer join is matching, and not for the
joined row after its fill. `Layout::inside` reads that from a conjunct's `on`:

| `t` is | Its `WHERE`'s conjuncts are given |
| --- | --- |
| first, or joined by a comma, `CROSS JOIN` or `JOIN`, no `RIGHT JOIN` written after it | `on: None`: the block's `WHERE` |
| the same, a `RIGHT JOIN` written after it | `on: Some(w)`: inside each `RIGHT` join's group after it, as `t` is |
| joined by `LEFT JOIN` | `on: Some(w)`: its own `ON`'s |
| joined by `RIGHT JOIN`, none written after it | `on: None`: `t` is the side kept, and a row of it the `WHERE` refuses must go, not be filled |
| joined by `RIGHT JOIN`, another written after it | no `on` says it: not merged (rule 7) |

Why the third line is right: `x LEFT JOIN (SELECT * FROM a WHERE p) t ON q` gives each
row of `x` with each row of `a` that `p` keeps and `q` matches, or with NULLs where
there is none; `x LEFT JOIN a ON q AND p` says the same.

**A filled row.** Where an outer join fills `t`, every column of `t` is NULL in the
filled row. After a merge the columns of `S`'s tables are NULL there, and an item is
evaluated over them: a bare column gives NULL, as `t`'s column did; `1`, `coalesce(x,
0)` and `x IS NULL` do not. So rule 8: where `t` is filled, each item named where a
filled row can be seen is a bare column. A conjunct inside every one of `t`'s groups
(its own `ON`, the `ON` of a `RIGHT` join after it) sees only rows the tables gave,
and may name any item. SQLite merges such a subquery whatever its items are, and gives
the NULL (section 19); that needs a form of expression that asks whether its row was
filled, which is left (section 18, assumption 7).

## 8. Conditions that can fail

**No condition that can fail is evaluated on more rows than the reference evaluates it
on**, for the reference's order of loops, as stage 3 holds (its section 13 and
assumption 2). The reference makes the subquery's rows first: every conjunct of `S` is
TRUE of a row before the block around evaluates anything on it. Merged, the two lists
are one, and a conjunct is placed by the tables it reads.

- **`S`'s conjuncts stand before `B`'s** in the list (section 6). In a block of one
  source the filter is the `AND` of the list in its order, which stops at the first
  that is not TRUE. In a join, the conjuncts at one table are evaluated in the list's
  order, the table's own and then the joining ones (`join::steps`).
- **Where `S` has several sources**, a conjunct of `B` that reads one of them could be
  placed at that table, before a conjunct of `S` that waits for another. So each
  conjunct of `B` that can fail (`Bound::fails`, asked once its items are in place)
  and reads `t`, or reads no column, is given `waits`: every source of `S`. `places`
  puts it at the latest of them, a joining conjunct there, after `S`'s in the list's
  order. One that cannot fail is free, and is the one an index answers.
- **Where `S` has one source**, nothing waits but this: a conjunct of `B` that read
  `t` and, its items in place, reads no column of `S` any more (it named constant
  items alone) and still can fail (`10 / t.zero > 1`, which fails when folded). Left
  free it would be placed at the first table of the loops, on rows that met no row of
  the subquery; it waits for `S`'s source. Any other conjunct of `B` is that
  table's own after `S`'s, in the list's order, and a read may take it. Rule 11 is what
  makes that enough: a conjunct of `S` that reads no column and is no constant (it
  holds an uncorrelated subquery, or is a form of constants that fails when it is
  folded) would be placed away from `S`'s table, so such a subquery is not merged.
- **`S`'s own conjuncts** are evaluated on no more rows than `S` evaluated them on:
  `S`'s sources keep their order among themselves in the order written, and `B`'s
  conjuncts beside them only keep fewer rows.
- **Items.** Today every item of `S` is evaluated for every row `S` keeps. Merged, an
  item is evaluated where it is named, for the rows that reach the naming, and one
  named nowhere is not evaluated. Only evaluations are taken away.

A new order of the loops evaluates other rows, as any change of the order does today.

## 9. Conditions carried in

For a subquery in `FROM` that the step did not merge, and whose blocks have no window.

**Which conditions.** A candidate is a condition that is true of every row of `t` the
block uses, and says so of `t` alone:

- a conjunct of `B` that is inside exactly `t`'s groups, reads `t` alone and waits for
  nothing. For a `t` no outer join fills, that is the block's scope. For a filled `t`
  it is its own `ON`, never the `WHERE`: `u LEFT JOIN t ON .. WHERE t.x IS NULL` keeps
  the rows of `u` with no row of `t`, and with the condition inside the subquery a row
  of `u` whose rows of `t` all have an `x` would be filled and pass;
- a condition stage 1's inference copies onto a column of `t` in that scope
  (`conditions::inferred`, in a form that notes nothing): `t.user_id = u.id AND u.id =
  2` gives `t.user_id = 2`. For a scope of one group, with the conditions stage 3 lends
  it (`conditions::lent`). Step 5; the read half infers it again for the block, where
  it is the filter of the subquery's scan, as today.

and it is carried in where, besides:

- it holds no subquery and reads no captured value (carried in, a captured value would
  make the subquery correlated, and it is made once);
- with each item it names in its place, and folded as section 4 says, it cannot fail
  (`Bound::fails`), so that it may be evaluated at any place among the subquery's own
  (in an arm whose item is the constant `'u'`, `t.kind = 'a'` is the constant FALSE);
- it is within section 4's budget, for each block it goes into;
- it is not the same (`Bound::same`) as a conjunct the subquery holds, so that a
  second round carries nothing twice.

**Into what.**

| The subquery's block | The copy goes |
| --- | --- |
| Plain | Among its `WHERE`'s conjuncts, after them |
| A `SELECT DISTINCT`, no grouping | The same, where the collation rule holds against its `distinct` |
| A grouping with a `GROUP BY`, the condition on a key (`conditions::on_a_key`'s test: one bare key column against constants, every comparison in the key's collation) | Among its `WHERE`'s conjuncts |
| A grouping, any other condition | `AND`ed to its `HAVING`, over the group row |
| A grouping that is a `SELECT DISTINCT` too | As the two lines above, where the collation rule holds against its `distinct` |
| A compound with no window | Into every arm by the arm's shape, each arm's own item in place; for a plain `UNION`, where the collation rule holds against the compound's `by`; into every arm or into none |
| Any, with a window | Nowhere: a `LIMIT` counts the rows before the condition |

**The collation rule.** A `DISTINCT`, a plain `UNION` and a grouping keep one row of
those equal in their collations: the first met. A condition may go below them only
where it gives one answer for rows they hold equal: every TEXT column it names is
compared, in every comparison of it, by the collation the `DISTINCT`, the `UNION` or
the key compares that column by. A column of another type has one collation. (The
forms that cannot fail are comparisons, `BETWEEN`, `IN` of a list, `IS NULL`, `IS
TRUE` and their `NOT`, `AND` and `OR`: each reads a value through a comparison or not
at all.)

**The original stays.** The conjunct is left in `B`, and is the filter of the
subquery's scan as today, on the rows that still come. Taken out, it would take from
`B` the facts stage 3 reads (a fixed column, a refused NULL) and the conditions stage 1
infers from it for the tables beside the subquery (assumption 12).

**What the subquery's read then does** is what it does for a condition written there:
its own pass, this step carrying further down into a subquery of its own; stage 1's
rewrite, which moves a `HAVING` on a key of one table to the `WHERE`; the index.

```text
SELECT * FROM (SELECT id, name FROM users UNION ALL SELECT user_id, bio FROM profiles) t
  WHERE t.id = 1

today                                        with this plan
scan (subquery 0) AS t                       scan (subquery 0) AS t
  subquery 0, in FROM, run once and held       subquery 0, in FROM, run once and held
    union all                                    union all
      arm 1                                        arm 1
        scan users                                   search users
      arm 2                                            index users_pkey: id = 1
        scan profiles                                  ids: sorted
  filter: id = 1                                   arm 2
                                                     search profiles
                                                       index profiles_pkey: user_id = 1
                                                       ids: sorted
                                               filter: id = 1
```

## 10. The estimate and the order of the loops

A merged table is a source as any other: `choose::lengths` reads its length, the
estimate weighs its conjuncts, the chooser orders it with the tables beside it and
picks a lookup or a hold for it. `derived_length`'s 1,000 rows no longer stand for it.
A block of one source still reads no length when it is planned.

So orders of loops move: wherever a join holds a subquery that merges, the plan is
chosen again over more tables. The estimate can now start the loops from a table that
was inside the subquery, or look one up for each outer row, where the subquery was
made once and held. Whether each such plan is the better one is the estimate's word,
with the numbers it has (stage 5 gives it more). Step 3 lists every join plan of the
suite that moved, and that is its gate.

Two limits meet more tables than they did: past `EXACT_TABLES` (8) a run is ordered
greedily, and a merged table that is held counts against `HOLD_BYTES`, read again for
each outer row past it, where the subquery's rows were kept outside the budget and
read again from memory. That is what the same statement written without the subquery
costs today. The gate cannot show it: the suite's tables are a few rows, and it lists
the plans that moved, not what a plan costs on a large table.

## 11. Writes

An `UPDATE`'s and a `DELETE`'s own `WHERE` and tail are no block and have no `FROM`. A
subquery in any expression of a write, and an `INSERT`'s query, are blocks: every rule
applies. An `INSERT` from a query whose subquery was merged can insert the same rows in
another order, so they take other ids (section 13). Its rows are gathered before the
one call that writes them, as today, so a subquery on the table written reads what was
there.

## 12. A subquery that stays

For a subquery not merged nothing else changes: it is made once a statement when its
source is first read, kept by its number, held where it is a later table of a join. Its
rows are fewer where a condition was carried in. A subquery in `FROM` of a correlated
subquery is of this kind always (rule 2): its conditions of constants are carried in,
and the correlating condition, which reads a captured value, is not.

## 13. What a statement gives

- **Its rows are the reference's**, as a set with each row as often, wherever the
  reference runs without an error; and for an order of loops the reference cannot
  have, wherever both run, for a statement whose rows do not rest on their order, as
  stage 3 has it (its section 17).
- **A statement runs wherever its reference runs**, for the reference's order of
  loops (section 8).
- **A statement that fails today may run**: an item of a merged subquery that nothing
  names is not evaluated; one named is evaluated only for the rows that reach it; a
  row a condition carried in refuses is not evaluated further inside the subquery.
- **The sequence**, rule by rule:

| Rule | The sequence |
| --- | --- |
| A condition carried into a grouping, a `SELECT DISTINCT`, a sorted subquery, a compound of arms each on one table | The same |
| A condition carried into a plain subquery with no sort key, or a compound with an arm that joins | The subquery's rows as its read now gives them: an index's, or the loops' |
| A subquery merged, the block left with one table, no sort key | A plain query's: the read's order, and a `LIMIT` with no `ORDER BY` takes the rows of lowest id, where it took the first the subquery's read gave |
| A subquery merged, its sort keys the block's | The same, but ties, which come as the block's read gives them |
| A subquery merged, the block a join | The loops', chosen again |
| A subquery merged under a grouping or a `SELECT DISTINCT` | The same sequence of groups; a group's shown column, a REAL `sum` and the row a `DISTINCT` keeps follow the read. Where the block that groups is left with one table, the row id order, which is the reference's: today they follow the subquery's read, an index's order where it reads by id, so a value can change from today's to the reference's (section 19). For a join the loops |
| A block marked `ordered`, of one table with no sort key, merged into or not | Its rows in row id order, where today they come as its read gives them: a value further out can change from today's to the reference's |

  With an `ORDER BY` whose keys leave no tie, every statement gives the sequence it
  gives today.
- **The text of an `EXPLAIN` changes** for every statement a rule fires on.

The guide promises none of these orders (`docs/client/sql.md`, section 4: "no order is
promised", "the order is the planner's"). It also says what this build does with a
subquery in `FROM`, and those lines are rewritten (section 16).

## 14. The stack

The step is a function of its own, not inlined, a loop over the block's sources;
`placed` and the three measures are loops over lists of their own. Nothing recurses over
an expression or over the subqueries nested in `FROM`: the pass's loop takes them a
round at a time. `pass`'s frame, under every level of subqueries, gains the two flags.

A merge clones items. The budget keeps each clone under 128 levels and the block's
trees no taller than a statement could write, so the derived `Clone` goes no deeper
than it does for a statement today. An alias's copy made by the binder can be some 250
levels: an item that tall is named nowhere by a merge (it fails the height at any
depth), so the subquery stays.

`depth` gains: subqueries in `FROM` nested 16 deep, each plain with a `WHERE`, which
merge to one block; the same, each item `x + 1` of the one below; the tallest item
(a chain of 126 `+`) named once at the top of an expression, which merges, and named
inside the tallest chain, which does not; an item naming the column below twice,
nested 16 deep, which the budget stops; a join of 16 subqueries each of one table; a
condition carried through 16 groupings nested, and into a compound of 2,000 arms; a
`LEFT`-joined subquery merged whose `WHERE` is the tallest chain. Every step that
touches the planner measures on 448 KiB, 10 runs of 10, and stops if a shape that
passes today fails.

## 15. Tests

**An oracle of its own**, `from_oracle` (`FROM_ORACLE_SEED`, `FROM_ORACLE_N`), on
`proof_oracle`'s tables, which have keys. It draws a statement over two or three
sources, joined as `join_oracle` joins them, with a `WHERE`, and at random a grouping,
a `DISTINCT`, sort keys and a window; then puts a subquery in `FROM` where each source
stands, one of: every column; columns left out, moved and renamed; an item that is an
expression of `model`'s, a constant, or one that divides; a `WHERE` of `oracle`'s, one
that can fail among them; sort keys, with a window and without; a `DISTINCT`; a
grouping by a key and by another column, with a `HAVING`; a join of two tables, inner
and `LEFT`; a compound of two arms, `UNION` and `UNION ALL`; a column of `k4`'s
`nocase` key compared in `binary`; a subquery in `FROM` of its own. Each statement is
run three ways: the reference; `Rewrites::Proofs`; and `Rewrites::On` at the factors
and reads the other oracles use.

- The rows of the three are one set, each row as often; for a statement whose values
  rest on the order of its rows, where a rule changed that order, the columns that do
  not.
- Where no rule of this plan fired, the text of `On`'s plan is `Proofs`'.
- Where one fired: with no window the set is enough; with a window, each row given is
  one of the rows of the statement without its window, the count is the window's, and
  the rows are in the order of the statement's sort keys.
- With the order of loops the reference has, `On` fails only where the reference
  fails.
- Each rule's count is asserted above zero, and each shape that must not merge is
  asserted to have merged nothing: a window; a grouping; a `DISTINCT`; a compound; a
  join under a `LEFT JOIN`; a constant item read past a `LEFT JOIN`; sort keys under a
  grouping around; an item named that holds a subquery; a block run for each row. And
  each that must carry nothing: beside a window; a `WHERE` on a filled subquery; the
  other collation under a `DISTINCT`; a condition that can fail; one with a captured
  value.
- `check_known` on every statement.

**The oracles there are.** Each plans with `Rewrites::On`, so the rules fire on the
subqueries in `FROM` they draw already: `sub_oracle`'s share in `FROM`, and
`union_oracle`'s compound in `FROM`, whose conditions are carried into the arms. Each
counts the two rules. `join_oracle`'s generator puts a plain subquery where a source
stands, for a share, so that its third and fifth checks hold a merged join against the
reference; nothing merges under its orders given. `proof_oracle`'s rule that `On`
gives `Conditions`' sequence takes this plan's rules among those that change one.

**By hand** (`src/sql/tests/from.rs`): `placed` over `model`'s random expressions,
each column given a random expression, against the evaluator on the items' values, the
same value or the same error at the same span; over each kind of capture; a constant
put in place, folded, and a conjunct of constant items that fails when folded, which
waits; `nodes`, `height` and `named`; the switch; each rule of section 5
by its plan's text against
`Rewrites::Proofs`' rows at three factors, with the shape beside it that does not
merge; rows read by `exec::note` (the opening's first statement reads one row); a
subquery of three tables merged into a join of three, its positions and its `on`s;
each line of section 7's table against the rows of `Proofs`, a constant item past a
`LEFT JOIN` among them; `waits`, by an item that divides by a column, on rows where
the division fails only for rows the subquery's own join refuses, at both orders; the
sort keys moved, and not into an arm; the names in the text; the budget, at its edge
either side; three subqueries nested, merged to one block in three rounds; a subquery
in `FROM` of a correlated subquery, run once still (`exec::note`'s count); each line of
section 9's table by the subquery's plan, and each condition not carried; a condition
inferred through an equality carried in, and one lent to a `LEFT` join's `ON`; nothing
carried twice; an `ordered` block of one table marked, one that stays (a constant
item past a `LEFT JOIN`) and one a merge left so, by `ids: sorted` in its plan and by
the row a grouping around it shows, against the reference at three factors.

**Against SQLite**: `sub_sqlite` and `outer` gain statements of sections 5, 7 and 9
with the rows SQLite 3.50.4 gave, as sets: a `WHERE` inside a `LEFT`-joined subquery, a
constant item and a `coalesce` past a `LEFT JOIN`, an expression item, a grouping and a
`UNION` with a condition around them.

**Script files**, in the folders there are (assumption 20): the statements and their
rows in `sqltests/subqueries/from.sqltest`, `union.sqltest` and `sqltests/joins/`;
each rule's plan pinned in `sqltests/explain/subqueries.sqltest`, the files there
pinned again where a rule fires on them.

**Edited expectations.** Plans change. Found by a search today, each to be planned
with `Rewrites::Proofs` where it is about the subquery as a source, or its expectation
edited: `tests/derived.rs` (its plan is matched as `Source::Derived`, and it counts the
subquery run once), `tests/join_order.rs` (a `Derived` among its sources),
`tests/explain.rs` (two texts of a subquery in `FROM`), `tests/proofs.rs` (one),
`sqltests/explain/subqueries.sqltest` (one), and `depth`'s three shapes in `FROM`.
`tests/block.rs` plans its halves with `Rewrites::Conditions` (its `halves`) and
stands. The plan of an `ordered` subquery of one table that stays gains `ids: sorted`
(section 3's mark), in `tests/proofs.rs` and `proof_oracle`'s `ordered` shapes where
they pin a text. Of the script files that hold a subquery in `FROM`, read and not
run: the two
of `subqueries/from.sqltest` that pin an order (`... ORDER BY total DESC) t`) keep it,
the keys the block's; its `GROUP BY` over two sorted subqueries nested, and
`select/distinct.sqltest`'s grouping over a `SELECT DISTINCT`, are not merged and keep
their values; the others pin no order. Each step lists the
tests whose expected plan or sequence it edited, with the rule that moved each; an
edit no rule accounts for stops the step.

**Deliberate breaks**, each made, seen to fail a named test, and put back (step 6):

| Break | Fails |
| --- | --- |
| A subquery with a `LIMIT` merged | `from`; `from_oracle` |
| A subquery that groups merged, its `GROUP BY` dropped | `from`; `from_oracle` |
| A `SELECT DISTINCT` subquery merged | `from`; `from_oracle` |
| The subquery's `WHERE` given `on: None` under a `LEFT JOIN` | `from`; `from_oracle`; `outer` |
| The subquery's `WHERE` given `on: Some(w)` under a `RIGHT JOIN` of its own | `from` |
| A constant item put in place past a `LEFT JOIN` | `from`; `from_oracle`; `outer` |
| A subquery that holds a join merged under a `LEFT JOIN` | `from`; `from_oracle` |
| A position after the subquery's columns not moved | `from`; `from_oracle` |
| An aggregate's place not moved | `from`; `from_oracle` |
| A capture of the subquery's column left a column | `from`; `sub_oracle` |
| The block's conjuncts listed before the subquery's | `from`, a plan failing where the reference runs |
| `waits` not given to a conjunct that can fail | `from`; `from_oracle` |
| Sort keys left under a grouping around dropped by the merge | `from`; `from_oracle` |
| Sort keys moved into an arm | `from`; `union_oracle` |
| A merge into a block run for each row | `from`, the count of rows read |
| The budget not asked | `depth` |
| A merge under an order given | `join_oracle` |
| An `ordered` block of one table not marked | `from`, the row a grouping shows at a factor that reads by id |
| A condition carried in beside a `LIMIT` | `from`; `from_oracle` |
| A `WHERE` condition carried into a filled subquery | `from`; `from_oracle` |
| A condition in `binary` carried below a `DISTINCT` in `nocase` | `from`; `from_oracle` |
| A condition carried into one arm of two | `from`; `union_oracle` |
| A condition on an aggregate put in the `WHERE` | `from`; `from_oracle` |
| A condition with a captured value carried in | `from`; `sub_oracle` |
| A condition that can fail carried in | `from_oracle`, a plan failing where the reference runs |
| The original taken out of the block | `from`, a table beside the subquery read without its inferred condition |

## 16. Documentation

- **`docs/client/sql.md`**: section 4, "Subqueries", the paragraph on a subquery in
  `FROM` (when it is merged and when it stays; "it has no index and is read whole" and
  its example; its `ORDER BY`; how often it is made; the estimate's 1,000 rows, for one
  that stays; its rows in row id order where their order decides a value further out
  and it is one table with no `ORDER BY`); "The order of the rows" and the `LIMIT` with
  no `ORDER BY`; the joins
  (a subquery across an outer join, where a conjunct that can fail is evaluated);
  compounds (a condition around one in `FROM`); section 5.6 (an item of a merged
  subquery is evaluated where it is named); the plan's `Debug` form (`Derived` for one
  that stays); the lines of an `EXPLAIN` (no `subquery <n>, in FROM` line for one
  merged; what a merged table goes by); the list of what is not there (a subquery in
  `FROM` merged, the `WHERE` around it carried inside, a `WHERE` around a compound
  carried into its arms come off it; what section 18 leaves goes on it). Each new claim
  is run as `.claude/rules/client-guide.md` says.
- **`.claude/rules/sql.md`**: this plan among its plans; a line for `plan/from.rs`;
  the lines of `plan/block.rs` (`pass`), `plan.rs` (`Rewrites`), `expr.rs` (`placed`,
  `nodes`, `height`, `named`) and `plan/conditions.rs`; the tests; "Adding a form of
  expression"
  (its operands in `parts!` serve `placed` and the measures); the stack.
- **`.claude/rules/client-guide.md`**: the rules of this plan among the changes that
  update `sql.md`.
- **`CLAUDE.md`**: the plan out of "Plans not built yet".
- **`docs/remaining_work.md`**: its opening and section 1; section 8's stage 4 and the
  points it names ("A subquery in `FROM` is read whole", "A `WHERE` around a compound
  in `FROM` carried into its arms"), built or left; section 5's entries that name
  them; section 7's views, which waited for this.

## 17. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo
fmt`. No step makes a commit. Each step that touches the planner measures `depth` on
448 KiB, 10 runs of 10.

1. **The switch, the walk and the step's place.** `Rewrites::Proofs`,
   `Choices::merges()`; `Bound::placed`, `nodes`, `height`, `named`; `pass` as a loop,
   told
   whether its block is an arm and runs once; `block::holder_in_from`; `from::step`,
   which applies `unread` and does nothing else; `note::Rule`'s new values.
   - Tests: `from`, for section 4's walk and its measures.
   - Done when: the checks pass and no expectation was edited.
2. **A merge into a block of one source.** Sections 5 and 6 for a `t` that is its
   block's one source: the subquery of one table or of several, its sort keys, the
   names, the budget, section 8 for a subquery that holds a join; section 3's mark of
   an `ordered` block. `from_oracle`'s tables and generator.
   - Tests: `from`; `from_oracle`; `sub_oracle`.
   - Done when: the checks pass, and every edited expectation is listed with its rule.
3. **A merge into a join.** Section 7, and section 8's `waits` for the block's own
   conjuncts; `join_oracle`'s share.
   - Tests: `from`; `from_oracle`; `join_oracle`; `outer`.
   - Done when: as step 2. **Gate:** every join plan of the suite whose order of
     loops or reads moved, with what moved it, for you to keep or to change the rule.
4. **Conditions carried in.** Section 9, the written conjuncts.
   - Tests: `from`; `from_oracle`; `union_oracle`.
   - Done when: as step 2.
5. **Inferred conditions carried in.** `conditions::inferred` in a form that notes
   nothing; `joined`'s scopes and `lent` as a function the step calls.
   - Tests: `from`; `from_oracle`; `conditions`, whose own cases stand.
   - Done when: as step 2.
6. **The stack and the deliberate breaks.** Section 14's shapes; every break of
   section 15.
   - Done when: `depth` passes on the 1 MiB it runs on and on 448 KiB, 10 runs of 10,
     every shape that passes today; every break was made and put back, each file then
     compared with a copy made before.
7. **The guide, the rules files and the tidy-up.** Section 16.

Step 3 rests on step 2. Step 4 rests on step 1 alone, and step 5 on step 4; either can
be left out and the merge stands.

## 18. Later, and not part of this plan

Of what `docs/remaining_work.md`, section 8, gives stage 4:

- **Views.** `CREATE VIEW` stores a query; a view named in `FROM` is then a subquery
  in `FROM`, and is merged or carried into by these rules. The statement, the stored
  form and the names are a plan of their own (`docs/remaining_work.md`, section 7).
- **The rows not held where the subquery is the first table of the loops** ("A
  subquery in `FROM` is read whole"): a subquery that stays is a grouping, a
  `DISTINCT`, a window or a compound, each of which holds its rows to make them; with
  "What is held" (section 8, "Outside the order").

And what this plan's own rules stop short of:

- **A merge into a block run for each row**, which reads the subquery's tables at
  every run: where an index answers the correlating condition it is far less work,
  where none does it is more. With stage 5's numbers, or after stage 6 has made the
  subquery around it a join. And **a condition with a captured value carried in**,
  which wants the subquery's result kept by its captured values.
- **A subquery its own pass would make plain**: a `DISTINCT` proved away, sort keys
  that order nothing under a grouping around. The block around would run the
  subquery's pass first.
- **An item past an outer join that is no bare column**: a form of `Bound` that is NULL
  where its source's row was filled, and an arm of the evaluator, as SQLite has.
- **An item that holds a subquery** put in place, its copies under one number.
- **A subquery that holds a join under a `LEFT` or `RIGHT JOIN`**, and one that holds
  a `RIGHT JOIN`: a layout that is not a flat list.
- **A compound merged**: a `UNION ALL` in `FROM` of a block that only picks from it,
  made a compound of the block over each arm, as SQLite does.
- **A subquery with a window** merged where the block around only passes its rows on;
  and a `LIMIT` of the block around carried into a subquery.
- **A condition that can fail carried in**, with a place among the subquery's own.
- **A constant conjunct that reads nothing**: `1 = 2` folded to FALSE still scans its
  table, as `WHERE FALSE` does today (`docs/remaining_work.md`, section 8, stage 1's
  leftovers), so an arm a carried condition rules out is read and gives no row.
- **The columns nothing names** of a subquery that stays, not made.
- **A subquery in `FROM` alike another**, made once for both.
- **The estimate of a subquery that stays**: 1,000 rows whatever was carried in; stage
  5.
- **Stage 1's rules seen by the step**: a condition an `OR`'s factor would give is not
  carried in, since that rewrite runs in the read half.
- **Ties of a sort read in an index's order, under a block whose order reaches a
  value**: `SELECT g, name FROM (SELECT * FROM t ORDER BY a LIMIT 2) s GROUP BY g` reads
  an index on `(a, b)` in its order, so rows equal in `a` come by `b`, where a scan and
  its sort leave them by row id, and the group shows another row (run: section 19).
  The order plan promises no order of ties; holding this one would give up the index's
  order, and its early stop, under such a block.

## 19. What I checked

**Read:** `CLAUDE.md`; `docs/remaining_work.md`, its opening and section 8 whole;
`.claude/rules/sql.md`, whole, and `client-guide.md`; `docs/sql-proofs-plan.md` to its
Implementation notes; `docs/sql-planner-form-plan.md`, sections 4 to 10, 16 and 17 and
its assumptions; `docs/sql-subqueries-plan.md`, sections 10 and 20;
`docs/client/sql.md`, the paragraphs on a subquery in `FROM` and on a `DISTINCT`
proved away; in `src/sql/`, whole: `plan/block.rs`, `plan/proofs.rs`, `plan/known.rs`,
`plan/query.rs`, `plan/join.rs`, `plan.rs`; in part: `expr.rs` (`Bound`, `RowForm`,
`Capture`, `moved`, `moved_capture`, `columns`, `fails`), `plan/conditions.rs`
(`picked`, `joined`, `lent`, `having`, `on_a_key`, `inferred`, `classes`),
`plan/group.rs` (`in_row_id_order`); and, for assumption 23, the review in
`docs/sql-proofs-plan.md`'s Implementation notes.

**Run**, 28 November 2026, at `f1215e4`:

- `cargo build --release --bin sql`, then `EXPLAIN` through it on a scratch database:
  `users (id INTEGER PRIMARY KEY, name TEXT, age INTEGER, boss INTEGER)` with an index
  on `age`, `orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, total INTEGER,
  at INTEGER)` with one on `(user_id, at)`, `profiles (user_id INTEGER PRIMARY KEY, bio
  TEXT)`, two to four rows each. Today's lines, as run: every subquery in `FROM` is
  `scan (subquery n)` or `hold (subquery n)` with `subquery n, in FROM, run once and
  held` under it and the block's conditions a filter over it: a plain one, one with a
  `WHERE`, sorted, with a `LIMIT`, a `DISTINCT`, a grouping, a join of two tables, a
  compound, one nested in another, one with an item `total + 1`, one under a `LEFT
  JOIN`, and one in a correlated `EXISTS`, whose filter is `user_id = outer(id)`.
  Stage 1's inference shows today: under `u.id = 2` and `t.user_id = u.id` the scan of
  the subquery has `filter: t.user_id = 2`.
- The same statements written without the subquery, for the lines "with this plan":
  `FROM orders t WHERE t.id = 3`; the `LEFT JOIN` with `t.total > 5` in its `ON`; the
  grouping with `WHERE user_id = 2`, and with `HAVING user_id = 2`, which stage 1 moves
  to the same read; the two arms each with its condition; `ORDER BY t.at LIMIT 1`.
- SQLite 3.50.4, through Python's `sqlite3`, `EXPLAIN QUERY PLAN` and the rows, on the
  same tables:
  - A plain subquery, with a `WHERE`, with an item `total + 1`, a join of two tables:
    merged (`SEARCH orders USING INTEGER PRIMARY KEY`, no co-routine).
  - With a `LIMIT 2` around it and no `ORDER BY`: merged, and the two rows are the
    first of the merged read (an index's order, not the lowest ids).
  - `FROM (SELECT * FROM orders ORDER BY at) t WHERE t.user_id = 1`, and with `LIMIT
    2`: merged, the rows in `at`'s order. The same subquery joined to `users`: merged,
    no sort.
  - Under `GROUP BY age` around it: merged, the bare column `name` of each group from
    the index's order (`bob` for 25).
  - `FROM (SELECT * FROM orders ORDER BY at) t GROUP BY user_id`: not merged (a
    co-routine, its sort made), each group's bare `id` its first by `at`. `SELECT
    DISTINCT user_id` over the same subquery: merged, the sort made, the rows in `at`'s
    order. Under an `ORDER BY` of the query around, or joined, the sort is dropped and a
    group's bare column changes: `docs/sql-proofs-plan.md`, section 23, as run for it.
  - A subquery in `FROM` of a correlated `EXISTS`, and of a correlated scalar subquery
    with a `WHERE` inside: merged, `orders` searched by `user_id` for each outer row.
  - Under a `LEFT JOIN`, with a `WHERE` inside: merged (`LEFT-JOIN` on `orders`). With
    an item `1 AS one`, and `coalesce(total, 0)`: merged, and NULL for the user with no
    order.
  - A grouping, a `DISTINCT` and a plain `UNION`: a co-routine, the condition around
    carried inside (`SEARCH orders USING COVERING INDEX orders_user (user_id=?)`); for
    the grouping joined to `users` under `u.id = 2`, through the equality too.
  - A `UNION ALL`: no co-routine, each arm searched by its key.
  - A `LIMIT 2` inside: a co-routine, scanned, nothing carried in.

- After the assumptions were confirmed, for 2 and 4: `t (id INTEGER PRIMARY KEY, c
  INTEGER, g INTEGER, name TEXT)` with an index on `c`, 200 rows, two of them matching
  `c IN (1, 9)`: id 1 with `c` 9 and id 2 with `c` 1, both of group 1. Today `SELECT g,
  name FROM (SELECT * FROM t WHERE c IN (1, 9)) s GROUP BY g` shows `early`, the row of
  id 2: the subquery's read is asked nothing of its ids, reads these two by id, and
  gives them in the index's order. The same statement written without the subquery
  shows `late`, the row of id 1 (`ids: sorted`), which is what a scan gives. With
  `LIMIT 1` in place of the grouping: `early` today, `late` without the subquery. So
  for one table these two rules change what today's build gives, to what the reference
  gives.
- For assumption 23, `t (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, g INTEGER, name
  TEXT)` with indexes on `(a, b)` and on `b`, 200 rows, id 1 with `b` 9 and id 2 with
  `b` 1, both with `a` 1 and of group 1. A subquery held in a join under a grouping,
  `FROM t u JOIN (SELECT id, name AS y FROM t WHERE b IN (1, 9)) s ON s.id <= 2 WHERE
  u.id = 1 GROUP BY u.g`: its read has no `ids:` line, and the group shows `early`, the
  row of id 2, first in the index. And `FROM (SELECT * FROM t ORDER BY a LIMIT 2) s
  GROUP BY g`: `ids: index order` on the index of `(a, b)`, and `early` again, the two
  rows equal in `a` coming by `b` (section 18).

Nothing was compiled for this plan but the `sql` binary as it is.

**Not checked:**

- **That nothing reads the list as each `ON`'s conjuncts and then the `WHERE`'s.**
  Section 6 puts the subquery's conjuncts at the head of the list, some with `on:
  None`. `places`, `steps`, `conditions::joined` and `known::Scope` were read and go by
  each conjunct's `on`; `choose.rs` and `index.rs` were not read for it.
- **That an `on` naming a source joined by a comma, a `CROSS JOIN` or standing first
  is taken as any other.** `Layout::inside` was read and gives what section 7's table
  needs; the readers of `on` found by a search (`proofs::droppable`, `inner`,
  `drop_source`, `Layout::crossed`, `conditions::joined`) compare it with a place.
- **`plan/choose.rs`**: not read. That `waits` on a conjunct of a merged block is
  weighed where it is placed is stage 3's work, taken as built.
- **`exec/join.rs`**: that a step's filter and then its joining conjuncts are evaluated
  in the list's order is from `join::steps` and the rules file, as stage 3 took it.
- **`explain.rs`**: how it writes a name with an underscore or one two sources share,
  and that an alias on a `Source::System` is written as a table's is.
- **`plan/union.rs`, `plan/group.rs`, `plan/order.rs`, `exec/`**: not read for this
  plan. That an arm whose source was a subquery is marked `by_row_id` again after its
  pass is from `read_block`.
- **`conditions::joined` cut into a function the step can call** (step 5): `joined`
  and `lent` were read; that the scopes can be made before the conjuncts are rewritten
  (an `OR`'s factor not yet taken out) without `joined` changing what it gives was not
  tried.
- **The binder's `fold` called from the planner.** It is a method of the `Binder`
  (`expr/bind.rs`), called as each form is bound; that the step can fold a form after
  `placed`, with the collations alone, was not read. Step 1 settles it, and where it
  cannot be done a constant item is put in place only where its column is named bare.
- **Rule 11's reach**: that a conjunct reading no column is either a constant, or
  holds an uncorrelated subquery, or fails whenever it is evaluated, is from the
  binder's `fold` as the rules file gives it.
- **The sequence of section 13's first row**: that a grouping, a `DISTINCT` and an arm
  on one table read their rows in row id order by any access is from the rules file
  (`group::in_row_id_order`), not run.
- **Every oracle's generator**: none was read. What `sub_oracle`'s and
  `union_oracle`'s shares in `FROM` draw, and how `join_oracle` would wrap a source,
  are steps 2 to 4's to read.
- **Which tests' expected plans move**: found by a search for a subquery in `FROM` in
  the tests and the script files, not by a run against these rules.
- **`MERGE_NODES`**: 1,024 is a guess; nothing was measured.
- **The stack**: nothing was built.
- **The lines "with this plan"**: of the statements written without the subquery, as
  run; the alias and the third opening example's inner read are by hand.

## Assumptions

**Mine.** None was put to you before the plan was written. Each has its other choice.
SQLite 3.50.4 was run for 2, 3, 4, 5, 7, 14 and 15 (section 19). Each was put to you on
28 November 2026, after the plan was written, question by question, with its other
choice beside it and an example: 1 and 22 first, then the rest four at a time. You
confirmed every one as written. For 22 you added that views, and the rows of a subquery
that stays not held, be written into `docs/remaining_work.md` as work to do later: its
section 7, "Outside the order", has the views, and its section 8 the rows ("Outside the
order", and "A subquery in `FROM` is read whole"). Assumption 23 was added after that,
at your word the same day.

1. **One plan for the stage**: the merge and what is carried in, steps 4 and 5
   standing apart from 2 and 3. *Other choice:* two plans, the merge and the
   conditions carried in.
2. **A subquery is merged though the sequence changes**, and with it the rows a
   `LIMIT` with no `ORDER BY` takes. SQLite does the same (the first rows of the merged
   read). For one table the `LIMIT` then takes the rows of lowest id, as a scan does,
   where today it takes the first of the subquery's read, an index's order where it
   reads by id (run: section 19). An `INSERT` or a write whose subquery has such a
   `LIMIT` then takes other rows than it takes today. *Other choices:* only where the
   block has an `ORDER BY` or no window, so
   that no row changes; or the block marked to read in the order the subquery's read
   gave.
3. **The subquery's `ORDER BY` becomes the block's** where the block reads it alone
   and has none, as SQLite does, and as stage 3's assumption 4 kept the sort there.
   *Other choice:* such a subquery is not merged.
4. **Under a grouping or a `SELECT DISTINCT` a subquery with no sort key is merged,
   and one with sort keys is not.** SQLite merges the first, a group's bare column
   then following its index. The second it keeps sorted where the query around neither
   sorts nor joins, and drops the sort where it does, a group's bare column changing
   (stage 3's run). This does not cut against stage 3's review, which held a rule's
   values to the reference's (its Implementation notes, findings 1 and 2): with no sort
   key no order was promised, and where the block that groups is left with one table
   its read is in row id order, the reference's. Today's build does not give that: the
   subquery's read goes by its index where it reads by id, and a group's bare column
   follows it (run: section 19). So this rule can change a value from today's, to the
   reference's. A block marked `ordered` that is left with one table and no sort key
   is read so too (assumption 23). *Other choices:* nothing merged where the order of its
   rows reaches a value; or
   SQLite's rule whole.
5. **Nothing is merged into a block that is run for each row.** SQLite merges there
   (run: `orders` searched by `user_id` at each run); it has no rows kept for the
   statement to lose. *Other choices:* merged always,
   with the measurement as a gate; or merged where an index answers a condition that
   reads a captured value.
6. **The step looks at the subquery as bound**, less what `unread` takes. *Other
   choice:* the subquery's own pass run by the block around, before the test, so that
   `(SELECT DISTINCT id, name FROM users)` merges; the pass of a subquery that stays
   is then run twice, or marked as run.
7. **Past an outer join only bare columns.** SQLite merges any item and gives NULL in
   a filled row. *Other choice:* a form of `Bound` that is NULL where its source's row
   was filled, and an arm of the evaluator, built here.
8. **An item that holds a subquery is not put in place.** *Other choice:* copied, the
   copies sharing its number as an alias's do; a correlated one then runs once for
   each naming.
9. **The budget**: 1,024 nodes copied a merge, 128 levels, neither measured. *Other
   choices:* no copy at all (an expression item merged only where it is named once);
   or the numbers set from a measurement at step 6.
10. **A statement runs wherever its reference runs**, by the order of the list and
    `waits`, as stage 3's assumption 2 has it. *Other choices:* errors follow the
    plan, as `docs/client/sql.md`, section 5.6, allows; or a subquery is not merged
    where a conjunct beside it can fail.
11. **`FROM` stays a flat list**: a subquery that holds a join does not merge under a
    `LEFT` or `RIGHT JOIN`, and none that holds a `RIGHT JOIN` merges. *Other choice:*
    a layout whose groups hold joins.
12. **A condition carried in is a copy, and the original stays.** *Other choice:*
    moved, evaluated once; the block then loses the facts and the inferences it gave.
13. **Only a condition that cannot fail, holds no subquery and reads no captured value
    is carried in.** *Other choices:* one that can fail, given a place after the
    subquery's own; one with a captured value, the subquery made for each row.
14. **Inferred conditions are carried in too**, a step of its own. SQLite does it.
    *Other choice:* the written ones alone; the opening's third statement then reads
    all of `orders`.
15. **A compound is not merged; its arms are carried into.** SQLite makes a `UNION
    ALL` in `FROM` a compound of the block around over each arm. *Other choice:* that,
    for a block that only picks from the compound.
16. **Below a `DISTINCT`, a `UNION` or a key, a condition goes in its collation
    alone.** *Other choice:* only conditions on columns that are not TEXT.
17. **A switch of its own**, `Rewrites::Proofs`, one for the merge and what is carried
    in. *Other choices:* stage 3's switch for both stages; or a switch each.
18. **An oracle of its own on `proof_oracle`'s tables**, and the shares the other
    oracles have. *Other choice:* the shares alone.
19. **Nothing is merged under a test's order or lengths.** *Other choice:* the order
    and the lengths renumbered for the block as it then is.
20. **The script tests go in the folders there are**: `sqltests/subqueries/from.sqltest`
    and beside it. *Other choice:* a folder of their own, `sqltests/from/`, as the
    joins have.
21. **A merged table goes by the subquery's alias where it is the subquery's one
    table**, else by its own name. *Other choice:* its own name always, the text of
    the block's conditions then reading other than they were written.
22. **Views, and the rows of a subquery that stays not held, are left** (section 18).
    *Other choice:* built here.
23. **A block marked `ordered`, of one table with no sort key, reads in row id order**
    (section 3), whether a merge left it so or it was written so. Added on 28 November
    2026: a check of assumptions 2, 4, 5, 7 and 9 found that such a block's read follows
    an index today, so that a grouping around a subquery that stays shows a row by the
    index its subquery read (run: section 19). Put to you the same day, and you said to
    add it. *Other choice:* left as today, its read asked nothing of its ids.

## Implementation notes

**Before step 1** (28 November 2026): `cargo test` passed at `f1215e4` with this plan's
edits to the docs in the tree, 1,261 tests; `depth` on 448 KiB passed 3 runs, every
shape but the known one ("an alias of a chain of `+` in an ON's chain", left out of
every measurement below by `SQL_DEPTH_SKIP`). SQLite through Python's `sqlite3` is
3.50.4.

**Step 1** (the switch, the walk and the step's place). `Rewrites::Proofs`;
`Choices::proofs()` on for `On` and `Proofs`, `Choices::rewrites()` for those and
`Conditions`, and `Choices::merges()` for `On` alone, none in the reference.
`note::Rule::FromMerged` and `Carried`, after `Crossed`, `RULES` from the last.
`Bound::placed` (`expr::Placed`, `placed_capture`), a loop as `moved` is, recursing only
into a row subquery's captures; it says whether it put a constant in. The fold the plan
left open (section 19, "The binder's `fold` called from the planner") is
`Bound::folded`: the binder's `fold` is `foldable` and `eval` over no row with
`Env::plain`, so the planner folds the same way, `bind::foldable` made `pub(super)`;
rounds of a loop, each folding one level more, until one folds nothing.
`Bound::nodes`, `height` and `named` as section 4 has them, and `holds_subquery`.
`block::pass` is the loop of `proofs::pass` and `from::step`, told `arm` and `once`;
`read`, `read_compound` and `read_block` pass `once` down (`finish_all`: a subquery in
`FROM` once, a subquery of an expression where it captures nothing, a row subquery
likewise; the three callers outside, `query`, an `INSERT`'s query and `read_of`, once).
`block::holder_in_from` is `finish`'s rule, which `finish` now calls. `from::step` applied
`unread` by that holder and did nothing else. Tests: `from` (the switch; `placed` over
1,500 of `model`'s random expressions, each column given a bare column, a constant or a
tree, 14,294 rows compared against the evaluator on the items' values, 496 with a
constant put in, 355 folded, 1,374 errors; a constant folded to the first form with
another operand, and a fold that fails left; a capture of each kind; the three measures
by hand and on the tallest chain). No expectation was edited; 1,267 tests passed.

**Step 2** (a merge, and with it the code of steps 3 to 5, built together and tested
apart below). `from.rs` as sections 3 to 9 have it: `step`, `mergeable` (rules 3 to 11),
`names_within` (rules 8 to 10, the measures of each item taken once), `merge` (section
6, 7 and 8), the names (`named_sources`), `carry`, `into_block`, `put_in`,
`in_collations`, and `mark`. `conditions` gained `scopes` (the scopes `joined` made
inline, a function `joined` now calls), `lent` and `on_a_key` reachable from the step,
and `inferred_quietly` (`inferred` without its note, which `inferred` now calls).

Three departures, each found in the build:

- **A conjunct that can fail beside the subquery's conjuncts** (section 8, assumption
  10). Section 8 holds that a filter, the `AND` of the list in its order, "stops at the
  first that is not TRUE". It stops at the first FALSE (`eval::logical`): a conjunct of
  the subquery that is NULL for a row does not keep a later conjunct of the block from
  being evaluated on it. The reference makes the subquery's rows first, so it never
  evaluates the block's conjunct there. `from_oracle` found it on its first run; by hand,
  on `orders` with a row `(6, 4, 0, NULL)`:
  `SELECT t.v FROM (SELECT 100 / total AS v FROM orders WHERE at <> 100) t WHERE t.v > 1`
  plans to `scan orders AS t / filter: at <> 100 AND 100 / total > 1`, which fails where
  the reference and `Proofs` run. `waits` helps only where a step's `filter` and its
  `joining` are two truth tests (`exec/join.rs`: they are), never in a block of one
  source, at the first table of the loops, or beside the subquery's own joining
  conjuncts. Built: assumption 10's own other choice, narrowed (`from::guarded`): no
  merge where the subquery has a conjunct other than the constants TRUE and FALSE and the
  block has one that reads it, or reads no column, and can fail with the items it names
  in their places (it can fail, or an item it names can; no clone of the conjunct is
  made). It is a subset of the merges the plan makes. SQLite 3.50.4 evaluates a
  `WHERE`'s top-level conjuncts in turn and stops at the first that is not TRUE: `SELECT
  id FROM t WHERE a <> 1 AND abs(b) > 0`, `a` NULL and `b` -2^63, runs there, and so does
  the same through a subquery in `FROM`, merged; here the first fails. Left for the
  user: this narrowing; or a filter's top-level conjuncts evaluated in turn, stopping at
  the first that is not TRUE, which makes section 8 true as written and only takes
  evaluations away, but changes the executor and `docs/client/sql.md`, section 5.6; or
  errors that follow the plan (assumption 10's first other choice).
- **The same hole in stage 3** (not this plan's, and not changed here). An outer join
  made inner gives a conjunct of the `WHERE` that can fail `waits`, so that it is
  joining, after its `ON`'s conjuncts; an `ON` that is NULL for a pair does not stop it
  in the `joining` list. On `users` and `orders` as above, `SELECT u.id FROM users u
  LEFT JOIN orders o ON o.at = u.age * 10 WHERE 100 / o.total > 1` runs in the reference
  and fails under `Rewrites::Proofs` (stage 3 alone). `from_oracle` draws such
  statements; where `Proofs` fails and an outer join was made inner, `On` may fail too,
  and the oracle counts them (`inner_failed`).
- **A constant sort key** left by a constant item is dropped after the merge, as the
  binder drops one written so (`ORDER BY t.one, t.id` orders by `id`).

The edited expectations, each for the rule that moved it (section 15's list):
`tests/derived.rs`'s `run_once_and_not_when_no_row_reaches_it` and
`its_order_and_its_reads` planned with `Rewrites::Proofs` (about the subquery as a
source; the first now also asserts the merged read, one row through the index and no
run); `tests/proofs.rs`'s `what_a_subquerys_holder_does_not_read` planned with
`Rewrites::Proofs` (its subquery in `FROM` merged); `tests/explain.rs`'s `subqueries`, its
case of a subquery in `FROM` alone now the merged text, and a case beside it with a
`LIMIT` that stays (the condition around it not carried in); `sqltests/explain/
subqueries.sqltest`'s `a-subquery-in-from`, the same pair, blessed and read line by line.
`tests/join_order.rs`, which the plan listed, did not move: its subqueries are planned
under an order given. Nothing else moved: the six other oracles pass with the rules on.
`proof_oracle`'s `REORDER` takes `FromMerged` and `Carried`.

`from_oracle` (`FROM_ORACLE_SEED`, `FROM_ORACLE_N`, 500 by default) as section 15 has
it, with two narrowings: an item that is an expression is one of a few forms written for
`proof_oracle`'s tables (arithmetic, `coalesce`, `upper`, `CAST`, a division, a
constant), not `model`'s generator, whose table is another; and a statement's values
never rest on the order of its rows, so the rows are compared as sets (or by the window's
rule) and no column is cut. At the default seed: 500 statements, 185 merged, 129 carried
into, 128 probes; at seeds 1 to 8, 4,000 each, every one passed.

**Steps 3 to 5** (a merge into a join, and conditions carried in, written and inferred:
built with step 2's code, tested here). `tests/from.rs` by hand, 14 tests beside step 1's:
each rule of section 5 by its shape and the one beside it, against the reference's rows
and `Rewrites::Proofs`' at three factors, the loops chosen and as written; an aggregate's
place moved under a grouping around a narrower subquery; nothing merged under an order or
lengths given, conditions still carried in; the departure (`guarded`); a subquery of three
tables merged into a join of three, given to `from::step` on its bound block, its
sources, `starts`, `joined`, each conjunct's `on` and `reads` and a later position moved;
section 7's table line by line, the `on` of the subquery's `WHERE`'s conjunct; `waits`
(for both tables of a subquery of two, `e` empty, which the reference never reaches; for
one table, a conjunct of constant items alone; none for one that cannot fail); the names;
the budget at its edge, 341 and 342 namings of an item of 3 nodes, the tallest item at
depth 1 and 2; three nested merged in three rounds; one in `FROM` of a correlated
subquery made once (six runs for five users); section 9's table line by line and each
condition not carried, the original kept (the table beside read through its key by the
inferred condition) and nothing carried twice across two rounds; the mark, by the row a
grouping shows and a `LIMIT` takes, at three factors, against the reference and, at a
factor that reads by id, against `Proofs`' other row. `join_oracle` writes a quarter of
its sources as `(SELECT * FROM t)`, drawn by its second generator, and counts the merges
of its fifth check (over 100); its check 2, under an order given, met a condition carried
into such a subquery (a `RIGHT` join made inner left its `WHERE` in the block's scope),
whose read then followed its index: section 13's row for a condition carried into a plain
subquery, so the check compares rows as a set where `Carried` fired, for a tail whose rows
do not rest on their order. `sub_oracle` counts the two rules (5 statements merged, 15
carried into, at its default seed: its share in `FROM` is mostly under correlated
subqueries); `union_oracle` runs its compound in `FROM` with `IS NOT NULL` around it too,
the rows it keeps in their order, carried into 54 of 211. `sub_sqlite` gained
`the_merges_as_sqlite_gave_them` (eight statements, SQLite 3.50.4's rows, held with and
without the merges and in the reference), and `outer` six cases across outer joins, each
under every order its layout allows and every read.

**Step 3's gate**: the join plans of the suite whose order of loops or reads moved. Of the
pinned plans (`tests/explain.rs`, `tests/proofs.rs`, `tests/join_order.rs`,
`sqltests/explain/`), one: `tests/proofs.rs`'s `SELECT t.user_id, u.name FROM (SELECT *
FROM orders ORDER BY at) t JOIN users u ON u.id = t.user_id`, merged (`FromMerged`): its
order of loops is the same (`t` first, `users` held), and its first table's read is
`orders` scanned where it was the subquery made, held and scanned. The test now plans it
with `Rewrites::Proofs`, as it is about the holder. Every other pinned join plan with a
subquery in `FROM` is planned under an order given, where nothing merges. The oracles'
join plans move wherever a merge fires, by design (section 10); their rows are held
against the reference. Kept by the user (28 November 2026), after the measurement and
the recommendation: a merged join is the plan of the same statement written without the
subquery, priced by its tables' lengths. Its two unmeasured edges, a merged block past
`EXACT_TABLES` (8) ordered greedily and a merged table held past `HOLD_BYTES` read again
for each outer row, are the written-out join's too; neither is guarded.

**Step 6** (the stack and the deliberate breaks). `depth` gained section 14's nine shapes
(`merges()`): subqueries in `FROM` nested 16 deep each with a `WHERE`, and each item `+ 1`
of the one below; the tallest item (126 `+`) named at the top of a `WHERE`, and inside a
chain of 126; an item naming the one below twice, 16 deep; a join of 16 subqueries; a
condition carried through 16 groupings nested, and into a compound of 2,000 arms; a
`LEFT`-joined subquery whose `WHERE` is a chain of 125. `depth` passes on 1 MiB, and on
448 KiB, every shape but the known one: 3 runs after steps 2 to 5, 10 runs after the
shapes were added, and 10 again after the review's fix.

Every break of section 15 was made in a copy of its file, the named tests run, the file put
back from the copy and touched, and each file then compared with a copy made before the
first break: the same, byte for byte. Each failed a test:

| Break | Failed |
| --- | --- |
| A subquery with a `LIMIT` merged | `from`; `from_oracle` |
| A subquery that groups merged, its `GROUP BY` dropped | `from`; `from_oracle` |
| A `SELECT DISTINCT` subquery merged | `from`; `from_oracle` |
| The subquery's `WHERE` given `on: None` under a `LEFT JOIN` | `from`; `from_oracle`; `outer` |
| The subquery's `WHERE` given `on: Some(w)` under a `RIGHT JOIN` of its own | `from`; `from_oracle` |
| A constant item put in place past a `LEFT JOIN` | `from`; `from_oracle`; `outer` |
| A subquery that holds a join merged under a `LEFT JOIN` | `from`; `from_oracle` |
| A position after the subquery's columns not moved | `from`; `from_oracle` |
| An aggregate's place not moved | `from`; `from_oracle` |
| A capture of the subquery's column left a column | `from` (`sub_oracle` passed) |
| The block's conjuncts listed before the subquery's | `from`, the merged block's list |
| `waits` not given to a conjunct that can fail | `from` |
| Sort keys left under a grouping around dropped by the merge | `from`; `from_oracle` |
| Sort keys moved into an arm | `from` (`union_oracle` passed) |
| A merge into a block run for each row | `from`, the count of runs among them; `from_oracle` |
| The budget not asked | `from`, the budget's edges (`depth` passed on 1 MiB) |
| A merge under an order given | `from` (`join_oracle` passed) |
| An `ordered` block of one table not marked | `from`, the row a grouping shows |
| A condition carried in beside a `LIMIT` | `from`; `from_oracle` |
| A `WHERE` condition carried into a filled subquery | `from`; `from_oracle` |
| A condition in `binary` carried below a `DISTINCT` in `nocase` | `from`; `from_oracle` |
| A condition carried into one arm of two | `from` (`union_oracle` passed) |
| A condition on an aggregate put in the `WHERE` | `from`; `from_oracle` |
| A condition with a captured value carried in | `from`; `from_oracle` |
| A condition that can fail carried in | `from`; `from_oracle` |
| The original taken out of the block | `from`, the table beside read without its inferred condition; `from_oracle` |
| A conjunct that can fail beside the subquery's merged (the departure) | `from`; `from_oracle` |

Where the oracle the plan named passed, the shapes it draws never reach the break:
`sub_oracle` draws no capture of a merged subquery's column whose item is no bare column;
`union_oracle` sorts no subquery in an arm's `FROM`, and its rows are kept by the
original condition, which stays, whatever reached an arm; `join_oracle`'s subqueries are
of one table, so a merge under its orders leaves the order valid and the rows the same;
`depth` runs on 1 MiB, where the copies the budget refuses still fit. The three without a
test of `from` at first (an aggregate's place, an order given, a `LIMIT` beside a plain
subquery) were given one and broken again.

**Step 7** (the guide, the rules files and the tidy-up). `docs/client/sql.md`: "The order
of the rows" (a merged query's rows come as a plain one's), section 4's subquery in
`FROM` (row id order where its order decides a value; which one is merged and which stays,
the departure among the reasons; what is carried into one that stays), what it costs,
the `Debug` form, the outer joins (a subquery across one), compounds (a condition around
one in `FROM`), section 5.6 (an item evaluated where it is named; why it is not merged
beside a condition that can fail), the `EXPLAIN` table, and section 9's list (two entries
off, section 18's on, and SQLite's filter in turn). Each new claim was run as
`.claude/rules/client-guide.md` says, in a throwaway example, then deleted:
`search big AS t` through its key; `LIMIT 1` and a grouping take the row of lowest id
through an index on another column; `1 AS one` past a `LEFT JOIN` NULL in a filled row;
the subquery beside `100 / s.b` not merged, and running on a row whose `a` is NULL and `b`
0; an item named nowhere not evaluated; a compound's arms each through its index; a
`LEFT`-joined subquery's `WHERE` in the fill; a condition carried through an equality
into a grouping. `.claude/rules/sql.md`, `.claude/rules/client-guide.md`, `CLAUDE.md` and
`docs/remaining_work.md` (its opening, section 1, section 8's stage 4, "A `WHERE` around a
compound in `FROM` carried into its arms", "A subquery in `FROM` is read whole", "Left by
the merges", and the views) as section 16 says. Script files: `subqueries/from.sqltest`
(`merged`, `carried-in`), `subqueries/union.sqltest` (`a-condition-around-one-in-from`) and
`joins/outer.sqltest` (`a-subquery-across-an-outer-join`), their rows SQLite 3.50.4's;
`explain/subqueries.sqltest`'s `the-merges` and `carried-in`, blessed and read line by
line. `cargo fmt`, then every file touched put back to CRLF; `cargo clippy --all-targets
-- -D warnings` clean.

**The review** (28 November 2026, one reviewer, about 150 statements run against the
reference, `from_oracle` at seeds 101, 202 and 303 with 6,000 statements each). One
finding, confirmed and fixed:

- **A merge under a grouping with no `GROUP BY`.** Over no row such a grouping shows one
  group whose row is NULLs, as an outer join's fill is; the plan's rule 8 held a filled
  row alone. Merged, an item that is no bare column, named in an item, the `HAVING` or a
  sort key, was evaluated over that row and gave its own value: `SELECT count(*), t.one
  FROM (SELECT 1 AS one FROM e) t` over an empty `e` gave 0 and 1 where the reference
  gives 0 and NULL; `HAVING t.one = 1` kept the group the reference drops; an `INSERT` of
  it stored 1 for NULL. `names_within` now takes a grouping with no `GROUP BY` as it
  takes a fill, for the roots that read the group row (items, `HAVING`, sort keys; an
  aggregate's argument and a conjunct read the rows themselves). Tests: `from`'s
  `which_subquery_is_merged` (five shapes that stay, three that merge, the row of 0 and
  NULL), and a probe of `from_oracle` (`OneGroup`) that must not merge; with the rule
  broken, both fail. The guide's list of what is not merged says so, its claim run.

And one of this build's own, fixed with it: `carry` cloned each candidate conjunct before
any test, and one the binder copied an alias into can be some 250 levels, under every
level of subqueries; a candidate is now measured first (`height`, `holds_subquery`,
`reads_outer`), and one taller than `MERGE_HEIGHT` is not cloned. The reviewer's shape of
16 nested `EXISTS` over a grouping in `FROM` with a chain of 124 `=` around it passed at
448 KiB before the fix.

Seen by the review and not this plan's (both under `Rewrites::Proofs` too): stage 3 drops
a subquery's sort keys under `From`, so a sort around it with ties takes other rows by a
`LIMIT` than the reference (`... FROM (SELECT * FROM users ORDER BY age, boss) t WHERE
t.age > 0 ORDER BY t.age IS NULL AND FALSE LIMIT 3`); and the order of rows changes after
a `DISTINCT` over a sorted subquery is proved away. Neither changes a set of rows the guide
promises.

**Measured for the departure** (28 November 2026, on the laptop server, a release build
of each). The narrowing as built, against a prototype of the other choice (a filter's
top-level conjuncts evaluated in turn, stopping at the first that is not TRUE, in
`exec::keeps`, and `guarded` taken out), each on a fresh system of the single shape:
`big`, 200,000 rows (`id` its key, an index on `grp`, `name` TEXT), and `small`, 1,000
rows with an index on `big_id`; a throwaway example, kept on the server only
(`~/db_work/db-merge-narrow`, `~/db_work/db-merge-stop`, results in `~/db_work/results`).
Two rounds each, alternated, the median of 5 runs after one:

| Statement | Narrowing | Prototype |
| --- | --- | --- |
| S1: `(SELECT * FROM big WHERE flag > 0) b WHERE b.name LIKE 'n1%'`, `count(*)` | 229 ms | 140 ms |
| S2: `small s JOIN` the same `ON b.id = s.big_id`, the `LIKE` around | 1,158 to 1,177 ms | 63 ms |
| S3: S1 with `b.grp = 7` beside the `LIKE` (carried in, through the index) | 6.2 to 6.7 ms | 5.6 to 5.7 ms |
| S4: S2 with an item `v + 1 AS w` and `WHERE b.w > 3` | 1,132 to 1,144 ms | 63 ms |
| S5: S2 with `b.name > 'n1'`, merged under both | 62 to 63 ms | 63 to 64 ms |
| S6: no subquery, four conjuncts on every row of `big` | 143 ms | 143 to 146 ms |

Where the narrowing leaves a subquery whole, its rows are made and kept (S1, 1.6 times),
and in a join the loops start from it, 180,000 rows each looking `small` up, where merged
`small`'s 1,000 rows look `big` up by its key (S2 and S4, 18 times; the gap grows with the
subquery's table). A condition carried in keeps a one-table query near the merged cost
(S3). Evaluating a filter's conjuncts in turn costs nothing measurable (S5, S6: within
the runs' spread).

**After the measurement** (28 November 2026, the user's decision on reading it: "build
it"). The departure of step 2 is undone, and section 8 holds as written. The executor's
`keeps`, which tests every filter (a `WHERE`, a step's `filter` and `joining`, a fill's
`before` and `after`, a `HAVING`), takes a filter's top-level conjuncts in turn and stops
at the first that is not TRUE, NULL as well as FALSE, as SQLite's `WHERE` does; inside a
value an `AND` stays three-valued. `from::guarded` is gone. Only evaluations are taken
away: no row changes, and a statement that failed may run. It closes stage 3's hole too:
an outer join made inner whose `ON` is NULL for a pair no longer evaluates the conjunct
that waits after it. The guide's section 5.6 says so, its section 4 and section 9 lose
the narrowing, and the claims were run in a throwaway example (`WHERE a <> 1 AND 10 / b =
2` over a row whose `a` is NULL and `b` 0 runs and the same select item divides; the
merged `(SELECT * FROM t WHERE a <> 1) s WHERE 100 / s.b > 1` runs, its filter `a <> 1 AND
100 / b > 1`).

The references of eight oracles evaluated a `WHERE` as one three-valued `AND` and now
take its conjuncts in turn, split as the binder splits them (`model::filter_conjuncts`:
the top `AND`'s operands, nested ones merged as the parser merges them, a row `=` its
pairs; `model::keeps`): `model`, `oracle`, `order_oracle`, `group_oracle`, `join_oracle`
(its places' lists and its fold, its conjuncts split so), `sub_oracle`, `write_model` and
`write_oracle`. `model`'s partition test writes its `WHERE e` as `WHERE (e) IS TRUE`, one
conjunct, as its `NOT e` and `e IS NULL` are. `sub_oracle`'s count of quantified
comparisons decided by a value fell from 12 to 7 at its default seed, a filter reaching
fewer of them, and its bar from 10 to 5 (at seed 2 it is 4 with this change and without
it). `sub_oracle` no longer meets a subquery in `FROM` that stays (each of its plain ones
merges), so its count of conditions carried in is reported and not asserted.
`from_oracle` lets `Proofs` fail where the reference runs only for a `RIGHT` join made
inner; at seeds 1 to 6, 4,000 statements each, it passed, the merges up from about 1,620
to 1,780 a seed. `tests/from.rs`'s test of the departure is now
`a_filter_stops_at_its_first_conjunct_that_is_not_true`: the two statements merged and
running where the reference runs, the plain query, stage 3's join made inner under
every choice, and the select item that still divides. `explain/subqueries.sqltest`'s
`the-merges` merges `d.w > 2` now, blessed and read. The break, `keeps` back to one
three-valued `AND`, failed `from`, `model`, `oracle` and `join_oracle`, and was put back,
the file the same byte for byte.

**The second review** (28 November 2026, one reviewer, of the work since the first: its
fix, the filter taken in turn, the oracles' references and the docs). One finding fixed:
`keeps` took a filter's top-level conjuncts in turn, but a conjunct that is itself an
`AND` (an alias of `a AND b` named in an `AND`, an item a merge put in, a factor out of an
`OR`) whole and three-valued beside another conjunct, and in turn alone (`join::and` of
one conjunct is the conjunct). So, over `z`'s row of `total` 0 and `at` NULL, with `x` the
alias of `at <> 100 AND 100 / total > 1`, a merge added a failure (`... FROM (SELECT *
FROM z WHERE total >= 0) t, users u WHERE x AND u.id = 1`: unmerged, the derived step's
filter is `x` alone; merged, it stands beside `total >= 0`), an inferred condition did with
no merge (`... FROM z JOIN users u ON z.total = u.age WHERE x AND u.age = 30`), and stage
3's outer join made inner did (`... LEFT JOIN z o ON o.total = u.age - 30 WHERE x AND
u.id > 0`), each dividing where the reference ran. Now such a conjunct is taken in turn too, to
any depth (`exec::keeps_nested`, a list of its own, called only for one, so the common
filter's path is the one measured), as SQLite's `WHERE` takes an alias's `AND`. Test:
`from`'s `an_and_that_is_a_conjunct_is_taken_in_turn` (the three, and `x` alone and beside
a conjunct a scan tests and one an index answers, in a `WHERE` and a `HAVING`, under every
choice at three factors against the reference; two rounds of merges nesting one two deep;
a factor; three-valued under `IS TRUE`, `OR` and `NOT NOT`); before the fix it failed at
the first. An alias of the query around named in a subquery is a value the subquery
captures, evaluated whole when it runs, as before (run). The planner still takes such a
conjunct whole (`docs/remaining_work.md`, section 4) and places it where all its tables
are read, where SQLite places each operand at its own: with `m` an alias of `a.p > 0 AND
b.q > 0`, `FROM a CROSS JOIN b WHERE m AND abs(a.s) > 0` fails here over a row of `a`
whose `p` is NULL and `s` the least INTEGER and runs in SQLite 3.50.4, as both run it
with `m` written out; rows never differ. Not changed here; the guide's section 5.6 says
so, its claims run.

Three smaller findings. The comments of `conditions.rs`, `index::conjuncts`,
`sub_oracle`'s reference and `from_oracle`'s excuse said otherwise, and are corrected.
`sub_oracle` fails at `SUB_ORACLE_SEED=2` (4 quantified comparisons decided by a value,
under its bar of 5), as it failed the bar of 10 at `f1215e4`: the bar is the default
seed's, its comment says so, and it is left. `from_oracle`'s excuse for `Proofs` failing
is keyed on the statement (a `RIGHT JOIN` in its text and a join made inner), so one whose
`LEFT` join was the one made inner is excused too; the reviewer found none it lets
through wrongly, and it is left, its comment saying so.

And one found checking the fix, at a seed not run before (`FROM_ORACLE_SEED=7`), not of
it: `... FROM k2 a0 LEFT JOIN (SELECT 'q' AS s, y, 100 / y AS k1_id FROM k2) a1 ON
a1.k1_id = a0.y AND a1.s > 'B' RIGHT JOIN k1 a2 ON a2.id = a0.y WHERE (...) AND a2.u =
a1.k1_id AND a2.u < 0`. Stage 3 makes the `RIGHT` join inner, read `a0`, `a1`, `a2` as
written; unmerged, the class of `a2.id`, `a0.y`, `a1.k1_id` and `a2.u` copies `a2.u < 0`
onto `a0.y`, no row reaches `a1`, and `Proofs` runs; merged, `a1.k1_id` is `100 / a1.y`,
no bare column, the class breaks, and `a1`'s joining `100 / a1.y = a0.y` divides. The
reference reads `a2` first and runs. The guide's section 5.6 allows it (a merge adds no
failure "but where a `RIGHT` join made inner reads its table in a new order"), and
`from_oracle` held `On` to fail only where `Proofs` did; it now lets `On` fail where it
made a `RIGHT` join inner itself too, and counts those runs (`inner_merged_failed`: 6 at
seed 7, the one statement at three factors and two reads; 0 at the default seed and seeds
8 to 10), and its message shows `Proofs`' plan beside the failing one.

Checked after: `cargo test` 1,279 passed; clippy and `cargo fmt --check` clean; `depth`
10 runs of 10 on 448 KiB, every shape but the known one; `from_oracle` at 4,000
statements passed at seeds 1 to 3 and 7 to 10 and the default; `sub_oracle` at seeds 1
and 3.
