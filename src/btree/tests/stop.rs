//! Stopping a tree by its flag (`docs/sql-stop-plan.md`, sections 3 and 4): the flag, and
//! each place a tree looks at it, with a test of its own that fails if it does not.

use crate::block_store::MemoryBlockStore;
use crate::btree::{BTree, BTreeConfig, BTreeError, RecordKey, Snapshot, StopFlag, StopReason};

use super::support::rk;

/// The bytes of record 1: 64 leaves of 8 bytes, four levels of branches above them.
const LEN: u64 = 512;

/// A tree with a flag, of one record: committed, and nothing in memory, or not yet.
fn tree(flushed: bool, flag: &StopFlag) -> BTree<MemoryBlockStore> {
    let config = BTreeConfig::new(8, 4);
    let mut tree = BTree::with_config(MemoryBlockStore::new(), config).unwrap();
    tree.write(rk(1), 0, &[7; LEN as usize]).unwrap();
    if flushed {
        tree.flush().unwrap();
        tree.drop_clean_nodes();
    }
    tree.set_stop(Some(flag.clone()));
    tree
}

/// Whether `f` is stopped on a tree whose record is not flushed, so that no block is read,
/// by a flag already set.
fn in_memory<T: std::fmt::Debug>(
    f: impl FnOnce(&mut BTree<MemoryBlockStore>) -> Result<T, BTreeError>,
) -> bool {
    let flag = StopFlag::new();
    let mut tree = tree(false, &flag);
    flag.stop(StopReason::Cancelled);
    matches!(f(&mut tree), Err(BTreeError::Stopped))
}

#[test]
fn the_first_reason_is_kept_and_a_clone_is_the_same_flag() {
    let flag = StopFlag::new();
    let other = flag.clone();
    assert_eq!(flag.reason(), None);
    for reason in [StopReason::ResultTooLong, StopReason::Closing] {
        std::thread::scope(|s| {
            s.spawn(|| other.stop(reason));
        });
        assert_eq!(flag.reason(), Some(StopReason::ResultTooLong));
    }
    for reason in [
        StopReason::Cancelled,
        StopReason::TimedOut,
        StopReason::Closing,
        StopReason::Memory,
        StopReason::ResultTooLong,
    ] {
        let flag = StopFlag::new();
        flag.stop(reason);
        assert_eq!(flag.reason(), Some(reason));
    }
}

#[test]
fn every_leaf_read_looks_at_the_flag() {
    let leaves = LEN / 8;
    let tree = tree(true, &StopFlag::after(leaves));
    assert_eq!(tree.read(rk(1), 0, LEN), Err(BTreeError::Stopped));
}

#[test]
fn every_branch_read_looks_at_the_flag() {
    // One look for the call, one for each of the levels.
    let tree = tree(true, &StopFlag::after(4));
    assert_eq!(tree.record_len(rk(1)), Err(BTreeError::Stopped));
}

#[test]
fn a_cursor_looks_at_the_flag_when_it_is_made_and_at_each_call() {
    assert!(in_memory(|tree| tree.cursor(rk(1)).map(|c| c.len())));
    let flag = StopFlag::new();
    let tree = tree(false, &flag);
    let mut cursor = tree.cursor(rk(1)).unwrap();
    let mut buf = [0; 4];
    assert_eq!(cursor.read(&tree, 0, &mut buf), Ok(4));
    flag.stop(StopReason::Cancelled);
    assert_eq!(cursor.read(&tree, 4, &mut buf), Err(BTreeError::Stopped));
    assert_eq!(cursor.next_hole(&tree, 4), Err(BTreeError::Stopped));
    assert_eq!(cursor.next_data(&tree, 4), Err(BTreeError::Stopped));
    assert_eq!(cursor.next_record(&tree), Err(BTreeError::Stopped));
    // Found by its key: in memory, and in a version with no record, which has no block.
    assert!(in_memory(|tree| Ok(tree.cursor_from(rk(1))?.is_some())));
    let none = Snapshot::at(None);
    assert!(in_memory(|tree| Ok(tree
        .cursor_from_at(none, rk(1))?
        .is_some())));
}

#[test]
fn every_edit_looks_at_the_flag() {
    assert!(in_memory(|tree| tree.append(rk(1), b"more")));
    assert!(in_memory(|tree| tree.write(rk(1), 0, b"more")));
    assert!(in_memory(|tree| tree.replace(rk(1), 0, 4, b"")));
    assert!(in_memory(|tree| tree.shift(rk(1), 0, 4)));
}

#[test]
fn a_length_a_record_read_whole_and_a_list_of_keys_look_at_the_flag() {
    assert!(in_memory(|tree| tree.record_len(rk(1))));
    assert!(in_memory(|tree| tree.read(rk(1), 0, 4)));
    assert!(in_memory(|tree| tree.next_key_after(None)));
    // Of a version with no record, which has no block.
    let none = Snapshot::at(None);
    assert!(in_memory(|tree| tree.record_len_at(none, rk(1))));
    assert!(in_memory(|tree| tree.read_at(none, rk(1), 0, 0)));
    assert!(in_memory(|tree| tree.next_key_after_at(none, None)));
}

/// A long edit stopped at each of its looks leaves a tree that keeps its limits, part of the
/// edit applied or none, as a failed read does; with the flag out, the tree goes on.
#[test]
fn an_edit_stopped_at_any_look_leaves_a_sound_tree() {
    type Edit = fn(&mut BTree<MemoryBlockStore>) -> Result<(), BTreeError>;
    let edits: [Edit; 3] = [
        |t| t.write(rk(1), 100, &[9; 400]),
        |t| t.replace(rk(1), 100, 300, b"short"),
        |t| t.append(RecordKey::from_u128(2), &[5; 400]),
    ];
    for edit in edits {
        let mut stopped = 0;
        for n in 1.. {
            let mut tree = tree(true, &StopFlag::after(n));
            let result = edit(&mut tree);
            tree.set_stop(None);
            tree.verify().unwrap();
            let whole = tree
                .read(rk(1), 0, tree.record_len(rk(1)).unwrap())
                .unwrap();
            let version = tree.flush().unwrap();
            tree.verify_at(version).unwrap();
            assert_eq!(
                tree.read_at(version, rk(1), 0, whole.len() as u64).unwrap(),
                whole
            );
            match result {
                Ok(()) => break,
                Err(err) => assert_eq!(err, BTreeError::Stopped),
            }
            stopped += 1;
        }
        assert!(stopped > 3, "{stopped}");
    }
}
