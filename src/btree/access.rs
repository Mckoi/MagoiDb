//! Block access: the only code that calls the [`BlockStore`].

use crate::block_store::{BlockKey, BlockStore, LinkedBlock};

use super::node::{Branch, Entry, decode_branch};
use super::{BTreeConfig, BTreeError, StopFlag};

/// Reads and writes the tree's blocks, decoding and encoding branches on the way.
#[derive(Debug)]
pub(crate) struct Access<S> {
    store: S,
    /// The flag that stops the tree's reads and edits, while it has one.
    pub(crate) stop: Option<StopFlag>,
}

impl<S: BlockStore> Access<S> {
    pub(crate) fn new(store: S) -> Self {
        Self { store, stop: None }
    }

    /// Fails with [`BTreeError::Stopped`] if the tree's flag is set.
    pub(crate) fn check_stop(&self) -> Result<(), BTreeError> {
        match &self.stop {
            Some(flag) if flag.reason().is_some() => Err(BTreeError::Stopped),
            _ => Ok(()),
        }
    }

    /// Reads and decodes a branch block.
    pub(crate) fn read_branch(&self, block: BlockKey) -> Result<Branch, BTreeError> {
        self.check_stop()?;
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
        self.check_stop()?;
        let bytes = self.store.read(block)?;
        if bytes.len() as u64 != size {
            return Err(BTreeError::Corrupt(
                "a leaf's length does not match its entry",
            ));
        }
        Ok(bytes)
    }

    /// Writes several blocks together: leaves as they are, branches already encoded.
    /// One result per block, in order, as
    /// [`BlockStore::write_many`] gives them: after a failure, an `Ok` can still
    /// follow, for a block that was already under way.
    pub(crate) fn write_many(&mut self, blocks: &[&[u8]]) -> Vec<Result<BlockKey, BTreeError>> {
        if blocks.is_empty() {
            return Vec::new();
        }
        self.store
            .write_many(blocks)
            .into_iter()
            .map(|r| r.map_err(BTreeError::from))
            .collect()
    }

    /// Writes blocks that hold the keys of blocks earlier in the call, as
    /// [`BlockStore::write_linked`] does. One result per block, in order.
    pub(crate) fn write_linked(
        &mut self,
        blocks: &mut [LinkedBlock],
    ) -> Vec<Result<BlockKey, BTreeError>> {
        if blocks.is_empty() {
            return Vec::new();
        }
        self.store
            .write_linked(blocks)
            .into_iter()
            .map(|r| r.map_err(BTreeError::from))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn store(&self) -> &S {
        &self.store
    }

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
