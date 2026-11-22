# The SQL parser (`sqlparse`)

`sqlparse` is a workspace member crate (`sqlparse/`) that parses one statement of a simplified SQL dialect into an AST: a query, or one of five statements that change a schema (`CREATE TABLE`, `DROP TABLE`, `ALTER TABLE`, `CREATE INDEX`, `DROP INDEX`). It only parses. It does not plan or run anything, and nothing in `db` uses it yet. The SQL layer that would turn its AST into calls on the table model (`db::model::tables`) is not built.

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
        assert!(matches!(&users.table, TableRef::Table { name, .. } if &*name.name == "users"));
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

This is the doc test on `parse` in `sqlparse/src/lib.rs`. A name is an `Ident`, whose `name` is a `Box<str>`, hence the `&*`. `Statement::Query` holds a `Box<Query>`.

## Statements

```
statement := (query | create_table | drop_table | alter_table
              | create_index | drop_index) [";"]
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
ident     := word | '"' (any character but '"' | '""')+ '"'
```

The clauses must appear in that order. Every subquery is a `query`, so it may be a `UNION` and may have its own `ORDER BY` and `LIMIT`. `ORDER BY` and `LIMIT` come once, after the last `SELECT` of a `UNION`, and apply to the whole query. The `SELECT`s of a `UNION` cannot be parenthesised. `FROM` is required. A subquery in `FROM` or `JOIN` must have an alias. `HAVING` is accepted without `GROUP BY`, as in standard SQL, where all the rows then form one group. `OFFSET` can only follow `LIMIT`; SQLite's `LIMIT offset, count` form is not accepted.

A statement starts with `SELECT`, `CREATE`, `DROP` or `ALTER`. The schema statements are under the next heading.

Comments are skipped like whitespace, as in SQLite. `-- ...` runs to the end of the line. `/* ... */` runs to the next `*/`, or to the end of the input if it is never closed, and does not nest. So `a--b` is `a` followed by a comment; `a - -b` subtracts a negation.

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
references     := REFERENCES ident ["(" ident ("," ident)* ")"]
                  (ON (DELETE | UPDATE) action)*
action         := SET NULL | SET DEFAULT | CASCADE | RESTRICT | NO ACTION
indexed_column := ident [COLLATE ident] [ASC | DESC]

drop_table     := DROP TABLE [IF EXISTS] qualified_name
alter_table    := ALTER TABLE qualified_name
                  ( RENAME TO ident | RENAME [COLUMN] ident TO ident
                  | ADD [COLUMN] column_def | DROP [COLUMN] ident )
create_index   := CREATE [UNIQUE] INDEX [IF NOT EXISTS] qualified_name
                  ON ident "(" indexed_column ("," indexed_column)* ")"
                  [WHERE expr]
drop_index     := DROP INDEX [IF EXISTS] qualified_name
qualified_name := [ident "."] ident
```

- **The parser accepts more than the table model can run.** `tables` has a call behind `CREATE TABLE` with columns of the five types, `NOT NULL`, `COLLATE`, `PRIMARY KEY` and `UNIQUE`, and behind `DROP TABLE`. It has nothing behind `CHECK`, foreign keys, `DEFAULT`, `CREATE INDEX` on a table that exists, `DROP INDEX`, `ALTER TABLE`, an index's `WHERE`, `DESC` or a schema qualifier, which the SQL layer will have to refuse or supply (`docs/sql-schema-plan.md`, section 10). `DROP INDEX name` names no table, and in `tables` an index's name is unique only in its table.
- **Lists**: every list has at least one element and takes no trailing comma, so `CREATE TABLE t ()` and a table of constraints alone are errors. The columns come first: a column after a table constraint is an error. Table constraints are separated by commas.
- **A column's type is required**: one of the five type names of `CAST`, bare, in any case. `a`, `a INT` and `a VARCHAR(10)` are errors.
- **Column constraints** come in any order and any number, each with an optional `CONSTRAINT name` before it, which must be followed by a constraint. `NOT NULL` is the two words: `NOTNULL` is the postfix operator, not a constraint. `PRIMARY KEY` on a column takes nothing after it.
- **`DEFAULT`** takes a literal (`NULL`, `TRUE`, `FALSE`, a number, a string or a blob), `-` and a number (`-5`, `-1.5`, `-9223372036854775808`), or an expression in parentheses. Not a bare expression: `DEFAULT 1 + 1`, `DEFAULT abs(1)`, `DEFAULT b` and `DEFAULT ?` are errors, and `DEFAULT (1 + 1)` is not. So in `a TEXT DEFAULT 'a' COLLATE nocase NOT NULL` the collation and `NOT NULL` are the column's, as in SQLite.
- **The parentheses of `CHECK (...)` and `DEFAULT (...)`** are the constraint's, so a subquery needs its own: `CHECK ((SELECT ...))`, as in SQLite. What a `CHECK`, a `DEFAULT (...)` or an index's `WHERE` may hold (a subquery, a bind parameter, a column of another table) is not checked, and the depth limits hold in them as in a query.
- **A foreign key** takes `ON DELETE` and `ON UPDATE` at most once each, in either order.
- **An indexed column** (of `CREATE INDEX`, `PRIMARY KEY (...)` and `UNIQUE (...)`) is a column name, not an expression. `ASC` is the default.
- **A schema qualifier** (`s.t`) is accepted on the table of `CREATE TABLE`, `DROP TABLE` and `ALTER TABLE` and on the index of `CREATE INDEX` and `DROP INDEX`, and kept as written with no meaning. Not on the table after `ON` or `REFERENCES`, nor on the new name after `RENAME TO`, nor anywhere in a query.
- **Nothing is checked across a statement**: two columns of one name, two primary keys, `NOT NULL` twice, a `COLLATE` on an INTEGER column, a constraint naming a column that is not there. The constraints of a column are kept as a list in source order.
- **`ALTER TABLE`** takes one of the four actions; not `ADD CONSTRAINT`, `ALTER COLUMN` or several actions at once.

## Identifiers

A name (of a table, a column, an alias, a function, a collation, an index, a constraint or a schema) is written in one of two forms:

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
| `COLLATE name` | postfix; the name is an identifier, quoted or not |
| `-` | prefix |

Binary operators are left-associative. `AND` and `OR` chains have no length limit. What an operand may be combined with (a blob added to a number, a BOOLEAN compared with an integer) is not the parser's business: `x'01' + 1` parses, as `'a' + 1` does.

## Reserved words

Every keyword is reserved, so none can be written bare as a table, column, alias, function, index, constraint or collation name: `SELECT`, `FROM`, `WHERE`, `AND`, `OR`, `NOT`, `AS`, `JOIN`, `INNER`, `LEFT`, `RIGHT`, `FULL`, `OUTER`, `CROSS`, `ON`, `GROUP`, `ORDER`, `BY`, `ASC`, `DESC`, `EXISTS`, `IN`, `DISTINCT`, `NULL`, `TRUE`, `FALSE`, `CAST`, `IS`, `ISNULL`, `NOTNULL`, `HAVING`, `LIKE`, `REGEXP`, `ESCAPE`, `BETWEEN`, `COLLATE`, `LIMIT`, `UNION`, `ALL`, and for the schema statements `CREATE`, `TABLE`, `INDEX`, `DROP`, `ALTER`, `ADD`, `PRIMARY`, `UNIQUE`, `CHECK`, `FOREIGN`, `REFERENCES`, `CONSTRAINT`, `DEFAULT`, `TO`, `SET`, `DELETE`, `UPDATE`. Bare aliases (`FROM users u`, `SELECT a b`) rely on this, and so does the list of `CREATE TABLE`, where a keyword starts a table constraint and a name starts a column. Quoting is the way to use one as a name: `"order"`, `"left"(name, 1)`, `"default"`. SQLite reserves each of the schema words too. `SET`, `DELETE` and `UPDATE` are used only in a foreign key's `ON DELETE SET NULL` and the like, and are reserved already for the `UPDATE` and `DELETE` statements to come.

Some words are deliberately **not** reserved, because they are common names. They are identifiers that have a meaning in one position only, and only when written bare; quoted, they are names like any other, and everywhere else they are names:
- the type names `INTEGER`, `REAL`, `TEXT`, `BLOB` and `BOOLEAN`, after `AS` inside `CAST` and as a column's type;
- `OFFSET`, after the expression of a `LIMIT`;
- `KEY`, after `PRIMARY` and `FOREIGN`;
- `IF`, after `CREATE TABLE`, `CREATE [UNIQUE] INDEX`, `DROP TABLE` and `DROP INDEX`;
- `RENAME`, after the table of `ALTER TABLE`, and `COLUMN`, after its `ADD`, `DROP` and `RENAME`;
- `NO`, `ACTION`, `CASCADE` and `RESTRICT`, after `ON DELETE` and `ON UPDATE`.

Where a name could stand too (`IF`, `COLUMN`), the bare word is always the word: `CREATE TABLE if (a INTEGER)` and `DROP TABLE if` are errors, and `ALTER TABLE t ADD column INTEGER` adds a column called `INTEGER` with no type, an error. SQLite reads all three the same way; it refuses the first two too, and takes the third, since it needs no type. After `IF NOT EXISTS` or `IF EXISTS` a name is looked for, so `DROP TABLE IF EXISTS if` drops a table called `if`.

## Departures from SQLite

Chosen, not found by accident. The one-off checks against SQLite 3.50.4 recorded in `.claude/rules/sqlparse.md` found no others beyond those listed under "Not supported" and the reserved words, whose lists differ in both directions: of the words checked, SQLite reserves `AUTOINCREMENT`, `DEFERRABLE`, `INSERT`, `INTO`, `USING` and `VALUES`, which are names here, and lets `ASC`, `BY`, `DESC`, `FULL`, `LEFT` and `TRUE` be names, which are reserved here. `MATCH` is an operator in SQLite and a name here, and so is `CURRENT_TIMESTAMP`, a keyword in SQLite.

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
| `KEY`, `COLUMN`, `IF` and the like are names anywhere a name fits and reading them as the word fails | The same words, by position: each is the word wherever the grammar looks for it. The results agree wherever the check ran them, but where a departure above decides: `ALTER TABLE t ADD column INTEGER` (a column with no type) and `(a INTEGER, constraint INTEGER)` (`CONSTRAINT name` with nothing after it) |

## Not supported

Rejected with an error: `SELECT` without `FROM` (`SELECT 1`), `INTERSECT` and `EXCEPT`, `UNION DISTINCT`, `DISTINCT ON`, parenthesised joins, schema-qualified names (`"a"."b"."c"`), other quoting forms (`` `a` ``, `[a]`), the empty quoted name `""`, other type names in `CAST` (`INT`, `VARCHAR`, `INTEGER(10)`, `BOOL`), hex integers (`0x1F`), digit separators (`1_000`), `.5` and `5.`, a REAL too large for an `f64` (`1e999`), `REGEXP ... ESCAPE`, a string as a collation name (`COLLATE 'nocase'`), `LIMIT a, b`, the two-word postfix test `a NOT NULL` (write `a NOTNULL` or `a IS NOT NULL`), nested block comments, and `IS [NOT]` followed by anything but `NULL`, `TRUE` or `FALSE` (`IS UNKNOWN`, `IS DISTINCT FROM`, `IS TRUE < b`). Note that `a = NULL` parses, but in SQL it never matches; `a IS NULL` is the test for null.

A bad blob literal is one of three errors, each pointing at the literal and none repeating it: `blob literal has a character that is not a hex digit` (`x'0g'`, `x'01 02'`), `blob literal has an odd number of hex digits` (`x'abc'`), and `unterminated blob literal` (`x'01`, running to the end of the input). A bad quoted identifier is `unterminated quoted identifier` or `quoted identifier is empty`.

Characters outside ASCII that are neither letters nor digits nor whitespace are refused outside quotes and strings: symbols (`€`, `a·b`), and some marks and joiners that are not letters by Rust's test, so a word holding one must be quoted: a combining accent (U+0301, as in `café` written decomposed), the virama of the Indic scripts (U+094D), and the zero-width joiner and non-joiner (U+200D, U+200C) of Persian and others. So are the Hangul fillers, and a byte order mark at the start of a statement; a caller removes the mark.

Not rejected: any SQL word that is not in the reserved list is an ordinary identifier. So `SELECT CURRENT_DATE FROM t` parses as a column called `CURRENT_DATE`, and `SELECT a match FROM t` as the column `a` with the alias `match` (in SQLite `MATCH` is an operator). For the same reason an unsupported clause word after a table (`FROM t INTERSECT SELECT ...`) is taken as a table alias, and the error points at the token after it (here `SELECT`). The words of what the schema statements leave out (`CONFLICT`, `AUTOINCREMENT`, `TEMP`, `MATCH`, `DEFERRABLE` and the rest) have no meaning and are names. A word has a meaning only where it is reserved in `sqlparse/src/lexer.rs` or, as a contextual word, in its one position.

Also not there: statements other than queries and the five schema statements (`INSERT`, `UPDATE`, `DELETE`, views, triggers), schema-qualified names in a query, and more than one statement per call.
