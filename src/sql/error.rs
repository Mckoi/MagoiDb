//! The layer's errors.

use std::fmt;

use sqlparse::{ParseError, Span};

use crate::magoi;

/// Why a statement was refused, or failed.
#[derive(Debug)]
pub enum Error {
    /// The text does not parse. From [`prepare`](super::prepare) only.
    Parse(ParseError),
    /// The statement parses, and the layer does not run it: another statement, or a
    /// part of one it runs. `span` is the part's, and `None` for a whole statement or a
    /// part the tree gives no span (`DISTINCT`, `UNION`, a column list of `*` alone, as
    /// in `SELECT *, *`).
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
    /// A statement that contradicts itself, or asks for what the layer refuses to do.
    Invalid { what: &'static str, span: Span },
    /// Values given for parameters the statement does not have.
    Parameters { expected: usize, given: usize },
    /// What `tables` or the layers below it returned. `tables::Error::of` finds the
    /// model's own error inside.
    Db(magoi::Error),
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
    /// An unquoted name that matches several stored names that differ only in ASCII
    /// case, none of them spelled as written: only names made through the Rust API can
    /// be so.
    Ambiguous,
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

impl From<magoi::Error> for Error {
    fn from(err: magoi::Error) -> Self {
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
                    NameError::Ambiguous => {
                        write!(f, "{name:?} matches several names that differ only in case")
                    }
                }?;
                write!(f, " at byte {}", span.start)
            }
            Error::Invalid { what, span } => write!(f, "{what} at byte {}", span.start),
            Error::Parameters { expected, given } => write!(
                f,
                "{given} values given for a statement of {expected} parameters"
            ),
            Error::Db(err) => write!(f, "{err}"),
        }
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
