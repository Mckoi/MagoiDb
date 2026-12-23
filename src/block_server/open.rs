//! The open block file: a header, then entries appended in the order they arrive.
//!
//! ```text
//! header:  [magic: 4 bytes] [version: u16] [flags: u16] [block_id: u64] [group: u32]
//! entry:   [client_id: u32] [seq: u32] [length: u32] [checksum: u32] [bytes]
//! ```
//!
//! The checksum is the allocation's checksum: CRC-32C over its whole id (block_id
//! included), its length and its bytes. An index in memory maps each `(client_id,
//! seq)` to its entry. Bit 0 of the flags marks the block frozen: it takes no new
//! allocations, because it is being sealed. Bit 1 marks it incomplete: it may lack
//! allocations this server acknowledged, because it was created by a freeze after the
//! server lost the block, or damage was found in it. After a crash,
//! [`OpenBlock::recover`] rebuilds the index and truncates the file at the first entry
//! that is incomplete or fails its checksum.
//!
//! A group is a set of partitions that share block files. Only the partitions of the
//! block's group may write to it. Two kinds of file do not know their group and hold
//! `UNKNOWN_GROUP`. A block created by a freeze takes no writes, so it needs none. A file
//! torn while it was created takes the group of the first client that names one.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;

use crate::service::{FileSync, names};
use crate::wire::{AllocId, allocation_checksum, chunk};

const MAGIC: [u8; 4] = *b"DBOB";
const VERSION: u16 = 1;
const FROZEN: u16 = 1;
const INCOMPLETE: u16 = 2;

/// The bytes before the first entry.
pub(crate) const HEADER_LEN: u64 = 20;

/// The group of a block whose own is not known.
pub(crate) const UNKNOWN_GROUP: u32 = u32::MAX;

/// The offset of the group in the header.
const GROUP_AT: usize = 16;

/// The bytes before an entry's allocation bytes.
pub(crate) const ENTRY_HEADER_LEN: u64 = 16;

/// Where one allocation lies in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Entry {
    /// The offset of the allocation's bytes, just after the entry header.
    pub(crate) offset: u64,
    pub(crate) length: u32,
    pub(crate) checksum: u32,
}

/// An open block: its file, kept open, and its index.
///
/// Appends are not synced as they are made. The server syncs every file appended to
/// in a sync of its own, begun with [`begin_sync`](Self::begin_sync) and ended with
/// [`end_sync`](Self::end_sync), whose job syncs the file through a second handle.
/// Syncs in handlers and at open go through [`sync_whole`](Self::sync_whole).
#[derive(Debug)]
pub(crate) struct OpenBlock {
    block_id: u64,
    file: File,
    /// Its length, how much of it is durable (by the last sync, or by the sync when
    /// the file was created or opened, kept whether or not syncing is on), and its
    /// second handle.
    sync: FileSync,
    index: HashMap<(u32, u32), Entry>,
    group: u32,
    frozen: bool,
    incomplete: bool,
}

impl OpenBlock {
    /// Creates the file for an empty block of `group`, incomplete if this server may
    /// have held the block before. Fails if the file exists. The incomplete mark is in the
    /// header's one write, so no crash leaves the block without it. The file is synced;
    /// its name is durable only once the caller has synced the directory.
    pub(crate) fn create(
        path: &Path,
        block_id: u64,
        group: u32,
        incomplete: bool,
        sync: bool,
    ) -> io::Result<Self> {
        let flags = if incomplete { INCOMPLETE } else { 0 };
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        names::created(path);
        if let Err(err) = file.write_all(&header(block_id, flags, group)) {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(err);
        }
        // A new file is synced as it is created.
        let block = Self::new(
            path,
            block_id,
            file,
            HEADER_LEN,
            HashMap::new(),
            (flags, group),
            sync,
        )
        .and_then(|mut block| block.sync_whole(sync).map(|()| block));
        if block.is_err() {
            let _ = std::fs::remove_file(path);
        }
        block
    }

    fn new(
        path: &Path,
        block_id: u64,
        file: File,
        len: u64,
        index: HashMap<(u32, u32), Entry>,
        (flags, group): (u16, u32),
        sync: bool,
    ) -> io::Result<Self> {
        Ok(Self {
            block_id,
            file,
            sync: FileSync::open(path, len, sync)?,
            index,
            group,
            frozen: flags & FROZEN != 0,
            incomplete: flags & INCOMPLETE != 0,
        })
    }

    /// Opens the file of a block after a restart. Rebuilds the index and cuts the file
    /// at the first entry that is incomplete or fails its checksum. A file too short to
    /// hold its header was torn while being created, and is made an empty block again.
    /// Then it syncs the file, when `sync` is on: after a process crash the file still
    /// holds a tail that was never synced, which reads back as good entries, and a
    /// resent write of one of them is answered from the index with nothing appended.
    ///
    /// Any cut marks the block incomplete. A torn append looks like a damaged length
    /// field that runs past the end of the file, and that damage may cut acknowledged
    /// allocations, so the two are not told apart. A file torn while being created may
    /// have been meant to be incomplete, so it is made incomplete too. Its group is lost,
    /// and the first client that names one sets it.
    pub(crate) fn recover(path: &Path, block_id: u64, sync: bool) -> io::Result<Self> {
        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;

        if (bytes.len() as u64) < HEADER_LEN {
            file.set_len(0)?;
            file.seek(SeekFrom::Start(0))?;
            file.write_all(&header(block_id, INCOMPLETE, UNKNOWN_GROUP))?;
            let mut block = Self::new(
                path,
                block_id,
                file,
                HEADER_LEN,
                HashMap::new(),
                (INCOMPLETE, UNKNOWN_GROUP),
                sync,
            )?;
            block.sync_opened(sync)?;
            return Ok(block);
        }
        let (flags, group) = read_header(path, block_id, &bytes)?;

        let mut index = HashMap::new();
        let mut pos = HEADER_LEN as usize;
        let damaged = loop {
            match parse_entry(block_id, &bytes, pos) {
                Some((client_id, seq, entry)) => {
                    // A valid file never repeats an id, so a repeat is damage.
                    if index.contains_key(&(client_id, seq)) {
                        break true;
                    }
                    index.insert((client_id, seq), entry);
                    pos = (entry.offset + u64::from(entry.length)) as usize;
                }
                None => break pos < bytes.len(),
            }
        };

        let mut flags = flags;
        if damaged {
            flags |= INCOMPLETE;
            file.seek(SeekFrom::Start(6))?;
            file.write_all(&flags.to_le_bytes())?;
        }
        if pos < bytes.len() || damaged {
            file.set_len(pos as u64)?;
        }
        let mut block = Self::new(
            path,
            block_id,
            file,
            pos as u64,
            index,
            (flags, group),
            sync,
        )?;
        block.sync_opened(sync)?;
        Ok(block)
    }

    /// The sync when a file is opened.
    fn sync_opened(&mut self, sync: bool) -> io::Result<()> {
        #[cfg(test)]
        if crate::test_support::switches::skip_sync_at_open() {
            // Broken on purpose: the file is taken as synced, and is not.
            self.sync.assume_synced();
            return Ok(());
        }
        self.sync_whole(sync)
    }

    /// Makes the whole file durable now, if `sync` is on, through the block's own
    /// handle, and moves the synced length up to the file's length. For the syncs in
    /// handlers and at open.
    ///
    /// Once a sync of the file has failed, every later one fails too: after a failed
    /// `fsync`, a later one can succeed although the data written before was lost.
    pub(crate) fn sync_whole(&mut self, sync: bool) -> io::Result<()> {
        self.sync.sync_whole(&self.file, sync)
    }

    /// Begins a sync of what is appended now. Returns the handle its job syncs the
    /// file through (`None` inside with syncing off), or `None` if all of it is
    /// durable already.
    pub(crate) fn begin_sync(&mut self) -> Option<Option<Arc<File>>> {
        self.sync.begin().then(|| self.sync.handle())
    }

    /// Ends the sync begun, with its job's result for this file: moves the synced
    /// length up to what the sync covers, or marks the file failed.
    pub(crate) fn end_sync(&mut self, result: io::Result<()>) -> io::Result<()> {
        self.sync.end(result)
    }

    /// Tells this file apart from any other opened at the same path, so that a sync
    /// that ends after the block was dropped and created again leaves the new one be.
    pub(crate) fn sync_id(&self) -> u64 {
        self.sync.id()
    }

    /// How much of the file is known to be durable.
    pub(crate) fn synced(&self) -> u64 {
        self.sync.synced()
    }

    /// Whether the block belongs to `group`. A block that does not know its group takes
    /// `group` as its own, and writes it to the file and syncs it. A frozen one does not:
    /// it takes no writes, so any group will do.
    pub(crate) fn is_of(&mut self, group: u32, sync: bool) -> io::Result<bool> {
        if self.group == UNKNOWN_GROUP {
            if self.frozen {
                return Ok(true);
            }
            self.file.seek(SeekFrom::Start(GROUP_AT as u64))?;
            self.file.write_all(&group.to_le_bytes())?;
            self.sync_whole(sync)?;
            self.group = group;
        }
        Ok(self.group == group)
    }

    pub(crate) fn is_frozen(&self) -> bool {
        self.frozen
    }

    /// Whether the block may lack allocations this server acknowledged.
    pub(crate) fn is_incomplete(&self) -> bool {
        self.incomplete
    }

    /// Marks the block frozen, in the file as well, so that it stays frozen after a
    /// restart. The flag write syncs the whole file, appends before it included.
    pub(crate) fn freeze(&mut self, sync: bool) -> io::Result<()> {
        if self.frozen {
            return Ok(());
        }
        self.write_flags(FROZEN)?;
        self.sync_whole(sync)?;
        self.frozen = true;
        Ok(())
    }

    /// Writes the flags held now, with `adding`, without syncing.
    fn write_flags(&mut self, adding: u16) -> io::Result<()> {
        let mut flags = adding;
        if self.frozen {
            flags |= FROZEN;
        }
        if self.incomplete {
            flags |= INCOMPLETE;
        }
        self.file.seek(SeekFrom::Start(6))?;
        self.file.write_all(&flags.to_le_bytes())
    }

    /// The ids, within the block, of every allocation it holds, in order.
    pub(crate) fn local_ids(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .index
            .keys()
            .map(|&(client_id, seq)| (u64::from(client_id) << 32) | u64::from(seq))
            .collect();
        ids.sort_unstable();
        ids
    }

    /// The bytes its allocations will take in the sealed file's chunks.
    pub(crate) fn stored_bytes(&self) -> u64 {
        let lengths = self.index.values().map(|e| u64::from(e.length));
        lengths.map(|len| len + chunk::PER_ALLOCATION).sum()
    }

    /// The file's length in bytes.
    pub(crate) fn len(&self) -> u64 {
        self.sync.len()
    }

    pub(crate) fn get(&self, client_id: u32, seq: u32) -> Option<Entry> {
        self.index.get(&(client_id, seq)).copied()
    }

    /// The file's length after appending an allocation of `n` bytes.
    pub(crate) fn len_with(&self, n: usize) -> u64 {
        self.len() + ENTRY_HEADER_LEN + n as u64
    }

    /// Appends an allocation whose checksum the caller has checked, without syncing.
    /// On failure the file is cut back to where it was, if that is possible, and the
    /// index is unchanged.
    pub(crate) fn append(
        &mut self,
        client_id: u32,
        seq: u32,
        checksum: u32,
        bytes: &[u8],
    ) -> io::Result<()> {
        debug_assert!(!self.index.contains_key(&(client_id, seq)));
        let mut entry = Vec::with_capacity(ENTRY_HEADER_LEN as usize + bytes.len());
        entry.extend_from_slice(&client_id.to_le_bytes());
        entry.extend_from_slice(&seq.to_le_bytes());
        entry.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        entry.extend_from_slice(&checksum.to_le_bytes());
        entry.extend_from_slice(bytes);

        let len = self.len();
        let written = self
            .file
            .seek(SeekFrom::Start(len))
            .and_then(|_| self.file.write_all(&entry));
        if let Err(err) = written {
            // Never below what a sync in flight covers, which was noted before.
            let _ = self.file.set_len(len);
            return Err(err);
        }
        self.index.insert(
            (client_id, seq),
            Entry {
                offset: len + ENTRY_HEADER_LEN,
                length: bytes.len() as u32,
                checksum,
            },
        );
        self.sync.set_len(len + entry.len() as u64);
        Ok(())
    }

    /// Takes an allocation found damaged out of the index, so the block no longer
    /// lists it or offers it to a seal, and marks the block incomplete. The mark is
    /// in memory at once, and in the file when it is next synced.
    pub(crate) fn mark_damaged(&mut self, client_id: u32, seq: u32) {
        self.index.remove(&(client_id, seq));
        self.incomplete = true;
        let _ = self.write_flags(INCOMPLETE);
    }

    /// Reads an allocation's bytes as they are stored, without checking them.
    pub(crate) fn read(&mut self, entry: Entry) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0; entry.length as usize];
        self.file.seek(SeekFrom::Start(entry.offset))?;
        self.file.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    /// Reads an allocation and checks it against its checksum. `None` if the block
    /// does not hold it, or holds it damaged. A damaged allocation is taken out of the
    /// index, so the block no longer lists it or offers it to a seal, and the block is
    /// marked incomplete.
    pub(crate) fn read_checked(&mut self, client_id: u32, seq: u32) -> io::Result<Option<Vec<u8>>> {
        let Some(entry) = self.get(client_id, seq) else {
            return Ok(None);
        };
        let bytes = self.read(entry)?;
        let id = AllocId {
            block_id: self.block_id,
            client_id,
            seq,
        };
        if allocation_checksum(id, &bytes) != entry.checksum {
            self.mark_damaged(client_id, seq);
            return Ok(None);
        }
        Ok(Some(bytes))
    }
}

/// One allocation of an open block's file, as [`read_file`] finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileEntry {
    pub(crate) client_id: u32,
    pub(crate) seq: u32,
    pub(crate) checksum: u32,
    pub(crate) bytes: Vec<u8>,
}

/// What an open block's file holds, as [`OpenBlock::recover`] would find it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OpenFile {
    pub(crate) group: u32,
    pub(crate) frozen: bool,
    /// Marked incomplete, or found cut or damaged, which recovery would mark.
    pub(crate) incomplete: bool,
    /// Every whole allocation before the first that is incomplete, damaged or repeated,
    /// in the order they were appended.
    pub(crate) entries: Vec<FileEntry>,
}

/// Reads the open file of block `block_id` at `path` without changing it, as
/// [`OpenBlock::recover`] would: a file too short for its header is an empty block,
/// marked incomplete; one with a bad header is `InvalidData`.
pub(crate) fn read_file(path: &Path, block_id: u64) -> io::Result<OpenFile> {
    let bytes = std::fs::read(path)?;
    if (bytes.len() as u64) < HEADER_LEN {
        return Ok(OpenFile {
            group: UNKNOWN_GROUP,
            frozen: false,
            incomplete: true,
            entries: Vec::new(),
        });
    }
    let (flags, group) = read_header(path, block_id, &bytes)?;
    let mut seen = std::collections::HashSet::new();
    let mut entries = Vec::new();
    let mut pos = HEADER_LEN as usize;
    while let Some((client_id, seq, entry)) = parse_entry(block_id, &bytes, pos) {
        if !seen.insert((client_id, seq)) {
            break;
        }
        let start = entry.offset as usize;
        entries.push(FileEntry {
            client_id,
            seq,
            checksum: entry.checksum,
            bytes: bytes[start..start + entry.length as usize].to_vec(),
        });
        pos = start + entry.length as usize;
    }
    Ok(OpenFile {
        group,
        frozen: flags & FROZEN != 0,
        incomplete: flags & INCOMPLETE != 0 || pos < bytes.len(),
        entries,
    })
}

/// Writes a new open file for block `block_id` at `path`, holding `file`'s entries in
/// order, with its group and flags, synced. Fails if the file exists.
pub(crate) fn write_file(path: &Path, block_id: u64, file: &OpenFile) -> io::Result<()> {
    let mut flags = 0;
    if file.frozen {
        flags |= FROZEN;
    }
    if file.incomplete {
        flags |= INCOMPLETE;
    }
    let mut bytes = header(block_id, flags, file.group).to_vec();
    for e in &file.entries {
        bytes.extend_from_slice(&e.client_id.to_le_bytes());
        bytes.extend_from_slice(&e.seq.to_le_bytes());
        bytes.extend_from_slice(&(e.bytes.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&e.checksum.to_le_bytes());
        bytes.extend_from_slice(&e.bytes);
    }
    let mut out = OpenOptions::new().write(true).create_new(true).open(path)?;
    names::created(path);
    out.write_all(&bytes)?;
    out.sync_all()
}

/// The bytes of an open file holding `file`'s entries.
pub(crate) fn file_len(file: &OpenFile) -> u64 {
    let entry = |e: &FileEntry| ENTRY_HEADER_LEN + e.bytes.len() as u64;
    HEADER_LEN + file.entries.iter().map(entry).sum::<u64>()
}

/// Reads the flags and the group from the header at the start of `bytes`, which must hold
/// at least `HEADER_LEN` bytes. Fails with `InvalidData` if it is not the header of
/// `block_id`. `path` names the file in the error.
fn read_header(path: &Path, block_id: u64, bytes: &[u8]) -> io::Result<(u16, u32)> {
    let flags = u16::from_le_bytes([bytes[6], bytes[7]]);
    let group = bytes[GROUP_AT..HEADER_LEN as usize]
        .try_into()
        .expect("four bytes");
    let group = u32::from_le_bytes(group);
    if bytes[..HEADER_LEN as usize] != header(block_id, flags, group)
        || flags & !(FROZEN | INCOMPLETE) != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} has a bad header", path.display()),
        ));
    }
    Ok((flags, group))
}

fn header(block_id: u64, flags: u16, group: u32) -> [u8; HEADER_LEN as usize] {
    let mut out = [0u8; HEADER_LEN as usize];
    out[..4].copy_from_slice(&MAGIC);
    out[4..6].copy_from_slice(&VERSION.to_le_bytes());
    out[6..8].copy_from_slice(&flags.to_le_bytes());
    out[8..16].copy_from_slice(&block_id.to_le_bytes());
    out[GROUP_AT..].copy_from_slice(&group.to_le_bytes());
    out
}

/// The whole, valid entry at `pos`, if there is one.
fn parse_entry(block_id: u64, bytes: &[u8], pos: usize) -> Option<(u32, u32, Entry)> {
    let field = |at: usize| -> Option<u32> {
        let b = bytes.get(pos + at..pos + at + 4)?;
        Some(u32::from_le_bytes(b.try_into().ok()?))
    };
    let client_id = field(0)?;
    let seq = field(4)?;
    let length = field(8)?;
    let checksum = field(12)?;
    let start = pos + ENTRY_HEADER_LEN as usize;
    let data = bytes.get(start..start.checked_add(length as usize)?)?;
    let id = AllocId {
        block_id,
        client_id,
        seq,
    };
    (allocation_checksum(id, data) == checksum).then_some((
        client_id,
        seq,
        Entry {
            offset: start as u64,
            length,
            checksum,
        },
    ))
}
