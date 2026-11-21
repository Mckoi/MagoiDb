# The SQL parser (`sqlparse`)

`sqlparse` is a workspace member crate (`sqlparse/`) that parses one statement of a simplified SQL dialect into an AST. It only parses. It does not plan or run queries, and nothing in `db` uses it yet. The query planner that would turn its AST into table reads is not built.

This page says what the parser accepts. How the AST represents it, and the rules for changing the parser, are in `.claude/rules/sqlparse.md` and the rustdoc in `sqlparse/src/ast.rs`.

## Calling it

`sqlparse::parse(&str) -> Result<ast::Statement, ParseError>` parses exactly one statement, which may end in `;`. Parsing stops at the first error. A `ParseError` holds a message and a `Span`, a half-open byte range into the source. The parser does not panic on bad input, and it does not overflow the stack: input nested too deep is rejected with a `ParseError` (see Depth limits in `.claude/rules/sqlparse.md`).

```rust
use sqlparse::ast::{SelectItem, Statement, TableRef};

match sqlparse::parse("SELECT * FROM users WHERE age >= 18")? {
    Statement::Query(query) => {
        let select = query.select;
        assert_eq!(select.projection, [SelectItem::Wildcard]);
        let [users] = select.from.as_slice() else { panic!("expected one table") };
        assert!(matches!(&users.table, TableRef::Table { name, .. } if name.name == "users"));
        assert!(users.joins.is_empty());
        assert!(select.selection.is_some());
    }
}
# Ok::<(), sqlparse::ParseError>(())
```

This is the doc test on `parse` in `sqlparse/src/lib.rs`.

## Statements

```
statement := query [";"]
query     := select (UNION [ALL] select)*
             [ORDER BY expr [ASC | DESC] ("," expr [ASC | DESC])*]
             [LIMIT expr [OFFSET expr]]
select    := SELECT [DISTINCT | ALL] item ("," item)*
             FROM from_item ("," from_item)*
             [WHERE expr]
             [GROUP BY expr ("," expr)*]
             [HAVING expr]
item      := "*" | ident "." "*" | expr [[AS] ident]
from_item := table join*
table     := ident [[AS] ident] | "(" query ")" [AS] ident
join      := ([INNER] | (LEFT | RIGHT | FULL) [OUTER]) JOIN table ON expr
           | CROSS JOIN table
```

The clauses must appear in that order. Every subquery is a `query`, so it may be a `UNION` and may have its own `ORDER BY` and `LIMIT`. `ORDER BY` and `LIMIT` come once, after the last `SELECT` of a `UNION`, and apply to the whole query. The `SELECT`s of a `UNION` cannot be parenthesised. `FROM` is required. A subquery in `FROM` or `JOIN` must have an alias. `HAVING` is accepted without `GROUP BY`, as in standard SQL, where all the rows then form one group. `OFFSET` can only follow `LIMIT`; SQLite's `LIMIT offset, count` form is not accepted.

Comments are skipped like whitespace, as in SQLite. `-- ...` runs to the end of the line. `/* ... */` runs to the next `*/`, or to the end of the input if it is never closed, and does not nest. So `a--b` is `a` followed by a comment; `a - -b` subtracts a negation.

## Expressions

Expressions are built from these operands:

- literals:
  - `NULL`, `TRUE`, `FALSE`
  - integers that fit in `i64`. There are no negative literals: `-5` is a negation of `5`. The one exception is `-9223372036854775808`, the smallest `i64`, whose digits alone are out of range; it is read as one literal, minus sign included.
  - decimals written as digits, a point and digits (`1.5`). There is no exponent form, and `.5` and `5.` are not accepted.
  - single-quoted strings (`''` escapes a quote)
- bind parameters: `?`, `?NNN` (1 to 32766), `:name`, `@name`, `$name`
- columns: `name` or `table.name`
- `CAST(expr AS type)`, where `type` is `INTEGER`, `REAL` or `TEXT`
- function calls: `name()`, `name([DISTINCT] expr, ...)` or `name(*)`. Any name is accepted; the parser has no list of known functions.
- parentheses, and scalar subqueries: `(query)`
- `EXISTS (query)`

and these operators. **Precedence follows SQLite**, loosest first:

| Operators | Notes |
|---|---|
| `OR` | |
| `AND` | |
| `NOT` | prefix |
| `=` `<>` `!=`, `IS [NOT] NULL / TRUE / FALSE`, postfix `ISNULL` and `NOTNULL`, `[NOT] IN (expr, ...)`, `[NOT] IN (query)`, `[NOT] LIKE pattern [ESCAPE expr]`, `[NOT] REGEXP pattern`, `[NOT] BETWEEN low AND high` | the `IN` list may be empty |
| `<` `<=` `>` `>=` | tighter than `=`, so `a = b < c` is `a = (b < c)` |
| `+` `-` | |
| `*` `/` | |
| `COLLATE name` | postfix |
| `-` | prefix |

Binary operators are left-associative. `AND` and `OR` chains have no length limit. Keywords are case-insensitive and identifiers keep the case they were written in.

## Reserved words

Every keyword is reserved, so none can be a table, column, alias or function name: `SELECT`, `FROM`, `WHERE`, `AND`, `OR`, `NOT`, `AS`, `JOIN`, `INNER`, `LEFT`, `RIGHT`, `FULL`, `OUTER`, `CROSS`, `ON`, `GROUP`, `ORDER`, `BY`, `ASC`, `DESC`, `EXISTS`, `IN`, `DISTINCT`, `NULL`, `TRUE`, `FALSE`, `CAST`, `IS`, `ISNULL`, `NOTNULL`, `HAVING`, `LIKE`, `REGEXP`, `ESCAPE`, `BETWEEN`, `COLLATE`, `LIMIT`, `UNION`, `ALL`. Bare aliases (`FROM users u`, `SELECT a b`) rely on this. It also means `LEFT(...)` and `RIGHT(...)` cannot be called as functions.

Some words are deliberately **not** reserved, because they are common column names and there are no quoted identifiers. They are identifiers that only have a meaning in one position, where no name can appear:
- the type names `INTEGER`, `REAL` and `TEXT`, after `AS` inside `CAST`;
- `OFFSET`, after the expression of a `LIMIT`.

## Not supported

Rejected with an error: `SELECT` without `FROM` (`SELECT 1`), `INTERSECT` and `EXCEPT`, `UNION DISTINCT`, `DISTINCT ON`, parenthesised joins, schema-qualified names, quoted identifiers, other type names in `CAST` (`INT`, `VARCHAR`, `INTEGER(10)`), exponent literals (`1e3`), `REGEXP ... ESCAPE`, a string as a collation name (`COLLATE 'nocase'`), `LIMIT a, b`, the two-word postfix test `a NOT NULL` (write `a NOTNULL` or `a IS NOT NULL`), nested block comments, and `IS [NOT]` followed by anything but `NULL`, `TRUE` or `FALSE` (`IS UNKNOWN`, `IS DISTINCT FROM`, `IS TRUE < b`). Note that `a = NULL` parses, but in SQL it never matches; `a IS NULL` is the test for null.

Not rejected: any SQL word that is not in the reserved list is an ordinary identifier. So `SELECT CURRENT_DATE FROM t` parses as a column called `CURRENT_DATE`. For the same reason an unsupported clause word after a table (`FROM t INTERSECT SELECT ...`) is taken as a table alias, and the error points at the token after it (here `SELECT`). A word must be reserved in `sqlparse/src/lexer.rs` before it is given a meaning.

Also not there: statements other than queries (`INSERT`, `UPDATE`, `DELETE`, `CREATE TABLE`), and more than one statement per call.
