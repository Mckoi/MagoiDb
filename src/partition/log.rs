//! A member's log file: what it holds of one partition, appended to and replayed at
//! startup.
//!
//! ```text
//! record:  [payload length: u32] [checksum: u32] [payload]
//! payload: [kind: u8] [fields]
//! ```
//!
//! The framing is the lookup service's journal's. The checksum is CRC-32C over the
//! payload. Replay stops at the first record that is incomplete, fails its checksum or
//! does not fit, and cuts the file there. The records are `Meta` (name, type and
//! caps, always first), `Promise(epoch)`, `Vote(epoch)`, `Entry` and
//! `Truncate(length)`. A vote is the member's answer to one election's `Promise`, and
//! promises the epoch too: a member votes at most once in each epoch, so two elections
//! in one epoch cannot each count a majority. The member holds the whole log in memory
//! as well.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::service::FileSync;
use crate::wire::{LogEntry, PartitionMeta, Reader, WireError, Writer, crc32c};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Record {
    Meta(PartitionMeta),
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

impl Record {
    fn encode(&self, out: &mut Vec<u8>) {
        let mut w = Writer::new();
        match self {
            Record::Meta(meta) => {
                w.u8(META);
                meta.encode(&mut w);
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

/// The name a log file has while it is created: `path` with the extension `tmp`.
pub(crate) fn temporary_path(path: &Path) -> PathBuf {
    path.with_extension(TEMPORARY_EXTENSION)
}

/// The extension of a log file while it is created.
pub(crate) const TEMPORARY_EXTENSION: &str = "tmp";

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

/// One partition's log, in a file and in memory.
///
/// Records are not synced as they are written. The server syncs every log written to
/// in a sync of its own, begun with [`begin_sync`](Self::begin_sync) and ended with
/// [`end_sync`](Self::end_sync), whose job syncs the file through a second handle.
/// The syncs at creation and open go through [`sync_whole`](Self::sync_whole).
#[derive(Debug)]
pub(crate) struct Log {
    file: File,
    /// The file's length (where the next record goes), how much of it is durable
    /// (kept whether or not syncing is on), and its second handle.
    lengths: FileSync,
    sync: bool,
    meta: PartitionMeta,
    promise: u64,
    /// The highest epoch this member has voted in.
    voted: u64,
    entries: Vec<LogEntry>,
}

impl Log {
    /// Creates the log file at `path` for a partition it does not yet hold. Its `Meta`
    /// record is written under the temporary name [`temporary_path`] and the file then
    /// renamed, so a log file always begins with a whole `Meta` record unless it is
    /// damaged. A creation cut short leaves only the temporary file.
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
        std::fs::rename(&tmp, path)?;
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let mut log = Self {
            lengths: FileSync::open(path, bytes.len() as u64, sync)?,
            file,
            sync,
            meta,
            promise: 0,
            voted: 0,
            entries: Vec::new(),
        };
        log.sync_whole()?;
        Ok(log)
    }

    /// Opens and replays the log file at `path`. Fails with `InvalidData` if the file
    /// does not begin with a whole `Meta` record: since [`create`](Self::create)
    /// writes that record before the file has its name, the file is damaged. The file
    /// is cut after its last whole record, then synced, when the log syncs: after a
    /// process crash it still holds a tail that was never synced, which reads back as
    /// good records.
    pub(crate) fn open(path: &Path, sync: bool) -> io::Result<Self> {
        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let LogFile {
            meta,
            promise,
            voted,
            entries,
            length: pos,
        } = replay(&bytes)?;
        let pos = pos as usize;
        if pos < bytes.len() {
            file.set_len(pos as u64)?;
        }
        let mut log = Self {
            lengths: FileSync::open(path, pos as u64, sync)?,
            file,
            sync,
            meta,
            promise,
            voted,
            entries,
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

    /// Tells this file apart from any other opened at the same path.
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

    /// The number of entries.
    pub(crate) fn len(&self) -> u64 {
        self.entries.len() as u64
    }

    /// The entry at `index`, from 1.
    pub(crate) fn entry(&self, index: u64) -> Option<&LogEntry> {
        let i = usize::try_from(index.checked_sub(1)?).ok()?;
        self.entries.get(i)
    }

    /// The root at `index`, where index 0 is the empty tree.
    pub(crate) fn root_at(&self, index: u64) -> Option<u128> {
        self.entry(index).and_then(|e| e.root)
    }

    /// The epoch of the entry at `index`, 0 for index 0.
    pub(crate) fn epoch_at(&self, index: u64) -> Option<u64> {
        if index == 0 {
            Some(0)
        } else {
            self.entry(index).map(|e| e.epoch)
        }
    }

    /// The epoch of the last entry, 0 for an empty log.
    pub(crate) fn last_epoch(&self) -> u64 {
        self.entries.last().map_or(0, |e| e.epoch)
    }

    /// The last entry's root, `None` for the empty tree or an empty log.
    pub(crate) fn last_root(&self) -> Option<u128> {
        self.entries.last().and_then(|e| e.root)
    }

    pub(crate) fn entries(&self) -> &[LogEntry] {
        &self.entries
    }

    /// Removes every entry from `length + 1` on, then appends `entries`, which must
    /// continue the log, in one write.
    pub(crate) fn replace_from(&mut self, length: u64, entries: &[LogEntry]) -> io::Result<()> {
        debug_assert!(length <= self.len());
        let mut records = Vec::with_capacity(entries.len() + 1);
        if length < self.len() {
            records.push(Record::Truncate(length));
        }
        records.extend(entries.iter().copied().map(Record::Entry));
        if records.is_empty() {
            return Ok(());
        }
        self.write(&records)?;
        self.entries.truncate(length as usize);
        self.entries.extend_from_slice(entries);
        debug_assert!(
            self.entries
                .iter()
                .enumerate()
                .all(|(i, e)| e.index == i as u64 + 1)
        );
        Ok(())
    }

    /// Appends entries that continue the log.
    pub(crate) fn append(&mut self, entries: &[LogEntry]) -> io::Result<()> {
        self.replace_from(self.len(), entries)
    }
}

/// What a log file holds, as a member replays it at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogFile {
    pub(crate) meta: PartitionMeta,
    /// The highest epoch the member has promised.
    pub(crate) promise: u64,
    /// The highest epoch the member has voted in.
    pub(crate) voted: u64,
    pub(crate) entries: Vec<LogEntry>,
    /// The bytes the replay used: from the start of the file to the first record that
    /// is incomplete, damaged or does not fit.
    pub(crate) length: u64,
}

/// Replays the bytes of a log file. Fails with `InvalidData` if they do not begin with
/// a whole `Meta` record.
fn replay(bytes: &[u8]) -> io::Result<LogFile> {
    let Some((Record::Meta(meta), mut pos)) = parse(bytes, 0) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a log file without its partition's name and type",
        ));
    };
    let mut promise = 0;
    let mut voted = 0;
    let mut entries: Vec<LogEntry> = Vec::new();
    while let Some((record, next)) = parse(bytes, pos) {
        match record {
            Record::Promise(epoch) => promise = promise.max(epoch),
            Record::Vote(epoch) => {
                promise = promise.max(epoch);
                voted = voted.max(epoch);
            }
            Record::Entry(entry) if entry.index == entries.len() as u64 + 1 => {
                entries.push(entry);
            }
            Record::Truncate(length) if length <= entries.len() as u64 => {
                entries.truncate(length as usize);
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
        entries,
        length: pos as u64,
    })
}

/// The log file at `path` read without changing it, as a member would replay it, with
/// the bytes that replay used. `InvalidData` if it does not begin with a whole `Meta`
/// record.
pub(crate) fn read_file(path: &Path) -> io::Result<(LogFile, Vec<u8>)> {
    let mut bytes = std::fs::read(path)?;
    let log = replay(&bytes)?;
    bytes.truncate(log.length as usize);
    Ok((log, bytes))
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
    std::fs::rename(&tmp, path)
}

/// The promise and entries of the log file at `path`, read without changing it.
#[cfg(test)]
pub(crate) fn read(path: &Path) -> io::Result<(u64, Vec<LogEntry>)> {
    let bytes = std::fs::read(path)?;
    let mut pos = 0;
    let mut promise = 0;
    let mut entries: Vec<LogEntry> = Vec::new();
    while let Some((record, next)) = parse(&bytes, pos) {
        match record {
            Record::Meta(_) => {}
            Record::Promise(epoch) | Record::Vote(epoch) => promise = promise.max(epoch),
            Record::Entry(entry) if entry.index == entries.len() as u64 + 1 => entries.push(entry),
            Record::Truncate(length) if length <= entries.len() as u64 => {
                entries.truncate(length as usize);
            }
            _ => break,
        }
        pos = next;
    }
    Ok((promise, entries))
}

#[cfg(test)]
mod tests;
