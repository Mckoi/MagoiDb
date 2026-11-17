//! Walks that find positions and read bytes. They work the same on the working tree
//! and on a stored version, because sizes and keys are correct in both. A walk reads
//! stored nodes as it needs them and keeps nothing it reads.

use std::ops::Deref;

use crate::block_store::{BlockKey, BlockStore};

use super::BTreeError;
use super::access::Access;
use super::node::{Branch, Child, Entry};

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
