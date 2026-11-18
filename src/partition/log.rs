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
/// at its sync point, through [`sync_whole`](Self::sync_whole), the one place the
/// synced length moves.
#[derive(Debug)]
pub(crate) struct Log {
    /// For the tests' record of synced lengths.
    #[cfg_attr(not(test), allow(dead_code))]
    path: PathBuf,
    file: File,
    /// The file's length: where the next record goes.
    len: u64,
    /// How much of the file is known to be durable. Kept whether or not syncing is on.
    synced: u64,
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
            path: path.to_path_buf(),
            file,
            len: bytes.len() as u64,
            synced: 0,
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
        let Some((Record::Meta(meta), mut pos)) = parse(&bytes, 0) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "a log file without its partition's name and type",
            ));
        };
        let mut promise = 0;
        let mut voted = 0;
        let mut entries: Vec<LogEntry> = Vec::new();
        while let Some((record, next)) = parse(&bytes, pos) {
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
        if pos < bytes.len() {
            file.set_len(pos as u64)?;
        }
        let mut log = Self {
            path: path.to_path_buf(),
            file,
            len: pos as u64,
            synced: 0,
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
            self.synced = self.len;
            return Ok(());
        }
        self.sync_whole()
    }

    /// Makes the whole file durable, if the log syncs, and moves the synced length up
    /// to the file's length. The one place the synced length moves.
    pub(crate) fn sync_whole(&mut self) -> io::Result<()> {
        if self.sync {
            self.file.sync_data()?;
        }
        self.synced = self.len;
        #[cfg(test)]
        crate::test_support::synced::set(&self.path, self.synced);
        Ok(())
    }

    /// Whether records were written since the last sync.
    pub(crate) fn has_unsynced(&self) -> bool {
        self.synced < self.len
    }

    /// Appends records, without syncing. When this returns, they are in the file. On
    /// failure the file is cut back to where it was, if that is possible.
    fn write(&mut self, records: &[Record]) -> io::Result<()> {
        let mut bytes = Vec::new();
        for record in records {
            record.encode(&mut bytes);
        }
        let written = self
            .file
            .seek(SeekFrom::Start(self.len))
            .and_then(|_| self.file.write_all(&bytes));
        if let Err(err) = written {
            let _ = self.file.set_len(self.len);
            return Err(err);
        }
        self.len += bytes.len() as u64;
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
mod tests {
    use super::*;
    use crate::test_support::TempDir;
    use crate::wire::TreeCaps;

    fn meta() -> PartitionMeta {
        PartitionMeta {
            name: "users-db".to_string(),
            kind: "records".to_string(),
            caps: TreeCaps {
                max_leaf_size: 8,
                max_branch_entries: 4,
                max_root_entries: 4,
            },
        }
    }

    fn entry(index: u64, epoch: u64) -> LogEntry {
        LogEntry {
            index,
            epoch,
            commit_id: if index.is_multiple_of(3) {
                0
            } else {
                (7 << 32) | index
            },
            root: (!index.is_multiple_of(4)).then_some(u128::from(index) << 70),
        }
    }

    /// A log opened again has synced what was written before, even if nothing synced it
    /// then. A new log is synced as it is created.
    #[test]
    fn opening_a_log_syncs_it() {
        use crate::test_support::synced;
        let dir = TempDir::new("log_sync_at_open");
        let path = dir.path().join("log");
        let mut log = Log::create(&path, meta(), false).unwrap();
        assert_eq!(synced::get(&path), Some(log.len));
        log.append(&[entry(1, 1), entry(2, 1)]).unwrap();
        assert!(log.vote(2).unwrap());
        assert!(log.has_unsynced());
        let len = log.len;
        assert!(synced::get(&path).unwrap() < len);
        drop(log);
        let log = Log::open(&path, false).unwrap();
        assert!(!log.has_unsynced());
        assert_eq!(synced::get(&path), Some(len));
    }

    /// Writes a log with a promise, a vote, entries and a truncation, and returns the file
    /// length after each record with what the log held then.
    fn write_sample(path: &Path) -> Vec<(u64, u64, Vec<LogEntry>)> {
        let mut log = Log::create(path, meta(), false).unwrap();
        let mut states = vec![(log.len, 0, Vec::new())];
        let mut note = |log: &Log| states.push((log.len, log.promise, log.entries.clone()));
        log.set_promise(1).unwrap();
        note(&log);
        for i in 1..=4 {
            log.append(&[entry(i, 1)]).unwrap();
            note(&log);
        }
        assert!(log.vote(2).unwrap());
        note(&log);
        // A conflict at 3: a truncation and two entries in one write, which replay as
        // three records.
        log.replace_from(2, &[entry(3, 2), entry(4, 2)]).unwrap();
        states.push((log.len, log.promise, log.entries.clone()));
        log.append(&[entry(5, 2), entry(6, 2)]).unwrap();
        states.push((log.len, log.promise, log.entries.clone()));
        states
    }

    #[test]
    fn replay_gives_back_the_entries_and_the_promise() {
        let dir = TempDir::new("log_replay");
        let path = dir.path().join("p.log");
        let states = write_sample(&path);
        let log = Log::open(&path, true).unwrap();
        let (_, promise, entries) = states.last().unwrap();
        assert_eq!(log.meta(), &meta());
        assert_eq!(log.promise(), *promise);
        assert_eq!(log.entries(), &entries[..]);
        assert_eq!(log.last_epoch(), 2);
        assert_eq!(log.epoch_at(0), Some(0));
        assert_eq!(log.root_at(5), entry(5, 2).root);
        // The truncation was honoured: entry 3 is the later one.
        assert_eq!(log.entry(3), Some(&entry(3, 2)));
        assert_eq!(log.entry(7), None);
        assert_eq!(log.entry(0), None);
    }

    #[test]
    fn a_file_cut_anywhere_recovers_to_its_last_whole_record() {
        let dir = TempDir::new("log_cut");
        let path = dir.path().join("p.log");
        let states = write_sample(&path);
        let whole = std::fs::read(&path).unwrap();
        // Every record boundary, and what the log held there. A write of several
        // records cut between them keeps the ones before the cut.
        let mut ends: Vec<(u64, u64, Vec<LogEntry>)> = Vec::new();
        let mut pos = 0;
        let mut promise = 0;
        let mut entries: Vec<LogEntry> = Vec::new();
        while let Some((record, next)) = parse(&whole, pos) {
            match record {
                Record::Meta(_) => {}
                Record::Promise(e) | Record::Vote(e) => promise = e,
                Record::Entry(e) => entries.push(e),
                Record::Truncate(n) => entries.truncate(n as usize),
            }
            pos = next;
            ends.push((pos as u64, promise, entries.clone()));
        }
        assert_eq!(ends.last().unwrap(), states.last().unwrap());
        for cut in 0..=whole.len() {
            std::fs::write(&path, &whole[..cut]).unwrap();
            match Log::open(&path, false) {
                Ok(mut log) => {
                    let (len, promise, entries) = ends
                        .iter()
                        .rev()
                        .find(|(end, _, _)| *end <= cut as u64)
                        .unwrap();
                    assert_eq!(log.len, *len, "cut at {cut}");
                    assert_eq!(log.promise(), *promise, "cut at {cut}");
                    assert_eq!(log.entries(), &entries[..], "cut at {cut}");
                    // Appending after a cut makes a log that replays cleanly.
                    let next = log.len() + 1;
                    log.append(&[entry(next, 9)]).unwrap();
                    drop(log);
                    let log = Log::open(&path, false).unwrap();
                    assert_eq!(log.len(), next, "cut at {cut}");
                }
                Err(err) => {
                    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
                    assert!(cut < ends[0].0 as usize, "cut at {cut}");
                }
            }
        }
    }

    /// A member votes once in each epoch, and its votes survive a restart. A promise
    /// is not a vote, and no vote is given below a promise.
    #[test]
    fn a_member_votes_once_in_each_epoch() {
        let dir = TempDir::new("log_vote");
        let path = dir.path().join("p.log");
        let mut log = Log::create(&path, meta(), false).unwrap();
        assert!(log.vote(1).unwrap());
        assert!(!log.vote(1).unwrap());
        log.set_promise(2).unwrap();
        assert!(log.vote(2).unwrap());
        log.set_promise(4).unwrap();
        assert!(!log.vote(3).unwrap());
        assert_eq!(log.promise(), 4);
        drop(log);
        let mut log = Log::open(&path, false).unwrap();
        assert_eq!(log.promise(), 4);
        assert!(!log.vote(2).unwrap());
        assert!(log.vote(4).unwrap());
        drop(log);
        let mut log = Log::open(&path, false).unwrap();
        assert!(!log.vote(4).unwrap());
        assert!(log.vote(5).unwrap());
    }

    #[test]
    fn a_record_that_does_not_fit_ends_replay() {
        let dir = TempDir::new("log_misfit");
        let path = dir.path().join("p.log");
        let mut log = Log::create(&path, meta(), false).unwrap();
        log.append(&[entry(1, 1)]).unwrap();
        // An entry out of place, written by hand.
        log.write(&[Record::Entry(entry(3, 1))]).unwrap();
        log.write(&[Record::Promise(4)]).unwrap();
        drop(log);
        let log = Log::open(&path, false).unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log.promise(), 0);
    }
}
