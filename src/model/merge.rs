//! The merge side of the shared interface: [`Merge`], the tree a merge function builds,
//! and [`At`], one stored version of it; the record-level merge ([`Merge::check`] and
//! [`Merge::apply`]); and [`Stop`], which turns what model code returns into a merge
//! function's answer.

use std::fmt;
use std::io;
use std::ops::{RangeBounds, RangeInclusive};

use crate::block_store::BlockStore;
use crate::btree::{self, BTree, BTreeError, RecordKey};
use crate::collections;
use crate::engine::{Edit, Error, Keys, Record, Snapshot};
use crate::partition::merge::{Decision, Proposal};
use crate::wire::CommitRejection;
use crate::wire::partition::MAX_DETAIL;

/// What a commit did to one record, as a write set declares it
/// ([`encode_write_set`](super::encode_write_set)).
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

/// What [`Merge::apply`] does with one record, as [`Merge::check`] or
/// [`Merge::check_one`] decided it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step(StepKind);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepKind {
    /// Clone the record from the proposal: the head did not change it.
    Whole,
    /// Graft the proposal's record from `from` on after the head's, which is `landed`
    /// bytes long.
    Suffix { from: u64, landed: u64 },
    /// Take the proposal's compacted first `upto` bytes, then graft the head's record
    /// from `upto` on after them.
    Compacted { upto: u64 },
}

/// What [`Merge::apply`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landed {
    /// The changes as they landed: each grafted append's `from` set to the record's
    /// length in the head, where its bytes landed, and the rest as given. So a write
    /// set of these describes the merged entry's difference from the head.
    pub changes: Vec<(RecordKey, Change)>,
    /// Whether any record was grafted, an append's or a compaction's. If none was, the
    /// proposal's write set is right for the merged entry as it is.
    pub grafted: bool,
}

/// Why model code stopped a merge, joining the shared interface's errors and the
/// model's own refusals into what a merge function returns
/// ([`into_decision`](Self::into_decision)).
///
/// Only a block store failure is a failure, which another try may not meet. Anything
/// that would give the same answer every time is a violation, which rejects the
/// commit: a failure is answered `Unavailable` and sent again until `commit_timeout`,
/// so the commit would end in doubt although it can never be added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// The block store failed.
    Failed(BTreeError),
    /// The commit cannot be added: a constraint does not hold on the head, a record
    /// conflicts, or the proposal's metadata does not decode. The detail is the
    /// model's to encode, at most [`MAX_DETAIL`] bytes.
    Violation(Vec<u8>),
}

impl Stop {
    /// A record's conflict, with the detail every record-level merge gives: the
    /// record's key, 16 bytes little-endian.
    pub fn conflict(key: RecordKey) -> Self {
        Stop::Violation(key.as_u128().to_le_bytes().to_vec())
    }

    /// What a merge function returns for `result`: a decision as it is, a violation as
    /// a [`Conflict`](CommitRejection::Conflict) with its detail, and a failure as the
    /// error. A detail over [`MAX_DETAIL`] would not decode, and the worker would seem
    /// silent, so it becomes a violation with no detail, and a debug assertion fails.
    pub fn into_decision(result: Result<Decision, Stop>) -> Result<Decision, BTreeError> {
        match result {
            Ok(decision) => Ok(decision),
            Err(Stop::Failed(err)) => Err(err),
            Err(Stop::Violation(detail)) => {
                debug_assert!(
                    detail.len() <= MAX_DETAIL,
                    "a violation's detail of {} bytes",
                    detail.len()
                );
                let detail = if detail.len() > MAX_DETAIL {
                    Vec::new()
                } else {
                    detail
                };
                Ok(Decision::Reject(CommitRejection::Conflict(detail)))
            }
        }
    }
}

/// A block store failure is a failure; every other tree error is a violation with no
/// detail, since a replayed edit that is out of bounds on the head is out of bounds
/// every time.
impl From<BTreeError> for Stop {
    fn from(err: BTreeError) -> Self {
        match err {
            BTreeError::Store(_) => Stop::Failed(err),
            _ => Stop::Violation(Vec::new()),
        }
    }
}

/// Judged by the tree error inside it; any other error of the shared interface is a
/// violation with no detail.
impl From<Error> for Stop {
    fn from(err: Error) -> Self {
        match err {
            Error::Tree(err) => err.into(),
            _ => Stop::Violation(Vec::new()),
        }
    }
}

/// Through [`Error`], which gives back one that a record handle wrapped.
impl From<io::Error> for Stop {
    fn from(err: io::Error) -> Self {
        Error::from(err).into()
    }
}

/// A collection's error is a violation with no detail, since a record that is
/// malformed on the head is malformed every time, unless it holds an error of the
/// shared interface, which is judged as one.
impl From<collections::Error> for Stop {
    fn from(err: collections::Error) -> Self {
        match err {
            collections::Error::Engine(err) => err.into(),
            _ => Stop::Violation(Vec::new()),
        }
    }
}

/// The tree a merge function is given, wrapped for model code: it opens at the head,
/// and its edits build the merged tree.
///
/// A merge function makes one at the start of
/// [`evaluate`](crate::partition::merge::MergeFunction::evaluate):
///
/// ```
/// use magoidb::block_store::BlockStore;
/// use magoidb::btree::{BTree, BTreeError};
/// use magoidb::partition::merge::{Decision, MergeFunction, Proposal};
///
/// struct Mine;
///
/// impl<S: BlockStore> MergeFunction<S> for Mine {
///     fn evaluate(&mut self, job: &Proposal, tree: &mut BTree<S>) -> Result<Decision, BTreeError> {
///         let _merge = magoidb::model::Merge::new(job, tree);
///         // Reads through merge.base(), merge.head() and merge.proposal(), edits
///         // through merge itself.
///         Ok(Decision::Merge)
///     }
/// }
/// ```
///
/// [`base`](Self::base), [`head`](Self::head) and [`proposal`](Self::proposal) each
/// borrow the `Merge`, so a merge reads, lets go of what it read from, and then edits.
/// Reads return owned bytes, so nothing a model needs is lost by this.
///
/// As a [`Snapshot`], it reads the merged tree so far: the head, with the edits made
/// through it. As an [`Edit`], it takes any key: the rules of a model's keys are the
/// model's, and a merge writes its own metadata.
///
/// The worker's rules stand: a merged tree is flushed before the worker answers, and
/// after any answer the tree's pending changes are discarded, so a merge that stops
/// part way leaves nothing to clean up.
pub struct Merge<'a, S: BlockStore> {
    tree: &'a mut BTree<S>,
    job: Proposal,
}

impl<'a, S: BlockStore> Merge<'a, S> {
    /// Wraps what a merge function is given: the job, and `tree`, open at the head.
    pub fn new(job: &Proposal, tree: &'a mut BTree<S>) -> Self {
        Self {
            tree,
            job: job.clone(),
        }
    }

    /// The job: the base, the head and the proposal.
    pub fn job(&self) -> &Proposal {
        &self.job
    }

    /// The entry the client built on.
    pub fn base(&self) -> At<'_, S> {
        self.at(self.job.base.1)
    }

    /// The last committed entry, as it was before this merge's edits.
    pub fn head(&self) -> At<'_, S> {
        self.at(self.job.head.1)
    }

    /// The tree the client asks to have added.
    pub fn proposal(&self) -> At<'_, S> {
        self.at(self.job.proposal)
    }

    /// Each entry after the base, oldest first, the head last: the entries between,
    /// whose roots the job carries, leaving out any whose root is the one before it,
    /// and the head unless its root is the last one's. `None` when the partition server
    /// sent no roots, for there were more than it sends. Reading them is a merge
    /// function's choice (`docs/schema-change-plan.md`, section 9): most never do.
    pub fn between(&self) -> Option<Vec<At<'_, S>>> {
        let between = self.job.between.as_ref()?;
        let mut last = self.job.base.1;
        let mut out = Vec::with_capacity(between.len() + 1);
        for &at in between.iter().chain([&self.job.head.1]) {
            if at != last {
                out.push(self.at(at));
                last = at;
            }
        }
        Some(out)
    }

    /// The tree itself, for a call the library does not wrap.
    pub fn tree(&mut self) -> &mut BTree<S> {
        self.tree
    }

    /// Whether the head left record `key` as it was in the base: the same leaves and
    /// holes. True means the bytes are the same; false that they may differ.
    pub fn unchanged(&self, key: RecordKey) -> Result<bool, Error> {
        self.base().same_record(&self.head(), key)
    }

    /// Whether the head left every record of `range` as it was in the base
    /// ([`BTree::changed_records_at`]). True means that the two hold the same records there,
    /// with the same bytes; false that they may not. It reads branches only, and passes
    /// over what the two versions share.
    pub fn unchanged_range(&self, range: RangeInclusive<RecordKey>) -> Result<bool, Error> {
        let (base, head) = (self.job.base.1, self.job.head.1);
        let changed = self.tree.changed_records_at(base, head, range, 1)?;
        Ok(changed.is_empty())
    }

    /// [`take`](Self::take)s each record of `range` that the proposal holds differently
    /// from the base, one that only one of them has included. The others stay as the
    /// merged tree has them, so where [`unchanged_range`](Self::unchanged_range) is true
    /// and the merge has not edited the range, the range becomes the proposal's.
    pub fn take_range(&mut self, range: RangeInclusive<RecordKey>) -> Result<(), Error> {
        let (base, proposal) = (self.job.base.1, self.job.proposal);
        for key in (self.tree).changed_records_at(base, proposal, range, usize::MAX)? {
            self.take(key)?;
        }
        Ok(())
    }

    /// Makes record `key` of the merged tree the proposal's, by graft: no leaf is read
    /// or written. A record the proposal lacks is removed.
    pub fn take(&mut self, key: RecordKey) -> Result<(), Error> {
        Ok(self.tree.clone_record(self.job.proposal, key)?)
    }

    /// Puts record `key` of the version `from`, from `offset` to its end, after the
    /// end of record `key` in the merged tree, by graft ([`BTree::clone_suffix`]).
    /// False, and nothing changed, if `offset` falls inside a leaf. `from` is one of
    /// the job's versions, such as `merge.head().snapshot()`.
    pub fn graft(
        &mut self,
        from: btree::Snapshot,
        key: RecordKey,
        offset: u64,
    ) -> Result<bool, Error> {
        Ok(self.tree.clone_suffix(from, key, offset)?)
    }

    /// The record-level merge's check of a list of record changes, a write set's: a
    /// step for each, in order, or the first record in conflict, as
    /// [`Stop::conflict`]. It reads the base, the head and the proposal, never the
    /// merged tree, and changes nothing. See [`check_one`](Self::check_one).
    pub fn check(&self, changes: &[(RecordKey, Change)]) -> Result<Vec<Step>, Stop> {
        changes
            .iter()
            .map(|&(key, change)| self.check_one(key, change))
            .collect()
    }

    /// The check of one record change:
    ///
    /// - a record the head did not change (the same leaves and holes in the base and
    ///   the head) is taken whole from the proposal, whatever its kind;
    /// - an appended record the head changed is merged if the head kept the base's
    ///   first `from` bytes as they were, and so did the proposal: the proposal's
    ///   bytes from `from` on are grafted after the head's, so appends land in commit
    ///   order;
    /// - a compacted record the head changed is merged if it was `upto` bytes long in
    ///   the base and the proposal, and the head kept those bytes as they were: the
    ///   proposal's record is taken, then the head's bytes from `upto` on are grafted
    ///   after it, so appends committed while the compaction ran follow it. The merge
    ///   trusts that the compaction kept the bytes, as it trusts every declaration;
    /// - anything else is the record's conflict.
    pub fn check_one(&self, key: RecordKey, change: Change) -> Result<Step, Stop> {
        let (base, head, proposal) = (self.base(), self.head(), self.proposal());
        if base.same_record(&head, key)? {
            return Ok(Step(StepKind::Whole));
        }
        match change {
            Change::Appended { from }
                if base.len(key)? == from
                    && (head_check_broken() || base.same_prefix(&head, key, from)?)
                    && base.same_prefix(&proposal, key, from)? =>
            {
                Ok(Step(StepKind::Suffix {
                    from,
                    landed: head.len(key)?,
                }))
            }
            Change::Compacted { upto }
                if base.len(key)? == upto
                    && proposal.len(key)? == upto
                    && base.same_prefix(&head, key, upto)? =>
            {
                Ok(Step(StepKind::Compacted { upto }))
            }
            _ => Err(Stop::conflict(key)),
        }
    }

    /// Makes the clones and grafts of `steps`, which [`check`](Self::check) gave for
    /// `changes`, and returns the changes as they landed.
    ///
    /// A graft that falls inside a leaf is the record's conflict. Both trees keep the
    /// base's entries up to the point grafted from, so it falls between two entries or
    /// inside a hole: a leaf there would mean a broken tree, and the same answer every
    /// time, so a conflict and not a failure. The merged tree may then hold some of
    /// the grafts; the worker discards it.
    pub fn apply(
        &mut self,
        changes: &[(RecordKey, Change)],
        steps: &[Step],
    ) -> Result<Landed, Stop> {
        assert_eq!(changes.len(), steps.len(), "a step for each change");
        let (head, proposal) = (self.job.head.1, self.job.proposal);
        let mut landed = Vec::with_capacity(changes.len());
        let mut grafted = false;
        for (&(key, change), step) in changes.iter().zip(steps) {
            match step.0 {
                StepKind::Whole => {
                    self.tree.clone_record(proposal, key)?;
                    landed.push((key, change));
                }
                StepKind::Suffix { from, landed: at } => {
                    if !self.tree.clone_suffix(proposal, key, from)? {
                        return Err(Stop::conflict(key));
                    }
                    grafted = true;
                    landed.push((key, Change::Appended { from: at }));
                }
                // The head's first `upto` bytes are the base's whole record, as the
                // same entries, so its suffix starts between two entries too.
                StepKind::Compacted { upto } => {
                    self.tree.clone_record(proposal, key)?;
                    if !self.tree.clone_suffix(head, key, upto)? {
                        return Err(Stop::conflict(key));
                    }
                    grafted = true;
                    landed.push((key, change));
                }
            }
        }
        Ok(Landed {
            changes: landed,
            grafted,
        })
    }

    fn at(&self, at: btree::Snapshot) -> At<'_, S> {
        At {
            tree: self.tree,
            at,
        }
    }
}

impl<S: BlockStore> fmt::Debug for Merge<'_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Merge")
            .field("job", &self.job)
            .finish_non_exhaustive()
    }
}

/// The merged tree so far: the head, with this merge's edits.
impl<S: BlockStore> Snapshot for Merge<'_, S> {
    type Store = S;

    fn record(&self, key: RecordKey) -> Result<Record<'_, S>, Error> {
        Record::open(self.tree, key)
    }

    fn len(&self, key: RecordKey) -> Result<u64, Error> {
        Ok(self.tree.record_len(key)?)
    }

    fn record_from(&self, key: RecordKey) -> Result<Option<Record<'_, S>>, Error> {
        Record::open_from(self.tree, None, key)
    }

    fn keys(&self, range: impl RangeBounds<RecordKey>) -> Keys<'_, S> {
        Keys::new(self.tree, None, range)
    }
}

impl<S: BlockStore> Edit for Merge<'_, S> {
    fn put(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), Error> {
        let len = self.tree.record_len(key)?;
        Ok(self.tree.replace(key, 0, len, bytes)?)
    }

    fn insert(&mut self, key: RecordKey, offset: u64, bytes: &[u8]) -> Result<(), Error> {
        Ok(self.tree.write(key, offset, bytes)?)
    }

    fn delete(&mut self, key: RecordKey, offset: u64, n: u64) -> Result<(), Error> {
        Ok(self.tree.replace(key, offset, n, &[])?)
    }

    fn overwrite(&mut self, key: RecordKey, offset: u64, bytes: &[u8]) -> Result<(), Error> {
        let n = bytes.len() as u64;
        Ok(self.tree.replace(key, offset, n, bytes)?)
    }

    fn append(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), Error> {
        Ok(self.tree.append(key, bytes)?)
    }

    fn compact(&mut self, key: RecordKey) -> Result<bool, Error> {
        Ok(self.tree.compact(key)?)
    }
}

/// One stored version of a merge's tree: the base, the head or the proposal. Made by
/// [`Merge::base`], [`Merge::head`] and [`Merge::proposal`]; it borrows the `Merge`,
/// so it must be let go before the next edit.
///
/// Its own `record`, `record_from`, `len` and `keys` are the [`Snapshot`] calls, with results that
/// borrow the `Merge` rather than the `At`, so that
/// `let record = merge.head().record(key)?;` can be kept in a variable.
pub struct At<'a, S: BlockStore> {
    tree: &'a BTree<S>,
    at: btree::Snapshot,
}

impl<'a, S: BlockStore> At<'a, S> {
    /// The version it reads.
    pub fn snapshot(&self) -> btree::Snapshot {
        self.at
    }

    /// Whether record `key` is stored as the same leaves and holes here and in
    /// `other`, another version of the same merge ([`BTree::same_record_at`]).
    pub fn same_record(&self, other: &At<'_, S>, key: RecordKey) -> Result<bool, Error> {
        debug_assert!(std::ptr::eq(self.tree, other.tree), "versions of one merge");
        Ok(self.tree.same_record_at(self.at, other.at, key)?)
    }

    /// Whether the first `len` bytes of record `key` are stored as the same leaves and
    /// holes here and in `other`, another version of the same merge
    /// ([`BTree::same_prefix_at`]). False if the record is shorter than `len` in
    /// either; true for a `len` of 0.
    pub fn same_prefix(&self, other: &At<'_, S>, key: RecordKey, len: u64) -> Result<bool, Error> {
        debug_assert!(std::ptr::eq(self.tree, other.tree), "versions of one merge");
        Ok(self.tree.same_prefix_at(self.at, other.at, key, len)?)
    }

    /// A read-only handle on a record of this version, at position 0. A missing
    /// record reads as empty.
    pub fn record(&self, key: RecordKey) -> Result<Record<'a, S>, Error> {
        Record::open_at(self.tree, self.at, key)
    }

    /// The record's length in this version. 0 for a missing record.
    pub fn len(&self, key: RecordKey) -> Result<u64, Error> {
        Ok(self.tree.record_len_at(self.at, key)?)
    }

    /// A read-only handle on this version's first record whose key is `key` or above, at
    /// position 0, or `None` if there is none.
    pub fn record_from(&self, key: RecordKey) -> Result<Option<Record<'a, S>>, Error> {
        Record::open_from(self.tree, Some(self.at), key)
    }

    /// The keys of this version's records in `range`, in order.
    pub fn keys(&self, range: impl RangeBounds<RecordKey>) -> Keys<'a, S> {
        Keys::new(self.tree, Some(self.at), range)
    }
}

impl<S: BlockStore> fmt::Debug for At<'_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("At")
            .field("at", &self.at)
            .finish_non_exhaustive()
    }
}

impl<S: BlockStore> Snapshot for At<'_, S> {
    type Store = S;

    fn record(&self, key: RecordKey) -> Result<Record<'_, S>, Error> {
        At::record(self, key)
    }

    fn len(&self, key: RecordKey) -> Result<u64, Error> {
        At::len(self, key)
    }

    fn record_from(&self, key: RecordKey) -> Result<Option<Record<'_, S>>, Error> {
        At::record_from(self, key)
    }

    fn keys(&self, range: impl RangeBounds<RecordKey>) -> Keys<'_, S> {
        At::keys(self, range)
    }
}

/// Whether a test has switched off the check that the head kept the base's first
/// bytes of an appended record (`DB_BREAK_APPEND_HEAD_CHECK`), to see that the
/// partition service's model test notices. Never outside the tests.
fn head_check_broken() -> bool {
    #[cfg(test)]
    return crate::test_support::switches::break_append_head_check();
    #[cfg(not(test))]
    false
}
