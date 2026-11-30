# SQL expressions over a scan: design plan

This is a plan for the first section of the query planner and evaluator in `db::sql`:
a query on one table, `SELECT <items> FROM <table> [WHERE <expression>]`, read by a
scan of every row, with the expressions of the `WHERE` and of the select items bound
to columns, given types, and evaluated row by row. It is where the meaning of a value
in SQL is settled: types, NULL, comparison, collations, arithmetic, `CAST` and
parameters. It picks no index. `tables` changes in one place: the order its indexes
keep becomes a public call, so that the layer compares values as an index does.

```text
text --prepare--> Prepared --+
                              +--execute(tx)--> bind and type --> scan, filter, project --> ResultSet
                    Params --+                       |                  |
                                                     reads the schema   reads every row
```

**Status:** built, all eight steps (23 November 2026); the Implementation notes at the
end give each step's report, the choices the plan left open, what section 19 left
unchecked, the stack measured and what it changed, and the deliberate breaks. Every
assumption was confirmed the same day. Written against `5c67a43`. Section 19 says what
I read and did not check when it was written. The SQL test suite
(`docs/sql-test-suite-plan.md`, its format in `docs/sqltest.md`) was built before this
plan, but for its step 5, named transactions, built after it (23 November 2026);
section 15 says what that changes here.

What came from you (23 November 2026):

- The query planner and evaluator is built **in sections**, starting small.
- **Joins, unions and subqueries are left out** for now.
- The first interest is **table scans, index lookups and the picking of an index from
  a query's expressions**.
- **A plan for the first section**, which I put to you as expressions over a full
  scan, with index picking as the second section.

Everything else is mine. The split itself is mine too: you asked for the plan of the
first section, and I take that as leave to plan it, not as a decision on what the
section holds. What you would want to decide is listed as twenty-three
[assumptions](#assumptions), each with the other choice. **You confirmed all
twenty-three as written** (23 November 2026). Seven things the SQL layer's
plan already settled are used as they stand and not asked again (its assumptions 2,
4, 7, 8, 9 and 14, and its choice 2): the layer uses the public API of `tables` only;
the rule of names; how `?` is numbered and that a value with no parameter is an error;
a `ResultSet` owned, with private fields; unsupported parts refused, never ignored;
every refusal with a span made by the layer; and `Plan` opaque.

In short:

1. **One table, read whole.** `SELECT` of `*`, `t.*`, columns and expressions, from
   one table of the partition or one system table, with an optional alias and an
   optional `WHERE`. The executor reads every row with `Tx::rows`, keeps those whose
   `WHERE` is TRUE, and makes each result row from the select items.
2. **Typing is strict and settled when the plan is made.** Every expression has one
   of the five types of `tables`, or is a NULL with no type. Nothing converts by
   itself: `int_col = '12'`, `TRUE = 1` and `WHERE 1` are refused, and `CAST` is the
   one conversion. INTEGER against REAL is the one comparison of two types.
3. **A comparison is the index's order.** `=` and `<` give what an index of `tables`
   on the column would, by a call `tables` makes public. So a lookup by an index, in
   the next section, finds exactly the rows the scan does.
4. **NULL is three-valued**, and `WHERE` keeps a row only when its value is TRUE.
5. **A parameter is a value when the plan is made.** `create_plan` and `execute` take
   the values, so a parameter has its value's type and the plan holds the value.
6. **Errors are of two kinds**: `Type`, found when the plan is made, and `Evaluation`,
   a value that cannot be computed (an INTEGER overflow, a division by zero, a cast
   of text that is not a number), found when a row reaches it.
7. **The system tables go through the same path**, so `SELECT name FROM system.tables
   WHERE schema = ''` runs.

Eight build steps: the public comparison in `tables`; a thin slice (the scan, columns,
comparisons, `AND`, `OR`, `NOT`, `IS NULL`); the query's names and the result's;
parameters; the other predicates (`BETWEEN`, `IN`, `IS TRUE`, `COLLATE`); the values
that can fail (arithmetic, `CAST`) with the folding of constants; the random tests and
the stack; the guide and the tidy-up. Steps 1 to 4 are the small start, and 5 to 7 can
wait behind index picking if you prefer (assumption 23).

Fourteen things are easy to miss:

- **No index is used.** `WHERE id = 5` on a primary key reads every row of the table.
  Picking an index is the next section, and this one is what it is checked against.
- **A scan reads every large value of every row**, whole, whether or not the query
  names its column: `Tx::rows` gives a row's live values, each large one read from its
  own record (assumption 21).
- **The result is held in memory**, every row of it.
- **No order is promised.** There is no `ORDER BY`, and the rows come in row id order
  only because this build scans.
- **A read is not guarded at the commit**, as no read of `tables` is: a transaction
  that ran a query and then wrote commits beside a change it did not see.
- **`-0.0 = 0.0` is false, and a NaN equals itself.** REALs compare as an index orders
  them (`f64::total_cmp`), which is what a unique index already says (assumption 7).
- **`WHERE 1`, `TRUE = 1` and `int_col = '12'` are type errors**, and so is a
  parameter of the wrong type: `WHERE int_col = ?` given a TEXT value.
- **An error is raised only if the operand is evaluated**, and which operands are is
  not promised. This build goes left to right and stops when an `AND` or an `OR` is
  decided; a later one that reads by an index evaluates fewer (assumption 15).
- **A value given for no parameter is an error**, and so is a gap: `?1` and `?3` with
  three values leaves the second unused.
- **Every function is refused**, `COUNT(*)` included, and so are `LIKE` and `REGEXP`.
- **An alias hides the table's name.** After `FROM users u`, `users.id` names nothing.
- **`SELECT * FROM tables` reads the user's table `tables`**, where today it is
  refused. A name with no qualifier still never finds a system table.
- **`x IN ()` is FALSE**, for a NULL `x` too, and `x NOT IN ()` is TRUE.
- **Three tests and one deliberate break of the SQL layer's plan are rewritten**: they
  pin refusals this plan lifts (section 15).

## 1. Terms

- **The layer**: `db::sql`. **The layer's plan**: `docs/sql-layer-plan.md`.
- **Query**: a `sqlparse::ast::Query`. This plan runs one form of it.
- **Source**: the table a query reads, a table of the partition or a system table, as
  a list of columns (`tables::Column`) and a way to read its rows.
- **Bound expression**: an expression of the statement with every column a position
  in the source's row, every parameter its value, every comparison knowing how it
  compares, and its type known. `Bound` in the code.
- **Untyped NULL**: the literal `NULL`, or a parameter given `Value::Null`. It has no
  type and is taken wherever a value of any type is.
- **Constant**: a bound expression that names no column.
- **Refused**: the call returns an error and the transaction is as it was. A query
  edits nothing, so every error of this plan leaves it so.

## 2. The query

```text
SELECT item, ... FROM [system.]table [[AS] alias] [WHERE expression]

item := * | name.* | expression [[AS] alias]
```

One `SELECT`, one table. The parts of a query that are refused, `Unsupported` with
the span the layer gives each today: `DISTINCT`, a second table in `FROM`, a join, a
subquery in `FROM`, `GROUP BY`, `HAVING`, `UNION`, `ORDER BY`, `LIMIT` (assumption 1).

**The order of refusals** (assumption 20):

1. **What is not supported**, in the order written, the parts of the query and then
   the forms of its expressions (section 4), found by a walk that reads nothing. So
   `Unsupported` never depends on a schema. This changes one thing: today the system
   table is looked up before a `WHERE`, a `GROUP BY`, a `HAVING`, a `UNION`, an
   `ORDER BY` or a `LIMIT` is refused, so `SELECT * FROM other.t GROUP BY a` is
   `NoSchema` now and `Unsupported` after.
2. **The table** (section 3): `NoSchema`, `NoTable`.
3. **The select items, then the `WHERE`**, each bound from left to right: the first
   name that finds nothing, parameter with no value, or wrong type.
4. **A value given that no parameter used** (section 10).

**The other statements** stay refused. `UPDATE` and `DELETE` will use the `WHERE` of
this plan and its scan, which carries each row's id for them (section 12), and
`INSERT` its expressions; none is planned here.

## 3. Names in a query

Every lookup is in `names`, by the rule of the layer's plan (section 4 there): a
quoted name matches exactly, an unquoted one without regard to ASCII case, the exact
spelling first, several inexact `Ambiguous`.

- **The table.** With no qualifier, a table of the partition (`names::table`), else
  `NoTable`. With the qualifier `system`, a system table (`names::system_table`); any
  other qualifier is `NoSchema`.
- **The name it goes by in expressions**: its alias if it has one, else its stored
  name (`tables` for `system.tables`). An alias hides the name (assumption 19).
- **A column**, `c`: found among the source's columns, in order, else `NoColumn`.
- **A qualified column**, `t.c`: the qualifier is matched by the rule against the one
  name the table goes by, else `NoTable` with the qualifier's span; then `c` as above.
  `s.t.c` does not parse.
- **`*`** is every column of the source in order; **`t.*`** the same, its qualifier
  matched as a column's. Either can be written beside other items, and more than
  once: `SELECT *, *` gives each column twice.
- **A collation**, after `COLLATE`: `names::collation`, as in `CREATE TABLE`.

A select item's alias names the result's column and nothing else: the `WHERE` cannot
use it.

## 4. Expressions and their types

Every expression is given a type when the plan is made: INTEGER, REAL, TEXT, BLOB or
BOOLEAN, or none for an untyped NULL. Nothing is converted to fit (assumption 4). An
untyped NULL is accepted wherever the table says a type is wanted.

| Form | Operands | Gives |
| --- | --- | --- |
| `NULL` | | No type |
| `TRUE`, `FALSE` | | BOOLEAN |
| An integer, a REAL, a string, a blob | | INTEGER, REAL, TEXT, BLOB |
| A parameter | | Its value's type (section 10) |
| A column | | The column's type |
| `=` `<>` `<` `<=` `>` `>=` | Two of one type, or an INTEGER and a REAL (section 6) | BOOLEAN |
| `AND`, `OR`, `NOT` | BOOLEAN | BOOLEAN |
| `IS [NOT] NULL` | Any | BOOLEAN, never NULL |
| `IS [NOT] TRUE`, `IS [NOT] FALSE` | BOOLEAN | BOOLEAN, never NULL |
| `[NOT] BETWEEN low AND high` | As `<=` takes them, the operand with each bound | BOOLEAN |
| `[NOT] IN (list)` | As `=` takes them, the operand with each element | BOOLEAN |
| `+` `-` `*` `/` | INTEGER or REAL, each | INTEGER if both are, else REAL |
| Unary `-` | INTEGER or REAL | The same |
| `COLLATE name` | TEXT | TEXT |
| `CAST(.. AS type)` | Section 8's table | The type |
| `WHERE` | BOOLEAN | |

- **BOOLEAN is a type of its own** (decided in `docs/sql-types-plan.md`). What follows
  from it here is mine (assumption 5): `WHERE` takes a BOOLEAN and not a number, a
  BOOLEAN is compared only with a BOOLEAN, and takes no arithmetic.
- **`<` on a BOOLEAN or a BLOB** is allowed, in the index's order: false before true,
  and bytes (assumption 12).
- **With an untyped NULL**: a comparison, an `AND`, an `OR` or a `NOT` gives a
  BOOLEAN; arithmetic gives the other operand's type, or none if both are untyped; a
  cast gives its type.

**Refused, `Unsupported` at the form's span** (assumption 3): a function call of any
name, `LIKE`, `REGEXP`, a scalar subquery, `EXISTS`, `IN (subquery)`.

## 5. NULL and logic

Three values: TRUE, FALSE and NULL (assumption 11).

- A comparison or an arithmetic operator with a NULL operand gives NULL, and so does a
  cast of one.
- `NOT NULL` is NULL. `AND` is FALSE if any operand is FALSE, else NULL if any is
  NULL, else TRUE. `OR` is TRUE if any operand is TRUE, else NULL if any is NULL, else
  FALSE.
- `IS NULL`, `IS TRUE` and `IS FALSE`, and their `NOT` forms, are never NULL:
  `NULL IS NOT TRUE` is TRUE and `NULL IS FALSE` is FALSE.
- `x BETWEEN low AND high` is `x >= low AND x <= high`, and `NOT BETWEEN` its `NOT`.
- `x IN (a, b, ...)` is TRUE if `x = e` is TRUE for an element, else NULL if `x` or
  an element is NULL, else FALSE. `NOT IN` is its `NOT`. With an empty list it is
  FALSE and `NOT IN` TRUE, whatever `x` is, a NULL included.
- **`WHERE` keeps a row whose value is TRUE**, and drops one whose value is FALSE or
  NULL.

## 6. Comparison

**Two values of one type compare as an index of `tables` on a column of that type
orders them** (assumption 7): INTEGERs as numbers, REALs by `f64::total_cmp`, BOOLEAN
false first, BLOBs as bytes, TEXT by a collation. The layer does not write that order
a second time: it calls `tables` for it.

What the REAL order means for a query:

- `-0.0 = 0.0` is FALSE and `-0.0 < 0.0` TRUE. A unique index of `tables` already
  holds the two as two keys.
- A NaN equals a NaN of the same bits. One with its sign clear is above every number,
  the infinity included, and one with its sign set below every number.

*The other choice* is numeric equality: `-0.0 = 0.0`, and every NaN one value above
every number, as PostgreSQL has it. Then `=` and a unique index disagree about the
zeros, and the next section has to widen an index's bounds at zero and read two
ranges for a NaN. With the index's order, the value of a comparison between two of
one type is an index's bound unchanged. (A comparison of an INTEGER with a REAL is
not, under either choice: section 18.)

**An INTEGER against a REAL** is compared exactly, as numbers, never by converting
one to the other (assumption 8): `9007199254740993 = 9007199254740992.0` is FALSE,
where a conversion to REAL would make it TRUE. To keep `=` transitive beside the REAL
order, an INTEGER stands where the REAL of its exact value would in that order, and
the INTEGER 0 is the positive zero: `0 = 0.0` is TRUE, `0 = -0.0` FALSE and
`0 > -0.0` TRUE. An INTEGER is below a NaN with its sign clear and above one with it
set. `tables` never compares the two types, so this is the layer's own function.

**The collation of a TEXT comparison** (assumption 10). Each TEXT operand has a
collation from one of three places: *written*, if the operand is `expr COLLATE name`;
*its column's*, if the operand is a column; or *none* (a string, a parameter, a
cast). Then:

1. A written collation is used. Two written ones must be the same name, else
   `Invalid` at the second.
2. Otherwise a column's is used. Two columns of different collations are `Invalid`,
   at the comparison: write `COLLATE`.
3. Otherwise `binary`.

`BETWEEN` is two comparisons and `IN` one for each element, each by the rule. A
system table's TEXT columns have the collation `binary`. A `COLLATE` on an operand
that is not TEXT is a `Type` error. Outside a comparison a `COLLATE` changes nothing,
and is accepted: in a select item, `SELECT name COLLATE nocase` gives `name`
(assumption 22).

**The call in `tables`** (assumption 9). `compare_value` in `tables/index.rs` is the
order, and it is `pub(crate)`; `Collations::get` is too. The layer is in the same
crate, so calling either would compile, and the layer's rule that it uses the public
API alone is kept by convention only. So step 1 adds a public call, and the layer
calls that and nothing private:

```rust
impl Collations {
    /// How `a` and `b` compare in an index on a column of their type: NULL first,
    /// INTEGERs as numbers, REALs by `total_cmp`, BOOLEAN false first, BLOBs as
    /// bytes, and TEXT by the collation named `collation`, or as bytes with `None`.
    /// `None` if the two are of two types, or are TEXT and the set has no collation
    /// of that name.
    pub fn compare(&self, collation: Option<&str>, a: &Value, b: &Value) -> Option<Ordering>;
}
```

It is `compare_value` given a name in place of the collation. A bound comparison
holds the stored name of its collation, and the executor calls this for each row,
which finds the collation by its name each time, in a map of a few entries. Step 8's
report lists every item of `tables` that `src/sql/` names, each against its `pub`.

## 7. Arithmetic

`+`, `-`, `*`, `/` and unary `-`, on INTEGER and REAL (assumption 13).

- **INTEGER with INTEGER** gives an INTEGER. A result outside `i64` is an
  `Evaluation` error, and so is a division by zero. `/` drops the fraction, toward
  zero: `7 / 2` is 3 and `-7 / 2` is -3.
- **With a REAL**, the INTEGER becomes the nearest REAL and the result is a REAL.
- **REAL arithmetic never fails.** It is IEEE 754: `1.0 / 0.0` is the infinity and
  `0.0 / 0.0` a NaN, both of which a REAL column can hold.
- **Unary `-`** of an INTEGER fails only for the smallest (`- -9223372036854775808`);
  of a REAL it changes the sign, so `-0.0` is the negative zero.

*The other choice* is SQLite's: an INTEGER result that overflows becomes a REAL, and
a division by zero gives NULL.

## 8. `CAST`

A cast of NULL is NULL, of the cast's type. "Type error" is refused when the plan is
made; "or an error" is an `Evaluation` error at the row (assumption 14). The BOOLEAN
and BLOB columns are those `docs/sql-types-plan.md` (section 5) recommended.

| From | To INTEGER | To REAL | To TEXT | To BLOB | To BOOLEAN |
| --- | --- | --- | --- | --- | --- |
| INTEGER | Itself | The nearest REAL | Its digits, with `-` if negative | Type error | Zero is false, anything else true |
| REAL | The fraction dropped, toward zero; a NaN, an infinity or a value outside `i64` is an error | Itself | The shortest text that reads back as the same REAL, written as the dialect writes one (`1.0`, `1e300`, `-0.0`); `NaN`, `inf`, `-inf` | Type error | Zero of either sign is false, anything else true, a NaN included |
| TEXT | An optional `+` or `-` and digits, the whole text, inside `i64`, or an error | An optional sign and an integer or a REAL as the dialect writes one (`1`, `1.5`, `1e3`), the whole text, or an error | Itself | Its UTF-8 bytes | `true` or `false` in any ASCII case, or an error |
| BLOB | Type error | Type error | Its bytes if they are UTF-8, or an error | Itself | Type error |
| BOOLEAN | 1 or 0 | Type error | `true` or `false` | Type error | Itself |

Text with a space before or after is not a number: `CAST(' 1' AS INTEGER)` is an
error. `CAST('NaN' AS REAL)` is an error too, so a NaN's text does not read back.

## 9. Evaluation

- **An expression is evaluated for a row** from the row's values, by a walk of the
  bound expression.
- **An error is raised if and only if the operand that fails is evaluated**
  (assumption 15). Which operands are evaluated is not promised by the dialect. This
  build evaluates the operands of an `AND` and an `OR` from left to right and stops
  when the result is decided: `x <> 0 AND 10 / x = 2` does not divide by zero, and
  `10 / x = 2 AND x <> 0` does. A build that reads by an index never evaluates the
  rows it skips, so a query that fails here can give rows there.
- **A query that fails gives no rows**: the error is the call's result, and the rows
  read before it are dropped.
- **Constants are folded when the plan is made.** A constant expression that
  evaluates is replaced by its value; one that fails is left as it is, and fails if a
  row reaches it. So the folding cannot be seen: `WHERE 1 / 0 = 1` on a table with no
  rows gives no rows and no error, with it or without. `create_plan` therefore never
  gives an `Evaluation` error. The next section takes an index's bounds from the
  folded values.
- **The select items are evaluated only for a row the `WHERE` kept.**

## 10. Parameters

The rules are those the layer's plan put down for later (its assumption 7, which you
confirmed), built now:

- **Numbering.** `?N` is parameter N. A bare `?` takes the number after the largest
  so far in the statement's text, the first being 1. So `?, ?5, ?` are 1, 5 and 6.
- **Values.** `Params::positional` gives the values of 1, 2 and on; `.named` gives a
  named parameter's, by its whole name (`:a`, `@a` and `$a` are three).
- **A parameter with no value is an error**, at the parameter's span.
- **A value no parameter uses is an error**, found after everything else. A gap is
  one: with `?1` and `?3` and three values, `?2` is unused (assumption 17).
- **A parameter is a constant of its value's type** (assumption 6), and a
  `Value::Null` an untyped NULL. The plan is made with the values: a value of the
  wrong type is a `Type` error from `create_plan`, and the plan holds the value.

*The other choice* for the last: a parameter's type inferred from where it stands
(`int_col = ?` wants an INTEGER) and its value checked when the plan runs. It lets a
plan be made without values and kept across them, which this build does not do, and
it needs a rule for a parameter with nothing beside it (`SELECT ? FROM t`).

`Params::check_none` goes: every statement checks its parameters by these rules, and
a schema statement, which has none, refuses any value as unused.

## 11. The result

`ResultSet` stays owned and in memory (the layer's plan, assumption 8), and gains the
types of its columns (assumption 18):

- `columns()`: a name for each select item, a `*` giving one for each column. A
  column's is its stored name. An item with `AS` has its alias as written. Any other
  expression has its own text, as written in the statement (`a + 1`, `CAST(a AS
  TEXT)`), so the planner is given the statement's text. Two columns can have one
  name.
- `types()`, new: for each column `Some` of its type, or `None` for an expression
  with no type (`SELECT NULL FROM t`). A value in the column is of that type or NULL.
- `rows()`, `len()`, `is_empty()`, `rows_changed()` as today; a query changes 0.

## 12. The plan and the executor

```rust
/// A query on one source.
Node::Scan {
    source: Source,          // Table(tables::Table) or System(SystemTable)
    filter: Option<Bound>,   // BOOLEAN, or an untyped NULL
    output: Vec<Output>,     // a name, a type and a Bound, a result column each
}

enum Bound {
    Const(Value),
    Column(usize),                                   // a position in the source's row
    Not(Box<Bound>),
    Negate { operand: Box<Bound>, span: Span },
    Logical { op: LogicalOp, operands: Vec<Bound> }, // flat, as the parser gives it
    Compare { op: CompareOp, left: Box<Bound>, right: Box<Bound>, by: By },
    Between { operand: Box<Bound>, low: Box<Bound>, high: Box<Bound>, negated: bool, by: [By; 2] },
    In { operand: Box<Bound>, list: Vec<(Bound, By)>, negated: bool },
    IsNull { operand: Box<Bound>, negated: bool },
    IsBoolean { operand: Box<Bound>, value: bool, negated: bool },
    Arithmetic { op: ArithmeticOp, left: Box<Bound>, right: Box<Bound>, span: Span },
    Cast { operand: Box<Bound>, to: Type, span: Span },
}

/// How a comparison compares.
enum By {
    /// Two values of one type, TEXT by the collation of this stored name.
    Index(Option<String>),
    /// An INTEGER and a REAL, exactly.
    Numbers,
}
```

- **`Node::SystemScan` goes**: a read of a system table is a `Scan` whose source is
  one, with no filter and its columns as the output (assumption 2).
- **`BETWEEN` and `IN` stay nodes**, and evaluate their operand once. Rewritten as
  comparisons they would repeat it, and a chain such as `a BETWEEN b AND c BETWEEN d
  AND e ...`, which the parser takes 127 long and which passes the types on BOOLEAN
  columns, would double at each level.
- **A node that can fail carries its span**, for the `Evaluation` error.
- **`COLLATE` leaves no node**: it is used by the comparison above it and gone.
- **The types are not stored.** The binder returns each expression's type and where
  its collation came from beside the `Bound`, and keeps the type of each output.
- **The `Debug` form of a `Plan`** shows the source, the filter and the outputs. The
  next section's tests read the index picked from it.

**The executor.** For a table of the partition, `Tx::rows(&table, 0)`: every row in
row id order, each with its id and its live values in the order of `Table::columns`.
For a system table, its rows made whole, as today. The scan gives `(Option<u64>,
Vec<Value>)`, the id `None` for a system table, so that `UPDATE` and `DELETE` can
take the same scan later. For each row: the filter, and if it is TRUE each output,
pushed to the result. The evaluator borrows a column's value from the row and does
not copy it for a comparison.

**What a query costs.** One read of the table's schema by the planner, then the whole
rows record and the record of every large value in it (assumption 21). A system table
costs what it does today, and its filter is applied to rows already made.

**The stack.** The binder, the evaluator and the derived `Debug`, `Clone` and
`PartialEq` of `Bound` all recurse on the expression, whose height the parser bounds
at 128 (`MAX_EXPR_HEIGHT`). The layer's plan left their stack use to be measured when
expressions came (its section 5), and in the parser it was the derived traits that
outgrew the margin first. Step 7 measures it as the parser's test does (section 15).
The remedies if it does not fit are the parser's: an arm of a recursive `match` that
is one call, and boxes in place of values in the frames.

## 13. Errors

Two new variants of `sql::Error`, and one reshaped (assumptions 16 and 17). The
names and shapes are mine.

| Variant | When |
| --- | --- |
| `Type { what, found, span }` | An expression of the wrong type, found when the plan is made. `what` is a `&'static str` saying what was wanted (`` `WHERE` takes a BOOLEAN ``, `` `+` takes two numbers ``, `` `=` takes two values of one type ``, `a cast of BLOB to INTEGER`). `found` is the types of the operands in order, `None` for an untyped NULL. The span is the operand's when one operand is wrong, the whole form's when two disagree |
| `Evaluation { what, span }` | A value that cannot be computed, found when a row reaches it: `integer overflow`, `division by zero`, a cast whose value does not convert. The span is the form's |
| `Parameter { kind, name, span }` | In place of `Parameters { expected, given }`. `kind` is `NoValue` (a parameter of the statement with no value, at its span) or `Unused` (a value no parameter used, no span). `name` is the parameter as numbered or named: `?2`, `:a` |

`Unsupported`, `Name` and `Invalid` are used as they are: `NoTable` for a qualifier
that names nothing in `FROM`, `NoColumn`, `NoCollation`, `Ambiguous`, and `Invalid`
for two collations in one comparison.

## 14. The source

- `src/model/tables/schema.rs`: `Collations::compare`. `compare_value` stays where it
  is and is what it calls.
- `src/sql.rs`: the documentation; the statement's text given to the planner.
- `src/sql/error.rs`: the three variants.
- `src/sql/params.rs`: the numbering and the lookups; `check_none` removed.
- `src/sql/result.rs`: `types()`.
- `src/sql/names.rs`: a column among a source's, and a qualifier against the name the
  table goes by.
- `src/sql/expr.rs`: `Bound`, `By`, and the `Debug` forms. `src/sql/expr/bind.rs`:
  the walk for unsupported forms, and binding (names, parameters, types, collations,
  folding). `src/sql/expr/eval.rs`: evaluation, the three-valued logic, comparison
  (the INTEGER and REAL function included) and arithmetic. `src/sql/expr/cast.rs`:
  section 8's table.
- `src/sql/plan.rs`: `Node::Scan` in place of `SystemScan`. `src/sql/plan/query.rs`:
  the query's form, its source and its outputs.
- `src/sql/system.rs`: unchanged, but for what `Source` needs of it.
- `src/sql/exec.rs`: the scan.
- `src/sql/tests/`: section 15.

The layer still names `sqlparse`, `model::tables` and `magoi` alone.

## 15. Tests

In `src/sql/tests/`, on the simulated cluster. SQL writes no row yet, so every test
fills its tables through `tables::Tx::insert`. Error tests assert the variant and the
span. A new helper in `support.rs` runs a query and gives its rows.

- `select`: the form of a query. `*`, `t.*`, columns in another order, a column
  twice, `*` beside items; an alias on the table, and the table's name refused behind
  it; `t.c` and a qualifier that names nothing; the rule of names over columns, quoted
  and not, with `Ambiguous` from columns made through the Rust API; a table with a
  dropped column and one added; a system table with a column list, an alias and a
  `WHERE`; each refused part of a query, and each refused form of an expression,
  before any name is looked up; the names and the types of the result's columns; a
  large value read through a query; rows the transaction itself inserted; the plan's
  `Debug` form; `create_plan` reading and editing nothing.
- `types`: every row of section 4's table, for every pair of types, the untyped NULL
  included: accepted with its result type, or `Type` with its `found` and its span.
- `logic`: the truth tables of `NOT`, `AND` and `OR` over the three values, with
  three and four operands too; the six `IS` forms; `WHERE` keeping TRUE alone;
  `BETWEEN` and `IN` with NULLs in every place, and the empty list.
- `compare`: each type's order against values in a table; the REAL cases (the zeros,
  NaNs of both signs, the infinities); INTEGER against REAL at 2^53, at the ends of
  `i64`, at the zeros and against NaNs, and that `=` is transitive over a set of such
  values; the collation rule, every row, with a column of each of the two collations;
  and each comparison against the table's index read with `index_range`, the same rows.
- `arithmetic`: each operator on each pair of types; overflow at each end, for each
  operator and for unary `-`; division, its rounding and by zero; the REAL results
  that are an infinity or a NaN.
- `cast`: every cell of section 8's table, and the text that is nearly a number
  (spaces, `+`, `1e999`, `0x10`, an empty string).
- `params`: the numbering; named ones and their prefixes; a value of each type and a
  NULL; `NoValue`, `Unused`, a gap; a value of the wrong type; one `Prepared` run with
  two sets of values; values given to a schema statement.
- `model` (step 7): random typed expressions over a small table of every type, with
  NULLs, the REAL edge values and both collations. Two checks:
  - **A reference evaluator, written apart** from the layer's, on the test's own
    values: the same rows, or the same error.
  - **The partition check**: for a random BOOLEAN `e`, the rows of `WHERE e`, of
    `WHERE NOT (e)` and of `WHERE (e) IS NULL` are each row of the table exactly
    once, or all three queries fail.
- `depth` (step 7): the tallest trees the parser gives that pass the types (a chain
  of 127 `+`, one of 127 `BETWEEN` on BOOLEAN columns, and `NOT`, unary `-` and
  `CAST` each nested to the parser's limit; parentheses leave no node, so they add
  nothing here), each planned, run, formatted with `{:?}` and `{:#?}`,
  cloned, compared and dropped, on a thread of 1 MiB; and the report says which of
  512, 448 and 384 KiB it passes on, 10 runs each.

In `src/model/tables/tests/`: `Collations::compare` against `reference_cmp`, the
order the tests wrote apart from `compare_value`, over random values of each type and
both collations; `None` for two types and for a collation the set lacks.

**Script files of the SQL test suite.** The suite (`docs/sql-test-suite-plan.md`,
its format in `docs/sqltest.md`) was built before this plan, but for its step 5,
named transactions, built after it (23 November 2026). With each step:

- **A case that is a statement and its result is written as a script file**, in the
  folders that plan's section 9 lists for the step: `select/`, `logic/` and
  `compare/` with step 2; the rest of `select/`, and the types in `@columns`, with
  step 3; `params/` with step 4; the other predicates with step 5; `arithmetic/` and
  `cast/` with step 6. That is most of `select`, `logic`, `compare`, `arithmetic`,
  `cast` and `params` above, and they are then not written a second time in Rust.
  This is my reading of building the suite first; say if you want both.
- **What a script cannot hold stays a Rust test**: `types` over every pair of types,
  a comparison against `index_range`, `create_plan` and the plan's `Debug` form,
  `model`, `depth`, and the tests of `Collations::compare` in `tables`.
- **A file holds a few dozen tests at most**: each test is a partition on its
  file's cluster, and a test grows dearer as partitions gather (the suite plan's step
  1).
- **The rewrites below reach the suite too**, and are made with them:
  - With steps 2 and 3, `refused/query.sqltest`'s `the-parts-of-a-query` refuses a
    column list (`SELECT name FROM system.tables`), `*, *`, an alias, `SELECT * FROM
    t` and a `WHERE`, each of which then runs: those steps leave it (a test stops at
    its first failing step), and the refusals that stay (`DISTINCT`, a second table, a
    join, a subquery in `FROM`, `GROUP BY`, `HAVING`, `UNION`, `ORDER BY`, `LIMIT`)
    stay in it. Its `the-first-part-written-is-refused`, which pins the order of the
    refusals, has three statements that then run or are refused later (a column list
    on `t`, an alias with a `WHERE`, a `WHERE` before `GROUP BY`): each is written
    again with a part that stays refused. `schema/names.sqltest`'s
    `a-table-called-tables` reads the user's table. `refused/query.sqltest`'s
    `a-table-that-is-not-there-before-a-where` stays `NoTable`. In the runner's own
    tests, `bless`'s file blesses `SELECT a, b FROM t` to `Unsupported "a column
    list"`, which then runs.
  - With step 4, values given to a statement with no parameters are `Parameter`,
    `Unused`: `refused/statements.sqltest`'s `unsupported-comes-before-parameters`;
    in the runner's own tests, the `@params` cases of `must_fail::inserts_and_params`
    and of `must_pass`, `format::every_form_is_read`, and `bless`'s file, whose
    `@params` step is blessed to `Parameters`.
- **The runner learns each new variant of `sql::Error`** with the step that adds it:
  `Type` with step 2, `Parameter` in place of `Parameters` with step 4, `Evaluation`
  with step 6. Each is a `Variant`, the form of its detail (section 13's fields:
  `Type`'s `what` then the types found, `NULL` for none; `Parameter`'s kind then the
  parameter, `?2` or `:a`; `Evaluation`'s `what`), and its span, in `src/sqltest/`
  as `.claude/rules/sqltest.md` lists, with tests in its `format` and `must_fail`.
- **`ResultSet::types`** (step 3) is what lets `@columns` carry types: the runner
  then compares them, where it failed them as not built before step 3 (`must_fail`'s
  `types-in-columns` pinned that, and was rewritten), and a blessing writes them. An
  `@columns` without types still passes.

**Tests that are rewritten**, since they pin what this plan lifts:

- `system::every_other_form_of_query_is_refused`: its rows for a column list, `*`
  beside a name, `x.*` (now `NoTable`), `*, *`, an alias, a `WHERE`, `SELECT * FROM
  t`, and `SELECT * FROM nothing` (now `NoTable`). The rows for `DISTINCT`, a second
  table, a join, `GROUP BY`, `HAVING`, `UNION`, `ORDER BY`, `LIMIT` and a subquery in
  `FROM` stay.
- `system::a_user_table_called_tables`: `SELECT * FROM tables` reads the user's
  table.
- `pipeline::values_given_to_a_statement_with_no_parameters_are_refused`: the error
  is `Parameter`, `Unused`.
- The layer's plan lists a deliberate break, "a `WHERE` on a system table let
  through". No test fails for it after this plan.

**Deliberate breaks**, each made, seen to fail a test, and put back (touching the
file after): `WHERE` keeping a NULL; `AND` of FALSE and NULL giving NULL; `NOT IN`
with a NULL element giving TRUE; `IN ()` of a NULL giving NULL; a REAL compared by
`==`; an INTEGER converted to a REAL before a comparison; a column's collation left
out of a comparison; two columns' collations taken from the left; INTEGER addition
that wraps; a `Type` check let through (a BOOLEAN with an INTEGER); a bare `?` given
its own count in place of the number after the largest; an unused value let through;
a constant that fails raised when the plan is made; and an alias that leaves the
table's name usable.

## 16. Documentation

- `docs/client/sql.md`: the opening and section 1 (a query runs); section 3 (the
  `Params` row, `ResultSet::types`, the three variants); section 4 (`SELECT`, and
  what of a query is refused); a new section on expressions (the types, NULL,
  comparison with the REAL order and the collation rule, arithmetic, the cast table,
  when an error is raised); section 6 (a system table takes a column list and a
  `WHERE`); section 8 (what it does not do) and section 9 (rule 3, on parameters).
  Its snippets run on a `Magoi::local` system, as the guide's rule says.
- `docs/client/introduction.md`, section 4: the calls of `db::sql`.
- `docs/client/tables.md` and `.claude/rules/tables.md`: `Collations::compare`.
- `.claude/rules/sql.md`: this plan among its paths, the new files, `Node::Scan`, the
  steps for adding a form of expression, and "Adding a statement" without
  `check_none`.
- `.claude/rules/sqlparse.md` and `docs/sqlparse.md`: where they say no query planner
  is built, and where they leave a value's meaning to the layer.
- `AGENTS.md`: the Architecture index's line for the parser, the client guide's
  description of `sql.md`, the "Keeping it current" row for `sql` (expressions and
  their rules), and this plan among the built ones.
- `docs/sqltest.md` and `.claude/rules/sqltest.md`: the three variants and the
  forms of their details, the types in `@columns`, and the folders the steps add.
- `docs/remaining_work.md`: section 18's list.

## 17. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo
fmt`. No step makes a commit. The SQL test suite is built: a step's tests include
its script files (section 15), which `cargo test -p db sqltest` runs.

1. **The comparison, in `tables`.** Nothing of `sql`.
   - Code: `Collations::compare`.
   - Tests: against `reference_cmp`.
   - Done when: the checks pass.
2. **The thin slice.** A query on one table or one system table, with `*` and bare
   columns as its items, and a `WHERE` of literals, columns, the six comparisons,
   `AND`, `OR`, `NOT` and `IS [NOT] NULL`.
   - Code: `expr.rs` with these forms, the binder (the walk for unsupported forms,
     names, types, the column's collation), the evaluator, the INTEGER and REAL
     comparison, `Error::Type`, `Node::Scan`, the scan, `names` for a column.
   - Tests: `select` for these forms, `types`, `logic` and `compare` for what is
     built; the three rewrites; the breaks that apply.
   - Done when: the checks pass, and `SELECT a, b FROM t WHERE a = 1 AND b IS NOT
     NULL` and `SELECT name FROM system.tables WHERE schema = ''` are tests.
3. **The query's names and the result's.** An alias on the table, `t.c`, `t.*`,
   expressions as select items with `AS`, and `ResultSet::types`.
   - Tests: the rest of `select`.
4. **Parameters.** Section 10, and `Error::Parameter`.
   - Tests: `params`.
   - Done when: the checks pass. This is the end of the small start.
5. **The other predicates.** `BETWEEN`, `IN (list)`, `IS [NOT] TRUE` and `FALSE`,
   `COLLATE` and the whole collation rule.
   - Tests: the rest of `logic`, `types` and `compare`.
6. **The values that can fail.** Arithmetic, unary `-`, `CAST`, `Error::Evaluation`,
   and the folding of constants.
   - Tests: `arithmetic`, `cast`, and the folding (a constant that fails, on a table
     with rows and on one with none).
7. **The random tests and the stack.** `model` and `depth`.
   - Done when: the checks pass, the report gives the stack sizes the depth test
     passes on, and every deliberate break of section 15 has been made and put back.
8. **The guide and the tidy-up.** Section 16, with the snippets run, and the list of
   what `src/sql/` names in `tables`.

## 18. What comes after, and later

**The next section, index picking**, is not designed here. What this plan leaves for
it:

- `Logical { op: And, .. }` is one flat list, so the conjuncts of a `WHERE` are its
  operands.
- A `Compare` between a `Column` and a `Const` holds the column's position, the
  folded value, and the collation it compares by, which an index on the column can be
  checked against.
- For a comparison of two of one type (`By::Index`), the value is a bound of
  `Tx::index_range` as it stands, since the comparison is the index's order.
- For an INTEGER against a REAL (`By::Numbers`) it is not: an index's key is checked
  against its column's type and refuses the other. `real_col > 5` and `int_col = 1.5`
  need the constant turned into a bound of the column's type, rounded the right way,
  past 2^53 too, or the index left unused for them. That is the next section's to
  design.
- The scan is its oracle, for every query that does not fail (section 9).
- `tables` has no estimate of a range's size: `index_len` counts a whole index. So
  the picking will be by rule, not by cost, unless `tables` gains one.

**After that**, in an order to choose: `ORDER BY`, `LIMIT` and `OFFSET` (an index can
give the order); `INSERT`, `UPDATE` and `DELETE`, on this plan's expressions and
scan; functions and `LIKE`; aggregates, `GROUP BY` and `DISTINCT`; joins; subqueries;
`UNION`.

**Later, and not part of this plan:**

- **A scan of chosen columns** in `tables`, so that a query reads only the large
  values it names.
- **A result read as the caller asks**, in place of one held in memory.
- **A comparison resolved once**, in place of a collation found by name for each row.
- **A filter taken into the read of a system table**, so that `WHERE table_name =
  't'` reads one schema.
- **Running a query on a `tables::View`.**
- **A parameter's type from where it stands**, and with it plans kept across values.
- **A scenario in the load tool.**
- **A suite of SQL tests in script files** was listed here. It has a plan of its own
  now, `docs/sql-test-suite-plan.md`, built before this one but for its step 5,
  built after it (section 15).

## 19. What I checked

**Read:** `src/sql.rs`, `params.rs`, `result.rs`, `exec.rs`, `plan.rs`,
`plan/query.rs`, `names.rs`, `error.rs`, and `system.rs` to line 140;
`sqlparse/src/ast.rs` for `Query`, `Select`, `SelectItem`, `TableRef`, `Expr`,
`ExprKind`, `Parameter`, `DataType`, `BinaryOp` and `Ident`; in `tables`, `Type` and
`Value` in `value.rs`, `compare_value`, `prefix`, `IndexRows` and the end of
`Ix::range` in `index.rs`, `Collations` in `schema.rs` with `Schema`'s `live` and
`live_slots`, the signatures of `Tx`'s reads and writes in `handle.rs` with
`values_in`, `live_values`, `rows_in` and `Rows`, and `Table`'s calls in `tables.rs`;
the `Collation` trait in `collections/strings.rs`; `reference_cmp` in
`tables/tests/support.rs`, which takes `nocase` as a flag; `.claude/rules/sql.md`,
`tables.md`, `sqlparse.md` and `model.md`; the layer's plan, sections 1 to 5 and 9 to
15 and its assumptions; `docs/sql-types-plan.md`, sections 5 and 9;
`docs/sql-dml-plan.md`, section 9; `docs/sqlparse.md` from "Expressions" to the end;
`docs/client/sql.md`, the opening, section 1, section 3 and from section 4's last
paragraphs to rule 5 of section 9; in `src/sql/tests/`, the names of the tests of
`pipeline.rs` and `system.rs`, and the three tests section 15 rewrites.

**Run:** searches for the public items of `tables` and for the tests that assert
`Unsupported` or `Parameters`. Nothing was compiled.

**Not checked:**

- The stack any of it takes. Step 7 measures it.
- That Rust's shortest form of an `f64` (`{:?}`) is always text the dialect reads as
  a REAL (`1e300`, `1e-7`). Section 8's REAL to TEXT rests on it.
- That a table always has a live column, so that `*` is never empty.
- What a row of many large values costs to read, in numbers.
- The other tests of `src/sql/tests/` (`names`, `create_table`, `indexes`,
  `concurrent`, `support`) for anything else this plan changes; `system.rs` past line
  140; the middle of `docs/client/sql.md` section 4.
- Whether the span of a parenthesised select item includes its parentheses in every
  case, which is what its result column would be named.
- That the parser's tallest type-valid trees are the ones section 15 names; the
  numbers there are from `.claude/rules/sqlparse.md`, not from a run.

## Assumptions

You confirmed all twenty-three as written on 23 November 2026. Each is what the plan
above builds, with the other choice that was put to you. None is open.

1. **The query is one `SELECT` on one table with an optional `WHERE`**, and
   `DISTINCT`, joins, subqueries, `GROUP BY`, `HAVING`, `UNION`, `ORDER BY` and
   `LIMIT` are refused. *Other choice:* take `ORDER BY` and `LIMIT` now, sorted in
   memory. I left them for a section of their own because an index can give the
   order, which belongs with picking one.
2. **The system tables are read through the same scan**, with a column list, an
   alias and a `WHERE`. *Other choice:* leave them at `SELECT *` until a later
   section.
3. **The forms of expression that run are those of section 4's table**, and
   functions, `LIKE`, `REGEXP` and every subquery form are refused. *Other choice:*
   `LIKE` now, since an index can serve a prefix.
4. **Nothing converts by itself**: operands of two types are a `Type` error, and
   `CAST` is the one conversion. *Other choice:* convert as SQLite does (`int_col =
   '12'` compares numbers), which needs its rules of affinity.
5. **`WHERE`, `AND`, `OR` and `NOT` take a BOOLEAN and never a number, and a BOOLEAN
   is compared only with a BOOLEAN.** This follows BOOLEAN being a type of its own;
   the readings are mine. *Other choice:* take a number as a truth value in `WHERE`.
6. **A parameter has its value's type, when the plan is made.** *Other choice:*
   section 10's.
7. **REALs compare as an index orders them** (`total_cmp`): `-0.0 = 0.0` is FALSE and
   a NaN equals itself. *Other choice:* numeric equality, section 6's.
8. **An INTEGER and a REAL compare exactly, the INTEGER 0 as the positive zero.**
   *Other choices:* refuse the comparison, so that a `CAST` is written; or convert the
   INTEGER to the nearest REAL, which is wrong past 2^53.
9. **`tables` gains `Collations::compare`**, the index's order under a collation's
   name, and the layer calls nothing private. *Other choices:* a public comparison of
   two strings alone, the layer writing the other four types' order again; or
   `Collations::get` made public and the layer naming `collections::Collation`.
10. **The collation of a comparison**: written, then a column's, then `binary`, with
    two that differ refused. *Other choice:* the left operand's, as SQLite has it.
11. **NULL is three-valued, and `x IN ()` is FALSE for a NULL `x`.** *Other choice:*
    `NULL IN ()` is NULL.
12. **`<` is allowed on a BOOLEAN and on a BLOB**, in the index's order. *Other
    choice:* `=` and `<>` alone for the two.
13. **An INTEGER overflow and an INTEGER division by zero are errors, and REAL
    arithmetic is IEEE and never fails.** *Other choice:* section 7's.
14. **The casts of section 8's table.** *Other choices:* no cast between a BOOLEAN
    and a number; a NaN or an infinity read from text.
15. **An error is raised only if the operand is evaluated, the order of evaluation is
    not promised, and folding cannot be seen.** *Other choice:* a constant that fails
    is an error when the plan is made, so `create_plan` reports it, and a query on an
    empty table can fail.
16. **`Error::Type` and `Error::Evaluation`**, as section 13 has them. *Other
    choice:* both as `Invalid`, with a longer `what`.
17. **`Error::Parameter { kind, name, span }` takes the place of `Parameters`, and a
    gap in the numbers is an unused value.** *Other choice:* keep the counts, and let
    a gap pass.
18. **A result column with no alias is named by its expression's text, and
    `ResultSet::types()` gives each column's type.** *Other choices:* a fixed name
    for an expression (`?column?`), or a numbered one (`column2`).
19. **An alias hides the table's name, and a qualifier is matched by the rule of
    names.** *Other choice:* both the alias and the name usable.
20. **What is not supported is refused first, with no read**, then names, parameters
    and types in the order written. *Other choice:* one walk, the first problem in
    the order written, whatever its kind.
21. **A scan reads every large value of its rows**, since `Tx::rows` does. *Other
    choice:* add a scan of chosen columns to `tables` before this is built.
22. **A `COLLATE` outside a comparison is accepted and changes nothing.** *Other
    choice:* refuse it there.
23. **All eight steps are this plan.** *Other choice:* stop after step 4, and build
    index picking on comparisons of a column with a literal or a parameter before the
    other predicates, arithmetic and `CAST`.

## Implementation notes

All eight steps were built on 23 November 2026. **A departure from section 17**: I
wrote the code of steps 2 to 6 (`expr.rs`, `expr/bind.rs`, `expr/eval.rs`,
`expr/cast.rs`) as one piece, in its final shape, and then each step's tests against
it; `cargo test`, clippy and `cargo fmt --check` were run at the end of the work, not
after each step, and the reports below are by topic rather than one a step. The
deliberate breaks were made after every step's tests were in.

### Step 1: `Collations::compare`

`Collations::compare(&self, collation: Option<&str>, a, b) -> Option<Ordering>` in
`schema.rs`: `compare_value` given the collation's code by its name. `None` for two
values of two types (NULL aside, which is first against anything), and for TEXT under a
name the set lacks; a name given for values that are not TEXT is not looked up. Tested
by `model::tables::tests::indexes::the_public_comparison_is_the_index_order`: 300
random values of each type, edges and NULLs among them, every pair under `None`,
`binary` and `nocase` (or a missing name, for the types that are not TEXT), against
`reference_cmp`; `None` for every pair of two types; and a collation missing from the
set, by name and by `Collations::without`.

### Steps 2 to 6: queries, names, parameters, predicates, values that fail

Built: `error.rs` (`Type`, `Evaluation`, `Parameter` in place of `Parameters`, and
`ParameterError`, exported); `params.rs` (`Uses`, `value`, `check_used`; `check_none`
gone); `result.rs` (`types`); `names.rs` (`column`, `qualifier`, `collation_in`);
`expr.rs`, `expr/bind.rs`, `expr/eval.rs`, `expr/cast.rs`; `plan.rs` (`Node::Scan`,
`Source`, `Output`; the dispatch runs `check_used` after every statement);
`plan/query.rs`; `exec.rs` (the scan); `sql.rs` (the text to the planner, the
documentation).

**Tests.** What a statement and its result can hold went to script files, six new
folders: `select/` (15 tests), `logic/` (9), `compare/` (13), `params/` (9),
`arithmetic/` (5), `cast/` (8), and two more tests in `refused/query.sqltest` (the
forms of an expression, and parts before forms before names): the suite went from 98
tests to 159. Their expectations were written by hand from sections 5 to 8, not
blessed; every one passed at its first run but for two caret lines and one caret
miscounted by hand. In `src/sql/tests/`: `select` (columns that differ only in case,
made through the Rust API; a dropped column and an added one; large values; the plan's
`Debug` form; `create_plan` reading no row), `types` (every form of section 4 for each
of the six types of each operand, 984 expressions, against a rule the test writes),
`compare` (each of `=`, `<`, `<=`, `>`, `>=` against `index_range` on an index of each
type and both collations, over 60 random rows; `integer_against_real` a total order
over the edges and random values), `params` (one `Prepared` with two sets of values,
the plan holding its values), `cast` (20,000 random REALs and the edges: the text of
each reads back through the cast and, as a literal, through the parser, bit for bit;
an INTEGER's text reads back). In `src/sqltest/tests/`: `format`'s
`the_details_of_the_expressions_errors`.

**Rewritten**, as section 15 says: `system::every_other_form_of_query_is_refused` (the
rows the plan lifts run now; `x.*` and `nothing` are `NoTable`),
`system::a_user_table_called_tables` (it reads the user's table, and `SELECT * FROM
columns` is `NoTable`), `pipeline::values_given_to_a_statement_with_no_parameters_are_refused`
(`Parameter`, `Unused`, `?1` and `@a`); and one more the plan did not list,
`pipeline::create_plan_gives_the_plan_execute_runs_and_edits_nothing`, whose list of
refusals held `SELECT name FROM system.tables` (now `SELECT nope ...` and a `WHERE 1`).
The scripts: `refused/query.sqltest`, `refused/statements.sqltest`,
`schema/names.sqltest`, as section 15 says; the runner's own tests: `bless` (the
blessed text writes types in `@columns`, `Parameter Unused ?1`, and the column list
that was refused now gives its rows), `must_fail` (`types-in-columns` now fails on a
wrong type, as `Problem::Columns`, not as not built), `must_pass` (`Parameter`, and a
`types-in-columns` that passes), `format` (`Parameter`'s detail; carets are refused on
`Db` alone now).

**Choices the plan left open**, each pinned by a test:

- **`Type`'s `found` and span.** An operand wrong by itself (`'a' + 1`, `WHERE 1`,
  `NOT 1.5`, a cast of BLOB to INTEGER) gives its one type and its span, and is refused
  as soon as it is bound, before the next operand. Two that disagree give both types:
  a comparison at its span, `BETWEEN` and `IN` at the span of the whole form (not of
  the bound or the element), the pair being the operand and the first bound or element
  that does not compare with it.
- **The `what`s**: `` `WHERE` takes a BOOLEAN ``, `` `NOT` takes a BOOLEAN ``,
  `` `AND` takes BOOLEANs ``, `` `OR` takes BOOLEANs ``, `` `=` takes two values of one
  type `` (and the five other comparisons), `` `BETWEEN` takes values of one type ``,
  `` `IN` takes values of one type ``, `` `+` takes two numbers `` (and `-`, `*`, `/`),
  `` `-` takes a number ``, `` `IS TRUE` and `IS FALSE` take a BOOLEAN ``,
  `` `COLLATE` takes TEXT ``, `a cast of BLOB to INTEGER` (and the six other type
  errors of the table); `integer overflow`, `division by zero`, `a REAL outside the
  range of INTEGER` (a NaN and an infinity included), `text that is not an INTEGER`,
  `text that is not a REAL`, `text that is not a BOOLEAN`, `a BLOB that is not UTF-8`;
  `Invalid`'s `two collations written in one comparison` and `two columns of different
  collations compared: write `COLLATE``; `Unsupported`'s `a function`, `LIKE`,
  `REGEXP`, `a subquery`, `EXISTS`, `IN (subquery)`.
- **The order of refusals** (section 2): every part of the query in the order written,
  then every form of its expressions in the order written (the select items, then the
  `WHERE`), and only then the table. `SELECT f(a) FROM nope ... GROUP BY c` is `GROUP
  BY`, and `SELECT f(a) FROM nope` is `a function`.
- **`COLLATE` on an untyped NULL** gives TEXT, with the written collation: section 4
  said only that it takes TEXT.
- **A collation the handle lacks**, a column's, is `NoCollation` at the comparison's
  span (`compare::a_collation_the_handle_lacks`). Written ones are found among the
  handle's by the rule of names, so `COLLATE NOCASE` and `COLLATE nocase` are one.
- **The order of evaluation**, which section 9 leaves to the build: `IN` evaluates
  nothing for an empty list and no element for a NULL operand, and stops at the first
  equal element; `BETWEEN` does not evaluate `high` when `x >= low` is FALSE, as the
  `AND` it is would not; every other form evaluates all its operands, left to right.
- **Unused values**: the first by number, then named ones in the order given, where
  `.named` given a name again moves it to the end. A positional value is named `?N`.
- **TEXT to REAL** takes digits of any length (`'99999999999999999999'` is `1e20`),
  though the dialect refuses an integer literal past `i64`: the shape is checked, not
  the literal's range. A REAL too small is zero, as a literal is. **REAL to TEXT** of a
  NaN is `NaN` whatever its sign, as Rust's `{:?}` writes it.
- **A result column** named by a column is the column's stored name with a qualifier
  too (`p.name` gives `name`), and with parentheses (`(age)` gives `age`, since
  parentheses leave no node); any other expression keeps its parentheses (`(age + 1)`).
- **The plan's `Debug` form** shows a source by its name alone (`Table("t")`,
  `System("tables")`), not the table's schema.
- **The script format's new details**: `Type` is its `what` quoted and the types
  separated by commas (`@error Type "`=` takes two values of one type" INTEGER, TEXT`);
  `Parameter` its kind and then the parameter bare (`@error Parameter Unused ?2`).
  `Evaluation` is quoted as `Invalid` is. `Parameter` takes carets, or `@span none` for
  `Unused`.

**What section 19 left unchecked:**

- Rust's `{:?}` of an `f64` is always text the dialect reads as that REAL: checked over
  20,000 random bit patterns and the edges (`cast::a_real_reads_back_from_its_text`).
- A table always has a live column: `drop_column` refuses the last one
  (`BadDefinition`), so `*` is never empty.
- A parenthesised select item's span includes its parentheses (`select/query.sqltest`,
  `expressions-as-items`).
- The parser's tallest trees that pass the types: section 15's five, 127 `+`, 127
  `BETWEEN`, and `NOT`, unary `-` and `CAST` each nested 63 deep, are the tallest of
  their shapes, and so are five more chains of 127 that section 15 did not name, each
  through another function of the binder and the evaluator: `=`, `IN (o)`, `IS NULL`,
  `IS TRUE` and `COLLATE` (`depth::the_tallest_trees_fit_on_a_1_mib_stack` pins all
  ten, and a chain of 200 `AND`, one level tall). Other shapes were not tried.
- The other tests of `src/sql/tests/` and `system.rs` past line 140: one more test
  changed, listed above; nothing else.

### Step 7: the random tests and the stack

`model::the_layer_agrees_with_a_reference`: 600 queries, each of one to three typed
items and a BOOLEAN `WHERE` four levels deep, over 14 rows of every type with NULLs,
the REAL edges and both collations, against a reference evaluator written apart (an
INTEGER against a REAL by the REAL's exact binary value in `i128`, INTEGER arithmetic in
`i128`, text read by a state machine): 211 failed alike, at the same span, and the
rest kept 1,868 rows alike. The generator writes only well-typed expressions whose
collations agree, so the errors compared are those of evaluation; the type errors are
`types`'. `model::where_e_and_not_e_and_e_is_null_partition_the_rows`: 300 random
BOOLEANs; 63 failed in all three queries, and in 86 the rows fell into more than one.

**The stack.** `depth` first ran with the whole test, the cluster's setup included, on
the small thread: it passed on 576 KiB and failed on 512, in the binder, on the chain
of 127 `BETWEEN` (on 448, on the chain of `+`). `Error` is 112 bytes (it holds a
`magoi::Error`), so every `Result` of the binder and the evaluator was 112 bytes, and in
a debug build `bind`'s `match`, an arm a form calling the form's function, kept a slot
for each arm's result. The plan's remedies, applied: `bind` and `eval` pick the form's
function through a function pointer and make one call; the walks return
`Result<_, Box<Error>>` (`Fails`), unboxed where the planner and the executor return;
`Typed` went from 56 bytes to 24, its collation's origin boxed. The setup moved to the
test's thread, so that only the statements run on the small one. Then, 10 runs of 10
each: 512, 448 and 384 KiB pass; 320 fails, in the parser (unary `-` nested 63 deep),
before the layer; on 192 KiB the binder fails, on the chain of `BETWEEN`. The five
chains added after the review (`=`, `IN`, `IS NULL`, `IS TRUE`, `COLLATE`) pass on
448 and 384, 10 runs each with the rest, and alone on 320, 256 and 192.
`SQL_DEPTH_STACK_KIB=<n>` runs the test on another size; the variable is new, read by
this test alone.

**Deliberate breaks**, each made, the SQL tests and the suite run, the file put back
byte for byte and touched; every one failed tests:

| Break | Caught by |
| --- | --- |
| `WHERE` keeping a NULL | `logic/`, `compare/`, `params/`; `compare`, `model` (both), `params` |
| `AND` of FALSE and NULL giving NULL | `logic/truth`, `arithmetic/` (the short-circuit); `model` |
| `NOT IN` with a NULL element giving TRUE | `logic/between-in` (`in-a-list`); `model` |
| `IN ()` of a NULL giving NULL | `logic/between-in` (`the-empty-list`); `model` |
| A REAL compared by `==` | `compare/types` (`reals-in-the-index-order`); `compare` (the index), `model` |
| An INTEGER converted to a REAL before a comparison | `compare/numbers`; `compare::integer_against_real_is_a_total_order` |
| A column's collation left out of a comparison | `compare/collations`, `compare/types`; `compare` (the index) |
| Two columns' collations taken from the left | `compare/collations` |
| INTEGER addition that wraps | `arithmetic/` (`overflow-at-each-end`); `model` |
| A `Type` check let through (a BOOLEAN with an INTEGER) | `compare/types`, `logic/between-in`; `types` |
| A bare `?` given its own count | `params/` (`numbering`, `numbering-continues-after-the-largest`) |
| An unused value let through | `params/`, `refused/statements`; `pipeline`, and the runner's `bless`, `must_fail`, `must_pass` |
| A constant that fails raised when the plan is made | `arithmetic/` (`an-error-only-where-a-row-reaches-it`); `model` |
| An alias that leaves the table's name usable | `select/query` (`the-table-and-its-alias`, `a-qualified-star`), `select/system` |

The layer's plan's break "a `WHERE` on a system table let through" fails no test now,
as section 15 said.

### Step 8: the guide and the tidy-up

`docs/client/sql.md` rewritten for queries: the model, the quick start (a query with a
parameter and the system table with a `WHERE`), the calls and the three new variants,
section 4's query, a new section 5 on expressions (types, NULL and logic, comparison,
arithmetic, `CAST`, when an error is raised, parameters), so that names, the system
tables, transactions, what it does not do and the rules are sections 6 to 10. Its
three snippets were run as written in a throwaway example on a `Magoi::local` system,
then deleted with its data. `docs/client/introduction.md` (its table of files, section
4's calls, what is not there), `docs/client/tables.md` (`Collations::compare` with the
order of values; what it does not do), `docs/sqltest.md` (the types in `@columns`, the
three variants' details, the six folders), `docs/sqlparse.md`, `docs/remaining_work.md`,
`AGENTS.md` and the rules files `sql.md`, `sqltest.md`, `sqlparse.md` and `tables.md`.

**What `src/sql/` names of `tables`**, each checked against its declaration, every one
`pub`: `Collations` (`compare`, `contains`, `names`), `Column` (`new`, `not_null`,
`collate`, `name`, `ty`, `is_nullable`, `collation`), `Index` (`new`, `primary`,
`unique_key`, `unique`, `name`, `columns`, `is_unique`, `is_primary`, `is_constraint`,
`has_prefix`), `Table` (`name`, `columns`, `indexes`), `TableDef`, `Tx` (`db`, `table`,
`tables`, `index_table`, `index_names`, `rows`, `create_table`, `drop_table`,
`create_index`, `drop_index`), `Db::collations`, `Type`, `Value` (`text`, `blob`,
`type_of`, `is_null`), `DEFAULT_COLLATION`, `MAX_NAME`, `CATALOG` and
`Error::Malformed`. Nothing `pub(crate)`: `compare_value` and `Collations::get` are not
named.

**After a review**: the five chains above added to `depth`; `must_fail` given wrong
details of `Type` (its `found`, its `what`), of `Evaluation` (its `what`, its span) and of
`Parameter`, as `.claude/rules/sqltest.md` asks for each new variant; a test of a
collation the handle lacks; and the references of `docs/sql-test-suite-plan.md` to the
two-client table, now `docs/client/sql.md` section 8.

**After a second review** (a reviewer of another model, the same day), four fixes:

- **`FROM` refused in the order written.** `check_parts` checked a second item of
  `FROM` before the first item's join and subquery, an order older than this plan, so
  `SELECT * FROM (SELECT * FROM t) s, t` was "a second table in FROM". It now checks
  the first item's table, then its joins, then a second item; both cases are pinned in
  `refused/query.sqltest`, and the old order, put back for a run, fails it.
- **A `Parameter` kind written alone** (`@error Parameter Unused`) never passed: the
  runner compared it with the parameter's name as well. It now checks the kind alone,
  as for `Name` (`must_pass`, and a wrong kind in `must_fail`).
- **The sign of a NaN arithmetic makes** is the processor's: on x86-64 `0.0 / 0.0` and
  `inf - inf` have it set and sort below every number (checked on this machine); an
  ARM processor's default NaN has it clear. Sections 6 and 7 hold as written; the guide
  now says so, in its sections 5.3 and 5.4. No test pins either sign.
- **The spans of `cast/`'s evaluation errors**: 25 steps had no caret line; each now
  draws its `CAST(...)`.

At the end: 775 tests of the library, 115 of the parser and the doc tests pass; clippy
with `-D warnings` and `cargo fmt --check` are clean; the files are CRLF.
