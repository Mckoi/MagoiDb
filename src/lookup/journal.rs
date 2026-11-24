//! The lookup service's journal: every change to its durable state, appended to one
//! file and replayed when the service starts.
//!
//! ```text
//! record:  [payload length: u32] [checksum: u32] [payload]
//! payload: [kind: u8] [fields]
//! ```
//!
//! The checksum is CRC-32C over the payload. Replay stops at the first record that is
//! incomplete or fails its checksum, and cuts the file there: a record that was being
//! written when the service stopped never happened.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;

use crate::service::FileSync;
use crate::wire::{NodeId, PartitionMeta, Reader, WireError, Writer, crc32c};

/// One change to the lookup service's durable state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Record {
    /// Client ids below `upto` may have been issued.
    ClientIdsReserved { upto: u32 },
    /// A block was created on these servers.
    BlockCreated { block_id: u64, servers: Vec<NodeId> },
    /// A block left the open pool to be sealed, or a sealed block that no live server
    /// holds is sealed again.
    SealStarted { block_id: u64 },
    /// A block's sealed version, named by its length and checksum.
    Sealed {
        block_id: u64,
        length: u64,
        checksum: u32,
    },
    /// A server in the block's set holds the sealed version.
    CopyHeld { block_id: u64, server: NodeId },
    /// A server no longer holds the sealed version.
    CopyLost { block_id: u64, server: NodeId },
    /// `new`, which holds the sealed version, took the place of `old` in the set.
    ServerReplaced {
        block_id: u64,
        old: NodeId,
        new: NodeId,
    },
    /// A partition was created on these partition servers.
    PartitionCreated {
        partition_id: u64,
        meta: PartitionMeta,
        members: Vec<NodeId>,
    },
    /// A partition's epoch started. No epoch is used twice.
    EpochStarted { partition_id: u64, epoch: u64 },
    /// The primary of a partition's epoch was chosen.
    PrimaryAppointed {
        partition_id: u64,
        epoch: u64,
        primary: NodeId,
    },
}

const CLIENT_IDS_RESERVED: u8 = 1;
const BLOCK_CREATED: u8 = 2;
const SEAL_STARTED: u8 = 3;
const SEALED: u8 = 4;
const COPY_HELD: u8 = 5;
const COPY_LOST: u8 = 6;
const SERVER_REPLACED: u8 = 7;
const PARTITION_CREATED: u8 = 8;
const EPOCH_STARTED: u8 = 9;
const PRIMARY_APPOINTED: u8 = 10;

impl Record {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        match self {
            Record::ClientIdsReserved { upto } => {
                w.u8(CLIENT_IDS_RESERVED);
                w.u32(*upto);
            }
            Record::BlockCreated { block_id, servers } => {
                w.u8(BLOCK_CREATED);
                w.u64(*block_id);
                w.nodes(servers);
            }
            Record::SealStarted { block_id } => {
                w.u8(SEAL_STARTED);
                w.u64(*block_id);
            }
            Record::Sealed {
                block_id,
                length,
                checksum,
            } => {
                w.u8(SEALED);
                w.u64(*block_id);
                w.u64(*length);
                w.u32(*checksum);
            }
            Record::CopyHeld { block_id, server } => {
                w.u8(COPY_HELD);
                w.u64(*block_id);
                w.u64(server.0);
            }
            Record::CopyLost { block_id, server } => {
                w.u8(COPY_LOST);
                w.u64(*block_id);
                w.u64(server.0);
            }
            Record::ServerReplaced { block_id, old, new } => {
                w.u8(SERVER_REPLACED);
                w.u64(*block_id);
                w.u64(old.0);
                w.u64(new.0);
            }
            Record::PartitionCreated {
                partition_id,
                meta,
                members,
            } => {
                w.u8(PARTITION_CREATED);
                w.u64(*partition_id);
                meta.encode(&mut w);
                w.nodes(members);
            }
            Record::EpochStarted {
                partition_id,
                epoch,
            } => {
                w.u8(EPOCH_STARTED);
                w.u64(*partition_id);
                w.u64(*epoch);
            }
            Record::PrimaryAppointed {
                partition_id,
                epoch,
                primary,
            } => {
                w.u8(PRIMARY_APPOINTED);
                w.u64(*partition_id);
                w.u64(*epoch);
                w.u64(primary.0);
            }
        }
        w.into_bytes()
    }

    fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let mut r = Reader::new(bytes);
        let record = match r.u8()? {
            CLIENT_IDS_RESERVED => Record::ClientIdsReserved { upto: r.u32()? },
            BLOCK_CREATED => Record::BlockCreated {
                block_id: r.u64()?,
                servers: r.nodes()?,
            },
            SEAL_STARTED => Record::SealStarted { block_id: r.u64()? },
            SEALED => Record::Sealed {
                block_id: r.u64()?,
                length: r.u64()?,
                checksum: r.u32()?,
            },
            COPY_HELD => Record::CopyHeld {
                block_id: r.u64()?,
                server: NodeId(r.u64()?),
            },
            COPY_LOST => Record::CopyLost {
                block_id: r.u64()?,
                server: NodeId(r.u64()?),
            },
            SERVER_REPLACED => Record::ServerReplaced {
                block_id: r.u64()?,
                old: NodeId(r.u64()?),
                new: NodeId(r.u64()?),
            },
            PARTITION_CREATED => Record::PartitionCreated {
                partition_id: r.u64()?,
                meta: PartitionMeta::decode(&mut r)?,
                members: r.nodes()?,
            },
            EPOCH_STARTED => Record::EpochStarted {
                partition_id: r.u64()?,
                epoch: r.u64()?,
            },
            PRIMARY_APPOINTED => Record::PrimaryAppointed {
                partition_id: r.u64()?,
                epoch: r.u64()?,
                primary: NodeId(r.u64()?),
            },
            other => return Err(WireError::UnknownKind(other)),
        };
        r.finish()?;
        Ok(record)
    }
}

/// The journal file, open for appending.
///
/// Records are not synced as they are appended. The service syncs the journal in a
/// sync of its own, begun with [`begin_sync`](Self::begin_sync) and ended with
/// [`end_sync`](Self::end_sync), whose job syncs it through a second handle. The sync
/// at open goes through [`sync_whole`](Self::sync_whole).
#[derive(Debug)]
pub(crate) struct Journal {
    file: File,
    /// Its length, how much of it is durable (kept whether or not syncing is on), and
    /// its second handle.
    lengths: FileSync,
    sync: bool,
}

impl Journal {
    /// Opens the journal at `path`, creating it if it is missing, and returns it with
    /// every whole record in it. The file is cut after its last whole record, then
    /// synced, when `sync` is on: after a process crash it still holds a tail that was
    /// never synced, which reads back as good records.
    pub(crate) fn open(path: &Path, sync: bool) -> io::Result<(Self, Vec<Record>)> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;

        let mut records = Vec::new();
        let mut pos = 0;
        while let Some((record, next)) = parse(&bytes, pos) {
            records.push(record);
            pos = next;
        }
        if pos < bytes.len() {
            file.set_len(pos as u64)?;
        }
        let mut journal = Self {
            lengths: FileSync::open(path, pos as u64, sync)?,
            file,
            sync,
        };
        journal.sync_opened()?;
        Ok((journal, records))
    }

    /// The sync when the journal is opened.
    fn sync_opened(&mut self) -> io::Result<()> {
        #[cfg(test)]
        if crate::test_support::switches::skip_sync_at_open() {
            // Broken on purpose: the file is taken as synced, and is not.
            self.lengths.assume_synced();
            return Ok(());
        }
        self.sync_whole()
    }

    /// Makes the whole file durable now, if the journal syncs, through its own handle,
    /// and moves the synced length up to the file's length.
    pub(crate) fn sync_whole(&mut self) -> io::Result<()> {
        self.lengths.sync_whole(&self.file, self.sync)
    }

    /// Whether records were appended that no sync begun so far covers.
    pub(crate) fn has_unsynced(&self) -> bool {
        self.lengths.unsynced()
    }

    /// Begins a sync of what is appended now. Returns the handle its job syncs the
    /// file through (`None` inside when the journal does not sync), or `None` if all
    /// of it is durable already.
    pub(crate) fn begin_sync(&mut self) -> Option<Option<Arc<File>>> {
        self.lengths.begin().then(|| self.lengths.handle())
    }

    /// Ends the sync begun, with its job's result: moves the synced length up to what
    /// the sync covers, or marks the file failed.
    pub(crate) fn end_sync(&mut self, result: io::Result<()>) -> io::Result<()> {
        self.lengths.end(result)
    }

    /// Appends a record, without syncing. When this returns, the record is in the file.
    /// On failure the file is cut back to where it was, if that is possible.
    pub(crate) fn append(&mut self, record: &Record) -> io::Result<()> {
        let payload = record.encode();
        let mut bytes = Vec::with_capacity(8 + payload.len());
        bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&crc32c(&payload).to_le_bytes());
        bytes.extend_from_slice(&payload);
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
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    fn records() -> Vec<Record> {
        vec![
            Record::ClientIdsReserved { upto: 64 },
            Record::BlockCreated {
                block_id: 1,
                servers: vec![NodeId(1), NodeId(2), NodeId(3)],
            },
            Record::BlockCreated {
                block_id: 2,
                servers: vec![NodeId(2), NodeId(3), NodeId(1)],
            },
            Record::SealStarted { block_id: 1 },
            Record::ClientIdsReserved { upto: 128 },
            Record::Sealed {
                block_id: 1,
                length: 1 << 40,
                checksum: 0xfeed,
            },
            Record::CopyHeld {
                block_id: 1,
                server: NodeId(2),
            },
            Record::CopyLost {
                block_id: 1,
                server: NodeId(3),
            },
            Record::ServerReplaced {
                block_id: 1,
                old: NodeId(3),
                new: NodeId(9),
            },
            Record::PartitionCreated {
                partition_id: 1,
                meta: PartitionMeta {
                    name: "users-db".to_string(),
                    kind: "records".to_string(),
                    caps: crate::wire::TreeCaps {
                        max_leaf_size: 8,
                        max_branch_entries: 4,
                        max_root_entries: 4,
                    },
                },
                members: vec![NodeId(500), NodeId(501), NodeId(502)],
            },
            Record::EpochStarted {
                partition_id: 1,
                epoch: 1,
            },
            Record::PrimaryAppointed {
                partition_id: 1,
                epoch: 1,
                primary: NodeId(501),
            },
        ]
    }

    /// A journal opened again has synced what was appended before, even if nothing
    /// synced it then.
    #[test]
    fn opening_a_journal_syncs_it() {
        use crate::test_support::synced;
        let dir = TempDir::new("journal_sync_at_open");
        let path = dir.path().join("journal");
        let (mut journal, _) = Journal::open(&path, false).unwrap();
        for record in records() {
            journal.append(&record).unwrap();
        }
        assert!(journal.has_unsynced());
        assert_eq!(synced::get(&path), Some(0));
        let len = journal.lengths.len();
        drop(journal);
        let (journal, _) = Journal::open(&path, false).unwrap();
        assert!(!journal.has_unsynced());
        assert_eq!(synced::get(&path), Some(len));
    }

    #[test]
    fn records_replay_in_order() {
        let dir = TempDir::new("journal_replay");
        let path = dir.path().join("journal");
        {
            let (mut journal, replayed) = Journal::open(&path, false).unwrap();
            assert!(replayed.is_empty());
            for record in records() {
                journal.append(&record).unwrap();
            }
        }
        let (mut journal, replayed) = Journal::open(&path, true).unwrap();
        assert_eq!(replayed, records());
        journal
            .append(&Record::SealStarted { block_id: 2 })
            .unwrap();
        drop(journal);
        let (_, replayed) = Journal::open(&path, false).unwrap();
        assert_eq!(replayed.len(), records().len() + 1);
    }

    #[test]
    fn a_journal_cut_anywhere_replays_its_whole_records() {
        let dir = TempDir::new("journal_cut");
        let path = dir.path().join("journal");
        let mut ends = Vec::new();
        {
            let (mut journal, _) = Journal::open(&path, false).unwrap();
            for record in records() {
                journal.append(&record).unwrap();
                ends.push(journal.lengths.len());
            }
        }
        let whole = std::fs::read(&path).unwrap();
        for cut in 0..=whole.len() {
            std::fs::write(&path, &whole[..cut]).unwrap();
            let whole_records = ends.iter().filter(|&&end| end <= cut as u64).count();
            let (mut journal, replayed) = Journal::open(&path, false).unwrap();
            assert_eq!(replayed, records()[..whole_records], "cut at {cut}");
            // Appending after a cut makes a journal that replays cleanly.
            journal
                .append(&Record::SealStarted { block_id: 9 })
                .unwrap();
            drop(journal);
            let (_, replayed) = Journal::open(&path, false).unwrap();
            assert_eq!(replayed.len(), whole_records + 1, "cut at {cut}");
        }
    }

    #[test]
    fn a_damaged_record_ends_replay() {
        let dir = TempDir::new("journal_damaged");
        let path = dir.path().join("journal");
        {
            let (mut journal, _) = Journal::open(&path, false).unwrap();
            for record in records() {
                journal.append(&record).unwrap();
            }
        }
        let mut bytes = std::fs::read(&path).unwrap();
        // A byte of the second record's payload.
        bytes[13 + 9] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        let (_, replayed) = Journal::open(&path, false).unwrap();
        assert_eq!(replayed, records()[..1]);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 13);
    }
}
