//! A read cursor on one record: the path from the root to the bottom-level entry it
//! reached last, so that reads in order read each branch and leaf once, and a move to a
//! near offset climbs only until a branch on the path covers it.
//!
//! A cursor borrows nothing: each call takes the tree it was made from. Between calls it
//! keeps only what it read from the store, the stored branches on its path, a few
//! stored branches off it as spares, and the last stored leaf, and finds the branches of
//! the working tree that are in memory again from the root, by the entry indices on its
//! path. A branch read from the store has only
//! stored children, so a path is a run of branches in memory from the root, then a run
//! of stored ones. So a handle that edits the tree can keep a cursor too.
//!
//! A cursor on the working tree notes the tree's state when it finds its place. After any
//! change to the working tree its path may be wrong, so its next call finds its place
//! again from the root, taking the stored branches it already holds rather than reading
//! them again, since blocks never change.

use std::fmt;

use crate::block_store::{BlockKey, BlockStore};

use super::locate::{View, record_split, sizes};
use super::node::{Branch, Child};
use super::{BTree, BTreeError, RecordKey};

/// The most stored branches a cursor holds off its path.
const SPARES: usize = 8;

/// A read cursor on one record of a [`BTree`], in the working tree or in one flushed
/// version, made by [`BTree::cursor`] or [`BTree::cursor_at`].
///
/// It walks from the root only to find its place: the record's bounds, in one walk, and
/// the way to its first byte. It then keeps the path to the last bottom-level entry it
/// reached, so a read that goes on from there, or from a near offset, climbs only as high
/// as it must, and a scan of the record reads each branch and leaf once. Leaves are read
/// only when bytes are read from them.
///
/// [`next_record`](Self::next_record) moves it on to the next record in key order, by the
/// same path, so a scan of many records reads each branch and leaf once too.
///
/// Every call takes the tree the cursor was made from; with another tree, it gives wrong
/// answers. A cursor on the working tree may outlive edits: after any change to the
/// working tree, its next call finds its place again and sees the change.
pub struct Cursor {
    key: RecordKey,
    source: Source,
    /// The tree's state when the cursor last found its place; `None` if a walk to find it
    /// failed. For a flushed version, which never changes, any value means found.
    found: Option<u64>,
    /// The record's absolute start and its length, when the cursor last found its place.
    start: u64,
    len: u64,
    /// Root first. Each level but the last takes the entry the next one is under.
    path: Vec<Saved>,
    /// Stored branches the cursor read and holds off its path, found again by block.
    /// Boxed, as they move to and from the path.
    #[allow(clippy::vec_box)]
    spares: Vec<Box<Branch>>,
    /// The last stored leaf the cursor read.
    leaf: Option<(BlockKey, Vec<u8>)>,
}

/// What a cursor reads: the working tree, or the flushed version with this root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Working,
    Stored(Option<BlockKey>),
}

/// One level of a path between calls.
struct Saved {
    /// The branch if it was read from the store, `None` for a branch of the working tree
    /// in memory, which is found again under the level above.
    branch: Option<Box<Branch>>,
    /// The entry the path takes, and its absolute start.
    index: usize,
    start: u64,
}

/// One level of a path during a call.
struct Step<'t> {
    branch: View<'t>,
    index: usize,
    start: u64,
}

impl Cursor {
    pub(crate) fn new<S: BlockStore>(
        tree: &BTree<S>,
        source: Source,
        key: RecordKey,
    ) -> Result<Self, BTreeError> {
        tree.access.check_stop()?;
        let mut cursor = Self::unplaced(source, key);
        let path = cursor.find(tree)?;
        cursor.save(path);
        Ok(cursor)
    }

    /// A cursor on the first record whose key is `key` or above, or `None` if there is
    /// none. One walk, which reads what [`new`](Self::new) on that record would.
    pub(crate) fn from<S: BlockStore>(
        tree: &BTree<S>,
        source: Source,
        key: RecordKey,
    ) -> Result<Option<Self>, BTreeError> {
        tree.access.check_stop()?;
        let mut cursor = Self::unplaced(source, key);
        let mut path = Vec::new();
        let mut below = cursor.root(tree)?.map(|root| (root, 0));
        while let Some((branch, node_start)) = below.take() {
            let index = branch.entries.partition_point(|e| e.key < key.as_u128());
            if index == branch.entries.len() {
                // Only the root can lie wholly below the key.
                break;
            }
            let start = node_start + sizes(&branch.entries[..index]);
            if branch.level > 0 {
                below = Some((cursor.child(tree, &branch, index)?, start));
            }
            path.push(Step {
                branch,
                index,
                start,
            });
        }
        if path.is_empty() {
            return Ok(None);
        }
        cursor.settle(tree, &path)?;
        cursor.found = Some(tree.state);
        cursor.save(path);
        Ok(Some(cursor))
    }

    fn unplaced(source: Source, key: RecordKey) -> Self {
        Self {
            key,
            source,
            found: None,
            start: 0,
            len: 0,
            path: Vec::new(),
            spares: Vec::new(),
            leaf: None,
        }
    }

    pub fn key(&self) -> RecordKey {
        self.key
    }

    /// The record's length when the cursor last found its place: when it was made, or,
    /// for a cursor on the working tree, at its first call after a change. 0 for a
    /// missing record.
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Reads the record from `offset` into `buf`, as many bytes as fit or as are left, and
    /// returns how many: 0 at or past the record's end. Holes read as zeros. If a read
    /// from the store fails after some bytes, it returns those, and the failure comes
    /// again at the next call.
    pub fn read<S: BlockStore>(
        &mut self,
        tree: &BTree<S>,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, BTreeError> {
        let mut path = self.begin(tree)?;
        let result = self.read_path(tree, &mut path, offset, buf);
        self.save(path);
        result
    }

    /// The first offset at or after `from` that is stored in a leaf rather than a hole,
    /// as `SEEK_DATA` in Linux `lseek` finds it, or `None` if no leaf follows. It reads
    /// branches only.
    ///
    /// The answer follows how the bytes are stored, not what they are: a leaf may hold
    /// zeros, and a short hole that a flush stores as zeros is a hole before the flush
    /// and data after it.
    pub fn next_data<S: BlockStore>(
        &mut self,
        tree: &BTree<S>,
        from: u64,
    ) -> Result<Option<u64>, BTreeError> {
        self.next_of_kind(tree, from, false)
    }

    /// The first offset at or after `from` in a hole, or the record's end, which counts
    /// as one, as `SEEK_HOLE` in Linux `lseek` finds it; `None` if `from` is at or past
    /// the end. It reads branches only, and holes are as for
    /// [`next_data`](Self::next_data).
    pub fn next_hole<S: BlockStore>(
        &mut self,
        tree: &BTree<S>,
        from: u64,
    ) -> Result<Option<u64>, BTreeError> {
        self.next_of_kind(tree, from, true)
    }

    /// Moves on to the next record in key order, and returns whether there is one: if not,
    /// the cursor stays on the record it is on, as it does if a read fails. A cursor on a
    /// missing record moves to the first one after where it would be, and one on the
    /// working tree, after a change to it, to the first with a key above its own.
    ///
    /// It goes on along the path, and keeps as spares the branches it reads to find where
    /// the record ends, so moving through many records and reading them reads each branch
    /// and leaf once.
    pub fn next_record<S: BlockStore>(&mut self, tree: &BTree<S>) -> Result<bool, BTreeError> {
        self.next_record_to(tree, RecordKey::from_u128(u128::MAX))
    }

    /// [`next_record`](Self::next_record), but false, and no move, if the next record's key
    /// is above `last`.
    pub(crate) fn next_record_to<S: BlockStore>(
        &mut self,
        tree: &BTree<S>,
        last: RecordKey,
    ) -> Result<bool, BTreeError> {
        let mut path = self.begin(tree)?;
        let result = self.go_on(tree, &mut path, last);
        self.save(path);
        result
    }

    /// Takes the path to the next record's first byte, and the cursor with it. The cursor
    /// changes only once every read has succeeded: until then it is on its record, and the
    /// path, wherever it stopped, is one that a read there can go on from.
    fn go_on<'t, S: BlockStore>(
        &mut self,
        tree: &'t BTree<S>,
        path: &mut Vec<Step<'t>>,
        last: RecordKey,
    ) -> Result<bool, BTreeError> {
        let end = self.start + self.len;
        // With no path there is no record at or after the cursor's key.
        if path.first().is_none_or(|root| end >= root.branch.size()) {
            return Ok(false);
        }
        self.move_to(tree, path, end)?;
        let bottom = path.last().expect("a path has its root");
        if bottom.branch.entries[bottom.index].key > last.as_u128() {
            return Ok(false);
        }
        self.settle(tree, path)?;
        Ok(true)
    }

    /// Puts the cursor on the record whose first entry is at the path's end. The record's
    /// end is found along the path, from the bottom up: it is at the first entry of
    /// another record, or under the first child that holds one, whose branches are read,
    /// and kept as spares, to see whether it begins with the record's tail.
    fn settle<S: BlockStore>(
        &mut self,
        tree: &BTree<S>,
        path: &[Step<'_>],
    ) -> Result<(), BTreeError> {
        let bottom = path.last().expect("a path has its root");
        let key = bottom.branch.entries[bottom.index].key;
        let mut end = bottom.start;
        for step in path.iter().rev() {
            // Above the bottom, the entry on the path was counted on the level below.
            let after = step.index + usize::from(step.branch.level > 0);
            let past = after + step.branch.entries[after..].partition_point(|e| e.key <= key);
            end += sizes(&step.branch.entries[after..past]);
            if past < step.branch.entries.len() {
                if step.branch.level > 0 {
                    let child = self.child(tree, &step.branch, past)?;
                    end += self.end_below(tree, child, key)?;
                }
                break;
            }
        }
        self.key = RecordKey::from_u128(key);
        self.start = bottom.start;
        self.len = end - bottom.start;
        Ok(())
    }

    fn next_of_kind<S: BlockStore>(
        &mut self,
        tree: &BTree<S>,
        from: u64,
        hole: bool,
    ) -> Result<Option<u64>, BTreeError> {
        let mut path = self.begin(tree)?;
        let result = self.find_kind(tree, &mut path, from, hole);
        self.save(path);
        result
    }

    /// The path as steps again, finding the cursor's place first if the tree has changed
    /// since it last did.
    fn begin<'t, S: BlockStore>(
        &mut self,
        tree: &'t BTree<S>,
    ) -> Result<Vec<Step<'t>>, BTreeError> {
        tree.access.check_stop()?;
        let current = match self.source {
            Source::Working => self.found == Some(tree.state),
            Source::Stored(_) => self.found.is_some(),
        };
        if current && let Some(path) = self.resume(tree) {
            return Ok(path);
        }
        self.find(tree)
    }

    /// Finds the record's bounds and the way to its first byte, in one walk from the
    /// root as [`record_bounds`](super::locate::record_bounds) takes, keeping as spares
    /// the stored branches on the way to its end, which a scan reaches last.
    fn find<'t, S: BlockStore>(&mut self, tree: &'t BTree<S>) -> Result<Vec<Step<'t>>, BTreeError> {
        self.found = None;
        for level in std::mem::take(&mut self.path) {
            if let Some(branch) = level.branch {
                self.spare(branch);
            }
        }
        let key = self.key.as_u128();
        let mut path = Vec::new();
        let mut end = None;
        let mut below = self.root(tree)?.map(|root| (root, 0));
        while let Some((branch, node_start)) = below.take() {
            let (first, past) = record_split(&branch, key);
            if first == branch.entries.len() {
                // Only the root can lie wholly below the key: the record is missing.
                self.spare_view(branch);
                break;
            }
            let start = node_start + sizes(&branch.entries[..first]);
            if end.is_none() {
                let within = sizes(&branch.entries[first..past]);
                if branch.level == 0 {
                    end = Some(start + within);
                } else if past > first {
                    // The two ends part here.
                    let tail = if past < branch.entries.len() {
                        let child = self.child(tree, &branch, past)?;
                        self.end_below(tree, child, key)?
                    } else {
                        0
                    };
                    end = Some(start + within + tail);
                }
            }
            if branch.level > 0 {
                below = Some((self.child(tree, &branch, first)?, start));
            }
            path.push(Step {
                branch,
                index: first,
                start,
            });
        }
        self.start = path.last().map_or(0, |step| step.start);
        self.len = end.map_or(0, |end| end - self.start);
        self.found = Some(tree.state);
        Ok(path)
    }

    /// The bytes under `node` of records with keys up to `key`: where record `key` ends
    /// under `node`. The stored branches it reads are kept as spares.
    fn end_below<'t, S: BlockStore>(
        &mut self,
        tree: &'t BTree<S>,
        node: View<'t>,
        key: u128,
    ) -> Result<u64, BTreeError> {
        let past = node.entries.partition_point(|e| e.key <= key);
        let before = sizes(&node.entries[..past]);
        let below = if node.level > 0 && past < node.entries.len() {
            match self.child(tree, &node, past) {
                Ok(child) => self.end_below(tree, child, key),
                Err(err) => Err(err),
            }
        } else {
            Ok(0)
        };
        self.spare_view(node);
        Ok(before + below?)
    }

    /// The saved path as steps, with the branches in memory found again from the root by
    /// the indices on the path. `None`, and the path gone, if the tree does not have the
    /// branches the path holds where it holds them, which the tree's state rules out.
    fn resume<'t, S: BlockStore>(&mut self, tree: &'t BTree<S>) -> Option<Vec<Step<'t>>> {
        let levels = std::mem::take(&mut self.path);
        let mut path: Vec<Step<'t>> = Vec::with_capacity(levels.len());
        for level in levels {
            let step = self.found_again(tree, path.last(), level)?;
            path.push(step);
        }
        Some(path)
    }

    /// A saved level as a step again, under `parent`, or as the root. `None` if the tree
    /// does not have it there.
    fn found_again<'t, S: BlockStore>(
        &self,
        tree: &'t BTree<S>,
        parent: Option<&Step<'t>>,
        level: Saved,
    ) -> Option<Step<'t>> {
        // What the tree has at this level: a branch in memory, or a block.
        let there: Result<&'t Branch, Option<BlockKey>> = match parent {
            None => match (self.source, &tree.root) {
                (Source::Stored(root), _) => Err(root),
                (Source::Working, Some(Child::Branch(branch))) => Ok(branch),
                (Source::Working, Some(Child::Stored(block))) => Err(Some(*block)),
                (Source::Working, _) => Err(None),
            },
            Some(parent) => {
                let in_memory = match parent.branch {
                    View::Borrowed(branch) => match &branch.entries[parent.index].child {
                        Child::Branch(child) => Some(&**child),
                        _ => None,
                    },
                    View::Owned(_) => None,
                };
                in_memory.ok_or(parent.branch.entries[parent.index].child.block_key())
            }
        };
        let branch = match (there, level.branch) {
            (Ok(branch), None) => View::Borrowed(branch),
            (Err(Some(block)), Some(branch)) if branch.stored == Some(block) => View::Owned(branch),
            _ => return None,
        };
        (level.index < branch.entries.len()).then_some(Step {
            branch,
            index: level.index,
            start: level.start,
        })
    }

    /// Keeps the path between calls.
    fn save(&mut self, path: Vec<Step<'_>>) {
        self.path = path
            .into_iter()
            .map(|step| Saved {
                branch: match step.branch {
                    View::Owned(branch) => Some(branch),
                    View::Borrowed(_) => None,
                },
                index: step.index,
                start: step.start,
            })
            .collect();
    }

    /// Moves the path to the bottom-level entry that holds absolute position `pos`,
    /// which must be in the record: it climbs until a branch on the path covers `pos`,
    /// moves along that branch, and goes down. The branches it climbs out of are
    /// dropped. If a read fails, the path stays a path from the root, which the next
    /// move goes on from.
    fn move_to<'t, S: BlockStore>(
        &mut self,
        tree: &'t BTree<S>,
        path: &mut Vec<Step<'t>>,
        pos: u64,
    ) -> Result<(), BTreeError> {
        if path.is_empty() {
            let root = self.root(tree)?.ok_or(BTreeError::Corrupt(
                "a cursor's record is past the tree's end",
            ))?;
            path.push(Step {
                branch: root,
                index: 0,
                start: 0,
            });
        }
        // The branch at the end of the path covers what its entry in the level above
        // does. The root covers everything.
        while path.len() > 1 {
            let parent = &path[path.len() - 2];
            let size = parent.branch.entries[parent.index].size;
            if parent.start <= pos && pos - parent.start < size {
                break;
            }
            path.pop();
        }
        loop {
            let step = path.last_mut().expect("a path has its root");
            let entries = &step.branch.entries;
            while pos < step.start && step.index > 0 {
                step.index -= 1;
                step.start -= entries[step.index].size;
            }
            while step.index + 1 < entries.len() && pos >= step.start + entries[step.index].size {
                step.start += entries[step.index].size;
                step.index += 1;
            }
            // Only a stored branch whose keys are out of order, or a mistake here, can
            // leave an entry that does not hold `pos`; a search that steps from entry to
            // entry would then go round for ever, and a read take bytes from the wrong
            // place.
            if pos < step.start || pos - step.start >= entries[step.index].size {
                return Err(BTreeError::Corrupt(
                    "a cursor's branch does not hold the position under it",
                ));
            }
            if step.branch.level == 0 {
                return Ok(());
            }
            let child = self.child(tree, &step.branch, step.index)?;
            let start = step.start;
            path.push(Step {
                branch: child,
                index: 0,
                start,
            });
        }
    }

    fn read_path<'t, S: BlockStore>(
        &mut self,
        tree: &'t BTree<S>,
        path: &mut Vec<Step<'t>>,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, BTreeError> {
        let wanted = (buf.len() as u64).min(self.len.saturating_sub(offset)) as usize;
        let mut done = 0;
        while done < wanted {
            let pos = self.start + offset + done as u64;
            match self.read_entry(tree, path, pos, &mut buf[done..wanted]) {
                Ok(n) => done += n,
                Err(_) if done > 0 => break,
                Err(err) => return Err(err),
            }
        }
        Ok(done)
    }

    /// Reads into `out`, from absolute position `pos`, what the bottom-level entry that
    /// holds `pos` has, and returns how many bytes.
    fn read_entry<'t, S: BlockStore>(
        &mut self,
        tree: &'t BTree<S>,
        path: &mut Vec<Step<'t>>,
        pos: u64,
        out: &mut [u8],
    ) -> Result<usize, BTreeError> {
        self.move_to(tree, path, pos)?;
        let step = path.last().expect("a path has its root");
        let entry = &step.branch.entries[step.index];
        let within = pos - step.start;
        let n = (entry.size - within).min(out.len() as u64) as usize;
        let out = &mut out[..n];
        match &entry.child {
            Child::Hole => out.fill(0),
            Child::Leaf(leaf) => {
                let at = within as usize;
                out.copy_from_slice(&leaf.bytes[at..at + n]);
            }
            Child::Stored(block) => {
                let at = within as usize;
                let bytes = self.leaf_bytes(tree, *block, entry.size)?;
                out.copy_from_slice(&bytes[at..at + n]);
            }
            Child::Branch(_) => return Err(BTreeError::Corrupt("a branch at the bottom level")),
        }
        Ok(n)
    }

    /// The first offset at or after `from` in a hole (`hole`) or in a leaf, stepping
    /// through the record's bottom-level entries.
    fn find_kind<'t, S: BlockStore>(
        &mut self,
        tree: &'t BTree<S>,
        path: &mut Vec<Step<'t>>,
        from: u64,
        hole: bool,
    ) -> Result<Option<u64>, BTreeError> {
        if from >= self.len {
            return Ok(None);
        }
        let end = self.start + self.len;
        let mut pos = self.start + from;
        loop {
            self.move_to(tree, path, pos)?;
            let step = path.last().expect("a path has its root");
            let entry = &step.branch.entries[step.index];
            if entry.is_hole() == hole {
                return Ok(Some(pos - self.start));
            }
            pos = step.start + entry.size;
            if pos >= end {
                return Ok(hole.then_some(self.len));
            }
        }
    }

    /// The root of what the cursor reads, `None` for an empty tree.
    fn root<'t, S: BlockStore>(
        &mut self,
        tree: &'t BTree<S>,
    ) -> Result<Option<View<'t>>, BTreeError> {
        let block = match (self.source, &tree.root) {
            (Source::Stored(root), _) => root,
            (Source::Working, None) => None,
            (Source::Working, Some(Child::Branch(branch))) => {
                return Ok(Some(View::Borrowed(branch)));
            }
            (Source::Working, Some(Child::Stored(block))) => Some(*block),
            (Source::Working, Some(_)) => {
                return Err(BTreeError::Corrupt("the root is not a branch"));
            }
        };
        let Some(block) = block else {
            return Ok(None);
        };
        if let Some(branch) = self.take_spare(block) {
            return Ok(Some(View::Owned(branch)));
        }
        Ok(Some(View::Owned(Box::new(tree.access.read_branch(block)?))))
    }

    /// The branch under entry `index` of `parent`: the tree's own if it is in memory, a
    /// spare, or read from the store.
    fn child<'t, S: BlockStore>(
        &mut self,
        tree: &'t BTree<S>,
        parent: &View<'t>,
        index: usize,
    ) -> Result<View<'t>, BTreeError> {
        if let View::Borrowed(branch) = *parent
            && let Child::Branch(child) = &branch.entries[index].child
        {
            return Ok(View::Borrowed(child));
        }
        let entry = &parent.entries[index];
        let Child::Stored(block) = entry.child else {
            return Err(BTreeError::Corrupt(
                "an entry above the bottom level is not a branch",
            ));
        };
        let level = parent.level - 1;
        if let Some(branch) = self.take_spare(block)
            && branch.level == level
            && branch.size() == entry.size
            && branch.last_key() == entry.key
        {
            return Ok(View::Owned(branch));
        }
        let branch = tree.access.read_child_branch(block, level, entry)?;
        Ok(View::Owned(Box::new(branch)))
    }

    /// The bytes of the stored leaf `block`, read once and kept until another is read.
    fn leaf_bytes<S: BlockStore>(
        &mut self,
        tree: &BTree<S>,
        block: BlockKey,
        size: u64,
    ) -> Result<&[u8], BTreeError> {
        if self.leaf.as_ref().is_none_or(|(held, _)| *held != block) {
            let bytes = tree.access.read_leaf(block, size)?;
            self.leaf = Some((block, bytes));
        }
        Ok(&self.leaf.as_ref().expect("the leaf was just read").1)
    }

    fn take_spare(&mut self, block: BlockKey) -> Option<Box<Branch>> {
        let at = self
            .spares
            .iter()
            .position(|branch| branch.stored == Some(block))?;
        Some(self.spares.swap_remove(at))
    }

    fn spare(&mut self, branch: Box<Branch>) {
        if self.spares.len() >= SPARES {
            self.spares.remove(0);
        }
        self.spares.push(branch);
    }

    fn spare_view(&mut self, view: View<'_>) {
        if let View::Owned(branch) = view {
            self.spare(branch);
        }
    }
}

impl fmt::Debug for Cursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cursor")
            .field("key", &self.key)
            .field("source", &self.source)
            .field("start", &self.start)
            .field("len", &self.len)
            .field("depth", &self.path.len())
            .finish_non_exhaustive()
    }
}
