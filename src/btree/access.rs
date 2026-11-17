//! Block access: the only code that calls the [`BlockStore`].

use crate::block_store::{BlockKey, BlockStore};

use super::node::{Branch, Entry, decode_branch, encode_branch};
use super::{BTreeConfig, BTreeError};

/// Reads and writes the tree's blocks, decoding and encoding branches on the way.
#[derive(Debug)]
pub(crate) struct Access<S> {
    store: S,
}

impl<S: BlockStore> Access<S> {
    pub(crate) fn new(store: S) -> Self {
        Self { store }
    }

    /// Reads and decodes a branch block.
    pub(crate) fn read_branch(&self, block: BlockKey) -> Result<Branch, BTreeError> {
        let bytes = self.store.read(block)?;
        decode_branch(block, &bytes)
    }

    /// Reads a branch that must sit at `level`, below an entry with this size and key.
    pub(crate) fn read_child_branch(
        &self,
        block: BlockKey,
        level: u8,
        entry: &Entry,
    ) -> Result<Branch, BTreeError> {
        let branch = self.read_branch(block)?;
        if branch.level != level {
            return Err(BTreeError::Corrupt(
                "a branch is not one level below its parent",
            ));
        }
        if branch.size() != entry.size || branch.last_key() != entry.key {
            return Err(BTreeError::Corrupt(
                "a branch does not match its entry in the parent",
            ));
        }
        Ok(branch)
    }

    /// Reads a leaf block, which must be `size` bytes long.
    pub(crate) fn read_leaf(&self, block: BlockKey, size: u64) -> Result<Vec<u8>, BTreeError> {
        let bytes = self.store.read(block)?;
        if bytes.len() as u64 != size {
            return Err(BTreeError::Corrupt(
                "a leaf's length does not match its entry",
            ));
        }
        Ok(bytes)
    }

    pub(crate) fn write_leaf(&mut self, bytes: &[u8]) -> Result<BlockKey, BTreeError> {
        Ok(self.store.write(bytes)?)
    }

    /// Encodes and writes a branch. Every child must be stored, clean or a hole.
    pub(crate) fn write_branch(
        &mut self,
        level: u8,
        entries: &[Entry],
    ) -> Result<BlockKey, BTreeError> {
        Ok(self.store.write(&encode_branch(level, entries))?)
    }

    #[cfg(test)]
    pub(crate) fn store(&self) -> &S {
        &self.store
    }

    #[cfg(test)]
    pub(crate) fn into_store(self) -> S {
        self.store
    }
}

/// What the operations that change the working tree need besides the tree itself.
pub(crate) struct Ctx<'a, S> {
    pub(crate) access: &'a mut Access<S>,
    pub(crate) config: &'a BTreeConfig,
    /// Stamp for nodes this operation loads, edits or writes.
    pub(crate) clock: u64,
}
