//! Block storage: the lowest layer of the database.
//!
//! A [`BlockStore`] holds immutable blocks of bytes. Each [`write`](BlockStore::write)
//! stores a new block and returns a [`BlockKey`] that identifies it. A block can be
//! [`read`](BlockStore::read) back by its key, and [`free`](BlockStore::free)d when it
//! is no longer needed.
//!
//! There is deliberately no update operation. To change data, a higher layer writes a
//! new block containing the change, then changes its references to point at the new key.
//!
//! [`MemoryBlockStore`] keeps blocks in main memory. [`ClusterBlockStore`] stores each
//! block as an *allocation* replicated on several block servers (see
//! [`block_server`](crate::block_server) and [`lookup`](crate::lookup)).
//!
//! # Example
//!
//! ```
//! use db::block_store::{BlockStore, MemoryBlockStore};
//!
//! let mut store = MemoryBlockStore::new();
//! let key = store.write(b"hello").unwrap();
//! assert_eq!(store.read(key).unwrap(), b"hello");
//!
//! store.free(key).unwrap();
//! assert!(store.read(key).is_err());
//! ```

use std::fmt;

mod cluster;
mod memory;

pub use cluster::{ClientConfig, ClientStats, ClusterBlockStore};
pub use memory::MemoryBlockStore;

/// Identifies one block in a [`BlockStore`].
///
/// A key is an opaque 128-bit value. A store issues a new key for every write, even
/// when the bytes match an earlier block, and never issues the same key twice. So once
/// a block is freed, its key stays invalid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockKey(u128);

impl BlockKey {
    /// Creates a key from its raw 128-bit value, for example one read back from a block.
    pub fn from_u128(value: u128) -> Self {
        Self(value)
    }

    /// Returns the key's raw 128-bit value, for example to store it inside another block.
    pub fn as_u128(self) -> u128 {
        self.0
    }
}

impl fmt::Display for BlockKey {
    /// Formats the key as 32 hexadecimal digits.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

/// An error returned by a [`BlockStore`] operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockStoreError {
    /// No block exists for this key: the store never issued it, or the block has been freed.
    NotFound(BlockKey),
    /// The store could not be reached: no reply came in time, or too few servers are
    /// running.
    Unavailable,
    /// The block's bytes do not match their checksum.
    Corrupt(BlockKey),
    /// The block is larger than the store accepts.
    TooLarge,
    /// The store does not support this operation.
    Unsupported,
}

impl fmt::Display for BlockStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BlockStoreError::NotFound(key) => write!(f, "no block with key {key}"),
            BlockStoreError::Unavailable => write!(f, "the block store is unavailable"),
            BlockStoreError::Corrupt(key) => write!(f, "block {key} is corrupt"),
            BlockStoreError::TooLarge => write!(f, "the block is too large"),
            BlockStoreError::Unsupported => write!(f, "the block store does not support this"),
        }
    }
}

impl std::error::Error for BlockStoreError {}

/// Stores immutable blocks of bytes, each identified by a [`BlockKey`].
pub trait BlockStore {
    /// Stores `bytes` as a new block and returns the key that identifies it.
    fn write(&mut self, bytes: &[u8]) -> Result<BlockKey, BlockStoreError>;

    /// Writes several blocks. One result per block, in order. After a block fails,
    /// blocks not yet started are not written, and get the same error. Blocks already
    /// started when one fails keep their own results, so an `Ok` can follow an `Err`.
    ///
    /// The default writes them one at a time. A store that can have several writes in
    /// flight at once overrides it.
    fn write_many(&mut self, blocks: &[&[u8]]) -> Vec<Result<BlockKey, BlockStoreError>> {
        let mut results = Vec::with_capacity(blocks.len());
        let mut failed: Option<BlockStoreError> = None;
        for block in blocks {
            let result = match failed.clone() {
                Some(err) => Err(err),
                None => self.write(block),
            };
            if let Err(err) = &result {
                failed.get_or_insert_with(|| err.clone());
            }
            results.push(result);
        }
        results
    }

    /// Returns a copy of the bytes in the block identified by `key`.
    ///
    /// Returns [`BlockStoreError::NotFound`] if the key was never issued or has been freed.
    fn read(&self, key: BlockKey) -> Result<Vec<u8>, BlockStoreError>;

    /// Releases the whole block identified by `key` so its storage can be reclaimed.
    ///
    /// Afterwards, reading or freeing `key` returns [`BlockStoreError::NotFound`].
    fn free(&mut self, key: BlockKey) -> Result<(), BlockStoreError>;
}
