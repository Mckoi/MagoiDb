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

use crate::service::{FileSync, names};
use crate::wire::{
    KeptSnapshot, NodeId, PartitionMeta, Reader, Retention, Time, WireError, Writer, crc32c,
};

/// One change to the lookup service's durable state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Record {
    /// Client ids below `upto` may have been issued.
    ClientIdsReserved { upto: u32 },
    /// A block of `group`, or of none, was created on these servers at `at`.
    BlockCreated {
        block_id: u64,
        group: u32,
        at: Time,
        servers: Vec<NodeId>,
    },
    /// A block left the open pool to be sealed, or a sealed block that no live server
    /// holds is sealed again.
    SealStarted { block_id: u64 },
    /// A server of the block's set had frozen it by `at`, so no write to it can count any
    /// more.
    BlockClosed { block_id: u64, at: Time },
    /// The line of `group` was set at `at` (see [`line`](super::line)).
    LinePicked { group: u32, line: u64, at: Time },
    /// A block's sealed version, named by its length and checksum. A block has a new one
    /// each time it is rewritten.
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
    /// A block was deleted because no version uses anything in it. Its id is never used
    /// again.
    Freed { block_id: u64 },
    /// A partition was created on these partition servers.
    PartitionCreated {
        partition_id: u64,
        meta: PartitionMeta,
        members: Vec<NodeId>,
        retention: Retention,
    },
    /// The retention of a partition was set, or that of the partitions made after this
    /// record if it names none.
    RetentionSet {
        partition_id: Option<u64>,
        retention: Retention,
    },
    /// The partition's versions before `cut` are not to be kept any more, but for its
    /// snapshots. Those of `added` join them, and those with an index below `drop_before` go.
    CutMoved {
        partition_id: u64,
        cut: u64,
        added: Vec<KeptSnapshot>,
        drop_before: u64,
    },
    /// A partition's epoch started. No epoch is used twice.
    EpochStarted { partition_id: u64, epoch: u64 },
    /// The primary of a partition's epoch was chosen.
    PrimaryAppointed {
        partition_id: u64,
        epoch: u64,
        primary: NodeId,
    },
    /// A block's set, whole, in place of the one before: only a reshape writes it.
    /// Holders no longer in the set are dropped.
    BlockServers { block_id: u64, servers: Vec<NodeId> },
    /// A partition's members, whole, in place of the ones before: only a reshape
    /// writes it.
    PartitionMembers {
        partition_id: u64,
        members: Vec<NodeId>,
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
const BLOCK_SERVERS: u8 = 11;
const PARTITION_MEMBERS: u8 = 12;
const BLOCK_CLOSED: u8 = 13;
const LINE_PICKED: u8 = 14;
const FREED: u8 = 15;
const RETENTION_SET: u8 = 16;
const CUT_MOVED: u8 = 17;

impl Record {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        match self {
            Record::ClientIdsReserved { upto } => {
                w.u8(CLIENT_IDS_RESERVED);
                w.u32(*upto);
            }
            Record::BlockCreated {
                block_id,
                group,
                at,
                servers,
            } => {
                w.u8(BLOCK_CREATED);
                w.u64(*block_id);
                w.u32(*group);
                w.u64(at.0);
                w.nodes(servers);
            }
            Record::SealStarted { block_id } => {
                w.u8(SEAL_STARTED);
                w.u64(*block_id);
            }
            Record::BlockClosed { block_id, at } => {
                w.u8(BLOCK_CLOSED);
                w.u64(*block_id);
                w.u64(at.0);
            }
            Record::LinePicked { group, line, at } => {
                w.u8(LINE_PICKED);
                w.u32(*group);
                w.u64(*line);
                w.u64(at.0);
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
            Record::Freed { block_id } => {
                w.u8(FREED);
                w.u64(*block_id);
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
                retention,
            } => {
                w.u8(PARTITION_CREATED);
                w.u64(*partition_id);
                meta.encode(&mut w);
                w.nodes(members);
                retention.encode(&mut w);
            }
            Record::RetentionSet {
                partition_id,
                retention,
            } => {
                w.u8(RETENTION_SET);
                w.option_u64(*partition_id);
                retention.encode(&mut w);
            }
            Record::CutMoved {
                partition_id,
                cut,
                added,
                drop_before,
            } => {
                w.u8(CUT_MOVED);
                w.u64(*partition_id);
                w.u64(*cut);
                w.u64(*drop_before);
                KeptSnapshot::encode_all(added, &mut w);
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
            Record::BlockServers { block_id, servers } => {
                w.u8(BLOCK_SERVERS);
                w.u64(*block_id);
                w.nodes(servers);
            }
            Record::PartitionMembers {
                partition_id,
                members,
            } => {
                w.u8(PARTITION_MEMBERS);
                w.u64(*partition_id);
                w.nodes(members);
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
                group: r.u32()?,
                at: Time(r.u64()?),
                servers: r.nodes()?,
            },
            SEAL_STARTED => Record::SealStarted { block_id: r.u64()? },
            BLOCK_CLOSED => Record::BlockClosed {
                block_id: r.u64()?,
                at: Time(r.u64()?),
            },
            LINE_PICKED => Record::LinePicked {
                group: r.u32()?,
                line: r.u64()?,
                at: Time(r.u64()?),
            },
            SEALED => Record::Sealed {
                block_id: r.u64()?,
                length: r.u64()?,
                checksum: r.u32()?,
            },
            FREED => Record::Freed { block_id: r.u64()? },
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
                retention: Retention::decode(&mut r)?,
            },
            RETENTION_SET => Record::RetentionSet {
                partition_id: r.option_u64()?,
                retention: Retention::decode(&mut r)?,
            },
            CUT_MOVED => Record::CutMoved {
                partition_id: r.u64()?,
                cut: r.u64()?,
                drop_before: r.u64()?,
                added: KeptSnapshot::decode_all(&mut r)?,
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
            BLOCK_SERVERS => Record::BlockServers {
                block_id: r.u64()?,
                servers: r.nodes()?,
            },
            PARTITION_MEMBERS => Record::PartitionMembers {
                partition_id: r.u64()?,
                members: r.nodes()?,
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
    /// never synced, which reads back as good records. The journal's name is made durable
    /// at every open, since a process may have died after creating it and before that.
    pub(crate) fn open(path: &Path, sync: bool) -> io::Result<(Self, Vec<Record>)> {
        let created = !path.try_exists()?;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        if created {
            names::created(path);
        }
        names::sync_dir(names::dir_of(path), sync)?;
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

    /// The journal at `path` opened only to read, with every whole record in it: the
    /// file is not cut, not synced, and cannot be appended to.
    pub(crate) fn read_only(path: &Path) -> io::Result<(Self, Vec<Record>)> {
        let (records, bytes) = read(path)?;
        let file = OpenOptions::new().read(true).open(path)?;
        let journal = Self {
            lengths: FileSync::open(path, bytes.len() as u64, false)?,
            file,
            sync: false,
        };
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
        let bytes = framed(record);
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

/// A record as the journal holds it: its length, its checksum and its payload.
pub(crate) fn framed(record: &Record) -> Vec<u8> {
    let payload = record.encode();
    let mut bytes = Vec::with_capacity(8 + payload.len());
    bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&crc32c(&payload).to_le_bytes());
    bytes.extend_from_slice(&payload);
    bytes
}

/// The journal at `path` read without changing it: its whole records, and the bytes
/// that hold them, which end before the first record that is incomplete or damaged.
/// A missing file is an empty journal.
pub(crate) fn read(path: &Path) -> io::Result<(Vec<Record>, Vec<u8>)> {
    let mut bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(err) => return Err(err),
    };
    let mut records = Vec::new();
    let mut pos = 0;
    while let Some((record, next)) = parse(&bytes, pos) {
        records.push(record);
        pos = next;
    }
    bytes.truncate(pos);
    Ok((records, bytes))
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
mod tests;
