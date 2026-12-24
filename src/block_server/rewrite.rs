//! A block server's part in giving space back: replacing a sealed file with one that holds
//! only what is still used, and deleting a block nobody uses.
//!
//! The lookup service sends `Rewrite` with the version of the sealed file it means and the
//! ids to keep. The disk worker writes the new file under a temporary name. The server then
//! renames it over the old one and answers with the new version. The other servers of the
//! block's set copy the new file later, when the lookup service sends them `Fetch`.
//!
//! The lookup service hears of the new version only after the old file is gone from this
//! server. If the answer is lost, the lookup service still believes that this server holds
//! the old version. So the server remembers its last rewrite, and answers a repeat of the
//! request from that. It gives up the rewrites under way when it registers, because the list
//! it registers with names the old files.

use super::jobs::{Answer, JobKind};
use super::{
    BUILD_EXTENSION, Block, BlockServer, SEALED_EXTENSION, SealedBlock, sealed, temp_path,
};
use crate::host::WorkerHost;
use crate::service::{Outbox, names};
use crate::wire::runs::{Piece, Pieces, pieces};
use crate::wire::{Message, NodeId, RewriteEnd, Time};

/// The length and checksum that name one sealed file of a block.
type Version = (u64, u32);

/// A sealed file this server is replacing with a smaller one.
#[derive(Debug)]
pub(super) struct RewriteJob {
    lookup: NodeId,
    /// The stamp of the latest `Rewrite` for this job, which the answer echoes.
    stamp: u64,
    /// The file being replaced.
    version: Version,
    /// The ids to keep, as they arrive.
    keep: Pieces,
    /// The disk worker's job, once every id has arrived.
    disk_job: Option<u64>,
}

/// The rewrites under way, and the last one done.
#[derive(Debug, Default)]
pub(super) struct Rewrites {
    jobs: std::collections::BTreeMap<u64, RewriteJob>,
    last: Option<LastRewrite>,
}

#[derive(Debug, Clone, Copy)]
struct LastRewrite {
    block_id: u64,
    old: Version,
    new: Version,
}

impl<H: WorkerHost> BlockServer<H> {
    /// The version of the sealed file of `block_id`, if the server holds one.
    fn sealed_version(&self, block_id: u64) -> Option<Version> {
        match self.blocks.get(&block_id) {
            Some(Block::Sealed(block)) => Some((block.length(), block.checksum())),
            _ => None,
        }
    }

    /// Takes a piece of the list of ids to keep of the sealed file `version`. Once the list
    /// is whole, the disk worker gets the job.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn rewrite(
        &mut self,
        lookup: NodeId,
        stamp: u64,
        block_id: u64,
        version: Version,
        piece: Piece,
        now: Time,
        out: &mut Outbox,
    ) {
        let held = self.sealed_version(block_id);
        if held != Some(version) {
            // One answer for all pieces of the list.
            if piece.offset != 0 {
                return;
            }
            let last = self.rewrites.last.filter(|last| {
                (last.block_id, last.old, Some(last.new)) == (block_id, version, held)
            });
            let answer = match (last, held) {
                (Some(last), _) => {
                    let (length, checksum) = last.new;
                    rewrite_ended(block_id, version, RewriteEnd::Sealed { length, checksum })
                }
                // The lookup service has another version on record for this server. It
                // corrects that, and has the server copy the version it should hold.
                (None, Some((length, checksum))) => Message::AlreadySealed {
                    block_id,
                    length,
                    checksum,
                },
                (None, None) => rewrite_ended(block_id, version, RewriteEnd::Failed),
            };
            out.send(lookup, stamp, answer);
            return;
        }
        // A copy still under way is of a version the block no longer has.
        self.abandon_fetch(block_id);
        if (self.rewrites.jobs.get(&block_id)).is_some_and(|job| job.version != version) {
            self.abandon_rewrite(block_id);
        }
        let job = (self.rewrites.jobs.entry(block_id)).or_insert_with(|| RewriteJob {
            lookup,
            stamp,
            version,
            keep: Pieces::default(),
            disk_job: None,
        });
        (job.lookup, job.stamp) = (lookup, stamp);
        if job.disk_job.is_some() {
            return;
        }
        job.keep.add(piece);
        let Some(keep) = job.keep.complete() else {
            return;
        };
        let id = self.request_id();
        let (length, checksum) = version;
        let (chunk_size, sync) = (self.config.chunk_size, self.config.sync_writes);
        let messages = pieces(&keep)
            .into_iter()
            .map(|keep| Message::RewriteSealed {
                job: id,
                block_id,
                length,
                checksum,
                chunk_size,
                sync,
                keep,
            })
            .collect();
        let job = self.rewrites.jobs.get_mut(&block_id);
        job.expect("inserted above").disk_job = Some(id);
        self.submit(id, block_id, JobKind::Rewrite, messages, now, out);
    }

    /// Takes the disk worker's answer to rewrite job `id`. The new file is renamed over the
    /// old one, and its name is made durable before the lookup service hears of it.
    pub(super) fn rewritten(&mut self, block_id: u64, id: u64, answer: Answer, out: &mut Outbox) {
        let tmp = temp_path(&self.dir, block_id, id, BUILD_EXTENSION);
        let job = self.rewrites.jobs.get(&block_id);
        if job.is_none_or(|job| job.disk_job != Some(id)) {
            let _ = std::fs::remove_file(&tmp);
            return;
        }
        let job = self.rewrites.jobs.remove(&block_id).expect("checked above");
        // The file may have been set aside, or dropped, since the worker read it.
        let held = self.sealed_version(block_id) == Some(job.version);
        let end = match answer {
            Answer::Sealed(written) if held => {
                let (length, checksum) = (written.length, written.checksum);
                match self.replace_sealed(block_id, &tmp, written) {
                    Some(true) => {
                        self.rewrites.last = Some(LastRewrite {
                            block_id,
                            old: job.version,
                            new: (length, checksum),
                        });
                        RewriteEnd::Sealed { length, checksum }
                    }
                    Some(false) => RewriteEnd::Failed,
                    // The server is stopping, and must not say what it cannot promise.
                    None => return,
                }
            }
            Answer::Damaged(ids) if !ids.is_empty() => RewriteEnd::Missing { id: ids[0] },
            answer => {
                let _ = std::fs::remove_file(&tmp);
                if held && matches!(answer, Answer::Scrubbed { whole: false }) {
                    self.set_aside(block_id);
                }
                RewriteEnd::Failed
            }
        };
        out.send(
            job.lookup,
            job.stamp,
            rewrite_ended(block_id, job.version, end),
        );
    }

    /// Puts the sealed file at `tmp`, checked and synced, in place of what the server holds
    /// of the block. Returns false if it could not be renamed, and `None` if its name could
    /// not be made durable, which stops the server.
    pub(super) fn replace_sealed(
        &mut self,
        block_id: u64,
        tmp: &std::path::Path,
        written: sealed::Written,
    ) -> Option<bool> {
        // Another version of the sealed file may be in place, and open.
        if let Some(Block::Sealed(old)) = self.blocks.get(&block_id) {
            old.close();
        }
        let path = self.path(block_id, SEALED_EXTENSION);
        if names::rename(tmp, &path).is_err() {
            let _ = std::fs::remove_file(tmp);
            return Some(false);
        }
        if !self.sync_names() {
            return None;
        }
        self.replace_with_sealed(block_id, SealedBlock::from_written(path, written));
        Some(true)
    }

    /// Gives up the rewrite of `block_id`, if one is under way.
    pub(super) fn abandon_rewrite(&mut self, block_id: u64) {
        let job = self.rewrites.jobs.remove(&block_id);
        if let Some(id) = job.and_then(|job| job.disk_job) {
            self.cancel(id);
        }
    }

    /// Gives up every rewrite under way.
    pub(super) fn abandon_rewrites(&mut self) {
        let blocks: Vec<u64> = self.rewrites.jobs.keys().copied().collect();
        for block_id in blocks {
            self.abandon_rewrite(block_id);
        }
    }
}

fn rewrite_ended(block_id: u64, (length, checksum): Version, end: RewriteEnd) -> Message {
    Message::RewriteEnded {
        block_id,
        length,
        checksum,
        end,
    }
}
