//! The record-level merge, through the reference model's merge function, and the
//! write set's encoding, on trees built by hand. Moved from the partition service's
//! `merge/tests.rs` when `Records` became the reference model's function (build step
//! 3): only the imports, the write set's key and the function under test changed.

use crate::block_store::MemoryBlockStore;
use crate::btree::{BTree, BTreeConfig, RecordKey, Snapshot};
use crate::engine::Snapshot as _;
use crate::model::named::{Named, WRITE_SET};
use crate::model::{
    At, Change, Merge, SYSTEM_KEYS, WRITE_SET_ENTRY_BYTES, decode_write_set, encode_write_set,
    is_system_key,
};
use crate::partition::merge::{Decision, MergeFunction, Proposal};
use crate::wire::CommitRejection;

fn conflict(key: RecordKey) -> Decision {
    Decision::Reject(CommitRejection::Conflict(
        key.as_u128().to_le_bytes().to_vec(),
    ))
}

/// The write set, and the stamp of a base at index 1, which every job here has.
fn write_write_set(
    tree: &mut BTree<MemoryBlockStore>,
    changes: &[(RecordKey, Change)],
) -> Result<(), crate::btree::BTreeError> {
    crate::model::named::write_metadata(tree, 1, changes)
}

fn rk(n: u128) -> RecordKey {
    RecordKey::from_u128(n)
}

#[test]
fn system_keys_are_the_top_sixty_five_thousand_five_hundred_and_thirty_six() {
    assert_eq!(SYSTEM_KEYS.end() - SYSTEM_KEYS.start() + 1, 65_536);
    assert!(is_system_key(WRITE_SET));
    assert!(is_system_key(rk(u128::MAX - 0xFFFF)));
    assert!(!is_system_key(rk(u128::MAX - 0x10000)));
    assert!(!is_system_key(rk(0)));
}

use Change::{Appended, Compacted, Replaced};

#[test]
fn write_sets_round_trip_sorted_and_reject_damage() {
    let far = rk(u128::MAX - 70_000);
    let bytes = encode_write_set(&[
        (rk(9), Replaced),
        (rk(1), Appended { from: 7 }),
        (rk(9), Replaced),
        (far, Compacted { upto: 300 }),
    ]);
    assert_eq!(bytes.len(), 3 * WRITE_SET_ENTRY_BYTES);
    assert_eq!(
        decode_write_set(&bytes),
        Some(vec![
            (rk(1), Appended { from: 7 }),
            (rk(9), Replaced),
            (far, Compacted { upto: 300 })
        ])
    );
    // [key u128][kind u8][value u64], little-endian.
    assert_eq!(bytes[..16], 1u128.to_le_bytes());
    assert_eq!(bytes[16], 1);
    assert_eq!(bytes[17..25], 7u64.to_le_bytes());
    assert_eq!(bytes[66], 2);
    assert_eq!(decode_write_set(&[]), Some(Vec::new()));
    // Not whole entries, keys out of order, an unknown kind, a value for kind 0.
    assert_eq!(decode_write_set(&bytes[..74]), None);
    let mut unsorted = bytes[25..50].to_vec();
    unsorted.extend_from_slice(&bytes[..25]);
    assert_eq!(decode_write_set(&unsorted), None);
    let mut unknown = bytes.clone();
    unknown[16] = 3;
    assert_eq!(decode_write_set(&unknown), None);
    let mut valued = bytes.clone();
    valued[25 + 17] = 1;
    assert_eq!(decode_write_set(&valued), None);
    // A key given twice in different ways is declared replaced.
    let twice = encode_write_set(&[(rk(4), Appended { from: 2 }), (rk(4), Replaced)]);
    assert_eq!(decode_write_set(&twice), Some(vec![(rk(4), Replaced)]));
    let same = encode_write_set(&[(rk(4), Appended { from: 2 }); 2]);
    assert_eq!(
        decode_write_set(&same),
        Some(vec![(rk(4), Appended { from: 2 })])
    );
}

/// A tree with records 1 and 2, then a head that changed record 1 and a proposal
/// that changed record `changed` from the same base.
fn three_trees(changed: u128) -> (BTree<MemoryBlockStore>, Proposal) {
    let mut tree = BTree::with_config(MemoryBlockStore::new(), BTreeConfig::new(8, 4)).unwrap();
    tree.write(rk(1), 0, b"users users").unwrap();
    tree.write(rk(2), 0, b"notes notes notes").unwrap();
    let base = tree.flush().unwrap();
    tree.write(rk(1), 0, b"more ").unwrap();
    let head = tree.flush().unwrap();
    tree.reopen(base.root());
    tree.write(rk(changed), 0, b"theirs ").unwrap();
    write_write_set(&mut tree, &[(rk(changed), Replaced)]).unwrap();
    let proposal = tree.flush().unwrap();
    tree.reopen(head.root());
    let job = Proposal {
        base: (1, base),
        head: (2, head),
        proposal,
        between: None,
    };
    (tree, job)
}

#[test]
fn records_merges_a_change_to_another_record() {
    let (mut tree, job) = three_trees(2);
    assert_eq!(Named.evaluate(&job, &mut tree), Ok(Decision::Merge));
    let merged = tree.flush().unwrap();
    assert_eq!(
        tree.read_at(merged, rk(1), 0, 16).unwrap(),
        b"more users users"
    );
    assert_eq!(
        tree.read_at(merged, rk(2), 0, 24).unwrap(),
        b"theirs notes notes notes"
    );
    assert!(
        tree.same_record_at(merged, job.proposal, WRITE_SET)
            .unwrap()
    );
}

#[test]
fn records_rejects_a_change_to_the_same_record_with_its_key() {
    let (mut tree, job) = three_trees(1);
    let want = CommitRejection::Conflict(1u128.to_le_bytes().to_vec());
    assert_eq!(Named.evaluate(&job, &mut tree), Ok(Decision::Reject(want)));
}

#[test]
fn records_rejects_a_write_set_that_names_a_system_key() {
    let (mut tree, mut job) = three_trees(2);
    tree.reopen(job.proposal.root());
    let system = rk(u128::MAX - 5);
    write_write_set(&mut tree, &[(rk(2), Replaced), (system, Replaced)]).unwrap();
    job.proposal = tree.flush().unwrap();
    tree.reopen(job.head.1.root());
    let want = CommitRejection::Conflict(system.as_u128().to_le_bytes().to_vec());
    assert_eq!(Named.evaluate(&job, &mut tree), Ok(Decision::Reject(want)));
    // Even when built on the head.
    let on_head = Proposal {
        base: job.head,
        ..job
    };
    assert!(matches!(
        Named.evaluate(&on_head, &mut tree),
        Ok(Decision::Reject(_))
    ));
}

type Tree = BTree<MemoryBlockStore>;

/// A base whose record 1 is one full leaf and record 2 is five bytes.
fn base_tree() -> (Tree, Snapshot) {
    let mut tree = BTree::with_config(MemoryBlockStore::new(), BTreeConfig::new(8, 4)).unwrap();
    tree.write(rk(1), 0, b"log 0001").unwrap();
    tree.write(rk(2), 0, b"other").unwrap();
    let base = tree.flush().unwrap();
    (tree, base)
}

/// A version made from `from` by `edit`, with `changes` as its write set.
fn version(
    tree: &mut Tree,
    from: Snapshot,
    edit: impl FnOnce(&mut Tree),
    changes: &[(RecordKey, Change)],
) -> Snapshot {
    tree.reopen(from.root());
    edit(tree);
    write_write_set(tree, changes).unwrap();
    tree.flush().unwrap()
}

/// Runs the merge function as the worker does, with the tree reopened at the head.
fn merge(tree: &mut Tree, base: Snapshot, head: Snapshot, proposal: Snapshot) -> Decision {
    let job = Proposal {
        base: (1, base),
        head: (2, head),
        proposal,
        between: None,
    };
    tree.reopen(head.root());
    Named.evaluate(&job, tree).unwrap()
}

fn read(tree: &Tree, at: Snapshot, key: u128) -> Vec<u8> {
    let len = tree.record_len_at(at, rk(key)).unwrap();
    tree.read_at(at, rk(key), 0, len).unwrap()
}

fn write_set(tree: &Tree, at: Snapshot) -> Vec<(RecordKey, Change)> {
    let len = tree.record_len_at(at, WRITE_SET).unwrap();
    decode_write_set(&tree.read_at(at, WRITE_SET, 0, len).unwrap()).unwrap()
}

fn appended(key: u128, from: u64) -> (RecordKey, Change) {
    (rk(key), Appended { from })
}

/// An edit that appends `bytes` to record `key`.
fn add(key: u128, bytes: &'static [u8]) -> impl Fn(&mut Tree) {
    move |t: &mut Tree| t.append(rk(key), bytes).unwrap()
}

#[test]
fn two_appends_from_one_base_land_in_commit_order() {
    let (mut tree, base) = base_tree();
    let head = version(&mut tree, base, add(1, b" first"), &[appended(1, 8)]);
    let proposal = version(&mut tree, base, add(1, b" second"), &[appended(1, 8)]);
    assert_eq!(merge(&mut tree, base, head, proposal), Decision::Merge);
    let merged = tree.flush().unwrap();
    assert_eq!(read(&tree, merged, 1), b"log 0001 first second");
    assert_eq!(read(&tree, merged, 2), b"other");
    assert!(tree.same_prefix_at(head, merged, rk(1), 14).unwrap());
    // The merged write set says where the proposal's bytes landed.
    assert_eq!(write_set(&tree, merged), [appended(1, 14)]);
    // A third, from the same base, lands after both.
    let third = version(&mut tree, base, add(1, b" third"), &[appended(1, 8)]);
    assert_eq!(merge(&mut tree, base, merged, third), Decision::Merge);
    let merged = tree.flush().unwrap();
    assert_eq!(read(&tree, merged, 1), b"log 0001 first second third");
    assert_eq!(write_set(&tree, merged), [appended(1, 21)]);
}

#[test]
fn an_append_conflicts_with_a_head_that_replaced_or_cut_the_record() {
    let (mut tree, base) = base_tree();
    let proposal = version(&mut tree, base, add(1, b" mine"), &[appended(1, 8)]);
    let edits: [fn(&mut Tree); 4] = [
        |t| t.replace(rk(1), 0, 8, b"LOG 0001").unwrap(),
        |t| t.shift(rk(1), 8, -3).unwrap(),
        |t| t.replace(rk(1), 0, 8, b"").unwrap(),
        // Both changed an earlier byte and appended.
        |t| {
            t.replace(rk(1), 0, 1, b"L").unwrap();
            t.append(rk(1), b" theirs").unwrap();
        },
    ];
    for (i, edit) in edits.into_iter().enumerate() {
        let head = version(&mut tree, base, edit, &[(rk(1), Replaced)]);
        assert_eq!(
            merge(&mut tree, base, head, proposal),
            conflict(rk(1)),
            "edit {i}"
        );
    }
}

#[test]
fn a_declared_append_that_changed_earlier_bytes() {
    let (mut tree, base) = base_tree();
    let impure = version(
        &mut tree,
        base,
        |t| {
            t.replace(rk(1), 0, 1, b"L").unwrap();
            t.append(rk(1), b" mine").unwrap();
        },
        &[appended(1, 8)],
    );
    // A conflict when the head changed the record, so the earlier edit is not
    // dropped.
    let head = version(&mut tree, base, add(1, b" theirs"), &[appended(1, 8)]);
    assert_eq!(merge(&mut tree, base, head, impure), conflict(rk(1)));
    // Taken whole when the head did not.
    let head = version(&mut tree, base, add(2, b"!"), &[appended(2, 5)]);
    assert_eq!(merge(&mut tree, base, head, impure), Decision::Merge);
    let merged = tree.flush().unwrap();
    assert_eq!(read(&tree, merged, 1), b"Log 0001 mine");
    assert_eq!(read(&tree, merged, 2), b"other!");
    // No suffix was grafted, so the write set is the proposal's.
    assert!(tree.same_record_at(merged, impure, WRITE_SET).unwrap());
}

#[test]
fn two_clients_create_a_record_by_appending() {
    let (mut tree, base) = base_tree();
    let head = version(&mut tree, base, add(3, b"aaa"), &[appended(3, 0)]);
    let proposal = version(&mut tree, base, add(3, b"bbbb"), &[appended(3, 0)]);
    assert_eq!(merge(&mut tree, base, head, proposal), Decision::Merge);
    let merged = tree.flush().unwrap();
    assert_eq!(read(&tree, merged, 3), b"aaabbbb");
    assert_eq!(write_set(&tree, merged), [appended(3, 3)]);
}

#[test]
fn a_replaced_record_that_only_grew_at_the_end_conflicts() {
    let (mut tree, base) = base_tree();
    let grew = version(
        &mut tree,
        base,
        |t| t.write(rk(1), 8, b" mine").unwrap(),
        &[(rk(1), Replaced)],
    );
    let head = version(&mut tree, base, add(1, b" theirs"), &[appended(1, 8)]);
    assert_eq!(merge(&mut tree, base, head, grew), conflict(rk(1)));
    // When the head did not change it, it is taken whole as before.
    let head = version(&mut tree, base, add(2, b"!"), &[appended(2, 5)]);
    assert_eq!(merge(&mut tree, base, head, grew), Decision::Merge);
    let merged = tree.flush().unwrap();
    assert_eq!(read(&tree, merged, 1), b"log 0001 mine");
}

#[test]
fn an_append_declared_from_the_wrong_length_conflicts() {
    let (mut tree, base) = base_tree();
    let head = version(&mut tree, base, add(1, b" theirs"), &[appended(1, 8)]);
    for from in [0, 7, 9, 13] {
        let proposal = version(&mut tree, base, add(1, b" mine"), &[appended(1, from)]);
        assert_eq!(
            merge(&mut tree, base, head, proposal),
            conflict(rk(1)),
            "from {from}"
        );
    }
}

#[test]
fn appends_merge_alongside_records_taken_whole() {
    let (mut tree, base) = base_tree();
    let head = version(
        &mut tree,
        base,
        |t| {
            t.append(rk(1), b" theirs").unwrap();
            t.write(rk(4), 0, b"four").unwrap();
        },
        &[appended(1, 8), (rk(4), Replaced)],
    );
    let proposal = version(
        &mut tree,
        base,
        |t| {
            t.append(rk(1), b" mine").unwrap();
            t.append(rk(2), b"++").unwrap();
            t.write(rk(3), 0, b"three").unwrap();
        },
        &[appended(1, 8), appended(2, 5), (rk(3), Replaced)],
    );
    assert_eq!(merge(&mut tree, base, head, proposal), Decision::Merge);
    let merged = tree.flush().unwrap();
    assert_eq!(read(&tree, merged, 1), b"log 0001 theirs mine");
    assert_eq!(read(&tree, merged, 2), b"other++");
    assert_eq!(read(&tree, merged, 3), b"three");
    assert_eq!(read(&tree, merged, 4), b"four");
    // Each entry keeps its kind; only the grafted one moves.
    assert_eq!(
        write_set(&tree, merged),
        [appended(1, 15), appended(2, 5), (rk(3), Replaced)]
    );
}

/// A base whose record 1 is a full leaf and four small appended ones, 18 bytes.
fn fragmented_base() -> (Tree, Snapshot) {
    let (mut tree, _) = base_tree();
    for bytes in [b"ab".as_slice(), b"cde", b"f", b"ghij"] {
        tree.append(rk(1), bytes).unwrap();
        tree.flush().unwrap();
    }
    let base = tree.flush().unwrap();
    assert_eq!(read(&tree, base, 1), b"log 0001abcdefghij");
    (tree, base)
}

fn compact(key: u128) -> impl Fn(&mut Tree) {
    move |t: &mut Tree| assert!(t.compact(rk(key)).unwrap())
}

fn compacted(key: u128, upto: u64) -> (RecordKey, Change) {
    (rk(key), Compacted { upto })
}

#[test]
fn a_compaction_merges_with_appends_committed_meanwhile() {
    let (mut tree, base) = fragmented_base();
    let head = version(&mut tree, base, add(1, b" tail"), &[appended(1, 18)]);
    let proposal = version(&mut tree, base, compact(1), &[compacted(1, 18)]);
    assert_eq!(merge(&mut tree, base, head, proposal), Decision::Merge);
    let merged = tree.flush().unwrap();
    assert_eq!(read(&tree, merged, 1), b"log 0001abcdefghij tail");
    // The compacted bytes come first, as the proposal stored them, then the
    // head's appended ones.
    assert!(tree.same_prefix_at(proposal, merged, rk(1), 18).unwrap());
    // A suffix was grafted, so the write set is written again, its `upto` kept.
    assert_eq!(write_set(&tree, merged), [compacted(1, 18)]);

    // When the head did not change the record, the proposal's is taken whole.
    let other = version(&mut tree, base, add(2, b"!"), &[appended(2, 5)]);
    assert_eq!(merge(&mut tree, base, other, proposal), Decision::Merge);
    let merged = tree.flush().unwrap();
    assert!(tree.same_record_at(proposal, merged, rk(1)).unwrap());
    assert!(tree.same_record_at(merged, proposal, WRITE_SET).unwrap());
}

#[test]
fn an_append_built_on_a_base_from_before_a_compaction_conflicts() {
    let (mut tree, base) = fragmented_base();
    let head = version(&mut tree, base, compact(1), &[compacted(1, 18)]);
    let proposal = version(&mut tree, base, add(1, b" tail"), &[appended(1, 18)]);
    assert_eq!(merge(&mut tree, base, head, proposal), conflict(rk(1)));
}

#[test]
fn a_compaction_declared_wrongly_conflicts() {
    let (mut tree, base) = fragmented_base();
    let head = version(&mut tree, base, add(1, b" tail"), &[appended(1, 18)]);
    // A wrong length.
    for upto in [0, 17, 19] {
        let proposal = version(&mut tree, base, compact(1), &[compacted(1, upto)]);
        assert_eq!(
            merge(&mut tree, base, head, proposal),
            conflict(rk(1)),
            "upto {upto}"
        );
    }
    // A record whose length the transaction changed.
    let grew = version(
        &mut tree,
        base,
        |t| {
            t.append(rk(1), b"!").unwrap();
            t.compact(rk(1)).unwrap();
        },
        &[compacted(1, 18)],
    );
    assert_eq!(merge(&mut tree, base, head, grew), conflict(rk(1)));
    // A head that changed the compacted bytes.
    let replaced_head = version(
        &mut tree,
        base,
        |t| t.replace(rk(1), 0, 1, b"L").unwrap(),
        &[(rk(1), Replaced)],
    );
    let proposal = version(&mut tree, base, compact(1), &[compacted(1, 18)]);
    assert_eq!(
        merge(&mut tree, base, replaced_head, proposal),
        conflict(rk(1))
    );
}

#[test]
fn a_write_set_that_does_not_decode_is_a_conflict_with_no_detail() {
    let (mut tree, base) = base_tree();
    let head = version(&mut tree, base, add(2, b"!"), &[appended(2, 5)]);
    tree.reopen(base.root());
    tree.write(rk(1), 8, b"x").unwrap();
    tree.write(WRITE_SET, 0, &1u128.to_le_bytes()).unwrap();
    let proposal = tree.flush().unwrap();
    assert_eq!(
        merge(&mut tree, base, head, proposal),
        Decision::Reject(CommitRejection::Conflict(Vec::new()))
    );
}

#[test]
fn an_unknown_type_gets_head_only() {
    let registry = crate::model::registry::<MemoryBlockStore>();
    let (mut tree, job) = three_trees(2);
    let mut unknown = registry.factory("no-such-type")();
    assert_eq!(
        unknown.evaluate(&job, &mut tree),
        Ok(Decision::Reject(CommitRejection::Stale))
    );
    let mut records = registry.factory(crate::model::named::KIND)();
    assert_eq!(records.evaluate(&job, &mut tree), Ok(Decision::Merge));
}

/// `check` reads and changes nothing; `apply` makes the grafts and gives the changes
/// as they landed.
#[test]
fn check_changes_nothing_and_apply_says_where_appends_landed() {
    use crate::model::{Landed, Merge, Stop};
    let (mut tree, base) = base_tree();
    let head = version(&mut tree, base, add(1, b" first"), &[appended(1, 8)]);
    let proposal = version(&mut tree, base, add(1, b" second"), &[appended(1, 8)]);
    tree.reopen(head.root());
    let job = Proposal {
        base: (1, base),
        head: (2, head),
        proposal,
        between: None,
    };
    let mut merge = Merge::new(&job, &mut tree);
    let changes = [appended(1, 8), (rk(2), Replaced)];
    let steps = merge.check(&changes).unwrap();
    assert!(!merge.tree().has_pending());
    assert_eq!(
        merge.check(&[(rk(1), Replaced)]),
        Err(Stop::conflict(rk(1)))
    );
    assert!(!merge.tree().has_pending());
    assert!(merge.unchanged(rk(2)).unwrap());
    assert!(!merge.unchanged(rk(1)).unwrap());
    assert_eq!(
        merge.apply(&changes, &steps).unwrap(),
        Landed {
            changes: vec![appended(1, 14), (rk(2), Replaced)],
            grafted: true,
        }
    );
}

/// A compaction declared from fewer bytes than the base had is the record's conflict:
/// a proposal that cut the record and declared it compacted would otherwise take the
/// cut record and graft the head's bytes from the cut on, which would bring back the
/// bytes it cut.
#[test]
fn a_compaction_declared_shorter_than_the_base_conflicts() {
    let (mut tree, base) = fragmented_base();
    let head = version(&mut tree, base, add(1, b" tail"), &[appended(1, 18)]);
    let cut = |t: &mut Tree| t.replace(rk(1), 8, 10, &[]).unwrap();
    let proposal = version(&mut tree, base, cut, &[compacted(1, 8)]);
    assert_eq!(read(&tree, proposal, 1), b"log 0001");
    assert_eq!(merge(&mut tree, base, head, proposal), conflict(rk(1)));
}

/// What a merge reads and takes of a range: whether the head left it alone, and the
/// proposal's records in place of the base's, those added and removed among them.
#[test]
fn a_range_the_head_left_alone_is_taken_from_the_proposal() {
    let mut tree = BTree::with_config(MemoryBlockStore::new(), BTreeConfig::new(8, 4)).unwrap();
    for key in (0..40).filter(|k| *k != 20) {
        tree.write(rk(key), 0, &[key as u8; 12]).unwrap();
    }
    let base = tree.flush().unwrap();
    // The head changes 5, removes 30 and adds 50.
    tree.replace(rk(5), 0, 2, b"head").unwrap();
    tree.replace(rk(30), 0, 12, &[]).unwrap();
    tree.write(rk(50), 0, b"head").unwrap();
    let head = tree.flush().unwrap();
    tree.reopen(base.root());
    // The proposal changes 5 and 12, removes 15 and adds 20, and 100, outside the range.
    for key in [5, 12] {
        tree.replace(rk(key), 3, 2, b"proposal").unwrap();
    }
    tree.replace(rk(15), 0, 12, &[]).unwrap();
    for key in [20, 100] {
        tree.write(rk(key), 0, b"proposal").unwrap();
    }
    let proposal = tree.flush().unwrap();
    tree.reopen(head.root());
    let job = Proposal {
        base: (1, base),
        head: (2, head),
        proposal,
        between: None,
    };
    let mut merge = Merge::new(&job, &mut tree);
    for (from, to, unchanged) in [
        (0, 100, false),
        (0, 5, false),
        (5, 5, false),
        (6, 29, true),
        (29, 30, false),
        (31, 49, true),
        (31, 50, false),
        (51, u128::MAX, true),
    ] {
        let range = rk(from)..=rk(to);
        assert_eq!(
            merge.unchanged_range(range).unwrap(),
            unchanged,
            "{from} to {to}"
        );
    }
    merge.take_range(rk(6)..=rk(29)).unwrap();
    // The merged tree is the head but in the range, through the shared interface.
    let mut record = merge.record_from(rk(0)).unwrap().unwrap();
    let mut merged = vec![record.key().as_u128()];
    while record.next_record().unwrap() {
        merged.push(record.key().as_u128());
    }
    let want: Vec<u128> = (0..40)
        .chain([50])
        .filter(|k| ![15, 30].contains(k))
        .collect();
    assert_eq!(merged, want);
    let at = |at: &At<'_, _>, key| at.record_from(rk(key)).unwrap().map(|r| r.key());
    assert_eq!(at(&merge.base(), 15), Some(rk(15)));
    assert_eq!(at(&merge.proposal(), 15), Some(rk(16)));
    assert_eq!(at(&merge.head(), 40), Some(rk(50)));
    assert_eq!(at(&merge.head(), 51), None);
    let merged = tree.flush().unwrap();
    for key in 0..=100 {
        let of = if (6..=29).contains(&key) {
            proposal
        } else {
            head
        };
        assert!(
            tree.same_record_at(merged, of, rk(key)).unwrap(),
            "record {key}"
        );
    }
}
