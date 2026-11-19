//! Merge functions: the code that approves, merges or rejects a proposal. Each
//! partition's type selects one.
//!
//! A function works from three trees: the base the client built on, the head and the
//! proposal. It never reads the entries between the base and the head, so its cost
//! does not depend on how many there are.

use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::sync::Arc;

use crate::block_store::BlockStore;
use crate::btree::{BTree, BTreeError, RecordKey, Snapshot};
use crate::wire::CommitRejection;

/// The record keys reserved for the system in every partition: the top 65,536, whose
/// upper 112 bits are all ones. Application data never uses one.
pub const SYSTEM_KEYS: RangeInclusive<u128> = (u128::MAX - 0xFFFF)..=u128::MAX;

/// Where a client of a merging type writes what its commit changed: the last system
/// key. Each commit overwrites it.
pub const WRITE_SET: RecordKey = RecordKey::from_u128(u128::MAX);

/// Whether `key` is one of the [`SYSTEM_KEYS`].
pub fn is_system_key(key: RecordKey) -> bool {
    SYSTEM_KEYS.contains(&key.as_u128())
}

/// One job: a proposal and the two trees it is judged against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Proposal {
    /// The entry the client built on: its index and its tree.
    pub base: (u64, Snapshot),
    /// The head: the last committed entry.
    pub head: (u64, Snapshot),
    /// The root the client asks to have added.
    pub proposal: Snapshot,
}

impl Proposal {
    /// Whether the base is the head: whether they have the same root. A no-op entry
    /// repeats the root before it, so a base just under one is still the head.
    pub fn base_is_head(&self) -> bool {
        self.base.1 == self.head.1
    }
}

/// A merge function's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Take the proposal's root as it is. Legal only when the base is the head:
    /// otherwise it would drop everything committed since the base, and the worker
    /// turns it into a failure.
    Accept,
    /// Take the tree the function has built on the head.
    Merge,
    Reject(CommitRejection),
}

/// The code a partition's type runs on every commit, on the primary's worker.
pub trait MergeFunction<S: BlockStore>: Send {
    /// `tree` is open at the head. The function reads any of the three snapshots
    /// through it with the `_at` calls, and edits it to build a merged tree.
    fn evaluate(&mut self, job: &Proposal, tree: &mut BTree<S>) -> Result<Decision, BTreeError>;
}

/// The default function: accepts a proposal built on the head, and rejects every
/// other as [`CommitRejection::Stale`]. It never merges, so it is safe for any type.
#[derive(Debug, Clone, Copy, Default)]
pub struct HeadOnly;

impl<S: BlockStore> MergeFunction<S> for HeadOnly {
    fn evaluate(&mut self, job: &Proposal, _tree: &mut BTree<S>) -> Result<Decision, BTreeError> {
        Ok(if job.base_is_head() {
            Decision::Accept
        } else {
            Decision::Reject(CommitRejection::Stale)
        })
    }
}

/// The type string of [`Records`].
pub const RECORDS: &str = "records";

/// A merging type that works on records.
///
/// Its write set, at [`WRITE_SET`], says what the commit did to each record it
/// changed, as [`encode_write_set`] makes it: [`Change::Replaced`] for any change,
/// [`Change::Appended`] for bytes added at the end by explicit appends, and
/// [`Change::Compacted`] for a record written again with the same bytes. A proposal
/// built on the head is accepted. Otherwise each record it names is checked against
/// the base and the head before anything changes:
///
/// - a record the head did not change (the same leaves and holes in the base and the
///   head) is taken whole from the proposal, whatever its kind;
/// - an appended record the head changed is merged if the head kept the base's first
///   `from` bytes as they were, and so did the proposal: the proposal's bytes from
///   `from` on are grafted after the head's, so appends land in commit order;
/// - a compacted record the head changed is merged if it was `upto` bytes long in the
///   base and the proposal, and the head kept those bytes as they were: the
///   proposal's record is taken, then the head's bytes from `upto` on are grafted
///   after it, so appends committed while the compaction ran follow it. The merge
///   trusts that the compaction kept the bytes, as it trusts every declaration;
/// - anything else is a [`Conflict`](CommitRejection::Conflict) whose detail is the
///   record's key, 16 bytes little-endian.
///
/// The write set is cloned from the proposal too, unless a suffix was grafted: then it
/// is written again with each grafted append's `from` set to where its bytes landed,
/// the record's length in the head, and each compaction's `upto` as it was. So every
/// entry's write set describes the difference from the entry before it.
///
/// A list that names a system key is a conflict with that key as the detail, and one
/// that does not decode is a conflict with no detail.
#[derive(Debug, Clone, Copy, Default)]
pub struct Records;

/// What the merge does with one record of a proposal.
#[derive(Debug, Clone, Copy)]
enum Step {
    /// Clone the record from the proposal: the head did not change it.
    Whole,
    /// Graft the proposal's record from `from` on after the head's, which is `landed`
    /// bytes long.
    Suffix { from: u64, landed: u64 },
    /// Take the proposal's compacted first `upto` bytes, then graft the head's record
    /// from `upto` on after them.
    Compacted { upto: u64 },
}

impl<S: BlockStore> MergeFunction<S> for Records {
    fn evaluate(&mut self, job: &Proposal, tree: &mut BTree<S>) -> Result<Decision, BTreeError> {
        let len = tree.record_len_at(job.proposal, WRITE_SET)?;
        let bytes = tree.read_at(job.proposal, WRITE_SET, 0, len)?;
        let Some(changes) = decode_write_set(&bytes) else {
            return Ok(Decision::Reject(CommitRejection::Conflict(Vec::new())));
        };
        if let Some(&(key, _)) = changes.iter().find(|(k, _)| is_system_key(*k)) {
            return Ok(conflict(key));
        }
        if job.base_is_head() {
            return Ok(Decision::Accept);
        }
        let (base, head, proposal) = (job.base.1, job.head.1, job.proposal);
        // Every record is checked before anything changes.
        let mut steps = Vec::with_capacity(changes.len());
        for &(key, change) in &changes {
            let step = if tree.same_record_at(base, head, key)? {
                Step::Whole
            } else {
                match change {
                    Change::Appended { from }
                        if tree.record_len_at(base, key)? == from
                            && (head_check_broken()
                                || tree.same_prefix_at(base, head, key, from)?)
                            && tree.same_prefix_at(base, proposal, key, from)? =>
                    {
                        Step::Suffix {
                            from,
                            landed: tree.record_len_at(head, key)?,
                        }
                    }
                    Change::Compacted { upto }
                        if tree.record_len_at(base, key)? == upto
                            && tree.record_len_at(proposal, key)? == upto
                            && tree.same_prefix_at(base, head, key, upto)? =>
                    {
                        Step::Compacted { upto }
                    }
                    _ => return Ok(conflict(key)),
                }
            };
            steps.push(step);
        }
        let mut grafted = false;
        for (&(key, _), step) in changes.iter().zip(&steps) {
            match *step {
                Step::Whole => tree.clone_record(proposal, key)?,
                // Both trees keep the base's entries up to `from`, so it falls between
                // two entries or inside a hole. A leaf there would mean a broken tree,
                // and the same answer every time: a conflict, not an error, which the
                // client would only send again.
                Step::Suffix { from, .. } => {
                    if !tree.clone_suffix(proposal, key, from)? {
                        return Ok(conflict(key));
                    }
                    grafted = true;
                }
                // The head's first `upto` bytes are the base's whole record, as the
                // same entries, so its suffix starts between two entries too.
                Step::Compacted { upto } => {
                    tree.clone_record(proposal, key)?;
                    if !tree.clone_suffix(head, key, upto)? {
                        return Ok(conflict(key));
                    }
                    grafted = true;
                }
            }
        }
        if grafted {
            let merged: Vec<(RecordKey, Change)> = changes
                .iter()
                .zip(&steps)
                .map(|(&(key, change), step)| match *step {
                    Step::Suffix { landed, .. } => (key, Change::Appended { from: landed }),
                    Step::Whole | Step::Compacted { .. } => (key, change),
                })
                .collect();
            write_write_set(tree, &merged)?;
        } else {
            tree.clone_record(proposal, WRITE_SET)?;
        }
        Ok(Decision::Merge)
    }
}

/// Whether a test has switched off the check that the head kept the base's first
/// bytes of an appended record (`DB_BREAK_APPEND_HEAD_CHECK`), to see that the model
/// test notices. Never outside the tests.
fn head_check_broken() -> bool {
    #[cfg(test)]
    return crate::test_support::switches::break_append_head_check();
    #[cfg(not(test))]
    false
}

fn conflict(key: RecordKey) -> Decision {
    Decision::Reject(CommitRejection::Conflict(
        key.as_u128().to_le_bytes().to_vec(),
    ))
}

/// What a commit did to one record, as a [`Records`] write set declares it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// Any change: the record may differ from the base in any way.
    Replaced,
    /// Only bytes added at the record's end, by explicit appends. `from` is the
    /// record's length in the base, and its first `from` bytes are stored as the same
    /// leaves and holes as there. In the write set of a merged entry, `from` is where
    /// the bytes landed: the record's length in the entry before.
    Appended { from: u64 },
    /// Written again with the same bytes, packed into full leaves, by a compaction.
    /// `upto` is the record's length in the base, which the compaction kept.
    Compacted { upto: u64 },
}

impl Change {
    /// The kind byte and the value of an encoded entry.
    fn encoded(self) -> (u8, u64) {
        match self {
            Change::Replaced => (0, 0),
            Change::Appended { from } => (1, from),
            Change::Compacted { upto } => (2, upto),
        }
    }

    fn decoded(kind: u8, value: u64) -> Option<Self> {
        match kind {
            0 if value == 0 => Some(Change::Replaced),
            1 => Some(Change::Appended { from: value }),
            2 => Some(Change::Compacted { upto: value }),
            _ => None,
        }
    }
}

/// Bytes in one entry of a [`Records`] write set.
pub const WRITE_SET_ENTRY_BYTES: usize = 25;

/// The write set of [`Records`]: one entry for each record, sorted by key,
/// `[key u128][kind u8][value u64]` little-endian, 25 bytes. Kind 0 is
/// [`Change::Replaced`] with a value of 0, kind 1 [`Change::Appended`] with `from`,
/// and kind 2 [`Change::Compacted`] with `upto`. A key given twice is written once:
/// as given if both are the same, and as `Replaced` if they differ, which merges only
/// when the head did not change the record.
pub fn encode_write_set(changes: &[(RecordKey, Change)]) -> Vec<u8> {
    let mut sorted = changes.to_vec();
    sorted.sort_by_key(|&(key, _)| key);
    let mut entries: Vec<(RecordKey, Change)> = Vec::with_capacity(sorted.len());
    for (key, change) in sorted {
        match entries.last_mut() {
            Some((last, kept)) if *last == key => {
                if *kept != change {
                    *kept = Change::Replaced;
                }
            }
            _ => entries.push((key, change)),
        }
    }
    let mut out = Vec::with_capacity(entries.len() * WRITE_SET_ENTRY_BYTES);
    for (key, change) in entries {
        let (kind, value) = change.encoded();
        out.extend_from_slice(&key.as_u128().to_le_bytes());
        out.push(kind);
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

/// Decodes a [`Records`] write set. `None` unless it is whole entries with keys in
/// rising order, each of a known kind, and a value of 0 for kind 0.
pub fn decode_write_set(bytes: &[u8]) -> Option<Vec<(RecordKey, Change)>> {
    let (chunks, rest) = bytes.as_chunks::<WRITE_SET_ENTRY_BYTES>();
    if !rest.is_empty() {
        return None;
    }
    let entries = chunks
        .iter()
        .map(|c| {
            let key = RecordKey::from_u128(u128::from_le_bytes(c[..16].try_into().unwrap()));
            let value = u64::from_le_bytes(c[17..].try_into().unwrap());
            Some((key, Change::decoded(c[16], value)?))
        })
        .collect::<Option<Vec<_>>>()?;
    entries
        .windows(2)
        .all(|w| w[0].0 < w[1].0)
        .then_some(entries)
}

/// Writes the write set of a [`Records`] commit into `tree`, replacing the one there.
pub fn write_write_set<S: BlockStore>(
    tree: &mut BTree<S>,
    changes: &[(RecordKey, Change)],
) -> Result<(), BTreeError> {
    let len = tree.record_len(WRITE_SET)?;
    tree.replace(WRITE_SET, 0, len, &encode_write_set(changes))
}

/// Makes a merge function for a partition.
pub type Factory<S> = Arc<dyn Fn() -> Box<dyn MergeFunction<S>> + Send + Sync>;

/// The merge functions a partition server knows, by type. A type it has no function
/// for gets [`HeadOnly`].
pub struct Registry<S: BlockStore> {
    factories: BTreeMap<String, Factory<S>>,
}

impl<S: BlockStore + 'static> Registry<S> {
    /// A registry with [`Records`] as `records`.
    pub fn new() -> Self {
        let mut registry = Self::empty();
        registry.register(RECORDS, || Box::new(Records));
        registry
    }

    /// A registry with no types: every partition gets [`HeadOnly`].
    pub fn empty() -> Self {
        Self {
            factories: BTreeMap::new(),
        }
    }

    /// Sets the function for `kind`.
    pub fn register(
        &mut self,
        kind: &str,
        factory: impl Fn() -> Box<dyn MergeFunction<S>> + Send + Sync + 'static,
    ) {
        self.factories.insert(kind.to_string(), Arc::new(factory));
    }

    /// The factory for `kind`.
    pub fn factory(&self, kind: &str) -> Factory<S> {
        self.factories
            .get(kind)
            .cloned()
            .unwrap_or_else(|| Arc::new(|| Box::new(HeadOnly)))
    }
}

impl<S: BlockStore> Clone for Registry<S> {
    fn clone(&self) -> Self {
        Self {
            factories: self.factories.clone(),
        }
    }
}

impl<S: BlockStore + 'static> Default for Registry<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: BlockStore> std::fmt::Debug for Registry<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registry")
            .field("kinds", &self.factories.keys().collect::<Vec<_>>())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block_store::MemoryBlockStore;
    use crate::btree::BTreeConfig;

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
        };
        (tree, job)
    }

    #[test]
    fn head_only_accepts_only_a_proposal_built_on_the_head() {
        let (mut tree, job) = three_trees(2);
        assert_eq!(
            HeadOnly.evaluate(&job, &mut tree),
            Ok(Decision::Reject(CommitRejection::Stale))
        );
        let on_head = Proposal {
            base: job.head,
            ..job
        };
        assert_eq!(HeadOnly.evaluate(&on_head, &mut tree), Ok(Decision::Accept));
    }

    #[test]
    fn records_merges_a_change_to_another_record() {
        let (mut tree, job) = three_trees(2);
        assert_eq!(Records.evaluate(&job, &mut tree), Ok(Decision::Merge));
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
        assert_eq!(
            Records.evaluate(&job, &mut tree),
            Ok(Decision::Reject(want))
        );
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
        assert_eq!(
            Records.evaluate(&job, &mut tree),
            Ok(Decision::Reject(want))
        );
        // Even when built on the head.
        let on_head = Proposal {
            base: job.head,
            ..job
        };
        assert!(matches!(
            Records.evaluate(&on_head, &mut tree),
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

    /// Runs `Records` as the worker does, with the tree reopened at the head.
    fn merge(tree: &mut Tree, base: Snapshot, head: Snapshot, proposal: Snapshot) -> Decision {
        let job = Proposal {
            base: (1, base),
            head: (2, head),
            proposal,
        };
        tree.reopen(head.root());
        Records.evaluate(&job, tree).unwrap()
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
        let registry: Registry<MemoryBlockStore> = Registry::new();
        let (mut tree, job) = three_trees(2);
        let mut unknown = registry.factory("no-such-type")();
        assert_eq!(
            unknown.evaluate(&job, &mut tree),
            Ok(Decision::Reject(CommitRejection::Stale))
        );
        let mut records = registry.factory(RECORDS)();
        assert_eq!(records.evaluate(&job, &mut tree), Ok(Decision::Merge));
    }
}
