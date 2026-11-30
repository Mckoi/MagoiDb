# Row values, and subqueries of several columns: design plan

This is a plan for running row values in `db::sql`: step 9 of the order in
`docs/remaining_work.md`, section 7. A row value is `(e1, e2, ...)`, two expressions or
more in parentheses, standing where one value does in a comparison, a `BETWEEN`, an `IN`
and a quantified comparison, with a subquery of as many columns on the other side where
one may stand; and `UPDATE ... SET (a, b) = ...`. The grammar comes first: `sqlparse` has
no node for one today.

```text
SELECT id, placed, total FROM orders
WHERE (placed, id) > (?, ?) AND (customer, region) IN (SELECT id, region FROM vip)
ORDER BY placed, id LIMIT 20
        indexes: orders_placed_id (placed, id)

  (placed, id) > (?, ?)   one range of orders_placed_id, from the key of the two values,
                          excluded, to the end: every entry in it makes the comparison
                          TRUE, so the conjunct leaves the filter
  ORDER BY ... LIMIT 20   the index holds the order: 20 ids read in its order, each row
                          read by its id, and the read stops
  the IN's subquery       uncorrelated: run once, when the first row reaches it, its rows
                          kept, each once: those with no NULL sorted, those with one apart
```

**Status:** built, every step, on 26 November 2026; the [Implementation notes](#implementation-notes) give each step's report. Step 7 found that a row `BETWEEN` nested through its operand doubled a level, and at your decision a row `BETWEEN` now holds its operand once ("After the build", at the end). Two questions were put to you before it was written, on 26
November 2026, and it is written to your answers ([assumptions](#assumptions) 1 and 2).
Twenty-two more assumptions are mine, each listed with its other choice: you went through
them all the same day, question by question, and confirmed each as written (3 to 24).
Written against `3a882a4`, 26 November 2026, with `docs/remaining_work.md` as the working
tree had it (step 9 added, not committed). Section 17 says what I read, what I ran and
what I did not check.

What came from `docs/remaining_work.md`, section 7, step 9:

- **The grammar first**: no node for `(e1, e2, ...)`; `SET (a, b) = ...` a parse error.
- **The forms**, each run in SQLite 3.50.4: `IN (subquery)` of as many columns as the row;
  `IN` of a list of rows; `(a, b) = (SELECT x, y ...)`, with the second row left to you;
  two rows compared by each of the six operators, `BETWEEN` and `IS`; `ANY` and `ALL` over
  rows; `SET (a, b) = ...`.
- **What is built for it**: "`IN (subquery)`'s set (`eval::Set`) and a quantified
  comparison's edges (`eval::Edges`) hold single values: rows would be held as rows, sorted
  and searched in the element-wise order".
- **Reading through an index**: `IN`'s rows as points of two columns; "`(a, b) > (1, 2)` on
  an index on `(a, b)`: one range from the key `(1, 2)`, excluded", for keyset paging.
- **Then** the guide, script tests, the oracles and `depth`.

**Five things in those lines did not hold as written**, and the plan says so where it
departs:

- **Rows are not a set with a NULL flag.** A row that holds a NULL is not "a NULL": `(5,
  6) IN` the rows (1, 2) and (3, NULL) is FALSE, and `(3, 6) IN` the same rows is NULL. And
  an operand that holds a NULL is not NULL at once: `(5, NULL) IN` (1, 2) and (3, 4) is
  FALSE. So the rows with no NULL are sorted and searched, the rows that hold one are kept
  apart and compared one by one, and an operand that holds one is compared with every row
  (section 6).
- **A quantified comparison over rows is not answered from a least and a greatest alone.**
  `(2, 0) > ALL` over the one row (1, NULL) is TRUE: the first pair decides. So "an `ALL`
  over a NULL is TRUE for no row" does not carry over, and neither does the edges' table,
  but where nothing compared holds a NULL (section 6).
- **One range from the key is exact for `>` and `>=` only.** NULL sorts first in an index,
  so the range up to the key (3, 4) holds the entry (3, NULL), for which `(a, b) < (3, 4)`
  is NULL. An upper bound from a row stays in the filter (section 7, assumption 16).
- **A NULL in the constant row cuts the key short**: `(a, b) >= (1, NULL)` is TRUE exactly
  where `a > 1`. So is a REAL constant against an INTEGER column that falls between two
  INTEGERs (section 7).
- **`IS` between rows has nowhere to stand.** The dialect has no `x IS y`: `IS` takes
  `NULL`, `TRUE` or `FALSE` alone (`docs/sqlparse.md`, "Not supported"). It is left for
  later with the general `IS` (assumption 6).

In short:

1. **The grammar**: `(e1, e2, ...)` is a node of the tree, `ExprKind::Row`, wherever an
   expression stands; an assignment takes `(a, b, ...) = expr` (section 3).
2. **The layer says where a row may stand**: as an operand of one of the six comparisons,
   of `BETWEEN`, of `IN` and of a quantified comparison, and as an element of the list of
   an `IN` whose operand is a row. Anywhere else it is `Invalid` (section 5).
3. **The values** are the SQL standard's, as SQLite and PostgreSQL have them: `=` and `<>`
   pair by pair, the four others by the first pair that is not equal (section 4).
4. **`=` and `<>` of two rows are bound to the `AND` and the `OR` of their pairs**, so
   that an index, a join's lookup and a conjunct's place serve each pair as they serve a
   comparison written out (section 5, assumption 7).
5. **Everything else is one new variant of `Bound`**, `Bound::Row`, holding a box: the four
   ordering comparisons, `IN` of a list, `IN` of a subquery, the quantified comparisons,
   and one column of a subquery that gives a row (sections 5 and 11).
6. **A subquery where a row stands** gives one row, NULLs for no row, and a second row is
   an error (assumption 1). It is run once for a row of the query around it, however many
   of its columns are read (section 6).
7. **Three things read through an index**: a row compared with constants by `<`, `<=`, `>`
   or `>=`, one bound of several columns; an `IN` of a list of constant rows, points of
   several columns; an `IN` of an uncorrelated subquery, the same by the rule of the set
   (section 7).
8. **No new error variant, no new constant, nothing in `tables`.** A statement with no row
   value is parsed, planned and run as today; its plan's `Debug` form is as today.
9. **The script tests go in the folders that are there** (assumption 2).

Eight build steps: the grammar; rows compared; subqueries of several columns; `SET`; row
bounds; row points and sets; the stack and the deliberate breaks; the guide and the
tidy-up. No step has a gate for you, but three stop and report if a stack measurement that
passes today fails (steps 1, 2 and 7).

Sixteen things are easy to miss:

- **`(a, b) < (3, 4)` is NULL for the row (3, NULL)**, and TRUE for (1, NULL): the first
  pair that is not equal decides, and a NULL pair before it makes the answer NULL.
- **`(a, b) = (1, 2)` is FALSE for (2, NULL)**, not NULL: one pair that is FALSE decides.
- **`(a, b) NOT IN (...)` keeps a row only where every row of the list or the subquery
  differs from it in a pair where neither is NULL.**
- **A row value is not a value**: `SELECT (a, b) FROM t`, `ORDER BY (a, b)`, `(a, b) IS
  NULL`, `f((a, b))` and `(a, b) + 1` are `Invalid`, as they are `row value misused` in
  SQLite.
- **`(a)` is `a`**: parentheses around one expression are parentheses, and `(a, b) = (1)`
  is a row compared with one value, `Invalid`.
- **Both sides are counted**: `(a, b) = (1, 2, 3)` is `Invalid`, and so is a subquery of
  three columns against a row of two.
- **`(a, b) = (SELECT x, y ...)` over two rows is an error**, where SQLite takes the first
  (assumption 1).
- **A row with one side a subquery needs the other written as a row**: `(SELECT a, b ...)
  = (SELECT x, y ...)` is the refusal of today, `a subquery of more than one column where a
  value stands` (assumption 5).
- **A plan shows `(a, b) = (1, 2)` as an `AND` of two comparisons**: the `Debug` form does
  not say a row was written.
- **`(a, b) BETWEEN (1, 2) AND (3, 4)` evaluates `a` and `b` twice**, once for each bound
  (assumption 8).
- **A collation is a pair's**: in `(a, b) = (c COLLATE nocase, d)` it compares the first
  pair alone. `(a, b) = (c, d) COLLATE nocase` is a `COLLATE` of a row, `Invalid`.
- **Keyset paging reads in the index's order only with an `ORDER BY` of the index's
  columns and a `LIMIT`**, as any read in an index's order does.
- **`(a, b) < (?, ?)` reads through the index and stays in the filter**; `(a, b) > (?, ?)`
  leaves it.
- **`(b, a) > (2, 1)` reads no index on `(a, b)`**: the comparison's order is not the
  index's.
- **`SET (a, b) = (b, a)` swaps**: each value is evaluated against the row as read.
- **`SET (a, a) = (1, 2)` is `DuplicateColumn`**, where SQLite takes the last
  (assumption 19).

## 1. Terms

- **A row value**: `(e1, e2, ...)`, two expressions or more. **Its elements**: the
  expressions. **Its length**: how many. **A pair**: the elements at one position of two
  rows compared.
- **A row form**: a comparison, a `BETWEEN`, an `IN` or a quantified comparison one of
  whose operands is written as a row value.
- **A row subquery**: `(SELECT ...)` standing where a row value does: across a comparison
  from a row value, or as the value of an assignment to several columns. It gives one row.
- **A complete row**: one with no NULL element. **A partial row**: one that holds a NULL.
- **A row bound**: what a row compared with constants by `<`, `<=`, `>` or `>=` gives an
  index. **Its key**: the constants it reads from or to.
- **Row points**: what an `IN` of rows gives an index: keys of several columns.
- **A subquery**, **correlated**, **uncorrelated**, **a capture**, **a run**, **a set**,
  **a made read**, **a read opens**, **the reference**: as in
  `docs/sql-subqueries-plan.md`, section 1. **A usable conjunct**, **a template**, **the
  walk**, **a cut**: as in `docs/index-picking-plan.md`, sections 3 to 5, and the joins
  plan's section 9. **Decided**, **the edges**: as in `docs/sql-quantified-plan.md`,
  section 1.

## 2. What changes, and what does not

Changes:

- `sqlparse`: a variant of `ExprKind`; `Assignment` holds a list of columns; the `(` arm of
  `parse_prefix` hands a comma on; `parse_assignment`; `docs/sqlparse.md`.
- The walk for unsupported forms knows where a row may stand, checks the lengths that are
  written, and goes into a row's elements.
- The binder binds the row forms: two to forms that are there, the rest to a new variant,
  `Bound::Row`.
- The evaluator gains the variant's five forms, and `Subqueries` its calls.
  `exec/subquery.rs` gains a row subquery's row, and the rows an uncorrelated `IN` or
  quantified comparison keeps.
- `plan/index.rs`: a usable conjunct of several columns, in the walk, the shape, the ranges
  and a made read. `plan/choose.rs` gains lines of shares.
- `plan/write.rs` takes an assignment to several columns.
- `params.rs`'s walk numbers the parameters of a row's elements.

Does not change:

- `sql::Error`, `NameError` and `ParameterError`: no new variant, so
  `.claude/rules/sqltest.md`'s "Adding a variant of `sql::Error`" does not apply.
- `prepare`, `create_plan` and `execute`; `ResultSet`.
- A statement with no row value: its tree (but `Assignment`'s field, renamed), its plan,
  its plan's `Debug` form, its rows and the numbers of its parameters. Every input with a
  comma between an expression's parentheses is a parse error today, and so is `SET (`.
- No keyword is added. The lexer and its tokens are untouched.
- A scalar subquery, `EXISTS`, `IN` and a quantified comparison of one value; a subquery
  in `FROM`; the scopes and the captures; `Set`, `Edges` and how they are read and weighed;
  `SEARCH`, `SET_VALUES`, `MAX_RANGES` and every other number.
- `plan/order.rs`: a row bound's read is held in the index's order by the rules that are
  there (section 7).
- `Node::Update` and its `Debug` form; `exec.rs`'s write.
- `tables`, `collections`, the merge, the log and every stored byte. The script format, and
  `folders!` in `src/sqltest.rs`.

## 3. The grammar

```
expr       := ... | "(" expr "," expr { "," expr } ")"
assignment := name "=" expr
            | "(" name { "," name } ")" "=" expr
```

**A row value.** In `parse_prefix`, at `(` not followed by `SELECT`, after the first
expression is parsed: a `)` closes parentheses, as today; a `,` starts a row value.

- **The tree**:

  ```rust
  /// `(e1, e2, ...)`: a row value, two elements or more, in source order.
  Row(Vec<Expr>),
  ```

- **Its span** runs from `(` to `)`. Parentheses around it make no node and widen its span:
  `((1, 2))` is the row.
- **Two or more**: `(1)` is `1`, as today; `()` and `(1,)` are ``expected an expression,
  found `)` ``.
- **Where it stands**: wherever an expression does. The parser does not check what a row
  is an operand of, nor the lengths of two rows: `SELECT (a, b) FROM t` and `(a, b) = (1,
  2, 3)` parse, as they do in SQLite, and the layer refuses them (assumption 3).
- **The forms need nothing more**: `(a, b) = (1, 2)` is a `Binary` of two rows; `(a, b)
  BETWEEN (1, 2) AND (3, 4)` a `Between`; `(a, b) IN ((1, 2), (3, 4))` an `InList` whose
  elements are rows; `(a, b) IN (SELECT ...)` an `InSubquery`, and `(a, b) IN ((SELECT
  ...))` the same, by `sole_subquery`; `(a, b) > ALL (SELECT ...)` a `Quantified`; `(a, b)
  = (SELECT ...)` a `Binary` of a row and a `Subquery`.
- **`Expr` stays 96 bytes**: the variant holds a `Vec`, as `Logical` does.
- **Plain parentheses cost what they cost today.** The arm stays as it is to the first
  expression's end, and a comma hands on with one plain `return self.parse_row(...)`, so
  that the arm's frame holds nothing more (`.claude/rules/sqlparse.md`, `parse_prefix`).
  `parse_row` takes a level of `MAX_EXPR_DEPTH` for the row (`descend`), as an argument
  list does, beside the level each element takes; so rows nested through their later
  elements, `(1, (1, (1, ...`, stop at 31 (assumption 24).
- **Its height** is one more than its tallest element's (`node_height`, the `(` blamed), as
  a function call's and an `IN` list's is.
- **Through `self.boxes`**: the first element comes boxed and is unboxed into the list, as
  an argument list's elements are.

**An assignment.**

```rust
pub struct Assignment {
    /// One name for `a = value`; the names of `(a, b, ...) = value`, in source order.
    /// `(a) = value` is `a = value`.
    pub columns: Vec<Ident>,
    pub value: Expr,
}
```

- **`(`** after `SET` or after a `,` of the list starts a list of names, through
  `parse_column_names`, then `=` and a whole expression, as today. A name takes no
  qualifier: `SET (t.a, b) = ...` is an error at the `.`.
- **The value is any expression**: the parser does not ask for a row value or a subquery
  after a list of names. `SET (a, b) = 1` parses, and the layer refuses it.
- **`render_statement`** in the parser's tests writes one column as today, so that no
  expectation of an `UPDATE` that parsed before is edited.

**What the parser does not check**, as for `IN`: where a row stands, the lengths, the
number of a subquery's columns, how many values an assignment's columns are given.

## 4. The values

Every form is built from the comparison of one pair, `l op r`, three-valued, as it is
anywhere (the expressions plan, section 5).

**Two rows compared.**

| | TRUE | FALSE | NULL |
| --- | --- | --- | --- |
| `=` | Every pair is equal | Some pair is not equal, neither of it NULL | Otherwise |
| `<>` | Some pair is not equal, neither of it NULL | Every pair is equal | Otherwise |

`<`, `<=`, `>` and `>=` go through the pairs from the left and stop at the first that is
not equal:

| The first pair that is not equal | `<`, `<=` | `>`, `>=` |
| --- | --- | --- |
| Holds a NULL | NULL | NULL |
| Its left is less | TRUE | FALSE |
| Its left is greater | FALSE | TRUE |
| There is none: every pair is equal | FALSE, TRUE | FALSE, TRUE |

So `(1, 2, NULL) < (1, 3, 0)` is TRUE, the third pair never looked at; `(1, NULL) < (1,
3)` is NULL; `(1, NULL) >= (3, 0)` is FALSE; `(NULL, 1) < (2, 0)` is NULL.

- **`BETWEEN`**: `x BETWEEN low AND high` is `x >= low AND x <= high`, and `NOT BETWEEN`
  its `NOT`, the three of them rows of one length.
- **`IN` of a list**: `x IN (r1, r2, ...)` is `x = r1 OR x = r2 OR ...`: TRUE if `x`
  equals a row, else NULL if one of those comparisons is NULL, else FALSE; FALSE for an
  empty list, whatever `x`. `NOT IN` is its `NOT`.
- **`IN` of a subquery**: the same over the subquery's rows; FALSE over no rows, and `NOT
  IN` TRUE.
- **A row subquery** gives its one row; a row of NULLs for no row, so that a comparison
  with it is NULL; and for a second row the error `a subquery of more than one row where a
  row value stands` (assumption 1).
- **A quantified comparison**: the quantified plan's section 4, its first table, with the
  row comparison above as the comparison. Over no rows `ANY` is FALSE and `ALL` TRUE,
  whatever `x`. `= ANY` is `IN` and `<> ALL` is `NOT IN`.

**The order of evaluation.** An error is raised only if the element that fails is
evaluated (the expressions plan's promise):

| The form | What is evaluated |
| --- | --- |
| Two rows compared | The pairs from the left, the left element then the right, until the answer is decided: `(1, f()) = (2, 1)` does not call `f` |
| `BETWEEN` | As its two comparisons: the operand's elements once for each bound reached |
| `IN` of a list | Nothing for an empty list. Else the operand's elements, each once, from the left; then each row of the list in turn, its elements from the left until a pair is not equal; it stops at the first row that is equal |
| `IN` of a subquery, a quantified comparison | The operand's elements, each once, then the subquery, which is run even where an element is NULL |
| A row subquery in a comparison | Run when its first element is reached, once for the row in hand |

SQLite compares two rows this way; of an `IN` list it evaluates every element (assumption
9).

Constants are folded when the plan is made, as for every form, and a form that holds a
subquery is never folded.

## 5. Binding

**Where a row may stand.** The walk for unsupported forms (`check_supported`) decides, by
the tree alone, in the order written, before a name is looked up:

| The node | A row value may be |
| --- | --- |
| `Binary`, one of the six comparisons | Either operand. If one is a row, the other is a row of that length or a `Subquery` |
| `Between` | The operand. Then the low and the high bound are rows of that length |
| `InList` | The operand. Then every element is a row of that length |
| `InSubquery`, `Quantified` | The operand |
| Anything else | Nowhere |

A form whose operand is not a row takes no row: `1 IN ((1, 2), 3)` and `a BETWEEN (1, 2)
AND 3` are refused at the row.

**The refusals**, all `Invalid`, the first three the walk's:

| What | Where | For |
| --- | --- | --- |
| `a row value where one value stands` | The row | A select item, a sort key, a key of a `GROUP BY`, an argument, an operand of arithmetic, of `NOT`, `IS`, `LIKE`, `COLLATE` or `CAST`, an element of a row, a value of `VALUES`, a `LIMIT`, an assignment to one column, and a row in a form whose operand is one value |
| `a row value compared with one value` | The one value | The other operand of a comparison, a bound of a `BETWEEN` or an element of an `IN` list that is neither a row nor, in a comparison, a subquery |
| `row values of different lengths` | The row that differs from the first | A comparison's right operand, a bound, an element of a list |
| `a subquery of a different number of columns than the row value` | The form | A row subquery, an `IN`'s and a quantified comparison's, once it is planned: the binder's |

A scalar operand against a subquery of several columns keeps today's two refusals (`a
subquery of more than one column after IN`, `... after ANY or ALL`), and a subquery of
several columns anywhere else `a subquery of more than one column where a value stands`.

**The walk goes into the elements**: for a row form it pushes each row's elements, the
left operand's first, then the right's or the list's in order, then the subquery; never
the row itself. So a form inside an element is refused as inside any operand, an aggregate
in an element is placed as in any operand (`HAVING (count(*), max(a)) > (1, 2)` runs), and
a row that the walk does meet stands where no row may.

**In a `LIMIT` or an `OFFSET`** a row subquery, and a row form that holds a subquery, is
`Unsupported`, `a subquery in LIMIT or OFFSET`, as every subquery is there: the walk's test
for it takes a comparison of a row and a subquery too.

**One side written as a row.** A comparison is a row form if an operand of it is an
`ExprKind::Row`. `(SELECT a, b ...) = (SELECT x, y ...)`, where neither is, is a
comparison of two scalar subqueries, refused as today (assumption 5).

**Binding a row form.**

- **The order**: the left operand's elements from the left; then the right operand's, or
  each row of the list, or the subquery planned. Each pair's comparison is settled as soon
  as its right element is bound.
- **A pair is compared as `l op r` would be** alone: the types by the rule of the operator,
  an INTEGER against a REAL as numbers, TEXT by the collation rule of the two elements. Two
  types that do not compare are `Type`, with the operator's own text (`` `<` takes two
  values of one type ``; `IN`'s and `BETWEEN`'s for those), `found` the pair's two types,
  at the whole form (assumption 10).
- **A subquery's column** is the pair's right element as the subqueries plan's `compared`
  has it: its select item's type, and the collation a sort key of the item would take.
- **Its type** is BOOLEAN. A row has no type, and the binder has no `Typed` for one.

**What each is bound to.**

| Written | Bound to |
| --- | --- |
| `(l1, l2) = (r1, r2)` | `Bound::Logical`, `AND` of `l1 = r1` and `l2 = r2`, each a `Bound::Compare` |
| `(l1, l2) <> (r1, r2)` | `Bound::Logical`, `OR` of `l1 <> r1` and `l2 <> r2` |
| `(l1, l2) op (r1, r2)`, `op` one of `<`, `<=`, `>`, `>=` | `RowForm::Compare` |
| `x BETWEEN low AND high` | The `AND` of `x >= low` and `x <= high`, two `RowForm::Compare`, `x`'s elements bound once and copied; `NOT BETWEEN` a `Bound::Not` of it |
| `x [NOT] IN (r1, r2, ...)` | `RowForm::In` |
| `x [NOT] IN (subquery)`, `x = ANY`, `x <> ALL` | `RowForm::InSubquery` |
| `x op ANY`, `x op ALL`, the other ten | `RowForm::Quantified` |
| `(SELECT ...)` across a comparison from a row | A row of `RowForm::Element`s, one for each column, and then as two rows |

- **`=` and `<>` are the `AND` and the `OR` they mean**, by section 4's first table, pair
  for pair and stop for stop. So each pair is a conjunct the picker, a join's lookup and
  `join::places` know: `(a, b) = (1, 2)` reads an index on `(a, b)` at one point, and `ON
  (o.customer, o.region) = (c.id, c.region)` is two joining conjuncts (assumption 7).
- **An `AND` takes its pairs in.** A row `=`, or a row `BETWEEN` not negated, written as
  an operand of an `AND` is bound and its conjuncts put in that `AND`'s list in its place,
  so that the rule the picker rests on holds of a bound `WHERE` as of a parsed one: no
  conjunct is an `AND` (`plan/index.rs`, `conjuncts`). A row `<>` under an `OR` likewise.
  By the tree alone: one named through an alias is copied in as it is, an `AND` in the
  filter.
- **A row of one subquery's columns** makes `(a, b) = (SELECT x, y ...)` the `AND` of `a =
  its first column` and `b = its second`, and `(a, b) < (SELECT ...)` a `RowForm::Compare`
  of two lists. Nothing else knows a row subquery but section 6's run.
- **Names and captures** are an operand's and a subquery's: `Bound::operands` gives a row
  form's elements, `Bound::captures` its subquery's captures, so that a conjunct that holds
  one is placed at its tables.

## 6. How one runs

**Two rows compared**: `=` and `<>` as the `AND` and the `OR` run today. `RowForm::Compare`
is section 4's second table: a loop over the pairs that stops at the first that is not
equal.

**`IN` of a list**: section 4's order. The operand's values are held for the list's rows.

**A row subquery.** One run gives its row, all its columns:

- **Uncorrelated**: run at most once a statement, when an element is first reached, and
  the row kept by the subquery's number (`Kept::Row`).
- **Correlated**: run when an element is reached, and the row kept with the captured
  values it was run for; another element reached with the same captured values takes it
  from there. One row is kept, the last. So `SET (a, b) = (SELECT x, y FROM s WHERE s.id =
  t.id)` runs the subquery once for each row of `t`, not once for each column (assumption
  12).
- **Two rows at most are read**: the second is the error, at the subquery.

**`IN` of a subquery, uncorrelated**: the subquery is run when the form is first evaluated,
or when a read made from it opens (section 7); every row is read, once a statement, and
kept by the subquery's number:

```rust
/// The rows an uncorrelated subquery of several columns gave, for `IN` and for a
/// quantified comparison.
struct RowSet {
    /// The rows with no NULL, each once, sorted element by element: each element in its
    /// own type's order, TEXT by its pair's collation.
    complete: Vec<Vec<Value>>,
    /// The rows that hold a NULL, each once.
    partial: Vec<Vec<Value>>,
}
```

| The operand `x` | `x IN (the rows)` |
| --- | --- |
| Any, and there is no row | FALSE |
| Complete | TRUE if it is found among the complete rows, by a search. Else NULL if a partial row equals it wherever the row is not NULL. Else FALSE |
| Partial | NULL if a row, complete or partial, equals it wherever neither is NULL. Else FALSE |

A partial operand is compared with every row, and a complete one with every partial row:
neither can be searched for. Against the rows (1, 2) and (3, NULL), SQLite gives (1, 2)
TRUE, (5, 6) FALSE, (3, 6) NULL, (1, NULL) NULL, (5, NULL) FALSE and (NULL, 2) NULL, as
the table does.

**`IN` of a subquery, correlated**: run each time, nothing kept; it stops at the first row
equal to the operand, and remembers whether a comparison was NULL.

**A quantified comparison, uncorrelated** (the ten that are not `IN`): the same `RowSet`,
kept the same way. Its answer is the quantified plan's first table over the rows, reached
by fewer comparisons where nothing is NULL:

| The operand | Compared with |
| --- | --- |
| Complete | The first and the last complete rows, by that plan's "From the edges" (two comparisons at most); then each partial row, until one decides |
| Partial | Every row, until one decides |

A complete operand against complete rows is a total order, which is all "From the edges"
rests on. A partial row has a comparison of its own: TRUE, FALSE or NULL by where its NULL
stands. The rows are kept whole, not their ends alone: a partial operand needs every row
(`(NULL, 1) <> ANY` over (1, 1), (1, 2) and (2, 1) is TRUE by the middle row alone)
(assumption 13).

**A quantified comparison, correlated**: folded by a run that stops when decided, as for
one value.

**The ways give one answer**: the search and the ends are shorter ways to the fold's
result. Section 13's tests hold one against the other.

**In a write**, as any subquery (the subqueries plan, section 12): every run is over
before the first row is written.

## 7. Reading through an index

**`(a, b) = (...)`** is its pairs: each is a comparison of today, read as one is: a point
from a constant, a lookup from an outer column, a made read from a captured value. Nothing
is added. A pair whose value is a row subquery's column is not usable, and stays in the
filter.

**A row bound, new.** A usable conjunct: `(c1, ..., cn) op (k1, ..., kn)`, `op` one of
`<`, `<=`, `>` and `>=`, every `c` a bare column of the table, every `k` a constant, on
either side (`(1, 2) < (a, b)` is `(a, b) > (1, 2)`). A parameter is a constant.

- **Its key** is the constants from the left, each cut to its column's type, for as long
  as the pair is in the order the column's index keeps (`in_order`) and its cut is a value
  of the column's type (`Cut::At`). The key ends early:

  | The pair after the key's last | The bound |
  | --- | --- |
  | None: every pair is in the key | From or to the key: excluded for `>` and `<`, included for `>=` and `<=` |
  | Its constant is NULL | After, or before, every entry that starts with the key: `(a, b) >= (1, NULL)` is TRUE where `a > 1` |
  | Its constant falls between two values of the column's type | The key and the bound `c op k` gives there by the cut: `(a, b) > (1, 2.5)`, `b` an INTEGER, is from the key (1, 3), included |
  | It is not in the column's order | The key so far, included: a wider range, and the conjunct stays in the filter |
  | The first constant is NULL | The conjunct is TRUE for no row: the read reads nothing |
  | The first pair is not in its column's order | No key: the conjunct is not usable |

- **The walk takes it** at the index's column that is the row's first, where that column
  has no points, with the index's following columns as far as they are the row's
  following columns, in order. A key longer than that run is cut to it and included.
- **Among bounds on that column** the tightest lower and the tightest upper are kept, a row
  bound and a bound of one value compared as places in the index's order; then the walk
  stops, as after any bound.
- **`>` and `>=` leave the filter** where the key was cut by nothing but a NULL or a cut:
  every entry at or after the place makes the comparison TRUE, and no other row does. NULL
  sorts first, so an entry after the key differs from it first in a column where it is
  greater and not NULL.
- **`<` and `<=` stay in the filter**: the range to the key holds every entry equal to the
  key's first columns with a NULL in the next, for which the comparison is NULL. With no
  lower bound the range starts after the NULLs of the first column, as today (assumption
  16).
- **A row `BETWEEN`** is its two conjuncts: a lower bound that leaves and an upper bound
  that stays.
- **In the rank** it is a bound: no point, the `range` of today.
- **It holds no column to one point**, so `plan/order.rs`'s `held` sees every column of
  the index open: `WHERE (a, b) > (?, ?) ORDER BY a, b LIMIT n` on an index on `(a, b)` is
  read `InIndexOrder`, and `WHERE (a, b) < (?, ?) ORDER BY a DESC, b DESC LIMIT n`
  `InReverseOrder`, by the rules that are there.
- **After points**: `tenant = ? AND (placed, id) > (?, ?)` on `(tenant, placed, id)` is
  one range inside the tenant's entries.
- **In a write's `WHERE`** and **at a join's first table or a held one** it is picked as in
  a query's.

**Row points, new.** A usable conjunct: `(c1, ..., cn) IN (r1, r2, ...)`, not negated,
every `c` a bare column of the table and no column twice, every element of every row a
constant, every pair in its column's order.

- **A row of the list that holds a NULL, or a constant that is no value of its column's
  type, equals no row**: it is left out.
- **The walk takes it** at an index's column that is one of the row's columns, where it is
  the first conjunct written that gives that column points, with the index's following
  columns as far as they are the row's columns too. Its points are the list's rows cut to
  those columns, in the index's order, each once: one range each. They multiply with the
  points before them, not with one another: `(a, b) IN ((1, 2), (3, 4))` is two ranges, not
  four.
- **It leaves the filter** where every column of the row was taken; else it stays.
- **In the rank** its columns count as columns with points; a unique index with points on
  every column is `unique_whole` as today; where the list is one row its columns are
  `fixed`.
- **The 64** counts its rows.

**A row set, new.** `(c1, ..., cn) IN (subquery)`, not negated and uncorrelated (`= ANY`
too), with the same columns and orders: a template, as an `IN`'s set is. When the read
opens the subquery is run if it has not been, and the complete rows of its `RowSet` are
row points on the columns the walk gives it, read where `n * SEARCH` is below the table's
length (the rule of the set), `n` the ranges in all. It stays in the filter, is not counted
in the 64, counts in the rank as a set does, and ends the walk. It is a made read: `Sorted`
under a tail and a grouping, never in the index's order.

**Not usable**, and so in the filter: a row form with an element that is not a bare column
of the table; a row bound or row points with a value that is not a constant (an outer
column, a captured value, a subquery's); a correlated `IN`; `NOT IN`; the ten quantified
comparisons; `(b, a) > (...)` on an index on `(a, b)`.

**What holds the shapes.** `Usable`, `Gives`' four variants, `Limit` and `Template`'s
forms keep their `Debug` forms, since a made read's plan shows them. A row bound and row
points are new variants beside them; the walk, the shape of a lookup and the ranges take a
step of several columns. The exact shapes are the build's.

## 8. The estimate

| The conjunct | The share kept |
| --- | --- |
| A pair of a row `=` | As the comparison it is |
| A row compared by `<`, `<=`, `>` or `>=` whose first pair is a column and a value | 1/4, as a comparison with a value. A row `BETWEEN` is two of them, 1/16, as a `BETWEEN` is |
| A row `IN` of a list whose first element is a column | As an `IN` of as many values on that column: the rows over `values(c)`, at most 1 |
| A row `IN` of a subquery whose first element is a column | As `c IN (subquery)`: `SET_VALUES / values(c)`, at most 1 |
| Any other row form | 1/2: "anything else" |

A row set read costs what a set's does, by its first column. No number is new, and none is
measured (assumption 18).

## 9. The promise, the reference and the oracle

**The reference** of a statement is the subqueries plan's (section 13). A row form in it is
section 4's tables, folded pair by pair and row by row: it knows nothing of an `AND` of
pairs, a `RowSet`, a kept row or a key.

**The promise** is that plan's, with its one exception, met again: a read made from a row
set runs the subquery when the read opens, where the reference runs it when a row first
reaches its conjunct.

It holds otherwise because a row `=` is the `AND` it is bound to; because the range of a
lower row bound holds exactly the rows the comparison is TRUE for; because an upper row
bound, a row set and row points not taken whole stay in the filter; and because row points
taken whole are the rows that equal a row of the list.

## 10. The stack

- **`ExprKind`** gains a variant, and the `(` arm of `parse_prefix` a branch. The margin on
  448 KiB is about 7 KB of 427 (`.claude/rules/sqlparse.md`, "The margin in bytes"), and
  the quantified plan's step 1 met it. Step 1 runs `deepest_inputs_fit_on_a_1_mib_stack`
  on 448 KiB, 10 runs of 10, with the row shapes added: rows nested as deep as the parser
  takes them, through the first element and through the last; a row of the tallest
  elements; a row comparison in each of the 17 wrappers.
- **`Bound`** gains one variant of one box, so that the derived `Debug`, `Clone` and
  `PartialEq` hold one slot more for it, and `Bound` stays 64 bytes. `RowForm`'s own
  derived traits are on the stack once for each row form, between the element above and
  the elements below, as a call's list is.
- **The binder** binds a row form in a function of its own, not inlined, with a loop over
  the elements: `bind`, the form's function and `bind` again for a level of rows.
- **Rows nest** through a subquery in an element, 16 deep, and through a comparison in an
  element (`((a, b) = (1, 2), c) = (TRUE, 3)`), which is two levels of height each.
- **A row `BETWEEN`** copies its operand's elements: a bound tree twice as wide there, not
  taller.

Step 7 runs `depth` on 448 and 416 KiB against what passes there today: every shape but
the alias of the tallest item named in the tallest `ON`, which overflows on 448 KiB and
which you kept as it stands.

**If a shape that passes today fails**, the step stops and reports what overflows before
anything is changed to fit. The remedies, in the order I would try them: the new branch's
work moved out of the frame that grew; then, in `sqlparse`, the row taking a second level
with `descend`. Not a larger stack, and not a lower `MAX_EXPR_HEIGHT` without your word.

## 11. The plan and the executor

**`expr.rs`**: one variant, `Row(Box<RowForm>)`, and:

```rust
/// A form over row values that is not an `AND` or an `OR` of its pairs.
pub(super) enum RowForm {
    /// `(l1, ...) op (r1, ...)`, `op` one of `<`, `<=`, `>` and `>=`; `by` for each pair.
    Compare { op: CompareOp, left: Vec<Bound>, right: Vec<Bound>, by: Vec<By>, span: Span },
    /// `(x1, ...) [NOT] IN ((e11, ...), ...)`, each element with how its pair compares.
    In { operand: Vec<Bound>, list: Vec<Vec<(Bound, By)>>, negated: bool, span: Span },
    /// `(x1, ...) [NOT] IN (subquery)`; `= ANY`, and `<> ALL` negated.
    InSubquery { operand: Vec<Bound>, subquery: Box<Subquery>, by: Vec<By>, negated: bool,
        span: Span },
    /// `(x1, ...) op ANY (subquery)` or `ALL`, never `= ANY` or `<> ALL`.
    Quantified { operand: Vec<Bound>, op: CompareOp, all: bool, subquery: Box<Subquery>,
        by: Vec<By>, span: Span },
    /// This column of a row subquery's one row: NULL for no row.
    Element { subquery: Box<Subquery>, column: usize },
}
```

Its arms in `captures`, `operands` and `bind.rs`'s `foldable` (`Compare` and `In` fold
where every element is a constant).

**`expr/bind.rs`**: the walk's rules of section 5; `compare`, `between`, `in_list`,
`in_subquery` and `quantified` each hand a row form on, by its operand's node, to a
function of its own; `logical` takes a row form's conjuncts in; `compared`'s check of the
column count and its `by`, for several columns.

**`expr/eval.rs`**: `RowSet`; the variant's arm in `eval`, one call; in `Subqueries`, a row
subquery's row, an uncorrelated one's `RowSet`, and the `IN` and the quantified comparison
of a row. What compares travels as one value, as `How` does: clippy allows seven
arguments.

**`exec/subquery.rs`**: `Kept::Row` and `Kept::RowSet`; the row kept with its captured
values; the runs of section 6.

**`plan/index.rs`**: section 7. **`plan/choose.rs`**: section 8's lines.

**`plan/write.rs`**: an assignment to several columns gives `set` one entry for each
column, in the order written: its value a row's element, or a `RowForm::Element`. Its
refusals, `Invalid`, at the value:

| What | For |
| --- | --- |
| `several columns assigned one value` | A value that is neither a row value nor a subquery: the walk's |
| `columns assigned a row value of a different length` | The walk's |
| `columns assigned a subquery of a different number of columns` | Once it is planned |

A column named twice, in one list or across assignments, is `DuplicateColumn` at the
second, as today (assumption 19). Each column's value is checked by `check_stored`, at its
element, or at the subquery.

**`params.rs`**: the walk's arm for a row, and an assignment's value as today.

What is fixed: no variant of `sql::Error`; a plan with no row value has the `Debug` form of
today; `Bound` stays 64 bytes; `Node::Update` is untouched; a row `=` is an `AND` in a
plan.

**Errors.** No new variant:

| Error | From |
| --- | --- |
| `ParseError` | ``expected an expression`` after a row's comma; the depth limits' two texts; an assignment's list of names |
| `Invalid` | Section 5's four texts; this section's three |
| `Type` | A pair's, with its operator's text, at the form; `check_stored`'s |
| `Evaluation` | `a subquery of more than one row where a row value stands`, at the subquery |
| `Name` | `DuplicateColumn` |

**Built for a rewrite to come** (the subqueries plan, section 15): nothing here goes
against its six points. A row form's subquery is bound before a read is chosen, reads the
query around it through its captures alone, and is run in `exec/subquery.rs` alone.

## 12. The source

| File | Change |
| --- | --- |
| `sqlparse/src/ast.rs` | `ExprKind::Row`; `Assignment.columns` |
| `sqlparse/src/parser.rs` | The comma in `parse_prefix`'s `(` arm, `parse_row`; `parse_assignment` |
| `sqlparse/tests/parse.rs` | `render`'s row, `render_statement`'s assignment; the cases of section 13; the stack test's shapes |
| `src/sql/expr.rs` | `Bound::Row`, `RowForm`; `captures`, `operands` |
| `src/sql/expr/bind.rs` | The walk; the row forms' functions; `logical`; `foldable` |
| `src/sql/expr/eval.rs` | `RowSet`; the forms; `Subqueries`' calls |
| `src/sql/exec/subquery.rs` | What is kept; the runs |
| `src/sql/plan/index.rs` | A usable conjunct of several columns: `usable_at`, `template`, `walk`, `shape`, `ranges`, `ranges_for`, the rank and `fixed` |
| `src/sql/plan/choose.rs` | The shares |
| `src/sql/plan/write.rs` | An assignment to several columns |
| `src/sql/params.rs` | The walk's arm |
| `src/sql.rs`, `src/sql/expr.rs` | The modules' documentation |

Nothing in `sqlparse/src/lexer.rs`, `tables`, `collections`, `magoi`, `src/sql/names.rs`,
`plan.rs`, `plan/query.rs`, `plan/join.rs`, `plan/order.rs`, `plan/group.rs`, `exec.rs`,
`exec/join.rs`, `src/sqltest.rs`, the merge or the stored formats, unless a step's report
says why.

## 13. Tests

**The parser** (`sqlparse/tests/parse.rs`), by tree shape and by message and span:

- A row of two, of three and of many; its span; parentheses around a row; `(a)` a column;
  a row as each operand of each of the six comparisons, of `BETWEEN`, `IN` and a quantified
  comparison; a list of rows; `IN ((SELECT ...))` an `InSubquery` still; a row in a select
  item, an argument and a sort key, which parse.
- The precedences: a row is a prefix expression, so `(a, b) = (1, 2) AND c`, `NOT (a, b) =
  (1, 2)` and `(a, b) < (1, 2) = TRUE` group as the same forms of one value do.
- The errors: `()`, `(1,)`, `(1, 2`, `(,1)`.
- An assignment: `(a, b) = (1, 2)`, `(a, b) = (SELECT ...)`, `(a) = 1` the tree of `a =
  1`, `(a, b) = 1` parsed, several assignments of both kinds; the errors `SET () = 1`,
  `SET (t.a, b) = ...`, `SET (a, b) 1`, `SET ("a", 'b') = ...`.
- The limits: rows nested to the depth limit and one past it, through the first element
  and the last; a row of an element at the height limit; the same in the limits tests of
  the schema statements, the data statements and the held queries; its deepest forms in
  `deepest_inputs_fit_on_a_1_mib_stack`.

**The layer** (`src/sql/tests/`), two new topics and the topics that are there:

- **`rows`**, new: each of the six comparisons by hand over section 4's cases (decided at
  each position, a NULL before, at and after the pair that decides, every pair equal),
  rows of two and of three; `BETWEEN` and `NOT BETWEEN`; `IN` and `NOT IN` of a list, the
  empty list, a row with a NULL, an operand with one; each type, an INTEGER against a REAL
  in one pair, TEXT under `nocase` in one pair and `binary` in the next; the order of
  evaluation, by an element that fails behind a pair that decides; the plan of `(a, b) =
  (1, 2)` equal to that of `a = 1 AND b = 2`, by their `Debug` forms, alone and inside an
  `AND`; the refusals, their texts, spans and order; in each place an expression stands and
  in each write.
- **`rows`**, subqueries: a row subquery over no row, one and two; one run for a row
  however many columns are read (`exec::note`), an uncorrelated one run once a statement;
  `IN` and `NOT IN` of a subquery over section 6's table, uncorrelated and correlated; the
  ten quantified comparisons over complete and partial rows and operands, over no rows;
  each correlated form against the same statement with the outer values written in.
- **`rows`**, written out: for each form in a `WHERE`, the rows kept are those of the same
  statement written with `AND`, `OR` and `EXISTS`.
- **`row_picking`**, new: a row bound's range from the plan's `Debug` form, for each
  operator and each row of section 7's table; the rows read (`exec::note`); `>` out of the
  filter and `<` in it, with an entry that is NULL after the key's first columns; points
  before it; a bound of one value on the same column, tighter and looser; an index of fewer
  columns, of more, and of the columns in another order; keyset paging read `InIndexOrder`
  and `InReverseOrder`, page after page, against the sorted table; row points as ranges,
  two and not four; a list past 64; a row set's made read at the factors and budgets
  `sub_picking` runs; under a tail, a grouping, an `UPDATE` and a `DELETE`; at a join's
  first table and a held one.
- **`model`**: row comparisons, `BETWEEN` and `IN` of a list in its generator, its writer
  and its reference evaluator, which folds section 4's tables and stops where section 4
  says.
- **`oracle`**: row bounds and row points among its conjuncts, on the twins: the scan
  against `model`'s reference, each plan at every `Ids` and factor against the scan.
- **`sub_oracle`**: a row subquery, `IN` of a subquery and the quantified comparisons of
  rows in its generator, its writer and its reference, all three of its checks.
- **`sub_sqlite`**: the statements of section 17 that SQLite runs, with the rows SQLite
  3.50.4 gave: comparisons, `BETWEEN`, `IN` of a list and of a subquery, a row subquery of
  one row and of none, `SET` of each kind. The quantified ones against the same statement
  written with `EXISTS`.
- **`types`**: each form for every type of a pair. **`params`**: a parameter in an
  element, in a list's row and in a subquery, numbered by the text.
- **`join_picking`**, **`join_oracle`**: a row `=` across two tables as a lookup's
  conjuncts, each pair placed at its table. **`correlated`**: a row form's captures.
- **`update`**, **`sub_writes`**, **`write_model`**, **`write_oracle`**: an assignment to
  several columns from a row and from a subquery, its plan's `set`; **`halloween`**: `SET
  (a, b) = (b, a)` on two unique keys, and a row subquery that reads the target;
  **`atomic`**: a subquery of two rows at the last row changes nothing.
- **`depth`**: section 10's shapes, each in a write too.
- **`picking`**, **`ranges`**, **`sub_picking`**, **`quantified`**, **`subqueries`**: no
  expectation edited: the check that nothing else moved.

**The script files**, in the folders that are there (assumption 2):

| File | New | What goes in it |
| --- | --- | --- |
| `compare/rows.sqltest` | Yes | The six comparisons and `BETWEEN`; every case of NULL; each type, collations, an INTEGER against a REAL; in each clause |
| `logic/between-in.sqltest` | No | `IN` and `NOT IN` of a list of rows |
| `logic/null.sqltest` | No | The row forms' NULLs beside the forms of one value |
| `subqueries/rows.sqltest` | Yes | A row subquery; `IN` of one; the quantified comparisons; correlated; nested |
| `subqueries/writes.sqltest` | No | `SET` from a subquery that reads the target |
| `index/rows.sqltest` | Yes | Each row of section 7's table by its rows, against the same statement on a table with no index; keyset paging, page after page; row points; a row set |
| `joins/inner.sqltest` | No | A row `=` as an `ON` |
| `writes/update.sqltest` | No | An assignment to several columns |
| `params/params.sqltest` | No | A parameter in a row, on each side |
| `grammar/select.sqltest`, `grammar/statements.sqltest` | No | The forms that parse; the parse errors |
| `refused/query.sqltest`, `refused/writes.sqltest` | No | Section 5's and section 11's refusals, and their place in the order |

A case sorts its rows unless the order is what it is about.

**Deliberate breaks**, each made, seen to fail a named test, and put back (the file touched
after):

- `<` decided by the last pair alone; a NULL pair before the deciding one passed over; `<=`
  FALSE where every pair is equal; `<>` bound to an `AND`; a row `BETWEEN`'s high bound
  compared by `<`; the second pair compared by the first pair's collation.
- A partial row counted as "a NULL" in an `IN` (so that (5, 6) against (3, NULL) is NULL);
  a partial operand given NULL at once; an `ALL` over a partial row given no TRUE; the
  first and last complete rows used for a partial operand; `IN` over no rows given NULL
  for a NULL operand.
- A row subquery's second row passed over; its row kept across two different captured
  values; an uncorrelated one run for each row; a correlated one run for each column (by
  the runs counted).
- The walk not going into a row's elements (a `REGEXP` inside not refused); a row let
  through as a select item; `Bound::operands` leaving a row form's elements out, so that a
  conjunct is placed before its table; `params.rs`'s arm leaving a row out; a row `=` not
  taken into its `AND`, so that an index is not read.
- A row bound's `<` taken out of the filter; `>` read from the key included; a key not cut
  at a NULL; a key not cut where the index's columns end; `(b, a) > (...)` read on `(a,
  b)`; row points multiplied with one another; a partial row of a set read as a point;
  row points not taken whole taken out of the filter.
- An assignment's values given to the columns in the reverse order; a row assignment's
  subquery of two rows giving its first.
- In the parser: `(a)` made a row of one; a row not taking its level, so that the nesting
  test passes the limit; the span of a row taken from its first element.

## 14. Documentation

- **`docs/sqlparse.md`**: row values among the operands of "Expressions", with what the
  parser does not check; "Data statements", the assignment's line (line 91); "Departures
  from SQLite": `SET (a, b) = (1, 2)` out of its row, and rows for what departs here: no
  `IS` between rows, no `IN (VALUES ...)`, a row subquery's second row an error, two
  subqueries of several columns not compared, `SET (a, a)` refused, an `IN` list evaluated
  only as far as it decides. Its opening paragraph on what `db::sql` runs.
- **`.claude/rules/sqlparse.md`**: the Project paragraph; a convention for the row (the
  arm's one `return`, its level, its height, where it may stand being the layer's);
  `Assignment`; the sizes and the measurement of step 1.
- **`docs/client/sql.md`**: section 4: `UPDATE`'s assignment to several columns;
  "Subqueries": a row subquery, `IN` and the quantified comparisons of rows, what is kept
  and when each is run; "Reading through an index": a row bound with section 7's table,
  keyset paging written out, row points, a row set; section 5.2 and 5.3: section 4's
  tables, the pairs' types and collations; 5.6: the order of evaluation; section 9: row
  values out of what it does not do (line 1794), with what this plan leaves in their
  place; section 10: rules on a NULL in a row, on `NOT IN` of rows, and on paging by a row
  bound with an `ORDER BY` and a `LIMIT`. Every snippet run, as
  `.claude/rules/client-guide.md` says.
- **`docs/client/introduction.md`**, section 4, if its line on what SQL runs names the
  forms.
- **`docs/sqltest.md`**, section 10: the three new files in their folders' rows.
- **`.claude/rules/sql.md`**: this plan among its plans and its paths; the row forms,
  `RowForm`, what a row `=` is bound to, `RowSet`, the kept row, a usable conjunct of
  several columns; the new tests; "Adding a form of expression"; the stack's new
  measurement.
- **`.claude/rules/sqltest.md`**: the new files and the count of tests.
- **`.claude/rules/client-guide.md`**: row values in its row for `sql`.
- **`AGENTS.md`**: the plan in the line for `.claude/rules/sql.md`, and out of "Plans not
  built yet".
- **`docs/remaining_work.md`**: its opening, section 7's step 9, and what section 16
  leaves.

## 15. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo fmt`.
No step makes a commit.

1. **The grammar.** Section 3, in `sqlparse`, with its tests and `docs/sqlparse.md`. In
   `db`, only what the compiler asks for: the walk refuses a row as `Unsupported`, `a row
   value`, at the row, and `plan/write.rs` an assignment to several columns as
   `Unsupported`, `an assignment to several columns`, until steps 2 and 4; `params.rs`'s
   arm; the binder's arm to `refused`.
   - Tests: the parser's of section 13; `grammar/select.sqltest`,
     `grammar/statements.sqltest`. One case that pins today's error is rewritten: `UPDATE t
     SET (a, b) = (1, 2)` among the errors of `sqlparse/tests/parse.rs` (line 7120), which
     parses now.
   - Done when: the checks pass; no test that parsed a statement before was edited but for
     `Assignment`'s field, and no test of an error but that one; and
     `deepest_inputs_fit_on_a_1_mib_stack` passes on 448 KiB, 10
     runs of 10, with the new shapes. If it fails there, the step stops and reports what
     overflows (section 10).
2. **Rows compared.** Sections 4 and 5 for two rows written out: the walk's rules and
   refusals; `=` and `<>` bound to their pairs and taken into an `AND`; `Bound::Row`,
   `RowForm::Compare` and `In`; `BETWEEN`; the evaluator. Step 1's first refusal goes.
   - Tests: `rows`, its first part; `model`; `types`; `params`; `join_picking`;
     `compare/rows.sqltest`, `logic/`, `joins/inner.sqltest`, `params/params.sqltest`,
     `refused/query.sqltest`.
   - Done when: the checks pass; `Bound` is 64 bytes; no test of a plan's `Debug` form was
     edited; `(a, b) = (1, 2)` on an index on `(a, b)` reads one point; and `depth`, as it
     is, passes on 448 and 416 KiB as it does today. If a shape that passes today fails,
     the step stops and reports.
3. **Subqueries of several columns.** Section 6: `RowForm::Element`, `InSubquery` and
   `Quantified`; the kept row, the `RowSet`, the runs.
   - Tests: `rows`, its second and third parts; `correlated`; `sub_oracle`'s first and
     third checks; `sub_sqlite`; `subqueries/rows.sqltest`, `logic/null.sqltest`,
     `refused/query.sqltest`.
   - Done when: the checks pass, and three breaks of section 13's second line have each
     failed `sub_oracle`.
4. **`SET`.** Section 11's `plan/write.rs`. Step 1's second refusal goes.
   - Tests: `update`, `sub_writes`, `write_model`, `write_oracle`, `halloween`, `atomic`;
     `writes/update.sqltest`, `subqueries/writes.sqltest`, `refused/writes.sqltest`.
   - Done when: the checks pass; no test of an `UPDATE`'s plan was edited; and `UPDATE t
     SET (a, b) = (SELECT x, y FROM s WHERE s.id = t.id)` runs its subquery once for each
     row of `t`, by the runs counted.
5. **Row bounds.** Section 7's first form, and its share.
   - Tests: `row_picking`, its bounds and its paging; `oracle`; `index/rows.sqltest`.
   - Done when: the checks pass; `SELECT * FROM t WHERE (a, b) > (?, ?) ORDER BY a, b LIMIT
     10` on an index on `(a, b)` shows one range from the key, excluded, `InIndexOrder`
     and no filter, and its test, run at the factor 0 through `run_with` so that the read
     in the index's order is not given up, counts ten rows read by id and none walked; the
     same with
     `<` and `DESC` shows `InReverseOrder` and the conjunct in the filter; and every plan
     `picking`, `ranges`, `oracle`, `join_picking` and `sub_picking` made before is as
     before.
6. **Row points and row sets.** Section 7's two other forms, and their shares.
   - Tests: `row_picking`, the rest; `oracle`; `sub_oracle`'s second check;
     `index/rows.sqltest`.
   - Done when: the checks pass; `(a, b) IN ((1, 2), (3, 4))` on an index on `(a, b)`
     shows two ranges and no filter; `(a, b) IN (SELECT x, y FROM s)` a made read whose
     conjunct is in the filter; and every plan made before is as before.
7. **The stack and the deliberate breaks.** `depth`; every break of section 13 not yet
   made.
   - Done when: the checks pass; `depth` passes on the 1 MiB it runs on; measured on 448
     and 416 KiB, 10 runs of 10, every shape that passes there today passes, the new ones
     too; and every break has been made and put back. If a shape that passes today fails,
     the step stops and reports what overflows before anything is changed to fit.
8. **The guide and the tidy-up.** Section 14, the guide's snippets run,
   `docs/remaining_work.md`.

No step measures a speed: the plan adds no number, a row bound's read is a range's, and a
row set's a set's, which the subqueries plan's step 7 timed.

## 16. Later, and not part of this plan

- **`IS` and `IS NOT` between rows**, which SQLite runs and which is never NULL: with a
  general `x IS y`. **`(a, b) IS NULL`**, the standard's.
- **`IN (VALUES (1, 2), (3, 4))`**: `VALUES` as a query (`docs/remaining_work.md`, section
  7, "Outside the order").
- **Two subqueries of several columns compared**, and one as the operand of an `IN`:
  SQLite runs both.
- **A row subquery's first row taken**, as SQLite does.
- **A row bound or row points from a value known later**: an outer column (a lookup by a
  row bound), a captured value, a scalar subquery, a row subquery (`(a, b) = (SELECT x, y
  ...)` as a point).
- **An upper row bound out of the filter**: where its columns after the first are NOT
  NULL, or as a range for each column.
- **A row bound on an index whose columns are in another order**, and one over columns of
  two directions.
- **A quantified comparison of rows as a bound**, and its rows kept as two ends and the
  partial rows where no operand is partial.
- **A row `BETWEEN` whose operand is evaluated once.**
- **A row as a value**: a select item, a sort key, a key, an argument.
- **A correlated subquery's result kept by its captured values**, more than the last: the
  subqueries plan's section 20, for every form.

## 17. What I checked

**Read:** `AGENTS.md`; `docs/remaining_work.md`, its opening and section 7's steps 8 and
9; `docs/sql-quantified-plan.md`, whole but its Implementation notes past step 1;
`.claude/rules/sql.md`, `sqlparse.md`, `sqltest.md` and `client-guide.md`;
`docs/sqlparse.md` from "Expressions" to its end, and the lines that name `SET (a, b)`; in
`sqlparse/src/`, `ast.rs`'s list of types and `Update` and `Assignment`, `parser.rs` to
`Boxes` and from `parse_expr` to `parse_unary`, with `parse_assignment` and
`parse_column_names`; in `src/sql/`, `expr.rs` and `exec/subquery.rs` whole,
`expr/bind.rs`'s
walk, `bind`, from `binary` to `is_null` and from `subquery` to `foldable`,
`expr/eval.rs` to `eval` and from `compare` to `in_list`, `plan/index.rs` whole but the
cuts, `plan/choose.rs`'s `share` and `ranges_cost`, `plan/order.rs`'s `held` and `access`,
`plan/write.rs` from `update` on, `plan/query.rs`'s `selection_of`, and where
`plan/join.rs`'s `planned` splits the `ON`s and the `WHERE` (by `index::conjuncts`, on the
bound tree, so that a row `=` taken into its `AND` reaches it as its pairs); the headings
of `docs/client/sql.md` and its section 9;
the outlines of `src/sql/tests/model.rs`, `oracle.rs`, `sub_oracle.rs` and
`sub_sqlite.rs`, and of `sqlparse/tests/parse.rs`'s wrappers; the names of the script
files.

**Run:** a search for `Assignment` and `set` in `src/sql/`: `tests/update.rs` asserts an
`UPDATE`'s plan whole, `set: [(name, bound)]` among it, which is why `Node::Update` is left
as it is; a search for `SET (` and for a comma refused inside parentheses in
`sqlparse/tests/parse.rs`, `sqltests/` and `src/sql/tests/`: one case pins an error this
plan lifts, the parser's at line 7120. `git log -1 --format=%h` gave `3a882a4`. Nothing
was compiled.

**Run against SQLite** (3.50.4, through Python 3.14's `sqlite3`, 26 November 2026; `t (a,
b)` of (1, 2), (1, NULL), (3, 4), (NULL, 2), and for the second run also (3, NULL), (0,
NULL), (5, NULL), (3, 5) and (NULL, NULL), with an index on `(a, b)`; `s (x, y)` of (1,
2) and (3, NULL); `e` empty; the scripts are not in the repository):

- **Two rows**: `(1, NULL) = (1, 2)` NULL, `= (2, 2)` FALSE, `<> (2, 2)` TRUE; `(1, NULL)
  < (1, 3)` NULL; `(1, NULL) >= (3, 0)` FALSE; `(NULL, 1) < (2, 0)` NULL; `(1, 2, NULL) <
  (1, 3, 0)` TRUE; `(1, 2, NULL) <= (1, 2, 0)` NULL; `(2, NULL) > (1, 2)` TRUE.
- **Over the nine rows**, `(a, b) < (3, 4)` keeps (0, NULL), (1, NULL) and (1, 2), and is
  NULL for (3, NULL); `> (1, 2)` keeps (3, NULL), (3, 4), (3, 5) and (5, NULL); `>= (1,
  NULL)` and `> (1, NULL)` keep the same four; `<= (3, NULL)` keeps the three below 3; `>
  (NULL, 1)` none; `BETWEEN (1, 2) AND (3, 4)` (1, 2) and (3, 4).
- **`IN`**: a list of rows runs, and an empty one is FALSE. Against (1, 2) and (3, NULL):
  section 6's six answers. Over `e`: FALSE, and `NOT IN` TRUE, for every row, (NULL, NULL)
  too. `(1, 2) IN ((1, 2), 3)` is `IN(...) element has 1 term - expected 2`; a subquery of
  another width `sub-select returns 1 columns - expected 2`.
- **A row subquery**: NULL over no rows; the first row over two; on either side of the
  comparison. Two subqueries compared, and one as an `IN`'s operand, run.
- **`row value misused`** for a row as a select item, a sort key, a key of a `GROUP BY`,
  an argument, an operand of `+`, `NOT`, `LIKE`, `IS NULL`, `ISNULL` and `COLLATE`, a row
  in a row, a row against one value, and two rows of different lengths. `(1, 2) IS (1, 2)`
  runs, and `(1, NULL) IS (1, NULL)` is TRUE.
- **Evaluation**: `(1, abs(-9223372036854775808)) = (2, 1)` is FALSE and the same with `<`
  TRUE, the overflow not met; `(2, 1) IN ((1, abs(-9223372036854775808)))` is `integer
  overflow`.
- **Collations**: `('a', 'B') = ('A', 'b' COLLATE nocase)` is FALSE: a pair's.
- **`UPDATE`**: `SET (a, b) = (1, 2)`, `= (b, a)` (a swap), `= (SELECT ...)` (the first
  row; NULLs over no rows; correlated), `(a) = 5`; `SET (a, b) = 1` and a row or a subquery
  of another length are `2 columns assigned N values`; `SET (a, a) = (7, 8)` sets 8, and
  `a = 9, (a, b) = (1, 2)` the later one; `SET (u.a, b)` and `SET () = ()` are syntax
  errors.
- **Its plans**: `(a, b) > (1, 2) ORDER BY a, b LIMIT 2` is `SEARCH t USING COVERING INDEX
  t_ab ((a,b)>(?,?))`; `(a, b) IN ((1, 2), (3, 4))` and `(a, b) = (1, 2)` are `(a=? AND
  b=?)`.

**Read of PostgreSQL** (its "Subquery Expressions" and "Row and Array Comparisons" pages,
current version, fetched 26 November 2026; PostgreSQL was not run):

- Two rows: "the row elements are compared left-to-right, stopping as soon as an unequal
  or null pair of elements is found. If either of this pair of elements is null, the
  result of the row comparison is unknown (null)".
- `IN` of a subquery: "the rows are unequal if any corresponding members are non-null and
  unequal; otherwise the result of that row comparison is unknown (null)".
- `ANY` and `ALL` of a row: the rules of one value, the subquery returning "exactly as
  many columns as there are expressions in the left-hand row".
- A row subquery: "the subquery cannot return more than one row", and "If it returns zero
  rows, the result is taken to be null".

**Not checked:**

- **The SQL standard's own text**: section 4 rests on SQLite's answers and PostgreSQL's
  pages.
- **What the new variants and the branch cost the stack**, in `sqlparse` and in the layer.
  Nothing was built. Steps 1, 2 and 7 measure.
- **That `Bound` stays 64 bytes** with a variant of one box: by the size of a box.
- **That nothing else takes a `WHERE` or an `ON` apart by the parsed tree**: I read
  `index::conjuncts`, `pick_at`, `selection_of` and the split in `join::planned`, which
  are on the bound tree; not `plan/group.rs`'s `HAVING` nor the rest of `plan/join.rs`.
- **That `held` gives `InIndexOrder` for a row bound's read**: read, not run. It rests on
  the pick's `fixed` being empty and on `order::access` taking an `Access::Index` of one
  range as it takes any.
- **How `walk`, `shape` and `ranges_for` are best shaped for a step of several columns**,
  and how a row bound and a bound of one value are compared as places: section 7 gives the
  rules, not the code. That a range's excluded edge of fewer values than the index has
  columns passes every entry that starts with them rests on today's "after NULL" edge,
  which is one.
- **That the first and the last complete rows answer a complete operand** where a pair is
  an INTEGER against a REAL: it rests on what the quantified plan's edges rest on, that the
  two orders agree. `sub_oracle` and `rows` hold it.
- **Whether the elements of one row subquery share its plan or hold a copy each.**
- **`src/sql/exec.rs`'s `UPDATE`, `src/sql/params.rs`'s walk and the rest of
  `plan/query.rs`**, beyond
  `.claude/rules/sql.md`'s account; the bodies of the tests named in section 13, and how
  `model`, `oracle` and `sub_oracle` take a form of several operands.
- **`docs/client/sql.md`'s text**, past its headings and its section 9.

## Assumptions

**Decided by you, 26 November 2026**, before the plan was written:

1. **A row subquery that gives a second row is an error**, `Evaluation`, in a comparison
   and in `SET`, as a scalar subquery's is. *Other choice:* the first row, as SQLite takes
   it.
2. **The script tests go in the folders that are there**: three new files
   (`compare/rows`, `subqueries/rows`, `index/rows`) and cases in the files that are
   there. *Other choice:* a folder of their own.

**Mine.** Each was put to you on 26 November 2026, question by question, with its other
choice beside it and examples of both, and you confirmed every one as written. Assumption
5 you asked to have explained with examples first, and then confirmed.

3. **The parser takes a row value wherever an expression stands**, and the layer says
   where one may. SQLite does the same (`row value misused` is not a syntax error). *Other
   choice:* the parser refusing a row that is not an operand of a row form.
4. **`Assignment` holds a list of columns**, and `(a) = e` is `a = e`, as SQLite reads it.
   *Other choice:* an enum of the two kinds, which keeps the field of today.
5. **A row form has one operand written as a row value**: two subqueries of several
   columns compared, and one as an `IN`'s operand, are refused as today. *Other choice:*
   plan each subquery of a comparison to see how many columns it has, as SQLite does.
6. **No `IS` between rows.** *Other choice:* `IS` and `IS NOT` given a right operand, for
   rows alone or for every value, which is a plan of its own.
7. **A row `=` and `<>` are bound to the `AND` and the `OR` of their pairs**, and an `AND`
   takes a row `=`'s pairs in. *Other choice:* a form of their own, with the picker, the
   lookups and `join::places` each taught a conjunct of several columns.
8. **A row `BETWEEN` is bound to its two comparisons**, its operand's elements copied and
   evaluated for each. *Other choice:* a form of its own that evaluates them once.
9. **An `IN` list of rows is evaluated only as far as it decides**: each row until a pair
   is not equal, and no row after one that is equal. *Other choice:* every element of the
   list, as SQLite does.
10. **A pair's type error is at the whole form**, with the pair's two types. *Other
    choice:* at the pair's right element.
11. **The refusals' texts and spans**: section 5's four and section 11's three. *Other
    choice:* one text for all, as SQLite's `row value misused`.
12. **A correlated row subquery's last row is kept with its captured values**, so that it
    is run once for a row. *Other choice:* run for each element reached, nothing kept, as
    every correlated form is today.
13. **An uncorrelated `IN` and quantified comparison of rows keep every distinct row**,
    complete ones sorted and partial ones apart, and a quantified comparison is answered
    from the first and the last complete rows where the operand is complete. *Other
    choices:* every comparison folded over every row; or the two ends and the partial rows
    alone, which cannot answer a partial operand.
14. **`= ANY` and `<> ALL` of rows are bound to the `IN`**, and the other ten are never
    read through an index.
15. **A row bound and row points take constants alone.** *Other choice:* templates for
    them too, so that a join's lookup and a made read take a row bound.
16. **`>` and `>=` leave the filter, `<` and `<=` stay.** *Other choices:* all four stay,
    one rule and a comparison more for each row read; or an upper bound read as a range
    for each column, exact, and counted against the 64.
17. **Row points are taken for the run of the index's next columns that are the row's**,
    and leave the filter where that is all of them. *Other choice:* only where every
    column of the row is taken.
18. **The shares**: section 8. None is measured, as the other shares are not.
19. **A column assigned twice is `DuplicateColumn`**, in one list or across assignments.
    *Other choice:* the last, as SQLite takes it.
20. **Between steps 1 and 2, and 1 and 4, the layer refuses the forms** as `Unsupported`.
    Neither text is in a test after step 4.
21. **The tests' choices**: two topics of their own (`rows`, `row_picking`); the forms
    added to `model`, `oracle` and `sub_oracle`, and no oracle of their own; `sub_sqlite`
    held to SQLite's rows.
22. **`(a, b) = (1)` is a row compared with one value**, refused, the parentheses making
    no row of one.
23. **A row's elements are any expressions of one value**: a comparison of rows among
    them, a subquery, an aggregate where one may stand.
24. **A row takes a level of `MAX_EXPR_DEPTH`** beside its elements', as an argument list
    does. *Other choice:* none, if step 1 measures that the stack does not need it.

## Implementation notes

### Before the build

Measured on `3a882a4` with the working tree as the plan found it, 26 November 2026: `cargo
test` passed (1,117 tests of `db`); `deepest_inputs_fit_on_a_1_mib_stack` passed 10 runs of
10 on 448 KiB; `depth` passed 10 runs (a run being the whole test once) on 448 and on 416
KiB with the one known shape (the alias of the tallest item named in the tallest `ON`) left
out, and that shape overflowed on 448 KiB, as the plans before record. To leave it out, a
throwaway `SQL_DEPTH_SKIP` beside `SQL_DEPTH_ONLY` in `depth`'s `run_all`, taken out at the
end of the build.

### Step 1: the grammar

`ExprKind::Row(Vec<Expr>)` and `Assignment.columns` in `ast.rs`; `Expr` is still 96 bytes
(a `Vec`, as `Logical`'s). In `parser.rs`, the `(` arm of `parse_prefix` hands a comma on
with one plain `return self.parse_row(...)`, and `parse_row` takes its level (`descend`),
the later elements through `parse_subexpr(0)`, ``expected `,` or `)` `` at its end, and
its height (`node_height`, the `(` blamed); `parse_assignment` takes `(` to
`parse_column_names`. In `db`, what the compiler asked for: the walk refuses a row as
`Unsupported`, `a row value`, at the row; the binder's arm to `refused`; `params.rs`'s arm
(beside `Logical`'s); `plan/write.rs` refuses an assignment of several columns as
`Unsupported`, `an assignment to several columns`, at its value.

**The nesting, as built.** A row's first element is parsed before the comma says it is a
row, at the level of plain parentheses, so rows nested through their first elements stop
at 62, one short of plain parentheses, and through their later elements at 31, as section 3
has it. The message at a row's end is ``expected `,` or `)` `` (section 3 names none).

**Tests.** In `sqlparse/tests/parse.rs`: `render`'s row (`(Row a b)`) and
`render_statement`'s assignment (one column as before, several in parentheses), so no
expectation of an `UPDATE` that parsed before was edited; `update_statements` reads
`columns[0]` where it read `column`, the one test edited for the field. The one case that
pinned today's error, `UPDATE t SET (a, b) = (1, 2)` in `update_errors`, is now the errors
of a list of names (`SET () = 1`, `SET (t.a, b)`, `SET (a, b) 1`, `SET ("a", 'b')`,
`SET (a, b,)`, `SET (a b)`, a missing value). New: `assignments_to_several_columns`,
`row_values` (every operator, `BETWEEN`, `IN` of a list and of a subquery, `IN ((SELECT
...))` an `InSubquery` still, a quantified comparison, a row subquery on either side,
elements of every kind, a row of 1,000, spans, each place an expression stands),
`row_value_precedence`, `row_value_errors`. The limits: rows nested through the first and
the last element in `expression_depth_is_limited` (62 and 31), a row of the tallest element
in `lists_are_as_tall_as_their_tallest_element` (the `(` blamed), and the nest and the row
in `assert_limits_in` (the schema and the data statements) and `limits_in_held_queries`.
The stack test gained rows nested through the first element (62) and the last (31), a row
of the tallest middle element under 31 rows, a comparison of rows of four elements of the
tallest chain, rows nested through a comparison, an `IN` of 10,000 rows, and the first
three shapes in each of the 17 wrappers. `grammar/select.sqltest` gained three tests and
`grammar/statements.sqltest` two.

**The stack gate.** `deepest_inputs_fit_on_a_1_mib_stack`, the new shapes in it, passed
10 runs of 10 on 448 KiB. The checks pass (1,117 tests of `db`, 123 of the parser's).

### Step 2: rows compared

**The walk.** `check_supported` gained `Walked::Against` (the other side of a form over
rows: a row of the length, whose elements it walks, or a subquery where one may stand) and
`row_form_operands`, which for a comparison with a row operand, a `BETWEEN`, an `IN` list,
an `IN` of a subquery and a quantified comparison whose operand is a row gives the row's
elements, never the row, then the other side. So each refusal comes in the order written:
a comparison whose row is on the right and whose left is one value is refused at the left
before anything else; one whose row is on the left walks the left's elements before it
looks at the right. A row the walk meets is `ROW_STANDS` at the row. A comparison of a row
and a subquery counts as a subquery in a `LIMIT` or an `OFFSET`. The texts are constants
in `bind.rs` (`ROW_STANDS`, `ONE_VALUE`, `LENGTHS`); step 1's refusal went.

**The binder.** `bind` picks the forms over rows by their operand's node, before the
forms of one value: `row_compare`, `row_between` and `row_in_list`, each not inlined, and
`row_value` for a row it should never meet. `row_elements` binds a row's elements;
`pairs` binds the other side's and settles each pair's `By` at once, with the operator's
own text, at the whole form; `row_comparison` makes the `AND` of the pairs' `=` (each a
`Bound::Compare` at the form's span, folded), the `OR` of their `<>`, or a
`RowForm::Compare`. A row `BETWEEN` is the `AND` of two `RowForm::Compare`s, its
operand's elements bound once and cloned into the first, and `NOT BETWEEN` a `Bound::Not`
of it. `logical` takes a row `=`'s and a row `BETWEEN`'s `AND` in under an `AND`, and a
row `<>`'s `OR` under an `OR` (`of_pairs`, by the tree). `foldable` folds a
`RowForm::Compare` and a `RowForm::In` whose elements are all constants.

**`expr.rs` and the evaluator.** `Bound::Row(Box<RowForm>)` with `RowForm::Compare` and
`RowForm::In` (step 3 adds the others); `operands` gives their elements. In `eval.rs`,
`row_form` picks `row_compare` or `row_in` and makes one call (`OfRows`, as `Form`);
`row_in` evaluates the operand's elements once, then each row of the list through
`row_equals`, which stops at a FALSE pair. `Bound` is still 64 bytes.

**Tests.** The topic `rows`, its first part: the six comparisons over section 4's cases,
rows of two and of three, at a row and folded; `BETWEEN` and `NOT BETWEEN`; `IN` and `NOT
IN` of a list, empty, with NULLs; each form against the same written out with `AND` and
`OR`, on `t` with an index and `u` without, and SQLite's rows over the nine rows;
the types and collations of a pair; the order of evaluation by an overflow behind a pair
that decides; the plans of a row `=` and `<>` against their pairs, alone and inside an
`AND` or an `OR`, by `without_spans`, one point and no filter on `(a, b)`; the refusals,
their texts, spans and order; each place an expression stands and each write.
`model`: `K::RowCmp`, `K::RowBetween` and `K::RowIn` in its generator (a fifth of the
comparisons, a quarter of the `BETWEEN`s and `IN`s), its writer and its reference
(`row_cmp`, which stops where section 4 says). `types`: every form over rows for every
pair of types, the pair first and second. `params`: a parameter in a row on each side,
in a list's rows and a `BETWEEN`'s bounds. `join_picking`: a row `=` across two tables,
planned as its pairs in either order. Scripts: `compare/rows.sqltest`, new (nine tests);
tests added to `logic/between-in`, `logic/null`, `joins/inner`, `params/params` and
`refused/query`.

**Two counts raised, no expectation edited.** The generator's new forms shift the random
streams of `model`, `oracle`, `join_oracle` and the others that call it. Every statement
of every oracle agreed with its reference; two of their coverage counts fell short:
`model` did not meet `a LIKE pattern that ends in its escape` in 600 statements, and
`join_oracle`'s `folded_grouped` was 16 of the 20 it asks for. `model` now runs 800
statements and asks for 60 with a form over rows (95 met); `join_oracle` runs 700 rounds
(4.7 to 6.9 seconds). No threshold was lowered.

**The gate.** The checks pass (1,129 tests of `db`); `Bound` is 64 bytes; no test of a
plan's `Debug` form was edited; `(a, b) = (1, 2)` on an index on `(a, b)` reads one point
with no filter; `depth`, as it is, passed 10 runs on each of 448 and 416 KiB.

### Step 3: subqueries of several columns

**`expr.rs`.** `RowForm::InSubquery`, `Quantified` and `Element`, as section 11 sketches
them; `captures` gives their subquery's captures and `operands` their operand's elements.

**The binder.** `bind` routes an `IN` and a quantified comparison whose operand is a row to
`row_in_subquery` and `row_quantified`; `row_compare` takes a subquery on either side of a
row through `row_subquery` (planned in its place, of as many columns, else
`SUBQUERY_COLUMNS` at the form, numbered once, its columns a row of `RowForm::Element`s
that share the number, each typed and with the collation of its item as `IN`'s column
has) and `settled`. `row_compared` plans the subquery of an `IN` and a quantified
comparison of a row and settles each pair's `By` with the operator's own text; `= ANY`
becomes `RowForm::InSubquery` and `<> ALL` its negation, the other ten
`RowForm::Quantified`. The elements of a row subquery each hold a copy of the subquery's
plan (section 17's "Not checked": a copy each, not shared).

**The evaluator.** `compare_rows` (section 4's tables over values in hand), `RowHow`
(operator, quantifier and the pairs' `By`, which travel as one value: `decides`,
`undecided`), and `RowSet` (`of`, `contains`, `answer`) as section 6 has them: the complete
rows sorted and kept once, the partial ones apart, a complete operand searched for and
then compared with each partial row, a partial operand with every row; a quantified
comparison from the first and the last complete rows, then each partial row, or every row
for a partial operand. Four `Subqueries` calls: `row`, `row_set`, `contains_row` and
`quantified_row`.

**`exec/subquery.rs`.** `Kept::Row` and `Kept::RowSet`; `last`, a correlated row
subquery's last row by its number with the captured values it was run for (compared with
`==`, which is exact: a REAL by its bits); `run` split into `captured` and `run_captured`,
so that a row subquery's captured values are evaluated once. A correlated `IN` of a row
stops at the first row equal to the operand and a correlated quantified comparison at the
first row that decides it; neither has a shortcut for an operand that holds a NULL, which
can still be FALSE.

**Tests.** `rows`, its second and third parts: a row subquery of no row, one and two, on
either side, its collations; how often each form is run (an uncorrelated one once a
statement; a correlated row subquery once for a row however many of its columns are read,
and once for consecutive rows of the same captured values); `IN` and `NOT IN` of a
subquery over section 6's table, uncorrelated and correlated, doubled parentheses, over no
rows; the twelve quantified comparisons for six operands over seven groups of rows,
uncorrelated and correlated, against a reference written in the test; each form in a
`WHERE` against the same written with `EXISTS`, on `t` with an index and `u` without; the
refusals (`SUBQUERY_COLUMNS` for each form, the refusals of a subquery of several columns
where one value stands, the types, a row compared with a subquery in a `LIMIT`).
`correlated`: a form over rows' captures, a row subquery's two elements of one number, a
conjunct placed at its tables by every order and read, waiting for an outer join's group.
`sub_oracle`: `Form::RowScalar`, `RowIn` and `RowQuantified` over rows of two columns
(each the same column, or an INTEGER against the REAL), as conjuncts (two in thirteen,
one in three under `NOT`) and as select items, so check 3 holds them too; its reference
(`compare_row`, `row_form`, `rows_of`) reads as the layer reads, and counts each form
(`ROWS_MET`, each asked for more than ten times). `sub_sqlite`: `rows_as_sqlite_gave_them`,
twenty statements with SQLite 3.50.4's rows and seven quantified comparisons of rows
against SQLite's rows for the same written with `EXISTS` of a row comparison. Scripts:
`subqueries/rows.sqltest`, new (six tests); tests added to `logic/null` and
`refused/query`.

**The breaks.** Of section 13's second line: a partial row counted as "a NULL" in an `IN`,
a partial operand given NULL at once, and `IN` over no rows given NULL for an operand of
NULLs each failed `sub_oracle`, and were put back. With row forms one conjunct in
thirteen and a select item one in twelve, none of the first two did: a NULL and a FALSE
drop the same rows from a `WHERE`, so the generator now gives them more often as select
items and under `NOT` (above). An `ALL` over a partial row given no TRUE, and the first
and last complete rows used for a partial operand, pass `sub_oracle` and fail `rows`
(`the_quantified_comparisons_of_rows`, and the first also `each_form_keeps_the_rows_of_exists`).

**The gate.** The checks pass (1,137 tests of `db`).

### Step 4: `SET`

**The walk.** `check_assigned`, beside `check_supported` in `bind.rs`: for an assignment
to one column the value's walk; to several, a row of as many elements, each walked, or a
subquery, walked as any; else `several columns assigned one value` (`ONE_ASSIGNED`) or
`columns assigned a row value of a different length` (`LENGTH_ASSIGNED`), at the value.
`plan/write.rs`'s `update` walks each assignment's value with it, before the target, so
both are refused before a name is looked up.

**`plan/write.rs`.** Each assignment's columns are found and checked against every column
named before in the statement (`DuplicateColumn` at the second), then its value given to
`assigned`: one column as before; a row's elements, each checked by `check_stored` at its
element; or a row subquery through `Binder::row_subquery` (now given its refusal: here
`columns assigned a subquery of a different number of columns`, at the value), each
column a `RowForm::Element` of the one subquery, checked at the subquery. `set` takes one
entry for each column in the order written. Step 1's refusal went.

**Tests.** `update`: `an_assignment_to_several_columns` (the plan's `set` equal to the
assignments written apart, `(a) = 1` the plan of `a = 1`, a row subquery's two elements,
values against the row as read, no row giving NULLs, the four refusals and a row in a row,
a column named twice in one list and across assignments, a wrong type at its element and
at the subquery, two rows at the subquery) and `a_row_subquery_is_run_once_a_row` (four
rows, four runs; uncorrelated, one). `halloween`: `SET (a, b) = (b, a)` on two unique
keys, and a row subquery reading the target as found. `atomic`: a row subquery of two
rows at the last row commits nothing. `sub_writes`: a row subquery reading another table
and the target, against rows worked out by hand. `write_oracle` and `write_model`:
`write_set` writes two assignments side by side as one to several columns one time in
three (79 and 46 statements; each asks for more than 20), the reference unchanged, which
is the check that the two are one. `sub_sqlite`: `row_writes_as_sqlite_gave_them`, five
`UPDATE`s with SQLite 3.50.4's rows. Scripts: tests added to `writes/update`,
`subqueries/writes` and `refused/writes`.

**The gate.** The checks pass (1,143 tests of `db`); no test of an `UPDATE`'s plan was
edited; `UPDATE t SET (a, b) = (SELECT x, y FROM s WHERE s.id = t.id)` runs its subquery
once for each of `t`'s four rows.

### Step 5: row bounds

**`plan/index.rs`.** `Gives::Row(Box<RowBound>)`, beside the four variants, whose `Debug`
forms are as they were: `RowBound { lower, rest, key, included }`, the row's columns after
its first and the key from its first. `usable_at` hands a `Bound::Row` to `row_bound`,
section 7's first table: the row of bare columns on either side (a reversed operator for
the constants on the left), the first pair out of its order not usable, its first
constant NULL points of none, then the key pair by pair, a NULL ending it excluded, a pair
out of order or of no cut ending it included and not exact, a constant between two values
ending it with the value and the side `gives` makes of the cut for that pair. `leaves` is a
lower bound's that no pair out of order ended. In `walk`, the tightest bounds are now
`Place`s, a key and a side (before every entry that starts with the key, or after them),
compared in the index's order value by value (`Place::cmp`, each position by its column's
own collation; a key that is the other's first values before it, or after it where its side
is after); a row bound's key is cut to the run of the index's columns that are the row's
(`at`, the table's column at each of the index's positions), included where it is cut;
it is answered where it leaves and its whole key was taken. `Walk` gained `lower_rest` and
`upper_rest`, the key after the column's value, which `ranges` appends; `tighter` went,
`Place::cmp` holding what it held for one value. `Template::bounds` gives a row bound's
side. **`plan/choose.rs`**: `share` gives a row compared by `<`, `<=`, `>` or `>=` whose
first pair is a column and a value a quarter.

**A departure in form, not in rows.** Section 7's table puts `(a, b) > (1, 2.5)`, `b` an
INTEGER, as "from the key (1, 3), included". Built as its rule says ("the key and the bound
`c op k` gives there by the cut"), it is from `(1, 2)`, excluded, since `b > 2.5` cuts after
2 and gives the lower bound 2, excluded: the same entries. The tests pin the built form.

**Tests.** `row_picking`, new: each row of section 7's table by its range and whether its
conjunct stays, against the same rows on a table of no index; a parameter; a value that
is no constant; the tighter of a row bound and a bound of one value on one column, each
way, an upper bound and a lower one together, a row `BETWEEN`, and which leave; an index
of fewer columns (the key cut, included, and the conjunct kept), of more, of three, of
columns in another order (`(b, a)` reads no index on `(a, b)`, and `(a, c)` takes `a` of
`(a, b)`), and after points; keyset paging on `(placed, id)`, `InIndexOrder` with no
filter and ten rows read by id and none walked at the factor 0, page after page against
the sorted table, and backward, `InReverseOrder` with the conjunct in the filter; under
an `UPDATE` and a `DELETE`; at a join's first table and a held one, by every order and
read. `oracle`: `row_conjunct`, a row of an index's first two columns or more against
constants, now and then reversed, with a NULL, a collation written or the other number
type, one conjunct in five where the index has two columns or more (126 plans through an
index of a `WHERE` with a row, 34 with nothing of it left in the filter; it asks for 30
and 10). `cut`: its match on `Gives` gained the new variant's arm (unreachable). Script:
`index/rows.sqltest`, new (five tests).

**The rank, as section 7 has it, worth saying.** Beside an index on `(a)`, one on `(a, b, c)`
loses `(a, b) > (1, 2)` to the narrower, though only the wider takes the whole key and lets
the conjunct leave: a row bound is a bound in the rank, as section 7 says, and the rank's
last line takes the fewer columns. The test drops the narrow index first.

**The gate.** The checks pass (1,148 tests of `db`); the plan of section 15's keyset
statement and its read as the step asks; every test of `picking`, `ranges`, `oracle`,
`join_picking` and `sub_picking` passes unedited.

### Step 6: row points and row sets

**Row points.** `Gives::RowPoints(Box<RowPoints>)` (`columns`, `rows`), from `row_points`:
every element of the operand a bare column, none twice, every element of every row a
constant, every pair in its column's order; a row with a NULL, or with a constant whose
cut is not a value of its column's type, left out. In `walk`, now a `while` over the
index's positions (`positions`), the first conjunct written that gives a column points is
its own points or row points of a row that holds it (each taken once); row points take the
run of the index's columns from there that are the row's (`run_of`), their rows cut to it,
sorted in the index's order and kept once (`on_run`), counted against the 64 by their rows,
and leave where the run is the whole row. `Walk` gained `joint` (`Joint { at, width, keys
}`): `ranges` makes one range for each key of a joint group, multiplied with the other
columns' points and not with one another, and `ranges_count` counts them; `push_joint`
puts each of the group's columns' values in `points` too, so that the rank counts its
columns as columns with points, `unique_whole` holds where they cover a unique index, and
a column all of whose keys share one value is fixed (a list of one row holds its columns).

**Row sets.** `Form::RowSet { columns, subquery, by }`, a template from `template` for an
`IN` (or `= ANY`) of an uncorrelated subquery whose operand is a row of the table's
columns, none twice, each pair in its order; it waits, stays in the filter, and counts as
a set (`is_set_of`, a row set that holds the column). `ranges_for` takes its complete rows
(`RowSet::complete`, back) cut to the run of the index's columns after the walk's points,
where the walk has no bound, as a joint group, by the rule of the set over `ranges_count`.
`choose`'s `ranges_cost` finds a set or a row set's template; `share` gives a row `IN` of a
list whose first element is a column the rows over its values, and of a subquery
`SET_VALUES` over them.

**A fix the step found: `shape` and a row bound the index cuts.** A made read and a join's
lookup take a conjunct out of the filter by `shape`'s `answered`, which took every template
that `leaves`. A row bound's key is cut by an index whose next columns are not the row's,
and must then stay. `shape` now answers a row bound only where the index's next columns
take its whole key (as `walk` does), and leaves row points out (`(false, false)` bounds:
not taken, so they stay in the filter, and a lookup or a made read never reads them). Found
in writing this step's tests and held by `a_made_read_keeps_a_row_bound_the_index_cuts`
(`WHERE a = (SELECT max(x) FROM v) AND (b, c) > (1, 1)` on `(a, b)`), which a throwaway
break of the check failed.

**Tests.** `row_picking`, the rest: row points as ranges, two and not four, in the index's
order, a row with a NULL or a constant of no value of its type left out, a list of a
repeated row, two lists on one column (the second stays), not taken whole (on `(a, b)` a
row of `(a, c)`, points on `a` and in the filter), not usable (`NOT IN`, a column twice, a
value no constant), 64 rows taken and 65 not; after points (two of `c` by two rows, four
ranges), a unique index with points on every column taken first, a list of one row holding
the order; a row set's made read (its template, the filter kept, the rule of the set by
the rows read by id and walked, a partial row of the set no point), `= ANY` the same,
`NOT IN`, a correlated one, `<> ALL` and `> ANY` scanned, on `(b, a)`; under a tail
(`Sorted`), a `LIMIT` alone, a grouping, an `UPDATE` and a `DELETE`; at a join's first
table and a held one by every order, read and factor, row points too; and the made read
above. Each against the same statement on a twin of no index, at the factors 0 and the
largest. `oracle`: `row_conjunct` gives row points one time in three (130 plans through an
index with a row, 53 with nothing of it left in the filter). `sub_oracle`'s second check
runs its uncorrelated `IN`s of rows as made reads, unedited. `sub_picking` and `cut`: arms
for the new variants in their matches. Script: `index/rows.sqltest` gained two tests.

**The gate.** The checks pass (1,153 tests of `db`); `(a, b) IN ((1, 2), (3, 4))` on `(a,
b)` shows two ranges and no filter; `(a, b) IN (SELECT x, y FROM v ...)` a made read with
its conjunct in the filter; every plan made before is as before.

### Step 7: the stack and the deliberate breaks

**`depth`** gained `rows()`, thirteen shapes, each at the tallest the parser takes (the
number in brackets): a row `=`, `<`, `BETWEEN` and `IN` with a chain of `+` as an element
(125 each); rows nested through a comparison in an element (30); `IN` of rows nested,
uncorrelated and each naming the statement's column (16 each); `ALL` of rows nested, each
naming the statement's column (16); row subqueries nested, each naming the statement's
column (15), and as a select item (15); an `UPDATE` of several columns of the tallest
values (126), and of row subqueries nested in its `SET` (15); a `DELETE` of `IN`s of rows
nested, each naming the target (16).

**A fix the step found: a row subquery's plan copied for each column.** Built as
`RowForm::Element { subquery: Box<Subquery>, column }`, each element of a row subquery held
a copy of its plan, so row subqueries nested 15 deep, two elements a level, held the
innermost plan 2^15 times: `depth` took 478 s. Now `RowForm::Element(RowColumn)`,
`RowColumn { subquery: Arc<Subquery>, column }`: the elements of one row subquery share its
plan. Its `Debug` form shows the subquery at column 0 and its number (`#0`) at the others,
so that a plan's form does not multiply either, and two are equal where they share the plan
or the plans are equal. `depth` takes 4.3 s. `update`'s two checks of the form follow it.

**The measurement.** `SQL_DEPTH_STACK_KIB=448` and `416`, 10 runs of 10 each: every shape
passes on both, the new ones included, but the known one (an alias of the tallest item in
an `ON`, which overflows on 448 KiB since the subqueries plan and was left as it is), which
the runs passed over through a throwaway `SQL_DEPTH_SKIP`, now removed. The parser's stack
test was measured at step 1.

**What the step did not change: a row `BETWEEN` nested through its operand** (changed after the build, at the user's decision: "After the build", below). Assumption 8
binds the operand's elements once and copies them into the two comparisons. Nested through
an element, `WHERE (((i, i) BETWEEN (1, 2) AND (3, 4)), i) BETWEEN (FALSE, 1) AND (TRUE, 4)`
and so on, each level the row of the one below and `i`, each level copies the level below
twice: measured in a release build (the review's step, below), the plan's `Debug` form and
the time to plan both double a level, and at 18 levels, 775 bytes of text, the form is 193
MB, planning takes 0.32 s and the statement with its run over one row 0.57 s; the parser
takes 30 levels, 1,255 bytes, where the bound tree would be 4,096 times as large again, past
any memory. `depth` holds no such shape. Sharing the copy
(an `Arc`, as for `RowColumn`) would bound the memory but not the time, since each level
still evaluates its operand twice; a `RowForm::Between` that evaluates it once (section 16)
bounds both. Left for the user's decision.

**The deliberate breaks.** Twenty-seven, each made, its tests run, and put back (the file
written back as it was and touched); the working tree's diff afterwards is the one before.
Each failed, at the tests named (the first few of each):

| Break | Failed |
| --- | --- |
| `<` decided by the last pair alone | `rows`: the six comparisons, `BETWEEN`, each form against its form written out |
| A NULL pair passed over | `rows`: the six comparisons, the types and collations, a row subquery |
| `<=` FALSE where every pair is equal | `rows`: the six comparisons, `BETWEEN`, a row subquery |
| `<>` bound to an `AND` | `rows`: the six comparisons, `=` planned as its pairs, the order of evaluation |
| `BETWEEN`'s high compared by `<` | `rows`: `BETWEEN`, each form, each place |
| The second pair by the first pair's collation | `rows`: the types and collations, the six comparisons |
| A row subquery's second row passed over | `rows`, `update`, `atomic` |
| Its row kept across captured values | `update`, `rows` (how often it runs), `sub_oracle` |
| An uncorrelated one run for each row | `update`, `rows` (how often it runs) |
| A correlated one run for each column | `update`, `rows` (how often it runs) |
| The walk not into a row's elements | `rows`: the refusals |
| A row let through as a select item | `rows`: the refusals |
| `operands` leaving a row form's elements out | `join_oracle` |
| `params.rs`'s arm leaving a row out | `params`: parameters in rows |
| A row `=` not taken into its `AND` | `rows`: `=` planned as its pairs |
| `<` taken out of the filter | `row_picking`: section 7's table, paging, a write and a join; `oracle` |
| `>` read from the key included | `row_picking`: section 7's table, other shapes, paging, the made read |
| A key not cut at a NULL | `row_picking`: section 7's table |
| A key not cut where the index's run ends | `row_picking`: other shapes, the made read; `oracle` |
| `(b, a)` read on `(a, b)` | `row_picking`: section 7's table, other shapes, paging; `oracle` |
| Row points multiplied with one another | `row_picking`: row points as ranges, after points, a row set's tail; `oracle` |
| A partial row of a set read as a point | `row_picking`: a row set is a made read (below) |
| Row points not taken whole left out of the filter | `row_picking`: row points as ranges |
| `SET`'s columns assigned in the reverse order | `update`, `sub_sqlite`, `write_oracle` |
| `(e)` parsed as a row of one | the parser's tests of lists, calls, `COLLATE`, assignments |
| A row taking no level of the depth limit | the parser's tests of limits |
| A row's span from its first element | the parser's `row_values` |

"A partial row of a set read as a point" passed as first made: it gave a NULL element a
point in `ranges_for`'s cut, but `RowSet::complete` hands the cut no partial row, so the arm
was never reached. Made again where it bites (every row of the set handed to the cut, a NULL
read as a point), it failed `a_row_set_is_a_made_read`: two ranges, so the table was
scanned. That test also gained a row of `w` holding the partial row's values, (2, NULL), so
that a partial row read as a point reads one row more, and holds that it does not.

**The gate.** The checks pass (1,153 tests of `db`); `depth` passes on the 1 MiB it runs on;
measured on 448 and 416 KiB every shape that passed before passes, the new ones too; and
every break has been made and put back.

### Step 8: the guide and the tidy-up

**`docs/client/sql.md`.** Section 4: `UPDATE`'s assignment to several columns, a row and a
row subquery, their refusals and `DuplicateColumn` across the `SET`; "Subqueries": a row
subquery, `IN` and the quantified comparisons of rows in the table of forms, the count of
columns and two subqueries not compared, a subquery's column taking its item's collation
across from a row (a row subquery's too, unlike a scalar's), what is kept and how often each
runs, the `Debug` forms; "Reading through an index": four rows of the table (a row `=`, a row
bound, row points, a row set), and what each reads, keyset paging, the rank's narrower index,
what is not read; section 5.1: a row value, where it stands, its refusals; 5.2: section 4's
two tables and the forms of rows, `NOT IN` of rows; 5.3: a pair's types and collations; 5.6:
the order of evaluation; section 9: row values out of the subqueries' line, and a line of
what this plan leaves; section 10: rules 27 to 29. Two snippets: rows added to the
subqueries' snippet (a row subquery, an `IN` of rows of a subquery and of a list, a `SET` of a
row subquery) and a new one for keyset paging (three pages, and the plan's range, order and
filter). Each was run, as written, in a throwaway `examples/` program, and so was every other
new claim (the reads of each form, the values of `NOT IN` of rows, the collation of a row
subquery's column), then deleted; and the claims about SQLite were run in SQLite 3.50.4.
**`docs/client/introduction.md`**, section 4: row values among what runs, and a row of an
index's columns among what reads through one.

**Elsewhere.** `docs/sqlparse.md`: its opening paragraph, and six rows of departures (`IS`
between rows, `IN (VALUES ...)`, a row subquery's second row, two subqueries of several
columns compared, `SET (a, a)`, an `IN` list evaluated as far as it decides). `docs/sqltest.md`
section 10: the three new files in `compare/`, `subqueries/` and `index/`.
`.claude/rules/sqlparse.md`: the Project paragraph, a convention for the row and one for the
assignment, the sizes and step 1's measurement. `.claude/rules/sql.md`: the plan among its
plans and paths, a paragraph of the plan's code, the tests, the stack, "Adding a form of
expression". `.claude/rules/sqltest.md`: the new files and 468 tests (431 before).
`.claude/rules/client-guide.md`: row values in its row for `sql`. `AGENTS.md`: the plan in the
line for `.claude/rules/sql.md`, and "Plans not built yet" back to none.
`docs/remaining_work.md`: its opening, section 1's last plan, section 3's finding (the row
`BETWEEN`), section 7's step 9 built, and section 5's line of what section 16 leaves. The
throwaway `SQL_DEPTH_SKIP` is out of `depth`.

### The review

One review, by a single agent on `claude-fable-5-2`, of the working tree against `3a882a4`
and the new files, after step 8. It read the code and ran some 9,000 statements through a
throwaway program: 6,300 random `WHERE`s on five shapes of index against a twin of none,
2,100 joins with row forms in `ON` and `WHERE` (1,663 of them also agreed with SQLite
3.50.4), 792 quantified comparisons and `IN`s of rows against a fold of section 4 of its
own, and about 130 statements by hand. **It found no wrong answer.** Its findings, and what
was done with each:

- **The guide's order of evaluation of an `IN` list of rows** said each row's elements are
  evaluated "until a pair is not equal"; the code goes on past a NULL pair to the first
  FALSE one, as it must to tell NULL from FALSE (`(a, b) IN ((NULL, 1 / 0))` divides).
  Section 4's table says the same as the guide did; the code is right and the plan is left
  as written. Fixed in `docs/client/sql.md` (section 5.6) and in the departure's row of
  `docs/sqlparse.md`.
- **A `COLLATE` of a row on the left of a comparison**, `(a, b) COLLATE nocase = (1, 2)`, is
  `a row value compared with one value` at the `COLLATE`, as `the_refusals` pins; the
  guide's table named only the right-hand case. Fixed in the guide's table.
- **A captured alias is evaluated again for each column of a correlated row subquery**:
  `Runner::row` evaluates the captures before it looks in `last`, so an alias whose value
  holds a correlated subquery runs that subquery once for each column read, though the row
  subquery itself runs once. No answer changes; a column's capture costs a read of the row
  in hand. Not changed: telling that the row in hand is the same would need the row's
  identity, which the runner does not have, and the case (an alias of an item that holds a
  correlated subquery, named inside a row subquery of several columns read) is rare.
- **Test gaps**, all filled: `params` gained parameters in a row subquery, in the subquery
  of an `IN` of rows and in two assignments to several columns, each numbered so that any
  other numbering finds no row; `oracle`'s `row_conjunct` draws two or three of the table's
  columns as they come one time in four (a row on columns that are no index's prefix, a
  column twice), which `order_oracle`, which takes `oracle`'s `WHERE`s, also runs under an
  `ORDER BY` and a `LIMIT` (the review took it for not covered); and `join_oracle` takes
  `row_conjunct` one time in four among its conjuncts on a column with a constant, and a new
  kind of conjunct, an index's first column joined to an outer source's beside a row of its
  next column and another, a lookup's shape (`row_lookups` counts the lookups of statements
  with a row form: 134, held above 40).
- **What the new conjuncts of `join_oracle` found, in the oracle itself**: its reference
  placed a row `BETWEEN` as one conjunct, where the binder takes a row `BETWEEN` and a row `=`
  under an `AND` into that `AND` as their parts, each placed at its own tables (assumption 7,
  section 5). A row `BETWEEN` whose upper half read only the first table of the loops was
  evaluated there by the layer, and raised `integer overflow` for a row that the `ON` would
  have dropped before the reference reached it. The layer does what section 5 says, and the
  guide says which conjunct's error a join raises follows the plan; the reference now places
  each conjunct as the binder splits it (`E::bound_conjuncts` in `model.rs`).
- **The fix of step 6 (`shape` and a row bound the index cuts)** was held only by a made
  read. Made again as a throwaway break, the widened oracles passed it: the coincidence it
  needs, an entry equal to the cut key whose next column fails the bound, is rare in
  `join_oracle`'s tables of six rows. `a_made_read_keeps_a_row_bound_the_index_cuts` gained a
  join's lookup on the same index (`ON w.a = v.x AND (w.b, w.c) > (1, 1)`, by lookups and by
  the reads chosen, at two factors, against every table held), which fails the break on its
  own.

**The row `BETWEEN` of step 7, measured again.** Step 7's example compared a BOOLEAN with an INTEGER
and would not plan; its figures came from another statement. The example in step 7's notes is now
one that binds, measured anew (a throwaway program, deleted). The break of `operands` leaving a
row form's elements out, held by `join_oracle` alone, was made again against the changed
generator and reference, and still fails it.

The checks pass after the review's changes. The review changed no code of the layer and no
`Bound` or parser node, so the stack was not measured again.

### After the build: a row `BETWEEN` that holds its operand once

**The user's decision** (26 November 2026), of the three choices step 7's finding put: a form
of its own that holds and evaluates the operand once (section 16's "a row `BETWEEN` whose
operand is evaluated once"), in place of assumption 8's copy into two comparisons.

**Built.** `RowForm::Between { operand, low, high, negated, span }`, the bounds' elements each
with its `By`, as `In`'s list holds them. `Binder::row_between` binds the operand's elements
once, then each bound's pairs as before (`` `BETWEEN` takes values of one type ``), and makes
the one form; `of_pairs` no longer takes a row `BETWEEN` into an `AND`, so it is one conjunct
of its `WHERE` or `ON`, placed in a join at the latest of its tables. `eval::row_between`
compares with the low bound, then, unless that is FALSE, with the high, through `row_side`,
which evaluates each of the operand's elements at most once, when the first pair that needs
it is reached, and keeps it for the other bound: the order of evaluation is section 4's but
for the second evaluation. In `plan/index.rs`, `row_side` is the one side of a row bound
`row_bound` made (shared now), and `row_between` gives `Gives::RowBetween(Box<[RowBound;
2]>)`, both sides on the row's first column, which the walk reads as a lower and an upper
place cut as a row bound's are, and which never leaves the filter (its upper half would
not); a first constant NULL on either side reads nothing. `choose::share` gives it a
sixteenth, as a `BETWEEN` of one value. `Bound` stays 64 bytes (the form is in
`Bound::Row`'s box).

**What changed for a statement.** The values, the refusals and the rows are as before. A row
`BETWEEN` under an `AND` is one conjunct, not two: through an index it reads the range of both
bounds as before, but its lower half no longer leaves the filter, so each row the range gives
is tested against the whole form; in a join its two halves are no longer placed apart. The
plan's `Debug` form shows `Row(Between { .. })` where it showed the `AND` of two
`Row(Compare { .. })`. Nested through its operand, the plan grows by the same amount each
level, not twice over.

**Tests.** `rows`: the plan of a row `BETWEEN` under an `AND` (one form, one conjunct), and its
`Debug` form nested 5 and 10 deep (the second less than three times the first); a correlated
scalar subquery as an element of the operand runs once a row, for `BETWEEN` and `NOT BETWEEN`
(12 runs over `w`'s six rows, 24 when each bound evaluated the operand). `row_picking`: the
range of a row `BETWEEN` as before, now with the whole conjunct in the filter, and a made read
of one (`WHERE a = (SELECT max(x) FROM v) AND (b, c) BETWEEN (1, 1) AND (5, 0)` on `(a, b)`,
its filter kept). `depth`: a row `BETWEEN` nested through its operand at the parser's limit,
30 deep. `join_oracle`'s reference places a row `BETWEEN` as one conjunct again
(`E::bound_conjuncts` splits a row `=` alone). The other tests pass unedited, but `params`'
comment and `model`'s reference comment.

**The stack.** `depth` on 1 MiB takes 4.4 s, the new shape among them. Measured with
`SQL_DEPTH_STACK_KIB` on 448 and 416 KiB, 10 runs each, the shapes that hold a row form
(`SQL_DEPTH_ONLY=row`, and `several columns` for the `UPDATE` of several columns): 10 of 10 on
each; on 160 KiB the new shape overflows, so the measurement bites. The shapes with no row form
pass through no code this change touched.

**The deliberate breaks**, each made, its tests run, and put back:

| Break | Failed |
| --- | --- |
| The operand evaluated again for the high bound | `rows`: how often a row subquery is run |
| A FALSE low bound not negated for `NOT BETWEEN` | `rows`, `model`, `sqltest::compare` |
| A NULL low bound taken as TRUE | `rows`, `row_picking`, `model`, `sqltest::compare` and `index` |
| A row `BETWEEN` taken out of the filter | `row_picking`: the made read |
| The high bound left out of the range | `row_picking`: bounds on one column |

The fourth passed at first: the walk of a one-table read never lets the form leave, whatever
its `leaves`, but a made read and a lookup take it through `shape`, which no test held. The
made read above was added for it, and fails the break.

The checks pass.
