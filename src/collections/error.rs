//! The one error type of the collections.

use std::fmt;
use std::io;

use crate::engine::{self, RecordKey};

/// Why a call of a collection failed.
///
/// A rejection or a commit in doubt comes back from a commit, or a commit loop of the
/// caller's own, as [`Error::Engine`], since a loop needs only `From<engine::Error>` of
/// its closure's error.
#[derive(Debug)]
pub enum Error {
    /// Anything the client API reported.
    Engine(engine::Error),
    /// The record is not what this class stores: a length that is not a whole number
    /// of slots, a delimited record that does not end in `0xFF`, an entry that is not
    /// UTF-8, and so on. `why` says which.
    Malformed { key: RecordKey, why: &'static str },
    /// An entry longer than the collection's limit, which counts its bytes without the
    /// `0xFF` that ends it.
    EntryTooLong { len: usize, limit: usize },
    /// An entry given to a `DelimitedList` holds `0xFF`.
    ReservedByte,
    /// An index past the end of a fixed-width collection.
    OutOfRange { index: u64, len: u64 },
    /// An offset given to a `DelimitedList` is not the start of an entry.
    NotAnEntry { offset: u64 },
    /// A `Sequence` at its last number.
    Overflow,
}

impl Error {
    pub(super) fn malformed(key: RecordKey, why: &'static str) -> Self {
        Error::Malformed { key, why }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Engine(err) => write!(f, "{err}"),
            Error::Malformed { key, why } => write!(f, "record {key} is malformed: {why}"),
            Error::EntryTooLong { len, limit } => {
                write!(f, "an entry of {len} bytes is over the limit of {limit}")
            }
            Error::ReservedByte => write!(f, "an entry holds the byte 0xFF"),
            Error::OutOfRange { index, len } => {
                write!(f, "index {index} is out of range for a length of {len}")
            }
            Error::NotAnEntry { offset } => write!(f, "offset {offset} is not an entry's start"),
            Error::Overflow => write!(f, "the sequence is at its last number"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Engine(err) => Some(err),
            _ => None,
        }
    }
}

impl From<engine::Error> for Error {
    fn from(err: engine::Error) -> Self {
        Error::Engine(err)
    }
}

/// Through [`engine::Error`], which gives back an error of its own that a record handle
/// wrapped.
impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Error::Engine(engine::Error::from(err))
    }
}
