//! The open block file: a header, then entries appended in the order they arrive.
//!
//! ```text
//! header:  [magic: 4 bytes] [version: u16] [flags: u16] [block_id: u64]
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

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::wire::{AllocId, Time, allocation_checksum};

const MAGIC: [u8; 4] = *b"DBOB";
const VERSION: u16 = 1;
const FROZEN: u16 = 1;
const INCOMPLETE: u16 = 2;

/// The bytes before the first entry.
pub(crate) const HEADER_LEN: u64 = 16;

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
/// at its sync point, through [`sync_whole`](Self::sync_whole), which is the one place
/// the synced length moves.
#[derive(Debug)]
pub(crate) struct OpenBlock {
    block_id: u64,
    /// For the tests' record of synced lengths.
    #[cfg_attr(not(test), allow(dead_code))]
    path: PathBuf,
    file: File,
    len: u64,
    /// How much of the file is known to be durable: by the last sync, or by the sync
    /// when the file was created or opened. Kept whether or not syncing is on.
    synced: u64,
    /// A sync of the file has failed, so no later one is trusted.
    sync_failed: bool,
    index: HashMap<(u32, u32), Entry>,
    frozen: bool,
    incomplete: bool,
    /// When the block was created, or when the server first ticked after recovering
    /// it. Not kept in the file.
    pub(crate) opened_at: Option<Time>,
    /// When the server last asked for the block to be sealed.
    pub(crate) seal_requested: Option<Time>,
}

impl OpenBlock {
    /// Creates the file for an empty block, incomplete if this server may have held
    /// the block before. Fails if the file exists. The incomplete mark is in the
    /// header's one write, so no crash leaves the block without it.
    pub(crate) fn create(
        path: &Path,
        block_id: u64,
        incomplete: bool,
        sync: bool,
    ) -> io::Result<Self> {
        let flags = if incomplete { INCOMPLETE } else { 0 };
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        if let Err(err) = file.write_all(&header_with(block_id, flags)) {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(err);
        }
        let mut block = Self::new(path, block_id, file, HEADER_LEN, HashMap::new(), flags);
        // A new file is synced as it is created.
        if let Err(err) = block.sync_whole(sync) {
            drop(block);
            let _ = std::fs::remove_file(path);
            return Err(err);
        }
        Ok(block)
    }

    fn new(
        path: &Path,
        block_id: u64,
        file: File,
        len: u64,
        index: HashMap<(u32, u32), Entry>,
        flags: u16,
    ) -> Self {
        Self {
            block_id,
            path: path.to_path_buf(),
            file,
            len,
            synced: 0,
            sync_failed: false,
            index,
            frozen: flags & FROZEN != 0,
            incomplete: flags & INCOMPLETE != 0,
            opened_at: None,
            seal_requested: None,
        }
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
    /// have been meant to be incomplete, so it is made incomplete too.
    pub(crate) fn recover(path: &Path, block_id: u64, sync: bool) -> io::Result<Self> {
        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;

        if (bytes.len() as u64) < HEADER_LEN {
            file.set_len(0)?;
            file.seek(SeekFrom::Start(0))?;
            file.write_all(&header_with(block_id, INCOMPLETE))?;
            let mut block = Self::new(path, block_id, file, HEADER_LEN, HashMap::new(), INCOMPLETE);
            block.sync_opened(sync)?;
            return Ok(block);
        }
        let flags = u16::from_le_bytes([bytes[6], bytes[7]]);
        let mut expected = header(block_id);
        expected[6..8].copy_from_slice(&flags.to_le_bytes());
        if bytes[..HEADER_LEN as usize] != expected || flags & !(FROZEN | INCOMPLETE) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} has a bad header", path.display()),
            ));
        }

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
        let mut block = Self::new(path, block_id, file, pos as u64, index, flags);
        block.sync_opened(sync)?;
        Ok(block)
    }

    /// The sync when a file is opened.
    fn sync_opened(&mut self, sync: bool) -> io::Result<()> {
        #[cfg(test)]
        if crate::test_support::switches::skip_sync_at_open() {
            // Broken on purpose: the file is taken as synced, and is not.
            self.synced = self.len;
            return Ok(());
        }
        self.sync_whole(sync)
    }

    /// Makes the whole file durable, if `sync` is on, and moves the synced length up to
    /// the file's length. The one place the synced length moves.
    ///
    /// Once a sync of the file has failed, every later one fails too: after a failed
    /// `fsync`, a later one can succeed although the data written before was lost.
    pub(crate) fn sync_whole(&mut self, sync: bool) -> io::Result<()> {
        if self.sync_failed {
            return Err(io::Error::other("an earlier sync of this file failed"));
        }
        #[cfg(test)]
        if crate::test_support::failing_syncs::contains(&self.path) {
            self.sync_failed = true;
            return Err(io::Error::other("a sync made to fail by a test"));
        }
        if sync && let Err(err) = self.file.sync_data() {
            self.sync_failed = true;
            return Err(err);
        }
        self.synced = self.len;
        #[cfg(test)]
        crate::test_support::synced::set(&self.path, self.synced);
        Ok(())
    }

    /// How much of the file is known to be durable.
    pub(crate) fn synced(&self) -> u64 {
        self.synced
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

    /// The file's length in bytes.
    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    pub(crate) fn get(&self, client_id: u32, seq: u32) -> Option<Entry> {
        self.index.get(&(client_id, seq)).copied()
    }

    /// The file's length after appending an allocation of `n` bytes.
    pub(crate) fn len_with(&self, n: usize) -> u64 {
        self.len + ENTRY_HEADER_LEN + n as u64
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

        let written = self
            .file
            .seek(SeekFrom::Start(self.len))
            .and_then(|_| self.file.write_all(&entry));
        if let Err(err) = written {
            let _ = self.file.set_len(self.len);
            return Err(err);
        }
        self.index.insert(
            (client_id, seq),
            Entry {
                offset: self.len + ENTRY_HEADER_LEN,
                length: bytes.len() as u32,
                checksum,
            },
        );
        self.len += entry.len() as u64;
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

fn header(block_id: u64) -> [u8; HEADER_LEN as usize] {
    header_with(block_id, 0)
}

fn header_with(block_id: u64, flags: u16) -> [u8; HEADER_LEN as usize] {
    let mut out = [0u8; HEADER_LEN as usize];
    out[..4].copy_from_slice(&MAGIC);
    out[4..6].copy_from_slice(&VERSION.to_le_bytes());
    out[6..8].copy_from_slice(&flags.to_le_bytes());
    out[8..16].copy_from_slice(&block_id.to_le_bytes());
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
