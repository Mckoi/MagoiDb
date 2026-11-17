//! Checkers for the working tree and for a stored version.

use crate::block_store::{BlockKey, BlockStore};

use super::access::Access;
use super::locate;
use super::node::{Branch, Child, ENTRY_BYTES, Entry, adjacent_holes, encode_branch};
use super::{BTreeConfig, BTreeError, SIZE_LIMIT};

fn corrupt(what: &'static str) -> BTreeError {
    BTreeError::Corrupt(what)
}

/// Checks a stored version against every limit of the stored tree.
pub(crate) fn stored<S: BlockStore>(
    access: &Access<S>,
    config: &BTreeConfig,
    root: Option<BlockKey>,
) -> Result<(), BTreeError> {
    let Some(block) = root else {
        return Ok(());
    };
    let branch = access.read_branch(block)?;
    let size = stored_branch(access, config, &branch, true)?.size;
    if size >= SIZE_LIMIT {
        return Err(corrupt("the tree is 2^63 bytes or more"));
    }
    Ok(())
}

/// What a checker found under a branch.
struct Summary {
    size: u64,
    /// The lowest and highest record keys under the branch.
    first: u128,
    last: u128,
    /// Memory the branch and everything in memory beneath it count as.
    mem: usize,
}

/// Checks a stored branch and everything beneath it.
fn stored_branch<S: BlockStore>(
    access: &Access<S>,
    config: &BTreeConfig,
    branch: &Branch,
    is_root: bool,
) -> Result<Summary, BTreeError> {
    legal_block(config, branch, is_root)?;
    let mut size: u64 = 0;
    let mut first = None;
    for (i, entry) in branch.entries.iter().enumerate() {
        let lowest = match &entry.child {
            Child::Hole => entry.key,
            Child::Stored(block) if branch.level == 0 => {
                legal_leaf(config, &access.read_leaf(*block, entry.size)?)?;
                entry.key
            }
            Child::Stored(block) => {
                let child = access.read_child_branch(*block, branch.level - 1, entry)?;
                let found = stored_branch(access, config, &child, false)?;
                if found.size != entry.size || found.last != entry.key {
                    return Err(corrupt("an entry's size or key does not match its child"));
                }
                found.first
            }
            _ => unreachable!("a decoded branch holds only stored children and holes"),
        };
        follows(branch, i, lowest)?;
        first.get_or_insert(lowest);
        size = size
            .checked_add(entry.size)
            .ok_or(corrupt("a branch's size overflows"))?;
    }
    Ok(Summary {
        size,
        first: first.expect("a legal block has entries"),
        last: branch.last_key(),
        mem: 0,
    })
}

/// Checks that the lowest key under entry `i` is not below the highest key under the
/// entry before it. The entries' own keys are checked elsewhere, but the lowest key
/// under a child is only known by looking beneath it.
fn follows(branch: &Branch, i: usize, lowest: u128) -> Result<(), BTreeError> {
    if i > 0 && lowest < branch.entries[i - 1].key {
        return Err(corrupt(
            "a child holds a key below the highest key of the child before it",
        ));
    }
    Ok(())
}

/// The lowest record key under a branch, found by walking down its first children.
fn lowest_key<S: BlockStore>(access: &Access<S>, branch: &Branch) -> Result<u128, BTreeError> {
    let first = branch
        .entries
        .first()
        .ok_or(corrupt("a branch has no entries"))?;
    if branch.level == 0 {
        return Ok(first.key);
    }
    match &first.child {
        Child::Stored(block) => lowest_key(
            access,
            &access.read_child_branch(*block, branch.level - 1, first)?,
        ),
        Child::Branch(child) => lowest_key(access, child),
        _ => Err(corrupt("an entry above the bottom level is not a branch")),
    }
}

/// Checks the working tree against the relaxed limits.
pub(crate) fn working<S: BlockStore>(
    access: &Access<S>,
    config: &BTreeConfig,
    root: Option<&Child>,
) -> Result<(), BTreeError> {
    let size = match root {
        None => 0,
        Some(Child::Stored(block)) => {
            let branch = access.read_branch(*block)?;
            legal_block(config, &branch, true)?;
            if branch.level > 0 {
                for (i, entry) in branch.entries.iter().enumerate() {
                    let child = locate::child_branch(access, entry, branch.level - 1)?;
                    follows(&branch, i, lowest_key(access, &child)?)?;
                }
            }
            branch.size()
        }
        Some(Child::Branch(branch)) => memory_branch(access, config, branch, true)?.size,
        Some(_) => return Err(corrupt("the root is not a branch")),
    };
    if size >= SIZE_LIMIT {
        return Err(corrupt("the tree is 2^63 bytes or more"));
    }
    Ok(())
}

/// Checks an in-memory branch and everything in memory beneath it. A stored child is
/// read and checked as a legal block on its own.
fn memory_branch<S: BlockStore>(
    access: &Access<S>,
    config: &BTreeConfig,
    branch: &Branch,
    is_root: bool,
) -> Result<Summary, BTreeError> {
    if branch.entries.is_empty() {
        return Err(corrupt("an in-memory branch has no entries"));
    }
    entry_order(branch.level, &branch.entries)?;
    let dirty = branch.is_dirty();
    if dirty {
        let limit = if is_root {
            config.root_memory_limit()
        } else {
            2 * config.max_branch_entries
        };
        if branch.entries.len() > limit {
            return Err(corrupt("a dirty branch is over the in-memory limit"));
        }
    } else {
        legal_block(config, branch, is_root)?;
        let block = access.read_branch(branch.stored.expect("a clean branch has a block"))?;
        if encode_branch(branch.level, &branch.entries)
            != encode_branch(block.level, &block.entries)
        {
            return Err(corrupt("a clean branch differs from its block"));
        }
    }
    let level = branch.level;
    let mut size: u64 = 0;
    let mut mem = branch.entries.len() * ENTRY_BYTES;
    let mut first = None;
    for (i, entry) in branch.entries.iter().enumerate() {
        if !dirty && entry.child.is_dirty() {
            return Err(corrupt("a clean branch has a dirty child"));
        }
        // At the bottom level a child's lowest key is its entry's key.
        let mut lowest = entry.key;
        match &entry.child {
            Child::Hole => {}
            Child::Stored(block) if level == 0 => {
                legal_leaf(config, &access.read_leaf(*block, entry.size)?)?
            }
            Child::Stored(block) => {
                let child = access.read_child_branch(*block, level - 1, entry)?;
                legal_block(config, &child, false)?;
                lowest = lowest_key(access, &child)?;
            }
            Child::Leaf(leaf) => {
                if level != 0 {
                    return Err(corrupt("a leaf above the bottom level"));
                }
                if leaf.bytes.len() as u64 != entry.size {
                    return Err(corrupt("a leaf's length does not match its entry"));
                }
                match leaf.stored {
                    None if leaf.bytes.is_empty()
                        || leaf.bytes.len() > 2 * config.max_leaf_size =>
                    {
                        return Err(corrupt("a dirty leaf is outside the in-memory limits"));
                    }
                    None => {}
                    Some(block) => {
                        legal_leaf(config, &leaf.bytes)?;
                        if access.read_leaf(block, entry.size)? != leaf.bytes {
                            return Err(corrupt("a clean leaf differs from its block"));
                        }
                    }
                }
                mem += leaf.bytes.len();
            }
            Child::Branch(child) => {
                if level == 0 || child.level != level - 1 {
                    return Err(corrupt("a branch is not one level below its parent"));
                }
                let found = memory_branch(access, config, child, false)?;
                if found.size != entry.size || found.last != entry.key {
                    return Err(corrupt("an entry's size or key does not match its child"));
                }
                lowest = found.first;
                mem += found.mem;
            }
        }
        follows(branch, i, lowest)?;
        first.get_or_insert(lowest);
        size = size
            .checked_add(entry.size)
            .ok_or(corrupt("a branch's size overflows"))?;
    }
    if mem != branch.mem {
        return Err(corrupt("a branch's memory count is wrong"));
    }
    Ok(Summary {
        size,
        first: first.expect("the branch has entries"),
        last: branch.last_key(),
        mem,
    })
}

/// Checks the limits a branch block must meet on its own.
fn legal_block(config: &BTreeConfig, branch: &Branch, is_root: bool) -> Result<(), BTreeError> {
    let count = branch.entries.len();
    let (low, high) = if is_root {
        (
            if branch.level == 0 { 1 } else { 2 },
            config.max_root_entries,
        )
    } else {
        (config.min_branch_entries(), config.max_branch_entries)
    };
    if count < low || count > high {
        return Err(corrupt(
            "a branch block's entry count is outside its limits",
        ));
    }
    entry_order(branch.level, &branch.entries)
}

/// Checks key order and the rules for holes.
fn entry_order(level: u8, entries: &[Entry]) -> Result<(), BTreeError> {
    for entry in entries {
        if entry.size == 0 {
            return Err(corrupt("an entry of size 0"));
        }
        if entry.is_hole() && level != 0 {
            return Err(corrupt("a hole above the bottom level"));
        }
    }
    for pair in entries.windows(2) {
        if pair[0].key > pair[1].key {
            return Err(corrupt("keys decrease from one entry to the next"));
        }
        if adjacent_holes(&pair[0], &pair[1]) {
            return Err(corrupt("two holes of one record are next to each other"));
        }
    }
    Ok(())
}

fn legal_leaf(config: &BTreeConfig, bytes: &[u8]) -> Result<(), BTreeError> {
    if bytes.is_empty() || bytes.len() > config.max_leaf_size {
        return Err(corrupt("a leaf's length is outside its limits"));
    }
    Ok(())
}
