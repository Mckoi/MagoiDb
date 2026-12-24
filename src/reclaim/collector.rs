//! The collector: it leads the markers, and adds up what the stored blocks are used for.
//!
//! Once every `look_every` it lists the partitions and has the markers look at their new
//! versions. When a group is due, it then goes over the group's blocks. When a partition is
//! due, it has the partition's newest version checked. It keeps no clock but the network's,
//! and notes when each piece of work was last done, so that a system which only ever runs for
//! minutes gets all of it done too.
//!
//! # Going over a group
//!
//! 1. Each partition that is due has its oldest versions dropped (see [`expire`]).
//! 2. The lookup service gives the group's line and its blocks, and after that its
//!    partitions. A partition that is made later starts with that line or a higher one.
//! 3. Every partition of the group must have been looked at up to an entry that holds the
//!    line. From that entry on the partition takes nothing that was written below the line.
//!    If one has not, the group waits, and the next look tries again.
//! 4. The bytes stored in each block and the bytes used of it are added up. A sealed block
//!    below the line is counted once, and its sums are kept in the group's file. It is counted
//!    again if dropped versions may have used it. The other blocks are counted again each
//!    time.
//! 5. The newest version of each partition that is due is checked. A check that finds a
//!    fault stops the group for good, and one that cannot be made holds it up. A partition is
//!    due once a day, and whenever older versions of it have been dropped.
//! 6. The space of what nothing uses is given back (see [`clear`]).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::ReclaimConfig;
use crate::service::names;
use crate::transport::Endpoint;
use crate::wire::sweep::{GroupSpace, Marked, PartitionSpace, Space};
use crate::wire::{
    AllocId, BlockState, ListedBlock, ListedPartition, Message, NodeId, Reader, Retention,
    RetentionChange, RewriteEnd, Sweep, Time, WireError, Writer, chunk, crc32c, decode_frame,
    encode_frame,
};

mod clear;
mod expire;

/// How long the collector waits for an answer from a service, and how often it asks.
const SERVICE_TIMEOUT: Duration = Duration::from_secs(1);
const SERVICE_TRIES: usize = 5;
/// How long it waits for a new line to reach a partition's log, and how often it looks.
const LINE_WAIT: Duration = Duration::from_secs(5);
const LINE_LOOK: Duration = Duration::from_millis(100);
/// How often it sends a request to a marker again. A marker may take long over one.
const MARKER_RETRY: Duration = Duration::from_secs(5);

/// What the collector needs besides its endpoint.
pub(crate) struct CollectorSetup {
    pub(crate) lookup: NodeId,
    /// The markers. A partition is always served by the same one.
    pub(crate) markers: Vec<NodeId>,
    /// The sweeper's directory.
    pub(crate) dir: PathBuf,
    pub(crate) config: ReclaimConfig,
}

/// Why a piece of work was not done.
#[derive(Debug)]
enum Stop {
    /// The endpoint is closed: the sweeper is stopping.
    Closed,
    /// Something did not answer or failed. The work is tried again later.
    Held(String),
}

/// Bytes stored in blocks, and those of them in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Sums {
    stored: u64,
    used: u64,
}

impl Sums {
    fn unused(self) -> u64 {
        self.stored.saturating_sub(self.used)
    }

    fn add(&mut self, other: Sums) {
        self.stored += other.stored;
        self.used += other.used;
    }
}

/// When a partition's newest version was last checked, and what it uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LastCheck {
    version: u64,
    /// The oldest version that counted as used then.
    base: u64,
    at: Time,
    bytes: u64,
}

/// When the pass over a partition's old versions last ended, and the retention it went by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LastPass {
    retention: Retention,
    at: Time,
}

/// What is kept of one partition in its group's file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct OfPartition {
    /// The oldest version whose blocks the sums below the line count as used, and the oldest
    /// snapshot, or 0 if there was none.
    counted: Oldest,
    check: Option<LastCheck>,
    pass: Option<LastPass>,
}

/// What is kept of one group, in its file.
///
/// ```text
/// file:  [magic: 4 bytes] [line: u64] [looked at: option u64] [next: u64]
///        [given back: u64]
///        [stored: u64] [used: u64]                             the blocks not kept below
///        [count: u32]  count x [block: u64] [stored: u64] [used: u64]
///        [count: u32]  count x [partition: u64] [counted: u64] [oldest snapshot: u64]
///                              [has check: u8] [version: u64] [base: u64] [at: u64] [bytes: u64]
///                              [has pass: u8] [retention] [at: u64]
///        [stopped: a bool, then a text]  [checksum: u32]
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Group {
    line: u64,
    looked_at: Option<Time>,
    /// Every block of the group below this one is in `blocks`.
    next: u64,
    /// The sums of the blocks that are not in `blocks`.
    above: Sums,
    /// The sealed blocks below the line.
    blocks: BTreeMap<u64, Sums>,
    partitions: BTreeMap<u64, OfPartition>,
    /// The bytes given back so far.
    given_back: u64,
    stopped: Option<String>,
}

const MAGIC: [u8; 4] = *b"DBG4";

impl Group {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.raw(&MAGIC);
        w.u64(self.line);
        w.option_u64(self.looked_at.map(|t| t.0));
        for v in [
            self.next,
            self.given_back,
            self.above.stored,
            self.above.used,
        ] {
            w.u64(v);
        }
        w.u32(self.blocks.len() as u32);
        for (&block, sums) in &self.blocks {
            for v in [block, sums.stored, sums.used] {
                w.u64(v);
            }
        }
        w.u32(self.partitions.len() as u32);
        for (&partition, of) in &self.partitions {
            w.u64(partition);
            w.u64(of.counted.0);
            w.u64(of.counted.1);
            w.bool(of.check.is_some());
            if let Some(check) = of.check {
                for v in [check.version, check.base, check.at.0, check.bytes] {
                    w.u64(v);
                }
            }
            w.bool(of.pass.is_some());
            if let Some(pass) = of.pass {
                pass.retention.encode(&mut w);
                w.u64(pass.at.0);
            }
        }
        w.bool(self.stopped.is_some());
        w.bytes(self.stopped.as_deref().unwrap_or("").as_bytes());
        let mut bytes = w.into_bytes();
        bytes.extend_from_slice(&crc32c(&bytes).to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let (body, checksum) = bytes.split_at_checked(bytes.len().checked_sub(4)?)?;
        if checksum != crc32c(body).to_le_bytes() || !body.starts_with(&MAGIC) {
            return None;
        }
        let read = |r: &mut Reader| -> Result<Self, WireError> {
            let mut group = Self {
                line: r.u64()?,
                looked_at: r.option_u64()?.map(Time),
                next: r.u64()?,
                given_back: r.u64()?,
                above: Sums {
                    stored: r.u64()?,
                    used: r.u64()?,
                },
                ..Self::default()
            };
            for _ in 0..r.count(24)? {
                let block = r.u64()?;
                let (stored, used) = (r.u64()?, r.u64()?);
                group.blocks.insert(block, Sums { stored, used });
            }
            for _ in 0..r.count(26)? {
                let partition = r.u64()?;
                let counted = (r.u64()?, r.u64()?);
                let mut of = OfPartition {
                    counted,
                    ..OfPartition::default()
                };
                if r.bool()? {
                    of.check = Some(LastCheck {
                        version: r.u64()?,
                        base: r.u64()?,
                        at: Time(r.u64()?),
                        bytes: r.u64()?,
                    });
                }
                if r.bool()? {
                    of.pass = Some(LastPass {
                        retention: Retention::decode(r)?,
                        at: Time(r.u64()?),
                    });
                }
                group.partitions.insert(partition, of);
            }
            let stopped = r.bool()?;
            let why = String::from_utf8_lossy(&r.bytes()?).into_owned();
            group.stopped = stopped.then_some(why);
            Ok(group)
        };
        read(&mut Reader::new(&body[4..])).ok()
    }

    fn path(dir: &Path, group: u32) -> PathBuf {
        dir.join(format!("group-{group}"))
    }

    /// The group's file, or the state of a group never looked at if there is none, or it is
    /// damaged.
    fn read(dir: &Path, group: u32) -> Self {
        let bytes = std::fs::read(Self::path(dir, group)).ok();
        bytes.and_then(|b| Self::decode(&b)).unwrap_or_default()
    }

    fn write(&self, dir: &Path, group: u32) -> io::Result<()> {
        names::create_dirs_synced(dir)?;
        let path = Self::path(dir, group);
        let tmp = path.with_extension("tmp");
        let mut file = std::fs::File::create(&tmp)?;
        io::Write::write_all(&mut file, &self.encode())?;
        file.sync_all()?;
        drop(file);
        names::rename(&tmp, &path)?;
        names::sync_dir(dir, true)
    }
}

/// Someone who waits for an answer that a look at everything must come before.
struct Asker {
    from: NodeId,
    request: u64,
    ask: Ask,
}

enum Ask {
    /// A fresh report.
    Space,
    /// A stopped group started again, and then a report.
    Restart(u32),
    /// What a change of retention would do.
    Retention {
        name: Option<String>,
        change: RetentionChange,
    },
}

/// The oldest version whose blocks a marker counts as used, and the oldest snapshot, or 0 if
/// there is none.
type Oldest = (u64, u64);

fn oldest_of(marked: &Marked) -> Oldest {
    (marked.base, marked.snapshots.oldest)
}

/// How far the allocations reach that a partition stopped using, from the versions its blocks
/// were counted with up to those that `left` says.
#[derive(Debug, Clone, Copy)]
struct Dropped {
    /// The highest id among them. The blocks up to there are to be counted again.
    highest: u128,
    left: Oldest,
}

struct Collector<E> {
    endpoint: E,
    setup: CollectorSetup,
    next_request: u64,
    partitions: BTreeMap<u64, ListedPartition>,
    /// How far each partition has been looked at, or why the last look at it failed.
    marked: BTreeMap<u64, Result<Marked, String>>,
    groups: BTreeMap<u32, Group>,
    /// Why a group is waiting.
    held: BTreeMap<u32, String>,
    /// Those who wait for the next look.
    waiting: Vec<Asker>,
    /// What was dropped of each partition since its blocks were counted, where that is known.
    dropped: BTreeMap<u64, Dropped>,
    /// How rewrites ended, each with its request, until the clearing pass takes them. They
    /// arrive while the collector waits for other answers too.
    ended: Vec<(u64, u64, RewriteEnd)>,
    /// The blocks of each group that could not be cleared in its last pass.
    passed_over: BTreeMap<u32, BTreeSet<u64>>,
    /// Whether a clearing pass ended for lack of time, with blocks left to clear.
    unfinished: bool,
}

/// The collector's loop, until `endpoint` is closed.
pub(crate) fn run<E: Endpoint>(endpoint: E, setup: CollectorSetup) {
    let mut c = Collector {
        next_request: endpoint.now().0 << 20,
        endpoint,
        setup,
        partitions: BTreeMap::new(),
        marked: BTreeMap::new(),
        groups: BTreeMap::new(),
        held: BTreeMap::new(),
        waiting: Vec::new(),
        dropped: BTreeMap::new(),
        ended: Vec::new(),
        passed_over: BTreeMap::new(),
        unfinished: false,
    };
    let every = c.setup.config.look_every;
    let mut next = c.endpoint.now().after(every);
    loop {
        // Until a look is due, or someone asks for one.
        while c.waiting.is_empty() && c.endpoint.now() < next {
            if let Err(Stop::Closed) = c.receive(next) {
                return;
            }
        }
        let mut asked = Vec::new();
        for asker in std::mem::take(&mut c.waiting) {
            let answer = match &asker.ask {
                Ask::Space => Ok(None),
                Ask::Restart(group) => c.restart(*group).map(|()| None),
                Ask::Retention { name, change } => {
                    let tried = c.try_retention(name.as_deref(), change);
                    tried.map(|retentions| Some(Sweep::Retentions(retentions)))
                }
            };
            let answer = match answer {
                Ok(None) => {
                    asked.push(asker);
                    continue;
                }
                Ok(Some(answer)) => answer,
                Err(Stop::Held(why)) => Sweep::Failed(why),
                Err(Stop::Closed) => return,
            };
            let answer = Message::Sweep(Box::new(answer));
            c.send_again(asker.from, asker.request, &answer);
        }
        if asked.is_empty() && c.endpoint.now() < next {
            continue;
        }
        if let Err(Stop::Closed) = c.look(!asked.is_empty()) {
            return;
        }
        for asker in asked {
            c.report(asker.from, asker.request);
        }
        // More to clear is taken up at once, after a look at what is new meanwhile.
        let pause = if c.unfinished { Duration::ZERO } else { every };
        next = c.endpoint.now().after(pause);
    }
}

impl<E: Endpoint> Collector<E> {
    /// Takes the next message, waiting until `until` at the most. It answers whoever asks
    /// for a report, keeps the end of a rewrite in `ended`, and returns any other message
    /// with its sender and request.
    fn receive(&mut self, until: Time) -> Result<Option<(NodeId, u64, Message)>, Stop> {
        let now = self.endpoint.now();
        let received = self.endpoint.recv(until.since(now));
        if self.endpoint.is_closed() {
            return Err(Stop::Closed);
        }
        let Some((sender, frame)) = received else {
            return Ok(None);
        };
        let Ok(frame) = decode_frame(&frame) else {
            return Ok(None);
        };
        if let Message::Sweep(sweep) = &frame.message {
            let ask = match &**sweep {
                Sweep::GetSpace { fresh: false } => {
                    self.report(sender, frame.request_id);
                    return Ok(None);
                }
                Sweep::GetSpace { fresh: true } => Some(Ask::Space),
                Sweep::Restart { group } => Some(Ask::Restart(*group)),
                Sweep::TryRetention { name, change } => Some(Ask::Retention {
                    name: name.clone(),
                    change: *change,
                }),
                _ => None,
            };
            if let Some(ask) = ask {
                self.waiting.push(Asker {
                    from: sender,
                    request: frame.request_id,
                    ask,
                });
                return Ok(None);
            }
        }
        if let Message::RewriteEnded { block_id, end, .. } = frame.message {
            self.ended.push((block_id, frame.request_id, end));
            return Ok(None);
        }
        Ok(Some((sender, frame.request_id, frame.message)))
    }

    fn pause(&mut self, d: Duration) -> Result<(), Stop> {
        let until = self.endpoint.now().after(d);
        while self.endpoint.now() < until {
            self.receive(until)?;
        }
        Ok(())
    }

    fn send(&mut self, to: NodeId, message: &Message) -> u64 {
        self.next_request += 1;
        self.send_again(to, self.next_request, message);
        self.next_request
    }

    fn send_again(&self, to: NodeId, request: u64, message: &Message) {
        let frame = encode_frame(request, self.endpoint.id(), message);
        self.endpoint.send(to, frame);
    }

    /// Asks one of the services, and asks again if it does not answer.
    fn ask(&mut self, to: NodeId, message: &Message) -> Result<Message, Stop> {
        for _ in 0..SERVICE_TRIES {
            let request = self.send(to, message);
            let until = self.endpoint.now().after(SERVICE_TIMEOUT);
            while self.endpoint.now() < until {
                if let Some((from, id, reply)) = self.receive(until)?
                    && (from, id) == (to, request)
                {
                    return Ok(reply);
                }
            }
        }
        Err(Stop::Held(format!(
            "the server at {} does not answer",
            to.0
        )))
    }

    fn marker_of(&self, partition_id: u64) -> NodeId {
        let markers = &self.setup.markers;
        markers[(partition_id % markers.len() as u64) as usize]
    }

    /// Asks the partition's marker, and waits as long as it takes.
    fn ask_marker(&mut self, partition_id: u64, sweep: Sweep) -> Result<Sweep, Stop> {
        let to = self.marker_of(partition_id);
        let message = Message::Sweep(Box::new(sweep));
        let request = self.send(to, &message);
        loop {
            let until = self.endpoint.now().after(MARKER_RETRY);
            while self.endpoint.now() < until {
                if let Some((from, id, Message::Sweep(answer))) = self.receive(until)?
                    && (from, id) == (to, request)
                {
                    return match *answer {
                        Sweep::Failed(why) => Err(Stop::Held(self.of(partition_id, &why))),
                        answer => Ok(answer),
                    };
                }
            }
            self.send_again(to, request, &message);
        }
    }

    /// `why`, with the partition's name before it.
    fn of(&self, partition_id: u64, why: &str) -> String {
        match self.partitions.get(&partition_id) {
            Some(p) => format!("partition {}: {why}", p.name),
            None => format!("partition number {partition_id}: {why}"),
        }
    }

    fn no_answer(&self, partition_id: u64) -> Stop {
        Stop::Held(self.of(partition_id, "its marker gave no answer"))
    }

    /// The partitions of `group`.
    fn of_group(&self, group: u32) -> Vec<u64> {
        let of_group = self.partitions.values().filter(|p| p.group == group);
        of_group.map(|p| p.partition_id).collect()
    }

    /// Has the partition looked at once more, and notes how far that got.
    fn mark(&mut self, partition_id: u64) -> Result<(), Stop> {
        let ask = Sweep::Mark {
            partition_id,
            name: self.partitions[&partition_id].name.clone(),
        };
        let Sweep::Marked(marked) = self.ask_marker(partition_id, ask)? else {
            return Err(self.no_answer(partition_id));
        };
        self.marked.insert(partition_id, Ok(marked));
        Ok(())
    }

    fn list_partitions(&mut self) -> Result<(), Stop> {
        let mut after = 0;
        loop {
            let ask = Message::ListPartitions { after };
            let Message::PartitionList { partitions, done } = self.ask(self.setup.lookup, &ask)?
            else {
                return Err(Stop::Held("the partitions cannot be listed".to_string()));
            };
            for p in partitions {
                after = p.partition_id;
                self.partitions.insert(p.partition_id, p);
            }
            if done {
                return Ok(());
            }
        }
    }

    /// The group's line, and its blocks from `from` on.
    fn list_blocks(&mut self, group: u32, from: u64) -> Result<(u64, Vec<ListedBlock>), Stop> {
        let mut listed = Vec::new();
        let mut first_line = None;
        let mut from = from;
        loop {
            let ask = Message::ListBlocks { group, from };
            let Message::BlockList { line, blocks, done } = self.ask(self.setup.lookup, &ask)?
            else {
                return Err(Stop::Held("the blocks cannot be listed".to_string()));
            };
            // The partitions are listed after this line was picked. A line that a later
            // reply gives may be newer than they are.
            let line = *first_line.get_or_insert(line);
            listed.extend(blocks);
            match listed.last() {
                Some(last) if !done => from = last.block_id + 1,
                _ => return Ok((line, listed)),
            }
        }
    }

    /// One look at everything. With `fresh`, every group and every changed partition counts
    /// as due.
    fn look(&mut self, fresh: bool) -> Result<(), Stop> {
        // A look for a report clears nothing, so what was left to clear still is.
        self.unfinished &= fresh;
        if let Err(stop) = self.list_partitions() {
            return self.hold_all(stop);
        }
        self.mark_all()?;
        let groups: Vec<u32> = self.partitions.values().map(|p| p.group).collect();
        for group in groups {
            if !self.groups.contains_key(&group) {
                let state = Group::read(&self.setup.dir, group);
                self.groups.insert(group, state);
            }
        }
        let ids: Vec<u32> = self.groups.keys().copied().collect();
        for group in ids {
            if self.groups[&group].stopped.is_some() {
                continue;
            }
            let done = self.look_at_group(group, fresh);
            match done {
                Ok(()) => {
                    self.held.remove(&group);
                }
                Err(Stop::Held(why)) => {
                    self.held.insert(group, why);
                }
                Err(Stop::Closed) => return Err(Stop::Closed),
            }
        }
        Ok(())
    }

    /// Starts a group again that a fault has stopped. Everything known of it is found anew,
    /// from the oldest version of each of its partitions, and no check counts as made. So the
    /// next look checks the newest versions before anything is cleared.
    ///
    /// The group's file, which says that it is stopped, is written last. If the system ends
    /// before that, the group is still stopped.
    fn restart(&mut self, group: u32) -> Result<(), Stop> {
        self.list_partitions()?;
        let dir = &self.setup.dir;
        let known = self.groups.get(&group).cloned();
        let old = known.unwrap_or_else(|| Group::read(dir, group));
        if old.stopped.is_none() {
            return Err(Stop::Held(format!("group {group} is not stopped")));
        }
        for id in self.of_group(group) {
            let ask = Sweep::Forget { partition_id: id };
            let Sweep::Forgotten = self.ask_marker(id, ask)? else {
                return Err(self.no_answer(id));
            };
            self.marked.remove(&id);
            self.dropped.remove(&id);
        }
        let state = Group {
            given_back: old.given_back,
            ..Group::default()
        };
        (state.write(&self.setup.dir, group))
            .map_err(|err| Stop::Held(format!("the sweeper's files: {err}")))?;
        self.groups.insert(group, state);
        self.held.remove(&group);
        self.passed_over.remove(&group);
        Ok(())
    }

    fn hold_all(&mut self, stop: Stop) -> Result<(), Stop> {
        let Stop::Held(why) = stop else {
            return Err(stop);
        };
        for &group in self.groups.keys() {
            self.held.insert(group, why.clone());
        }
        Ok(())
    }

    /// Has every partition looked at up to the head it has now. The markers work at the same
    /// time, and each goes round its partitions, so that a large one does not keep the
    /// others waiting.
    fn mark_all(&mut self) -> Result<(), Stop> {
        let mut queues: BTreeMap<NodeId, VecDeque<u64>> = BTreeMap::new();
        for &id in self.partitions.keys() {
            queues.entry(self.marker_of(id)).or_default().push_back(id);
        }
        // The head each partition had when it was first asked for in this look. Versions
        // committed after that wait for the next look, or this one might never end.
        let mut goals: BTreeMap<u64, u64> = BTreeMap::new();
        // What each marker is at: the partition, the request, and when it was last sent.
        let mut asked: BTreeMap<NodeId, (u64, u64, Option<Time>)> = BTreeMap::new();
        loop {
            for (&marker, queue) in &mut queues {
                if !asked.contains_key(&marker)
                    && let Some(id) = queue.pop_front()
                {
                    self.next_request += 1;
                    asked.insert(marker, (id, self.next_request, None));
                }
            }
            if asked.is_empty() {
                return Ok(());
            }
            let now = self.endpoint.now();
            for (&marker, (id, request, sent)) in &mut asked {
                if sent.is_some_and(|at| now < at.after(MARKER_RETRY)) {
                    continue;
                }
                *sent = Some(now);
                let message = Message::Sweep(Box::new(Sweep::Mark {
                    partition_id: *id,
                    name: self.partitions[id].name.clone(),
                }));
                let frame = encode_frame(*request, self.endpoint.id(), &message);
                self.endpoint.send(marker, frame);
            }
            let until = self.endpoint.now().after(MARKER_RETRY);
            while self.endpoint.now() < until {
                let Some((from, request, Message::Sweep(answer))) = self.receive(until)? else {
                    continue;
                };
                let Some(&(id, ..)) = asked.get(&from).filter(|a| a.1 == request) else {
                    continue;
                };
                asked.remove(&from);
                let result = match *answer {
                    Sweep::Marked(marked) => {
                        let goal = *goals.entry(id).or_insert(marked.head);
                        if marked.through < goal {
                            queues.entry(from).or_default().push_back(id);
                        }
                        Ok(marked)
                    }
                    Sweep::Failed(why) => Err(self.of(id, &why)),
                    _ => Err(self.of(id, "its marker gave no answer")),
                };
                self.marked.insert(id, result);
                break;
            }
        }
    }

    /// Whether something last done at `last` is due again. A time later than now was noted
    /// before the clock was set back, and counts for nothing.
    fn is_due(&self, last: Option<Time>, every: Duration) -> bool {
        let now = self.endpoint.now();
        last.is_none_or(|at| at > now || now >= at.after(every))
    }

    fn look_at_group(&mut self, group: u32, fresh: bool) -> Result<(), Stop> {
        // Whoever asks for a fresh report waits for it, and wants to know and not to change.
        let may_change = self.setup.config.clear && !fresh;
        let expired = if may_change {
            self.expire(group)
        } else {
            Ok(())
        };
        if let Err(Stop::Closed) = expired {
            return expired;
        }
        let last = self.groups[&group].looked_at;
        if fresh || self.count_again(group) > 0 || self.is_due(last, self.setup.config.sweep_every)
        {
            self.add_up(group)?;
        }
        self.check_partitions(group, fresh)?;
        let cleared = if may_change && self.groups[&group].stopped.is_none() {
            self.clear(group)
        } else {
            Ok(())
        };
        let state = &self.groups[&group];
        (state.write(&self.setup.dir, group))
            .map_err(|err| Stop::Held(format!("the sweeper's files: {err}")))?;
        cleared.and(expired)
    }

    /// The blocks of `group` below this one are to be counted again, because versions that may
    /// have used them were dropped since their sums were made.
    ///
    /// The group's file says from which version on each partition was counted. So this is found
    /// also after a stop, when it is not known any more how far the dropped versions reached. All
    /// blocks are then counted, and also when the marker went further on by itself.
    fn count_again(&self, group: u32) -> u64 {
        let counted = &self.groups[&group].partitions;
        let upto = self.of_group(group).into_iter().filter_map(|id| {
            let marked = self.marked.get(&id)?.as_ref().ok()?;
            let counted = counted.get(&id).map_or((0, 0), |of| of.counted);
            let oldest = oldest_of(marked);
            if oldest == counted {
                return None;
            }
            let dropped = self.dropped.get(&id).filter(|d| d.left == oldest);
            Some(dropped.map_or(u64::MAX, |d| AllocId::from_u128(d.highest).block_id + 1))
        });
        upto.max().unwrap_or(0)
    }

    /// The partitions of `group`, if all have been looked at up to an entry that holds
    /// `line`.
    fn ready_partitions(&mut self, group: u32, line: u64) -> Result<Vec<u64>, Stop> {
        self.list_partitions()?;
        let ids = self.of_group(group);
        let until = self.endpoint.now().after(LINE_WAIT);
        for &id in &ids {
            loop {
                match self.marked.get(&id) {
                    Some(Ok(marked)) if marked.line >= line => break,
                    Some(Err(why)) => return Err(Stop::Held(why.clone())),
                    _ if self.endpoint.now() >= until => {
                        let why = self.of(id, "its log has not got the new line yet");
                        return Err(Stop::Held(why));
                    }
                    _ => {}
                }
                // The line was picked a moment ago, or the partition is new.
                self.pause(LINE_LOOK)?;
                self.mark(id)?;
            }
        }
        Ok(ids)
    }

    /// How much is stored in a block, from the first of its servers that says.
    fn measure(&mut self, block: &ListedBlock) -> Result<u64, Stop> {
        let block_id = block.block_id;
        for &server in &block.servers {
            match self.ask(server, &Message::MeasureBlock { block_id }) {
                Ok(Message::BlockMeasured { bytes, .. }) => return Ok(bytes),
                Err(Stop::Closed) => return Err(Stop::Closed),
                _ => {}
            }
        }
        // A block that was never written to has no file.
        match block.state {
            BlockState::Sealed { .. } => {
                Err(Stop::Held(format!("block {block_id} cannot be read")))
            }
            _ => Ok(0),
        }
    }

    /// Gives each allocation that the partition uses from the id `from` up to `to`: its block,
    /// its number in the block, and the bytes it takes.
    ///
    /// Each answer of the marker says up to which line it has looked at the partition. If that
    /// is below `line`, the marker has lost its files and does not know everything.
    fn each_used(
        &mut self,
        partition_id: u64,
        line: u64,
        mut from: u128,
        to: u128,
        mut each: impl FnMut(u64, u64, u64),
    ) -> Result<(), Stop> {
        loop {
            let ask = Sweep::GetUsed {
                partition_id,
                from,
                to,
            };
            let Sweep::Used {
                used,
                line: known,
                done,
            } = self.ask_marker(partition_id, ask)?
            else {
                return Err(self.no_answer(partition_id));
            };
            if known < line {
                let why = "it is being looked at again";
                return Err(Stop::Held(self.of(partition_id, why)));
            }
            for &(id, len) in &used {
                let id = AllocId::from_u128(id);
                each(
                    id.block_id,
                    id.local(),
                    u64::from(len) + chunk::PER_ALLOCATION,
                );
            }
            match used.last() {
                Some(&(last, _)) if !done => from = last + 1,
                _ => return Ok(()),
            }
        }
    }

    /// Goes over the blocks of a group, as the module's comment says.
    fn add_up(&mut self, group: u32) -> Result<(), Stop> {
        let from = self.groups[&group].next;
        let (line, listed) = self.list_blocks(group, from)?;
        let partitions = self.ready_partitions(group, line)?;
        let again = self.count_again(group);
        // Each block to count, and whether its sums are kept.
        let mut sums: BTreeMap<u64, (Sums, bool)> = (self.groups[&group].blocks.range(..again))
            .map(|(&block, sums)| (block, (Sums { used: 0, ..*sums }, true)))
            .collect();
        for block in &listed {
            if self.groups[&group].blocks.contains_key(&block.block_id) {
                continue;
            }
            let stored = self.measure(block)?;
            let sealed = matches!(block.state, BlockState::Sealed { .. });
            let kept = sealed && block.block_id < line;
            sums.insert(block.block_id, (Sums { stored, used: 0 }, kept));
        }
        let start = |block| AllocId::from_local(block, 0).as_u128();
        let mut ranges = vec![(start(from), u128::MAX)];
        if again > from {
            ranges = vec![(0, u128::MAX)];
        } else if again > 0 {
            ranges.push((0, start(again)));
        }
        let mut counted = BTreeMap::new();
        for id in partitions {
            for &(from, to) in &ranges {
                self.each_used(id, line, from, to, |block, _, bytes| {
                    if let Some((sums, _)) = sums.get_mut(&block) {
                        sums.used += bytes;
                    }
                })?;
            }
            if let Some(Ok(marked)) = self.marked.get(&id) {
                counted.insert(id, oldest_of(marked));
            }
        }
        for (&id, &base) in &counted {
            let state = self.groups.get_mut(&group).expect("read by the look");
            state.partitions.entry(id).or_default().counted = base;
            self.dropped.remove(&id);
        }
        let now = self.endpoint.now();
        let state = self.groups.get_mut(&group).expect("read by the look");
        state.line = line;
        state.looked_at = Some(now);
        state.above = Sums::default();
        state.next = listed.last().map_or(from, |b| b.block_id + 1);
        for (block, (sums, kept)) in sums {
            if kept {
                state.blocks.insert(block, sums);
            } else {
                state.above.add(sums);
                state.next = state.next.min(block);
            }
        }
        Ok(())
    }

    /// Checks the newest version of each partition of the group that is due. A version that
    /// was checked is not checked again.
    fn check_partitions(&mut self, group: u32, fresh: bool) -> Result<(), Stop> {
        for id in self.of_group(group) {
            let Some(Ok(marked)) = self.marked.get(&id) else {
                continue;
            };
            let base = marked.base;
            let last = self.groups[&group]
                .partitions
                .get(&id)
                .and_then(|p| p.check);
            // What counts as used was made anew. It is checked before anything is cleared by it.
            let is_new = last.is_some_and(|c| c.base != base);
            let due = fresh || self.is_due(last.map(|c| c.at), self.setup.config.check_every);
            let is_known = last.is_some_and(|c| c.version == marked.version);
            if !is_new && (!due || is_known) {
                continue;
            }
            let ask = Sweep::Check { partition_id: id };
            let Sweep::Checked(checked) = self.ask_marker(id, ask)? else {
                return Err(self.no_answer(id));
            };
            let check = LastCheck {
                version: checked.version,
                base,
                at: self.endpoint.now(),
                bytes: checked.bytes,
            };
            let fault = checked.missing.map(|missing| {
                let why = format!("version {} uses {missing:032x}, unnoted", checked.version);
                self.of(id, &why)
            });
            let state = self.groups.get_mut(&group).expect("read by the look");
            state.partitions.entry(id).or_default().check = Some(check);
            if fault.is_some() {
                state.stopped = fault;
                return Ok(());
            }
        }
        Ok(())
    }

    fn report(&self, to: NodeId, request: u64) {
        let space = Message::Sweep(Box::new(Sweep::Space(self.space())));
        self.send_again(to, request, &space);
    }

    fn space(&self) -> Space {
        let live_of = |id: u64, group: u32| {
            let of = self.groups.get(&group).and_then(|g| g.partitions.get(&id));
            of.and_then(|of| of.check).map_or(0, |c| c.bytes)
        };
        let partitions = (self.partitions.iter())
            .map(|(&id, p)| {
                let marked = self.marked.get(&id).and_then(|m| m.as_ref().ok());
                let marked = marked.copied().unwrap_or_default();
                PartitionSpace {
                    name: p.name.clone(),
                    group: p.group,
                    head: marked.head,
                    marked: marked.through,
                    live: live_of(id, p.group),
                    retention: p.retention,
                    kept_from: marked.cut,
                    since: marked.since,
                    versions: marked.versions,
                    snapshots: marked.snapshots,
                }
            })
            .collect();
        let groups = (self.groups.iter())
            .map(|(&group, state)| {
                let mut below = Sums::default();
                state.blocks.values().for_each(|&sums| below.add(sums));
                let checks = state.partitions.values().filter_map(|of| of.check);
                let live = checks.map(|c| c.bytes).sum();
                GroupSpace {
                    group,
                    line: state.line,
                    live,
                    // The two were added up at different times, so `live` may be ahead.
                    old: (below.used + state.above.used).saturating_sub(live),
                    unfinished: state.above.unused(),
                    dead: below.unused(),
                    given_back: state.given_back,
                    looked_at: state.looked_at,
                    held_by: self.held.get(&group).cloned(),
                    stopped: state.stopped.clone(),
                }
            })
            .collect();
        Space { groups, partitions }
    }
}
