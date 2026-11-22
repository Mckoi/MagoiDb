# Schema statements in the SQL parser: design plan

This is a plan for adding the statements that change a schema to the SQL parser
(`sqlparse/`): `CREATE TABLE`, `DROP TABLE`, `ALTER TABLE`, `CREATE INDEX` and
`DROP INDEX`. Today the parser has one statement, a query.

It changes nothing in `db`: `sqlparse` still names nothing there and has no
dependencies, and nothing under `src/` changes. The SQL layer that would run these
statements against the table model (`db::model::tables`) is not built, and this plan
does not build it.

```text
[SQL layer, not built] -> [tables]
          |
          +-------------> [sqlparse]   (this plan)
```

**Status:** built on 22 November 2026, all four steps, not committed. Written the same
day, against `930e9c8`, and every assumption was confirmed before the build. Section 14
says what I read, what I ran and what I did not check before it; the
[Implementation notes](#implementation-notes) give each step's report, where the code
departs from the plan, and the check against SQLite.

What came from you (22 November 2026):

- The five statements and their outline, as you wrote them.
- **No conflict clause** (`ON CONFLICT ...`) on any constraint **(decided)**.
- My recommendations on the open questions **(decided)**: the words SQLite reserves
  are reserved here; a column's type is one of the five type names; a schema
  qualifier is accepted in these statements only; the parser accepts `CHECK`,
  `FOREIGN KEY`, `DEFAULT` and a partial index's `WHERE` though `tables` cannot run
  them; an indexed column is a column name with an optional `COLLATE` and `ASC` or
  `DESC`; `DEFAULT` takes a literal, a signed number or a parenthesised expression.

Everything else was mine, and what you would want to decide was listed as eleven
assumptions, which you confirmed, all of them **(confirmed)**. They are kept under
[Assumptions, all confirmed](#assumptions-all-confirmed): first the two things you
left open and I had not recommended on (the forms of `ALTER TABLE`, and the tail of a
foreign key), then the choices I made in filling the grammar in. The names of the AST
types are mine.

In short:

1. **Five statements**, each flat: no statement holds another. Their only recursion
   is the expression of a `CHECK`, a `DEFAULT` or a `WHERE`, which the expression
   parser and its depth limits already cover.
2. **Seventeen words become reserved**, the ones SQLite reserves. Eight more have a
   meaning in one position only and stay names everywhere else.
3. **A column is `name type constraints`**, the type one of `CAST`'s five.
4. **The parser accepts more than `tables` can run.** Section 10 lists what has a
   call behind it today (part of `CREATE TABLE`, and `DROP TABLE`) and what the SQL
   layer has to refuse or invent.

Four build steps: the AST's shape and the two `DROP` statements, with a stack
measurement; `CREATE TABLE`; `CREATE INDEX` and `ALTER TABLE`; then a check against
SQLite and the tidy-up.

Seven things are easy to miss:

- **Seventeen words stop being bare names in a query.** `SELECT my table FROM t`
  parses today and will not. No query changes its meaning: one that used such a word
  as a bare name becomes an error (section 3).
- **`if` and `column` are always the word where the grammar looks for them.**
  `CREATE TABLE if (a INTEGER)` is an error, not a table called `if`. SQLite reads
  both the same way (run). Quoting names such a table.
- **A type is required**, and `INT` or `VARCHAR(10)` is an error, as in `CAST`.
- **`DEFAULT` is not a general expression.** `DEFAULT 1 + 1` is an error and
  `DEFAULT (1 + 1)` is not, so that `DEFAULT 'a' COLLATE nocase` is a default and
  then a collation (section 6).
- **`Statement::Query` holds a `Box<Query>`** after this plan, which changes the
  public AST for every caller (section 8).
- **Index names in `tables` are unique in a table, not in the database**, so
  `DROP INDEX name` gives the SQL layer nothing to find the table by (section 10).
- **Table constraints need commas between them and come after every column.**
  SQLite lets the commas go (run).

## 1. Terms

| Term | Meaning |
| --- | --- |
| **Schema statement** | One of the five statements of this plan. |
| **Reserved word** | A keyword: never a bare name anywhere. Quoted, it is a name. |
| **Contextual word** | A word that is not reserved and has a meaning in one position of the grammar, written bare: today the type names of `CAST` and `OFFSET`. |
| **Qualified name** | `name` or `schema.name`. |
| **The SQL layer** | The planner and executor to come, which reads this AST and calls `tables`. |
| **The stack test** | `deepest_inputs_fit_on_a_1_mib_stack` in `sqlparse/tests/parse.rs`. |

## 2. The grammar

```
statement    := (query | create_table | drop_table | alter_table
                 | create_index | drop_index) [";"]

create_table := CREATE TABLE [IF NOT EXISTS] qualified_name
                "(" column_def ("," column_def)* ("," table_constraint)* ")"
column_def   := ident type column_constraint*
type         := INTEGER | REAL | TEXT | BLOB | BOOLEAN
column_constraint
             := [CONSTRAINT ident]
                ( NOT NULL
                | PRIMARY KEY
                | UNIQUE
                | CHECK "(" expr ")"
                | DEFAULT default
                | COLLATE ident
                | references )
default      := literal | "-" number | "(" expr ")"
table_constraint
             := [CONSTRAINT ident]
                ( PRIMARY KEY "(" indexed_column ("," indexed_column)* ")"
                | UNIQUE "(" indexed_column ("," indexed_column)* ")"
                | CHECK "(" expr ")"
                | FOREIGN KEY "(" ident ("," ident)* ")" references )
references   := REFERENCES ident ["(" ident ("," ident)* ")"]
                (ON (DELETE | UPDATE) action)*
action       := SET NULL | SET DEFAULT | CASCADE | RESTRICT | NO ACTION
indexed_column
             := ident [COLLATE ident] [ASC | DESC]

drop_table   := DROP TABLE [IF EXISTS] qualified_name

alter_table  := ALTER TABLE qualified_name
                ( RENAME TO ident
                | RENAME [COLUMN] ident TO ident
                | ADD [COLUMN] column_def
                | DROP [COLUMN] ident )

create_index := CREATE [UNIQUE] INDEX [IF NOT EXISTS] qualified_name
                ON ident "(" indexed_column ("," indexed_column)* ")"
                [WHERE expr]

drop_index   := DROP INDEX [IF EXISTS] qualified_name

qualified_name := [ident "."] ident
```

- **One statement a call**, as now.
- **Every list has at least one element**, and no list takes a trailing comma.
  `CREATE TABLE t ()` and a table of constraints alone are errors. SQLite refuses
  both too (run).
- **Columns first.** A column after a table constraint is an error, as in SQLite
  (run).
- **`ON DELETE` and `ON UPDATE` at most once each**, in either order. A second one is
  an error. SQLite accepts a second and keeps the last, and accepts `ON INSERT`
  (run).
- **The qualifier** stands on the table of `CREATE TABLE` and `DROP TABLE` and on the
  index of `CREATE INDEX` and `DROP INDEX`, where your outline has it, and on the
  table of `ALTER TABLE`, where your outline says nothing and SQLite takes one in
  each of the four forms (run; assumption 11). The table after `ON`, the table after
  `REFERENCES` and the new name after `RENAME TO` take none; SQLite refuses one in
  all three (run).
- **`expr`** is the expression grammar as it is. What a `CHECK`, a `DEFAULT` or a
  partial index's `WHERE` may hold (a subquery, a bind parameter, a column of another
  table) is the SQL layer's to refuse, not the parser's. SQLite parses them and
  refuses them afterwards ("subqueries prohibited in CHECK constraints", run).
- **Nothing is checked across the statement**: two columns of one name, two primary
  keys, `NOT NULL` twice, a `COLLATE` on an INTEGER column, a constraint naming a
  column that is not there. The constraints of a column are kept as a list in source
  order, and the SQL layer reads it.

## 3. Reserved words

**Reserved by this plan**, seventeen: `CREATE`, `TABLE`, `INDEX`, `DROP`, `ALTER`,
`ADD`, `PRIMARY`, `UNIQUE`, `CHECK`, `FOREIGN`, `REFERENCES`, `CONSTRAINT`, `DEFAULT`,
`TO`, `SET`, `DELETE`, `UPDATE`. SQLite 3.50.4 reserves every one of them: none can
name a column or stand as an alias there (run).

- **What it costs:** a query that uses one of them as a bare table, column, alias or
  function name stops parsing. `default`, `index`, `table`, `check`, `add`, `to` and
  `set` are the likely ones. Quoted, they are names as before (`"default"`).
- **No query changes its meaning.** None of the seventeen is a word of the query
  grammar, so where a query had one as a name there is now a keyword the query
  grammar does not take, which is an error. I reasoned this and did not run it;
  step 1 tests it for each word in each position a name can stand.
- **`SET`, `DELETE` and `UPDATE` are used only in a foreign key's tail** (`ON DELETE
  SET NULL`). They are reserved now all the same, so that bare names break once and
  not again when `UPDATE` and `DELETE` come (assumptions 2 and 3, confirmed).
- **With them reserved, the start of a list element decides itself**: a keyword
  (`PRIMARY`, `UNIQUE`, `CHECK`, `FOREIGN`, `CONSTRAINT`) starts a table constraint,
  and a name starts a column. A column constraint starts with a keyword too.

**Contextual by this plan**, eight: `KEY`, `IF`, `COLUMN`, `RENAME`, `NO`, `ACTION`,
`CASCADE`, `RESTRICT`. SQLite lets each be a column name (run), and each stays an
ordinary name in a query and as a table's or a column's name.

| Word | Its position |
| --- | --- |
| `KEY` | After `PRIMARY` and after `FOREIGN`. Required. |
| `IF` | After `CREATE TABLE`, `CREATE [UNIQUE] INDEX`, `DROP TABLE` and `DROP INDEX`. |
| `RENAME` | After the table of `ALTER TABLE`. |
| `COLUMN` | After `ADD`, `DROP` and `RENAME` in `ALTER TABLE`. |
| `NO`, `ACTION`, `CASCADE`, `RESTRICT` | After `ON DELETE` and `ON UPDATE`. |

- **In its position a bare word is always the word.** No name can stand where `KEY`,
  `RENAME` and the four actions are looked for. A name can stand where `IF` and
  `COLUMN` are, and the word wins: `CREATE TABLE if (a INTEGER)` and `DROP TABLE if`
  are errors, and `ALTER TABLE t ADD column INTEGER` adds a column called `INTEGER`
  with no type, an error. SQLite reads all three the same way (run: its parser
  rejects the first two, and the third adds a column called `INTEGER`).
- **Quoted, it is a name**, as the type names and `OFFSET` are today:
  `CREATE TABLE "if" (...)` creates a table called `if`, and `PRIMARY "key"` is an
  error. Every site tests `quoted: false`.
- **Any ASCII case**, as keywords and the type names.

The words of what is left out (`CONFLICT`, `ABORT`, `REPLACE`, `AUTOINCREMENT`,
`TEMP`, `MATCH`, `DEFERRABLE` and the rest) get no meaning and stay names.

## 4. Names

- **A qualified name** is `[schema.]name`, each part an identifier, quoted or not.
  The parser keeps the schema as written and gives it no meaning. `tables` has no
  schemas; what a qualifier names (a partition, perhaps), or whether it is refused,
  is the SQL layer's.
- **It stays out of queries.** `FROM s.t` and `s.t.c` are errors as now. In an
  expression a third name would add an `Option<Ident>`, 40 bytes, to
  `ExprKind::Column`, which by my count is the variant that sets `Expr`'s 96 bytes;
  the stack margin is thin (`.claude/rules/sqlparse.md`, "Margin").
- **No case is folded and no name is matched**, as everywhere in the parser. A name
  of any length parses; the 255-byte limit is `tables`' to report.

## 5. Column definitions

- **A type is required** and is one of `INTEGER`, `REAL`, `TEXT`, `BLOB` and
  `BOOLEAN`, bare, in any case: `parse_data_type` as it is, and `DataType` as it is.
  SQLite takes any words or none (`a`, `a VARCHAR(10)`; run).
- **Column constraints** come in any order and any number, each with an optional
  `CONSTRAINT name` before it. `CONSTRAINT name` with nothing after it is an error
  (SQLite accepts it; run).
- **`NOT NULL`** is the two keywords. `NOTNULL` is the postfix operator and is not a
  constraint (nor in SQLite; run).
- **`PRIMARY KEY`** on a column takes nothing after it: no `ASC` or `DESC`, no
  `AUTOINCREMENT`.
- **`COLLATE name`** takes an identifier, quoted or not, as the operator does.
- **Left out:** a bare `NULL` constraint, generated columns, and the conflict clause.

## 6. `DEFAULT`

`default := literal | "-" number | "(" expr ")"`, held as an `Expr`.

- **A literal** is `NULL`, `TRUE`, `FALSE`, an integer, a REAL, a string or a blob.
- **A signed number** is `-` and an integer or a REAL: the `Unary` node the
  expression parser makes, or `Integer(i64::MIN)` for the one literal that needs its
  sign. There is no `+5`: the dialect has no unary plus.
- **Anything else is parenthesised.** `DEFAULT (1 + 1)` and `DEFAULT (abs(1))` parse;
  `DEFAULT 1 + 1`, `DEFAULT abs(1)`, `DEFAULT b` and `DEFAULT ?` are errors.
- **Why:** a general expression would take what follows as its own. In
  `a TEXT DEFAULT 'a' COLLATE nocase NOT NULL`, `COLLATE` would be the operator on
  `'a'`. With the narrow form it is the column's collation, as in SQLite (run).
- SQLite has the same three forms, and besides them `+5`, a bare word (`DEFAULT b`
  stores `b`) and `CURRENT_TIMESTAMP` (run).

## 7. Indexed columns

`indexed_column := ident [COLLATE ident] [ASC | DESC]`, in `PRIMARY KEY (...)`,
`UNIQUE (...)` and `CREATE INDEX`.

- **A column name, not an expression.** `CREATE INDEX i ON t (a + 1)` is an error.
  SQLite takes an expression in `CREATE INDEX` and refuses one in a constraint (run).
- **`ASC` is the default**, as in `ORDER BY`, and the AST holds a `SortOrder`.
- The columns of `FOREIGN KEY (...)` and of `REFERENCES t (...)` are names alone.

## 8. The AST

In `sqlparse/src/ast.rs`. Every type derives `Debug`, `Clone` and `PartialEq`.

```rust
pub enum Statement {
    Query(Box<Query>),
    CreateTable(CreateTable),
    DropTable(DropTable),
    AlterTable(AlterTable),
    CreateIndex(CreateIndex),
    DropIndex(DropIndex),
}

pub struct QualifiedName { pub schema: Option<Ident>, pub name: Ident }

pub struct CreateTable {
    pub if_not_exists: bool,
    pub name: QualifiedName,
    pub columns: Vec<ColumnDef>,            // at least one
    pub constraints: Vec<TableConstraint>,
}
pub struct ColumnDef {
    pub name: Ident,
    pub data_type: DataType,
    pub constraints: Vec<ColumnConstraint>, // in source order
}
pub struct ColumnConstraint {
    pub name: Option<Ident>,                // CONSTRAINT name
    pub kind: ColumnConstraintKind,
    pub span: Span,
}
pub enum ColumnConstraintKind {
    NotNull,
    PrimaryKey,
    Unique,
    Check(Expr),
    Default(Expr),
    Collate(Ident),
    References(Reference),
}
pub struct TableConstraint {
    pub name: Option<Ident>,
    pub kind: TableConstraintKind,
    pub span: Span,
}
pub enum TableConstraintKind {
    PrimaryKey(Vec<IndexedColumn>),
    Unique(Vec<IndexedColumn>),
    Check(Expr),
    ForeignKey { columns: Vec<Ident>, references: Reference },
}
pub struct Reference {
    pub table: Ident,
    pub columns: Vec<Ident>,                // empty when none is written
    pub on_delete: Option<ReferentialAction>,
    pub on_update: Option<ReferentialAction>,
}
pub enum ReferentialAction { SetNull, SetDefault, Cascade, Restrict, NoAction }
pub struct IndexedColumn {
    pub name: Ident,
    pub collation: Option<Ident>,
    pub order: SortOrder,                   // Asc when not written
}

pub struct DropTable { pub if_exists: bool, pub name: QualifiedName }

pub struct AlterTable { pub name: QualifiedName, pub action: AlterAction }
pub enum AlterAction {
    RenameTable(Ident),
    RenameColumn { from: Ident, to: Ident },
    AddColumn(ColumnDef),
    DropColumn(Ident),
}

pub struct CreateIndex {
    pub unique: bool,
    pub if_not_exists: bool,
    pub name: QualifiedName,
    pub table: Ident,
    pub columns: Vec<IndexedColumn>,        // at least one
    pub selection: Option<Expr>,            // WHERE
}
pub struct DropIndex { pub if_exists: bool, pub name: QualifiedName }
```

- **A constraint carries a span**, from its `CONSTRAINT` or its first word to its
  last token. The SQL layer will refuse some constraints and needs something to point
  at. A column, a name and an expression already have one.
- **`Statement::Query` holds a `Box<Query>`.** A `Query` is 512 bytes and the largest
  new statement about 250 by my count, a difference clippy's `large_enum_variant`
  refuses (its limit is 200), and the workspace runs clippy with `-D warnings`. I did
  not run it; step 1 does. `parse_query` already returns a `Box<Query>`, which
  `parse_statement` unboxes today, so the parser does less. Callers that match
  `Statement::Query(query)` go on working through the box; the doc test on `parse`
  and the tests' helpers need an arm for the other variants. If clippy does not ask
  for the box, the variant stays as it is (assumption 8).
- **Nothing in `ExprKind`, `Expr`, `Ident`, `Query` or the token changes**, so the
  sizes the stack margin rests on do not move. I expect the stack test to pass where
  it does now, and did not measure it; step 1 does (section 9).

## 9. The parser, the depth limits and the stack

- **`parse_statement`** looks at the first token: `SELECT` goes to `parse_query`,
  `CREATE`, `DROP` and `ALTER` to a function each, and anything else is
  ``expected `SELECT`, `CREATE`, `DROP` or `ALTER`, found ...`` (today: ``expected
  `SELECT` ``).
- **One function a construct** (`parse_create_table`, `parse_column_def`,
  `parse_column_constraint`, `parse_table_constraint`, `parse_references`,
  `parse_indexed_column`, `parse_default`, `parse_qualified_name`, `parse_drop`,
  `parse_alter_table`, `parse_create_index`), with `parse_list` for the lists and
  `parse_data_type` for the type.
- **A contextual word** is tested by one helper that takes the word and requires
  `quoted: false`, used by every site of section 3's table.
- **A `CHECK` and a `WHERE` go through `parse_expr`**, which takes a level of
  `MAX_EXPR_DEPTH`, checks the height and hands the expression back unboxed.
- **`parse_default`** cannot use `parse_expr`, which would take a whole expression.
  It can call `parse_subexpr` with a binding power above every infix and postfix
  operator, which yields one prefix expression and its height, and accept it only if
  it began with `(`, is a literal, or is a negation of a number. `parse_subexpr`
  takes its level of `MAX_EXPR_DEPTH` itself and every node inside is checked by
  `node_height` as it is built, so the limits hold with nothing added. Its box is
  given back with `Boxes::unbox`, as `parse_expr` does.
- **So `MAX_EXPR_DEPTH`, `MAX_SUBQUERY_DEPTH` and `MAX_EXPR_HEIGHT` hold** in a
  `CHECK`, a `DEFAULT` and a `WHERE` as they do in a query. No new limit is needed:
  a schema statement nests nothing itself.
- **The stack.** A schema statement puts three or four frames under an expression
  where a query puts three (`parse_statement`, `parse_query`, `parse_select`). The
  stack test gains the deepest expressions it has inside a column's `CHECK`, a
  `DEFAULT (...)` and an index's `WHERE`, and is run with the stack halved and with
  `{:#?}`, as the rules file asks of a new construct.
- **Lists are loops**, so a table of any number of columns takes no more stack than
  one.

## 10. What `tables` can run today

The parser does not depend on this. It is here so that what the syntax promises is
plain, and for whoever plans the SQL layer.

| Syntax | `tables` |
| --- | --- |
| `CREATE TABLE` with columns of the five types, `NOT NULL`, `COLLATE`, `PRIMARY KEY`, `UNIQUE` | `Tx::create_table` |
| `IF NOT EXISTS`, `IF EXISTS` | The layer asks `Tx::table` first |
| `DROP TABLE` | `Tx::drop_table` |
| `CHECK`, `FOREIGN KEY` and `REFERENCES`, `DEFAULT` | Nothing (`table-model-plan.md` section 16) |
| `CREATE INDEX` on a table that exists, `DROP INDEX` | Nothing: indexes are declared with the table (its section 5) |
| An index's `WHERE`, `DESC`, a `COLLATE` other than the column's | Nothing |
| `ALTER TABLE`, every form | Nothing |
| A schema qualifier | Nothing |

What the layer has to settle even for the part that runs:

- **An index needs a name**, and `UNIQUE (a, b)` or `PRIMARY KEY` without
  `CONSTRAINT name` gives none. The layer invents one.
- **`DROP INDEX name` names no table**, and an index's name is unique in its table
  only (`add_index` in `src/model/tables/schema.rs`). The layer needs a rule (names
  unique in the database, kept by the layer) or the dialect needs the table in the
  statement.
- **A primary key's columns must not be nullable** in `tables`. Whether
  `a INTEGER PRIMARY KEY` implies `NOT NULL` or is refused is the layer's.
- **The form of an index's slots** (`with_prefix`, `without_prefix`) has no syntax
  here. The model's default applies.

## 11. Departures from SQLite

To be added to the table in `docs/sqlparse.md`. Each is a decision of yours
(**decided**) or a choice of this plan that you confirmed with the assumptions.

| SQLite | This dialect |
| --- | --- |
| `ON CONFLICT` on a constraint | An error **(decided)** |
| A column with any type words or none (`a`, `a VARCHAR(10)`) | One of the five type names **(decided)** |
| An expression as an indexed column in `CREATE INDEX` | A column name **(decided)** |
| `DEFAULT +5`, `DEFAULT b`, `DEFAULT CURRENT_TIMESTAMP` | Errors: a literal, `-` and a number, or parentheses **(decided)** |
| Table constraints with no commas between them | Commas required |
| `CONSTRAINT name` with no constraint after it | An error |
| A second `ON DELETE`; `ON INSERT` | Errors |
| A bare `NULL` column constraint; `PRIMARY KEY ASC`, `DESC` and `AUTOINCREMENT` on a column | Errors |
| `MATCH name`, `[NOT] DEFERRABLE` on a foreign key | Errors (assumption 2) |
| `CREATE TEMP TABLE`, `CREATE TABLE ... AS SELECT`, `WITHOUT ROWID`, `STRICT`, generated columns | Errors |
| `KEY`, `COLUMN`, `IF` and the like are names anywhere a name fits and the word reading fails | The same words, by position, not by fallback: the results agree where I ran them (section 3) |

## 12. Tests

In `sqlparse/tests/parse.rs`, through the public API, asserting the tree's shape with
a `render` for a statement, and for errors the message and the span.

- **Each statement**, least and fullest form: every optional part present and absent,
  quoted and bare names, a qualified name, `;` at the end.
- **`CREATE TABLE`:** each column constraint alone and all together in two orders,
  each named with `CONSTRAINT`; each table constraint; one and several columns in
  each list; the spans of constraints.
- **`DEFAULT`:** each literal, `-5`, `-1.5`, `-9223372036854775808`, `(1 + 1)`,
  `'a' COLLATE nocase NOT NULL` giving three constraints; the errors of section 6.
- **A foreign key:** with and without columns, each action on each of `ON DELETE` and
  `ON UPDATE`, both in both orders, one twice.
- **`ALTER TABLE`:** the four forms, with and without `COLUMN`.
- **Reserved words:** each of the seventeen as a bare column, table, alias and
  function name in a query is an error, and quoted is a name.
- **Contextual words:** each of the eight as a bare table, column and alias in a
  query, and as a table and column in `CREATE TABLE`; quoted in its position
  (`CREATE TABLE "if" (...)`, `PRIMARY "key"`); the cases of section 3.
- **What is left out**, each an error at the right token: every row of section 11,
  an empty list, a trailing comma, a column after a table constraint, a missing type,
  `REFERENCES s.t`, `ON s.t`, `FROM s.t`, two statements.
- **The limits:** an expression too deep, too tall and with too many subqueries in a
  `CHECK`, a `DEFAULT` and a `WHERE`; the stack test's new inputs (section 9).
- **The lexer's keyword tests** run over `Keyword::ALL` and take the new words with
  no change.
- **Deliberate breaks**, each made, seen to fail a test, and undone: a contextual
  word accepted quoted; `DEFAULT` taking a full expression; a qualifier accepted
  after `REFERENCES`; a second `ON DELETE` accepted; a column accepted after a table
  constraint; a constraint's span one token short.

## 13. Build order

One step at a time. Each ends with `cargo test -p sqlparse`, `cargo clippy -p sqlparse
--all-targets -- -D warnings` and `cargo fmt -p sqlparse --check`, then the same three
for the whole workspace, and a report. Files go back to CRLF after `cargo fmt`. Each
step brings `docs/sqlparse.md` and `.claude/rules/sqlparse.md` up to date for what it
changed. No step makes a commit.

1. **The shape, the words and the two `DROP` statements, measured.**
   - Code: the seventeen keywords (`lexer.rs`); `Statement` with its six variants and
     `Query` boxed, every AST type of section 8 (`ast.rs`); `parse_statement`'s
     dispatch, the contextual-word helper, `parse_qualified_name`, `parse_drop`
     (`parser.rs`); the doc test on `parse` (`lib.rs`).
   - Tests: the two `DROP` statements; the reserved words; `IF` as a contextual word;
     the statement-start error; the tests that used a newly reserved word as a name.
   - Done when: the checks pass; the report gives `size_of` for `Statement` and each
     statement type, says whether clippy asked for the box, and gives the stack sizes
     at which the stack test passes and fails. If it fails on 512 KiB, the step stops
     and asks.
2. **`CREATE TABLE`** (sections 2, 5, 6 and 7).
   - Code: `parse_create_table`, `parse_column_def`, `parse_column_constraint`,
     `parse_table_constraint`, `parse_references`, `parse_indexed_column`,
     `parse_default`.
   - Tests: section 12's for the statement, `DEFAULT` and foreign keys; the six
     deliberate breaks; the stack test's new inputs.
   - Done when: the checks pass; the stack test passes on 512 KiB with `{:#?}`.
3. **`CREATE INDEX` and `ALTER TABLE`.**
   - Code: `parse_create_index`, `parse_alter_table`.
   - Tests: section 12's for the two, `COLUMN` and `RENAME` as contextual words, the
     stack test's input for an index's `WHERE`.
   - Done when: the checks pass.
4. **The check against SQLite, and the tidy-up.**
   - A one-off check in the manner of those the rules file records, its script not
     kept. A throwaway `sqlparse/examples/<name>.rs` reads statements and prints for
     each whether it parsed and a rendering of the tree; a Python script runs the
     same statements on SQLite 3.50.4 and compares.
   - SQLite's answer is "rejected by its parser" for a syntax error, incomplete input
     or an unrecognised token, and "accepted" otherwise, a refusal after parsing
     included. For a statement both accept and SQLite runs, the tree is compared with
     `PRAGMA table_info`, `index_list`, `index_xinfo` and `foreign_key_list`.
   - The statements are generated: every form of section 2 with each optional part in
     and out, the words of section 3 as names in every position, and each thing left
     out.
   - Done when: every statement only one side accepts is a row of section 11 or a
     reserved word the two lists differ on, or is fixed; `docs/sqlparse.md` has the
     grammar, the words, the departures and what is not supported;
     `.claude/rules/sqlparse.md` has the conventions (the contextual-word helper, the
     constraint spans, adding a statement) and the check's numbers; `CLAUDE.md` moves
     this plan to the built ones.

## 14. What I checked

**Read:** `sqlparse/src/ast.rs`, the statement and name functions and `parse_cast`
and `parse_data_type` in `parser.rs`, the keyword list in `lexer.rs`,
`docs/sqlparse.md`, `.claude/rules/sqlparse.md`, `.claude/rules/tables.md`,
`src/model/tables/schema.rs` to `add_index`, and sections 5 and 16 of
`docs/table-model-plan.md`.

**Run**, on SQLite 3.50.4 through Python 3.14's `sqlite3`: which of 46 candidate
words can name a column and stand as an alias (section 3's two lists; the answers
were the same for both uses), and 91 schema statements, from which every "(run)"
in this plan comes.

**Not checked:**

- That clippy refuses the unboxed `Statement`. The sizes are counted by hand.
- The stack test with the new statements in.
- That no query changes its meaning when the seventeen words are reserved. It is
  argued in section 3.
- How many of the existing tests use a newly reserved word as a bare name. A search
  of the test file for such words in a line with `SELECT` or `FROM` found none.

## 15. Later

Not part of this plan:

- **`INSERT`, `UPDATE` and `DELETE`**, and with `INSERT` the per-statement
  `INSERT OR IGNORE` and `INSERT OR REPLACE`, which is where a conflict rule would
  go.
- **More than one statement a call.**
- **Schema-qualified names in a query.**
- **Other type names**, `AUTOINCREMENT`, generated columns, `CREATE TABLE ... AS`,
  temporary tables, views and triggers.
- **Expressions as indexed columns.**
- **`MATCH` and `DEFERRABLE`** on a foreign key.
- **In `tables`:** everything section 10 marks "Nothing". Each is a plan of its own,
  after `docs/table-model-plan.md` section 16.

## Assumptions, all confirmed

You confirmed all eleven on 22 November 2026, as written. None is open.

1. **`ALTER TABLE` has SQLite's four forms**, one a statement: rename the table,
   rename a column, add a column, drop a column. Not `ADD CONSTRAINT`,
   `ALTER COLUMN` or several actions in one statement (SQLite refuses all three;
   run).
2. **A foreign key's tail is `ON DELETE` and `ON UPDATE`** with the five actions.
   `MATCH` and `DEFERRABLE` are left out: SQLite accepts `MATCH FULL` and records
   `NONE` (run), and deferring a check has no meaning until `tables` checks foreign
   keys at all.
3. **`SET`, `DELETE` and `UPDATE` are reserved now**, with the others SQLite
   reserves, though only the tail uses them. They will be wanted reserved when
   `UPDATE` and `DELETE` come; reserving them here means one break of bare names, not
   two.
4. **A bare `if` or `column` in its position is always the word** (section 3), as in
   SQLite, and not a name when the word reading would fail.
5. **A bare `NULL` constraint and `PRIMARY KEY ASC` on a column are left out.** Both
   are accepted by SQLite and mean nothing here.
6. **Constraints carry a span; the statements themselves do not.**
7. **The statement-start error** names the four words a statement can begin with.
8. **`Statement::Query` holds a `Box<Query>` if clippy asks for it** (section 8),
   which changes the public AST. If clippy does not ask, the variant stays as it is.
9. **Three places stricter than SQLite**, each an error here: table constraints with
   no comma between them, `CONSTRAINT name` with no constraint after it, and a
   second `ON DELETE` or `ON UPDATE` (and `ON INSERT`, which SQLite takes).
10. **Left out of `CREATE TABLE`:** `AUTOINCREMENT`, `TEMP`, `... AS SELECT`,
    `WITHOUT ROWID`, `STRICT` and generated columns. Row ids are the model's own, a
    table has one layout, and the rest have nothing in `tables` to mean.
11. **`ALTER TABLE` takes a qualified table name**, as `CREATE TABLE` and
    `DROP TABLE` do. Your outline shows none there.

## Implementation notes

Built on 22 November 2026, all four steps in one piece of work, not committed. Steps 1
and 2 ended with `cargo test -p sqlparse` alone: `CREATE` and `ALTER` went to stubs
until step 3, which left imports unused and clippy refusing them. Clippy, fmt and the
workspace's three checks ran from the end of step 3 on, and pass.

**Before anything changed** (`930e9c8`): `cargo test -p sqlparse` gave 12 lexer tests,
81 integration tests and 1 doc test, and clippy and fmt were clean.

**Where the code departs from the plan.**

- **`DEFAULT (...)` and `CHECK (...)` consume their parentheses**
  (`parse_parenthesised_expr`) and parse an `expr` between them, as section 2's
  grammar reads, rather than handing the `(` to `parse_subexpr` as section 9
  sketched. The two differ on a subquery: with section 9's way `DEFAULT (SELECT ...)`
  would be a scalar subquery; this way it is an error and `DEFAULT ((SELECT ...))` is
  one. A probe before step 2 showed SQLite's parser does the same (`CHECK (SELECT 1)`
  and `DEFAULT (SELECT 1)`: `near "SELECT": syntax error`; with doubled parentheses
  both parse and are refused afterwards). So the expression's span is what is
  between the parentheses, and the constraint's span covers them. SQLite's
  `PRAGMA table_info` stores the same text as a column's default (step 4).
- **`parse_default` decides its form by the tokens ahead**, not by the tree it gets
  back: a tree check would take `-(5)`, since parentheses leave no node. A literal,
  or `-` followed by a number token, is then parsed with
  `parse_subexpr(DEFAULT_BINDING_POWER)`, one above unary minus, as section 9 says.
- **A few more functions** than section 9 names: `parse_create` (the two `CREATE`
  statements), `parse_if_not_exists`, `parse_constraint_name`,
  `parse_parenthesised_expr`, `parse_referential_action`, `parse_column_names` and
  `parse_indexed_columns`, and the tests `at_column_constraint` and
  `at_table_constraint`. The contextual-word helper is three: `at_word`, `eat_word`
  and `expect_word`, and `parse_limit`'s `OFFSET` uses them too.
- **A constraint's span** ends at `last_end`, the end of the last token consumed:
  `bump` moves a token's kind out but leaves its span.
- **A second `ON DELETE`** is the error ``ON DELETE` is given twice``, its span the
  second `ON DELETE`.
- **The list of `CREATE TABLE` is a hand loop**, not `parse_list` as section 9 says:
  it has two phases, columns and then table constraints, and the first token of each
  element says which it is.
- **More frames under an expression** than section 9 counted: under a column's
  `CHECK` there are six (`parse_statement`, `parse_create`, `parse_create_table`,
  `parse_column_def`, `parse_column_constraint`, `parse_parenthesised_expr`), not
  three or four. The stack test measured them, and the margin did not move.

**Step 1, the shape, the words and the two `DROP` statements.**

- Built as planned. `parse_statement` dispatches on the first token; `CREATE` and
  `ALTER` went to stubs for the measurement, so the frame measured is the final
  dispatch.
- Clippy refused `Statement` with `Query` unboxed (`large_enum_variant`: "the
  largest variant contains at least 512 bytes", the second-largest, `CreateIndex`,
  248), so `Statement::Query` holds a `Box<Query>` (assumption 8). The doc test on
  `parse` gained an arm for the other variants and a `DROP TABLE`; the tests'
  `query` helper unboxes.
- Sizes: `Statement` 248, `CreateTable` 136, `CreateIndex` 248, `AlterTable` 160,
  `DropTable` and `DropIndex` 88, `QualifiedName` 80, `ColumnDef` 72,
  `ColumnConstraint` and `TableConstraint` 160, `Reference` 72, `IndexedColumn` 88,
  `AlterAction` 80. Unchanged: `Ident` 40, `Expr` 96, `Select` 272, `Query` 512.
- Stack test: passes on 512 and 448 KiB (10 of 10 each), fails on 384 (10 of 10) and
  320 (3 of 3), as before.
- Tests: `drop_statements`, `drop_errors`, `schema_words_are_reserved` (each of the
  seventeen, lower and upper case, as a column, a function, a condition's column, a
  qualified column, an alias with and without `AS`, a table and a table alias with
  and without `AS`, then quoted in all of them) and
  `contextual_words_are_names_in_queries`. No existing test used a newly reserved
  word as a bare name; five cases of `syntax_errors`, `comments_are_skipped` and
  `union_errors` pinned the old start-of-statement message and were changed.

**Step 2, `CREATE TABLE`.**

- Tests: `create_table`, `create_table_errors`, `defaults` (23 values),
  `default_errors` (26), `foreign_keys` (each action, in two cases, on each `ON`, in a
  column and a table constraint, with and without columns, both orders),
  `foreign_key_errors`, `constraint_spans`, `contextual_words_in_create_table` and
  the limits test, then called `limits_in_check_and_default`. The limits in a
  column's `CHECK`, a table's `CHECK` and a `DEFAULT (...)` are those of a query's
  `WHERE`: 63 parentheses or `NOT`s, 31 nested calls, a chain of 127 operators, 16
  subqueries, and 30 casts under a scalar subquery and fifteen subqueries in `FROM`.
- The stack test gained nine of the deepest conditions in each of the three places.
  The whole test passes on 512 and 448 KiB (10 of 10 each) and fails on 384 (5 of 5).
  The schema cases alone pass on 448 KiB and fail on 384 and 320 (5 of 5 each): the
  same band as the queries.
- Deliberate breaks, each made in place, run and reversed:
  - a contextual word accepted quoted failed `contextual_words_in_create_table`,
    `create_table`, `create_table_errors`, `drop_errors`, `drop_statements`,
    `foreign_key_errors`, `limit_errors` and `quoted_identifier_errors`;
  - `DEFAULT` taking a full expression failed `create_table`, `default_errors` and
    `defaults`;
  - a qualifier accepted after `REFERENCES` failed `foreign_key_errors`;
  - a second `ON DELETE` accepted failed `foreign_key_errors`;
  - a column accepted after a table constraint failed `create_table_errors`;
  - a constraint's span one token short failed `constraint_spans`.

**Step 3, `CREATE INDEX` and `ALTER TABLE`.**

- Tests: `create_index`, `create_index_errors`, `alter_table` (the four forms with and
  without `COLUMN`, and the contextual words in every name position) and
  `alter_table_errors`. The limits test became `limits_in_schema_statements`, with
  an index's `WHERE` as a fourth place, and the stack test's nine conditions went
  there too (36 schema cases in all).
- Stack test: passes on 512 and 448 KiB (10 of 10 each), fails on 384 (5 of 5).
- `cargo test -p sqlparse`: 12 lexer tests, 98 integration tests, 1 doc test. The
  workspace's `cargo test`, `cargo clippy --all-targets -- -D warnings` and
  `cargo fmt --check` pass.

**Step 4, the check against SQLite.** SQLite 3.50.4 through Python 3.14's `sqlite3`,
with the double-quoted-string fallback off, and a throwaway
`sqlparse/examples/schema_check.rs` that printed each tree as JSON; both were deleted
afterwards. 7,824 generated statements (`.claude/rules/sqlparse.md` gives what they
were): 5,749 accepted by both, 1,351 rejected by both, 480 only by SQLite, 242 only
by the parser, 2 holding two statements.

- **Only the parser** (242): `AUTOINCREMENT`, `DEFERRABLE`, `INSERT`, `INTO`, `USING`
  and `VALUES` as names, in 40 positions each, and `SELECT a match FROM t` and
  `current_timestamp(a)`: words SQLite reserves, or reads as an operator or keyword,
  that are names here.
- **Only SQLite** (480): 229 are `ASC`, `BY`, `DESC`, `FULL`, `LEFT` and `TRUE` as
  names; 100 table constraints with no commas between them; and the rest rows of
  section 11 and of the departures already in `docs/sqlparse.md` (`SELECT` without
  `FROM` inside a `CHECK`, `.5`, `0x10`, a string as a name). Five are a column after
  a table constraint that names it (`PRIMARY KEY (a, b), b TEXT`): SQLite looks the
  column up while parsing the constraint and reports "no such column" before its
  parser reaches the column; with the column declared first its parser refuses
  (`near "c": syntax error`), as the plan says.
- **Not in section 11**, found by the check and added to the table in
  `docs/sqlparse.md`, as the rules file asks of a difference a check finds. Each
  follows from a rule of the plan (a default is a literal, `-` and a number, or
  parentheses; an indexed column is a column name; the words of what is left out are
  names), and you accepted all of them as departures on 22 November 2026
  **(decided)**: `-`
  before a string, a blob or `NULL` in `DEFAULT` (SQLite's minus takes any literal);
  a string as a constraint name; an expression, a parenthesised column or a string as
  a column of `PRIMARY KEY (...)` and `UNIQUE (...)` (SQLite's parser takes them and
  refuses an expression afterwards); `NULLS FIRST` on an indexed column (parsed, then
  refused); `AUTOINCREMENT` in `PRIMARY KEY (...)`; `[NOT] DEFERRABLE` as a column
  constraint of its own; and, from expressions, an integer too large for 64 bits,
  which SQLite reads as a REAL. Views (`CREATE VIEW`, `DROP VIEW`) went on the list
  of what is not there.
- **`IF NOT EXISTS if`**: SQLite's parser takes `CREATE TABLE IF NOT EXISTS if (...)`
  and `CREATE INDEX IF NOT EXISTS if ...`, stores them, then fails to read back its
  own schema ("malformed database schema"). The parser takes them too.
- **The words:** the seventeen reserved words and the eight contextual words got the
  same answers as in SQLite in every position, but for `ALTER TABLE t ADD column
  INTEGER` (SQLite adds a column called `INTEGER` with no type; here a type is
  required) and `(a INTEGER, constraint INTEGER)` (SQLite reads a constraint called
  `INTEGER` with nothing after it).
- **Trees:** for the 2,847 statements both accepted and SQLite ran, the tree was
  compared with `PRAGMA table_info`, `index_list`, `index_xinfo` and
  `foreign_key_list`, and with `sqlite_master` after `ALTER` and `DROP`. Six differed,
  each a `UNIQUE` that SQLite folds into the primary key's index or into another
  `UNIQUE` on the same columns; nothing the parser reads differently.

**The review, after step 4.** A review (by another agent, on the same day) found no
bug in the parser: about 240 inputs, each full statement cut at every byte, 100,000
columns and constraints, and 17 mutations of `parser.rs`, all of them caught by the
tests. What it found, and what was done:

- Three sentences said the words agreed with SQLite in every position, against the
  two exceptions in step 4's notes (in `docs/sqlparse.md` and the rules file). Each
  now names them. `docs/sqlparse.md` also listed too few kinds of name.
- The two departures from section 9 above were not in these notes.
- Tests: the `CHECK` and `DEFAULT (...)` of a column added by `ALTER TABLE` were in
  neither the limits test nor the stack test, and are now in both (they take the
  levels of a query's `WHERE`); `contextual_words_by_case_and_quoting` has each of
  the eight contextual words in mixed case and quoted in its position, and the doc
  comment of `contextual_words_in_create_table` no longer claims the quoted cases.
- Two error messages: after `ALTER TABLE t RENAME` the parser now expects ``TO`,
  `COLUMN` or a column name``, and after the column of `ALTER TABLE ... ADD`
  ``a column constraint or end of input`` (it was `end of input`), as `CREATE TABLE`
  names the constraint.
