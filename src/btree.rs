//! A B*-tree of variable-length records, stored in a [`BlockStore`].
//!
//! A record is a run of bytes identified by a 128-bit [`RecordKey`]. Bytes can be
//! inserted, replaced and removed anywhere in a record, and a forward
//! [`shift`](BTree::shift) opens a gap that reads as zeros and takes no space, as in
//! a sparse file. A record that shrinks to 0 bytes no longer exists, so a missing
//! record and an empty one are the same thing.
//!
//! # Structure
//!
//! Think of every record laid end to end in key order. Leaves are blocks of 1 up to
//! the leaf cap of raw bytes, with no header. Branches are blocks holding a list of
//! entries, one per child: the child's block key, the record bytes under it and the
//! highest record key under it. A record made of several leaves has one entry per
//! leaf, all with the same key. A hole is an entry at the bottom level with a size
//! but no block. Every position is found by walking from the root and skipping
//! children by their sizes.
//!
//! # Edits are lazy
//!
//! [`write`](BTree::write), [`replace`](BTree::replace) and [`shift`](BTree::shift)
//! change a *working tree* in memory and write nothing. [`flush`](BTree::flush)
//! balances everything that was touched and writes it, producing a new version.
//! Under memory pressure, the oldest pending changes are written early, but only a
//! flush produces a valid stored tree.
//!
//! The tree never frees a block. Each flush returns a [`Snapshot`], and an earlier snapshot
//! is read through the `_at` methods for as long as the store has its blocks.
//!
//! # Example
//!
//! ```
//! use magoidb::block_store::MemoryBlockStore;
//! use magoidb::btree::{BTree, RecordKey};
//!
//! let mut tree = BTree::new(MemoryBlockStore::new());
//! let key = RecordKey::from_u128(7);
//!
//! tree.write(key, 0, b"hello world").unwrap();
//! tree.replace(key, 6, 5, b"there").unwrap();
//! assert_eq!(tree.read(key, 0, 11).unwrap(), b"hello there");
//!
//! let first = tree.flush().unwrap();
//! tree.shift(key, 5, -5).unwrap(); // removes "hello"
//! tree.shift(key, 0, 3).unwrap(); // opens a 3-byte hole
//! assert_eq!(tree.read(key, 0, 9).unwrap(), b"\0\0\0 there");
//! assert_eq!(tree.read_at(first, key, 0, 11).unwrap(), b"hello there");
//! ```

use std::fmt;
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::block_store::{BlockKey, BlockStore, BlockStoreError};

mod access;
mod changed;
mod cursor;
mod edit;
mod flush;
mod links;
mod locate;
mod node;
mod pressure;
mod stop;
mod verify;

#[cfg(test)]
mod tests;

pub use cursor::Cursor;
pub use stop::{StopFlag, StopReason};

use access::{Access, Ctx};
use edit::{Insert, Splice};
use locate::View;
use node::{Child, Graft};

/// Every size in the tree stays below this, because the top bit of an encoded size
/// marks a hole.
const SIZE_LIMIT: u64 = 1 << 63;

/// Identifies a record. A newtype, so it cannot be confused with a [`BlockKey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RecordKey(u128);

impl RecordKey {
    pub const fn from_u128(value: u128) -> Self {
        Self(value)
    }

    pub fn as_u128(self) -> u128 {
        self.0
    }
}

impl fmt::Display for RecordKey {
    /// Formats the key as 32 hexadecimal digits.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

/// A flushed version of the tree. Taking one costs nothing, because the tree never changes or
/// frees a block. It can be read for as long as the store has its blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    root: Option<BlockKey>,
}

impl Snapshot {
    /// The version whose root is `root`, such as a root kept in a commit log. It must
    /// have been built with the caps of the tree that reads it.
    pub fn at(root: Option<BlockKey>) -> Self {
        Self { root }
    }

    /// The version's root, `None` for the empty tree.
    pub fn root(self) -> Option<BlockKey> {
        self.root
    }
}

/// Settings of a tree. The two caps and the root cap shape the stored tree, so a tree
/// must be reopened with the caps it was built with. The other fields are tuning
/// choices and can differ each time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BTreeConfig {
    /// The most bytes in a leaf.
    pub max_leaf_size: usize,
    /// A flush merges a changed leaf below this size into an untouched neighbour of
    /// the same record when the two fit in one leaf. 0 turns this off.
    pub leaf_merge_threshold: usize,
    /// A hole shorter than this, next to changed bytes of its record, is stored as
    /// zero bytes at the next flush. 0 keeps every hole as a hole. At most
    /// `memory_budget`, since the flush holds those bytes in memory.
    pub small_hole_cutoff: usize,
    /// The most entries in a branch other than the root, `MAX`. A branch other than
    /// the root has at least `MIN = floor(2 * MAX / 3)`.
    pub max_branch_entries: usize,
    /// The most entries in the root, at least `2 * MIN`.
    pub max_root_entries: usize,
    /// Memory the working tree should use, in bytes. A target, not a hard limit.
    pub memory_budget: usize,
}

impl BTreeConfig {
    /// Sets the leaf and branch caps and derives the other fields from them: a merge
    /// threshold of half a leaf, a small-hole cutoff of one leaf, a root cap of
    /// `2 * MIN` and a budget of 64 MiB.
    pub fn new(max_leaf_size: usize, max_branch_entries: usize) -> Self {
        Self {
            max_leaf_size,
            leaf_merge_threshold: max_leaf_size / 2,
            small_hole_cutoff: max_leaf_size,
            max_branch_entries,
            max_root_entries: 2 * min_entries(max_branch_entries),
            memory_budget: 64 << 20,
        }
    }

    /// `MIN`: the fewest entries in a branch other than the root.
    pub(crate) fn min_branch_entries(&self) -> usize {
        min_entries(self.max_branch_entries)
    }

    /// Into how many nodes `n` entries can be spread evenly so that each holds `MIN` to
    /// `MAX`: the fewest that hold them, if that spread gives each at least `MIN`.
    pub(crate) fn even_split(&self, n: usize) -> Option<usize> {
        let k = n.div_ceil(self.max_branch_entries);
        (k > 0 && n / k >= self.min_branch_entries()).then_some(k)
    }

    /// The most entries a dirty root may hold in memory. A dirty branch may hold up to
    /// `2 * MAX`, and the root also as many as it may hold when stored.
    pub(crate) fn root_memory_limit(&self) -> usize {
        self.max_root_entries.max(2 * self.max_branch_entries)
    }

    /// Checks the rules the settings must follow. Opening a tree checks them too.
    pub fn validate(&self) -> Result<(), BTreeError> {
        let invalid = BTreeError::InvalidConfig;
        if self.max_leaf_size == 0 {
            return Err(invalid("max_leaf_size must be at least 1"));
        }
        if self.leaf_merge_threshold > self.max_leaf_size {
            return Err(invalid(
                "leaf_merge_threshold must be at most max_leaf_size",
            ));
        }
        if self.max_branch_entries < 4 {
            return Err(invalid("max_branch_entries must be at least 4"));
        }
        if self.max_root_entries < 2 * self.min_branch_entries() {
            return Err(invalid(
                "max_root_entries must be at least 2 * floor(2 * max_branch_entries / 3)",
            ));
        }
        if self.max_root_entries > usize::from(u16::MAX) {
            return Err(invalid("max_root_entries must be at most 65535"));
        }
        if self
            .max_leaf_size
            .checked_mul(4)
            .is_none_or(|least| self.memory_budget < least)
        {
            return Err(invalid("memory_budget must be at least 4 * max_leaf_size"));
        }
        if self.small_hole_cutoff > self.memory_budget {
            return Err(invalid("small_hole_cutoff must be at most memory_budget"));
        }
        Ok(())
    }
}

impl Default for BTreeConfig {
    /// 4096-byte leaves and 102 entries per branch, the most that fit in 4096 bytes.
    fn default() -> Self {
        Self::new(4096, 102)
    }
}

fn min_entries(max_branch_entries: usize) -> usize {
    max_branch_entries.saturating_mul(2) / 3
}

/// An error from a [`BTree`] operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BTreeError {
    /// The block store failed.
    Store(BlockStoreError),
    /// A [`BTreeConfig`] broke one of its rules.
    InvalidConfig(&'static str),
    /// The bytes a call needed lie outside the record. `offset` and `length` are the
    /// call's: for `write`, `clone_suffix` and a forward `shift` the length is 0, and
    /// for a backward shift it is the number of bytes removed before `offset`.
    OutOfBounds {
        key: RecordKey,
        offset: u64,
        length: u64,
        record_len: u64,
    },
    /// The tree would reach 2^63 bytes, or a read buffer could not be allocated.
    TooLarge,
    /// A block does not decode, or a limit of the tree is broken.
    Corrupt(&'static str),
    /// The tree's flag is set ([`BTree::set_stop`]), and says why. An edit of several
    /// pieces can be stopped between two of them, as it can fail there.
    Stopped,
}

impl fmt::Display for BTreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BTreeError::Store(err) => write!(f, "block store error: {err}"),
            BTreeError::InvalidConfig(why) => write!(f, "invalid config: {why}"),
            BTreeError::OutOfBounds {
                key,
                offset,
                length,
                record_len,
            } => write!(
                f,
                "offset {offset} and length {length} are outside record {key} of {record_len} bytes"
            ),
            BTreeError::TooLarge => write!(f, "too large"),
            BTreeError::Corrupt(what) => write!(f, "corrupt tree: {what}"),
            BTreeError::Stopped => write!(f, "stopped"),
        }
    }
}

impl std::error::Error for BTreeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            BTreeError::Store(err) => Some(err),
            _ => None,
        }
    }
}

impl From<BlockStoreError> for BTreeError {
    fn from(err: BlockStoreError) -> Self {
        BTreeError::Store(err)
    }
}

/// A B*-tree of records, kept in a block store that it owns.
#[derive(Debug)]
pub struct BTree<S: BlockStore> {
    access: Access<S>,
    config: BTreeConfig,
    /// The root of the last flushed version.
    flushed: Option<BlockKey>,
    /// The root of the working tree: `None`, stored, or a branch in memory.
    root: Option<Child>,
    /// Whether the working tree differs from the last flushed version.
    pending: bool,
    /// Counts operations, to stamp the nodes each one touches.
    clock: u64,
    /// Where the last partial flush left memory, if it could not reach its target.
    pressure_floor: usize,
    /// Names the working tree's state, for cursors: a value no tree has had before,
    /// taken again whenever the working tree may change, even only by loading nodes.
    state: u64,
    /// The most memory the working tree has used between splices.
    #[cfg(test)]
    peak_memory: usize,
}

impl<S: BlockStore> BTree<S> {
    /// Creates an empty tree with the default config.
    pub fn new(store: S) -> Self {
        Self::open(store, None, BTreeConfig::default()).expect("the default config is valid")
    }

    /// Creates an empty tree.
    pub fn with_config(store: S, config: BTreeConfig) -> Result<Self, BTreeError> {
        Self::open(store, None, config)
    }

    /// Opens the tree whose last flushed root is `root`, which must have been built
    /// with the same caps. Nothing is read until it is needed, so a wrong root or a cap
    /// mismatch is only found later. [`verify_at`](Self::verify_at) catches either.
    pub fn open(store: S, root: Option<BlockKey>, config: BTreeConfig) -> Result<Self, BTreeError> {
        config.validate()?;
        Ok(Self {
            access: Access::new(store),
            config,
            flushed: root,
            root: root.map(Child::Stored),
            pending: false,
            clock: 0,
            pressure_floor: 0,
            state: new_state(),
            #[cfg(test)]
            peak_memory: 0,
        })
    }

    /// The root of the last flushed version, `None` for an empty tree.
    pub fn root(&self) -> Option<BlockKey> {
        self.flushed
    }

    /// Gives the tree a flag that stops its reads and its edits, a flush's reads among
    /// them, or takes the flag out. Once it is set, they fail with
    /// [`BTreeError::Stopped`].
    pub fn set_stop(&mut self, flag: Option<StopFlag>) {
        self.access.stop = flag;
    }

    /// The flag the tree has.
    pub fn stop_flag(&self) -> Option<&StopFlag> {
        self.access.stop.as_ref()
    }

    /// Fails with [`BTreeError::Stopped`] if the tree's flag is set: for long work of the
    /// caller's that reads nothing and edits nothing.
    pub fn check_stop(&self) -> Result<(), BTreeError> {
        self.access.check_stop()
    }

    /// Inserts `bytes` at `offset`. The record grows by `bytes.len()`. `offset` may
    /// be anything from 0 to the record's length, and writing at 0 creates a missing
    /// record.
    ///
    /// A write of more than a quarter of the memory budget is applied in pieces of
    /// that size. If one fails, the pieces before it stay pending.
    pub fn write(&mut self, key: RecordKey, offset: u64, bytes: &[u8]) -> Result<(), BTreeError> {
        let (start, len) = self.edit_bounds(key)?;
        if offset > len {
            return Err(out_of_bounds(key, offset, 0, len));
        }
        if bytes.is_empty() {
            return Ok(());
        }
        self.check_growth(0, bytes.len() as u64)?;
        let piece = (self.config.memory_budget / 4).max(1);
        let mut pos = start + offset;
        for chunk in bytes.chunks(piece) {
            self.splice(Splice {
                key: key.0,
                joins_record: pos > start,
                pos,
                del: 0,
                ins: Insert::Bytes(chunk),
            })?;
            pos += chunk.len() as u64;
        }
        Ok(())
    }

    /// Adds `bytes` at the end of record `key`, creating it if it is missing. The leaves
    /// already stored for the record are left as they are: the bytes join the record's
    /// last entry only if it is a leaf this working tree has changed, and otherwise go
    /// beside it as new leaves, so no leaf is read. The next flush leaves the entries
    /// before them alone too, so the record's first bytes stay the same leaves and holes
    /// as before (see [`same_prefix_at`](Self::same_prefix_at)).
    ///
    /// It walks once to the record's end, and not to its start. As for
    /// [`write`](Self::write), a large append is applied in pieces, and if one fails
    /// the pieces before it stay pending.
    pub fn append(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), BTreeError> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.state = new_state();
        let (mut pos, mut joins_record) =
            locate::record_end_keeping(&self.access, &mut self.root, key.0, self.clock + 1)?;
        self.check_growth(0, bytes.len() as u64)?;
        let piece = (self.config.memory_budget / 4).max(1);
        for chunk in bytes.chunks(piece) {
            self.splice(Splice {
                key: key.0,
                joins_record,
                pos,
                del: 0,
                ins: Insert::Append(chunk),
            })?;
            pos += chunk.len() as u64;
            joins_record = true;
        }
        Ok(())
    }

    /// Writes record `key` again as full leaves, with the same bytes, from its first
    /// fragment on, and returns whether it changed anything. A fragment is a leaf that
    /// is not a whole number of full leaves and has another leaf straight after it: the
    /// small leaves that appends committed one at a time leave.
    ///
    /// The leaves before the first fragment are left as they are, back to the last
    /// clean full leaf or long hole before it: the short leaves and short holes just
    /// before it are rewritten too, since the first piece would join them, or the
    /// flush fill them. From there to the record's end, each run of leaves is read and
    /// written again as full leaves with one shorter leaf last, so a second compaction
    /// finds nothing to do, before the flush and after it. Holes of at least
    /// `small_hole_cutoff` stay holes and end a run (one in pieces in several bottom
    /// branches is entered again as one entry, so the flush keeps it whole); a shorter
    /// hole next to the run, which the flush would store as zeros, is written as zeros
    /// here. A record with no fragment is left alone, and only branches are read.
    ///
    /// After the flush, that holds for a record with no other pending edit. A dirty leaf
    /// of the record before the rewrite, beside a short hole, can still leave one short
    /// leaf once the flush fills the hole; the next compaction packs it.
    ///
    /// It reads only the leaves it writes again, though it reads every bottom branch
    /// of the record to find the first fragment. A run is rewritten in pieces of about
    /// a quarter of the memory budget, each one edit, so a failure leaves the record
    /// with the same bytes, part of it rewritten.
    pub fn compact(&mut self, key: RecordKey) -> Result<bool, BTreeError> {
        let cap = self.config.max_leaf_size as u64;
        let cutoff = self.config.small_hole_cutoff as u64;
        let mut spans = Vec::new();
        if let Some(root) = locate::working_root(&self.access, self.root.as_ref())? {
            locate::record_spans(&self.access, &root, key.0, &mut spans)?;
        }
        let fragment = (0..spans.len().saturating_sub(1))
            .find(|&i| !spans[i].hole && spans[i].size % cap != 0 && !spans[i + 1].hole);
        let Some(fragment) = fragment else {
            return Ok(false);
        };
        let is_data = |s: &locate::Span| !s.hole || s.size < cutoff;
        // Back from the fragment over what the rewrite would otherwise pull in after
        // it: the first piece's bytes join a leaf before them that is below the cap or
        // dirty, and the flush then stores a short hole before a dirty leaf as zeros,
        // which would leave the leaf before that hole short with a leaf after it. So
        // the rewrite starts after a clean full leaf, a long hole, or at the start.
        let mut first = fragment;
        while let Some(before) = first.checked_sub(1) {
            let span = spans[before];
            let pulled_in = if span.hole {
                span.size < cutoff
            } else {
                span.size % cap != 0 || span.dirty
            };
            if !pulled_in {
                // A long hole in pieces is entered again as one, below.
                if span.hole && span.entries > 1 {
                    first = before;
                }
                break;
            }
            first = before;
        }
        let piece = ((self.config.memory_budget as u64 / 4) / cap * cap).max(cap);
        let mut offset: u64 = spans[..first].iter().map(|s| s.size).sum();
        let mut i = first;
        while i < spans.len() {
            if !is_data(&spans[i]) {
                // A long hole stays a hole. One whose pieces are in different bottom
                // branches is entered again as one entry: the flush tidies a pool of
                // branches at a time, and would take a piece of it beside a rewritten
                // run for a short hole, and fill it.
                if spans[i].entries > 1 {
                    let (start, _) = self.edit_bounds(key)?;
                    let size = spans[i].size;
                    self.splice(Splice {
                        key: key.0,
                        joins_record: offset > 0,
                        pos: start + offset,
                        del: size,
                        ins: Insert::Hole(size),
                    })?;
                }
                offset += spans[i].size;
                i += 1;
                continue;
            }
            // A piece is whole entries, so removing it loads no leaf, and its bytes
            // join the dirty leaf the piece before left, so that only the run's last
            // leaf is short.
            let mut len = 0;
            while i < spans.len() && is_data(&spans[i]) && (len == 0 || len < piece) {
                len += spans[i].size;
                i += 1;
            }
            let bytes = self.read(key, offset, len)?;
            self.replace(key, offset, len, &bytes)?;
            offset += len;
        }
        Ok(true)
    }

    /// Removes the `length` bytes that start at `offset` and puts `bytes` in their
    /// place. The two lengths can differ. Over a hole, this fills in that part of it.
    pub fn replace(
        &mut self,
        key: RecordKey,
        offset: u64,
        length: u64,
        bytes: &[u8],
    ) -> Result<(), BTreeError> {
        let (start, len) = self.edit_bounds(key)?;
        if offset.checked_add(length).is_none_or(|end| end > len) {
            return Err(out_of_bounds(key, offset, length, len));
        }
        if length == 0 && bytes.is_empty() {
            return Ok(());
        }
        self.check_growth(length, bytes.len() as u64)?;
        self.splice(Splice {
            key: key.0,
            joins_record: offset > 0,
            pos: start + offset,
            del: length,
            ins: if bytes.is_empty() {
                Insert::Nothing
            } else {
                Insert::Bytes(bytes)
            },
        })
    }

    /// With `amount > 0`, opens a gap of `amount` bytes at `offset` that reads as
    /// zeros and is stored as a hole. With `amount < 0`, removes the `-amount` bytes
    /// that end at `offset`, so the tail moves backward.
    pub fn shift(&mut self, key: RecordKey, offset: u64, amount: i64) -> Result<(), BTreeError> {
        let (start, len) = self.edit_bounds(key)?;
        let n = amount.unsigned_abs();
        if offset > len || (amount < 0 && n > offset) {
            let length = if amount < 0 { n } else { 0 };
            return Err(out_of_bounds(key, offset, length, len));
        }
        if amount == 0 {
            return Ok(());
        }
        let (pos, del, ins) = if amount > 0 {
            self.check_growth(0, n)?;
            (start + offset, 0, Insert::Hole(n))
        } else {
            (start + offset - n, n, Insert::Nothing)
        };
        self.splice(Splice {
            key: key.0,
            joins_record: pos > start,
            pos,
            del,
            ins,
        })
    }

    /// Writes every pending change to the block store and returns the new version. A
    /// flush with nothing pending writes nothing and returns the current version.
    ///
    /// If it fails, nothing is published and the pending changes are kept, so it can
    /// be retried.
    pub fn flush(&mut self) -> Result<Snapshot, BTreeError> {
        if !self.pending {
            return Ok(self.snapshot());
        }
        self.state = new_state();
        self.clock += 1;
        let mut ctx = Ctx {
            access: &mut self.access,
            config: &self.config,
            clock: self.clock,
        };
        self.flushed = flush::flush(&mut ctx, &mut self.root)?;
        self.pending = false;
        self.pressure_floor = 0;
        Ok(self.snapshot())
    }

    /// Throws away every pending change and returns to the last flushed version.
    pub fn discard(&mut self) {
        self.reopen(self.flushed);
    }

    /// Throws away every pending change and continues from the version whose root is
    /// `root`, which must have been built with this tree's caps. Nothing is read until
    /// it is needed.
    pub fn reopen(&mut self, root: Option<BlockKey>) {
        self.state = new_state();
        self.flushed = root;
        self.root = root.map(Child::Stored);
        self.pending = false;
        self.pressure_floor = 0;
    }

    /// Makes record `key` in the working tree the same as it is in `from`, by pointing
    /// at the same leaves and holes. If `from` has no such record, removes it.
    ///
    /// No leaf is read and none is written: the record's entries are taken from
    /// `from`'s branches, and the next flush writes new branches above them. `from`
    /// must be a version in this tree's store, or in one that shares its keys, built
    /// with this tree's caps.
    ///
    /// A record of more entries than a quarter of the memory budget holds is grafted
    /// in runs of that size. A failure before the first run leaves the working tree as
    /// it was. One after it leaves the runs before it pending, and the caller can
    /// [`discard`](Self::discard).
    pub fn clone_record(&mut self, from: Snapshot, key: RecordKey) -> Result<(), BTreeError> {
        self.clone_record_as(from, key, key)
    }

    /// [`clone_record`](Self::clone_record), with the record `source` of `from`: record `key`
    /// in the working tree is made the same as it.
    pub fn clone_record_as(
        &mut self,
        from: Snapshot,
        source: RecordKey,
        key: RecordKey,
    ) -> Result<(), BTreeError> {
        let mut grafts = Vec::new();
        if let Some(root) = locate::stored_root(&self.access, from.root)? {
            locate::record_grafts(&self.access, &root, source.0, &mut grafts)?;
        }
        let (start, len) = self.edit_bounds(key)?;
        if len == 0 && grafts.is_empty() {
            return Ok(());
        }
        let size = grafts.iter().map(|g| g.size).sum();
        self.check_growth(len, size)?;
        if grafts.is_empty() {
            return self.splice(Splice {
                key: key.0,
                joins_record: false,
                pos: start,
                del: len,
                ins: Insert::Nothing,
            });
        }
        self.graft(key, start, start, len, &grafts)
    }

    /// Puts the entries of record `key` in `from`, from `offset` to its end, after the
    /// end of record `key` in the working tree, creating the record if it is missing.
    /// A hole that `offset` falls inside is cut. Returns false, and changes nothing, if
    /// `offset` falls inside a leaf. An `offset` at the record's end in `from` grafts
    /// nothing and returns true, and one past it is `OutOfBounds`.
    ///
    /// As for [`clone_record`](Self::clone_record), the graft reads and writes no leaf,
    /// and the entries are grafted in runs. Of `from` it reads only branches: those on
    /// the way to the record's start, and those over the suffix. If the record in the
    /// working tree ends in a dirty leaf, the next flush tidies next to it as after any
    /// edit, so it may join that leaf with the first grafted one, or store a short
    /// grafted hole beside it as zeros. A record whose end is clean keeps every grafted
    /// entry.
    pub fn clone_suffix(
        &mut self,
        from: Snapshot,
        key: RecordKey,
        offset: u64,
    ) -> Result<bool, BTreeError> {
        let mut walk = locate::SuffixGrafts::new(offset);
        if let Some(source) = locate::stored_root(&self.access, from.root)? {
            locate::suffix_grafts(&self.access, &source, key.0, false, &mut walk)?;
        }
        if walk.inside_leaf {
            return Ok(false);
        }
        if offset > walk.seen {
            return Err(out_of_bounds(key, offset, 0, walk.seen));
        }
        if walk.grafts.is_empty() {
            return Ok(true);
        }
        let (start, len) = self.edit_bounds(key)?;
        self.check_growth(0, walk.grafts.iter().map(|g| g.size).sum())?;
        self.graft(key, start, start + len, 0, &walk.grafts)?;
        Ok(true)
    }

    /// Whether there are changes since the last flush.
    pub fn has_pending(&self) -> bool {
        self.pending
    }

    /// Memory the working tree counts as: the length of each leaf in memory, and 40
    /// bytes for each entry of a branch in memory.
    pub fn memory_used(&self) -> usize {
        pressure::memory(self.root.as_ref())
    }

    /// Returns `length` bytes of the record from `offset`, including pending changes.
    pub fn read(&self, key: RecordKey, offset: u64, length: u64) -> Result<Vec<u8>, BTreeError> {
        let root = locate::working_root(&self.access, self.root.as_ref())?;
        self.read_in(root, key, offset, length)
    }

    /// The record's length, including pending changes. 0 for a missing record.
    pub fn record_len(&self, key: RecordKey) -> Result<u64, BTreeError> {
        Ok(self.bounds(key)?.1)
    }

    /// The total length of every record, including pending changes.
    pub fn total_len(&self) -> Result<u64, BTreeError> {
        let root = locate::working_root(&self.access, self.root.as_ref())?;
        Ok(root.map_or(0, |r| r.size()))
    }

    /// Checks the working tree against the limits it keeps between flushes.
    pub fn verify(&self) -> Result<(), BTreeError> {
        verify::working(&self.access, &self.config, self.root.as_ref())
    }

    /// The last flushed version. It does not include pending changes.
    pub fn snapshot(&self) -> Snapshot {
        Snapshot { root: self.flushed }
    }

    /// Returns `length` bytes of the record from `offset`, as of `at`.
    pub fn read_at(
        &self,
        at: Snapshot,
        key: RecordKey,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, BTreeError> {
        let root = locate::stored_root(&self.access, at.root)?;
        self.read_in(root, key, offset, length)
    }

    /// The record's length as of `at`.
    pub fn record_len_at(&self, at: Snapshot, key: RecordKey) -> Result<u64, BTreeError> {
        self.access.check_stop()?;
        let root = locate::stored_root(&self.access, at.root)?;
        let (start, end) = locate::record_bounds(&self.access, root.as_deref(), key.0)?;
        Ok(end - start)
    }

    /// The total length of every record as of `at`.
    pub fn total_len_at(&self, at: Snapshot) -> Result<u64, BTreeError> {
        let root = locate::stored_root(&self.access, at.root)?;
        Ok(root.map_or(0, |r| r.size()))
    }

    /// Whether record `key` is stored the same way in `a` and in `b`: the same leaves
    /// and holes, with the same sizes, in the same order.
    ///
    /// True means the bytes are equal, since blocks never change, and a record absent
    /// from both is the same. False means they may differ: a record rewritten with the
    /// same bytes has new leaves. Only branches are read, and a subtree that is the
    /// same block in both versions is skipped unread, so the cost follows the size of
    /// the difference, not of the record.
    pub fn same_record_at(
        &self,
        a: Snapshot,
        b: Snapshot,
        key: RecordKey,
    ) -> Result<bool, BTreeError> {
        if a.root == b.root {
            return Ok(true);
        }
        let ra = locate::stored_root(&self.access, a.root)?;
        let rb = locate::stored_root(&self.access, b.root)?;
        locate::same_record(&self.access, ra.as_deref(), rb.as_deref(), key.0)
    }

    /// Whether the first `len` bytes of record `key` are stored as the same leaves and
    /// holes in `a` and in `b`, compared as [`same_record_at`](Self::same_record_at)
    /// compares a whole record. A hole that `len` falls inside counts up to `len` in
    /// each, and a leaf that it falls inside counts as the same only if it is the same
    /// block in both. False if the record is shorter than `len` in either; true for a
    /// `len` of 0.
    ///
    /// Only branches are read, a subtree that is the same block in both versions is
    /// skipped unread, and no branch past `len` is read.
    pub fn same_prefix_at(
        &self,
        a: Snapshot,
        b: Snapshot,
        key: RecordKey,
        len: u64,
    ) -> Result<bool, BTreeError> {
        if len == 0 {
            return Ok(true);
        }
        let ra = locate::stored_root(&self.access, a.root)?;
        if a.root == b.root {
            return locate::record_reaches(&self.access, ra.as_deref(), key.0, len);
        }
        let rb = locate::stored_root(&self.access, b.root)?;
        locate::same_prefix(&self.access, ra.as_deref(), rb.as_deref(), key.0, len)
    }

    /// The records of `range` that `a` and `b` store differently, one of them perhaps not
    /// at all: the first `most` of their keys, in order. With a `most` of 1 it tells
    /// whether the two hold the range the same way.
    ///
    /// A record that is not listed has the same bytes in both. One that is listed may have
    /// them too, as for [`same_record_at`](Self::same_record_at), and more often: a hole
    /// cut into other pieces counts as different here.
    ///
    /// Only branches are read. A subtree that is the same block in both versions is
    /// skipped unread, but for a few beside a record that one of them lacks, so the cost
    /// follows the size of the difference, not of the range.
    pub fn changed_records_at(
        &self,
        a: Snapshot,
        b: Snapshot,
        range: RangeInclusive<RecordKey>,
        most: usize,
    ) -> Result<Vec<RecordKey>, BTreeError> {
        if a.root == b.root || range.is_empty() || most == 0 {
            return Ok(Vec::new());
        }
        let ra = locate::stored_root(&self.access, a.root)?;
        let rb = locate::stored_root(&self.access, b.root)?;
        let range = (range.start().0, range.end().0);
        let keys =
            changed::changed_records(&self.access, ra.as_deref(), rb.as_deref(), range, most)?;
        Ok(keys.into_iter().map(RecordKey).collect())
    }

    /// Calls `note` with every block that `new` uses and `old` does not, and its length in
    /// bytes. These blocks are the *links* of `new` against `old`.
    ///
    /// They come in any order. A block may come more than once, and one that `old` uses in
    /// another place may come too. Branches are read and leaves are not. What the two
    /// versions share is left unread.
    pub fn links_at(
        &self,
        old: Snapshot,
        new: Snapshot,
        note: impl FnMut(BlockKey, u64),
    ) -> Result<(), BTreeError> {
        links::links(&self.access, old.root, new.root, note)
    }

    /// Checks the version `at` against every limit of the stored tree.
    pub fn verify_at(&self, at: Snapshot) -> Result<(), BTreeError> {
        verify::stored(&self.access, &self.config, at.root)
    }

    /// The lowest record key above `after`, or the lowest of all when `after` is
    /// `None`, including pending changes. `None` when there is no such record. It is one
    /// walk from the root, which keeps nothing it reads.
    pub fn next_key_after(
        &self,
        after: Option<RecordKey>,
    ) -> Result<Option<RecordKey>, BTreeError> {
        let root = locate::working_root(&self.access, self.root.as_ref())?;
        self.next_key_in(root, after)
    }

    /// [`next_key_after`](Self::next_key_after) as of `at`.
    pub fn next_key_after_at(
        &self,
        at: Snapshot,
        after: Option<RecordKey>,
    ) -> Result<Option<RecordKey>, BTreeError> {
        let root = locate::stored_root(&self.access, at.root)?;
        self.next_key_in(root, after)
    }

    /// A read cursor on record `key` of the working tree, pending changes included: for
    /// reads that go on from one another, which then read each branch and leaf once, and
    /// for finding holes. Making it is one walk from the root. See [`Cursor`].
    pub fn cursor(&self, key: RecordKey) -> Result<Cursor, BTreeError> {
        Cursor::new(self, cursor::Source::Working, key)
    }

    /// A read cursor on record `key` as of `at`.
    pub fn cursor_at(&self, at: Snapshot, key: RecordKey) -> Result<Cursor, BTreeError> {
        Cursor::new(self, cursor::Source::Stored(at.root), key)
    }

    /// A read cursor on the first record of the working tree whose key is `key` or above,
    /// or `None` if there is none. It is one walk from the root, where
    /// [`next_key_after`](Self::next_key_after) and then [`cursor`](Self::cursor) are two,
    /// and [`Cursor::next_record`] goes on from there.
    pub fn cursor_from(&self, key: RecordKey) -> Result<Option<Cursor>, BTreeError> {
        Cursor::from(self, cursor::Source::Working, key)
    }

    /// [`cursor_from`](Self::cursor_from) as of `at`.
    pub fn cursor_from_at(
        &self,
        at: Snapshot,
        key: RecordKey,
    ) -> Result<Option<Cursor>, BTreeError> {
        Cursor::from(self, cursor::Source::Stored(at.root), key)
    }

    /// The tree's block store. Callers use it for what a particular store offers beyond
    /// the [`BlockStore`] trait.
    pub fn store(&self) -> &S {
        self.access.store()
    }

    /// Gives back the store, dropping the working tree and any pending change. Every
    /// flushed version stays in the store, so another tree can open one again.
    pub fn into_store(self) -> S {
        self.access.into_store()
    }

    fn next_key_in(
        &self,
        root: Option<View<'_>>,
        after: Option<RecordKey>,
    ) -> Result<Option<RecordKey>, BTreeError> {
        self.access.check_stop()?;
        let Some(root) = root else {
            return Ok(None);
        };
        let key = locate::next_key(&self.access, &root, after.map(RecordKey::as_u128))?;
        Ok(key.map(RecordKey))
    }

    /// The record's start as an absolute position, and its length, in the working tree.
    fn bounds(&self, key: RecordKey) -> Result<(u64, u64), BTreeError> {
        self.access.check_stop()?;
        let root = locate::working_root(&self.access, self.root.as_ref())?;
        let (start, end) = locate::record_bounds(&self.access, root.as_deref(), key.0)?;
        Ok((start, end - start))
    }

    /// [`bounds`](Self::bounds) for an edit: the branches the walks read stay in memory,
    /// as the edit's other loads do.
    fn edit_bounds(&mut self, key: RecordKey) -> Result<(u64, u64), BTreeError> {
        self.state = new_state();
        let (start, end) =
            locate::record_bounds_keeping(&self.access, &mut self.root, key.0, self.clock + 1)?;
        Ok((start, end - start))
    }

    fn read_in(
        &self,
        root: Option<View<'_>>,
        key: RecordKey,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, BTreeError> {
        self.access.check_stop()?;
        let (start, end) = locate::record_bounds(&self.access, root.as_deref(), key.0)?;
        let len = end - start;
        if offset.checked_add(length).is_none_or(|end| end > len) {
            return Err(out_of_bounds(key, offset, length, len));
        }
        let mut out = Vec::new();
        let capacity = usize::try_from(length).map_err(|_| BTreeError::TooLarge)?;
        out.try_reserve_exact(capacity)
            .map_err(|_| BTreeError::TooLarge)?;
        if let Some(root) = root.as_deref()
            && length > 0
        {
            let from = start + offset;
            locate::read_range(&self.access, root, 0, from, from + length, &mut out)?;
        }
        Ok(out)
    }

    /// Fails with `TooLarge` if removing `removed` bytes and adding `added` would take
    /// the tree to 2^63 bytes.
    fn check_growth(&self, removed: u64, added: u64) -> Result<(), BTreeError> {
        let total = self.total_len()? - removed;
        if total.checked_add(added).is_none_or(|t| t >= SIZE_LIMIT) {
            return Err(BTreeError::TooLarge);
        }
        Ok(())
    }

    /// Splices `grafts` into record `key`, which starts at `start`, at `pos`, removing
    /// `del` bytes there with the first run. Each run is as many entries as a quarter of
    /// the memory budget holds. A failure after the first run leaves the runs before it
    /// pending.
    fn graft(
        &mut self,
        key: RecordKey,
        start: u64,
        mut pos: u64,
        mut del: u64,
        grafts: &[Graft],
    ) -> Result<(), BTreeError> {
        let per_run = (self.config.memory_budget / 4 / node::ENTRY_BYTES).max(1);
        for run in grafts.chunks(per_run) {
            self.splice(Splice {
                key: key.0,
                joins_record: pos > start,
                pos,
                del,
                ins: Insert::Entries(run),
            })?;
            pos += run.iter().map(|g| g.size).sum::<u64>();
            del = 0;
        }
        Ok(())
    }

    /// Relieves memory pressure, then applies one splice.
    fn splice(&mut self, sp: Splice<'_>) -> Result<(), BTreeError> {
        self.access.check_stop()?;
        self.state = new_state();
        self.clock += 1;
        let mut ctx = Ctx {
            access: &mut self.access,
            config: &self.config,
            clock: self.clock,
        };
        pressure::relieve(&mut ctx, &mut self.root, &mut self.pressure_floor)?;
        edit::splice(&mut ctx, &mut self.root, &sp)?;
        self.pending = true;
        #[cfg(test)]
        {
            self.peak_memory = self.peak_memory.max(self.memory_used());
        }
        Ok(())
    }
}

/// A value for [`BTree::state`] that no tree has had before.
fn new_state() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn out_of_bounds(key: RecordKey, offset: u64, length: u64, record_len: u64) -> BTreeError {
    BTreeError::OutOfBounds {
        key,
        offset,
        length,
        record_len,
    }
}

/// A hook for the tests: dropping cached nodes.
#[cfg(test)]
impl<S: BlockStore> BTree<S> {
    /// Drops every clean node from memory, so later edits read from the store.
    pub(crate) fn drop_clean_nodes(&mut self) {
        self.state = new_state();
        pressure::drop_clean(&mut self.root, 0);
    }

    /// The leaf blocks of version `at`, in order.
    pub(crate) fn leaves_at(&self, at: Snapshot) -> Result<Vec<BlockKey>, BTreeError> {
        fn walk<S: BlockStore>(
            access: &Access<S>,
            block: BlockKey,
            out: &mut Vec<BlockKey>,
        ) -> Result<(), BTreeError> {
            let branch = access.read_branch(block)?;
            for entry in &branch.entries {
                match entry.child {
                    Child::Stored(child) if branch.level == 0 => out.push(child),
                    Child::Stored(child) => walk(access, child, out)?,
                    _ => {}
                }
            }
            Ok(())
        }
        let mut out = Vec::new();
        if let Some(root) = at.root {
            walk(&self.access, root, &mut out)?;
        }
        Ok(out)
    }

    /// How many leaves in memory are marked appended, and how many of those are clean,
    /// which should be none.
    pub(crate) fn appended_leaves(&self) -> (usize, usize) {
        fn walk(child: &Child, out: &mut (usize, usize)) {
            match child {
                Child::Leaf(leaf) if leaf.appended => {
                    out.0 += 1;
                    out.1 += usize::from(leaf.stored.is_some());
                }
                Child::Branch(branch) => {
                    for entry in &branch.entries {
                        walk(&entry.child, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = (0, 0);
        if let Some(root) = &self.root {
            walk(root, &mut out);
        }
        out
    }

    /// The most memory the working tree has used between splices, since this was last
    /// called.
    pub(crate) fn take_peak_memory(&mut self) -> usize {
        let now = self.memory_used();
        std::mem::replace(&mut self.peak_memory, now)
    }
}
