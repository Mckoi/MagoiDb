//! The one error type of the client API.

use std::fmt;
use std::io;

use crate::btree::{BTreeError, RecordKey};
use crate::partition::{CommitError, CommitRejection, Head, PartitionError, PendingCommit};

/// Why a call of the client API failed.
///
/// A commit can fail in three ways that need different handling: [`Rejected`] lost
/// the changes and the caller starts again from `head`; [`InDoubt`] may or may not
/// have been added and must be resumed with
/// [`Partition::resume`](super::Partition::resume), never redone; and a [`Tree`]
/// error from the flush never reached the partition service.
///
/// [`Rejected`]: Error::Rejected
/// [`InDoubt`]: Error::InDoubt
/// [`Tree`]: Error::Tree
#[derive(Debug)]
pub enum Error {
    /// The transaction's tree failed: a block could not be read or written, or an
    /// edit was out of bounds.
    Tree(BTreeError),
    /// The partition service could not be reached, or refused the request.
    Partition(PartitionError),
    /// An edit named a system key, or `put_system` a key it may not write.
    SystemKey(RecordKey),
    /// The commit was not added. Its changes are lost: start again from `head`.
    Rejected { reason: CommitRejection, head: Head },
    /// No answer in time: the commit may or may not have been added.
    InDoubt(PendingCommit),
    /// Starting a system failed, or an [`io::Error`] that wraps no `Error` of this
    /// module came through a record handle.
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Tree(err) => write!(f, "{err}"),
            Error::Partition(err) => write!(f, "{err}"),
            Error::SystemKey(key) => write!(f, "{key} is a system key"),
            Error::Rejected { reason, head } => {
                write!(f, "commit rejected ({reason:?}), head {}", head.index)
            }
            Error::InDoubt(_) => write!(f, "the commit's outcome is not known"),
            Error::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Tree(err) => Some(err),
            Error::Partition(err) => Some(err),
            Error::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<BTreeError> for Error {
    fn from(err: BTreeError) -> Self {
        Error::Tree(err)
    }
}

impl From<PartitionError> for Error {
    fn from(err: PartitionError) -> Self {
        Error::Partition(err)
    }
}

impl From<CommitError> for Error {
    fn from(err: CommitError) -> Self {
        match err {
            CommitError::Rejected { reason, head } => Error::Rejected { reason, head },
            CommitError::InDoubt(pending) => Error::InDoubt(pending),
            CommitError::Partition(err) => Error::Partition(err),
        }
    }
}

/// Gives back the `Error` inside an [`io::Error`] that a record handle made, so that
/// `?` on a handle's `Read`, `Write` or `Seek` call keeps the error it wraps. Any other
/// becomes [`Error::Io`].
impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        if err.get_ref().is_some_and(|inner| inner.is::<Error>()) {
            let inner = err.into_inner().expect("checked above");
            return *inner.downcast::<Error>().expect("checked above");
        }
        Error::Io(err)
    }
}

impl From<Error> for io::Error {
    /// Wraps the error, unless it is an [`Error::Io`], whose own error is given back.
    fn from(err: Error) -> Self {
        match err {
            Error::Io(err) => err,
            err => io::Error::other(err),
        }
    }
}
