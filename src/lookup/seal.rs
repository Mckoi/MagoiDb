//! Sealing and repair, as the lookup service coordinates them.
//!
//! A seal goes through these steps:
//!
//! 1. **Start.** The block leaves the pool and is journaled as `Sealing`.
//! 2. **Freeze.** Every server in the set is sent `Freeze`, and answers with the ids
//!    it holds, in pieces.
//! 3. **Decide.** Once every server has answered, or `seal_timeout` has passed with at
//!    least one answer, the final contents are the union of the answers.
//! 4. **Build.** The server that holds the most builds the sealed file, fetching what
//!    it lacks from the others, and answers with its length and checksum.
//! 5. **Record.** The sealed version is journaled.
//! 6. **Copy.** The other servers fetch the sealed file. This, and repair, is the
//!    [`repair`](LookupService::repair) pass: every `retry_interval` it sends `Fetch`
//!    to each server in a sealed block's set that lacks the sealed version, and to a
//!    live server outside the set in place of each lost one.
//!
//! Steps 2 to 4 live only in memory. If the service restarts, a `Sealing` block starts
//! again from step 2; a server that already built the file answers `AlreadySealed`,
//! and that file is adopted.
//!
//! A sealed block that no live server holds, because its holders were lost before
//! anyone else copied the file, is sealed again from step 1 (see
//! [`reseal`](LookupService::reseal)). That seal decides only with a list its server
//! reports complete: from a frozen open file in which the server has found no loss.

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use super::LookupService;
use super::journal::Record;
use crate::service::Outbox;
use crate::wire::runs::{Pieces, count_of, pieces, union_of};
use crate::wire::{BlockState, Message, NodeId, Run, Time};

/// A seal between its start and its sealed version.
#[derive(Debug)]
pub(super) struct Seal {
    attempt: u64,
    phase: Phase,
    /// When the phase started, once the first request went out.
    started: Option<Time>,
    /// When the phase's requests were last sent.
    sent: Option<Time>,
    /// Builders that failed or went silent, passed over when choosing the next.
    failed_builders: BTreeSet<NodeId>,
    /// Set when a second seal's freeze timed out without a complete list: the next
    /// list that completes decides at once. A first seal keeps waiting for every list
    /// or the next timeout, so that one list never decides it alone.
    overdue: bool,
}

#[derive(Debug)]
enum Phase {
    Freezing {
        lists: BTreeMap<NodeId, Pieces>,
        /// Servers whose list may lack allocations they acknowledged.
        incomplete: BTreeSet<NodeId>,
    },
    Building {
        builder: NodeId,
        contents: Vec<Run>,
        sources: Vec<NodeId>,
    },
}

impl Seal {
    pub(super) fn new() -> Self {
        Self {
            attempt: 1,
            phase: Phase::Freezing {
                lists: BTreeMap::new(),
                incomplete: BTreeSet::new(),
            },
            started: None,
            sent: None,
            failed_builders: BTreeSet::new(),
            overdue: false,
        }
    }
}

impl LookupService {
    /// Step 1: takes an open block out of the pool, journals the seal and sends the
    /// freeze.
    pub(super) fn start_seal(
        &mut self,
        block_id: u64,
        now: Time,
        out: &mut Outbox,
    ) -> io::Result<()> {
        if self.blocks.get(&block_id).map(|b| b.state) != Some(BlockState::Open) {
            return Ok(());
        }
        self.record(Record::SealStarted { block_id })?;
        if let Some(pool) = self.pools.get_mut(&self.blocks[&block_id].group) {
            pool.blocks.retain(|&b| b != block_id);
        }
        self.seals.insert(block_id, Seal::new());
        self.drive_seal(block_id, now, out);
        Ok(())
    }

    /// Sends what is due for every seal, and acts on its timeouts.
    pub(super) fn drive_seals(&mut self, now: Time, out: &mut Outbox) {
        let ids: Vec<u64> = self.seals.keys().copied().collect();
        for block_id in ids {
            self.drive_seal(block_id, now, out);
        }
    }

    fn drive_seal(&mut self, block_id: u64, now: Time, out: &mut Outbox) {
        let retry = self.config.retry_interval;
        let timeout = self.config.seal_timeout;
        let Some(seal) = self.seals.get_mut(&block_id) else {
            return;
        };
        let started = *seal.started.get_or_insert(now);
        let resend = seal.sent.is_none_or(|t| now >= t.after(retry));
        let timed_out = now >= started.after(timeout);
        match &seal.phase {
            Phase::Freezing { .. } => {
                if timed_out {
                    if self.decide(block_id, now, out) {
                        return;
                    }
                    // No list that may decide has arrived: keep asking. A second seal
                    // decides as soon as a complete list does.
                    let resealing = self.blocks[&block_id].previous.is_some();
                    if let Some(seal) = self.seals.get_mut(&block_id) {
                        seal.started = Some(now);
                        seal.overdue = resealing;
                    }
                }
                if resend {
                    self.send_freeze(block_id, now, out);
                }
            }
            Phase::Building { builder, .. } => {
                if timed_out {
                    let builder = *builder;
                    seal.failed_builders.insert(builder);
                    self.restart_seal(block_id, now, out);
                } else if resend {
                    self.send_build(block_id, now, out);
                }
            }
        }
    }

    /// Step 2: sends `Freeze` to every server whose list has not all arrived.
    fn send_freeze(&mut self, block_id: u64, now: Time, out: &mut Outbox) {
        let servers = self.blocks[&block_id].servers.clone();
        let Some(seal) = self.seals.get_mut(&block_id) else {
            return;
        };
        let Phase::Freezing { lists, .. } = &seal.phase else {
            return;
        };
        seal.sent = Some(now);
        let due: Vec<NodeId> = servers
            .into_iter()
            .filter(|s| lists.get(s).is_none_or(|l| l.complete().is_none()))
            .collect();
        for server in due {
            let stamp = self.stamp(now);
            out.send(server, stamp, Message::Freeze { block_id });
        }
    }

    /// Takes a piece of a server's list, and decides once every list is in.
    pub(super) fn on_frozen(
        &mut self,
        from: NodeId,
        block_id: u64,
        complete: bool,
        piece: crate::wire::runs::Piece,
        now: Time,
        out: &mut Outbox,
    ) {
        let Some(block) = self.blocks.get(&block_id) else {
            return;
        };
        if !block.servers.contains(&from) {
            return;
        }
        let servers = block.servers.clone();
        let Some(seal) = self.seals.get_mut(&block_id) else {
            return;
        };
        let Phase::Freezing { lists, incomplete } = &mut seal.phase else {
            return;
        };
        if !complete {
            incomplete.insert(from);
        }
        lists.entry(from).or_default().add(piece);
        let all_in = servers
            .iter()
            .all(|s| lists.get(s).is_some_and(|l| l.complete().is_some()));
        let decide = all_in || seal.overdue;
        self.note_closed(block_id, now);
        if decide {
            self.decide(block_id, now, out);
        }
    }

    /// Step 3: the final contents are the union of the lists that arrived. The server
    /// holding the most builds, preferring one that has not failed before, then one
    /// with the fewest builds under way, then the block's turn round its set. Returns
    /// whether it decided: not before a list has arrived, and, when the block is being
    /// sealed again, not before a list its server reports complete. A version was
    /// sealed before, so the lost holders' copies hold every acknowledged allocation,
    /// and a list that may lack some must not replace them.
    fn decide(&mut self, block_id: u64, now: Time, out: &mut Outbox) -> bool {
        let Some(seal) = self.seals.get(&block_id) else {
            return false;
        };
        let Phase::Freezing { lists, incomplete } = &seal.phase else {
            return false;
        };
        let mut complete: Vec<(NodeId, Vec<Run>)> = lists
            .iter()
            .filter_map(|(&server, l)| Some((server, l.complete()?)))
            .collect();
        let resealing = self.blocks[&block_id].previous.is_some();
        if complete.is_empty()
            || (resealing && complete.iter().all(|(s, _)| incomplete.contains(s)))
        {
            return false;
        }
        // How many builds each server has under way, so that builds spread over the
        // servers instead of all going to the lowest address.
        let mut building: BTreeMap<NodeId, usize> = BTreeMap::new();
        for other in self.seals.values() {
            if let Phase::Building { builder, .. } = other.phase {
                *building.entry(builder).or_default() += 1;
            }
        }
        // Then round the block's set, starting at a place its id chooses. The set is
        // taken in address order: as placed, each block's set already starts one server
        // further round, which would cancel the turn.
        let mut set = self.blocks[&block_id].servers.clone();
        set.sort_unstable();
        let turn = |server: &NodeId| {
            set.iter()
                .position(|s| s == server)
                .map_or(usize::MAX, |at| {
                    (at + (block_id % set.len() as u64) as usize) % set.len()
                })
        };
        let seal = self.seals.get_mut(&block_id).expect("checked above");
        let contents = union_of(complete.iter().map(|(_, l)| l.as_slice()));
        // Servers that have not failed to build it first, then the most ids, then the
        // fewest builds under way, then the block's turn round its set.
        complete.sort_by_key(|(server, list)| {
            (
                seal.failed_builders.contains(server),
                std::cmp::Reverse(count_of(list)),
                building.get(server).copied().unwrap_or(0),
                turn(server),
                *server,
            )
        });
        let builder = complete[0].0;
        let sources = complete[1..].iter().map(|(s, _)| *s).collect();
        seal.phase = Phase::Building {
            builder,
            contents,
            sources,
        };
        seal.started = Some(now);
        seal.sent = None;
        self.send_build(block_id, now, out);
        true
    }

    /// Forgets the replacements for `block_id` whose member, given with whether it is
    /// lost, passes `cancel`, and tells each replacement server outside the set to drop
    /// what it copied.
    fn cancel_replacements(
        &mut self,
        block_id: u64,
        cancel: impl Fn((NodeId, bool)) -> bool,
        now: Time,
        out: &mut Outbox,
    ) {
        let cancelled: Vec<(NodeId, NodeId)> = self
            .replacing
            .iter()
            .filter(|&(&(b, member), _)| {
                b == block_id && cancel((member, self.is_lost(member, now)))
            })
            .map(|(&(_, member), &target)| (member, target))
            .collect();
        for (member, target) in cancelled {
            self.replacing.remove(&(block_id, member));
            let in_set = self
                .blocks
                .get(&block_id)
                .is_some_and(|b| b.servers.contains(&target));
            if !in_set {
                self.send_drop(target, block_id, now, out);
            }
        }
    }

    /// Seals again a sealed block that no live server holds. The holders were lost
    /// before every member copied the file, and the members left still have their
    /// frozen open files. A lost holder that comes back during this seal answers the
    /// freeze with `AlreadySealed`, and its file is adopted.
    fn reseal(&mut self, block_id: u64, now: Time, out: &mut Outbox) {
        if self.record(Record::SealStarted { block_id }).is_err() {
            return;
        }
        // Servers copying the old version in place of lost members carry on: one
        // that finishes is adopted (see `adopt_copy`).
        self.needs_repair.remove(&block_id);
        self.seals.insert(block_id, Seal::new());
        self.drive_seal(block_id, now, out);
    }

    /// Step 4: sends the final contents to the builder.
    fn send_build(&mut self, block_id: u64, now: Time, out: &mut Outbox) {
        let Some(seal) = self.seals.get_mut(&block_id) else {
            return;
        };
        let Phase::Building {
            builder,
            contents,
            sources,
        } = &seal.phase
        else {
            return;
        };
        seal.sent = Some(now);
        for piece in pieces(contents) {
            let message = Message::Build {
                block_id,
                attempt: seal.attempt,
                sources: sources.clone(),
                piece,
            };
            out.send(*builder, block_id, message);
        }
    }

    /// Starts the seal again from the freeze, with a new attempt number.
    fn restart_seal(&mut self, block_id: u64, now: Time, out: &mut Outbox) {
        let Some(seal) = self.seals.get_mut(&block_id) else {
            return;
        };
        seal.attempt += 1;
        seal.overdue = false;
        seal.phase = Phase::Freezing {
            lists: BTreeMap::new(),
            incomplete: BTreeSet::new(),
        };
        seal.started = Some(now);
        seal.sent = None;
        self.send_freeze(block_id, now, out);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_built(
        &mut self,
        from: NodeId,
        block_id: u64,
        attempt: u64,
        length: u64,
        checksum: u32,
        now: Time,
        out: &mut Outbox,
    ) {
        let Some(seal) = self.seals.get(&block_id) else {
            return;
        };
        if let Phase::Building { builder, .. } = seal.phase
            && builder == from
            && seal.attempt == attempt
        {
            self.record_sealed(block_id, length, checksum, from, now, out);
        }
    }

    pub(super) fn on_build_failed(
        &mut self,
        from: NodeId,
        block_id: u64,
        attempt: u64,
        now: Time,
        out: &mut Outbox,
    ) {
        let Some(seal) = self.seals.get_mut(&block_id) else {
            return;
        };
        if let Phase::Building { builder, .. } = seal.phase
            && builder == from
            && seal.attempt == attempt
        {
            seal.failed_builders.insert(from);
            self.restart_seal(block_id, now, out);
        }
    }

    /// A server answered a freeze with a sealed file it already holds. During a seal
    /// that file is adopted. After it, the server holds either the journaled version
    /// or another one that it must replace.
    pub(super) fn on_already_sealed(
        &mut self,
        from: NodeId,
        block_id: u64,
        length: u64,
        checksum: u32,
        now: Time,
        out: &mut Outbox,
    ) {
        let Some(block) = self.blocks.get(&block_id) else {
            return;
        };
        if !block.servers.contains(&from) {
            return;
        }
        match block.state {
            BlockState::Sealing => self.record_sealed(block_id, length, checksum, from, now, out),
            BlockState::Sealed {
                length: l,
                checksum: c,
            } => {
                let holder = block.holders.contains(&from);
                if (l, c) == (length, checksum) && !holder {
                    let _ = self.record(Record::CopyHeld {
                        block_id,
                        server: from,
                    });
                } else if (l, c) != (length, checksum) {
                    if holder {
                        let _ = self.record(Record::CopyLost {
                            block_id,
                            server: from,
                        });
                    }
                    self.needs_repair.insert(block_id);
                }
            }
            BlockState::Open => {}
        }
    }

    /// Step 5: journals the sealed version, held by `holder`, and starts copying it.
    pub(super) fn record_sealed(
        &mut self,
        block_id: u64,
        length: u64,
        checksum: u32,
        holder: NodeId,
        now: Time,
        out: &mut Outbox,
    ) {
        if self
            .record(Record::Sealed {
                block_id,
                length,
                checksum,
            })
            .is_err()
        {
            return;
        }
        // A server that sealed the block took no more writes to it, even if its answer to
        // the freeze never came.
        self.note_closed(block_id, now);
        // If this record is lost, the holder answers the next `Fetch` at once.
        let _ = self.record(Record::CopyHeld {
            block_id,
            server: holder,
        });
        self.seals.remove(&block_id);
        self.needs_repair.insert(block_id);
        self.repair_block(block_id, now, out);
    }

    /// A server holds the sealed version: a member of the set, or a server taking a
    /// lost member's place. Any other server holding it is told to drop it.
    pub(super) fn on_fetched(
        &mut self,
        from: NodeId,
        block_id: u64,
        length: u64,
        checksum: u32,
        now: Time,
        out: &mut Outbox,
    ) {
        let Some(block) = self.blocks.get(&block_id) else {
            return;
        };
        if block.state == BlockState::Sealing && block.previous == Some((length, checksum)) {
            self.adopt_copy(from, block_id, length, checksum, now, out);
            return;
        }
        if block.state != (BlockState::Sealed { length, checksum }) {
            return;
        }
        if block.servers.contains(&from) {
            if !block.holders.contains(&from) {
                let _ = self.record(Record::CopyHeld {
                    block_id,
                    server: from,
                });
            }
        } else if let Some((&(_, old), _)) = self
            .replacing
            .iter()
            .find(|&(&(b, _), &new)| b == block_id && new == from)
        {
            if !block.servers.contains(&old) || !self.is_lost(old, now) {
                // The member it was to replace is back: it is not needed.
                self.replacing.remove(&(block_id, old));
                self.send_drop(from, block_id, now, out);
            } else if self
                .record(Record::ServerReplaced {
                    block_id,
                    old,
                    new: from,
                })
                .is_ok()
            {
                self.replacing.remove(&(block_id, old));
            }
        } else {
            self.send_drop(from, block_id, now, out);
        }
        // The repair pass takes the block off its list once every member holds the
        // sealed version and none is lost.
    }

    /// During a second seal, `from` reports that it holds the version sealed before:
    /// a member, or a server outside the set that copied it to replace a lost member,
    /// whose copy finished after the holders were lost. That copy holds every
    /// acknowledged allocation, so it is adopted, as a returning holder's would be, and
    /// the seal ends. A server outside the set takes the place of the member it was
    /// replacing, or, if that is no longer known (after a restart of this service),
    /// of any lost member. With no lost member to replace, it is told to drop the copy.
    fn adopt_copy(
        &mut self,
        from: NodeId,
        block_id: u64,
        length: u64,
        checksum: u32,
        now: Time,
        out: &mut Outbox,
    ) {
        let block = &self.blocks[&block_id];
        if block.servers.contains(&from) {
            self.record_sealed(block_id, length, checksum, from, now, out);
            return;
        }
        let lost_member = |old: &NodeId| block.servers.contains(old) && self.is_lost(*old, now);
        let replaced = self
            .replacing
            .iter()
            .find(|&(&(b, _), &new)| b == block_id && new == from)
            .map(|(&(_, old), _)| old)
            .filter(lost_member)
            .or_else(|| block.servers.iter().copied().find(lost_member));
        match replaced {
            Some(old) => {
                let replace = Record::ServerReplaced {
                    block_id,
                    old,
                    new: from,
                };
                if self.record(replace).is_ok() {
                    self.replacing.remove(&(block_id, old));
                    self.record_sealed(block_id, length, checksum, from, now, out);
                }
            }
            None => self.send_drop(from, block_id, now, out),
        }
    }

    /// A server copying the sealed version found that `source` does not have it. The
    /// source is no longer counted as a holder, so the copy is fetched from another,
    /// and the source is sent `Fetch` like any member that lacks it. If it does hold
    /// the version after all, it answers `Fetched` at once.
    pub(super) fn on_fetch_failed(
        &mut self,
        block_id: u64,
        source: NodeId,
        length: u64,
        checksum: u32,
    ) {
        let Some(block) = self.blocks.get(&block_id) else {
            return;
        };
        if block.state == (BlockState::Sealed { length, checksum })
            && block.holders.contains(&source)
        {
            let _ = self.record(Record::CopyLost {
                block_id,
                server: source,
            });
            self.needs_repair.insert(block_id);
        }
    }

    /// Notices servers that have just been lost: their open blocks are sealed, and
    /// their sealed blocks repaired.
    pub(super) fn check_lost(&mut self, now: Time, out: &mut Outbox) {
        let lost: BTreeSet<NodeId> = self
            .known
            .iter()
            .copied()
            .filter(|&s| self.is_lost(s, now))
            .collect();
        let newly: Vec<NodeId> = lost.difference(&self.lost).copied().collect();
        self.lost = lost;
        if newly.is_empty() {
            return;
        }
        let affected: Vec<(u64, BlockState)> = self
            .blocks
            .iter()
            .filter(|(_, b)| b.servers.iter().any(|s| newly.contains(s)))
            .map(|(&id, b)| (id, b.state))
            .collect();
        for (block_id, state) in affected {
            match state {
                BlockState::Open => {
                    let _ = self.start_seal(block_id, now, out);
                }
                BlockState::Sealed { .. } => {
                    self.needs_repair.insert(block_id);
                }
                BlockState::Sealing => {}
            }
        }
    }

    /// Step 6, and repair: sends `Fetch` for every sealed block that needs it.
    pub(super) fn repair(&mut self, now: Time, out: &mut Outbox) {
        let ids: Vec<u64> = self.needs_repair.iter().copied().collect();
        for block_id in ids {
            self.repair_block(block_id, now, out);
        }
    }

    /// Sends `Fetch` to each live member of the set without the sealed version, and to
    /// a live server outside the set in place of each lost member.
    fn repair_block(&mut self, block_id: u64, now: Time, out: &mut Outbox) {
        let Some(block) = self.blocks.get(&block_id) else {
            self.needs_repair.remove(&block_id);
            return;
        };
        let BlockState::Sealed { length, checksum } = block.state else {
            self.needs_repair.remove(&block_id);
            return;
        };
        let servers = block.servers.clone();
        let holders = block.holders.clone();
        // A member that came back no longer needs replacing.
        self.cancel_replacements(
            block_id,
            |(member, lost)| !servers.contains(&member) || !lost,
            now,
            out,
        );
        if servers
            .iter()
            .all(|s| holders.contains(s) && !self.lost.contains(s))
        {
            self.needs_repair.remove(&block_id);
            return;
        }
        let Some(&from) = holders.iter().find(|s| !self.is_lost(**s, now)) else {
            // No live copy to fetch from. The live members may still have frozen open
            // files, so the block is sealed again; that seal decides only with a list
            // reported complete, and a holder that comes back is adopted.
            if servers.iter().any(|&s| !self.is_lost(s, now)) {
                self.reseal(block_id, now, out);
            }
            return;
        };
        let fetch = Message::Fetch {
            block_id,
            from,
            length,
            checksum,
        };
        let mut sends = Vec::new();
        // A server already taking one lost member's place is not offered for another.
        let taken: BTreeSet<NodeId> = self
            .replacing
            .iter()
            .filter(|&(&(b, _), _)| b == block_id)
            .map(|(_, &new)| new)
            .collect();
        let mut candidates: Vec<NodeId> = self
            .live_servers(now)
            .into_iter()
            .filter(|s| !servers.contains(s) && !taken.contains(s))
            .collect();
        for member in servers.iter().copied() {
            if !self.is_lost(member, now) {
                self.replacing.remove(&(block_id, member));
                if !holders.contains(&member) {
                    sends.push(member);
                }
                continue;
            }
            let current = self
                .replacing
                .get(&(block_id, member))
                .copied()
                .filter(|&r| !self.is_lost(r, now) && !servers.contains(&r));
            let target = current.or_else(|| {
                // In rotation over the live servers outside the set.
                (!candidates.is_empty()).then(|| {
                    self.placement_cursor += 1;
                    candidates.remove(self.placement_cursor % candidates.len())
                })
            });
            if let Some(target) = target {
                candidates.retain(|&c| c != target);
                self.replacing.insert((block_id, member), target);
                sends.push(target);
            }
        }
        for to in sends {
            let stamp = self.stamp(now);
            out.send(to, stamp, fetch.clone());
        }
    }
}
