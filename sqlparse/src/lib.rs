//! Parses a simplified SQL dialect into an [`ast`].

pub mod ast;
mod error;
mod lexer;
mod parser;
mod span;

pub use error::ParseError;
pub use span::Span;

/// Parses a single SQL statement, optionally terminated by `;`: a query; a
/// data statement (`INSERT`, `UPDATE`, `DELETE`); a schema statement
/// (`CREATE TABLE`, `DROP TABLE`, `ALTER TABLE`, `CREATE INDEX`,
/// `DROP INDEX`, `CREATE VIEW`, `DROP VIEW`); or `COMMIT` or `ROLLBACK`;
/// or any of them after `EXPLAIN`.
///
/// ```
/// use sqlparse::ast::{SelectItem, Statement, TableRef};
///
/// match sqlparse::parse("SELECT * FROM users WHERE age >= 18")? {
///     Statement::Query(query) => {
///         let select = query.select;
///         assert_eq!(select.projection, [SelectItem::Wildcard]);
///         let [users] = select.from.as_slice() else { panic!("expected one table") };
///         assert!(matches!(&users.table, TableRef::Table { name, .. } if &*name.name.name == "users"));
///         assert!(users.joins.is_empty());
///         assert!(select.selection.is_some());
///     }
///     other => panic!("expected a query, got {other:?}"),
/// }
///
/// let Statement::DropTable(drop) = sqlparse::parse("DROP TABLE IF EXISTS users")? else {
///     panic!("expected DROP TABLE");
/// };
/// assert!(drop.if_exists);
/// assert_eq!(&*drop.name.name.name, "users");
/// # Ok::<(), sqlparse::ParseError>(())
/// ```
pub fn parse(sql: &str) -> Result<ast::Statement, ParseError> {
    parser::Parser::new(sql)?.parse_statement()
}
