//! Transactions: a working tree opened at the partition's head, committed as one
//! entry or dropped.

use std::collections::BTreeMap;
use std::fmt;
use std::ops::RangeBounds;

use super::pool::Lease;
use super::upload::{self, Uploaded};
use super::{Appender, Connector, Error, Keys, LocalConnector, Partition, Record, Store};
use crate::btree::{BTree, BTreeError, RecordKey, Snapshot, StopFlag};
use crate::partition::{Head, PartitionError};

/// What a transaction has done to one record, as its edit log
/// ([`Tx::edits`]) says: the kind of tree call that edited it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditKind {
    /// Any edit other than the two below, or edits of more than one kind.
    Changed,
    /// Only explicit appends: [`Tx::append`], [`RecordMut::append`] and the
    /// [`Appender`].
    ///
    /// [`RecordMut::append`]: super::RecordMut::append
    Appended,
    /// Only compactions ([`Tx::compact`]).
    Compacted,
}

impl EditKind {
    /// The kind after one more edit of kind `then`: the same kind stays, and two kinds
    /// make an ordinary change.
    fn and(self, then: EditKind) -> EditKind {
        if self == then {
            self
        } else {
            EditKind::Changed
        }
    }
}

/// A transaction: a tree opened at the head, edited in memory, and committed as one
/// entry of the partition's log. Dropping it discards it, and nothing is sent.
///
/// **A failed edit fails the commit.** An edit that fails, through the transaction or
/// a record handle (a write, an append, a gathered run applied, an edit by method),
/// may have changed part of the tree before it failed, so [`commit`](Self::commit)
/// returns the first such error and sends nothing. Reads and further edits still run,
/// but the transaction can no longer be committed: begin it again.
///
/// It owns its tree and its client set, so it can move to another thread.
pub struct Tx<C: Connector = LocalConnector> {
    partition: Partition<C>,
    base: Head,
    /// The partition's line when the transaction began: blocks below it may be deleted.
    line: u64,
    /// The client set, without its block client, which is in `tree`.
    lease: Option<Lease<C>>,
    tree: Option<BTree<Store<C>>>,
    /// The edit log: every key an edit has named, with the kind of edit.
    edits: BTreeMap<RecordKey, EditKind>,
    /// The first error of a failed edit, through the transaction or a record handle.
    /// `commit` returns it.
    pub(super) error: Option<Error>,
}

const HELD: &str = "a transaction holds its tree and its set until it ends";

impl<C: Connector> Tx<C> {
    /// Reads the head with `lease`'s partition client and opens a tree at its root.
    pub(super) fn begin(partition: Partition<C>, mut lease: Lease<C>) -> Result<Self, Error> {
        let (base, bounds) = lease.partitions.head_and_bounds(partition.name())?;
        let mut store = lease
            .store
            .take()
            .expect("an idle set has its block client");
        store.begin_work(partition.info.group);
        // What it reads is gone if its base is not kept any more. What it wrote itself may be
        // gone once it is too old to commit.
        let asked = partition.clone();
        store.ask_if_missing(Some(Box::new(move |oldest| {
            let is_old = |line| oldest.is_some_and(|id| id < line);
            asked.bounds().is_ok_and(|b| is_old(b.line))
                || asked.is_reclaimed(base).unwrap_or(false)
        })));
        let tree = BTree::open(store, base.root, partition.tree.clone())
            .expect("the partition's tree config was checked when it was found");
        Ok(Self {
            partition,
            base,
            line: bounds.line,
            lease: Some(lease),
            tree: Some(tree),
            edits: BTreeMap::new(),
            error: None,
        })
    }

    /// The entry the transaction started from.
    pub fn base(&self) -> Head {
        self.base
    }

    /// The partition the transaction belongs to.
    pub fn partition(&self) -> &Partition<C> {
        &self.partition
    }

    /// The record's length in the base, without this transaction's changes. 0 for a
    /// missing record. A write set's `from` and `upto` are this length.
    pub fn base_len(&self, key: RecordKey) -> Result<u64, Error> {
        Ok(self
            .tree()
            .record_len_at(Snapshot::at(self.base.root), key)?)
    }

    /// Gives the transaction a flag that another thread may set to stop it, or takes the
    /// flag out (`docs/sql-stop-plan.md`). Once it is set, every read and edit fails with
    /// [`BTreeError::Stopped`]; an edit that failed so fails the commit, as any other
    /// does. [`commit`](Self::commit) takes the flag out, so no commit is stopped.
    pub fn set_stop(&mut self, flag: Option<StopFlag>) {
        self.tree_mut().set_stop(flag);
    }

    /// The flag the transaction has.
    pub fn stop_flag(&self) -> Option<&StopFlag> {
        self.tree().stop_flag()
    }

    /// Fails with [`BTreeError::Stopped`] if the transaction's flag is set. A model calls
    /// it before the first edit of a write, so that a stop up to then changes nothing, and
    /// in long work that reads nothing.
    pub fn check_stop(&self) -> Result<(), Error> {
        Ok(self.tree().check_stop()?)
    }

    /// Whether the transaction has changed anything: whether its commit would send
    /// anything.
    pub fn has_pending(&self) -> bool {
        self.tree().has_pending()
    }

    /// The edit log: each key the transaction edited, in key order, with the kind of
    /// edit. It is held in memory only, never stored or sent, for a model's commit to
    /// process.
    ///
    /// An edit that fails still counts as one of its kind, since it may have changed part
    /// of the record. Two kinds on one key make [`EditKind::Changed`]. An edit of no
    /// bytes, the removal of a missing record, and a compaction that changes nothing note
    /// nothing.
    pub fn edits(&self) -> impl Iterator<Item = (RecordKey, EditKind)> + '_ {
        self.edits.iter().map(|(&key, &kind)| (key, kind))
    }

    /// The record's length, with this transaction's changes. 0 for a missing record.
    pub fn len(&self, key: RecordKey) -> Result<u64, Error> {
        Ok(self.tree().record_len(key)?)
    }

    /// The whole record, with this transaction's changes. Empty for a missing record.
    pub fn get(&self, key: RecordKey) -> Result<Vec<u8>, Error> {
        let tree = self.tree();
        let len = tree.record_len(key)?;
        Ok(tree.read(key, 0, len)?)
    }

    /// Replaces the whole record with `bytes`. Empty `bytes` removes it.
    pub fn put(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), Error> {
        self.guarded(|tx| {
            let len = tx.tree().record_len(key)?;
            // Removing a missing record changes nothing, and notes nothing.
            if len > 0 || !bytes.is_empty() {
                tx.note(key);
            }
            tx.tree_mut().replace(key, 0, len, bytes)
        })
    }

    /// Removes the record. Removing a missing record does nothing.
    pub fn remove(&mut self, key: RecordKey) -> Result<(), Error> {
        self.put(key, &[])
    }

    /// Inserts `bytes` at `offset`, from 0 to the record's length.
    ///
    /// An insert at the record's length is an ordinary change, like any other, which
    /// the edit log notes as [`EditKind::Changed`]. To add bytes that a model may merge
    /// with other clients' appends, use [`append`](Self::append).
    pub fn insert(&mut self, key: RecordKey, offset: u64, bytes: &[u8]) -> Result<(), Error> {
        self.guarded(|tx| {
            tx.note_if(key, !bytes.is_empty(), EditKind::Changed);
            tx.tree_mut().write(key, offset, bytes)
        })
    }

    /// Removes `n` bytes from `offset`. They must be within the record.
    pub fn delete(&mut self, key: RecordKey, offset: u64, n: u64) -> Result<(), Error> {
        self.guarded(|tx| {
            tx.note_if(key, n > 0, EditKind::Changed);
            tx.tree_mut().replace(key, offset, n, &[])
        })
    }

    /// Replaces the `bytes.len()` bytes from `offset` with `bytes`. They must all be
    /// within the record, or it is [`OutOfBounds`](crate::btree::BTreeError::OutOfBounds):
    /// unlike a write through a [`RecordMut`](super::RecordMut), it never extends the
    /// record. It is an ordinary change, and an overwrite of no bytes changes nothing.
    pub fn overwrite(&mut self, key: RecordKey, offset: u64, bytes: &[u8]) -> Result<(), Error> {
        self.guarded(|tx| {
            tx.note_if(key, !bytes.is_empty(), EditKind::Changed);
            let n = bytes.len() as u64;
            tx.tree_mut().replace(key, offset, n, bytes)
        })
    }

    /// Adds `bytes` at the record's end, creating it if it is missing, and reads none
    /// of the leaves already stored for it.
    ///
    /// It is an explicit append, [`EditKind::Appended`] in the edit log, which a model
    /// may merge with other clients' appends to the record, as the reference model
    /// does: then, if another commit appended to it first, these bytes land after that
    /// commit's. A record that this transaction also changes in any other way is an
    /// ordinary change.
    pub fn append(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), Error> {
        self.guarded(|tx| {
            tx.note_if(key, !bytes.is_empty(), EditKind::Appended);
            tx.tree_mut().append(key, bytes)
        })
    }

    /// Writes the record again as full leaves, with the same bytes, from its first
    /// fragment on, as [`BTree::compact`] does, and returns whether it changed
    /// anything. Records that many small appends built up have many small leaves,
    /// which this packs.
    ///
    /// It is [`EditKind::Compacted`] in the edit log, which a model may merge with
    /// appends other clients committed meanwhile, as the reference model does. A
    /// record this transaction also changes in any other way is an ordinary change. A
    /// compaction that changes nothing notes nothing; one that fails is noted, since it
    /// may have rewritten part of the record.
    pub fn compact(&mut self, key: RecordKey) -> Result<bool, Error> {
        let result = self.tree_mut().compact(key);
        if !matches!(result, Ok(false)) {
            self.note_as(key, EditKind::Compacted);
        }
        result.map_err(|err| self.failed(err))
    }

    /// Makes the record the bytes `uploaded`, in place of what it held, by pointing it at the
    /// blocks stored: none is read, copied or written but the branches above them. It is an
    /// ordinary change. An upload of nothing removes the record, and notes
    /// nothing if there is none. One of another partition is refused, as a resumed commit of
    /// another's is.
    ///
    /// An upload whose bytes may be deleted already is refused with
    /// [`Error::UploadExpired`], which no new attempt cures. That is a failed edit, so the
    /// transaction can no longer be committed. [`check_upload`](Self::check_upload) asks
    /// first, and changes nothing.
    pub fn adopt(&mut self, key: RecordKey, uploaded: &Uploaded) -> Result<(), Error> {
        if !uploaded.is_of(&self.partition) {
            return Err(Error::Partition(PartitionError::NotFound));
        }
        if let Err(err) = self.check_upload(uploaded) {
            self.error.get_or_insert(Error::UploadExpired);
            return Err(err);
        }
        self.guarded(|tx| {
            // As in `put`.
            if !uploaded.is_empty() || tx.tree().record_len(key)? > 0 {
                tx.note(key);
            }
            tx.tree().store().take_over(uploaded.oldest());
            tx.tree_mut()
                .clone_record_as(uploaded.at(), upload::BYTES, key)
        })
    }

    /// Fails with [`Error::UploadExpired`] if `uploaded` was begun so long ago that its bytes
    /// may be deleted already. An upload that passes can still expire before the transaction
    /// commits. The commit is then rejected as
    /// [`Expired`](crate::partition::CommitRejection::Expired).
    pub fn check_upload(&self, uploaded: &Uploaded) -> Result<(), Error> {
        match uploaded.oldest() {
            Some(block_id) if block_id < self.line => Err(Error::UploadExpired),
            _ => Ok(()),
        }
    }

    /// A handle whose `Write` makes explicit appends to the record, as
    /// [`append`](Self::append) does, so that `io::copy` and `BufWriter` can append.
    /// It gathers what is written, up to `write_buffer` bytes, and applies it as one
    /// append.
    pub fn appender(&mut self, key: RecordKey) -> Result<Appender<'_, C>, Error> {
        Appender::open(self, key)
    }

    /// Commits the transaction as one entry, and returns the new head. Its root may be
    /// a merged one.
    ///
    /// A transaction with a failed edit returns that edit's error, the first if there
    /// were several, and sends nothing. A transaction that changed nothing returns its
    /// base and sends nothing. A rejection or a failed flush loses the changes; a commit
    /// in doubt must be resumed with [`Partition::resume`], never redone. A commit is not
    /// stopped: the transaction's flag, if it has one, is taken out first.
    pub fn commit(self) -> Result<Head, Error> {
        self.commit_keeping_set().1
    }

    /// [`commit`](Self::commit), keeping the client set. After a commit in doubt, the
    /// set has a new partition client.
    fn commit_keeping_set(mut self) -> (Lease<C>, Result<Head, Error>) {
        let result = self.send();
        let tree = self.tree.take().expect(HELD);
        let mut lease = self.lease.take().expect(HELD);
        lease.store = Some(tree.into_store());
        if matches!(result, Err(Error::InDoubt(_))) {
            lease.renew_partition_client();
        }
        (lease, result)
    }

    fn send(&mut self) -> Result<Head, Error> {
        if let Some(err) = self.error.take() {
            return Err(err);
        }
        let tree = self.tree.as_mut().expect(HELD);
        tree.set_stop(None);
        if !tree.has_pending() {
            return Ok(self.base);
        }
        let root = tree.flush()?.root();
        let written = tree.store().written();
        let lease = self.lease.as_mut().expect(HELD);
        Ok(lease
            .partitions
            .commit(self.partition.name(), self.base, root, written)?)
    }

    /// Runs `edit` on the transaction, keeping its error, if it fails, for `commit`
    /// ([`failed`](Self::failed)).
    fn guarded<T>(
        &mut self,
        edit: impl FnOnce(&mut Self) -> Result<T, BTreeError>,
    ) -> Result<T, Error> {
        edit(self).map_err(|err| self.failed(err))
    }

    /// Keeps `err`, the error of a failed edit, for `commit` to return, unless an
    /// earlier one is kept, and gives it back. An edit can fail part way, after it
    /// changed some of the tree, so a transaction with a failed edit is never
    /// committed.
    pub(super) fn failed(&mut self, err: BTreeError) -> Error {
        if self.error.is_none() {
            self.error = Some(err.clone().into());
        }
        err.into()
    }

    /// Notes the key in the edit log as changed before its edit is applied: an edit
    /// applied in pieces can fail part way and leave some of them.
    pub(super) fn note(&mut self, key: RecordKey) {
        self.note_as(key, EditKind::Changed)
    }

    /// [`note`](Self::note), with what the edit does. It is called before the edit runs,
    /// so an edit that fails still counts as one of its kind. Only
    /// [`compact`](Self::compact) calls it after, since a compaction may change nothing.
    pub(super) fn note_as(&mut self, key: RecordKey, kind: EditKind) {
        self.edits
            .entry(key)
            .and_modify(|was| *was = was.and(kind))
            .or_insert(kind);
    }

    /// Notes the key only for an edit of some bytes: an edit
    /// of none changes nothing, and must not make an append an ordinary change.
    fn note_if(&mut self, key: RecordKey, changes: bool, kind: EditKind) {
        if changes {
            self.note_as(key, kind)
        }
    }

    pub(super) fn tree(&self) -> &BTree<Store<C>> {
        self.tree.as_ref().expect(HELD)
    }

    pub(super) fn tree_mut(&mut self) -> &mut BTree<Store<C>> {
        self.tree.as_mut().expect(HELD)
    }

    /// The address of the set's partition client, for the tests.
    #[cfg(test)]
    pub(crate) fn partition_client_address(&self) -> crate::wire::NodeId {
        self.lease.as_ref().expect(HELD).partitions_at
    }
}

/// Reads include the transaction's own edits so far.
impl<C: Connector> super::Snapshot for Tx<C> {
    type Store = Store<C>;

    fn record(&self, key: RecordKey) -> Result<Record<'_, Store<C>>, Error> {
        Tx::record(self, key)
    }

    fn len(&self, key: RecordKey) -> Result<u64, Error> {
        Tx::len(self, key)
    }

    fn record_from(&self, key: RecordKey) -> Result<Option<Record<'_, Store<C>>>, Error> {
        Tx::record_from(self, key)
    }

    fn keys(&self, range: impl RangeBounds<RecordKey>) -> Keys<'_, Store<C>> {
        Tx::keys(self, range)
    }
}

/// Each call is the transaction's own: any key, and the edit noted in the edit log.
impl<C: Connector> super::Edit for Tx<C> {
    fn put(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), Error> {
        Tx::put(self, key, bytes)
    }

    fn insert(&mut self, key: RecordKey, offset: u64, bytes: &[u8]) -> Result<(), Error> {
        Tx::insert(self, key, offset, bytes)
    }

    fn delete(&mut self, key: RecordKey, offset: u64, n: u64) -> Result<(), Error> {
        Tx::delete(self, key, offset, n)
    }

    fn overwrite(&mut self, key: RecordKey, offset: u64, bytes: &[u8]) -> Result<(), Error> {
        Tx::overwrite(self, key, offset, bytes)
    }

    fn append(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), Error> {
        Tx::append(self, key, bytes)
    }

    fn compact(&mut self, key: RecordKey) -> Result<bool, Error> {
        Tx::compact(self, key)
    }
}

impl<C: Connector> fmt::Debug for Tx<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tx")
            .field("partition", &self.partition.name())
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl<C: Connector> Drop for Tx<C> {
    fn drop(&mut self) {
        // The block client goes back into the set, and the set to the pool.
        if let (Some(tree), Some(lease)) = (self.tree.take(), self.lease.as_mut()) {
            lease.store = Some(tree.into_store());
        }
    }
}
