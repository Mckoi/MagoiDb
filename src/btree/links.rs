//! The blocks that one stored version uses and an older one does not, called the *links* of
//! the newer version. The clean-up of old blocks learns from them which blocks are in use.
//!
//! The walk goes down both versions together, one level at a time. At each level it drops
//! every block that both versions have there, with all that lies below it. Every other block
//! of the newer version is a link. It reads branches and no leaf, because the length of a
//! leaf is in the branch above it.
//!
//! A block may be given as a link though the older version uses it too, if the two versions
//! have it in different places. That does no harm: a link is always a block that the newer
//! version uses. A block that the newer version alone uses is never left out. Every block on
//! the way down to it is new as well, so the walk drops none of them.

use std::collections::HashSet;

use crate::block_store::{BlockKey, BlockStore};

use super::access::Access;
use super::node::{Branch, ENTRY_BYTES, Entry, HEADER_BYTES};
use super::{BTreeError, locate};

/// A stored block of one version, below the root.
#[derive(Debug, Clone, Copy)]
struct Part {
    block: BlockKey,
    size: u64,
    /// The highest record key under it, and a key that none under it is below.
    key: u128,
    low: u128,
}

/// Blocks of one version at one level, in key order.
#[derive(Debug, Default)]
struct Parts {
    /// The level of the branches, or `None` for leaves.
    level: Option<u8>,
    parts: Vec<Part>,
}

impl Parts {
    /// The stored children of `branch`, which holds no record below `low`.
    fn below(branch: &Branch, low: u128) -> Self {
        let mut parts = Self {
            level: branch.level.checked_sub(1),
            parts: Vec::new(),
        };
        parts.push_children(branch, low);
        parts
    }

    fn push_children(&mut self, branch: &Branch, mut low: u128) {
        for entry in &branch.entries {
            if let Some(block) = entry.child.block_key() {
                self.parts.push(Part {
                    block,
                    size: entry.size,
                    key: entry.key,
                    low,
                });
            }
            // A record may go on in the next entry.
            low = entry.key;
        }
    }

    fn blocks(&self) -> HashSet<BlockKey> {
        self.parts.iter().map(|p| p.block).collect()
    }

    /// Whether some part may hold a record that `part` holds too.
    fn meets(&self, part: &Part) -> bool {
        let at = self.parts.partition_point(|p| p.key < part.low);
        self.parts.get(at).is_some_and(|p| p.low <= part.key)
    }
}

/// The walk of one pair of versions.
struct Walk<'a, S, N> {
    access: &'a Access<S>,
    note: N,
}

impl<S: BlockStore, N: FnMut(BlockKey, u64)> Walk<'_, S, N> {
    fn read(&self, part: &Part, level: u8) -> Result<Branch, BTreeError> {
        let entry = Entry::stored(part.block, part.size, part.key);
        self.access.read_child_branch(part.block, level, &entry)
    }

    /// Notes every block under `branch`, one path at a time, so that a version of any size
    /// is walked in little memory.
    fn whole(&mut self, block: BlockKey, branch: &Branch) -> Result<(), BTreeError> {
        (self.note)(block, stored_len(branch));
        let below = Parts::below(branch, 0);
        for part in &below.parts {
            match below.level {
                Some(level) => {
                    let child = self.read(part, level)?;
                    self.whole(part.block, &child)?;
                }
                None => (self.note)(part.block, part.size),
            }
        }
        Ok(())
    }

    /// The parts of `olds` read, and their children in their place.
    fn expand(&self, olds: &Parts, level: u8) -> Result<Parts, BTreeError> {
        let mut below = Parts {
            level: level.checked_sub(1),
            parts: Vec::new(),
        };
        for part in &olds.parts {
            below.push_children(&self.read(part, level)?, part.low);
        }
        Ok(below)
    }

    fn differing(&mut self, mut news: Parts, mut olds: Parts) -> Result<(), BTreeError> {
        while !news.parts.is_empty() {
            // Only an old part with records that a new one may hold is worth reading.
            olds.parts.retain(|p| news.meets(p));
            if let Some(level) = olds.level
                && olds.level > news.level
            {
                olds = self.expand(&olds, level)?;
                continue;
            }
            if olds.level == news.level {
                let (a, b) = (olds.blocks(), news.blocks());
                news.parts.retain(|p| !a.contains(&p.block));
                olds.parts.retain(|p| !b.contains(&p.block));
            }
            let Some(level) = news.level else {
                for part in &news.parts {
                    (self.note)(part.block, part.size);
                }
                break;
            };
            let mut below = Parts {
                level: level.checked_sub(1),
                parts: Vec::new(),
            };
            for part in &news.parts {
                let branch = self.read(part, level)?;
                if olds.meets(part) {
                    (self.note)(part.block, stored_len(&branch));
                    below.push_children(&branch, part.low);
                } else {
                    self.whole(part.block, &branch)?;
                }
            }
            if olds.level == news.level {
                olds.parts.retain(|p| news.meets(p));
                olds = self.expand(&olds, level)?;
            }
            news = below;
        }
        Ok(())
    }
}

/// The bytes of a stored branch.
fn stored_len(branch: &Branch) -> u64 {
    (HEADER_BYTES + branch.entries.len() * ENTRY_BYTES) as u64
}

/// Calls `note` with each link of the version at the root `new` against the one at `old`,
/// and the link's length in bytes. The order is any, and a link may come more than once.
pub(crate) fn links<S: BlockStore>(
    access: &Access<S>,
    old: Option<BlockKey>,
    new: Option<BlockKey>,
    note: impl FnMut(BlockKey, u64),
) -> Result<(), BTreeError> {
    let Some(root) = new.filter(|_| old != new) else {
        return Ok(());
    };
    let mut walk = Walk { access, note };
    let branch = access.read_branch(root)?;
    let Some(old) = locate::stored_root(access, old)? else {
        return walk.whole(root, &branch);
    };
    (walk.note)(root, stored_len(&branch));
    walk.differing(Parts::below(&branch, 0), Parts::below(&old, 0))
}
