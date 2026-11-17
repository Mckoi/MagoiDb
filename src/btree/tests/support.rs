//! Shared test helpers: an instrumented store, a seeded generator, a model of the
//! records, and builders and dumps of stored trees.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};

use crate::block_store::{BlockKey, BlockStore, BlockStoreError, MemoryBlockStore};
use crate::btree::node::{Child, Entry, decode_branch, encode_branch};
use crate::btree::{BTree, BTreeConfig, BTreeError, RecordKey, Snapshot};

pub(super) fn rk(key: u128) -> RecordKey {
    RecordKey::from_u128(key)
}

/// The key a failing [`TestStore`] call reports.
pub(super) fn sentinel() -> BlockKey {
    BlockKey::from_u128(u128::MAX)
}

/// Whether `err` is the failure a [`TestStore`] injects.
pub(super) fn is_injected(err: &BTreeError) -> bool {
    *err == BTreeError::Store(BlockStoreError::NotFound(sentinel()))
}

/// A [`MemoryBlockStore`] that counts calls, tracks live blocks and logs reads, and
/// can be told to fail.
#[derive(Debug, Default)]
pub(super) struct TestStore {
    inner: MemoryBlockStore,
    reads: Cell<u64>,
    writes: Cell<u64>,
    frees: Cell<u64>,
    read_log: RefCell<Vec<BlockKey>>,
    live: RefCell<HashSet<BlockKey>>,
    fail_reads_at: Cell<Option<u64>>,
    fail_writes_at: Cell<Option<u64>>,
}

impl TestStore {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn read_count(&self) -> u64 {
        self.reads.get()
    }

    pub(super) fn writes(&self) -> u64 {
        self.writes.get()
    }

    pub(super) fn frees(&self) -> u64 {
        self.frees.get()
    }

    /// Every read after the next `n` fails.
    pub(super) fn fail_reads_after(&self, n: u64) {
        self.fail_reads_at.set(Some(self.reads.get() + n));
    }

    /// Every write after the next `n` fails.
    pub(super) fn fail_writes_after(&self, n: u64) {
        self.fail_writes_at.set(Some(self.writes.get() + n));
    }

    pub(super) fn heal(&self) {
        self.fail_reads_at.set(None);
        self.fail_writes_at.set(None);
    }

    pub(super) fn clear_read_log(&self) {
        self.read_log.borrow_mut().clear();
    }

    pub(super) fn was_read(&self, block: BlockKey) -> bool {
        self.read_log.borrow().contains(&block)
    }

    pub(super) fn contains(&self, block: BlockKey) -> bool {
        self.live.borrow().contains(&block)
    }

    pub(super) fn live(&self) -> HashSet<BlockKey> {
        self.live.borrow().clone()
    }
}

impl BlockStore for TestStore {
    fn write(&mut self, bytes: &[u8]) -> Result<BlockKey, BlockStoreError> {
        if self
            .fail_writes_at
            .get()
            .is_some_and(|n| self.writes.get() >= n)
        {
            return Err(BlockStoreError::NotFound(sentinel()));
        }
        self.writes.set(self.writes.get() + 1);
        let block = self.inner.write(bytes)?;
        self.live.borrow_mut().insert(block);
        Ok(block)
    }

    fn read(&self, block: BlockKey) -> Result<Vec<u8>, BlockStoreError> {
        if self
            .fail_reads_at
            .get()
            .is_some_and(|n| self.reads.get() >= n)
        {
            return Err(BlockStoreError::NotFound(sentinel()));
        }
        self.reads.set(self.reads.get() + 1);
        self.read_log.borrow_mut().push(block);
        self.inner.read(block)
    }

    fn free(&mut self, block: BlockKey) -> Result<(), BlockStoreError> {
        self.frees.set(self.frees.get() + 1);
        self.live.borrow_mut().remove(&block);
        self.inner.free(block)
    }
}

/// splitmix64: a small seeded generator, since the crate has no dependencies.
pub(super) struct Rng(u64);

impl Rng {
    pub(super) fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub(super) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A value in `0..n`, or 0 when `n` is 0.
    pub(super) fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }

    /// A value in `0..=n`.
    pub(super) fn upto(&mut self, n: u64) -> u64 {
        self.below(n + 1)
    }

    /// Random bytes, never zero, so stray zeros from holes show up.
    pub(super) fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| (self.next() % 255) as u8 + 1).collect()
    }

    /// Up to `max` random bytes.
    pub(super) fn bytes_upto(&mut self, max: u64) -> Vec<u8> {
        let n = self.upto(max) as usize;
        self.bytes(n)
    }
}

/// The records as plain byte vectors, with holes as zero bytes.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Model {
    pub(super) records: BTreeMap<u128, Vec<u8>>,
}

impl Model {
    pub(super) fn len(&self, key: u128) -> u64 {
        self.records.get(&key).map_or(0, |r| r.len() as u64)
    }

    pub(super) fn total(&self) -> u64 {
        self.records.values().map(|r| r.len() as u64).sum()
    }

    pub(super) fn get(&self, key: u128) -> &[u8] {
        self.records.get(&key).map_or(&[], |r| r)
    }

    pub(super) fn replace(&mut self, key: u128, offset: u64, length: u64, bytes: &[u8]) {
        let record = self.records.entry(key).or_default();
        let (a, z) = (offset as usize, (offset + length) as usize);
        record.splice(a..z, bytes.iter().copied());
        if record.is_empty() {
            self.records.remove(&key);
        }
    }

    pub(super) fn write(&mut self, key: u128, offset: u64, bytes: &[u8]) {
        self.replace(key, offset, 0, bytes);
    }

    pub(super) fn shift(&mut self, key: u128, offset: u64, amount: i64) {
        let n = amount.unsigned_abs();
        if amount > 0 {
            self.replace(key, offset, 0, &vec![0; n as usize]);
        } else {
            self.replace(key, offset - n, n, &[]);
        }
    }
}

/// Checks that the working tree holds exactly the model's records, for every key in
/// `keys` and every key the model has.
pub(super) fn assert_matches(tree: &BTree<TestStore>, model: &Model, keys: u128, context: &str) {
    for key in (0..keys).chain(model.records.keys().copied()) {
        let len = model.len(key);
        assert_eq!(
            tree.record_len(rk(key)).unwrap(),
            len,
            "length of {key}: {context}"
        );
        assert_eq!(
            tree.read(rk(key), 0, len).unwrap(),
            model.get(key),
            "record {key}: {context}"
        );
    }
    assert_eq!(tree.total_len().unwrap(), model.total(), "total: {context}");
}

/// Checks that version `at` holds exactly the model's records.
pub(super) fn assert_snapshot_matches(
    tree: &BTree<TestStore>,
    at: Snapshot,
    model: &Model,
    keys: u128,
    context: &str,
) {
    tree.verify_at(at)
        .unwrap_or_else(|e| panic!("verify_at: {e}: {context}"));
    for key in (0..keys).chain(model.records.keys().copied()) {
        let len = model.len(key);
        assert_eq!(
            tree.record_len_at(at, rk(key)).unwrap(),
            len,
            "length of {key}: {context}"
        );
        assert_eq!(
            tree.read_at(at, rk(key), 0, len).unwrap(),
            model.get(key),
            "record {key}: {context}"
        );
    }
    assert_eq!(
        tree.total_len_at(at).unwrap(),
        model.total(),
        "total: {context}"
    );
}

/// A tree to write by hand, for fixtures.
pub(super) enum Spec {
    Leaf(u128, Vec<u8>),
    Hole(u128, u64),
    Branch(Vec<Spec>),
}

/// Writes the tree `spec` describes, which must be a branch, and returns its root.
pub(super) fn build(store: &mut impl BlockStore, spec: &Spec) -> BlockKey {
    match build_node(store, spec).0.child {
        Child::Stored(block) => block,
        _ => panic!("the root of a fixture must be a branch"),
    }
}

fn build_node(store: &mut impl BlockStore, spec: &Spec) -> (Entry, Option<u8>) {
    match spec {
        Spec::Leaf(key, bytes) => {
            let block = store.write(bytes).unwrap();
            (Entry::stored(block, bytes.len() as u64, *key), None)
        }
        Spec::Hole(key, size) => (Entry::hole(*size, *key), None),
        Spec::Branch(children) => {
            let built: Vec<(Entry, Option<u8>)> =
                children.iter().map(|c| build_node(store, c)).collect();
            let level = built[0].1.map_or(0, |l| l + 1);
            let entries: Vec<Entry> = built.into_iter().map(|(e, _)| e).collect();
            let size = entries.iter().map(|e| e.size).sum();
            let key = entries.last().unwrap().key;
            let block = store.write(&encode_branch(level, &entries)).unwrap();
            (Entry::stored(block, size, key), Some(level))
        }
    }
}

/// A stored tree read back, for checking its shape.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Dump {
    Leaf {
        key: u128,
        block: BlockKey,
        len: u64,
    },
    Hole {
        key: u128,
        len: u64,
    },
    Branch {
        block: BlockKey,
        level: u8,
        children: Vec<Dump>,
    },
}

/// Reads the whole stored tree under `root`.
pub(super) fn dump(store: &impl BlockStore, root: BlockKey) -> Dump {
    let branch = decode_branch(root, &store.read(root).unwrap()).unwrap();
    let children = branch
        .entries
        .iter()
        .map(|entry| match entry.child {
            Child::Hole => Dump::Hole {
                key: entry.key,
                len: entry.size,
            },
            Child::Stored(block) if branch.level == 0 => Dump::Leaf {
                key: entry.key,
                block,
                len: entry.size,
            },
            Child::Stored(block) => dump(store, block),
            _ => unreachable!(),
        })
        .collect();
    Dump::Branch {
        block: root,
        level: branch.level,
        children,
    }
}

impl Dump {
    pub(super) fn children(&self) -> &[Dump] {
        match self {
            Dump::Branch { children, .. } => children,
            _ => &[],
        }
    }

    pub(super) fn level(&self) -> u8 {
        match self {
            Dump::Branch { level, .. } => *level,
            _ => panic!("not a branch"),
        }
    }

    pub(super) fn block(&self) -> BlockKey {
        match self {
            Dump::Branch { block, .. } | Dump::Leaf { block, .. } => *block,
            Dump::Hole { .. } => panic!("a hole has no block"),
        }
    }

    /// The leaves and holes, in order.
    pub(super) fn bottom(&self) -> Vec<&Dump> {
        match self {
            Dump::Branch { children, .. } => children.iter().flat_map(Dump::bottom).collect(),
            other => vec![other],
        }
    }

    /// The branches at `level`, in order.
    pub(super) fn branches_at(&self, level: u8) -> Vec<&Dump> {
        match self {
            Dump::Branch { level: l, .. } if *l == level => vec![self],
            Dump::Branch { children, .. } => {
                children.iter().flat_map(|c| c.branches_at(level)).collect()
            }
            _ => Vec::new(),
        }
    }

    /// Every block in the tree.
    pub(super) fn blocks(&self, out: &mut HashSet<BlockKey>) {
        match self {
            Dump::Branch {
                block, children, ..
            } => {
                out.insert(*block);
                for child in children {
                    child.blocks(out);
                }
            }
            Dump::Leaf { block, .. } => {
                out.insert(*block);
            }
            Dump::Hole { .. } => {}
        }
    }
}

/// The lengths of the bottom entries, with holes negative, as `(key, len)` pairs.
pub(super) fn shape(store: &impl BlockStore, root: Option<BlockKey>) -> Vec<(u128, i64)> {
    let Some(root) = root else {
        return Vec::new();
    };
    dump(store, root)
        .bottom()
        .into_iter()
        .map(|d| match d {
            Dump::Leaf { key, len, .. } => (*key, *len as i64),
            Dump::Hole { key, len } => (*key, -(*len as i64)),
            Dump::Branch { .. } => unreachable!(),
        })
        .collect()
}

/// Opens a tree over `store` at `root`, with nothing in memory.
pub(super) fn open(store: TestStore, root: BlockKey, config: BTreeConfig) -> BTree<TestStore> {
    BTree::open(store, Some(root), config).unwrap()
}
