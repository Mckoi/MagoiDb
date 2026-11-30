# Subqueries made joins: design plan

This is a plan for stage 6 of the order in `docs/remaining_work.md`, section 8 ("The
order to take them in"): a correlated subquery read once and joined, where today it is
run for each row that reaches it. Two forms. A correlated `EXISTS`, `IN`, `NOT EXISTS`,
`NOT IN` or scalar aggregate whose correlation is by equalities is rewritten as **a
subquery in `FROM`, made once, and joined to the block around it**: the values the
subquery would be asked for made a set first, each once, or its aggregate grouped by
them. One whose correlation a set cannot take is joined as **a group of the loops with
a flag**, a semi-join or an anti-join, its table held. Either is made by a rule: where
no index answers the subquery's correlation. The estimate of stage 5 can weigh the set
instead, and is built, and switched on only if a measurement says so.

```text
SELECT u.name FROM users u WHERE EXISTS (SELECT 1 FROM notes n WHERE n.user_id = u.id)

today                                      with this plan (no index on notes.user_id)
scan users AS u                            join
  filter: EXISTS (subquery 0)                scan users AS u
    subquery 0, run for each row             hold (subquery 0) AS s0
      scan notes AS n                          subquery 0, in FROM, run once and held
        filter: user_id = outer(id)              distinct
                                                   scan notes AS n
                                                 output: user_id INTEGER = user_id
                                               joining: s0.user_id = u.id

SELECT u.name FROM users u WHERE NOT EXISTS (SELECT 1 FROM notes n WHERE n.user_id = u.id)

today                                      with this plan
scan users AS u                            join
  filter: NOT EXISTS (subquery 0)            scan users AS u
    subquery 0, run for each row             fill with NULLs
      scan notes AS n                          hold (subquery 0) AS s0
        filter: user_id = outer(id)              subquery 0, in FROM, run once and held
                                                   distinct
                                                     scan notes AS n
                                                   output: user_id INTEGER = user_id
                                                 joining: s0.user_id = u.id
                                               after: s0.user_id IS NULL

SELECT u.name, (SELECT count(*) FROM notes n WHERE n.user_id = u.id) FROM users u

today                                      with this plan
scan users AS u                            join
output: name, (subquery 0)                   scan users AS u
  subquery 0, run for each row               fill with NULLs
    group                                      hold (subquery 0) AS s0
      aggregates: count(*)                       subquery 0, in FROM, run once and held
      scan notes AS n                              group by user_id
        filter: user_id = outer(id)                  aggregates: count(*)
                                                     scan notes AS n
                                                 joining: s0.user_id = u.id
                                           output: name, coalesce(s0.count, 0)

  today's lines are `EXPLAIN`'s, run on 29 November 2026 (section 22), the `output`
  lines shortened; the lines beside them are `EXPLAIN`'s of the same statements written
  by hand with the subquery in `FROM`, run the same day, with the names this plan gives
  put in
```

**Status:** written on 29 November 2026, and built the same day but its group (steps 8 and
9), which its step 5 gate left out (the Implementation notes); at its step 6 gate you kept
every plan the rule moved. Not built when written. No question was put to you before
it was written: every [assumption](#assumptions) was mine, each with its other choice.
You went through all of them the same day, the ones that decide most first, each with
its other choices and an example. Decided otherwise, three: both forms are in this
plan, the set and then the group for what a set cannot take (2); the rewrite is made by
a rule first, the estimate's weighing built and switched on only if the measurement
supports it (3); and every level of a nest is rewritten, not the innermost alone (9).
The plan was reworked for those three the same day: sections 9, 12 and 13 are new, and
so are assumptions 22 to 30, which the decisions brought, which are mine, and which you
then took too. Every other assumption you confirmed as written: 1, 6, 7 and 21 first,
then 22, 23, 25 and 26, then 8, 10, 11, 15 and 30, then 13, 14, 17 and 27, and the last
ten together (4, 5, 12, 16, 18, 19, 20, 24, 28, 29). For 10 and 30 you asked that what
they leave (a `NOT IN` over NULLs and the quantified comparisons) be written into
`docs/remaining_work.md` as work to do later, and it is. **No assumption is open.** One
thing I told you wrongly when I first asked about the group: that it takes "a set too
large to hold". It does not; you were told so and kept it in the plan, after its gate
(assumption 22).

Written against `2e487bd` (stages 1 to 5 built). Section 22 says what I read, what I
ran and what I did not check. SQLite 3.50.4 was given fifteen statements: fourteen ran,
each giving the rows this layer gives (it does not parse `> ALL (subquery)`), and it
makes a join of none of them, so it settles no choice here.

In short:

1. **The set: a subquery in `FROM`** (sections 5 to 7). The values the correlating
   columns hold are made once, each once (a `SELECT DISTINCT`), or the aggregate is
   grouped by them (a `GROUP BY`), and the result is joined on those columns.
   Everything it becomes exists today: a subquery in `FROM` made once a statement and
   held, an inner or a `LEFT` join, a conjunct that waits for a group.
2. **`EXISTS` and `IN`** (section 5): an inner join to the set. No row is given twice,
   since the set holds each value once. The loops can start from the set and look the
   block's table up.
3. **`NOT EXISTS` and `NOT IN`** (section 6): a `LEFT` join to the set and a conjunct
   that keeps the rows the join filled with NULLs. `NOT IN` only where neither side can
   be NULL, by stage 3's facts.
4. **A scalar aggregate in a select item** (section 7): a `LEFT` join to the subquery
   grouped by its correlating columns, `count` read through `coalesce(.., 0)`. This is
   "No aggregate is taken below a join" for the one place this stage needs it, and the
   case measured at 13 times.
5. **Only equalities correlate a set** (section 4): each captured value stands in a
   conjunct `column = captured value` of the subquery's `WHERE`, and nowhere else.
6. **The group** (section 13), for a correlation that is no such equality: the
   subquery's one table joins the block's loops in a group with a flag, as an outer
   join's has, that stops at its first match (`EXISTS`, `IN`) or keeps the rows with
   none (`NOT EXISTS`, `NOT IN`). The one new form of the plan and of the executor.
7. **By a rule** (section 9): a candidate is rewritten where its plan, as it is read
   today, answers no correlating conjunct through an index. The rule reads nothing.
   **The estimate's weighing** (section 10) is built beside it, each candidate
   applied, costed and undone where it does not cost less, and is a test's choice
   until the measurement's gate.
8. **Every level of a nest** (section 12): a subquery's own read half rewrites the
   subqueries inside it and hands its block back as it then is, for the block around
   to rewrite in turn.
9. **No statement newly fails** (section 11): a subquery with a conjunct that can fail
   stays; a conjunct of the block that can fail waits for the join where the `EXISTS`
   stood before it.
10. **A correlated subquery's result is kept by its captured values** (section 14),
    for every subquery left as it is: the same outer values run it once.
11. **The binder and the evaluator do not change.** The set changes nothing below the
    planner; the group changes the loops, the layout and one line of `explain.rs`.
12. **A switch of its own for the tests** (section 3), a choice that forces the
    rewrite, and **an oracle of its own** (section 18).

Twelve build steps: the switch, the marks and `EXISTS` and `IN` forced by a test's
choice; `NOT EXISTS` and `NOT IN`; the aggregate; the estimate's weighing; a measurement
on the laptop server, with a gate that decides which forms the rule takes; the rule the
default, with a gate; every level, with a gate; the group's form; the group by the
rule, with a gate; results kept by captured values; the stack and the deliberate
breaks; the guide and the tidy-up. Every step that touches the planner stops and
reports if a stack measurement that passes today fails.

Fifteen things are easy to miss:

- **A subquery's plan does not exist when the pass runs.** It is made by `finish`,
  after the pass. So the pass's side only marks candidates; the rewrite is made after
  `finish`, when the plan the rule reads is in hand.
- **`finish` consumes a subquery's blocks.** So a marked subquery's own read half
  hands back a copy of its block, taken after its own pass and its own rewrites and
  before its own reads (section 3).
- **A subquery in `FROM` is held in memory, outside `HOLD_BYTES`, and tried row by
  row.** No index is made for it. A set of many values joined to a table of many rows
  is `rows * values * TRY`.
- **A set of a subquery whose tables only the captured value joins is their product.**
  `FROM a, b WHERE a.x = u.id AND b.y = u.id` without its two equalities is every pair.
  Such a subquery stays (section 4, rule 12).
- **The rule sees no numbers.** A column of few values with an index is run for each
  row, each run reading a share of the table; the estimate would make it a set
  (section 10).
- **Only the `count` with no index is measured as a loss.** The same measurement had a
  correlated `EXISTS` cost less than the join of the same rows, index or none. So the
  measurement comes before the rule is the default (step 5).
- **`count` over no rows is 0, and every other aggregate NULL.** A `LEFT` join fills
  both with NULL. So `count` is read through `coalesce`, and the item may read
  aggregates alone.
- **An INTEGER `sum` fails when its group ends outside `i64`.** Grouped below the join
  it is computed for every group, one no row asks for among them. It stays as it is
  (assumption 7, confirmed).
- **`NOT IN` is not `NOT EXISTS`.** One NULL on either side makes it keep no row.
- **One number can stand in a block several times** (an alias named twice, a capture).
  A candidate's stands once.
- **The order of a block's rows can reach a value**: a group's shown row, a REAL
  `sum`, the row a `DISTINCT` or a plain `UNION` keeps. A block of one table gives the
  reference's order today; a set read first would give another (section 5).
- **The group's table is no source of the block's rows.** Nothing outside its `ON`
  reads its columns; it gives no unique set, pins nothing and is never dropped as a
  `LEFT` join's table nothing reads is (section 13).
- **"After a group, never fewer rows than reached it"** is an outer join's rule. A
  semi-join's group gives fewer; the chooser has the rule in two places.
- **A test's order of loops and its lengths name the sources as written.** Nothing is
  rewritten under them.
- **`merged`, `from` and `joined` are taken** (`proofs::merged`, `plan/from.rs`,
  `conditions::joined`). This plan's code says `sub`.

## 1. Terms

- **A block**, **the bind half**, **the read half**, **the pass**, **`finish`**, **a
  position**: as in `docs/sql-planner-form-plan.md`. **A conjunct**, **an equality**,
  **a class**, **a scope**, **inferred**: as in `docs/sql-conditions-plan.md`. **A
  group**, **a fill**, **a run** (of tables), **a conjunct's place**: as in
  `docs/sql-joins-plan.md`. **The block's scope**, **never NULL**, **the reference**,
  **the sequence**, **can fail**, **waits**: as in `docs/sql-proofs-plan.md`.
  **Merged**, **carried in**, **runs once**: as in `docs/sql-from-merge-plan.md`. **A
  capture**, **correlated**: as in `docs/sql-subqueries-plan.md`. **An estimate**: as
  in `docs/sql-estimate-plan.md`.
- **The subquery**, `S`: a correlated subquery of an expression (`expr::Subquery`), one
  block. **The block around it**, `B`. **Its form**, `E`: the `Bound` that holds it,
  `Exists`, `Not(Exists)`, `InSubquery` or `Scalar`.
- **A correlating conjunct**: a conjunct of `S` that reads a captured value. **A
  correlating equality**: one that is `c = v` or `v = c`, `c` a bare column of `S`'s
  row and `v` a `Bound::Outer`. **Its key**: `c`. **Its outer value**: what `S`'s
  capture of that number is in `B`, a column of `B`'s row or a value `B` itself
  captured.
- **The set**, `D`: the subquery in `FROM` the rewrite makes of `S`: `S` without its
  correlating equalities, giving its keys, each row once (`distinct`), or grouped by
  them. It captures nothing.
- **The group**: `S`'s one table as a source of `B`, joined by a semi-join or an
  anti-join (section 13).
- **Marked**: a subquery whose form and standing let it be rewritten (section 4's
  first table). **Its copy**: its block as its own read half left it, handed back.
  **A candidate**: a marked subquery whose copy passes the rest of section 4.
  **Applied**: `B` edited as section 8 or section 13 says. **Undone**: put back as it
  was. **Kept**: applied and left so.
- **As it is**: `B` with `S` run for each row that reaches `E`, as today.
- **A run** (of a subquery): one evaluation of `S` for one row of `B`.

## 2. What changes, and what does not

Changes, for the set:

- `src/sql/plan/sub.rs`, new: the marks and the candidates (section 4), the set
  (sections 5 to 7), what is applied and undone (section 8), the rule (section 9), the
  weighing (section 10).
- `src/sql/plan/block.rs`: `read_block` calls `sub::marked` between the pass and
  `finish`, and `sub::decided` between `finish` and the block's own reads; `finish_all`
  asks a marked subquery's read for its copy; `read` and `read_block` can give one
  back; a subquery in `FROM` already read is passed over by `finish_all` (section 12).
- `src/sql/plan/join.rs`: the middle of `read` (the `Problem`, the order, the costing
  and `estimate::block`) is also a function over a block by reference, which the
  weighing calls (section 10).
- `src/sql/plan/from.rs`: `carry` is `pub(super)`, called for a set before it is read;
  `step` and `carry` pass over a subquery in `FROM` already read (section 12).
- `src/sql/plan.rs`: `Rewrites` gains a value; `Choices` gains `weigh` and two
  functions (section 3).
- `src/sql/exec/subquery.rs`: results kept by captured values (section 14).
- `src/sql/exec.rs`: `note::Rule` gains `SubSet`, `SubAnti`, `SubGrouped`, `SubSemi`
  and `SubAntiGroup`, and `note` a count of the runs a kept result saved, test-only as
  it is.

And for the group (section 13):

- `src/sql/plan/join.rs`: `Joined::Semi` and `Joined::Anti`; `Layout::of`, `inside`,
  `allows` and `crossed`; `steps` gives each fill its kind.
- `src/sql/plan.rs`: `Fill` gains `kind`.
- `src/sql/plan/choose.rs`: where a group's table may be placed, the rows it passes
  on, and the two places of "never fewer rows".
- `src/sql/plan/known.rs`: a group's table is no source of the block's facts.
- `src/sql/plan/proofs.rs`, `plan/from.rs`, `plan/conditions.rs`: each place that asks
  how a source is joined is read again for the two kinds (section 13 lists them).
- `src/sql/exec/join.rs`: a fill by its kind.
- `src/sql/explain.rs`: a line for each kind where `fill with NULLs` is written.

Then the guide, the rules files, `docs/remaining_work.md` (section 19).

Does not change:

- `Node`, `Step`, `Reading`, `Access`, `Union`, `Group`, `Bound`, `Block`, `Conjunct`,
  `Derived`, `Subquery`: no field, no variant. `size_of::<Bound>()` stays 64. `Fill`
  is held in a `Vec` of `Node::Join`, so its new field is no slot of `Node`.
- The evaluator. The binder, the order of refusals, every error and its span, the
  numbering of parameters and of subqueries. A set takes its subquery's number.
- The pass: `proofs.rs`'s rules and `from.rs`'s step run where they run, on the block
  as written.
- `plan/choose.rs`'s costs of a read and `plan/estimate.rs`'s rules.
- A subquery that is no candidate, or that the rule leaves: run for each row, its
  plan today's.
- An uncorrelated subquery: run at most once a statement and kept, as today.
- What a statement that runs today gives, as a set of rows, and with an `ORDER BY` in
  its order (section 16).
- The reference: nothing here runs where `Choices::scanned()` is set.
- An `UPDATE`'s and a `DELETE`'s own `WHERE` and tail, which are no block.
- `tables`, `collections`, `magoi`, `sqlparse`, the stored formats.

## 3. Where the rewrite stands

```text
bind half  ->  Block
                 |
              the pass            stages 3 and 4, as they are
                 |
              sub::marked         each subquery whose form may be rewritten, marked
                 |
              finish              every subquery read; a marked one's read half gives
                 |                back its plan and a copy of its block as it left it
              sub::decided   --+  for each marked subquery: is its copy a candidate;
                 |             |  does the rule (or the estimate) keep it; the set
                 |             +- made, carried into and read, or the group; applied
              the read            one source, or join::read
```

- **`sub::marked`** reads the block and changes nothing. It gives a list: each
  subquery section 4's first table lets through, by its number, its form and where it
  stands. None, an empty list, and the rest of `read_block` is today's.
- **`finish`** reads every subquery as today. A marked one is read as the correlated
  subquery it is, so its plan and its estimate are in hand and stay there if it is
  left as it is.
- **The copy.** A marked subquery's read half (`read_block`, told so by `finish_all`)
  clones its block after its own pass and its own `sub::decided`, before its own
  reads, and gives the clone back beside the plan, where the block is then one section
  4's rule 4 lets through and the clone is within the budget (rule 11); else it gives
  none, and the subquery stays. So the copy is `S` as stages 3 and 4 and this stage
  left it: a sort key its holder does not read gone, a plain subquery in its `FROM`
  merged, a subquery inside it made a set (section 12).
- **`sub::decided`** takes the marked subqueries in the order their forms stand in the
  block (the conjuncts' list, then the items). For each with a copy: the rest of
  section 4's rules; then section 9's rule, or section 10's weighing, by the choice;
  then what is applied.
- **After it** the block goes to its own reads once, as today. A set kept is a
  finished subquery in `FROM` among its sources; a group kept is a table among them;
  either way the block is a join.
- **The pass does not run again.** A set is not merged (it is a `DISTINCT` or a
  grouping, which stage 4 leaves), and stage 3's rules have nothing to say of it: its
  `LEFT` join is read by the item or by the conjunct that waits for it.
- **Stage 1's rewrite runs after it**, in `join::read` as for any join: an equality of
  the new `ON` is in its classes, and a condition of constants on the block's column
  is inferred onto the set's, where it filters the set's rows as they are tried.

**The switch.** `Rewrites` gains `Merges`: stages 1, 3 and 4 alone, a plan as it was
before this stage. `Choices::subjoins()` is true where `rewrites` is `On` and the
statement is not the reference; `merges()` is true for `On` and `Merges`, `proofs()`
for those and `Proofs`, `rewrites()` for those and `Conditions`.

**The choice.** `Choices::weigh: Option<Weigh>`:

| `Weigh` | A candidate is kept |
| --- | --- |
| `Rule` | Where section 9's rule says, for the forms step 5's gate gives it |
| `Chosen` | Where the estimate says the block costs less (section 10); a set only |
| `Always` | Always |
| `Never` | Never |

`Choices::weighed()` is the one place it is decided: `Never` where `subjoins()` is
false; `None` under an order, reads or lengths a test gives is `Never` (the set is a
source no such choice names: assumption 18); else the default, `Never` until step 6
and `Rule` from it. `for_subqueries` passes it on settled. `Chosen` also needs
`Choices::estimates()`.

**Each rule notes itself** (`exec::note::fired`): `Rule::SubSet` for an `EXISTS` or an
`IN` made a set, `Rule::SubAnti` for a `NOT EXISTS` or a `NOT IN`, `Rule::SubGrouped`
for an aggregate, `Rule::SubSemi` and `Rule::SubAntiGroup` for the group's two kinds.

## 4. Which subquery is a candidate

**Marked**, by `sub::marked`, from `B` and `S` as bound:

| | Rule | Why |
| --- | --- | --- |
| 1 | `Choices::weighed()` is not `Never` | Section 3 |
| 2 | `S` is correlated | An uncorrelated one runs once already (assumption 14) |
| 3 | `S` is one block, not a compound | A compound's arms would each need the keys |
| 5 | Its number stands once in `B`: in no other expression, and in no capture's alias | One plan of the two is in the block |
| 6 | `E` stands as the table of forms says | Below |
| 13 | For the four that are conjuncts: no conjunct of `B` that can fail is inside a group and placed, in the order written, at `E`'s table or after it | Section 11: it cannot wait for a table outside its group |
| 14 | `B` is not one source with sort keys and a window | A block of one table can read its keys in an index's order and stop, and makes its items for the window's rows alone; a join sorts every row (assumption 11) |

The forms, rule 6:

| `E` | Where it stands |
| --- | --- |
| `EXISTS (S)` | A whole conjunct of `B`'s scope |
| `NOT EXISTS (S)` (`Bound::Not` of it) | The same |
| `x IN (S)`, not negated | The same; `x` a bare column of `B`'s row or a captured value |
| `x NOT IN (S)` | The same; `x` a bare column never NULL in `B`'s rows (`known::Row::not_null`) |
| `(S)` as a value | Anywhere in one select item of `B` |

**A candidate**, by `sub::decided`, from the copy:

| | Rule | Why |
| --- | --- | --- |
| 4 | The copy holds no subquery of an expression, and its sources are tables (from step 7: or subqueries in `FROM` already read, section 12) | Read a second way, a subquery still bound in it would be read twice under one number |
| 7 | Every capture of `S` is a `Capture::Column` or a `Capture::Outer` | An alias's value can fail, and is evaluated once a run today |
| 9 | No conjunct of `S` can fail (`Bound::fails`) | Section 11 |
| 10 | `S` has no window | A `LIMIT` counts rows for one outer row |
| 11 | The clone is within stage 4's budget: `MERGE_NODES` nodes, no expression taller than `MERGE_HEIGHT` | The stack: a clone recurses once a level |

And by what it becomes:

| It becomes | `S` besides |
| --- | --- |
| A set, for `EXISTS`, `NOT EXISTS`, `IN`, `NOT IN` | Plain: no grouping, no `distinct`. An `IN`'s item a bare column of its row, and for `NOT IN` never NULL in `S`'s rows. Rules 8 and 12 |
| A set, for `(S)` as a value | A grouping with no key, no `HAVING`, no `distinct`; its item reads aggregates and constants alone; each aggregate's argument cannot fail; no aggregate that can fail when its group ends: `count`, `min`, `max` and `avg` cannot (`State::end`), and a `sum` is taken only where its argument is a bare REAL column (an INTEGER `sum`: assumption 7). Rules 8 and 12 |
| The group, for the four conjunct forms, where rule 8 does not hold | Plain; one source, a table; an `IN`'s item as above (section 13) |

| | Rule | Why |
| --- | --- | --- |
| 8 | Every `Bound::Outer` in `S` is one side of a correlating equality, a conjunct of `S`'s scope (its `WHERE`, or an `ON` inside no group) | The set is grouped by the keys; a captured value anywhere else needs the outer row |
| 12 | With its correlating equalities taken away, `S`'s sources are still joined: each is reached from the first through conjuncts that read two sources | Else the set is a product of tables that only the captured value joined (assumption 27) |

Not asked: what else `B` is. It may group, be a `SELECT DISTINCT`, be an arm of a
compound, run for each row itself, hold other subqueries, join any tables. For a set,
`S` may join several tables, outer joins among them: the set is a block of its own.

A subquery that fails a rule stays as it is today. Among them: a quantified
comparison; a scalar subquery with no aggregate; a row `IN`; a subquery in a `HAVING`,
a sort key, an aggregate's argument, a select item under `OR`; an aggregate whose
correlation is no equality. Section 21 lists them.

## 5. The set made first: `EXISTS` and `IN`

`S` is `SELECT .. FROM f WHERE p AND c1 = v1 AND .. AND cm = vm`, `p` its other
conjuncts. The set is

```text
D  =  SELECT DISTINCT c1, .., cm FROM f WHERE p
```

and `WHERE .. AND EXISTS (S)` becomes `JOIN D ON D.c1 = o1 AND .. AND D.cm = om`, `oi`
the outer value of `vi`. For `x IN (S)` with item `i`, the set is `SELECT DISTINCT i,
c1, .., cm ..`, and the `ON` has `D.i = x` too.

- **Each equality of the `ON` is the correlating equality**, by its own `By` and at its
  span, with the set's column where the key stood and the outer value where the
  captured value stood. An `IN`'s is by the `IN`'s `By`, at the `IN`'s span.
- **The `distinct` compares each column by its equality's collation** (`By::Index`'s;
  none for a type with one order). So two rows of `D` are never equal in the
  comparisons of the `ON`, and a row of `B` meets one row of `D` at most. An inner
  join then keeps a row of `B` once where `S` gave it a row, and drops it where `S`
  gave none. A key that is NULL is a row of `D` that matches nothing, as `c = v` is
  never TRUE of it.
- **Why the comparisons agree.** `Ordered` (a `DISTINCT`'s equality) and `=` by
  `By::Index` both compare by `Collations::compare`, REALs by `total_cmp`. By
  `By::Numbers`, an INTEGER against a REAL, `integer_against_real` gives one REAL
  equal to an INTEGER and one INTEGER equal to a REAL.
- **`S`'s own conjuncts, joins and outer joins** stay in `D` as they are. Its sort keys
  go (a set has no order to give), and its items but an `IN`'s.
- **Where the loops go** is the chooser's, as for any join: the block's table first
  and the set held, tried for each row; or the set first and the block's table looked
  up through an index on the outer value's column. The second is new: today the block
  around is always the outer side.
- **Where the order of `B`'s rows reaches a value, the set is never read first**
  (assumption 21, confirmed). That is a `B` that groups, is a `SELECT DISTINCT`, is
  marked `ordered`, or is marked `by_row_id` (an arm of a compound, or stage 4's
  mark). There the set is joined as a `CROSS JOIN`'s table is (`Joined::Cross`), its
  equalities conjuncts of the `WHERE` (`on: None`): the planner keeps it after every
  table written before it in its run. A block of one table is then read first, in row
  id order, as a join's first table is, and each of its rows comes once or not at
  all: the rows the grouping, the `DISTINCT` or the compound sees come in the order
  the reference has. A `B` of several sources follows its loops, as it does today.
  The sets of section 6 and section 7 are `LEFT`-joined, and so always after.

## 6. `NOT EXISTS` and `NOT IN`

The same set, joined by `LEFT JOIN` on the same equalities, and in place of `E` a
conjunct of `B`'s scope `D.c1 IS NULL`: the first column of the `ON`.

- **A row of `B` the join filled is one `S` gave no row.** In a row the join matched,
  `D.c1` is not NULL, since `D.c1 = o1` was TRUE. So the conjunct keeps the filled
  rows alone. It reads the set, so it waits for the set's group (`Place::Waits`), and
  is the fill's `after`, as the hand-written form shows (the opening).
- **`NOT IN`** is `NOT EXISTS` of `i = x` only where neither `x` nor `i` can be NULL:
  with a NULL on either side `x NOT IN (S)` is not TRUE, where the join would keep the
  row. Rule 6 and the table after it ask stage 3's facts of both: `x` a column never
  NULL of `B`'s rows, `i` a column never NULL of `S`'s (`known::row`). A captured
  value of `B` as `x` is not known never NULL, and stays.
- **Stage 3 does not undo it.** A `LEFT` join is made inner where a conjunct refuses
  its NULLs; `IS NULL` asks for them. The pass does not run again in any case.

## 7. An aggregate taken below the join

`S` is `SELECT e FROM f WHERE p AND c1 = v1 AND .. AND cm = vm`, an aggregate query
with no `GROUP BY`, `e` an expression over its aggregates `a1 .. ak`. The set is

```text
D  =  SELECT c1, .., cm, a1, .., ak FROM f WHERE p GROUP BY c1, .., cm
```

joined by `LEFT JOIN D ON D.c1 = o1 AND ..`, and where `(S)` stood in the select item
stands `e` with each aggregate replaced by its column of `D`.

- **Each key's collation is its equality's**, as section 5's `distinct`. `D` has one
  row for each value of the keys, so the `LEFT` join gives each row of `B` once.
- **Over no rows.** Where `S` found no row for an outer row, its one group is over no
  row: `count` is 0 and every other aggregate NULL. The join fills that row of `B`
  with NULLs. So a `count`'s column is read as `coalesce(D.aj, 0)`, and any other as
  `D.aj`: `e` is then evaluated over what `S` would have given it.
- **`e` reads aggregates and constants alone.** A bare column of an aggregate query
  with no `GROUP BY` is its group's shown row, which a grouping by keys does not give
  the same way.
- **`e` is evaluated in `B`**, for each row that reaches `B`'s tail, as the subquery
  was: the same values, the same errors (`count(*) * 9223372036854775807`).
- **An aggregate's `DISTINCT`, its collation and the row a `min` shows** are the
  group's, as written.
- **Several in one block** are several sets, each a `LEFT` join of one row at most:
  none multiplies the rows the next sees.

The `ON`'s conjuncts go at the end of `B`'s list; no conjunct of `B` is replaced, and
none waits.

## 8. What is applied, and undone

`B` has `n` sources and a row of `r` columns. `D`'s result has `d` columns.

**Applied:**

- **The source.** A `Source::Derived` is pushed: `D`'s blocks bound, made of the copy;
  its columns named and typed as their items (a key's column name, an aggregate's
  text), its number `S`'s, the name it goes by `s<number>`, for the text of an
  `EXPLAIN` alone. `joined` gains `Inner`, `Left`, or `Cross` where section 5 says the
  set is never first; `starts` gains `r`.
- **`B`'s aggregates' positions.** An aggregate of `B` is the column after the row's:
  where `B` groups, each position at `r` or after moves by `d` (`Bound::moved`), in the
  items, the `HAVING` and the sort keys.
- **The `ON`.** Its equalities, `on: Some(n)` (`on: None` for a `Cross`), `reads` by
  `conditions::reads_of`. For a conjunct form they take `E`'s place in the list, in
  the order of `S`'s conjuncts, an `IN`'s equality last; for `NOT EXISTS` and `NOT IN`
  the `IS NULL` conjunct after them, `on: None`. For an aggregate they go at the end.
- **The item**, for an aggregate (section 7).
- **`waits`** (section 11).
- **Set aside, for the undo:** `E`'s conjunct or the item's value as it was, with
  `S`'s finished plan in it, and each `waits` added.

**Undone** (by the weighing, or where the set passes its bound): the source, its
`joined` and its `starts` popped; the positions moved back; the `ON`'s conjuncts
removed and `E`'s put back in its place, or the item's value; the added `waits` taken
off. The block is then equal to what it was (`PartialEq`), which a debug build
asserts.

Nothing of `B` before `r` moves, so no expression of `B` but an aggregate's position
is touched, and no capture of another subquery of `B`.

**Then, for a set:** `from::carry` carries into `D` what stage 4 carries into a
subquery in `FROM`: a condition of constants on its key, written or inferred through
the `ON` (`u.id = 2` gives `D.user_id = 2`, in `D`'s `WHERE`, on a key). `D` is read
(`block::read_derived`): its plan and its estimate. Where `D`'s estimated rows times
`ROW_BYTES` pass `HOLD_BYTES`, it is undone: a set is held in memory outside the
budget (assumption 13).

## 9. The rule

Your decision of 29 November 2026 (assumption 3): the rewrite is made by a rule, with
no number weighed.

**A candidate is kept where its plan, as `finish` read it, answers no correlating
conjunct through an index**: no read of it is made from a captured value. That is no
`Access::Made` whose templates take an `Operand::Captured`, at the read of a block of
one source, or at any step of its join. An `Access::Made` from a set or a scalar
subquery alone does not count: it answers no correlation.

- **Why this line.** Where an index answers the correlation, a run searches it and
  reads the rows it finds, which is what a join's lookup of the same table costs: the
  subqueries plan's step 7 measured the two alike. Where none does, each run scans.
- **It reads nothing.** The plan is in hand; the rule is a walk of its accesses
  (`block::node_parts`'s). It reads the plan and not the schema, so it follows what
  the planner chose for the subquery (assumption 25).
- **The set is still bounded** by its estimate (section 8's last paragraph), which is
  made when it is read, as any subquery in `FROM`'s.
- **What is carried in** makes a set cheap where the block holds its outer value to
  constants: with `WHERE u.id = 2` the set reads the rows of `user_id = 2` alone.

What the rule does not see:

- **A column of few values with an index.** `(SELECT count(*) FROM orders o WHERE
  o.status = u.status)` has an index to answer it, so it stays, and each run reads a
  fifth of `orders`.
- **The loops started from the set** where an index answers: `EXISTS (.. o.user_id =
  u.id AND o.total > 100)` with an index on `o.user_id` stays, and walks every user.
  Section 5 of `docs/remaining_work.md`'s "the order is fixed" is answered only where
  no index answers the correlation.
- **A block that keeps few rows** by a condition that is no constant on the outer
  value: a set reads its table whole, where the few runs would each have scanned it
  to their first match.
- **How many values the set holds** against the rows that try them, and where a run
  stops. A held set costs its one scan and `rows * values * TRY`; the runs it replaces
  cost a whole scan each only where they find no row, and an `EXISTS` that finds its
  row early stops there. So a set can lose to runs that stop early, or to a block
  that asks for few rows (a `LIMIT` with no sort key stops after one or two runs,
  where the set has read its table whole). Step 5 measures both.

**Which forms the rule takes is step 5's gate** (assumption 26). The one loss measured
is the aggregate's; the same measurement had a correlated `EXISTS` cost less than the
join of the same rows with no index too. That join was not a set, and nothing has
timed a set. So the forms are built and held under `Always` first, measured each way,
and the rule is given, at the gate, the forms the measurement supports.

## 10. Weighed by the estimate

Built, and a test's choice (`Weigh::Chosen`) until step 5's gate, where you may make
it the default for a set in place of the rule. For a set only: a group's cost is the
chooser's already (section 13).

After `finish`, for a block with candidates:

1. **The numbers.** `numbers::gather` of `B`'s sources: each table's length, and its
   statistics where the statement reads them. A block of one table, and a statement's
   own block, read them here where today they read nothing (assumption 4). No range
   is counted.
2. **As it is.** `sub::cost(B)`, below.
3. **For each candidate, in order:** applied, carried into and read (section 8), then
   `sub::cost(B)` again. Kept where it is less than the cost before, and that cost is
   then the one the next candidate is weighed against; undone otherwise, a tie too.

**`sub::cost`** is the estimate `join::read` makes of a block, by the same functions,
over the block by reference: `Layout::of`, a `Problem` with no pick (each table's read
by the rule, `Problem::looked`), `Problem::order`, `costed_as`, then `estimate::block`
with the block's tail, then what its uncorrelated subqueries and its subqueries in
`FROM` cost, each once. A block of one source is a `Problem` of one. So:

- **As it is, a conjunct `E` costs a run of `S` for each row that reaches it**
  (`estimate::conjunct_cost`, which reads `S`'s finished estimate, cut under `EXISTS`
  to the share it needs), in `Problem::step`; an item's subquery a run for each row
  that reaches the tail (`estimate::block`).
- **Applied, the set costs its own estimate once** (`estimate::derived_costs`) and its
  step what a held subquery in `FROM` costs (`TRY` a row tried), or nothing held where
  it is first and the block's table is looked up.
- **Both are the same function of the same numbers**, so what the two share (the
  block's other tables, its other subqueries) is equal on each side.

What it is not: the plan `join::read` then makes. That one has stage 1's inferred
conditions, the counts of stage 5 and the second layout. The weighing sees the block
before them, for both sides alike (assumption 5).

**A block that runs for each row.** Its estimate is one run's. The set is made once a
statement, however many runs. Its whole cost is counted in the one run weighed, so a
set is kept only where it pays in a single run (assumption 12).

**By the numbers of the case measured** (1,000 users, 10,000 orders, `SELECT u.id,
(SELECT count(*) FROM orders o WHERE o.user_id = u.id) FROM users u`), and of the same
statement's `EXISTS` (`SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM orders o
WHERE o.user_id = u.id)`), by `choose::read_cost` (a scan the table's length; ranges
`SEARCH`, 100, each and `BY_ID`, 64, a row gathered), ten rows taken for a value of
`user_id`, so 1,000 values:

| | As it is, 1,000 runs | Applied | The rule |
| --- | --- | --- | --- |
| The `count`, no index on `orders.user_id` | A scan each, 10,000: 10,000,000 | The set made, 10,000; its 1,000 rows held and tried for 1,000 rows at `TRY`, 0.3: 300,000. Some 312,000 | A set |
| The `count`, an index on it | A search and ten rows by id each, 740: 740,000 | The same 312,000 | As it is |
| The `EXISTS`, no index | A scan each, cut under `EXISTS` to the one row of ten it needs, 1,000: 1,000,000 | The set made, 10,000; read first, 1,000, and `users` looked up by its key for each, 164: some 175,000 | A set, if the gate gives the rule this form |
| The `EXISTS`, an index | 740 cut to 74: 74,000 | The same 175,000 | As it is |

So the estimate would keep the set for the first three and the runs for the last; the
rule agrees with it on all but the second. Against runs an index answers, a held set
pays where `values * TRY` is less than a run, `SEARCH + BY_ID * rows a value`: at ten
rows a value some 2,500 values or fewer, and more as a value has more rows.

**Where this departs from what was measured.** The subqueries plan's step 7 timed these
on the laptop server: with no index the `count` took 13 times the join of the same
rows, which the first row agrees with; with an index it cost what that join cost, and
the `EXISTS` cost less than the join either way. The join timed there looked `orders`
up for each user, or held it; a set is another read, and nothing has timed it. The
second row has the estimate choose the set by 2.4 times against runs that were not
slow, and the third has it, and the rule, choose the set where the `EXISTS` beat a
join. Step 5 times all four each way, and its gate is where both are judged: the table
says what each would choose, not that it is right. Worked by hand; nothing was run
(section 22).

## 11. Conditions that can fail

**No condition that can fail is evaluated on more rows than the reference evaluates it
on**, for the reference's order of loops, as stages 3 and 4 hold (assumption 6,
confirmed). The reference runs `S` for each row that reaches `E`, scanning: a conjunct
of `S` is evaluated on the rows a run reaches, and a conjunct of `B` written after `E`
only on rows `E` kept. A set reads every row of `S`'s tables once, a held group's
table is filtered once, and a join places a conjunct by what it reads.

- **`S`'s conjuncts cannot fail** (rule 9), so the set, or a held table's filter, may
  evaluate them on every row. The correlating equalities cannot by their form. An
  aggregate's argument cannot, and an aggregate that can fail when its group ends is
  not grouped below (assumption 7, confirmed).
- **The `ON` cannot fail**: for a set, equalities of a column and a column or a
  captured value; for a group, `S`'s conjuncts.
- **A conjunct of `B` that can fail** and that the reference evaluates only on rows
  `E` kept would, placed by what it reads, be evaluated at its table before the set or
  the group is joined. So each conjunct of `B`'s scope that can fail and is placed, in
  the order written, at `E`'s table or after it is given `waits`: the set, or the
  group's table. `places` puts it at the latest of what it reads and waits for; for a
  `LEFT`-joined set it waits for the group, after the `IS NULL` conjunct in the list's
  order; for a semi-join's or an anti-join's group it is the fill's `after` (section
  13). One placed before `E`'s table is evaluated before it in the reference too, and
  is free. Waiting only takes evaluations away, so the rule is wider than the
  reference needs: a conjunct at `E`'s table written before `E` waits too.
- **One inside a group cannot wait** for a table outside it: its place is its group's.
  Rule 13 leaves such a subquery as it is.
- **An aggregate** removes no row of `B`, and no conjunct waits. Its item is evaluated
  for the rows it was.
- **Another subquery of `B`** is a conjunct that can fail (`fails` says so of any
  subquery), so one written after `E` waits, and runs for the rows `E` kept, as today.

A new order of the loops evaluates other rows, as any change of the order does today.

## 12. Every level of a nest

Your decision of 29 November 2026 (assumption 9): not the innermost alone.

```text
SELECT u.name FROM users u WHERE EXISTS (
  SELECT 1 FROM a WHERE a.x = u.id AND EXISTS (SELECT 1 FROM b WHERE b.y = a.id))
```

The read half goes outside in: `users`' block runs its pass and marks the `EXISTS` of
`a`; `finish` reads that subquery, whose own read half marks and reads the `EXISTS` of
`b` and makes it a set, `a JOIN (SELECT DISTINCT y FROM b) s1 ON s1.y = a.id`. Until
step 7 the copy handed back must hold tables alone (rule 4), so the subquery of `a`,
now a join to a set, stays, and runs for each user with its set made once a statement.
From step 7:

- **Rule 4 lets through a copy whose sources are tables and subqueries in `FROM`
  already read**: a set this stage made, or one written that stage 4 left. It still
  holds no subquery of an expression: one left as it is inside `S` keeps `S` as it is.
- **The copy holds finished plans.** Its set, `SELECT DISTINCT a.x FROM a JOIN s1 ON
  s1.y = a.id`, is read as a subquery in `FROM` whose own source `s1` is read already.
  Three places expect a subquery in `FROM` to be bound and are made to pass over one
  that is not: `finish_all` (`block.rs`, `Slot::Derived`), `from::step` and
  `from::carry`. `from::mergeable` already gives `false` for one with no blocks, and
  `known.rs`'s `source` matches on them (read again at the step).
- **One number, one plan in the statement.** `s1` keeps its number. It stands in the
  subquery's plan as it is, and in the copy; `sub::decided` keeps one of the two, so
  the executor makes `s1` once, by its number, whichever.
- **Rule 12 guards the product.** An inner set whose outer value came from two levels
  up is joined in its block by `s1.k = captured value` alone; that equality is then a
  correlating equality of the block, and taken away it leaves `s1` joined to nothing.
  Such a subquery stays. Where the inner set has a key on the middle block's own
  column too, it stays joined, and both are keys.
- **The clone goes down finished plans**, once a level of sets. Rule 11's budget
  bounds its expressions, not its depth; the stack measurement of step 7 is its gate,
  and a bound on the levels handed back is what it adds if a shape fails.
- **The group is one level.** Its table is a table, so a subquery that became a join
  inside is no group; it can be a set.

## 13. A semi-join as a group of the loops

Your decision of 29 November 2026 (assumption 2): built in this plan, after the set,
for what a set cannot take. Its steps come after step 5's gate, where you may leave
them out (assumption 22).

**What it is for.** A correlation that is not by equalities alone: `EXISTS (SELECT 1
FROM events e WHERE e.user_id = u.id AND e.at > u.joined)`. With no index to answer it,
each run scans `events`; in a group `events` is read once and held, and each user
tries the held rows. Not a set too large to hold, which I told you it took: the
group's table has at least the set's rows and counts against `HOLD_BYTES`, and past
the budget it is read again for each outer row, which is the run.

```text
SELECT u.name FROM users u
  WHERE EXISTS (SELECT 1 FROM notes n WHERE n.user_id = u.id AND n.id > u.age)

today                                      with the group
scan users AS u                            join
  filter: EXISTS (subquery 0)                scan users AS u
    subquery 0, run for each row             where a row matches
      scan notes AS n                          hold notes AS n
        filter: user_id = outer(id)              joining: n.user_id = u.id
          AND id > outer(age)                      AND n.id > u.age

  written by hand from the lines of the opening; this statement was not run
```

**Which.** A candidate of one of the four conjunct forms that rule 8 turns away from
a set, whose copy is plain and has one source, a table of the partition or a system
table (section 4). An `IN`'s item is a bare column, and `NOT IN` asks never NULL of
both sides, as for a set.

**Applied.** `S`'s table is pushed as a source of `B`, joined `Joined::Semi` (for
`EXISTS` and `IN`) or `Joined::Anti`; `B`'s aggregates' positions move by its width
(section 8). `S`'s conjuncts, each captured value put back as its outer value
(`Bound::moved`, its `outer`), take `E`'s place in the list, `on: Some(n)`; for `IN`
and `NOT IN` the equality `i = x` after them, by the `IN`'s `By`. Section 11's `waits`.
`E` and `S`'s plan go.

**The layout.** `FROM` stays a flat list:

- `Layout::of` puts a `Semi` or an `Anti` source in the run an inner join's table
  would join, and makes it a group of its one table, `by` itself.
- `Layout::inside` counts its `ON` as inside its group, as a `LEFT` join's.
- **It is placed after every source its `ON`'s conjuncts read**, and anywhere after
  that: `Problem::may_place`, beside the rule that holds a `CROSS JOIN`'s table after
  those written before it, and `Layout::allows`. A semi-join keeps or drops a row of
  what is before it and reads nothing else, so it passes any table its `ON` does not
  read (assumption 23).
- `Layout::crossed` may move it across a `LEFT` join's table its `ON` does not read,
  as it moves an inner join's.
- `places` needs no change: a conjunct of its `ON` that reads no column of its table
  stands before the group (`Place::Before`), the others at its table; one of `B` that
  waits for its table waits for the group (`Place::Waits`).

**The loops.** `Fill` gains `kind`: `Nulls` (today's), `Semi`, `Anti`.

| | `Nulls`, today | `Semi` | `Anti` |
| --- | --- | --- | --- |
| The conjuncts before the group are not TRUE | The row of NULLs; `after`; goes on once | The outer row is dropped | `after`; goes on once |
| A row passes the group's last step | Flag set; `after`; goes on, and back for more | Flag set; `after`; goes on once. Back at the group, its frames are left: no further row is tried | Flag set; the group's frames are left; nothing is given |
| Its first step has no more rows, flag clear | NULLs in its columns; `after`; goes on once | Nothing | `after`; goes on once |

`after`, the conjuncts that wait for the group, are section 11's: they read none of
its columns. For a semi-join they are evaluated on the row its first match completes,
and a row they do not keep is dropped, no further match tried. A held table is read
at the first outer row that reaches it and counts against `HOLD_BYTES`, a looked-up
one is read through its index for each outer row, as any step is.

**The estimate.** The group's table is costed as a later table of a join is, held or
looked up, the cheaper taken, with no cut for stopping at the first match. The rows it
passes on: for a semi-join the rows that reach it times the rows it would give each,
no more than 1; for an anti-join a half, as `NOT EXISTS` is weighed today (assumption
24). "After a group, never fewer rows than reached it" is skipped for both kinds, in
`Problem::order` and in `costed_as`.

**The facts.** `known::Scope` takes a `Semi` or an `Anti` source as no source of the
block's rows: it is not asked to be pinned, gives no unique set, and its `ON`'s
conjuncts are none of the block's scope. So a block's keys, its fixed columns and its
one row are what they were with `E` a conjunct.

**Every place that asks how a source is joined**, read on 29 November 2026 by a search
for `Joined::` outside the tests:

| Place | Today | With the two kinds |
| --- | --- | --- |
| `Layout::of` (`join.rs`) | A run, a `LEFT` group, a `RIGHT` group | Above |
| `Layout::inside` | `Left`, `Right` | And the two |
| `Layout::crossed` | Moves `Inner` and `Comma` | And the two |
| `Layout::allows`, `Problem::may_place` | `Cross` after those before it | And the two after what their `ON` reads |
| `proofs::dropped` (`proofs.rs:782`) | Drops a `Left` table nothing but its `ON` reads | Asks `Left` alone: a group's table, which nothing else reads, is never dropped. Asserted by a test |
| `proofs::inner` (`proofs.rs:909`, `939`) | Makes a `LEFT` or a `RIGHT` group inner where a conjunct refuses its NULLs | No conjunct outside reads a group's columns, so none refuses them; it asks the kind and leaves the two |
| `from::mergeable`, `from::merge` (`from.rs:144` to `151`, `259`, `359`) | A subquery joined `Left` or `Right` | A group's table is a table, never a subquery in `FROM`; a subquery in `FROM` written in `B` beside a group merges as it did, the group's place moving with the sources |
| `conditions::joined`, `lent` | A scope for each set of groups | The group's `ON` is a scope of its group, as a `LEFT` join's; nothing is lent to it, since its table is in no later segment (section 21) |
| `query.rs`, the binder's four kinds | Written joins | Unchanged: no statement writes a semi-join |

The pass does not run after a group is made, so the rows of `proofs.rs` and `from.rs`
say what those rules would do, and matter where a block with a group is itself a copy
handed back (section 12): it has two sources, so it is no group, and a set made of it
holds the group inside.

**`explain.rs`.** Where a `Nulls` fill writes `fill with NULLs`, a `Semi` writes `where
a row matches` and an `Anti` `where no row matches`, its step under it (assumption
29).

**The rule** is section 9's: the group is made where `S`'s plan answers no correlating
conjunct through an index. Where one does, a run is the group's lookup already. The
estimate's weighing has no part: held or looked up is the chooser's choice at the
step.

## 14. Results kept by captured values

For every correlated subquery left as it is: one the rule leaves, and everything
section 4 turns away. Today the same outer values run it again ("Nothing is kept
between runs", `docs/remaining_work.md`, section 5).

- **What is kept.** In `exec/subquery.rs`'s `Runner`, by a subquery's number: a map
  from a key to what the run gave. For a scalar its value, for `EXISTS` whether it
  found a row, for `IN` and a quantified comparison their answer (TRUE, FALSE or
  NULL).
- **The key** is the captured values, and for `IN` and a quantified comparison the
  operand's value too, encoded so that two keys are equal only where every value is
  the same value: a type's tag and its bytes, a REAL's bits. `-0.0` and `0.0` are two
  keys, and a NaN equals itself.
- **A hit runs nothing.** A miss runs as today, stopping where it stops today, and
  keeps the answer. A run that fails keeps nothing.
- **Bounded.** `KEPT_RUNS`, 1,024 results a subquery, and a key and a result of more
  than `KEPT_BYTES`, 1 KiB together, not kept. Past the count nothing more is kept and
  nothing is dropped. Neither number is measured (assumption 15).
- **Why it is the same answer.** A subquery reads the query around it through its
  captures alone, and a statement reads the tables as it found them: a write gathers
  before its one call. No function gives two answers for the same arguments.
- **A row subquery** keeps its last run today (`Runner::last`); it is left as it is.
- **The estimate is unchanged**: a run for each row. So no order of loops moves by
  this, and section 10 weighs a set against runs that may cost less than it says
  (assumption 15).

`note::run` counts fewer runs where outer values repeat; the tests that count a run a
row with repeated values are edited, each listed at the step.

## 15. Writes

An `UPDATE`'s and a `DELETE`'s own `WHERE` and tail are no block: a subquery that is
their conjunct stays (assumption 17), and its results are kept (section 14). A
subquery in any block of a write (an `INSERT`'s query, a subquery's own block) is
rewritten as any. An `INSERT` from a query whose subquery became a join can insert the
same rows in another order, so they take other ids.

## 16. What a statement gives

- **Its rows are the reference's**, as a set with each row as often, wherever the
  reference runs without an error; and for an order of loops the reference cannot have
  (the set first), wherever both run, for a statement whose rows do not rest on their
  order, as stage 3 has it.
- **A statement runs wherever its reference runs**, for the reference's order of loops
  (section 11).
- **A subquery's tables are read though no row reaches it**: a set is made when its
  source is first read. Nothing it evaluates can fail. A group's held table is read at
  the first row that reaches it, as any held table.
- **The sequence**, rule by rule:

| Rule | The sequence |
| --- | --- |
| A result kept (section 14) | The same |
| An aggregate below a join | The block's, as today, where it was one table; a join's loops otherwise, chosen again over one more source |
| `NOT EXISTS`, `NOT IN` by a set | The same: the set is read after everything before it |
| `EXISTS`, `IN` by a set | The loops': the block's as today where the set is held; the set's values' order where the loops start from it |
| `EXISTS`, `IN` by a set, the block's order reaching a value (section 5) | The same: the set is never first, and a block of one table is read in row id order, so a group's shown row, a REAL `sum` and the row a `DISTINCT` or a plain `UNION` keeps are the reference's |
| A group (section 13) | The block's where it was one table, read in row id order as a join's first table is; the loops' otherwise, the block's other tables ordered again with the group among them |

  With an `ORDER BY` whose keys leave no tie, every statement gives the sequence it
  gives today. A `LIMIT` with no `ORDER BY` can take other rows.
- **Memory.** A set is held whole, outside `HOLD_BYTES`, where a run held nothing past
  its own tables. A group's table is held within `HOLD_BYTES`, with the block's.
- **The text of an `EXPLAIN` changes** for every statement a rule fires on. Under the
  rule, which statements those are follows the indexes; under the estimate's weighing,
  the tables' lengths and their statistics too.

The guide says a correlated subquery is run for each row that reaches it, as what the
planner does now; those lines are rewritten (section 19).

## 17. The stack

- `sub::marked` and `sub::decided` are functions of their own, not inlined, loops over
  lists of their own, called from `read_block` under every level of subqueries. The
  walk for a subquery's form and its number's other standings is a loop over
  `Bound::parts`; the rule's walk of a plan's accesses is `block::node_parts`'s.
- A marked subquery's block is cloned once, in its own `read_block`: rule 11 keeps its
  expressions under `MERGE_HEIGHT` levels. Until step 7 it holds no plan. From step 7
  it holds the plans of its subqueries in `FROM`, and the clone goes down them
  (section 12).
- `sub::cost` clones nothing: a `Problem` borrows the block's parts.
- A set is read by `block::read_derived`, a level of the read half as a subquery in
  `FROM` is today.
- The loops' frames gain nothing: a fill's kind is read where its flag is.
- `depth` gains: `EXISTS` nested 16 deep, each naming the one around it, by sets at
  every level (from step 7; before it the innermost alone); 16 scalar aggregates in
  one select list; a `NOT IN` under the tallest `WHERE`; a candidate whose equality
  sits in a chain of 200 `AND`; a group whose `ON` is the tallest chain; 8 groups in
  one block. And `forced_all`, a phase of its own after `analysed_all`: each planned
  under `Weigh::Always`, asserted to fire, written, run, and planned under `EXPLAIN
  ESTIMATE`.
- Measured on 448 KiB, 10 runs of 10, after each of steps 1 to 4 and 6 to 10.

## 18. Tests

Each oracle holds the layer against something written apart.

- **`sub_joins`**, new, by hand:
  - the switch and the choice: `Merges` a plan of before; `Never`, `Rule`, `Chosen`,
    `Always`; nothing under an order or lengths given;
  - each form of section 4 kept under `Always`, by its plan's text, against the
    reference's rows and `Rewrites::Merges`' at three factors; and beside it each rule
    of the tables that turns one away, the plan then `Merges`';
  - the copy: a subquery whose own pass dropped a sort key, merged a subquery in its
    `FROM` and proved a `DISTINCT` away, each the set's;
  - section 5: a key of each type; TEXT in `nocase` (`a` and `A` one row of the set);
    an INTEGER key against a REAL outer value and the reverse; `-0.0` and `0.0`; a NULL
    key and a NULL outer value; two keys; an `IN` with its item; a subquery that joins
    and one with a `LEFT` join inside; the loops started from the set, by lengths
    that make it the cheaper; and the set never first where `B` groups, is a `SELECT
    DISTINCT`, is an arm under a plain `UNION` or is marked `ordered`, by the row a
    group shows, the row a `DISTINCT` and a `UNION` keep, and a REAL `sum`, each the
    reference's;
  - section 6: rows with and without a match; `NOT IN` with a NULL on each side left
    as it is, and never NULL by a `WHERE` that refuses it;
  - section 7: each aggregate over no row, one row and several; `count(DISTINCT x)`;
    an item of two aggregates and a constant; two subqueries in one list; an item
    that fails for a row as the subquery's did; an INTEGER `sum` left as it is; `B` a
    grouping, a `SELECT DISTINCT` and an arm;
  - section 8: applied and undone, the block equal to what it was, with `B` grouping
    (its aggregates' positions); a set carried into; a set past `HOLD_BYTES` undone;
  - rule 12: two tables joined only through the captured value, left as it is;
  - section 9: each form with an index on its key and with none, by the plan; a made
    read from a set alone not counted; a subquery that joins, one table's read made
    from the captured value;
  - section 10: by lengths given through `Analysed::Given` and the tables' own, a set
    kept and not, either side of the cost; the table of section 10; what a plan reads
    by `note::lengths`; a block that runs for each row;
  - section 11: a conjunct of `B` that can fail after `E`, before it and at its
    table, by a division `E` guards; one inside a group (not rewritten); a subquery
    after `E` run for the rows `E` kept, by `note::run`;
  - section 12: a nest of two and of three, each level a set; an inner set whose outer
    value is two levels up, left; a level that holds a subquery left as it is; a
    subquery in `FROM` written in `S`.
- **`sub_groups`**, new, by hand, for section 13: each of the four forms by its text
  and its rows; each row of the loops' table by `exec::note`'s rows read (no row tried
  after a match; nothing read where the conjuncts before the group fail); a held table
  and a lookup; past the budget; a group placed between two tables of the block and
  after a `LEFT` join; `after` on a match, and on no match for an anti-join; two
  groups in one block; a group beside a set; `known`'s facts as they were; a group's
  table not dropped by stage 3; `B` a grouping (the shown row), an arm, a `SELECT
  DISTINCT`.
- **`subjoin_oracle`**, new (`SUBJOIN_ORACLE_SEED`, `SUBJOIN_ORACLE_N`): on
  `proof_oracle`'s tables, a block of one to three sources and one or two subqueries
  of a form drawn, correlated by one or two equalities or by an equality and a
  comparison, nested by a coin, with probes that must not fire (a conjunct that can
  fail, a window, a `NOT IN` of a column that can be NULL, two tables joined only
  through the captured value, an aggregate correlated by `<`). Each as the reference,
  under `Merges`, and under `Always` at three factors, as written and as chosen: the
  rows as sets; each rule counted (`note::rules`), each must-not asserted;
  `check_known` and `check_text` on every plan.
- **`sub_oracle`**, `join_oracle`, `group_oracle`, `union_oracle`, `from_oracle`,
  `write_oracle`: each plans a share of its statements again under `Always`, against
  its own check, and counts the rules that fired.
- **`sub_sqlite`**: the statements of section 22 against the rows SQLite gave, under
  `Always`.
- **`correlated`, `subqueries`, `sub_picking`, `quantified`**: their counts of runs
  hold a subquery run for each row. Each that holds that way is planned under
  `Rewrites::Merges`, and says so; each plan the rule moves (step 6), and each count
  section 14 changes, is listed at its step.
- **`kept`**, new, by hand, for section 14: a hit for each form by `note::run`; `-0.0`
  and `0.0`, a NaN, NULL; the operand in an `IN`'s key; a failed run kept nothing;
  1,024 and 1,025 distinct values; a result past `KEPT_BYTES`; a nested correlated
  subquery; a write's subquery.
- **`estimates`**: `sub::cost` of a block equal to the estimate `join::read` makes of
  it where no stage 1 rule fires and nothing is counted; a group's step, its rows
  passed on.
- **`explain`**: the two lines of section 13, whole.
- **`sqltests/subqueries/`**: a file of the forms, rows alone; `sqltests/explain/`
  pinned again where a text moved, and a file of the rewritten forms from step 6.
- **`costs`**, `sql_costs_part_four`, ignored, run by hand on the laptop server
  (section 20, steps 5 and 9).

Deliberate breaks, each made, seen to fail and put back:

| Break | Fails |
| --- | --- |
| The `distinct` left off the set | `sub_joins`; `subjoin_oracle` (a row twice) |
| The `distinct` in `binary` where the equality is `nocase` | `sub_joins` |
| A set joined by `JOIN` in a block that groups | `sub_joins`, the shown row; `group_oracle` and `union_oracle` under `Always` |
| An inner join for `NOT EXISTS` | `sub_joins`; `subjoin_oracle` |
| `NOT IN` rewritten where its item can be NULL | `sub_joins`; `subjoin_oracle`'s probe |
| A `count` read without `coalesce` | `sub_joins`; `subjoin_oracle` |
| `coalesce` on a `max` | `sub_joins` |
| A subquery with a conjunct that can fail rewritten | `sub_joins`; `subjoin_oracle`'s probe |
| A conjunct of `B` after `E` not made to wait | `sub_joins`, the division |
| An aggregate correlated by `<` taken as an equality | `subjoin_oracle`'s probe |
| Rule 12 not asked | `sub_joins`, by the rows the set's read walks (its rows are still right) |
| The undo leaving `waits` | `sub_joins`, the block compared |
| `B`'s aggregates' positions not moved | `sub_joins`; `group_oracle` |
| The rule counting a made read from a set | `sub_joins`, section 9 |
| A tie kept by the weighing | `sub_joins`, section 10 |
| The set's cost left out of `sub::cost` | `sub_joins`, section 10's table |
| A subquery in `FROM` already read, read again | `sub_joins`, section 12 (a debug build's assert) |
| A semi-join's group going back for a second match | `sub_groups`, a row twice; `subjoin_oracle` |
| An anti-join's group giving its matches | `sub_groups`; `subjoin_oracle` |
| A group placed before a table its `ON` reads | `sub_groups`; `subjoin_oracle`, as chosen |
| "Never fewer rows" kept for a semi-join | `estimates` |
| A group's table counted among the block's keys | `sub_groups`, `known`'s facts |
| A kept result's key without the operand | `kept` |
| A kept result's key comparing `-0.0` equal to `0.0` | `kept` |
| A failed run kept | `kept` |

## 19. Documentation

- **`docs/client/sql.md`**: section 4, "Subqueries": how often a subquery runs (a
  result kept by its captured values, its bounds; which subqueries are read once and
  joined, as a subquery in `FROM` or as a group, by which rule; what stays); the joins
  (a semi-join's and an anti-join's group, where it is placed, what it holds; a set
  held outside `HOLD_BYTES`); the table of what decides each read; "`EXPLAIN`" (the
  lines a rewritten subquery gives, the name `s<number>`, the two new lines); section
  5.6, the order of evaluation (a conjunct after a rewritten `EXISTS`); section 9, the
  list of what it does not do ("a subquery made a join" and "a correlated one's result
  kept" come off; section 21's goes on). Each new claim is run as
  `.claude/rules/client-guide.md` says.
- **`.claude/rules/sql.md`**: this plan among its plans; a line for `plan/sub.rs`; the
  lines of `plan/block.rs`, `plan/join.rs`, `plan/choose.rs`, `plan/known.rs`,
  `plan.rs`, `exec/join.rs`, `exec/subquery.rs`, `explain.rs` and the tests; "Adding a
  form of expression" (whether a form that holds a subquery is a candidate's form) and
  "Adding an aggregate" (whether it can fail when its group ends); the stack.
- **`.claude/rules/client-guide.md`**: the row of its table for `sql`.
- **`AGENTS.md`**: the plan out of "Plans not built yet"; the Architecture list's line
  for the SQL layer.
- **`docs/remaining_work.md`**: its opening and section 1; section 3, the gates;
  section 5, "Correlated subqueries made joins"; section 8's stage 6, its open question
  ("Whether stage 6 waits for stage 5") and the points "Correlated subqueries made
  joins", "A correlated subquery's result kept by its captured values", "A correlated
  subquery written twice is run twice" and "No aggregate is taken below a join", each
  saying what is built and what section 21 leaves.

## 20. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo
fmt`. No step makes a commit. Each step that touches the planner measures `depth` on
448 KiB, 10 runs of 10.

1. **The switch, the marks, the copy, and `EXISTS` and `IN` under `Always`.**
   `Rewrites::Merges`, `Weigh` and `Choices::weighed()`, its default `Never`; `sub.rs`
   with section 4's rules, section 5's set, section 8 and section 11; `read_block`'s
   two calls and the copy handed back.
   - Tests: `sub_joins` for sections 3 to 5, 8 and 11; `subjoin_oracle` with the two
     forms; the other oracles' share under `Always`.
   - Done when: the checks pass, and no plan of the suite and no text of an `EXPLAIN`
     moved under the default choices.
2. **`NOT EXISTS` and `NOT IN`.** Section 6.
   - Tests: `sub_joins`; `subjoin_oracle`'s two forms and its `NOT IN` probe.
   - Done when: as step 1.
3. **The aggregate below a join.** Section 7.
   - Tests: `sub_joins`; `subjoin_oracle`; `group_oracle`'s share.
   - Done when: as step 1.
4. **The estimate's weighing.** Section 10: `sub::cost`, the function cut out of
   `join::read`, `Weigh::Chosen`. Not the default.
   - Tests: `sub_joins` for section 10; `estimates`.
   - Done when: as step 1.
5. **The measurement.** `sql_costs_part_four`, run by hand on the laptop server, as
   parts two and three are (`SQL_COSTS_DIR=<dir> cargo test --release -p db
   sql_costs_part_four -- --ignored --nocapture`). Each of the five forms, at 1,000
   and 100,000 outer rows against 10 and 100 times as many inner, with and without an
   index on the correlating column, with few values of it and many, and under a
   `WHERE` that keeps one outer row, and under a `LIMIT` with no sort key: each timed
   as it is (`Never`) and rewritten (`Always`), beside what the rule would take (read
   off by hand: an index on the correlating column, or none; the rule's code is step
   6's), the two costs of section 10 and what `Chosen` would take.
   - Done when: the table is in the Implementation notes. **Gate**, three questions:
     which of the five forms the rule takes; whether `Chosen` is the default for a
     set in place of the rule; whether the group (steps 8 and 9) is built.
6. **The rule the default.** Section 9, for the forms the gate gave it.
   - Tests: `sub_joins` for section 9; every suite under the default choices.
   - Done when: every edited expectation is listed with its rule. **Gate:** every plan
     of the suite that moved, for you to keep or to change the rule.
7. **Every level.** Section 12: rule 4 widened, the three places that pass over a
   subquery in `FROM` already read.
   - Tests: `sub_joins` for section 12; `subjoin_oracle`'s nests; `depth`'s nest.
   - Done when: as step 6. **Gate:** the stack measurement, and every plan of the
     suite that moved.
8. **The group's form.** Section 13: the two kinds, the layout, the chooser, the
   facts, the loops, `explain.rs`; made under `Always` alone.
   - Tests: `sub_groups`; `subjoin_oracle` with a comparison in the correlation;
     `explain`; `estimates`; `join_oracle`'s share.
   - Done when: the checks pass, and no plan of the suite moved under the default
     choices.
9. **The group by the rule.** `sql_costs_part_four`'s cases of a correlation that is
   no equality, timed as they are and as a group, held and looked up.
   - Done when: every edited expectation is listed. **Gate:** the plans of the suite
     that moved and the measurement, for you to keep the group under the rule, or
     leave it a test's choice.
10. **Results kept by captured values.** Section 14. Rests on nothing before it, and
    can be built first or left out.
    - Tests: `kept`; the counts of runs edited, each listed.
    - Done when: the checks pass and each edited count is listed.
11. **The stack and the deliberate breaks.** Section 17's shapes and phase; every
    break of section 18.
    - Done when: `depth` passes on the 1 MiB it runs on and on 448 KiB, 10 runs of 10,
      every shape that passes today; every break was made and put back, each file then
      compared with a copy made before.
12. **The guide, the rules files and the tidy-up.** Section 19.

Steps 2 and 3 each rest on step 1 alone; either can be left out. Step 4 rests on
whichever of 1 to 3 are built, and can be left out if the rule is all that is wanted.
Steps 7, 8 and 9, and 10 each stand alone on those before step 7.

**What the gates show.** Step 5's is the measurement: which forms pay as a set where
the tables are large, and whether the estimate or the rule picks the faster way.
Steps 6, 7 and 9 list plans on tables of a few rows: they show where each rule fires,
not what it costs.

## 21. Later, and not part of this plan

Of what `docs/remaining_work.md` gives stage 6, and this plan leaves:

- **The quantified comparisons, and a `NOT IN` over NULLs: to be done later** (your
  word, 29 November 2026, on assumptions 10 and 30, and entered in
  `docs/remaining_work.md`, section 8, "Subqueries"). As a group, `x > ANY (S)` is a
  semi-join on `x > i`, `x > ALL (S)` an anti-join on `(x > i) IS NOT TRUE`, and `x NOT
  IN (S)` with a NULL on either side an anti-join on `(i = x) IS NOT FALSE`, right for
  every NULL, which no index reads: each one conjunct more of section 13's group. As a
  set, `x > ANY (S)` is `x > D.least` on a set grouped with `min`, and `x > ALL (S)` a
  `LEFT` join to one grouped with `max`, a count of its rows and of its values that are
  not NULL.
- **A scalar subquery with no aggregate**: a `LEFT` join where `S` is proved one row
  at most for each outer row. That proof is a unique index, which a run already
  searches, so it pays only by the order of the loops.
- **An aggregate whose correlation is no equality**: a group that folds its matches
  into the aggregates in place of stopping at the first.
- **A correlation by an expression** (`f(c) = v`, a key that is no bare column), **a
  conjunct of `S` that can fail** (in a group, as a joining conjunct that waits), **an
  INTEGER `sum`**, **a `HAVING`**, **a bare column beside the aggregates**.
- **A group of several tables** (`S` a join), and **a group inside another** (a
  subquery of a group's `ON`): a layout that is not a flat list, which stage 4 left
  too.
- **A subquery in a `HAVING`, a sort key, an aggregate's argument, an outer join's
  `ON`, an `UPDATE`'s or a `DELETE`'s `WHERE`**; a row `IN`; a form under `OR` or
  `NOT`.
- **An uncorrelated `IN` as a join**, where the loops would do better to start from
  the block's table than from the set's ranges.
- **A held table kept between a correlated subquery's runs**, the stage's second
  smaller point: a step of a subquery's own join whose read names no captured value,
  held once a statement. A set made of the subquery is made once already; this is for
  the subqueries no rule takes.
- **A merge into a block run for each row** (stage 4's leftover, which
  `docs/sql-estimate-plan.md`, section 14, hands here): section 10's weighing, a block
  costed with the subquery in `FROM` merged against it made once.

And what this plan's own rules stop short of:

- **What section 9 lists**: a column of few values with an index, the loops started
  from a set where an index answers, a block that keeps few rows. Each is the
  estimate's to see, if step 5's gate turns it on.
- **An index for a held set.** A set that is not first is tried row by row. "No index
  made for a statement" (stage 8) is what makes a large set pay beside a large table.
- **A set proved to hold each row once, made no set**: where its `DISTINCT` is proved
  away when it is read, it could be merged, its table standing in the block with its
  own index.
- **The weighing by the plan as read**: stage 1's inferred conditions and stage 5's
  counts are not in `sub::cost`; and each candidate is weighed after those before it,
  not all together.
- **A set weighed against runs that are kept.** The estimate counts a run for each
  row; the values the captured columns hold would bound them.
- **The block's conditions lent to a group's `ON`**, as stage 3 lends them to a `LEFT`
  join's; and a semi-join's `ON` read as true of the block's rows (`o.user_id = u.id
  AND o.user_id = 5` fixes `u.id`).
- **A group's cost cut for stopping at its first match**, and its groups ordered by
  what each keeps.
- **A kept result dropped for a newer one**, and its bounds measured.
- **The rows a `LEFT` join's `IS NULL` keeps** are estimated as a column's NULLs, a
  small share, where `NOT EXISTS` is a half today.
- **Two correlated subqueries alike** sharing one number, now that a result is kept
  (stage 3's "A correlated subquery written twice is run twice").
- **A row subquery's results kept** past its last.

## 22. What I checked

**Read:** `docs/remaining_work.md` sections 1, 3, 5 ("Correlated subqueries made
joins") and 8; `.claude/rules/sql.md`; of the plans, `docs/sql-from-merge-plan.md`
sections 1 to 9 and 13, `docs/sql-proofs-plan.md` sections 13 to 17 and its
assumptions, `docs/sql-estimate-plan.md` sections 5 to 7 and 11 to 14,
`docs/sql-subqueries-plan.md` sections 15 and 20 and assumptions 24 to 28. Of the
source: `plan/block.rs` (the structures, `read`, `read_block`, `pass`, `finish`,
`finish_all`, `read_derived`); `plan/join.rs` (the layout, `places`, `read`, `steps`);
`plan/choose.rs` (`read_cost`, `share`, `Problem::new`, `step`, `reach_cost`,
`costed_as`, `order`, `may_place`, `exact`, `greedy`); `plan/from.rs` (`step`,
`mergeable`, `names_within`, `merge`, `carry`); `plan.rs` (`Node`, `Step`, `Reading`,
`Fill`, `Source`, `Derived`, `Group`, `Key`, `Output`); `expr.rs` (`Bound`'s subquery
forms, `Subquery`, `Capture`, `parts!`, the captures moved); `exec/join.rs` (the loops:
`run`, `enter`, `next_at`, `nulls`, `after_nulls`); `exec/subquery.rs` whole;
`expr/aggregate.rs` (`Ordered`, and `State::end`: only an INTEGER `sum` fails there);
`expr/eval.rs` (`integer_against_real`); the headings of `plan/known.rs` and
`plan/estimate.rs`. And two searches of `src/sql` outside the tests: every `Joined::`
(section 13's table), and every place that reads a subquery in `FROM`'s blocks
(section 12).

**Ran**, on 29 November 2026, on a scratch database made by `target/release/sql`
(`users`, `orders` and `notes`, three rows each, a NULL in `notes.user_id` and in
`users.age`, an index on `users.age` and on `orders (user_id, at)`, none on
`notes.user_id`):

- `EXPLAIN` of some twenty statements with subqueries as they are today: the
  opening's three, a correlated `IN`, `NOT IN` and `> ALL`, a scalar with a unique
  lookup, a `max`, a `count` in a `WHERE`, a subquery in a join's `WHERE`, one under
  keys and a `LIMIT`, and an uncorrelated `IN`. Every correlated one is `run for each
  row`, a column with an index a made read and one without a scan; the uncorrelated
  `IN` is a set read through the index.
- `EXPLAIN` and the rows of the forms a set takes, written by hand: `JOIN (SELECT
  DISTINCT ..)`, `LEFT JOIN (SELECT DISTINCT ..) .. WHERE d.k IS NULL` and `LEFT JOIN
  (SELECT k, count(*) .. GROUP BY k)` with `coalesce`. Each gave the rows of its
  subquery form (`ann` and `cy`; `bob`; 1, 0 and 1). The `IS NULL` conjunct is the
  fill's `after`, the join stays a `LEFT` join, and with `WHERE u.id = 2` beside it
  stage 4 carried `user_id = 2` into the grouping's `WHERE`.
- `EXPLAIN ESTIMATE` both ways on the three rows: an `EXISTS` as it is, cost 6, and as
  a join to the set, 8; the `count` as it is, 12, and as a `LEFT` join to the grouped
  subquery, 8.
- That a scalar subquery of two rows is the error it is (`a subquery of more than one
  row where a value stands`), and a `NOT IN` over a NULL keeps no row.
- **SQLite 3.50.4** (Python's `sqlite3`), the same tables, fifteen statements. One it
  does not parse (`> ALL (subquery)`). The other fourteen were run on both, for their
  rows: an `EXISTS`, a `NOT EXISTS`, an `IN` and three `NOT IN`s over NULLs, an `IN` as
  a select item, `count`, `max` and `sum` as select items, the grouped form by hand,
  a scalar by a key, and an `EXISTS` and an uncorrelated `IN` on a key. Each gave the
  same rows on both. SQLite's plans run every correlated subquery for each row
  (`CORRELATED SCALAR SUBQUERY`, `CORRELATED LIST SUBQUERY`); for the hand-written
  grouped form it makes an index for the statement (`AUTOMATIC COVERING INDEX`).

**Did not check:**

- Nothing was built or timed. Section 10's table is arithmetic from
  `choose::read_cost` and `choose.rs`'s constants, with the estimate plan's cut under
  `EXISTS`; no estimate of those tables was run, and section 10 says where it departs
  from what the subqueries plan measured.
- Nothing of the group was run: no statement of today has its form. Section 13's
  loops are from reading `exec/join.rs`, and its example was written by hand.
- That a `Joined::Cross` source with conjuncts of the `WHERE` is costed and placed as
  section 5 needs: `Layout::of`, `allows` and `may_place` were read, not run so.
- That a `Problem` of one source, with no pick, costs a block as section 10 says:
  `Problem::step` was read, not run so.
- That `from::carry` carries into a source pushed after the pass as it does into one
  written: read, not run.
- What `known.rs`'s `source` gives for a subquery in `FROM` with no blocks, and
  whether any other place reads one's blocks through a path the search did not show.
- How the rule's walk tells a made read's captured value from a set's or a scalar's:
  `index::Operand`'s kinds were not read.
- How the read half tells a `sum`'s argument is REAL: a bare column's type is its
  source's; any other argument is taken as one that may be an INTEGER.
- Which of the suite's counts of runs section 14 changes, and which plans the rule
  moves.
- How many levels a clone of a copy costs on 448 KiB, with plans in it and without.
- `known::Row::not_null` for a captured value: taken as not known.

## Assumptions

**Mine**, each with its other choice; none was put to you before the plan was written.
You went through all thirty on 29 November 2026, the ones that decide most first: 2, 3
and 1; then 6, 7, 21 and 9; then, the plan reworked, 22, 26, 25 and 23; then 15, 11, 10
with 30, and 8; then 13, 14, 17 and 27, each with its other choices and an example;
and the last ten together. What you said is under each. None is open.

1. **One plan for the stage, with results kept by captured values; the rest left**
   (section 21): the quantified comparisons, a scalar with no aggregate, a held table
   kept between runs, the merge into a block run for each row. *Other choices:* the
   rewrite alone, results kept a plan of its own; or the held table kept between runs
   added.
   **Confirmed by you as written, 29 November 2026.**
2. **A set made first, not a semi-join's group**, as I wrote it. *Other choices:* the
   group alone; or both in this plan.
   **Decided by you, 29 November 2026: both in this plan**, the set first and then
   the group for what a set cannot take, its steps able to be left out at their gate
   (section 13; assumptions 22 to 24 and 29).
3. **Weighed by the estimate, each candidate applied, costed and undone**, as I wrote
   it. *Other choices:* a rule with no number; or the rule first and the estimate
   later.
   **Decided by you, 29 November 2026: the rule first**, the estimate's weighing
   built too and switched on only if the measurement on the laptop server shows it
   picks the faster way (sections 9 and 10; assumptions 25 and 26).
4. **Under the estimate's weighing, a block with a candidate reads its tables'
   lengths, and their statistics, when it is planned**, a statement's own block and a
   block of one table too. Under the rule nothing more is read. *Other choice:* only
   blocks estimated today, so that a statement's own subqueries are weighed under
   `EXPLAIN ESTIMATE` alone.
   **Approved by you as written, 29 November 2026**, with the nine others of the last
   ten, together.
5. **The weighing costs the block as it stands**, before stage 1's inference and
   stage 5's counts, by `Problem`'s rule for each read. *Other choice:* the block read
   to its plan each way, the conjuncts rewritten and the ranges counted twice.
   **Approved by you as written, 29 November 2026**, with the nine others of the last
   ten, together.
6. **A statement runs wherever its reference runs**: a subquery with a conjunct that
   can fail stays, and a conjunct of the block waits (section 11). *Other choice:*
   errors follow the plan, as `docs/client/sql.md`, section 5.6, allows.
   **Confirmed by you as written, 29 November 2026.**
7. **An INTEGER `sum` is not taken below the join.** Grouped for every value, a group
   no row asks for can end outside `i64` and fail a statement that runs today. *Other
   choice:* taken, and the guide says a `sum` in a subquery can fail for rows the
   statement does not give.
   **Confirmed by you as written, 29 November 2026.**
8. **Only an equality of a bare column and a captured value correlates a set.**
   *Other choices:* a key that is an expression that cannot fail; an outer value that
   is an alias's expression.
   **Confirmed by you as written, 29 November 2026.**
9. **A subquery that holds a subquery is no candidate**, as I wrote it: of a nest
   only the innermost rewritten. *Other choice:* every level.
   **Decided by you, 29 November 2026: every level** (section 12, step 7, with a
   gate of its own; assumption 28).
10. **`NOT IN` only where both sides are never NULL.** *Other choice:* the `ON` as
    `(i = x) IS NOT FALSE`, right for every NULL, which no index or inference reads.
    **Confirmed by you as written, 29 November 2026**, with 30: left for later, and
    noted in `docs/remaining_work.md` as you asked.
11. **A block of one table with sort keys and a window keeps its subqueries as they
    are**, of every form, until stage 7 lets a join read its keys in an index's
    order. *Other choice:* rewritten as any.
    **Confirmed by you as written, 29 November 2026.**
12. **Under the estimate's weighing, in a block that runs for each row a set's whole
    cost is counted in one run.** *Other choice:* none of it, as `join::read`'s own
    estimate has it there.
    **Approved by you as written, 29 November 2026**, with the nine others of the last
    ten, together.
13. **A set estimated past `HOLD_BYTES` at `ROW_BYTES` a row is not made**, under the
    rule too. *Other choice:* no bound, as an uncorrelated `IN`'s set has none today.
    **Confirmed by you as written, 29 November 2026.**
14. **An uncorrelated subquery stays.** *Other choice:* an uncorrelated `IN` as a join
    to its set.
    **Confirmed by you as written, 29 November 2026.**
15. **Results are kept for every correlated subquery, 1,024 a subquery and 1 KiB a
    result, none dropped, and the estimate does not count on them.** *Other choices:*
    kept only where the captured columns are no key of the block's rows (stage 3's
    facts); the estimate bounded by the values of the captured columns, with a gate
    for the orders it moves.
    **Confirmed by you as written, 29 November 2026.**
16. **An oracle of its own, and a choice that forces the rewrite**, so that every
    form is met whatever the rule or the estimate would take on the suite's tables.
    *Other choice:* each oracle's tables given the indexes and lengths that make each
    fire.
    **Approved by you as written, 29 November 2026**, with the nine others of the last
    ten, together.
17. **An `UPDATE`'s and a `DELETE`'s own `WHERE` is not rewritten.** It is no block.
    *Other choice:* their read made a block, a change of `plan/write.rs`.
    **Confirmed by you as written, 29 November 2026.**
18. **Nothing is rewritten under an order, reads or lengths a test gives**, unless
    the test says `Always`. *Other choice:* the set named in a test's order.
    **Approved by you as written, 29 November 2026**, with the nine others of the last
    ten, together.
19. **A set takes its subquery's number** and goes by `s<number>` in an `EXPLAIN`.
    *Other choice:* a number of its own, past the statement's last.
    **Approved by you as written, 29 November 2026**, with the nine others of the last
    ten, together.
20. **The measurement is a test run by hand on the laptop server**, as stage 5's are,
    with a gate that can send a form back. *Other choice:* the load tool.
    **Approved by you as written, 29 November 2026**, with the nine others of the last
    ten, together.
21. **Where the order of a block's rows reaches a value, a set is never read first**
    (section 5), so that a block of one table gives the reference's values, as stage
    4's assumption 23 has it. *Other choices:* `EXISTS` and `IN` no candidates there;
    or the loops free, the values following them as a join's do today.
    **Confirmed by you as written, 29 November 2026.**

**Brought by your decisions, mine, and put to you the same day:**

22. **The group is for a correlation that is not by equalities alone, of a subquery
    of one table, and is built after the measurement's gate**, where you may leave it
    out. It is not for a set too large to hold, which I told you it took when I asked:
    its table is at least as large, is held within `HOLD_BYTES`, and past it is read
    again for each row, which is the run. *Other choices:* not built, what it is for
    being little; or built before the set's measurement.
    **Confirmed by you as written, 29 November 2026**, once told what it is not for: it
    stays in the plan, after the gate.
23. **A group's table is placed anywhere after the sources its `ON` reads**, a member
    of its run. *Other choice:* last, after every table of the block, as a `LEFT`
    join's is: no change to the chooser's runs, and an `EXISTS` in a join then
    filters its rows after every other table is joined.
    **Confirmed by you as written, 29 November 2026.**
24. **A semi-join passes on the rows it would give for each, no more than one; an
    anti-join a half; neither is cut for stopping at its first match.** *Other
    choice:* a half for both, as `EXISTS` is weighed today, so that no order moves by
    the group's rows.
    **Approved by you as written, 29 November 2026**, with the nine others of the last
    ten, together.
25. **The rule reads the subquery's plan**: kept where no read of it is made from a
    captured value. *Other choice:* the schema: kept where no index the handle can
    open starts with a correlating equality's key, which does not follow what the
    planner chose for the subquery, and says nothing of a correlation that is no
    equality.
    **Confirmed by you as written, 29 November 2026.**
26. **The rule is the default only from step 6, for the forms the measurement's gate
    gives it.** Until then every form is built and held under a test's choice.
    *Other choice:* the default as each form is built, the aggregate first, the one
    form measured.
    **Confirmed by you as written, 29 November 2026.**
27. **A set that would be a product is not made** (rule 12). The estimate's bound
    would refuse most; the rule sees no number. *Other choice:* the bound of
    assumption 13 alone.
    **Confirmed by you as written, 29 November 2026.**
28. **A marked subquery's own read half hands back its block as it left it**, for one
    level as for many, so that a set is made of the subquery after stages 3 and 4 and
    this stage have rewritten it. *Other choice:* a clone of the block as bound,
    taken before it is read, and the handing back for a nest alone.
    **Approved by you as written, 29 November 2026**, with the nine others of the last
    ten, together.
29. **`EXPLAIN` writes `where a row matches` and `where no row matches`** for the two
    kinds. *Other choice:* `semi-join` and `anti-join`.
    **Approved by you as written, 29 November 2026**, with the nine others of the last
    ten, together.
30. **The group takes the four forms a set takes, and no more**, though a quantified
    comparison and a `NOT IN` over NULLs are each one conjunct more of it (section
    21). *Other choice:* both added to the group's step.
    **Confirmed by you as written, 29 November 2026**, with 10: left for later, and
    noted in `docs/remaining_work.md` as you asked.

## Implementation notes

**Steps 1 to 3: the switch, the marks, the copy, and the three sets** (29 November 2026),
built together, each form held under `Weigh::Always`. `Rewrites::Merges` (stages 1, 3 and
4 alone; `rewrites()`, `proofs()` and `merges()` true of it, `subjoins()` of `On` alone),
`Weigh` (`Rule`, `Chosen`, `Always`, `Never`), `Choices::weigh` and `Choices::weighed()`
(`Never` where `subjoins()` is false and under an order, reads or lengths given unless the
test says, else `plan::WEIGHED`, `Never` until step 6), passed on settled by
`for_subqueries`. `src/sql/plan/sub.rs`, new: `marked` (section 4's first table: rules 1, 2,
3, 5 by `standings`, a walk of `Bound::parts` and the captures' alias values, 6, 13 by
`written_places`, each conjunct's place in the loops as written, and 14), `copy_of` (rules 4,
9, 10 and 11, measured before the clone), `candidate` (rules 7, 8 and 12, and the shape of
each form), `set_of` (section 5 and 6's set), `grouped_of` (section 7's), `apply` and `undo`
(section 8), `answers_correlation` (section 9's rule, built here for `Weigh::Rule`, not the
default) and `decided`. `block.rs`: `read_block` calls `sub::marked` after the pass, gives
`finish` the marks, calls `sub::decided` after it, and where it is given a place for the
copy puts `sub::copy_of` of the block there before its own reads; `finish_all` reads a
marked subquery through `read_marked`, which hands the copy back by number; `read_derived`
is `pub(super)`. `from::carry` is `pub(super)`. `note::Rule` gains `SubSet`, `SubAnti`,
`SubGrouped`, `SubSemi` and `SubAntiGroup` (`RULES` past the last), and `note::rules_after`.
The set's name is `s<number>`, its columns named as the key's column (an aggregate's as its
function, `count`, `max`, numbered `_2` on), and its plan's text is what `EXPLAIN` gives of
the same statement written by hand (the opening's three, run by `sub_joins` whole).

Departures and what the build settled:

- **The `ON`'s conjuncts go before the first conjunct that waits**, where one written
  before the subquery waits (one at a later table, or at its table, section 11), not in the
  subquery's place: a conjunct that waits is evaluated after the conjuncts placed with it
  that come before it in the list, so that it sees only the rows they keep. Found by
  `join_oracle`'s share: `.. RIGHT JOIN .. CROSS JOIN jx s3 WHERE CAST(s3.t AS BOOLEAN)
  AND EXISTS (..)`, the cast at `s3` and the `EXISTS` at the `RIGHT` join's group, failed
  where the reference ran with the equality after the cast. The undo puts the conjunct back
  in its own place; `subjoin_oracle` draws the shape (a division at `k3` written before an
  `EXISTS` that guards it), and fails with the `ON` in the subquery's place.
- **Rule 8 under `EXISTS` and `NOT EXISTS` passes over the subquery's items**, which
  nothing evaluates (`block::existing` drops them).
- **Rule 7 also refuses a captured column at or past the block's row**: in a grouping's
  item, an aggregate, which no `ON` can read.
- **At least one correlating equality**: a subquery whose captures its own pass took away
  stays.
- **An aggregate's column is typed as its result**, its argument's type a bare column's,
  or the item's where the item is the aggregate alone; a `min` or `max` of another
  expression in a larger item stays (the binder's types of other arguments are not kept).
- **A plain subquery in the subquery's `FROM` is not merged** by stage 4 into a block that
  runs for each row, so the copy holds a subquery in `FROM` and stays until step 7 (section
  3's "a plain subquery in its `FROM` merged" was wrong of a correlated one).
- **Under `Always` with an order or lengths a test gives**, the set goes after the sources
  the order names (`join::read`) and takes its own length (`numbers::gather_with`), so that
  a test can force it beside them.
- **With no estimate the set is made**: `Estimate::NONE`'s NaN rows pass no bound; none is
  made only under an order and reads a test gives with no lengths.
- **The block is compared whole after an undo only under a test's `CHECK_UNDO`**, and
  `HELD_BYTES` stands in for `HOLD_BYTES` where a test sets it: a debug build's clone of
  every block a candidate is applied to would sit under every level of subqueries.

Tests: `sub_joins` (the switch; each form's text whole and rows; twenty-six shapes turned
away, each `Merges`' plan; the copy; section 5's keys, `nocase`, INTEGER against REAL,
`-0.0`, NULLs, two keys, joins inside, the set never first where the order reaches a value,
by the sequence, and first where it is cheaper; section 6; section 7's aggregates, an item
that fails as the subquery's did, a grouping, a `DISTINCT` and an arm; section 8, a set past
the bound undone with its block compared whole, three shapes, and carried into; section 11,
a division after the subquery, at a later table before it, inside a group, a subquery after
it by `note::runs`). `subjoin_oracle`, new (`SUBJOIN_ORACLE_SEED`, `SUBJOIN_ORACLE_N`, 300
by default; 1,500 on three seeds more, every one passing): on `proof_oracle`'s tables, the
five forms, one or two equalities or an equality and a comparison, a level nested inside,
conjuncts that can fail that a subquery guards, and seven probes, against the reference,
under `Merges` as written, and under `Always` as written and as chosen at three factors.
`sub_oracle` plans half its statements again under `Always` at three factors and both
budgets (9 of 123 made a join: its subqueries are random); `group_oracle`, `union_oracle`
and `join_oracle` a share of theirs with a correlated `EXISTS` on `i` added to the first
`WHERE` (`support::with_conjunct`, `support::subjoined_share`), against the layer's
reference on the same text, a grouping's, a `DISTINCT`'s and a compound's in the
reference's sequence (113, 113 and 113 made a join); `from_oracle` and `write_oracle` are
not given one (a departure: the first's statements hold subqueries in `FROM`, where a
conjunct cannot be added by the text, and the second's writes' own `WHERE` is no block).
`sub_sqlite`'s `subqueries_made_joins_as_sqlite_gave_them`: fifteen statements on section
22's tables with the rows SQLite 3.50.4 gave (Python's `sqlite3`, 29 November 2026), under
the default choices, `Merges`, the reference and `Always`.

**Step 4: the estimate's weighing** (29 November 2026). `sub::cost` (section 10), over the
block by reference: a `Problem` of its sources with no pick, `order`, `costed_as`, then
`estimate::block` with its tail, then `estimate::subquery_costs` of its uncorrelated
subqueries and `estimate::derived_costs`, whatever `once`. It calls those functions where
`join::read` calls them rather than a middle cut out of `join::read` (a departure: nothing
of `join::read` is shared that `sub::cost` would not also need to undo). `decided` under
`Weigh::Chosen`, where the choices estimate: the block's numbers gathered once, at its first
candidate, its cost as it is; each candidate applied, carried into, read, and costed with
the set's length its estimate's rows; kept where less, a tie undone, and the cost kept the
next candidate's measure. Tests: `sub_joins::weighed_by_the_estimate`, section 10's four
rows on 1,000 users and 10,000 orders, which give as it is and with the set 10,001,000 and
312,000; 741,000 and 312,000; 1,001,000 and 175,000; 75,000 and 175,000, the table's
numbers but the block's own read of 1,000 rows; the lengths read, none more under the
default; a block that runs for each row weighed with its set's whole cost.
`estimates::the_weighing_costs_a_block_as_the_planner_estimates_it`: `sub::cost` of four
blocks equal to the estimate `EXPLAIN ESTIMATE` makes of them. `subjoin_oracle` plans each
statement under `Chosen` too, the rows wherever both run.

Every step ran `cargo test`, `cargo clippy --all-targets -- -D warnings` and `cargo fmt
--check`; under the default choices no plan of the suite and no text of an `EXPLAIN`
moved (the whole suite passing unchanged). `depth`: see step 11.

**Step 10: results kept by captured values** (29 November 2026), built before step 5's
measurement ran whole, so that it times as it is what would ship (the plan lets step 10
come first). `exec/subquery.rs`: `KEPT_RUNS` (1,024) and `KEPT_BYTES` (1,024), `Answer`
(a scalar's value, whether `EXISTS` found a row, an `IN`'s or a quantified comparison's
answer), `key_of` (each captured value, and the operand for `IN` and a quantified
comparison, as a tag and its bytes, a REAL by its bits), `Runner::answers` by number,
`answered` (a hit, `note::saved`) and `keep_answer` (none past `KEPT_RUNS` a subquery, none
of more than `KEPT_BYTES` with its key, none dropped); `scalar`, `exists`, `contains` and
`quantified` take the captured values first, answer from what is kept, else run and keep.
A row subquery keeps its last as before, and a row `IN` or quantified comparison of a row
keeps nothing (a departure: section 14 names the value forms; the row forms' keys would be
rows). `exec::subquery` is `pub(super)`, for the tests to name the bounds. `note::saved` and
`note::saved_runs`, test-only. Edited, each listed: `correlated::the_captures` (the inner
subquery runs once each of `b`'s three values of `a_id`, 1 + 3, was 1 + 4),
`correlated::how_often_one_is_run` ("nothing kept between runs of one outer value": 3 runs
of 4 rows, was 4), `rows::how_often_a_row_subquery_is_run` (a row `BETWEEN`'s two scalar
subqueries over `w`'s six rows of three values of `k`: 6 runs, was 12). No other count of
runs moved. Tests: `kept` (each form's hits by `note::runs` and `note::saved_runs`, the
operand in the key, `-0.0` and `0.0` two keys, NaNs one, NULLs one; `KEPT_RUNS + 1` values
twice, the last not kept; `KEPT_RUNS` all kept; an answer past `KEPT_BYTES` not kept; a
nested subquery; an `UPDATE`'s subquery; a failing run's error). "A failed run kept nothing"
has no test: a run that fails ends its statement, and what is kept lives with the
statement's runner, so nothing could read it. Breaks: the key without the operand, and
`-0.0` keyed as `0.0`, each fail `kept`.

**Step 11, for steps 1 to 4 and 10: the stack and the deliberate breaks** (29 November
2026). `depth` gains `forced_all`, after `analysed_all`, a function of its own, and
`forced_statements` on `c`: `EXISTS` nested 16 deep, each naming the one around it (the
innermost alone a set until step 7), 16 scalar aggregates in one select list, a `NOT IN`
beside the tallest `WHERE` (a chain of 127 `+`), and a candidate whose equality sits in a
chain of 200 `AND`; each planned under `Weigh::Always`, asserted to make a join, written,
run, and planned under `EXPLAIN ESTIMATE`. It passes on the 1 MiB it runs on, and every
shape but the known one ("an alias of a chain of `+` in an ON's chain") passes 10 runs of
10 on 448 KiB, as at `2e487bd` (measured there first, from a worktree of it), after step 4
and with the phase (`sub::marked` and `sub::decided` are not inlined and hold their lists;
`read_block` holds one `Marked` more, two `Vec`s; the copy is handed back through an
`Option<&mut Option<Box<Block>>>`). The breaks of section 18 that steps 1 to 4 and 10 can
make, each made, seen to fail and put back by a script that compared each file with what it
was: the `distinct` left off the set (`sub_joins`, `subjoin_oracle`); in `binary` where the
equality is `nocase` (`sub_joins`, once a set held both `a` and `A`); a set joined by `JOIN`
in a block that groups (`group_oracle`'s share, the shown row, once its `EXISTS` read a
column whose order is not the rows' and its table was given a long length); an inner join
for `NOT EXISTS` (`sub_joins`, `subjoin_oracle`); `NOT IN` where its item can be NULL
(`sub_joins`, once it held such a shape); a `count` read without `coalesce` (both); a
`coalesce` on a `max` (`sub_joins`); a subquery with a conjunct that can fail rewritten
(both); a conjunct of the block after the subquery not made to wait (`subjoin_oracle`); the
`ON` in the subquery's place, not before a conjunct written before it that waits
(`subjoin_oracle`); an aggregate correlated by `<` taken as an equality (both); rule 12 not
asked (`sub_joins`: the product's rows are right, and the shape stays `Merges`' plan); the
undo leaving `waits` (`sub_joins`, the block compared whole); the block's aggregates'
positions not moved (`sub_joins`, `group_oracle`); the set's cost left out of `sub::cost`
(`sub_joins`, once it asserted section 10's numbers); a tie kept (`sub_joins::a_tie_is_undone`,
of `sub::keeps`, the one place the weighing decides); a kept answer's key without the
operand, and `-0.0` keyed as `0.0` (`kept`). The rest of section 18's breaks are steps 6 to 9's.

**Step 7: every level** (29 November 2026), built before step 6, which waits on step 5's
gate (steps 7 to 10 stand on steps 1 to 5). Rule 4 widened (`sub::copy_of`): a copy's
sources are tables, or subqueries in `FROM` read already, a set made inside it or one stage
4 left (a plain subquery in its `FROM`, which stage 4 does not merge into a block that runs
for each row: section 3's "merged" was wrong of a correlated block, as step 1's notes say).
The three places that took a subquery in `FROM` to be bound pass over one read already:
`block::finish`'s list for `finish_all`, `from::step` and `from::carry`. Nothing else needed
it (`from::mergeable` and `known::source` match on the blocks already). Tests:
`sub_joins::every_level_of_a_nest` (a nest of two and of three, each level a set; an inner
set whose outer value is two levels up left, its block a product without the middle's
equality; a level holding a subquery left as it is, the one around it too) and the copy's
subquery in `FROM` now made a set; `subjoin_oracle`'s nests (1,500 statements passing).
Under the default choices no plan moved (the rule is not yet the default).
**Gate, the stack:** `depth`'s nest of `EXISTS` made sets at every level overflows the run
on 448 KiB at 16 levels, every run, and passes 10 of 10 at 15 (14 sets nested in `FROM`,
each held inside a join's loops), the edge the counts plan found for 16 levels each reading
an index; planning passes at 16. The shape is 15 deep (`SQL_DEPTH_NEST` gives another), and
every other shape but the known one passes 10 runs of 10 on 448 KiB. Put to you with step
5's gate: keep it so, or bound the levels of sets a copy may hold.

**Step 5: the measurement** (29 November 2026). `tests/costs.rs`' `sql_costs_part_four`,
ignored, run by hand on the laptop server in a release build (`~/db_work/db-subjoins`):
`SQL_COSTS_DIR=<dir> cargo test --release -p db --lib sql_costs_part_four -- --ignored
--nocapture`, `SQL_COSTS_ROWS` (default `1000,100000`), `SQL_COSTS_RATIOS` (`10,100`),
`SQL_COSTS_BUDGET`, `SQL_COSTS_CUTOFF`, `SQL_COSTS_ONLY`. Its tables (`load_four`): `u` of
`n` rows (`g` of 10 values) and `o` and `oi` of `n * ratio` (`uid` each user's `ratio` rows
spread over the table, `f` of 10 values, `v` of 3), `oi` with an index on `uid` and on `f`.
Each of the five forms, correlated on many values (`uid = u.id`) and few (`f = u.g`), on `o`
and `oi`, plain, under `WHERE u.id = 7` and under `LIMIT 10`: 60 statements a size, each
timed as it is (`Never`) and made a join (`Always`), three rounds, one where the first
passed 20 s, with what the rule and `Chosen` take and the two costs `Chosen` weighed. As it
is was not run where its estimate without the `LIMIT` passed 3e9 rows walked (with few
values, a tenth of a run a row: ten keys kept); the set was not run where it is held, `n`
values tried for each of `n` rows, at 100,000 rows (`NOT EXISTS`'s, run once, took
1,316,273,999 rows walked, some 16 minutes), nor where `Always` made none (its estimate past
`HOLD_BYTES`). Step 10 was built before the run whole, so as it is keeps its answers; a
first trial at 1,000 rows without them (`sql_costs_four_trial0.txt`) gave the few-values
`EXISTS` as it is 26 times slower. Results in `~/db_work/results/sql_costs_four_run1a.txt`
(1,000 x 10), `run1b.txt` (100,000 x 10), `run2.txt` (1,000 x 100) and `run3.txt` (100,000
x 100).

The faster way, by how much, plain / under `WHERE u.id = 7` / under `LIMIT 10`, at 1,000
users and 100 rows a user (the other sizes alike but where said):

| Form | `o`, many values | `o`, few values | `oi`, many values | `oi`, few values |
| --- | --- | --- | --- | --- |
| `EXISTS` | set 9.0 / runs 282 / runs 12 | runs 46 / runs 327 / runs 119 | set 1.2 / runs 14 / runs 55 | runs 12 / runs 102 / runs 14 |
| `NOT EXISTS` | set 5.7 / runs 292 / set 5.7 | runs 51 / runs 320 / runs 52 | runs 1.3 / runs 14 / runs 1.4 | runs 12 / runs 102 / runs 12 |
| `IN` | set 209 / even / set 12 | set 5.0 / runs 1.4 / set 5.1 | set 12 / even / runs 1.5 | set 4.6 / runs 1.5 / set 4.8 |
| `NOT IN` | set 92 / even / set 5.4 | set 5.0 / runs 1.4 / set 5.1 | set 5.1 / even / runs 3.3 | set 4.6 / runs 1.5 / set 4.8 |
| `count` | set 292 / even / set 6.4 | set 7.3 / runs 1.3 / set 7.4 | set 16 / even / runs 2.8 | set 6.7 / runs 1.5 / set 6.9 |

At 100,000 users: with no index, as it is passes the budget for every many-values form
(some 1e11 rows walked), where the `EXISTS` set took 11.7M (10 a user) and 23.7M (100), the
`NOT EXISTS` set 1.3e9; with an index the runs took 22M to 70M and the sets were held
(`NOT EXISTS`, `NOT IN`, `count`) or undone (`IN`); with few values the runs of `EXISTS`
and `NOT EXISTS`, ten kept, beat the set 4 to 141 times; `IN` and `NOT IN` of few values
made no set (its estimate past `HOLD_BYTES`), and `count`'s set beat the runs 6.4 to 6.7
times at 10 a user. Under `WHERE u.id = 7` the runs beat an `EXISTS` set 1,900 to 20,000
times there.

What decides it, read off the runs:

- **A correlation of few values is cheap as it is**, its answers kept (step 10): `EXISTS`
  and `NOT EXISTS` run ten times, where the set reads its table whole. `IN`, `NOT IN` and
  `count` still lose to the set, their runs each reading a tenth of the table.
- **One outer row**: the set reads its table whole (with no index), or is even with the
  run; the rule sees no `WHERE` (section 9's "a block that keeps few rows").
- **A `LIMIT` with no sort key**: an `EXISTS` run stops early; `IN`, `NOT IN` and `count`
  sets win where no index answers.
- **A held set is tried row by row**: `n` values against `n` rows, 1e10 tries at 100,000
  (section 21's "an index for a held set").
- **The estimate's size of a set** rests on a guess where no index starts with a column:
  an equality on one keeps ten rows of any table (its values a tenth of the length), so
  the sets of `.. AND o.v = 1` were weighed as ten rows (the `NOT EXISTS` set at 100,000,
  1.4M against the 1.3e9 it took), and `Chosen` keeps sets that lose; and a set's rows
  past `HOLD_BYTES` at `ROW_BYTES` a row, guessed as a tenth of a long table, undo it under
  the rule too (`IN` and `NOT IN` of few values at 100,000, which the set would win). The
  run read no statistics (nothing analysed); statistics are of columns an index starts
  with, and `v` has none.
- **The tally**: of 217 statements, 167 were timed both ways, and 149 differ by more than a
  tenth; of those the rule took the slower way in 65 and `Chosen` in 52. The 100,000 x 100
  run stood at 37 of its 60 statements when the gate was put (an `IN` through `oi_uid`,
  10M rows by id, one run past the cutoff), and was stopped there.

**The gate** (put to you on 29 November 2026): which forms the rule takes; whether
`Chosen` is the default for a set in place of the rule; whether the group (steps 8 and 9)
is built; and, with it, step 7's stack gate.

**The gate, decided by you on 29 November 2026.** Asked which forms the rule takes, you
asked whether the loss with few values mattered, since a query of few values is fast
anyway; told that "few values" is a correlated column's values, not a small query, and that
the set's worst loss is about one read of the subquery's table (what a run that finds no row
costs: some 0.5 s a million rows on the laptop server) against a gain of up to a factor of
the outer rows, you asked whether no heuristic could take the faster path by the data. One
from facts the planner reads already, nothing counted, was scored against the measurement:
the faster way in 126 of the 149 statements, against 84 for the rule as written and 97 for
`Chosen`, its 23 misses all statements an index answers, where it keeps today's runs, so
that on the measurement it is never slower than today. **Decided: that rule, for all five
forms** (section 9 as the gate leaves it): a candidate is kept where (1) its plan answers no
correlating conjunct through an index, as written; (2) the block can keep more than one row
by its facts (`known::Row::single` false: no key held to constants); and (3) for `EXISTS`
and `NOT EXISTS`, the correlation's outer columns hold a unique set of the block's rows in
the equalities' collations (each outer row its own values, so that no answer kept by them
would be taken again), and an `EXISTS` is not under a `LIMIT` with no sort key. **`Chosen`
is not the default** (it stays a test's choice); **the group, steps 8 and 9, is not built**
(left for later in `docs/remaining_work.md`); **step 7's stack: kept**, `depth`'s nest 15
deep with no bound on the levels of sets a copy holds.

**Step 6: the rule the default** (29 November 2026), as the gate decided it.
`sub::rule_takes`: (1) `answers_correlation`, section 9's walk; (2) `known::Row::single` of
the block as `finish` left it, read once a block; (3) for `EXISTS` and `NOT EXISTS`, a unique
set of the block's rows whose every column is an outer column of an equality, in its
collation, and for `EXISTS` no window without sort keys. `decided` asks it after `candidate`
(the equalities' outer values are the candidate's). `plan::WEIGHED` is `Weigh::Rule`. Every
expectation the default moved, each with its rule:

- **Planned under `Rewrites::Merges`, a subquery run for each row, saying so**
  (`support::query_runs`, new): `correlated::how_often_one_is_run` (its first two counts, a
  `count` and an `EXISTS` made sets by the rule, 1 run where 3 and 2); `from::
  nested_and_inside_a_subquery` (its count of runs, 2 where 6); `kept`'s three tests (their
  counts of runs); `explain`'s `text_of`, through which every `explain` test plans (its
  `subqueries` test pinned a correlated `IN` inside a `NOT EXISTS`, made a set); `estimates`'
  `create` (`a_block_that_stops_early` read a correlated `EXISTS`'s estimate) and
  `the_weighing_costs_a_block_as_the_planner_estimates_it`'s `EXISTS`;
  `numbers::one_table_picks_its_read_by_cost`'s correlated `EXISTS` that tips the pick;
  `quantified::eq_any_is_in_and_not_eq_all_is_not_in` (`= SOME` of a correlated subquery
  bound as an `IN`, now made a set).
- **The default itself**: `sub_joins::the_switch_and_the_choice` (made a join by default,
  `Never` the plan of before) and `weighed_by_the_estimate` (what `Never` reads, against
  `Merges`).
- **A script case**: `sqltests/explain/estimates.sqltest`'s `subqueries`, a correlated
  `EXISTS` estimated as run for each row, its correlation `o.total = u.id` made `o.total >=
  u.id`, which no set takes, and pinned again (`6 rows read (guessed), 2 kept, cost 4`, the
  block's `cost 120` where `108`).

Nothing else moved: every oracle, every other script file and every other test passes under
the rule as it did. New: `sqltests/explain/subjoins.sqltest` (each form made a join, and
three left: an index answers it, a key held to a constant, an `EXISTS` of outer values that
are no key) and `sqltests/subqueries/joins.sqltest` (the five forms' rows, NULLs, an
aggregate over no row, a block that groups), blessed and read through by hand;
`sub_joins::the_rule` (each check, each form with an index and with none, a subquery that
joins, and a made read from a set alone, which answers no correlation, against one from a
captured value). Breaks: the rule counting a made read from a set, not asking for more than
one row, and not asking an `EXISTS`'s outer values to be a key, each fail `sub_joins`.
`depth` passes on 1 MiB and every shape but the known one 10 runs of 10 on 448 KiB with the
rule the default. **Gate: every plan of the suite the rule moved**, the list above, put to
you.

**Steps 8 and 9: not built**, at step 5's gate (the group left out; `docs/remaining_work.md`,
section 5). The plan's sections 13 and 18's `sub_groups`, the group's breaks, and the group's
`EXPLAIN` lines go with them.

**Step 12: the guide, the rules files and the tidy-up** (29 November 2026).
`docs/client/sql.md`: section 4, "Subqueries", how often a correlated subquery runs (its
answers kept by its captured values, the bounds, the keys) and "A correlated subquery can
be made a join" in place of "A subquery is not turned into a join" (the forms, the set and
its joins, the rule's three checks, the bound of 64 MiB at 128 bytes a row, a condition
carried in, the set never first where the order of the rows decides a value, a conjunct
that can fail waiting, what stays); "What it costs"; section 9's list (a subquery made a
join and a correlated one's result kept come off; what this plan leaves goes on). Each claim
is one of `sub_joins`, `kept`, `sub_sqlite` or the script files' (no example was run apart).
`.claude/rules/sql.md`: the plan among those built, a line for `plan/sub.rs`, `block.rs`'s
calls, `plan.rs`'s `Rewrites::Merges` and `Weigh`, `exec/subquery.rs`'s answers, the tests
and the stack. `AGENTS.md`: the plan out of "Plans not built yet". `docs/remaining_work.md`:
section 1, section 3's gates, section 5's "Correlated subqueries made joins" and what it
leaves, section 8's stage 6, its open question, and the points of results kept, a
subquery written twice and an aggregate below a join.

**After the review** (29 November 2026). The built rule's verdicts were read off a
planning-only pass of `sql_costs_part_four` (`SQL_COSTS_PLAN_ONLY=1`, at 1,000 x 10): the
same as the heuristic scored at the gate on all 60 statements. Under a `LIMIT` with no sort
key the set is never read first, so that a query of one table still gives its rows of lowest
id as `docs/client/sql.md` promises (a departure from section 16, which lets a `LIMIT` with
no `ORDER BY` take other rows), held by `sub_joins`; a form in an inner join's `ON` made a
join, held by `sub_joins::the_rule`; `subjoin_oracle` plans each statement under the default
too. The guide's claims are held by the tests (`sub_joins`, `kept`, `sub_sqlite`, the script
files), not by examples run on a `Magoi::local` system; step 7 was built before step 6, as
its notes say.

**Step 6's gate, decided by you on 29 November 2026: every plan the rule moved kept as
built** (the list in step 6's notes: the tests that count runs or pin a run's plan planned
under `Rewrites::Merges`, every `explain` test's text so planned, and `estimates.sqltest`'s
case made a comparison), with the departures listed with it (the `ON` before the first
conjunct that waits, the set never first under a `LIMIT` with no sort key, rule 8 past an
`EXISTS`'s items, a `min` or `max` of an expression only as the item, row forms keeping no
answers, the undo compared whole under a test's switch, no share in `from_oracle` and
`write_oracle`, the guide's claims held by the tests, step 7 before step 6, and the 100,000 x
100 run stopped at 37 of 60). No gate is open.

**After the second review** (29 November 2026), a review of the built code, each finding
checked before it was fixed:

- **Wrong rows, fixed.** A scalar in an item of an aggregate query with no `GROUP BY`,
  correlated by values captured further out alone (`SELECT a.id, (SELECT count(*) +
  (SELECT count(*) FROM notes n WHERE n.user_id = a.id) FROM empty_t) FROM users a`), was
  made a join, under the default too. Over no row that grouping shows one row of NULLs
  (`exec/group.rs`), where the subquery run still finds `a.id`'s notes, but the set's `LEFT
  JOIN` over no row gives NULLs: `0` where the reference gave `1`. `sub::candidate` turns it
  away; with an equality on a column of the block's row beside it, under a `GROUP BY`, or in
  a plain block the subquery finds no row either way, and is still made a join.
  `sub_joins::a_grouping_of_no_key_over_no_row` holds both against the reference under
  `Always` and the default, over no row and over rows, and fails with the check taken out;
  `sqltests/subqueries/joins.sqltest` has the statement's rows. The guide's list of what is
  not made a join has it.
- **The default, now in the oracle.** "After the review" said `subjoin_oracle` planned each
  statement under the default; it did not. It does now, its rows held wherever both run,
  and it asserts the default made a join of some statement (29 of 300 at the seed).
- **A long key, not copied.** `key_of` copied a long TEXT or BLOB captured (to 16 MiB) into a
  key no answer could be kept beside, for each run. It measures the key first and gives
  none past `KEPT_BYTES` less the 16 bytes an answer holds at least, exactly the keys
  `keep_answer` refused, so no hit is lost; `kept::the_bounds` holds the edge, 999 bytes of
  TEXT kept and 1,000 not.
- **The guide and a test.** The guide's example of a condition carried into the set, `WHERE
  u.id = 2`, pins the query to one row, which the rule leaves as it is; it is `WHERE u.id >
  2` now, which the default carries. `kept`'s comment had `-0.0` equal to `0.0` in the
  comparison; they differ (a REAL's order is `total_cmp`'s), and `v` gained a `0.0` so that a
  key the two shared would give one count for both.
- **Tidy.** `Rule::SubSemi` and `Rule::SubAntiGroup`, the group's (steps 8 and 9, not built),
  are gone, `RULES` after `SubGrouped`. A set undone forgets the rules noted since it was
  applied (`note::rules_now`, `note::put_back`, test-only), so that `Rule::Carried` and what
  the set's read fired are not counted for a plan without them;
  `sub_joins::applied_undone_and_carried_into` asserts it.
