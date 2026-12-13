//! The layer's errors.

use std::fmt;

use sqlparse::{ParseError, Span};

use crate::engine::{self, StopReason};
use crate::model::tables::Type;

/// Why a statement was refused, or failed.
#[derive(Debug)]
pub enum Error {
    /// The text does not parse. From [`prepare`](super::prepare) only.
    Parse(ParseError),
    /// The statement parses, and the layer does not run it: another statement, or a
    /// part of one it runs. `span` is the part's, and `None` for a whole statement or a
    /// part the tree gives no span (`DISTINCT`, a column list of `*` alone, as in `SELECT
    /// *, *`).
    Unsupported {
        what: &'static str,
        span: Option<Span>,
    },
    /// A name that cannot be used, as written in the statement, and its span.
    Name {
        kind: NameError,
        name: String,
        span: Span,
    },
    /// A statement that contradicts itself, or asks for what the layer refuses to do: a
    /// `LIMIT` or an `OFFSET` below zero or NULL among them, and of `ALTER TABLE` a NOT
    /// NULL column added with no fill, or a `DROP` of a column an index names.
    Invalid { what: &'static str, span: Span },
    /// An expression of the wrong type, found when the plan is made. `what` says what
    /// was wanted (`` `WHERE` takes a BOOLEAN ``, `` `=` takes two values of one type
    /// ``, `a cast of BLOB to INTEGER`). `found` is the types of the operands the
    /// check looked at, in order, `None` for an untyped NULL: the one operand that is
    /// wrong, at its span, or the two that disagree, at the whole form's.
    Type {
        what: &'static str,
        found: Vec<Option<Type>>,
        span: Span,
    },
    /// A value that cannot be computed, found when a row reaches it, or for a `LIMIT`,
    /// an `OFFSET` or an `ALTER TABLE`'s `DEFAULT` when the plan is made: `integer
    /// overflow`, `division by zero`, a cast whose value does not convert. The span is the
    /// form's.
    Evaluation { what: &'static str, span: Span },
    /// A parameter of the statement with no value, or a value no parameter used.
    /// `name` is the parameter as numbered or named (`?2`, `:a`); `span` is the
    /// parameter's for [`ParameterError::NoValue`], and `None` for
    /// [`ParameterError::Unused`].
    Parameter {
        kind: ParameterError,
        name: String,
        span: Option<Span>,
    },
    /// What `tables` or the layers below it returned. `tables::Error::of` finds the
    /// model's own error inside.
    Db(engine::Error),
    /// The statement's flag was set ([`execute_with`](super::execute_with)), and why. It
    /// changed nothing, or it has ended its transaction
    /// ([`tables::Tx::is_ended`](crate::model::tables::Tx::is_ended)).
    Stopped(StopReason),
}

/// What is wrong with a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameError {
    NoTable,
    TableExists,
    NoIndex,
    IndexExists,
    NoColumn,
    DuplicateColumn,
    NoCollation,
    NoSchema,
    /// A name the table of functions lacks: `f(x)` for an `f` the layer does not know.
    NoFunction,
    /// An unquoted name that matches several stored names that differ only in ASCII
    /// case, none of them spelled as written: only names made through the Rust API can
    /// be so.
    Ambiguous,
}

/// What is wrong with a parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParameterError {
    /// A parameter of the statement that no value is given for.
    NoValue,
    /// A value given that no parameter of the statement uses: the first such, by
    /// number and then named ones in the order given. A gap in the numbers is one:
    /// with `?1` and `?3` and three values, `?2` is unused.
    Unused,
}

impl Error {
    /// A [`Error::Name`] for the name `name` as written, at `span`.
    pub(crate) fn name(kind: NameError, name: &str, span: Span) -> Self {
        Error::Name {
            kind,
            name: name.to_string(),
            span,
        }
    }
}

impl From<engine::Error> for Error {
    fn from(err: engine::Error) -> Self {
        Error::Db(err)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Parse(err) => write!(f, "{err}"),
            Error::Unsupported { what, span } => {
                write!(f, "not supported: {what}")?;
                if let Some(span) = span {
                    write!(f, " at byte {}", span.start)?;
                }
                Ok(())
            }
            Error::Name { kind, name, span } => {
                match kind {
                    NameError::NoTable => write!(f, "no table {name:?}"),
                    NameError::TableExists => write!(f, "the table {name:?} exists"),
                    NameError::NoIndex => write!(f, "no index {name:?}"),
                    NameError::IndexExists => write!(f, "the index {name:?} exists"),
                    NameError::NoColumn => write!(f, "no column {name:?}"),
                    NameError::DuplicateColumn => write!(f, "two columns named {name:?}"),
                    NameError::NoCollation => write!(f, "no collation {name:?}"),
                    NameError::NoSchema => write!(f, "no schema {name:?}"),
                    NameError::NoFunction => write!(f, "no function {name:?}"),
                    NameError::Ambiguous => {
                        write!(f, "{name:?} matches several names that differ only in case")
                    }
                }?;
                write!(f, " at byte {}", span.start)
            }
            Error::Invalid { what, span } => write!(f, "{what} at byte {}", span.start),
            Error::Type { what, found, span } => {
                let found: Vec<&str> = found.iter().map(|t| type_name(*t)).collect();
                write!(
                    f,
                    "{what}, found {} at byte {}",
                    found.join(" and "),
                    span.start
                )
            }
            Error::Evaluation { what, span } => write!(f, "{what} at byte {}", span.start),
            Error::Parameter { kind, name, span } => {
                match kind {
                    ParameterError::NoValue => write!(f, "no value for the parameter {name}"),
                    ParameterError::Unused => {
                        write!(f, "a value for {name}, which the statement does not use")
                    }
                }?;
                if let Some(span) = span {
                    write!(f, " at byte {}", span.start)?;
                }
                Ok(())
            }
            Error::Db(err) => write!(f, "{err}"),
            Error::Stopped(why) => write!(f, "stopped: {why}"),
        }
    }
}

/// A type's name as SQL writes it, or `NULL` for an untyped NULL.
fn type_name(ty: Option<Type>) -> &'static str {
    match ty {
        None => "NULL",
        Some(Type::Integer) => "INTEGER",
        Some(Type::Real) => "REAL",
        Some(Type::Text) => "TEXT",
        Some(Type::Blob) => "BLOB",
        Some(Type::Boolean) => "BOOLEAN",
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Parse(err) => Some(err),
            Error::Db(err) => Some(err),
            _ => None,
        }
    }
}
