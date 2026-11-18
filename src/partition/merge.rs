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

/// A merging type that works on whole records.
///
/// Its write set, at [`WRITE_SET`], is the sorted list of the record keys the commit
/// wrote, replaced or removed, as [`encode_write_set`] makes it. A proposal built on
/// the head is accepted. Otherwise, if any record it names differs between the base
/// and the head, someone else changed it, and the commit is rejected as a
/// [`Conflict`](CommitRejection::Conflict) whose detail is the first such key, 16
/// bytes little-endian. If none does, each record it names, and the write set, is
/// cloned from the proposal onto the head.
///
/// A list that names a system key is a conflict with that key as the detail, and one
/// that does not decode is a conflict with no detail.
#[derive(Debug, Clone, Copy, Default)]
pub struct Records;

impl<S: BlockStore> MergeFunction<S> for Records {
    fn evaluate(&mut self, job: &Proposal, tree: &mut BTree<S>) -> Result<Decision, BTreeError> {
        let len = tree.record_len_at(job.proposal, WRITE_SET)?;
        let bytes = tree.read_at(job.proposal, WRITE_SET, 0, len)?;
        let Some(keys) = decode_write_set(&bytes) else {
            return Ok(Decision::Reject(CommitRejection::Conflict(Vec::new())));
        };
        if let Some(key) = keys.iter().find(|k| is_system_key(**k)) {
            return Ok(conflict(*key));
        }
        if job.base_is_head() {
            return Ok(Decision::Accept);
        }
        let base = job.base.1;
        let head = job.head.1;
        for &key in &keys {
            if !tree.same_record_at(base, head, key)? {
                return Ok(conflict(key));
            }
        }
        for &key in keys.iter().chain([&WRITE_SET]) {
            tree.clone_record(job.proposal, key)?;
        }
        Ok(Decision::Merge)
    }
}

fn conflict(key: RecordKey) -> Decision {
    Decision::Reject(CommitRejection::Conflict(
        key.as_u128().to_le_bytes().to_vec(),
    ))
}

/// The write set of [`Records`]: the keys sorted, without repeats, 16 bytes each,
/// little-endian.
pub fn encode_write_set(keys: &[RecordKey]) -> Vec<u8> {
    let mut keys = keys.to_vec();
    keys.sort_unstable();
    keys.dedup();
    keys.iter()
        .flat_map(|k| k.as_u128().to_le_bytes())
        .collect()
}

/// Decodes a [`Records`] write set. `None` unless it is whole keys in rising order.
pub fn decode_write_set(bytes: &[u8]) -> Option<Vec<RecordKey>> {
    let (chunks, rest) = bytes.as_chunks::<16>();
    if !rest.is_empty() {
        return None;
    }
    let keys: Vec<RecordKey> = chunks
        .iter()
        .map(|c| RecordKey::from_u128(u128::from_le_bytes(*c)))
        .collect();
    keys.windows(2).all(|w| w[0] < w[1]).then_some(keys)
}

/// Writes the write set of a [`Records`] commit into `tree`, replacing the one there.
pub fn write_write_set<S: BlockStore>(
    tree: &mut BTree<S>,
    keys: &[RecordKey],
) -> Result<(), BTreeError> {
    let len = tree.record_len(WRITE_SET)?;
    tree.replace(WRITE_SET, 0, len, &encode_write_set(keys))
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

    #[test]
    fn write_sets_round_trip_sorted_and_reject_damage() {
        let bytes = encode_write_set(&[rk(9), rk(1), rk(9), rk(u128::MAX - 70_000)]);
        assert_eq!(bytes.len(), 48);
        assert_eq!(
            decode_write_set(&bytes),
            Some(vec![rk(1), rk(9), rk(u128::MAX - 70_000)])
        );
        assert_eq!(decode_write_set(&[]), Some(Vec::new()));
        assert_eq!(decode_write_set(&bytes[..47]), None);
        let mut unsorted = bytes[16..32].to_vec();
        unsorted.extend_from_slice(&bytes[..16]);
        assert_eq!(decode_write_set(&unsorted), None);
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
        write_write_set(&mut tree, &[rk(changed)]).unwrap();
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
        write_write_set(&mut tree, &[rk(2), system]).unwrap();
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
