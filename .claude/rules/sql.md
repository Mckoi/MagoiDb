---
paths:
  - "src/sql.rs"
  - "src/sql/**"
  - "docs/sql-layer-plan.md"
  - "docs/sql-expressions-plan.md"
  - "docs/index-picking-plan.md"
  - "docs/sql-writes-plan.md"
  - "docs/sql-order-limit-plan.md"
  - "docs/sql-functions-plan.md"
  - "docs/sql-aggregates-plan.md"
  - "docs/sql-joins-plan.md"
  - "docs/sql-subqueries-plan.md"
  - "docs/sql-quantified-plan.md"
  - "docs/sql-row-values-plan.md"
  - "docs/sql-union-plan.md"
  - "docs/sql-explain-plan.md"
  - "docs/sql-conditions-plan.md"
  - "docs/sql-planner-form-plan.md"
  - "docs/sql-proofs-plan.md"
  - "docs/sql-from-merge-plan.md"
  - "docs/sql-estimate-plan.md"
  - "docs/sql-counts-plan.md"
  - "docs/sql-statistics-plan.md"
  - "docs/sql-subquery-joins-plan.md"
  - "docs/sql-heuristics-plan.md"
  - "docs/sql-ordered-reads-plan.md"
  - "docs/sql-rule14-items-plan.md"
  - "docs/sql-new-reads-plan.md"
  - "docs/sql-alter-table-plan.md"
  - "docs/sql-stop-plan.md"
  - "docs/sql-filter-order-plan.md"
  - "docs/sql-in-list-plan.md"
  - "docs/sql-from-rows-plan.md"
  - "docs/sql-server-plan.md"
  - "docs/client/sql.md"
  - "src/bin/sql.rs"
---

# The SQL layer (`src/sql.rs`, `docs/sql-layer-plan.md`)

The SQL layer, `magoidb::sql`, runs SQL statements on a transaction of the table model. It parses a statement with `sqlparse`, plans it against a `tables::Tx`, and runs the plan in that transaction. `docs/client/sql.md` describes the dialect for its users.

The file comments and rustdoc describe what each part does. This file keeps the rules that several files share, the places where one thing is decided for all, the decisions, and the traps. A constant's rustdoc gives its measurement, or the assumption it rests on, and says where the user set it.

## Terms

The parts of a query:

- A *block* is one `SELECT` with its tail. The *tail* is the `ORDER BY`, `LIMIT` and `OFFSET`, and the *window* is the rows that the `LIMIT` and `OFFSET` keep.
- A *compound* is several `SELECT`s joined by `UNION` or `UNION ALL`. Each of them is an *arm*.
- A *conjunct* is one operand of the top-level `AND` of a `WHERE`, an `ON` or a `HAVING`.
- A *captured value* is a value that a correlated subquery takes from the query around it.
- A block's *holder* is what the block stands in, such as an `IN`, an `EXISTS` or another block's `FROM`.

The planner's steps:

- The *bind half* resolves every name and checks every type of a query. The *read half* then chooses how its tables are read.
- The *pass* is the first step of the read half. It rewrites a bound block before any read is chosen.
- An *inferred condition* is a condition that nobody wrote, and that follows from the written ones. From `a.x = b.x AND a.x = 5` comes `b.x = 5`. The columns that equalities make equal are a *class*. A condition and its copies are a *family*.
- A correlated subquery can be made a join. What it is joined to is called its *set*: the subquery's rows for every captured value at once.
- A block is *estimated* if the planner works out its cost and rows. A range is *counted* if the planner asks the index how many entries it holds. A table is *analysed* if `ANALYZE` has stored statistics of it.

The reads of a table:

- A join runs as nested *loops*. A later table is either *held*, which means read once into memory, or a *lookup*, which means read through an index for each outer row. A held table can be *keyed*: its rows are sorted by the join's columns and searched.
- The planner *walks* an index's columns in order, and takes conjuncts for each. An equality or an `IN` gives *points*, which are single values. A comparison gives a *bound*, and ends the walk.
- The rows of a lookup can be *kept* for outer rows that ask for the same values again. A lookup can also be *batched*: the ids of many outer rows are gathered, and their rows are read in id order.
- A *made read* reads an index by a value that is known only when the read opens, such as a captured value or the result of an uncorrelated subquery.
- A *read in order* follows an index's order so that nothing is sorted. It has a *budget* of rows. If it passes the budget it gives up, and the plan's *fallback* is read in its place.
- A *merged read* is an index merge: the union or the intersection of the row ids that several indexes give.
- A *skip* is a skip scan. It uses an index whose first column no conjunct restricts, by searching under each value of that column.
- *Hops* are a loose index scan. A grouping reads one entry for each group, and jumps to the next.
- An index *read alone* is an index-only scan. Its entries give every column wanted, so no row is read.
- Two ways exist to pick an index for a table. *The rule* ranks the indexes by the form of the conjuncts alone. Picking *by cost* uses counts or statistics.
- The *margin* is how much cheaper a risky read must look than the safe one before it is taken.
- The *reference* is a plan with no optimization, in which every table is scanned and held. The tests compare other plans with it.

## Where the design is

Every plan below is built, except for steps 8 and 9 of `sql-subquery-joins-plan.md`, which the user left out. A plan's Implementation notes give the measurements, the user's decisions and the departures from the plan. What is left to do is in `docs/remaining_work.md`.

| Part | Plan in `docs/` |
| --- | --- |
| The layer, names, system tables | `sql-layer-plan.md` |
| Expressions, functions, row values | `sql-expressions-plan.md`, `sql-functions-plan.md`, `sql-row-values-plan.md` |
| Writes, `ALTER TABLE` | `sql-writes-plan.md`, `sql-alter-table-plan.md` |
| Tails, aggregates, joins, compounds | `sql-order-limit-plan.md`, `sql-aggregates-plan.md`, `sql-joins-plan.md`, `sql-union-plan.md` |
| Subqueries, `ANY` and `ALL` | `sql-subqueries-plan.md`, `sql-quantified-plan.md` |
| `EXPLAIN` | `sql-explain-plan.md` |
| The two halves of the planner | `sql-planner-form-plan.md` |
| The rewrites | `sql-conditions-plan.md`, `sql-proofs-plan.md`, `sql-from-merge-plan.md`, `sql-subquery-joins-plan.md`, `sql-rule14-items-plan.md` |
| Picking an index | `index-picking-plan.md`, `sql-counts-plan.md`, `sql-statistics-plan.md` |
| Estimates and prices | `sql-estimate-plan.md`, `sql-heuristics-plan.md` |
| Reads in order | `sql-ordered-reads-plan.md` |
| Keyed tables, kept and batched lookups, merged reads, skips, hops, reads alone | `sql-new-reads-plan.md` |
| The order of a filter, lists searched | `sql-filter-order-plan.md`, `sql-in-list-plan.md` |
| Rows of a subquery in `FROM` handed on | `sql-from-rows-plan.md` |
| Stopping a statement, limits on memory | `sql-stop-plan.md` |
| Uploads and large values by reference | `sql-server-plan.md`, section 7 |

The prices of a row read by id and of a comparison inside an index search, and `MET_SHARE`, were measured again once a table's rows were stored in chunks (`docs/chunked-rows-plan.md`, step 5). The other prices were measured on the older layout, with all the rows in one record.

## Boundaries

- The layer names only `sqlparse`, `crate::model::tables` and `crate::engine`, and only their public items, so that it could become a crate of its own. `Table::chunk_of`, which is `pub(crate)`, is the one exception. Nothing below the layer names `sql`.
- A statement that the layer does not run still parses, and is refused as `Unsupported`. So is a part of a statement that it does not run, such as `FULL JOIN`. An aggregate where none may stand is `Invalid`.
- `Unsupported` has no span for a whole statement, and none for a part to which the parser gives no span.
- `Error::Malformed` also reports an index and a table that disagree. It names the chunk that holds the row, or would hold it (`no_row` and `no_entry` in `exec.rs`).
- Making a plan edits nothing and reads no row of a table. It may read a table's length, its statistics, and the number of entries in a range. Such a count can read, inside `tables`, the rows that its search compares with.
- `Plan` is public and opaque, and `Prepared` gives out no parse tree.

## Names, parameters and values

- `names.rs` is the only reader of the catalog and of the record of index names. A name is found without reading every table's schema. Only a system table that shows schemas reads them all.
- A bare column name that fits several sources is `Ambiguous`, and is never passed outwards to the query around. `t.c` is not passed outwards either if `t` is a source here and has no `c`.
- A name in an `ON` that only a source written later has is refused, not looked for outside (the user's decision). In a subquery it then gives the same error as in a query of its own.
- In a sort key that is a bare name, an alias wins over a column. Inside a longer key a column wins over an alias.
- A bare `?` is numbered by its place in the text, before anything is bound. The planner binds a subquery in `FROM` before the select items written ahead of it, so numbering in the order bound would be wrong.
- Nothing is converted when a value is written. A NULL for a NOT NULL column is left for `tables` to refuse.
- An uploaded value given as a parameter is stored whole or refused. `Binder::parameter` refuses it. `Binder::stored` lets it through, and only `plan/write.rs` calls that, for the whole value of a column.
- `block::refer` marks the large values that a query gives by reference. It takes only a BLOB column that the items name bare and that nothing else names. A `Value::Stored` therefore never reaches an expression, a sort key, a held table or an `INSERT ... SELECT`.

## Schema statements

- A statement is checked whole before its name is looked up. `IF NOT EXISTS` therefore does nothing in exactly the cases where the statement without it says that the name is taken.
- Names given with `CONSTRAINT` are reserved first, and the invented names come after them.
- The `DEFAULT` of `ALTER TABLE ... ADD` fills the rows that exist. It is not a default for later inserts. `CREATE TABLE` refuses a `DEFAULT`.
- `ALTER TABLE` makes every refusal it can before it calls `tables`. It compares a new column's name without regard to case, which `tables` does not.
- `ANALYZE` first finds a qualified name as a read does, and only then refuses a system table. So `system.nosuch` is `NoTable`, and `other.t` is `NoSchema`.

## Planning

### The steps of the read half

`read_block` in `plan/block.rs` runs these steps for each block, in this order:

1. The pass. It applies the rules of `proofs.rs`, then merges one subquery in `FROM` into the block, and repeats both until nothing merges. A subquery that cannot merge is given the block's conditions on it.
2. `sub::marked` lists the correlated subqueries that may become joins.
3. `finish` chooses the reads of every subquery in the block.
4. `sub::decided` decides which of the listed ones do become joins.
5. The block's own reads are chosen, by `one` for one source or by `join::read` for several.

These rules hold across the steps:

- `finish` reads the subqueries in the order of their numbers. Copies of a subquery share its number. The first is read, and the others take a clone of its plan.
- A finished plan holds no bound block. A debug build asserts this (`block::is_finished`).
- **Whether a block runs once a statement is passed down from the block around it.** A subquery in `FROM` and a subquery that captures nothing run once. Merging and the handing on of rows depend on it.
- `query::check` refuses what a query may not contain before any name is looked up. An `INSERT` can therefore refuse a part of its query before it looks for its own table.
- `Block::ordered` says that the order of a block's rows reaches a value of its holder. Two examples are the row that a group shows, and the row that a `DISTINCT` keeps. It is set before the block's pass, so that it passes down through any number of blocks. An `ordered` block keeps its `DISTINCT` and takes none of the reads in order.
- The columns that a block reads of a table (`As`) are set just before its node is built. A finished node then never sits in a frame under every level of subqueries.

### Decided in one place

Two copies of one of these decisions can disagree, and then the plan and its run, or the estimate and the read, disagree too. Call the function named here, and do not repeat its test.

| Question | Where |
| --- | --- |
| How long is a table? | `numbers::gather` |
| Which ranges are counted, and is the table picked by cost? | `numbers::counting`, and `merged_counting` for a merged read |
| Which index reads one table over its own conjuncts? | `numbers::pick`, or `conditions::by_cost` for a block of one source |
| What does a read cost, and how many rows does it gather? | `choose::read_cost` and `choose::gathered` |
| Does an index's order hold the sort keys? | `order::held` |
| Is a lookup batched? | `choose::batch_worth`, asked by `join::batch_first` and `Problem::kept_cost` |
| How many values does an outer column have, if that is known? | `Guess::known_values` |
| Is an index read alone? | `index::alone` |
| Is a merged read or a skip taken? | `merged::read` |
| Is a grouping answered from an index, or read by hops? | `group::answered` and `group::hops`, which also sets `Hops::keyed_alone` for the executor |
| In what order is a filter evaluated? | `conditions::evaluation_order` |

A block that is not estimated must not read a length unless a choice needs it. The callers of `gather` keep that condition, so keep it when you add one.

### The order of a filter

`conditions::evaluation_order` puts the conjuncts that cannot fail before those that can, and otherwise keeps the order written. `Bound::fails` says which can fail.

- **No row reaches a conjunct that can fail unless it reached it in the order written.** So the new order adds no error to a given read.
- The order is applied once, after common factors are taken out of an `OR` and before conditions are inferred. Everything after that takes its lists from the ordered one. It is applied to the reference too.
- The inferred conditions stay after the written ones.
- The order can change which read is chosen, because an index's walk takes the conjuncts in turn. The changed read can meet a row that the other did not, and fail on it. The layer promises only that a statement fails on no row on which a scan in the order written would not. The user kept this.
- A cheap conjunct that can fail and keeps few rows now runs after the ones that cannot fail. Some queries took up to 1.8 times as long when this was measured, most of all with a long `IN` list, which is now searched. The user kept the order on by default.
- `sub::decided` runs before the list is ordered, so `sub::runs_for` works out for itself which conjuncts will come first.
- The debug assertion is made where the lists are made. In a finished plan nothing tells a list of conjuncts from one conjunct that is itself an `AND`.

### Rewriting conditions

- An `OR`'s common factor is taken out only if it cannot fail, or if it stands first in every arm of a block of one source. Otherwise it could be evaluated on a row that it did not reach before.
- A condition on TEXT is copied to an equal column only if every comparison uses the collation of the equality.
- For one table, an inferred condition only helps to choose a read. It is never evaluated.
- For a join, an inferred condition is applied at its table and counted there by the estimate (the user's decision). There are two exceptions. One that the conditions applied before it imply is only for a read to take. None is evaluated where an outer join fills in NULLs.
- A `HAVING` conjunct on a grouping key moves to the `WHERE`. In a join it stays.

### What is known of a query

`known.rs` works out facts such as "these columns are unique" from the schema and the bound blocks alone.

- A unique index makes its columns unique only if all of them are NOT NULL, because NULLs repeat.
- A column is fixed to one value only in the collation of the comparison that fixes it.
- Under a grouping with no `GROUP BY`, only `count` and constants are never NULL, because the group may have no row. For the same reason, a merge into such a grouping may put only bare columns into the items, the `HAVING` and the sort keys.
- `order::is_key` reads the table's own unique indexes and does not use these facts.

### Subqueries made joins

- `sub::rule_takes` is the rule. It makes a set mostly where no index answers the correlation, and the cases beyond that are weighed by statistics.
- A block of one table with sort keys and a window is a special case, called rule 14 in the code. If an index holds its keys, the block may stop after a few rows, and the subquery runs only for those. In that case either every conjunct that holds a subquery becomes a join, or none does.
- Undoing a set pops the last sources of the block. So the conjuncts' sets are made before those of the select items, and no item's set may lie between them.
- `sub::item_priced` prices a select item's set before the set is applied. Once it is applied, the block has a source with no known length.
- `ITEM_SET_MAKING` (4) is the price of making a set for that one case. `SET_MAKING` (2) is the price everywhere else.
- A `SELECT DISTINCT` makes its items for every row, so its items are treated as those of any other block (the user's decision).
- A block that groups with no `GROUP BY` shows a row of NULLs when it has no rows. A scalar subquery in it becomes a join only if it is correlated by a column of the block's own row. Correlated only by values captured from further out, it would still find rows, where the join gives NULL.

### Reading through an index

- The rule prefers a unique index with a point on every column. Then it takes the index with the most points, then the one with the most bounds on the next column, and then the one with the fewest columns. A table that is counted, or analysed, is picked by cost instead. A made read is always picked by the rule.
- Every bound on a column leaves the filter once the ranges are made, the looser ones too, because the ranges imply them (the user's decision). A `LIKE` stays, because its range can hold rows that the pattern does not match.
- A conjunct with a value computed from the outer row, such as `b.y = a.x + 1`, leaves the filter only if the value cannot fail. Arithmetic and function calls count as able to fail, so this one stays. Its expression is never held in the plan twice. If a value may give no bound, no conjunct on a later column of the index leaves the filter either.
- `index::known_values` takes a value that fails to evaluate as "no bound". An error of the store or the transaction is raised.
- A lookup prefers an index that takes an outer column's value to one that takes only constants. Otherwise a constant on another index would hide the lookup.
- A walk stops taking points at `MAX_RANGES` (64) ranges. The set of an `IN` subquery is not counted in those, and stays in the filter. Its points are read only if that costs less than a scan.
- An index read whole in its order, but past the budget, is planned as a scan. The executor would give up and scan anyway.
- A merged read stands aside for a made read, for a read in order, and for any block with both sort keys and a window. The last holds even where no index has the keys (`docs/remaining_work.md`). Its cost is compared with the single index's read with rows by id, not read alone.
- A skip keeps every conjunct in its filter, so that its fallback can be a plain scan.
- An aggregate whose row the group shows, or whose value is not exact, cannot use an index with a further column after its own. That column orders the entries of equal values, where the result needs the lowest row id first.

### Joins

- No table moves across an outer join. A `CROSS JOIN`'s table stays after the tables written before it. The planner tries one other arrangement, `Layout::crossed`, in which an inner join written after a `LEFT JOIN` runs before it.
- Each `ON` sees only the sources written before it. Inside an outer join, an `ON` that reaches a later table through an alias is `Invalid`.
- Each table's read over its own conjuncts is picked once, and is the same wherever the table stands in the loops.
- Up to `EXACT_TABLES` (8) tables are ordered by trying every subset. Past that, the cheapest next table is taken each time. Equal costs go to the order written.
- Rows and costs are held to `estimate::MOST`, so that a join of a hundred tables gives no infinity and no NaN.
- In the estimate, a condition and its copies count once. Of several equalities in one class that join a table, only the most selective counts.
- A join read in order falls back on the cheapest sorted loops. That needs a second list of the conjuncts. If one of them holds a subquery or is very large, the fallback is the same loops, sorted.

### Groupings, tails and compounds

- The rows under a grouping are read in row id order, whatever index is used. A group's first row is then the one with the lowest id. A grouping read in the order of its keys is the exception.
- A column that is neither a key nor inside an aggregate is taken from one row of the group, the row that the group *shows*. It is the group's first row. If exactly one `min` or `max` is written, it is the row of that value.
- `union::tails` gives each arm of a `UNION ALL` the compound's sort keys and window, so that each arm can stop early. The compound still sorts and cuts what the arms give.
- An arm on one table is read in row id order, unless it groups, is a `SELECT DISTINCT` or was given sort keys.
- The arms of a compound that is a subquery number their captured values together (`Around::lend`).
- A result column has the collation that its arms settle on, and a sort key treats that as the column's own, even if a `COLLATE` settled it.

### Estimates

- An estimate is a note on the plan. It is equal to any other estimate, so two plans that read alike are equal.
- NaN marks a block that is not estimated. A NaN made by mistake would hide the estimate, so `sound` checks every number where it is made.
- Each subquery in `FROM` is counted as one run (the user's decision).
- A number is either read (a count, a unique key or statistics) or guessed. On a guess, some reads must win by a larger margin, and some are not taken. The constants of `order.rs` and `choose.rs` say which.

## Expressions

- **`Bound` stays at 64 bytes**, and a test asserts it. A variant with several fields is boxed whole.
- The macro `parts!` in `expr.rs` is the one list of each form's operands. Every walk of an expression uses it.
- Four functions answer a question about each form, and an unlisted form gets the safe answer. `Bound::fails` says that it can fail. `Bound::same` says that it equals nothing. `Bound::refuses` says that nothing is known. `Bound::alike` is `same`, widened to subqueries and mirrored comparisons.
- **A form that `Bound::fails` wrongly calls safe adds errors to queries**, because its conjunct is then evaluated earlier. The test `what_cannot_fail_raises_nothing` in `filter_order` checks the listed forms.
- `check_supported` walks an expression in the order written, before any name is looked up. The first refusal is therefore the first in the text.
- An expression of constants is folded when the plan is made, but only if it succeeds. One that fails is left to fail when a row reaches it.
- Subqueries and aggregates are never folded.
- **No function may take time proportional to the product of two values' lengths without looking at the stop flag.** The flag is what stops a statement from another thread ("Stopping, and counting memory" below). `trim` sorts a long set of characters for this reason. `LIKE` does take the product, so it looks at the flag every 65,536 steps.
- While a plan is made, the stop flag always answers yes. A long `LIKE` of constants is then not folded, and in a `LIMIT` or a `DEFAULT` it is refused.
- `replace` and `concat` check `MAX_TEXT` (16 MiB) before they make the value.
- `= ANY` becomes `IN`, and `<> ALL` becomes `NOT IN`. The other comparisons keep a form of their own. The subquery runs even if the operand is NULL.
- A row `=` becomes the `AND` of its pairs. A row `BETWEEN` stays one form that holds its operand once, because a copy doubled the plan at each level of nesting (the user's decision).
- The columns of a row subquery share one plan through an `Arc`. Copies would multiply the plans of nested ones. A correlated one keeps its last run, so that one run serves all its columns.
- A list of `SEARCHED_FROM` (4) constants or more is sorted when the first value reaches it, and then searched. A change of its elements must drop what was sorted, so change them only through `iter_mut`. The sorted copy is not counted in the statement's memory.
- **Never clone a plan's expression for each row.** A clone of a list has nothing sorted, so it would be sorted again each time.

## Running a plan

- A write first gathers its rows and values, and then makes one batch call on `tables`. It makes the call even when it gathered nothing, so that an error such as `BuildWithRows` does not depend on the rows.
- Every filter is tested by `keeps` or `passes` in `exec.rs`. The conjuncts are taken in turn, and a row stops at the first that is not TRUE. NULL counts as not TRUE, as in SQLite. Inside a value, `AND` keeps its three-valued meaning.
- `by_id` chooses between reading each row by its id and one walk of the table, by `WALK_FACTOR` or the table's length. The planner's price of a row must agree with it, or the planner would take reads that the executor gives up.
- `Fetch` is the one place where only the named columns of a row are read. The other columns are NULL in the row, and no expression names them.
- The loops of a join are a list of frames and do not recurse.
- The rows kept for a lookup's values are kept only when the lookup has given its last row. A `LIMIT` or an error leaves nothing half kept.
- In a batched lookup, an error met while rows are gathered waits until the rows before it are served.
- `union::rows` takes its callback as a `dyn` trait object. With a generic one, `query_each` and `rows` would instantiate each other without end.

### Subqueries at run time

- `Runner` is the one place where a subquery runs. An uncorrelated one runs at most once a statement. A correlated one keeps up to 1,024 answers by its captured values, and drops none.
- A subquery in `FROM` hands its rows on as they are made, if its block reads it first and runs once. Otherwise its rows are kept in memory.
- At most `OPEN` (2) subqueries hand rows on at a time, which the user decided. The limit protects the stack alone, because the frames of an open subquery lie under those of the block around it.
- Whether the block runs once is set when that block's reads are chosen, not when the subquery is planned. A subquery can be planned in a correlated block and then moved into a set, which runs once.
- An error of a subquery may be caught, and the subquery run again (`Loops::probe`, `index::known_values`). `Runner::failed` allows for that.

### Stopping, and counting memory

- `sql::run` is the one place where an error becomes `Error::Stopped`. It does so for any error met while the flag is set. Below it, a stop looks like an ordinary error, and may even be caught as a value that fails. That is safe, because the flag stays set and the next look finds it.
- A long loop must look at the flag. `keeps` looks once a row. A join's loops look every `LOOK_ROWS` (64) rows, because a look at each row cost some 2%. Reads of the store look for themselves.
- **Whatever holds rows has a `Charge`.** It counts their bytes, and gives them back when it is dropped. A count past the limit only sets the flag.
- **Rows that are made and then handed on one at a time go through `Handed`.** A function that returns a `Vec` drops its `Charge`, and the rows would be uncounted while they are used.
- `sql::Limits` is the caller's. `exec::Limits` is another type, for the choice between the two reads and the bytes of held tables.

## `EXPLAIN` and system tables

- `explain.rs` reads no transaction. It takes everything from the plan, and its expression writer does not recurse.
- `explain_round` plans the text of an expression again, and checks that it gives the same text and the same rows. Its first comment lists the constants that do not read back.
- The collation of `nullif` is written on its second argument. On the first it would also change the collation of the result.
- A NULL folded from a typed expression is written `NULL`, without its type (the user's decision).
- `system.statistics` is the one system table that shows more than schemas. Its columns begin with `schema`, as those of the other four do.

## The stack

A debug build runs the deepest statements that the parser accepts on a stack of 448 KiB. That is the target for this layer. The test `depth` uses 1 MiB, and is run on less by hand.

The parser allows an expression 128 levels, and a bound one can be about twice as tall, where an alias is copied into it. The binder, the evaluator and the derived `Debug`, `Clone` and `PartialEq` of `Bound` recurse once a level. In a debug build each arm of a `match` has its own stack slots, and an `Error` takes 112 bytes. So:

- `bind` and `eval` have one call in each `match` arm, and each form has a function of its own. Expression functions return `Box<Error>`.
- To stop a statement, return `exec::stopped()`. An `Err(...)` made in place takes a slot in a frame under every level of subqueries.
- Box a field added to `Node::Query` or `Node::Join`, since plans nest. Box a variant of several fields in `Bound`.
- A planner or executor function that runs under every level of subqueries does its work in functions marked `#[inline(never)]`. Where its rustdoc says "Not inlined", keep it so. Several of these were found by an overflow.
- The planner does not recurse over an expression. It uses loops with a list of their own.
- Measure an expression before cloning it. Clones of a tall sort key, a tall `OR` arm and a tall filter each overflowed.
- A frame under every level of nested compounds holds as little as it can (`union::planned`, `union::rows`, `Runner::run_captured`).
- Keep `run_all` in `depth.rs` lean, since its frame is under every phase of the test. A new phase gets a function of its own.

Every shape in the test passes on 448 KiB, with one known exception. An alias of the tallest select item, named in the tallest `ON`, overflowed there in the planner and passed on 512 KiB. The user kept it as it is. It passed on 448 KiB in the latest runs (`docs/sql-in-list-plan.md`), but nobody looked into why, so do not count on it. On 384 KiB the shapes that copy an alias into a tall expression overflow in `Clone`. The comments in `depth.rs` say how deep each other shape nests, and what sets its limit.

To measure the stack:

```bash
SQL_DEPTH_STACK_KIB=448 cargo test -p magoidb the_tallest_trees
```

- Run it 10 times, since one pass says little. The shape nearest the edge is "a keyed hold nested in its key's value". With some 900 bytes more it overflowed in only 26 runs of 400, which 10 runs do not show.
- Windows rounds a stack up to a multiple of 64 KiB, so 416 and 448 are the same size there.
- An overflow ends the process at the first shape that overflows. `SQL_DEPTH_SKIP="<name>|<name>"` leaves shapes out, `SQL_DEPTH_EXACT=<name>` runs one, and `SQL_DEPTH_ONLY=<text>` runs those whose name holds the text.
- `SQL_DEPTH_TRACE=1` prints each shape and phase as it starts. `SQL_DEPTH_NEST=<n>` sets how deep some shapes nest.

## Tests

A test that a script can hold goes in `sqltests/` (`docs/sqltest.md`). The rest are in `src/sql/tests/`, on the simulated cluster, and each file's first comment says what it covers. `tests/sql_shell.rs` runs the `sql` binary.

### `Choices`, the tests' switches

`Choices` in `plan.rs` lets a test replace the planner's decisions. It gives the order of the loops, the reads or the tables' lengths, and turns each group of optimizations on or off.

- Each switch is read through one method, such as `Choices::counted()`. The methods hold the rules below, so never read a field directly.
- The reference counts, estimates and rewrites nothing.
- A test that gives an order, reads or lengths also turns off counting, picking by cost, statistics, the heuristic prices, subqueries made joins, reads in order, and the reads of `docs/sql-new-reads-plan.md`. It can ask for each of them again. The order of a filter is not affected.
- `for_subqueries` settles the switches before it drops the order and the lengths. A given length is never taken by a block inside a subquery (`Cx::lengths`, `Cx::in_from`).
- `margin: false` in `NewReads` or `InOrder` takes such a read wherever it applies. Use it to force a read on the short tables of a test.

### The oracles

An *oracle* is a test that draws random statements and compares the layer with something written apart. Most compare with a reference evaluator in Rust (`model`), or with the reference plan. `outer` and `sub_sqlite` compare with rows that SQLite 3.50.4 gave.

- Several oracles read a seed and a number of statements from the environment, such as `SUB_ORACLE_SEED` and `SUB_ORACLE_N`.
- The oracles call `support::check_text` on the plans they make. Those that draw queries also call `support::check_known`, which checks the facts of `known.rs` against the rows.
- Draw a new form with a second generator. The statements drawn before then stay as they were.
- The reference evaluator takes conjuncts in the order written. A test that expects an exact error must plan with `support::written` or `support::execute_written`. The other tests check that the default order adds no error.
- `support::run_both` compares a run that hands on the rows of subqueries in `FROM` with one that keeps them. `support::open_at_most` sets how many may be open.

### Things to know

- The tests cut a node's `Debug` text to find its index. Put a new field of `Node::Query` last, and leave a field that is not set out of the `Debug` form.
- `note` in `exec.rs`, built for tests alone, counts what was read, counted and rewritten. Give a new kind of event a counter of its own, so that the old counts keep their meaning.
- The tests pass a factor of 0 to `run_with` to read every row by id, and `u64::MAX` to walk always.
- `block` compares plans with text saved from before the planner was cut into two halves.
- `stop` needs a case for each place that looks at the flag, and `memory` one for each holder of rows. A script can set neither.

### Measuring

`costs` holds the measurements behind the prices. They are ignored tests, run by hand on the laptop server in a release build:

```bash
SQL_COSTS_DIR=<dir> cargo test --release -p magoidb sql_costs_part_two -- --ignored --nocapture
```

The parts run from two to eleven, and part eight has a second half, `sql_costs_part_eight_b`. The comment on each part names its plan and the `SQL_COSTS_...` variables that it reads.

## Adding things

### A statement

1. Add one arm with one call to the `match` in `plan::plan_with`, a function in `plan/`, a `Node` variant, and an arm in `run_in` in `exec.rs`.
2. Pass every expression through `check_supported` with its `Place`, and every name through `names`. Make every refusal in the planner, with a span. Bind parameters in the order of the text.
3. Give the binder the planner's `Cx` and an `Around`, so that its expressions can hold subqueries. After binding, give the expressions to `block::finish_exprs`, which chooses the reads of those subqueries. At run time take an `Env` from a `Runner`.
4. If it writes, gather everything first, count it with a `Charge`, and make one call on `tables`. That call checks the whole statement before its first edit. Two calls could be stopped between them, so `ANALYZE` of every table is one call too. Add the statement to the list in `stop`.
5. If it changes rows that a `WHERE` picks, use `query::selection_of`, `conditions::picked` and `exec::taken`. It then takes the rewrites and the index picking of a query.
6. If it has a tail, use `order::check_forms`, `keys`, `window` and `access`, and take its rows through `exec::taken`.
7. If it reads several sources, bind against `Binder::joined` and plan through `plan/join.rs`.
8. If it holds a query, call `query::check`, `query::bound` and `block::read`, and run it with `exec::query_each`. Compounds then work too.
9. Write its lines in `explain.rs`, and add it to `HELP` in `src/bin/sql.rs`.
10. Add tests: scripts for what it parses, does and refuses, its plan in `sqltests/explain/`, and the scripts whose refusal it lifts. Then update `docs/client/sql.md`, section 4.

### A form of expression

1. Take it out of the refused forms in `check_supported`, and push its operands there.
2. Add a function to the binder. It binds the operands from left to right, and checks each type as soon as it is known. Say in `foldable` whether it can be folded.
3. Add a `Bound` variant, with a span if it can fail, and its operands in `parts!`. A subquery in it is given as `Held`, so that the read half finds it. If an operand can be a row, add a `RowForm`, and say in `check_supported` where the row may stand.
4. Add an arm to `eval` that calls one function.
5. Answer for it in `Bound::fails` and `Bound::same`. If it holds a subquery, answer in `Bound::alike` too. Answer in `Bound::refuses` whether it can be TRUE when a column is NULL.
6. Decide in `conditions::condition` whether an equality can copy it to another column. Decide in `on_a_key` whether it can move out of a `HAVING`.
7. Decide whether an index answers it. The places are `usable_at` for constants, `template` for values of other tables, `index::is_known`, and `join::key_part` for a keyed table. It may leave the filter only if it cannot fail. If its value can be a captured value or a scalar subquery, it takes the kinds of `index::operand` and a `Form` of its own.
8. If it holds a subquery, decide whether that can be made a join (`sub::marked`, `sub::candidate`).
9. Give its share of the rows in `Guess::share`.
10. Write its text in `form` and its binding power in `level`, in `explain.rs`.
11. Add it to `types`, to the generator and evaluator of `model`, to `filter_order` and to the scripts. If an index answers it, add cases to `picking`, `ranges`, `oracle`, `join_picking` and `join_oracle`. Add its deepest form to `depth`, and run that on 448 and 384 KiB.
12. Update `docs/client/sql.md`: section 5, and the table "Reading through an index" in section 4.

### A function

1. Add a variant of `Function`, its row in `FUNCTIONS`, and its arms in `spec`, `takes` and `result`. The name is in lower case and is not a reserved word.
2. Write it in `expr/text.rs` as a plain function of values that are not NULL, and call it from `func::run`.
3. If it can give a value for a NULL argument, or does not evaluate every argument, handle it in `eval::call` as `coalesce` and `nullif` are. Leave it out of the rule for calls in `refusal_operands`.
4. Add it to `functions`, `types`, `model` and the scripts, and to section 5.9 of `docs/client/sql.md`.

A function that can give two answers for the same arguments cannot be folded. It needs a plan of its own.

### An aggregate

1. Add a variant of `AggregateFn`, its row in `FUNCTIONS`, and its arms in `count_text`, `takes`, `orders` and `result`.
2. Add its arms to `State::take` and `end` in `expr/aggregate.rs`.
3. Decide in `shown` in `plan/group.rs` whether a group shows the row of its value. Decide in `proofs::one_aggregate` whether two written alike are one.
4. Decide whether it can fail when its group ends. `sub::grouped_of` asks this before it makes a join of a correlated subquery.
5. Add it to `aggregates`, `types`, `group_oracle` and the scripts, and to section 5.10 of `docs/client/sql.md`.

### A system table

1. Add a variant to `SystemTable` and to `ALL`, in the byte order of the names, with its name and columns.
2. Write a function from `Schemas` to its rows, in a stated order. If it shows more than schemas, read that in `names`, as `system.statistics` does.
3. Add it to `tests/system.rs`, with a case for a database with no tables, to `sqltests/system/`, and to section 7 of `docs/client/sql.md`.

## Where things are

In `src/sql/`:

- `sql.rs` (one level up): the public calls. `params.rs`: the values of the parameters. `names.rs`: the rule of names. `error.rs` and `result.rs`: what a statement gives.
- `plan.rs`: `Plan`, `Node`, `Choices` and the dispatch. `explain.rs`: the text of a plan. `system.rs`: the system tables.
- `expr.rs`: `Bound` and its walks.

In `src/sql/plan/`:

- `query.rs`: checks and binds a query. `block.rs`: `Block`, and the steps of the read half. `union.rs`: compounds. `write.rs` and `schema.rs`: the other statements.
- `proofs.rs`, `from.rs`, `sub.rs` and `conditions.rs`: the rewrites. `known.rs`: the facts they use.
- `index.rs`: what an index answers, and its ranges. `merged.rs`: merged reads and skips. `group.rs`: groupings. `order.rs`: tails. `ordering.rs`: a join read in order. `join.rs`: the loops of a join.
- `numbers.rs`: lengths and counts. `choose.rs`: prices, and the order of a join. `estimate.rs`: what a plan is expected to cost.

In `src/sql/expr/`:

- `bind.rs`: the binder. `eval.rs`: the evaluator. `func.rs`: the table of functions. `text.rs`, `like.rs`, `cast.rs`, `list.rs` and `aggregate.rs`: the work of each form.

In `src/sql/exec/`, with `exec.rs` above it, which has the reads, the filter and the writes:

- `join.rs`: the loops. `order.rs`: sorts, windows and reads in order. `group.rs`: groupings. `union.rs`: compounds. `subquery.rs`: `Runner`. `memory.rs`: `Charge` and `Handed`.

`src/bin/sql.rs` is the shell, built on the public calls alone. Windows PowerShell 5.1 splits an argument at each `"` inside it. Write `\"` there, or pipe the statements in.
