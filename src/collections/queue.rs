//! Collections in arrival order, `Queue` and `AppendLog`, and `Sequence`.

use std::fmt;
use std::ops::RangeBounds;

use super::codec::{Reader, edit};
use super::fixed_list::encode;
use super::{Error, FixedIter, FixedList, FixedWidth};
use crate::magoi::{Connector, RecordKey, Snapshot, Tx};

/// A queue of fixed-width elements: pushed at the end, popped at the front. Each call
/// is one walk of the tree, and an edit adds one edit; popping deletes the front slot,
/// which moves nothing.
pub struct Queue<T> {
    list: FixedList<T>,
}

/// A log of fixed-width elements, added at the end by explicit appends
/// (`Tx::append`): in a `records` partition, appends by two clients merge, and the
/// later commit's elements land after the earlier's. The tree stores each commit's
/// appends as leaves of their own, which `Tx::compact` on the record's key packs; the
/// log has no call for that, since its cost grows with the part of the record it
/// rewrites.
///
/// `append` reads nothing, so it does not check the record: a malformed one is found
/// by the next read.
pub struct AppendLog<T> {
    list: FixedList<T>,
}

macro_rules! descriptor {
    ($name:ident) => {
        impl<T> Clone for $name<T> {
            fn clone(&self) -> Self {
                *self
            }
        }

        impl<T> Copy for $name<T> {}

        impl<T> fmt::Debug for $name<T> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($name))
                    .field("key", &self.list.key())
                    .finish()
            }
        }

        impl<T> $name<T> {
            pub const fn at(key: RecordKey) -> Self {
                Self {
                    list: FixedList::at(key),
                }
            }

            pub const fn key(&self) -> RecordKey {
                self.list.key()
            }
        }
    };
}

descriptor!(Queue);
descriptor!(AppendLog);

impl<T: FixedWidth> Queue<T> {
    /// Adds `value` at the end, as an ordinary insert.
    pub fn push<C: Connector>(&self, tx: &mut Tx<C>, value: &T) -> Result<(), Error> {
        self.list.push(tx, value)
    }

    /// Removes the element at the front and returns it, or `None` if the queue is empty.
    pub fn pop<C: Connector>(&self, tx: &mut Tx<C>) -> Result<Option<T>, Error> {
        let (mut reader, n) = self.list.open(&*tx)?;
        if n == 0 {
            return Ok(None);
        }
        let value = FixedList::<T>::read_slot(&mut reader, 0)?;
        drop(reader);
        self.list.delete_slot(tx, 0)?;
        Ok(Some(value))
    }

    /// The element at the front, or `None` if the queue is empty.
    pub fn peek<S: Snapshot>(&self, s: &S) -> Result<Option<T>, Error> {
        self.list.get(s, 0)
    }

    pub fn len<S: Snapshot>(&self, s: &S) -> Result<u64, Error> {
        self.list.len(s)
    }

    pub fn is_empty<S: Snapshot>(&self, s: &S) -> Result<bool, Error> {
        self.list.is_empty(s)
    }
}

impl<T: FixedWidth> AppendLog<T> {
    /// Adds `value` at the end as an explicit append. It reads nothing.
    pub fn append<C: Connector>(&self, tx: &mut Tx<C>, value: &T) -> Result<(), Error> {
        edit::append(tx, self.list.key(), &encode(value))
    }

    /// The element at `index`, or `None` past the end.
    pub fn get<S: Snapshot>(&self, s: &S, index: u64) -> Result<Option<T>, Error> {
        self.list.get(s, index)
    }

    pub fn len<S: Snapshot>(&self, s: &S) -> Result<u64, Error> {
        self.list.len(s)
    }

    pub fn is_empty<S: Snapshot>(&self, s: &S) -> Result<bool, Error> {
        self.list.is_empty(s)
    }

    /// Every element, in order, as [`FixedList::iter`] reads them.
    pub fn iter<'s, S: Snapshot>(&self, s: &'s S) -> Result<FixedIter<'s, T, S::Connector>, Error> {
        self.list.iter(s)
    }

    /// The elements of a range of indexes, as [`FixedList::range`] reads them.
    pub fn range<'s, S: Snapshot>(
        &self,
        s: &'s S,
        range: impl RangeBounds<u64>,
    ) -> Result<FixedIter<'s, T, S::Connector>, Error> {
        self.list.range(s, range)
    }
}

/// A counter in a record of 8 bytes, a big-endian `u64`. A missing record counts as 0,
/// so the first number `next` returns is 1.
///
/// In a `records` partition two transactions that take a number from one sequence
/// conflict, and `transact` runs the second again: numbers are never given twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sequence {
    key: RecordKey,
}

impl Sequence {
    pub const fn at(key: RecordKey) -> Self {
        Self { key }
    }

    pub const fn key(&self) -> RecordKey {
        self.key
    }

    /// Adds 1 to the number, stores it and returns it. [`Error::Overflow`] at
    /// `u64::MAX`.
    pub fn next<C: Connector>(&self, tx: &mut Tx<C>) -> Result<u64, Error> {
        let next = self.current(&*tx)?.checked_add(1).ok_or(Error::Overflow)?;
        edit::put(tx, self.key, &next.to_be_bytes())?;
        Ok(next)
    }

    /// The number: the last that `next` returned, or 0.
    pub fn current<S: Snapshot>(&self, s: &S) -> Result<u64, Error> {
        let mut reader = Reader::open(s, self.key)?;
        match reader.len() {
            0 => Ok(0),
            8 => {
                let bytes = reader.read_vec(0, 8)?;
                Ok(u64::from_be_bytes(bytes.try_into().expect("8 bytes")))
            }
            _ => Err(Error::malformed(self.key, "a sequence is 8 bytes")),
        }
    }
}
