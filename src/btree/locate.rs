//! Walks that find positions and read bytes. They work the same on the working tree
//! and on a stored version, because sizes and keys are correct in both. A walk reads
//! stored nodes as it needs them and keeps nothing it reads.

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

/// The start and end of record `key` in the working tree, for an edit. Unlike
/// [`record_bounds`], the branches it reads stay in memory as clean nodes, so editing
/// the same place again reads nothing.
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
    Ok((
        bytes_before_keeping(access, branch, key, false, clock)?,
        bytes_before_keeping(access, branch, key, true, clock)?,
    ))
}

/// [`bytes_before`], keeping the branches it reads in memory.
fn bytes_before_keeping<S: BlockStore>(
    access: &Access<S>,
    node: &mut Branch,
    key: u128,
    inclusive: bool,
    clock: u64,
) -> Result<u64, BTreeError> {
    let level = node.level;
    let mut sum = 0;
    let mut result = Ok(());
    for entry in &mut node.entries {
        let before = if inclusive {
            entry.key <= key
        } else {
            entry.key < key
        };
        if before {
            sum += entry.size;
            continue;
        }
        if level > 0 {
            result = keep_child(access, entry, level - 1, clock).and_then(|()| {
                sum +=
                    bytes_before_keeping(access, entry.child.branch_mut(), key, inclusive, clock)?;
                Ok(())
            });
        }
        break;
    }
    // Whatever was loaded beneath counts toward memory, even after a failed read.
    node.refresh_mem();
    result.map(|()| sum)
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

/// The start and end of record `key`, as absolute positions.
pub(crate) fn record_bounds<S: BlockStore>(
    access: &Access<S>,
    root: Option<&Branch>,
    key: u128,
) -> Result<(u64, u64), BTreeError> {
    match root {
        None => Ok((0, 0)),
        Some(root) => Ok((
            bytes_before(access, root, key, false)?,
            bytes_before(access, root, key, true)?,
        )),
    }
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
            let block = match &entry.child {
                Child::Hole => None,
                Child::Stored(block) => Some(*block),
                Child::Leaf(leaf) => Some(
                    leaf.stored
                        .ok_or(BTreeError::Corrupt("a grafted leaf is not stored"))?,
                ),
                Child::Branch(_) => {
                    return Err(BTreeError::Corrupt("a branch at the bottom level"));
                }
            };
            out.push(Graft {
                block,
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

/// Appends to `out` record `key`'s pieces under `node`. A subtree that holds only the
/// record is added unread. `before_is_key` says whether the entry before `node`'s
/// first, in the order of the whole tree, belongs to the record. Returns true once
/// the walk has passed the record's end.
fn record_pieces<S: BlockStore>(
    access: &Access<S>,
    node: &Branch,
    key: u128,
    before_is_key: bool,
    out: &mut VecDeque<Piece>,
) -> Result<bool, BTreeError> {
    let mut previous_is_key = before_is_key;
    for entry in &node.entries {
        if entry.key < key {
            previous_is_key = false;
            continue;
        }
        if node.level == 0 {
            if entry.key > key {
                return Ok(true);
            }
            out.push_back(bottom_piece(entry)?);
        } else if entry.key == key
            && previous_is_key
            && let Some(block) = entry.child.block_key()
        {
            // Its keys run from the key before it to its own, and both are `key`.
            out.push_back(Piece::Subtree {
                block,
                size: entry.size,
                key,
                level: node.level - 1,
            });
        } else {
            let child = child_branch(access, entry, node.level - 1)?;
            if record_pieces(access, &child, key, previous_is_key, out)? || entry.key > key {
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
    let mut pa = VecDeque::new();
    let mut pb = VecDeque::new();
    if let Some(a) = a {
        record_pieces(access, a, key, false, &mut pa)?;
    }
    if let Some(b) = b {
        record_pieces(access, b, key, false, &mut pb)?;
    }
    let subtree = |p: Option<&Piece>| match p {
        Some(Piece::Subtree { block, level, .. }) => Some((*block, *level)),
        _ => None,
    };
    loop {
        match (subtree(pa.front()), subtree(pb.front())) {
            (Some((x, _)), Some((y, _))) if x == y => {
                pa.pop_front();
                pb.pop_front();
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
                pa.pop_front();
                pb.pop_front();
            }
            (Some(Piece::Hole(n)), Some(Piece::Hole(m))) => {
                let k = (*n).min(*m);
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
