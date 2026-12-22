//! Shared test helpers: an instrumented store, a seeded generator, a model of the
//! records, and builders and dumps of stored trees.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::Bound;

use crate::block_store::{
    BlockKey, BlockStore, BlockStoreError, LinkedBlock, MemoryBlockStore, write_in_rounds,
};
use crate::btree::locate;
use crate::btree::node::{Child, Entry, decode_branch, encode_branch};
use crate::btree::{BTree, BTreeConfig, BTreeError, Cursor, RecordKey, Snapshot};

pub(super) use crate::test_support::Rng;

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

/// A block store, by default a [`MemoryBlockStore`], wrapped so that it counts calls,
/// tracks live blocks and logs reads, and can be told to fail.
#[derive(Debug)]
pub(super) struct TestStore<S = MemoryBlockStore> {
    inner: S,
    reads: Cell<u64>,
    writes: Cell<u64>,
    frees: Cell<u64>,
    read_log: RefCell<Vec<BlockKey>>,
    live: RefCell<HashSet<BlockKey>>,
    fail_reads_at: Cell<Option<u64>>,
    fail_writes_at: Cell<Option<u64>>,
    /// `write_linked` calls passed to the wrapped store.
    forwarded: Cell<u64>,
}

impl TestStore {
    pub(super) fn new() -> Self {
        Self::wrapping(MemoryBlockStore::new())
    }
}

impl<S> TestStore<S> {
    pub(super) fn wrapping(inner: S) -> Self {
        Self {
            inner,
            reads: Cell::new(0),
            writes: Cell::new(0),
            frees: Cell::new(0),
            read_log: RefCell::new(Vec::new()),
            live: RefCell::new(HashSet::new()),
            fail_reads_at: Cell::new(None),
            fail_writes_at: Cell::new(None),
            forwarded: Cell::new(0),
        }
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

    /// `write_linked` calls passed to the wrapped store, with no failure armed.
    pub(super) fn forwarded(&self) -> u64 {
        self.forwarded.get()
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

    /// Every block read since the log was last cleared, in order.
    pub(super) fn read_log(&self) -> Vec<BlockKey> {
        self.read_log.borrow().clone()
    }

    pub(super) fn contains(&self, block: BlockKey) -> bool {
        self.live.borrow().contains(&block)
    }

    pub(super) fn live(&self) -> HashSet<BlockKey> {
        self.live.borrow().clone()
    }
}

impl<S: BlockStore> BlockStore for TestStore<S> {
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

    /// Each block counts as one write, and fail-after-N fails the Nth and every block
    /// after it. The blocks before go to the wrapped store's own `write_many`, so a
    /// store that sends them together still does.
    fn write_many(&mut self, blocks: &[&[u8]]) -> Vec<Result<BlockKey, BlockStoreError>> {
        let allowed = match self.fail_writes_at.get() {
            Some(n) => (n.saturating_sub(self.writes.get()) as usize).min(blocks.len()),
            None => blocks.len(),
        };
        self.writes.set(self.writes.get() + allowed as u64);
        let mut results = if allowed == 0 {
            Vec::new()
        } else {
            self.inner.write_many(&blocks[..allowed])
        };
        for block in results.iter().flatten() {
            self.live.borrow_mut().insert(*block);
        }
        // The blocks not started get the first failure's error.
        let failure = results
            .iter()
            .find_map(|r| r.as_ref().err().cloned())
            .unwrap_or(BlockStoreError::NotFound(sentinel()));
        results.resize(blocks.len(), Err(failure));
        results
    }

    /// With a failure armed, the default's rounds through this store's own
    /// `write_many`, so that each block counts as one write and fails as above.
    /// Otherwise the wrapped store's own `write_linked`, so that a store that sends the
    /// call at once still does; each block counts as one write.
    fn write_linked(
        &mut self,
        blocks: &mut [LinkedBlock],
    ) -> Vec<Result<BlockKey, BlockStoreError>> {
        if self.fail_writes_at.get().is_some() {
            return write_in_rounds(self, blocks);
        }
        self.writes.set(self.writes.get() + blocks.len() as u64);
        self.forwarded.set(self.forwarded.get() + 1);
        let results = self.inner.write_linked(blocks);
        for block in results.iter().flatten() {
            self.live.borrow_mut().insert(*block);
        }
        results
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
pub(super) fn assert_matches<S: BlockStore>(
    tree: &BTree<TestStore<S>>,
    model: &Model,
    keys: u128,
    context: &str,
) {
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
    assert_keys(|after| tree.next_key_after(after), model, keys, context);
    assert_cursor_matches(tree, None, model, keys, context);
}

/// Checks reads through a cursor against the model, for every key in `keys` and every
/// key the model has: each record read in pieces from its start, again a piece at a time
/// from its end back, and whole; and its holes found where the tree's bottom-level
/// entries have them (see [`assert_holes`]). `at` is a flushed version, or `None` for the
/// working tree.
pub(super) fn assert_cursor_matches<S: BlockStore>(
    tree: &BTree<TestStore<S>>,
    at: Option<Snapshot>,
    model: &Model,
    keys: u128,
    context: &str,
) {
    let every: BTreeSet<u128> = (0..keys).chain(model.records.keys().copied()).collect();
    for key in every {
        let want = model.get(key);
        let mut cursor = match at {
            None => tree.cursor(rk(key)),
            Some(at) => tree.cursor_at(at, rk(key)),
        }
        .unwrap();
        let context = format!("cursor on {key}: {context}");
        assert_eq!(cursor.len(), want.len() as u64, "length: {context}");
        // Pieces of a few sizes, so that they end at every place in an entry, and no more
        // than a dozen or so in a record, so that the checks stay quick.
        let piece = (1 + (key as usize * 5 + 2) % 11).max(want.len() / 12);
        let mut buf = vec![0; piece];
        let mut got = Vec::new();
        loop {
            let n = cursor.read(tree, got.len() as u64, &mut buf).unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, want, "forward: {context}");
        let mut end = want.len();
        while end > 0 {
            let from = end.saturating_sub(piece);
            let n = cursor
                .read(tree, from as u64, &mut buf[..end - from])
                .unwrap();
            assert_eq!(&buf[..n], &want[from..end], "backward: {context}");
            end = from;
        }
        let mut all = vec![0; want.len() + 3];
        assert_eq!(
            cursor.read(tree, 0, &mut all).unwrap(),
            want.len(),
            "{context}"
        );
        assert_eq!(&all[..want.len()], want, "whole: {context}");
        let past = cursor.read(tree, want.len() as u64 + 1, &mut buf).unwrap();
        assert_eq!(past, 0, "past the end: {context}");
        let spans = spans_of(tree, at, key);
        assert_holes(tree, &mut cursor, &spans, &context);
    }
    assert_walks(tree, at, model, keys, context);
}

/// Checks `cursor_from` and `next_record` against the model: the first record found from
/// every key below `keys`, from each record's key and from the one after it, and every
/// record walked through by one cursor, each read whole.
pub(super) fn assert_walks<S: BlockStore>(
    tree: &BTree<TestStore<S>>,
    at: Option<Snapshot>,
    model: &Model,
    keys: u128,
    context: &str,
) {
    let from = |key: u128| {
        match at {
            None => tree.cursor_from(rk(key)),
            Some(at) => tree.cursor_from_at(at, rk(key)),
        }
        .unwrap()
    };
    let held = || model.records.keys().copied();
    let starts = (0..keys).chain(held()).chain(held().map(|k| k + 1));
    for key in starts.collect::<BTreeSet<u128>>() {
        let found = from(key).map(|c| (c.key().as_u128(), c.len()));
        let want = model.records.range(key..).next();
        let want = want.map(|(k, bytes)| (*k, bytes.len() as u64));
        assert_eq!(found, want, "the first record from {key}: {context}");
    }
    let Some(mut cursor) = from(0) else {
        assert!(model.records.is_empty(), "no record from 0: {context}");
        return;
    };
    let mut records = model.records.iter().peekable();
    while let Some((&key, want)) = records.next() {
        assert_eq!(cursor.key(), rk(key), "walked to: {context}");
        assert_eq!(
            cursor.len(),
            want.len() as u64,
            "length of {key}: {context}"
        );
        let mut got = vec![0; want.len() + 1];
        let n = cursor.read(tree, 0, &mut got).unwrap();
        assert_eq!(&got[..n], want, "record {key}, walked to: {context}");
        let more = cursor.next_record(tree).unwrap();
        assert_eq!(more, records.peek().is_some(), "after {key}: {context}");
        if !more {
            // It stays where it was.
            assert_eq!(cursor.key(), rk(key), "{context}");
            assert_eq!(cursor.read(tree, 0, &mut got).unwrap(), n, "{context}");
            assert_eq!(&got[..n], want, "record {key}, the last: {context}");
        }
    }
}

/// Record `key`'s bottom-level entries in the working tree or in version `at`, as
/// whether each is a hole and its size, with neighbouring holes joined.
pub(super) fn spans_of<S: BlockStore>(
    tree: &BTree<TestStore<S>>,
    at: Option<Snapshot>,
    key: u128,
) -> Vec<(bool, u64)> {
    let root = match at {
        None => locate::working_root(&tree.access, tree.root.as_ref()),
        Some(at) => locate::stored_root(&tree.access, at.root),
    }
    .unwrap();
    let mut spans = Vec::new();
    if let Some(root) = root {
        locate::record_spans(&tree.access, &root, key, &mut spans).unwrap();
    }
    spans.into_iter().map(|s| (s.hole, s.size)).collect()
}

/// Where `next_data` (`hole` false) or `next_hole` should find, from `from`, in a
/// record of these bottom-level entries.
pub(super) fn expected_next(spans: &[(bool, u64)], from: u64, hole: bool) -> Option<u64> {
    let len: u64 = spans.iter().map(|s| s.1).sum();
    if from >= len {
        return None;
    }
    let mut start = 0;
    for &(is_hole, size) in spans {
        let end = start + size;
        if end > from && is_hole == hole {
            return Some(from.max(start));
        }
        start = end;
    }
    hole.then_some(len)
}

/// Checks `next_data` and `next_hole` through `cursor` from the edges of entries, from
/// the record's start and end and from past it, against what `spans` say. The offsets
/// go forward and back, so the cursor moves both ways. A search can step through every
/// entry after its offset, so the entries' edges are taken from the first few holes and
/// the entries beside them, and from the last few entries.
pub(super) fn assert_holes<S: BlockStore>(
    tree: &BTree<TestStore<S>>,
    cursor: &mut Cursor,
    spans: &[(bool, u64)],
    context: &str,
) {
    let len: u64 = spans.iter().map(|s| s.1).sum();
    let mut offsets = vec![0, len.saturating_sub(1), len, len + 5];
    let mut start = 0;
    let mut holes = 0;
    for (i, &(hole, size)) in spans.iter().enumerate() {
        let beside_hole = |j: usize| spans.get(j).is_some_and(|s| s.0);
        let near_hole = hole || beside_hole(i + 1) || i.checked_sub(1).is_some_and(beside_hole);
        if (near_hole && holes < 4) || i + 3 >= spans.len() {
            offsets.extend([start, start + 1, start + size - 1]);
        }
        holes += usize::from(hole);
        start += size;
    }
    for from in offsets {
        for hole in [false, true] {
            let got = if hole {
                cursor.next_hole(tree, from)
            } else {
                cursor.next_data(tree, from)
            }
            .unwrap();
            let want = expected_next(spans, from, hole);
            assert_eq!(
                got, want,
                "next hole {hole} from {from} in {spans:?}: {context}"
            );
        }
    }
}

/// Checks that `next`, a key walk, steps through exactly the model's records from the
/// start, and finds the right next record after every key below `keys` and after each
/// record.
pub(super) fn assert_keys(
    next: impl Fn(Option<RecordKey>) -> Result<Option<RecordKey>, BTreeError>,
    model: &Model,
    keys: u128,
    context: &str,
) {
    let want: Vec<u128> = model.records.keys().copied().collect();
    let mut walked = Vec::new();
    let mut after = None;
    while let Some(key) = next(after).unwrap() {
        walked.push(key.as_u128());
        after = Some(key);
    }
    assert_eq!(walked, want, "keys: {context}");
    for key in (0..keys).chain(want.iter().copied()) {
        let expected = model
            .records
            .range((Bound::Excluded(key), Bound::Unbounded))
            .next()
            .map(|(k, _)| *k);
        let got = next(Some(rk(key))).unwrap().map(RecordKey::as_u128);
        assert_eq!(got, expected, "next key after {key}: {context}");
    }
}

/// Checks that version `at` holds exactly the model's records.
pub(super) fn assert_snapshot_matches<S: BlockStore>(
    tree: &BTree<TestStore<S>>,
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
    assert_keys(
        |after| tree.next_key_after_at(at, after),
        model,
        keys,
        context,
    );
    assert_cursor_matches(tree, Some(at), model, keys, context);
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
pub(super) fn open<S: BlockStore>(
    store: TestStore<S>,
    root: BlockKey,
    config: BTreeConfig,
) -> BTree<TestStore<S>> {
    BTree::open(store, Some(root), config).unwrap()
}

/// A record's bottom-level entries: a leaf as its block and size, a hole as `None` and
/// its size.
pub(super) type Bottom = Vec<(Option<BlockKey>, u64)>;

/// Adds an entry to `out`, joining a hole to a hole before it.
pub(super) fn push_entry(out: &mut Bottom, block: Option<BlockKey>, size: u64) {
    match (block, out.last_mut()) {
        (None, Some((None, n))) => *n += size,
        _ => out.push((block, size)),
    }
}

/// Record `key`'s bottom-level entries in version `at`, in order, with neighbouring
/// holes joined.
pub(super) fn bottom_of(tree: &BTree<TestStore>, at: Snapshot, key: u128) -> Bottom {
    let mut out = Vec::new();
    if let Some(root) = at.root() {
        for d in dump(tree.store(), root).bottom() {
            match *d {
                Dump::Leaf { key: k, block, len } if k == key => out.push((Some(block), len)),
                Dump::Hole { key: k, len } if k == key => push_entry(&mut out, None, len),
                _ => {}
            }
        }
    }
    out
}
