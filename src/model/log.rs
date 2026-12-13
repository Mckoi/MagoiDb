//! The operation log (`docs/data-model-plan.md`, section 9): a record in which a
//! model stores what a transaction did, as entries the model defines, and the replay
//! of those entries on the head in the merge.
//!
//! The record is entries one after another, each `[length u32][bytes]`, little-endian.
//! The library does not look inside an entry.

use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::marker::PhantomData;

use super::{At, Merge, Stop};
use crate::block_store::BlockStore;
use crate::btree::RecordKey;
use crate::engine::{Edit, Error};

/// The most bytes one entry holds. A longer one is refused, and a stored length over
/// it does not decode, so a bad length cannot ask the replay for 4 GiB.
pub const MAX_LOG_ENTRY: usize = 64 << 10;

/// The most bytes gathered before they are written, and read at once in the replay.
const RUN: usize = 64 << 10;

/// An entry of a model's log: an action, which changes something when replayed, or an
/// assertion, which changes nothing and can fail.
pub trait Entry: Sized {
    /// Appends the entry's bytes to `out`.
    fn encode(&self, out: &mut Vec<u8>);

    /// The entry `bytes` hold, or `None` if they do not decode.
    fn decode(bytes: &[u8]) -> Option<Self>;
}

/// [`Log::push`] refused an entry over [`MAX_LOG_ENTRY`] bytes. It travels inside
/// [`Error::Model`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryTooLong {
    pub len: usize,
}

impl fmt::Display for EntryTooLong {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a log entry of {} bytes, over {MAX_LOG_ENTRY}", self.len)
    }
}

impl std::error::Error for EntryTooLong {}

/// A transaction's log, on the client: entries gathered and written to the log's
/// record. It belongs to one transaction.
///
/// [`push`](Self::push) gathers encoded entries, up to 64 KiB, and writes each full run
/// to the record: the first run replaces the record, and later runs are appended,
/// which reads nothing already stored. So a long log is held by the tree, inside its
/// memory budget. [`finish`](Self::finish) writes what is gathered, and removes the
/// record if nothing was pushed; a model calls it in every commit that has anything
/// pending, so that an entry never carries the log of the commit before.
pub struct Log<E> {
    key: RecordKey,
    run: Vec<u8>,
    /// Whether a run was written: the next is appended.
    written: bool,
    entries: PhantomData<fn(&E)>,
}

impl<E> fmt::Debug for Log<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Log")
            .field("key", &self.key)
            .field("gathered", &self.run.len())
            .field("written", &self.written)
            .finish()
    }
}

impl<E: Entry> Log<E> {
    /// A log kept in record `key`.
    pub fn new(key: RecordKey) -> Self {
        Self {
            key,
            run: Vec::new(),
            written: false,
            entries: PhantomData,
        }
    }

    pub fn key(&self) -> RecordKey {
        self.key
    }

    /// Adds `entry`. An entry over [`MAX_LOG_ENTRY`] bytes is refused, as an
    /// [`EntryTooLong`] inside [`Error::Model`], and nothing is added.
    pub fn push(&mut self, edit: &mut impl Edit, entry: &E) -> Result<(), Error> {
        let mut bytes = Vec::new();
        entry.encode(&mut bytes);
        if bytes.len() > MAX_LOG_ENTRY {
            return Err(Error::Model(Box::new(EntryTooLong { len: bytes.len() })));
        }
        if !self.run.is_empty() && self.run.len() + 4 + bytes.len() > RUN {
            self.write_run(edit)?;
        }
        self.run
            .extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        self.run.extend_from_slice(&bytes);
        Ok(())
    }

    /// Writes what is gathered. If nothing was pushed, removes the record.
    pub fn finish(&mut self, edit: &mut impl Edit) -> Result<(), Error> {
        if !self.run.is_empty() {
            self.write_run(edit)?;
        } else if !self.written {
            edit.put(self.key, &[])?;
        }
        Ok(())
    }

    fn write_run(&mut self, edit: &mut impl Edit) -> Result<(), Error> {
        if self.written {
            edit.append(self.key, &self.run)?;
        } else {
            edit.put(self.key, &self.run)?;
            self.written = true;
        }
        self.run.clear();
        Ok(())
    }
}

/// What [`replay`] stores in the merged log for an entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Replayed<E> {
    /// The entry as the proposal had it.
    Keep,
    /// Another entry in its place: a row id assigned in the merge, say.
    Replace(E),
    /// Nothing: an assertion need not be kept.
    Drop,
}

/// Replays the proposal's log in record `key`: calls `apply` with each entry, in
/// order, and stores the merged log in the merged tree.
///
/// `apply` makes the entry's change on the merged tree, or checks its assertion, with
/// the base, the head and the proposal in reach, and returns what to store. A
/// [`Stop`] from it stops the replay, and is the commit's answer.
///
/// The log is read in pieces of up to 64 KiB, decoded, let go, and then applied, so
/// no read is open while `apply` edits. While every entry comes back
/// [`Keep`](Replayed::Keep), nothing is written; at the end the proposal's log record
/// is taken by graft. At the first that does not, the record is taken by graft and cut
/// at that entry's start, and from there the entries to store are appended in runs.
/// So the merged log is never held whole in memory. A proposal with no log record
/// leaves the merged tree with none, whatever the head had.
///
/// A log that does not decode, an entry whose stored length is over
/// [`MAX_LOG_ENTRY`] or whose bytes the model's `decode` refuses, or a record that
/// ends inside an entry, is a violation with no detail.
pub fn replay<S: BlockStore, E: Entry>(
    merge: &mut Merge<'_, S>,
    key: RecordKey,
    apply: impl FnMut(&mut Merge<'_, S>, E) -> Result<Replayed<E>, Stop>,
) -> Result<(), Stop> {
    replay_in_pieces(merge, key, RUN, apply)
}

/// [`replay`], reading pieces of up to `piece` bytes.
pub(crate) fn replay_in_pieces<S: BlockStore, E: Entry>(
    merge: &mut Merge<'_, S>,
    key: RecordKey,
    piece: usize,
    mut apply: impl FnMut(&mut Merge<'_, S>, E) -> Result<Replayed<E>, Stop>,
) -> Result<(), Stop> {
    let len = merge.proposal().len(key)?;
    // Bytes read and not yet decoded: the start of an entry the last piece cut.
    let mut carry: Vec<u8> = Vec::new();
    // Where `carry` starts in the record.
    let mut carry_at = 0u64;
    let mut read = 0u64;
    // Set at the first entry not kept: the entries to store, gathered.
    let mut rewriting: Option<Vec<u8>> = None;
    while read < len {
        let n = (len - read).min(piece as u64);
        let mut bytes = vec![0; n as usize];
        {
            let mut record = merge.proposal().record(key)?;
            record.seek(SeekFrom::Start(read))?;
            record.read_exact(&mut bytes)?;
        }
        read += n;
        carry.extend_from_slice(&bytes);
        // The whole entries in `carry`: each with its start in the record, its stored
        // bytes, and the entry.
        let mut entries = Vec::new();
        let mut at = 0;
        while carry.len() - at >= 4 {
            let size = u32::from_le_bytes(carry[at..at + 4].try_into().unwrap()) as usize;
            if size > MAX_LOG_ENTRY {
                return Err(Stop::Violation(Vec::new()));
            }
            if carry.len() - at - 4 < size {
                break;
            }
            let stored = &carry[at..at + 4 + size];
            let entry = E::decode(&stored[4..]).ok_or(Stop::Violation(Vec::new()))?;
            entries.push((carry_at + at as u64, stored.to_vec(), entry));
            at += 4 + size;
        }
        carry.drain(..at);
        carry_at += at as u64;
        for (start, stored, entry) in entries {
            let replayed = apply(merge, entry)?;
            match (&mut rewriting, replayed) {
                (None, Replayed::Keep) => {}
                (None, other) => {
                    merge.take(key)?;
                    merge.delete(key, start, len - start)?;
                    let mut out = Vec::new();
                    push_replayed(&mut out, other);
                    rewriting = Some(out);
                }
                (Some(out), Replayed::Keep) => out.extend_from_slice(&stored),
                (Some(out), other) => push_replayed(out, other),
            }
            if let Some(out) = &mut rewriting
                && out.len() >= RUN
            {
                merge.append(key, out)?;
                out.clear();
            }
        }
    }
    if !carry.is_empty() {
        return Err(Stop::Violation(Vec::new()));
    }
    match rewriting {
        None => merge.take(key)?,
        Some(out) => merge.append(key, &out)?,
    }
    Ok(())
}

/// Reads the log in record `key` of the version `at`, such as an entry between a
/// commit's base and the head ([`Merge::between`]): calls `f` with each entry, in
/// order, until it stops. The record is read in pieces of up to 64 KiB, as [`replay`]
/// reads the proposal's. A log that does not decode, an entry whose stored length is
/// over [`MAX_LOG_ENTRY`] or whose bytes the model's `decode` refuses, or a record that
/// ends inside an entry, is a violation with no detail. A missing record is a log with
/// no entries.
pub fn read_log<S: BlockStore, E: Entry>(
    at: &At<'_, S>,
    key: RecordKey,
    f: impl FnMut(E) -> Result<(), Stop>,
) -> Result<(), Stop> {
    read_log_in_pieces(at, key, RUN, f)
}

/// [`read_log`], reading pieces of up to `piece` bytes.
pub(crate) fn read_log_in_pieces<S: BlockStore, E: Entry>(
    at: &At<'_, S>,
    key: RecordKey,
    piece: usize,
    mut f: impl FnMut(E) -> Result<(), Stop>,
) -> Result<(), Stop> {
    let len = at.len(key)?;
    let mut record = at.record(key)?;
    let mut carry: Vec<u8> = Vec::new();
    let mut read = 0u64;
    while read < len {
        let n = (len - read).min(piece as u64);
        let start = carry.len();
        carry.resize(start + n as usize, 0);
        record.read_exact(&mut carry[start..])?;
        read += n;
        let mut at = 0;
        while carry.len() - at >= 4 {
            let size = u32::from_le_bytes(carry[at..at + 4].try_into().unwrap()) as usize;
            if size > MAX_LOG_ENTRY {
                return Err(Stop::Violation(Vec::new()));
            }
            if carry.len() - at - 4 < size {
                break;
            }
            let entry =
                E::decode(&carry[at + 4..at + 4 + size]).ok_or(Stop::Violation(Vec::new()))?;
            f(entry)?;
            at += 4 + size;
        }
        carry.drain(..at);
    }
    if !carry.is_empty() {
        return Err(Stop::Violation(Vec::new()));
    }
    Ok(())
}

/// Adds what is stored for a replaced or dropped entry.
fn push_replayed<E: Entry>(out: &mut Vec<u8>, replayed: Replayed<E>) {
    if let Replayed::Replace(entry) = replayed {
        let mut bytes = Vec::new();
        entry.encode(&mut bytes);
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&bytes);
    }
}
