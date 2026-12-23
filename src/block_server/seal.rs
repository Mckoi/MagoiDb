//! A block server's part in sealing: freezing a block and listing its ids, building the
//! sealed file, and copying a sealed file from another server.
//!
//! Building and copying span many messages, so each is kept as a job, and `tick`
//! repeats a request that has gone unanswered for `retry_interval`. The slow file
//! work of each, writing the sealed file and checking a copy, is a job for the disk
//! worker (see `jobs`). While the worker has it, the build or copy waits for its
//! answer, and the server renames the file and puts it in place.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};

use super::jobs::{Answer, JobKind};
use super::{
    BUILD_EXTENSION, Block, BlockServer, CORRUPT_EXTENSION, FETCH_EXTENSION, OpenBlock,
    SEALED_EXTENSION, SealedBlock, UNKNOWN_GROUP, temp_path,
};
use crate::host::WorkerHost;
use crate::service::{Outbox, names};
use crate::wire::disk::{SealRow, row_pieces};
use crate::wire::runs::{Piece, Pieces, ids_of, pieces, runs_from_ids};
use crate::wire::{AllocId, MAX_PAYLOAD, Message, NodeId, Run, Time, allocation_checksum};

/// How many ids a builder asks a source for at once. Small in tests, so that a build
/// takes several requests.
const IDS_PER_FETCH: usize = if cfg!(test) { 4 } else { 4096 };

/// The most bytes in the body of an `Allocations` reply.
const ALLOCATIONS_BODY: usize = if cfg!(test) { 300 } else { MAX_PAYLOAD - 64 };

/// The most bytes of a sealed file in one piece.
pub(super) const SEALED_PIECE: usize = if cfg!(test) { 200 } else { MAX_PAYLOAD - 64 };

/// How many times a builder asks a silent source before trying the next one.
const TRIES_PER_SOURCE: u32 = 3;

/// A sealed file this server is building.
#[derive(Debug)]
pub(crate) struct BuildJob {
    attempt: u64,
    lookup: NodeId,
    /// The servers to fetch missing allocations from, in order.
    sources: Vec<NodeId>,
    /// The final contents, as they arrive.
    pieces: Pieces,
    /// Set once every piece has arrived.
    fetching: Option<Fetching>,
    /// The disk worker's job, while it writes the sealed file.
    disk_job: Option<u64>,
}

#[derive(Debug)]
struct Fetching {
    contents: Vec<Run>,
    /// Allocations in the contents this server does not yet hold.
    wanted: BTreeSet<u64>,
    /// The source being asked, as an index into `sources`.
    source: usize,
    /// Wanted ids the current source said it does not have.
    missing_here: BTreeSet<u64>,
    sent: Option<Time>,
    tries: u32,
    /// How many times allocations gathered for the build were found damaged when the
    /// build read them back, and fetched again.
    refetches: u32,
}

/// A sealed file this server is copying from another server.
#[derive(Debug)]
pub(crate) struct FetchJob {
    from: NodeId,
    length: u64,
    checksum: u32,
    lookup: NodeId,
    /// The stamp of the latest `Fetch` for this copy, which `Fetched` echoes.
    stamp: u64,
    /// The copy's own request id, which names its temporary file and is the id of
    /// the disk worker's job that checks it.
    id: u64,
    /// The temporary file, until every piece has arrived.
    file: Option<File>,
    /// Set while the disk worker checks the copy.
    checking: bool,
    received: u64,
    sent: Time,
    /// The request id of the last `ReadSealed`, to match a `NotFound` answer to it.
    read_request: u64,
    /// How many times the last `ReadSealed` was sent again unanswered.
    tries: u32,
}

impl<H: WorkerHost> BlockServer<H> {
    /// Freezes a block and returns the pieces of its id list. A sealed block answers
    /// with its length and checksum instead. A block this server does not have is
    /// created frozen, empty and incomplete, so that it can take no allocations later,
    /// and so that its empty list never stands for allocations the server once held. If
    /// that block's name cannot be made durable, nothing is answered.
    pub(super) fn freeze(&mut self, block_id: u64) -> Vec<Message> {
        // A new seal attempt makes any build of this block stale, and any copy of a
        // sealed version too: the block is being sealed again.
        self.remove_build(block_id);
        self.abandon_fetch(block_id);
        if !self.blocks.contains_key(&block_id) {
            let path = self.open_path(block_id);
            let sync = self.config.sync_writes;
            let Ok(block) = OpenBlock::create(&path, block_id, UNKNOWN_GROUP, true, sync) else {
                return Vec::new();
            };
            if !self.sync_names() {
                return Vec::new();
            }
            self.blocks.insert(block_id, Block::Open(block));
        }
        match self.blocks.get_mut(&block_id).expect("inserted above") {
            Block::Sealed(block) => vec![Message::AlreadySealed {
                block_id,
                length: block.length(),
                checksum: block.checksum(),
            }],
            Block::Open(block) => {
                if let Err(err) = block.freeze(self.config.sync_writes) {
                    self.sync_failed = Some(err.kind());
                    return Vec::new();
                }
                let complete = !block.is_incomplete();
                pieces(&runs_from_ids(block.local_ids()))
                    .into_iter()
                    .map(|piece| Message::Frozen {
                        block_id,
                        complete,
                        piece,
                    })
                    .collect()
            }
        }
    }

    /// Takes a piece of a seal's final contents. Once all have arrived, fetches the
    /// allocations this server lacks, then builds the sealed file.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn build(
        &mut self,
        lookup: NodeId,
        block_id: u64,
        attempt: u64,
        sources: &[NodeId],
        piece: Piece,
        now: Time,
        out: &mut Outbox,
    ) {
        match self.blocks.get(&block_id) {
            Some(Block::Sealed(block)) => {
                let reply = Message::Built {
                    block_id,
                    attempt,
                    length: block.length(),
                    checksum: block.checksum(),
                };
                let request = self.request_id();
                out.send(lookup, request, reply);
                return;
            }
            Some(Block::Open(_)) => {}
            None => {
                let request = self.request_id();
                out.send(lookup, request, Message::BuildFailed { block_id, attempt });
                return;
            }
        }
        if self
            .builds
            .get(&block_id)
            .is_some_and(|job| job.attempt < attempt)
        {
            self.remove_build(block_id);
        }
        let job = self.builds.entry(block_id).or_insert_with(|| BuildJob {
            attempt,
            lookup,
            sources: sources.to_vec(),
            pieces: Pieces::default(),
            fetching: None,
            disk_job: None,
        });
        if job.attempt > attempt {
            return;
        }
        job.pieces.add(piece);
        if job.fetching.is_some() {
            return;
        }
        let Some(contents) = job.pieces.complete() else {
            return;
        };
        let Some(Block::Open(block)) = self.blocks.get_mut(&block_id) else {
            unreachable!("checked above");
        };
        // A build can start without a freeze, after this server restarted.
        let frozen = block.freeze(self.config.sync_writes);
        let wanted = ids_of(&contents)
            .filter(|&id| block.get((id >> 32) as u32, id as u32).is_none())
            .collect();
        if let Err(err) = frozen {
            self.sync_failed = Some(err.kind());
        }
        let job = self.builds.get_mut(&block_id).expect("inserted above");
        job.fetching = Some(Fetching {
            contents,
            wanted,
            source: 0,
            missing_here: BTreeSet::new(),
            sent: None,
            tries: 0,
            refetches: 0,
        });
        self.advance_build(block_id, now, out);
    }

    /// Asks the next source for wanted allocations, or finishes the build when none
    /// are wanted, or gives up when no source has them.
    fn advance_build(&mut self, block_id: u64, now: Time, out: &mut Outbox) {
        enum Next {
            Finish,
            Fail(NodeId, u64),
            Ask(NodeId, Vec<u64>),
        }
        let next = {
            let Some(job) = self.builds.get_mut(&block_id) else {
                return;
            };
            let Some(fetching) = job.fetching.as_mut() else {
                return;
            };
            loop {
                if fetching.wanted.is_empty() {
                    break Next::Finish;
                }
                let Some(&source) = job.sources.get(fetching.source) else {
                    break Next::Fail(job.lookup, job.attempt);
                };
                let ids: Vec<u64> = fetching
                    .wanted
                    .difference(&fetching.missing_here)
                    .take(IDS_PER_FETCH)
                    .copied()
                    .collect();
                if ids.is_empty() {
                    fetching.source += 1;
                    fetching.missing_here.clear();
                    fetching.tries = 0;
                    continue;
                }
                fetching.sent = Some(now);
                break Next::Ask(source, ids);
            }
        };
        match next {
            Next::Finish => self.finish_build(block_id, now, out),
            Next::Fail(lookup, attempt) => {
                self.remove_build(block_id);
                let request = self.request_id();
                out.send(lookup, request, Message::BuildFailed { block_id, attempt });
            }
            Next::Ask(source, ids) => {
                let request = self.request_id();
                out.send(source, request, Message::FetchAllocations { block_id, ids });
            }
        }
    }

    /// Answers a builder's request with the allocations this server holds, as many
    /// as fit in one frame.
    pub(super) fn allocations_for(&mut self, block_id: u64, ids: &[u64]) -> Message {
        let mut found = Vec::new();
        let mut missing = Vec::new();
        let mut size = 16;
        self.reading(block_id);
        for &id in ids {
            // One this server cannot read counts as missing, so the builder asks
            // another source rather than this one again.
            let bytes = match self.blocks.get_mut(&block_id) {
                Some(Block::Open(block)) => block
                    .read_checked((id >> 32) as u32, id as u32)
                    .ok()
                    .flatten(),
                Some(Block::Sealed(block)) => block.read_allocation(id).ok().flatten(),
                None => None,
            };
            let cost = bytes.as_ref().map_or(8, |b| 16 + b.len());
            if size + cost > ALLOCATIONS_BODY && !(found.is_empty() && missing.is_empty()) {
                break;
            }
            size += cost;
            match bytes {
                Some(bytes) => {
                    let checksum = allocation_checksum(AllocId::from_local(block_id, id), &bytes);
                    found.push((id, checksum, bytes));
                }
                None => missing.push(id),
            }
        }
        Message::Allocations {
            block_id,
            found,
            missing,
        }
    }

    /// Takes a source's answer: stores what it sent and notes what it lacks.
    pub(super) fn on_allocations(
        &mut self,
        from: NodeId,
        block_id: u64,
        found: &[(u64, u32, Vec<u8>)],
        missing: &[u64],
        now: Time,
        out: &mut Outbox,
    ) {
        let Some(job) = self.builds.get_mut(&block_id) else {
            return;
        };
        if job.disk_job.is_some() {
            return;
        }
        let Some(fetching) = job.fetching.as_mut() else {
            return;
        };
        if job.sources.get(fetching.source) != Some(&from) {
            return;
        }
        let Some(Block::Open(block)) = self.blocks.get_mut(&block_id) else {
            return;
        };
        for (id, checksum, bytes) in found {
            let alloc = AllocId::from_local(block_id, *id);
            if !fetching.wanted.contains(id) {
                continue;
            }
            if allocation_checksum(alloc, bytes) != *checksum {
                fetching.missing_here.insert(*id);
                continue;
            }
            // Into the frozen file: it is part of the final contents.
            if block
                .append(alloc.client_id, alloc.seq, *checksum, bytes)
                .is_err()
            {
                fetching.missing_here.insert(*id);
                continue;
            }
            self.appended.insert(block_id);
            fetching.wanted.remove(id);
        }
        fetching.missing_here.extend(missing.iter().copied());
        fetching.tries = 0;
        self.advance_build(block_id, now, out);
    }

    /// Hands the disk worker the build of the sealed file. The frozen file now holds
    /// every allocation in the final contents, and the job lists where each lies. The
    /// job leaves after the sync point, so the worker never reads past what is synced.
    fn finish_build(&mut self, block_id: u64, now: Time, out: &mut Outbox) {
        let Some(job) = self.builds.get(&block_id) else {
            return;
        };
        let contents = job.fetching.as_ref().expect("fetching").contents.clone();
        let Some(Block::Open(block)) = self.blocks.get(&block_id) else {
            self.fail_build(block_id, out);
            return;
        };
        let mut rows = Vec::new();
        let mut missing = Vec::new();
        for id in ids_of(&contents) {
            match block.get((id >> 32) as u32, id as u32) {
                Some(entry) => rows.push(SealRow {
                    id,
                    offset: entry.offset,
                    length: entry.length,
                    checksum: entry.checksum,
                }),
                None => missing.push(id),
            }
        }
        if !missing.is_empty() {
            self.refetch(block_id, missing, now, out);
            return;
        }
        let id = self.request_id();
        let (chunk_size, sync) = (self.config.chunk_size, self.config.sync_writes);
        let messages = row_pieces(&rows)
            .into_iter()
            .map(|rows| Message::BuildSealed {
                job: id,
                block_id,
                chunk_size,
                sync,
                rows,
            })
            .collect();
        self.builds
            .get_mut(&block_id)
            .expect("checked above")
            .disk_job = Some(id);
        self.submit(id, block_id, JobKind::Build, messages, now, out);
    }

    /// Takes the disk worker's answer to build job `id`. The sealed file is renamed
    /// into place, its name is made durable, and only then does it replace the open
    /// block, whose file is deleted. Allocations found damaged are taken out
    /// of the block, which becomes incomplete, and fetched again, so that damage on
    /// this server never reaches the sealed file.
    pub(super) fn built(
        &mut self,
        block_id: u64,
        id: u64,
        answer: Answer,
        now: Time,
        out: &mut Outbox,
    ) {
        let tmp = temp_path(&self.dir, block_id, id, BUILD_EXTENSION);
        let Some(job) = self
            .builds
            .get_mut(&block_id)
            .filter(|j| j.disk_job == Some(id))
        else {
            let _ = std::fs::remove_file(&tmp);
            return;
        };
        job.disk_job = None;
        let (lookup, attempt) = (job.lookup, job.attempt);
        match answer {
            Answer::Sealed(written) => {
                let path = self.path(block_id, SEALED_EXTENSION);
                if names::rename(&tmp, &path).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                    self.fail_build(block_id, out);
                    return;
                }
                if !self.sync_names() {
                    return;
                }
                let reply = Message::Built {
                    block_id,
                    attempt,
                    length: written.length,
                    checksum: written.checksum,
                };
                self.replace_with_sealed(block_id, SealedBlock::from_written(path, written));
                let request = self.request_id();
                out.send(lookup, request, reply);
            }
            Answer::Damaged(ids) => {
                if let Some(Block::Open(block)) = self.blocks.get_mut(&block_id) {
                    for &id in &ids {
                        block.mark_damaged((id >> 32) as u32, id as u32);
                    }
                }
                self.refetch(block_id, ids, now, out);
            }
            Answer::Failed | Answer::Scrubbed { .. } => {
                let _ = std::fs::remove_file(&tmp);
                self.fail_build(block_id, out);
            }
        }
    }

    /// Fetches `ids` again for a build, from the first source, or fails the build if
    /// it has done so too often.
    fn refetch(&mut self, block_id: u64, ids: Vec<u64>, now: Time, out: &mut Outbox) {
        let Some(fetching) = self
            .builds
            .get_mut(&block_id)
            .and_then(|job| job.fetching.as_mut())
        else {
            return;
        };
        fetching.refetches += 1;
        if fetching.refetches > TRIES_PER_SOURCE {
            self.fail_build(block_id, out);
            return;
        }
        fetching.wanted = ids.into_iter().collect();
        fetching.source = 0;
        fetching.missing_here.clear();
        fetching.tries = 0;
        self.advance_build(block_id, now, out);
    }

    /// Gives up a build and tells the lookup service.
    fn fail_build(&mut self, block_id: u64, out: &mut Outbox) {
        let Some(job) = self.remove_build(block_id) else {
            return;
        };
        let request = self.request_id();
        let fail = Message::BuildFailed {
            block_id,
            attempt: job.attempt,
        };
        out.send(job.lookup, request, fail);
    }

    /// Forgets a build, cancelling its disk job if it has one.
    pub(super) fn remove_build(&mut self, block_id: u64) -> Option<BuildJob> {
        let job = self.builds.remove(&block_id)?;
        if let Some(id) = job.disk_job {
            self.cancel(id);
        }
        Some(job)
    }

    /// Puts a sealed block in place of whatever the server held, and deletes the open
    /// file. The sealed file's name must be durable by now: once the open file is gone
    /// it is this server's only copy. A build of the block still under way is cancelled.
    fn replace_with_sealed(&mut self, block_id: u64, sealed: SealedBlock) {
        // Its file is closed, and the next read opens it.
        self.open_sealed.forget(block_id);
        let old = self.blocks.insert(block_id, Block::Sealed(sealed));
        if let Some(Block::Open(open)) = old {
            // Close the file before deleting it.
            drop(open);
            let _ = std::fs::remove_file(self.open_path(block_id));
        }
        self.remove_build(block_id);
    }

    /// Starts copying a block's sealed file from `source`, unless this server holds
    /// that version already. A copy of that version already under way goes on where it
    /// is, from `source` if the lookup service now names another server: every holder's
    /// file of one version is the same.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn fetch(
        &mut self,
        lookup: NodeId,
        stamp: u64,
        block_id: u64,
        source: NodeId,
        length: u64,
        checksum: u32,
        now: Time,
        out: &mut Outbox,
    ) {
        if let Some(Block::Sealed(block)) = self.blocks.get(&block_id)
            && block.length() == length
            && block.checksum() == checksum
        {
            out.send(
                lookup,
                stamp,
                Message::Fetched {
                    block_id,
                    length,
                    checksum,
                },
            );
            return;
        }
        if let Some(job) = self.fetches.get_mut(&block_id)
            && (job.length, job.checksum) == (length, checksum)
        {
            job.lookup = lookup;
            job.stamp = stamp;
            if job.from != source && !job.checking {
                job.from = source;
                job.tries = 0;
                self.request_piece(block_id, now, out);
            }
            return;
        }
        // A copy of another version is given up, and this one starts in a temporary
        // file of its own.
        self.abandon_fetch(block_id);
        let id = self.request_id();
        let path = temp_path(&self.dir, block_id, id, FETCH_EXTENSION);
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path);
        let Ok(file) = file else {
            return;
        };
        self.fetches.insert(
            block_id,
            FetchJob {
                from: source,
                length,
                checksum,
                lookup,
                stamp,
                id,
                file: Some(file),
                checking: false,
                received: 0,
                sent: now,
                read_request: 0,
                tries: 0,
            },
        );
        self.request_piece(block_id, now, out);
    }

    fn request_piece(&mut self, block_id: u64, now: Time, out: &mut Outbox) {
        let Some(job) = self.fetches.get_mut(&block_id) else {
            return;
        };
        job.sent = now;
        let message = Message::ReadSealed {
            block_id,
            checksum: job.checksum,
            offset: job.received,
            length: (job.length - job.received).min(SEALED_PIECE as u64) as u32,
        };
        let from = job.from;
        self.next_request += 1;
        job.read_request = self.run_base.unwrap_or(0) + self.next_request;
        out.send(from, job.read_request, message);
    }

    /// A source answered a `ReadSealed` with `NotFound`: it does not have the version
    /// being copied. The copy stops, and the lookup service is told, so that it names
    /// another source.
    pub(super) fn on_source_not_found(&mut self, from: NodeId, request: u64, out: &mut Outbox) {
        let Some((&block_id, job)) = self
            .fetches
            .iter()
            .find(|(_, job)| job.from == from && job.read_request == request)
        else {
            return;
        };
        let (lookup, length, checksum) = (job.lookup, job.length, job.checksum);
        self.abandon_fetch(block_id);
        let request = self.request_id();
        out.send(
            lookup,
            request,
            Message::FetchFailed {
                block_id,
                source: from,
                length,
                checksum,
            },
        );
    }

    /// Answers another server's request for a piece of a sealed file.
    /// `None` if the file could not be read but is kept: the error may pass, and an
    /// unanswered copier asks again, then gives up, without the lookup service taking
    /// this server for one that lacks the file.
    pub(super) fn read_sealed(
        &mut self,
        block_id: u64,
        checksum: u32,
        offset: u64,
        length: u32,
    ) -> Option<Message> {
        match self.blocks.get(&block_id) {
            Some(Block::Sealed(block)) if block.checksum() == checksum => {}
            _ => return Some(Message::NotFound),
        }
        self.reading(block_id);
        let Some(Block::Sealed(block)) = self.blocks.get(&block_id) else {
            return Some(Message::NotFound);
        };
        match block.read_range(offset, (length as usize).min(SEALED_PIECE)) {
            Ok(bytes) => Some(Message::SealedPiece {
                block_id,
                offset,
                bytes,
            }),
            Err(_) => (!self.check_sealed_file(block_id)).then_some(Message::NotFound),
        }
    }

    /// Checks the whole of a sealed file that could not be read. One that is gone, or
    /// whose contents fail, is set aside as `.corrupt`, so this server stops offering
    /// a version it no longer holds: it answers a later freeze from an empty,
    /// incomplete block, and copies the sealed version again when asked. Any other
    /// error, such as a file held by another program or too many open files, may
    /// pass, and the file is kept. Returns whether it was kept.
    pub(super) fn check_sealed_file(&mut self, block_id: u64) -> bool {
        let Some(Block::Sealed(block)) = self.blocks.get(&block_id) else {
            return false;
        };
        let (length, checksum) = (block.length(), block.checksum());
        block.close();
        let path = self.path(block_id, SEALED_EXTENSION);
        let bad = match SealedBlock::open(&path, block_id) {
            Ok(b) => b.length() != length || b.checksum() != checksum,
            Err(err) => matches!(
                err.kind(),
                std::io::ErrorKind::InvalidData
                    | std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::UnexpectedEof
            ),
        };
        if bad {
            self.set_aside(block_id);
        }
        !bad
    }

    /// Sets aside a sealed file found damaged or gone: it is renamed `.corrupt`, and
    /// the server no longer holds the block. It answers a later freeze from an empty,
    /// incomplete block, and copies the sealed version again when asked.
    ///
    /// The server then registers again at its next tick, listing what it now holds,
    /// so that the lookup service sees the copy is gone and repairs it.
    pub(super) fn set_aside(&mut self, block_id: u64) {
        if let Some(Block::Sealed(block)) = self.blocks.get(&block_id) {
            block.close();
        }
        self.open_sealed.forget(block_id);
        self.blocks.remove(&block_id);
        let path = self.path(block_id, SEALED_EXTENSION);
        let _ = std::fs::rename(&path, path.with_extension(CORRUPT_EXTENSION));
        self.registered = false;
        self.last_register = None;
        self.register_from = u64::MAX;
    }

    /// Takes a piece of a sealed file being copied, and puts the file in place once it
    /// is whole and checks out.
    pub(super) fn on_sealed_piece(
        &mut self,
        from: NodeId,
        block_id: u64,
        offset: u64,
        bytes: &[u8],
        now: Time,
        out: &mut Outbox,
    ) {
        let Some(job) = self.fetches.get_mut(&block_id) else {
            return;
        };
        if job.from != from
            || offset != job.received
            || bytes.is_empty()
            || offset + bytes.len() as u64 > job.length
        {
            return;
        }
        let Some(file) = job.file.as_mut() else {
            // The disk worker is checking the copy.
            return;
        };
        let written = file
            .seek(SeekFrom::Start(offset))
            .and_then(|_| file.write_all(bytes));
        if written.is_err() {
            self.abandon_fetch(block_id);
            return;
        }
        job.received += bytes.len() as u64;
        job.tries = 0;
        if job.received < job.length {
            self.request_piece(block_id, now, out);
            return;
        }
        // Closed, so that the worker can check it and the server rename it.
        drop(job.file.take());
        job.checking = true;
        let id = job.id;
        let sync = self.config.sync_writes;
        let check = Message::CheckSealed {
            job: id,
            block_id,
            sync,
        };
        self.submit(id, block_id, JobKind::Check, vec![check], now, out);
    }

    /// Takes the disk worker's answer to the check of copy `id`: a copy that checks
    /// out as the version asked for is renamed into place, its name made durable before
    /// the open file is deleted.
    pub(super) fn checked(&mut self, block_id: u64, id: u64, answer: Answer, out: &mut Outbox) {
        let tmp = temp_path(&self.dir, block_id, id, FETCH_EXTENSION);
        if self.fetches.get(&block_id).is_none_or(|job| job.id != id) {
            let _ = std::fs::remove_file(&tmp);
            return;
        }
        let job = self.fetches.remove(&block_id).expect("checked above");
        let written = match answer {
            Answer::Sealed(written)
                if written.length == job.length && written.checksum == job.checksum =>
            {
                written
            }
            _ => {
                let _ = std::fs::remove_file(&tmp);
                return;
            }
        };
        // Another version of the sealed file may be in place, and open.
        if let Some(Block::Sealed(old)) = self.blocks.get(&block_id) {
            old.close();
        }
        let path = self.path(block_id, SEALED_EXTENSION);
        if names::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return;
        }
        if !self.sync_names() {
            return;
        }
        self.replace_with_sealed(block_id, SealedBlock::from_written(path, written));
        out.send(
            job.lookup,
            job.stamp,
            Message::Fetched {
                block_id,
                length: job.length,
                checksum: job.checksum,
            },
        );
    }

    /// Gives up a copy, cancelling its check if the disk worker has it, and deletes
    /// its temporary file.
    pub(super) fn abandon_fetch(&mut self, block_id: u64) {
        let Some(job) = self.fetches.remove(&block_id) else {
            return;
        };
        drop(job.file);
        if job.checking {
            self.cancel(job.id);
        } else {
            let _ = std::fs::remove_file(temp_path(&self.dir, block_id, job.id, FETCH_EXTENSION));
        }
    }

    /// Repeats requests of builds and copies that have gone unanswered.
    pub(super) fn retry_jobs(&mut self, now: Time, out: &mut Outbox) {
        let retry = self.config.retry_interval;
        let stalled: Vec<u64> = self
            .builds
            .iter_mut()
            .filter(|(_, job)| job.disk_job.is_none())
            .filter_map(|(&block_id, job)| {
                let fetching = job.fetching.as_mut()?;
                if fetching.sent.is_some_and(|t| now >= t.after(retry)) {
                    fetching.tries += 1;
                    if fetching.tries >= TRIES_PER_SOURCE {
                        fetching.source += 1;
                        fetching.missing_here.clear();
                        fetching.tries = 0;
                    }
                    Some(block_id)
                } else {
                    None
                }
            })
            .collect();
        for block_id in stalled {
            self.advance_build(block_id, now, out);
        }
        let stalled: Vec<u64> = self
            .fetches
            .iter()
            .filter(|(_, job)| !job.checking && now >= job.sent.after(retry))
            .map(|(&block_id, _)| block_id)
            .collect();
        // A copy whose source stays silent gives up. If the copy is still wanted, the
        // lookup service's next `Fetch` starts it again, from a live holder.
        for block_id in stalled {
            let job = self.fetches.get_mut(&block_id).expect("listed above");
            job.tries += 1;
            if job.tries > TRIES_PER_SOURCE {
                self.abandon_fetch(block_id);
            } else {
                self.request_piece(block_id, now, out);
            }
        }
    }
}
