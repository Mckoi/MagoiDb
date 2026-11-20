//! The log container and the replay's own paths, on trees built by hand, with an entry
//! type made for the tests (`docs/data-model-plan.md`, section 16).

use std::io::Read;

use crate::block_store::MemoryBlockStore;
use crate::btree::{BTree, BTreeConfig, RecordKey, Snapshot};
use crate::magoi::{Edit, Error, Snapshot as _};
use crate::model::log::replay_in_pieces;
use crate::model::{Entry, EntryTooLong, Log, MAX_LOG_ENTRY, Merge, Replayed, Stop};
use crate::partition::merge::Proposal;

type Tree = BTree<MemoryBlockStore>;

const KEY: RecordKey = RecordKey::from_u128(u128::MAX - 1);

/// Bytes, of any length; a first byte of `0xFF` does not decode.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Bytes(Vec<u8>);

impl Entry for Bytes {
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.0);
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        (bytes.first() != Some(&0xFF)).then(|| Bytes(bytes.to_vec()))
    }
}

/// Entry `i`: `i + 1` bytes of `i`, so entries cut at every place.
fn entry(i: usize) -> Bytes {
    Bytes(vec![i as u8; i % 13 + 1])
}

fn tree() -> Tree {
    BTree::with_config(MemoryBlockStore::new(), BTreeConfig::new(8, 4)).unwrap()
}

fn only(at: Snapshot) -> Proposal {
    Proposal {
        base: (1, at),
        head: (1, at),
        proposal: at,
    }
}

/// A version made from `from` by `f`, through a `Merge`, which edits any tree.
fn version(
    tree: &mut Tree,
    from: Snapshot,
    f: impl FnOnce(&mut Merge<'_, MemoryBlockStore>),
) -> Snapshot {
    tree.reopen(from.root());
    f(&mut Merge::new(&only(from), tree));
    tree.flush().unwrap()
}

fn read(tree: &mut Tree, at: Snapshot) -> Vec<u8> {
    let merge = Merge::new(&only(at), tree);
    let mut bytes = Vec::new();
    merge
        .head()
        .record(KEY)
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    bytes
}

/// The stored entries of `entries`.
fn stored(entries: &[Bytes]) -> Vec<u8> {
    let mut out = Vec::new();
    for e in entries {
        out.extend_from_slice(&(e.0.len() as u32).to_le_bytes());
        out.extend_from_slice(&e.0);
    }
    out
}

#[test]
fn entries_round_trip_and_a_long_log_is_written_in_runs() {
    let mut tree = tree();
    let empty = tree.snapshot();
    // About 230 KiB of entries: four runs.
    let entries: Vec<Bytes> = (0..3000).map(|i| Bytes(vec![i as u8; 77])).collect();
    let at = version(&mut tree, empty, |m| {
        let mut log = Log::new(KEY);
        for e in &entries {
            log.push(m, e).unwrap();
        }
        log.finish(m).unwrap();
    });
    assert_eq!(read(&mut tree, at), stored(&entries));
    // A second log replaces the first.
    let again = version(&mut tree, at, |m| {
        let mut log = Log::new(KEY);
        log.push(m, &entry(3)).unwrap();
        log.finish(m).unwrap();
    });
    assert_eq!(read(&mut tree, again), stored(&[entry(3)]));
}

#[test]
fn finish_with_nothing_pushed_removes_the_record() {
    let mut tree = tree();
    let empty = tree.snapshot();
    let at = version(&mut tree, empty, |m| m.put(KEY, b"an old log").unwrap());
    let cleared = version(&mut tree, at, |m| Log::<Bytes>::new(KEY).finish(m).unwrap());
    assert_eq!(read(&mut tree, cleared), b"");
}

#[test]
fn an_entry_over_the_limit_is_refused() {
    let mut tree = tree();
    let empty = tree.snapshot();
    let at = version(&mut tree, empty, |m| {
        let mut log = Log::new(KEY);
        log.push(m, &Bytes(vec![1; MAX_LOG_ENTRY])).unwrap();
        let over = log.push(m, &Bytes(vec![1; MAX_LOG_ENTRY + 1]));
        match over {
            Err(Error::Model(err)) => assert_eq!(
                err.downcast_ref::<EntryTooLong>(),
                Some(&EntryTooLong {
                    len: MAX_LOG_ENTRY + 1
                })
            ),
            other => panic!("unexpected {other:?}"),
        }
        log.finish(m).unwrap();
    });
    assert_eq!(
        read(&mut tree, at),
        stored(&[Bytes(vec![1; MAX_LOG_ENTRY])])
    );
}

/// A head with a log of its own, and a proposal with `entries` (none: no record).
fn three(entries: &[Bytes]) -> (Tree, Proposal) {
    let mut tree = tree();
    let empty = tree.snapshot();
    let base = version(&mut tree, empty, |m| {
        m.put(RecordKey::from_u128(1), b"x").unwrap()
    });
    let head = version(&mut tree, base, |m| {
        m.put(KEY, &stored(&[entry(99)])).unwrap()
    });
    let proposal = version(&mut tree, base, |m| {
        if !entries.is_empty() {
            m.put(KEY, &stored(entries)).unwrap();
        }
    });
    tree.reopen(head.root());
    let job = Proposal {
        base: (1, base),
        head: (2, head),
        proposal,
    };
    (tree, job)
}

/// Replays `entries` in pieces of `piece` bytes, answering each with `answer`, and
/// returns what was applied, in order, and the merged log.
fn run(
    entries: &[Bytes],
    piece: usize,
    answer: impl Fn(usize, &Bytes) -> Result<Replayed<Bytes>, Stop>,
) -> (Vec<Bytes>, Result<Vec<u8>, Stop>) {
    let (mut tree, job) = three(entries);
    let mut merge = Merge::new(&job, &mut tree);
    let mut applied = Vec::new();
    let result = replay_in_pieces(&mut merge, KEY, piece, |_, e: Bytes| {
        let answer = answer(applied.len(), &e);
        applied.push(e);
        answer
    });
    let result = result.map(|()| {
        let mut bytes = Vec::new();
        merge.record(KEY).unwrap().read_to_end(&mut bytes).unwrap();
        bytes
    });
    (applied, result)
}

#[test]
fn every_entry_is_applied_in_order_whatever_the_pieces() {
    let entries: Vec<Bytes> = (0..40).map(entry).collect();
    for piece in (1..=24).chain([4096, 64 << 10]) {
        let (applied, merged) = run(&entries, piece, |_, _| Ok(Replayed::Keep));
        assert_eq!(applied, entries, "piece {piece}");
        // All kept: the proposal's log, which replaces the head's.
        assert_eq!(merged.unwrap(), stored(&entries), "piece {piece}");
    }
}

#[test]
fn a_rewritten_log_keeps_the_entries_before_as_the_proposal_had_them() {
    let entries: Vec<Bytes> = (0..30).map(entry).collect();
    let marked = Bytes(b"replaced".to_vec());
    for piece in [1, 3, 7, 64 << 10] {
        // Entry 10 replaced, odd ones after it dropped.
        let (applied, merged) = run(&entries, piece, |i, _| {
            Ok(match i {
                10 => Replayed::Replace(Bytes(b"replaced".to_vec())),
                i if i > 10 && i % 2 == 1 => Replayed::Drop,
                _ => Replayed::Keep,
            })
        });
        assert_eq!(applied, entries);
        let mut want: Vec<Bytes> = entries[..10].to_vec();
        want.push(marked.clone());
        want.extend(
            entries[11..]
                .iter()
                .enumerate()
                .filter(|(j, _)| (j + 11) % 2 == 0)
                .map(|(_, e)| e.clone()),
        );
        assert_eq!(merged.unwrap(), stored(&want), "piece {piece}");
    }
    // The first entry not kept: the cut is at 0.
    let (_, merged) = run(&entries, 5, |i, _| {
        Ok(if i == 0 {
            Replayed::Drop
        } else {
            Replayed::Keep
        })
    });
    assert_eq!(merged.unwrap(), stored(&entries[1..]));
    // The last dropped.
    let (_, merged) = run(&entries, 5, |i, _| {
        Ok(if i == 29 {
            Replayed::Drop
        } else {
            Replayed::Keep
        })
    });
    assert_eq!(merged.unwrap(), stored(&entries[..29]));
    // Every one dropped: no record left.
    let (_, merged) = run(&entries, 5, |_, _| Ok(Replayed::Drop));
    assert_eq!(merged.unwrap(), b"");
}

#[test]
fn no_log_in_the_proposal_clears_the_heads() {
    let (applied, merged) = run(&[], 5, |_, _| Ok(Replayed::Keep));
    assert!(applied.is_empty());
    assert_eq!(merged.unwrap(), b"");
}

#[test]
fn a_stop_ends_the_replay_and_a_log_that_does_not_decode_is_a_violation() {
    let entries: Vec<Bytes> = (0..10).map(entry).collect();
    let (applied, merged) = run(&entries, 4, |i, _| {
        if i == 3 {
            Err(Stop::Violation(b"no".to_vec()))
        } else {
            Ok(Replayed::Keep)
        }
    });
    assert_eq!(applied.len(), 4);
    assert_eq!(merged, Err(Stop::Violation(b"no".to_vec())));

    let none = Stop::Violation(Vec::new());
    let keep = |_: usize, _: &Bytes| Ok(Replayed::Keep);
    // An entry the model's `decode` refuses.
    let mut bad = stored(&entries[..2]);
    bad.extend_from_slice(&stored(&[Bytes(vec![0xFF, 1])]));
    assert_eq!(run_raw(&bad, keep), Err(none.clone()));
    // A stored length over the limit.
    let mut long = stored(&entries[..2]);
    long.extend_from_slice(&(MAX_LOG_ENTRY as u32 + 1).to_le_bytes());
    long.extend_from_slice(&[1; 8]);
    assert_eq!(run_raw(&long, keep), Err(none.clone()));
    // A record that ends inside an entry, or inside its length.
    let whole = stored(&entries[..3]);
    for cut in [1, 2, 3, 5] {
        assert_eq!(
            run_raw(&whole[..whole.len() - cut], keep),
            Err(none.clone())
        );
    }
    assert_eq!(run_raw(&whole[..2], keep), Err(none));
}

/// Replays a log record of `bytes`, as stored.
fn run_raw(
    bytes: &[u8],
    answer: impl Fn(usize, &Bytes) -> Result<Replayed<Bytes>, Stop>,
) -> Result<(), Stop> {
    let mut tree = tree();
    let empty = tree.snapshot();
    let base = version(&mut tree, empty, |m| {
        m.put(RecordKey::from_u128(1), b"x").unwrap()
    });
    let head = version(&mut tree, base, |m| {
        m.put(RecordKey::from_u128(2), b"y").unwrap()
    });
    let proposal = version(&mut tree, base, |m| m.put(KEY, bytes).unwrap());
    tree.reopen(head.root());
    let job = Proposal {
        base: (1, base),
        head: (2, head),
        proposal,
    };
    let mut merge = Merge::new(&job, &mut tree);
    let mut n = 0;
    replay_in_pieces(&mut merge, KEY, 3, |_, e: Bytes| {
        n += 1;
        answer(n - 1, &e)
    })
}

/// An edit the replay makes that is out of bounds on the head is out of bounds every
/// time: a violation with no detail, which rejects the commit.
#[test]
fn a_replayed_edit_out_of_bounds_is_rejected() {
    use crate::partition::merge::Decision;
    use crate::wire::CommitRejection;
    let (mut tree, job) = three(&[entry(1)]);
    let mut merge = Merge::new(&job, &mut tree);
    let result = replay_in_pieces(&mut merge, KEY, 64, |m, _: Bytes| {
        m.delete(RecordKey::from_u128(1), 100, 1)?;
        Ok(Replayed::Keep)
    });
    assert_eq!(result, Err(Stop::Violation(Vec::new())));
    assert_eq!(
        Stop::into_decision(result.map(|()| Decision::Merge)),
        Ok(Decision::Reject(CommitRejection::Conflict(Vec::new())))
    );
}

/// A stored length over `MAX_LOG_ENTRY` is refused even when the entry's bytes are all
/// there and the model's `decode` would take them.
#[test]
fn a_whole_entry_over_the_limit_does_not_decode() {
    let mut long = stored(&[entry(1)]);
    long.extend_from_slice(&(MAX_LOG_ENTRY as u32 + 1).to_le_bytes());
    long.extend_from_slice(&vec![1; MAX_LOG_ENTRY + 1]);
    long.extend_from_slice(&stored(&[entry(2)]));
    assert_eq!(
        run_raw(&long, |_, _| Ok(Replayed::Keep)),
        Err(Stop::Violation(Vec::new()))
    );
}

/// A rewritten log longer than one run is appended run by run, each once.
#[test]
fn a_rewritten_log_longer_than_a_run() {
    // About 160 KiB of entries, the first replaced: everything after it is gathered
    // and appended in runs.
    let entries: Vec<Bytes> = (0..2000)
        .map(|i| Bytes(vec![(i % 200) as u8; 77]))
        .collect();
    let (applied, merged) = run(&entries, 64 << 10, |i, _| {
        Ok(if i == 0 {
            Replayed::Replace(Bytes(b"first".to_vec()))
        } else {
            Replayed::Keep
        })
    });
    assert_eq!(applied.len(), 2000);
    let mut want = vec![Bytes(b"first".to_vec())];
    want.extend_from_slice(&entries[1..]);
    assert_eq!(merged.unwrap(), stored(&want));
}
