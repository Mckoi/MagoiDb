//! The gate of build step 1 (`docs/data-model-plan.md`, section 16): one generic
//! function, a read followed by edits followed by a read, compiled once and run on a
//! transaction, on a view (reads only) and on a `Merge` over a tree in a
//! `MemoryBlockStore`.

use std::io::Read;

use crate::block_store::MemoryBlockStore;
use crate::btree::{BTree, BTreeConfig, BTreeError, RecordKey};
use crate::engine::{Edit, Error, Snapshot};
use crate::model::Merge;
use crate::partition::merge::Proposal;
use crate::test_support::{PLAIN, client_cluster, client_partition, client_settings, rk};

/// What [`reads`] saw of one record: its bytes through a `Record`, its length, and
/// every key of the snapshot.
#[derive(Debug, PartialEq, Eq)]
struct Seen {
    bytes: Vec<u8>,
    len: u64,
    keys: Vec<RecordKey>,
}

/// Reads `key` with each of the three calls of `Snapshot`.
fn reads<S: Snapshot>(s: &S, key: RecordKey) -> Result<Seen, Error> {
    let mut bytes = Vec::new();
    s.record(key)?.read_to_end(&mut bytes)?;
    Ok(Seen {
        bytes,
        len: s.len(key)?,
        keys: s.keys(..).collect::<Result<_, _>>()?,
    })
}

/// The gate: reads `key`, makes one edit of each kind, and reads it again. `key`
/// holds `hello` before; after, it holds `Jello`, `other` holds `new` and `third`
/// holds `x`.
fn gate<E: Edit>(
    e: &mut E,
    key: RecordKey,
    other: RecordKey,
    third: RecordKey,
) -> Result<(Seen, Seen), Error> {
    let before = reads(e, key)?;
    e.append(key, b" world")?;
    e.overwrite(key, 0, b"J")?;
    e.insert(other, 0, b"new")?;
    e.delete(key, 5, 6)?;
    e.put(third, b"x")?;
    e.compact(key)?;
    let after = reads(e, key)?;
    Ok((before, after))
}

#[test]
fn the_gate_runs_on_a_transaction_and_a_view() {
    let c = client_cluster("model_gate");
    let engine = c.engine(client_settings());
    let db = client_partition(&engine, "db", PLAIN);
    let mut tx = db.begin().unwrap();
    tx.put(rk(1), b"hello").unwrap();
    tx.commit().unwrap();

    let view = db.view().unwrap();
    let seen = reads(&view, rk(1)).unwrap();
    let mut tx = db.begin().unwrap();
    let (before, after) = gate(&mut tx, rk(1), rk(2), rk(3)).unwrap();
    assert_eq!(before, seen);
    assert_eq!(
        before,
        Seen {
            bytes: b"hello".to_vec(),
            len: 5,
            keys: vec![rk(1)],
        }
    );
    assert_eq!(
        after,
        Seen {
            bytes: b"Jello".to_vec(),
            len: 5,
            keys: vec![rk(1), rk(2), rk(3)],
        }
    );
    tx.commit().unwrap();
    assert_eq!(reads(&db.view().unwrap(), rk(1)).unwrap(), after);
    // The view opened before still reads its own version.
    assert_eq!(reads(&view, rk(1)).unwrap(), seen);
    // A transaction whose edit was refused is not committed.
    let mut tx = db.begin().unwrap();
    past_the_end(&mut tx, rk(1));
    assert!(matches!(
        tx.commit(),
        Err(Error::Tree(BTreeError::OutOfBounds { .. }))
    ));
}

/// An overwrite never extends the record: one past the end of `key` is
/// `OutOfBounds`, and changes nothing.
fn past_the_end<E: Edit>(e: &mut E, key: RecordKey) {
    let len = e.len(key).unwrap();
    let past = e.overwrite(key, len - 1, b"ab");
    assert!(
        matches!(past, Err(Error::Tree(BTreeError::OutOfBounds { .. }))),
        "{past:?}"
    );
    assert_eq!(e.len(key).unwrap(), len);
}

const SYSTEM: RecordKey = RecordKey::from_u128(u128::MAX);

#[test]
fn the_gate_runs_on_a_merge() {
    // A base, a head that changed record 1 and added 7 and a system record, and a
    // proposal that added 9, as the worker sees them.
    let mut tree = BTree::with_config(MemoryBlockStore::new(), BTreeConfig::new(8, 4)).unwrap();
    tree.write(rk(1), 0, b"hullo").unwrap();
    tree.write(rk(5), 0, b"base").unwrap();
    let base = tree.flush().unwrap();
    tree.write(rk(1), 1, b"e").unwrap();
    tree.replace(rk(1), 2, 1, b"").unwrap();
    tree.write(rk(7), 0, b"head's").unwrap();
    tree.write(SYSTEM, 0, b"metadata").unwrap();
    let head = tree.flush().unwrap();
    tree.reopen(base.root());
    tree.write(rk(9), 0, b"proposal's").unwrap();
    let proposal = tree.flush().unwrap();
    tree.reopen(head.root());
    let job = Proposal {
        base: (1, base),
        head: (2, head),
        proposal,
        between: None,
    };
    let mut merge = Merge::new(&job, &mut tree);

    // The borrow rule: read a version, let it go, then edit. A record of a version
    // outlives the version's `At`, so it can be kept in a variable.
    let mut record = merge.proposal().record(rk(9)).unwrap();
    let mut theirs = Vec::new();
    record.read_to_end(&mut theirs).unwrap();
    drop(record);
    merge.put(rk(9), &theirs).unwrap();

    let (before, after) = gate(&mut merge, rk(1), rk(2), rk(3)).unwrap();
    past_the_end(&mut merge, rk(1));
    assert_eq!(
        before,
        Seen {
            bytes: b"hello".to_vec(),
            len: 5,
            keys: vec![rk(1), rk(5), rk(7), rk(9), SYSTEM],
        }
    );
    assert_eq!(
        after,
        Seen {
            bytes: b"Jello".to_vec(),
            len: 5,
            keys: vec![rk(1), rk(2), rk(3), rk(5), rk(7), rk(9), SYSTEM],
        }
    );
    // Each version reads as it was stored, whatever the merge edited.
    assert_eq!(
        reads(&merge.head(), rk(1)).unwrap(),
        Seen {
            bytes: b"hello".to_vec(),
            len: 5,
            keys: vec![rk(1), rk(5), rk(7), SYSTEM],
        }
    );
    assert_eq!(
        reads(&merge.base(), rk(1)).unwrap(),
        Seen {
            bytes: b"hullo".to_vec(),
            len: 5,
            keys: vec![rk(1), rk(5)],
        }
    );
    assert_eq!(
        reads(&merge.proposal(), rk(9)).unwrap(),
        Seen {
            bytes: b"proposal's".to_vec(),
            len: 10,
            keys: vec![rk(1), rk(5), rk(9)],
        }
    );
    // Lengths that differ between each version and the merged tree, through the
    // trait and through `At`'s own calls.
    assert_eq!(
        reads(&merge.head(), rk(3)).unwrap(),
        Seen {
            bytes: Vec::new(),
            len: 0,
            keys: vec![rk(1), rk(5), rk(7), SYSTEM],
        }
    );
    assert_eq!(merge.len(rk(3)).unwrap(), 1);
    assert_eq!(merge.base().len(rk(7)).unwrap(), 0);
    assert_eq!(merge.head().len(rk(7)).unwrap(), 6);
    assert_eq!(merge.proposal().len(rk(2)).unwrap(), 0);
    assert_eq!(merge.len(rk(2)).unwrap(), 3);
    // The system record is there, and the keys yield it: the tree transaction and a
    // merge know no system key.
    assert_eq!(merge.head().len(SYSTEM).unwrap(), 8);
    assert_eq!(merge.len(SYSTEM).unwrap(), 8);

    let merged = tree.flush().unwrap();
    assert_eq!(tree.read_at(merged, rk(1), 0, 5).unwrap(), b"Jello");
    assert_eq!(tree.read_at(merged, rk(9), 0, 10).unwrap(), b"proposal's");
    assert_eq!(tree.read_at(merged, rk(3), 0, 1).unwrap(), b"x");
}
