//! A block server's side of its disk worker: the worker has one job at a time and the
//! others wait in a queue here. A job it has not answered is sent again every
//! `retry_interval`, and a worker that has not answered within `disk_timeout` of
//! being handed its job is replaced. A job that is cancelled while the worker has it
//! is kept until it answers or times out, only to clean up after it.

use std::collections::{BTreeMap, VecDeque};

use super::{
    BUILD_EXTENSION, BlockServer, FETCH_EXTENSION, OPEN_EXTENSION, block_path, disk, sealed,
    temp_path,
};
use crate::host::WorkerHost;
use crate::service::Outbox;
use crate::wire::chunk::Codec;
use crate::wire::disk::{DiskOutcome, RowPieces, TableRow};
use crate::wire::{Message, NodeId, Time};

/// What a job is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum JobKind {
    /// Building a sealed file from an open one, under `<block>.<job>.build`.
    Build,
    /// Checking a copied sealed file, `<block>.<job>.fetch`.
    Check,
    /// Scrubbing a sealed file in place, `<block>.sealed`. It has no file of its own.
    Scrub,
    /// Writing a sealed file that holds less than the one in place, under
    /// `<block>.<job>.build`.
    Rewrite,
}

/// A job for the disk worker.
#[derive(Debug)]
struct DiskJob {
    block_id: u64,
    kind: JobKind,
    /// What the worker is sent, again on each resend.
    messages: Vec<Message>,
    /// Cancelled: kept only to clean up after it.
    cancelled: bool,
    /// The chunk table of a sealed answer, as its pieces arrive.
    table: RowPieces<TableRow>,
}

/// A whole answer to a job.
#[derive(Debug)]
pub(super) enum Answer {
    Sealed(sealed::Written),
    Damaged(Vec<u64>),
    Failed,
    Scrubbed { whole: bool },
}

/// The job the worker has.
#[derive(Debug, Clone, Copy)]
struct Handed {
    job: u64,
    /// When it was handed over, from which `disk_timeout` runs.
    at: Time,
    /// When it was last sent.
    sent: Time,
}

/// The disk worker and its jobs.
#[derive(Debug, Default)]
pub(super) struct Disk {
    worker: Option<NodeId>,
    handed: Option<Handed>,
    /// Jobs waiting for the worker, in order.
    queue: VecDeque<u64>,
    jobs: BTreeMap<u64, DiskJob>,
}

impl Disk {
    /// The worker, if one is running.
    pub(super) fn worker(&self) -> Option<NodeId> {
        self.worker
    }

    /// Takes the worker away, to stop it.
    pub(super) fn take_worker(&mut self) -> Option<NodeId> {
        self.worker.take()
    }

    /// Whether the worker has a job or one is waiting for it.
    pub(super) fn busy(&self) -> bool {
        self.handed.is_some() || !self.queue.is_empty()
    }
}

impl<H: WorkerHost> BlockServer<H> {
    /// Gives the worker job `id`, after the one it has and those waiting before it.
    pub(super) fn submit(
        &mut self,
        id: u64,
        block_id: u64,
        kind: JobKind,
        messages: Vec<Message>,
        now: Time,
        out: &mut Outbox,
    ) {
        let job = DiskJob {
            block_id,
            kind,
            messages,
            cancelled: false,
            table: RowPieces::default(),
        };
        self.disk.jobs.insert(id, job);
        self.disk.queue.push_back(id);
        self.hand_over(now, out);
    }

    /// Hands the next waiting job to the worker if it has none, starting a worker if
    /// none is running.
    fn hand_over(&mut self, now: Time, out: &mut Outbox) {
        while self.disk.handed.is_none() {
            let Some(id) = self.disk.queue.pop_front() else {
                return;
            };
            if !self.disk.jobs.contains_key(&id) {
                continue;
            }
            #[cfg(test)]
            if self.inline_disk {
                self.run_inline(id, now, out);
                continue;
            }
            let worker = self.start_worker();
            for message in &self.disk.jobs[&id].messages {
                out.send(worker, id, message.clone());
            }
            self.disk.handed = Some(Handed {
                job: id,
                at: now,
                sent: now,
            });
        }
    }

    fn start_worker(&mut self) -> NodeId {
        if let Some(worker) = self.disk.worker {
            return worker;
        }
        let dir = self.dir.clone();
        let worker = self
            .host
            .start(Box::new(move |jobs, _| disk::run(jobs, dir)));
        self.disk.worker = Some(worker);
        worker
    }

    /// For tests that call the handlers directly: the job is done at once, in this
    /// handler, and its answer taken as the worker's.
    #[cfg(test)]
    fn run_inline(&mut self, id: u64, now: Time, out: &mut Outbox) {
        let messages = self.disk.jobs[&id].messages.clone();
        let mut worker = disk::DiskWorker::new(self.dir.clone());
        let answers: Vec<Message> = messages
            .into_iter()
            .filter_map(|m| worker.handle(m))
            .flatten()
            .collect();
        for answer in answers {
            if let Message::SealedBuilt { job, outcome } = answer {
                self.on_disk_answer(job, outcome, now, out);
            }
        }
    }

    /// Takes a piece of the worker's answer to job `id`.
    pub(super) fn on_disk_answer(
        &mut self,
        id: u64,
        outcome: DiskOutcome,
        now: Time,
        out: &mut Outbox,
    ) {
        let Some(job) = self.disk.jobs.get_mut(&id) else {
            return;
        };
        let answer = match outcome {
            DiskOutcome::Sealed {
                length,
                checksum,
                codec,
                table,
            } => {
                job.table.add(table);
                let Some(rows) = job.table.complete() else {
                    return;
                };
                match Codec::from_u8(codec) {
                    Some(codec) => Answer::Sealed(sealed::Written {
                        codec,
                        length,
                        checksum,
                        rows,
                    }),
                    None => Answer::Failed,
                }
            }
            DiskOutcome::Damaged { ids } => Answer::Damaged(ids),
            DiskOutcome::Failed => Answer::Failed,
            DiskOutcome::Scrubbed { whole } => Answer::Scrubbed { whole },
        };
        self.finish(id, answer, now, out);
    }

    /// Ends job `id` with `answer`, and hands the worker the next one.
    fn finish(&mut self, id: u64, answer: Answer, now: Time, out: &mut Outbox) {
        let Some(job) = self.disk.jobs.remove(&id) else {
            return;
        };
        if self.disk.handed.is_some_and(|h| h.job == id) {
            self.disk.handed = None;
        }
        self.disk.queue.retain(|&queued| queued != id);
        if job.cancelled {
            self.clean_up(id, &job);
        } else {
            match job.kind {
                JobKind::Build => self.built(job.block_id, id, answer, now, out),
                JobKind::Check => self.checked(job.block_id, id, answer, out),
                JobKind::Scrub => self.scrubbed(job.block_id, id, answer),
                JobKind::Rewrite => self.rewritten(job.block_id, id, answer, out),
            }
        }
        self.hand_over(now, out);
    }

    /// Cancels job `id`, and deletes its temporary file. A job still waiting is
    /// forgotten. The worker's is kept until it answers or times out, and then its file
    /// is deleted again, since the worker may have held it open the first time.
    pub(super) fn cancel(&mut self, id: u64) {
        let Some(job) = self.disk.jobs.get(&id) else {
            return;
        };
        if let Some(temp) = self.temp_of(id, job) {
            let _ = std::fs::remove_file(temp);
        }
        if self.disk.handed.is_some_and(|h| h.job == id) {
            self.disk
                .jobs
                .get_mut(&id)
                .expect("checked above")
                .cancelled = true;
        } else {
            self.disk.jobs.remove(&id);
            self.disk.queue.retain(|&queued| queued != id);
        }
    }

    /// After a cancelled job: deletes its temporary file, and the open file of a block
    /// dropped meanwhile, whose deletion may have failed while the worker read it.
    fn clean_up(&self, id: u64, job: &DiskJob) {
        if let Some(temp) = self.temp_of(id, job) {
            let _ = std::fs::remove_file(temp);
        }
        if !self.blocks.contains_key(&job.block_id) {
            let _ = std::fs::remove_file(block_path(&self.dir, job.block_id, OPEN_EXTENSION));
        }
    }

    /// The job's temporary file, if it has one.
    fn temp_of(&self, id: u64, job: &DiskJob) -> Option<std::path::PathBuf> {
        let extension = match job.kind {
            JobKind::Build | JobKind::Rewrite => BUILD_EXTENSION,
            JobKind::Check => FETCH_EXTENSION,
            JobKind::Scrub => return None,
        };
        Some(temp_path(&self.dir, job.block_id, id, extension))
    }

    /// Sends the worker its job again if it is due, or replaces a worker that has
    /// taken longer than `disk_timeout`, failing its job.
    pub(super) fn tick_disk(&mut self, now: Time, out: &mut Outbox) {
        let Some(handed) = self.disk.handed else {
            return;
        };
        if now >= handed.at.after(self.config.disk_timeout) {
            if let Some(worker) = self.disk.worker.take() {
                self.host.stop(worker);
            }
            self.finish(handed.job, Answer::Failed, now, out);
        } else if now >= handed.sent.after(self.config.retry_interval)
            && let Some(worker) = self.disk.worker
        {
            for message in &self.disk.jobs[&handed.job].messages {
                out.send(worker, handed.job, message.clone());
            }
            self.disk.handed = Some(Handed {
                sent: now,
                ..handed
            });
        }
    }
}
