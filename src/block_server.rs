//! The block storage service: one block server, which keeps each block it holds as a
//! file in its own directory.
//!
//! A block is open while it accepts allocations. Each [`WriteTo`](Message::WriteTo)
//! appends one allocation to the block's file, and the server keeps an index from
//! allocation id to position. Clients choose the ids, so the servers holding a block
//! never have to agree on an order: each stores what it is sent, in the order it
//! arrives.
//!
//! A block is sealed when the lookup service says so: the servers *freeze* it and list
//! what they hold, one of them *builds* the sealed file from the union of those lists,
//! and the others *fetch* a copy. A server keeps answering reads from its open file
//! until its sealed file is in place.
//!
//! A sealed file is later replaced by a smaller one, or deleted, when part or all of it is
//! no longer used (see `rewrite`).
//!
//! The server registers with the lookup service when it starts and then sends it a
//! heartbeat every `heartbeat_interval`.
//!
//! Files in the directory, named by block id in hexadecimal: `.open` for an open or
//! frozen block, `.sealed` for a sealed one, and `<block>.<job>.build` and
//! `<block>.<job>.fetch` for a sealed file being written, which are deleted at startup.
//!
//! Writing a sealed file, checking a copied one and scrubbing the ones found at
//! startup are slow, so they are done by a disk worker, a thread the server starts
//! through its [`WorkerHost`] and talks to only by messages (see `jobs`, `disk` and
//! `scrub`). Reads of sealed blocks are done by read workers, started the same way
//! (see `reads`).

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::host::WorkerHost;
use crate::service::{Envelope, Outbox, Service, SyncDone, SyncJob, names};
use crate::wire::runs::MAX_LIST_IDS;
use crate::wire::{
    AllocId, BlockState, MAX_PAYLOAD, Message, NodeId, RejectReason, Time, allocation_checksum,
};

mod disk;
mod jobs;
mod open;
mod reads;
mod rewrite;
mod scrub;
mod seal;
mod sealed;

use jobs::Disk;
use open::{OpenBlock, UNKNOWN_GROUP};
use reads::Reads;
use rewrite::Rewrites;
use scrub::{Scrub, ToScrub};
use seal::{BuildJob, FetchJob};
use sealed::SealedBlock;

/// Settings of a block server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockServerConfig {
    /// Past this file length, writes are still accepted but answered with `full`, which
    /// tells the client to move to another block.
    pub soft_limit: u64,
    /// Past this file length, writes are refused.
    pub hard_limit: u64,
    /// The largest single allocation.
    pub max_allocation: u32,
    /// The raw size of a chunk in a sealed block.
    pub chunk_size: u32,
    /// Whether a write is synced to disk before it is acknowledged.
    pub sync_writes: bool,
    /// How often the server sends the lookup service a heartbeat, and how often it
    /// repeats its registration until the lookup service answers.
    pub heartbeat_interval: Duration,
    /// How long the server waits for another server's reply, while building or
    /// copying a sealed file, before asking again.
    pub retry_interval: Duration,
    /// The most sealed files the server keeps open between reads. Past it, the file
    /// read least recently is closed, and opened again when it is next read.
    pub max_open_files: usize,
    /// How long the disk worker may take over one job, from when it is handed the job,
    /// before it is replaced and the job fails.
    pub disk_timeout: Duration,
    /// The bytes a second the scrub reads, on average: after a sealed file of `n`
    /// bytes, the next starts `n / scrub_rate` seconds later.
    pub scrub_rate: u64,
    /// The most read workers, which read sealed blocks for clients and pieces of
    /// sealed files for other servers copying them, so that several reads are under
    /// way at once and none keeps the server's thread waiting for the disk. At 0,
    /// sealed blocks are read on the server's thread.
    pub read_workers: usize,
}

impl Default for BlockServerConfig {
    /// 32 MiB soft and 36 MiB hard limits, 1 MiB allocations, 32 KiB chunks,
    /// synced writes, a heartbeat a second, a retry a second, up
    /// to 256 sealed files open, 10 seconds for the disk worker's job, a scrub of
    /// 16 MiB a second and 4 read workers.
    fn default() -> Self {
        Self {
            soft_limit: 32 << 20,
            hard_limit: 36 << 20,
            max_allocation: 1 << 20,
            chunk_size: 32 << 10,
            sync_writes: true,
            heartbeat_interval: Duration::from_secs(1),
            retry_interval: Duration::from_secs(1),
            max_open_files: 256,
            disk_timeout: Duration::from_secs(10),
            scrub_rate: 16 << 20,
            read_workers: 4,
        }
    }
}

/// The most a chunk or an allocation may hold, so that one chunk always fits in a
/// frame.
const MAX_CHUNK: usize = MAX_PAYLOAD - 64;

impl BlockServerConfig {
    /// Checks the rules the settings must follow.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.max_allocation == 0 {
            return Err("max_allocation must be at least 1");
        }
        if self.max_allocation as usize > MAX_CHUNK {
            return Err("max_allocation must fit in a frame");
        }
        if self.soft_limit <= open::HEADER_LEN {
            return Err("soft_limit must be larger than a block's header");
        }
        if self.hard_limit < self.soft_limit + u64::from(self.max_allocation) {
            return Err("hard_limit must be at least soft_limit + max_allocation");
        }
        if self.max_open_files == 0 {
            return Err("max_open_files must be at least 1");
        }
        if self.scrub_rate == 0 {
            return Err("scrub_rate must be at least 1");
        }
        if self.chunk_size == 0 || self.chunk_size as usize > MAX_CHUNK {
            return Err("chunk_size must be at least 1 and fit in a frame");
        }
        // Every entry takes at least its header, so this bounds the ids one block can
        // list at a seal, with room for the union of four such lists.
        if self.hard_limit / open::ENTRY_HEADER_LEN > MAX_LIST_IDS / 4 {
            return Err("hard_limit must keep a block's id list within MAX_LIST_IDS / 4");
        }
        Ok(())
    }
}

/// A block a server holds.
#[derive(Debug)]
enum Block {
    /// Open, or frozen while it is sealed.
    Open(OpenBlock),
    Sealed(SealedBlock),
}

/// The sealed blocks whose files may be open, by when each was last read.
///
/// A sealed file is opened only by a read, which notes its block here first, and it
/// stays open until it is closed. So every open sealed file is among these blocks, and
/// noting a read closes the least recent past `max_open_files`. An entry whose file
/// was closed some other way only leaves fewer files open.
#[derive(Debug, Default)]
struct OpenSealed {
    /// Block ids by the stamp of their last read, least recent first.
    by_stamp: BTreeMap<u64, u64>,
    stamps: BTreeMap<u64, u64>,
    next: u64,
}

impl OpenSealed {
    /// Notes a read of `block_id`, and returns the blocks whose files to close to keep
    /// within `max`.
    fn read(&mut self, block_id: u64, max: usize) -> Vec<u64> {
        if let Some(stamp) = self.stamps.insert(block_id, self.next) {
            self.by_stamp.remove(&stamp);
        }
        self.by_stamp.insert(self.next, block_id);
        self.next += 1;
        let mut close = Vec::new();
        while self.by_stamp.len() > max {
            let (_, old) = self
                .by_stamp
                .pop_first()
                .expect("over a limit of at least 1");
            self.stamps.remove(&old);
            close.push(old);
        }
        close
    }

    /// Forgets a block whose file has been closed for good.
    fn forget(&mut self, block_id: u64) {
        if let Some(stamp) = self.stamps.remove(&block_id) {
            self.by_stamp.remove(&stamp);
        }
    }
}

/// One block server, which starts its disk worker through `H`.
pub struct BlockServer<H: WorkerHost> {
    dir: PathBuf,
    host: H,
    /// The disk worker and its jobs.
    disk: Disk,
    /// The read workers and their jobs.
    reads: Reads,
    /// For tests that call the handlers directly: jobs are done at once, in the
    /// handler, with no worker.
    #[cfg(test)]
    inline_disk: bool,
    config: BlockServerConfig,
    lookup: NodeId,
    blocks: BTreeMap<u64, Block>,
    /// The sealed blocks whose files may be open.
    open_sealed: OpenSealed,
    /// Open blocks appended to since the last sync began.
    appended: BTreeSet<u64>,
    /// The open blocks the sync in flight covers, each with its file's `sync_id`.
    syncing: Vec<(u64, u64)>,
    /// Sealed files this server is building.
    builds: BTreeMap<u64, BuildJob>,
    /// Sealed files this server is copying from another.
    fetches: BTreeMap<u64, FetchJob>,
    /// Sealed files this server is replacing with smaller ones.
    rewrites: Rewrites,
    /// The sealed files found at startup, which the disk worker checks whole.
    scrub: Scrub,
    /// For each block, the stamp of the latest `Freeze`, `Fetch`, `Rewrite` or `Drop`
    /// acted on.
    /// The lookup service stamps them in the order it decides them, so an older one
    /// that arrives late is ignored: a late `Drop` never deletes a copy a later `Fetch`
    /// asked for, and a late `Fetch` of an old version never starts after a `Freeze`.
    order: BTreeMap<u64, u64>,
    /// Whether the lookup service has acknowledged this server's registration.
    registered: bool,
    /// Only an answer to a registration with this request id or a later one counts.
    /// A set-aside raises it past every registration sent, so that the answer to one
    /// that still listed the block does not stop the server registering again.
    register_from: u64,
    /// A sync made in a handler failed, so the service stops at the next sync point:
    /// a later sync of the same file, or of the directory, can report success for what
    /// was lost.
    sync_failed: Option<io::ErrorKind>,
    /// From the first registration of this server's directory, kept in the file
    /// `existing_below`: every block with a lower id existed before, so this server
    /// may have held it and lost it. A wiped directory loses the file too.
    existing_below: Option<u64>,
    /// The first request id of this run, from the time it started. Every request this
    /// run sends has a larger id, so a reply to an earlier run's request is told apart.
    run_base: Option<u64>,
    last_register: Option<Time>,
    last_heartbeat: Option<Time>,
    next_request: u64,
}

const OPEN_EXTENSION: &str = "open";
const SEALED_EXTENSION: &str = "sealed";
const BUILD_EXTENSION: &str = "build";
const FETCH_EXTENSION: &str = "fetch";
const CORRUPT_EXTENSION: &str = "corrupt";

/// The file that keeps the cut-off from the directory's first registration.
const CUT_OFF_FILE: &str = "existing_below";

/// Reading and writing a block server's files from outside a server, with the server
/// stopped: for a reshape, which copies a system's blocks into another directory.
pub(crate) mod files {
    use std::collections::BTreeMap;
    use std::io;
    use std::path::{Path, PathBuf};

    pub(crate) use super::open::{
        FileEntry, OpenFile, file_len as open_file_len, read_file as read_open,
        write_file as write_open,
    };

    use super::{
        BUILD_EXTENSION, CORRUPT_EXTENSION, CUT_OFF_FILE, FETCH_EXTENSION, OPEN_EXTENSION,
        SEALED_EXTENSION, block_id_of, block_path,
    };
    use crate::service::names;

    /// The files of one block in a server's directory.
    #[derive(Debug, Default, Clone, PartialEq, Eq)]
    pub(crate) struct BlockFiles {
        pub(crate) open: Option<PathBuf>,
        pub(crate) sealed: Option<PathBuf>,
    }

    /// What a block server's directory holds.
    #[derive(Debug, Default, Clone, PartialEq, Eq)]
    pub(crate) struct ServerFiles {
        pub(crate) blocks: BTreeMap<u64, BlockFiles>,
        /// Sealed files set aside as damaged.
        pub(crate) corrupt: Vec<PathBuf>,
        /// Sealed files part way through being written, which a server deletes when it
        /// starts.
        pub(crate) temporary: Vec<PathBuf>,
        /// The cut-off from the directory's first registration, if it has one.
        pub(crate) existing_below: Option<u64>,
    }

    /// Lists the block files in `dir`, a block server's directory, without changing
    /// anything. A missing directory holds nothing.
    pub(crate) fn list(dir: &Path) -> io::Result<ServerFiles> {
        let mut files = ServerFiles {
            existing_below: super::read_cut_off(dir),
            ..ServerFiles::default()
        };
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(files),
            Err(err) => return Err(err),
        };
        for entry in entries {
            let path = entry?.path();
            let extension = path.extension().and_then(|e| e.to_str());
            if extension == Some(BUILD_EXTENSION) || extension == Some(FETCH_EXTENSION) {
                files.temporary.push(path);
            } else if extension == Some(CORRUPT_EXTENSION) {
                files.corrupt.push(path);
            } else if let Some(block_id) = block_id_of(&path, SEALED_EXTENSION) {
                files.blocks.entry(block_id).or_default().sealed = Some(path);
            } else if let Some(block_id) = block_id_of(&path, OPEN_EXTENSION) {
                files.blocks.entry(block_id).or_default().open = Some(path);
            }
        }
        files.corrupt.sort();
        files.temporary.sort();
        Ok(files)
    }

    /// Checks the sealed file of `block_id` at `path` whole, without changing it, and
    /// returns its length and file checksum: the version it is.
    pub(crate) fn check_sealed(path: &Path, block_id: u64) -> io::Result<(u64, u32)> {
        let written = super::sealed::check(path, block_id, false)?;
        Ok((written.length, written.checksum))
    }

    /// Where block `block_id`'s open file goes in `dir`.
    pub(crate) fn open_path(dir: &Path, block_id: u64) -> PathBuf {
        block_path(dir, block_id, OPEN_EXTENSION)
    }

    /// Where block `block_id`'s sealed file goes in `dir`.
    pub(crate) fn sealed_path(dir: &Path, block_id: u64) -> PathBuf {
        block_path(dir, block_id, SEALED_EXTENSION)
    }

    /// Writes the cut-off of a directory's first registration into `dir`, synced, its
    /// name left for the caller to make durable.
    pub(crate) fn write_existing_below(dir: &Path, existing_below: u64) -> io::Result<()> {
        let path = dir.join(CUT_OFF_FILE);
        super::sealed::write_file(&path, &existing_below.to_le_bytes(), true)?;
        names::created(&path);
        Ok(())
    }
}

/// The cut-off kept in `dir`, if there is a whole one.
fn read_cut_off(dir: &Path) -> Option<u64> {
    let bytes = std::fs::read(dir.join(CUT_OFF_FILE)).ok()?;
    Some(u64::from_le_bytes(bytes.try_into().ok()?))
}

/// The path of block `block_id`'s file with `extension` in `dir`.
pub(crate) fn block_path(dir: &Path, block_id: u64, extension: &str) -> PathBuf {
    dir.join(format!("{block_id:016x}.{extension}"))
}

/// The path of the temporary file of job `id` for block `block_id` in `dir`.
pub(crate) fn temp_path(dir: &Path, block_id: u64, id: u64, extension: &str) -> PathBuf {
    dir.join(format!("{block_id:016x}.{id:016x}.{extension}"))
}

#[cfg(test)]
impl BlockServer<crate::test_support::NoHost> {
    /// A server for tests that call the handlers directly: it does each disk job at
    /// once, in the handler, and starts no worker.
    pub(crate) fn open_inline(
        dir: impl Into<PathBuf>,
        config: BlockServerConfig,
        lookup: NodeId,
    ) -> io::Result<Self> {
        let mut server = Self::open(dir, config, lookup, crate::test_support::NoHost)?;
        server.inline_disk = true;
        Ok(server)
    }
}

impl<H: WorkerHost> BlockServer<H> {
    /// Opens the server whose blocks live in `dir`, creating the directory if it is
    /// missing, with `host` to start its disk worker. Each open block's file is scanned
    /// to rebuild its index, and cut at the first entry that is incomplete or fails its
    /// checksum. Of each sealed file only the metadata is read and checked (see
    /// [`SealedBlock::open_metadata`]), and one that fails is renamed `.corrupt` and
    /// ignored; its chunks are checked later by the scrub. A block with both files is
    /// sealed, and its open file is deleted. Every `.build` and `.fetch` file is
    /// deleted.
    ///
    /// The directory is synced before the first deletion: a process that died between a
    /// rename and its sync leaves a name a power loss may still undo.
    pub fn open(
        dir: impl Into<PathBuf>,
        config: BlockServerConfig,
        lookup: NodeId,
        host: H,
    ) -> io::Result<Self> {
        config
            .validate()
            .map_err(|why| io::Error::new(io::ErrorKind::InvalidInput, why))?;
        let dir = dir.into();
        names::create_dirs(&dir)?;
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(&dir)? {
            paths.push(entry?.path());
        }
        names::sync_dir(&dir, config.sync_writes)?;
        let mut blocks = BTreeMap::new();
        for path in &paths {
            let extension = path.extension().and_then(|e| e.to_str());
            if extension == Some(BUILD_EXTENSION) || extension == Some(FETCH_EXTENSION) {
                std::fs::remove_file(path)?;
            } else if let Some(block_id) = block_id_of(path, SEALED_EXTENSION) {
                match SealedBlock::open_metadata(path, block_id) {
                    Ok(block) => {
                        blocks.insert(block_id, Block::Sealed(block));
                    }
                    Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                        std::fs::rename(path, path.with_extension(CORRUPT_EXTENSION))?;
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        for path in &paths {
            if let Some(block_id) = block_id_of(path, OPEN_EXTENSION) {
                match blocks.entry(block_id) {
                    Entry::Occupied(_) => std::fs::remove_file(path)?,
                    Entry::Vacant(slot) => {
                        let block = OpenBlock::recover(path, block_id, config.sync_writes)?;
                        slot.insert(Block::Open(block));
                    }
                }
            }
        }
        let existing_below = read_cut_off(&dir);
        let waiting = blocks
            .iter()
            .filter_map(|(&block_id, block)| match block {
                Block::Sealed(sealed) => Some(ToScrub {
                    block_id,
                    length: sealed.length(),
                    checksum: sealed.checksum(),
                }),
                Block::Open(_) => None,
            })
            .collect();
        Ok(Self {
            dir,
            host,
            disk: Disk::default(),
            reads: Reads::default(),
            #[cfg(test)]
            inline_disk: false,
            config,
            lookup,
            blocks,
            open_sealed: OpenSealed::default(),
            appended: BTreeSet::new(),
            syncing: Vec::new(),
            builds: BTreeMap::new(),
            fetches: BTreeMap::new(),
            rewrites: Rewrites::default(),
            scrub: Scrub {
                waiting,
                ..Scrub::default()
            },
            order: BTreeMap::new(),
            registered: false,
            register_from: 0,
            sync_failed: None,
            existing_below,
            run_base: None,
            last_register: None,
            last_heartbeat: None,
            next_request: 0,
        })
    }

    pub fn config(&self) -> &BlockServerConfig {
        &self.config
    }

    /// The ids of the open blocks, frozen ones included, in order.
    pub fn open_blocks(&self) -> Vec<u64> {
        self.blocks
            .iter()
            .filter(|(_, b)| matches!(b, Block::Open(_)))
            .map(|(&id, _)| id)
            .collect()
    }

    /// The ids of the sealed blocks, in order.
    pub fn sealed_blocks(&self) -> Vec<u64> {
        self.blocks
            .iter()
            .filter(|(_, b)| matches!(b, Block::Sealed(_)))
            .map(|(&id, _)| id)
            .collect()
    }

    /// The path of an open block's file.
    pub fn open_path(&self, block_id: u64) -> PathBuf {
        self.path(block_id, OPEN_EXTENSION)
    }

    /// The path of a sealed block's file.
    pub fn sealed_path(&self, block_id: u64) -> PathBuf {
        self.path(block_id, SEALED_EXTENSION)
    }

    fn path(&self, block_id: u64, extension: &str) -> PathBuf {
        block_path(&self.dir, block_id, extension)
    }

    fn request_id(&mut self) -> u64 {
        self.next_request += 1;
        self.run_base.unwrap_or(0) + self.next_request
    }

    /// Notes the first time this run sees: its requests' ids start from it.
    fn note_start(&mut self, now: Time) {
        self.run_base.get_or_insert(now.0 << 20);
    }

    /// Whether `request_id` is one this run sent.
    fn is_this_run(&self, request_id: u64) -> bool {
        request_id > self.run_base.unwrap_or(0)
    }

    /// Takes the cut-off from the directory's first registration, and keeps it in a
    /// file. If the file cannot be written, the cut-off holds until this run ends.
    fn take_cut_off(&mut self, existing_below: u64) {
        if self.existing_below.is_some() {
            return;
        }
        self.existing_below = Some(existing_below);
        let path = self.dir.join(CUT_OFF_FILE);
        let _ = std::fs::write(&path, existing_below.to_le_bytes()).and_then(|()| {
            if self.config.sync_writes {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&path)?
                    .sync_all()
            } else {
                Ok(())
            }
        });
    }

    /// How much a block has stored in it. It reads nothing: both kinds of block keep what is
    /// needed in memory.
    fn measure(&self, block_id: u64) -> Message {
        let bytes = match self.blocks.get(&block_id) {
            Some(Block::Open(block)) => block.stored_bytes(),
            Some(Block::Sealed(block)) => block.stored_bytes(),
            None => return Message::NotFound,
        };
        Message::BlockMeasured { block_id, bytes }
    }

    /// Creates an open block of `group`. A block that is here already is left as it is.
    ///
    /// The new block is marked incomplete if this server may have held it before and lost
    /// it, along with allocations it acknowledged. That is so for any block older than the
    /// server's first registration, and until that registration for every block.
    ///
    /// Returns `None`, which sends no answer, if the file's name cannot be made durable.
    /// The server then stops.
    fn new_block(&mut self, block_id: u64, group: u32) -> Option<Message> {
        let sync = self.config.sync_writes;
        match self.blocks.get_mut(&block_id) {
            Some(Block::Open(block)) => {
                return Some(match in_group(block, group, sync, &mut self.sync_failed) {
                    Ok(()) => Message::Ok,
                    Err(reason) => Message::Rejected { reason },
                });
            }
            Some(Block::Sealed(_)) => return Some(Message::Ok),
            None => {}
        }
        let path = self.open_path(block_id);
        let io_error = Message::Rejected {
            reason: RejectReason::Io,
        };
        let maybe_held = self.existing_below.is_none_or(|below| block_id < below);
        let Ok(block) = OpenBlock::create(&path, block_id, group, maybe_held, sync) else {
            return Some(io_error);
        };
        if !self.sync_names() {
            return None;
        }
        self.blocks.insert(block_id, Block::Open(block));
        Some(Message::Ok)
    }

    /// Makes the names of the files created and renamed in the directory durable, before
    /// the server relies on one. If that fails it returns false, the caller deletes
    /// nothing and answers nothing, and the next sync point stops the server. Once any
    /// sync in a handler has failed it is not tried: a later sync of the directory can
    /// succeed although the names were lost.
    fn sync_names(&mut self) -> bool {
        if self.sync_failed.is_some() {
            return false;
        }
        match names::sync_dir(&self.dir, self.config.sync_writes) {
            Ok(()) => true,
            Err(err) => {
                self.sync_failed = Some(err.kind());
                false
            }
        }
    }

    /// Applies the write rules, in order.
    fn write_to(&mut self, alloc_id: u128, group: u32, checksum: u32, bytes: &[u8]) -> Message {
        let reject = |reason| Message::Rejected { reason };
        let id = AllocId::from_u128(alloc_id);
        // 1. Damaged or too large.
        if bytes.len() > self.config.max_allocation as usize {
            return reject(RejectReason::TooLarge);
        }
        if allocation_checksum(id, bytes) != checksum {
            return reject(RejectReason::Corrupt);
        }
        let block = match self.blocks.get_mut(&id.block_id) {
            Some(Block::Open(block)) => block,
            // 4. Sealed, or no such block.
            Some(Block::Sealed(_)) => return reject(RejectReason::NotOpen),
            None => return reject(RejectReason::UnknownBlock),
        };
        let full = block.len() >= self.config.soft_limit || block.is_frozen();
        // 2 and 3. Already held, open or frozen: the same allocation, or a
        // conflicting one.
        if let Some(entry) = block.get(id.client_id, id.seq) {
            return if entry.length as usize == bytes.len() && entry.checksum == checksum {
                Message::Written { full }
            } else {
                reject(RejectReason::Conflict)
            };
        }
        // 4. Frozen.
        if block.is_frozen() {
            return reject(RejectReason::NotOpen);
        }
        // 5. Written for another group. The clean-up asks only the partitions of the
        // block's own group what they use of it, so it would delete this write in use.
        let sync = self.config.sync_writes;
        if let Err(reason) = in_group(block, group, sync, &mut self.sync_failed) {
            return reject(reason);
        }
        // 6. Past the hard limit.
        if block.len_with(bytes.len()) > self.config.hard_limit {
            return reject(RejectReason::Full);
        }
        // 7. Stored, and synced at the sync point before the reply leaves.
        match block.append(id.client_id, id.seq, checksum, bytes) {
            Ok(()) => {
                let full = block.len() >= self.config.soft_limit;
                self.appended.insert(id.block_id);
                Message::Written { full }
            }
            Err(_) => reject(RejectReason::Io),
        }
    }

    /// The reply to a read, and whether it may leave at once, or `None` if the file
    /// could not be read, so that the client asks another server.
    ///
    /// A reply leaves at once when what it reports is durable: `NotFound`, anything
    /// from a sealed block, and an allocation of an open block that ends within the
    /// synced part of its file. Any other is held until the sync point, so that a read
    /// never reports an allocation a crash could still lose.
    fn read(&mut self, alloc_id: u128, neighbours: bool) -> Option<(Message, bool)> {
        self.read_reply(alloc_id, neighbours)
            .map(|(reply, durable)| {
                let immediate = durable || matches!(reply, Message::NotFound);
                (reply, immediate)
            })
    }

    /// The reply to a read, and whether what it reports is durable.
    fn read_reply(&mut self, alloc_id: u128, neighbours: bool) -> Option<(Message, bool)> {
        let id = AllocId::from_u128(alloc_id);
        self.reading(id.block_id);
        let reply = match self.blocks.get_mut(&id.block_id) {
            None => Message::NotFound,
            Some(Block::Open(block)) => {
                let Some(entry) = block.get(id.client_id, id.seq) else {
                    return Some((Message::NotFound, true));
                };
                let bytes = block.read(entry).ok()?;
                let durable = entry.offset + u64::from(entry.length) <= block.synced();
                let reply = Message::Allocation {
                    alloc_id,
                    checksum: entry.checksum,
                    bytes,
                };
                return Some((reply, durable));
            }
            // A sealed file is synced before it is put in place.
            Some(Block::Sealed(block)) => {
                let Some(row) = block.find(id.local()) else {
                    return Some((Message::NotFound, true));
                };
                let stored = block.read_chunk(row).ok()?;
                let chunk = |bytes| Message::Chunk {
                    block_id: id.block_id,
                    codec: block.codec().as_u8(),
                    raw_length: row.raw,
                    checksum: row.checksum,
                    bytes,
                };
                // The chunk goes as it is stored, and the client checks it and looks
                // for the allocation in it.
                if neighbours {
                    return Some((chunk(stored), true));
                }
                // A damaged chunk goes to the client as it is too, which finds the
                // damage and asks another server.
                let Ok(entries) = block.unpack(row, &stored) else {
                    return Some((chunk(stored), true));
                };
                let Some((_, bytes)) = entries.into_iter().find(|(l, _)| *l == id.local()) else {
                    return Some((Message::NotFound, true));
                };
                Message::Allocation {
                    alloc_id,
                    checksum: allocation_checksum(id, &bytes),
                    bytes,
                }
            }
        };
        Some((reply, true))
    }

    fn held_blocks(&self) -> Vec<(u64, BlockState)> {
        self.blocks
            .iter()
            .map(|(&id, block)| {
                let state = match block {
                    Block::Open(_) => BlockState::Open,
                    Block::Sealed(s) => BlockState::Sealed {
                        length: s.length(),
                        checksum: s.checksum(),
                    },
                };
                (id, state)
            })
            .collect()
    }

    /// Whether a `Freeze`, `Fetch`, `Rewrite` or `Drop` stamped `stamp` is at least as new
    /// as the last one acted on for the block. Repeats of the same one are acted on again.
    fn in_order(&mut self, block_id: u64, stamp: u64) -> bool {
        let last = self.order.entry(block_id).or_insert(0);
        if stamp < *last {
            return false;
        }
        *last = stamp;
        true
    }

    /// Notes that `block_id` is about to be read. If it is sealed, its file is then
    /// kept open, and the sealed files read least recently past `max_open_files` are
    /// closed.
    fn reading(&mut self, block_id: u64) {
        if !matches!(self.blocks.get(&block_id), Some(Block::Sealed(_))) {
            return;
        }
        for old in self.open_sealed.read(block_id, self.config.max_open_files) {
            if let Some(Block::Sealed(block)) = self.blocks.get(&old) {
                block.close();
            }
        }
    }

    /// How many sealed files the server holds open.
    #[cfg(test)]
    pub(crate) fn open_sealed_files(&self) -> usize {
        self.blocks
            .values()
            .filter(|b| matches!(b, Block::Sealed(s) if s.is_open()))
            .count()
    }

    /// Deletes a block, as the lookup service asks. Returns whether both its files are
    /// gone. One may stay if another program holds it open. The lookup service then hears
    /// nothing, and asks again.
    fn drop_block(&mut self, block_id: u64) -> bool {
        self.remove_build(block_id);
        self.abandon_fetch(block_id);
        self.abandon_rewrite(block_id);
        self.open_sealed.forget(block_id);
        // Its file is closed here, before it is deleted.
        self.blocks.remove(&block_id);
        [self.open_path(block_id), self.sealed_path(block_id)]
            .iter()
            .all(|path| match std::fs::remove_file(path) {
                Ok(()) => true,
                Err(err) => err.kind() == io::ErrorKind::NotFound,
            })
    }
}

impl<H: WorkerHost> std::fmt::Debug for BlockServer<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockServer")
            .field("dir", &self.dir)
            .field("blocks", &self.blocks.len())
            .field("builds", &self.builds.len())
            .field("fetches", &self.fetches.len())
            .field("disk", &self.disk)
            .finish_non_exhaustive()
    }
}

impl<H: WorkerHost> Drop for BlockServer<H> {
    /// Stops the disk worker and the read workers.
    fn drop(&mut self) {
        if let Some(worker) = self.disk.take_worker() {
            self.host.stop(worker);
        }
        for worker in self.reads.take_workers() {
            self.host.stop(worker);
        }
    }
}

impl<H: WorkerHost> BlockServer<H> {
    /// The error of a sync in a handler that failed, if one did.
    fn handler_sync_failed(&self) -> io::Result<()> {
        match self.sync_failed {
            Some(kind) => Err(io::Error::new(kind, "a sync in a handler failed")),
            None => Ok(()),
        }
    }
}

/// Checks that an open block may be written to for `group`. If the block's file cannot be
/// written or synced, the error is kept in `sync_failed`, which stops the server.
fn in_group(
    block: &mut OpenBlock,
    group: u32,
    sync: bool,
    sync_failed: &mut Option<io::ErrorKind>,
) -> Result<(), RejectReason> {
    match block.is_of(group, sync) {
        Ok(true) => Ok(()),
        Ok(false) => Err(RejectReason::WrongGroup),
        Err(err) => {
            *sync_failed = Some(err.kind());
            Err(RejectReason::Io)
        }
    }
}

impl<H: WorkerHost> Service for BlockServer<H> {
    /// Whether any open block was appended to since the last sync began.
    fn unsynced(&self) -> bool {
        !self.appended.is_empty()
    }

    /// Begins a sync of every open block appended to since the last sync began: notes
    /// each one's length, and names its second handle in the job (none with syncing
    /// off). A block that a freeze has since synced whole is passed over. Fails if a
    /// sync in a handler failed.
    fn begin_sync(&mut self) -> io::Result<Option<SyncJob>> {
        self.handler_sync_failed()?;
        let mut files = Vec::new();
        for block_id in std::mem::take(&mut self.appended) {
            let Some(Block::Open(block)) = self.blocks.get_mut(&block_id) else {
                continue;
            };
            if let Some(handle) = block.begin_sync() {
                self.syncing.push((block_id, block.sync_id()));
                files.extend(handle.map(|handle| (block_id, handle)));
            }
        }
        if self.syncing.is_empty() {
            return Ok(None);
        }
        Ok(Some(SyncJob::files(files)))
    }

    /// Ends the sync in flight: moves each block's synced length up to the length
    /// noted when it began, and marks a block whose sync failed. A block the server no
    /// longer holds (dropped, sealed or set aside, perhaps created again since) is
    /// passed over, its result with it. Fails if any held block's sync failed, or a
    /// sync in a handler did.
    fn end_sync(&mut self, done: SyncDone) -> io::Result<()> {
        let mut results: BTreeMap<u64, io::Result<()>> = done.into_results().into_iter().collect();
        let mut failed = Ok(());
        for (block_id, sync_id) in std::mem::take(&mut self.syncing) {
            // With syncing off the job names no file, and nothing can fail.
            let result = results.remove(&block_id).unwrap_or(Ok(()));
            if let Some(Block::Open(block)) = self.blocks.get_mut(&block_id)
                && block.sync_id() == sync_id
                && let Err(err) = block.end_sync(result)
                && failed.is_ok()
            {
                failed = Err(err);
            }
        }
        self.handler_sync_failed()?;
        failed
    }

    fn sync(&mut self) -> io::Result<()> {
        crate::service::sync_inline(self)
    }

    fn handle(&mut self, envelope: Envelope, now: Time, out: &mut Outbox) {
        self.note_start(now);
        // Taken apart rather than matched by reference, so that the bytes are not
        // copied.
        if let Envelope {
            from,
            message: Message::ReadDone { job, outcome },
            ..
        } = envelope
        {
            self.on_read_done(from, job, outcome, now, out);
            return;
        }
        let from = envelope.from;
        let from_lookup = from == self.lookup;
        let reply = match &envelope.message {
            Message::NewBlock { block_id, group } => self.new_block(*block_id, *group),
            Message::WriteTo {
                alloc_id,
                group,
                checksum,
                bytes,
            } => Some(self.write_to(*alloc_id, *group, *checksum, bytes)),
            Message::Read {
                alloc_id,
                neighbours,
            } => {
                self.on_read(&envelope, *alloc_id, *neighbours, now, out);
                None
            }
            Message::MeasureBlock { block_id } => Some(self.measure(*block_id)),
            Message::Ping { token } => Some(Message::Pong { token: *token }),
            // An answer to a registration this run sent: one delayed from before a
            // restart says nothing about what this run holds.
            Message::ServerRegistered { existing_below }
                if from_lookup
                    && self.is_this_run(envelope.request_id)
                    && envelope.request_id >= self.register_from =>
            {
                self.registered = true;
                self.take_cut_off(*existing_below);
                self.last_heartbeat = Some(now);
                None
            }
            Message::Reregister if from_lookup => {
                self.registered = false;
                self.last_register = None;
                self.tick(now, out);
                None
            }
            Message::Freeze { block_id } if from_lookup => {
                if self.in_order(*block_id, envelope.request_id) {
                    for reply in self.freeze(*block_id) {
                        out.reply(&envelope, reply);
                    }
                }
                None
            }
            Message::Build {
                block_id,
                attempt,
                sources,
                piece,
            } if from_lookup => {
                self.build(from, *block_id, *attempt, sources, piece.clone(), now, out);
                None
            }
            Message::FetchAllocations { block_id, ids } => {
                Some(self.allocations_for(*block_id, ids))
            }
            Message::Allocations {
                block_id,
                found,
                missing,
            } => {
                self.on_allocations(from, *block_id, found, missing, now, out);
                None
            }
            Message::Fetch {
                block_id,
                from: source,
                length,
                checksum,
            } if from_lookup => {
                if self.in_order(*block_id, envelope.request_id) {
                    let stamp = envelope.request_id;
                    self.fetch(
                        from, stamp, *block_id, *source, *length, *checksum, now, out,
                    );
                }
                None
            }
            Message::ReadSealed {
                block_id,
                checksum,
                offset,
                length,
            } if self.config.read_workers > 0 => {
                let piece = (*block_id, *checksum, *offset, *length);
                self.read_sealed_on_worker(&envelope, piece, now, out);
                None
            }
            Message::ReadSealed {
                block_id,
                checksum,
                offset,
                length,
            } => self.read_sealed(*block_id, *checksum, *offset, *length),
            Message::SealedPiece {
                block_id,
                offset,
                bytes,
            } => {
                self.on_sealed_piece(from, *block_id, *offset, bytes, now, out);
                None
            }
            Message::Drop { block_id } if from_lookup => {
                let block_id = *block_id;
                (self.in_order(block_id, envelope.request_id) && self.drop_block(block_id))
                    .then_some(Message::Dropped { block_id })
            }
            Message::Rewrite {
                block_id,
                length,
                checksum,
                keep,
            } if from_lookup => {
                let stamp = envelope.request_id;
                if self.in_order(*block_id, stamp) {
                    let version = (*length, *checksum);
                    self.rewrite(from, stamp, *block_id, version, keep.clone(), now, out);
                }
                None
            }
            Message::NotFound if !from_lookup => {
                self.on_source_not_found(from, envelope.request_id, out);
                None
            }
            Message::SealedBuilt { job, outcome } if Some(from) == self.disk.worker() => {
                self.on_disk_answer(*job, outcome.clone(), now, out);
                None
            }
            _ => None,
        };
        if let Some(reply) = reply {
            out.reply(&envelope, reply);
        }
    }

    fn tick(&mut self, now: Time, out: &mut Outbox) {
        self.note_start(now);
        let due = |last: Option<Time>| {
            last.is_none_or(|t| now >= t.after(self.config.heartbeat_interval))
        };
        if !self.registered {
            if due(self.last_register) {
                self.last_register = Some(now);
                let request = self.request_id();
                if self.register_from == u64::MAX {
                    self.register_from = request;
                }
                self.abandon_rewrites();
                let blocks = self.held_blocks();
                out.send(self.lookup, request, Message::RegisterServer { blocks });
            }
        } else if due(self.last_heartbeat) {
            self.last_heartbeat = Some(now);
            let request = self.request_id();
            out.send(self.lookup, request, Message::Heartbeat);
        }
        self.retry_jobs(now, out);
        self.tick_disk(now, out);
        self.tick_reads(now, out);
        self.scrub_next(now, out);
    }
}

/// Writes a sealed file for `block_id` holding `allocations`, sorted by id within the
/// block, as a builder would. For tests that plant a file.
#[cfg(test)]
pub(crate) fn write_sealed_file(
    path: &Path,
    block_id: u64,
    allocations: &[(u64, Vec<u8>)],
    chunk_size: usize,
) {
    let tmp = path.with_extension(BUILD_EXTENSION);
    SealedBlock::build(path, &tmp, block_id, allocations, chunk_size, false).unwrap();
}

/// The block id in a file name such as `000000000000002a.open`.
fn block_id_of(path: &Path, extension: &str) -> Option<u64> {
    if path.extension()? != extension {
        return None;
    }
    let stem = path.file_stem()?.to_str()?;
    if stem.len() != 16 {
        return None;
    }
    u64::from_str_radix(stem, 16).ok()
}

#[cfg(test)]
mod tests;
