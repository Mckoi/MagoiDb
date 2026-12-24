//! The line of each group, and the seals that let it move.
//!
//! A group's *line* is a block id. Every block of the group below it stopped taking writes
//! at least `unfinished_for` ago, so a transaction or an upload that wrote to such a block
//! began longer ago than that. The clean-up of old blocks looks only below the line, which
//! leaves alone the blocks of work that may still commit.
//!
//! The line is the group's lowest block that is not yet closed for that long. A block is
//! *closed* once one server of its set has frozen it, because a write counts only when
//! every server in the set stores it. If every block of the group has been closed for long
//! enough, the line is just above the highest one. The line never goes down.
//!
//! An open block would hold the line back for as long as it is open. So this service
//! starts the seal of every block that has been open for `max_open_age`.
//!
//! A new line is journaled, and then sent to the primary of each partition of the group.
//! The primary adds it to the partition's log. It is sent again every `retry_interval`
//! until the primary answers that a committed entry holds it. A partition's new *cut*, the
//! oldest version it keeps, goes to its primary in the same message (see
//! [`retention`](super::retention)).

use std::collections::BTreeMap;

use super::journal::Record;
use super::{BlockInfo, LookupService};
use crate::service::Outbox;
use crate::wire::{BlockState, Message, NO_GROUP, NodeId, Time};

/// The lines of all groups, and which partitions have them.
#[derive(Debug, Default)]
pub(super) struct Lines {
    /// Each group's line, and when it was picked.
    lines: BTreeMap<u32, (u64, Time)>,
    /// When a line is next picked. `None` until the first tick.
    next_pick: Option<Time>,
    /// The line and the cut that each partition's log holds in a committed entry, as its
    /// primary last said.
    held: BTreeMap<u64, (u64, u64)>,
    last_sent: Option<Time>,
}

impl Lines {
    /// The group's line, 0 if none has been picked.
    pub(super) fn of(&self, group: u32) -> u64 {
        self.lines.get(&group).map_or(0, |&(line, _)| line)
    }

    pub(super) fn replay(&mut self, group: u32, line: u64, at: Time) {
        self.lines.insert(group, (line, at));
    }

    /// The line and the cut that the partition's log holds in a committed entry, as far as is
    /// known.
    pub(super) fn held(&self, partition_id: u64) -> (u64, u64) {
        self.held.get(&partition_id).copied().unwrap_or_default()
    }

    /// When the next line is picked.
    #[cfg(test)]
    pub(super) fn next_due(&self) -> Option<Time> {
        self.next_pick
    }

    /// When the last line of any group was picked.
    fn last_pick(&self) -> Option<Time> {
        self.lines.values().map(|&(_, at)| at).max()
    }
}

/// A group's next line, as it is worked out.
#[derive(Debug, Default)]
struct Pick {
    line: u64,
    /// Whether a block holds the line where it is.
    held: bool,
    /// Whether the line passes a block that the last one did not. A line that passes none
    /// says nothing new, and would cost an entry in every partition's log.
    moves: bool,
}

impl LookupService {
    /// Starts the seal of every block that has been open for `max_open_age`.
    ///
    /// A block created later than `now` was created before the computer's clock was set
    /// back. Its age is unknown, so it is sealed too.
    pub(super) fn seal_old_blocks(&mut self, now: Time, out: &mut Outbox) {
        let age = self.config.max_open_age;
        let old: Vec<u64> = (self.pools.values().flat_map(|p| &p.blocks).copied())
            .filter(|id| {
                let created = self.blocks[id].created;
                created > now || now >= created.after(age)
            })
            .collect();
        for block_id in old {
            // If the journal cannot record it, the next tick tries again.
            let _ = self.start_seal(block_id, now, out);
        }
    }

    /// Notes that a server of the block's set has frozen it, the first time one says so.
    pub(super) fn note_closed(&mut self, block_id: u64, now: Time) {
        if self.blocks[&block_id].closed.is_none() {
            // If the journal cannot record it, the next answer to a freeze is noted.
            let _ = self.record(Record::BlockClosed { block_id, at: now });
        }
    }

    /// Picks new lines when they are due, and sends each partition's primary the line and the
    /// cut that its log does not hold yet.
    pub(super) fn drive_lines(&mut self, now: Time, out: &mut Outbox) {
        if self.config.unfinished_for.is_some() {
            self.pick_lines_if_due(now);
        }
        let retry = self.config.retry_interval;
        if (self.lines.last_sent).is_none_or(|t| now >= t.after(retry)) {
            self.lines.last_sent = Some(now);
            self.send_lines(now, out);
        }
    }

    fn pick_lines_if_due(&mut self, now: Time) {
        let every = self.config.line_every;
        let due = match self.lines.next_pick {
            Some(due) => due,
            None => {
                // The time while the system was stopped counts. Before the first pick it
                // counts from the oldest block. A time later than `now` was noted before the
                // clock was set back, and counts for nothing.
                let oldest = self.blocks.values().map(|b| b.created).min();
                let last = self.lines.last_pick().or(oldest).unwrap_or(now);
                *self
                    .lines
                    .next_pick
                    .insert(if last <= now { last.after(every) } else { now })
            }
        };
        if now >= due {
            self.lines.next_pick = Some(now.after(every));
            self.pick_lines(now);
        }
    }

    fn pick_lines(&mut self, now: Time) {
        // A block closed later than `now` was closed before the clock was set back. Its
        // age is counted again from now, or it could hold the line back for years.
        let ahead: Vec<u64> = (self.blocks.iter())
            .filter(|(_, b)| b.closed.is_some_and(|at| at > now))
            .map(|(&id, _)| id)
            .collect();
        for block_id in ahead {
            let _ = self.record(Record::BlockClosed { block_id, at: now });
        }
        let mut picks: BTreeMap<u32, Pick> = BTreeMap::new();
        for (&block_id, block) in &self.blocks {
            if block.group == NO_GROUP {
                continue;
            }
            // The blocks come in order of id, so the first one held settles the line.
            let pick = picks.entry(block.group).or_default();
            if pick.held {
                continue;
            }
            pick.held = !self.is_finished(block, now);
            if pick.held {
                pick.line = block_id;
            } else {
                pick.line = block_id + 1;
                pick.moves |= block_id >= self.lines.of(block.group);
            }
        }
        for (group, pick) in picks {
            if pick.moves {
                let line = pick.line;
                // If the journal cannot record it, the next pick tries again.
                let _ = self.record(Record::LinePicked {
                    group,
                    line,
                    at: now,
                });
            }
        }
    }

    /// Whether the block has been closed for `unfinished_for`.
    fn is_finished(&self, block: &BlockInfo, now: Time) -> bool {
        let Some(unfinished_for) = self.config.unfinished_for else {
            return false;
        };
        block.state != BlockState::Open
            && (block.closed).is_some_and(|at| now >= at.after(unfinished_for))
    }

    fn send_lines(&mut self, now: Time, out: &mut Outbox) {
        let due: Vec<(NodeId, Message)> = (self.partitions.primaries())
            .filter_map(|(partition_id, group, epoch, primary)| {
                let line = self.lines.of(group);
                let cut = self.partitions.cut(partition_id);
                let held = self.lines.held(partition_id);
                let message = Message::MoveLine {
                    partition_id,
                    epoch,
                    line,
                    cut,
                };
                (held.0 < line || held.1 < cut).then_some((primary, message))
            })
            .collect();
        for (primary, message) in due {
            let stamp = self.stamp(now);
            out.send(primary, stamp, message);
        }
    }

    /// A primary says that a committed entry of the partition's log holds `line` and `cut`.
    pub(super) fn on_line_moved(&mut self, partition_id: u64, line: u64, cut: u64) {
        let held = self.lines.held.entry(partition_id).or_default();
        *held = (line.max(held.0), cut.max(held.1));
    }
}
