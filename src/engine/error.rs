//! The one error type of the client API.

use std::fmt;
use std::io;

use crate::block_store::BlockStoreError;
use crate::btree::BTreeError;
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
    /// edit was out of bounds. `Tx::commit` returns the first failed edit's, and sends
    /// nothing.
    Tree(BTreeError),
    /// The partition service could not be reached, or refused the request.
    Partition(PartitionError),
    /// The commit was not added. Its changes are lost: start again from `head`.
    Rejected { reason: CommitRejection, head: Head },
    /// [`Tx::adopt`](super::Tx::adopt) was given an upload whose stored bytes may be
    /// deleted already, because it was begun longer ago than uncommitted work is protected
    /// for ([`ReclaimConfig::unfinished_for`](super::ReclaimConfig::unfinished_for)). A new
    /// attempt with the same upload fails too: upload the bytes again.
    UploadExpired,
    /// No answer in time: the commit may or may not have been added.
    InDoubt(PendingCommit),
    /// Starting a system failed, or an [`io::Error`] that wraps no `Error` of this
    /// module came through a record handle.
    Io(io::Error),
    /// A data model's own refusal, such as a key the model reserves, passed through
    /// the shared interface ([`Snapshot`](super::Snapshot) and [`Edit`](super::Edit)).
    /// This module never makes one and never looks inside one: the model's
    /// documentation says what it holds, reached by `downcast_ref`.
    Model(Box<dyn std::error::Error + Send + Sync>),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Tree(err) => write!(f, "{err}"),
            Error::Partition(err) => write!(f, "{err}"),
            Error::Rejected { reason, head } => {
                write!(f, "commit rejected ({reason:?}), head {}", head.index)
            }
            Error::UploadExpired => write!(
                f,
                "the upload is too old to be stored, and its bytes must be uploaded again"
            ),
            Error::InDoubt(_) => write!(f, "the commit's outcome is not known"),
            Error::Io(err) => write!(f, "{err}"),
            Error::Model(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Tree(err) => Some(err),
            Error::Partition(err) => Some(err),
            Error::Io(err) => Some(err),
            Error::Model(err) => Some(err.as_ref()),
            _ => None,
        }
    }
}

impl From<BTreeError> for Error {
    fn from(err: BTreeError) -> Self {
        match err {
            BTreeError::Store(BlockStoreError::Reclaimed(_)) => {
                Error::Partition(PartitionError::Reclaimed)
            }
            err => Error::Tree(err),
        }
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
