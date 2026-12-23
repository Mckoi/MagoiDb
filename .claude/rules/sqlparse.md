---
paths:
  - "sqlparse/**"
  - "docs/sqlparse.md"
---

# SQL parser (`sqlparse/`)

`sqlparse` is a crate of its own that turns one SQL statement into a syntax tree. It only parses. The SQL layer, `magoidb::sql` (`.claude/rules/sql.md`), plans and runs the tree. The parser is written by hand, has no dependencies, and names nothing in `magoidb`. The types of the tree are its public contract with the SQL layer. What that layer runs and refuses is in `docs/client/sql.md`.

`docs/sqlparse.md` says what the parser accepts: the statements, the expressions and their precedence, the reserved words, and the differences from SQLite. Read it before you change the grammar. The comments in `ast.rs`, `parser.rs` and `lexer.rs` describe each form and each function. This file keeps the decisions, the rules for changing the parser, and the limits that protect the stack.

## Terms

- The *AST* is the syntax tree in `ast.rs`. A *span* is a range of bytes in the source text.
- A *departure* is a chosen difference from SQLite.
- A *reserved word* is a keyword and can never be a bare name. A *contextual word* is a name that has a meaning in one position only, such as `OFFSET` or `IF`.
- A *keyword operator* is an operator that is not plain `expr op expr`, such as `IN`, `IS`, `LIKE`, `BETWEEN` or `COLLATE`.
- A *quantified comparison* is a comparison followed by `ANY`, `SOME` or `ALL` and a subquery. A *row value* is two or more expressions in parentheses.
- The *Pratt loop* parses operators. It is in `parse_subexpr_at_depth`. Each operator has a *binding power*, and a higher one binds tighter.
- A *frame* is what one call of a function puts on the stack.
- A *level* is a unit of the budget that limits how deep the parser recurses. The *height* of an expression is the number of nodes on the longest path down its tree.
- The *stack test* is `deepest_inputs_fit_on_a_1_mib_stack` in `sqlparse/tests/parse.rs`.
- To *hold* a query means that a statement contains it, as `CREATE VIEW` and `INSERT` do.

## Where the design is

| Part | Plan |
| --- | --- |
| `BOOLEAN`, blobs and numbers with an exponent | `docs/sql-types-plan.md`, sections 4 to 6 |
| Quoted names, case, and letters outside ASCII | `docs/quoted-identifiers-plan.md`, sections 3 to 8 |
| Schema statements, reserved and contextual words | `docs/sql-schema-plan.md`, sections 2 to 8 |
| Data statements, views, `COMMIT` and schema qualifiers | `docs/sql-dml-plan.md`, sections 2 to 5 |
| Quantified comparisons | `docs/sql-quantified-plan.md`, section 3 |
| Row values | `docs/sql-row-values-plan.md`, section 3 |
| `EXPLAIN`, `EXPLAIN ESTIMATE` and `ANALYZE` | `docs/sql-explain-plan.md`, section 3; `docs/sql-estimate-plan.md`, section 8; `docs/sql-statistics-plan.md`, section 6 |
| How the SQL layer reads `FROM` | `docs/sql-joins-plan.md`, section 3 and assumption 20 |

## Decided with the user

- **The dialect is its own.** SQLite is a reference and not the target. The parser keeps SQLite's precedence. A departure is a choice and not a defect. If a check finds a new difference, add it to the list in `docs/sqlparse.md` or fix it.
- `BOOLEAN` is a type of its own. `TRUE` is not the integer 1.
- There is no `BEGIN`. When a transaction starts is up to the SQL layer.
- An `ORDER BY` on an `UPDATE` or a `DELETE` needs a `LIMIT`.
- A schema can qualify a name wherever a statement names a table, a view or an index. The new name after `RENAME TO` is the one exception. A schema also cannot qualify the table before a column, so `s.t.c` is an error.
- The schema in a `QualifiedName` is boxed, because the stack test overflowed without that.
- The parser does not compare the lengths of the rows of a `VALUES`.
- A quantified comparison is parsed as a keyword operator is, because that keeps the frame of the Pratt loop small.

## What the parser leaves to the SQL layer

- The parser checks one form at a time and nothing across a statement. Two columns of one name, a row that is too long, and a row value where none may stand all parse.
- It folds no case and matches no names. `Ident::quoted` tells the SQL layer how the name was written.
- It does not number a bare `?`, and gives a schema no meaning.
- `FROM a, b RIGHT JOIN c` puts the join in `b`'s item of the tree, because a join binds tighter than a comma. **The SQL layer reads `FROM` as one flat list all the same**, and joins `c` to everything before it, as SQLite does.

## Rules for the tree

- **Nothing may panic or overflow the stack on bad input.** Parsing stops at the first error, which has a message and a span. The lexer's errors about a blob do not repeat the literal, which can be long. The parser's `expected ..., found ...` errors do.
- Expressions, names and constraints have a span. Statements have none. The span of a constraint lets the SQL layer point at one that it refuses.
- Parentheses leave no node. They only widen the span of what they hold. The parentheses of a `CHECK` or a `DEFAULT` belong to the constraint and are not in the span.
- A chain of `AND` or of `OR` is one flat list, so it can have any length. Groups of the same operator in parentheses are merged into it. `join_logical` extends the list in place, since a new list at each step would make a long chain quadratic.
- `UNION` chains, the rows of `VALUES` and lists of values are flat too, and are parsed in loops.
- `IS NOT TRUE` and `IS FALSE` differ when the operand is NULL. `value` and `negated` must therefore stay separate.
- `IS` takes only `NULL`, `TRUE` or `FALSE`. The parser reads a whole operand after it and refuses any other. So it rejects `a IS TRUE < b`, which SQLite accepts, and does not group it differently.
- `IN ((SELECT ...))` is a subquery and not a list of one value, as in SQLite. A list of one value would compare with the first row only.
- The value of a `DEFAULT` is chosen by the tokens ahead and not by a look at the finished tree. In `DEFAULT 'a' COLLATE nocase`, the `COLLATE` belongs to the column.
- The query in a statement is boxed. Clippy says when a variant of `Statement` is too large.

## Identifiers

- **A quoted word is always a name.** It is never a keyword, a type or a contextual word. This is how a function named by a keyword is called.
- Test for a contextual word only with `at_word`, `word_at`, `eat_word` and `expect_word`. They refuse a quoted word and ignore ASCII case. `parse_data_type` has a test of its own for the five types, with the same rule.
- Where both a name and a contextual word could stand, the bare word is always the word.
- `take_word` and `tokenize` must use the same test, `is_word_char`. Otherwise `tokenize` could hand `lex_word` a character that it does not take.

## Numbers and tokens

- The digits `9223372036854775808` are valid only right after a minus sign. The lexer gives them a token of their own, and `parse_unary` makes the literal.
- `lex_number` and `lex_exponent` check the shape of a number before Rust's float parser sees it. That parser also accepts `inf`, `nan` and `.5`.
- `bump` moves a token's kind out of the list. Never read the kind of a token behind `pos`. Its span is still there, and `last_end` reads it.

## Depth limits

Three constants in `parser.rs` turn input that is too deep into a `ParseError`. Their comments give the reasons for the values.

| Constant | Value | What it limits |
| --- | ---: | --- |
| `MAX_EXPR_DEPTH` | 64 | The levels that the parser recurses |
| `MAX_SUBQUERY_DEPTH` | 16 | Subqueries inside each other |
| `MAX_EXPR_HEIGHT` | 128 | The height of an expression, which is how deep `Clone`, `Debug`, `drop` and the planner recurse |

- A nested expression takes one level, and so does a list of arguments, an `IN` list or a row value. A subquery takes two (`SUBQUERY_DEPTH_COST`), because it needs more stack.
- So parentheses and prefix operators nest 63 deep. Calls inside calls, and `IN` lists inside `IN` lists, nest 31 deep.
- Sixteen subqueries fit only if little else is nested. Those inside expressions take three levels each, which leaves 15 levels for the innermost expression.
- A chain such as `a + b + c` is as tall as it is long, so it has at most 127 operators. The same goes for a chain of `IN`, `IS`, `LIKE`, `BETWEEN`, `COLLATE` or quantified comparisons.
- Height is counted through subqueries, also those in `FROM`. The parser keeps the greatest height in a query in `tallest`, and passes it to each expression to update.
- The query of a `CREATE VIEW` or an `INSERT` is parsed with `parse_query` and takes no level. The expressions of the other statements use `parse_expr(&mut 0)`, because no query around them needs their height.
- `src/sql/tests/depth.rs` repeats the limits 127, 63 and 31 for the SQL layer. If you change a limit, change that test too. How that layer uses the stack is in `.claude/rules/sql.md`, "The stack".

### The margin in bytes

The limits are chosen so that a debug build handles the deepest inputs on half of 1 MiB. The stack test parses, copies and prints each of them on 1 MiB. It must also pass on 448 KiB, but `cargo test` does not try that. **Only a run by hand shows that the margin is gone.** On 384 KiB the test failed when that was last tried.

**On 448 KiB only about 7 KB are left**, of some 427 KB that such a thread can use (`docs/sql-dml-plan.md`, steps 3 and 4). For the tightest shapes, `docs/sql-quantified-plan.md` puts it at some 4 KB. The deepest input is 16 subqueries in `FROM` around 31 `CAST`s. A kilobyte more in a frame that lies under a query matters. Later changes were checked by running the test on 448 KiB and not by counting bytes, so the margin may be smaller now.

To measure it:

1. In the test, change `stack_size(1 << 20)` to `stack_size(448 << 10)`. Put it back afterwards.
2. Run the test 10 times, because a run near the edge can pass or fail. Windows rounds a stack up to a multiple of 64 KiB.
3. To get bytes, write a throwaway test. It fills 900 KiB of a 1 MiB stack with one byte, runs one input, and looks for the lowest address that changed.

### Keeping the frames small

In a debug build, each arm of a `match` and each `?` can add its own copy of a value to the frame.

- **In `parse_statement`, every arm is one call that returns the `Result`. The one `?` comes after the `match`.** Two arms with a `?` of their own once made the test overflow.
- `parse_create` hands each kind on with a plain `return`. Keep it, `parse_create_view` and `parse_insert` lean, because a query recurses below them.
- `parse_prefix` is on the stack once for each level. Give a new arm one call, and put the work in a function of its own.
- Add nothing to the Pratt loop. An operator that is not `expr op expr` goes through `keyword_operator_power` and `parse_keyword_operator`.
- Pass expressions as `Box<Expr>` and queries as `Box<Query>`. Where the parser recurses through a list, use a plain loop and not `parse_list`, which adds two frames.
- Make boxes with `self.boxes`, and empty them with `unbox`. The allocation is then used again for the next node.
- `parse_select` still returns its `Select` by value. Nobody has measured whether a box would make a subquery cheaper.
- Keep three types from growing: `Token` is 48 bytes, `Expr` is 96 and `TableRef` is 88. Tokens and table references are in frames at every level. With 8 bytes more in a token, or a schema that was not boxed, the test overflowed.

If a new form overflows in the parser, make it take another level with `descend`. If it overflows in `Clone` or `Debug`, lower `MAX_EXPR_HEIGHT` or write those traits without recursion.

## How to add to the grammar

Every change to what is accepted also changes `docs/sqlparse.md`.

- **A keyword:** add a line to `keywords!` in `lexer.rs`. Everything else is made from that list.
- **A binary operator:** add a token, a variant of `BinaryOp`, and a row in `infix_binding_power`.
- **A keyword operator:** add it to `keyword_operator_power` and `parse_keyword_operator`. It must call `node_height` itself.
- **A clause:** put its field in `Select` if each `SELECT` of a `UNION` has its own. Put it in `Query` if it belongs to the whole query. Pass `tallest` to its expressions.
- **A statement:** add a variant of `Statement`, a function of its own, and an arm in `parse_statement`. Add its rows to `render_statement` in the tests.
- **A place where a statement holds an expression:** add it to `SCHEMA_WRAPPERS` or `DATA_WRAPPERS` in the tests. The limits and the stack are then tested there. If the statement holds a query, add it to the stack test and to `limits_in_held_queries`.
- **A form that nests, or a variant of `ExprKind`:** add its deepest form to the stack test, and run that on 448 KiB.
- **A field of a token or a node:** run the stack test on 448 KiB, because the frames grow with it.
- **A binding power:** check it against a real SQLite, as below. The parser's own tests only repeat one reading of SQLite's table.

## Checks against SQLite

Each check was made once, against SQLite 3.50.4, and its script was not kept.

| What was compared | Result |
| --- | --- |
| The values of 6,000 expressions, with and without full parentheses, over 1,296 rows | 5,672 were the same, 314 were refused by the parser (all with `IS`), and 14 failed on both sides. None was grouped differently |
| Which of 1,989 statements with parameters, `UNION`, `ORDER BY` and `LIMIT` are accepted | 384 by both, 1,124 by neither, 481 by SQLite alone, and none by the parser alone. Each of the 481 was a `SELECT` without `FROM`, `LIMIT a, b`, `INTERSECT` or `EXCEPT` |
| The values of 15 expressions with `ISNULL` and `NOTNULL` | All the same, but only 8 of the groupings can be told apart by value |
| Literals and casts | `docs/sql-types-plan.md`, step 4 |
| Schema statements | `docs/sql-schema-plan.md`, step 4 |
| Quoted names | `docs/quoted-identifiers-plan.md`, step 4 |
| Data statements | `docs/sql-dml-plan.md`, step 5 |

A comparison of values cannot tell some groupings apart, such as `COLLATE` beside arithmetic and the unary minus. Those rest on SQLite's own table of precedence.

## Tests

This crate does not follow the test layout of `AGENTS.md`. The tests of the lexer are at the end of `lexer.rs`. `parse` has a doc test, which `docs/sqlparse.md` repeats. All others are in `sqlparse/tests/parse.rs` and use the public API only.

- Assert the shape of the tree, with `render`, `shape` or `render_statement`. It is not enough that the text parses.
- An error test checks both the message and the span. `assert_errors` expects the error at the last place where its text occurs. If the text occurs again later, use `assert_errors_at`.

## Where things are

- `lib.rs`: `parse`, the only entry point.
- `ast.rs`: the tree.
- `lexer.rs`: tokens and keywords, which are private to the crate.
- `parser.rs`: the limits, the binding powers, the statements and then the expressions.
- `span.rs` and `error.rs`: `Span` and `ParseError`.
