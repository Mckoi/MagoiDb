//! `Stop`: only a block store failure is a failure, and `into_decision` makes a
//! merge function's answer (`docs/data-model-plan.md`, section 10).

use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::block_store::{BlockKey, BlockStore, BlockStoreError, MemoryBlockStore};
use crate::btree::{BTree, BTreeConfig, BTreeError, RecordKey};
use crate::collections;
use crate::engine::{Error, PartitionError};
use crate::model::{Merge, Stop};
use crate::partition::merge::{Decision, Proposal};
use crate::wire::CommitRejection;
use crate::wire::partition::MAX_DETAIL;

fn rk(n: u128) -> RecordKey {
    RecordKey::from_u128(n)
}

fn none() -> Stop {
    Stop::Violation(Vec::new())
}

fn store_failed() -> BTreeError {
    BTreeError::Store(BlockStoreError::Unavailable)
}

#[test]
fn only_a_store_failure_is_a_failure() {
    assert_eq!(Stop::from(store_failed()), Stop::Failed(store_failed()));
    let out_of_bounds = BTreeError::OutOfBounds {
        key: rk(1),
        offset: 9,
        length: 1,
        record_len: 3,
    };
    for err in [
        out_of_bounds,
        BTreeError::TooLarge,
        BTreeError::InvalidConfig("x"),
        BTreeError::Corrupt("x"),
    ] {
        assert_eq!(Stop::from(err.clone()), none(), "{err:?}");
    }
    // Through the shared interface's error, and through a collection's.
    assert_eq!(
        Stop::from(Error::Tree(store_failed())),
        Stop::Failed(store_failed())
    );
    assert_eq!(Stop::from(Error::Tree(BTreeError::TooLarge)), none());
    assert_eq!(
        Stop::from(Error::Partition(PartitionError::NotFound)),
        none()
    );
    // A model's own error that the model did not map itself.
    let model = Error::Model(Box::new(std::io::Error::other("a model's")));
    assert_eq!(Stop::from(model), none());
    assert_eq!(
        Stop::from(collections::Error::Engine(Error::Tree(store_failed()))),
        Stop::Failed(store_failed())
    );
    for err in [
        collections::Error::Malformed {
            key: rk(1),
            why: "x",
        },
        collections::Error::EntryTooLong { len: 9, limit: 3 },
        collections::Error::ReservedByte,
        collections::Error::OutOfRange { index: 4, len: 2 },
        collections::Error::NotAnEntry { offset: 3 },
        collections::Error::Overflow,
    ] {
        assert_eq!(Stop::from(err), none());
    }
    assert_eq!(
        Stop::conflict(rk(0x0102)),
        Stop::Violation(0x0102u128.to_le_bytes().to_vec())
    );
}

#[test]
fn into_decision_rejects_a_violation_and_returns_a_failure() {
    assert_eq!(
        Stop::into_decision(Ok(Decision::Merge)),
        Ok(Decision::Merge)
    );
    assert_eq!(
        Stop::into_decision(Err(Stop::Failed(store_failed()))),
        Err(store_failed())
    );
    let most = vec![7; MAX_DETAIL];
    assert_eq!(
        Stop::into_decision(Err(Stop::Violation(most.clone()))),
        Ok(Decision::Reject(CommitRejection::Conflict(most)))
    );
    // A detail over the limit: a debug assertion, and a violation with no detail.
    let over = std::panic::catch_unwind(|| {
        Stop::into_decision(Err(Stop::Violation(vec![7; MAX_DETAIL + 1])))
    });
    if cfg!(debug_assertions) {
        assert!(over.is_err());
    } else {
        assert_eq!(
            over.unwrap(),
            Ok(Decision::Reject(CommitRejection::Conflict(Vec::new())))
        );
    }
}

/// A store whose reads fail while `failing` is set.
struct Failing {
    inner: MemoryBlockStore,
    failing: Arc<AtomicBool>,
}

impl BlockStore for Failing {
    fn write(&mut self, bytes: &[u8]) -> Result<BlockKey, BlockStoreError> {
        self.inner.write(bytes)
    }

    fn read(&self, key: BlockKey) -> Result<Vec<u8>, BlockStoreError> {
        if self.failing.load(Ordering::Relaxed) {
            return Err(BlockStoreError::Unavailable);
        }
        self.inner.read(key)
    }

    fn free(&mut self, key: BlockKey) -> Result<(), BlockStoreError> {
        self.inner.free(key)
    }
}

/// A failed read is a failure, also when it reaches the model through a record
/// handle's `io::Error`.
#[test]
fn a_failed_read_is_a_failure_through_a_record() {
    let failing = Arc::new(AtomicBool::new(false));
    let store = Failing {
        inner: MemoryBlockStore::new(),
        failing: Arc::clone(&failing),
    };
    let mut tree = BTree::with_config(store, BTreeConfig::new(8, 4)).unwrap();
    tree.write(rk(1), 0, b"several leaves of bytes").unwrap();
    let at = tree.flush().unwrap();
    tree.reopen(at.root());
    let job = Proposal {
        base: (1, at),
        head: (1, at),
        proposal: at,
        between: None,
    };
    let merge = Merge::new(&job, &mut tree);
    let mut record = merge.proposal().record(rk(1)).unwrap();
    failing.store(true, Ordering::Relaxed);
    let mut bytes = Vec::new();
    let err = record.read_to_end(&mut bytes).unwrap_err();
    assert_eq!(Stop::from(err), Stop::Failed(store_failed()));
    let err = merge.head().record(rk(1)).unwrap_err();
    assert_eq!(Stop::from(err), Stop::Failed(store_failed()));
}
