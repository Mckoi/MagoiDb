//! The clearing pass: it gives back the space of what no version uses.
//!
//! It looks at the sealed blocks below the group's line that have been added up. Nothing
//! that is unused in them can be used again: a primary refuses a commit that wrote to a
//! block below the line, and all that committed before has been looked at. A block that
//! nothing uses is deleted. One of which `rewrite_at` percent or more is unused is written
//! again with only the rest. The others stay as they are.
//!
//! For each block the markers are asked which of its allocations are in use, and the list
//! goes to the lookup service in a `Rewrite`. The lookup service checks the block's state
//! for itself, chooses a server, and answers when the work is done. A few blocks are on
//! their way at a time.
//!
//! Blocks to delete come first, since they cost next to nothing. Blocks that could not be
//! cleared in the last pass come last, so that they do not keep the others waiting.
//!
//! A pass takes `look_every` at the most. The markers then look at the new versions, and the
//! next pass follows at once if blocks are left.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;

use super::{Collector, Stop, Sums};
use crate::transport::Endpoint;
use crate::wire::runs::{pieces, runs_from_ids};
use crate::wire::{AllocId, BlockState, Message, RewriteEnd, Run, Time};

/// How many blocks are on their way at a time. Each server rewrites one at a time, so this
/// keeps a few servers busy.
const AT_ONCE: usize = 8;
/// How often a request is sent again.
const ASK_AGAIN: Duration = Duration::from_secs(5);
/// How long the lookup service may end no rewrite at all before the pass is given up.
const GIVE_UP: Duration = Duration::from_secs(120);

/// A block the lookup service has been asked to rewrite.
struct Asked {
    request: u64,
    version: (u64, u32),
    keep: Vec<Run>,
    /// The bytes that `keep` takes.
    used: u64,
    sent: Time,
}

impl<E: Endpoint> Collector<E> {
    /// Whether enough of a block is unused for it to be written again.
    fn is_worth_clearing(&self, sums: Sums) -> bool {
        let percent = u128::from(self.setup.config.rewrite_at);
        sums.used == 0 || u128::from(sums.unused()) * 100 >= u128::from(sums.stored) * percent
    }

    /// The blocks of `group` worth clearing, in the order to take them.
    fn due(&self, group: u32) -> VecDeque<u64> {
        let last = self.passed_over.get(&group);
        let mut due: Vec<(bool, bool, u64)> = (self.groups[&group].blocks.iter())
            .filter(|&(_, &sums)| self.is_worth_clearing(sums))
            .map(|(&block, sums)| {
                let passed_over = last.is_some_and(|last| last.contains(&block));
                (passed_over, sums.used > 0, block)
            })
            .collect();
        due.sort_unstable();
        due.into_iter().map(|(.., block)| block).collect()
    }

    /// One pass over the blocks of `group`.
    pub(super) fn clear(&mut self, group: u32) -> Result<(), Stop> {
        let until = self.endpoint.now().after(self.setup.config.look_every);
        let mut due = self.due(group);
        let mut asked: BTreeMap<u64, Asked> = BTreeMap::new();
        let mut left: BTreeSet<u64> = BTreeSet::new();
        // Of an earlier pass that was cut short. The lookup service says how those blocks are.
        self.ended.clear();
        let mut last_end = self.endpoint.now();
        loop {
            // Someone who waits for a report comes first.
            while asked.len() < AT_ONCE
                && self.waiting.is_empty()
                && self.endpoint.now() < until
                && let Some(block) = due.pop_front()
            {
                if let Some(request) = self.ask_to_rewrite(group, block)? {
                    asked.insert(block, request);
                } else if self.groups[&group].blocks.contains_key(&block) {
                    left.insert(block);
                }
            }
            for (block, request, end) in std::mem::take(&mut self.ended) {
                if asked.get(&block).is_none_or(|a| a.request != request) {
                    continue;
                }
                let done = asked.remove(&block).expect("found above");
                last_end = self.endpoint.now();
                match end {
                    RewriteEnd::Sealed { .. } => self.gave_back(group, block, done.used),
                    RewriteEnd::Freed => self.gave_back(group, block, 0),
                    RewriteEnd::Refused | RewriteEnd::Failed => {
                        left.insert(block);
                    }
                    // The versions that used it were dropped by another sweeper, and the
                    // marker still counts them.
                    RewriteEnd::Missing { .. } if self.is_behind(group)? => {
                        left.insert(block);
                    }
                    RewriteEnd::Missing { id } => {
                        let id = AllocId::from_local(block, id).as_u128();
                        let why = format!("a version uses {id:032x}, which its block has not got");
                        let state = self.groups.get_mut(&group).expect("being cleared");
                        state.stopped = Some(why);
                        return Ok(());
                    }
                }
            }
            let now = self.endpoint.now();
            if now >= last_end.after(GIVE_UP) {
                left.extend(std::mem::take(&mut asked).into_keys());
            }
            let may_ask = !due.is_empty() && self.waiting.is_empty() && now < until;
            if asked.is_empty() && !may_ask {
                break;
            }
            for (&block, request) in &mut asked {
                if now >= request.sent.after(ASK_AGAIN) {
                    request.sent = now;
                    self.send_rewrite(block, request);
                }
            }
            if asked.len() == AT_ONCE || !may_ask {
                self.receive(now.after(ASK_AGAIN))?;
            }
        }
        self.unfinished |= !due.is_empty();
        let why = left.first().map(|first| {
            let n = left.len();
            format!("{n} blocks cannot be cleared now, the first is number {first}")
        });
        self.passed_over.insert(group, left);
        why.map_or(Ok(()), |why| Err(Stop::Held(why)))
    }

    /// Asks for `block` to be rewritten with what is used of it. Returns `None` if it cannot
    /// be, or need not be because it is gone.
    fn ask_to_rewrite(&mut self, group: u32, block: u64) -> Result<Option<Asked>, Stop> {
        let locate = Message::Locate { block_id: block };
        let version = match self.ask(self.setup.lookup, &locate)? {
            Message::Located {
                state: BlockState::Sealed { length, checksum },
                ..
            } => (length, checksum),
            // Deleted in a pass whose end was not noted.
            Message::NotFound => {
                self.gave_back(group, block, 0);
                return Ok(None);
            }
            _ => return Ok(None),
        };
        let (keep, used) = self.used_of(group, block)?;
        self.next_request += 1;
        let asked = Asked {
            request: self.next_request,
            version,
            keep,
            used,
            sent: self.endpoint.now(),
        };
        self.send_rewrite(block, &asked);
        Ok(Some(asked))
    }

    fn send_rewrite(&self, block_id: u64, asked: &Asked) {
        let (length, checksum) = asked.version;
        for keep in pieces(&asked.keep) {
            let message = Message::Rewrite {
                block_id,
                length,
                checksum,
                keep,
            };
            self.send_again(self.setup.lookup, asked.request, &message);
        }
    }

    /// Whether versions of some partition of `group` have been dropped that its marker still
    /// counts.
    fn is_behind(&mut self, group: u32) -> Result<bool, Stop> {
        self.list_partitions()?;
        for id in self.of_group(group) {
            self.mark(id)?;
            if matches!(self.marked.get(&id), Some(Ok(m)) if self.is_behind_with(id, m)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The allocations of `block` that some version uses, and the bytes they take.
    fn used_of(&mut self, group: u32, block: u64) -> Result<(Vec<Run>, u64), Stop> {
        let line = self.groups[&group].line;
        let from = AllocId::from_local(block, 0).as_u128();
        let to = AllocId::from_local(block + 1, 0).as_u128();
        let mut used: BTreeMap<u64, u64> = BTreeMap::new();
        for id in self.of_group(group) {
            self.each_used(id, line, from, to, |_, local, bytes| {
                used.insert(local, bytes);
            })?;
        }
        let ids = runs_from_ids(used.keys().copied());
        Ok((ids, used.values().sum()))
    }

    /// Notes that only `used` bytes of `block` are left, or that it is gone.
    fn gave_back(&mut self, group: u32, block: u64, used: u64) {
        let state = self.groups.get_mut(&group).expect("being cleared");
        let before = state.blocks.remove(&block).unwrap_or_default();
        state.given_back += before.stored.saturating_sub(used);
        if used > 0 {
            state.blocks.insert(block, Sums { stored: used, used });
        }
    }
}
