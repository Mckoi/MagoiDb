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
//! The server registers with the lookup service when it starts and then sends it a
//! heartbeat every `heartbeat_interval`.
//!
//! Files in the directory, named by block id in hexadecimal: `.open` for an open or
//! frozen block, `.sealed` for a sealed one, and `.build` and `.fetch` for a sealed
//! file being written, which are deleted at startup.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::service::{Envelope, Outbox, Service};
use crate::wire::runs::MAX_LIST_IDS;
use crate::wire::{
    AllocId, BlockState, MAX_PAYLOAD, Message, NodeId, RejectReason, Time, allocation_checksum,
};

mod open;
mod seal;
mod sealed;

use open::OpenBlock;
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
    /// How long a block stays open before the server asks for it to be sealed.
    pub max_open_age: Duration,
    /// Whether a write is synced to disk before it is acknowledged.
    pub sync_writes: bool,
    /// How often the server sends the lookup service a heartbeat, and how often it
    /// repeats its registration until the lookup service answers.
    pub heartbeat_interval: Duration,
    /// How long the server waits for another server's reply, while building or
    /// copying a sealed file, before asking again.
    pub retry_interval: Duration,
}

impl Default for BlockServerConfig {
    /// 32 MiB soft and 36 MiB hard limits, 1 MiB allocations, 32 KiB chunks, blocks
    /// open for 10 minutes, synced writes, a heartbeat a second and a retry a second.
    fn default() -> Self {
        Self {
            soft_limit: 32 << 20,
            hard_limit: 36 << 20,
            max_allocation: 1 << 20,
            chunk_size: 32 << 10,
            max_open_age: Duration::from_secs(600),
            sync_writes: true,
            heartbeat_interval: Duration::from_secs(1),
            retry_interval: Duration::from_secs(1),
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

/// One block server.
#[derive(Debug)]
pub struct BlockServer {
    dir: PathBuf,
    config: BlockServerConfig,
    lookup: NodeId,
    blocks: BTreeMap<u64, Block>,
    /// Sealed files this server is building.
    builds: BTreeMap<u64, BuildJob>,
    /// Sealed files this server is copying from another.
    fetches: BTreeMap<u64, FetchJob>,
    /// For each block, the stamp of the latest `Freeze`, `Fetch` or `Drop` acted on.
    /// The lookup service stamps them in the order it decides them, so an older one
    /// that arrives late is ignored: a late `Drop` never deletes a copy a later `Fetch`
    /// asked for, and a late `Fetch` of an old version never starts after a `Freeze`.
    order: BTreeMap<u64, u64>,
    /// Whether the lookup service has acknowledged this server's registration.
    registered: bool,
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

/// The cut-off kept in `dir`, if there is a whole one.
fn read_cut_off(dir: &Path) -> Option<u64> {
    let bytes = std::fs::read(dir.join(CUT_OFF_FILE)).ok()?;
    Some(u64::from_le_bytes(bytes.try_into().ok()?))
}

impl BlockServer {
    /// Opens the server whose blocks live in `dir`, creating the directory if it is
    /// missing. Each open block's file is scanned to rebuild its index, and cut at the
    /// first entry that is incomplete or fails its checksum. Each sealed file is
    /// checked against its checksum, and one that fails is renamed `.corrupt` and
    /// ignored. A block with both files is sealed, and its open file is deleted.
    pub fn open(
        dir: impl Into<PathBuf>,
        config: BlockServerConfig,
        lookup: NodeId,
    ) -> io::Result<Self> {
        config
            .validate()
            .map_err(|why| io::Error::new(io::ErrorKind::InvalidInput, why))?;
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(&dir)? {
            paths.push(entry?.path());
        }
        let mut blocks = BTreeMap::new();
        for path in &paths {
            if block_id_of(path, BUILD_EXTENSION).is_some()
                || block_id_of(path, FETCH_EXTENSION).is_some()
            {
                std::fs::remove_file(path)?;
            } else if let Some(block_id) = block_id_of(path, SEALED_EXTENSION) {
                match SealedBlock::open(path, block_id) {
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
                        slot.insert(Block::Open(OpenBlock::recover(path, block_id)?));
                    }
                }
            }
        }
        let existing_below = read_cut_off(&dir);
        Ok(Self {
            dir,
            config,
            lookup,
            blocks,
            builds: BTreeMap::new(),
            fetches: BTreeMap::new(),
            order: BTreeMap::new(),
            registered: false,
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
        self.dir.join(format!("{block_id:016x}.{extension}"))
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

    /// Creates a block. One that existed before this server first registered, or
    /// that arrives before then, is created incomplete: this server may have held it
    /// and lost it, with allocations it acknowledged.
    fn new_block(&mut self, block_id: u64, now: Time) -> Message {
        if self.blocks.contains_key(&block_id) {
            return Message::Ok;
        }
        let sync = self.config.sync_writes;
        let path = self.open_path(block_id);
        let io_error = Message::Rejected {
            reason: RejectReason::Io,
        };
        let maybe_held = self.existing_below.is_none_or(|below| block_id < below);
        let Ok(mut block) = OpenBlock::create(&path, block_id, maybe_held, sync) else {
            return io_error;
        };
        block.opened_at = Some(now);
        self.blocks.insert(block_id, Block::Open(block));
        Message::Ok
    }

    /// Applies the write rules, in order.
    fn write_to(&mut self, alloc_id: u128, checksum: u32, bytes: &[u8]) -> Message {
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
        // 5. Past the hard limit.
        if block.len_with(bytes.len()) > self.config.hard_limit {
            return reject(RejectReason::Full);
        }
        // 6. Stored.
        let sync = self.config.sync_writes;
        match block.append(id.client_id, id.seq, checksum, bytes, sync) {
            Ok(()) => Message::Written {
                full: block.len() >= self.config.soft_limit,
            },
            Err(_) => reject(RejectReason::Io),
        }
    }

    /// The reply to a read, or `None` if the file could not be read, so that the
    /// client asks another server.
    fn read(&mut self, alloc_id: u128, neighbours: bool) -> Option<Message> {
        let id = AllocId::from_u128(alloc_id);
        match self.blocks.get_mut(&id.block_id) {
            None => Some(Message::NotFound),
            Some(Block::Open(block)) => {
                let Some(entry) = block.get(id.client_id, id.seq) else {
                    return Some(Message::NotFound);
                };
                let bytes = block.read(entry).ok()?;
                Some(Message::Allocation {
                    alloc_id,
                    checksum: entry.checksum,
                    bytes,
                })
            }
            Some(Block::Sealed(block)) => {
                let Some(row) = block.find(id.local()) else {
                    return Some(Message::NotFound);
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
                    return Some(chunk(stored));
                }
                // A damaged chunk goes to the client as it is too, which finds the
                // damage and asks another server.
                let Ok(entries) = block.unpack(row, &stored) else {
                    return Some(chunk(stored));
                };
                let Some((_, bytes)) = entries.into_iter().find(|(l, _)| *l == id.local()) else {
                    return Some(Message::NotFound);
                };
                Some(Message::Allocation {
                    alloc_id,
                    checksum: allocation_checksum(id, &bytes),
                    bytes,
                })
            }
        }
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

    /// Whether a `Freeze`, `Fetch` or `Drop` stamped `stamp` is at least as new as the
    /// last one acted on for the block. Repeats of the same one are acted on again.
    fn in_order(&mut self, block_id: u64, stamp: u64) -> bool {
        let last = self.order.entry(block_id).or_insert(0);
        if stamp < *last {
            return false;
        }
        *last = stamp;
        true
    }

    /// Deletes a block that the lookup service says this server is not in the set for.
    fn drop_block(&mut self, block_id: u64) {
        self.builds.remove(&block_id);
        self.abandon_fetch(block_id);
        if self.blocks.remove(&block_id).is_some() {
            let _ = std::fs::remove_file(self.open_path(block_id));
            let _ = std::fs::remove_file(self.sealed_path(block_id));
        }
    }

    /// Asks for blocks that have been open longer than `max_open_age` to be sealed.
    fn request_seals(&mut self, now: Time, out: &mut Outbox) {
        let mut due = Vec::new();
        for (&block_id, block) in &mut self.blocks {
            let Block::Open(block) = block else { continue };
            if block.is_frozen() {
                continue;
            }
            let opened = *block.opened_at.get_or_insert(now);
            let asked = block
                .seal_requested
                .is_none_or(|t| now >= t.after(self.config.retry_interval));
            if now >= opened.after(self.config.max_open_age) && asked {
                block.seal_requested = Some(now);
                due.push(block_id);
            }
        }
        for block_id in due {
            let request = self.request_id();
            out.send(self.lookup, request, Message::RequestSeal { block_id });
        }
    }
}

impl Service for BlockServer {
    fn handle(&mut self, envelope: Envelope, now: Time, out: &mut Outbox) {
        self.note_start(now);
        let from = envelope.from;
        let from_lookup = from == self.lookup;
        let reply = match &envelope.message {
            Message::NewBlock { block_id } => Some(self.new_block(*block_id, now)),
            Message::WriteTo {
                alloc_id,
                checksum,
                bytes,
            } => Some(self.write_to(*alloc_id, *checksum, bytes)),
            Message::Read {
                alloc_id,
                neighbours,
            } => self.read(*alloc_id, *neighbours),
            Message::Ping { token } => Some(Message::Pong { token: *token }),
            // An answer to a registration this run sent: one delayed from before a
            // restart says nothing about what this run holds.
            Message::ServerRegistered { existing_below }
                if from_lookup && self.is_this_run(envelope.request_id) =>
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
                if self.in_order(*block_id, envelope.request_id) {
                    self.drop_block(*block_id);
                }
                None
            }
            Message::NotFound if !from_lookup => {
                self.on_source_not_found(from, envelope.request_id, out);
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
                let blocks = self.held_blocks();
                out.send(self.lookup, request, Message::RegisterServer { blocks });
            }
        } else if due(self.last_heartbeat) {
            self.last_heartbeat = Some(now);
            let request = self.request_id();
            out.send(self.lookup, request, Message::Heartbeat);
        }
        self.request_seals(now, out);
        self.retry_jobs(now, out);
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
