//! The model test: long runs of random calls against both the tree and a plain map
//! of byte vectors, with the snapshot and block accounting checks.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::Duration;

use super::support::{
    Dump, Model, Rng, TestStore, assert_matches, assert_snapshot_matches, dump, expected_next,
    is_injected, rk, spans_of,
};
use crate::block_server::BlockServerConfig;
use crate::block_store::{BlockStore, ClientConfig};
use crate::btree::{BTree, BTreeConfig, BTreeError, Cursor, Snapshot};
use crate::test_support::{SimCluster, sim_client_config, sim_lookup_config};
use crate::transport::sim::SimConfig;

struct Run {
    seed: u64,
    steps: usize,
    config: BTreeConfig,
    /// Flush after a step with probability `1 / flush_one_in`.
    flush_one_in: u64,
    /// Records are keyed `0..keys`, so neighbouring records have adjacent keys.
    keys: u128,
    /// Drop every clean node after each flush, so edits load from the store.
    cold: bool,
    /// Make the store fail part way through some edits and flushes.
    failures: bool,
}

impl Run {
    fn context(&self, step: usize) -> String {
        format!(
            "seed {} step {step} flush 1/{} cold {} failures {} {:?}",
            self.seed, self.flush_one_in, self.cold, self.failures, self.config
        )
    }
}

/// Small caps that cover the rounding cases, with every tidying setting.
fn configs(budget: Option<usize>) -> Vec<BTreeConfig> {
    let mut out = Vec::new();
    for (n, branch) in [4usize, 5, 6, 7].into_iter().enumerate() {
        for (m, root_factor) in [1usize, 3].into_iter().enumerate() {
            let leaf = [8, 5, 13, 16][(n + m) % 4];
            let mut config = BTreeConfig::new(leaf, branch);
            config.max_root_entries *= root_factor;
            config.leaf_merge_threshold = [0, leaf / 2, leaf][(n + m) % 3];
            config.small_hole_cutoff = [0, leaf, 3 * leaf][(2 * n + m) % 3];
            config.memory_budget = budget.unwrap_or(1 << 20).max(4 * leaf);
            out.push(config);
        }
    }
    out
}

/// The most bytes a removal takes: usually a few leaves, now and then a whole record,
/// so records grow over a run while large removals still happen.
fn removal_span(rng: &mut Rng, cap: u64) -> u64 {
    if rng.below(15) == 0 {
        u64::MAX
    } else {
        4 * cap
    }
}

/// Makes the store fail after a few more calls.
fn arm_failure<S: BlockStore>(tree: &BTree<TestStore<S>>, rng: &mut Rng, most: u64) {
    if rng.below(2) == 0 {
        tree.store().fail_reads_after(rng.upto(most));
    } else {
        tree.store().fail_writes_after(rng.upto(most));
    }
}

/// Whether an edit was applied. Only an injected failure may stop it, and then the
/// edit must have changed nothing, which the caller checks.
fn accepted<S: BlockStore>(
    tree: &BTree<TestStore<S>>,
    result: Result<(), BTreeError>,
    armed: bool,
    context: &str,
) -> bool {
    tree.store().heal();
    match result {
        Ok(()) => true,
        Err(err) if armed && is_injected(&err) => false,
        Err(err) => panic!("{err}: {context}"),
    }
}

/// The offsets in record `key` of version `at` that fall between two bottom-level
/// entries, 0 and the record's end included.
fn boundaries<S: BlockStore>(tree: &BTree<TestStore<S>>, at: Snapshot, key: u128) -> Vec<u64> {
    let mut out = vec![0];
    if let Some(root) = at.root {
        let mut pos = 0;
        for d in dump(tree.store(), root).bottom() {
            match *d {
                Dump::Leaf { key: k, len, .. } | Dump::Hole { key: k, len } if k == key => {
                    pos += len;
                    out.push(pos);
                }
                _ => {}
            }
        }
    }
    out
}

fn run(run: &Run) {
    run_on(run, TestStore::new());
}

/// Checks a cursor on the working tree that has lived through every step so far, so
/// through every kind of change, against the model: the record read from its middle on
/// and then up to its middle, its length, and where holes and stored bytes are found
/// from its start and its middle.
fn check_kept_cursor<S: BlockStore>(
    tree: &BTree<TestStore<S>>,
    cursor: &mut Cursor,
    model: &Model,
    context: &str,
) {
    let key = cursor.key().as_u128();
    let want = model.get(key);
    let len = want.len();
    let half = len / 2;
    let mut got = vec![0; len + 1];
    let n = cursor.read(tree, half as u64, &mut got[half..]).unwrap();
    assert_eq!(
        n,
        len - half,
        "kept cursor on {key}, from its middle: {context}"
    );
    let n = cursor.read(tree, 0, &mut got[..half]).unwrap();
    assert_eq!(n, half, "kept cursor on {key}, from its start: {context}");
    assert_eq!(&got[..len], want, "kept cursor on {key}: {context}");
    assert_eq!(cursor.len(), len as u64, "kept cursor on {key}: {context}");
    let spans = spans_of(tree, None, key);
    for from in [0, half as u64] {
        let data = cursor.next_data(tree, from).unwrap();
        assert_eq!(
            data,
            expected_next(&spans, from, false),
            "kept cursor on {key}: {context}"
        );
        let hole = cursor.next_hole(tree, from).unwrap();
        assert_eq!(
            hole,
            expected_next(&spans, from, true),
            "kept cursor on {key}: {context}"
        );
    }
}

/// Moves `walker`, a cursor on the working tree that has lived through every step so far,
/// on by one record, which its own record may have gone from under, and reads the one it
/// comes to. After the last it starts again.
fn check_walker<S: BlockStore>(
    tree: &BTree<TestStore<S>>,
    walker: &mut Option<Cursor>,
    model: &Model,
    context: &str,
) {
    let Some(cursor) = walker else {
        *walker = tree.cursor_from(rk(0)).unwrap();
        assert_eq!(walker.is_none(), model.records.is_empty(), "{context}");
        return;
    };
    let was = cursor.key().as_u128();
    let next = model.records.range(was + 1..).next();
    let moved = cursor.next_record(tree).unwrap();
    assert_eq!(moved, next.is_some(), "walker after {was}: {context}");
    let Some((&key, want)) = next else {
        assert_eq!(cursor.key(), rk(was), "{context}");
        *walker = None;
        return;
    };
    assert_eq!(cursor.key(), rk(key), "walker after {was}: {context}");
    let mut got = vec![0; want.len() + 1];
    let n = cursor.read(tree, 0, &mut got).unwrap();
    assert_eq!(&got[..n], want, "walker on {key}: {context}");
}

/// Runs the model test with the tree's blocks in `store`.
/// Runs `run` on `store`, and gives the store back.
fn run_on<S: BlockStore>(run: &Run, store: TestStore<S>) -> TestStore<S> {
    let mut tree = BTree::with_config(store, run.config.clone()).unwrap();
    let mut rng = Rng::new(run.seed);
    let cap = run.config.max_leaf_size as u64;
    let mut model = Model::default();
    let mut flushed = Model::default();
    let mut snapshots: Vec<(Snapshot, Model)> = vec![(tree.snapshot(), Model::default())];
    // Records edited since the last flush, and records cloned since then and not
    // edited after, with the version they were cloned from.
    let mut touched: BTreeSet<u128> = BTreeSet::new();
    let mut cloned: BTreeMap<u128, Snapshot> = BTreeMap::new();
    // Records untouched since the last flush until a suffix was grafted after them,
    // and not edited after, with their length before it.
    let mut suffixed: BTreeMap<u128, u64> = BTreeMap::new();
    // Records untouched since the last flush but for appends, with their length then.
    let mut appended: BTreeMap<u128, u64> = BTreeMap::new();
    // Records compacted with no other edit since the last flush, before or after.
    let mut compacted: BTreeSet<u128> = BTreeSet::new();
    // A cursor on each record, made once and checked after every step: they live
    // through every edit, failed edit, flush, failed flush, discard and drop of clean
    // nodes, so each of those must make them find their place again.
    let mut kept: Vec<Cursor> = (0..run.keys).map(|k| tree.cursor(rk(k)).unwrap()).collect();
    // And one that goes through the tree, a record a step.
    let mut walker: Option<Cursor> = None;

    for step in 0..run.steps {
        let context = run.context(step);
        let key = rng.below(run.keys as u64) as u128;
        let len = model.len(key);
        let roll = rng.below(132);
        // Whether to make the store fail part way through this edit.
        let armed = run.failures && rng.below(6) == 0;
        let untouched = !touched.contains(&key);
        if !(76..100).contains(&roll) {
            touched.insert(key);
            cloned.remove(&key);
            suffixed.remove(&key);
            if !(116..126).contains(&roll) {
                appended.remove(&key);
            }
            compacted.remove(&key);
        }
        let edited = match roll {
            126..132 => {
                if armed {
                    arm_failure(&tree, &mut rng, 8);
                }
                let result = tree.compact(rk(key));
                tree.store().heal();
                match result {
                    // The same bytes, and nothing left for another compaction.
                    Ok(changed) => {
                        let again = tree.compact(rk(key));
                        assert_eq!(again, Ok(false), "compact {key} again: {context}");
                        // Once flushed it stays packed if it had no other pending edit.
                        if changed && untouched {
                            compacted.insert(key);
                        }
                    }
                    // A compaction in pieces may fail after some of them, which keeps
                    // the bytes: nothing to undo.
                    Err(err) if armed && is_injected(&err) => {}
                    Err(err) => panic!("compact: {err}: {context}"),
                }
                true
            }
            116..126 => {
                let most = if rng.below(10) == 0 {
                    30 * cap
                } else {
                    3 * cap
                };
                let bytes = rng.bytes_upto(most);
                // As for a write, only an append of one piece is made to fail.
                let armed = armed && bytes.len() <= run.config.memory_budget / 4;
                if armed {
                    arm_failure(&tree, &mut rng, 8);
                }
                let result = tree.append(rk(key), &bytes);
                if accepted(&tree, result, armed, &context) {
                    model.write(key, len, &bytes);
                }
                if untouched {
                    appended.insert(key, len);
                }
                true
            }
            110..116 => {
                let (from, source) = &snapshots[rng.below(snapshots.len() as u64) as usize];
                let from = *from;
                // Half the time an offset between two entries, so that it grafts.
                let offset = if rng.below(2) == 0 {
                    let offsets = boundaries(&tree, from, key);
                    offsets[rng.below(offsets.len() as u64) as usize]
                } else {
                    rng.upto(source.len(key))
                };
                let suffix = source.get(key)[offset as usize..].to_vec();
                if armed {
                    arm_failure(&tree, &mut rng, 8);
                }
                let result = tree.clone_suffix(from, rk(key), offset);
                tree.store().heal();
                match result {
                    Ok(true) => {
                        model.write(key, len, &suffix);
                        if untouched {
                            suffixed.insert(key, len);
                        }
                    }
                    // The offset falls inside a leaf.
                    Ok(false) => {}
                    // A graft in several runs may fail after some of them: back to the
                    // last flush.
                    Err(err) if armed && is_injected(&err) => {
                        tree.discard();
                        model = flushed.clone();
                        touched.clear();
                        cloned.clear();
                        suffixed.clear();
                        appended.clear();
                        compacted.clear();
                    }
                    Err(err) => panic!("clone_suffix: {err}: {context}"),
                }
                true
            }
            100..110 => {
                let (from, source) = &snapshots[rng.below(snapshots.len() as u64) as usize];
                let from = *from;
                let bytes = source.get(key).to_vec();
                if armed {
                    arm_failure(&tree, &mut rng, 8);
                }
                let result = tree.clone_record(from, rk(key));
                tree.store().heal();
                match result {
                    Ok(()) => {
                        model.replace(key, 0, len, &bytes);
                        cloned.insert(key, from);
                    }
                    // A clone in several runs may fail after some of them: back to
                    // the last flush.
                    Err(err) if armed && is_injected(&err) => {
                        tree.discard();
                        model = flushed.clone();
                        touched.clear();
                        cloned.clear();
                        suffixed.clear();
                        appended.clear();
                        compacted.clear();
                    }
                    Err(err) => panic!("clone: {err}: {context}"),
                }
                true
            }
            76..98 if rng.below(4) == 0 => {
                // Two versions said to hold a record the same way hold the same bytes.
                let (a, ma) = &snapshots[rng.below(snapshots.len() as u64) as usize];
                let (b, mb) = &snapshots[rng.below(snapshots.len() as u64) as usize];
                let same = tree.same_record_at(*a, *b, rk(key)).unwrap();
                if same {
                    assert_eq!(ma.get(key), mb.get(key), "same {key}: {context}");
                }
                assert!(tree.same_record_at(*a, *a, rk(key)).unwrap());
                // And every record of a range not listed as changed is one of them.
                let (from, to) = (rng.below(4) as u128, rng.below(5) as u128);
                let changed = tree.changed_records_at(*a, *b, rk(from)..=rk(to), usize::MAX);
                let changed = changed.unwrap();
                for k in 0..run.keys {
                    let listed = changed.contains(&rk(k));
                    assert!(!listed || (from..=to).contains(&k), "{k}: {context}");
                    if !listed && (from..=to).contains(&k) {
                        let same = tree.same_record_at(*a, *b, rk(k)).unwrap();
                        assert!(same, "{k} changed and was not listed: {context}");
                    }
                }
                // And so do two said to hold a prefix the same way.
                let (la, lb) = (ma.len(key), mb.len(key));
                let n = rng.upto(la.max(lb) + 1);
                if tree.same_prefix_at(*a, *b, rk(key), n).unwrap() {
                    assert!(la >= n && lb >= n, "prefix {key} {n}: {context}");
                    let (n, context) = (n as usize, &context);
                    assert_eq!(
                        ma.get(key)[..n],
                        mb.get(key)[..n],
                        "prefix {key}: {context}"
                    );
                }
                if same && n <= la {
                    assert!(tree.same_prefix_at(*a, *b, rk(key), n).unwrap());
                }
                let reaches = tree.same_prefix_at(*a, *a, rk(key), n).unwrap();
                assert_eq!(reaches, la >= n, "prefix {key} {n} of one: {context}");
                false
            }
            0..30 => {
                let offset = rng.upto(len);
                let most = if rng.below(10) == 0 {
                    30 * cap
                } else {
                    3 * cap
                };
                let bytes = rng.bytes_upto(most);
                // A write in pieces may fail after some of them, so only a write of
                // one piece is made to fail.
                let armed = armed && bytes.len() <= run.config.memory_budget / 4;
                if armed {
                    arm_failure(&tree, &mut rng, 8);
                }
                let result = tree.write(rk(key), offset, &bytes);
                if accepted(&tree, result, armed, &context) {
                    model.write(key, offset, &bytes);
                }
                true
            }
            30..48 => {
                let offset = rng.upto(len);
                let span = removal_span(&mut rng, cap);
                let length = rng.upto((len - offset).min(span));
                let bytes = rng.bytes_upto(2 * cap);
                if armed {
                    arm_failure(&tree, &mut rng, 8);
                }
                let result = tree.replace(rk(key), offset, length, &bytes);
                if accepted(&tree, result, armed, &context) {
                    model.replace(key, offset, length, &bytes);
                }
                true
            }
            48..60 => {
                let offset = rng.upto(len);
                let amount = 1 + rng.below(3 * cap) as i64;
                if armed {
                    arm_failure(&tree, &mut rng, 8);
                }
                let result = tree.shift(rk(key), offset, amount);
                if accepted(&tree, result, armed, &context) {
                    model.shift(key, offset, amount);
                }
                true
            }
            60..76 => {
                let offset = rng.upto(len);
                let span = removal_span(&mut rng, cap);
                let amount = -(rng.upto(offset.min(span)) as i64);
                if armed {
                    arm_failure(&tree, &mut rng, 8);
                }
                let result = tree.shift(rk(key), offset, amount);
                if accepted(&tree, result, armed, &context) {
                    model.shift(key, offset, amount);
                }
                true
            }
            76..98 => {
                let offset = rng.upto(len);
                let length = rng.upto(len - offset);
                let got = tree.read(rk(key), offset, length).unwrap();
                let want = &model.get(key)[offset as usize..(offset + length) as usize];
                assert_eq!(got, want, "read {key} {offset}+{length}: {context}");
                false
            }
            _ => {
                tree.discard();
                model = flushed.clone();
                assert!(!tree.has_pending());
                touched.clear();
                cloned.clear();
                suffixed.clear();
                appended.clear();
                compacted.clear();
                true
            }
        };
        if edited {
            tree.verify()
                .unwrap_or_else(|e| panic!("verify: {e}: {context}"));
            assert_matches(&tree, &model, run.keys, &context);
        }
        if rng.below(run.flush_one_in) == 0 {
            if run.failures && rng.below(2) == 0 {
                // A flush that fails part way publishes nothing and keeps every
                // pending change. The flush below retries it.
                let before = tree.snapshot();
                arm_failure(&tree, &mut rng, 30);
                let result = tree.flush();
                tree.store().heal();
                if let Err(err) = result {
                    assert!(is_injected(&err), "flush: {err}: {context}");
                    assert_eq!(tree.snapshot(), before, "{context}");
                    assert!(tree.has_pending(), "{context}");
                    tree.verify()
                        .unwrap_or_else(|e| panic!("verify after a failed flush: {e}: {context}"));
                    assert_matches(&tree, &model, run.keys, &context);
                }
            }
            let previous = tree.snapshot();
            let snapshot = tree
                .flush()
                .unwrap_or_else(|e| panic!("flush: {e}: {context}"));
            assert!(!tree.has_pending());
            assert_eq!(snapshot, tree.snapshot());
            assert_eq!(snapshot.root, tree.root());
            assert_snapshot_matches(&tree, snapshot, &model, run.keys, &context);
            tree.verify()
                .unwrap_or_else(|e| panic!("verify: {e}: {context}"));
            // A record nobody touched keeps its leaves and holes, and a cloned record
            // has its source's.
            for key in (0..run.keys).filter(|k| !touched.contains(k)) {
                let same = tree.same_record_at(previous, snapshot, rk(key)).unwrap();
                assert!(same, "untouched {key} changed: {context}");
            }
            for (&key, &from) in &cloned {
                let same = tree.same_record_at(from, snapshot, rk(key)).unwrap();
                assert!(same, "cloned {key} differs from its source: {context}");
            }
            // A suffix grafted after an untouched record leaves its entries as they
            // were.
            for (&key, &len) in &suffixed {
                let same = tree
                    .same_prefix_at(previous, snapshot, rk(key), len)
                    .unwrap();
                assert!(same, "suffixed {key} changed before {len}: {context}");
            }
            // A record compacted with no other pending edit is still packed once
            // flushed.
            for &key in &compacted {
                let again = tree.compact(rk(key));
                assert_eq!(again, Ok(false), "compacted {key}, flushed: {context}");
            }
            // Appends leave a record's earlier entries as they were.
            for (&key, &len) in &appended {
                let same = tree
                    .same_prefix_at(previous, snapshot, rk(key), len)
                    .unwrap();
                assert!(same, "appended {key} changed before {len}: {context}");
            }
            touched.clear();
            cloned.clear();
            suffixed.clear();
            appended.clear();
            compacted.clear();
            flushed = model.clone();
            snapshots.push((snapshot, model.clone()));
            if run.cold {
                tree.drop_clean_nodes();
                assert_eq!(tree.memory_used(), 0, "{context}");
            }
        }
        for cursor in &mut kept {
            check_kept_cursor(&tree, cursor, &model, &context);
        }
        check_walker(&tree, &mut walker, &model, &context);
    }

    let context = run.context(run.steps);
    let last = tree.flush().unwrap();
    snapshots.push((last, model.clone()));
    for (n, (snapshot, model)) in snapshots.iter().enumerate() {
        assert_snapshot_matches(
            &tree,
            *snapshot,
            model,
            run.keys,
            &format!("snapshot {n}: {context}"),
        );
    }
    assert_eq!(tree.store().frees(), 0, "{context}");
    tree.into_store()
}

/// With no partial flush and no failure, every block in the store belongs to some
/// flushed version: a flush writes nothing it does not use.
fn assert_every_block_reachable(tree: &BTree<TestStore>, snapshots: &[Snapshot]) {
    let mut reachable = HashSet::new();
    for snapshot in snapshots {
        if let Some(root) = snapshot.root {
            dump(tree.store(), root).blocks(&mut reachable);
        }
    }
    let live = tree.store().live();
    assert!(
        live.is_subset(&reachable),
        "{} blocks are unreachable",
        live.difference(&reachable).count()
    );
}

fn runs(budget: Option<usize>, cold: bool, steps: usize) -> Vec<Run> {
    configs(budget)
        .into_iter()
        .enumerate()
        .map(|(n, config)| Run {
            seed: 0x5eed_0000
                + n as u64
                + if cold { 100 } else { 0 }
                + if budget.is_some() { 200 } else { 0 },
            steps,
            config,
            flush_one_in: [1, 4, 40][n % 3],
            keys: 4,
            cold,
            failures: false,
        })
        .collect()
}

#[test]
fn model_with_a_large_budget() {
    for run in runs(None, false, 400) {
        self::run(&run);
    }
}

#[test]
fn model_with_a_cold_cache() {
    for run in runs(None, true, 400) {
        self::run(&run);
    }
}

#[test]
fn model_with_a_tiny_budget() {
    for run in runs(Some(256), false, 400) {
        self::run(&run);
    }
}

#[test]
fn model_with_a_tiny_budget_and_a_cold_cache() {
    for run in runs(Some(256), true, 300) {
        self::run(&run);
    }
}

#[test]
fn model_with_default_root_caps_and_long_runs() {
    for (n, branch) in [4usize, 5].into_iter().enumerate() {
        self::run(&Run {
            seed: 0xabc + n as u64,
            steps: 1500,
            config: BTreeConfig::new(6, branch),
            flush_one_in: 25,
            keys: 6,
            cold: n == 1,
            failures: false,
        });
    }
}

#[test]
fn model_with_injected_failures() {
    let failing = |mut run: Run| {
        run.failures = true;
        run.seed ^= 0xfa11;
        run.flush_one_in = run.flush_one_in.clamp(2, 6);
        run
    };
    for run in runs(None, false, 400).into_iter().map(failing) {
        self::run(&run);
    }
    for run in runs(Some(256), true, 300).into_iter().map(failing) {
        self::run(&run);
    }
}

/// Every block a flush writes is used by the version it produces.
#[test]
fn flushes_write_only_blocks_they_use() {
    for config in configs(None).into_iter().take(4) {
        let mut tree = BTree::with_config(TestStore::new(), config.clone()).unwrap();
        let mut rng = Rng::new(77);
        let mut model = Model::default();
        let mut snapshots = Vec::new();
        for step in 0..300 {
            let key = rng.below(3) as u128;
            let len = model.len(key);
            let offset = rng.upto(len);
            if rng.below(3) == 0 {
                let amount = -(rng.upto(offset) as i64);
                tree.shift(rk(key), offset, amount).unwrap();
                model.shift(key, offset, amount);
            } else {
                let bytes = rng.bytes_upto(20);
                tree.write(rk(key), offset, &bytes).unwrap();
                model.write(key, offset, &bytes);
            }
            if step % 7 == 0 {
                snapshots.push(tree.flush().unwrap());
                assert_every_block_reachable(&tree, &snapshots);
            }
        }
        snapshots.push(tree.flush().unwrap());
        assert_every_block_reachable(&tree, &snapshots);
        assert_matches(&tree, &model, 3, "accounting");
        assert_eq!(tree.store().frees(), 0);
    }
}

/// Block limits for running the tree on a cluster. `max_allocation` must hold the
/// largest root the test configs produce: 24 entries, 964 bytes.
///
/// Run `n` reads sealed blocks through two read workers if it is a multiple of 8, and
/// on the servers' threads otherwise. Each read through a worker hands the turn to its
/// thread and back, which costs real time: with workers in every run the test took
/// four times as long.
fn cluster_server_config(n: usize) -> BlockServerConfig {
    BlockServerConfig {
        soft_limit: 4096,
        hard_limit: 6144,
        max_allocation: 1024,
        chunk_size: 512,
        sync_writes: false,
        heartbeat_interval: Duration::from_millis(100),
        retry_interval: Duration::from_millis(100),
        read_workers: if n.is_multiple_of(8) { 2 } else { 0 },
        ..BlockServerConfig::default()
    }
}

/// The model test with the tree's blocks on three block servers, over a simulated
/// network that drops, delays, duplicates and reorders frames. The client's cache is
/// small and the tree drops its clean nodes after each flush, so most reads go to the
/// servers. Blocks fill and are sealed during the run, so reads come from open and
/// sealed blocks alike.
#[test]
fn model_on_a_cluster() {
    for (n, run) in runs(None, true, 200).into_iter().enumerate() {
        let mut cluster = SimCluster::new(
            &format!("model_cluster_{n}"),
            SimConfig::faulty(run.seed),
            3,
            cluster_server_config(n),
            sim_lookup_config(),
        );
        let client = cluster.client(ClientConfig {
            cache_budget: 8192,
            ..sim_client_config()
        });
        let store = run_on(&run, TestStore::wrapping(client));
        // Flushes went to the client's own `write_linked`.
        assert!(store.forwarded() > 0, "run {n}");
        let sealed = (0..3)
            .flat_map(|i| std::fs::read_dir(cluster.server_dir(i)).unwrap())
            .filter(|e| {
                let path = e.as_ref().unwrap().path();
                path.extension().is_some_and(|x| x == "sealed")
            })
            .count();
        // Blocks filled and were sealed, so reads also came from sealed files.
        assert!(sealed > 0, "run {n} sealed no block");
        let stats = cluster.network.stats();
        assert!(stats.dropped > 0 && stats.duplicated > 0, "{stats:?}");
    }
}
