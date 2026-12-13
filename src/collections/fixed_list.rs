//! The fixed-width core: a record of slots of `WIDTH` bytes, back to back.

use std::cmp::Ordering;
use std::fmt;
use std::iter::FusedIterator;
use std::marker::PhantomData;
use std::ops::{Bound, RangeBounds};

use super::codec::{Reader, edit};
use super::{Error, FixedWidth};
use crate::engine::{BlockStore, Edit, RecordKey, Snapshot};

/// The most bytes a search leaves to finish in memory, and the most an iterator reads
/// at once.
pub(super) const PIECE: usize = 4096;

/// A list of fixed-width elements in one record, in the order they were put in. It
/// keeps duplicates. The record is the elements' bytes back to back, and nothing else.
///
/// A descriptor: it holds the record's key and nothing else, costs nothing to make,
/// and every call takes what it works on. Reads take a [`Snapshot`]: a transaction, a
/// view, or a version of a tree in a merge. Edits take an [`Edit`]: a transaction, or
/// the tree a merge builds.
///
/// An index is good until the next edit of the list. Nothing checks that the record
/// holds elements of type `T`: a record whose length is not a whole number of slots is
/// [`Error::Malformed`], and any other mistake goes unseen.
pub struct FixedList<T> {
    key: RecordKey,
    slots: PhantomData<fn() -> T>,
}

impl<T> Clone for FixedList<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for FixedList<T> {}

impl<T> fmt::Debug for FixedList<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FixedList").field("key", &self.key).finish()
    }
}

/// Where a search ended: at an element that compared `Equal`, or where the element
/// belongs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Search {
    /// The first slot that compared `Equal`.
    Found(u64),
    /// The first slot that compared `Greater`, or the length: where the element
    /// belongs.
    Missing(u64),
}

impl Search {
    /// The index, found or not.
    pub fn index(self) -> u64 {
        match self {
            Search::Found(i) | Search::Missing(i) => i,
        }
    }

    pub fn is_found(self) -> bool {
        matches!(self, Search::Found(_))
    }
}

impl<T> FixedList<T> {
    pub const fn at(key: RecordKey) -> Self {
        Self {
            key,
            slots: PhantomData,
        }
    }

    pub const fn key(&self) -> RecordKey {
        self.key
    }
}

impl<T: FixedWidth> FixedList<T> {
    const W: u64 = {
        assert!(
            T::WIDTH > 0,
            "a fixed-width element takes at least one byte"
        );
        T::WIDTH as u64
    };

    /// The number of elements: one walk of the tree.
    pub fn len<S: Snapshot>(&self, s: &S) -> Result<u64, Error> {
        Ok(self.open(s)?.1)
    }

    /// Whether the list has no elements: one walk of the tree. An empty list is a
    /// missing record.
    pub fn is_empty<S: Snapshot>(&self, s: &S) -> Result<bool, Error> {
        Ok(self.len(s)? == 0)
    }

    /// The element at `index`, or `None` past the end.
    pub fn get<S: Snapshot>(&self, s: &S, index: u64) -> Result<Option<T>, Error> {
        let (mut reader, n) = self.open(s)?;
        if index >= n {
            return Ok(None);
        }
        Ok(Some(Self::read_slot(&mut reader, index)?))
    }

    /// Every element, in order. Opening the record is one walk of the tree; the
    /// iterator then reads forward in pieces of up to 4,096 bytes. It borrows the
    /// snapshot, so the list cannot be edited under it.
    pub fn iter<'s, S: Snapshot>(&self, s: &'s S) -> Result<FixedIter<'s, T, S::Store>, Error> {
        let (reader, n) = self.open(s)?;
        Ok(FixedIter::new(reader, 0, n))
    }

    /// The elements of a range of indexes, in order, read as [`iter`](Self::iter)
    /// reads. A range that ends past the length is [`Error::OutOfRange`]; one that
    /// starts past its end is empty.
    pub fn range<'s, S: Snapshot>(
        &self,
        s: &'s S,
        range: impl RangeBounds<u64>,
    ) -> Result<FixedIter<'s, T, S::Store>, Error> {
        let (reader, n) = self.open(s)?;
        let (start, end) = index_range(range, n)?;
        Ok(FixedIter::new(reader, start, end))
    }

    /// The elements of a range of indexes, last to first: what [`range`](Self::range)
    /// gives, reversed, read backward in pieces of up to 4,096 bytes. The range is
    /// refused as `range` refuses it.
    pub fn range_rev<'s, S: Snapshot>(
        &self,
        s: &'s S,
        range: impl RangeBounds<u64>,
    ) -> Result<FixedIter<'s, T, S::Store>, Error> {
        let (reader, n) = self.open(s)?;
        let (start, end) = index_range(range, n)?;
        let mut iter = FixedIter::new(reader, start, end);
        iter.backward = true;
        Ok(iter)
    }

    /// A binary search for the first element that does not compare `Less`: a lower
    /// bound. `cmp(element)` says how the element compares with what is searched for,
    /// as for `slice::binary_search_by`, and may fail, since it may read other records
    /// through the same snapshot.
    ///
    /// [`Search::Found`] if that element compares `Equal`, the first of them;
    /// [`Search::Missing`] with where the element belongs otherwise. It makes at most
    /// `ceil(log2(len + 1))` calls of `cmp`, each on one slot read at its offset, and
    /// once 4,096 bytes or less are left it reads them at once and goes on in memory.
    /// The comparator must agree with the order the elements are in. Nothing checks
    /// that.
    pub fn search_by<S: Snapshot>(
        &self,
        s: &S,
        cmp: impl FnMut(&T) -> Result<Ordering, Error>,
    ) -> Result<Search, Error> {
        let (mut reader, n) = self.open(s)?;
        Self::search_in(&mut reader, n, cmp)
    }

    /// A binary search for the first element that compares `Greater`: an upper bound.
    /// The length if none does. It reads as [`search_by`](Self::search_by) does.
    pub fn upper_bound_by<S: Snapshot>(
        &self,
        s: &S,
        cmp: impl FnMut(&T) -> Result<Ordering, Error>,
    ) -> Result<u64, Error> {
        let (mut reader, n) = self.open(s)?;
        Ok(Self::bound(&mut reader, 0, n, cmp, true)?.0)
    }

    /// Overwrites the element at `index`: a walk for the length, then one overwrite of
    /// its slot.
    pub fn set(&self, tx: &mut impl Edit, index: u64, value: &T) -> Result<(), Error> {
        let n = self.len_in(tx)?;
        if index >= n {
            return Err(Error::OutOfRange { index, len: n });
        }
        self.overwrite_slot(tx, index, 0, &encode(value))
    }

    /// Inserts `value` at `index`, from 0 to the length: one insert of its slot.
    pub fn insert_at(&self, tx: &mut impl Edit, index: u64, value: &T) -> Result<(), Error> {
        let n = self.len_in(tx)?;
        if index > n {
            return Err(Error::OutOfRange { index, len: n });
        }
        self.insert_slot(tx, index, &encode(value))
    }

    /// Removes the element at `index`, and returns it: one read and one delete. The
    /// record is gone once its last element is removed.
    pub fn remove_at(&self, tx: &mut impl Edit, index: u64) -> Result<T, Error> {
        let (mut reader, n) = self.open(&*tx)?;
        if index >= n {
            return Err(Error::OutOfRange { index, len: n });
        }
        let value = Self::read_slot(&mut reader, index)?;
        drop(reader);
        self.delete_slot(tx, index)?;
        Ok(value)
    }

    /// Adds `value` at the end, as an ordinary insert: in a `named` partition it
    /// conflicts with another client's change to the list, as any edit does. An
    /// `AppendLog` adds by explicit appends, which merge.
    pub fn push(&self, tx: &mut impl Edit, value: &T) -> Result<(), Error> {
        let n = self.len_in(tx)?;
        self.insert_slot(tx, n, &encode(value))
    }

    /// Opens the record, and checks that it is a whole number of slots.
    pub(super) fn open<'s, S: Snapshot>(
        &self,
        s: &'s S,
    ) -> Result<(Reader<'s, S::Store>, u64), Error> {
        let reader = Reader::open(s, self.key)?;
        let n = self.slots(reader.len())?;
        Ok((reader, n))
    }

    /// The number of slots in the record as it is in `tx`: one walk.
    fn len_in(&self, s: &impl Snapshot) -> Result<u64, Error> {
        self.slots(edit::len(s, self.key)?)
    }

    fn slots(&self, len: u64) -> Result<u64, Error> {
        if !len.is_multiple_of(Self::W) {
            return Err(Error::malformed(
                self.key,
                "a length that is not a whole number of slots",
            ));
        }
        Ok(len / Self::W)
    }

    pub(super) fn read_slot<B: BlockStore>(
        reader: &mut Reader<'_, B>,
        index: u64,
    ) -> Result<T, Error> {
        let bytes = reader.read_vec(index * Self::W, T::WIDTH)?;
        Ok(T::decode(&bytes))
    }

    /// Inserts a slot of encoded bytes at `index`, which the caller has checked.
    pub(super) fn insert_slot(
        &self,
        tx: &mut impl Edit,
        index: u64,
        bytes: &[u8],
    ) -> Result<(), Error> {
        debug_assert_eq!(bytes.len(), T::WIDTH);
        edit::insert(tx, self.key, index * Self::W, bytes)
    }

    /// Overwrites `bytes` from `within` bytes into the slot at `index`, which the
    /// caller has checked.
    pub(super) fn overwrite_slot(
        &self,
        tx: &mut impl Edit,
        index: u64,
        within: usize,
        bytes: &[u8],
    ) -> Result<(), Error> {
        debug_assert!(within + bytes.len() <= T::WIDTH);
        edit::overwrite(tx, self.key, index * Self::W + within as u64, bytes)
    }

    /// Deletes the slot at `index`, which the caller has checked.
    pub(super) fn delete_slot(&self, tx: &mut impl Edit, index: u64) -> Result<(), Error> {
        edit::delete(tx, self.key, index * Self::W, Self::W)
    }

    /// A lower bound over `n` slots, as [`search_by`](Self::search_by) says.
    pub(super) fn search_in<B: BlockStore>(
        reader: &mut Reader<'_, B>,
        n: u64,
        cmp: impl FnMut(&T) -> Result<Ordering, Error>,
    ) -> Result<Search, Error> {
        let (index, at) = Self::bound(reader, 0, n, cmp, false)?;
        Ok(if at == Some(Ordering::Equal) {
            Search::Found(index)
        } else {
            Search::Missing(index)
        })
    }

    /// The binary search over the slots `lo..hi`: the first that does not compare
    /// `Less` (`upper` false) or that compares `Greater` (`upper` true). Also how the
    /// slot it returns compared, if it is below `hi`: the comparison that last moved
    /// the top of the range is the one at the answer, so it needs no further read.
    pub(super) fn bound<B: BlockStore>(
        reader: &mut Reader<'_, B>,
        mut lo: u64,
        mut hi: u64,
        mut cmp: impl FnMut(&T) -> Result<Ordering, Error>,
        upper: bool,
    ) -> Result<(u64, Option<Ordering>), Error> {
        let w = Self::W;
        let mut at_hi = None;
        // The slots from `.0` on, once the range left was read at once.
        let mut in_memory: Option<(u64, Vec<u8>)> = None;
        while lo < hi {
            if in_memory.is_none() && (hi - lo).saturating_mul(w) <= PIECE as u64 {
                let bytes = reader.read_vec(lo * w, ((hi - lo) * w) as usize)?;
                in_memory = Some((lo, bytes));
            }
            let mid = lo + (hi - lo) / 2;
            let value = match &in_memory {
                Some((start, bytes)) => {
                    let at = ((mid - start) * w) as usize;
                    T::decode(&bytes[at..at + T::WIDTH])
                }
                None => Self::read_slot(reader, mid)?,
            };
            let ord = cmp(&value)?;
            let right = if upper {
                ord != Ordering::Greater
            } else {
                ord == Ordering::Less
            };
            if right {
                lo = mid + 1;
            } else {
                hi = mid;
                at_hi = Some(ord);
            }
        }
        Ok((lo, at_hi))
    }
}

/// The element's bytes. Every call but `at` and `key` reads `FixedList::W` or comes
/// here, so a type of width 0 fails to compile with any of them.
pub(super) fn encode<T: FixedWidth>(value: &T) -> Vec<u8> {
    let mut bytes = vec![0; FixedList::<T>::W as usize];
    value.encode(&mut bytes);
    bytes
}

/// The indexes `range` names in a list of `n`: `OutOfRange` if it ends past `n`, and
/// empty if it starts past its end.
fn index_range(range: impl RangeBounds<u64>, n: u64) -> Result<(u64, u64), Error> {
    let end = match range.end_bound() {
        Bound::Included(&i) if i >= n => return Err(Error::OutOfRange { index: i, len: n }),
        Bound::Included(&i) => i + 1,
        Bound::Excluded(&i) if i > n => return Err(Error::OutOfRange { index: i, len: n }),
        Bound::Excluded(&i) => i,
        Bound::Unbounded => n,
    };
    let start = match range.start_bound() {
        Bound::Included(&i) => i,
        Bound::Excluded(&i) => i.saturating_add(1),
        Bound::Unbounded => 0,
    };
    Ok((start.min(end), end))
}

/// The elements of a fixed-width collection, read in pieces of up to 4,096 bytes:
/// forward, or backward for [`FixedList::range_rev`]. Each item is a `Result`; after
/// an error it ends.
pub struct FixedIter<'a, T, B: BlockStore> {
    reader: Reader<'a, B>,
    /// The elements left are `next..end`: forward the next is `next`, backward the
    /// one before `end`.
    next: u64,
    end: u64,
    /// The piece read last, and where the next element is in it: forward the offset of
    /// its first byte, backward the offset just past its last.
    piece: Vec<u8>,
    at: usize,
    backward: bool,
    failed: bool,
    slots: PhantomData<fn() -> T>,
}

impl<'a, T: FixedWidth, B: BlockStore> FixedIter<'a, T, B> {
    pub(super) fn new(reader: Reader<'a, B>, start: u64, end: u64) -> Self {
        Self {
            reader,
            next: start,
            end,
            piece: Vec::new(),
            at: 0,
            backward: false,
            failed: false,
            slots: PhantomData,
        }
    }

    /// The element before `end`, reading the piece that ends at it when the one read
    /// last is used up.
    fn next_back_piece(&mut self) -> Option<Result<T, Error>> {
        if self.at == 0 {
            let per_piece = (PIECE / T::WIDTH).max(1) as u64;
            let count = per_piece.min(self.end - self.next);
            let offset = (self.end - count) * T::WIDTH as u64;
            match self.reader.read_vec(offset, count as usize * T::WIDTH) {
                Ok(piece) => self.piece = piece,
                Err(err) => {
                    self.failed = true;
                    return Some(Err(err));
                }
            }
            self.at = self.piece.len();
        }
        self.at -= T::WIDTH;
        let value = T::decode(&self.piece[self.at..self.at + T::WIDTH]);
        self.end -= 1;
        Some(Ok(value))
    }
}

impl<T: FixedWidth, B: BlockStore> Iterator for FixedIter<'_, T, B> {
    type Item = Result<T, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.next >= self.end {
            return None;
        }
        if self.backward {
            return self.next_back_piece();
        }
        if self.at >= self.piece.len() {
            let per_piece = (PIECE / T::WIDTH).max(1) as u64;
            let count = per_piece.min(self.end - self.next) as usize;
            let offset = self.next * T::WIDTH as u64;
            match self.reader.read_vec(offset, count * T::WIDTH) {
                Ok(piece) => self.piece = piece,
                Err(err) => {
                    self.failed = true;
                    return Some(Err(err));
                }
            }
            self.at = 0;
        }
        let value = T::decode(&self.piece[self.at..self.at + T::WIDTH]);
        self.at += T::WIDTH;
        self.next += 1;
        Some(Ok(value))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = if self.failed {
            0
        } else {
            self.end.saturating_sub(self.next)
        };
        (0, usize::try_from(left).ok())
    }
}

impl<T: FixedWidth, B: BlockStore> FusedIterator for FixedIter<'_, T, B> {}

impl<T, B: BlockStore> fmt::Debug for FixedIter<'_, T, B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FixedIter")
            .field("key", &self.reader.key())
            .field("next", &self.next)
            .field("end", &self.end)
            .field("backward", &self.backward)
            .finish_non_exhaustive()
    }
}
