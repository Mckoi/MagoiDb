# The types of `tables` in the SQL parser: design plan

This is a plan for changing the SQL parser (`sqlparse/`) so that its grammar and its
AST can express every type of the table model (`db::model::tables`): INTEGER, REAL,
TEXT, BLOB and BOOLEAN. It adds a blob literal, `BLOB` and `BOOLEAN` as types of
`CAST`, and the exponent form of a REAL literal. It changes nothing in `db`:
`sqlparse` still names nothing there and has no dependencies, and `tables` does not
learn of the parser.

```text
[SQL layer, not built] -> [tables]
          |
          +-------------> [sqlparse]   (this plan)
```

It stays within `SELECT`, the one statement the parser has. It does not plan the SQL
layer, and what values mean when they are compared or stored is that layer's (section
9).

**The dialect is its own (decided).** Your words: "I don't want to emulate SQLite
directly." SQLite stays a reference: the parser keeps its precedence, and where this
plan reads something as SQLite does it says so. But SQLite's behaviour is not the
target. Where the dialect departs, the departure is a choice, written down in
`docs/sqlparse.md`, and not a defect.

Decisions that came from you are marked **(decided)**. The choices I proposed and you
accepted are marked **(agreed)**. Everything else is mine, and the two that still
want your word are in [Open questions](#open-questions).

**Status:** built on 21 November 2026, all four steps, not committed; the two open
questions were answered as recommended, and the Implementation notes at the end give
each step's report. Written on 21 November 2026, against `b06af0c`. You
answered the seven questions of the first version the same day
([Your answers](#your-answers)): five accepted as written, exponent literals taken
into the plan where I had left them out, and quoted identifiers given a plan of their
own. Section 12 says what I read in the code, what I ran on a real SQLite, and what I
did not check.

In short, three changes, in four build steps (one each, then a check of values and
the tidy-up):

1. **A blob literal**, `x'0aFF'` or `X'0aFF'`: a new token, and `ExprKind::Blob`.
2. **`CAST(expr AS BLOB)` and `CAST(expr AS BOOLEAN)`**: two variants of `DataType`,
   and two more names that are not reserved.
3. **Exponent literals**, `1e3` and `1.5E-3`: the lexer alone, and the same
   `ExprKind::Decimal`.

Six things are easy to miss:

- **BOOLEAN is a type of its own (decided).** `TRUE` and `FALSE` are BOOLEAN values,
  not the integers 1 and 0, and `CAST(.. AS BOOLEAN)` gives a BOOLEAN. SQLite has no
  such type; this is the dialect's largest departure from it (section 5).
- **No statement that parses today changes its meaning.** `x'01'` is now the name `x`
  followed by a string, and `1e3` is a bad integer; both are always errors (sections 4
  and 6).
- **A blob literal ends at the first quote (agreed).** `''` is not an escape inside
  one, as it is in a string (section 4).
- **`1e3` is a REAL**, not the integer 1000, and a literal too large for an `f64` is
  refused, where one too small is zero (section 6).
- **A new variant of `ExprKind` can cost stack in every level of every tree**, in the
  derived `Debug`, `Clone` and `PartialEq` of a debug build, although a blob is a leaf
  and adds no recursion. Step 1 measures it again (section 7).
- **Names are the one thing `tables` holds that the parser cannot say.** They are not
  types, and they have a plan of their own, `docs/quoted-identifiers-plan.md`
  (section 8).

## 1. Terms

| Term | Meaning |
| --- | --- |
| **Blob literal** | `x'..'` or `X'..'`: an even number of hex digits between quotes, each pair a byte. |
| **Exponent literal** | A number with `e` or `E` and a power of ten: `1e3`, `1.5E-3`. |
| **Mantissa** | The part of an exponent literal before the `e`. |
| **Type name** | A word after `AS` in a `CAST`. An identifier, not a reserved word, given a meaning in that one place. |
| **The SQL layer** | The planner and executor to come, which reads this AST and calls `tables`. |
| **The stack test** | `deepest_inputs_fit_on_a_1_mib_stack` in `sqlparse/tests/parse.rs`. |
| **A departure** | Something this dialect reads differently from SQLite, or accepts or refuses where SQLite does the other. Written down, not fixed. |

## 2. What `tables` holds, and what the parser can say

`Type` and `Value` are in `src/model/tables/value.rs`.

| In `tables` | The parser today | Gap |
| --- | --- | --- |
| NULL | `NULL`; `IS [NOT] NULL`, `ISNULL`, `NOTNULL` | Nothing |
| INTEGER, any `i64` | `ExprKind::Integer`, `i64::MIN` as one literal | Nothing |
| REAL, any `f64` | `ExprKind::Decimal`: digits, a point, digits; always finite | Every finite value can be written, but the largest takes 309 digits: **exponent literals**. No infinity and no NaN (section 9) |
| TEXT, any UTF-8 | `ExprKind::String`, a Rust `String`; `''` for a quote | Nothing. A string of any length and any characters, the empty string apart from NULL |
| BOOLEAN | `ExprKind::Boolean`: `TRUE`, `FALSE`; `IS [NOT] TRUE`, `IS [NOT] FALSE` | Nothing in literals |
| BLOB, any bytes | No literal | **A blob literal** |
| A type's name | `CAST` takes `INTEGER`, `REAL`, `TEXT` | **`BLOB` and `BOOLEAN`** |
| A collation of a TEXT column, by name | `COLLATE name`, any identifier | The library's two, `binary` and `nocase`, can be said. Names in general: section 8 |
| Any value | A bind parameter | Nothing: a parameter carries a blob, an infinity or anything else |

Two things I looked for and found no gap in:

- **A TEXT or BLOB value over 255 bytes** is stored apart by `tables`
  (`INLINE_MAX`). Neither literal has a limit on its length, so nothing.
- **A row id** is a `u64` from 1, and an integer literal is an `i64`. Ids are given
  out in order from 1, so one past `i64::MAX` is not met in practice. Nothing.

## 3. What was found beyond the two changes first expected

- **Exponent literals.** The parser refused them on purpose
  (`decimal_literal_errors` pins `1e3` and `1.5e3` as errors). You decided to support
  them **(decided)**; section 6.
- **Names.** `tables` allows any 1 to 255 bytes of UTF-8 as a name of a table, a
  column, an index or a collation. The parser's identifiers are ASCII letters, digits
  and `_`, not starting with a digit, not a reserved word, and there are no quoted
  identifiers. So a table called `order`, `my table` or a name with a letter outside
  ASCII cannot be queried. Quoted identifiers are planned apart **(decided)**, in
  `docs/quoted-identifiers-plan.md`.
- **SQLite has no BOOLEAN to cast to.** There `CAST(5 AS BOOLEAN)` is the integer 5.
  With BOOLEAN a type of its own, this dialect means something else by the same words
  (section 5).
- **Hex integers** (`0x1F`), which SQLite reads, the parser refuses. Every integer
  can be written in decimal: nothing.
- **A string as an alias.** SQLite lets a string stand as an alias, so it reads
  `x'01''02'` as a blob with the alias `'02'`. The parser has no such alias, and
  there it is an error at `'02'`. A departure that was already there; nothing to
  change.

## 4. The blob literal

**Grammar.** A new operand, beside strings:

```
blob := ("x" | "X") "'" (hex hex)* "'"
```

with nothing between the `x` and the quote. Hex digits are `0-9`, `a-f` and `A-F`.
`x''` is the empty blob.

**It ends at the first quote, with no `''` escape (agreed).** `x'01''02'` is the blob
`01` and then the string `'02'`. SQLite reads it the same way.

**The AST.** `ExprKind::Blob(Vec<u8>)` **(agreed)**, a leaf, with the span of the
whole literal, the `x` and both quotes included.

**The lexer** (`sqlparse/src/lexer.rs`):

- `TokenKind::Blob(Vec<u8>)` **(agreed)**.
- In `tokenize`, a byte `x` or `X` directly followed by `'` goes to a new `lex_blob`
  **(agreed)**; the arm stands before the one for words. Any other word that begins
  with `x`, and `x` followed by a space and a string, lex as they do now.
- `lex_blob` finds the next `'`. What lies between must be hex digits, an even number
  of them.

**The parser** (`sqlparse/src/parser.rs`): one arm in `parse_prefix`, a single call as
its doc comment asks, the same shape as the arm for strings:
`TokenKind::Blob(value) => Ok(self.boxes.leaf(ExprKind::Blob(value), token.span))`.
A leaf takes no level of `MAX_EXPR_DEPTH` and needs no `node_height` check.

**Errors: three messages (agreed)**, each with a span, found by the lexer:

| Input | Message | Span |
| --- | --- | --- |
| `x'0g'`, `x'01 02'` | `blob literal has a character that is not a hex digit` | The whole literal |
| `x'abc'`, `x'0'` | `blob literal has an odd number of hex digits` | The whole literal |
| `x'01` | `unterminated blob literal` | From the `x` to the end of the input, as for a string |

A character that is not a hex digit is reported before an odd count. **The messages
do not repeat the literal's text (agreed)**, as the number errors do, because a blob
can be very long; the span points at it.

**Why nothing that parses today changes.** Today `x'01'` is two tokens, the
identifier `x` and a string. An identifier is a column, a table, an alias, a function
name, a type name or a collation, and none of those can be followed by an operand: a
string comes only after an operator, a keyword, a comma or an opening parenthesis. So
every statement holding `x'` outside a string or a comment is an error today. Step 1
tests this on generated statements, before it changes anything, instead of resting on
the argument.

**What a blob may be an operand of** is not the parser's business: `x'01' + 1` and
`x'01' LIKE 'a'` parse, as `'a' + 1` does.

## 5. BOOLEAN, and `BLOB` and `BOOLEAN` in `CAST`

**BOOLEAN is first class (decided).** It is a type of its own, as it is in `tables`,
and not a name for a number:

- `TRUE` and `FALSE` are BOOLEAN values. They are not 1 and 0. The AST already says
  so: `ExprKind::Boolean(bool)` is a literal of its own, not an `Integer`.
- `CAST(expr AS BOOLEAN)` gives a BOOLEAN **(agreed)**.
- The grammar needs nothing else for it. `IS [NOT] TRUE` and `IS [NOT] FALSE` are
  there; that a comparison, `AND`, `OR`, `NOT`, `IN`, `LIKE`, `BETWEEN` and `EXISTS`
  give a BOOLEAN, and that `WHERE` takes one, is the SQL layer's typing and changes
  no syntax.

This departs from SQLite, which has no boolean type: there `TRUE` is the integer 1,
`TRUE + 1` is 2, and `CAST(5 AS BOOLEAN)` is 5, because any words are a type name and
`BOOLEAN` is read as "a number" (run, 3.45.3). `docs/sqlparse.md` will state the
dialect's rule and name the departure.

**Grammar.** `CAST(expr AS type)`, where `type` is now `INTEGER`, `REAL`, `TEXT`,
`BLOB` or `BOOLEAN`, in any case.

**The AST.** `DataType::Blob` and `DataType::Boolean` **(agreed)**. `DataType` stays
`Copy`, and its five variants are then `tables::Type`'s five, by name. The SQL layer
maps one to the other; `sqlparse` does not name `Type`.

**The parser.** Two rows in `TYPES` in `parse_data_type`, and its error becomes
``expected `INTEGER`, `REAL`, `TEXT`, `BLOB` or `BOOLEAN` ``.

**Not reserved.** `BLOB` and `BOOLEAN` are not added to `keywords!`. Like `INTEGER`,
`REAL` and `TEXT` they are identifiers with a meaning only after `AS` in a `CAST`, so
`SELECT blob, boolean FROM blob` still parses, and so does a function called
`boolean(..)`.

**What a cast does** is the SQL layer's to define, not the parser's. One rule I would
recommend to it, so that the question is not left blank:

| From | `CAST(.. AS BOOLEAN)` | `CAST(.. AS BLOB)` |
| --- | --- | --- |
| NULL | NULL | NULL |
| BOOLEAN | Itself | Refused |
| INTEGER, REAL | Zero is false, anything else true | Refused |
| TEXT | `true` and `false`, in any ASCII case, and nothing else | Its UTF-8 bytes |
| BLOB | Refused | Itself |

And from BOOLEAN to INTEGER, 1 and 0: the one place where the two meet, and only
because the query asked. SQLite's cast of a number to BLOB gives the bytes of its
text (`CAST(1 AS BLOB)` is `x'31'`, run), which this table refuses as a conversion
nobody means.

## 6. Exponent literals

**They are supported (decided).** The details below are mine.

**The shape.**

```
real     := mantissa [exponent] | digits exponent
mantissa := digits "." digits
exponent := ("e" | "E") ["+" | "-"] digits
```

In words: the number as it is written today, an integer's digits or `digits.digits`,
then `e` or `E`, an optional sign, and at least one digit. `1e3`, `1E3`, `1.5e-3`,
`1e+2` and `0.5E10` are literals. Nothing may stand between the parts.

**Decisions, each with its reason:**

- **`.5`, `5.` and `1.e3` stay refused**, so the mantissa is exactly what a number is
  today. A `.` joins a number only before a digit, which is what keeps `t.a` and `1.x`
  lexing as they do; the exponent form should not reopen that. (An open question,
  since SQLite reads all three.)
- **A number with an exponent is a REAL, whatever its mantissa**: `1e3` is
  `ExprKind::Decimal(1000.0)`, not `Integer(1000)`. The exponent form is the
  notation for approximate numbers, `1e-3` cannot be an integer, and a literal's type
  should not turn on the sign of its exponent. SQLite reads it the same way.
- **A result that is not finite is refused**: `1e999` is ``decimal literal `1e999` is
  out of range``, the error `9...9.0` with 400 digits gets today. `ExprKind::Decimal`
  is "always finite", and stays so. SQLite reads `9e999` as an infinity; a departure.
- **An underflow gives the nearest `f64`**: `1e-400` is `Decimal(0.0)`, and `1e-320`
  is a subnormal. This is the rule a decimal already follows ("held as the nearest
  `f64`"): `0.` followed by 400 zeros and a 1 parses today, as `0.0`. (An open
  question, since refusing is the other reasonable rule.)
- **A sign belongs to the literal only inside the exponent.** `-1e3` is still
  `UnaryOp::Negate` on `Decimal(1000.0)`.
- **No digit separators** (`1_000e3`), and no limit on the number of digits of an
  exponent: `1e0003` is 1000, and `1e99999999999999999999` is out of range.

**How it lexes.** `lex_number` today takes the whole run of letters, digits and `_`
as one word, "so that `12abc` is one bad literal, not `12` then `abc`", joins a `.`
and a second run when a digit follows the `.`, and then checks the shape. So today
`1e3` is the word `1e3` (``integer literal `1e3` is not a valid number``), `1.5e3` is
the word `1.5e3`, and `1e+2` is the word `1e`, an error, before the `+`. The change:

1. The word, and the fraction, as today.
2. **New:** if the text so far ends in `e` or `E`, and the next byte is `+` or `-`,
   and the byte after that is a digit, take the sign and the run after it into the
   literal.
3. Check the shape: split at the first `e` or `E`; the mantissa must be digits or
   `digits.digits`, and the exponent, after its optional sign, digits and not empty.
   Then Rust's float parser, which reads this shape, and the test for a finite
   result. A number with no `e` or `E` goes the way it goes today.

**What the bad forms give**, following the rule that a number and the letters stuck
to it are one bad literal:

| Input | Tokens | Error, and its span |
| --- | --- | --- |
| `1e` | One bad literal | ``decimal literal `1e` is not a valid number``, `1e` |
| `1e+`, `1e+x` | The sign is not followed by a digit, so it is not taken: the bad literal `1e`, before the `+` is looked at | The same, `1e` |
| `1e3x`, `1e3_0` | One bad literal | ``decimal literal `1e3x` is not a valid number``, the whole word |
| `1e+2x` | The sign and the run after it are taken: one bad literal | The same form, `1e+2x` |
| `1e3e4`, `1ee3` | One bad literal | The same form |
| `1e3.5` | The fraction joins the first word, as today: one bad literal `1e3.5` | The same form |
| `1.5e3.2` | `1.5e3`, then `.`, then `2`, as `1.5.2` lexes today | The parser's, at the `.` |
| `1.e3` | `1`, then `.`, then the name `e3`, as `1.x` lexes today | The parser's, at the `.` |
| `1e999` | One literal | ``decimal literal `1e999` is out of range`` |
| `0x10`, `12abc` | As today | ``integer literal `..` is not a valid number`` |

A bad literal is called a "decimal literal" when it has a `.`, or begins with digits
and then `e` or `E`; otherwise an "integer literal", as now. So `1easy` is a bad
decimal, which is a little odd and harmless.

**Why nothing that parses today changes.** A number's word that holds a letter is an
error today, whatever follows it. Every text this section makes a literal holds an
`e`.

**The AST, the parser and the stack** do not change: the token is the existing
`TokenKind::Decimal`. The stack test is not run again for this step.

## 7. The depth limits and the stack

`.claude/rules/sqlparse.md` ("Depth limits") says what a new variant of `ExprKind`
must do. For this plan:

- **Recursion in the parser:** none added. A blob is a leaf, the casts go through
  `parse_cast` as they do, and exponents are the lexer's.
- **The size of `ExprKind`:** `Vec<u8>` is as large as `String`, which a variant
  already holds, so `Expr` should not grow. Step 1 prints `size_of::<Expr>()` before
  and after, and reports both.
- **The derived traits:** the rules say that in a debug build every variant adds to
  the frames of the derived `Debug`, `Clone` and `PartialEq`, at every level of a
  tree. That is the risk here, and it is measured, not argued.
- **The stack test:** step 1 adds the new forms at the bottom of the deepest nests,
  one case in each family:
  - `in_where(&wrapped("CAST(", " AS REAL)", 62, "x'00ff'"))`: expression depth, with
    a blob as the innermost leaf (step 2 changes one such case to `AS BLOB`);
  - `in_where(&nested_exists(16, &parenthesised(14, "x'00' = x'00'")))`: every limit
    at once;
  - `nested_in_from(16, "SELECT x'00ff' FROM t")`: subqueries in `FROM`.
- **The measurement:** run the stack test as it is, then with `stack_size` changed by
  hand to 512 KiB, 400 KiB and 384 KiB, each with both `{:?}` and `{:#?}` as the test
  already formats. The rules record that it passes on 400 KiB and fails on 384 KiB.
  Done means it still passes on 512 KiB, the half the limits are sized for. The step
  reports where it now passes and fails, and the rules file's "Margin" paragraph is
  brought up to date. The edit to `stack_size` is not kept.
- **If it fails on 512 KiB:** the step stops and asks. The rules give the two
  remedies, a lower `MAX_EXPR_HEIGHT` or hand-written traits that do not recurse, and
  either is a decision of yours.
- **The quoted-identifiers plan touches the same lexer, parser and stack test.**
  Whichever of the two plans is built second measures the stack test again, on top of
  the first, and does not rely on the first's numbers.

## 8. Later

Not part of this plan:

- **Quoted identifiers**, and with them the tables, columns, indexes and collations
  that `tables` can name and an identifier cannot: `docs/quoted-identifiers-plan.md`,
  a plan of its own **(decided)**.
- **Column types in `CREATE TABLE`**, and every statement but a query: `INSERT`,
  `UPDATE`, `DELETE`. `DataType` is ready to be the type of a column when
  `CREATE TABLE` comes; whether a column's type name is as narrow as `CAST`'s
  (`INTEGER` and not `INT`) is decided then.
- **Hex integers** (`0x1F`), and `.5` and `5.` if the open question leaves them out.
- **`-(9223372036854775808)`**, which the parser refuses.
- **Other type names in `CAST`** (`INT`, `VARCHAR(10)`, `NUMERIC`).
- **A literal for an infinity or a NaN.** `tables` can hold both, and the dialect has
  no way to write either; whether it should is the SQL layer's question first
  (section 9).

## 9. What is left to the SQL layer

These are about what values mean, not what can be written, and none changes what the
grammar should accept. One line each, for whoever plans that layer. SQLite's answers
are given as a reference, not as the rule.

- **BOOLEAN.** First class **(decided)**: the layer must not treat `TRUE` as 1.
  `ExprKind::Boolean` becomes a `tables` BOOLEAN value, a comparison gives a BOOLEAN,
  and `WHERE` takes one. A BOOLEAN column of `tables` refuses `Integer(1)`
  (`WrongValue`), which now fits. The layer decides what `TRUE = 1` and `TRUE + 1`
  are (a type error is the reading that follows; SQLite gives 1 and 2), and what a
  cast to and from BOOLEAN does (section 5 recommends a rule).
- **REAL.** `tables` compares REALs by their bits and orders them by
  `f64::total_cmp`, so `0.0` and `-0.0` are two keys of a unique index, and a column
  can hold NaN. `-0.0` is written `-0.0`, a negation of a literal; an infinity or a
  NaN only comes from arithmetic or a bind parameter. The layer decides whether the
  zeros are equal and what a NaN is (in SQLite: equal, and NULL; run).
- **INTEGER against REAL.** A `tables` column holds one type and refuses the other,
  in a row and in an index key, so `tables` never compares the two. The layer does,
  and should do it exactly past 2^53.
- **Typing.** `tables` is strict. With BOOLEAN first class the dialect leans the same
  way; how far (whether `int_col = '12'` converts or is refused) is the layer's. The
  parser has no `INSERT`, so until it has, this is about comparisons and index keys.
- **Collation names.** `COLLATE` keeps the name as written, and `tables` matches
  names byte for byte and calls its two `"binary"` and `"nocase"`. The layer decides
  whether `COLLATE NOCASE` finds `"nocase"`.
- **What a blob may be compared or combined with**, and the order of values of
  different types.

## 10. Tests

`sqlparse` keeps its own layout: the lexer's unit tests inline in `lexer.rs`, and
integration tests through the public API in `sqlparse/tests/parse.rs`. Tree tests
assert the shape (`render`, `shape`, `assert_shapes`); error tests assert the message
and the span (`assert_errors`, `assert_condition_errors`).

**Step 1, the blob literal.**

- `lexer.rs`, a new test `blob_literals`: `x'0102'`, `X'0aFf'` and `x''` give
  `TokenKind::Blob` with their bytes; `x '01'`, `xy'01'` and `ax'01'` give an
  identifier and a string; `x'01'x` gives a blob and an identifier; `x'01''02'` gives
  a blob and a string. `token_spans_are_byte_ranges` gains a blob.
- `parse.rs`, `render`: an arm for `ExprKind::Blob`, as `x'0aff'` in lower case.
- `parse.rs`, a new test `blob_literals`: shapes for `a = x'0102'`, `x'' = b`,
  `a IN (x'00', X'FF')`, `f(x'01')`, `-x'01'`, `x'01' COLLATE c`; the value and the
  span of one literal, read from the tree; a column called `x` beside a blob
  (`x = x'01'` and `t.x = x'01'` as conditions, and `x'01' x` in the projection, a
  blob with the alias `x`).
- `parse.rs`, a new test `blob_literal_errors`: each row of section 4's table with its
  message and span, a literal that is both odd and not hex, an unterminated one at the
  end of a longer statement, and `x'01''02'` as "expected ..., found `'02'`".
- The stack test's three cases, and the measurement of section 7.

**Step 2, the casts.**

- `casts`: `CAST(a AS BLOB)`, `cast(a as boolean)`, `CAST(x'01' AS TEXT)`,
  `CAST(CAST(a AS BLOB) AS BOOLEAN)`, rendered as `(Cast a Blob)` and so on.
- `type_names_are_not_reserved`: `blob` and `boolean` as a column, a table, an alias
  and a function name, beside a cast to each.
- `cast_errors`: the new message in every row; `BOOL` and `BINARY` among the wrong
  types.
- The stack test: one of step 1's cases cast `AS BLOB`.

**Step 3, exponent literals.**

- `lexer.rs`, a new test `exponent_literals`: `1e3`, `1E3`, `1.5e-3`, `1e+2`,
  `0.5E10`, `1e0003` and `1e-400` give `TokenKind::Decimal` with their values;
  `1e3+2` is a decimal, a plus and an integer; `1e3-x` a decimal, a minus and a name;
  `1.e3` and `1.5e3.2` give the tokens of section 6's table.
  `a_dot_joins_a_number_only_before_a_digit` is unchanged, and must still pass.
- `parse.rs`, `literals`: the table of decimals gains `1e3` (1000.0), `1.5e-3`
  (0.0015), `1E+2` (100.0), `2.5e0` (2.5), the largest finite `f64` written as
  `1.7976931348623157e308`, the smallest subnormal as `5e-324`, and `1e-400` (0.0),
  each with its span; shapes for `a = 1e3`, `-1e3 * a` (`(Multiply (Negate 1000.0)
  a)`) and `1e3 - 1` (`(Subtract 1000.0 1)`).
- `parse.rs`, `decimal_literal_errors`: its rows for `1.5e3` and `1e3` go, since both
  now parse. It gains each bad form of section 6's table with its message and span,
  `1e999` and `1e99999999999999999999` as "out of range", and keeps `1.5abc` and
  `12abc.5`.

**A deliberate break for each rule**, as the earlier plans ran, each of which must
fail a test and is then put back: `lex_blob` accepting an odd count; `lex_blob`
treating `''` as an escape; the blob arm of `tokenize` placed after the word arm;
`BLOB` added to `keywords!`; the sign taken into a literal when no digit follows it;
a literal that is not finite let through.

## 11. Build order

One step at a time. Each ends with `cargo test -p sqlparse`, `cargo clippy -p sqlparse
--all-targets -- -D warnings` and `cargo fmt -p sqlparse --check`, then the same three
for the whole workspace, and a report. Files go back to CRLF after `cargo fmt`. Each
step brings `docs/sqlparse.md` and `.claude/rules/sqlparse.md` up to date for what it
changed, in the same piece of work, as the rules file asks.

1. **The blob literal** (sections 4 and 7).
   - First, on the tree as it is: a throwaway example that parses generated
     statements holding `x'` (as a column, a table and an alias named `x`, next to
     strings, in every place an operand can stand). None may parse. This is section
     4's claim that nothing changes meaning, and if one parses the step stops and
     asks.
   - Code: `TokenKind::Blob`, `lex_blob` and the arm in `tokenize` (`lexer.rs`);
     `ExprKind::Blob` with its doc comment (`ast.rs`); the arm in `parse_prefix`
     (`parser.rs`).
   - Tests: section 10's step 1, the first three deliberate breaks, the stack
     measurement.
   - `docs/sqlparse.md`: the literal among the operands of "Expressions", with the
     rule that it ends at the first quote; the three errors under "Not supported".
   - `.claude/rules/sqlparse.md`: a "Blob literals" item under Conventions (the token,
     where `x'` is recognised, no escape, why the messages do not repeat the text),
     and the "Margin" paragraph with the new measurement.
   - Done when: the checks pass; the stack test passes on 512 KiB with `{:#?}`; the
     report gives `size_of::<Expr>()` before and after, and the stack sizes at which
     the test now passes and fails.
2. **`BLOB` and `BOOLEAN` in `CAST`** (section 5).
   - Code: `DataType::Blob` and `DataType::Boolean` (`ast.rs`); `TYPES` and the
     message in `parse_data_type` (`parser.rs`); the doc comment of
     `ExprKind::Boolean`, which gains "a BOOLEAN value, not the integer 1 or 0".
   - Tests: section 10's step 2, and the fourth deliberate break.
   - `docs/sqlparse.md`: the types of `CAST` under "Expressions"; `BLOB` and `BOOLEAN`
     among the words that are not reserved; and, stated plainly where the literals
     are listed, that BOOLEAN is a type of its own, that `TRUE` and `FALSE` are
     BOOLEAN values and not 1 and 0, that `CAST(.. AS BOOLEAN)` gives a BOOLEAN, and
     that SQLite has no such type. Its opening, which says the dialect follows
     SQLite's precedence, gains a sentence that the dialect is otherwise its own.
   - `.claude/rules/sqlparse.md`: a "BOOLEAN" item under Conventions with the same
     rule, for the planner's writer; a line that `DataType`'s variants are `tables`'
     types by name, and that the crate still names nothing in `db`; and under
     Project, that SQLite is a reference and a departure is written down, not fixed.
   - Done when: the checks pass.
3. **Exponent literals** (section 6).
   - Code: `lex_number` and its doc comment (`lexer.rs`); the doc comment of
     `ExprKind::Decimal` (`ast.rs`), which says "a literal with a decimal point".
     Nothing in `parser.rs`.
   - Tests: section 10's step 3, and the last two deliberate breaks.
   - `docs/sqlparse.md`: the decimals line under "Expressions" (the shape, that an
     exponent makes a REAL, the out-of-range and underflow rules, `.5` and `5.` still
     refused); exponent literals leave "Not supported", and `1e999` joins it.
   - `.claude/rules/sqlparse.md`: the "Decimals" item (the lexer checks the shape,
     the sign's rule, what the bad forms lex as).
   - Done when: the checks pass.
4. **The check of values, and the tidy-up.**
   - A one-off check, its script not kept in the repository. A throwaway
     `sqlparse/examples/<name>.rs` reads statements, one a line, and prints for each
     whether it parsed, the bytes of its blob literals and the bits of its REAL
     literals. A script feeds the same statements to a real SQLite and to a float
     parser that rounds correctly (Python's `float`, or Rust's own) and compares.
   - The statements are generated: blob literals good and bad (lengths 0 to 9, both
     cases, a character that is not hex at each position, unterminated, doubled
     quotes), in each place an operand can stand; exponent literals (mantissas with
     and without a fraction, both letters, each sign and none, exponents from -400 to
     400, the largest and smallest values, each bad form); casts to the five types
     and to others.
   - **It checks values:** every blob's bytes are SQLite's; every REAL literal's bits
     are the correctly rounded value. Where SQLite's value for a REAL differs from
     the correctly rounded one, the report says so and the parser is not changed.
   - **It does not require the parser to accept what SQLite accepts**, or to refuse
     what SQLite refuses. It lists every statement accepted on one side only, and
     each is either a known departure or a defect to fix. The departures known before
     it runs: a string as an alias, any words as a type name in `CAST`, `SELECT`
     without `FROM`, `.5`, `5.` and `1.e3`, and a literal that overflows to an
     infinity (all SQLite only); none known the other way. A new kind of difference
     is reported, and added to `docs/sqlparse.md` if it is a departure.
   - The SQLite on the development PC is 3.45.3, through Python's `sqlite3` module;
     the rules file's earlier checks used 3.50.4. The step uses the newest at hand and
     records which.
   - `.claude/rules/sqlparse.md`: the check's counts and the list of departures,
     beside the earlier checks under "SQLite precedence".
   - `CLAUDE.md`: this plan moves from "Plans not built yet" to the built ones.
     `docs/handoff.md`: what was built.
   - The examples and the script are deleted. Implementation notes at the end of this
     file give each step's report, and where the code departs from the plan.
   - Done when: the values agree, or each difference is reported; every statement
     accepted on one side only is listed as a departure or fixed; the counts and the
     SQLite version are in the rules file; the examples and the script are gone; the
     checks pass.

Nothing changes under `src/`, and the client guide (`docs/client/`) does not describe
the parser, so it needs nothing. The load tool measures nothing of the parser: no run
on the second machine. This plan does not touch `docs/quoted-identifiers-plan.md`. If
a step finds it needs a change outside `sqlparse/` and the documents named, it stops
and asks.

## 12. What I checked

**Read in the code**, on 21 November 2026:

- `sqlparse/src/ast.rs`: `ExprKind`, `DataType`, `Parameter`.
- `sqlparse/src/lexer.rs`: `TokenKind`, `keywords!`, `tokenize`, `lex_number`
  (`take_word`, the fraction's rule, the two shape checks), `lex_word`, `lex_string`,
  and the test `a_dot_joins_a_number_only_before_a_digit`. A word is ASCII letters,
  digits and `_`, so `x'` is the word `x` and then a string, `1e3` is one word, and
  `1e+2` is the word `1e`.
- `sqlparse/src/parser.rs`: `parse_prefix`, `parse_cast`, `parse_data_type`,
  `parse_name`, `parse_unary`, `unexpected`.
- `sqlparse/tests/parse.rs`: `literals`, `decimal_literal_errors`, `casts`,
  `type_names_are_not_reserved`, `cast_errors`, `render`, and the stack test.
- `src/model/tables/value.rs` (`Type`, `Value`, `PartialEq`), `schema.rs`
  (`check_value`, the names' limits, `Collations`) and `index.rs` (`compare_value`,
  `check_key`), for sections 2 and 9.

**Run**, on SQLite 3.45.3 through Python's `sqlite3` module, as a reference:

- Blob literals: `x'0102'`, `X'0aFf'`, `x''` are blobs; `x'abc'`, `x'0'`, `x'0g'`,
  `x'01 02'` and an unterminated one are each "unrecognized token", the last running
  to the end of the input; `x '01'` is the column `x` with an alias; `x'01''02'` is
  the blob `01` with the alias `'02'`; `x'01'x` is a blob with the alias `x`.
- BOOLEAN and casts: `typeof(TRUE)` is `integer`, `TRUE + 1` is 2; `CAST(5 AS
  BOOLEAN)` is 5, `CAST(1.5 AS BOOLEAN)` 1.5, `CAST('abc' AS BOOLEAN)` 0; `CAST(1 AS
  BLOB)` is `x'31'`; `CAST(1 AS blob blob)` and `CAST(1 AS)` run; `blob` and
  `boolean` alone are column names.
- Exponents: `1e3`, `1.5e-3`, `1E+2` and `1.e3` are REALs, as are `.5` and `5.`;
  `9e999` is an infinity and `1e-999` is 0.0; `1e`, `1e+` and `1e3x` are errors (the
  token of `1e+` is `1e`). `0x10` is 16.
- Section 9's REAL facts, marked "(run)".

**Not checked:**

- That no accepted statement holds an identifier directly before a string. Section 4
  argues it from the grammar; step 1 tests it first.
- That Rust's float parser gives 0.0 for `1e-400` and an infinity for an exponent of
  twenty digits, without an error. I believe so, and step 3's tests pin both.
- The stack cost of the new variant. Nothing was built or measured; section 7 says
  how step 1 measures it.
- `size_of::<Expr>()`, which I did not print.
- SQLite 3.50.4, the version of the rules file's checks.

## Your answers

On 21 November 2026 you answered the seven questions of the first version, and gave
the direction at the top: the dialect is its own, and SQLite a reference.

1. **`CAST(.. AS BOOLEAN)` as `DataType::Boolean`:** accepted, and more: BOOLEAN is
   first class, a type of its own and not a wrap over a number **(decided)**. `TRUE`
   and `FALSE` are BOOLEAN values, not 1 and 0 (section 5).
2. **Exponent literals:** changed. I recommended leaving them out; you decided they
   are supported **(decided)**. Section 6 and build step 3; the details there are
   mine.
3. **A blob literal ends at the first quote, with no `''` escape:** accepted.
4. **The blob errors do not repeat the literal's text:** accepted.
5. **Three messages for a bad blob literal:** accepted.
6. **Quoted identifiers:** a plan of their own, `docs/quoted-identifiers-plan.md`
   **(decided)**, not a line under "Later".
7. **The names** (`ExprKind::Blob`, `TokenKind::Blob`, `lex_blob`, `DataType::Blob`,
   `DataType::Boolean`): accepted.

Each is marked **(agreed)** or **(decided)** where the plan states it.

## Open questions

Two, both from the exponent literals. **Answered on 21 November 2026: both as
recommended** (you were asked whether to build on every recommendation of this plan and
the quoted-identifiers plan, and said yes). So `1e-400` is 0.0, and `.5`, `5.` and
`1.e3` stay refused.

1. **An underflow gives the nearest `f64`: `1e-400` is 0.0** (section 6). *I
   recommend it:* a decimal already follows this rule, and a literal that rounds to
   zero is not wrong in the way one that rounds to an infinity is. *Other choice:*
   refuse a literal with a mantissa that is not zero and a value of zero, as "out of
   range"; then `0.` with 400 zeros and a 1, which parses today, should be refused
   too, to keep one rule.
2. **`.5`, `5.` and `1.e3` stay refused** (section 6). *I recommend it:* the rule
   that a `.` joins a number only before a digit is what keeps `t.a` and `1.x` simple,
   and `0.5` and `5.0` cost a character. *Other choice:* accept them in this step,
   which changes how `1.x` and `t.5` lex and wants its own tests.

## Implementation notes

Built on 21 November 2026, all four steps in one piece of work, before the
quoted-identifiers plan, which was built straight after it on top; neither is
committed. The stack measurements below are of this plan's code alone; the ones after
both plans are in that plan's notes.

**Before anything changed** (`b06af0c`): `Ident` 40 bytes, `Expr` 96, `Select` 272,
`Query` 512, `TableRef` 80, `SelectItem` 136, `Token` 48 (`TokenKind` 32). The stack
test passed on 512, 448, 416 and 400 KiB and failed on 384. `cargo test -p sqlparse`:
8 lexer tests, 75 integration tests, 1 doc test.

**Step 1, the blob literal.**

- The pre-check ran first, on the tree as it was: 247 generated statements holding
  `x'` or `X'` (9 forms of a blob in 29 places an operand can stand, and 17 with a
  column, table, alias, function, collation or type called `x`). None parsed, so
  section 4's claim holds.
- Built as planned: `TokenKind::Blob`, `lex_blob` with a small `hex_value`, the arm in
  `tokenize` before the one for words, `ExprKind::Blob`, and one arm in
  `parse_prefix`.
- Tests as section 10 lists, and in `blob_literals` also `x'01' + 1`, a blob beside a
  string (`'a'x'01'`) in the lexer, and `x = x'01'` with the projection
  `x'01' x, x FROM x`. `blob_literal_errors` also has `X'é0'`, and an unterminated
  literal followed by a string, which ends at the string's quote and so is "not a hex
  digit" over the text up to it.
- Sizes after: unchanged (`Expr` 96, `Token` 48). Stack: passes on 512, 448, 416 and
  400 KiB, fails on 384, as before.
- Deliberate breaks: an odd count accepted failed `blob_literal_errors`; `''` read as
  an escape failed `blob_literal_errors` and the lexer's `blob_literals`; the blob arm
  after the word arm failed `blob_literals`, `blob_literal_errors`, the stack test and
  the lexer's `blob_literals` and `token_spans_are_byte_ranges`.

**Step 2, the casts.** As planned. `type_names_are_not_reserved` uses `blob` and
`boolean` as columns, tables, aliases and a function name. `cast_errors` also has
`CAST(a AS x'01')`. `CAST(1 AS Boolean) IS TRUE` is among the shapes. The deliberate
break (`BLOB` in `keywords!`) failed `casts`, `type_names_are_not_reserved` and the
stack test.

**Step 3, exponent literals.** One departure in shape: the check of an exponent's shape
is a function of its own, `lex_exponent`, called from `lex_number`, so that
`lex_number` stays readable; the plan named `lex_number` alone. The rule for "decimal"
or "integer" in a message is the plan's: decimal when the literal has a `.` or is
digits and then an `e`. Tests as section 10 lists, and `1e-320`, `1e+2.5`, `1E-`,
`1.5e`, `1.5E+999` and `12abce3` besides. Rust's float parser gives 0.0 for `1e-400`
and an infinity for `1e99999999999999999999`, without an error, as section 12 believed.
Deliberate breaks: the sign taken with no digit after it failed
`decimal_literal_errors` (the lexer's `exponent_literals` did not: none of its cases has
a sign without a digit after an `e`); a literal that is not finite let through failed
`decimal_literal_errors`.

**Step 4, the check of values.** SQLite 3.50.4, through Python 3.14's `sqlite3`, the
newest at hand. 12,358 statements:

| Both accept | Both reject | Only SQLite | Only the parser |
| --- | --- | --- | --- |
| 5,565 | 5,795 | 998 | 0 |

- **Values:** every blob's bytes were SQLite's, and every REAL literal's bits were the
  correctly rounded value (Python's `float`): no difference. SQLite's own value was not
  correctly rounded for 344 of the REAL literals (`0.001E-216` gives
  9.999999999999999e-220, where the nearest `f64` is 1e-219); reported, and the parser
  not changed.
- **Only SQLite:** 773 REAL literals that overflow to an infinity in SQLite, and
  `1e999` in 23 places; `.5`, `.5e3`, `5.` and `1.e3`, 23 each; `0x10`, 23; 22 blobs
  with doubled quotes in the projection (a string as an alias); casts to `INT`,
  `VARCHAR`, `BOOL`, `BINARY`, `NUMERIC`, `blob blob` and nothing, 6 each. All were
  known departures but one kind: **digit separators**. SQLite 3.50.4 reads `1e3_0` as
  1e30 (`1_000` is 1000, `1.5_5` is 1.55); the parser refuses them, as section 6 says.
  It is listed in `docs/sqlparse.md` among the departures.
- SQLite errors that were not its parser's, and so counted as accepted: 21 datatype
  mismatches, 8 blobs that are not UTF-8 cast to TEXT, 1 `ORDER BY` term out of range.

The examples and the scripts were deleted. `.claude/rules/sqlparse.md` has the counts.
The workspace's `cargo test`, `cargo clippy --all-targets -- -D warnings` and
`cargo fmt --check` passed at the end of both plans; they were not run on their own
after each step of this one, only `cargo test -p sqlparse` was. Clippy asked for one
change, made after the last step: `as_chunks::<2>()` in `lex_blob` in place of
`chunks_exact(2)` and a test of the length.

**After the review** (21 November 2026, a Fable agent reviewing both parser plans,
report only; the quoted-identifiers plan's notes give its whole result). For this plan:

- **Fixed: a sign taken into a literal that is no exponent.** `lex_number` took a sign
  after any text ending in `e`, so `0xe+1` was the bad literal `0xe+1`, where before it
  was `0xe`. Section 6's step 2 said as much, but the rule's point is a sign inside an
  exponent. Now the sign is taken only when the text before the `e` is a mantissa
  (digits or `digits.digits`, a new `is_mantissa`, which `lex_exponent` uses too), so
  `0xe+1` and `12abce-3` give the bad literals `0xe` and `12abce`;
  `decimal_literal_errors` pins both. Breaking it again failed
  `decimal_literal_errors`.
- **Left: wording in this plan's body** that still calls two questions open. A built
  plan is kept as history; the Status line and these notes say what was decided.
