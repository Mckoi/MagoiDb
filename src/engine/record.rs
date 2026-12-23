//! Record handles: one record of a transaction or view, with a position, read, written
//! and moved through the `std::io` traits.

use std::fmt;
use std::io::{self, Read, Seek, SeekFrom, Write};

use super::tx::EditKind;
use super::{BlockStore, Connector, Error, LocalConnector, Store, Tx};
use crate::btree::{self, BTree, BTreeError, Cursor, RecordKey};

/// Where a seek lands, or `InvalidInput` for a position before the start or past
/// `u64::MAX`. The position is left alone when it fails.
fn seek_target(from: SeekFrom, position: u64, len: u64) -> io::Result<u64> {
    let target = match from {
        SeekFrom::Start(n) => Some(n),
        SeekFrom::End(d) => len.checked_add_signed(d),
        SeekFrom::Current(d) => position.checked_add_signed(d),
    };
    target.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "a seek before the start of the record",
        )
    })
}

/// Moves `position` to what `found` gives, if anything.
fn moved(position: &mut u64, found: Option<u64>) -> Option<u64> {
    if let Some(found) = found {
        *position = found;
    }
    found
}

/// A read-only handle on one record of a [`Snapshot`](super::Snapshot): a transaction,
/// a view, or a version of a tree in a merge function. `S` is the block store the tree
/// reads from.
///
/// It learns the record's length when it opens, and nothing can change the record
/// while it is open, so seeking from the end costs no walk. A read past the end
/// returns `Ok(0)`. It reads through a [`Cursor`], so reads that go on from one another
/// read each branch and leaf once, and [`seek_data`](Self::seek_data) and
/// [`seek_hole`](Self::seek_hole) find the record's holes without reading a leaf.
/// [`next_record`](Self::next_record) moves the handle on to the next record in key order.
pub struct Record<'a, S: BlockStore> {
    tree: &'a BTree<S>,
    cursor: Cursor,
    position: u64,
    /// The highest key that [`next_record`](Self::next_record) goes on to.
    last: RecordKey,
}

/// The end of a handle that goes on to any record.
const LAST: RecordKey = RecordKey::from_u128(u128::MAX);

impl<'a, S: BlockStore> Record<'a, S> {
    /// A handle on the record in `tree`'s working tree, pending changes included.
    pub(crate) fn open(tree: &'a BTree<S>, key: RecordKey) -> Result<Self, Error> {
        Ok(Self {
            tree,
            cursor: tree.cursor(key)?,
            position: 0,
            last: LAST,
        })
    }

    /// A handle on the record as of the stored version `at`.
    pub(crate) fn open_at(
        tree: &'a BTree<S>,
        at: btree::Snapshot,
        key: RecordKey,
    ) -> Result<Self, Error> {
        Ok(Self {
            tree,
            cursor: tree.cursor_at(at, key)?,
            position: 0,
            last: LAST,
        })
    }

    /// A handle on the first record whose key is `key` or above, as of the stored version
    /// `at`, or in the working tree if `at` is `None`. `None` if there is no such record.
    pub(crate) fn open_from(
        tree: &'a BTree<S>,
        at: Option<btree::Snapshot>,
        key: RecordKey,
    ) -> Result<Option<Self>, Error> {
        let cursor = match at {
            None => tree.cursor_from(key)?,
            Some(at) => tree.cursor_from_at(at, key)?,
        };
        Ok(cursor.map(|cursor| Self {
            tree,
            cursor,
            position: 0,
            last: LAST,
        }))
    }

    /// The same handle, which goes on to no record above `last`: for a model whose handle
    /// leaves out keys it reserves.
    pub(crate) fn ending_at(self, last: RecordKey) -> Self {
        Self { last, ..self }
    }

    /// Moves on to the next record in key order, at position 0, and returns whether there
    /// is one. If not, the handle stays as it was, as it does if a read fails.
    ///
    /// The models of this crate leave out the keys they reserve here too, as their
    /// [`keys`](super::Snapshot::keys) does. A model written outside it cannot: a handle it
    /// gives goes on through every record of the tree, whatever its `keys` leaves out, so its
    /// caller looks at each [`key`](Self::key) and stops at one the model reserves.
    ///
    /// It goes on along the handle's path in the tree, so going through many records this
    /// way reads each branch and leaf once, where opening each reads the way to it from
    /// the root.
    pub fn next_record(&mut self) -> Result<bool, Error> {
        let moved = self.cursor.next_record_to(self.tree, self.last)?;
        if moved {
            self.position = 0;
        }
        Ok(moved)
    }

    pub fn key(&self) -> RecordKey {
        self.cursor.key()
    }

    /// The record's length. 0 for a missing record.
    pub fn len(&self) -> u64 {
        self.cursor.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Moves to the first byte at or after `from` that is stored in a leaf rather than
    /// a hole, and returns it, as `SEEK_DATA` in Linux `lseek` does. `None`, and the
    /// position left as it was, if no stored bytes follow `from`. It reads no leaf.
    ///
    /// Holes are as the tree stores them: a short hole may be stored as zeros once
    /// committed, and then counts as data.
    pub fn seek_data(&mut self, from: u64) -> Result<Option<u64>, Error> {
        let found = self.cursor.next_data(self.tree, from)?;
        Ok(moved(&mut self.position, found))
    }

    /// Moves to the first byte at or after `from` in a hole, or to the record's end,
    /// which counts as one, and returns it, as `SEEK_HOLE` in Linux `lseek` does.
    /// `None`, and the position left as it was, if `from` is at or past the end. It
    /// reads no leaf, and holes are as for [`seek_data`](Self::seek_data).
    pub fn seek_hole(&mut self, from: u64) -> Result<Option<u64>, Error> {
        let found = self.cursor.next_hole(self.tree, from)?;
        Ok(moved(&mut self.position, found))
    }
}

impl<S: BlockStore> fmt::Debug for Record<'_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Record")
            .field("key", &self.key())
            .field("position", &self.position)
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

impl<S: BlockStore> Read for Record<'_, S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self
            .cursor
            .read(self.tree, self.position, buf)
            .map_err(Error::from)?;
        self.position += n as u64;
        Ok(n)
    }
}

impl<S: BlockStore> Seek for Record<'_, S> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.position = seek_target(from, self.position, self.len())?;
        Ok(self.position)
    }
}

/// A handle that reads and writes one record of a transaction. It borrows the
/// transaction exclusively, so it is the only one open, and it is gone before
/// `commit`.
///
/// `Write` overwrites and extends at the end, as for a file; inserting, deleting and
/// holes are methods of their own. Seeking past the end is allowed: a write there
/// first opens a hole, which reads as zeros and costs no space.
///
/// Writes that continue each other are gathered, up to `write_buffer` bytes, and
/// applied as one edit when a write does not continue the run, when the buffer is
/// full, and before a read, an edit by method, `flush` or [`finish`](Self::finish).
/// A seek only moves the position. A handle dropped with bytes still gathered applies
/// them; `finish` does the same and reports a failure directly, and is what code should
/// normally call.
///
/// A write at the end is an ordinary change of the record, as for
/// [`Tx::insert`]: [`append`](Self::append) is the explicit append, which merges with
/// other clients' appends. Its bytes are gathered the same way, as a run of their own.
///
/// If applying the gathered bytes fails, they are dropped, and a position at their end
/// goes back to where they started, so it is never past bytes that were not written.
/// After any failed edit the handle reads the record's length again, since an edit
/// applied in pieces may have left some of them. **Any failed edit, applying gathered
/// bytes included, fails the transaction's `commit`**, which returns the first such
/// error: what the edit left cannot be committed, however the error was handled, and
/// one a dropped handle meets reaches no caller but `commit`.
///
/// It reads through a [`Cursor`], as a [`Record`] does. An edit changes the tree, so
/// the first read after one finds its place in the tree again.
pub struct RecordMut<'a, C: Connector = LocalConnector> {
    tx: &'a mut Tx<C>,
    key: RecordKey,
    cursor: Cursor,
    position: u64,
    /// The record's length in the tree, without the gathered bytes.
    applied: u64,
    /// Where the gathered run starts. It is never past `applied`.
    run_start: u64,
    run: Vec<u8>,
    /// Whether the gathered run is of appended bytes, which start at `applied`.
    appending: bool,
    capacity: usize,
    /// Whether `applied` may be wrong: an edit failed, and so did reading the length
    /// again. The next operation reads it first.
    pub(super) stale: bool,
    /// Runs and edits applied to the tree, for the tests.
    #[cfg(test)]
    pub(super) edits: usize,
}

impl<'a, C: Connector> RecordMut<'a, C> {
    pub(super) fn open(tx: &'a mut Tx<C>, key: RecordKey) -> Result<Self, Error> {
        let cursor = tx.tree().cursor(key)?;
        let applied = cursor.len();
        let capacity = tx.partition().engine.inner.settings.write_buffer;
        Ok(Self {
            tx,
            key,
            cursor,
            position: 0,
            applied,
            run_start: 0,
            run: Vec::new(),
            appending: false,
            capacity,
            stale: false,
            #[cfg(test)]
            edits: 0,
        })
    }

    pub fn key(&self) -> RecordKey {
        self.key
    }

    /// The record's length, the gathered bytes included. After a failed edit whose
    /// length could not be read again, it is the last length known until the next
    /// operation reads it.
    pub fn len(&self) -> u64 {
        if self.run.is_empty() {
            self.applied
        } else {
            self.applied.max(self.run_end())
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Inserts `bytes` at the position, and moves past them. Past the end, a hole
    /// fills the gap first.
    pub fn insert(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.prepare()?;
        if bytes.is_empty() {
            return Ok(());
        }
        self.reach_position()?;
        self.edit(|tree, key, at| tree.write(key, at, bytes))?;
        self.applied += bytes.len() as u64;
        self.position += bytes.len() as u64;
        Ok(())
    }

    /// Removes `n` bytes from the position, which must all be in the record. The
    /// position stays.
    pub fn delete(&mut self, n: u64) -> Result<(), Error> {
        self.prepare()?;
        if n == 0 {
            return Ok(());
        }
        self.edit(|tree, key, at| tree.replace(key, at, n, &[]))?;
        self.applied -= n;
        Ok(())
    }

    /// Inserts `n` zero bytes at the position as a hole, which costs no space, and
    /// moves past them.
    pub fn insert_zeros(&mut self, n: u64) -> Result<(), Error> {
        self.prepare()?;
        if n == 0 {
            return Ok(());
        }
        self.reach_position()?;
        let amount = i64::try_from(n).map_err(|_| self.tx.failed(BTreeError::TooLarge))?;
        self.edit(|tree, key, at| tree.shift(key, at, amount))?;
        self.applied += n;
        self.position += n;
        Ok(())
    }

    /// Cuts the record to `len` bytes, or extends it to `len` with a hole. The
    /// position stays. A record cut to nothing is gone.
    pub fn truncate(&mut self, len: u64) -> Result<(), Error> {
        self.prepare()?;
        let applied = self.applied;
        if len < applied {
            self.edit_at(len, |tree, key, at| {
                tree.replace(key, at, applied - len, &[])
            })?;
        } else if len > applied {
            self.open_hole(len)?;
        }
        self.applied = len;
        Ok(())
    }

    /// Adds `bytes` at the record's end, wherever the position is, as an explicit
    /// append, which a model may merge with other clients' appends, as
    /// [`Tx::append`] does. It first applies gathered writes, so a write at the end
    /// followed by an append is an ordinary change. Appended bytes are gathered as
    /// writes are, up to `write_buffer`, and applied as one append; `len` counts them.
    /// The position is left at the record's end.
    pub fn append(&mut self, bytes: &[u8]) -> Result<(), Error> {
        if bytes.is_empty() {
            return Ok(());
        }
        // Gathered writes, or appended bytes that this would take past the buffer.
        if !self.appending || self.run.len() + bytes.len() > self.capacity {
            self.apply()?;
        }
        if self.run.is_empty() {
            self.prepare()?;
            self.run_start = self.applied;
            // An append as large as the buffer is applied as it is.
            if bytes.len() >= self.capacity {
                self.append_now(bytes)?;
                self.position = self.applied;
                return Ok(());
            }
            self.appending = true;
        }
        self.run.extend_from_slice(bytes);
        self.position = self.run_end();
        if self.run.len() >= self.capacity {
            self.apply()?;
        }
        Ok(())
    }

    /// Applies the gathered bytes and ends the handle, reporting any failure.
    pub fn finish(mut self) -> Result<(), Error> {
        self.apply()
    }

    /// Moves to the first byte at or after `from` that is stored in a leaf rather than
    /// a hole, and returns it, as [`Record::seek_data`] does. Unlike a seek, it first
    /// applies the gathered bytes, as a read does. `None`, and the position left as it
    /// was, if no stored bytes follow `from`. If applying the gathered bytes fails, the
    /// position goes back to their start, as after any failed apply.
    pub fn seek_data(&mut self, from: u64) -> Result<Option<u64>, Error> {
        self.prepare()?;
        let found = self.cursor.next_data(self.tx.tree(), from)?;
        Ok(moved(&mut self.position, found))
    }

    /// Moves to the first byte at or after `from` in a hole, or to the record's end, as
    /// [`Record::seek_hole`] does. Unlike a seek, it first applies the gathered bytes, as
    /// a read does. `None`, and the position left as it was, if `from` is at or past the
    /// end. If applying the gathered bytes fails, the position goes back to their start,
    /// as after any failed apply.
    pub fn seek_hole(&mut self, from: u64) -> Result<Option<u64>, Error> {
        self.prepare()?;
        let found = self.cursor.next_hole(self.tx.tree(), from)?;
        Ok(moved(&mut self.position, found))
    }

    fn run_end(&self) -> u64 {
        self.run_start + self.run.len() as u64
    }

    /// Applies the gathered run, then makes sure the length is known: what every
    /// operation that reads or edits the tree does first.
    fn prepare(&mut self) -> Result<(), Error> {
        self.apply()?;
        if self.stale {
            self.applied = self.tx.tree().record_len(self.key)?;
            self.stale = false;
        }
        Ok(())
    }

    /// Applies the gathered run as one edit: a write run overwrites what is there and
    /// extends past the end, and an append run is one explicit append at the end.
    /// After a failure the gathered bytes are dropped, and a position at their end goes
    /// back to where they started. A position that a seek moved elsewhere stays where
    /// it is, even past the end.
    fn apply(&mut self) -> Result<(), Error> {
        let appending = std::mem::replace(&mut self.appending, false);
        if self.run.is_empty() {
            return Ok(());
        }
        let run = std::mem::take(&mut self.run);
        let start = self.run_start;
        let end = start + run.len() as u64;
        let result = if appending {
            self.append_now(&run)
        } else {
            self.apply_run(start, &run)
        };
        if result.is_err() && self.position == end {
            self.position = start;
        }
        // The allocation is kept for the next run.
        self.run = run;
        self.run.clear();
        result
    }

    fn apply_run(&mut self, start: u64, bytes: &[u8]) -> Result<(), Error> {
        let over = (bytes.len() as u64).min(self.applied - start);
        self.edit_at(start, |tree, key, at| {
            if over == 0 {
                tree.write(key, at, bytes)
            } else {
                tree.replace(key, at, over, bytes)
            }
        })?;
        self.applied = self.applied.max(start + bytes.len() as u64);
        Ok(())
    }

    /// Applies `bytes` as one explicit append.
    fn append_now(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let end = self.applied;
        self.edit_as(EditKind::Appended, end, |tree, key, _| {
            tree.append(key, bytes)
        })?;
        self.applied += bytes.len() as u64;
        Ok(())
    }

    /// Opens a hole from the end to the position, if the position is past the end.
    fn reach_position(&mut self) -> Result<(), Error> {
        if self.position > self.applied {
            self.open_hole(self.position)?;
        }
        Ok(())
    }

    /// Extends the record with a hole to `len`.
    fn open_hole(&mut self, len: u64) -> Result<(), Error> {
        let amount =
            i64::try_from(len - self.applied).map_err(|_| self.tx.failed(BTreeError::TooLarge))?;
        let end = self.applied;
        self.edit_at(end, |tree, key, at| tree.shift(key, at, amount))?;
        self.applied = len;
        Ok(())
    }

    /// An edit at the position. See [`edit_at`](Self::edit_at).
    fn edit(
        &mut self,
        f: impl FnOnce(&mut BTree<Store<C>>, RecordKey, u64) -> Result<(), BTreeError>,
    ) -> Result<(), Error> {
        self.edit_at(self.position, f)
    }

    /// Notes the key in the edit log, then applies one edit at `at`. A handle that
    /// only reads notes nothing. After a failure it reads the length again, since an
    /// edit applied in pieces, a large insert, may have left some of them; if that
    /// fails too, the next operation reads it first. The failure is kept for the
    /// transaction's `commit` ([`Tx::failed`]).
    fn edit_at(
        &mut self,
        at: u64,
        f: impl FnOnce(&mut BTree<Store<C>>, RecordKey, u64) -> Result<(), BTreeError>,
    ) -> Result<(), Error> {
        self.edit_as(EditKind::Changed, at, f)
    }

    /// [`edit_at`](Self::edit_at), noting the key as `kind`.
    fn edit_as(
        &mut self,
        kind: EditKind,
        at: u64,
        f: impl FnOnce(&mut BTree<Store<C>>, RecordKey, u64) -> Result<(), BTreeError>,
    ) -> Result<(), Error> {
        self.tx.note_as(self.key, kind);
        #[cfg(test)]
        {
            self.edits += 1;
        }
        if let Err(err) = f(self.tx.tree_mut(), self.key, at) {
            match self.tx.tree().record_len(self.key) {
                Ok(len) => self.applied = len,
                Err(_) => self.stale = true,
            }
            return Err(self.tx.failed(err));
        }
        Ok(())
    }

    fn write_bytes(&mut self, data: &[u8]) -> Result<usize, Error> {
        if data.is_empty() {
            return Ok(0);
        }
        // Appended bytes, or writes this does not continue, are applied first.
        if !self.run.is_empty() && (self.appending || self.position != self.run_end()) {
            self.apply()?;
        }
        if self.run.is_empty() {
            self.prepare()?;
            self.reach_position()?;
            self.run_start = self.position;
            // A write as large as the buffer is applied as it is.
            if data.len() >= self.capacity {
                self.apply_run(self.position, data)?;
                self.position += data.len() as u64;
                return Ok(data.len());
            }
        }
        let n = data.len().min(self.capacity - self.run.len());
        self.run.extend_from_slice(&data[..n]);
        self.position += n as u64;
        if self.run.len() >= self.capacity {
            self.apply()?;
        }
        Ok(n)
    }
}

impl<C: Connector> fmt::Debug for RecordMut<'_, C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecordMut")
            .field("key", &self.key)
            .field("position", &self.position)
            .field("len", &self.len())
            .field("gathered", &self.run.len())
            .finish_non_exhaustive()
    }
}

impl<C: Connector> Read for RecordMut<'_, C> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.prepare()?;
        let n = self
            .cursor
            .read(self.tx.tree(), self.position, buf)
            .map_err(Error::from)?;
        debug_assert_eq!(self.cursor.len(), self.applied, "the handle's length");
        self.position += n as u64;
        Ok(n)
    }
}

impl<C: Connector> Write for RecordMut<'_, C> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        Ok(self.write_bytes(data)?)
    }

    /// Applies the gathered bytes to the transaction's tree. It does not write the
    /// tree to the store: only `commit` does.
    fn flush(&mut self) -> io::Result<()> {
        Ok(self.apply()?)
    }
}

impl<C: Connector> Seek for RecordMut<'_, C> {
    /// Moves the position only, so asking where it is never cuts a run short.
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        // Seeking from an end that may be wrong reads it first.
        if self.stale && matches!(from, SeekFrom::End(_)) {
            self.prepare()?;
        }
        self.position = seek_target(from, self.position, self.len())?;
        Ok(self.position)
    }
}

impl<C: Connector> Drop for RecordMut<'_, C> {
    fn drop(&mut self) {
        // A failure is kept for the transaction's `commit`, as every failed edit's is.
        let _ = self.apply();
    }
}

/// A handle whose `Write` makes explicit appends to one record of a transaction, so
/// that `io::copy`, `BufWriter` and other writers can append. Made by
/// [`Tx::appender`].
///
/// What is written is gathered, up to `write_buffer` bytes, and applied as one append
/// when the buffer is full, on `flush` and on [`finish`](Self::finish). As for a
/// [`RecordMut`], a handle dropped with bytes still gathered applies them, and any
/// append that fails, as it is written, applied or dropped, fails the transaction's
/// `commit`: so a `BufWriter` dropped unflushed, which drops its own error, loses no
/// bytes silently.
pub struct Appender<'a, C: Connector = LocalConnector> {
    inner: RecordMut<'a, C>,
}

impl<'a, C: Connector> Appender<'a, C> {
    pub(super) fn open(tx: &'a mut Tx<C>, key: RecordKey) -> Result<Self, Error> {
        Ok(Self {
            inner: RecordMut::open(tx, key)?,
        })
    }

    pub fn key(&self) -> RecordKey {
        self.inner.key()
    }

    /// The record's length, the gathered bytes included.
    pub fn len(&self) -> u64 {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Applies the gathered bytes and ends the handle, reporting any failure.
    pub fn finish(self) -> Result<(), Error> {
        self.inner.finish()
    }
}

impl<C: Connector> fmt::Debug for Appender<'_, C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Appender")
            .field("key", &self.inner.key)
            .field("len", &self.inner.len())
            .field("gathered", &self.inner.run.len())
            .finish_non_exhaustive()
    }
}

impl<C: Connector> Write for Appender<'_, C> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.inner.append(data)?;
        Ok(data.len())
    }

    /// Applies the gathered bytes to the transaction's tree. It does not write the
    /// tree to the store: only `commit` does.
    fn flush(&mut self) -> io::Result<()> {
        Ok(self.inner.apply()?)
    }
}

impl<C: Connector> Tx<C> {
    /// A read-only handle on a record, at position 0. A missing record reads as empty.
    pub fn record(&self, key: RecordKey) -> Result<Record<'_, Store<C>>, Error> {
        Record::open(self.tree(), key)
    }

    /// A handle that reads and writes a record, at position 0. A missing record is
    /// fine: it exists once something is written.
    pub fn record_mut(&mut self, key: RecordKey) -> Result<RecordMut<'_, C>, Error> {
        RecordMut::open(self, key)
    }
}
