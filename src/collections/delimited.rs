//! The delimited core: a record of entries, each bytes that hold no `0xFF`, then one
//! `0xFF`.

use std::cmp::Ordering;
use std::fmt;
use std::iter::FusedIterator;

use super::Error;
use super::codec::{Reader, edit};
use super::fixed_list::PIECE;
use crate::magoi::{Connector, LocalConnector, RecordKey, Snapshot, Tx};

/// The entry limit a `DelimitedList` has unless it is given another.
pub const DEFAULT_MAX_ENTRY_LEN: usize = 1024;

/// The byte that ends every entry.
const END: u8 = 0xFF;

/// How much a search reads at a time as it scans for the ends of an entry.
const SCAN: usize = 256;

const NO_FINAL_END: &str = "a delimited record that does not end in 0xFF";

/// A list of entries in one record, in an order the caller's comparator defines. Each
/// entry is bytes that hold no `0xFF`, followed by one `0xFF`; the record is the entries
/// back to back, and nothing else. It does not refuse duplicates, and has no count and
/// no access by position: a place is a byte offset, the start of an entry.
///
/// A descriptor, as a [`FixedList`](super::FixedList) is: it holds the record's key and
/// the entry limit, and every call takes the transaction or view it works on. An
/// offset is good until the next edit of the list.
///
/// The limit, [`max_entry_len`](Self::max_entry_len), is checked when an entry is put
/// in, and nowhere else: it is not stored, and a search never depends on it, so it may
/// change at any time. A search reads, each turn, the whole entry it lands in, so it
/// stays within the limit only if every insert kept it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DelimitedList {
    key: RecordKey,
    max_entry_len: usize,
}

/// Where a search ended: at an entry that compared `Equal`, or where the entry
/// belongs. The place is a byte offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntrySearch {
    /// The first entry that compared `Equal`, and its bytes.
    Found { offset: u64, entry: Vec<u8> },
    /// The first entry that compared `Greater`, or the record's length.
    Missing { offset: u64 },
}

impl EntrySearch {
    /// The offset, found or not.
    pub fn offset(&self) -> u64 {
        match self {
            EntrySearch::Found { offset, .. } | EntrySearch::Missing { offset } => *offset,
        }
    }

    pub fn is_found(&self) -> bool {
        matches!(self, EntrySearch::Found { .. })
    }
}

impl DelimitedList {
    pub const fn at(key: RecordKey) -> Self {
        Self {
            key,
            max_entry_len: DEFAULT_MAX_ENTRY_LEN,
        }
    }

    /// The same list with another limit on an entry's length, which counts its bytes
    /// without the `0xFF`. The default is [`DEFAULT_MAX_ENTRY_LEN`].
    pub const fn max_entry_len(self, limit: usize) -> Self {
        Self {
            max_entry_len: limit,
            ..self
        }
    }

    pub const fn key(&self) -> RecordKey {
        self.key
    }

    /// The limit on an entry's length.
    pub const fn entry_limit(&self) -> usize {
        self.max_entry_len
    }

    /// Whether the list has no entries: one walk of the tree. An empty list is a
    /// missing record.
    pub fn is_empty<S: Snapshot>(&self, s: &S) -> Result<bool, Error> {
        Ok(Reader::open(s, self.key)?.len() == 0)
    }

    /// A binary search for the first entry that does not compare `Less`: a lower bound.
    /// `cmp(entry)` says how the entry, without its `0xFF`, compares with what is
    /// searched for, and may fail, since it may read other records through the same
    /// snapshot.
    ///
    /// [`EntrySearch::Found`], with the entry, if that entry compares `Equal`;
    /// [`EntrySearch::Missing`] with where the entry belongs otherwise. Each turn lands
    /// on a byte, reads the whole entry that byte is in, scanning back and forward for
    /// `0xFF` in pieces of 256 bytes, and compares it. A record of `b` bytes takes at most
    /// `floor(log2(b)) + 1` turns, and a turn reads no more than its entry and two
    /// pieces. A record that does not end in `0xFF` is [`Error::Malformed`].
    pub fn search_by<S: Snapshot>(
        &self,
        s: &S,
        cmp: impl FnMut(&[u8]) -> Result<Ordering, Error>,
    ) -> Result<EntrySearch, Error> {
        let mut reader = Reader::open(s, self.key)?;
        search_in(&mut reader, cmp)
    }

    /// A binary search for the first entry that compares `Greater`: an upper bound, as
    /// an offset. The record's length if none does. It reads as
    /// [`search_by`](Self::search_by) does.
    pub fn upper_bound_by<S: Snapshot>(
        &self,
        s: &S,
        cmp: impl FnMut(&[u8]) -> Result<Ordering, Error>,
    ) -> Result<u64, Error> {
        let mut reader = Reader::open(s, self.key)?;
        Ok(bound(&mut reader, cmp, true)?.0)
    }

    /// The entry that starts at `offset`, without its `0xFF`, or `None` at the record's
    /// end. [`Error::NotAnEntry`] if `offset` is not an entry's start.
    pub fn get_at<S: Snapshot>(&self, s: &S, offset: u64) -> Result<Option<Vec<u8>>, Error> {
        let mut reader = Reader::open(s, self.key)?;
        check_start(&mut reader, offset)?;
        if offset == reader.len() {
            return Ok(None);
        }
        Ok(Some(read_entry(&mut reader, offset)?))
    }

    /// Each entry from `offset` on, with its offset, in order: `offset` may be the
    /// record's length, for none. The iterator reads forward in pieces of up to 4,096
    /// bytes, and borrows the snapshot.
    pub fn iter_from<'s, S: Snapshot>(
        &self,
        s: &'s S,
        offset: u64,
    ) -> Result<Entries<'s, S::Connector>, Error> {
        let mut reader = Reader::open(s, self.key)?;
        check_start(&mut reader, offset)?;
        Ok(Entries::new(reader, offset))
    }

    /// Inserts `entry` at `offset`, an entry's start or the record's length: one insert
    /// of the entry and its `0xFF`. [`Error::EntryTooLong`] over the limit, and
    /// [`Error::ReservedByte`] if it holds `0xFF`.
    pub fn insert_at<C: Connector>(
        &self,
        tx: &mut Tx<C>,
        offset: u64,
        entry: &[u8],
    ) -> Result<(), Error> {
        self.check_entry(entry)?;
        check_start(&mut Reader::open(&*tx, self.key)?, offset)?;
        self.insert_entry(tx, offset, entry)
    }

    /// Removes the entry that starts at `offset`, and returns it: one read of the entry
    /// and one delete. The record is gone once its last entry is removed.
    pub fn remove_at<C: Connector>(&self, tx: &mut Tx<C>, offset: u64) -> Result<Vec<u8>, Error> {
        let entry = self.entry_at(&*tx, offset)?;
        self.delete_entry(tx, offset, entry.len())?;
        Ok(entry)
    }

    /// Replaces the entry that starts at `offset` with `entry`, and returns the old one:
    /// a delete and an insert. The new entry must belong at the same place: nothing
    /// checks it.
    pub fn replace_at<C: Connector>(
        &self,
        tx: &mut Tx<C>,
        offset: u64,
        entry: &[u8],
    ) -> Result<Vec<u8>, Error> {
        self.check_entry(entry)?;
        let old = self.entry_at(&*tx, offset)?;
        self.delete_entry(tx, offset, old.len())?;
        self.insert_entry(tx, offset, entry)?;
        Ok(old)
    }

    /// Each entry from the first that does not compare `Less` on, with its offset: one
    /// search, then read forward from the same handle.
    pub(super) fn iter_by<'s, S: Snapshot>(
        &self,
        s: &'s S,
        cmp: impl FnMut(&[u8]) -> Result<Ordering, Error>,
    ) -> Result<Entries<'s, S::Connector>, Error> {
        let mut reader = Reader::open(s, self.key)?;
        let offset = search_in(&mut reader, cmp)?.offset();
        Ok(Entries::new(reader, offset))
    }

    /// The entry that starts at `offset`, which must not be the record's end.
    fn entry_at<S: Snapshot>(&self, s: &S, offset: u64) -> Result<Vec<u8>, Error> {
        let mut reader = Reader::open(s, self.key)?;
        check_start(&mut reader, offset)?;
        if offset == reader.len() {
            return Err(Error::NotAnEntry { offset });
        }
        read_entry(&mut reader, offset)
    }

    /// Refuses an entry over the limit or holding `0xFF`.
    pub(super) fn check_entry(&self, entry: &[u8]) -> Result<(), Error> {
        if entry.len() > self.max_entry_len {
            return Err(Error::EntryTooLong {
                len: entry.len(),
                limit: self.max_entry_len,
            });
        }
        if entry.contains(&END) {
            return Err(Error::ReservedByte);
        }
        Ok(())
    }

    /// Inserts `entry` and its `0xFF` at `offset`. The caller has checked both.
    pub(super) fn insert_entry<C: Connector>(
        &self,
        tx: &mut Tx<C>,
        offset: u64,
        entry: &[u8],
    ) -> Result<(), Error> {
        let mut bytes = Vec::with_capacity(entry.len() + 1);
        bytes.extend_from_slice(entry);
        bytes.push(END);
        edit::insert(tx, self.key, offset, &bytes)
    }

    /// Deletes the entry of `len` bytes, and its `0xFF`, that starts at `offset`.
    pub(super) fn delete_entry<C: Connector>(
        &self,
        tx: &mut Tx<C>,
        offset: u64,
        len: usize,
    ) -> Result<(), Error> {
        edit::delete(tx, self.key, offset, len as u64 + 1)
    }
}

/// A lower bound over the whole record, as [`DelimitedList::search_by`] says.
pub(super) fn search_in<C: Connector>(
    reader: &mut Reader<'_, C>,
    cmp: impl FnMut(&[u8]) -> Result<Ordering, Error>,
) -> Result<EntrySearch, Error> {
    Ok(match bound(reader, cmp, false)? {
        (offset, Some((Ordering::Equal, entry))) => EntrySearch::Found { offset, entry },
        (offset, _) => EntrySearch::Missing { offset },
    })
}

/// Where a search ended, and the entry there with how it compared, if any.
pub(super) type Landing = (u64, Option<(Ordering, Vec<u8>)>);

/// The binary search over the record's entries: the start of the first that does not
/// compare `Less` (`upper` false) or that compares `Greater` (`upper` true), or the
/// record's length. Also the entry there and how it compared, if it is below the end:
/// the comparison that last moved the top of the range is the one at the answer.
///
/// `lo` and `hi` are each an entry's start or the record's end, so the byte before
/// `hi` is always `0xFF`, and the forward scan from `mid` finds one before `hi`. The
/// entry compared holds `mid` and leaves the range whichever way the comparison goes,
/// so each turn at least halves it.
pub(super) fn bound<C: Connector>(
    reader: &mut Reader<'_, C>,
    mut cmp: impl FnMut(&[u8]) -> Result<Ordering, Error>,
    upper: bool,
) -> Result<Landing, Error> {
    check_end(reader)?;
    let (mut lo, mut hi) = (0, reader.len());
    let mut at_hi = None;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let (a, b, entry) = entry_around(reader, lo, mid, hi)?;
        let ord = cmp(&entry)?;
        let right = if upper {
            ord != Ordering::Greater
        } else {
            ord == Ordering::Less
        };
        if right {
            lo = b + 1;
        } else {
            hi = a;
            at_hi = Some((ord, entry));
        }
    }
    Ok((lo, at_hi))
}

/// The entry that holds the byte at `mid`, within `lo..hi`: its start `a`, the offset
/// `b` of its `0xFF`, and its bytes. It scans back from `mid` to the last `0xFF` before
/// it, or to `lo`, and forward from `mid` to the first `0xFF` at or after it, in pieces of
/// 256 bytes; a `0xFF` at `mid` itself ends the entry.
fn entry_around<C: Connector>(
    reader: &mut Reader<'_, C>,
    lo: u64,
    mid: u64,
    hi: u64,
) -> Result<(u64, u64, Vec<u8>), Error> {
    // Back: the pieces before `mid`, last first.
    let mut back = Vec::new();
    let mut a = lo;
    let mut end = mid;
    while end > lo {
        let start = end.saturating_sub(SCAN as u64).max(lo);
        let piece = reader.read_vec(start, (end - start) as usize)?;
        if let Some(p) = piece.iter().rposition(|&byte| byte == END) {
            a = start + p as u64 + 1;
            back.push(piece[p + 1..].to_vec());
            break;
        }
        back.push(piece);
        end = start;
    }
    let mut entry: Vec<u8> = back.into_iter().rev().flatten().collect();
    // Forward: from `mid` to the `0xFF`.
    let mut at = mid;
    loop {
        if at >= hi {
            return Err(Error::malformed(reader.key(), NO_FINAL_END));
        }
        let end = (at + SCAN as u64).min(hi);
        let piece = reader.read_vec(at, (end - at) as usize)?;
        if let Some(p) = piece.iter().position(|&byte| byte == END) {
            entry.extend_from_slice(&piece[..p]);
            return Ok((a, at + p as u64, entry));
        }
        entry.extend_from_slice(&piece);
        at = end;
    }
}

/// Fails unless the record is empty or ends in `0xFF`: one read of its last byte.
fn check_end<C: Connector>(reader: &mut Reader<'_, C>) -> Result<(), Error> {
    let len = reader.len();
    if len > 0 && reader.read_vec(len - 1, 1)?[0] != END {
        return Err(Error::malformed(reader.key(), NO_FINAL_END));
    }
    Ok(())
}

/// Fails unless `offset` is an entry's start or the record's end: 0, or the byte before
/// it is `0xFF` (one read).
fn check_start<C: Connector>(reader: &mut Reader<'_, C>, offset: u64) -> Result<(), Error> {
    let len = reader.len();
    if offset > len {
        return Err(Error::NotAnEntry { offset });
    }
    if offset > 0 && reader.read_vec(offset - 1, 1)?[0] != END {
        return Err(if offset == len {
            Error::malformed(reader.key(), NO_FINAL_END)
        } else {
            Error::NotAnEntry { offset }
        });
    }
    Ok(())
}

/// The entry that starts at `offset`, read forward in pieces of 256 bytes.
fn read_entry<C: Connector>(reader: &mut Reader<'_, C>, offset: u64) -> Result<Vec<u8>, Error> {
    let len = reader.len();
    let mut entry = Vec::new();
    let mut at = offset;
    while at < len {
        let end = (at + SCAN as u64).min(len);
        let piece = reader.read_vec(at, (end - at) as usize)?;
        if let Some(p) = piece.iter().position(|&byte| byte == END) {
            entry.extend_from_slice(&piece[..p]);
            return Ok(entry);
        }
        entry.extend_from_slice(&piece);
        at = end;
    }
    Err(Error::malformed(reader.key(), NO_FINAL_END))
}

/// The entries of a delimited collection from an offset on, each with its offset, read
/// forward in pieces of up to 4,096 bytes. Each item is a `Result`; after an error it
/// ends. A record that does not end in `0xFF` gives [`Error::Malformed`] where the last
/// entry should end.
pub struct Entries<'a, C: Connector = LocalConnector> {
    reader: Reader<'a, C>,
    /// The offset of the next entry.
    next: u64,
    /// Bytes read ahead, and where the next entry starts in them.
    buf: Vec<u8>,
    at: usize,
    failed: bool,
}

impl<'a, C: Connector> Entries<'a, C> {
    fn new(reader: Reader<'a, C>, offset: u64) -> Self {
        Self {
            reader,
            next: offset,
            buf: Vec::new(),
            at: 0,
            failed: false,
        }
    }

    pub(super) fn key(&self) -> RecordKey {
        self.reader.key()
    }

    fn next_entry(&mut self) -> Result<Option<(u64, Vec<u8>)>, Error> {
        let len = self.reader.len();
        loop {
            if let Some(p) = self.buf[self.at..].iter().position(|&byte| byte == END) {
                let entry = self.buf[self.at..self.at + p].to_vec();
                let offset = self.next;
                self.at += p + 1;
                self.next += p as u64 + 1;
                return Ok(Some((offset, entry)));
            }
            let read_to = self.next + (self.buf.len() - self.at) as u64;
            if read_to >= len {
                return if self.at == self.buf.len() {
                    Ok(None)
                } else {
                    Err(Error::malformed(self.key(), NO_FINAL_END))
                };
            }
            self.buf.drain(..self.at);
            self.at = 0;
            let n = (len - read_to).min(PIECE as u64) as usize;
            let piece = self.reader.read_vec(read_to, n)?;
            self.buf.extend_from_slice(&piece);
        }
    }
}

impl<C: Connector> Iterator for Entries<'_, C> {
    type Item = Result<(u64, Vec<u8>), Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        let item = self.next_entry().transpose();
        if matches!(item, Some(Err(_))) {
            self.failed = true;
        }
        item
    }
}

impl<C: Connector> FusedIterator for Entries<'_, C> {}

impl<C: Connector> fmt::Debug for Entries<'_, C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Entries")
            .field("key", &self.reader.key())
            .field("next", &self.next)
            .finish_non_exhaustive()
    }
}
