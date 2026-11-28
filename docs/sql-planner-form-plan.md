# The planner in two halves: design plan

This is a plan for giving `db::sql`'s planner a form of a query that is bound and has no
read chosen: stage 2 of the order in `docs/remaining_work.md`, section 8 ("The order to
take them in", and "The planner's form" under it). No statement runs differently when it
is built. It is what the stages after it rewrite: a subquery made a join, a subquery in
`FROM` merged into the query around it, a sort or a join proved away.

```text
today, for each SELECT                    with this plan

  names, types, items, ON, WHERE,           the bind half      names, types, items, ON,
  keys, window                                                 WHERE, keys, window
  the index, the loops' order,                    |
  each table's read            -> Node         a Block         bound, no read chosen
                                                  |
  a subquery met in an expression             the pass         nothing, in this plan
  goes through all of it at once,                 |
  while the query around it is            the read half        its subqueries' reads,
  still being bound                                            then its own  -> Node
```

**Status:** written on 27 November 2026 and built the same day, every step (the
Implementation notes). No question was put to you before
it was written: every [assumption](#assumptions) is mine, each with its other choice.
You went through them the same day, question by question, the first before the rest,
since the plan follows from it, and confirmed each as written (1 to 10 and 12; 11 and
13 have no other choice and were not asked). By your answer to 12 it is built after
`docs/sql-conditions-plan.md`. Written against `e4579f5`, with the working tree's
`docs/remaining_work.md` and `docs/sql-conditions-plan.md` (stage 1, written the same
day and, by the time this plan was built, built). Section 17 says what I read, what I ran and what I did not check.

In short:

1. **Each planning function is cut in two** (section 5): a half that binds, which gives
   a `Block`, and a half that chooses the reads, which gives the `Node` there is today.
   Of the three ways `docs/remaining_work.md` gives, this is the first (assumption 1).
2. **One form for a query of one source and of several** (section 4): a `Block` holds
   its sources, its conjuncts, its items, its grouping and its tail. The read half still
   gives a `Node::Query` for one source and a `Node::Join` for several.
3. **A subquery stays bound until the query around it has been looked at** (section 6):
   `Subquery` and `Derived` hold their block, and their reads are chosen when the read
   half of the block around them runs.
4. **The pass has a place and does nothing** (section 7): between a block's two halves,
   the outer block's before its subqueries'.
5. **A walk that moves a bound expression's positions** (section 9), for a block's row
   made wider and a captured value put back where it came from.
6. **What is known of a block's rows** (section 10): which columns are never NULL,
   which sets of columns are unique, whether there is one row at most, and the order a
   grouping's rows come in.
7. **Nothing a statement gives changes**, and no plan: every `Debug` form and every
   text of an `EXPLAIN` is what it was, and no test's expectation is edited (section
   13).
8. **The walk and the facts have no user until stages 3 and 4.** Each is held meanwhile
   against something written apart: the walk against the evaluator, the facts against
   the rows the reference gives (assumptions 7 and 8).

Eight build steps: one source; several; compounds; subqueries left bound; the walk;
what is known; the stack and the deliberate breaks; the rules files and the tidy-up. No
step has a gate for you. Steps 1 to 4 each stop and report if a stack measurement that
passes today fails, or if a test's expectation would have to be edited.

Ten things are easy to miss:

- **Binding is finished before a read is chosen only inside one block today.** A
  subquery's index is picked while the `WHERE` around it is still being bound. That is
  the whole of what steps 1 to 4 change.
- **Planning a subquery again later is not a way through** (assumption 1): its names
  are found through the binder of the query around it, which is gone by then.
- **One subquery can stand in a plan several times**: an alias named twice copies its
  bound value, a set stands in a filter and in a made read's template, and a row
  subquery's columns share one. Each is given its reads once, by its number.
- **The read half reads the tables' lengths, and nothing else.** A query on one table
  still reads nothing when its plan is made.
- **A storage error can now come after a binding error it came before**: a subquery's
  lengths are read once the whole statement is bound.
- **`Subquery` and `Derived` keep their `node` field**, so the tests that read it and
  every `Debug` form stand. It is `Node::Nothing` until the read half fills it.
- **`Bound` stays 64 bytes.** A subquery is boxed already; its block goes in the box.
- **A compound's arm is read in row id order by a mark on its block**, where today its
  finished plan is changed in place.
- **A unique set takes NULL as equal to NULL**, as `DISTINCT` and a grouping do, and a
  unique index counts only where every column of it is NOT NULL.
- **Stage 1's calls move.** `docs/sql-conditions-plan.md` puts its rewrite where each
  path has its conjuncts; here that becomes the read half's first act.

## 1. Terms

- **A block**: one `SELECT` with its tail. **The bind half** of a path: what resolves
  names, checks types and binds every expression. **The read half**: what chooses an
  index, the order of the loops and each table's read.
- **A `Block`** (with a capital): a block bound and not yet given its reads (section 4).
  **Bound** of a subquery: holding its `Block`. **Finished**: holding its `Node`.
- **The pass**: what stands between the two halves. Empty in this plan.
- **A copy** of a subquery: a second `Subquery` of the same number in one plan.
- **A position**: a column's place in its block's row. **The walk**: the function that
  changes positions in a bound expression (section 9).
- **A fact**: something known of every row a block gives, whatever its tables hold
  (section 10).
- **A capture**, **correlated**, **a made read**: as in `docs/sql-subqueries-plan.md`.
  **An arm**: as in `docs/sql-union-plan.md`. **A conjunct**, **a group**, **a fill**:
  as in `docs/sql-joins-plan.md`. **The reference**: a statement planned with every
  table scanned and held.

## 2. What changes, and what does not

Changes:

- `src/sql/plan/block.rs`, new: `Block`, `Blocks`, the read half, `finish` and the
  pass's place (sections 4 to 7).
- `src/sql/plan/query.rs`, `join.rs`, `group.rs`, `union.rs`, `write.rs`: each path's
  function is cut where its reads begin (section 5).
- `src/sql/plan.rs`: `Planned` holds blocks where it held a node; `Derived` gains its
  block; `Cx`'s `Plans::subquery` gives the bound form.
- `src/sql/expr.rs`: `Subquery` gains its block and a `Debug` written by hand;
  `Bound::moved`, the walk, and the list of operands it shares with `columns`.
- `src/sql/expr/bind.rs`: the five functions that read a subquery's plan read its block
  (section 6).
- `src/sql/plan/known.rs`, new: the facts (section 10).
- The rules files and `docs/remaining_work.md` (section 14).

Does not change:

- `Node`, `Step`, `Reading`, `Access`, `Union` and every `Debug` form: a finished plan
  is, value for value, the plan made today.
- The executor, the evaluator and `explain.rs`: none sees a `Block`.
- What any statement gives: its rows, their order, its errors and their spans, but for
  the order of a storage error (section 8).
- The order of refusals, the numbering of subqueries and of parameters.
- The planner's choices and its numbers.
- `docs/client/`: nothing here is something a client sees.
- `tables`, `collections`, `magoi`, `sqlparse`, the stored formats.

## 3. Today

Three functions make a block's plan, each from the tree to a `Node` in one body:
`query::planned` (one source), `join::planned` (several) and `group::planned` (a
grouping or a `DISTINCT` on one source). Each first binds everything, then chooses.
Inside one function the two do not mix: `join::planned` has its sources, its items, its
conjuncts, its grouping and its tail bound before `choose::lengths` reads a length.

Across a subquery's edge they do mix. The binder meets a subquery in an expression and
calls `Plans::subquery` (`plan.rs`), which runs `query::checked_with_spans` to its end:
the subquery comes back as a `Node`, its index picked and its loops ordered, and
`Binder::numbered` puts that node in a `Subquery`. A subquery in `FROM` goes the same
way through `query::derived`. So when the query around a subquery has its `WHERE` in
hand, this is what it holds of `EXISTS (SELECT 1 FROM orders o WHERE o.user_id = u.id
AND o.total > 15)`, as `EXPLAIN` gave it on 27 November 2026:

```text
scan users AS u
  filter: EXISTS (subquery 0)
    subquery 0, run for each row
      search orders AS o
        index orders_user, made when the read opens: user_id = outer(id)
        filter: total > 15
```

The correlating conjunct is a made read's template already. A pass that would make the
subquery a join needs `orders` as a source and `o.user_id = u.id` as a conjunct, with
nothing chosen. `docs/sql-subqueries-plan.md`, section 15 ("Built for a rewrite to
come"), kept the first of its six things, "binding is finished before a read is
chosen", for one block. This plan carries it across the edge.

## 4. The bound block

```rust
/// One `SELECT` and its tail, bound: every name resolved, every expression a `Bound`
/// over the block's row, and no read chosen.
pub(super) struct Block {
    /// The sources in the order written, and where each one's columns start in the
    /// block's row, which is their columns side by side.
    pub(super) sources: Vec<Source>,
    pub(super) starts: Vec<usize>,
    /// How each source is joined to those written before it: one `First` for a query
    /// on one source.
    pub(super) joined: Vec<Joined>,
    /// Each `ON`'s conjuncts in the order written, then the `WHERE`'s: for one source,
    /// the `WHERE`'s.
    pub(super) conjuncts: Vec<Conjunct>,
    pub(super) output: Vec<Output>,
    pub(super) distinct: Option<Vec<Option<String>>>,
    pub(super) group: Option<Group>,
    pub(super) order: Vec<Key>,
    pub(super) window: Option<Window>,
    /// An arm of a compound on one table that neither groups nor is a `SELECT
    /// DISTINCT`: its read gives its rows in row id order.
    pub(super) by_row_id: bool,
}

/// A query bound: one block, or a compound's arms and what is over them.
pub(super) enum Blocks {
    One(Block),
    Compound(Box<Compound>),
}

pub(super) struct Compound {
    pub(super) arms: Vec<Block>,
    pub(super) once: usize,
    pub(super) by: Vec<Option<String>>,
    pub(super) output: Vec<Output>,
    pub(super) order: Vec<Key>,
    pub(super) window: Option<Window>,
}
```

Every field is one today's functions hold in a local between their binding and their
choosing; `Conjunct`, `Joined`, `Output`, `Group`, `Key`, `Window` and `Source` are the
types there are. A `Block` owns everything it names and borrows nothing: the binder,
its columns and the tree are gone when the read half runs. It derives `Debug`, `Clone`
and `PartialEq`, as `Node` does, since a `Bound` can hold one.

**One form for one source and several.** A query on one source is a `Block` of one
source, its `WHERE` split into conjuncts as a join's is. The read half looks at the
count: one source goes the way `query::planned` and `group::planned` go today and gives
a `Node::Query`; several go the way `join::planned` goes and give a `Node::Join`. A
later stage that merges a subquery in `FROM` into a query of one source adds a source
to a `Block`, and the read half then takes the other way with nothing else changed.

**The filter of one source.** `conditions::picked` (stage 1's, which rewrites the
conjuncts and gives them to `index::pick_at`) is given a filter and splits it at its top
`AND` itself. The read half hands it the `AND` of the block's conjuncts in their order,
which is the filter the binder made: `index::conjuncts` and `join::and` are each
other's reverse for a list of one or more, and a `WHERE` that is no `AND` is a list of
one.

## 5. The two halves

**The bind half** of each path is the part of today's function that ends when the last
expression is bound and the window is settled:

| Path | Today | Its bind half ends after |
| --- | --- | --- |
| A plain query, one source | `query::planned` | `order::keys` and `order::window` |
| A grouping or a `DISTINCT`, one source | `query::planned`, then `group::planned` | `group::tail` |
| Several sources | `join::planned` | the conjuncts listed, with what each reads |
| A compound | `union::planned`, `kept`, `finished` | `finished`'s sort keys and window; each arm a `Block` |

It gives what `Planned` gives today with blocks in the node's place: the `Blocks`, each
result column's origin, and each one's span. Everything that raises a refusal is in
this half, in today's order.

**The read half** is one function of a `Block`, in `block.rs`:

1. the pass (section 7);
2. `finish`: the reads of every subquery bound in the block, and of every subquery in
   `FROM` among its sources (section 6);
3. stage 1's rewrite of the conjuncts, built (`docs/sql-conditions-plan.md`, section
   3: `conditions::picked` for one source, which picks the read too, and
   `conditions::joined` for a join, before `Problem::new`);
4. the block's own reads:
   - one source, plain: `conditions::picked` for a table of the partition with a `WHERE`, else
     a scan; then `order::access` with the keys and the window;
   - one source, grouped or `DISTINCT`: `conditions::picked`, its ids in row id order;
   - several: `choose::lengths` where a choice needs them, `Problem`, the order of the
     loops, the reads, `join::steps`;
   - `by_row_id`: the access put in row id order, as `union::kept` does to the finished
     node today.

For a compound, the read half of each arm in turn, and then the `Node::Union` of them
with what the `Compound` holds.

It is given the planner's `Cx` for the transaction, the collations and the choices; it
binds nothing and names no parameter. Each block is read with the choices it is planned
with today: a subquery of an expression and a compound's arms with those a subquery
takes (`Choices::for_subqueries`, which `Plans::subquery` and `union::planned` call),
and a subquery in `FROM` with those of the block it stands in, which `query::derived`
passes on as they are.

**Writes.** An `UPDATE` and a `DELETE` are no blocks: one table, a `WHERE`, assignments,
a tail. Their bind and their pick stay where they are, with `finish` run between the
two over every expression they hold, the assignments' values, the `WHERE` and the sort
keys, since each can hold a subquery. An `INSERT` of `VALUES` has `finish` run over
each row's values, for the same reason. An `INSERT` from a query binds its query to
`Blocks`, checks its columns against the target from the blocks' output, and then runs
the read half.

**Each step keeps the statement whole.** Steps 1 to 3 cut the functions and still run
the two halves one after the other inside `Plans::subquery`, so a subquery is finished
where it is today. Step 4 is the one that lets it wait.

## 6. A subquery left bound

```rust
pub(super) struct Subquery {
    pub(super) id: usize,
    /// Its plan: `Node::Nothing` until its reads are chosen.
    pub(super) node: Node,
    /// Its block, until then: `None` once `node` is its plan.
    pub(super) bound: Option<Box<Blocks>>,
    pub(super) captures: Vec<Capture>,
    pub(super) span: Span,
}
```

`Derived` gains the same field beside its `node`. `Subquery`'s `Debug` is written by
hand and shows `id`, `node`, `captures` and `span`, as the derived one does today;
`Source`'s, which shows a `Derived`'s `name`, `id` and `node`, is by hand already. So a
finished plan's `Debug` form is today's, character for character.

**Who reads a subquery's plan before the query around it has its reads.** Each reads
the block instead:

| Reader | Reads | From |
| --- | --- | --- |
| `Binder::scalar`, `compared` (an `IN`, a quantified comparison), `row_compared`, the row subquery of a comparison or an assignment | the count of result columns, each one's type | the blocks' `output` |
| `Binder::exists` and `existing` | clears the items and the sort keys | the `Block`'s `output` and `order`; a `Compound`'s `order`, and its arms' items where it has no plain `UNION` |
| `query::derived` | each result column's name and type, for the source's columns | the blocks' `output` |
| `union::finished`, `settled`, `compared_by` | each arm's items | each arm's `output` |
| `write::insert` | the count of result columns and their types | the blocks' `output` |

Three readers want the finished plan, and each runs in or after the read half of the
block that holds the subquery, which finishes its subqueries first:

- `choose::lengths` (`derived_length` of a subquery in `FROM`);
- `index::template` and `operand`, which copy a subquery into a made read's template
  (`Form::Set`, `Form::RowSet`, `Form::Quantified`, `Operand::Scalar`);
- the executor and `explain.rs`.

**`finish`** walks every expression of a block: the items, each conjunct, the keys of
the grouping, each aggregate's argument, the `HAVING`, the sort keys. For each subquery
it meets, and each subquery in `FROM` among the sources, it runs the read half of its
blocks and puts the node in `node`, leaving `bound` `None`. It reaches a subquery
through a form's operands and through an alias's value held in a capture, as
`Bound::columns` does, and goes into a row form's subquery and a quantified
comparison's. It does not go into a subquery's own expressions: the read half of that
subquery's block does, when it is called.

**Copies.** One subquery can be in a plan more than once, all under one number
(`Uses::next_subquery` is called once for it):

- an item named with `AS` keeps its bound value in the binder, cloned where the alias
  is named and into a capture (`Capture::Alias`);
- a row subquery's columns share one `Arc<Subquery>` (`RowColumn`).

`finish` keeps what it has finished by number, for one statement. The first copy it
meets is read; a later one of the same number takes a clone of that node and drops its
block. A `RowColumn` of a number already finished is pointed at the `Arc` made for the
first, so the columns of a row subquery still share one plan. So a subquery's lengths
are read once and every copy holds the same plan, as today, where the copies are made
of a node already planned.

**Nothing bound is left.** In a debug build `create_plan` walks the finished plan and
asserts that no `Subquery` and no `Derived` holds a block, and the executor's `Runner`
asserts it of each subquery it is asked to run.

## 7. The pass

Between a block's bind half and its `finish` there is a call that takes the `Block` and
gives it back. It is the place stages 3, 4 and 6 of the order write their rewrites, and
it does nothing in this plan.

What it sees is what those stages need: the block's sources and conjuncts with no read
chosen, and each subquery in its expressions and in its `FROM` still a `Block`, its
correlating conjuncts conjuncts (`Bound::Compare` of a column and a `Bound::Outer`) and
its captures saying what each `Outer` is in the block around. The pass of a block runs
before the reads of its subqueries, so the outer block decides first what becomes of
them, and a subquery it leaves alone has its own pass when its read half runs.

The switch for the tests is stage 1's (`Choices`' rewrites, off for the reference:
`docs/sql-conditions-plan.md`, section 14), built with it: `Choices::rewrites`.

## 8. Errors, and what is read

- **Every refusal is the bind half's**, raised in the order it is raised today. The
  read half can fail only where a read of the transaction fails: `choose::lengths`,
  which reads `Tx::index_len` for the sources of a join.
- **A storage error can move.** Today a subquery's lengths are read when the binder
  meets it, before whatever is written after it is bound. With this plan they are read
  after the whole statement is bound. So of a statement that would fail both ways, the
  binding error is the one raised.
- **A query on one table reads nothing** when its plan is made, as today: nothing but a
  join asks for a length.
- **The lengths are read as often as today**: once for each join, a copy of a subquery
  none (section 6).

## 9. The walk that moves positions

A bound column is `Bound::Column(p)`, its place in its block's row, and a captured value
`Bound::Outer(k)`, the block's `k`th capture. Joining two blocks changes both.

```rust
impl Bound {
    /// Every position it reads put through `column`, and, where `outer` is given, every
    /// captured value of its own replaced by `outer`'s expression of that number.
    pub(super) fn moved(
        &mut self,
        column: &dyn Fn(usize) -> usize,
        outer: Option<&[Bound]>,
    );
}
```

It reaches what `Bound::columns` reaches, and changes it in place:

- a `Column(p)` anywhere among its operands becomes `Column(column(p))`;
- an `Outer(k)` among its operands becomes a clone of `outer[k]`, where `outer` is
  given;
- a subquery's captures are part of the expression that holds the subquery: a
  `Capture::Column(p)` is moved as a column is, a `Capture::Alias` is walked, and with
  `outer` given a `Capture::Outer(k)` becomes what `outer[k]` says (a column, a
  captured value further out, or an alias's value);
- a subquery's own expressions are not touched: their positions are its own block's,
  and their `Outer`s number its own captures.

It is a loop over a list of its own and does not recurse; `columns`, `reads_outer` and
`moved` share one list of a form's operands, so a new form of expression is added to
one place. A block's positions are moved by calling it on each expression `finish`
walks, and on each `Conjunct`'s `reads` by the sources' new places.

It is for a `Block`, before its read half. A finished plan holds positions it does not
reach: a made read's templates, a lookup's values, a step's `start`.

It has no caller in this plan (assumption 7). It is held by two checks written apart
from it:

- **Against the evaluator.** For `model`'s random expressions `E` over its table's row
  `r`, and a random order of the columns: `E` moved by that order, evaluated on `r` in
  that order, gives what `E` gives on `r`, the same value or the same error at the same
  span.
- **Against a capture's meaning.** For a correlated subquery `S` of `sub_oracle`'s,
  bound in a block: `S`'s conjuncts with `outer` given as the captures' own expressions
  read the block's columns where they read `Outer`, and evaluating them on the joined
  row gives what the subquery's run gives with the values captured.

## 10. What is known of a block

`plan/known.rs` answers, for a `Blocks`, four questions about the rows it gives, from
the schema and the block's shape alone. It reads no row and no length.

```rust
pub(super) struct Known {
    /// For each result column, whether it is never NULL.
    pub(super) not_null: Vec<bool>,
    /// Sets of result columns no two rows are equal in, each with the collation its
    /// TEXT values are compared by; NULL is equal to NULL.
    pub(super) unique: Vec<Vec<(usize, Option<String>)>>,
    /// Whether it gives one row at most.
    pub(super) one_row: bool,
    /// The result columns its rows reach the tail's sort in the order of, ascending,
    /// each in this collation; empty where nothing is known.
    pub(super) order: Vec<(usize, Option<String>)>,
}
```

and the same two first answers for a block's row, before its items, which is what a
join proved away asks.

**A source's row.**

- A table of the partition: a column is never NULL where its schema says NOT NULL; a
  set is unique where a unique index holds exactly its columns and each is NOT NULL (a
  unique index admits several rows that are NULL in a column of it, as
  `plan/index.rs`'s `Rank` says: "NULL points aside"), compared by the columns' own
  collations.
- A system table: nothing.
- A subquery in `FROM`: its blocks' `Known`, its result columns the source's columns.

**A block's row.** The sources' rows side by side. A source inside a group an outer
join fills has no column never NULL. A unique set of the joined row is one unique set
of every source, joined together, where every source has one (its first): two joined
rows that are equal in all of them were made of the same row of each source, and a row
of NULLs is equal only to a row of NULLs. For one source, each of its sets.

**A block's rows.**

- **Never NULL**: a result column that is a bare column never NULL in the block's row;
  a constant that is not NULL; `count`. But in an aggregate query with no `GROUP BY`,
  `count` alone: over no rows it gives one group whose columns are all NULL
  (`exec/group.rs`).
- **Unique**: for a `SELECT DISTINCT`, all the result columns, by its collations. For a
  grouping with a `GROUP BY`, the result columns that are its keys, where every key is
  a bare column and a result column, by the keys' collations. Otherwise, each unique
  set of the block's row whose columns are all result columns, bare.
- **One row at most**: an aggregate query with no `GROUP BY`; a window of one row or
  none; a block of one source in which every column of a unique set is held to one
  value by a conjunct `c = k` in the column's own order, `k` a constant that is not
  NULL or a captured value.
- **The order**: for a grouping with a `GROUP BY` that is no `SELECT DISTINCT`, its
  keys that are result columns, from the first, for as long as they are, each in the
  key's collation: the groups come out of the executor's map in the order of their
  keys. Nothing for any other block: what a read gives is the read half's, and stage
  7's.
- **A compound**: a column never NULL where it is in every arm; all the columns unique
  where every arm's rows are given once (`once` is the count of arms), by `by`; nothing
  else.

It is deliberately short of what could be known: a column a `WHERE` refuses NULLs of,
an equality that makes a join one row for each outer row, a sort key held to one value
are stage 3's, and the classes of equal columns are stage 1's
(`docs/sql-conditions-plan.md`, section 8), read here only as "held to one value".

**How it is held** (assumption 8). It has no caller in this plan. Under `cfg(test)`,
`plan_with` gives a statement's `Known` beside its plan, and `support::check_known`,
which every oracle calls on every statement it runs with the reference's rows, asserts:
no NULL in a column never NULL; no two rows equal in a unique set, by its collations;
one row at most where it says so; and, for a statement with no `ORDER BY`, the rows in
the order it gives. Each oracle counts the statements each fact was asserted of, and
fails if one was asserted of none.

## 11. The estimate

Nothing. No choice of the planner changes and no number is added. Nothing is timed:
the halves do together what the one function did.

## 12. The stack

Two things change under a subquery, and both are measured, not known:

- **Binding.** Today each level of a subquery has under it the binder's frames and the
  whole of `query::planned` or `join::planned`, its choosing included. With the cut,
  only the bind half is under an inner subquery's binding, so a level should take less
  than the some 20 KB the rules file gives for a scalar subquery.
- **Reading.** A new recursion, a level a level of subqueries: the read half of a
  block, `finish`, and the read half of each subquery in turn. `finish` runs before the
  block's own reads are chosen, so what is under an inner level is the read half's
  frame up to that call and `finish`'s, and none of `choose`, `index::pick_at` or
  `join::steps`. The read half holds little before that call and is not inlined;
  `finish`'s walk is a loop.

The derived `Clone`, `PartialEq` and `Debug` of `Bound` go down a `Subquery`'s block
where they went down its node, a level each, and only while it is bound: an alias's
copy during binding, which is a copy of a planned node today.

`depth` runs as it is at steps 1 to 4, on 448 and 416 KiB, 10 runs of 10, and a step
stops and reports if a shape that passes today fails. Two shapes are within about a
frame of the edge on 448 KiB today (`.claude/rules/sql.md`, "The stack"): "an alias of
a chain of ALL in a WHERE's chain", in `clone`, and "compounds as scalar subqueries
nested, each naming the statement's column", in planning. Step 7 adds the tallest
expression through `moved`, and `Known` of subqueries in `FROM` nested 16 deep.

## 13. Tests

**Nothing changes.** The suite as it is, unedited, is the first test: some 40 files read
a plan's `Debug` form, `sqltests/explain/` pins the text of 20 tests, and every oracle
writes every plan it makes. A step of 1 to 4 that needs an expectation edited stops and
reports. `NoSubqueries`, the `Plans` a test's binder is given, takes the trait's new
signature.

**Rust** (`src/sql/tests/`):

- **`block`**, new, by hand: a statement of each path bound and its `Block` read: the
  sources and their starts, each conjunct with the `ON` it came from and the sources it
  reads, the grouping, the tail; a correlated `EXISTS`, `IN` and scalar subquery whose
  correlating conjunct is a comparison with a captured value in the bound form, and a
  made read's template in the finished one; a subquery in `FROM` bound and finished; a
  compound's arms and its `by_row_id`; an alias of a subquery named three times, one
  read of the lengths by `exec::note`'s count; a row subquery's columns sharing one
  `Arc` after `finish`; nothing left bound, for every plan the oracles make
  (`support::check_text` gains the check).
- **`moved`**, new: section 9's two checks (`MOVED_SEED`, `MOVED_N`), and by hand a
  capture of each kind, an alias's value walked, a subquery's own positions left.
- **`known`**, new, by hand: each line of section 10, a unique index with a nullable
  column that is not counted, a source under a `LEFT` and a `RIGHT` join's fill, a
  subquery in `FROM` whose facts the query around it reads.
- **The oracles** call `support::check_known` (section 10): `oracle`, `order_oracle`,
  `group_oracle`, `join_oracle`, `sub_oracle`, `union_oracle`.
- **`depth`**: section 12.

**Script files:** none new. The suite's own pass, unedited, is the check.

**Deliberate breaks**, each made, seen to fail a named test, and put back (step 7):

| Break | Fails |
| --- | --- |
| `finish` skips the `HAVING` | the check that nothing is left bound |
| `finish` skips an alias's value in a capture | the same check; `correlated` |
| A copy read again, not taken by its number | `block`: the lengths read once |
| A row subquery's columns each given a plan of their own | `block`; `rows` |
| `by_row_id` dropped | `union` |
| A subquery read with the statement's choices, not a subquery's | `join_order`, `sub_picking` |
| The read half chooses its reads before `finish` | `sub_picking`: a set's template holds no plan |
| `moved` leaves a capture's column | `moved` |
| `moved` goes into a subquery's own expressions | `moved` |
| A filled source's columns kept never NULL | `known`; `join_oracle` |
| A unique index with a nullable column counted | `known`; `oracle` |
| A window of two rows taken as one row | `known`; `order_oracle` |
| A grouping's order given under `DISTINCT` | `known`; `group_oracle` |

## 14. Documentation

- **`.claude/rules/sql.md`**: this plan among its plans and its paths; lines for
  `plan/block.rs` and `plan/known.rs`; the lines of `plan.rs`, `plan/query.rs`,
  `plan/join.rs`, `plan/group.rs`, `plan/union.rs` and `expr.rs` (`Subquery`, `moved`);
  "The subqueries plan's code" (a subquery bound, then finished); the new tests;
  "Adding a statement" (its expressions through `finish`), "Adding a form of
  expression" (its operands in the one list `columns` and `moved` share; its subquery
  reached by `finish`); the stack's new measurements.
- **`CLAUDE.md`**: the plan in the line for `.claude/rules/sql.md`, and out of "Plans
  not built yet".
- **`docs/remaining_work.md`**: its opening and section 1; section 8's stage 2 and "The
  planner's form", each of its four points built or left; section 5's "Correlated
  subqueries made joins", whose "what the build keeps" then holds across a subquery's
  edge.
- **`docs/client/`**: nothing.

## 15. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo fmt`.
No step makes a commit.

1. **One source.** `Block` and `Blocks::One`; `query::planned` and `group::planned` cut
   in two, the halves run one after the other where the function ran.
   - Tests: `block`, the one-source cases.
   - Done when: the checks pass; no test's expectation was edited; and `depth`, as it
     is, passes on 448 and 416 KiB as it does today, 10 runs of 10. If either fails,
     the step stops and reports before anything is changed to fit.
2. **Several sources.** `join::planned` cut in two, on the same `Block`.
   - Tests: `block`, the joins.
   - Done when: as step 1.
3. **Compounds.** `Blocks::Compound`; `union::planned`, `kept` and `finished`;
   `by_row_id`.
   - Tests: `block`, the compounds.
   - Done when: as step 1.
4. **Subqueries left bound.** Section 6: `Plans::subquery` gives the bound form;
   `Subquery` and `Derived`; the five readers; `finish` and its copies; the writes; the
   pass's place; the two assertions.
   - Tests: `block`, the subqueries; the check that nothing is left bound, in every
     oracle.
   - Done when: as step 1; the lengths are read as often as before, by `exec::note`'s
     counts in the tests that count them; and `size_of::<Bound>()` is 64.
5. **The walk.** Section 9.
   - Tests: `moved`.
   - Done when: the checks pass, and `moved`'s first check has run 10,000 expressions
     on three seeds.
6. **What is known.** Section 10.
   - Tests: `known`; `support::check_known` in the oracles.
   - Done when: the checks pass, and each fact was asserted of a statement in some
     oracle.
7. **The stack and the deliberate breaks.** Section 12's shapes; every break of section
   13.
   - Done when: the checks pass; `depth` passes on the 1 MiB it runs on; measured on 448
     and 416 KiB, 10 runs of 10, every shape that passes there today passes; and every
     break has been made and put back.
8. **The rules files and the tidy-up.** Section 14.

Steps 5 and 6 rest on nothing of steps 1 to 4 but `Block`'s type, and can be left to
the plans of the stages that use them without touching the rest.

Built after `docs/sql-conditions-plan.md` (stage 1, built on 27 November 2026): that
plan's four calls go to the read half's third act, and its switch is here already.

## 16. Later, and not part of this plan

- **Every rewrite**: this plan makes room for them and makes none. Stages 3, 4 and 6 of
  `docs/remaining_work.md`, section 8.
- **What a read gives**: the order of an index read, of a join's loops, of a sort. Stage
  7, on the finished plan.
- **More facts**: a column a `WHERE` refuses the NULLs of; a join of one row for each
  outer row; a unique set of a join where a source has none; the classes of stage 1 read
  as sets of equal columns.
- **One node for a query of one source and of several**: `Node::Query` and `Node::Join`
  merged, which the executor, the writer and some 40 test files would follow.
- **A subquery in two states by its type**, an enum in place of a node and a block
  beside it (assumption 4).
- **A plan kept across calls** (`docs/remaining_work.md`, section 8, "Plans"): a `Block`
  is nearer to one than a `Node` is, a parameter's value being bound in either.

## 17. What I checked

**Read:** `CLAUDE.md`; `docs/remaining_work.md`, its opening, sections 1, 3 in part, 5's
entries on SQL and 8 whole; `.claude/rules/sql.md`, whole; `docs/sql-subqueries-plan.md`,
section 15's "Built for a rewrite to come" and section 20; `docs/sql-explain-plan.md` to
its section 2 and from its section 11 to its assumptions, for the form of a plan; in
`src/sql/`, whole: `expr.rs`, `plan/query.rs`, `plan/group.rs`; in part: `plan.rs` (its
types, not its dispatch or `Display`), `plan/join.rs` (`Layout`, `Conjunct`, `places`,
`planned`, `steps`), `plan/union.rs`
(`planned`, `kept`, `finished` to its node), `plan/write.rs` (`insert`, `update` to its
assignments), `plan/index.rs` (`pick_at`, `made_pick`, `Operand`, `Form`, `Template`),
`plan/choose.rs` (`Problem`, `step`, `costed`), `expr/bind.rs` (`Around`, `Enclosing`,
`Plans`, `Capturing`, `Binder`'s fields and its two constructors), `exec/group.rs` to
`Tail`, `expr/aggregate.rs`'s `Ordered`.

**Run:** searches over `src/sql/` for every reader of `.node` and `.output()` (outside
the tests: `exec.rs`, `exec/subquery.rs` four places, `explain.rs` six, `expr/bind.rs`
six, `plan.rs`, `plan/choose.rs`, `plan/query.rs` two, `plan/union.rs` six,
`plan/write.rs`; in the tests, `correlated` and `derived`); for `Subquery {`,
`fn subquery` and `.subquery(` in `expr/bind.rs`; for the functions of
`exec/subquery.rs` and their uses of a subquery's number. The `EXPLAIN` of section 3,
through the `sql` binary on a scratch database of two tables of three rows, 27 November
2026. `git log -1 --format=%h` gave `e4579f5`. Nothing was compiled for this plan.

**Not checked:**

- **That every field a read half needs is in `Block`.** Read for `query::planned`,
  `group::planned`, `join::planned` and `union::finished`; `order::access` and
  `index::pick` take what section 4 lists. `write.rs` was read only to where its
  assignments are bound, and `order::keys`, `order::window` and `group::tail` only for
  what they return. Steps 1 to 3 find what is missing, and a missing field is added to
  `Block`.
- **That the read half raises nothing but a storage error.** `choose::lengths` returns a
  `Result`; `index::pick`, `order::access`, `Problem` and `join::steps` do not. Whether
  a function they call can refuse (a collation the handle lacks, found late) was not
  read through.
- **Every way a subquery is copied.** Found: an alias's value cloned where it is named
  and into a capture, a `RowColumn`'s `Arc`, the conjuncts cloned into a step's filters
  (`join::steps`), and a made read's templates. The last two are made in the read half,
  after `finish`. A copy made during binding that I did not find would be read twice
  without its number in `finish`'s list: section 6's list is by number for that reason.
- **That `Uses::next_subquery` is called once for each subquery written**, a row
  subquery's included: read at `Binder::numbered` and `query::derived`; `params.rs` was
  not read.
- **What a mutable walk of a `Bound` costs to write** without recursing: `columns` is a
  loop over shared references. That one list of operands can serve both was not tried.
- **`tables::Column`'s call for NOT NULL** and that a unique index admits several NULLs:
  the second is from `Rank`'s comment in `plan/index.rs`, not from `tables`. If a unique
  index refuses a second NULL, section 10's rule is stricter than it need be, and still
  true.
- **That a grouping's rows reach the tail in the order of its keys**: read in
  `exec/group.rs`'s account of itself and `Ordered`'s comparison, not run. Step 6's
  check in `group_oracle` runs it.
- **The stack.** Nothing was built. Section 12's two expectations are reasoning from the
  rules file's measurements.
- **`explain.rs` and `exec/subquery.rs`** past the lines that read a subquery's node:
  that neither is handed a subquery before `create_plan` returns is from `sql.rs`'s
  account in the rules file (`execute` is `create_plan`, then the executor).

## Assumptions

**Mine.** Each but 11 and 13, which have no other choice, was put to you on 27 November
2026, after the plan was written, question by question, with its other choice beside
it, and you confirmed every one as written: the first before the rest, since it decides
the shape of everything after it.

1. **The functions are cut in two, and a subquery is kept bound.** *Other choices,*
   from `docs/remaining_work.md`, "The planner's form": **the conjuncts made again from
   a finished plan**, its ranges and templates read back as `explain.rs` writes them,
   which changes no function and loses what a range does not keep (a constant cut to
   its column's type, the looser of two bounds, the order the conjuncts were written
   in), and leaves the loops' order to be thrown away and chosen again; or **the
   subquery planned a second time** from its tree once a pass has decided, which cannot
   be done as the binder stands: a subquery's names are found through the binder of the
   query around it (`Capturing` holds it by reference), which is gone when the outer
   block is in hand, and binding twice would number its subqueries and mark its
   parameters twice.
2. **One `Block` for a query of one source and of several**, the read half choosing its
   way by the count. *Other choice:* a form each, as there are two functions today; a
   merged subquery in `FROM` would then turn one into the other.
3. **`Node::Query` and `Node::Join` stay two.** *Other choice:* one node (section 16).
4. **`Subquery` and `Derived` keep `node` and gain `bound` beside it**, `Node::Nothing`
   standing in until the reads are chosen, with two assertions that nothing is left
   bound. *Other choice:* an enum of the two states and a call that gives the node; no
   stand-in, and the four test lines and the eight other places that read the field
   change.
5. **A subquery's copies are finished once, by its number.** *Other choice:* each copy
   read for itself, the same plan made again; an alias of a join named three times
   would read its lengths three times, where today it reads them once.
6. **A block's pass runs before its subqueries are read, and theirs when they are.**
   *Other choice:* the innermost first, each subquery's pass before the block around it
   is looked at; a subquery merged into the query around it would then have been
   rewritten for nothing.
7. **The walk is built here**, held against the evaluator, with no caller. *Other
   choice:* left to stage 4's plan, its first user.
8. **The facts are built here**, held against the reference's rows in every oracle, with
   no caller. *Other choice:* left to stage 3's plan.
9. **The facts are the short list of section 10.** *Other choice:* what a `WHERE`
   refuses and what an equality makes unique too, which is half of stage 3.
10. **A unique set takes NULL as equal to NULL**, and a unique index counts only with
    every column NOT NULL. *Other choice:* SQL's own reading, where a NULL is equal to
    nothing, so that a unique index with a nullable column is a unique set; the proofs
    that use it would each need to say which they mean.
11. **A storage error may come after a binding error it came before** (section 8).
    *Other choice:* none that keeps a subquery bound.
12. **Built after stage 1.** *Other choice:* first, so that stage 1 is written against
    the read half and has one place to call from; stage 1's own steps do not need it.
13. **No script file and no line of the guide.** *Other choice:* none; nothing a
    statement gives changes.

## Implementation notes

Built on 27 November 2026, steps 1 to 8, against `5dcec8c` (stage 1 built). No commit
was made. Each step's checks: `cargo test`, `cargo clippy --all-targets -- -D warnings`
and `cargo fmt --check`, and `depth` measured by running `the_tallest_trees` 10 times on
a thread of `SQL_DEPTH_STACK_KIB=448`, every shape but the known one ("an alias of a
chain of `+` in an ON's chain"). On Windows a thread's stack is rounded up to a multiple
of 64 KiB, so 448 and 416 KiB are one size (`.claude/rules/sql.md`, "The stack"): each
measurement below was made once, on 448. At `5dcec8c`, before anything was changed, the
suite passed (1,218 tests in `db`'s library) and `depth` passed 10 runs of 10.

### Steps 1 to 3: the cut

Built as one piece and checked once, at the end of step 3, not after each of the three:
the cut of `query::planned` and `group::planned` (step 1), `join::planned` (step 2) and
`union::planned` (step 3), the two halves still run one after the other where the
function ran, so that a subquery was finished where it was before.

- **Two `Block`s.** The tree's `query::Block<'q>` (one `SELECT` and the tail it is planned
  with) is renamed `query::Tree<'q>`, so that `Block` is the bound one, in
  `plan/block.rs`.
- **`Planned` holds `blocks`** from step 1. For steps 1 to 3 a `Finished { node, origins,
  spans }` stood where `Planned` had (`Plans::subquery`, `query::derived`, an `INSERT`'s
  query), made by `query::checked_with_spans`, the bind half and then the read half;
  step 4 removed both.
- **`group::planned` and `group::Before` are gone**: their read is the read half's
  (`block::one`, grouped or `DISTINCT`). `group::rest` binds the tail after the `WHERE`,
  for one source and for a join alike, which the two functions wrote out each.
- **One source's conjuncts** are listed by `block::push_conjuncts`, which a join's
  conjuncts share, their reads by `conditions::reads_of` (made `pub(super)`; `join.rs`
  had a closure of its own doing the same). The read half of one source hands
  `conditions::picked` their `AND` (`join::and`), the filter the binder made.
- **`Blocks::One(Box<Block>)`**: clippy's `large_enum_variant` (a `Block` is 328 bytes),
  which also keeps `Planned` small in the binder's frames under every level of
  subqueries. `Subquery::bound` and `Derived::bound` are therefore `Option<Blocks>`,
  boxed already, not section 6's `Option<Box<Blocks>>`.
- No field was missing from `Block`.
- Checks: the SQL tests, 469, passed with no expectation edited; `depth` 10 runs of 10.

### Step 4: subqueries left bound

- **`EXISTS` departs from section 6's table.** Clearing the block's sort keys at binding
  would change a plan: the read half's `order::access` reads them, and a subquery under
  `EXISTS` with an `ORDER BY` reads `ids: sorted` (and with a `LIMIT` an index held in
  its order), as `EXPLAIN` showed at `5dcec8c`. So `Binder::exists` reads nothing of the
  block, and `existing` moved to `plan/block.rs`, where `finish` applies it to the node
  once its read is chosen, before a copy takes it: the plan as before, value for value.
  `block::an_exists_sort_keys_still_shape_its_read` pins it.
- **The walk of `finish`** gathers, with a list of its own, every place a subquery stands
  in the block (a boxed subquery, a column of a row subquery, a subquery in `FROM`),
  pushing an alias's value held in a capture as it goes; then it reads them in the order
  of their numbers. A subquery is numbered once bound, after those inside it, and was
  planned whole before, so that order is the order the planner read the lengths in, and
  wrote `note::estimates`, before it was cut. The first of a number is read, each other
  takes a clone of its plan.
- **Copies are taken by number within a block**, not through a map of the statement's:
  every copy of a subquery is in the block whose binder numbered it (an alias's value is
  that block's, and a capture of it is in a subquery that block holds), so a map kept for
  the statement would only clone every plan in case. The statement's `block::Done`, the
  numbers read, asserts in a debug build that none is read twice: a copy outside its
  block would fail any oracle that drew it.
- **A row subquery's columns.** The others are pointed at a stand-in, so that the first
  one's `Arc` is its own and `Arc::make_mut` changes it in place without a clone, where
  nothing else holds it (a copy of it in another row subquery's captures, which the walk
  cannot reach behind that `Arc`, still does, and `make_mut` then clones it, blocks and
  all: a cost, the plan the same); its
  captures are finished with the plans the block has finished so far by number (`Seen`),
  since an alias's value captured there holds a subquery the block's items hold too, and
  must not be read twice; then every column is pointed at the finished `Arc`.
- **One list of operands.** `Bound::parts` and `parts_mut`, one macro (`parts!`) for the
  shared and the mutable walk, push a form's operands and give the subquery it holds;
  `columns`, `reads_outer`, `finish`, `is_finished` and (step 5) `moved` use them, so a new
  form is added in one place. `captures()` and `operands()` are gone.
- **Choices.** `Plans::subquery` binds alone and no longer makes `for_subqueries`, since
  no choice is read when binding; `finish_all` reads an expression's subquery with
  `for_subqueries` and a subquery in `FROM` with the block's own, and `read_compound` the
  arms with `for_subqueries`, as section 5 has it. `union::planned`'s `arm_cx` is gone.
- **Writes** (the advisor's point before step 4): an `UPDATE` and a `DELETE` bind the
  assignments, the `WHERE` and the tail, then `finish_exprs` over all of them, then pick
  (`write::read`); `selection` and `tail_of` lost the picking. The order of refusals is
  the one before. An `INSERT` finishes its rows' values, and binds its query, checks its
  columns against the target from the blocks' output, then reads it.
- **Nothing bound is left**: `block::is_finished` (a walk with lists of its own, through
  nodes, expressions, captures and a made read's templates) is asserted by `plan_with` in
  a debug build and by `support::check_text`; `Runner::run_captured` and
  `Runner::derived` assert it of what they run.
- Tests (`tests/block.rs`, by hand): a block of each path bound and read (sources,
  starts, conjuncts with their `ON` and their reads, the grouping, the tail, a compound's
  arms and `by_row_id`), each read half's plan the planner's; a correlated `EXISTS`, `IN`
  and scalar subquery, bound (the conjunct `b.a_id = outer(0)`) and finished (a made read
  of `b_a`); a subquery in `FROM` bound and finished; an alias of a join named three
  times, its two lengths read once; a row subquery's columns sharing one `Arc`, and one
  capturing an alias that holds a subquery; the `EXISTS` departure.
- Checks: every test passed with no expectation edited, the lengths counted where the
  tests count them as before; `size_of::<Bound>()` 64 (`tests/subqueries.rs`); `depth`
  10 runs of 10.

### Step 5: the walk

`Bound::moved(&mut self, column, outer)`, as section 9 has it, a loop over a list of its
own through `parts_mut`. Two things it does that section 9 leaves open: a captured value
replaced by `outer`'s expression is not walked again (it is the target's already); and a
row subquery's captures, inside the `Arc` its columns share, are moved on a clone made
once for the `Arc` (by its address), which every column then shares, the one place it
recurses (once a level of row subqueries whose captures hold row subqueries). The sharing
holds within one call: the columns of one row subquery under two expressions moved apart
(an `UPDATE`'s `SET (a, b) = (SELECT ...)`, an alias copied into an item and the `WHERE`)
each get a plan of their own, which `finish` shares again by number, so a stage that moves
a block's expressions cannot rest on the `Arc`'s identity across them. It is
`#[cfg_attr(not(test), allow(dead_code))]`, having no caller.

- Tests (`tests/moved.rs`): the two checks of section 9 (`MOVED_SEED`, `MOVED_N`, 2,000
  and 600 by default): `model`'s expressions moved by a random order of the seven columns
  against the evaluator on 14 rows; and against a capture's meaning, a scalar subquery of
  `model`'s expression whose columns are each the outer row's or its own by a coin
  (`E::qualify`), its item moved to the joined row with each capture given as its column,
  evaluated on the joined rows against the statement's run, row by row and the first
  error at its span. This second check departs from section 9's: `sub_oracle`'s generator is its
  own and private, so the subquery is `model`'s expression in a scalar subquery's item
  rather than a `sub_oracle` subquery's conjuncts. By hand: a capture of each kind, a value captured further out given
  and not, an alias's value walked, a subquery's own positions left, a row subquery's
  columns sharing their plan once moved.
- Checks: 10,000 expressions of each check on each of three seeds (1, 2, 3), every one
  agreeing; some 5,900 of each 10,000 read a column, some 3,300 subqueries were
  correlated, and some 1,300 failed with an error at the same span.

### Step 6: what is known

`plan/known.rs`: `Known` and `Row`, `of(&Blocks)` and `row(&Block)`, each line of
section 10. Choices it made:

- A constant that is not NULL is never NULL in an aggregate query with no `GROUP BY` too
  (one group of NULLs holds the constant); "count alone" is read as of the bare columns
  and the aggregates.
- A grouping's order takes a key that is the same as an item (`Bound::same`), a bare
  column or an expression, so that `GROUP BY n + 1` with the item `n + 1` is ordered; its
  unique set takes bare keys alone, as section 10 says.
- A subquery in `FROM` finished (its blocks gone) knows nothing: `Known` is of a query
  bound.
- `one_row` is false for a compound, whatever its window ("nothing else").

How it is held departs from section 10 in one way: `plan_with` does not give a `Known`
beside its plan; the tests' `support::check_known` binds the statement again
(`plan::bound_of`, test-only) and computes it, so that `plan_with` is unchanged. Each
oracle calls it on every query it runs, with the rows the statement gave after they were
held equal to the reference's (in their order, but `sub_oracle`'s joins, which it sorts),
and `Facts::require` fails where a fact the oracle reaches was asserted of no statement.
What each reaches, by its own tables and draws, which are as they were: `oracle` never
NULL (constants: its twins have no NOT NULL column, and `ix_id`'s `id` is nullable);
`order_oracle` never NULL and one row; `group_oracle` and `join_oracle` all four;
`union_oracle` unique; `sub_oracle` none (its items are subqueries and its tables those
of `oracle`), each statement checked all the same. Making the twins' `id` NOT NULL would
give every oracle more, but `write_oracle` shares the twins and inserts NULLs. The user
kept the twins as they are (27 November 2026, after the build).

- Tests (`tests/known.rs`, by hand): a table's row (NOT NULL, a primary key, `UNIQUE` of
  a NOT NULL TEXT column by its collation, and `UNIQUE (n)` of a nullable column holding
  two NULLs, not counted), a system table, a joined row under an inner, a `LEFT` and a
  `RIGHT` join and with a source of no set, the row before the items; never NULL, the
  sets of `DISTINCT`, of a grouping and of a plain query, and the order of a grouping's
  keys; one row by a set held to one value (and not, by another collation, a column of
  no set, a range, a join), by a window and by an aggregate query, and in a subquery by
  a captured value; a compound; a subquery in `FROM` whose facts the query around reads.
  Each statement is also run and held against its facts. Added after step 7, at the
  advisor's word, since `group_oracle` asserted the order of one statement: a grouping whose
  keys are written out of their order, a NULL among them, and a TEXT key whose `nocase`
  order is not its `binary` one, its rows the groups in the keys' order (NULL first, then
  by `nocase`), not the rows': section 17's "a grouping's rows reach the tail in the order
  of its keys", run.
- Checks: every fact held of every statement of the six oracles; counts of one run:
  `group_oracle` never NULL 106, unique 89, one row 253, order 1; `join_oracle` 38, 21,
  122, 3; `order_oracle` 70, 0, 125, 0; `oracle` 56, 0, 0, 0; `union_oracle` 0, 53, 0,
  0.

### Step 7: the stack and the deliberate breaks

`depth` gained a phase after `explain_all`, `bound_all` (`PHASE bound`): each query shape
bound alone, `known::of` of its blocks (which recurses once a level of subqueries in
`FROM`, the shape "subqueries in FROM nested" 16 deep among them), and each expression of
its block, or of each compound's arm, cloned and moved (`moved`, not inlined, so that
the clone is not in the phase's frame), the tallest among them. It passes on the 1 MiB it
runs on, and every shape but the known one passes 10 runs of 10 on 448 KiB (one size with
416). The two shapes within a frame of the edge at `5dcec8c` passed every run at every
step.

The breaks, each made, the SQL tests run (`cargo test -p db --lib sql::`), and put back
(the file copied back and touched):

| Break | Failed |
| --- | --- |
| `finish` skips the `HAVING` | six, by the check that nothing is left bound: `conditions::a_having_on_a_key`, `quantified::in_each_place`, two of `sub_names`, `sub_sqlite::the_rows_sqlite_gave`, `subqueries::a_subquery_in_each_place` |
| `finish` skips an alias's value in a capture | nothing at first: no test had a subquery capturing an alias whose value holds one, `correlated` included. `block::a_captured_alias_holding_a_subquery` was added, and fails |
| A copy read again, not taken by its number | `block::an_aliased_subquery_read_once` (the lengths read 6 times, not 2: each of the three copies read its two) |
| A row subquery's columns each given a plan of their own | `block::a_row_subquerys_columns_share_one_plan`; not `rows`, since a run is kept by the subquery's number, not its `Arc` |
| `by_row_id` dropped | seven: `union::the_row_kept_and_the_order_by_an_index_and_by_a_scan`, `union_oracle`, `sub_oracle`, `write_oracle`'s compound, `explain::compounds` and `explain::subqueries`, `block::compounds_bound` |
| A subquery read with the statement's choices, not a subquery's | nothing at first: no test gave an order or lengths to a statement whose subquery is a join, `join_order` and `sub_picking` included. `block::a_subquery_read_with_a_subquerys_choices` was added, and fails (the statement's two lengths given to the subquery's join of three tables, read past their end in `choose`) |
| The read half chooses its reads before `finish` | 21: eight of `sub_picking` (a set's template holds no plan), `row_picking`, `rows`, `explain`, `params`, `subqueries`, `sub_sqlite`, `sub_oracle` |
| `moved` leaves a capture's column | `moved::a_capture_of_each_kind`, `moved::a_row_subquerys_columns_still_share_their_plan`, and `depth`'s new phase |
| `moved` goes into a subquery's own expressions | `moved::a_capture_of_each_kind` |
| A filled source's columns kept never NULL | `known::a_joined_row`; not `join_oracle`, whose tables have no NOT NULL column for the break to keep |
| A unique index with a nullable column counted | `known::a_tables_row` and `known::one_row_at_most`; not `oracle`, whose `id`, under `ix_id`, is never NULL nor repeated in its rows |
| A window of two rows taken as one row | `known::one_row_at_most`, `order_oracle`, `group_oracle`, `join_oracle` |
| A grouping's order given under `DISTINCT` | `known::a_blocks_rows`; not `group_oracle`, which asserted the order of one statement in its run |

Where a break failed less than section 13's table names, the oracle's tables or draws do
not reach the case; they were left as they are (step 6). After the breaks, each file was
compared with a copy made before them, byte for byte.

### Step 8: the rules files and the tidy-up

`.claude/rules/sql.md`: the plan among its plans and its paths; lines for `plan/block.rs`
and `plan/known.rs`; the lines of `plan.rs`, `plan/query.rs`, `plan/join.rs`,
`plan/group.rs`, `plan/union.rs`, `plan/conditions.rs` and `expr.rs`; "The subqueries
plan's code"; the new tests; "Adding a statement" and "Adding a form of expression"; the
stack. `CLAUDE.md`: the plan in the line for `.claude/rules/sql.md`, and "Plans not built
yet" now none. `docs/remaining_work.md`: its opening, section 1 (the last plan built),
section 5's "Correlated subqueries made joins", section 8's stage 2, the open question of
how stage 2 gets its block, and each of the four points of "The planner's form", built or
left. `docs/client/`: nothing, as section 14 has it.

### After the review

A review by another agent the same day (27 November 2026, at the user's request) ran the
SQL tests, the script tests, clippy, fmt and `depth` (6 runs of 6 on 448 KiB), and compared
a build of `5dcec8c` with the working tree through the `sql` binary, 29 statements, 26 of
them `EXPLAIN`, on one small database: byte for byte the same, no debug assertion fired. It
found no fault in the planner. The user had its other findings fixed:

- **`block`'s plans held against `5dcec8c`.** Its `halves` compared the read half with
  `create_plan`, both the new code. It now also holds each statement's text against the
  text the `sql` binary of `5dcec8c` gave on the same tables (`AT_HEAD`, 12 statements,
  taken from a worktree of that commit and compared with the working tree's binary first).
- **`check_known` panics** where a query that ran binds no more, where it passed over it,
  and `Facts` counts the statements checked: `Facts::require` fails where none was, so
  that `sub_oracle`'s, which names no fact, can fail.
- **A row subquery capturing an alias that holds a row subquery**, the one path of
  `finish_all` no test reached (`Seen::rows`): `block::a_row_subquerys_columns_share_one_plan`
  holds that the capture's columns share the item's `Arc`, and that a scalar alias's copy in
  a row subquery's capture takes the item's plan, by the plan and not by the debug build's
  assertion alone.
- **`moved`**: its second check also moves the item of a subquery two levels in, its
  captured values the subquery between's (`Capture::Outer`), some 95 of 600 statements; a
  row subquery that captures nothing is left as it is, not cloned; and `depth`'s phase moves
  a grouping's keys, its aggregates' arguments and its `HAVING` too, holding that every
  position read is one on, not only their count.
- **The notes**: step 4's `Arc::make_mut` and step 5's sharing say where they hold; the
  status's stage 1 says built.
- **The rules file**: `query` binds and then reads (no `checked`), `Binder::exists` reads
  nothing of its blocks (`block::existing`), which functions are not inlined, and the six
  oracles by name; `docs/remaining_work.md` likewise; `block.rs`'s comment on the
  conjuncts no longer says none is an `AND` (an alias of `a AND b` named in an `AND` is
  one; the `AND` of the list is the binder's filter all the same), and at the user's word
  the older comments of the same claim: `index::conjuncts`'s, `conditions.rs`'s (which said
  the code after it rests on it: read through, nothing does for a result, and the `sql`
  binary gave the same rows, a scan where the `AND` written out reads an index) and
  `Binder::logical`'s, and the rules file's line; the lost read is in
  `docs/remaining_work.md`, section 4.
- **The tests' layout**: `subquery_of` is `support`'s, which `block` and `moved` share;
  two statements' line continuations restored.
- **Section 8**: `Params::check_used` runs after the read half, in `plan_with`, as it ran
  after the planning before; a value no parameter used is refused last, as before.

Checks: the suite, clippy and fmt; `moved` at 10,000 on three seeds (1, 2, 3) with the
second check's two levels; `depth` 10 runs of 10 on 448 KiB with the wider phase.
