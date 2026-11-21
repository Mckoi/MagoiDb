# Quoted identifiers in the SQL parser: design plan

This is a plan for changing the SQL parser (`sqlparse/`) so that a query can name
anything the table model (`db::model::tables`) can hold. `tables` takes any 1 to 255
bytes of UTF-8 as the name of a table, a column, an index or a collation. The parser's
identifiers are ASCII letters, digits and `_`, not starting with a digit, and not a
reserved word. So a table called `order`, `my table` or `café` cannot be queried.

The plan adds quoted identifiers (`"my table"`), and letters outside ASCII in unquoted
ones. It changes nothing in `db`: `sqlparse` still names nothing there and has no
dependencies, and nothing under `src/` changes.

```text
[SQL layer, not built] -> [tables]
          |
          +-------------> [sqlparse]   (this plan)
```

It stays within `SELECT`, the one statement the parser has.

Two things came from you. Quoted identifiers are to be supported, in a plan of their
own **(agreed)**. And the dialect does not emulate SQLite directly: SQLite is a
reference, and a departure from it is a choice to write down (section 12 lists them).
Everything else here is my choice, and the choices you have to make are in
[Open questions](#open-questions), each with what I recommend. The names are mine too.

**Status:** built on 21 November 2026, all four steps, on top of
`docs/sql-types-plan.md`, not committed. Every open question was answered as
recommended. The Implementation notes at the end give each step's report and one
change beyond the plan: the token holds its name as a `Box<str>` too. Written on 21
November 2026, against `b06af0c`. Section 15 says what I read, what I ran and what I
did not check before it was built.

**This plan and `docs/sql-types-plan.md` touch the same lexer, the same parser and the
same stack test. Whichever is built second measures the stack test again** (section
10 says where else they meet).

In short:

1. **A quoted identifier** is text between double quotes, with `""` for a quote
   inside. It is always a name: never a string, never a keyword, never a type name.
2. **`Ident` gains `quoted: bool`**, so the SQL layer can treat `"Users"` and `Users`
   differently. The parser folds nothing.
3. **Letters outside ASCII** can stand in an unquoted identifier (`café`).
4. **Every keyword stays reserved.** Quoting is the way to use one as a name.

Four build steps: the shape of `Ident` with a stack measurement, the quoted
identifier, letters outside ASCII, then a check against SQLite and the tidy-up.

Seven things are easy to miss:

- **`quoted: bool` beside a `String` costs stack.** `Ident` grows from 40 to 48 bytes,
  `Expr` from 96 to 112 and `Query` from 512 to 576. I measured it on a scratch copy:
  the stack test, which passes on 400 KiB today, then needs between 448 and 464 KiB.
  With the name held as a `Box<str>` nothing grows and the test passes on 400 KiB as
  it does today (section 9). Which shape is open question 1.
- **No statement that parses today changes its meaning.** A `"` and a letter outside
  ASCII are each an "unexpected character" today, outside a string or a comment
  (section 11).
- **A double-quoted word is never a string.** `WHERE a = "abc"` compares `a` with a
  column called `abc`. SQLite reads it as the string when no such column exists; this
  dialect does not (section 4).
- **`"INTEGER"` in a `CAST` and `"offset"` after a `LIMIT` are errors.** Both words
  have a meaning in one place only as words of the grammar, and a quoted word is a
  name (section 7).
- **The parser does not match names.** `tables` matches them byte for byte, and its
  collations are `binary` and `nocase` in lower case. Whether `COLLATE NOCASE` finds
  `nocase` is the SQL layer's rule, which this plan recommends but does not build
  (section 6).
- **The empty name `""` is refused, and nothing else is.** A name with a newline, a
  NUL or spaces at its ends parses as written (section 5).
- **Some names in other scripts need quotes.** A combining accent, the virama of the
  Indic scripts and the zero-width joiners of Persian are not letters by the standard
  library's test (run), so a word that holds one is not a bare identifier (section
  8).

## 1. Terms

| Term | Meaning |
| --- | --- |
| **Word** | What the lexer reads as an unquoted identifier or a keyword: a run of word characters. |
| **Quoted identifier** | `"..."`: any text between double quotes, `""` standing for one quote. |
| **Name** | An identifier in a place where it names something: a table, a column, an alias, a function, a collation. |
| **Word of the grammar** | A keyword, or one of the words that are not reserved and have a meaning in one position: the type names of `CAST`, and `OFFSET`. |
| **The SQL layer** | The planner and executor to come, which reads this AST and calls `tables`. |
| **The stack test** | `deepest_inputs_fit_on_a_1_mib_stack` in `sqlparse/tests/parse.rs`. |

## 2. What `tables` can name, and what the parser can say

`check_name` in `src/model/tables/schema.rs` is the whole rule for a name of a table,
a column, an index or a collation: 1 to 255 bytes. The name is a Rust `str`, so it is
UTF-8, and nothing else is checked. A space, a quote, a newline and a NUL are all
allowed. Names are compared byte for byte (`position`, `index`).

| A name in `tables` | The parser today | After this plan |
| --- | --- | --- |
| ASCII letters, digits, `_`, not a reserved word | An identifier | The same |
| A reserved word (`order`, `left`, `all`) | Cannot be said | `"order"` |
| With a space or punctuation (`my table`, `a-b`) | Cannot be said | `"my table"` |
| Starting with a digit (`2024`) | Cannot be said | `"2024"` |
| With a letter outside ASCII (`café`) | Cannot be said | `café` or `"café"` |
| With a `"` in it | Cannot be said | `"a""b"` |
| Any other 1 to 255 bytes of UTF-8 | Cannot be said | Quoted |

After the plan every name `tables` can hold can be written. The parser can also write
names `tables` refuses: one over 255 bytes. That limit is `tables`' to report, not the
parser's (section 5).

## 3. The quoting form

**Double quotes, and no other form.** A quoted identifier starts at a `"` and runs to
the next `"` that is not doubled. `""` inside stands for one quote. There is no other
escape: a backslash is a backslash.

```
quoted := '"' (any character but '"' | '""')+ '"'
```

*Why double quotes:* it is the form of standard SQL, and of PostgreSQL and SQLite.

*Why not backticks and brackets too:* SQLite reads `` `order` `` and `[order]` as well
(run), for the sake of MySQL and SQL Server. They are other products' forms, each
would take a character the dialect may want later, and one form is enough to say
every name. A backtick and a bracket stay "unexpected character", as today.

## 4. A quoted word is a name and nothing else

In every place it stands, a quoted identifier is a name:

- **Never a string.** `WHERE a = "abc"` is a comparison with a column `abc`. SQLite
  turns a double-quoted word into a string when no column of that name exists (run:
  `SELECT "nosuch" FROM t` gives the text `nosuch`). That fallback hides a mistyped
  column name, and it is not copied.
  The SQL layer reports the missing column; it may add a hint about single quotes, as
  SQLite does when the fallback is turned off (run).
- **Never a keyword.** `"select"` is a name wherever a name can stand, and an error
  wherever only the keyword can. `"true"` and `"null"` are columns, not literals;
  `a IS "null"` is an error.
- **Never a word of the grammar.** `"INTEGER"` is not a type name and `"offset"` is
  not the `OFFSET` of a `LIMIT` (section 7).

The other direction also holds: **a string is never a name.** SQLite lets a string
stand as an alias (`SELECT a 'x'`, run). The parser does not today, and still will
not.

## 5. What a quoted identifier may contain

**The lexer refuses two things:** an unterminated quoted identifier, and an empty one
(`""`).

**Everything else is kept as written**, byte for byte: spaces at the ends, a newline,
a tab, a control character, a NUL, `--` and `/*` (which do not start a comment inside
quotes), and any character outside ASCII. The source is a Rust `str`, so the content
is always valid UTF-8.

*Why keep them:* `tables` accepts all of them in a name, and a name that `tables` can
hold and a query cannot say is the gap this plan closes. A rule in the parser
narrower than `tables`' would open it again.

*Why refuse the empty one:* no table, column, index or collation of `tables` has an
empty name, so `""` in those places can never be found. As an alias it names nothing
a query can refer to. An error at the lexer, with a span, is better than a "no such
column" later with an invisible name. SQLite accepts `""` everywhere (run), so this
is a departure.

**Left to others:**

- **The 255-byte limit** is `tables`'. A longer name parses, and the lookup fails in
  the SQL layer as any unknown name does.
- **A NUL.** Python's `sqlite3` refuses a statement with a NUL in it before SQLite
  sees it (run), so I could not compare. Here a statement is a `str` with a length, so
  a NUL inside quotes is content, as it already is inside a string. Outside quotes it
  is an "unexpected character", as today.
- **Normalisation.** The parser does none. A name composed (`é` as one character)
  and the same name decomposed (`e` and a combining accent) are different bytes, and
  `tables` holds them as different names. The standard library has no normalisation,
  and the crate has no dependencies. If names are to be normalised, the SQL layer and
  `tables` do it together.

## 6. Case

**Today:** keywords are matched without regard to ASCII case, and an identifier keeps
the case it was written in. `tables` matches names byte for byte.

**The parser folds nothing.** It records what was written and whether it was quoted:

- an unquoted identifier keeps its spelling, as today;
- a quoted identifier holds its content, with each `""` turned into `"`;
- `Ident.quoted` says which it was.

*Why not fold in the parser:*

- The rule for matching belongs to the layer that looks names up. The parser cannot
  see a schema.
- Folding loses the spelling, which an error message wants, and so does the heading of
  a result column (`SELECT Name FROM t`).
- The usual rules disagree. The standard folds unquoted names to upper case and
  PostgreSQL to lower. SQLite folds nothing and matches every name, quoted or not,
  without regard to ASCII case (run: `"ABC"` finds the column `Abc`; `CAFÉ` does not
  find `café`).

**The rule I recommend to the SQL layer** (not built here; open question 6):

- **A quoted name matches exactly**, byte for byte.
- **An unquoted name matches without regard to ASCII case.** If several stored names
  match, the one spelled exactly as written is taken; if none is, the name is
  ambiguous and the query is refused.

*Why this rule:* tables are made through the Rust API, with names in any case, and
there is no `CREATE TABLE` to fold a name when it is stored. Tested against what
`tables` holds:

| Rule for an unquoted name | `FROM Users`, table `Users` | `COLLATE NOCASE`, collation `nocase` |
| --- | --- | --- |
| Fold to lower case (PostgreSQL) | Not found: looks for `users` | Found |
| Fold to upper case (the standard) | Not found: looks for `USERS` | Not found |
| Exact, as quoted | Found | Not found |
| Without regard to ASCII case (recommended) | Found | Found |

ASCII case only, as the keywords are and as `tables`' `nocase` collation is
(`AsciiCaseInsensitive`). Function names are the layer's too; I expect it to match
them without regard to case whether quoted or not, since it owns the list.

## 7. Reserved words

**Every keyword stays reserved.** Quoting is the way out: `"order"`, `"left"(s, 1)`.
The reason for the rule has not changed. A bare alias (`FROM users u`, `SELECT a b`)
is read whenever an identifier follows, and that is unambiguous only because every
word that can follow one is reserved.

Each place that relies on the rule, checked against `parser.rs`:

- **Bare aliases** (`parse_alias`). An alias is taken when `AS` or an identifier
  token follows. A quoted identifier is an identifier token, so `SELECT a "x y"` and
  `FROM t "where" WHERE ..` work, and nothing new is ambiguous: a quoted word is never
  a keyword, so it cannot be the start of the next clause.
- **`LEFT(...)` and `RIGHT(...)`.** Still not callable bare: `LEFT` is a keyword.
  `"left"(name, 1)` is a call of a function named `left`. SQLite reads it the same way
  (run: "no such function: left").
- **The type names** `INTEGER`, `REAL` and `TEXT` (`parse_data_type`). They stay
  unreserved. **`CAST(a AS "INTEGER")` is an error.** A type name is a word of the
  grammar with a meaning in one position, not the name of anything a schema holds.
  SQLite accepts any words there, quoted or not (run). The same goes for `BLOB` and
  `BOOLEAN` if `docs/sql-types-plan.md` is built.
- **`OFFSET`** (`parse_limit`). It stays unreserved. **`LIMIT 1 "offset" 2` is an
  error**: a quoted `"offset"` is a name, and no name can stand there. SQLite agrees
  (run: a syntax error). `LIMIT "offset"` is a limit read from a column called
  `offset`, as `LIMIT offset` is today.
- **`TRUE`, `FALSE` and `NULL`** (`parse_prefix`, `parse_is`). Quoted, they are
  columns.
- **`CAST` and `EXISTS`** before a parenthesis. `"cast"(a)` and `"exists"(a)` are
  calls of functions with those names.
- **The unsupported clause words** that are not reserved (`INTERSECT`, `EXCEPT`) are
  still taken as aliases, as `docs/sqlparse.md` says. Unchanged.

Both sites that give a meaning to an unreserved word match on the token's text today.
They must also require that it was not quoted, and a test pins each (section 13).

`docs/sqlparse.md` says the type names and `OFFSET` are not reserved "because they
are common column names and there are no quoted identifiers". The second half goes.
I recommend leaving them unreserved all the same: `text` and `offset` are common
column names, and nothing is gained by making a query quote them.

## 8. Letters outside ASCII in unquoted identifiers

**The rule.** A word character is an ASCII letter, an ASCII digit, `_`, or a character
outside ASCII for which `char::is_alphanumeric()` holds. A word still cannot start
with an ASCII digit, which starts a number. So `café`, `straße`, `表` and `größe_2`
are identifiers.

A word may start with any such character, a digit outside ASCII included: `٣` (an
Arabic-Indic three) and `½` are numeric by that test (run), and each is an identifier,
not a number. One rule for every position is simpler than a second rule for the
first character, and a number is ASCII digits and nothing else.

*Why this rule:* it lets the names people write be written bare, and keeps everything
else outside ASCII (symbols, punctuation, invisible characters) an error, with
quoting as the way out. `char::is_alphanumeric` is in the standard library, so the
crate stays free of dependencies.

*What it leaves out* (run, on the standard library's test):

- **Some combining marks and joiners.** A combining accent (U+0301), the virama of
  the Indic scripts (U+094D) and the zero-width joiner and non-joiner (U+200D,
  U+200C) are not alphanumeric. So `café` in decomposed form, a Hindi word with a
  conjunct and a Persian word with a non-joiner are each an "unexpected character" at
  that character, and must be quoted. Other marks are taken: the Devanagari vowel
  signs, the Arabic vowel marks and the Thai vowels are alphabetic. The rule covers
  European and East Asian names well, and Indic and Persian ones only in part.
- **Symbols and emoji** (`a·b`, `€`). Quoted.

*The other rule,* SQLite's: every byte from 0x80 up is an identifier character (run:
`a·b` and even a no-break space are parts of a name there). It is simpler and takes
no table lookup, and it takes every script whole. But it makes an invisible
character part of a name without a word of warning: a zero-width space after `a`
names a different column. Open question 4.

**Whitespace outside ASCII** is skipped as whitespace today (`char::is_whitespace`),
and stays so. That is already a departure from SQLite, where a no-break space and an
ideographic space are identifier characters (run). A byte order mark is not
whitespace by that test and not a letter, so it stays an "unexpected character";
SQLite skips one at the start (run). A caller with a mark at the start of its text
removes it.

**Keywords** are still matched by ASCII case alone (`Keyword::from_word` upper-cases
ASCII). A word with any character outside ASCII is never a keyword: `ſelect` with a
long s is an identifier.

**The lexer's speed.**

- `tokenize` dispatches on the first byte. The ASCII arms are untouched. A byte from
  0x80 up already falls to the last arm, which already decodes one character to test
  it for whitespace; that arm gains one more test, and calls `lex_word`.
- `take_word` loops over bytes. It gains one branch: a byte from 0x80 up is decoded
  and tested. For ASCII text the cost is one comparison at the byte that ends each
  word.
- `Keyword::from_word` is unchanged.

**`peek` and `bump`** are unchanged: the tokens are the same kinds, moved out as
before. Step 2 prints `size_of::<Token>()` before and after the token gains its flag.

**What else `take_word` feeds.** It is shared, so two more things follow the rule:

- **Numbers.** `12é` becomes one bad literal ("integer literal `12é` is not a valid
  number"), as `12abc` is, where today it is `12` and then an unexpected character.
- **Named parameters.** `:café` becomes a parameter. SQLite reads it so too.

## 9. The AST, and the stack

**`Ident` gains `quoted: bool`.** `true` when the name was written in double quotes.
The derived `PartialEq` then tells `"a"` from `a`, which is right: they are different
source.

*Why a field and not a second variant or type:* every position takes both forms, and
a planner that does not care reads `name` and nothing else.

**What it costs.** `Ident` is a `String` and a `Span`, 40 bytes. A `bool` makes it 48.
`ExprKind::Column` holds two, and is the largest variant of `ExprKind`. I measured
three shapes on scratch copies of `sqlparse/` (debug builds, the stack test run with
`stack_size` edited by hand, as `.claude/rules/sqlparse.md` describes). The copies
changed the AST only, with no lexer or parser work, so step 1 measures again.

| Shape of `Ident` | `Ident` | `Expr` | `Select` | `Query` | Stack test passes on | Fails on |
| --- | --- | --- | --- | --- | --- | --- |
| Today: `String`, `Span` | 40 | 96 | 272 | 512 | 400 KiB | 384 KiB |
| `String`, `Span`, `bool` | 48 | 112 | 304 | 576 | 464 KiB | 448 KiB |
| `Box<str>`, `Span`, `bool` | 40 | 96 | 272 | 512 | 400 KiB | 384 KiB |

Sizes are in bytes. With the plain `bool`, `TableRef` also grows from 80 to 96 and
`SelectItem` from 136 to 160. `Select` matters as well as `Expr`: `parse_select`
returns it by value, at every level of subquery.

So the plain `bool` still passes on 512 KiB, the half of 1 MiB the limits are sized
for, but takes more than half of the margin: about 112 KiB is left today, and about
48 KiB would be. `docs/sql-types-plan.md` then adds a variant to `ExprKind`.

**I recommend `name: Box<str>`** (open question 1). A name is never grown after it is
parsed, so the capacity a `String` carries is unused, and dropping it pays for the
flag exactly.

- *What it costs:* `Ident.name` changes type in the public AST. Nothing is deployed
  and nothing uses the AST yet. A comparison with a literal becomes
  `&*name.name == "users"`. On the scratch copy, five lines of
  `sqlparse/tests/parse.rs` changed (two comparisons, two `clone()` calls that become
  `to_string()`, and one `Ident` built by hand), and the doc test on `parse` in
  `lib.rs`, which has a copy in `docs/sqlparse.md`.
- *Allocation:* the lexer makes an unquoted name with `to_string`, which allocates
  exactly, so `into_boxed_str` moves nothing. A quoted name with a `""` in it is built
  up and may be copied once when it is boxed.

*The other choices:* the plain `bool`, with the thinner margin; or `Span` as two
`u32`s, which shrinks every node but limits a statement to 4 GiB and changes a second
public type.

**The stack test** gains the deepest forms that hold the new shapes:

- a chain at the height limit whose operands are all `"t"."a"`, the largest variant
  with both names quoted;
- function calls with a quoted name, nested as deep as calls go (31);
- subqueries in `FROM` nested 16 deep, each with a quoted alias;
- the "every limit at once" case with quoted columns at the bottom.

**The measurement,** in steps 1 and 2: `size_of` for `Ident`, `Expr`, `Select` and
`Query` before and after; then the stack test as it is, and with `stack_size` at 512,
400 and 384 KiB, each with both `{:?}` and `{:#?}` as the test already formats. If it
fails on 400, the step narrows down where it passes. The edit to `stack_size` is not
kept. The "Margin" paragraph of the rules file is brought up to date.

**If it fails on 512 KiB, the step stops and asks.** The remedies are the other shape
of `Ident`, a lower `MAX_EXPR_HEIGHT`, or hand-written traits that do not recurse, and
each is a decision of yours.

**Recursion in the parser:** none added. A quoted identifier is a token, and takes no
level of `MAX_EXPR_DEPTH`.

## 10. The lexer and the parser

**The lexer** (`sqlparse/src/lexer.rs`):

- `TokenKind::Ident` becomes `Ident { name: String, quoted: bool }`. One kind and
  not two, so that `parse_prefix` keeps one arm for names (every arm adds to its
  frame, and it is on the stack once per level), and so that every "is a name next"
  test (`parse_alias`, the `t.*` lookahead) takes both forms without a change of
  meaning.
- In `tokenize`, a `"` goes to a new `lex_quoted_identifier`. It is `lex_string` with
  the other quote, so the two share the loop: a function that takes the quote
  character and returns the content, or `None` when it is unterminated.
- `lex_quoted_identifier` refuses an empty result.
- For section 8: `take_word` and the last arm of `tokenize`.

**The parser** (`sqlparse/src/parser.rs`):

- `parse_ident` and the name arm of `parse_prefix` carry `quoted` into the `Ident`.
- `parse_limit` takes `OFFSET` only from a token that is not quoted.
- `parse_data_type` takes a type name only from a token that is not quoted.
- `parse_alias` and `parse_select_item` match the new shape of the token; they do not
  look at `quoted`.
- `unexpected` needs nothing: it quotes the source text of the token, so a quoted
  identifier is shown with its quotes (``found `"offset"` ``).

**Every position a name can stand:**

| Position | Unquoted | Quoted | Note |
| --- | --- | --- | --- |
| Table name in `FROM` or `JOIN` | Yes | Yes | |
| Table alias, bare or after `AS` | Yes | Yes | |
| Alias of a subquery in `FROM` | Yes | Yes | |
| Column alias, bare or after `AS` | Yes | Yes | |
| Column | Yes | Yes | `"true"` is a column |
| Qualifier and column of `t.col` | Yes | Yes | Each part on its own: `"my table".id`, `t."my col"` |
| Qualifier of `t.*` | Yes | Yes | `"my table".*` |
| Function name | Yes | Yes | `"left"(s, 1)`, `"count"(*)` |
| Collation name after `COLLATE` | Yes | Yes | A string is still refused |
| Type name in `CAST` | Yes | **No** | A word of the grammar (section 7) |
| `OFFSET` after `LIMIT` | Yes | **No** | A word of the grammar (section 7) |
| A keyword | Yes | **No** | A quoted word is a name |
| Name of a parameter (`:name`, `@name`, `$name`) | Yes | **No** | `:"a"` is "expected a parameter name after `:`", as today. SQLite refuses it too (run) |
| A string, as an alias | No | No | Unchanged |

Whitespace and comments may stand between the parts of `t . col`, as today. Two
quoted identifiers side by side are two tokens (`"a" "b"` is a column and its alias);
`"a""b"` is one name with a quote in it. Schema-qualified names (`"a"."b"."c"`) stay
unsupported.

**Errors**, each with a message and a span:

| Input | Message | Span | Found by |
| --- | --- | --- | --- |
| `"abc` | `unterminated quoted identifier` | From the quote to the end of the input, as for a string | Lexer |
| `""` | `quoted identifier is empty` | The two quotes | Lexer |
| `CAST(a AS "INTEGER")` | ``expected `INTEGER`, `REAL` or `TEXT`, found `"INTEGER"` `` | The quoted word | Parser |
| `LIMIT 1 "offset" 2` | ``expected end of input, found `"offset"` `` | The quoted word | Parser |
| `a IS "null"` | ``expected `NULL`, `TRUE` or `FALSE`, found `"null"` `` | The quoted word | Parser, as for any other operand |

The last three are existing messages; only the first two are new. A backtick and an
opening bracket are each the existing "unexpected character" error of the lexer, with
the character in the message and a span of that one character; a test pins both. An unterminated
quoted identifier inside which a comment or a string seems to start is still
unterminated: the lexer looks for the closing quote and nothing else.

**Where this plan meets `docs/sql-types-plan.md`:**

- **`x'..'` against a quoted name.** The blob arm fires on the byte `x` or `X`
  directly before a `'`. A quoted identifier starts with `"`, so the two arms cannot
  both match, in either build order. `"x"'01'` is the name `x` and a string, which
  no place accepts, so it is an error. `x"01"` is the name `x` and the name `01`: in
  a projection, the column `x` with the alias `01`. SQLite reads both the same way,
  but accepts the first because it lets a string be an alias (run).
- **`"BLOB"` in a `CAST`** is an error, by the rule of section 7, whichever plan is
  built first. The message of `parse_data_type` lists three names or five accordingly.
- **Both edit** `tokenize`, `parse_prefix`, `parse_data_type`, `render` in the tests,
  the stack test and the "Margin" paragraph. The second one built measures again.
- **Its section 7 and its sixth open question** call quoted identifiers work for
  later. This plan is that work. I was told not to edit that file.

## 11. Why nothing that parses today changes

Today the lexer has no arm for `"`, so outside a string or a comment it is an
"unexpected character", and the statement is an error. The same is true of every
character outside ASCII that is not whitespace (`lexical_errors` pins `é`). Whitespace
outside ASCII is not alphanumeric, so it is skipped as before. So every statement
that holds a quoted identifier, or a word with a letter outside ASCII, is an error
today, and every statement without one lexes to the same tokens as before.

The one change a caller sees without changing its SQL is the type of `Ident`: a new
field, and `name` as a `Box<str>` if open question 1 is answered that way. Step 4
tests the claim on generated statements instead of resting on the argument.

## 12. Departures from SQLite

Chosen, not found by accident. Step 4's check must show no others.

| SQLite | This dialect | Why |
| --- | --- | --- |
| A double-quoted word is a string when no such column exists | Always a name | The fallback hides mistakes |
| `` `a` `` and `[a]` are quoted identifiers | Errors | One form is enough |
| `""` is a name | An error | Nothing can have it |
| A string can be an alias | An error | Unchanged from today |
| Any words are a type in `CAST`, quoted or not | Three unquoted words | A type is not a name |
| Every byte from 0x80 up is an identifier character | Letters and digits only | No invisible characters in a name |
| A no-break space is part of a name | Whitespace | Unchanged from today |
| A byte order mark at the start is skipped | An error | Unchanged from today |
| Names match without regard to ASCII case, quoted or not | The parser does not match; see section 6 | The SQL layer's |

## 13. Tests

`sqlparse` keeps its own layout: the lexer's unit tests inline in `lexer.rs`, and
integration tests through the public API in `sqlparse/tests/parse.rs`. Tree tests
assert the shape (`render`, `shape`, `assert_shapes`); error tests assert the message
and the span (`assert_errors`, `assert_errors_at`, `assert_condition_errors`).

**`render` and its helpers** show a quoted name in quotes, with a quote inside
doubled, so that a shape tells `"a"` from `a`: `(Eq "my col" a)`.

**Step 1, the shape of `Ident`.** No new behaviour. The existing tests pass with the
comparisons changed, and the stack measurement of section 9 is run and reported.

**Step 2, quoted identifiers.**

- `lexer.rs`, a new test `quoted_identifiers`: `"a"`, `"my table"`, `"a""b"`,
  `"select"`, `" x "`, a name with a newline, one with `--` and one with `'` each give
  an identifier token with `quoted` set and the right content; `"a""b"` is one token
  and `"a" "b"` two; `a"b"` and `"a"b` are two each; `select` is a keyword and
  `"select"` is not. `token_spans_are_byte_ranges` gains a quoted identifier with a
  character outside ASCII.
- `parse.rs`, a new test `quoted_identifiers`: one case for each "Yes" under Quoted in
  section 10's table, asserting the shape; the name, `quoted` and the span of one
  `Ident` read from the tree; the same name quoted and unquoted compare unequal.
- `parse.rs`, a new test `quoted_words_are_names`: each keyword of
  `keywords_are_reserved` now parses when quoted, as a column, a table and an alias;
  `"left"(name, 1)` is a function call; `"true"` and `"null"` are columns;
  `a = "abc"` is a comparison of two columns; `"cast"(a)` is a function call.
- `parse.rs`, a new test `quoted_identifier_errors`: every row of section 10's error
  table; an unterminated one at the end of a longer statement; an unterminated one
  with a `'` and a `--` after it; `"a"."b"."c"`; `"a" "b" "c"`; `'x'` as an alias;
  `"x"'01'`.
- `type_names_are_not_reserved` and `limit_and_offset` gain the quoted forms that
  parse (`"text"` as a column, `LIMIT "offset"`); `cast_errors` and `limit_errors`
  gain the two that do not.
- `collate` gains `COLLATE "nocase"` and `COLLATE "my collation"`; the string form
  stays an error.
- The stack test's new cases, and the measurement.

**Step 3, letters outside ASCII.**

- `lexer.rs`, a new test `words_with_letters_outside_ascii`: `café`, `straße`, `表`,
  `größe_2` and `é1` are identifiers, not quoted; a no-break space between two words
  is still whitespace; `ſelect` is an identifier; `:café` is a parameter; `٣` and `½` are
  identifiers, and `1٣` is one bad integer literal.
- `parse.rs`, a new test `names_outside_ascii`: a table, a column, an alias, a
  function and a collation with such names, and spans in bytes.
- `lexical_errors`: the `é` case changes to a character that is still refused (`€`),
  and gains `a·b`, a decomposed `café` (the error at the accent), a word with a
  virama and one with a zero-width non-joiner (the error at each), a byte order mark,
  and `12é` as one bad literal.

**A deliberate break for each rule**, as the earlier plans ran, each of which must
fail a test and is then put back (touch the file after: a restored file can leave
cargo on the broken build):

- `lex_quoted_identifier` not treating `""` as an escape;
- `lex_quoted_identifier` accepting an empty name;
- `parse_limit` taking a quoted `"offset"`;
- `parse_data_type` taking a quoted `"INTEGER"`;
- `parse_ident` dropping `quoted`;
- a keyword matched from a quoted token (the lexer passing quoted text through
  `Keyword::from_word`);
- `take_word` taking every character outside ASCII.

## 14. Build order

One step at a time. Each ends with `cargo test -p sqlparse`, `cargo clippy -p sqlparse
--all-targets -- -D warnings` and `cargo fmt -p sqlparse --check`, then `cargo test`,
`cargo clippy --all-targets -- -D warnings` and `cargo fmt --check` for the whole
workspace, and a report. Files go back to CRLF after `cargo fmt`. Each step brings
`docs/sqlparse.md` and `.claude/rules/sqlparse.md` up to date for what it changed, in
the same piece of work, as the rules file asks. No step makes a commit.

1. **The shape of `Ident`, measured** (section 9).
   - Code: `Ident` gains `quoted`, always `false` so far, and `name` becomes a
     `Box<str>` if open question 1 is answered so (`ast.rs`); the two places that
     build an `Ident` (`parser.rs`); the doc test on `parse` (`lib.rs`).
   - Tests: the comparisons that change; the measurement.
   - `docs/sqlparse.md`: the snippet under "Calling it", if `name` changed type.
   - `.claude/rules/sqlparse.md`: the "Margin" paragraph, with the sizes and where the
     stack test now passes and fails. The doc comment on `MAX_EXPR_DEPTH` in
     `parser.rs` quotes the same two stack sizes, and is changed with it.
   - Done when: the checks pass; the stack test passes on 512 KiB with `{:#?}`; the
     report gives the four sizes before and after, and the stack sizes at which the
     test passes and fails. If it fails on 512 KiB, the step stops and asks.
2. **Quoted identifiers** (sections 3 to 5, 7 and 10).
   - Code: the token's new shape, `lex_quoted_identifier`, the arm in `tokenize` and
     the loop shared with `lex_string` (`lexer.rs`); `parse_ident`, the name arm of
     `parse_prefix`, `parse_limit`, `parse_data_type`, and the matches on the token in
     `parse_alias` and `parse_select_item` (`parser.rs`); the doc comments of `Ident`
     and of `ExprKind::Function` and `ExprKind::Collate` (`ast.rs`).
   - Tests: section 13's step 2, the first six deliberate breaks, and the stack
     measurement again, now with the parser's own changes in.
   - `docs/sqlparse.md`: `ident` in the grammar; a section "Identifiers" (the two
     forms, `""`, what is refused, that a quoted word is always a name, that case is
     kept and nothing folded); "Reserved words" reworded (quoting is the way to use
     one; why the type names and `OFFSET` stay unreserved; that quoted they are
     names); quoted identifiers leave "Not supported", and backticks, brackets and the
     empty name join it.
   - `.claude/rules/sqlparse.md`: an "Identifiers" item under Conventions (the token,
     `quoted`, no folding, the two sites that must test `quoted`, why one token kind);
     the `COLLATE` and "Functions" items; "Margin", and the comment on
     `MAX_EXPR_DEPTH` with it.
   - Done when: the checks pass; the stack test passes on 512 KiB with `{:#?}`; the
     report gives `size_of::<Token>()` before and after, and the stack numbers.
3. **Letters outside ASCII** (section 8).
   - Code: `take_word` and the last arm of `tokenize` (`lexer.rs`).
   - Tests: section 13's step 3, and the seventh deliberate break.
   - `docs/sqlparse.md`: the rule under "Identifiers"; what follows for numbers and
     parameters; combining marks and the byte order mark under "Not supported".
   - `.claude/rules/sqlparse.md`: the rule, and that keywords are ASCII alone.
   - Done when: the checks pass.
4. **The check against SQLite, and the tidy-up.**
   - A one-off check, in the manner of those the rules file records, its script not
     kept in the repository. A throwaway `sqlparse/examples/<name>.rs` reads
     statements (hex, one a line, since names hold newlines) and prints for each
     whether it parsed and, if it did, every name in the tree with its position and
     `quoted`. A Python script feeds the same statements to a real SQLite and
     compares.
   - The statements are generated: names plain, reserved, with spaces, with quotes,
     with letters and symbols outside ASCII, empty, and differing only in case; each
     quoted and unquoted, with backticks, brackets and single quotes; in every
     position of section 10's table; beside strings, parameters and comments; and
     unterminated at each place.
   - On the SQLite side the string fallback is turned off
     (`setconfig(sqlite3.SQLITE_DBCONFIG_DQS_DML, False)`, Python 3.12 or later), and
     a schema holds tables and columns with the generated names. "syntax error",
     "unrecognized token" and "incomplete input" count as rejected by SQLite's parser.
     Any other error ("no such column", "no such table", "no such function", "no such
     collation", "datatype mismatch") counts as accepted, and the report lists each
     kind met with its count. Names are compared through `cursor.description` for
     aliases, and through the values of columns that each hold a different number.
     SQLite refuses two columns of one table that differ only in case, so the names
     that do are spread over separate tables.
   - It must show: every statement the parser accepts, SQLite's parser accepts, but
     for the whitespace of section 12; every name is the same on both sides; and the
     statements only SQLite accepts are all of the kinds in section 12, or of kinds
     already known (`SELECT` without `FROM` and the like). Anything else is a defect,
     fixed or reported.
   - A second run, on a copy of `sqlparse/` as it is at `b06af0c`, taken into a
     scratch directory (not by `git stash`, which makes commits): none of the
     statements that hold a `"` or a letter outside ASCII, outside a string or a
     comment, parses. This is section 11's claim.
   - The development PC has two SQLites through Python: 3.45.3 (`py -3.12`) and 3.50.4
     (`python`, 3.14). The step uses the newer and records which.
   - `.claude/rules/sqlparse.md`: the check's counts, beside the others under "SQLite
     precedence".
   - `CLAUDE.md`: this plan among the built ones. `docs/handoff.md`: what was built.
   - The example, the script and the scratch copy are deleted. Implementation notes
     at the end of this file give each step's report, and where the code departs from
     the plan.
   - Done when: the results above hold, or each exception is reported; the counts and
     the SQLite version are in the rules file; the example, the script and the scratch
     copy are gone; the checks pass.

Nothing changes under `src/`, and the client guide (`docs/client/`) does not describe
the parser, so it needs nothing. The load tool measures nothing of the parser: no run
on the second machine. If a step finds it needs a change outside `sqlparse/` and the
documents named, it stops and asks.

## 15. What I checked

**Read in the code**, on 21 November 2026:

- `sqlparse/src/ast.rs` (`Ident`, `ExprKind`), `span.rs`, `error.rs`.
- `sqlparse/src/lexer.rs`: `TokenKind`, `keywords!` and `from_word`, `tokenize`,
  `take_word`, `lex_word`, `lex_string`, `lex_number`, `lex_named_parameter`.
- `sqlparse/src/parser.rs`: every place that takes an identifier (`parse_ident`,
  `parse_alias`, `parse_select_item`, `parse_table_ref`, `parse_prefix`,
  `parse_name`, `parse_function_call`, `parse_collate`, `parse_data_type`,
  `parse_limit`), and `unexpected`.
- `sqlparse/tests/parse.rs`: the helpers, `keywords_are_reserved`,
  `type_names_are_not_reserved`, `lexical_errors`, and the stack test.
- `src/model/tables/schema.rs`: `check_name`, `MAX_NAME`, `position`, `index`.
- `docs/sqlparse.md`, `.claude/rules/sqlparse.md`, `docs/sql-types-plan.md`.

**Measured**, on scratch copies of `sqlparse/`, since deleted: section 9's table. The
copies changed `Ident` alone. The `Box<str>` copy needed five lines of the tests
changed, and its doc test did not compile until changed.

**Run**, on SQLite 3.50.4 and again on 3.45.3 through Python's `sqlite3`, with the
same results: every statement about SQLite marked "(run)". They ran with the string
fallback on, except the two about the fallback turned off.

**Run**, in Rust (`rustc` on the development PC): `char::is_alphanumeric` and
`is_whitespace` on the characters section 8 names. Alphanumeric: `é`, `ß`, `ſ`, `表`,
a fullwidth `a`, the Devanagari vowel sign U+093E, the Arabic mark U+064E, the Thai
vowel U+0E33, `²`, `½` and `٣`. Not: U+0301, U+094D, U+200C, U+200D, `·`, `€`, the
no-break space (which is whitespace) and the byte order mark (which is not).

**Not checked:**

- The stack cost of the lexer's and the parser's own changes. Steps 1 and 2 measure.
- `size_of::<Token>()`, which I did not print.
- A NUL in a statement on SQLite: Python refuses the statement itself.
- The lexer's speed. Section 8 argues it from the code; nothing was timed, and the
  crate has no benchmark.
- `char::is_alphanumeric` beyond the twenty characters above.
- What SQLite's C interface does with a NUL.

## 16. Later

Not part of this plan:

- **The SQL layer's rule for matching names** (section 6), its message for a
  double-quoted word that is no column, and what a function name matches.
- **Normalisation** of names (section 5).
- **Schema-qualified names** (`"a"."b"."c"`).
- **Quoted names in other statements** (`CREATE TABLE`, `INSERT`), when those come.
- **A byte order mark** at the start of a statement.
- **A hint in the error** for a backtick or a bracket.
- **Reserving fewer words.** With quoting there is always a way to write a name, so
  the list can grow or shrink without closing anything off.

## Open questions

**All nine answered on 21 November 2026, as recommended** (you were asked whether to
build on every recommendation of this plan and the SQL types plan, and said yes). Each
below has what I recommended, which is what was built, and the other choices.

1. **`Ident` is `{ name: Box<str>, quoted: bool, span: Span }`** (section 9). *I
   recommend it:* the sizes and the stack margin stay as they are today. *Other
   choice:* keep `name: String` and add the `bool`; the stack test then needs between
   448 and 464 KiB, still under 512, with about 48 KiB of margin left where there is
   about 112.
2. **Double quotes are the only quoting form** (section 3). *I recommend it.* *Other
   choice:* backticks and brackets too, as SQLite reads.
3. **A quoted word is always a name** (sections 4 and 7): never a string, a keyword, a
   type name or `OFFSET`. So `CAST(a AS "INTEGER")` is an error, where SQLite accepts
   it. *I recommend it:* one rule with no exception. *Other choice:* let a quoted type
   name through, on the ground that type names are identifiers.
4. **Letters outside ASCII: the characters `char::is_alphanumeric` takes** (section
   8). *I recommend it,* knowing its gap: a word with a combining accent, a virama or a
   zero-width joiner must be quoted, which touches Hindi and Persian names more than
   European ones. It can be widened later without changing what any accepted
   statement means. *Other choices:* SQLite's rule, every character outside ASCII
   that is not whitespace, which takes every script whole and also symbols and
   invisible characters; or none, so that such a name is always quoted and step 3 is
   dropped. If names in Indic or Persian scripts matter to you, take SQLite's rule.
5. **The empty name `""` is refused, and no other content is** (section 5). *I
   recommend it.* *Other choices:* accept `""` and leave it to the lookup, as SQLite
   does; or also refuse control characters and NUL, which `tables` allows in a name.
6. **The parser folds nothing, and the SQL layer matches a quoted name exactly and an
   unquoted one without regard to ASCII case** (section 6). The first half is this
   plan's; the second is a recommendation to a layer not planned yet, and nothing here
   depends on it. *Other choices for that layer:* fold unquoted names to lower case,
   which cannot find a table made as `Users`; or match everything exactly, which
   cannot find `nocase` from `COLLATE NOCASE`.
7. **Every keyword stays reserved, and the type names and `OFFSET` stay unreserved**
   (section 7). *I recommend it.* *Other choice:* reserve them now that a column
   called `text` could be quoted.
8. **Parameter names are never quoted, and follow the rule for words** (sections 8 and
   10), so `:café` is a parameter. *I recommend it.* *Other choice:* keep parameter
   names to ASCII.
9. **The names:** `Ident.quoted`, `TokenKind::Ident { name, quoted }`,
   `lex_quoted_identifier`, and the two messages `unterminated quoted identifier` and
   `quoted identifier is empty`.

## Implementation notes

Built on 21 November 2026, all four steps in one piece of work, straight after
`docs/sql-types-plan.md` (blob literals, `ExprKind::Blob`, the five types of `CAST`,
exponents), and measured on top of it; neither is committed. With that plan built
first, the message of `parse_data_type` lists five names.

**Step 1, the shape of `Ident`.** `Ident { name: Box<str>, quoted: bool, span }`, with
`quoted` always `false` in this step. Sizes before and after: `Ident` 40, `Expr` 96,
`Select` 272, `Query` 512 (and `TableRef` 80, `SelectItem` 136): unchanged, as section 9
measured on its scratch copy. Stack: passes on 512, 448, 416 and 400 KiB, fails on 384.
In the tests, render's helpers go through a new `show`, which puts a quoted name in
quotes with a quote inside doubled; `select_star` builds its `Ident` with
`quoted: false`; two comparisons became `&*alias.name`; and the doc test on `parse`
(and its copy in `docs/sqlparse.md`) compares `&*name.name`.

**Step 2, quoted identifiers.** As planned: `TokenKind::Ident { name, quoted }`,
`lex_quoted_identifier`, the loop `quoted_text` shared with `lex_string`, and in the
parser the two sites that test `quoted: false` (`parse_limit`, `parse_data_type`). A
private `ident(name, quoted, span)` in `parser.rs` builds every `Ident`, so the name
arm of `parse_prefix` stays one call. Tests as section 13 lists. `quoted_identifiers`
compares two `Ident`s built by hand with the same span, quoted and not, as well as the
two read from trees. `quoted_identifier_errors` also has `"a" AS ""`, `:"a"`, and an
unterminated name with `-- '` after it.

- **`Token` grew from 48 to 56 bytes** (`TokenKind` from 32 to 40) with the name a
  `String` beside the flag. A first measurement passed on 400 KiB. Six deliberate
  breaks, each failing as expected: `""` not read as an escape in a name failed the
  lexer's `quoted_identifiers` and `quoted_identifiers`; the empty name accepted,
  `quoted_identifier_errors`; `parse_limit` taking `"offset"`, `limit_errors` and
  `quoted_identifier_errors`; `parse_data_type` taking `"INTEGER"`, `cast_errors` and
  `quoted_identifier_errors`; `parse_ident` dropping `quoted`, `collate`,
  `quoted_identifiers`, `quoted_words_are_names` and `type_names_are_not_reserved`; a
  keyword read from a quoted token, the lexer's `quoted_identifiers`,
  `quoted_identifier_errors` and `quoted_words_are_names`.

**Step 3, letters outside ASCII.** As planned: `take_word` decodes a byte from 0x80 up
and takes it if `char::is_alphanumeric` holds, and the last arm of `tokenize` tries
whitespace, then a letter (to `lex_word`), then a symbol. Tests as section 13 lists;
`names_outside_ascii` also has a qualified column `表.名` and a table `π`. The deliberate
break (every character outside ASCII taken) failed the lexer's
`words_with_letters_outside_ascii` and `lexical_errors`.

**The stack, measured again at the end, and the one change beyond the plan.** With the
token at 56 bytes the whole test failed on 400 KiB on some runs. Measured case by case,
30 runs each: one case alone overflowed, the 16 subqueries in `FROM` each holding 31
nested `CAST`s, on 10 of 30 runs at 448 KiB, and while parsing, not in the derived
traits. On `b06af0c` the same case failed 0 of 30 runs at 448 and every run at 384. Two
things follow:

- On Windows a thread's stack is most likely rounded up to a multiple of 64 KiB: 400, 408 and 416 KiB
  all behaved like 448. So "passes on 400" has meant "passes on 448", and the margin is
  thinner than the 112 KiB the rules file gave. Near the edge a run passes or fails by
  chance, so a measurement is worth running several times.
- The parser holds tokens in its frames at every level (`parse_prefix`'s token, the
  `Result<Token, _>` of each `expect`), so 8 bytes more in a token cost at every level.

So **the token holds its name as a `Box<str>`**, as `Ident` does: `TokenKind::Ident {
name: Box<str>, quoted: bool }`. `Token` is 48 bytes again (`TokenKind` 32), the case
failed 0 of 30 runs at 448 KiB, and the whole test passes on 512 and 448 KiB (10 runs
each) and fails on 384 (10 of 10), as before both plans. Tokens are private, so nothing
outside the crate sees it. It was not one of the remedies section 9 names, because they
were for a failure on 512 KiB, which did not happen; it is written here as a departure.
Section 9's figure for the plain `bool` beside a `String` in `Ident` was not measured
again.

The order, since these notes put the change first: the seven deliberate breaks and
step 4's check ran with the token's name a `String`, and the stack was measured case by
case and the token changed after them. The change is to a type alone, and the whole
suite passed after it, so neither was run again.

**Step 4, the check against SQLite.** SQLite 3.50.4, through Python 3.14.3's
`sqlite3`, the newer of the two at hand, with the string fallback off
(`SQLITE_DBCONFIG_DQS_DML` and `_DDL`). 34 names (plain, differing only in case,
reserved, with spaces, quotes, a newline, a tab, comment openers, letters, digits and
symbols outside ASCII, a zero-width space, empty), each written bare, double-quoted, in
backticks, in brackets and single-quoted, in 20 positions (each of section 10's, and
beside a comment, a string and a parameter), the quoted form unterminated in three
places, and 10 statements of section 10's error table; statements holding a NUL were
dropped, since Python refuses them. Each table, column, function and collation held a
different number, so that a value told which name SQLite had found. 3,509 statements:

| Both accept | Both reject | Only SQLite | Only the parser |
| --- | --- | --- | --- |
| 1,070 | 639 | 1,793 | 7 |

- **Names:** 384 compared with what SQLite resolved (288 by value, 96 aliases by
  `cursor.description`); none differed. Every quoted name in the parser's tree was the
  text written, with `""` read as `"`.
- **Only the parser (7):** all `my table` written bare, which is the column `my` with
  the alias `table`; SQLite reserves `TABLE`. Not a defect of this plan: the parser has
  always reserved a different list of words, and `docs/sqlparse.md` now gives this as
  its example.
- **Only SQLite:** backticks and brackets (34 names in 20 positions each); a string as a
  name (34 in each of 14 positions); `""` (in 19 positions); any words in `CAST`,
  quoted or not; bare `a·b`, `€` and a zero-width space (every position); keywords
  SQLite does not reserve (`left` in 12 positions, `true` in 13); `SELECT` without
  `FROM` (a bare `--` or `"` eats the rest); a subquery in `FROM` with no alias; and
  `"a"."b"."c"`, `"x"'01'`, `a IS "null"`, `CAST(a AS "INTEGER")`. All are section 12's
  departures or kinds known before. The no-break space was not in the names.
- SQLite errors that were not its parser's, counted as accepted: 38 no such table, 25 no
  such column, 26 parameters not bound, 4 no such collation, 3 no such function, 1
  wrong number of arguments.
- **The second run**, on `sqlparse/` as at `b06af0c` (taken with `git archive` into
  the scratch directory): of the 999 statements holding a quoted name or a bare name
  outside ASCII, none parsed. Section 11's claim holds.

The example, the scripts and the scratch copy were deleted. The workspace's
`cargo test`, `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check`
passed at the end; after each step only `cargo test -p sqlparse` was run.

**After the review** (21 November 2026, a Fable agent, report only). It found no
correctness bug, no stack problem and no rule broken: 600,000 generated inputs, fuzzed
against the parser of `b06af0c`, gave no panic and no span off a character boundary, the
31,638 that parsed on both gave the same trees once `quoted` was set aside, and none the
old parser took is refused now. It ran the stack test 10 times at 512, 448 and 384 KiB,
with the results above. Judged and done:

- **Fixed: invisible characters in a bare name.** `char::is_alphanumeric` takes the
  four Hangul fillers (U+115F, U+1160, U+3164, U+FFA0) as letters, though they are
  invisible, so `SELECT a\u{3164} FROM t` named a column `a` and a filler, the hazard
  section 8 chose its rule to avoid. A check of every default-ignorable code point found
  these four the only ones the test takes. A new `is_word_char` in `lexer.rs` refuses
  them, and both `take_word` and the last arm of `tokenize` use it; `lexical_errors`
  has a row for each. This narrows open question 4's answer by four characters, in the
  direction of its reason. Breaking it again (every character outside ASCII a word
  character) failed `lexical_errors` and the lexer's
  `words_with_letters_outside_ascii`.
- **Fixed: wording.** "Rounded up to 64 KiB" now reads "to a multiple of 64 KiB", here,
  in the rules file, `docs/handoff.md` and the comment on `MAX_EXPR_DEPTH`, which is
  wrapped again.
- **Left, and written down: a long blob quoted in full** by the parser's own
  `expected ..., found` errors (`SELECT a x'00..' FROM t`), as a long string is. The
  agreed rule was for the lexer's three messages; the rules file's "Blob literals" item
  says so.
- **Left: wording in this plan's body** that still calls its questions open. A built
  plan is kept as history; the Status line and these notes say what was decided.
