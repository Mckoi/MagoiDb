# Functions and `LIKE`: design plan

This is a plan for running function calls and `LIKE` in `db::sql`: step 3 of the order
in `docs/remaining_work.md`, section 7. The layer gains a table of functions, a call
as a form of expression, `LIKE` with `ESCAPE`, and a read of an index for a pattern
that starts with literal text. Aggregates stay refused, with their names and types
settled here for step 4.

```text
SELECT id, upper(name) FROM users WHERE name LIKE 'ann%' AND length(bio) > 100
                                                     index ix (name), name COLLATE nocase

  stem    'ann': the pattern's characters before its first wildcard
  read    ix from 'ann' up to, not including, 'ano': every name that begins with
          'ann' in nocase is in it
  filter  name LIKE 'ann%' AND length(bio) > 100, for each row read: the LIKE stays
```

**Status:** built, every step, 25 November 2026, not committed; the
[Implementation notes](#implementation-notes) give each step's report and the
deliberate breaks. Every [assumption](#assumptions) answered (25 November 2026): all
seventeen confirmed as written, so the sections below stand as they are. Written
against `4510513` with the order-and-limit plan's build in the working tree, not
committed, 25 November 2026. Section 17 says what I read and what I did not check.

What came from the earlier plans and from `docs/remaining_work.md`:

- **Section 7, step 3**: "The planner and the evaluator. There is no machinery for
  functions: every call is refused, `count(*)` included. Aggregates are functions of
  a kind, so the names, the types of the arguments and of the results are settled
  here first. `LIKE 'ab%'` can then read a prefix of text through an index (index
  picking, section 14)."
- **The parser** (`docs/sqlparse.md`): `name()`, `name([DISTINCT] expr, ...)` and
  `name(*)` parse for any name, quoted or not; `expr [NOT] LIKE pattern [ESCAPE
  expr]` and `expr [NOT] REGEXP pattern` parse. Nothing in the grammar changes.
- **The expressions plan** (`docs/sql-expressions-plan.md`, section 4 and assumption
  3): every function, `LIKE` and `REGEXP` are refused by the walk for unsupported
  forms, before anything is read.
- **The writes plan** (`docs/sql-writes-plan.md`, sections 11 and 18): "functions
  (step 3) that make a random value" as one way for the database to make a key.

**Two things in those did not hold as written**, and the plan says so where it
departs:

- **"The planner and the evaluator" is not all of it.** A collation of `tables` is
  one function, `compare(a, b)`, and a handle may put any function under any name,
  `binary` and `nocase` included (`Collations::with` replaces the one there). So the
  layer cannot know that the strings beginning with `ab` are one range of an index,
  nor compare two characters as a collation does without making two values of them.
  I recommend two small calls on `tables::Collations` (section 9, assumption 15).
  Everything else is the layer's, and only step 5 waits for those calls.
- **A function that makes a key is not in this plan.** Every function here gives
  the same result for the same arguments, so that folding a constant stays
  invisible. One that reads a clock or a random number is a plan of its own
  (section 16, assumption 9).

In short:

1. **A call is one form of expression**: a name found in a table of functions the
   layer holds, arguments bound and typed from left to right, and one function that
   evaluates it (section 3).
2. **Seventeen functions** to begin with (section 4, assumption 1): `length`,
   `lower`, `upper`, `substr`, `trim`, `ltrim`, `rtrim`, `replace`, `instr`,
   `concat`, `abs`, `round`, `floor`, `ceil`, `mod`, `coalesce` and `nullif`.
3. **Types stay strict**: a function names the types it takes, nothing converts to
   fit, and the result's type is settled when the plan is made (section 5).
4. **A NULL argument gives NULL**, but in `coalesce`, and as the second argument of
   `nullif`. `coalesce` is also the one function that does not evaluate every
   argument.
5. **Aggregates are still refused**, by name, as `an aggregate function`. Their five
   names and their types are written down for step 4 (section 7).
6. **`LIKE` compares by a collation**, found by the rule of a comparison: a
   character of the pattern matches a character equal to it in that collation. So
   `name LIKE 'ann%'` ignores case on a `nocase` column and not on a `binary` one
   (section 8, assumption 11).
7. **There is no escape character unless `ESCAPE` gives one.**
8. **A constant pattern with a stem reads an index** on its column, as a range from
   the stem to the stem's end, and stays in the filter (section 10).
9. **`REGEXP` stays refused**: the workspace has no dependencies, and a regular
   expression engine is not a small thing to write (assumption 13).

Seven build steps: the two calls below the layer; the machinery of a call, with three
functions; the rest of the functions; `LIKE`; `LIKE` through an index; the random
tests and the stack; the guide and the tidy-up.

Fourteen things are easy to miss:

- **`SELECT f(a) FROM nope` is now `NoTable`**, where it was `Unsupported`, `a
  function`. A name the table of functions lacks is a `Name` error, found by the
  binder in the order written, after the table. An aggregate is still refused first,
  by the walk.
- **`count(*)` is still refused**, and its `what` changes from `a function` to `an
  aggregate function`.
- **`LIKE` on a `nocase` column ignores ASCII case, and on a `binary` column does
  not.** A column's collation now changes what a pattern matches.
- **The `LIKE` stays in the filter** of a plan that reads its range. The range holds
  every row the pattern matches and may hold others (`'a_c%'`, whose stem is `a`).
- **`name LIKE ?` reads the index**, since a parameter is a constant when the plan is
  made. `LIKE '%son'` and `LIKE '_nn%'` have no stem and do not.
- **`lower(name) = 'ann'` reads no index.** No index holds a function of a column.
  `name = lower(?)` does: the call folds to a constant.
- **A function's TEXT result has no collation**, as a cast's has none:
  `coalesce(name, '') = 'ANN'` on a `nocase` column compares by `binary`. Write
  `COLLATE` (assumption 8).
- **`concat(a, NULL)` is NULL.** `coalesce(b, '')` inside it keeps the rest.
- **`length` counts characters**, not bytes and not what a reader sees as one letter:
  an `e` followed by a combining accent is two.
- **A constant that fails is still left to fail at a row**: `abs(-9223372036854775808)`
  and `'a' LIKE 'b' ESCAPE 'xy'` on a table with no rows give no rows and no error.
- **`"LENGTH"(x)` is `NoFunction`.** The names are stored in lower case, and a quoted
  name matches exactly, as everywhere.
- **"Prefix" already means something else**: the 8 bytes an index slot holds, made
  by a collation's prefix function. This plan calls the start of a pattern its
  **stem**.
- **A collation an application adds with `Collations::with` has no end function**, so
  a `LIKE` on a column of it runs by the filter alone, whatever index the column has.
- **`Bound` gains two variants**, and in a debug build every variant adds to the
  frames of its derived `Debug`, `Clone` and `PartialEq`, a level of the expression
  each. The depth test is run again on 448 and 384 KiB (section 13).

## 1. Terms

- **A call**: `name(arguments)` in an expression.
- **A scalar function**: one whose value for a row comes from that row's arguments.
- **An aggregate**: one whose value comes from many rows (`count`, `sum`). Step 4.
- **The table of functions**: the names the layer knows, each scalar or aggregate.
- **A character**: a Unicode scalar value, a `char` of Rust. TEXT is counted and
  matched in characters.
- **A pattern**: the right operand of `LIKE`. **A wildcard**: `%` or `_` in it, not
  escaped. **A literal**: any other character of it, or an escaped one.
- **The stem** of a pattern: its literals before its first wildcard. `'ann%'` has
  the stem `ann`, `'a_c%'` the stem `a`, `'%x'` none, `'ann'` the stem `ann`.
- **A string begins with a stem**, in a collation: it has at least as many
  characters, and each of its first ones is equal to the stem's, as strings of one
  character, in the collation.
- **The end of a stem**, in a collation: a string above every string that begins
  with the stem. **The stem's range**: from the stem, included, to its end, not
  included.
- **A prefix**, as before: the 8 bytes of an index slot (`.claude/rules/tables.md`).
  Not used for a pattern in this plan.
- **The twins**, **the oracle**, **the reference**: as in
  `docs/index-picking-plan.md`, section 9, and `src/sql/tests/oracle.rs`.

## 2. What changes, and what does not

Changes:

- `expr.rs` gains two variants of `Bound`, a call and a `LIKE`, and three files
  under `expr/`: the table of functions, the functions, and the pattern (section 11).
- The walk for unsupported forms no longer stops at a call or a `LIKE`: it goes into
  their operands, and refuses an aggregate by its name.
- `NameError` gains `NoFunction`. `sql::Error` gains no variant.
- `names.rs` gains the lookup of a function's name.
- `plan/index.rs`: a `LIKE` is a usable conjunct of a new kind, one that gives
  bounds and stays in the filter; `usable` is given the collations.
- `tables::Collations` gains `compare_text` and a collation's end function, which
  the library's two collations have (section 9).

Does not change:

- The grammar and the AST: `ExprKind::Function`, `FunctionArgs`, `ExprKind::Like` and
  `ExprKind::Regexp` are there.
- `prepare`, `create_plan` and `execute`; `ResultSet`; `Params`.
- `Plan` and its nodes: a call and a `LIKE` are inside the `Bound`s they hold.
- The executor: `exec.rs` and `exec/order.rs` evaluate whatever `Bound` they are
  given.
- The picking rule's lines, `Rank`, and `plan/order.rs`: a stem's range is a range
  with one or two bounds, as a `BETWEEN`'s is.
- A result column's name: a call with no alias is named by its text in the
  statement, as every expression is.
- Every stored byte, the merge and the log.

## 3. A call

**The table of functions** is a list in the layer's source: a name in lower case, and
whether it is scalar or an aggregate. Nothing is stored and no application adds to it
(section 16).

**The name** is found by the rule of names, through `names.rs` like every other
lookup (`names::find`): a quoted name exactly, an unquoted one without regard to
ASCII case. `LENGTH(x)`, `Length(x)` and `"length"(x)` are the function; `"LENGTH"(x)`
is not. No two names differ only in case, so `Ambiguous` cannot arise. A name the
table lacks is `Name`, `NoFunction`, at the name. No name of the table is a reserved
word, so none needs quoting: `left` and `right` are reserved, and are not offered.

**What a call is refused for, in this order:**

| Refusal | Error | At |
| --- | --- | --- |
| An aggregate's name | `Unsupported`, `an aggregate function` | The call, by the walk, before anything is read |
| A name the table lacks | `Name`, `NoFunction` | The name |
| `f(*)` | `Invalid`, `` `*` as the argument of a function that is not `count` `` | The call |
| `f(DISTINCT ...)` | `Invalid`, `` `DISTINCT` in a function that is not an aggregate `` | The call |
| The wrong number of arguments | `Invalid`, the function's own text: `` `substr` takes two or three arguments `` | The call |
| An argument of a type the function does not take | `Type`, the function's own text: `` `length` takes TEXT or a BLOB `` | The argument |
| Arguments that disagree (`coalesce(1, 'a')`) | `Type`, the function's own text | The call |

The number of arguments is checked before any is bound. Then each argument is bound
and its type checked as soon as it is known, from left to right, as every form's
operands are: so in `length(nocol, 1)` the count is refused, and in `abs('a', nocol)`
too, while `substr(5, nocol)` is the `Type` error of its first argument.

**The walk for unsupported forms** (`check_supported`) reads nothing, and still runs
first over every expression of a statement. It now goes into a call's arguments and
a `LIKE`'s operands, so that a subquery inside one is refused first, as it is inside
any other form. It refuses an aggregate (its name found in the table by the rule of
names, which reads nothing), `REGEXP`, and the three forms of subquery. A scalar
function and a `LIKE` pass.

**An unknown name is found by the binder, not the walk.** So it comes in the order
written among the other names: after the table (`SELECT f(a) FROM nope` is
`NoTable`), and after a column to its left (`SELECT nocol, f(a) FROM t` is
`NoColumn`).

## 4. The functions

Positions and counts are in characters for TEXT and in bytes for a BLOB, and the
first position is 1. "Exactly" means by code point, whatever collation a column has:
no function reads a collation but `nullif`.

| Function | Takes | Gives |
| --- | --- | --- |
| `length(x)` | TEXT or BLOB | INTEGER: the characters of TEXT, the bytes of a BLOB |
| `lower(s)`, `upper(s)` | TEXT | TEXT: the ASCII letters changed, every other character as it is |
| `substr(x, start)` | TEXT or BLOB, INTEGER | `x`'s type: from position `start` to the end |
| `substr(x, start, count)` | and INTEGER | `x`'s type: the positions `p` with `start <= p < start + count` |
| `trim(s)`, `ltrim(s)`, `rtrim(s)` | TEXT | TEXT: the spaces (U+0020) gone from both ends, the start, the end |
| `trim(s, chars)`, `ltrim`, `rtrim` | TEXT, TEXT | TEXT: every character that is in `chars`, exactly, gone from that end |
| `replace(s, from, to)` | TEXT, TEXT, TEXT | TEXT: each occurrence of `from`, exactly, from the left and not overlapping, replaced by `to` |
| `instr(s, part)` | TEXT, TEXT | INTEGER: the position of the first occurrence of `part`, exactly; 0 if there is none |
| `concat(a, b, ...)` | Two or more TEXT | TEXT: the arguments joined |
| `abs(n)` | INTEGER or REAL | `n`'s type |
| `round(r)`, `floor(r)`, `ceil(r)` | REAL | REAL: the nearest whole number with a half going away from zero, the one below, the one above |
| `mod(a, b)` | INTEGER, INTEGER | INTEGER: what `a / b` leaves, with the sign of `a` |
| `coalesce(a, b, ...)` | Two or more of one type | That type: the first argument that is not NULL |
| `nullif(a, b)` | As `=` takes them | `a`'s type: NULL if `a = b` is TRUE, else `a` |

- **`substr`**: a `start` below 1 is allowed, and the positions that do not exist
  give nothing: `substr('hello', 0, 3)` is `he`, `substr('hello', 4, 10)` is `lo`,
  `substr('hello', 9)` is the empty string. A `count` below zero is an `Evaluation`
  error, `a negative length`. `start + count` is worked out without overflow
  (assumption 5).
- **`trim` with an empty `chars`**, and `replace` with an empty `from`, give `s`.
  `instr(s, '')` is 1.
- **`abs`** of the smallest INTEGER is `integer overflow`. Of a REAL it clears the
  sign, of a zero and of a NaN too.
- **`round`, `floor` and `ceil`** take a REAL alone and give a REAL; a NaN and an
  infinity are themselves. `round(5)` is a `Type` error: nothing converts by itself.
  For an INTEGER, `CAST(round(r) AS INTEGER)`.
- **`mod`** fails for `b` of zero, `division by zero`. `mod(-7, 2)` is -1, as `-7 / 2`
  is -3. `mod(-9223372036854775808, -1)` is 0: it does not overflow, though the
  division does. There is no `%` in the grammar, so this is the layer's remainder.
- **`concat`** is the layer's way to join text: there is no `||` in the grammar.
- **`coalesce`** takes arguments of one type, untyped NULLs aside. An INTEGER and a
  REAL are a `Type` error (`CAST` one). `coalesce` and `nullif` are the ways to and
  from NULL, the grammar having no `CASE`.
- **`nullif`** compares as `=` does: by the collation rule for TEXT, `a`'s `COLLATE`
  and `b`'s included, and an INTEGER against a REAL exactly.

Left out, each a later choice (section 16): a number of digits for `round`; `sign`,
`power`, `sqrt` and the like; `least` and `greatest`; `hex`; `typeof`; a function of
dates; one that makes a key.

## 5. Types, NULL and collation

- **An untyped NULL is taken wherever an argument of any type is**, as in every
  form.
- **A result whose type follows an argument's** (`abs`, `substr`, `coalesce`,
  `nullif`) has no type when every such argument is an untyped NULL, as arithmetic
  has none: `abs(NULL)` is an untyped NULL. Every other result has the type the table
  gives: `length(NULL)` is an INTEGER NULL.
- **A NULL argument gives NULL**, in any place, with two exceptions (assumption 6):
  `coalesce`, which is for them; and the second argument of `nullif`, since `1 = NULL`
  is not TRUE: `nullif(1, NULL)` is 1. `nullif(NULL, 1)` is NULL, as `a` is.
- **A TEXT result has no collation**, whatever its arguments had (assumption 8). In
  a comparison it is compared by the other operand's collation, or by `binary`; as a
  sort key by `binary`. `COLLATE` after the call gives it one: `lower(name) COLLATE
  nocase`.
- **A `COLLATE` on an argument** is allowed on TEXT and changes nothing, as outside
  a comparison, but in `nullif`.
- **A stored value** is checked as now: `INSERT INTO t (n) VALUES (length(?))` needs
  `n` to be an INTEGER column.

## 6. Evaluation

- **The arguments are evaluated from left to right, all of them**, and then the
  function runs. A NULL among them gives NULL without running it (`nullif` runs with
  a NULL second argument, and gives its first), but an argument after the NULL is
  still evaluated, and its error raised. So NULL comes before a function's own
  error: `substr(NULL, 1, -1)` and `mod(NULL, 0)` are NULL, as `NULL / 0` is.
- **`coalesce` alone stops**: at its first argument that is not NULL. `coalesce(a, 1
  / 0)` fails only for a row whose `a` is NULL. The guide's section 5.6 gains it
  beside `AND`, `OR`, `BETWEEN` and `IN`.
- **Every function gives the same result for the same arguments** (assumption 9).
  So a call whose arguments are all constants is folded when the plan is made, and
  one that fails is left to fail when a row reaches it, as every form is.
- **An error** is `Evaluation`, at the call's span: `integer overflow` (`abs`),
  `division by zero` (`mod`), `a negative length` (`substr`), `a value too long`.
- **A result longer than 16 MiB is `a value too long`** (`MAX_TEXT`, assumption 10).
  Only `replace` and `concat` make a value longer than their arguments, and thirty
  `replace`s nested, each doubling its text, would otherwise ask for memory until
  the process ends. The length is worked out before the value is made.

## 7. Aggregates, settled and still refused

Five names are aggregates in the table of functions: `count`, `sum`, `avg`, `min` and
`max`. A call of one is `Unsupported`, `an aggregate function`, at the call, whatever
its arguments. Step 4 lifts it, and starts from this:

| Aggregate | Takes | Gives |
| --- | --- | --- |
| `count(*)` | | INTEGER, never NULL: the rows |
| `count(x)` | Any type | INTEGER, never NULL: the rows whose `x` is not NULL |
| `sum(x)` | INTEGER or REAL | `x`'s type; NULL over no row that is not NULL; an INTEGER sum outside `i64` is `integer overflow` |
| `avg(x)` | INTEGER or REAL | REAL; NULL over no row that is not NULL |
| `min(x)`, `max(x)` | Any type | `x`'s type: the first and the last in the order of a sort key, TEXT by the key's collation (`Typed::key_collation`) |

- `DISTINCT` inside one (`count(DISTINCT x)`) is the aggregate over the values that
  differ in that order.
- **There is no scalar `min(a, b)` or `max(a, b)`** (assumption 14): the two names
  are the aggregates', with one argument. `least` and `greatest` are the later names
  for the scalar ones.
- Where an aggregate may stand, what it does to the select items beside it, and
  `GROUP BY` are step 4's.

## 8. `LIKE`

`value [NOT] LIKE pattern [ESCAPE escape]`.

**Types.** Each of the three is TEXT or an untyped NULL, checked from left to right,
each at its own span: `` `LIKE` takes TEXT ``. A BLOB is refused; `CAST` it. The
result is a BOOLEAN.

**NULL.** A NULL value, pattern or escape gives NULL, and comes before the two
errors below: with a NULL among the three, the pattern and the escape are not read,
so `NULL LIKE 'a' ESCAPE 'xy'` is NULL. `NOT LIKE` is the `NOT` of `LIKE`, so NULL
where it is.

**The collation** is found as a comparison's is, from the value and the pattern
(`Binder::collation`; the guide's section 5.3): one written with `COLLATE`, else a
column's, else `binary`. So two columns of different collations are `Invalid` (write
`COLLATE`), and a collation the handle lacks is `NoCollation`. The escape has no part
in it.

**The pattern.** The value and the pattern are read as characters:

| In the pattern | Matches |
| --- | --- |
| `%` | Any characters, none included |
| `_` | Any one character |
| Any other character | One character equal to it in the collation, the two compared as strings of one character |
| The escape, then any character | That character, as a literal: so `%`, `_` and the escape itself can be matched |

The whole value must match: `'ann'` matches `'ann'` and not `'anna'`.

- **By a collation** (assumption 11): under `binary` a literal matches the same code
  point; under `nocase` an ASCII letter matches itself in either case. Under a
  collation an application added, whatever its `compare` says of the two characters.
  Two equal code points match without the collation being asked.
- **`_` and `%` count characters**, so `_` matches `é` written as one code point,
  and half of it written as `e` and a combining accent.
- **There is no escape character without `ESCAPE`** (assumption 12): a backslash is
  a backslash.
- **The escape must be one character**, else `Evaluation`, `a LIKE escape that is
  not one character`, at the `LIKE`. It is found in the pattern exactly, by code
  point, whatever the collation.
- **A pattern that ends in its escape** is `Evaluation`, `a LIKE pattern that ends in
  its escape`.

**Evaluation.** The value, the pattern and the escape are evaluated, in that order,
all three, and then matched. The pattern and the escape may be any expressions (a
column, a call): they are then read for each row.

**A constant pattern is read once**, when the plan is made: a pattern whose own
value and whose escape's are constants. One that cannot be read (its escape is not
one character, or it ends in its escape) is left as it is, to fail when a row reaches
it, so that nothing is raised by `create_plan` that a row would raise. A pattern or
an escape that is a constant NULL makes the `LIKE` NULL for every row. Read once or
read for each row, a pattern gives the same answer and the same error: the two are
one function, and `model`'s reference checks both (section 13). A `LIKE` whose three
operands are all constants is folded, as every form is.

**The matcher** goes through the value once, keeping the place of the last `%` and
where the value stood then, and goes back there when a later part fails: it does not
recurse, and its work is bounded by the length of the value times the length of the
pattern. A pattern of many `%` cannot make it take longer than that.

**`REGEXP`** stays `Unsupported`, at its span, as now (assumption 13).

## 9. Below the layer: two calls on `Collations`

`tables::Collations` holds, for a name, the collation's order (`compare`) and
optionally its prefix function. Two additions, both public, since the layer names
only what `tables` makes public:

1. **`compare_text(name, a: &str, b: &str) -> Option<Ordering>`**: the collation's
   order of two strings, `None` if the set has no collation of that name. It is what
   `compare` does for two TEXT values, without the values. The matcher calls it with
   two one-character slices of the strings it has, where `compare` would need two
   `Value`s made for each pair of characters.
2. **A collation's end function**, optional as the prefix function is: `Fn(&str) ->
   Option<String>`, given with the collation by a builder beside `with_prefix`, and
   read by a call that gives, for a collation's name and a stem, the stem's end, no
   end, or that the collation has no end function. Its contract is the collation's
   author's to keep, as the prefix function's is, and nothing can check it:
   - every string that begins with the stem (section 1) is at or above the stem in
     the collation's order;
   - and below the end, where the function gives one. `None` says no string is
     above them all.

**The library's two have one.** For `binary`: the stem with its last character
replaced by the next code point, the surrogates passed over (U+D7FF goes to U+E000);
a last character of U+10FFFF is dropped first, and the one before it stepped; a stem
of nothing but U+10FFFF has no end. For `nocase`: the same, of the stem with its
ASCII letters in lower case.

- Under `binary` the range holds exactly the strings that begin with the stem.
- Under `nocase` it can hold a few more: the end of `@` is `A`, which `nocase` reads
  as `a`, so the range of `'@%'` also holds the strings that begin with `[` to `` ` ``.
  The `LIKE` stays in the filter (section 10), so this costs rows read and loses
  none.
- `Collations::with` and `with_prefix` leave a collation with no end function, as
  `with` leaves it with no prefix function.

The names are the build's to choose; I would write `with_stem_end` and `stem_end`.
The merge function is not touched: a `LIKE` is a read, and the partition servers
never run one.

## 10. `LIKE` through an index

**A usable conjunct**, added to the list of `docs/index-picking-plan.md`, section 3:
a conjunct of the `WHERE` that is

- a `LIKE`, not negated,
- whose value is a column of the table, alone,
- whose pattern was read when the plan was made (a constant, its escape too) and is
  not NULL,
- with a stem of at least one character,
- compared by the column's own collation (`in_order`, as for a comparison: a written
  `COLLATE` of another name is not usable),
- in a collation that has an end function.

**What it gives** on its column: a lower bound, the stem, included; and an upper
bound, the stem's end, not included, where there is one. In `Gives` that is `Both`,
or `Lower` for a stem with no end.

**It is not answered.** `walk` takes every bound on a column out of the filter, since
its ranges hold the tightest of each side exactly. A stem's range holds every row the
pattern matches, and others: those the rest of the pattern refuses, and under
`nocase` the few of section 9. So a `Usable` says whether its conjunct leaves the
filter, and a `LIKE`'s does not (assumption 16). Another bound on the same column
that is looser than the stem's still leaves the filter: every row of the ranges
meets it.

**The rule is unchanged.** A stem's range ranks as a range with two bounds, or one,
on the first column after the points: `WHERE city = 'Leeds' AND name LIKE 'ann%'`
with an index on `(city, name)` reads one range. Points on a column still come before
a range, so `WHERE name LIKE 'ann%' AND id = 5` reads the key.

**The tail is unchanged too.** `plan/order.rs` sees an index access with a range and
no fixed column there, as for a `BETWEEN`, and `order::held` asks only that the keys
be the index's first columns that are not fixed: `WHERE name LIKE 'a%' ORDER BY name
LIMIT 10` on an index on `name` asks for `InIndexOrder`, under the budget.

**A pattern with no wildcard** (`name LIKE 'ann'`) is its whole stem. It reads the
stem's range, not a point: whether a whole value equal character by character is
equal in the collation is not something every collation promises.

**The oracle's rule holds as it stands** (`docs/index-picking-plan.md`, section 9,
and `docs/sql-order-limit-plan.md`, section 13): the conjunct is in the filter of
both twins, in its place in the order written, and the range loses no row the filter
keeps, by the end function's contract. A row of the range is filtered as the scan
filters it, so an index plan still never fails where the scan runs; and the range
holds no row whose column is NULL, for which the `LIKE` is NULL.
That contract is the new thing the layer rests on, and step 1 tests it for the
library's two collations before any planner uses it.

**`usable` is given the collations**, for the end. It is still one `match` with no
recursion.

## 11. The plan and the executor

**`expr.rs`**, two variants:

```rust
/// A call of a scalar function.
Call { function: Function, args: Vec<Bound>, by: Option<Box<By>>, span: Span }

/// `value [NOT] LIKE pattern [ESCAPE escape]`, compared by the collation of this
/// stored name.
Like { value: Box<Bound>, pattern: Pattern, negated: bool, collation: String, span: Span }
```

- `Function` is an enum with a variant a function, `Copy`, with a derived `Debug`
  and `PartialEq`: not a function pointer, which compares badly and prints as an
  address.
- `by` is how `nullif` compares its two arguments, and `None` for every other
  function.
- `Pattern` is either the pattern as read (its parts, a list of literals, `_` and
  `%`), or the two operands to read for each row: the pattern's `Bound` and the
  escape's.
- The exact shapes are the build's. What is fixed: one variant for all calls and one
  for `LIKE`, each with its span, since both can fail.

**`expr/func.rs`**, new: the table of functions (name, scalar or aggregate, the
numbers of arguments, the texts of its refusals), the type of a call from its
arguments' types, and the dispatch from a `Function` to the code that runs it.
**`expr/text.rs`**, new: the text and number functions themselves, each a plain
function of values. **`expr/like.rs`**, new: reading a pattern, its stem, and the
matcher.

**`names.rs`**: `function`, the lookup of a name in the table by `find`.

**`expr/bind.rs`**:

- `check_supported`: the two arms for a call's arguments and a `LIKE`'s operands;
  `unsupported` refuses an aggregate by name, and no longer a scalar call or a
  `LIKE`.
- `Binder::bind` gains two arms, each one call: `call` and `like`. `call` checks
  `*`, `DISTINCT` and the count, then binds the arguments in a loop; `like` binds
  its three operands and finds the collation. Both end in `fold`.
- `foldable`: a call whose arguments are all constants; a `LIKE` whose operands are.

**`expr/eval.rs`**: two arms, each naming a function. `call` evaluates the arguments in
a loop into a list and makes one call that does not recurse; `coalesce` is taken before
the loop, and `nullif` before the test for a NULL among the arguments. Its frame holds
no function's own work, since it is on the stack once for each level of nested calls.

**`plan/index.rs`**: `Usable` gains whether the conjunct leaves the filter; `usable`
gains the arm for a `LIKE` and the collations; `walk` pushes to `answered` only what
leaves.

**The order of refusals** of a statement is as now, with these inside it: the walk
refuses an aggregate, `REGEXP` and a subquery, in the order written, before anything
is read; then each name, a function's among the columns', in the order written.

**Errors.** No new variant of `sql::Error`:

| Error | From |
| --- | --- |
| `Unsupported` | An aggregate; `REGEXP` |
| `Name` | `NoFunction`, new; `NoCollation` for a `LIKE`'s collation |
| `Invalid` | `*` or `DISTINCT` in a scalar call; the number of arguments; two collations in one `LIKE` |
| `Type` | An argument; arguments that disagree; an operand of `LIKE` |
| `Evaluation` | `integer overflow`, `division by zero`, `a negative length`, `a value too long`, the two of a `LIKE`'s escape |

**What `sql` names of `tables`**, added: `Collations::compare_text` and the read of
a stem's end.

## 12. The source

| File | Change |
| --- | --- |
| `src/model/tables/schema.rs` | `compare_text`; the end function, its builder and its read; the two of the library |
| `src/sql/expr.rs` | `Bound::Call`, `Bound::Like`; the module's documentation |
| `src/sql/expr/func.rs` | New: the table of functions, the type of a call, the dispatch |
| `src/sql/expr/text.rs` | New: the functions |
| `src/sql/expr/like.rs` | New: a pattern read, its stem, the matcher |
| `src/sql/expr/bind.rs` | The walk; `call` and `like`; `foldable` |
| `src/sql/expr/eval.rs` | The two arms |
| `src/sql/names.rs` | `function` |
| `src/sql/error.rs` | `NameError::NoFunction` |
| `src/sql/plan/index.rs` | A `LIKE` as a usable conjunct that stays in the filter |
| `src/sql.rs` | The module's documentation |
| `src/sqltest/format.rs` | `NoFunction` among the `NameError`s it reads and writes |

`index::pick` is given the collations already, so its two callers (`plan/query.rs`,
`plan/write.rs`) do not change. Nothing in `sqlparse`, `collections`, `magoi`, the
executor, the merge or the stored formats.

## 13. Tests

**Below the layer** (`src/model/tables/tests/schema.rs`):

- `compare_text` against `compare` on the same strings as values, both collations,
  and a name the set lacks.
- **The end function's contract, which is step 1's gate**: for random stems and
  random strings over a small alphabet (ASCII letters of both cases, `@`, `[`, `` ` ``,
  `z`, `{`, a two-byte and a four-byte character, U+D7FF, U+E000, U+10FFFF), in
  `binary` and in `nocase`: a string that begins with the stem is at or above it and
  below its end; under `binary` a string that does not begin with it is outside the
  range. The edges by hand: a stem ending in U+10FFFF, one of nothing else, U+D7FF,
  `@` under `nocase`.
- A collation added by `with` has no end function.

**The layer** (`src/sql/tests/`), new topics:

- **`functions`**: each function at its edges (the rows of section 4's notes), NULL
  in each place of each, the count and the types refused with their spans, `*` and
  `DISTINCT`, the name by the rule (any case, quoted exactly, `NoFunction`), an
  aggregate refused before the table is looked for and an unknown name after, the
  order of refusals of section 3's examples, `coalesce` stopping (an argument that
  fails after one that is not NULL), a call folded (the plan's `Debug` form shows a
  `Const`) and one that fails left to fail at a row, the 16 MiB edge by one byte
  either side, a call in every place an expression stands (a select item, a `WHERE`,
  a sort key, a `LIMIT`, a value of `VALUES`, an assignment), the name of a result
  column.
- **`like`**: `%` and `_` at the start, the middle and the end, several `%`
  together, the empty pattern and the empty value, characters of one to four bytes,
  each collation (written, a column's, two columns that differ, one the handle
  lacks), `nocase` on letters and on a character outside ASCII, the escape (before
  `%`, `_`, itself and another character; of two characters; empty; at the end of
  the pattern; a letter under `nocase`), NULL in each place, `NOT LIKE`, a pattern
  from a column and from a call, a constant pattern that fails giving no error on a
  table with no rows, and a pattern of fifty `%` against a long value that does not
  match, which must end.

**The layer, extended:**

- **`types`**: a row for each function and for `LIKE`, for every type of each
  argument, against a rule the test writes.
- **`model`**: its generator makes calls and `LIKE`s among its typed expressions
  (`K` gains them), and its reference evaluator runs them, written apart from the
  layer's: the text functions on `Vec<char>`, and a `LIKE` matcher that recurses and
  tries every split for a `%`, which is slow and plainly right. Its patterns are
  short and over a small alphabet, so that they match often, and each is written
  both as a constant and as a column's value, so that a pattern read once and one
  read for each row are held to the same answer and the same error.
- **`ranges`**: `plan/index.rs` called with no planner, with `LIKE` conjuncts on
  TEXT columns of both collations: the rows the ranges describe hold every row the
  conjunct makes TRUE, the conjunct is not among the answered, and a looser bound
  beside it is.
- **`picking`**: the access of each form from the plan's `Debug` form: a stem, a
  stem with no end, no stem, `NOT LIKE`, a written `COLLATE` of the column's own and
  of another, a pattern from a parameter, from a column, NULL, an escape, a pattern
  with no wildcard, a `LIKE` beside points on an earlier column and beside a
  comparison on the same column, a collation with no end function; the filter left
  in each.
- **`oracle`** and **`order_oracle`**: `LIKE` conjuncts with random stems among the
  usable ones of the random `WHERE`s, on the twins' TEXT indexes.
- **`held`**: `WHERE name LIKE 'a%' ORDER BY name LIMIT n`, forwards and backwards.
- **`depth`**: calls nested as deep as the parser takes (31), as a call's argument
  and as each operand of a `LIKE`; the tallest TEXT expression the types pass as a
  `LIKE`'s value, pattern and escape. Run on 448 and 384 KiB, 10 runs of 10.

**Tests that pin the refusal today, rewritten.** By a search for `a function`,
`LIKE` and `REGEXP`: `sqltests/refused/query.sqltest` (thirteen expectations, the
order of refusals among them), `sqltests/refused/writes.sqltest` (ten),
`sqltests/params/params.sqltest` (one), `sqltests/writes/insert.sqltest` (one) and
`sqltests/writes/update.sqltest` (one). The search found none in `src/sql/tests/`;
step 2 reports any it meets. Where a case used a function only as "a form the layer
refuses", it takes `REGEXP` or an aggregate in its place.

**The script files.** No new folder (assumption 17): each case in the folder it
belongs to.

| File | New | What goes in it |
| --- | --- | --- |
| `select/functions.sqltest` | Yes | The text functions, by their rows; a call as a select item, its column's name and type; the name by the rule |
| `arithmetic/functions.sqltest` | Yes | `abs`, `round`, `floor`, `ceil` and `mod`, their edges and their errors |
| `logic/null.sqltest` | Yes | `coalesce` and `nullif`; NULL through each function |
| `compare/like.sqltest` | Yes | The pattern, the escape, NULL, `NOT LIKE`, each error with its span |
| `compare/collations.sqltest` | No | The collation of a `LIKE`; a function's result with none |
| `index/like.sqltest` | Yes | A stem through a key under `binary`, a unique key under `nocase` and an index of two columns, each giving the scan's rows; the forms with no stem |
| `params/params.sqltest` | No | A parameter as an argument and as a pattern |
| `writes/insert.sqltest`, `update.sqltest`, `delete.sqltest` | No | A call in a value, an assignment and a `WHERE`; a `LIKE` in a write's `WHERE` |
| `refused/query.sqltest`, `refused/writes.sqltest` | No | What is still refused: an aggregate, `REGEXP`; an unknown name and the scalar refusals, with the order of refusals |
| `grammar/` | No | Nothing: calls and `LIKE` parse there already |

A script cannot see a plan, so `index/like.sqltest` holds the rows alone, and the
access is `picking`'s.

**Deliberate breaks**, each made, seen to fail a named test, and put back (the file
touched after):

- The end of a stem one code point short; U+10FFFF not dropped; the surrogates not
  passed over; `nocase`'s end made from the stem as written.
- The `LIKE` conjunct taken out of the filter; a stem's range used for `NOT LIKE`;
  for a `COLLATE` other than the column's; the stem read through an escaped `%`.
- `_` matching a byte; `%` not matching nothing; the value matched without its end;
  the matcher never going back to the last `%`.
- A `LIKE` under `nocase` matched exactly, and one under `binary` without regard to
  case; the escape found by the collation.
- A constant pattern that cannot be read raised by `create_plan`.
- `coalesce` evaluating every argument; a NULL argument running the function;
  `nullif(1, NULL)` giving NULL; a NULL operand of `LIKE` raising its escape's error;
  `substr` counting bytes; `abs` of the smallest INTEGER wrapping; `mod` with the
  sign of `b`.
- A quoted name matched without regard to case; an unknown name refused before the
  table.
- The walk stopping at a call, so that `f((SELECT 1 FROM t))` is not refused first.
- A call with constant arguments not folded, and one folded though it fails.

## 14. Documentation

- **`docs/client/sql.md`**:
  - The opening and section 4: what a query's expressions may now be; in "Reading
    through an index", the row for `LIKE` in the table of forms, the stem, that the
    `LIKE` stays in the filter, and which collations have an end.
  - Section 5.1: rows for a call and for `LIKE` in the table of forms.
  - A new section 5.8, `LIKE`, and 5.9, Functions, after 5.7, so that no section
    referred to elsewhere changes its number: this plan's sections 8, and 3 to 6.
  - Section 5.3: a function's result has no collation; `LIKE` among what a
    collation changes. Section 5.6: `coalesce` among the forms that stop.
  - The errors: `NoFunction`.
  - Section 9: aggregates and `REGEXP` still not done, a function that makes a key.
    Section 10: a rule on `LIKE` and a column's collation.
  - Every snippet run, as `.claude/rules/client-guide.md` says.
- **`docs/client/tables.md`**: `compare_text`, and the end function beside the
  prefix function, with its contract.
- **`docs/client/introduction.md`**, section 4: its lines on `db::sql`, if they
  list what is refused.
- **`docs/sqltest.md`**: `NoFunction` in section 6's table; what `select/`,
  `arithmetic/`, `logic/`, `compare/`, `index/` and `refused/` hold in section 10.
- **`.claude/rules/sql.md`**: this plan among its paths and its plans; calls and
  `LIKE` among what the layer runs; `expr/func.rs`, `text.rs` and `like.rs`; the
  walk; `Usable`; the two calls among what `sql` names of `tables`; the new tests;
  "Adding a form of expression", and a new "Adding a function".
- **`.claude/rules/tables.md`**: the two calls on `Collations` and their tests.
  **`.claude/rules/sqlparse.md`** and **`sqltest.md`**: their lines on what `db::sql`
  refuses and on the folders. **`.claude/rules/client-guide.md`**: `MAX_TEXT` among
  the limits its table names.
- **`CLAUDE.md`**: the `sql.md` line of "Three kinds of work", the lines on
  `.claude/rules/sql.md` and `sqlparse.md` under "Architecture", and "Plans not built
  yet".
- **`docs/remaining_work.md`**: sections 1 and 5, and section 7's step 3.

## 15. Build order

One step at a time. Each ends with `cargo test`, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check`, and a report. Files go back to CRLF after `cargo
fmt`. No step makes a commit.

1. **Below the layer.** `Collations::compare_text`; the end function, its builder
   and its read; the library's two.
   - Tests: section 13's "Below the layer".
   - Done when: the checks pass, and the contract's test has run over both
     collations with no string lost. **This is the gate for step 5**: if a case
     fails that the function cannot be made to meet, step 5 is not built for that
     collation, and the report says so.
2. **A call.** The table of functions, `names::function`, `NoFunction`,
   `Bound::Call`, the binder's `call`, the evaluator's, `foldable`, the walk going
   into a call's arguments and refusing aggregates. Three functions, one of each
   kind: `length` (two types), `abs` (an error, a result that follows its argument)
   and `coalesce` (stops; arguments that must agree).
   - Tests: `functions` for the three; `types`; the refusals of `a function`
     rewritten; `sqltest`'s `NoFunction`.
   - Done when: the checks pass, and `SELECT coalesce(name, '') FROM system.tables
     WHERE length(name) > abs(?)` runs in a script file.
3. **The rest of the functions.** The other fourteen, and `MAX_TEXT`.
   - Tests: the rest of `functions`; `select/functions.sqltest`,
     `arithmetic/functions.sqltest`, `logic/null.sqltest`, and the writes' cases.
4. **`LIKE`.** `Bound::Like`, the pattern read, the matcher, `ESCAPE`, the
   collation, a constant pattern read once; the walk.
   - Tests: `like`; `types`; `compare/like.sqltest` and the collation's cases; the
     refusals of `LIKE` rewritten.
   - Done when: the checks pass, and `name LIKE 'A%'` gives different rows on a
     `binary` and a `nocase` column in a script file.
5. **`LIKE` through an index.** The usable conjunct, `Usable` saying what leaves the
   filter, `usable` given the collations.
   - Tests: `ranges` first, with no planner; then `picking`, `held`, and
     `index/like.sqltest`.
   - Done when: the checks pass, and `WHERE name LIKE 'ann%'` on an index on `name`
     shows the range and the `LIKE` in its filter in the plan's `Debug` form.
6. **The random tests and the stack.** `model` with calls and `LIKE`; `oracle` and
   `order_oracle` with stems; `depth`.
   - Done when: the checks pass, `depth` passes on 448 and 384 KiB, and every
     deliberate break has been made and put back. If `depth` fails on 448 KiB, the
     step stops and reports what overflows (the binder, the evaluator or a derived
     trait) before anything is changed to fit.
7. **The guide and the tidy-up.** Section 14, the guide's snippets run, the list of
   what `src/sql/` names of `tables`, `docs/remaining_work.md`.

**No step has a gate for you**: nothing here is decided by a measurement. Step 1's
gate and step 6's are tests.

## 16. Later, and not part of this plan

- **Aggregates, `GROUP BY`, `HAVING` and `DISTINCT`**: step 4 of the order, from
  section 7's table.
- **A function that makes a key**, or reads a clock or a random number. It cannot be
  folded, an `INSERT ... SELECT` must call it once a row, and a transaction run
  again would make another value: each needs deciding.
- **Functions an application adds**, as it adds collations: a table on the handle in
  place of the layer's list.
- **`system.functions`**, a system table of the names and what each takes.
- **More functions**: a number of digits for `round`, `sign`, `power`, `sqrt`,
  `least`, `greatest`, `hex`, `typeof`, `lower` and `upper` past ASCII, dates.
- **`||`, `%` and `CASE`**: the grammar's first (`docs/remaining_work.md`, section
  7, "Outside the order"). `concat`, `mod`, `coalesce` and `nullif` stand in.
- **`REGEXP`**, with an engine written here.
- **A `LIKE` that leaves the filter**: a pattern that is its stem and one `%`, under
  a collation whose range is exact.
- **A `LIKE` with no wildcard read as a point**, where the collation says a whole
  value equal character by character is equal.
- **A stem from a pattern that is not a constant**: a range made when the plan runs,
  which joins make first (step 5 of the order).
- **An index on a function of a column** (`lower(name)`), which `tables` and the
  grammar would both need.
- **A collation resolved once** in place of found by name for each character
  compared (the expressions plan, section 18).
- **A call simplified when only some arguments are constants**: `coalesce(1, a)`.
- **A function's result carrying a collation**, if assumption 8 goes the other way.
- **`@plan` in the script files**, and **a scenario in the load tool**.

## 17. What I checked

**Read:** `CLAUDE.md`; `docs/remaining_work.md`, whole; `.claude/rules/sql.md`,
`sqlparse.md`, `tables.md`, `model.md` and `client-guide.md`; `src/sql/expr.rs`,
`expr/bind.rs`, `expr/eval.rs` and `plan/index.rs`, whole; in `src/sql/names.rs`, its
opening and `find`; in `plan/query.rs`, `check_forms`; `src/sql/error.rs`'s `NameError`;
in `sqlparse/src/ast.rs`, `ExprKind::Function`, `FunctionArgs`, `Like` and `Regexp`;
`docs/sqlparse.md` from "Expressions" to the end; in `src/model/tables/schema.rs`,
`Collations` whole; the `Collation` trait and its two implementations' heads in
`src/collections/strings.rs`; `held` in `src/sql/plan/order.rs`;
`docs/index-picking-plan.md`, section 9, and `docs/sql-order-limit-plan.md`, section 13,
the oracle's rule; `docs/sql-order-limit-plan.md`, its opening, sections 1 to 4 and 14
to 20 and its assumptions, for the form of a plan; `docs/sql-expressions-plan.md`,
section 4 and assumption 3; `docs/index-picking-plan.md`, section 6's known limit;
`docs/client/sql.md`, section 5; the outline of `src/sql/tests/model.rs`.

**Run:** searches only. `a function`, `LIKE` and `REGEXP` in `sqltests/`,
`src/sql/tests/` and `src/sqltest/` (section 13's list, each file's expectations
counted); `NameError`'s variants in `src/sqltest/` (`format.rs` alone) and
`docs/sqltest.md` (section 6); the seventeen names and the five aggregates' in
`sqlparse/src/lexer.rs` (none is a keyword); the callers of `index::pick` and `usable`;
`AsciiCaseInsensitive::compare` (bytes, ASCII letters lowered, which section 9's end for
`nocase` rests on). `git log
-1 --format=%h` gave `4510513`. Nothing was compiled.

**Not checked:**

- **What other databases do**, none of it looked up, and so none of it asserted
  above. From memory, for you to weigh the assumptions by: SQLite's `LIKE` ignores
  ASCII case whatever the column's collation, and PostgreSQL's does not ignore it;
  MySQL's follows the collation; PostgreSQL's default escape is a backslash and
  SQLite's is none; SQLite's `substr` reads a negative start from the end; MySQL's
  `concat` gives NULL for a NULL and PostgreSQL's passes over it; SQLite has a
  scalar `min(a, b)`.
- **That no value has a length limit in `tables`** that `MAX_TEXT` should follow: I
  found none in the guide's `tables.md` by a search for "large", and did not read
  the store.
- **The size of `Bound` with the two variants**, and what they add to the frames of
  the derived traits: step 6 measures.
- **`src/sql/tests/model.rs`, `oracle.rs`, `ranges.rs` and `picking.rs`**, past
  `.claude/rules/sql.md`'s account of them and `model`'s outline: how `K` best takes
  a call, and how `ranges` calls `usable`, are the build's to find.
- **The tests that call `usable` directly**, whose arguments change: a search found
  one, in `src/sql/tests/ranges.rs`; I did not read it.
- **How `sqltest`'s `format.rs` lists the `NameError`s**, past the three lines the
  search showed.
- **`docs/client/sql.md`** outside section 5, and `tables.md` and `introduction.md`,
  for what section 14 says of them.
- **`docs/sqltest.md` and `.claude/rules/sqltest.md`**, past their error table and
  their list of folders: where a case best sits inside each file is the build's.
- **That a `LIKE` chain passes the types at any height**: a `LIKE` gives a BOOLEAN
  and takes TEXT, so the tallest one is a tall TEXT expression inside it. `depth`'s
  shapes are the build's.
## Assumptions

You answered all seventeen on 25 November 2026, each put to you as a question with
its other choices. All are **confirmed** as written, and the plan above builds them.
None is open.

1. **The seventeen functions of section 4**, and no others. *Other choices:* fewer
   (only what stands in for the missing `||`, `%` and `CASE`: `concat`, `mod`,
   `coalesce`, `nullif`, with `length`, `lower`, `upper` and `substr`); or more from
   section 16's list.
2. **A function's name is found by the rule of names**, stored in lower case: any
   ASCII case unquoted, exactly when quoted; an unknown one is `Name`, `NoFunction`,
   found by the binder after the table. *Other choices:* a quoted name without
   regard to case too; or an unknown name refused by the walk, before the table, as
   `a function` is today.
3. **`lower` and `upper` change ASCII letters alone**, as `nocase` and the rule of
   names do. *Other choice:* Unicode's, by Rust's tables, which change with the
   compiler's version.
4. **TEXT is counted in characters**, Unicode scalar values, and positions start at
   1; a BLOB in bytes. *Other choice:* bytes for TEXT too.
5. **`substr(x, start, count)` is the positions from `start` to `start + count -
   1`** that exist, a `start` below 1 allowed, and a `count` below zero an error.
   *Other choice:* a negative `start` counts from the end, and a negative `count`
   reads backwards.
6. **A NULL argument gives NULL** in every function, `concat` included, but in
   `coalesce` and as the second argument of `nullif`; and NULL comes before a
   function's own error. *Other choices:* `concat` passes over NULLs; or an error
   comes first (`mod(NULL, 0)` is `division by zero`).
7. **Arguments are strict**: `round`, `floor` and `ceil` take a REAL alone,
   `coalesce` arguments of one type, and no INTEGER becomes a REAL to fit. *Other
   choice:* an INTEGER is taken where a REAL is wanted, here alone.
8. **A function's TEXT result has no collation.** *Other choice:* `coalesce`,
   `nullif`, `substr` and the `trim`s give their first argument's.
9. **Every function is deterministic**, and none makes a key, reads a clock or a
   random number. *Other choice:* `random()` or a key-maker in this plan, with a
   rule for folding and for a transaction run again.
10. **A function's result is at most 16 MiB** (`MAX_TEXT`), past which it is `a
    value too long`. *Other choices:* another size; or no limit.
11. **`LIKE` compares by the collation a comparison of its two operands would**,
    character by character. *Other choices:* always exactly, by code point, with
    `lower(name) LIKE ...` for the rest; or always without regard to ASCII case.
12. **No escape character without `ESCAPE`**; the escape then any character is that
    character; an escape that is not one character, and a pattern that ends in its
    escape, are `Evaluation` errors. *Other choices:* a backslash by default; an
    escape before anything but `%`, `_` and itself an error.
13. **`REGEXP` stays refused.** *Other choice:* a small engine in this plan.
14. **The five aggregates' names and types are section 7's**, each refused as `an
    aggregate function`, and there is no scalar `min` or `max`. *Other choices:*
    more aggregates named now (`total`, `group_concat`); or `min(a, b)` and `max(a,
    b)` as scalar functions, told from the aggregates by their number of arguments.
15. **`tables::Collations` gains `compare_text` and a collation's end function**,
    against "The planner and the evaluator". *Other choices:* the layer trusts the
    names `binary` and `nocase` to be the library's, and reads a stem's range for
    them alone, which gives wrong rows without a word on a handle that put another
    order under either name; or no `LIKE` through an index in this plan, with steps
    1 and 5 left out.
16. **A `LIKE` read through an index always stays in the filter.** *Other choice:* it
    leaves when the pattern is its stem and one `%` and the collation's range is
    exact, which needs the end function to say so.
17. **No new folder of script files**: the cases go into `select/`, `arithmetic/`,
    `logic/`, `compare/`, `index/`, `params/`, `writes/` and `refused/` (section 13's
    table). The text functions fit `select/` least well. *Other choice:* one folder,
    `functions/`, for the calls, with `LIKE` still in `compare/` and `index/`.

## Implementation notes

Built on 25 November 2026, every step, against `bdc7a04` with the working tree as the
plan found it. Steps 2 and 3 share one pipeline and were built together. `cargo test`
(974 tests of the library, 317 script tests among them as 12 folders, and `sqlparse`'s),
`cargo clippy --all-targets -- -D warnings` and `cargo fmt --check` pass, the files back
in CRLF. No commit was made. Nothing departs from the plan but where a report below says
so: the end function's builder (step 1), and `write_oracle`'s count of statements (step
6).

### Step 1: below the layer

`Collations::compare_text(name, a, b)`; `with_stem_end(name, f)`, a builder that gives
the collation already under `name` its end function (it panics for a name the set
lacks, a mistake of the program's), and which a later `with` or `with_prefix` of the
name drops. **A departure from section 9's wording**: the end function is not given
with the collation in one call, as `with_prefix` gives the prefix function, but added
to one there, so that a collation with or without a prefix function can take one
(`Collations::new().with_prefix(..).with_stem_end(..)`); the read is as the plan has
it; `stem_end(name, stem) -> Option<Option<String>>`, `None` for a collation the
set lacks or one with no end function, `Some(None)` for no end. The library's two are
`binary_stem_end` and the same of the stem in ASCII lower case.

Tests in `src/model/tables/tests/schema.rs`: `compare_text` against `compare` in three
collations and a name the set lacks; **the gate**, the contract over 20,000 random stems
and strings of the plan's alphabet in both collations (16,778 strings that begin with
their stem, all in range; 13,355 under `binary` that do not, none in range; 866 with no
end; 19 extra under `nocase`, as section 9 says), passed with no string lost, so step 5
is built for both; the edges by hand; a collation from `with` or `with_prefix` with no
end function. Deliberate breaks (each failed `the_stem_end_keeps_its_contract` and
`the_stem_ends_at_their_edges`, and was put back): the end one code point short;
U+10FFFF not dropped; the surrogates not passed over; `nocase`'s end made from the stem
as written.

### Steps 2 and 3: a call, and the seventeen functions

Built together, since they share one pipeline. `expr/func.rs` (`Function`, `Named`,
`FUNCTIONS`, the 22 names; `Spec`, `Takes`, `Function::spec`, `takes` and `result`;
`run`, the dispatch), `expr/text.rs` (the functions, and `MAX_TEXT`, exported as
`sql::MAX_TEXT`), `names::function`, `NameError::NoFunction` (and its name among the
script files' `NAME_ERRORS`), `Bound::Call`, `Binder::call`, `eval::call` and `nullif`,
`foldable`, and the walk going into a call's arguments and refusing an aggregate by
name. `SELECT coalesce(name, '') FROM system.tables WHERE length(name) > abs(?)` runs in
`sqltests/select/functions.sqltest`, the first test.

Choices the plan left to the build:

- **The texts of a function's refusals**, one for its count and one for its types,
  each its own: `` `length` takes one argument ``, `` `substr` takes two or three
  arguments ``, `` `concat` takes two or more arguments ``; `` `length` takes TEXT or a
  BLOB ``, `` `substr` takes TEXT or a BLOB, then INTEGERs ``, `` `round` takes a REAL ``,
  `` `mod` takes INTEGERs ``, `` `coalesce` takes values of one type ``, `` `nullif`
  takes two values of one type `` (as `=`'s, which takes an INTEGER and a REAL too).
- **`MAX_TEXT` is public**, `db::sql::MAX_TEXT`, so that the guide can name it as it
  names `tables`' limits.
- **A value of a type the binder lets through no other** is `a value of the wrong type`
  in `text.rs`, an `Evaluation` error at the call, not a panic, as `eval.rs`'s `a value
  that is not a number` is.
- **`coalesce` with an INTEGER and a REAL** is refused at the call, `found` the first
  typed argument's type and the one that differs.

Tests: `functions` (new, nine tests), `types::every_function_for_every_type` (1,248
calls against a rule written apart), and the script files `select/functions`,
`arithmetic/functions` and `logic/null` (new) and cases in `writes/` (each file),
`params/params` and `compare/collations`. The refusals of `a function` were rewritten:
`refused/query.sqltest`, `refused/writes.sqltest`, `params/params.sqltest`,
`writes/insert.sqltest` and `writes/update.sqltest`, as the plan's search found, an
aggregate or `REGEXP` in a function's place, and new tests for an unknown name, `*`,
`DISTINCT`, the count, the types and their order. None was in `src/sql/tests/`.

### Step 4: `LIKE`

`expr/like.rs` (`Part`, `Pattern` with `Read` and `Operands`, `Pattern::of`, `read`,
`stem`, `matches`, `run`, `read_and_run`), `Bound::Like` (its pattern boxed), the
binder's `like` and the evaluator's, `foldable`, and `LIKE` out of the walk.
`sqltests/compare/like.sqltest`'s first test gives `name LIKE 'A%'` different rows on a
`binary` and a `nocase` column.

Choices: a constant pattern
is read when its pattern and its escape (if any) are constant TEXT, so a constant NULL
pattern stays `Operands` and gives NULL for each row after the value is evaluated, as
section 8 asks; the matcher collects the value's characters into a `Vec<char>` once.

Tests: `like` (new, seven tests: every case both as literals and as parameters, and
`NOT LIKE` of each), `types::like_for_every_type` (288), `compare/like.sqltest` (new)
and cases in `compare/collations`, `params/params` and `writes/` (`update`, `delete`).

### Step 5: `LIKE` through an index

`Usable::leaves`, `usable` given the collations with an arm for a `LIKE`, and `walk`
pushing to `answered` only what leaves; `pick`'s one call changed. `WHERE s LIKE
'ann%'` on an index on `s` shows `Range { from: Included([Text("ann")]), to:
Excluded([Text("ano")]) }` and `Some(Like { .. })` as the filter (`picking::
a_like_and_its_range`).

Tests: `ranges` (`LIKE` conjuncts of twenty patterns, an escape now and then, `NOT
LIKE` and another collation, on the TEXT columns of both collations: no row lost, none
answered; 99 walks with a `LIKE`'s bound, 72 of them with another conjunct answered
beside it), `picking` (`a_like_and_its_range`, every form of the plan's list;
`a_like_reads_the_scans_rows`, the index's rows against a scan's of the value made a
call), `held` (`a_like_read_in_the_indexs_order`, forwards and backwards at three
factors), `index/like.sqltest` (new) and `cut`'s one `Usable` given `leaves`.

### Step 6: the random tests and the stack

`model`: `K::Call` and `K::Like`; the generator makes calls of every type (arguments by
`stored`, of the type a function takes exactly, `nullif`'s second agreeing with the
first) and `LIKE`s (a pattern a constant of fifteen or any TEXT, an escape one time in
three); `type_of` names every form, so a call is never taken for a BOOLEAN; the text
literals, and so the table's rows, gained `a%`, `_b`, `%`, `!` and `a!%`, so that a
column holds patterns. The reference runs the functions on `Vec<char>` and `LIKE` by a
matcher that recurses. Of 600 statements, 448 have a call and 159 a `LIKE` (after the review's change to the generator), and the
test now asserts both and that the errors of the escape, `a negative length` and
`division by zero` are reached. `oracle`: `like_conjunct`, one TEXT conjunct in three
(70 plans read a stem's range, counted exactly since the review, asserted over 30); `order_oracle`
takes it through `random_where`. **`write_oracle` runs 500 statements**, not 400: the
random stream moved, and its count of `InIndexOrder` fell to 6 of the 8 it asserts; at
500 it is 9. The bound is as it was.

`depth`: calls nested 31 deep (the parser's limit) alone, as a call's argument (30) and
as each operand of a `LIKE`, a chain of 126 `+` as a call's argument, 126 `COLLATE`s as
a `LIKE`'s value, pattern and escape, and 62 `CAST`s nested as its pattern. **It passes
on 448 and 384 KiB, 10 runs of 10 each**, and overflows on 320 KiB as before. `Bound` is
64 bytes, as it was: the `LIKE`'s pattern is boxed, and a call's variant is no larger
than a comparison's.

### Step 7: the guide and the tidy-up

`docs/client/sql.md` (the opening, section 3's errors, section 4's refusals and order
of refusals, "Reading through an index" with the stem, section 5.1's table, 5.3, 5.6,
the new 5.8 and 5.9, 6, 9 and a rule 11), `tables.md` (`compare_text` and the end
function), `introduction.md` (its table and section 4); `docs/sqltest.md` (`NoFunction`,
the folders); `.claude/rules/sql.md`, `tables.md`, `sqlparse.md`, `sqltest.md` and
`client-guide.md`; `CLAUDE.md`; `docs/remaining_work.md`; `src/sql.rs`'s documentation.
The guide's two new snippets were run on a local system through a throwaway example,
deleted after.

### The deliberate breaks

Each was made, seen to fail the tests named, and put back by the reverse edit, the file
touched after; a script made them one after another and checked that the working tree
came back as it was.

| Break | Tests that failed |
| --- | --- |
| The `LIKE` conjunct taken out of the filter | 8: `oracle::an_index_plan_gives_what_the_scan_gives`, `order_oracle::a_tail_through_an_index_gives_what_the_scan_gives`, `picking::a_like_and_its_range`, `picking::a_like_reads_the_scans_rows`, `ranges::the_ranges_agree_with_the_evaluator`, `write_model::random_writes_against_a_model`, `write_oracle::an_index_write_does_what_the_scan_write_does`, `sqltest index` |
| A stem's range used for `NOT LIKE` | 6: `oracle::an_index_plan_gives_what_the_scan_gives`, `order_oracle::a_tail_through_an_index_gives_what_the_scan_gives`, `picking::a_like_and_its_range`, `write_model::random_writes_against_a_model`, `write_oracle::an_index_write_does_what_the_scan_write_does`, `sqltest index` |
| A stem's range used for a `COLLATE` other than the column's | 2: `picking::a_like_and_its_range`, `sqltest index` |
| The stem read through a wildcard | 5: `order_oracle::a_tail_through_an_index_gives_what_the_scan_gives`, `picking::a_like_and_its_range`, `ranges::the_ranges_agree_with_the_evaluator`, `sqltest index`, `sqltest writes` |
| The stem stopped at an escaped wildcard | 1: `picking::a_like_and_its_range` |
| `_` matching a byte | 7: `like::the_collation`, `like::the_wildcards_in_every_place`, `model::the_layer_agrees_with_a_reference`, `oracle::an_index_plan_gives_what_the_scan_gives`, `write_oracle::an_index_write_does_what_the_scan_write_does`, `sqltest compare`, `sqltest index` |
| `%` not matching nothing | 5: `like::the_wildcards_in_every_place`, `oracle::an_index_plan_gives_what_the_scan_gives`, `order_oracle::a_tail_through_an_index_gives_what_the_scan_gives`, `write_model::random_writes_against_a_model`, `write_oracle::an_index_write_does_what_the_scan_write_does` |
| The value matched without its end | 8: `like::the_wildcards_in_every_place`, `model::the_layer_agrees_with_a_reference`, `oracle::an_index_plan_gives_what_the_scan_gives`, `order_oracle::a_tail_through_an_index_gives_what_the_scan_gives`, `write_model::random_writes_against_a_model`, `write_oracle::an_index_write_does_what_the_scan_write_does`, `sqltest compare`, `sqltest index` |
| The matcher never going back to the last `%` | 12: `like::a_pattern_from_a_column_and_a_call`, `like::many_percents_end`, `like::the_collation`, `like::the_escape`, `like::the_wildcards_in_every_place`, `model::the_layer_agrees_with_a_reference`, `oracle::an_index_plan_gives_what_the_scan_gives`, `order_oracle::a_tail_through_an_index_gives_what_the_scan_gives`, `write_oracle::an_index_write_does_what_the_scan_write_does`, `sqltest compare`, `sqltest index`, `sqltest writes` |
| A `LIKE` under `nocase` matched exactly | 10: `held::a_like_read_in_the_indexs_order`, `like::the_collation`, `like::the_escape`, `model::the_layer_agrees_with_a_reference`, `oracle::an_index_plan_gives_what_the_scan_gives`, `order_oracle::a_tail_through_an_index_gives_what_the_scan_gives`, `write_oracle::an_index_write_does_what_the_scan_write_does`, `sqltest compare`, `sqltest index`, `sqltest writes` |
| A `LIKE` under `binary` without regard to case | 10: `like::the_collation`, `like::the_wildcards_in_every_place`, `model::the_layer_agrees_with_a_reference`, `oracle::an_index_plan_gives_what_the_scan_gives`, `order_oracle::a_tail_through_an_index_gives_what_the_scan_gives`, `picking::a_like_reads_the_scans_rows`, `ranges::the_ranges_agree_with_the_evaluator`, `write_oracle::an_index_write_does_what_the_scan_write_does`, `sqltest compare`, `sqltest index` |
| The escape found by the collation | 2: `like::the_escape`, `write_model::random_writes_against_a_model` |
| A constant pattern that cannot be read raised by `create_plan` | 2: `like::a_pattern_from_a_column_and_a_call`, `like::the_escape` |
| `coalesce` evaluating every argument, then taking the first not NULL | 6: `functions::coalesce_stops`, `model::the_layer_agrees_with_a_reference`, `oracle::an_index_plan_gives_what_the_scan_gives`, `order_oracle::a_tail_through_an_index_gives_what_the_scan_gives`, `write_oracle::an_index_write_does_what_the_scan_write_does`, `sqltest logic` |
| A NULL argument running the function | 15: `functions::a_call_in_every_place`, `functions::errors_at_a_row`, `functions::null_in_each_place`, `like::a_pattern_from_a_column_and_a_call`, `model::the_layer_agrees_with_a_reference`, `oracle::an_index_plan_gives_what_the_scan_gives`, `order_oracle::a_tail_through_an_index_gives_what_the_scan_gives`, `picking::a_like_reads_the_scans_rows`, `write_model::random_writes_against_a_model`, `write_oracle::an_index_write_does_what_the_scan_write_does`, `sqltest arithmetic`, `sqltest compare`, `sqltest index`, `sqltest logic`, `sqltest select` |
| `nullif(1, NULL)` giving NULL | 7: `functions::null_in_each_place`, `model::the_layer_agrees_with_a_reference`, `oracle::an_index_plan_gives_what_the_scan_gives`, `order_oracle::a_tail_through_an_index_gives_what_the_scan_gives`, `write_model::random_writes_against_a_model`, `write_oracle::an_index_write_does_what_the_scan_write_does`, `sqltest logic` |
| A NULL operand of `LIKE` raising its escape's error | 5: `like::the_escape`, `model::the_layer_agrees_with_a_reference`, `oracle::an_index_plan_gives_what_the_scan_gives`, `order_oracle::a_tail_through_an_index_gives_what_the_scan_gives`, `sqltest compare` |
| `substr` counting bytes | 3: `functions::each_function_at_its_edges`, `sqltest params`, `sqltest select` |
| `abs` of the smallest INTEGER wrapping | 8: `functions::a_call_folded`, `functions::errors_at_a_row`, `model::the_layer_agrees_with_a_reference`, `oracle::an_index_plan_gives_what_the_scan_gives`, `order_oracle::a_tail_through_an_index_gives_what_the_scan_gives`, `write_oracle::an_index_write_does_what_the_scan_write_does`, `sqltest arithmetic`, `sqltest writes` |
| `mod` with the sign of `b` | 6: `functions::each_function_at_its_edges`, `model::the_layer_agrees_with_a_reference`, `order_oracle::a_tail_through_an_index_gives_what_the_scan_gives`, `write_model::random_writes_against_a_model`, `write_oracle::an_index_write_does_what_the_scan_write_does`, `sqltest arithmetic` |
| A quoted name matched without regard to case | 3: `functions::the_name_by_the_rule`, `sqltest refused`, `sqltest select` |
| An unknown name refused before the table | 4: `functions::the_name_by_the_rule`, `sqltest params`, `sqltest refused`, `sqltest select` |
| The walk stopping at a call | 2: `functions::the_name_by_the_rule`, `sqltest refused` |
| A call with constant arguments not folded | 1: `functions::a_call_folded` |
| A call folded though it fails | 7: `functions::a_call_folded`, `functions::errors_at_a_row`, `functions::the_16_mib_edge`, `model::the_layer_agrees_with_a_reference`, `order_oracle::a_tail_through_an_index_gives_what_the_scan_gives`, `sqltest arithmetic`, `sqltest writes` |

Step 1's four breaks are in its report above. Each break here failed at least one test
that names what it breaks (`functions`, `like`, `picking` or a script file), and most
the random tests too. The coalesce break was made twice: first so that every argument
went through the path of the other functions, which made `run` reach its `unreachable!`
for `coalesce` and failed sixteen tests; then as written above.

### The review

One fresh agent read the change against sections 1 to 16 and found no bug in the core;
five points, each judged and the accepted ones reproduced by a failing test first:

1. **`LIKE` found its collation before it bound its escape**, so `s LIKE n ESCAPE 5`, `n`
   of another collation than `s`, was `Invalid` where section 11's order ("binds its
   three operands and finds the collation") gives `Type` at `5`, and `ESCAPE nope`
   `NoColumn`. Accepted: the binder now binds and checks all three, then finds the
   collation. `like::the_types` and `compare/like.sqltest` pin both.
2. **`MAX_TEXT` was checked in `replace` and `concat` alone**, so `upper(?)` of a 17 MiB
   parameter gave 17 MiB, while `replace(?, 'q', 'r')` of it, which lengthens nothing,
   failed. Accepted as assumption 10 is worded ("a function's result is at most 16
   MiB"): the evaluator checks every call's TEXT or BLOB result (`eval::within`,
   `text::too_long`), `coalesce` and `nullif` included; `replace` and `concat` still
   work out their length before they make it. `the_16_mib_edge` holds nine calls past
   the limit and five within it (a `substr` that drops a byte, `length` and `instr` of
   the long value), and `model`'s reference checks every result alike. The guide's
   section 5.9 says so.
3. **`depth` had no `LIKE` inside a `LIKE`**, which, through a cast of its BOOLEAN to
   TEXT, nests a `Bound` inside a `Pattern` at each level. Accepted: two shapes, as the
   value (62 deep) and as a pattern read for each row (31). On 448 and 384 KiB, 10 runs
   of 10 each, it passes, and it overflows on 320 as before.
4. **Coverage**: `Gen::call` never made a TEXT `coalesce` (its roll of six left that arm
   out): accepted, a roll of seven. `oracle`'s count of plans that read a stem counted
   any plan through a TEXT index whose `Debug` form held `Like {`: accepted, it now
   counts a plan one of whose ranges runs from the stem of a `LIKE` its filter keeps to
   the stem's end (70 of 1,000; it asserts over 30). The errors `model` cannot reach
   (`abs`'s overflow, which arithmetic's hides, and `a value too long`, which its short
   values never reach): rejected, nothing small reaches them, and `functions` holds
   both.
5. **Documentation**: `tables.md` now says `stem_end` is `None` for a name the set lacks
   too. The `Type` text of `nullif`, `` `nullif` takes two values of one type ``, which an
   INTEGER and a REAL pass: kept, as `=`'s own text is the same.

The random streams moved again with the roll of seven; every count still clears its
bound.
