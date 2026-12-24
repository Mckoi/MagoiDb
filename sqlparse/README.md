# sqlparse

`sqlparse` is a hand-written, zero-dependency SQL parser crate for [MagoiDB](../README.md). It parses a single SQL statement into a typed abstract syntax tree (`sqlparse::ast::Statement`) with source byte spans.

This crate is a member of the root Cargo workspace and has no dependencies on `magoidb` or external crates. It performs syntax analysis only. Name resolution, type checking, query planning, and execution live in `magoidb::sql`.

> **Warning — Experimental:** MagoiDB and `sqlparse` are built for exploration and learning, not production use. The SQL dialect and AST types change in place with no backward compatibility.

---

## Features

- **Zero dependencies**: Written in pure Rust with a hand-written lexer and a Pratt expression parser.
- **Typed AST with source spans**: Expressions, identifiers, and constraints carry half-open byte ranges (`Span`) into the original SQL text.
- **No panics and bounded stack usage**: Parsing stops at the first `ParseError`. Hard recursion and expression-height limits protect against stack overflow on deeply nested input.
- **Queries, DML, and DDL**: Supports `SELECT`, joins, `UNION` / `UNION ALL`, `INSERT`, `UPDATE`, `DELETE`, table/index/view DDL, `ANALYZE`, `EXPLAIN [ESTIMATE]`, `COMMIT`, and `ROLLBACK`.
- **Rich expressions**: Supports explicit types (`INTEGER`, `REAL`, `TEXT`, `BLOB`, `BOOLEAN`), row values, quantified comparisons (`ANY`/`SOME`/`ALL`), scalar and `EXISTS`/`IN` subqueries, positional and named bind parameters, `LIKE ... ESCAPE`, `REGEXP`, `BETWEEN`, and `COLLATE`.
- **Case-preserving identifiers**: Identifiers preserve their original spelling and record whether they were double-quoted (`Ident::quoted`), leaving case folding and schema matching to the caller.

---

## Quick Start

### Prerequisites

- **Rust** supporting the 2024 edition (Rust 1.85 or later).

### Parsing SQL in Rust

`sqlparse::parse` is the single entry point. It parses one SQL statement, with an optional trailing semicolon, and returns `Result<ast::Statement, ParseError>`:

```rust
use sqlparse::ast::{SelectItem, Statement, TableRef};

fn main() -> Result<(), sqlparse::ParseError> {
    match sqlparse::parse("SELECT * FROM users WHERE age >= 18")? {
        Statement::Query(query) => {
            let select = query.select;
            assert_eq!(select.projection, [SelectItem::Wildcard]);
            let [users] = select.from.as_slice() else {
                panic!("expected one table");
            };
            assert!(matches!(
                &users.table,
                TableRef::Table { name, .. } if &*name.name.name == "users"
            ));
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
    Ok(())
}
```

When input is invalid, `ParseError` provides both a diagnostic message and a `Span` pointing to the offending byte range:

```rust
let err = sqlparse::parse("SELECT FROM users").unwrap_err();
assert_eq!(err.span.start, 7);
assert!(err.message.contains("FROM"));
```

---

## Supported SQL Dialect

The dialect is standalone. It follows SQLite's operator precedence while making explicit design choices where MagoiDB differs.

### Statements

| Category | Supported Forms |
| --- | --- |
| Queries | `SELECT [DISTINCT \| ALL] ... FROM ... [WHERE ...] [GROUP BY ...] [HAVING ...]`, `INNER`/`LEFT`/`RIGHT`/`FULL`/`CROSS` joins, `UNION [ALL]`, `ORDER BY`, `LIMIT ... [OFFSET ...]` |
| Data manipulation | `INSERT INTO ... (VALUES ... \| query)`, `UPDATE ... SET ... [WHERE ...] [[ORDER BY ...] LIMIT ... [OFFSET ...]]`, `DELETE FROM ... [WHERE ...] [[ORDER BY ...] LIMIT ... [OFFSET ...]]` |
| Schema (tables) | `CREATE TABLE [IF NOT EXISTS]`, `DROP TABLE [IF EXISTS]`, `ALTER TABLE` (`RENAME TO`, `RENAME COLUMN`, `ADD COLUMN`, `DROP COLUMN`) |
| Schema (indexes & views) | `CREATE [UNIQUE] INDEX [IF NOT EXISTS] ... [WHERE ...]`, `DROP INDEX [IF EXISTS]`, `CREATE VIEW [IF NOT EXISTS] ... AS query`, `DROP VIEW [IF EXISTS]` |
| Maintenance & planning | `ANALYZE [table]`, `EXPLAIN [ESTIMATE] <statement>` |
| Transaction endings | `COMMIT`, `ROLLBACK` |

`sqlparse` accepts some syntax that `magoidb::sql` does not execute yet, such as `CREATE VIEW`, `FOREIGN KEY`, `CHECK`, `FULL JOIN`, and `REGEXP`. See [docs/client/sql.md](../docs/client/sql.md) for what the execution engine supports.

### Operator Precedence

Precedence follows SQLite, listed from loosest to tightest:

| Precedence | Operators |
| --- | --- |
| 1 (loosest) | `OR` |
| 2 | `AND` |
| 3 | Prefix `NOT` |
| 4 | `=` `<>` `!=`, `IS [NOT] NULL / TRUE / FALSE`, postfix `ISNULL` / `NOTNULL`, `[NOT] IN`, `[NOT] LIKE ... [ESCAPE ...]`, `[NOT] REGEXP`, `[NOT] BETWEEN ... AND ...`, `=`/`<>`/`!=` with `ANY`/`SOME`/`ALL` |
| 5 | `<` `<=` `>` `>=`, and each with `ANY`/`SOME`/`ALL` |
| 6 | `+` `-` |
| 7 | `*` `/` |
| 8 | Postfix `COLLATE name` |
| 9 (tightest) | Prefix `-` |

Binary operators are left-associative.

### Key Dialect Rules

- **`BOOLEAN` is a distinct type**: `TRUE` and `FALSE` are boolean literals, not the integers `1` and `0`. Column definitions and `CAST` accept only `INTEGER`, `REAL`, `TEXT`, `BLOB`, and `BOOLEAN`.
- **Quoted identifiers are always names**: Double-quoted text (`"order"`, `"my table"`) is never treated as a string literal, keyword, or contextual word. Backticks and square brackets are not accepted.
- **No `SELECT` without `FROM`**: Every `SELECT` requires a `FROM` clause, and every subquery in `FROM` or `JOIN` requires an alias.
- **Bounded writes**: `UPDATE` and `DELETE` support `ORDER BY`, `LIMIT`, and `OFFSET`. An `ORDER BY` on `UPDATE` or `DELETE` requires a `LIMIT`.
- **`VALUES` belongs to `INSERT`**: `VALUES (...)` is accepted only as the source of an `INSERT`, not as a standalone query.
- **Syntax only**: The parser does not reject duplicate column names, mismatched `VALUES` row lengths, or type mismatches across a statement. Those checks belong to the consumer.

See [docs/sqlparse.md](../docs/sqlparse.md) for the complete grammar, reserved and contextual words, and the full list of departures from SQLite.

---

## Depth & Stack Safety Limits

To prevent stack overflow on untrusted or machine-generated SQL, the parser enforces compile-time limits in `src/parser.rs`:

| Constant | Value | Limit |
| --- | ---: | --- |
| `MAX_EXPR_DEPTH` | `64` | Maximum recursion levels in expressions and nested constructs. |
| `MAX_SUBQUERY_DEPTH` | `16` | Maximum nested subqueries (each subquery consumes two recursion levels). |
| `MAX_EXPR_HEIGHT` | `128` | Maximum AST height across expressions, bounding recursive `Clone`, `Debug`, and `Drop`. |

Flat constructs such as `AND` chains, `OR` chains, `UNION` chains, `VALUES` rows, and argument lists are parsed in loops and stored as flat `Vec`s, so they are not constrained by recursion depth.

---

## Public API & Crate Layout

### Public Exports

| Item | Description |
| --- | --- |
| `sqlparse::parse` | Parses one SQL statement into `Result<ast::Statement, ParseError>`. |
| `sqlparse::ast` | Public AST structs and enums (`Statement`, `Query`, `Select`, `Expr`, `ExprKind`, `Ident`, `QualifiedName`, and more). |
| `sqlparse::Span` | Half-open byte range (`start..end`) into the source string. |
| `sqlparse::ParseError` | Error message and `Span` identifying where parsing failed. |

### Crate Layout

| Path | Description |
| --- | --- |
| `src/lib.rs` | Crate root and `parse` entry point. |
| `src/ast.rs` | All public syntax tree types. |
| `src/lexer.rs` | Hand-written tokenizer, keyword table, and lexer unit tests. |
| `src/parser.rs` | Depth limits, operator binding powers, statement parsers, and Pratt expression parser. |
| `src/span.rs` | `Span` type. |
| `src/error.rs` | `ParseError` type and `Display` / `Error` implementations. |
| `tests/parse.rs` | Public-API integration tests, error-span assertions, and the 1 MiB stack-safety test. |

---

## Building & Testing

`sqlparse` is a default member of the root workspace, so `cargo test` at the repository root builds and tests it alongside `magoidb`. To run checks for `sqlparse` alone:

```bash
# Run unit tests, doc tests, and integration tests
cargo test -p sqlparse

# Run the stack-safety test for deepest valid inputs
cargo test -p sqlparse deepest_inputs_fit_on_a_1_mib_stack

# Lint and formatting checks
cargo clippy -p sqlparse --all-targets -- -D warnings
cargo fmt --check
```

---

## Documentation

- [SQL Parser Grammar & Dialect Reference](../docs/sqlparse.md) — complete grammar, expressions, reserved words, and departures from SQLite.
- [SQL Dialect & Query Planner Reference](../docs/client/sql.md) — what `magoidb::sql` executes on top of `sqlparse`.
- [Parser Maintainer Rules](../.claude/rules/sqlparse.md) — stack-frame invariants, depth-limit tuning, and grammar extension checklist.
- [MagoiDB Overview](../README.md) — root repository overview.

---

## License

Licensed under the [MIT No Attribution License (MIT-0)](../LICENSE).
