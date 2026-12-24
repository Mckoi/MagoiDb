//! Giving space back: replacing sealed files with smaller ones, and deleting blocks.
//!
//! The sweeper finds out what is no longer used. For one version of a block's sealed file
//! it sends `Rewrite` with the ids to keep. This service decides whether that may be done
//! now, and answers `RewriteEnded` when it is done or refused.
//!
//! **Which blocks.** The block must be sealed, in the version the request names. It must be
//! below its group's line, and every partition of the group must have that line in a
//! committed entry of its log. From then on no partition takes a commit that wrote to the
//! block. A block of no group is never touched.
//!
//! **A rewrite.** One server of the set writes the new file and puts it in place of its old
//! one. The new version is then journaled, with that server as its only holder, and the
//! repair pass has the other servers copy it. Until they have, their old files hold all that
//! the new one does. So a rewrite starts only while every server of the set is alive and
//! holds the version. If the new file is lost before it was copied, the block is sealed
//! again from an old one (see [`seal`](super::seal)), and the sweeper finds it again later.
//!
//! **A deletion.** The block is journaled as freed, and then its servers are told to delete
//! it. A server that was away hears of it when it registers. Every id below the next new one
//! was a block once, so an id among those that the journal has no block for was freed. An id
//! the journal never gave out is left alone, in case the journal is the one at fault.
//!
//! A server does one rewrite at a time, and its rewrites read `rewrite_rate` bytes a second
//! on average. The requests live in memory alone. After a restart of this service the
//! sweeper sends its request again.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use super::LookupService;
use super::journal::Record;
use crate::service::Outbox;
use crate::wire::runs::{Piece, Pieces, pieces};
use crate::wire::{BlockState, Message, NO_GROUP, NodeId, RewriteEnd, Run, Time};

/// The length and checksum that name one sealed file of a block.
type Version = (u64, u32);

/// The rewrites asked for, and the deletions that servers have not confirmed.
#[derive(Debug, Default)]
pub(super) struct Rewrites {
    jobs: BTreeMap<u64, Job>,
    /// When each server may start its next rewrite.
    next: BTreeMap<NodeId, Time>,
    /// The servers told to delete a freed block that have not said they did.
    dropping: BTreeSet<(u64, NodeId)>,
}

/// One block to rewrite.
#[derive(Debug)]
struct Job {
    version: Version,
    /// Who asked, each with its latest request.
    asked_by: BTreeMap<NodeId, u64>,
    arrived: Time,
    /// The ids to keep, as they arrive.
    pieces: Pieces,
    /// The same ids, once all have arrived.
    keep: Option<Vec<Run>>,
    /// The server that writes the new file.
    writer: Option<Writer>,
    /// The servers that could not, or went silent.
    failed: BTreeSet<NodeId>,
}

#[derive(Debug, Clone, Copy)]
struct Writer {
    server: NodeId,
    started: Time,
    sent: Time,
}

impl LookupService {
    /// Takes a piece of the list of ids to keep of the sealed file `version` of `block_id`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_rewrite(
        &mut self,
        from: NodeId,
        request_id: u64,
        block_id: u64,
        version: Version,
        piece: Piece,
        now: Time,
        out: &mut Outbox,
    ) {
        if let Err(end) = self.may_give_back(block_id, version) {
            // One answer for all pieces of the list.
            if piece.offset == 0 {
                out.send(from, request_id, rewrite_ended(block_id, version, end));
            }
            return;
        }
        // Any job for another version is over, and the next tick would say so.
        if (self.rewrites.jobs.get(&block_id)).is_some_and(|job| job.version != version) {
            self.end_rewrite(block_id, RewriteEnd::Refused, out);
        }
        let job = (self.rewrites.jobs.entry(block_id)).or_insert_with(|| Job {
            version,
            asked_by: BTreeMap::new(),
            arrived: now,
            pieces: Pieces::default(),
            keep: None,
            writer: None,
            failed: BTreeSet::new(),
        });
        job.asked_by.insert(from, request_id);
        // The first whole list counts. What is not used now will never be used again, so a
        // list made earlier or later is as good.
        if job.keep.is_some() {
            return;
        }
        job.pieces.add(piece);
        let Some(keep) = job.pieces.complete() else {
            return;
        };
        if keep.is_empty() {
            self.free_block(block_id, now, out);
        } else {
            job.keep = Some(keep);
            self.drive_rewrite(block_id, now, out);
        }
    }

    /// Whether part or all of the sealed file `version` of `block_id` may be given back. If
    /// not, the answer to whoever asked.
    fn may_give_back(&self, block_id: u64, version: Version) -> Result<(), RewriteEnd> {
        let Some(block) = self.blocks.get(&block_id) else {
            return Err(if self.was_freed(block_id) {
                RewriteEnd::Freed
            } else {
                RewriteEnd::Refused
            });
        };
        let (length, checksum) = version;
        let may = block.state == (BlockState::Sealed { length, checksum })
            && block.group != NO_GROUP
            && block_id < self.lines.of(block.group)
            && (self.partitions.of_group(block.group)).all(|id| block_id < self.lines.held(id).0);
        if may {
            Ok(())
        } else {
            Err(RewriteEnd::Refused)
        }
    }

    /// Whether `block_id` was a block that has since been freed. Ids are given out in order,
    /// and each is journaled first, so the journal knows every id below the next one.
    pub(super) fn was_freed(&self, block_id: u64) -> bool {
        (1..self.next_block_id).contains(&block_id) && !self.blocks.contains_key(&block_id)
    }

    /// Whether every server in the block's set is alive and holds its sealed file.
    fn is_held_by_all(&self, block_id: u64, now: Time) -> bool {
        let block = &self.blocks[&block_id];
        (block.servers.iter()).all(|&s| block.holders.contains(&s) && !self.is_lost(s, now))
    }

    /// Starts, repeats and times out the rewrites, and repeats the deletions that servers
    /// have not confirmed.
    pub(super) fn drive_rewrites(&mut self, now: Time, out: &mut Outbox) {
        let ids: Vec<u64> = self.rewrites.jobs.keys().copied().collect();
        for block_id in ids {
            self.drive_rewrite(block_id, now, out);
        }
    }

    fn drive_rewrite(&mut self, block_id: u64, now: Time, out: &mut Outbox) {
        let Some(job) = self.rewrites.jobs.get(&block_id) else {
            return;
        };
        let version = job.version;
        // The block may have changed since the job came, for example if it is sealed again.
        if let Err(end) = self.may_give_back(block_id, version) {
            self.end_rewrite(block_id, end, out);
            return;
        }
        let (retry, timeout) = (self.config.retry_interval, self.config.seal_timeout);
        let job = self.rewrites.jobs.get_mut(&block_id).expect("found above");
        if job.keep.is_none() {
            // The rest of the list never came. Whoever asked sends all of it again.
            if now >= job.arrived.after(timeout) {
                self.rewrites.jobs.remove(&block_id);
            }
            return;
        }
        if let Some(writer) = job.writer {
            if now < writer.started.after(timeout) {
                if now >= writer.sent.after(retry) {
                    self.send_rewrite(block_id, now, out);
                }
                return;
            }
            job.writer = None;
            job.failed.insert(writer.server);
        }
        if !self.is_held_by_all(block_id, now) {
            self.end_rewrite(block_id, RewriteEnd::Refused, out);
            return;
        }
        let busy: BTreeSet<NodeId> = (self.rewrites.jobs.values())
            .filter_map(|job| job.writer.map(|w| w.server))
            .collect();
        let failed = &self.rewrites.jobs[&block_id].failed;
        let able: Vec<NodeId> = (self.blocks[&block_id].servers.iter().copied())
            .filter(|server| !failed.contains(server))
            .collect();
        if able.is_empty() {
            self.end_rewrite(block_id, RewriteEnd::Failed, out);
            return;
        }
        // The first free server, starting at a place the block's id chooses, so that the
        // work is spread over the servers.
        let free = |server: &NodeId| {
            !busy.contains(server) && (self.rewrites.next.get(server)).is_none_or(|&t| now >= t)
        };
        let start = (block_id % able.len() as u64) as usize;
        let mut in_turn = (able.iter().cycle().skip(start).take(able.len())).copied();
        let Some(server) = in_turn.find(free) else {
            return;
        };
        let pause = Duration::from_secs_f64(version.0 as f64 / self.config.rewrite_rate as f64);
        self.rewrites.next.insert(server, now.after(pause));
        let job = self.rewrites.jobs.get_mut(&block_id).expect("found above");
        job.writer = Some(Writer {
            server,
            started: now,
            sent: now,
        });
        self.send_rewrite(block_id, now, out);
    }

    /// Sends the job to its writer, under one new stamp for all pieces of the list.
    fn send_rewrite(&mut self, block_id: u64, now: Time, out: &mut Outbox) {
        let stamp = self.stamp(now);
        let Some(job) = self.rewrites.jobs.get_mut(&block_id) else {
            return;
        };
        let (Some(writer), Some(keep)) = (&mut job.writer, &job.keep) else {
            return;
        };
        writer.sent = now;
        let (length, checksum) = job.version;
        for keep in pieces(keep) {
            let message = Message::Rewrite {
                block_id,
                length,
                checksum,
                keep,
            };
            out.send(writer.server, stamp, message);
        }
    }

    /// A server answers a rewrite of the sealed file `old`.
    ///
    /// A new file counts only if the block is still in the version `old` and this server
    /// was a holder of it. An answer that comes after the block has changed is handled as
    /// any report of a sealed file is: this server then copies the block's version.
    pub(super) fn on_rewrite_ended(
        &mut self,
        from: NodeId,
        block_id: u64,
        old: Version,
        end: RewriteEnd,
        now: Time,
        out: &mut Outbox,
    ) {
        let job = self.rewrites.jobs.get_mut(&block_id);
        let job = job.filter(|job| {
            job.version == old && job.writer.is_some_and(|writer| writer.server == from)
        });
        match end {
            RewriteEnd::Sealed { length, checksum } => {
                let Some(block) = self.blocks.get(&block_id) else {
                    return;
                };
                let (length_was, checksum_was) = old;
                let was = BlockState::Sealed {
                    length: length_was,
                    checksum: checksum_was,
                };
                let is_holder = block.servers.contains(&from) && block.holders.contains(&from);
                if block.state != was || !is_holder {
                    self.on_already_sealed(from, block_id, length, checksum, now, out);
                    return;
                }
                if (length, checksum) != old {
                    self.record_sealed(block_id, length, checksum, from, now, out);
                }
                // If the journal could not record it, the job goes on, and the server gives
                // the same answer to the next request.
                if self.blocks[&block_id].state == (BlockState::Sealed { length, checksum }) {
                    self.end_rewrite(block_id, end, out);
                }
            }
            // Every holder has the same file, so no other would find it.
            RewriteEnd::Missing { .. } if job.is_some() => self.end_rewrite(block_id, end, out),
            RewriteEnd::Failed => {
                if let Some(job) = job {
                    job.writer = None;
                    job.failed.insert(from);
                    self.drive_rewrite(block_id, now, out);
                }
            }
            _ => {}
        }
    }

    /// Answers everyone who asked for the rewrite, and forgets it.
    fn end_rewrite(&mut self, block_id: u64, end: RewriteEnd, out: &mut Outbox) {
        let Some(job) = self.rewrites.jobs.remove(&block_id) else {
            return;
        };
        for (to, request_id) in job.asked_by {
            out.send(to, request_id, rewrite_ended(block_id, job.version, end));
        }
    }

    /// Deletes a block. The servers hear of it only once the journal's record is durable,
    /// as every message leaves after the sync point.
    fn free_block(&mut self, block_id: u64, now: Time, out: &mut Outbox) {
        // Its set, and any server that is copying it to take a lost one's place.
        let copying = (self.replacing.iter())
            .filter(|&(&(b, _), _)| b == block_id)
            .map(|(_, &server)| server);
        let holding: BTreeSet<NodeId> = (self.blocks[&block_id].servers.iter().copied())
            .chain(copying)
            .collect();
        if self.record(Record::Freed { block_id }).is_err() {
            // Whoever asked gets no answer, and asks again.
            self.rewrites.jobs.remove(&block_id);
            return;
        }
        self.needs_repair.remove(&block_id);
        self.replacing.retain(|&(b, _), _| b != block_id);
        for server in holding {
            self.drop_freed(server, block_id, now, out);
        }
        self.end_rewrite(block_id, RewriteEnd::Freed, out);
    }

    /// Tells `server` to delete a freed block, and again until it says that it has.
    pub(super) fn drop_freed(
        &mut self,
        server: NodeId,
        block_id: u64,
        now: Time,
        out: &mut Outbox,
    ) {
        self.rewrites.dropping.insert((block_id, server));
        self.send_drop(server, block_id, now, out);
    }

    /// Repeats each deletion of a freed block that its server has not confirmed. A lost
    /// server is passed over: when it is back it registers, and hears of it then.
    pub(super) fn repeat_drops(&mut self, now: Time, out: &mut Outbox) {
        let lost = &self.lost;
        (self.rewrites.dropping).retain(|(_, server)| !lost.contains(server));
        for (block_id, server) in self.rewrites.dropping.clone() {
            self.send_drop(server, block_id, now, out);
        }
    }

    /// A server answers the `Drop` stamped `stamp`: it no longer has the block.
    pub(super) fn on_dropped(&mut self, from: NodeId, block_id: u64, stamp: u64) {
        let key = (block_id, from);
        if self.rewrites.dropping.contains(&key) && self.dropped_stamp.get(&key) == Some(&stamp) {
            self.rewrites.dropping.remove(&key);
            // Every other answer about a freed block is ignored, so its stamp is done with.
            self.dropped_stamp.remove(&key);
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
