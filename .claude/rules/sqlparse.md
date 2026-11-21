---
paths:
  - "sqlparse/**"
  - "docs/sqlparse.md"
---

# SQL parser (`sqlparse/`)

## Project

`sqlparse` is a library crate (edition 2024), a member of this workspace, that parses strings in a simplified SQL dialect and produces an AST. A separate query planner consumes the AST, so the AST types are this crate's public contract. Query planning and execution are out of scope here. The planner is not built yet, and `db` does not depend on `sqlparse` yet: add `sqlparse = { path = "sqlparse" }` to the root `Cargo.toml` with the first code that uses it (Cargo warns about a dependency nothing uses).

The parser is hand-written with no dependencies, and names nothing in `db`: recursive descent for statements and a Pratt parser for expressions.

It keeps its own test layout, not the one in `CLAUDE.md`'s "Test layout": the lexer's unit tests inline in `lexer.rs`, integration tests in `sqlparse/tests/parse.rs`.

## Layout

- `sqlparse/src/lib.rs`: the entry point, `parse(&str) -> Result<ast::Statement, ParseError>`. It parses exactly one statement.
- `sqlparse/src/ast.rs`: the public AST.
- `sqlparse/src/span.rs`, `sqlparse/src/error.rs`: `Span` and `ParseError`, re-exported from the crate root.
- `sqlparse/src/lexer.rs`: private tokenizer. Tokens are not part of the public API.
- `sqlparse/src/parser.rs`: private parser.
- `sqlparse/tests/parse.rs`: integration tests through the public API only.

## Supported SQL

The dialect the parser accepts (statements, expressions and operator precedence, reserved words, and what is not supported) is in `docs/sqlparse.md`, which is written for readers of the parser rather than for work on it. Read it before changing the grammar, and keep it current: a construct added, removed or rejected differently, a keyword reserved, or a precedence changed updates that page in the same piece of work.

## Conventions

- **Spans:** `Expr` and `Ident` carry a `Span`, a half-open byte range into the source. Parentheses produce no AST node; they widen the span of the expression inside them.
- **Errors:** parsing stops at the first error and returns a `ParseError` with a message and a `Span`. Nothing may panic or overflow the stack on bad input.
- **`AND` and `OR`:** these are `ExprKind::Logical { op, operands }`, a flat list of two or more operands in source order, and are not in `BinaryOp`. `a AND b AND c` is one node with three operands. This is what lets a chain be any length: the list is one level tall however many operands it has.
  - Parenthesised groups of the same operator merge into the list, since `AND` and `OR` are associative: `(a AND b) AND c` and `a AND (b AND c)` both give `[a, b, c]`. So an operand of an `AND` list is never itself an `AND` list, and likewise for `OR`.
  - `join_logical` in `parser.rs` extends the left operand's list in place. Rebuilding the list at each step would make a long chain quadratic.
- **Negation:** `NOT IN`, `NOT LIKE`, `NOT REGEXP` and `NOT BETWEEN` set `negated` on their nodes, and `IS NOT ...` sets it on `ExprKind::IsNull` and `ExprKind::IsBoolean`. `a ISNULL` and `a NOTNULL` are the same `ExprKind::IsNull` nodes as `a IS NULL` and `a IS NOT NULL`. `NOT EXISTS` has no flag; it is `ExprKind::Exists` inside `UnaryOp::Not`.
- **SQLite precedence:** the levels in `parser.rs` were checked against a real SQLite (3.50.4) by rendering 6,000 generated expressions fully parenthesised and comparing their values with the unparenthesised text over 1,296 rows. Of those, 5,672 gave identical values on every row, 14 failed at run time on both sides and so compared nothing, and 314 were rejected by the parser (see `IS` below). None grouped differently. The check was a one-off and its script is not in the repository. It cannot tell some groupings apart by value, notably `COLLATE` against arithmetic and unary minus, which rest on SQLite's precedence table. A second one-off check compared which of 1,989 statements using parameters, `UNION`, `ORDER BY` and `LIMIT` each side accepts: 384 were accepted by both and 1,124 rejected by both, none was accepted by the parser and rejected by SQLite's parser, and the 481 that only SQLite accepted were all `SELECT` without `FROM`, `LIMIT a, b`, `INTERSECT` or `EXCEPT`. `ISNULL` and `NOTNULL` were added afterwards with a lighter check: for 15 hand-written expressions, SQLite gave the same values for the unparenthesised text as for the grouping the tests in `sqlparse/tests/parse.rs` pin. Only 8 of the 15 groupings can be told apart by value. Re-run that kind of check when changing a binding power; the parser's own tests only repeat one reading of SQLite's table.
- **Operands of the `=`-level keyword operators:** the pattern of `LIKE`/`REGEXP`, the `ESCAPE` operand and the high bound of `BETWEEN` are parsed with `EQUALITY_OPERAND_POWER`, so they take only tighter operators: `a LIKE b < c` is `a LIKE (b < c)` and `a LIKE b = c` is `(a LIKE b) = c`. The low bound of `BETWEEN` runs up to its `AND`, so it takes anything tighter than `AND` (`a BETWEEN b = c AND d`). All of this matches SQLite.
- **`IS` tests:** `IS [NOT] TRUE` and `IS [NOT] FALSE` are `ExprKind::IsBoolean { expr, value, negated }`. `value` and `negated` must stay separate: when the operand is null, `IS NOT TRUE` holds and `IS FALSE` does not.
  - In SQLite `IS` is a binary operator on the level of `=`, so `a IS TRUE < b` means `a IS (TRUE < b)`. This parser has no general `IS`, so it reads what follows `IS [NOT]` as an operand the same way and accepts it only if it is exactly `NULL`, `TRUE` or `FALSE` (parentheses allowed). It therefore rejects `a IS TRUE < b` and `a IS NULL + 1`, which SQLite accepts, instead of grouping them differently. This was the only kind of expression in the check above that SQLite accepted and the parser did not.
- **Queries and selects:** a `Query` is one `Select` followed by a flat list of `CompoundSelect`s (`UNION` or `UNION ALL` plus a `Select`), then the `ORDER BY` and `LIMIT` of the whole query. A `Select` ends at its `HAVING`. `Statement::Query` and every subquery hold a `Query`. The list is flat and built in a loop, so a `UNION` chain of any length adds no depth to the tree or to the parser's stack.
- **`LIMIT`:** `Query.limit` is `Option<Limit>`, where `Limit` holds the count and an optional offset, so an offset without a limit cannot be represented.
- **Bind parameters:** `ExprKind::Parameter` holds `Positional` (`?`), `Numbered(n)` (`?NNN`) or `Named { prefix, name }`. The prefix is kept because `:a` and `@a` are different parameters. The parser does not number `?`; in SQLite each takes the number after the largest so far. As in SQLite, only the digits belong to a numbered parameter, so `?1abc` is `?1` followed by the name `abc`.
- **`COLLATE`:** `ExprKind::Collate` keeps the collation name as written; any identifier is accepted.
- **`IN` list or subquery:** `IN (` is a subquery when `SELECT` follows the parenthesis directly, and also when the list is nothing but one parenthesised subquery: `a IN ((SELECT ...))` is an `InSubquery`. SQLite reads it that way, testing `a` against every row of the subquery, where a one-value list would test it against the first row only. With anything more in the list (`a IN ((SELECT ...), 2)`, `a IN ((SELECT ...) + 0)`) it is an `InList` holding a scalar subquery. `sole_subquery` in `parser.rs` makes the switch after the list is parsed and takes the dropped `Subquery` node off the height.
- **`FROM` and comma joins:** `Select.from` is a non-empty list of `FromItem`s, one per comma-separated item, each holding a table and its own joins. The planner combines the items as a cross product. Joins are not flattened into one list because a join binds tighter than a comma: in `FROM a, b RIGHT JOIN c ON ...` the join applies to `b` alone.
- **Joins:** `Join.on` is `None` for `JoinKind::Cross` and `Some` for every other kind.
- **Functions:** `ExprKind::Function` keeps the name as written. `FunctionArgs::Wildcard` is `f(*)`; `f()` is `FunctionArgs::List` with no elements. `distinct` is only ever set with a non-empty list.
- **Decimals:** `ExprKind::Decimal` holds an `f64`, since the only non-integer type is `REAL`. The lexer checks the `digits.digits` shape itself before calling Rust's float parser, which would otherwise accept exponents, `inf` and `nan`, and it rejects a non-finite result. A `.` joins a number only when a digit follows it, so `t.a` and `1.x` lex as before.
- **Negative numbers:** there are no negative literals, with one exception. `-1.5` is `UnaryOp::Negate` applied to `Decimal(1.5)`.
  - The exception is `-9223372036854775808`, the smallest `i64`, whose digits alone are out of range. The lexer emits those digits as `TokenKind::IntegerMinMagnitude`, and `parse_unary` turns a minus sign directly before them into `Integer(i64::MIN)`, with a span that includes the sign.
  - Anywhere else the digits are an out-of-range error. That includes `-(9223372036854775808)`, which SQLite accepts.
  - `- -9223372036854775808` parses as a negation of the literal. It overflows `i64`; SQLite gives a `REAL` there. That is the planner's business.
- **`parse_prefix`:** it is on the stack once per level of nesting, and in a debug build every match arm adds to its frame. Keep each new arm to a single call and put the work in its own function, as `parse_cast` does.
- **`DISTINCT`:** accepted directly after `SELECT` (`Select.distinct`) and as the first thing in a function's argument list. It applies to the whole list in both places.
- **Depth limits:** three constants in `parser.rs` reject over-deep input with a `ParseError`.
  - `MAX_EXPR_DEPTH` (64) is a budget of levels that caps parser recursion. A level is taken by each nested expression (`parse_subexpr`) and each argument list or `IN` list, and two (`SUBQUERY_DEPTH_COST`) by each subquery of any kind. It is not a count of parentheses: `((…))` nests 63 deep, but `f(f(…))`, `1 IN (1 IN (…))` and `1 + (1 + (…` take two levels each and stop at 31. A subquery takes two because one level of it puts several times as much on the parser's stack as a level of parentheses.
  - `MAX_SUBQUERY_DEPTH` (16) caps subquery nesting, because a subquery level uses several times the parser stack of a parenthesis level. All subqueries go through `parse_subquery`, which enforces it. Sixteen is reachable only when little else is nested: subqueries nested through an expression take three levels of `MAX_EXPR_DEPTH` each, so 16 of them leave 15 levels for the innermost expression.
  - `MAX_EXPR_HEIGHT` (128) caps the height of the finished tree, which bounds the recursion of anything that walks an `Expr` (drop, `Clone`, `PartialEq`, `Debug`, the planner). Height is counted through subqueries, including those in `FROM`; a function call, `IN` list or `AND`/`OR` list is one taller than its tallest element. A chain of binary operators such as `a + b + c` is as tall as it is long, so such a chain is limited to 127 operators; the same goes for chains of `IN`, `IS`, `ISNULL`, `LIKE`, `BETWEEN` and `COLLATE`. Chains of `AND` and `OR` have no length limit, but parentheses around their groups still take levels of `MAX_EXPR_DEPTH`: left-nested groups `(((a OR b) OR c) OR d)` stop at 62 deep and right-nested ones `a OR (b OR (c OR d))` at 31.
  - The values were measured in a debug build, and `deepest_inputs_fit_on_a_1_mib_stack` in `sqlparse/tests/parse.rs` checks the deepest inputs tried on 1 MiB. Other shapes may use somewhat more. The planner's own stack use is unmeasured.
  - **Margin:** the limits are sized so that the deepest inputs fit in half of 1 MiB. As last measured, after the allocation optimizations in the lexer and parser (the code before them measured the same), that whole test passes on 400 KiB and fails on 384 KiB. It formats every tree with both `{:?}` and `{:#?}`. The margin is thin: about 112 KiB.
  - **Why `SUBQUERY_DEPTH_COST` is 2 and not 1:** when `UNION` and bind parameters were added, the deepest inputs needed between 448 and 512 KiB to parse. The most likely cause is that splitting `Query` from `Select` added a stack frame to every subquery level; that was not isolated. Charging each subquery a second level leaves less room for deep expressions inside deeply nested subqueries, which brought the test back under 448 KiB.
  - **Why `MAX_EXPR_HEIGHT` is 128 and not 256:** it was 256 until the tallest tree needed 448 to 512 KiB to clone and 512 to 576 KiB to pretty-print. Parsing that tree needed under 384 KiB, so the derived traits had outgrown the margin, not the parser. The likely reason is that in a debug build every `ExprKind` variant adds to the stack frame of the derived `Debug`, `Clone` and `PartialEq`, so each new variant makes every level of every tree cost more.
  - When adding a construct that recurses in the parser, or a variant to `ExprKind`, add its deepest form to that test and run it with the stack size halved and with `{:#?}`. If the parser is what overflows, make the construct take an extra level with `descend`. If the derived traits are what overflow, the remedies are a lower `MAX_EXPR_HEIGHT` or hand-written, non-recursive traits.
- **Parser stack:** inside expression parsing every node is passed around as a `Box<Expr>` (the `Parsed` type) and every subquery as a `Box<Query>`, and argument lists are parsed with a plain loop, to keep the recursive frames small. Returning expressions by value roughly doubled the parser's stack use. `parse_select` still returns its `Select` by value, and `parse_query` moves it into the boxed `Query`. Whether boxing it would make a subquery level cheaper has not been measured.
- **Box reuse:** many expressions are parsed boxed but stored by value, in a `Vec<Expr>`, an `Option<Expr>` or an `AND`/`OR` list. `Boxes::unbox` moves such an expression out and keeps its allocation, and `Boxes::node` hands that allocation to the next node. Create expression boxes through `self.boxes` (or the `boxes` argument of `join`), not `Box::new`, and unbox them with `unbox`, not `*`, so the reuse applies. For a long `IN` list it removes nearly every allocation.
- **Tokens are moved out:** `bump` moves each token out of the token list instead of cloning it, which saves copying every name and string. So nothing may read a token behind `pos`; `peek_at` only looks ahead.
- **Adding a binary operator:** add the token to `lexer.rs`, a `BinaryOp` variant to `ast.rs` and an `Infix::Binary` row to `infix_binding_power` in `parser.rs`. `AND` and `OR` are `Infix::Logical` rows in the same table. Operators that are not `expr op expr` live outside that table, with binding-power constants at the top of the file: prefix operators in `parse_prefix`, and the keyword operators (`IN`, `IS`, `ISNULL`, `NOTNULL`, `LIKE`, `REGEXP`, `BETWEEN`, `COLLATE`) through `keyword_operator_power` and `parse_keyword_operator`. Each of those builds a node in the loop, so it needs its own `node_height` check.
- **Adding a keyword:** add a line to the `keywords!` list in `lexer.rs`. The `Keyword` enum, `as_str`, the `match` in `from_word` that recognises keywords and the test-only `Keyword::ALL` are all generated from that list, so a keyword cannot be in one and missing from another.
- **Adding a clause:** add its keywords, a field to `Select` and a step to `parse_select` if each `SELECT` of a `UNION` has its own, or to `Query` and `parse_query` if it belongs to the whole query. Pass `tallest` to every expression the clause parses so that the height limit covers it.
- **Tests:** assert the tree shape (see the `render` and `shape` helpers in `sqlparse/tests/parse.rs`), not just that parsing succeeds. Error tests assert both the message and the span.

## Commands

From the repository root. Without `-p sqlparse`, `cargo test` and `cargo clippy` run both crates.

```sh
cargo test -p sqlparse                                   # unit, integration and doc tests
cargo test -p sqlparse <name_substring>                  # run tests whose path contains the substring
cargo test -p sqlparse <full::test::path> -- --exact    # run exactly one test, e.g. lexer::tests::two_character_operators
cargo clippy -p sqlparse --all-targets -- -D warnings
cargo fmt -p sqlparse --check                            # `cargo fmt -p sqlparse` to apply
```
