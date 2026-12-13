# The SQL parser (`sqlparse`)

`sqlparse` is a workspace member crate (`sqlparse/`) that parses one statement of a simplified SQL dialect into an AST: a query, a data statement (`INSERT`, `UPDATE`, `DELETE`), one of seven statements that change a schema (`CREATE TABLE`, `DROP TABLE`, `ALTER TABLE`, `CREATE INDEX`, `DROP INDEX`, `CREATE VIEW`, `DROP VIEW`), or `COMMIT` or `ROLLBACK`. It only parses. It does not plan or run anything. The SQL layer, `magoidb::sql`, turns its AST into calls on the table model (`magoidb::model::tables`) for `CREATE TABLE`, `DROP TABLE`, the `ADD` and the `DROP` of `ALTER TABLE`, `CREATE INDEX` and `DROP INDEX`, runs a query (`SELECT [DISTINCT]` of `*`, `t.*` and expressions, `FROM` tables, system tables and subqueries joined by a comma, `CROSS JOIN`, `JOIN`, `LEFT JOIN` and `RIGHT JOIN`, an optional `WHERE`, `GROUP BY`, `HAVING`, `ORDER BY`, `LIMIT` and `OFFSET`, and compounds of them by `UNION` and `UNION ALL`), and runs `INSERT`, `UPDATE` and `DELETE` on one table through the model's batch calls, an `UPDATE` and a `DELETE` with the same tail, giving each expression a type and a value: calls of seventeen scalar functions and five aggregates, `LIKE` with `ESCAPE`, subqueries as a value, under `EXISTS`, after `IN` and in a quantified comparison among them, and row values (`(a, b) > (1, 2)`, `(a, b) IN (SELECT x, y ...)`) as an operand of a comparison, `BETWEEN`, `IN` and a quantified comparison, and an `UPDATE`'s assignment to several columns; it refuses every other statement, `FULL JOIN`, `REGEXP` and a subquery in a `LIMIT` or an `OFFSET` (`docs/client/sql.md`). What a value means, which the parser leaves open, is settled there: a BOOLEAN is not a number, `- -9223372036854775808` overflows, and how a bare `?` is numbered.

The dialect is its own. It keeps SQLite's operator precedence, and SQLite is the reference it is checked against, but SQLite's behaviour is not the target: where the dialect departs from it, the departure is a choice, listed under [Departures from SQLite](#departures-from-sqlite), and not a defect.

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
        assert!(matches!(&users.table, TableRef::Table { name, .. } if &*name.name.name == "users"));
        assert!(users.joins.is_empty());
        assert!(select.selection.is_some());
    }
    other => panic!("expected a query, got {other:?}"),
}

let Statement::DropTable(drop) = sqlparse::parse("DROP TABLE IF EXISTS users")? else {
    panic!("expected DROP TABLE");
};
assert!(drop.if_exists);
assert_eq!(&*drop.name.name.name, "users");
# Ok::<(), sqlparse::ParseError>(())
```

This is the doc test on `parse` in `sqlparse/src/lib.rs`. A name is an `Ident`, whose `name` is a `Box<str>`, hence the `&*`. A table's name is a `QualifiedName`, an optional schema and a name, hence `name.name.name`. `Statement::Query` holds a `Box<Query>`.

## Statements

```
statement := [EXPLAIN [ESTIMATE]] (query | insert | update | delete
              | create_table | drop_table | alter_table
              | create_index | drop_index
              | create_view | drop_view
              | COMMIT | ROLLBACK) [";"]
           | ANALYZE [qualified_name] [";"]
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
table     := qualified_name [[AS] ident] | "(" query ")" [AS] ident
join      := ([INNER] | (LEFT | RIGHT | FULL) [OUTER]) JOIN table ON expr
           | CROSS JOIN table
ident     := word | '"' (any character but '"' | '""')+ '"'
```

The clauses must appear in that order. Every subquery is a `query`, so it may be a `UNION` and may have its own `ORDER BY` and `LIMIT`. `ORDER BY` and `LIMIT` come once, after the last `SELECT` of a `UNION`, and apply to the whole query. The `SELECT`s of a `UNION` cannot be parenthesised. `FROM` is required. A subquery in `FROM` or `JOIN` must have an alias. A table there takes a schema qualifier (`FROM s.t x`, see [Schema qualifiers](#schema-qualifiers)). `HAVING` is accepted without `GROUP BY`, as in standard SQL, where all the rows then form one group. `OFFSET` can only follow `LIMIT`; SQLite's `LIMIT offset, count` form is not accepted.

A statement starts with `SELECT`, `INSERT`, `UPDATE`, `DELETE`, `CREATE`, `DROP`, `ALTER`, `COMMIT`, `ROLLBACK` or `ANALYZE`; anything else is `expected a statement, found ...`. The data statements and the schema statements are under the next two headings.

**`ANALYZE`** (`docs/sql-statistics-plan.md`, section 6) is `Statement::Analyze(Option<QualifiedName>)`: the table named, quoted or qualified or neither, or with no name `None`. Nothing follows the name (`ANALYZE t u` is ``expected end of input, found `u` ``), and a name that is not one is ``expected a table name``. `ANALYZE` is a contextual word, the word only as a statement's first token and written bare (`"analyze" t` is ``expected a statement``); everywhere else it is a name, `ANALYZE analyze` among it. **`EXPLAIN ANALYZE`** and **`EXPLAIN ESTIMATE ANALYZE`** are ``EXPLAIN ANALYZE` is not supported``, at the word `ANALYZE`, whatever follows it (a name, nothing, or a whole statement): the spelling is kept for a statement run with its counts.

**`EXPLAIN`** before any of them is `Statement::Explain { estimate, statement }`, which holds the statement it explains, boxed: the one statement that holds another. The statement inside is parsed as it is alone, its spans of the whole text. `EXPLAIN` is taken once: `EXPLAIN EXPLAIN SELECT ...` is ``expected a statement, found `EXPLAIN` ``, and SQLite's `EXPLAIN QUERY PLAN SELECT ...` is ``expected a statement, found `QUERY` ``. **`EXPLAIN ESTIMATE`** sets `estimate`: `ESTIMATE` is a contextual word right after `EXPLAIN` alone, written bare (`EXPLAIN "estimate" SELECT ...` is ``expected a statement, found `"estimate"` ``), taken once (`EXPLAIN ESTIMATE ESTIMATE ...` and `EXPLAIN ESTIMATE EXPLAIN ...` are ``expected a statement``), and a name everywhere else. What the SQL layer makes of it is the client guide's (`docs/client/sql.md`).

Comments are skipped like whitespace, as in SQLite. `-- ...` runs to the end of the line. `/* ... */` runs to the next `*/`, or to the end of the input if it is never closed, and does not nest. So `a--b` is `a` followed by a comment; `a - -b` subtracts a negation.

## Data statements

```
insert      := INSERT INTO qualified_name ["(" ident ("," ident)* ")"]
               ( VALUES row ("," row)* | query )
row         := "(" expr ("," expr)* ")"

update      := UPDATE qualified_name SET assignment ("," assignment)*
               [WHERE expr] [write_limit]
assignment  := ident "=" expr
             | "(" ident ("," ident)* ")" "=" expr

delete      := DELETE FROM qualified_name [WHERE expr] [write_limit]

write_limit := [ORDER BY expr [ASC | DESC] ("," expr [ASC | DESC])*]
               LIMIT expr [OFFSET expr]
```

- **Lists**: every list has at least one element and takes no trailing comma, so `VALUES ()`, `INSERT INTO t () ...` and `SET a = 1,` are errors.
- **`INTO` and `FROM` are required**: `INSERT t ...` and `DELETE t` are errors.
- **The table takes a schema qualifier and no alias**: `UPDATE t AS x` and `DELETE FROM t x` are errors. In an expression the table is named by its own name (`DELETE FROM s.t WHERE t.a = 1`).
- **`INSERT` has two sources**: `VALUES` with one row or more, or a query. The query is a whole `query`: it may be a `UNION` and have its own `ORDER BY` and `LIMIT`. After the table, `(` always starts a column list, so `INSERT INTO t (SELECT ...)` is an error.
- **`VALUES` belongs to `INSERT` alone.** It is not a query: a bare `VALUES (1)`, `VALUES (1) UNION ...`, `FROM (VALUES (1)) x` and `CREATE VIEW v AS VALUES (1)` are errors.
- **A column list holds names**, quoted or not: not `t.a` and not a string.
- **An assignment is `name = expr` or `(name, ...) = expr`**: one name, or a list of one name or more in parentheses, each with no qualifier, the token `=`, and a whole expression. So `SET a = b = c` sets `a` to the comparison `b = c`, and `SET a == 1` is an error (there is no `==`). `SET (a) = 1` is `SET a = 1`. After a list the parser asks for no particular value: `SET (a, b) = (1, 2)`, `SET (a, b) = (SELECT x, y ...)` and `SET (a, b) = 1` all parse, and what the columns are given, how many and of what kind, is the SQL layer's to check. `SET ()`, `SET (t.a, b)` and `SET (a, b,)` are errors.
- **There is no `DEFAULT`**: `INSERT INTO t DEFAULT VALUES`, `VALUES (DEFAULT)` and `SET a = DEFAULT` are errors.
- **A write (`UPDATE` or `DELETE`) takes a query's tail** after its `WHERE`: the same `ORDER BY` items, the same `LIMIT` and the same contextual `OFFSET`, each any expression (`LIMIT ?`).
  - **An `ORDER BY` needs a `LIMIT`**: alone it changes nothing a statement can see, so `DELETE FROM t ORDER BY a` is ``expected `LIMIT`, found end of input``.
  - **An `OFFSET` needs a `LIMIT`**, as in a query. A `LIMIT` needs no `ORDER BY`: then it names a number of rows, and which rows is the SQL layer's.
- **Nothing is checked across a statement**: a column named twice in a column list or a `SET`, rows of `VALUES` of different lengths, a row longer than the column list. The SQL layer checks each against the table.
- **What an expression may hold is not checked**: a column name in a row of `VALUES`, a subquery or a bind parameter anywhere. The depth limits hold in each as in a query, and a row of `VALUES` takes no level of them: a statement of any number of rows parses.
- **Left out**: `INSERT OR ...`, `REPLACE INTO`, `ON CONFLICT`, `RETURNING`, `UPDATE ... FROM`, `UPDATE OR ...`, `INDEXED BY`, `DELETE ... USING`, `TRUNCATE`.
- **The parser accepts more than the table model runs directly.** `tables` inserts a row a call with every column given, and updates and deletes by row id: the SQL layer finds the rows of a `WHERE`, orders them, skips and stops, and supplies the columns an `INSERT` leaves out (`docs/sql-dml-plan.md`, section 9).

## Schema statements

```
create_table   := CREATE TABLE [IF NOT EXISTS] qualified_name
                  "(" column_def ("," column_def)* ("," table_constraint)* ")"
column_def     := ident type column_constraint*
type           := INTEGER | REAL | TEXT | BLOB | BOOLEAN
column_constraint
               := [CONSTRAINT ident]
                  ( NOT NULL | PRIMARY KEY | UNIQUE | CHECK "(" expr ")"
                  | DEFAULT default | COLLATE ident | references )
default        := literal | "-" number | "(" expr ")"
table_constraint
               := [CONSTRAINT ident]
                  ( PRIMARY KEY "(" indexed_column ("," indexed_column)* ")"
                  | UNIQUE "(" indexed_column ("," indexed_column)* ")"
                  | CHECK "(" expr ")"
                  | FOREIGN KEY "(" ident ("," ident)* ")" references )
references     := REFERENCES qualified_name ["(" ident ("," ident)* ")"]
                  (ON (DELETE | UPDATE) action)*
action         := SET NULL | SET DEFAULT | CASCADE | RESTRICT | NO ACTION
indexed_column := ident [COLLATE ident] [ASC | DESC]

drop_table     := DROP TABLE [IF EXISTS] qualified_name
alter_table    := ALTER TABLE qualified_name
                  ( RENAME TO ident | RENAME [COLUMN] ident TO ident
                  | ADD [COLUMN] column_def | DROP [COLUMN] ident )
create_index   := CREATE [UNIQUE] INDEX [IF NOT EXISTS] qualified_name
                  ON qualified_name "(" indexed_column ("," indexed_column)* ")"
                  [WHERE expr]
drop_index     := DROP INDEX [IF EXISTS] qualified_name
create_view    := CREATE VIEW [IF NOT EXISTS] qualified_name
                  ["(" ident ("," ident)* ")"] AS query
drop_view      := DROP VIEW [IF EXISTS] qualified_name
qualified_name := [ident "."] ident
```

- **The parser accepts more than the table model can run.** `tables` has a call behind `CREATE TABLE` with columns of the five types, `NOT NULL`, `COLLATE`, `PRIMARY KEY` and `UNIQUE`; behind `DROP TABLE`; behind `CREATE INDEX` on a table that exists and `DROP INDEX`; and behind the `ADD` and the `DROP` of `ALTER TABLE` (`add_column`, which takes the value the column holds in the rows written before it, and `drop_column`). It has nothing behind `CHECK`, foreign keys, `DEFAULT` as a default, the two `RENAME`s of `ALTER TABLE`, an index's `WHERE`, `DESC`, a view or a schema qualifier, which the SQL layer refuses or supplies (`docs/sql-schema-plan.md`, section 10, written before `docs/schema-change-plan.md` built the calls for indexes and columns). The layer runs the `ADD` and the `DROP` of `ALTER TABLE` through those two calls, a `DEFAULT` on `ADD` the fill value (`docs/sql-alter-table-plan.md`), and refuses `CREATE TABLE`'s `DEFAULT` and the two `RENAME`s. Views are in the grammar and are not run yet. `DROP INDEX name` names no table: in `tables` an index's name is unique in the partition (`docs/sql-layer-plan.md`, section 7).
- **Lists**: every list has at least one element and takes no trailing comma, so `CREATE TABLE t ()` and a table of constraints alone are errors. The columns come first: a column after a table constraint is an error. Table constraints are separated by commas.
- **A column's type is required**: one of the five type names of `CAST`, bare, in any case. `a`, `a INT` and `a VARCHAR(10)` are errors.
- **Column constraints** come in any order and any number, each with an optional `CONSTRAINT name` before it, which must be followed by a constraint. `NOT NULL` is the two words: `NOTNULL` is the postfix operator, not a constraint. `PRIMARY KEY` on a column takes nothing after it.
- **`DEFAULT`** takes a literal (`NULL`, `TRUE`, `FALSE`, a number, a string or a blob), `-` and a number (`-5`, `-1.5`, `-9223372036854775808`), or an expression in parentheses. Not a bare expression: `DEFAULT 1 + 1`, `DEFAULT abs(1)`, `DEFAULT b` and `DEFAULT ?` are errors, and `DEFAULT (1 + 1)` is not. So in `a TEXT DEFAULT 'a' COLLATE nocase NOT NULL` the collation and `NOT NULL` are the column's, as in SQLite.
- **The parentheses of `CHECK (...)` and `DEFAULT (...)`** are the constraint's, so a subquery needs its own: `CHECK ((SELECT ...))`, as in SQLite. What a `CHECK`, a `DEFAULT (...)` or an index's `WHERE` may hold (a subquery, a bind parameter, a column of another table) is not checked, and the depth limits hold in them as in a query.
- **A foreign key** takes `ON DELETE` and `ON UPDATE` at most once each, in either order.
- **An indexed column** (of `CREATE INDEX`, `PRIMARY KEY (...)` and `UNIQUE (...)`) is a column name, not an expression. `ASC` is the default.
- **A schema qualifier** (`s.t`) stands on every table, view and index a statement names, the table after `ON` and after `REFERENCES` included, and not on the new name after `RENAME TO` (see [Schema qualifiers](#schema-qualifiers)).
- **A view** takes `IF NOT EXISTS`, an optional column list of names alone (no `COLLATE`, no `DESC`), and a query that starts with `SELECT`: `AS (SELECT ...)` is an error, and so are `CREATE OR REPLACE VIEW`, `CREATE TEMP VIEW` and `WITH CHECK OPTION`. The length of the column list is not checked against the query, nor what the query holds (a bind parameter parses). `DROP VIEW` names one view: no list and no `CASCADE`.
- **Nothing is checked across a statement**: two columns of one name, two primary keys, `NOT NULL` twice, a `COLLATE` on an INTEGER column, a constraint naming a column that is not there. The constraints of a column are kept as a list in source order.
- **`ALTER TABLE`** takes one of the four actions; not `ADD CONSTRAINT`, `ALTER COLUMN` or several actions at once.

## `COMMIT` and `ROLLBACK`

Each is the bare word, with an optional `;`: `COMMIT TRANSACTION`, `COMMIT WORK`, `END` and `ROLLBACK TO name` are errors. **No statement opens a transaction**: there is no `BEGIN` and no `START TRANSACTION`, and when one starts is the SQL layer's or a command line tool's. The parser accepts the two anywhere.

## Schema qualifiers

A qualified name is `name` or `schema.name`, either part quoted or not. It stands **wherever a statement names a table, a view or an index**:

- the table of `CREATE TABLE`, `DROP TABLE`, `ALTER TABLE`, `INSERT`, `UPDATE` and `DELETE`;
- the index of `CREATE INDEX` and `DROP INDEX`, and the view of `CREATE VIEW` and `DROP VIEW`;
- a table in `FROM` and `JOIN`, with its alias after it as after a name (`FROM s.t x`, `JOIN s.t AS x`);
- the table after `ON` in `CREATE INDEX` and after `REFERENCES`.

The parser keeps the schema as written and gives it no meaning: `tables` has no schemas, and what a qualifier names, or whether it is refused, is the SQL layer's. A name has at most two parts (`FROM a.b.c` is an error). `CREATE INDEX s1.i ON s2.t (a)` parses, with a qualifier on each; whether the two must agree is the SQL layer's.

Three names take no qualifier:

- **The new name after `RENAME TO`**, a new name in the table's own schema.
- **A column** of a column list, a `SET` or an index, which belongs to the statement's table.
- **The table before a column or a `*` in an expression.** `s.t.c` and `s.t.*` are errors. A table read as `FROM s.t` is named `t` in an expression, or by its alias, and two tables of one name from two schemas in one query are told apart by aliases.

## Identifiers

A name (of a table, a view, a column, an alias, a function, a collation, an index, a constraint or a schema) is written in one of two forms:

- **A word**: letters, digits and `_`, not starting with an ASCII digit, and not a reserved word. A letter or digit is an ASCII one or any character outside ASCII that Rust's `char::is_alphanumeric` accepts, but for the four Hangul fillers (U+115F, U+1160, U+3164, U+FFA0), which it takes though they are invisible. So `café`, `straße`, `表` and `größe_2` are words, and so are `٣` and `½`, which are names, never numbers.
- **A quoted identifier**: any text between double quotes, `"my table"`, with `""` for a quote inside (`"a""b"` is the name `a"b`). There is no other escape: a backslash is a backslash. Everything between the quotes is kept as written: spaces at the ends, a newline, a NUL, `--` and `/*` (which start no comment there), and any character. The one thing refused is the empty name, `""`: no table, column, index or collation can have it.

A quoted identifier is **always a name**. It is never a string (`a = "abc"` compares `a` with a column called `abc`), never a keyword (`"order"`, `"select"`, `"true"` and `"null"` are names, and `"left"(s, 1)` calls a function called `left`), and never a word of the grammar: `CAST(a AS "INTEGER")`, `LIMIT 1 "offset" 2` and `PRIMARY "key"` are errors, `LIMIT "offset"` is a limit read from a column called `offset`, and `CREATE TABLE "if" (...)` creates a table called `if`. A string is never a name either: `SELECT a 'x'` and `COLLATE 'nocase'` are errors.

**The parser folds no case and matches no names.** An unquoted name keeps the spelling it was written in, a quoted one holds the text between its quotes, and `Ident.quoted` says which it was, so the planner can treat `"Users"` and `Users` differently. Matching names against a schema is the planner's. Keywords are matched without regard to ASCII case, and only in words of ASCII alone: `ſelect`, with a long s, is a name.

Numbers and parameters follow the same rule for words, since they are read the same way: `12é` is one bad integer literal, and `:café` is a parameter. A parameter's name is never quoted: `:"a"` is an error.

## Expressions

Expressions are built from these operands:

- literals:
  - `NULL`, `TRUE`, `FALSE`. **BOOLEAN is a type of its own**: `TRUE` and `FALSE` are BOOLEAN values, not the integers 1 and 0, and `CAST(.. AS BOOLEAN)` gives a BOOLEAN. SQLite has no such type; there `TRUE` is 1.
  - integers that fit in `i64`. There are no negative literals: `-5` is a negation of `5`. The one exception is `-9223372036854775808`, the smallest `i64`, whose digits alone are out of range; it is read as one literal, minus sign included.
  - REALs: digits, a point and digits (`1.5`), optionally followed by an exponent, or digits followed by an exponent (`1e3`). An exponent is `e` or `E`, an optional sign and at least one digit (`1.5E-3`, `1e+2`). A number with an exponent is a REAL whatever its mantissa: `1e3` is 1000.0, not the integer 1000. A REAL is held as the nearest `f64`. One too small is zero (`1e-400` is 0.0, as a decimal with 400 zeros is); one too large is refused (`1e999` is out of range). `.5`, `5.` and `1.e3` are not accepted, and a sign belongs to the literal only inside the exponent: `-1e3` is a negation of `1e3`.
  - single-quoted strings (`''` escapes a quote)
  - blobs: `x'0aff'` or `X'0AFF'`, an even number of hex digits in either case, each pair a byte; `x''` is the empty blob. Only an `x` directly before the quote starts one (`x '01'` is the name `x` and a string). A blob ends at the first quote: `''` is no escape in one, so `x'01''02'` is the blob `01` followed by the string `'02'`, an error.
- bind parameters: `?`, `?NNN` (1 to 32766), `:name`, `@name`, `$name`
- columns: `name` or `table.name`, either part quoted or not (`"my table"."my col"`)
- `CAST(expr AS type)`, where `type` is `INTEGER`, `REAL`, `TEXT`, `BLOB` or `BOOLEAN`, in any case and never quoted. They are the five types of the table model.
- function calls: `name()`, `name([DISTINCT] expr, ...)` or `name(*)`. Any name is accepted, quoted or not; the parser has no list of known functions.
- parentheses, and scalar subqueries: `(query)`
- row values: `(expr, expr, ...)`, two expressions or more in parentheses (`ExprKind::Row`). `(expr)` is parentheses, not a row of one, and `()` and `(1,)` are ``expected an expression, found `)` ``. Parentheses around a row make no node, as around any expression. A row parses **wherever an expression stands**, as in SQLite: `SELECT (a, b)`, `(a, b) + 1` and `(a, b) = (1, 2, 3)` parse, and where a row may stand, and whether two rows compared are of one length, is the SQL layer's to check (it takes a row as an operand of a comparison, a `BETWEEN`, an `IN` and a quantified comparison, and as an element of an `IN` list whose operand is a row). So `(a, b) IN ((1, 2), (3, 4))` is an `IN` list of rows, `(a, b) IN (SELECT x, y ...)` an `IN` of a subquery, and `(a, b) = (SELECT x, y ...)` a comparison of a row and a scalar subquery. A row takes a level of the depth limit beside its elements', as an argument list does, so rows nested through their later elements (`(1, (1, (1, ...)))`) stop at 31; it is one taller than its tallest element.
- `EXISTS (query)`

and these operators. **Precedence follows SQLite**, loosest first:

| Operators | Notes |
|---|---|
| `OR` | |
| `AND` | |
| `NOT` | prefix |
| `=` `<>` `!=`, `IS [NOT] NULL / TRUE / FALSE`, postfix `ISNULL` and `NOTNULL`, `[NOT] IN (expr, ...)`, `[NOT] IN (query)`, `[NOT] LIKE pattern [ESCAPE expr]`, `[NOT] REGEXP pattern`, `[NOT] BETWEEN low AND high`, and `=` `<>` `!=` followed by `ANY`, `SOME` or `ALL` and `(query)` | the `IN` list may be empty |
| `<` `<=` `>` `>=`, and each followed by `ANY`, `SOME` or `ALL` and `(query)` | tighter than `=`, so `a = b < c` is `a = (b < c)` |
| `+` `-` | |
| `*` `/` | |
| `COLLATE name` | postfix; the name is an identifier, quoted or not |
| `-` | prefix |

**A quantified comparison**, `expr op ANY (query)`, `expr op SOME (query)` or `expr op ALL (query)`, is one of the six comparisons followed by a quantifier and a parenthesised query; `SOME` is another spelling of `ANY` and leaves no trace in the tree (`ExprKind::Quantified`, `Quantifier::Any`). It is built where the comparison would be, with the same left operand, so it has its comparison's precedence: `a + 1 > ALL (...)` is `(a + 1) > ALL (...)`, `a = b > ANY (...)` is `a = (b > ANY (...))`, `a = b = ANY (...)` is `(a = b) = ANY (...)`, and `NOT a = ANY (...)` is `NOT (a = ANY (...))`. Its subquery ends it, so an operator after it takes it whole, as after an `IN`: `a = ANY (...) < c` is `(a = ANY (...)) < c`. The quantifier stands on the right only, after a comparison only (`a + ALL (...)` and `a LIKE ANY (...)` are errors), and there is no `NOT` form. What follows the quantifier is `(`, then a query that starts with `SELECT`, then `)`: there is no list form (`a = ANY (1, 2)` is ``expected `SELECT`, found `1` ``; write `IN (1, 2)`), and no second pair of parentheses as `IN` takes (`a = ANY ((SELECT ...))` is an error too). An `=` of a `SET` is an assignment, not a comparison, so `SET a = ANY (SELECT ...)` is an error and `SET a = b = ANY (SELECT ...)` assigns the quantified comparison. A quantified comparison's subquery is a subquery like any other: it counts against the depth limits as an `IN`'s does.

Binary operators are left-associative. `AND` and `OR` chains have no length limit. What an operand may be combined with (a blob added to a number, a BOOLEAN compared with an integer) is not the parser's business: `x'01' + 1` parses, as `'a' + 1` does.

## Reserved words

Every keyword is reserved, so none can be written bare as a table, column, alias, function, index, constraint or collation name: `SELECT`, `FROM`, `WHERE`, `AND`, `OR`, `NOT`, `AS`, `JOIN`, `INNER`, `LEFT`, `RIGHT`, `FULL`, `OUTER`, `CROSS`, `ON`, `GROUP`, `ORDER`, `BY`, `ASC`, `DESC`, `EXISTS`, `IN`, `DISTINCT`, `NULL`, `TRUE`, `FALSE`, `CAST`, `IS`, `ISNULL`, `NOTNULL`, `HAVING`, `LIKE`, `REGEXP`, `ESCAPE`, `BETWEEN`, `COLLATE`, `LIMIT`, `UNION`, `ALL`, and for the schema statements `CREATE`, `TABLE`, `INDEX`, `DROP`, `ALTER`, `ADD`, `PRIMARY`, `UNIQUE`, `CHECK`, `FOREIGN`, `REFERENCES`, `CONSTRAINT`, `DEFAULT`, `TO`, `SET`, `DELETE`, `UPDATE`, and for the data statements and the ends of a transaction `INSERT`, `INTO`, `VALUES`, `COMMIT`, `ROLLBACK`. Bare aliases (`FROM users u`, `SELECT a b`) rely on this, and so does the list of `CREATE TABLE`, where a keyword starts a table constraint and a name starts a column. Quoting is the way to use one as a name: `"order"`, `"left"(name, 1)`, `"default"`. SQLite reserves each of the schema words too, and `INSERT`, `INTO`, `VALUES` and `COMMIT`; it lets `ROLLBACK` be a name. So `SELECT values FROM t` is an error here, and the column is written `"values"`.

Some words are deliberately **not** reserved, because they are common names. They are identifiers that have a meaning in one position only, and only when written bare; quoted, they are names like any other, and everywhere else they are names:
- the type names `INTEGER`, `REAL`, `TEXT`, `BLOB` and `BOOLEAN`, after `AS` inside `CAST` and as a column's type;
- `OFFSET`, after the expression of a `LIMIT`;
- `KEY`, after `PRIMARY` and `FOREIGN`;
- `IF`, after `CREATE TABLE`, `CREATE [UNIQUE] INDEX`, `CREATE VIEW`, `DROP TABLE`, `DROP INDEX` and `DROP VIEW`;
- `VIEW`, after `CREATE` and after `DROP`;
- `RENAME`, after the table of `ALTER TABLE`, and `COLUMN`, after its `ADD`, `DROP` and `RENAME`;
- `NO`, `ACTION`, `CASCADE` and `RESTRICT`, after `ON DELETE` and `ON UPDATE`;
- `EXPLAIN`, as a statement's first word. Anywhere else it is a name: `SELECT explain FROM explain` parses, as in SQLite, and `"explain" SELECT ...` is ``expected a statement, found `"explain"` ``;
- `ESTIMATE`, right after `EXPLAIN`. Anywhere else it is a name: `SELECT estimate FROM estimate` parses, and so does `EXPLAIN ESTIMATE SELECT estimate FROM estimate`;
- `ANALYZE`, as a statement's first word. Anywhere else it is a name: `SELECT analyze FROM analyze` parses, and so does `ANALYZE analyze`;
- `ANY` and `SOME`, directly after one of the six comparisons and directly before `(`, where they are the quantifier of a quantified comparison (`ALL` is reserved). So `SELECT any FROM some WHERE any = 1`, `x = any`, `x = some.c` and `x = "any"(1)` take them as names, and so does a call `any(1)` anywhere but after a comparison; `x = any(1)` is an error, ``expected `SELECT`, found `1` ``.

No name can stand after `CREATE` or `DROP`, so a bare `VIEW` there is always the word, and `CREATE "view" v ...` is an error. Where a name could stand too (`IF`, `COLUMN`, `ANY` and `SOME` before `(`), the bare word is always the word: `CREATE TABLE if (a INTEGER)`, `DROP TABLE if`, `CREATE VIEW if AS ...` and `DROP VIEW if` are errors, and `ALTER TABLE t ADD column INTEGER` adds a column called `INTEGER` with no type, an error. SQLite reads them the same way; it refuses the `if` ones too, and takes the `ALTER TABLE`, since it needs no type. After `IF NOT EXISTS` or `IF EXISTS` a name is looked for, so `DROP TABLE IF EXISTS if` drops a table called `if`.

## Departures from SQLite

Chosen, not found by accident. The one-off checks against SQLite 3.50.4 recorded in `.claude/rules/sqlparse.md` found no others beyond those listed under "Not supported" and the reserved words, whose lists differ in both directions: of the words checked, SQLite reserves `AUTOINCREMENT`, `DEFERRABLE`, `NOTHING`, `RETURNING`, `TRANSACTION` and `USING`, which are names here (and it refuses `INDEXED` as a bare alias), and lets `ASC`, `BY`, `DESC`, `FULL`, `LEFT`, `ROLLBACK` and `TRUE` be names, which are reserved here. `MATCH` is an operator in SQLite and a name here, and so is `CURRENT_TIMESTAMP`, a keyword in SQLite.

| SQLite | This dialect |
| --- | --- |
| No BOOLEAN type: `TRUE` is 1, and `CAST(5 AS BOOLEAN)` is 5 | BOOLEAN is a type of its own |
| Any words are a type in `CAST`, quoted or not (`CAST(a AS VARCHAR)`, `CAST(a AS "x")`) | The five type names, unquoted |
| `.5`, `5.` and `1.e3` are REALs | Errors |
| A literal too large is an infinity (`1e999`) | An error |
| Digit separators: `1_000` is 1000, `1e3_0` is 1e30 | Errors |
| A double-quoted word is a string when no column has its name | Always a name |
| `` `a` `` and `[a]` are quoted identifiers | Errors |
| `""` is a name | An error |
| A string can stand as an alias, a table name, a collation name or a constraint name (`SELECT x'01''02'`, `SELECT a 'x'`, `DROP TABLE 't'`, `CONSTRAINT 'c'`) | An error |
| Every character from U+0080 up is part of a name, a no-break space and `€` included | Letters and digits only; a no-break space is whitespace |
| A byte order mark at the start is skipped | An error |
| Names match without regard to ASCII case, quoted or not | The parser matches no names |
| An integer literal too large for 64 bits is a REAL (`9223372036854775808`) | An error, but for `-9223372036854775808` |
| `ON CONFLICT` on a constraint | An error |
| A column with any type words or none (`a`, `a VARCHAR(10)`, `a INTEGER KEY`) | One of the five type names |
| An expression as an indexed column in `CREATE INDEX` (`(a + 1)`, `(lower(b))`). In `PRIMARY KEY (...)` and `UNIQUE (...)` SQLite's parser takes one too and refuses it afterwards, unless it is a column in parentheses or a string (`((a))`, `('a')`) | A column name |
| `NULLS FIRST` and `NULLS LAST` on an indexed column, parsed and then refused | Errors |
| `DEFAULT +5`, `DEFAULT b`, `DEFAULT CURRENT_TIMESTAMP`, and `-` before a string, a blob or `NULL` (`DEFAULT -'a'`) | Errors: a literal, `-` and a number, or parentheses |
| Table constraints with no commas between them | Commas required |
| `CONSTRAINT name` with no constraint after it | An error |
| A second `ON DELETE` or `ON UPDATE`, which replaces the first; `ON INSERT` | Errors |
| A bare `NULL` column constraint; `PRIMARY KEY ASC`, `DESC` and `AUTOINCREMENT` on a column, and `AUTOINCREMENT` in `PRIMARY KEY (...)` | Errors |
| `MATCH name` on a foreign key; `[NOT] DEFERRABLE` on a foreign key or as a column constraint of its own | Errors |
| `CREATE TEMP TABLE`, `CREATE TABLE ... AS SELECT`, `WITHOUT ROWID`, `STRICT`, generated columns | Errors |
| `VALUES` is a select: alone, in a `UNION`, in `FROM`, as a view's query | Only after `INSERT INTO t [(...)]` |
| `INSERT OR REPLACE`, `REPLACE INTO`, `ON CONFLICT ...`, `RETURNING` | Errors |
| `INSERT INTO t DEFAULT VALUES` | An error |
| `AS alias` on the table of `INSERT`, `UPDATE` and `DELETE` | An error |
| A string as a column of an `INSERT`'s list, a `SET` or a view's list | An error, as a string is nowhere a name |
| `UPDATE ... FROM`, `UPDATE OR IGNORE`, `INDEXED BY` | Errors |
| `==` for `=` (`SET a == 1`, `WHERE a == 1`) | An error: there is no `==` |
| `ORDER BY`, `LIMIT` and `OFFSET` on `UPDATE` and `DELETE` only in some builds | Always there, and an `ORDER BY` needs a `LIMIT` |
| `COMMIT TRANSACTION`, `END`, `ROLLBACK TRANSACTION`, `ROLLBACK TO name`, `BEGIN`, `SAVEPOINT` | Errors |
| `ROLLBACK` is a name | Reserved |
| `CREATE TEMP VIEW` | An error |
| `COLLATE` or `ASC`/`DESC` on a column of a view's list, parsed and then refused | Errors |
| Rows of `VALUES` of different lengths, and a row longer than the column list, refused after parsing | Parsed; the SQL layer refuses them |
| A qualifier on the table after `ON` in `CREATE INDEX` and after `REFERENCES`, refused | Accepted |
| A column as `s.t.c` | An error; `s.t.*` is an error in both |
| `(a, b) IS (1, 2)`: `IS` between two rows, never NULL | An error: `IS` takes `NULL`, `TRUE` or `FALSE` alone |
| `(a, b) IN (VALUES (1, 2), (3, 4))` | An error, `VALUES` being no query here; `(a, b) IN ((1, 2), (3, 4))` runs in both |
| A row subquery of more than one row (`(a, b) = (SELECT x, y ...)`) gives its first | The SQL layer's `Evaluation` error, `a subquery of more than one row where a row value stands`, when a row reaches it |
| Two subqueries of several columns compared (`(SELECT a, b ...) = (SELECT x, y ...)`), and one as the operand of an `IN` | Parsed; the SQL layer refuses them: one side is written as a row |
| `SET (a, a) = (1, 2)` assigns the last | Parsed; the SQL layer refuses it, `DuplicateColumn` |
| An `IN` list of rows evaluates every element | Evaluated as far as it decides: each row until a pair is FALSE, and no row after the first that is equal |
| `EXPLAIN` gives the statement's bytecode, in eight columns, and `EXPLAIN QUERY PLAN` its plan, in four (`id`, `parent`, `notused`, `detail`) | `EXPLAIN` alone, whose plan the SQL layer gives as one TEXT column, a row a line; `EXPLAIN QUERY PLAN` is an error |
| `ANALYZE` takes a table's name, an index's or a schema's (`ANALYZE t_a`, `ANALYZE main`, `ANALYZE main.t`), or none; `EXPLAIN ANALYZE t` explains it, as bytecode | A table's name, qualified or not, or none: what the name is, the SQL layer finds; `EXPLAIN ANALYZE` is an error, whatever follows |
| No quantified comparison: `x = ANY (SELECT ...)` and `x > ALL (SELECT ...)` are syntax errors, and `x = any(1)` is a call of a function named `any` (which SQLite has none of) | `ANY`, `SOME` and `ALL` after a comparison take a subquery (`x = any(1)` is an error); the SQL standard's meaning, as PostgreSQL has it |
| `KEY`, `COLUMN`, `IF` and the like are names anywhere a name fits and reading them as the word fails | The same words, by position: each is the word wherever the grammar looks for it. The results agree wherever the check ran them, but where a departure above decides: `ALTER TABLE t ADD column INTEGER` (a column with no type) and `(a INTEGER, constraint INTEGER)` (`CONSTRAINT name` with nothing after it) |

## Not supported

Rejected with an error: `SELECT` without `FROM` (`SELECT 1`), `INTERSECT` and `EXCEPT`, `UNION DISTINCT`, `DISTINCT ON`, parenthesised joins, a schema on a column's table (`s.t.c`, `s.t.*`), names of three parts (`"a"."b"."c"` as a table), the `||` operator, other quoting forms (`` `a` ``, `[a]`), the empty quoted name `""`, other type names in `CAST` (`INT`, `VARCHAR`, `INTEGER(10)`, `BOOL`), hex integers (`0x1F`), digit separators (`1_000`), `.5` and `5.`, a REAL too large for an `f64` (`1e999`), `REGEXP ... ESCAPE`, a string as a collation name (`COLLATE 'nocase'`), `LIMIT a, b`, the two-word postfix test `a NOT NULL` (write `a NOTNULL` or `a IS NOT NULL`), nested block comments, and `IS [NOT]` followed by anything but `NULL`, `TRUE` or `FALSE` (`IS UNKNOWN`, `IS DISTINCT FROM`, `IS TRUE < b`). Note that `a = NULL` parses, but in SQL it never matches; `a IS NULL` is the test for null.

A bad blob literal is one of three errors, each pointing at the literal and none repeating it: `blob literal has a character that is not a hex digit` (`x'0g'`, `x'01 02'`), `blob literal has an odd number of hex digits` (`x'abc'`), and `unterminated blob literal` (`x'01`, running to the end of the input). A bad quoted identifier is `unterminated quoted identifier` or `quoted identifier is empty`.

Characters outside ASCII that are neither letters nor digits nor whitespace are refused outside quotes and strings: symbols (`€`, `a·b`), and some marks and joiners that are not letters by Rust's test, so a word holding one must be quoted: a combining accent (U+0301, as in `café` written decomposed), the virama of the Indic scripts (U+094D), and the zero-width joiner and non-joiner (U+200D, U+200C) of Persian and others. So are the Hangul fillers, and a byte order mark at the start of a statement; a caller removes the mark.

Not rejected: any SQL word that is not in the reserved list is an ordinary identifier. So `SELECT CURRENT_DATE FROM t` parses as a column called `CURRENT_DATE`, and `SELECT a match FROM t` as the column `a` with the alias `match` (in SQLite `MATCH` is an operator). For the same reason an unsupported clause word after a table (`FROM t INTERSECT SELECT ...`) is taken as a table alias, and the error points at the token after it (here `SELECT`). The words of what the statements leave out (`CONFLICT`, `AUTOINCREMENT`, `TEMP`, `MATCH`, `DEFERRABLE`, `BEGIN`, `END`, `TRANSACTION`, `REPLACE`, `RETURNING`, `SAVEPOINT` and the rest) have no meaning and are names. A word has a meaning only where it is reserved in `sqlparse/src/lexer.rs` or, as a contextual word, in its one position.

Also not there: any statement but those above (`BEGIN`, savepoints, `TRUNCATE`, triggers, `CREATE SCHEMA`), `VALUES` as a query, a conflict rule or `RETURNING` on a data statement, a join in a write (`UPDATE ... FROM`, `DELETE ... USING`), and more than one statement per call.
