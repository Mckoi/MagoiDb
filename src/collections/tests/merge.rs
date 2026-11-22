//! Collections run on a merge function's tree through `model::Merge`, with the same
//! calls a transaction makes, as a model's replay makes them
//! (`docs/data-model-plan.md`, section 15).

use super::support::all;
use crate::block_store::MemoryBlockStore;
use crate::btree::{BTree, Snapshot};
use crate::collections::*;
use crate::model::Merge;
use crate::partition::merge::Proposal;
use crate::partition::tree_config;
use crate::test_support::{client_caps, rk};

type Tree = BTree<MemoryBlockStore>;

/// A job whose base, head and proposal are all `at`.
fn only(at: Snapshot) -> Proposal {
    Proposal {
        base: (1, at),
        head: (1, at),
        proposal: at,
        between: None,
    }
}

/// A version made from `from` by `f`, which edits the tree through a `Merge`, as any
/// `Edit` can be edited.
fn version(
    tree: &mut Tree,
    from: Snapshot,
    f: impl FnOnce(&mut Merge<'_, MemoryBlockStore>),
) -> Snapshot {
    tree.reopen(from.root());
    f(&mut Merge::new(&only(from), tree));
    tree.flush().unwrap()
}

#[test]
fn a_string_set_and_a_sorted_map_run_on_a_merge() {
    let names = CollatedStringSet::at(rk(1), Bytewise);
    let counts: SortedMap<u64, u64> = SortedMap::at(rk(2));
    let mut tree = Tree::with_config(MemoryBlockStore::new(), tree_config(client_caps())).unwrap();
    let empty = tree.snapshot();
    let base = version(&mut tree, empty, |m| {
        assert!(names.insert(m, "apple").unwrap());
        assert!(names.insert(m, "cherry").unwrap());
        assert_eq!(counts.insert(m, &1, &10).unwrap(), None);
    });
    let head = version(&mut tree, base, |m| {
        assert!(names.insert(m, "banana").unwrap());
    });
    // The client's changes: what a replay makes again on the head.
    let replay = |m: &mut Merge<'_, MemoryBlockStore>| {
        assert!(names.insert(m, "date").unwrap());
        assert!(names.remove(m, "apple").unwrap());
        assert_eq!(counts.insert(m, &1, &11).unwrap(), Some(10));
    };
    let proposal = version(&mut tree, base, replay);
    tree.reopen(head.root());
    let job = Proposal {
        base: (1, base),
        head: (2, head),
        proposal,
        between: None,
    };
    let mut merge = Merge::new(&job, &mut tree);
    replay(&mut merge);
    // A name the head already has cannot be added again: what a model checks.
    assert!(!names.insert(&mut merge, "banana").unwrap());

    assert_eq!(all(names.iter(&merge)), ["banana", "cherry", "date"]);
    assert_eq!(counts.get(&merge, &1).unwrap(), Some(11));
    // Each version reads as it was stored.
    assert_eq!(all(names.iter(&merge.base())), ["apple", "cherry"]);
    assert_eq!(
        all(names.iter(&merge.head())),
        ["apple", "banana", "cherry"]
    );
    assert_eq!(all(names.iter(&merge.proposal())), ["cherry", "date"]);
    assert_eq!(counts.get(&merge.head(), &1).unwrap(), Some(10));
    assert!(names.contains(&merge.proposal(), "date").unwrap());
    assert!(!names.contains(&merge.head(), "date").unwrap());

    let merged = tree.flush().unwrap();
    let merge = Merge::new(&only(merged), &mut tree);
    assert_eq!(all(names.iter(&merge.head())), ["banana", "cherry", "date"]);
    assert_eq!(counts.get(&merge.head(), &1).unwrap(), Some(11));
}
