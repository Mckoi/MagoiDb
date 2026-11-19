//! Walks that find positions and read bytes. They work the same on the working tree
//! and on a stored version, because sizes and keys are correct in both. A walk reads
//! stored nodes as it needs them. Read-only walks keep nothing they read; the `_keeping`
//! walks of an edit or an append keep the branches they read in the working tree.

use std::collections::VecDeque;
use std::ops::Deref;

use crate::block_store::{BlockKey, BlockStore};

use super::BTreeError;
use super::access::Access;
use super::node::{Branch, Child, Entry, Graft};

/// A branch borrowed from the working tree, or read from the store for one walk.
pub(crate) enum View<'a> {
    Borrowed(&'a Branch),
    Owned(Box<Branch>),
}

impl Deref for View<'_> {
    type Target = Branch;

    fn deref(&self) -> &Branch {
        match self {
            View::Borrowed(branch) => branch,
            View::Owned(branch) => branch,
        }
    }
}

/// The root of the working tree, reading it if it is only stored.
pub(crate) fn working_root<'a, S: BlockStore>(
    access: &Access<S>,
    root: Option<&'a Child>,
) -> Result<Option<View<'a>>, BTreeError> {
    match root {
        None => Ok(None),
        Some(Child::Branch(branch)) => Ok(Some(View::Borrowed(branch))),
        Some(Child::Stored(block)) => Ok(Some(View::Owned(Box::new(access.read_branch(*block)?)))),
        Some(_) => Err(BTreeError::Corrupt("the root is not a branch")),
    }
}

/// The root of a stored version.
pub(crate) fn stored_root<S: BlockStore>(
    access: &Access<S>,
    root: Option<BlockKey>,
) -> Result<Option<View<'static>>, BTreeError> {
    root.map(|block| Ok(View::Owned(Box::new(access.read_branch(block)?))))
        .transpose()
}

/// The branch an entry of a branch at `level + 1` refers to.
pub(crate) fn child_branch<'a, S: BlockStore>(
    access: &Access<S>,
    entry: &'a Entry,
    level: u8,
) -> Result<View<'a>, BTreeError> {
    match &entry.child {
        Child::Branch(branch) => Ok(View::Borrowed(branch)),
        Child::Stored(block) => Ok(View::Owned(Box::new(
            access.read_child_branch(*block, level, entry)?,
        ))),
        _ => Err(BTreeError::Corrupt(
            "an entry above the bottom level is not a branch",
        )),
    }
}

/// Bytes that belong to records with a key below `key`, or at most `key` when
/// `inclusive`. With `inclusive` false this is the start of record `key`, and with it
/// true the end.
pub(crate) fn bytes_before<S: BlockStore>(
    access: &Access<S>,
    node: &Branch,
    key: u128,
    inclusive: bool,
) -> Result<u64, BTreeError> {
    let mut sum = 0;
    for entry in &node.entries {
        let before = if inclusive {
            entry.key <= key
        } else {
            entry.key < key
        };
        if before {
            sum += entry.size;
            continue;
        }
        if node.level == 0 {
            return Ok(sum);
        }
        let child = child_branch(access, entry, node.level - 1)?;
        return Ok(sum + bytes_before(access, &child, key, inclusive)?);
    }
    Ok(sum)
}

/// Where record `key` lies among `node`'s entries: the first entry whose highest key is
/// at least `key`, and the first whose highest key is above it. The entries between
/// have `key` as their highest key: the first of them may begin with lower keys, and
/// the others hold only the record. So the record's start is under the first index,
/// and its end under the second, whose child may begin with the record's tail, or at
/// the node's end. When the two are equal, one child holds both ends.
pub(crate) fn record_split(node: &Branch, key: u128) -> (usize, usize) {
    let first = node.entries.partition_point(|e| e.key < key);
    let past = first + node.entries[first..].partition_point(|e| e.key <= key);
    (first, past)
}

/// The bytes under `entries`.
pub(crate) fn sizes(entries: &[Entry]) -> u64 {
    entries.iter().map(|e| e.size).sum()
}

/// The start and end of record `key` in the working tree, for an edit, in one walk as
/// [`record_bounds`] takes. Unlike it, the branches it reads stay in memory as clean
/// nodes, so editing the same place again reads nothing. Its end half is the walk that
/// [`record_end_keeping`] takes from the root.
pub(crate) fn record_bounds_keeping<S: BlockStore>(
    access: &Access<S>,
    root: &mut Option<Child>,
    key: u128,
    clock: u64,
) -> Result<(u64, u64), BTreeError> {
    let Some(child) = root.as_mut() else {
        return Ok((0, 0));
    };
    if let Child::Stored(block) = *child {
        let mut branch = access.read_branch(block)?;
        branch.touched = clock;
        *child = Child::Branch(Box::new(branch));
    }
    let Child::Branch(branch) = child else {
        return Err(BTreeError::Corrupt("the root is not a branch"));
    };
    bounds_keeping(access, branch, key, clock)
}

/// The start and end of record `key` under `node`, keeping the branches it reads.
fn bounds_keeping<S: BlockStore>(
    access: &Access<S>,
    node: &mut Branch,
    key: u128,
    clock: u64,
) -> Result<(u64, u64), BTreeError> {
    let result = bounds_keeping_below(access, node, key, clock);
    // Whatever was loaded beneath counts toward memory, even after a failed read.
    node.refresh_mem();
    result
}

fn bounds_keeping_below<S: BlockStore>(
    access: &Access<S>,
    node: &mut Branch,
    key: u128,
    clock: u64,
) -> Result<(u64, u64), BTreeError> {
    let level = node.level;
    let (first, past) = record_split(node, key);
    let start = sizes(&node.entries[..first]);
    let end = start + sizes(&node.entries[first..past]);
    if level == 0 {
        return Ok((start, end));
    }
    if first == past {
        // Both ends are under one child, or at the node's end if the record is above
        // every key here.
        let Some(entry) = node.entries.get_mut(first) else {
            return Ok((start, start));
        };
        keep_child(access, entry, level - 1, clock)?;
        let (s, e) = bounds_keeping(access, entry.child.branch_mut(), key, clock)?;
        return Ok((start + s, start + e));
    }
    // The two ends part here.
    let entry = &mut node.entries[first];
    keep_child(access, entry, level - 1, clock)?;
    let s = start_keeping(access, entry.child.branch_mut(), key, clock)?;
    let e = match node.entries.get_mut(past) {
        None => 0,
        Some(entry) => {
            keep_child(access, entry, level - 1, clock)?;
            end_keeping(access, entry.child.branch_mut(), key, true, clock)?.0
        }
    };
    Ok((start + s, end + e))
}

/// The bytes under `node` of records with keys below `key`: the start of record `key`.
/// [`bytes_before`], keeping the branches it reads in memory.
fn start_keeping<S: BlockStore>(
    access: &Access<S>,
    node: &mut Branch,
    key: u128,
    clock: u64,
) -> Result<u64, BTreeError> {
    let level = node.level;
    let mut sum = 0;
    let mut result = Ok(());
    for entry in &mut node.entries {
        if entry.key < key {
            sum += entry.size;
            continue;
        }
        if level > 0 {
            result = keep_child(access, entry, level - 1, clock).and_then(|()| {
                sum += start_keeping(access, entry.child.branch_mut(), key, clock)?;
                Ok(())
            });
        }
        break;
    }
    // Whatever was loaded beneath counts toward memory, even after a failed read.
    node.refresh_mem();
    result.map(|()| sum)
}

/// The end of record `key` in the working tree as an absolute position, and whether
/// the byte before it belongs to the record, that is whether the record has any bytes.
/// One walk, without the start. The branches it reads stay in memory, as for
/// [`record_bounds_keeping`].
pub(crate) fn record_end_keeping<S: BlockStore>(
    access: &Access<S>,
    root: &mut Option<Child>,
    key: u128,
    clock: u64,
) -> Result<(u64, bool), BTreeError> {
    let Some(child) = root.as_mut() else {
        return Ok((0, false));
    };
    if let Child::Stored(block) = *child {
        let mut branch = access.read_branch(block)?;
        branch.touched = clock;
        *child = Child::Branch(Box::new(branch));
    }
    let Child::Branch(branch) = child else {
        return Err(BTreeError::Corrupt("the root is not a branch"));
    };
    end_keeping(access, branch, key, false, clock)
}

/// The bytes under `node` of records with keys up to `key`, and whether the last of
/// them belongs to `key`. `before_is_key` says whether the entry before `node`'s first,
/// in the order of the whole tree, belongs to the record: the answer when `node` has
/// no such bytes. So the flag is carried down from the lowest level where the walk
/// did not take the first entry, perhaps the root.
fn end_keeping<S: BlockStore>(
    access: &Access<S>,
    node: &mut Branch,
    key: u128,
    before_is_key: bool,
    clock: u64,
) -> Result<(u64, bool), BTreeError> {
    let level = node.level;
    let mut sum = 0;
    let mut previous_is_key = before_is_key;
    let mut result = Ok(());
    for entry in &mut node.entries {
        if entry.key <= key {
            sum += entry.size;
            previous_is_key = entry.key == key;
            continue;
        }
        // The record's end is at this entry's start, or inside it if it begins with
        // the record's tail.
        if level > 0 {
            result = keep_child(access, entry, level - 1, clock).and_then(|()| {
                let child = entry.child.branch_mut();
                let (bytes, is_key) = end_keeping(access, child, key, previous_is_key, clock)?;
                sum += bytes;
                previous_is_key = is_key;
                Ok(())
            });
        }
        break;
    }
    // Whatever was loaded beneath counts toward memory, even after a failed read.
    node.refresh_mem();
    result.map(|()| (sum, previous_is_key))
}

/// Loads a stored branch child into memory, unchanged.
fn keep_child<S: BlockStore>(
    access: &Access<S>,
    entry: &mut Entry,
    level: u8,
    clock: u64,
) -> Result<(), BTreeError> {
    match entry.child {
        Child::Stored(block) => {
            let mut branch = access.read_child_branch(block, level, entry)?;
            branch.touched = clock;
            entry.child = Child::Branch(Box::new(branch));
            Ok(())
        }
        Child::Branch(_) => Ok(()),
        _ => Err(BTreeError::Corrupt(
            "an entry above the bottom level is not a branch",
        )),
    }
}

/// The start and end of record `key`, as absolute positions. One walk: the ways to the
/// start and to the end are the same down to the first branch where they part, and only
/// below it are both taken. So a record under one bottom branch costs one walk.
pub(crate) fn record_bounds<S: BlockStore>(
    access: &Access<S>,
    root: Option<&Branch>,
    key: u128,
) -> Result<(u64, u64), BTreeError> {
    match root {
        None => Ok((0, 0)),
        Some(root) => bounds_below(access, root, key),
    }
}

/// The start and end of record `key` under `node`.
fn bounds_below<S: BlockStore>(
    access: &Access<S>,
    node: &Branch,
    key: u128,
) -> Result<(u64, u64), BTreeError> {
    let (first, past) = record_split(node, key);
    let start = sizes(&node.entries[..first]);
    let end = start + sizes(&node.entries[first..past]);
    if node.level == 0 {
        return Ok((start, end));
    }
    if first == past {
        // Both ends are under one child, or at the node's end if the record is above
        // every key here.
        let Some(entry) = node.entries.get(first) else {
            return Ok((start, start));
        };
        let child = child_branch(access, entry, node.level - 1)?;
        let (s, e) = bounds_below(access, &child, key)?;
        return Ok((start + s, start + e));
    }
    // The two ends part here.
    let child = child_branch(access, &node.entries[first], node.level - 1)?;
    let s = bytes_before(access, &child, key, false)?;
    let e = match node.entries.get(past) {
        None => 0,
        Some(entry) => {
            let child = child_branch(access, entry, node.level - 1)?;
            bytes_before(access, &child, key, true)?
        }
    };
    Ok((start + s, end + e))
}

/// The lowest record key under `node` above `after`, or the lowest of all when `after`
/// is `None`. One walk: at each level it goes into the first entry whose highest key is
/// above `after`. That child holds such a key, so the bottom-level entry the walk
/// reaches is the next record's.
pub(crate) fn next_key<S: BlockStore>(
    access: &Access<S>,
    node: &Branch,
    after: Option<u128>,
) -> Result<Option<u128>, BTreeError> {
    let Some(entry) = node
        .entries
        .iter()
        .find(|e| after.is_none_or(|a| e.key > a))
    else {
        return Ok(None);
    };
    if node.level == 0 {
        return Ok(Some(entry.key));
    }
    let child = child_branch(access, entry, node.level - 1)?;
    match next_key(access, &child, after)? {
        Some(key) => Ok(Some(key)),
        None => Err(BTreeError::Corrupt(
            "a branch's key is above every key beneath it",
        )),
    }
}

/// Appends the bottom-level entries of record `key` under `node` to `out`, as grafts.
/// Reads branches only. Returns true once the walk has passed the record's end.
pub(crate) fn record_grafts<S: BlockStore>(
    access: &Access<S>,
    node: &Branch,
    key: u128,
    out: &mut Vec<Graft>,
) -> Result<bool, BTreeError> {
    for entry in &node.entries {
        if entry.key < key {
            continue;
        }
        if node.level == 0 {
            if entry.key > key {
                return Ok(true);
            }
            out.push(Graft {
                block: graft_block(entry)?,
                size: entry.size,
            });
        } else {
            // A child whose highest key is above the record's can still begin with
            // the record's tail.
            let child = child_branch(access, entry, node.level - 1)?;
            if record_grafts(access, &child, key, out)? || entry.key > key {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// One bottom-level entry of a record, as a compaction plans from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Span {
    pub(crate) size: u64,
    pub(crate) hole: bool,
    /// A leaf in memory that differs from the store.
    pub(crate) dirty: bool,
    /// How many entries were joined into it: more than one only for a hole whose
    /// pieces are in different bottom branches.
    pub(crate) entries: u32,
}

/// Appends to `out` the bottom-level entries of record `key` under `node`, in the
/// working tree or a stored version, with neighbouring holes joined. Reads branches
/// only. Returns true once the walk has passed the record's end.
pub(crate) fn record_spans<S: BlockStore>(
    access: &Access<S>,
    node: &Branch,
    key: u128,
    out: &mut Vec<Span>,
) -> Result<bool, BTreeError> {
    for entry in &node.entries {
        if entry.key < key {
            continue;
        }
        if node.level == 0 {
            if entry.key > key {
                return Ok(true);
            }
            let hole = entry.is_hole();
            match out.last_mut() {
                Some(last) if hole && last.hole => {
                    last.size += entry.size;
                    last.entries += 1;
                }
                _ => out.push(Span {
                    size: entry.size,
                    hole,
                    dirty: entry.child.is_dirty(),
                    entries: 1,
                }),
            }
        } else {
            let child = child_branch(access, entry, node.level - 1)?;
            if record_spans(access, &child, key, out)? || entry.key > key {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The block a bottom-level entry grafts, `None` for a hole.
fn graft_block(entry: &Entry) -> Result<Option<BlockKey>, BTreeError> {
    match &entry.child {
        Child::Hole => Ok(None),
        Child::Stored(block) => Ok(Some(*block)),
        Child::Leaf(leaf) => leaf
            .stored
            .map(Some)
            .ok_or(BTreeError::Corrupt("a grafted leaf is not stored")),
        Child::Branch(_) => Err(BTreeError::Corrupt("a branch at the bottom level")),
    }
}

/// What [`suffix_grafts`] collects: the bottom-level entries of one record from an
/// offset into it to its end, as grafts.
pub(crate) struct SuffixGrafts {
    /// Where in the record the grafts begin.
    offset: u64,
    /// The record's bytes the walk has passed: once it is done, the record's length.
    pub(crate) seen: u64,
    pub(crate) grafts: Vec<Graft>,
    /// Set, and the walk stopped, when the offset falls inside a leaf.
    pub(crate) inside_leaf: bool,
}

impl SuffixGrafts {
    pub(crate) fn new(offset: u64) -> Self {
        Self {
            offset,
            seen: 0,
            grafts: Vec::new(),
            inside_leaf: false,
        }
    }

    /// Takes the record's next bottom-level entry: skipped if it ends at or before the
    /// offset, cut if it is a hole the offset falls inside, and whole if it starts at or
    /// after the offset. False, and nothing taken, if the offset falls inside a leaf.
    fn take(&mut self, entry: &Entry) -> Result<bool, BTreeError> {
        let block = graft_block(entry)?;
        let start = self.seen;
        let end = start + entry.size;
        if end > self.offset {
            if start >= self.offset {
                self.grafts.push(Graft {
                    block,
                    size: entry.size,
                });
            } else if block.is_none() {
                self.grafts.push(Graft {
                    block: None,
                    size: end - self.offset,
                });
            } else {
                self.inside_leaf = true;
                return Ok(false);
            }
        }
        self.seen = end;
        Ok(true)
    }
}

/// Collects into `walk` record `key`'s bottom-level entries under `node`, from the
/// walk's offset to the record's end, as grafts. A child that holds nothing but the
/// record, and ends at or before the offset, is skipped by its size, unread. So the
/// walk reads the branches on the way to the record's start and those over the
/// suffix, and none wholly before the offset. `before_is_key` is as for
/// [`record_pieces`]. Returns true once the walk has passed the record's end, or found
/// the offset inside a leaf.
pub(crate) fn suffix_grafts<S: BlockStore>(
    access: &Access<S>,
    node: &Branch,
    key: u128,
    before_is_key: bool,
    walk: &mut SuffixGrafts,
) -> Result<bool, BTreeError> {
    let mut previous_is_key = before_is_key;
    for entry in &node.entries {
        if entry.key < key {
            previous_is_key = false;
            continue;
        }
        if node.level == 0 {
            if entry.key > key || !walk.take(entry)? {
                return Ok(true);
            }
        } else if entry.key == key && previous_is_key && walk.seen + entry.size <= walk.offset {
            // Its keys run from the key before it to its own, and both are `key`.
            walk.seen += entry.size;
        } else {
            let child = child_branch(access, entry, node.level - 1)?;
            if suffix_grafts(access, &child, key, previous_is_key, walk)? || entry.key > key {
                return Ok(true);
            }
        }
        previous_is_key = entry.key == key;
    }
    Ok(false)
}

/// A stretch of one record in a stored version, while two versions are compared.
enum Piece {
    Leaf(BlockKey, u64),
    Hole(u64),
    /// A whole subtree, not yet read, that holds nothing but the record.
    Subtree {
        block: BlockKey,
        size: u64,
        key: u128,
        level: u8,
    },
}

impl Piece {
    fn size(&self) -> u64 {
        match self {
            Piece::Leaf(_, size) | Piece::Hole(size) | Piece::Subtree { size, .. } => *size,
        }
    }
}

/// One version's pieces of a record, front first, and the bytes they cover.
#[derive(Default)]
struct Pieces {
    queue: VecDeque<Piece>,
    len: u64,
}

impl Pieces {
    /// Record `key`'s pieces in the version under `root`, until they cover `limit`
    /// bytes or the record ends.
    fn collect<S: BlockStore>(
        access: &Access<S>,
        root: Option<&Branch>,
        key: u128,
        limit: u64,
    ) -> Result<Self, BTreeError> {
        let mut pieces = Self::default();
        if let Some(root) = root {
            record_pieces(access, root, key, false, limit, &mut pieces)?;
        }
        Ok(pieces)
    }

    fn push(&mut self, piece: Piece) {
        self.len += piece.size();
        self.queue.push_back(piece);
    }
}

/// Appends to `out` record `key`'s pieces under `node`, until they cover `limit`
/// bytes. A subtree that holds only the record is added unread. `before_is_key` says
/// whether the entry before `node`'s first, in the order of the whole tree, belongs to
/// the record. Returns true once the walk has passed the record's end or the pieces
/// cover `limit`, so no branch past either is read.
fn record_pieces<S: BlockStore>(
    access: &Access<S>,
    node: &Branch,
    key: u128,
    before_is_key: bool,
    limit: u64,
    out: &mut Pieces,
) -> Result<bool, BTreeError> {
    let mut previous_is_key = before_is_key;
    for entry in &node.entries {
        if out.len >= limit {
            return Ok(true);
        }
        if entry.key < key {
            previous_is_key = false;
            continue;
        }
        if node.level == 0 {
            if entry.key > key {
                return Ok(true);
            }
            out.push(bottom_piece(entry)?);
        } else if entry.key == key
            && previous_is_key
            && let Some(block) = entry.child.block_key()
        {
            // Its keys run from the key before it to its own, and both are `key`.
            out.push(Piece::Subtree {
                block,
                size: entry.size,
                key,
                level: node.level - 1,
            });
        } else {
            let child = child_branch(access, entry, node.level - 1)?;
            if record_pieces(access, &child, key, previous_is_key, limit, out)? || entry.key > key {
                return Ok(true);
            }
        }
        previous_is_key = entry.key == key;
    }
    Ok(false)
}

fn bottom_piece(entry: &Entry) -> Result<Piece, BTreeError> {
    match &entry.child {
        Child::Hole => Ok(Piece::Hole(entry.size)),
        child => child
            .block_key()
            .map(|block| Piece::Leaf(block, entry.size))
            .ok_or(BTreeError::Corrupt(
                "a leaf in a stored version is not stored",
            )),
    }
}

/// Replaces the subtree at the front of `pieces` with its children.
fn expand<S: BlockStore>(
    access: &Access<S>,
    pieces: &mut VecDeque<Piece>,
) -> Result<(), BTreeError> {
    let Some(Piece::Subtree {
        block,
        size,
        key,
        level,
    }) = pieces.pop_front()
    else {
        unreachable!("only a subtree is expanded");
    };
    let branch = access.read_child_branch(block, level, &Entry::stored(block, size, key))?;
    for entry in branch.entries.iter().rev() {
        let piece = if level == 0 {
            bottom_piece(entry)?
        } else {
            Piece::Subtree {
                block: entry.child.block_key().expect("a stored branch's child"),
                size: entry.size,
                key: entry.key,
                level: level - 1,
            }
        };
        pieces.push_front(piece);
    }
    Ok(())
}

/// Whether record `key` is stored as the same leaves and holes, in the same order,
/// in two stored versions. Neighbouring holes count as one, since how a run of zeros
/// is cut into holes says nothing about the bytes. A subtree that is the same block
/// in both is skipped unread, and no leaf is read.
pub(crate) fn same_record<S: BlockStore>(
    access: &Access<S>,
    a: Option<&Branch>,
    b: Option<&Branch>,
    key: u128,
) -> Result<bool, BTreeError> {
    let pa = Pieces::collect(access, a, key, u64::MAX)?;
    let pb = Pieces::collect(access, b, key, u64::MAX)?;
    same_pieces(access, pa.queue, pb.queue, u64::MAX)
}

/// Whether the first `len` bytes of record `key` are stored as the same leaves and
/// holes in two stored versions, compared as [`same_record`] compares a whole record.
/// A hole that `len` falls inside counts up to `len` in each, and a leaf that it falls
/// inside counts as the same only if it is the same block in both. False if the record
/// is shorter than `len` in either. No leaf is read, and no branch past `len`.
pub(crate) fn same_prefix<S: BlockStore>(
    access: &Access<S>,
    a: Option<&Branch>,
    b: Option<&Branch>,
    key: u128,
    len: u64,
) -> Result<bool, BTreeError> {
    if len == 0 {
        return Ok(true);
    }
    let pa = Pieces::collect(access, a, key, len)?;
    if pa.len < len {
        return Ok(false);
    }
    let pb = Pieces::collect(access, b, key, len)?;
    if pb.len < len {
        return Ok(false);
    }
    same_pieces(access, pa.queue, pb.queue, len)
}

/// Whether record `key` is at least `len` bytes long in the version under `root`. No
/// leaf is read, and no branch past `len`.
pub(crate) fn record_reaches<S: BlockStore>(
    access: &Access<S>,
    root: Option<&Branch>,
    key: u128,
    len: u64,
) -> Result<bool, BTreeError> {
    Ok(len == 0 || Pieces::collect(access, root, key, len)?.len >= len)
}

/// Whether two versions' pieces of a record are the same leaves and holes for their
/// first `limit` bytes, or to their ends, when they end together before it. A caller
/// with a smaller `limit` checks first that both cover it.
fn same_pieces<S: BlockStore>(
    access: &Access<S>,
    mut pa: VecDeque<Piece>,
    mut pb: VecDeque<Piece>,
    limit: u64,
) -> Result<bool, BTreeError> {
    let subtree = |p: Option<&Piece>| match p {
        Some(Piece::Subtree { block, level, .. }) => Some((*block, *level)),
        _ => None,
    };
    let mut remaining = limit;
    loop {
        if remaining == 0 {
            return Ok(true);
        }
        match (subtree(pa.front()), subtree(pb.front())) {
            (Some((x, _)), Some((y, _))) if x == y => {
                let size = pa.pop_front().map_or(0, |p| p.size());
                pb.pop_front();
                remaining = remaining.saturating_sub(size);
                continue;
            }
            (Some((_, la)), Some((_, lb))) => {
                // The taller first, so that a shared subtree under it is found.
                if la >= lb {
                    expand(access, &mut pa)?;
                }
                if lb >= la {
                    expand(access, &mut pb)?;
                }
                continue;
            }
            (Some(_), None) => {
                expand(access, &mut pa)?;
                continue;
            }
            (None, Some(_)) => {
                expand(access, &mut pb)?;
                continue;
            }
            (None, None) => {}
        }
        match (pa.front_mut(), pb.front_mut()) {
            (None, None) => return Ok(true),
            (Some(Piece::Leaf(x, n)), Some(Piece::Leaf(y, m))) if x == y && n == m => {
                remaining = remaining.saturating_sub(*n);
                pa.pop_front();
                pb.pop_front();
            }
            (Some(Piece::Hole(n)), Some(Piece::Hole(m))) => {
                let k = (*n).min(*m).min(remaining);
                remaining -= k;
                *n -= k;
                *m -= k;
                if *n == 0 {
                    pa.pop_front();
                }
                if *m == 0 {
                    pb.pop_front();
                }
            }
            _ => return Ok(false),
        }
    }
}

/// Appends the bytes at absolute positions `from..to` to `out`. `node` starts at
/// absolute position `node_start`.
pub(crate) fn read_range<S: BlockStore>(
    access: &Access<S>,
    node: &Branch,
    node_start: u64,
    from: u64,
    to: u64,
    out: &mut Vec<u8>,
) -> Result<(), BTreeError> {
    let mut start = node_start;
    for entry in &node.entries {
        let end = start + entry.size;
        if end > from && start < to {
            if node.level == 0 {
                let a = (from.max(start) - start) as usize;
                let z = (to.min(end) - start) as usize;
                match &entry.child {
                    Child::Hole => out.resize(out.len() + (z - a), 0),
                    Child::Leaf(leaf) => out.extend_from_slice(&leaf.bytes[a..z]),
                    Child::Stored(block) => {
                        out.extend_from_slice(&access.read_leaf(*block, entry.size)?[a..z])
                    }
                    Child::Branch(_) => {
                        return Err(BTreeError::Corrupt("a branch at the bottom level"));
                    }
                }
            } else {
                let child = child_branch(access, entry, node.level - 1)?;
                read_range(access, &child, start, from, to, out)?;
            }
        }
        if end >= to {
            break;
        }
        start = end;
    }
    Ok(())
}
