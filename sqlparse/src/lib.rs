//! Parses a simplified SQL dialect into an [`ast`].

pub mod ast;
mod error;
mod lexer;
mod parser;
mod span;

pub use error::ParseError;
pub use span::Span;

/// Parses a single SQL statement, optionally terminated by `;`.
///
/// ```
/// use sqlparse::ast::{SelectItem, Statement, TableRef};
///
/// match sqlparse::parse("SELECT * FROM users WHERE age >= 18")? {
///     Statement::Query(query) => {
///         let select = query.select;
///         assert_eq!(select.projection, [SelectItem::Wildcard]);
///         let [users] = select.from.as_slice() else { panic!("expected one table") };
///         assert!(matches!(&users.table, TableRef::Table { name, .. } if &*name.name == "users"));
///         assert!(users.joins.is_empty());
///         assert!(select.selection.is_some());
///     }
/// }
/// # Ok::<(), sqlparse::ParseError>(())
/// ```
pub fn parse(sql: &str) -> Result<ast::Statement, ParseError> {
    parser::Parser::new(sql)?.parse_statement()
}
