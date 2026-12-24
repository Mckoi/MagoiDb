//! The collector alone, against a lookup service and a marker that the test plays itself:
//! which blocks it has rewritten, in what order, and when it asks for none.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use super::support::quick;
use crate::reclaim::collector::{self, CollectorSetup};
use crate::reclaim::{GroupSpace, ReclaimConfig};
use crate::test_support::TempDir;
use crate::transport::Endpoint;
use crate::transport::sim::{SimConfig, SimEndpoint, SimNetwork};
use crate::wire::runs::{Pieces, ids_of};
use crate::wire::sweep::{Checked, ListedBlock, ListedPartition, Marked, Picked, SnapshotSpan};
use crate::wire::{
    AllocId, BlockState, Keep, Message, NodeId, Retention, RewriteEnd, Sweep, Time, chunk,
    decode_frame, encode_frame,
};

const LOOKUP: NodeId = NodeId(1);
const MARKER: NodeId = NodeId(2);
const LINE: u64 = 1000;

/// A sealed block: the allocations in its file, and those that a version uses.
#[derive(Clone)]
struct Block {
    stored: BTreeSet<u64>,
    used: BTreeSet<u64>,
    /// Counts the block's files. It is the length and the checksum of the present one.
    version: u32,
}

/// Every allocation has this length.
const LEN: u32 = 88;

/// One group with one partition, and the services that know of it.
struct World {
    network: SimNetwork,
    lookup: SimEndpoint,
    marker: SimEndpoint,
    dir: TempDir,
    config: ReclaimConfig,
    collector: Option<NodeId>,
    blocks: BTreeMap<u64, Block>,
    /// The line of the last entry the marker has looked at.
    marked_line: u64,
    /// How long a rewrite takes.
    takes: Duration,
    /// Blocks whose rewrites are refused.
    refused: BTreeSet<u64>,
    pieces: BTreeMap<(u64, u64), Pieces>,
    /// Rewrites under way: when each ends, its request, block and what it keeps.
    under_way: Vec<(Time, u64, u64, BTreeSet<u64>)>,
    /// Every rewrite asked for, in order. A request that is repeated counts once.
    asked: Vec<(u64, BTreeSet<u64>)>,
    /// How often the marker was asked to look at the partition.
    looks: usize,
    /// How often it was asked to check the newest version.
    checks: usize,
    /// How often it was asked to forget the partition, and whether it can.
    forgotten: usize,
    can_forget: bool,
    /// What a check finds missing.
    missing: Option<u128>,
    /// How far the marker has looked at the partition, and what it says of cuts.
    marked: Marked,
    picked: Picked,
    dropped: Option<u128>,
    /// The snapshots that the lookup service lists, and what the marker says goes of them.
    snapshots: SnapshotSpan,
    drop_before: u64,
    /// Where the marker is found right after it has taken up a cut.
    jump: Option<Marked>,
    retention: Retention,
    /// The cuts the collector asked for, and how often it had the marker take one up.
    cuts: Vec<u64>,
    rebased: usize,
}

impl World {
    fn new(name: &str, config: ReclaimConfig) -> Self {
        let network = SimNetwork::new(SimConfig::default());
        Self {
            lookup: network.endpoint(LOOKUP),
            marker: network.endpoint(MARKER),
            network,
            dir: TempDir::new(name),
            config,
            collector: None,
            blocks: BTreeMap::new(),
            marked_line: LINE,
            takes: Duration::from_millis(20),
            refused: BTreeSet::new(),
            pieces: BTreeMap::new(),
            under_way: Vec::new(),
            asked: Vec::new(),
            looks: 0,
            checks: 0,
            forgotten: 0,
            can_forget: true,
            missing: None,
            marked: Marked {
                through: 1,
                head: 1,
                version: 1,
                line: LINE,
                versions: 1,
                ..Marked::default()
            },
            picked: Picked::default(),
            dropped: None,
            snapshots: SnapshotSpan::default(),
            drop_before: 0,
            jump: None,
            retention: Retention::default(),
            cuts: Vec::new(),
            rebased: 0,
        }
    }

    /// Adds a block of 20 allocations of which `used` are in use.
    fn add(&mut self, block_id: u64, used: u64) {
        let ids = |n| (0..n).map(|n| (n % 3) << 32 | n).collect::<BTreeSet<u64>>();
        let block = Block {
            stored: ids(20),
            used: ids(used),
            version: 1,
        };
        self.blocks.insert(block_id, block);
    }

    fn start(&mut self) {
        let setup = CollectorSetup {
            lookup: LOOKUP,
            markers: vec![MARKER],
            dir: self.dir.path().to_path_buf(),
            config: self.config.clone(),
        };
        self.collector = Some((self.network).start_thread(move |a, _| collector::run(a, setup)));
    }

    fn stop(&mut self) {
        let collector = self.collector.take().expect("a collector");
        self.network.stop_thread(collector);
        self.under_way.clear();
    }

    /// Plays the services for `d`.
    fn run(&mut self, d: Duration) {
        let until = self.network.now().after(d);
        while self.network.now() < until {
            let step = Duration::from_millis(1);
            if let Some((from, frame)) = self.marker.recv(step) {
                let frame = decode_frame(&frame).unwrap();
                let Message::Sweep(sweep) = frame.message else {
                    panic!("{:?}", frame.message);
                };
                let answer = Message::Sweep(Box::new(self.mark(*sweep)));
                (self.marker).send(from, encode_frame(frame.request_id, MARKER, &answer));
            }
            while let Some((from, frame)) = self.lookup.recv(Duration::ZERO) {
                let frame = decode_frame(&frame).unwrap();
                if let Some(answer) = self.look_up(frame.request_id, frame.message) {
                    (self.lookup).send(from, encode_frame(frame.request_id, LOOKUP, &answer));
                }
            }
            self.end_rewrites();
        }
    }

    fn mark(&mut self, sweep: Sweep) -> Sweep {
        match sweep {
            Sweep::Mark { .. } => {
                self.looks += 1;
                Sweep::Marked(self.marked)
            }
            Sweep::Rebase { .. } => {
                self.rebased += 1;
                self.marked.base = self.marked.cut;
                self.marked.snapshots = self.snapshots;
                let marked = self.marked;
                self.marked = self.jump.take().unwrap_or(marked);
                Sweep::Rebased {
                    marked,
                    dropped: self.dropped,
                }
            }
            Sweep::PickCut { .. } => Sweep::Picked {
                picked: self.picked,
                added: Vec::new(),
                drop_before: self.drop_before,
            },
            Sweep::Check { .. } => {
                self.checks += 1;
                assert_eq!(self.asked, [], "cleared before the check");
                Sweep::Checked(Checked {
                    version: 1,
                    missing: self.missing,
                    bytes: 0,
                })
            }
            Sweep::Forget { .. } if self.can_forget => {
                self.forgotten += 1;
                Sweep::Forgotten
            }
            Sweep::Forget { .. } => Sweep::Failed("the disk is full".to_string()),
            Sweep::GetUsed { from, to, .. } => {
                let used = self.blocks.iter().flat_map(|(&block, b)| {
                    let id = move |&local: &u64| AllocId::from_local(block, local).as_u128();
                    b.used.iter().map(id)
                });
                let all: Vec<u128> = used.filter(|id| (from..to).contains(id)).collect();
                // A few at a time, though a real marker sends more.
                let used = all.iter().take(7).map(|&id| (id, LEN)).collect();
                Sweep::Used {
                    used,
                    line: self.marked_line,
                    done: all.len() <= 7,
                }
            }
            other => panic!("{other:?}"),
        }
    }

    fn look_up(&mut self, request: u64, message: Message) -> Option<Message> {
        let sealed = |b: &Block| BlockState::Sealed {
            length: u64::from(b.version),
            checksum: b.version,
        };
        Some(match message {
            Message::ListPartitions { .. } => Message::PartitionList {
                partitions: vec![ListedPartition {
                    partition_id: 1,
                    group: 1,
                    name: "db".to_string(),
                    retention: self.retention,
                    snapshots: self.snapshots,
                }],
                done: true,
            },
            Message::MoveCut { cut, retention, .. } => {
                assert_eq!(retention, self.retention);
                self.cuts.push(cut);
                self.marked.cut = cut;
                Message::CutTaken { taken: true }
            }
            Message::ListBlocks { from, .. } => Message::BlockList {
                line: LINE,
                blocks: (self.blocks.range(from..))
                    .map(|(&block_id, b)| ListedBlock {
                        block_id,
                        state: sealed(b),
                        servers: vec![LOOKUP],
                    })
                    .collect(),
                done: true,
            },
            Message::MeasureBlock { block_id } => Message::BlockMeasured {
                block_id,
                bytes: self.blocks[&block_id].stored.len() as u64
                    * (u64::from(LEN) + chunk::PER_ALLOCATION),
            },
            Message::Locate { block_id } => match self.blocks.get(&block_id) {
                Some(b) => Message::Located {
                    block_id,
                    servers: vec![LOOKUP],
                    state: sealed(b),
                },
                None => Message::NotFound,
            },
            Message::Rewrite { block_id, keep, .. } => {
                let pieces = self.pieces.entry((block_id, request)).or_default();
                let is_new = pieces.complete().is_none();
                pieces.add(keep);
                let keep = pieces.complete().filter(|_| is_new)?;
                let keep: BTreeSet<u64> = ids_of(&keep).collect();
                self.asked.push((block_id, keep.clone()));
                let ends = self.network.now().after(self.takes);
                self.under_way.push((ends, request, block_id, keep));
                return None;
            }
            other => panic!("{other:?}"),
        })
    }

    fn end_rewrites(&mut self) {
        let now = self.network.now();
        let under_way = std::mem::take(&mut self.under_way);
        let (done, rest) = under_way.into_iter().partition(|job| job.0 <= now);
        self.under_way = rest;
        for (_, request, block_id, keep) in done {
            let b = self.blocks.get_mut(&block_id).expect("a block");
            let (length, checksum) = (u64::from(b.version), b.version);
            let end = if self.refused.contains(&block_id) {
                RewriteEnd::Refused
            } else if let Some(&id) = keep.difference(&b.stored).next() {
                RewriteEnd::Missing { id }
            } else if keep.is_empty() {
                self.blocks.remove(&block_id);
                RewriteEnd::Freed
            } else {
                b.stored = keep;
                b.version += 1;
                RewriteEnd::Sealed {
                    length: u64::from(b.version),
                    checksum: b.version,
                }
            };
            let message = Message::RewriteEnded {
                block_id,
                length,
                checksum,
                end,
            };
            let to = self.collector.expect("a collector");
            (self.lookup).send(to, encode_frame(request, LOOKUP, &message));
        }
    }

    /// The blocks asked for since the last call, in order.
    fn take_asked(&mut self) -> Vec<u64> {
        let asked = std::mem::take(&mut self.asked);
        asked.into_iter().map(|(block, _)| block).collect()
    }

    fn group(&mut self) -> GroupSpace {
        let answer = self.ask(Sweep::GetSpace { fresh: false });
        answer.expect("a report")
    }

    /// Asks the collector for a report of the group.
    fn ask(&mut self, sweep: Sweep) -> Result<GroupSpace, String> {
        // Another address than the services', which the collector answers directly.
        let asks = self.network.endpoint(NodeId(3));
        let message = Message::Sweep(Box::new(sweep));
        let to = self.collector.expect("a collector");
        asks.send(to, encode_frame(1, NodeId(3), &message));
        for _ in 0..1000 {
            self.run(Duration::from_millis(5));
            if let Some((_, frame)) = asks.recv(Duration::ZERO)
                && let Message::Sweep(sweep) = decode_frame(&frame).unwrap().message
            {
                return match *sweep {
                    Sweep::Space(space) => Ok(space.groups[0].clone()),
                    Sweep::Failed(why) => Err(why),
                    other => panic!("{other:?}"),
                };
            }
        }
        panic!("no report");
    }
}

fn clearing() -> ReclaimConfig {
    ReclaimConfig {
        clear: true,
        ..quick()
    }
}

const ONE: u64 = LEN as u64 + chunk::PER_ALLOCATION;

/// Blocks with a quarter or more unused are rewritten with exactly what is used, each once,
/// however the answers fall between the collector's other questions. Those of which nothing
/// is used go first. Later passes find nothing to do, and neither does a collector that has
/// lost its file.
#[test]
fn each_block_worth_clearing_is_rewritten_once() {
    for takes in [1, 7, 20, 90] {
        let mut w = World::new(&format!("collect_once_{takes}"), clearing());
        w.takes = Duration::from_millis(takes);
        for block in 1..=60 {
            w.add(block, block % 21);
        }
        // Above the line, so left alone.
        w.add(LINE, 0);
        let before = w.blocks.clone();
        w.start();
        w.run(Duration::from_secs(10));
        let asked = std::mem::take(&mut w.asked);
        let worth: Vec<u64> = (1..=60).filter(|b| b % 21 <= 15).collect();
        let mut order: Vec<u64> = asked.iter().map(|a| a.0).collect();
        assert_eq!(order[..2], [21, 42]);
        order.sort_unstable();
        assert_eq!(order, worth, "each answer takes {takes} ms");
        for (block, keep) in &asked {
            assert_eq!(*keep, before[block].used, "block {block}");
        }
        let group = w.group();
        let gone: u64 = worth.iter().map(|b| 20 - b % 21).sum();
        let left: u64 = (1..=60).filter(|b| b % 21 > 15).map(|b| 20 - b % 21).sum();
        assert_eq!((group.given_back, group.dead), (gone * ONE, left * ONE));
        assert_eq!((group.held_by, group.stopped), (None, None));

        w.stop();
        std::fs::remove_file(w.dir.path().join("group-1")).unwrap();
        w.start();
        w.run(Duration::from_secs(5));
        assert_eq!(w.take_asked(), [], "after a new count");
        let group = w.group();
        assert_eq!((group.given_back, group.dead), (0, left * ONE));
        w.stop();
    }
}

/// The pass over old versions comes once a day, and at once in two cases: the partition has
/// another retention, or its cut was moved by another sweeper. What the versions before the cut
/// used is then cleared at once. A restart does not bring the pass forward.
#[test]
fn a_pass_is_due_at_once_after_a_change() {
    let day = Duration::from_secs(24 * 3600);
    let config = ReclaimConfig {
        expire_every: day,
        check_every: day,
        sweep_every: day,
        ..clearing()
    };
    let mut w = World::new("collect_due", config);
    for block in 1..=3 {
        w.add(block, 20);
    }
    w.start();
    let quiet = |w: &mut World, rebased: usize, checks: usize| {
        for _ in 0..2 {
            w.run(Duration::from_secs(4));
            assert_eq!((w.rebased, w.checks), (rebased, checks));
        }
    };
    quiet(&mut w, 1, 1);
    assert_eq!((w.cuts.clone(), w.take_asked()), (vec![], vec![]));

    w.retention.versions = Keep::For(day);
    w.picked.cut = 5;
    w.dropped = Some(AllocId::from_local(2, 0).as_u128());
    w.blocks.get_mut(&1).unwrap().used.clear();
    quiet(&mut w, 2, 2);
    assert_eq!((w.cuts.clone(), w.take_asked()), (vec![5], vec![1]));

    w.marked.cut = 8;
    w.blocks.get_mut(&2).unwrap().used.clear();
    quiet(&mut w, 3, 3);
    assert_eq!((w.cuts.clone(), w.take_asked()), (vec![5], vec![2]));

    // Another sweeper has dropped a snapshot. The sums are made again, and there is no new
    // base, so nothing is checked.
    let span = |oldest| SnapshotSpan {
        count: 2,
        oldest,
        since: Time(1),
    };
    w.marked.snapshots = span(3);
    w.snapshots = span(4);
    w.dropped = Some(AllocId::from_local(3, 0).as_u128());
    w.blocks.get_mut(&3).unwrap().used.clear();
    quiet(&mut w, 4, 3);
    assert_eq!((w.cuts.clone(), w.take_asked()), (vec![5], vec![3]));

    w.stop();
    w.start();
    quiet(&mut w, 4, 3);
    w.stop();
}

/// The marker says how far the allocations reach that its last step dropped. It may have gone
/// further on in a step that the collector knows nothing of: before a stop, or by itself right
/// after the last one. Then all blocks are counted again, and not only those up to there.
#[test]
fn blocks_dropped_in_an_unseen_step_are_counted_again() {
    let day = Duration::from_secs(24 * 3600);
    let config = ReclaimConfig {
        expire_every: day,
        check_every: day,
        sweep_every: day,
        ..clearing()
    };
    for is_after in [false, true] {
        let name = format!("collect_unseen_{is_after}");
        let mut w = World::new(&name, config.clone());
        for block in 1..=3 {
            w.add(block, 20);
        }
        w.start();
        w.run(Duration::from_secs(4));
        assert_eq!(w.take_asked(), []);
        w.stop();
        // The step from 5 to 8 drops something of block 1. The unseen one drops block 3.
        w.dropped = Some(AllocId::from_local(1, 0).as_u128());
        w.blocks.get_mut(&1).unwrap().used.clear();
        w.blocks.get_mut(&3).unwrap().used.clear();
        w.retention.versions = Keep::For(day);
        w.picked.cut = 8;
        if is_after {
            // Its log has the line only once it has gone further on.
            w.jump = Some(Marked {
                cut: 11,
                base: 11,
                ..w.marked
            });
            w.marked.line = LINE - 1;
        } else {
            (w.marked.cut, w.marked.base) = (5, 5);
        }
        w.start();
        w.run(Duration::from_secs(4));
        let mut asked = w.take_asked();
        asked.sort_unstable();
        assert_eq!(asked, [1, 3], "unseen after the last step: {is_after}");
        assert_eq!(w.group().held_by, None);
        w.stop();
    }
}

/// With `clear` off the space is reported and nothing is asked for.
#[test]
fn nothing_is_cleared_unless_it_is_turned_on() {
    let mut w = World::new("collect_off", quick());
    w.add(1, 0);
    w.start();
    w.run(Duration::from_secs(5));
    assert_eq!(w.take_asked(), []);
    assert_eq!(w.group().dead, 20 * ONE);
    w.stop();
}

/// More blocks are refused than a pass has time for, and each refusal takes a while. The
/// others are cleared all the same, the report says what is left, and the next passes try
/// those again.
#[test]
fn blocks_that_are_refused_keep_no_other_waiting() {
    let mut w = World::new("collect_refused", clearing());
    for block in 1..=60 {
        w.add(block, 10);
    }
    w.refused = (1..=40).collect();
    // A pass lasts half a second and has 8 on their way, so it gets through some 30.
    w.takes = Duration::from_millis(150);
    w.start();
    w.run(Duration::from_secs(8));
    let asked: BTreeSet<u64> = w.take_asked().into_iter().collect();
    assert_eq!(asked, (1..=60).collect());
    let group = w.group();
    assert_eq!(group.given_back, 20 * 10 * ONE);
    let why = group.held_by.expect("some blocks are left");
    assert!(why.contains("cannot be cleared"), "{why}");
    w.refused.clear();
    w.run(Duration::from_secs(8));
    let group = w.group();
    assert_eq!((group.given_back, group.held_by), (60 * 10 * ONE, None));
    w.stop();
}

/// A long clean-up goes on without a pause, and the markers still get to look at the new
/// versions between its passes.
#[test]
fn a_long_clean_up_goes_on_between_the_looks() {
    let mut w = World::new("collect_long", clearing());
    for block in 1..=200 {
        w.add(block, 10);
    }
    // Eight at a time, so 200 blocks take 25 times this.
    w.takes = Duration::from_millis(200);
    w.start();
    w.run(Duration::from_millis(600));
    let looks = w.looks;
    w.run(Duration::from_secs(8));
    assert_eq!(w.take_asked().len(), 200);
    assert!(w.looks - looks >= 8, "{} looks", w.looks - looks);
    w.stop();
}

/// A marker that has not looked at the partition up to the group's line has lost its files.
/// What it does not name may be in use, so nothing is cleared until it is there again.
#[test]
fn nothing_is_cleared_while_a_marker_does_not_know_everything() {
    let mut w = World::new("collect_lost", clearing());
    w.add(1, 5);
    w.refused = [1].into();
    w.start();
    w.run(Duration::from_secs(2));
    assert!(!w.take_asked().is_empty());
    // The marker forgets all it knew after the group was added up.
    w.refused.clear();
    let used = std::mem::take(&mut w.blocks.get_mut(&1).unwrap().used);
    w.marked_line = LINE - 1;
    w.run(Duration::from_secs(5));
    assert_eq!(w.take_asked(), []);
    let why = w.group().held_by.expect("the group waits");
    assert!(why.contains("partition db"), "{why}");
    w.blocks.get_mut(&1).unwrap().used = used.clone();
    w.marked_line = LINE;
    w.run(Duration::from_secs(3));
    assert_eq!(w.asked, [(1, used)]);
    w.stop();
}

/// A block lacks something that a version uses. The group is stopped, says why, and stays
/// stopped after a restart.
#[test]
fn a_block_that_lacks_something_in_use_stops_the_group() {
    let mut w = World::new("collect_missing", clearing());
    w.add(1, 5);
    w.blocks.get_mut(&1).unwrap().used.insert(999);
    w.start();
    w.run(Duration::from_secs(3));
    assert_eq!(w.take_asked(), [1]);
    w.add(2, 0);
    let missing = AllocId::from_local(1, 999).as_u128();
    for _ in 0..2 {
        w.run(Duration::from_secs(4));
        assert_eq!(w.take_asked(), []);
        let why = w.group().stopped.expect("a fault");
        assert!(why.contains(&format!("{missing:032x}")), "{why}");
        w.stop();
        w.start();
    }
    w.stop();
}

/// A stopped group is started again. Its marker forgets the partition, and a check is made
/// before anything is cleared. The count of what was given back goes on.
/// While a rewrite is under way, another sweeper drops a snapshot and clears what it used. The
/// cut stays where it is. The block then lacks what this sweeper's marker still counts, and that
/// is no fault. The marker takes up the new list, and the block is cleared after that.
#[test]
fn a_snapshot_dropped_by_another_sweeper_is_no_fault() {
    let mut w = World::new("collector_snapshot_gone", clearing());
    let span = |oldest| SnapshotSpan {
        count: 2,
        oldest,
        since: Time(1),
    };
    (w.snapshots, w.marked.snapshots) = (span(3), span(3));
    w.add(1, 9);
    w.takes = Duration::from_millis(50);
    w.start();
    while w.asked.is_empty() {
        w.run(Duration::from_millis(5));
    }
    w.snapshots = span(4);
    let block = w.blocks.get_mut(&1).unwrap();
    let left: BTreeSet<u64> = block.used.iter().copied().take(3).collect();
    block.stored = left.clone();
    block.version += 1;
    w.run(Duration::from_millis(100));
    w.blocks.get_mut(&1).unwrap().used = left;
    w.run(Duration::from_secs(10));
    assert_eq!(w.group().stopped, None);
    assert_eq!(w.marked.snapshots, span(4));
    w.stop();
}

#[test]
fn a_stopped_group_is_started_again() {
    let mut w = World::new("collect_restart", clearing());
    w.add(1, 5);
    w.start();
    w.run(Duration::from_secs(3));
    assert_eq!(w.take_asked(), [1]);
    let given_back = w.group().given_back;
    assert_eq!(given_back, 15 * ONE);
    let refused = w.ask(Sweep::Restart { group: 1 }).unwrap_err();
    assert!(refused.contains("group 1 is not stopped"), "{refused}");
    let refused = w.ask(Sweep::Restart { group: 7 }).unwrap_err();
    assert!(refused.contains("group 7 is not stopped"), "{refused}");
    assert_eq!(w.forgotten, 0);

    // The version checked last is not checked again, so a collector without its file it is.
    w.stop();
    std::fs::remove_file(w.dir.path().join("group-1")).unwrap();
    w.missing = Some(99);
    w.start();
    w.run(Duration::from_secs(3));
    assert!(w.group().stopped.is_some());
    w.add(2, 0);

    // The fault is still there. The group stops again, and nothing is cleared.
    let group = w.ask(Sweep::Restart { group: 1 }).unwrap();
    assert!(group.stopped.is_some());
    w.run(Duration::from_secs(3));
    assert_eq!((w.take_asked(), w.forgotten), (vec![], 1));

    // The marker cannot forget. The group stays stopped, also after a restart.
    w.missing = None;
    w.can_forget = false;
    let failed = w.ask(Sweep::Restart { group: 1 }).unwrap_err();
    assert!(failed.contains("the disk is full"), "{failed}");
    for _ in 0..2 {
        w.run(Duration::from_secs(3));
        assert!(w.group().stopped.is_some());
        assert_eq!(w.take_asked(), []);
        w.stop();
        w.start();
    }

    w.can_forget = true;
    let checks = w.checks;
    let group = w.ask(Sweep::Restart { group: 1 }).unwrap();
    assert_eq!((group.stopped, w.checks), (None, checks + 1));
    w.run(Duration::from_secs(3));
    assert_eq!(w.take_asked(), [2]);
    for _ in 0..2 {
        let group = w.group();
        assert_eq!((group.stopped, group.given_back), (None, 20 * ONE));
        w.stop();
        w.start();
        w.run(Duration::from_secs(2));
    }
    w.stop();
}

/// What was given back before a group stopped is still in the count after its restart, and the
/// group is not stopped any more, though the sweeper ends before it has added the group up.
#[test]
fn a_restart_keeps_the_count_of_what_was_given_back() {
    let mut w = World::new("collect_count", clearing());
    w.add(1, 5);
    w.add(2, 5);
    w.blocks.get_mut(&2).unwrap().used.insert(999);
    w.takes = Duration::from_millis(20);
    w.start();
    w.run(Duration::from_secs(3));
    let group = w.group();
    assert!(group.stopped.is_some());
    assert_eq!(group.given_back, 15 * ONE);
    w.blocks.get_mut(&2).unwrap().used.remove(&999);
    w.asked.clear();
    // The look that follows cannot add the group up. The restart is kept all the same.
    w.marked_line = LINE - 1;
    let group = w.ask(Sweep::Restart { group: 1 }).unwrap();
    for group in [group, {
        w.stop();
        w.start();
        w.run(Duration::from_secs(2));
        w.group()
    }] {
        assert_eq!((group.stopped, group.given_back), (None, 15 * ONE));
        assert!(group.held_by.is_some());
    }
    assert_eq!(w.take_asked(), []);
    w.marked_line = LINE;
    w.run(Duration::from_secs(3));
    assert_eq!(w.take_asked(), [2]);
    assert_eq!(w.group().given_back, 30 * ONE);
    w.stop();
}
