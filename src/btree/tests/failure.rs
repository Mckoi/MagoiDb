//! The failure test: the store fails after N calls, for every N, in each place a
//! failure can happen. Each time the working tree must read as before, stay within
//! its limits, and a retry must succeed.

use crate::block_store::BlockKey;
use crate::btree::{BTree, BTreeConfig, BTreeError};

use super::support::{
    Model, Rng, TestStore, assert_matches, assert_snapshot_matches, is_injected, open, rk,
};

const KEYS: u128 = 5;

/// The fixture a scenario starts from: caps and the lengths of four records.
struct Setup {
    branch: usize,
    lengths: [usize; 4],
}

/// Branch cap 4, where only a one-entry pool needs a neighbour.
const NARROW: Setup = Setup {
    branch: 4,
    lengths: [300; 4],
};

/// Branch cap 6, so small pools need neighbours, and records whose last leaves are
/// short, so a trimmed leaf can merge into one.
const WIDE: Setup = Setup {
    branch: 6,
    lengths: [601, 597, 605, 603],
};

impl Setup {
    fn config(&self, budget: usize) -> BTreeConfig {
        let mut config = BTreeConfig::new(8, self.branch);
        config.memory_budget = budget;
        config
    }

    /// A flushed tree of four records, with a hole, returned as its store and root.
    fn base(&self) -> (TestStore, BlockKey, Model) {
        let mut tree = BTree::with_config(TestStore::new(), self.config(1 << 20)).unwrap();
        let mut model = Model::default();
        let mut rng = Rng::new(9);
        for (key, len) in self.lengths.into_iter().enumerate() {
            let data = rng.bytes(len);
            tree.write(rk(key as u128), 0, &data).unwrap();
            model.write(key as u128, 0, &data);
        }
        tree.shift(rk(2), 100, 50).unwrap();
        model.shift(2, 100, 50);
        let root = tree.flush().unwrap().root.unwrap();
        (tree.into_store(), root, model)
    }
}

type Edit = fn(&mut BTree<TestStore>, &mut Model) -> Result<(), BTreeError>;

/// Changes the model if the tree accepted the edit.
fn apply(
    result: Result<(), BTreeError>,
    model: &mut Model,
    change: impl FnOnce(&mut Model),
) -> Result<(), BTreeError> {
    if result.is_ok() {
        change(model);
    }
    result
}

/// Edits that each read, and between them remove, insert and fill holes across
/// leaves and branches.
fn edits() -> Vec<Edit> {
    vec![
        |t, m| {
            apply(t.write(rk(1), 150, b"inserted"), m, |m| {
                m.write(1, 150, b"inserted")
            })
        },
        |t, m| {
            apply(t.replace(rk(0), 20, 250, b"short"), m, |m| {
                m.replace(0, 20, 250, b"short")
            })
        },
        |t, m| apply(t.shift(rk(3), 290, -280), m, |m| m.shift(3, 290, -280)),
        |t, m| apply(t.shift(rk(1), 13, 5), m, |m| m.shift(1, 13, 5)),
        |t, m| {
            apply(t.replace(rk(2), 90, 30, b"fill"), m, |m| {
                m.replace(2, 90, 30, b"fill")
            })
        },
        |t, m| {
            apply(t.write(rk(4), 0, b"new record"), m, |m| {
                m.write(4, 0, b"new record")
            })
        },
    ]
}

/// What happens after an injected failure: checks, and the model the tree should
/// hold before it is flushed again.
type AfterFailure<'a> = &'a dyn Fn(&mut BTree<TestStore>, &Model, &Model) -> Model;

/// Runs `attempt` on a fresh tree with failures injected after `n` calls, for every
/// `n` until it succeeds, and returns that `n`. `prepare` runs first, with no
/// failures.
fn every_n(
    setup: &Setup,
    budget: usize,
    reads: bool,
    prepare: impl Fn(&mut BTree<TestStore>, &mut Model),
    attempt: impl Fn(&mut BTree<TestStore>, &mut Model) -> Result<(), BTreeError>,
    after_failure: AfterFailure<'_>,
) -> u64 {
    for n in 0.. {
        let (store, root, base_model) = setup.base();
        let mut tree = open(store, root, setup.config(budget));
        let base_snapshot = tree.snapshot();
        let mut model = base_model.clone();
        prepare(&mut tree, &mut model);
        if reads {
            tree.store().fail_reads_after(n);
        } else {
            tree.store().fail_writes_after(n);
        }
        let before = model.clone();
        let result = attempt(&mut tree, &mut model);
        tree.store().heal();
        match result {
            Err(err) => {
                assert!(is_injected(&err), "n {n}: {err}");
                assert_eq!(
                    tree.snapshot(),
                    base_snapshot,
                    "n {n}: nothing is published"
                );
                tree.verify().unwrap_or_else(|e| panic!("n {n}: {e}"));
                let model = after_failure(&mut tree, &before, &model);
                let at = tree.flush().unwrap();
                assert_snapshot_matches(&tree, at, &model, KEYS, &format!("n {n}: retried"));
            }
            Ok(()) => {
                tree.verify().unwrap();
                assert_matches(&tree, &model, KEYS, "succeeded");
                let at = tree.flush().unwrap();
                assert_snapshot_matches(&tree, at, &model, KEYS, "succeeded");
                assert_snapshot_matches(&tree, base_snapshot, &base_model, KEYS, "old version");
                return n;
            }
        }
        let context = format!("n {n}: old version");
        assert_snapshot_matches(&tree, base_snapshot, &base_model, KEYS, &context);
        assert_eq!(tree.store().frees(), 0);
    }
    unreachable!()
}

/// After a failed edit the working tree reads as it did before the edit.
fn unchanged(tree: &mut BTree<TestStore>, before: &Model, model: &Model) -> Model {
    assert_eq!(before, model);
    assert_matches(tree, before, KEYS, "after a failed edit");
    model.clone()
}

#[test]
fn a_read_fails_during_an_edit() {
    for setup in [&NARROW, &WIDE] {
        for edit in edits() {
            let n = every_n(setup, 1 << 20, true, |_, _| {}, edit, &unchanged);
            assert!(n >= 3, "the edit read {n} blocks");
        }
    }
}

/// Edits that leave a few hundred bytes pending, so the next edit starts with a
/// partial flush when the budget is small.
fn warm_up(tree: &mut BTree<TestStore>, model: &mut Model) {
    for n in 0..6u64 {
        let bytes = vec![n as u8 + 1; 40];
        tree.write(rk(1), 10 + 30 * n, &bytes).unwrap();
        model.write(1, 10 + 30 * n, &bytes);
    }
}

#[test]
fn a_write_fails_during_a_partial_flush() {
    for setup in [&NARROW, &WIDE] {
        for edit in edits() {
            let n = every_n(setup, 256, false, warm_up, edit, &unchanged);
            assert!(n >= 3, "the partial flush wrote {n} blocks");
        }
    }
}

#[test]
fn a_large_write_fails_between_pieces() {
    // A budget of 256 applies the write in pieces of 64 bytes.
    let data: Vec<u8> = Rng::new(4).bytes(1000);
    let after_failure = |tree: &mut BTree<TestStore>, before: &Model, _: &Model| {
        // Some whole pieces were applied, and they stay pending.
        let len = tree.record_len(rk(2)).unwrap() - before.len(2);
        assert_eq!(len % 64, 0);
        let mut want = before.clone();
        want.write(2, 77, &data[..len as usize]);
        assert_matches(tree, &want, KEYS, "after a failed piece");
        // Discarding returns to the last flushed version.
        tree.discard();
        tree.verify().unwrap();
        let (_, _, base_model) = NARROW.base();
        assert_matches(tree, &base_model, KEYS, "after discard");
        base_model
    };
    for reads in [false, true] {
        let n = every_n(
            &NARROW,
            256,
            reads,
            warm_up,
            |t, m| {
                t.write(rk(2), 77, &data)?;
                m.write(2, 77, &data);
                Ok(())
            },
            &after_failure,
        );
        assert!(n >= 10, "the write made {n} calls");
    }
}

/// Edits whose flush must read neighbours at several levels: removals that leave
/// lone children, and a short changed leaf beside a short untouched one.
fn shrink(tree: &mut BTree<TestStore>, model: &mut Model) {
    for (key, offset, amount) in [(1, 590, -560), (3, 500, -490), (0, 600, -6), (2, 5, 3)] {
        tree.shift(rk(key), offset, amount).unwrap();
        model.shift(key, offset, amount);
    }
    tree.replace(rk(2), 300, 200, b"x").unwrap();
    model.replace(2, 300, 200, b"x");
    // Unchanged nodes the edits read go back to the store, so the flush reads them.
    tree.drop_clean_nodes();
}

/// After a failed flush the working tree still reads as the pending changes.
fn still_pending(tree: &mut BTree<TestStore>, _: &Model, model: &Model) -> Model {
    assert!(tree.has_pending());
    assert_matches(tree, model, KEYS, "after a failed flush");
    model.clone()
}

/// After a failed flush, more edits before the retry. They change nodes the failed
/// flush settled, and with a small budget write some of them early.
fn edit_again(tree: &mut BTree<TestStore>, before: &Model, model: &Model) -> Model {
    let mut model = still_pending(tree, before, model);
    let edits: [Edit; 4] = [
        |t, m| {
            apply(t.write(rk(1), 20, b"again"), m, |m| {
                m.write(1, 20, b"again")
            })
        },
        |t, m| apply(t.shift(rk(3), 15, -9), m, |m| m.shift(3, 15, -9)),
        |t, m| {
            apply(t.write(rk(0), 590, &[7; 30]), m, |m| {
                m.write(0, 590, &[7; 30])
            })
        },
        |t, m| apply(t.shift(rk(2), 40, 11), m, |m| m.shift(2, 40, 11)),
    ];
    for edit in edits {
        edit(tree, &mut model).unwrap();
        tree.verify().unwrap();
        assert_matches(tree, &model, KEYS, "editing after a failed flush");
    }
    model
}

#[test]
fn a_read_fails_during_the_plan_phase() {
    let flush = |t: &mut BTree<TestStore>, _: &mut Model| t.flush().map(drop);
    let n = every_n(&WIDE, 1 << 20, true, shrink, flush, &still_pending);
    assert!(n >= 5, "the flush read {n} blocks");
    for budget in [1 << 20, 256] {
        every_n(&WIDE, budget, true, shrink, flush, &edit_again);
    }
}

#[test]
fn a_write_fails_during_the_write_phase() {
    let flush = |t: &mut BTree<TestStore>, _: &mut Model| t.flush().map(drop);
    let n = every_n(&WIDE, 1 << 20, false, shrink, flush, &still_pending);
    assert!(n >= 5, "the flush wrote {n} blocks");
    for budget in [1 << 20, 256] {
        every_n(&WIDE, budget, false, shrink, flush, &edit_again);
    }
}

/// A flush that fails part way and is retried writes no more blocks than one that
/// succeeds at once: it carries on from where it stopped.
#[test]
fn a_retried_flush_carries_on_from_where_it_stopped() {
    let shrunk = || {
        let (store, root, mut model) = WIDE.base();
        let mut tree = open(store, root, WIDE.config(1 << 20));
        shrink(&mut tree, &mut model);
        tree
    };
    let clean = {
        let mut tree = shrunk();
        let writes = tree.store().writes();
        tree.flush().unwrap();
        tree.store().writes() - writes
    };
    for n in 1..clean {
        let mut tree = shrunk();
        let writes = tree.store().writes();
        tree.store().fail_writes_after(n);
        assert!(tree.flush().is_err());
        tree.store().heal();
        tree.flush().unwrap();
        assert_eq!(tree.store().writes() - writes, clean, "n {n}");
    }
}
