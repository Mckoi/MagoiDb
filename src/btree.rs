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
//! The tree never frees a block. Each flush returns a [`Snapshot`], and every earlier
//! snapshot stays readable through the `_at` methods.
//!
//! # Example
//!
//! ```
//! use db::block_store::MemoryBlockStore;
//! use db::btree::{BTree, RecordKey};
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

use crate::block_store::{BlockKey, BlockStore, BlockStoreError};

mod access;
mod edit;
mod flush;
mod locate;
mod node;
mod pressure;
mod verify;

#[cfg(test)]
mod tests;

use access::{Access, Ctx};
use edit::{Insert, Splice};
use locate::View;
use node::Child;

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

/// A flushed version of the tree. Taking one costs nothing, because the blocks it
/// needs are never freed.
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
    /// call's: for `write` and a forward `shift` the length is 0, and for a backward
    /// shift it is the number of bytes removed before `offset`.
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
            #[cfg(test)]
            peak_memory: 0,
        })
    }

    /// The root of the last flushed version, `None` for an empty tree.
    pub fn root(&self) -> Option<BlockKey> {
        self.flushed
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
                record_start: start,
                pos,
                del: 0,
                ins: Insert::Bytes(chunk),
            })?;
            pos += chunk.len() as u64;
        }
        Ok(())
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
            record_start: start,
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
            record_start: start,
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
        let mut grafts = Vec::new();
        if let Some(source) = locate::stored_root(&self.access, from.root)? {
            locate::record_grafts(&self.access, &source, key.0, &mut grafts)?;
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
                record_start: start,
                pos: start,
                del: len,
                ins: Insert::Nothing,
            });
        }
        let per_run = (self.config.memory_budget / 4 / node::ENTRY_BYTES).max(1);
        let mut pos = start;
        let mut del = len;
        for run in grafts.chunks(per_run) {
            self.splice(Splice {
                key: key.0,
                record_start: start,
                pos,
                del,
                ins: Insert::Entries(run),
            })?;
            pos += run.iter().map(|g| g.size).sum::<u64>();
            del = 0;
        }
        Ok(())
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
        let Some(root) = root else {
            return Ok(None);
        };
        let key = locate::next_key(&self.access, &root, after.map(RecordKey::as_u128))?;
        Ok(key.map(RecordKey))
    }

    /// The record's start as an absolute position, and its length, in the working tree.
    fn bounds(&self, key: RecordKey) -> Result<(u64, u64), BTreeError> {
        let root = locate::working_root(&self.access, self.root.as_ref())?;
        let (start, end) = locate::record_bounds(&self.access, root.as_deref(), key.0)?;
        Ok((start, end - start))
    }

    /// [`bounds`](Self::bounds) for an edit: the branches the walks read stay in memory,
    /// as the edit's other loads do.
    fn edit_bounds(&mut self, key: RecordKey) -> Result<(u64, u64), BTreeError> {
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

    /// Relieves memory pressure, then applies one splice.
    fn splice(&mut self, sp: Splice<'_>) -> Result<(), BTreeError> {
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

fn out_of_bounds(key: RecordKey, offset: u64, length: u64, record_len: u64) -> BTreeError {
    BTreeError::OutOfBounds {
        key,
        offset,
        length,
        record_len,
    }
}

/// Hooks for the tests: the store, and dropping cached nodes.
#[cfg(test)]
impl<S: BlockStore> BTree<S> {
    pub(crate) fn store(&self) -> &S {
        self.access.store()
    }

    /// Drops every clean node from memory, so later edits read from the store.
    pub(crate) fn drop_clean_nodes(&mut self) {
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

    /// The most memory the working tree has used between splices, since this was last
    /// called.
    pub(crate) fn take_peak_memory(&mut self) -> usize {
        let now = self.memory_used();
        std::mem::replace(&mut self.peak_memory, now)
    }
}
