//! A member's log of one partition: its recent entries in a file it appends to and
//! replays at startup, and the older ones in a second file (`docs/commit-log-plan.md`).
//!
//! ```text
//! <id>.log record:  [payload length: u32] [checksum: u32] [payload]
//!          payload: [kind: u8] [fields]
//! <id>.old entry:   [entry: 65 bytes] [checksum: u32]
//! ```
//!
//! The log's framing is the lookup service's journal's. The checksum is CRC-32C over
//! the payload. Replay stops at the first record that is incomplete, fails its checksum
//! or does not fit, and cuts the file there. The records are `Meta` (name, type and
//! caps), or `Moved` (the same, the promise, the vote and the last entry moved out),
//! always first and only first, then `Promise(epoch)`, `Vote(epoch)`, `Entry` and
//! `Truncate(length)`. A vote is the member's answer to one election's `Promise`, and
//! promises the epoch too: a member votes at most once in each epoch, so two elections
//! in one epoch cannot each count a majority.
//!
//! `<id>.old` holds entries 1 to the last moved out, which the first record names as
//! the log's *start*: entry `n` at `(n - 1) * 69`, with its own checksum. It is only
//! added to. Entries past the start are left from a move that did not finish, and the
//! next move writes over them. The member holds the entries past the start in memory.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::service::{FileSync, names};
use crate::wire::partition::ENTRY_LEN;
use crate::wire::{Bounds, LogEntry, PartitionMeta, Reader, Time, WireError, Writer, crc32c};

/// What a log keeps in memory of the last entry it moved to its old file. The next entry is
/// checked against it, and made from it, as if it were the entry itself. While no entry has
/// moved out its index is 0, and its line is the one the partition was created with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Start {
    pub(crate) index: u64,
    pub(crate) epoch: u64,
    pub(crate) root: Option<u128>,
    pub(crate) time: Time,
    pub(crate) line: u64,
    pub(crate) cut: u64,
}

impl Start {
    /// The start of a log that has moved nothing out.
    fn first(meta: &PartitionMeta) -> Self {
        Self {
            index: 0,
            epoch: 0,
            root: None,
            time: Time(0),
            line: meta.line,
            cut: 0,
        }
    }

    pub(crate) fn bounds(&self) -> Bounds {
        Bounds {
            line: self.line,
            cut: self.cut,
        }
    }
}

impl From<&LogEntry> for Start {
    fn from(entry: &LogEntry) -> Self {
        Self {
            index: entry.index,
            epoch: entry.epoch,
            root: entry.root,
            time: entry.time,
            line: entry.line,
            cut: entry.cut,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Record {
    Meta(PartitionMeta),
    /// The first record of a log some of whose entries have moved out.
    Moved {
        meta: PartitionMeta,
        promise: u64,
        voted: u64,
        start: Start,
    },
    Promise(u64),
    Vote(u64),
    Entry(LogEntry),
    Truncate(u64),
}

const META: u8 = 1;
const PROMISE: u8 = 2;
const ENTRY: u8 = 3;
const TRUNCATE: u8 = 4;
const VOTE: u8 = 5;
const MOVED: u8 = 6;

impl Record {
    fn encode(&self, out: &mut Vec<u8>) {
        let mut w = Writer::new();
        match self {
            Record::Meta(meta) => {
                w.u8(META);
                meta.encode(&mut w);
            }
            Record::Moved {
                meta,
                promise,
                voted,
                start,
            } => {
                w.u8(MOVED);
                meta.encode(&mut w);
                w.u64(*promise);
                w.u64(*voted);
                w.u64(start.index);
                w.u64(start.epoch);
                w.bool(start.root.is_some());
                w.u128(start.root.unwrap_or(0));
                w.u64(start.time.0);
                w.u64(start.line);
                w.u64(start.cut);
            }
            Record::Promise(epoch) => {
                w.u8(PROMISE);
                w.u64(*epoch);
            }
            Record::Vote(epoch) => {
                w.u8(VOTE);
                w.u64(*epoch);
            }
            Record::Entry(entry) => {
                w.u8(ENTRY);
                entry.encode(&mut w);
            }
            Record::Truncate(length) => {
                w.u8(TRUNCATE);
                w.u64(*length);
            }
        }
        let payload = w.into_bytes();
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&crc32c(&payload).to_le_bytes());
        out.extend_from_slice(&payload);
    }

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let mut r = Reader::new(bytes);
        let record = match r.u8()? {
            META => Record::Meta(PartitionMeta::decode(&mut r)?),
            MOVED => {
                let meta = PartitionMeta::decode(&mut r)?;
                let promise = r.u64()?;
                let voted = r.u64()?;
                let index = r.u64()?;
                let epoch = r.u64()?;
                let has_root = r.bool()?;
                let root = r.u128()?;
                if !has_root && root != 0 {
                    return Err(WireError::Invalid("a start with no root has root bits"));
                }
                Record::Moved {
                    meta,
                    promise,
                    voted,
                    start: Start {
                        index,
                        epoch,
                        root: has_root.then_some(root),
                        time: Time(r.u64()?),
                        line: r.u64()?,
                        cut: r.u64()?,
                    },
                }
            }
            PROMISE => Record::Promise(r.u64()?),
            VOTE => Record::Vote(r.u64()?),
            ENTRY => Record::Entry(LogEntry::decode(&mut r)?),
            TRUNCATE => Record::Truncate(r.u64()?),
            other => return Err(WireError::UnknownKind(other)),
        };
        r.finish()?;
        Ok(record)
    }
}

/// The name a log file has while it is created or written again: `path` with the
/// extension `tmp`.
pub(crate) fn temporary_path(path: &Path) -> PathBuf {
    path.with_extension(TEMPORARY_EXTENSION)
}

/// The extension of a log file while it is created or written again.
pub(crate) const TEMPORARY_EXTENSION: &str = "tmp";

/// The extension of the file of a log's old entries.
pub(crate) const OLD_EXTENSION: &str = "old";

/// The file of the old entries of the log at `path`.
pub(crate) fn old_path(path: &Path) -> PathBuf {
    path.with_extension(OLD_EXTENSION)
}

/// Bytes of one entry in the old file: the entry and its checksum.
pub(crate) const OLD_ENTRY: u64 = ENTRY_LEN as u64 + 4;

/// The whole, valid record at `pos` and the position after it.
fn parse(bytes: &[u8], pos: usize) -> Option<(Record, usize)> {
    let head = bytes.get(pos..pos + 8)?;
    let len = u32::from_le_bytes(head[..4].try_into().ok()?) as usize;
    let checksum = u32::from_le_bytes(head[4..].try_into().ok()?);
    let payload = bytes.get(pos + 8..(pos + 8).checked_add(len)?)?;
    if crc32c(payload) != checksum {
        return None;
    }
    Some((Record::decode(payload).ok()?, pos + 8 + len))
}

/// `entry` as the old file holds it.
fn encode_old(entry: &LogEntry, out: &mut Vec<u8>) {
    let mut w = Writer::new();
    entry.encode(&mut w);
    let bytes = w.into_bytes();
    out.extend_from_slice(&bytes);
    out.extend_from_slice(&crc32c(&bytes).to_le_bytes());
}

/// The entries `first`, `first + 1`, ... in `bytes`, as the old file holds them.
fn decode_old(bytes: &[u8], first: u64) -> io::Result<Vec<LogEntry>> {
    bytes
        .chunks(OLD_ENTRY as usize)
        .zip(first..)
        .map(|(chunk, index)| {
            let damaged = || {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("old entry {index} is damaged"),
                )
            };
            if chunk.len() != OLD_ENTRY as usize {
                return Err(damaged());
            }
            let (entry, checksum) = chunk.split_at(ENTRY_LEN);
            if crc32c(entry).to_le_bytes() != checksum {
                return Err(damaged());
            }
            let mut r = Reader::new(entry);
            let entry = LogEntry::decode(&mut r).map_err(|_| damaged())?;
            if entry.index != index {
                return Err(damaged());
            }
            Ok(entry)
        })
        .collect()
}

/// Reads entries `from..=to` of an old file through `file`.
fn read_old(mut file: &File, from: u64, to: u64) -> io::Result<Vec<LogEntry>> {
    let mut bytes = vec![0; ((to + 1 - from) * OLD_ENTRY) as usize];
    file.seek(SeekFrom::Start((from - 1) * OLD_ENTRY))?;
    file.read_exact(&mut bytes)?;
    decode_old(&bytes, from)
}

/// Makes the directory that holds `path` durable, so that a file created or renamed
/// in it keeps its name through a power loss. Whether or not the log syncs.
fn sync_dir_of(path: &Path) -> io::Result<()> {
    names::sync_dir(names::dir_of(path), true)
}

/// Where a move of entries to the old file stops, for tests that leave one as a
/// crash would.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MoveStep {
    /// The entries are in the old file, synced.
    Old,
    /// The new log is written under the temporary name, synced.
    Written,
    /// The new log is renamed into place.
    Renamed,
    /// The move is done, in memory too.
    Done,
}

/// One partition's log, in its files and in memory.
///
/// Records are not synced as they are written. The server syncs every log written to
/// in a sync of its own, begun with [`begin_sync`](Self::begin_sync) and ended with
/// [`end_sync`](Self::end_sync), whose job syncs the file through a second handle.
/// The syncs at creation, at open and in a move go through
/// [`sync_whole`](Self::sync_whole) or are made in place.
#[derive(Debug)]
pub(crate) struct Log {
    path: PathBuf,
    file: File,
    /// The file's length (where the next record goes), how much of it is durable
    /// (kept whether or not syncing is on), and its second handle.
    lengths: FileSync,
    sync: bool,
    meta: PartitionMeta,
    promise: u64,
    /// The highest epoch this member has voted in.
    voted: u64,
    start: Start,
    /// The entries after `start`.
    entries: Vec<LogEntry>,
    /// The old file, opened to read, once it exists.
    old: Option<File>,
}

impl Log {
    /// Creates the log file at `path` for a partition it does not yet hold. Its `Meta`
    /// record is written under the temporary name [`temporary_path`] and the file then
    /// renamed, so a log file always begins with a whole first record unless it is
    /// damaged. A creation cut short leaves only the temporary file. If the log's name
    /// cannot be made durable, the log is marked failed, as by a move, and the server
    /// stops at its next sync point.
    pub(crate) fn create(path: &Path, meta: PartitionMeta, sync: bool) -> io::Result<Self> {
        let mut bytes = Vec::new();
        Record::Meta(meta.clone()).encode(&mut bytes);
        let tmp = temporary_path(path);
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        file.write_all(&bytes)?;
        // Synced even if the log does not sync: a renamed file whose record a crash
        // lost would read as damaged and stop the server.
        file.sync_all()?;
        drop(file);
        names::rename(&tmp, path)?;
        let dir_synced = sync_dir_of(path);
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let mut log = Self {
            path: path.to_path_buf(),
            lengths: FileSync::open(path, bytes.len() as u64, sync)?,
            file,
            sync,
            start: Start::first(&meta),
            meta,
            promise: 0,
            voted: 0,
            entries: Vec::new(),
            old: None,
        };
        log.sync_whole()?;
        if dir_synced.is_err() {
            log.lengths.fail();
        }
        Ok(log)
    }

    /// Opens and replays the log file at `path`, and opens its old file. Fails with
    /// `InvalidData` if the file does not begin with a whole first record: since
    /// [`create`](Self::create) and a move write that record before the file has its
    /// name, the file is damaged. Fails too if the old file holds fewer entries than
    /// the first record says moved out, or is missing, or holds entries past the
    /// log's last. The file is cut after its last whole record, then synced, when the
    /// log syncs: after a process crash it still holds a tail that was never synced,
    /// which reads back as good records.
    pub(crate) fn open(path: &Path, sync: bool) -> io::Result<Self> {
        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let log = replay(&bytes)?;
        let old = open_old(path, &log)?;
        let LogFile {
            meta,
            promise,
            voted,
            start,
            entries,
            length: pos,
        } = log;
        let pos = pos as usize;
        if pos < bytes.len() {
            file.set_len(pos as u64)?;
        }
        let mut log = Self {
            path: path.to_path_buf(),
            lengths: FileSync::open(path, pos as u64, sync)?,
            file,
            sync,
            meta,
            promise,
            voted,
            start,
            entries,
            old,
        };
        log.sync_opened()?;
        Ok(log)
    }

    /// The sync when the log is opened.
    fn sync_opened(&mut self) -> io::Result<()> {
        #[cfg(test)]
        if crate::test_support::switches::skip_sync_at_open() {
            // Broken on purpose: the file is taken as synced, and is not.
            self.lengths.assume_synced();
            return Ok(());
        }
        self.sync_whole()
    }

    /// Makes the whole file durable now, if the log syncs, through its own handle, and
    /// moves the synced length up to the file's length.
    pub(crate) fn sync_whole(&mut self) -> io::Result<()> {
        self.lengths.sync_whole(&self.file, self.sync)
    }

    /// Whether records were written that no sync begun so far covers.
    pub(crate) fn has_unsynced(&self) -> bool {
        self.lengths.unsynced()
    }

    /// Begins a sync of what is written now. Returns the handle its job syncs the file
    /// through (`None` inside when the log does not sync), or `None` if all of it is
    /// durable already.
    pub(crate) fn begin_sync(&mut self) -> Option<Option<Arc<File>>> {
        self.lengths.begin().then(|| self.lengths.handle())
    }

    /// Ends the sync begun, with its job's result: moves the synced length up to what
    /// the sync covers, or marks the file failed.
    pub(crate) fn end_sync(&mut self, result: io::Result<()>) -> io::Result<()> {
        self.lengths.end(result)
    }

    /// Marks the log failed, as a move that failed after its rename does, for tests.
    #[cfg(test)]
    pub(crate) fn fail(&mut self) {
        self.lengths.fail();
    }

    /// Whether a sync of the log failed, at a sync's end or in a move, or a move failed
    /// after its rename: it is never trusted again.
    pub(crate) fn failed(&self) -> bool {
        self.lengths.failed()
    }

    /// Tells this file apart from any other opened at the same path, the log written
    /// again by a move among them.
    pub(crate) fn sync_id(&self) -> u64 {
        self.lengths.id()
    }

    /// Appends records, without syncing. When this returns, they are in the file. On
    /// failure the file is cut back to where it was, if that is possible.
    fn write(&mut self, records: &[Record]) -> io::Result<()> {
        let mut bytes = Vec::new();
        for record in records {
            record.encode(&mut bytes);
        }
        let len = self.lengths.len();
        let written = self
            .file
            .seek(SeekFrom::Start(len))
            .and_then(|_| self.file.write_all(&bytes));
        if let Err(err) = written {
            let _ = self.file.set_len(len);
            return Err(err);
        }
        self.lengths.set_len(len + bytes.len() as u64);
        Ok(())
    }

    pub(crate) fn meta(&self) -> &PartitionMeta {
        &self.meta
    }

    /// The highest epoch this member has promised.
    pub(crate) fn promise(&self) -> u64 {
        self.promise
    }

    /// Records this member's vote in `epoch`'s election, which promises the epoch too.
    /// Returns false, recording nothing, if it has voted in `epoch` or a later one, or
    /// promised a later one: it cannot vote in `epoch` now.
    pub(crate) fn vote(&mut self, epoch: u64) -> io::Result<bool> {
        if epoch <= self.voted || epoch < self.promise {
            return Ok(false);
        }
        self.write(&[Record::Vote(epoch)])?;
        self.voted = epoch;
        self.promise = epoch;
        Ok(true)
    }

    /// Records a promise of `epoch`, if it is above the current one. It is not a vote.
    pub(crate) fn set_promise(&mut self, epoch: u64) -> io::Result<()> {
        if epoch > self.promise {
            self.write(&[Record::Promise(epoch)])?;
            self.promise = epoch;
        }
        Ok(())
    }

    /// The number of entries, those moved out included.
    pub(crate) fn len(&self) -> u64 {
        self.start.index + self.entries.len() as u64
    }

    /// The last entry moved out to the old file, 0 for none. Every entry up to it is
    /// committed.
    pub(crate) fn start(&self) -> u64 {
        self.start.index
    }

    /// The entry at `index`, if it is held in memory: after the start.
    pub(crate) fn entry(&self, index: u64) -> Option<&LogEntry> {
        let i = usize::try_from(index.checked_sub(self.start.index + 1)?).ok()?;
        self.entries.get(i)
    }

    /// The root at `index`, where index 0 is the empty tree, for an index at the start
    /// or after it: `None` past the last entry.
    pub(crate) fn root_at(&self, index: u64) -> Option<u128> {
        debug_assert!(index >= self.start.index, "entry {index} is moved out");
        if index == self.start.index {
            self.start.root
        } else {
            self.entry(index).and_then(|e| e.root)
        }
    }

    /// The epoch of the entry at `index`, 0 for index 0, if it is the start or held in
    /// memory.
    pub(crate) fn epoch_at(&self, index: u64) -> Option<u64> {
        if index == self.start.index {
            Some(self.start.epoch)
        } else {
            self.entry(index).map(|e| e.epoch)
        }
    }

    /// The line and the cut in force at the entry `index`, if that entry is the start or is
    /// held in memory.
    pub(crate) fn bounds_at(&self, index: u64) -> Option<Bounds> {
        if index == self.start.index {
            Some(self.start.bounds())
        } else {
            self.entry(index).map(|e| Start::from(e).bounds())
        }
    }

    /// The last entry, or the start if none is held in memory.
    pub(crate) fn last(&self) -> Start {
        self.entries.last().map_or(self.start, Start::from)
    }

    /// The epoch of the last entry, 0 for an empty log.
    pub(crate) fn last_epoch(&self) -> u64 {
        self.last().epoch
    }

    /// The no-op entry that a primary of `epoch` would add at `now`. It repeats the root,
    /// the line and the cut of the last entry. Its time is `now`, or the last entry's time
    /// if the clock has been set back since. A primary makes every entry from this one, and
    /// changes only what is new in it.
    pub(crate) fn next_entry(&self, epoch: u64, now: Time) -> LogEntry {
        let last = self.last();
        LogEntry {
            index: last.index + 1,
            epoch,
            commit_id: 0,
            root: last.root,
            time: now.max(last.time),
            line: last.line,
            cut: last.cut,
        }
    }

    /// The index of the last entry among `1..=upto` that was added at `time` or before, or
    /// 0 if there is none. It is a binary search, since the times never go down. Entries
    /// that have moved out are read from the old file.
    pub(crate) fn index_at(&self, time: Time, upto: u64) -> io::Result<u64> {
        let (mut low, mut high) = (0, upto.min(self.len()));
        while low < high {
            let middle = low + (high - low).div_ceil(2);
            let entry = self.read_entry(middle)?.expect("within the log");
            if entry.time <= time {
                low = middle;
            } else {
                high = middle - 1;
            }
        }
        Ok(low)
    }

    /// The entries held in memory: those after the start.
    pub(crate) fn entries(&self) -> &[LogEntry] {
        &self.entries
    }

    /// The entries `from..=to`, read from the old file where they have moved out, in
    /// one read. `to` past the last entry stops at it.
    pub(crate) fn read_entries(&self, from: u64, to: u64) -> io::Result<Vec<LogEntry>> {
        let from = from.max(1);
        let to = to.min(self.len());
        if from > to {
            return Ok(Vec::new());
        }
        let mut entries = Vec::with_capacity((to + 1 - from) as usize);
        if from <= self.start.index {
            let old = self.old.as_ref().ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "the old entries are not open")
            })?;
            entries.extend(read_old(old, from, to.min(self.start.index))?);
        }
        let first = from.max(self.start.index + 1);
        if first <= to {
            let i = (first - self.start.index - 1) as usize;
            let j = (to - self.start.index) as usize;
            entries.extend_from_slice(&self.entries[i..j]);
        }
        Ok(entries)
    }

    /// The entry at `index`, read from the old file if it has moved out; `None` for 0
    /// or past the last entry.
    pub(crate) fn read_entry(&self, index: u64) -> io::Result<Option<LogEntry>> {
        if index == 0 || index > self.len() {
            return Ok(None);
        }
        if let Some(entry) = self.entry(index) {
            return Ok(Some(*entry));
        }
        Ok(self.read_entries(index, index)?.pop())
    }

    /// The root at `index`, where index 0 is the empty tree, read from the old file if
    /// it has moved out; `None` past the last entry.
    pub(crate) fn read_root(&self, index: u64) -> io::Result<Option<u128>> {
        if index >= self.start.index {
            return Ok(self.root_at(index));
        }
        Ok(self.read_entry(index)?.and_then(|e| e.root))
    }

    /// The epoch of the entry at `index`, 0 for index 0, read from the old file if it
    /// has moved out; `None` past the last entry.
    pub(crate) fn read_epoch(&self, index: u64) -> io::Result<Option<u64>> {
        if index == 0 {
            return Ok(Some(0));
        }
        if index >= self.start.index {
            return Ok(self.epoch_at(index));
        }
        Ok(self.read_entry(index)?.map(|e| e.epoch))
    }

    /// Removes every entry from `length + 1` on, then appends `entries`, which must
    /// continue the log, in one write. An entry moved out is never replaced: a
    /// `length` before the start is refused.
    pub(crate) fn replace_from(&mut self, length: u64, entries: &[LogEntry]) -> io::Result<()> {
        debug_assert!(length <= self.len());
        if length < self.start.index {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "an entry moved out of the log cannot be replaced",
            ));
        }
        let mut records = Vec::with_capacity(entries.len() + 1);
        if length < self.len() {
            records.push(Record::Truncate(length));
        }
        records.extend(entries.iter().copied().map(Record::Entry));
        if records.is_empty() {
            return Ok(());
        }
        self.write(&records)?;
        self.entries.truncate((length - self.start.index) as usize);
        self.entries.extend_from_slice(entries);
        debug_assert!(
            self.entries
                .iter()
                .enumerate()
                .all(|(i, e)| e.index == self.start.index + i as u64 + 1)
        );
        Ok(())
    }

    /// Appends entries that continue the log.
    pub(crate) fn append(&mut self, entries: &[LogEntry]) -> io::Result<()> {
        self.replace_from(self.len(), entries)
    }

    /// Moves the entries after the start up to `upto`, which must be committed, out to
    /// the old file (`docs/commit-log-plan.md`, section 3):
    ///
    /// 1. The log is synced, so that the old file never holds an entry the log could
    ///    still lose. The entries are written to the old file and synced, with its
    ///    directory when this creates it.
    /// 2. A new log, its first record naming `upto` as the start, then the entries
    ///    that stay, is written under the temporary name and synced.
    /// 3. It is renamed over the log, and the directory synced.
    /// 4. The moved entries leave memory.
    ///
    /// Every sync is made whether or not the log syncs. A failure before the rename
    /// changes nothing, and the move can be tried again. One after it marks the log
    /// failed, so that its next sync fails.
    pub(crate) fn move_out(&mut self, upto: u64) -> io::Result<()> {
        self.move_until(upto, MoveStep::Done)
    }

    /// [`move_out`](Self::move_out), stopped after `step`.
    pub(crate) fn move_until(&mut self, upto: u64, step: MoveStep) -> io::Result<()> {
        if upto <= self.start.index || upto > self.len() {
            return Ok(());
        }
        let moved = (upto - self.start.index) as usize;
        let last = self.entries[moved - 1];
        // 1. The log, then the old file.
        self.lengths.sync_whole(&self.file, true)?;
        self.write_old(upto)?;
        if step == MoveStep::Old {
            return Ok(());
        }
        // 2. The new log, under the temporary name.
        let start = Start::from(&last);
        let mut bytes = Vec::new();
        Record::Moved {
            meta: self.meta.clone(),
            promise: self.promise,
            voted: self.voted,
            start,
        }
        .encode(&mut bytes);
        for entry in &self.entries[moved..] {
            Record::Entry(*entry).encode(&mut bytes);
        }
        let tmp = temporary_path(&self.path);
        let written = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .and_then(|mut file| {
                file.write_all(&bytes)?;
                file.sync_all()
            });
        if let Err(err) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        if step == MoveStep::Written {
            return Ok(());
        }
        // 3. Renamed into place.
        if let Err(err) = names::rename(&tmp, &self.path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        let dir_synced = sync_dir_of(&self.path);
        if step == MoveStep::Renamed {
            return dir_synced;
        }
        // 4. The new file in the old one's place, and the moved entries out of memory.
        let opened = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.path)
            .and_then(|file| {
                Ok((
                    FileSync::open(&self.path, bytes.len() as u64, self.sync)?,
                    file,
                ))
            });
        let (mut lengths, file) = match opened {
            Ok(opened) => opened,
            Err(err) => {
                self.lengths.fail();
                return Err(err);
            }
        };
        // Synced already, through the temporary name.
        if let Err(err) = lengths.sync_whole(&file, false) {
            self.lengths.fail();
            return Err(err);
        }
        self.file = file;
        self.lengths = lengths;
        self.start = start;
        self.entries.drain(..moved);
        if let Err(err) = dir_synced {
            self.lengths.fail();
            return Err(err);
        }
        Ok(())
    }

    /// Step 1 of a move: entries `start + 1..=upto` written to the old file at their
    /// places, over any left from a move that did not finish, and synced; the file cut
    /// after them; and its directory synced on the log's first move, whether this
    /// created the file or an earlier try, cut short, did. If that last sync fails the
    /// log is marked failed.
    fn write_old(&mut self, upto: u64) -> io::Result<()> {
        let path = old_path(&self.path);
        let created = !path.try_exists()?;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        if created {
            names::created(&path);
        }
        let mut bytes = Vec::new();
        for entry in &self.entries[..(upto - self.start.index) as usize] {
            encode_old(entry, &mut bytes);
        }
        let at = self.start.index * OLD_ENTRY;
        let len = upto * OLD_ENTRY;
        file.seek(SeekFrom::Start(at))?;
        file.write_all(&bytes)?;
        file.set_len(len)?;
        // A sync of its own each time, so that a sync that once failed is not taken
        // as covering what this move wrote: it writes every entry not yet moved again.
        FileSync::open(&path, len, false)?.sync_whole(&file, true)?;
        if (created || self.start.index == 0)
            && let Err(err) = sync_dir_of(&path)
        {
            // The move would be tried again, and a later sync of the directory can
            // succeed although the name was lost.
            self.lengths.fail();
            return Err(err);
        }
        if self.old.is_none() {
            self.old = Some(File::open(&path)?);
        }
        Ok(())
    }
}

/// Opens the old file of the log at `path`, which `log` holds, to read: `None` if the
/// log has moved nothing out and there is none. Checks its length against the log.
fn open_old(path: &Path, log: &LogFile) -> io::Result<Option<File>> {
    let path = old_path(path);
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound && log.start.index == 0 => {
            return Ok(None);
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} is missing, and the log has moved {} entries out to it",
                    path.display(),
                    log.start.index
                ),
            ));
        }
        Err(err) => return Err(err),
    };
    check_old_len(&path, file.metadata()?.len(), log)?;
    Ok(Some(file))
}

/// Refuses an old file of `len` bytes that holds fewer entries than `log` has moved
/// out to it, or reaches past `log`'s last entry: the log has then lost committed
/// entries.
fn check_old_len(path: &Path, len: u64, log: &LogFile) -> io::Result<()> {
    let refuse = |why: String| {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {why}", path.display()),
        ))
    };
    if len < log.start.index * OLD_ENTRY {
        return refuse(format!(
            "{} entries, fewer than the {} the log has moved out",
            len / OLD_ENTRY,
            log.start.index
        ));
    }
    if len.div_ceil(OLD_ENTRY) > log.len() {
        return refuse(format!("entries past the log's last, {}", log.len()));
    }
    Ok(())
}

/// What a log file holds, as a member replays it at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogFile {
    pub(crate) meta: PartitionMeta,
    /// The highest epoch the member has promised.
    pub(crate) promise: u64,
    /// The highest epoch the member has voted in.
    pub(crate) voted: u64,
    /// The last entry moved out to the old file.
    pub(crate) start: Start,
    /// The entries after the start.
    pub(crate) entries: Vec<LogEntry>,
    /// The bytes the replay used: from the start of the file to the first record that
    /// is incomplete, damaged or does not fit.
    pub(crate) length: u64,
}

impl LogFile {
    /// The number of entries, those moved out included.
    pub(crate) fn len(&self) -> u64 {
        self.start.index + self.entries.len() as u64
    }

    /// The epoch of the last entry, 0 for an empty log.
    pub(crate) fn last_epoch(&self) -> u64 {
        self.entries.last().map_or(self.start.epoch, |e| e.epoch)
    }
}

/// Replays the bytes of a log file. Fails with `InvalidData` if they do not begin with
/// a whole first record.
fn replay(bytes: &[u8]) -> io::Result<LogFile> {
    let (meta, mut promise, mut voted, start, mut pos) = match parse(bytes, 0) {
        Some((Record::Meta(meta), pos)) => {
            let start = Start::first(&meta);
            (meta, 0, 0, start, pos)
        }
        Some((
            Record::Moved {
                meta,
                promise,
                voted,
                start,
            },
            pos,
        )) => (meta, promise, voted, start, pos),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "a log file without its partition's name and type",
            ));
        }
    };
    let mut entries: Vec<LogEntry> = Vec::new();
    while let Some((record, next)) = parse(bytes, pos) {
        let len = start.index + entries.len() as u64;
        match record {
            Record::Promise(epoch) => promise = promise.max(epoch),
            Record::Vote(epoch) => {
                promise = promise.max(epoch);
                voted = voted.max(epoch);
            }
            Record::Entry(entry) if entry.index == len + 1 => entries.push(entry),
            Record::Truncate(length) if (start.index..=len).contains(&length) => {
                entries.truncate((length - start.index) as usize);
            }
            // A record that does not fit the log so far ends it, like a damaged one.
            _ => break,
        }
        pos = next;
    }
    Ok(LogFile {
        meta,
        promise,
        voted,
        start,
        entries,
        length: pos as u64,
    })
}

/// The log file at `path` read without changing it, as a member would replay it, with
/// the bytes that replay used. `InvalidData` if it does not begin with a whole first
/// record. Its old file is not read: [`check_old_file`] checks it.
pub(crate) fn read_file(path: &Path) -> io::Result<(LogFile, Vec<u8>)> {
    let mut bytes = std::fs::read(path)?;
    let log = replay(&bytes)?;
    bytes.truncate(log.length as usize);
    Ok((log, bytes))
}

/// Entries read at a time where an old file is read whole.
pub(crate) const OLD_PIECE: u64 = 1 << 16;

/// Checks the old file of the log at `path`, which `log` holds, as a member would at
/// startup, and reads each entry it has moved out, a piece at a time: `InvalidData` if
/// the file is missing or out of step with the log, any entry is damaged, or the last
/// is not the log's start.
pub(crate) fn check_old_file(path: &Path, log: &LogFile) -> io::Result<()> {
    let Some(file) = open_old(path, log)? else {
        return Ok(());
    };
    let mut from = 1;
    while from <= log.start.index {
        let to = (from + OLD_PIECE - 1).min(log.start.index);
        let entries = read_old(&file, from, to)?;
        if to == log.start.index {
            let last = entries.last().expect("a piece of one entry or more");
            if Start::from(last) != log.start {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("old entry {to} is not the log's start"),
                ));
            }
        }
        from = to + 1;
    }
    Ok(())
}

/// Copies the old entries of the log at `from`, which `log` holds, to a new old file
/// beside the log at `to`, a piece at a time, synced, with its directory. Entries past
/// the start, left from a move that did not finish, are not copied. Returns the bytes
/// written.
pub(crate) fn copy_old_file(from: &Path, to: &Path, log: &LogFile) -> io::Result<u64> {
    if log.start.index == 0 {
        return Ok(0);
    }
    let mut source = File::open(old_path(from))?;
    let target = old_path(to);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)?;
    names::created(&target);
    let len = log.start.index * OLD_ENTRY;
    let mut left = len;
    let mut buf = vec![0; (OLD_PIECE * OLD_ENTRY) as usize];
    while left > 0 {
        let n = left.min(buf.len() as u64) as usize;
        source.read_exact(&mut buf[..n])?;
        file.write_all(&buf[..n])?;
        left -= n as u64;
    }
    file.sync_all()?;
    sync_dir_of(&target)?;
    Ok(len)
}

/// A new log file of the partition `meta` describes, as [`Log::create`] writes one
/// (its `Meta` record alone), with its bytes, for a reshape.
pub(crate) fn new_file(meta: &PartitionMeta) -> (LogFile, Vec<u8>) {
    let mut bytes = Vec::new();
    Record::Meta(meta.clone()).encode(&mut bytes);
    let log = replay(&bytes).expect("a lone Meta record replays");
    (log, bytes)
}

/// Writes `bytes`, the records of a log file, as a new log file at `path`: under the
/// temporary name first, synced, then renamed, as [`Log::create`] does.
pub(crate) fn write_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = temporary_path(path);
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    names::rename(&tmp, path)?;
    sync_dir_of(path)
}

/// The promise and every entry of the log at `path`, those moved out included, read
/// without changing it.
#[cfg(test)]
pub(crate) fn read(path: &Path) -> io::Result<(u64, Vec<LogEntry>)> {
    let (log, _) = read_file(path)?;
    let mut entries = match open_old(path, &log)? {
        Some(file) if log.start.index > 0 => read_old(&file, 1, log.start.index)?,
        _ => Vec::new(),
    };
    entries.extend_from_slice(&log.entries);
    Ok((log.promise, entries))
}

#[cfg(test)]
mod tests;
