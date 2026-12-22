//! Which records of a key range two stored versions hold differently: a walk of both
//! versions together that passes over what they share, unread, and reads no leaf.

use std::collections::VecDeque;

use crate::block_store::{BlockKey, BlockStore};

use super::BTreeError;
use super::access::Access;
use super::node::{Branch, Entry};

/// A stretch of one version that the walk has come to: a leaf, a hole, or a whole
/// subtree not yet read. Two versions hold a stretch the same way if their pieces are
/// equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Piece {
    /// `None` for a hole.
    block: Option<BlockKey>,
    size: u64,
    /// The highest record key under it; for a leaf or a hole, its record's.
    key: u128,
    /// The level of a subtree's branch, `None` for a leaf or a hole.
    level: Option<u8>,
}

/// What one version has left of the range, front first.
struct Side {
    pieces: VecDeque<Piece>,
    from: u128,
    to: u128,
}

impl Side {
    fn new(root: Option<&Branch>, from: u128, to: u128) -> Self {
        let mut side = Self {
            pieces: VecDeque::new(),
            from,
            to,
        };
        if let Some(root) = root {
            side.push(root);
        }
        side
    }

    /// Puts what `branch` has of the range in front. A piece whose highest key is above the
    /// range is the last there is, so it needs no other to be dropped.
    fn push(&mut self, branch: &Branch) {
        let entries = &branch.entries;
        let first = entries.partition_point(|e| e.key < self.from);
        let mut end = entries.partition_point(|e| e.key <= self.to);
        if end < entries.len() && branch.level > 0 {
            // A child whose highest key is above the range may begin with records in it.
            end += 1;
        }
        for entry in entries[first..end].iter().rev() {
            self.pieces.push_front(Piece {
                block: entry.child.block_key(),
                size: entry.size,
                key: entry.key,
                level: branch.level.checked_sub(1),
            });
        }
    }

    fn front(&self) -> Option<Piece> {
        self.pieces.front().copied()
    }

    /// Passes over the rest of record `key`, whose first piece is in front or behind. A
    /// subtree with `key` as its highest then holds nothing else, and is not read.
    fn pass(&mut self, key: u128) {
        while self.pieces.front().is_some_and(|p| p.key == key) {
            self.pieces.pop_front();
        }
    }

    /// Reads the subtree in front, and puts what it has of the range in its place.
    fn expand<S: BlockStore>(&mut self, access: &Access<S>) -> Result<(), BTreeError> {
        let Some(Piece {
            block: Some(block),
            size,
            key,
            level: Some(level),
        }) = self.pieces.pop_front()
        else {
            return Err(BTreeError::Corrupt(
                "an entry above the bottom level is not a branch",
            ));
        };
        let branch = access.read_child_branch(block, level, &Entry::stored(block, size, key))?;
        self.push(&branch);
        Ok(())
    }
}

/// The first `most` keys in `from..=to`, in order, of records that the versions under
/// `a` and `b` store differently, one of them perhaps not at all.
///
/// Whatever the walk has passed over was the same in both versions, or of a record it
/// has given. So where the fronts differ and both are leaves or holes, the lower key is
/// that of a record the two hold differently. A subtree in front is read first, the
/// taller of two, so that one the versions share further down is found.
pub(crate) fn changed_records<S: BlockStore>(
    access: &Access<S>,
    a: Option<&Branch>,
    b: Option<&Branch>,
    (from, to): (u128, u128),
    most: usize,
) -> Result<Vec<u128>, BTreeError> {
    let mut a = Side::new(a, from, to);
    let mut b = Side::new(b, from, to);
    let mut out = Vec::new();
    while out.len() < most {
        if let Some(&given) = out.last() {
            a.pass(given);
            b.pass(given);
        }
        let (x, y) = (a.front(), b.front());
        if x == y {
            if x.is_none() {
                break;
            }
            a.pieces.pop_front();
            b.pieces.pop_front();
            continue;
        }
        let level = |piece: Option<Piece>| piece.and_then(|p| p.level);
        let tallest = level(x).max(level(y));
        if tallest.is_some() {
            if level(x) == tallest {
                a.expand(access)?;
            }
            if level(y) == tallest {
                b.expand(access)?;
            }
            continue;
        }
        let key = [x, y].into_iter().flatten().map(|p| p.key).min();
        out.extend(key);
    }
    Ok(out)
}
