//! A block server's read workers: threads that read its sealed files, so that a read
//! that misses the page cache does not keep the server's own thread waiting for the
//! disk, and several such reads are under way at once.
//!
//! A client's read of a sealed block becomes a job, and so does another server's read
//! of a piece of a sealed file, to copy it. The server starts up to `read_workers`
//! workers through its [`WorkerHost`], as it needs them, and hands each one job at a
//! time; the jobs beyond that wait here. A worker opens the file for each job and
//! closes it before it answers, so it holds no file between jobs. Reads of open blocks
//! stay on the server's thread: they are of data written lately, and an answer may
//! have to wait for the sync point.
//!
//! A worker answers a client's read itself, straight to the client, and then tells
//! the server only that the job is done. So the answer does not wait for the server's
//! thread, which beside writers is mostly in the sync point's `fsync`. The client
//! takes a reply by its request id from whichever address sends it. A read that
//! fails goes back to the server, which decides what to answer, and so does a piece,
//! which the server sends only if it still holds the version asked for.
//!
//! Clients' reads go ahead of pieces, each kind in the order it came, so that a server
//! that many others copy from still answers its clients. Once a piece has waited
//! `retry_interval`, after which its copier asks again, pieces and clients' reads take
//! turns, so that copies are not starved and a backlog of pieces never holds up a
//! client's read by more than one piece. A request for a piece that a job already
//! reads for the same server is answered by that job, under the newest request's id.
//!
//! The server renames, replaces and deletes sealed files without waiting for the
//! reads under way. A worker that has the file open goes on reading the version it
//! opened (on Windows too: the standard library opens files with `FILE_SHARE_DELETE`),
//! and one that opens it after the change reads the new version or finds it gone.
//! That is sound because an allocation's bytes never change, and a chunk goes to the
//! client with the checksum it is checked against. A client's read that fails after
//! its block changed is done again as a new one, and a piece is sent only if the
//! version it was asked from is still held when the worker answers.
//!
//! A job sent again may be answered twice, and the client takes the first answer. A
//! worker remembers its last job, so a repeat of it is answered again without reading
//! the disk: a read slower than `retry_interval` finds its repeats waiting.
//!
//! A job its worker has not answered is sent again every `retry_interval`, and a
//! worker that has not answered within `disk_timeout` of being handed its job is
//! stopped and replaced. With `read_workers` at 0 every read is done on the server's
//! thread, as before there were workers.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::seal::SEALED_PIECE;
use super::sealed;
use super::{Block, BlockServer, SEALED_EXTENSION, block_path};
use crate::host::WorkerHost;
use crate::service::{Envelope, Outbox};
use crate::transport::Endpoint;
use crate::wire::chunk::Codec;
use crate::wire::disk::{ReadOutcome, ReadTask};
use crate::wire::{
    AllocId, Message, NodeId, Time, allocation_checksum, decode_frame, encode_frame,
};

/// What a read job answers.
#[derive(Debug, Clone, Copy)]
enum Answers {
    /// A client's read of `alloc_id`, which the worker answers, from the version of
    /// its block whose file checksum is `version`.
    Read {
        alloc_id: u128,
        neighbours: bool,
        version: u32,
    },
    /// Another server's read of the piece of the sealed file of `block_id` from
    /// `offset`, in the version whose file checksum is `version`.
    Piece {
        block_id: u64,
        version: u32,
        offset: u64,
    },
}

/// A read waiting for a worker or with one.
#[derive(Debug)]
struct ReadJob {
    /// The request it answers.
    request: Envelope,
    answers: Answers,
    /// What the worker is sent, again on each resend.
    message: Message,
    /// When it was queued.
    queued: Time,
}

/// The job a worker has.
#[derive(Debug, Clone, Copy)]
struct Handed {
    job: u64,
    /// When it was handed over, from which `disk_timeout` runs.
    at: Time,
    /// When it was last sent.
    sent: Time,
}

#[derive(Debug)]
struct Worker {
    id: NodeId,
    handed: Option<Handed>,
}

/// The read workers and their jobs.
#[derive(Debug, Default)]
pub(super) struct Reads {
    /// The workers running, each with the job it has, if any.
    workers: Vec<Worker>,
    /// Clients' reads waiting for a worker, in order.
    clients: VecDeque<u64>,
    /// Other servers' reads of pieces waiting for a worker, in order.
    pieces: VecDeque<u64>,
    jobs: BTreeMap<u64, ReadJob>,
    next_job: u64,
    /// The last job handed out was a client's read, so a piece that has waited goes
    /// next.
    piece_turn: bool,
}

impl Reads {
    /// Takes every worker away, to stop them.
    pub(super) fn take_workers(&mut self) -> Vec<NodeId> {
        self.workers.drain(..).map(|w| w.id).collect()
    }

    /// The workers running.
    #[cfg(test)]
    pub(super) fn workers(&self) -> Vec<NodeId> {
        self.workers.iter().map(|w| w.id).collect()
    }

    /// How many jobs wait for a worker.
    #[cfg(test)]
    pub(super) fn waiting(&self) -> usize {
        self.clients.len() + self.pieces.len()
    }

    /// Whether a job waits.
    fn any_waiting(&self) -> bool {
        !self.clients.is_empty() || !self.pieces.is_empty()
    }

    /// Takes the job to hand out next: a piece that has waited `retry`, if the last
    /// job handed out was a client's read; else a client's read; else a piece.
    fn next_waiting(&mut self, now: Time, retry: Duration) -> Option<u64> {
        let waited = self.pieces.front().is_some_and(|piece| {
            self.jobs
                .get(piece)
                .is_none_or(|job| now >= job.queued.after(retry))
        });
        if !(waited && self.piece_turn)
            && let Some(read) = self.clients.pop_front()
        {
            self.piece_turn = true;
            return Some(read);
        }
        self.piece_turn = false;
        self.pieces.pop_front()
    }
}

impl<H: WorkerHost> BlockServer<H> {
    /// Answers a client's read: of a sealed block through a read worker, unless
    /// `read_workers` is 0, and of any other here.
    pub(super) fn on_read(
        &mut self,
        request: &Envelope,
        alloc_id: u128,
        neighbours: bool,
        now: Time,
        out: &mut Outbox,
    ) {
        if self.config.read_workers > 0
            && self.read_on_worker(request, alloc_id, neighbours, now, out)
        {
            return;
        }
        match self.read(alloc_id, neighbours) {
            Some((reply, true)) => out.reply_now(request, reply),
            Some((reply, false)) => out.reply(request, reply),
            None => {}
        }
    }

    /// Gives a read of a sealed block to a read worker. False if the block is not
    /// sealed here, and the read is to be done on this thread.
    fn read_on_worker(
        &mut self,
        request: &Envelope,
        alloc_id: u128,
        neighbours: bool,
        now: Time,
        out: &mut Outbox,
    ) -> bool {
        let id = AllocId::from_u128(alloc_id);
        let Some(Block::Sealed(block)) = self.blocks.get(&id.block_id) else {
            return false;
        };
        let Some(row) = block.find(id.local()) else {
            out.reply_now(request, Message::NotFound);
            return true;
        };
        let task = ReadTask::Answer {
            client: request.from,
            request_id: request.request_id,
            neighbours,
            codec: block.codec().as_u8(),
            raw: row.raw,
            checksum: row.checksum,
            local: id.local(),
        };
        let answers = Answers::Read {
            alloc_id,
            neighbours,
            version: block.checksum(),
        };
        let range = (id.block_id, row.offset, row.stored);
        self.submit_read(request, answers, range, task, now, out);
        true
    }

    /// Gives another server's read of a piece of a sealed file, `(block_id, checksum,
    /// offset, length)`, to a read worker. Answered `NotFound` if this server does not
    /// hold that version.
    pub(super) fn read_sealed_on_worker(
        &mut self,
        request: &Envelope,
        (block_id, checksum, offset, length): (u64, u32, u64, u32),
        now: Time,
        out: &mut Outbox,
    ) {
        let length = match self.blocks.get(&block_id) {
            Some(Block::Sealed(block)) if block.checksum() == checksum => (length as usize)
                .min(SEALED_PIECE)
                .min(block.length().saturating_sub(offset) as usize),
            _ => {
                out.reply(request, Message::NotFound);
                return;
            }
        };
        // Asked again while a job reads it: that job answers, under the newest id,
        // which is the one the copier matches a `NotFound` to. A late repeat of an
        // older request leaves it.
        let same = self.reads.jobs.values_mut().find(|job| {
            job.request.from == request.from
                && matches!(
                    job.answers,
                    Answers::Piece { block_id: b, version: v, offset: o }
                        if (b, v, o) == (block_id, checksum, offset)
                )
        });
        if let Some(job) = same {
            if request.request_id > job.request.request_id {
                job.request = request.clone();
            }
            return;
        }
        let answers = Answers::Piece {
            block_id,
            version: checksum,
            offset,
        };
        let range = (block_id, offset, length as u32);
        self.submit_read(request, answers, range, ReadTask::Stored, now, out);
    }

    /// Queues a job that reads `(block_id, offset, length)` of a sealed file for
    /// `request`, and hands it out if a worker is free.
    fn submit_read(
        &mut self,
        request: &Envelope,
        answers: Answers,
        (block_id, offset, length): (u64, u64, u32),
        task: ReadTask,
        now: Time,
        out: &mut Outbox,
    ) {
        let job = self.reads.next_job;
        self.reads.next_job += 1;
        let message = Message::ReadJob {
            job,
            block_id,
            offset,
            length,
            task,
        };
        let queue = match answers {
            Answers::Read { .. } => &mut self.reads.clients,
            Answers::Piece { .. } => &mut self.reads.pieces,
        };
        queue.push_back(job);
        self.reads.jobs.insert(
            job,
            ReadJob {
                request: request.clone(),
                answers,
                message,
                queued: now,
            },
        );
        self.hand_out_reads(now, out);
    }

    /// Hands waiting jobs to the workers that have none, starting workers up to
    /// `read_workers`.
    fn hand_out_reads(&mut self, now: Time, out: &mut Outbox) {
        let retry = self.config.retry_interval;
        while self.reads.any_waiting() {
            #[cfg(test)]
            if self.inline_disk {
                let job = self.reads.next_waiting(now, retry).expect("one waits");
                self.read_inline(job, now, out);
                continue;
            }
            let Some(i) = self.idle_read_worker() else {
                return;
            };
            let job = self.reads.next_waiting(now, retry).expect("one waits");
            let reads = &mut self.reads;
            let Some(read) = reads.jobs.get(&job) else {
                continue;
            };
            let worker = &mut reads.workers[i];
            // It reads only a sealed file, which is durable, so it need not wait for
            // the sync point.
            out.send_now(worker.id, job, read.message.clone());
            worker.handed = Some(Handed {
                job,
                at: now,
                sent: now,
            });
        }
    }

    /// A worker with no job, started if every one running has a job and fewer than
    /// `read_workers` run.
    fn idle_read_worker(&mut self) -> Option<usize> {
        if let Some(i) = self.reads.workers.iter().position(|w| w.handed.is_none()) {
            return Some(i);
        }
        if self.reads.workers.len() >= self.config.read_workers {
            return None;
        }
        let dir = self.dir.clone();
        let id = self.host.start(Box::new(move |jobs, _| run(jobs, dir)));
        self.reads.workers.push(Worker { id, handed: None });
        Some(self.reads.workers.len() - 1)
    }

    /// For tests that call the handlers directly: the job is done at once, in this
    /// handler, and its outcome taken as a worker's.
    #[cfg(test)]
    fn read_inline(&mut self, job: u64, now: Time, out: &mut Outbox) {
        let Some(read) = self.reads.jobs.remove(&job) else {
            return;
        };
        let Message::ReadJob {
            block_id,
            offset,
            length,
            task,
            ..
        } = read.message
        else {
            unreachable!("a read job's message is a ReadJob");
        };
        let (outcome, reply) = read_job(&self.dir, block_id, offset, length, task);
        if let Some((client, request_id, reply)) = reply {
            out.send_now(client, request_id, reply);
        }
        self.answer_read(read, Some(outcome), now, out);
    }

    /// Takes a read worker's answer to job `job`, and hands that worker the next one.
    pub(super) fn on_read_done(
        &mut self,
        from: NodeId,
        job: u64,
        outcome: ReadOutcome,
        now: Time,
        out: &mut Outbox,
    ) {
        let Some(worker) = self.reads.workers.iter_mut().find(|w| w.id == from) else {
            return;
        };
        if worker.handed.is_none_or(|h| h.job != job) {
            return;
        }
        worker.handed = None;
        if let Some(read) = self.reads.jobs.remove(&job) {
            self.answer_read(read, Some(outcome), now, out);
        }
        self.hand_out_reads(now, out);
    }

    /// Answers a job's request from its worker's outcome, or `None` if the worker
    /// timed out.
    fn answer_read(
        &mut self,
        read: ReadJob,
        outcome: Option<ReadOutcome>,
        now: Time,
        out: &mut Outbox,
    ) {
        let (alloc_id, neighbours, version) = match read.answers {
            Answers::Read {
                alloc_id,
                neighbours,
                version,
            } => (alloc_id, neighbours, version),
            Answers::Piece {
                block_id,
                version,
                offset,
            } => {
                let piece = (block_id, version, offset);
                return self.answer_piece(&read.request, piece, outcome, out);
            }
        };
        // The worker has answered the client.
        if outcome == Some(ReadOutcome::Answered) {
            return;
        }
        let block_id = AllocId::from_u128(alloc_id).block_id;
        match self.blocks.get(&block_id) {
            // As for a read on this thread that fails: no answer, and the client asks
            // another server.
            Some(Block::Sealed(block)) if block.checksum() == version => {}
            // The block changed while the job was under way, so the read is done
            // again as a new one: it may be gone, open again after a set-aside, or
            // another version.
            _ => self.on_read(&read.request, alloc_id, neighbours, now, out),
        }
    }

    /// Answers another server's read of a piece, `(block_id, version, offset)`, as it
    /// is answered on the server's thread, if the version it asked for is still held.
    fn answer_piece(
        &mut self,
        request: &Envelope,
        (block_id, version, offset): (u64, u32, u64),
        outcome: Option<ReadOutcome>,
        out: &mut Outbox,
    ) {
        let held = matches!(
            self.blocks.get(&block_id),
            Some(Block::Sealed(block)) if block.checksum() == version
        );
        let reply = match outcome {
            Some(ReadOutcome::Stored { bytes }) if held => Message::SealedPiece {
                block_id,
                offset,
                bytes,
            },
            // The file is checked whole, and kept unless it is damaged or gone, when
            // this server no longer holds the version.
            Some(ReadOutcome::Failed) if held => {
                if self.check_sealed_file(block_id) {
                    return;
                }
                Message::NotFound
            }
            // Timed out: no answer, and the copier asks again.
            None if held => return,
            _ => Message::NotFound,
        };
        out.reply(request, reply);
    }

    /// Sends each worker its job again if it is due, and stops a worker that has
    /// taken longer than `disk_timeout` over its job, failing the job. Then hands the
    /// waiting jobs out, starting workers again.
    pub(super) fn tick_reads(&mut self, now: Time, out: &mut Outbox) {
        let (timeout, retry) = (self.config.disk_timeout, self.config.retry_interval);
        let mut failed = Vec::new();
        let Self { reads, host, .. } = self;
        reads.workers.retain_mut(|worker| {
            let Some(handed) = worker.handed else {
                return true;
            };
            if now >= handed.at.after(timeout) {
                host.stop(worker.id);
                failed.push(handed.job);
                return false;
            }
            if now >= handed.sent.after(retry) {
                out.send_now(
                    worker.id,
                    handed.job,
                    reads.jobs[&handed.job].message.clone(),
                );
                worker.handed = Some(Handed {
                    sent: now,
                    ..handed
                });
            }
            true
        });
        for job in failed {
            if let Some(read) = self.reads.jobs.remove(&job) {
                self.answer_read(read, None, now, out);
            }
        }
        self.hand_out_reads(now, out);
    }
}

/// A worker's reply to a client: the client, its request id and the reply.
pub(crate) type ClientReply = (NodeId, u64, Message);

/// Does one read job: reads `length` bytes of the sealed file of `block_id` from
/// `offset`, and makes of them what `task` says. Returns the outcome for the server,
/// and for a client's read that did not fail, the reply to send the client first.
pub(crate) fn read_job(
    dir: &Path,
    block_id: u64,
    offset: u64,
    length: u32,
    task: ReadTask,
) -> (ReadOutcome, Option<ClientReply>) {
    let path = block_path(dir, block_id, SEALED_EXTENSION);
    let Ok(stored) = sealed::read_once(&path, offset, length as usize) else {
        return (ReadOutcome::Failed, None);
    };
    let ReadTask::Answer {
        client,
        request_id,
        neighbours,
        codec,
        raw,
        checksum,
        local,
    } = task
    else {
        return (ReadOutcome::Stored { bytes: stored }, None);
    };
    let reply = answer(block_id, (neighbours, codec, raw, checksum, local), stored);
    (ReadOutcome::Answered, Some((client, request_id, reply)))
}

/// The reply to a client's read of allocation `local` of `block_id`, from the chunk
/// stored as `stored`, `(neighbours, codec, raw, checksum, local)` as in
/// [`ReadTask::Answer`]: the chunk as it is stored if asked for with its neighbours
/// or if it is damaged, which the client then finds and asks another server, and
/// otherwise the allocation, or `NotFound` if the chunk does not hold it.
fn answer(
    block_id: u64,
    (neighbours, codec, raw, checksum, local): (bool, u8, u32, u32, u64),
    stored: Vec<u8>,
) -> Message {
    let chunk = |bytes| Message::Chunk {
        block_id,
        codec,
        raw_length: raw,
        checksum,
        bytes,
    };
    if neighbours {
        return chunk(stored);
    }
    let entries =
        Codec::from_u8(codec).and_then(|codec| sealed::unpack(codec, raw, checksum, &stored).ok());
    let Some(entries) = entries else {
        return chunk(stored);
    };
    let id = AllocId::from_local(block_id, local);
    match entries.into_iter().find(|(l, _)| *l == local) {
        Some((_, bytes)) => Message::Allocation {
            alloc_id: id.as_u128(),
            checksum: allocation_checksum(id, &bytes),
            bytes,
        },
        None => Message::NotFound,
    }
}

/// A frame a worker sends: to whom, under which request id, and what.
pub(crate) type ToSend = (NodeId, u64, Message);

/// A read worker's state between jobs.
#[derive(Debug)]
pub(crate) struct ReadWorker {
    /// The server's directory.
    dir: PathBuf,
    /// The last job done and what it sent, sent again for a repeat of it: the server
    /// sends a job again every `retry_interval` until it hears it is done, so a read
    /// slower than that finds repeats waiting, which must not each read the disk.
    last: Option<(u64, Vec<ToSend>)>,
}

impl ReadWorker {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self { dir, last: None }
    }

    /// Takes a job from `server`, sent under `request_id`, and returns what to send:
    /// for a client's read the client's reply first, so that the server hears the
    /// job is done only once it is, then the answer to the server.
    pub(crate) fn handle(
        &mut self,
        server: NodeId,
        request_id: u64,
        message: Message,
    ) -> Option<Vec<ToSend>> {
        let Message::ReadJob {
            job,
            block_id,
            offset,
            length,
            task,
        } = message
        else {
            return None;
        };
        if let Some((done, sends)) = &self.last
            && *done == job
        {
            return Some(sends.clone());
        }
        let (outcome, reply) = read_job(&self.dir, block_id, offset, length, task);
        let mut sends: Vec<ToSend> = reply.into_iter().collect();
        sends.push((server, request_id, Message::ReadDone { job, outcome }));
        self.last = Some((job, sends.clone()));
        Some(sends)
    }
}

/// A read worker's loop: answers each job that arrives on `jobs`, until `jobs` is
/// closed.
pub(crate) fn run<E: Endpoint>(jobs: E, dir: PathBuf) {
    let mut worker = ReadWorker::new(dir);
    loop {
        let Some((sender, frame)) = jobs.recv(Duration::from_secs(3600)) else {
            if jobs.is_closed() {
                return;
            }
            continue;
        };
        let Ok(frame) = decode_frame(&frame) else {
            continue;
        };
        if frame.from != sender {
            continue;
        }
        let Some(sends) = worker.handle(sender, frame.request_id, frame.message) else {
            continue;
        };
        if jobs.is_closed() {
            return;
        }
        for (to, request_id, message) in sends {
            jobs.send(to, encode_frame(request_id, jobs.id(), &message));
        }
    }
}
