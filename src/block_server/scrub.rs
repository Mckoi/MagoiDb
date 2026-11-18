//! The scrub: after startup, the disk worker reads each sealed file the server found
//! there whole, once, and checks it. Startup reads only each file's metadata (see
//! `SealedBlock::open_metadata`), so damage inside a chunk, or to the file checksum,
//! is found here, or by a read.
//!
//! One file is scrubbed at a time, and only while the worker has nothing else to do,
//! so builds and copies go first. After a file of `length` bytes, the next waits
//! `length / scrub_rate` seconds. A file that is damaged is set aside as a read that
//! fails sets one aside (`check_sealed_file`). One that cannot be read is kept: the
//! read may have failed for another reason.

use std::time::Duration;

use super::jobs::{Answer, JobKind};
use super::{Block, BlockServer, SEALED_EXTENSION};
use crate::host::WorkerHost;
use crate::service::Outbox;
use crate::wire::{Message, Time};

/// A sealed file to scrub: its block and the version found at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ToScrub {
    pub(super) block_id: u64,
    pub(super) length: u64,
    pub(super) checksum: u32,
}

/// The scrub's progress.
#[derive(Debug, Default)]
pub(super) struct Scrub {
    /// Files found at startup and not yet scrubbed, in block order.
    pub(super) waiting: std::collections::VecDeque<ToScrub>,
    /// The file the worker is scrubbing, and its job.
    pub(super) under_way: Option<(u64, ToScrub)>,
    /// When the next file may start.
    pub(super) next: Option<Time>,
}

impl<H: WorkerHost> BlockServer<H> {
    /// Hands the worker the next file to scrub, if it is idle and the next one is due.
    /// A file whose block has since been dropped or replaced by another version is
    /// passed over: a new version was checked whole when it was built or copied.
    pub(super) fn scrub_next(&mut self, now: Time, out: &mut Outbox) {
        if self.scrub.under_way.is_some()
            || self.disk.busy()
            || self.scrub.next.is_some_and(|next| now < next)
        {
            return;
        }
        while let Some(file) = self.scrub.waiting.pop_front() {
            let same = match self.blocks.get(&file.block_id) {
                Some(Block::Sealed(block)) => {
                    block.length() == file.length && block.checksum() == file.checksum
                }
                _ => false,
            };
            if !same {
                continue;
            }
            let job = self.request_id();
            let pause = file.length as f64 / self.config.scrub_rate as f64;
            self.scrub.next = Some(now.after(Duration::from_secs_f64(pause)));
            self.scrub.under_way = Some((job, file));
            let message = Message::ScrubSealed {
                job,
                block_id: file.block_id,
                length: file.length,
                checksum: file.checksum,
            };
            self.submit(job, file.block_id, JobKind::Scrub, vec![message], now, out);
            return;
        }
    }

    /// Takes the worker's answer to scrub job `id`. A damaged file is set aside if it
    /// is still the version scrubbed. If the block was dropped meanwhile, its file is
    /// deleted again, since the first deletion may have failed while the worker read it.
    pub(super) fn scrubbed(&mut self, block_id: u64, id: u64, answer: Answer) {
        let Some((job, file)) = self.scrub.under_way else {
            return;
        };
        if job != id {
            return;
        }
        self.scrub.under_way = None;
        match self.blocks.get(&block_id) {
            Some(Block::Sealed(block))
                if block.length() == file.length && block.checksum() == file.checksum =>
            {
                if matches!(answer, Answer::Scrubbed { whole: false }) {
                    self.set_aside(block_id);
                }
            }
            Some(_) => {}
            None => {
                let _ = std::fs::remove_file(self.path(block_id, SEALED_EXTENSION));
            }
        }
    }

    /// The files still to scrub, and the one under way.
    #[cfg(test)]
    pub(crate) fn scrubs_left(&self) -> usize {
        self.scrub.waiting.len() + usize::from(self.scrub.under_way.is_some())
    }
}
