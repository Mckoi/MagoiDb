//! A block server's part in sealing: freezing a block and listing its ids, building the
//! sealed file, and copying a sealed file from another server.
//!
//! Building and copying span many messages, so each is kept as a job, and `tick`
//! repeats a request that has gone unanswered for `retry_interval`.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};

use super::{
    BUILD_EXTENSION, Block, BlockServer, CORRUPT_EXTENSION, FETCH_EXTENSION, OpenBlock,
    SEALED_EXTENSION, SealedBlock,
};
use crate::service::Outbox;
use crate::wire::runs::{Piece, Pieces, ids_of, pieces, runs_from_ids};
use crate::wire::{AllocId, MAX_PAYLOAD, Message, NodeId, Run, Time, allocation_checksum};

/// How many ids a builder asks a source for at once. Small in tests, so that a build
/// takes several requests.
const IDS_PER_FETCH: usize = if cfg!(test) { 4 } else { 4096 };

/// The most bytes in the body of an `Allocations` reply.
const ALLOCATIONS_BODY: usize = if cfg!(test) { 300 } else { MAX_PAYLOAD - 64 };

/// The most bytes of a sealed file in one piece.
const SEALED_PIECE: usize = if cfg!(test) { 200 } else { MAX_PAYLOAD - 64 };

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
    file: File,
    received: u64,
    sent: Time,
    /// The request id of the last `ReadSealed`, to match a `NotFound` answer to it.
    read_request: u64,
    /// How many times the last `ReadSealed` was sent again unanswered.
    tries: u32,
}

impl BlockServer {
    /// Freezes a block and returns the pieces of its id list. A sealed block answers
    /// with its length and checksum instead. A block this server does not have is
    /// created frozen, empty and incomplete, so that it can take no allocations later,
    /// and so that its empty list never stands for allocations the server once held.
    pub(super) fn freeze(&mut self, block_id: u64) -> Vec<Message> {
        // A new seal attempt makes any build of this block stale, and any copy of a
        // sealed version too: the block is being sealed again.
        self.builds.remove(&block_id);
        self.abandon_fetch(block_id);
        if !self.blocks.contains_key(&block_id) {
            let path = self.open_path(block_id);
            let sync = self.config.sync_writes;
            let Ok(block) = OpenBlock::create(&path, block_id, true, sync) else {
                return Vec::new();
            };
            self.blocks.insert(block_id, Block::Open(block));
        }
        match self.blocks.get_mut(&block_id).expect("inserted above") {
            Block::Sealed(block) => vec![Message::AlreadySealed {
                block_id,
                length: block.length(),
                checksum: block.checksum(),
            }],
            Block::Open(block) => {
                if block.freeze(self.config.sync_writes).is_err() {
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
        let job = self.builds.entry(block_id).or_insert_with(|| BuildJob {
            attempt,
            lookup,
            sources: sources.to_vec(),
            pieces: Pieces::default(),
            fetching: None,
        });
        if job.attempt > attempt {
            return;
        }
        if job.attempt < attempt {
            *job = BuildJob {
                attempt,
                lookup,
                sources: sources.to_vec(),
                pieces: Pieces::default(),
                fetching: None,
            };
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
        let _ = block.freeze(self.config.sync_writes);
        let wanted = ids_of(&contents)
            .filter(|&id| block.get((id >> 32) as u32, id as u32).is_none())
            .collect();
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
                self.builds.remove(&block_id);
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
        let sync = self.config.sync_writes;
        let Some(job) = self.builds.get_mut(&block_id) else {
            return;
        };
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
                .append(alloc.client_id, alloc.seq, *checksum, bytes, sync)
                .is_err()
            {
                fetching.missing_here.insert(*id);
                continue;
            }
            fetching.wanted.remove(id);
        }
        fetching.missing_here.extend(missing.iter().copied());
        fetching.tries = 0;
        self.advance_build(block_id, now, out);
    }

    /// Writes the sealed file from the frozen file, which now holds every allocation
    /// in the final contents, and replaces the open block with it. Each allocation is
    /// checked as it is read: one found damaged is fetched again from the sources, so
    /// that damage on this server never reaches the sealed file.
    fn finish_build(&mut self, block_id: u64, now: Time, out: &mut Outbox) {
        let Some(job) = self.builds.get(&block_id) else {
            return;
        };
        let (lookup, attempt) = (job.lookup, job.attempt);
        let contents = job.fetching.as_ref().expect("fetching").contents.clone();
        let request = self.request_id();
        let fail = Message::BuildFailed { block_id, attempt };
        let mut allocations = Vec::new();
        let mut damaged = BTreeSet::new();
        let read_all = match self.blocks.get_mut(&block_id) {
            Some(Block::Open(block)) => ids_of(&contents).try_for_each(|id| {
                match block.read_checked((id >> 32) as u32, id as u32)? {
                    Some(bytes) => allocations.push((id, bytes)),
                    None => {
                        damaged.insert(id);
                    }
                }
                Ok::<(), std::io::Error>(())
            }),
            _ => Err(std::io::ErrorKind::NotFound.into()),
        };
        if read_all.is_err() {
            self.builds.remove(&block_id);
            out.send(lookup, request, fail);
            return;
        }
        if !damaged.is_empty() {
            let job = self.builds.get_mut(&block_id).expect("checked above");
            let fetching = job.fetching.as_mut().expect("fetching");
            fetching.refetches += 1;
            if fetching.refetches > TRIES_PER_SOURCE {
                self.builds.remove(&block_id);
                out.send(lookup, request, fail);
                return;
            }
            fetching.wanted = damaged;
            fetching.source = 0;
            fetching.missing_here.clear();
            fetching.tries = 0;
            self.advance_build(block_id, now, out);
            return;
        }
        let job = self.builds.remove(&block_id).expect("checked above");
        let built = SealedBlock::build(
            &self.path(block_id, SEALED_EXTENSION),
            &self.path(block_id, BUILD_EXTENSION),
            block_id,
            &allocations,
            self.config.chunk_size as usize,
            self.config.sync_writes,
        );
        let Ok(sealed) = built else {
            out.send(job.lookup, request, fail);
            return;
        };
        let reply = Message::Built {
            block_id,
            attempt: job.attempt,
            length: sealed.length(),
            checksum: sealed.checksum(),
        };
        self.replace_with_sealed(block_id, sealed);
        out.send(job.lookup, request, reply);
    }

    /// Puts a sealed block in place of whatever the server held, and deletes the open
    /// file.
    fn replace_with_sealed(&mut self, block_id: u64, sealed: SealedBlock) {
        let old = self.blocks.insert(block_id, Block::Sealed(sealed));
        if let Some(Block::Open(open)) = old {
            // Close the file before deleting it.
            drop(open);
            let _ = std::fs::remove_file(self.open_path(block_id));
        }
        self.builds.remove(&block_id);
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
            if job.from != source {
                job.from = source;
                job.tries = 0;
                self.request_piece(block_id, now, out);
            }
            return;
        }
        let path = self.path(block_id, FETCH_EXTENSION);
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
                file,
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
        let Some(Block::Sealed(block)) = self.blocks.get(&block_id) else {
            return Some(Message::NotFound);
        };
        if block.checksum() != checksum {
            return Some(Message::NotFound);
        }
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
    fn check_sealed_file(&mut self, block_id: u64) -> bool {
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
            self.blocks.remove(&block_id);
            let _ = std::fs::rename(&path, path.with_extension(CORRUPT_EXTENSION));
        }
        !bad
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
        let written = job
            .file
            .seek(SeekFrom::Start(offset))
            .and_then(|_| job.file.write_all(bytes));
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
        let job = self.fetches.remove(&block_id).expect("checked above");
        let tmp = self.path(block_id, FETCH_EXTENSION);
        let path = self.path(block_id, SEALED_EXTENSION);
        let synced = !self.config.sync_writes || job.file.sync_all().is_ok();
        drop(job.file);
        let checked = SealedBlock::open(&tmp, block_id)
            .ok()
            .filter(|b| synced && b.length() == job.length && b.checksum() == job.checksum);
        let Some(sealed) = checked else {
            let _ = std::fs::remove_file(&tmp);
            return;
        };
        // Another version of the sealed file may be in place, and open.
        if let Some(Block::Sealed(old)) = self.blocks.get(&block_id) {
            old.close();
        }
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return;
        }
        self.replace_with_sealed(block_id, sealed.moved_to(path));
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

    pub(super) fn abandon_fetch(&mut self, block_id: u64) {
        if let Some(job) = self.fetches.remove(&block_id) {
            drop(job.file);
            let _ = std::fs::remove_file(self.path(block_id, FETCH_EXTENSION));
        }
    }

    /// Repeats requests of builds and copies that have gone unanswered.
    pub(super) fn retry_jobs(&mut self, now: Time, out: &mut Outbox) {
        let retry = self.config.retry_interval;
        let stalled: Vec<u64> = self
            .builds
            .iter_mut()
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
            .filter(|(_, job)| now >= job.sent.after(retry))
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
