use std::collections::HashMap;

use super::{BlockKey, BlockStore, BlockStoreError};

/// A [`BlockStore`] that keeps every block in main memory.
///
/// Blocks live in a hash map from key to bytes. Keys come from a counter that only
/// ever increases, so a key is never reused after its block is freed.
///
/// This store is single-threaded: [`write`](BlockStore::write) and
/// [`free`](BlockStore::free) need exclusive (`&mut`) access.
#[derive(Debug, Default)]
pub struct MemoryBlockStore {
    blocks: HashMap<BlockKey, Box<[u8]>>,
    next_key: u128,
}

impl MemoryBlockStore {
    /// Creates an empty store.
    pub fn new() -> Self {
        Self::default()
    }
}

impl BlockStore for MemoryBlockStore {
    fn write(&mut self, bytes: &[u8]) -> Result<BlockKey, BlockStoreError> {
        let key = BlockKey(self.next_key);
        // Even at a billion writes per second, a u128 counter would take far longer
        // than the age of the universe to overflow.
        self.next_key += 1;
        self.blocks.insert(key, Box::from(bytes));
        Ok(key)
    }

    fn read(&self, key: BlockKey) -> Result<Vec<u8>, BlockStoreError> {
        self.blocks
            .get(&key)
            .map(|bytes| bytes.to_vec())
            .ok_or(BlockStoreError::NotFound(key))
    }

    fn free(&mut self, key: BlockKey) -> Result<(), BlockStoreError> {
        // Removing the entry drops the bytes, returning their memory to the allocator.
        self.blocks
            .remove(&key)
            .map(|_| ())
            .ok_or(BlockStoreError::NotFound(key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_returns_written_bytes() {
        let mut store = MemoryBlockStore::new();
        let key = store.write(b"hello").unwrap();
        assert_eq!(store.read(key).unwrap(), b"hello");
    }

    #[test]
    fn empty_block_round_trips() {
        let mut store = MemoryBlockStore::new();
        let key = store.write(b"").unwrap();
        assert_eq!(store.read(key).unwrap(), b"");
    }

    #[test]
    fn same_bytes_get_distinct_keys() {
        let mut store = MemoryBlockStore::new();
        let first = store.write(b"same").unwrap();
        let second = store.write(b"same").unwrap();
        assert_ne!(first, second);

        // Freeing one copy must not affect the other.
        store.free(first).unwrap();
        assert_eq!(store.read(second).unwrap(), b"same");
    }

    #[test]
    fn free_leaves_other_blocks_readable() {
        let mut store = MemoryBlockStore::new();
        let a = store.write(b"a").unwrap();
        let b = store.write(b"b").unwrap();
        let c = store.write(b"c").unwrap();

        store.free(b).unwrap();

        assert_eq!(store.read(a).unwrap(), b"a");
        assert_eq!(store.read(c).unwrap(), b"c");
    }

    #[test]
    fn read_after_free_is_not_found() {
        let mut store = MemoryBlockStore::new();
        let key = store.write(b"gone").unwrap();
        store.free(key).unwrap();
        assert_eq!(store.read(key), Err(BlockStoreError::NotFound(key)));
    }

    #[test]
    fn double_free_is_not_found() {
        let mut store = MemoryBlockStore::new();
        let key = store.write(b"once").unwrap();
        store.free(key).unwrap();
        assert_eq!(store.free(key), Err(BlockStoreError::NotFound(key)));
    }

    #[test]
    fn never_issued_key_is_not_found() {
        let mut store = MemoryBlockStore::new();
        let key = BlockKey::from_u128(12345);
        assert_eq!(store.read(key), Err(BlockStoreError::NotFound(key)));
        assert_eq!(store.free(key), Err(BlockStoreError::NotFound(key)));
    }

    #[test]
    fn freed_key_is_not_reissued() {
        let mut store = MemoryBlockStore::new();
        let old = store.write(b"old").unwrap();
        store.free(old).unwrap();

        let new = store.write(b"new").unwrap();

        assert_ne!(old, new);
        assert_eq!(store.read(old), Err(BlockStoreError::NotFound(old)));
        assert_eq!(store.read(new).unwrap(), b"new");
    }
}
