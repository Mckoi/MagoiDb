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
//! use magoidb::block_store::{BlockStore, MemoryBlockStore};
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
#[cfg(test)]
mod tests;

pub use cluster::{ClientConfig, ClientStats, ClusterBlockStore, Written};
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
    /// The block is not there because what it belonged to is not kept any more. A store says so
    /// only to a reader that has told it how to find out.
    Reclaimed(BlockKey),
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
            BlockStoreError::Reclaimed(key) => write!(f, "block {key} is not kept any more"),
            BlockStoreError::Unavailable => write!(f, "the block store is unavailable"),
            BlockStoreError::Corrupt(key) => write!(f, "block {key} is corrupt"),
            BlockStoreError::TooLarge => write!(f, "the block is too large"),
            BlockStoreError::Unsupported => write!(f, "the block store does not support this"),
        }
    }
}

impl std::error::Error for BlockStoreError {}

/// One block of a [`write_linked`](BlockStore::write_linked) call: its bytes, and where
/// in them the keys of blocks earlier in the same call go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedBlock {
    pub bytes: Vec<u8>,
    pub links: Vec<Link>,
}

/// Where one block's key goes in another block of the same call: the 16 bytes at `at`
/// receive the key of block `to`, which comes earlier in the call, as a little-endian
/// `u128` (as [`BlockKey::as_u128`] gives it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Link {
    pub at: usize,
    pub to: usize,
}

/// A result of a write.
type WriteResult = Result<BlockKey, BlockStoreError>;

/// Writes `key` into `bytes` at `at`, as a [`Link`] names it.
pub(crate) fn put_key(bytes: &mut [u8], at: usize, key: BlockKey) {
    bytes[at..at + 16].copy_from_slice(&key.as_u128().to_le_bytes());
}

/// Panics unless every link of `blocks` points to an earlier block and to 16 bytes
/// inside its own block: a caller's mistake, never the store's.
pub(crate) fn check_links(blocks: &[LinkedBlock]) {
    for (i, block) in blocks.iter().enumerate() {
        for link in &block.links {
            assert!(
                link.to < i && link.at + 16 <= block.bytes.len(),
                "block {i}: a link must name an earlier block and 16 bytes inside its own"
            );
        }
    }
}

/// The error a block not written gets after a failure: that of the first block it links
/// to that failed, else `failure`. `results` holds the result of every block before
/// `i`.
pub(crate) fn failure_of(
    block: &LinkedBlock,
    results: &[Option<WriteResult>],
    failure: &BlockStoreError,
) -> BlockStoreError {
    block
        .links
        .iter()
        .find_map(|link| match &results[link.to] {
            Some(Err(err)) => Some(err.clone()),
            _ => None,
        })
        .unwrap_or_else(|| failure.clone())
}

/// [`BlockStore::write_linked`]'s default: rounds of [`write_many`](BlockStore::write_many),
/// each of every block whose links are all written, with their keys written in. After a
/// round in which a block failed, no other is sent, and each block left gets the error of
/// the first block it links to that failed, else the round's first failure.
///
/// For a tree whose blocks come leaves first, then each level of branches, the rounds
/// are its levels, as a flush wrote them before `write_linked`, except that a branch
/// with no unwritten child goes in the first round.
pub fn write_in_rounds<S: BlockStore + ?Sized>(
    store: &mut S,
    blocks: &mut [LinkedBlock],
) -> Vec<Result<BlockKey, BlockStoreError>> {
    check_links(blocks);
    let mut results: Vec<Option<WriteResult>> = vec![None; blocks.len()];
    let mut failure = None;
    while failure.is_none() {
        let mut ready = Vec::new();
        for (i, block) in blocks.iter().enumerate() {
            let written = |link: &Link| matches!(results[link.to], Some(Ok(_)));
            if results[i].is_none() && block.links.iter().all(written) {
                ready.push(i);
            }
        }
        if ready.is_empty() {
            break;
        }
        for &i in &ready {
            let links = std::mem::take(&mut blocks[i].links);
            for link in &links {
                let Some(Ok(key)) = results[link.to] else {
                    unreachable!("a ready block links only to written ones");
                };
                put_key(&mut blocks[i].bytes, link.at, key);
            }
            blocks[i].links = links;
        }
        let round: Vec<&[u8]> = ready.iter().map(|&i| blocks[i].bytes.as_slice()).collect();
        for (&i, result) in ready.iter().zip(store.write_many(&round)) {
            if let Err(err) = &result {
                failure.get_or_insert_with(|| err.clone());
            }
            results[i] = Some(result);
        }
    }
    if let Some(failure) = failure {
        for i in 0..blocks.len() {
            if results[i].is_none() {
                results[i] = Some(Err(failure_of(&blocks[i], &results, &failure)));
            }
        }
    }
    results
        .into_iter()
        .map(|r| r.expect("every block has a result: links point to earlier blocks"))
        .collect()
}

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

    /// Writes blocks that hold the keys of blocks earlier in the same call, as each
    /// block's [`Link`]s say: the store writes each linked key into the bytes before it
    /// stores them. One result per block, in order. `Ok` for a block means it is stored
    /// holding the final key of every block it links to, and each of those is `Ok` too.
    /// A block whose link failed gets that failure. After a failure, blocks not yet
    /// started are not written, and get the error of a block they link to that failed,
    /// else the first failure. Panics if a link names a block that is not earlier, or
    /// bytes outside its own block.
    ///
    /// The default is [`write_in_rounds`]. A store that chooses each key before it sends
    /// the bytes overrides it, so that the whole call goes at once.
    fn write_linked(
        &mut self,
        blocks: &mut [LinkedBlock],
    ) -> Vec<Result<BlockKey, BlockStoreError>> {
        write_in_rounds(self, blocks)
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
