//! The line of a group: which blocks hold it back, and how it reaches the primaries.

use super::support::{call, call_from, config, register_partition_servers, register_servers};
use crate::lookup::*;
use crate::service::Outgoing;
use crate::test_support::TempDir;
use crate::wire::TreeCaps;
use crate::wire::runs::pieces;

const SERVERS: [u64; 3] = [1, 2, 3];
pub(super) const MEMBERS: [NodeId; 3] = [NodeId(501), NodeId(502), NodeId(503)];

/// Blocks are sealed at 10 s old, work is unfinished for 100 s, and a line is picked every
/// 5 s. No server is ever lost.
pub(super) fn lined(dir: &Path) -> LookupService {
    let mut s = reopened(dir);
    register_servers(&mut s, SERVERS, 0);
    register_partition_servers(&mut s, &MEMBERS, 0);
    s
}

/// The same service, to which no server has spoken yet.
pub(super) fn reopened(dir: &Path) -> LookupService {
    let config = LookupConfig {
        open_pool_size: 1,
        groups: 2,
        heartbeat_timeout: Duration::from_secs(1 << 20),
        max_open_age: Duration::from_secs(10),
        unfinished_for: Some(Duration::from_secs(100)),
        line_every: Duration::from_secs(5),
        ..config()
    };
    LookupService::open(dir, config).unwrap()
}

pub(super) fn tick(s: &mut LookupService, seconds: u64) -> Vec<Outgoing> {
    let mut out = Outbox::new();
    s.tick(Time(seconds * 1000), &mut out);
    s.sync().unwrap();
    out.take()
}

fn next(s: &mut LookupService, group: u32, seconds: u64) -> u64 {
    let message = Message::NextBlock {
        group,
        full: None,
        failed: None,
    };
    match call(s, message, seconds * 1000) {
        Some(Message::BlockAssigned { block_id, .. }) => block_id,
        other => panic!("unexpected reply {other:?}"),
    }
}

/// One server says it has frozen the block. The others stay silent.
fn frozen(s: &mut LookupService, block_id: u64, seconds: u64) {
    let message = Message::Frozen {
        block_id,
        complete: true,
        piece: pieces(&[]).remove(0),
    };
    let server = s.blocks[&block_id].servers[0];
    assert_eq!(call_from(s, server, message, seconds * 1000), None);
}

/// Starts the block's seal by its age, and has a server freeze it.
fn frozen_after_seal(s: &mut LookupService, block_id: u64, seconds: u64) {
    tick(s, seconds);
    assert_eq!(s.blocks[&block_id].state, BlockState::Sealing);
    frozen(s, block_id, seconds);
}

/// Creates a partition whose first member becomes its primary. Returns its id and group.
pub(super) fn partition(s: &mut LookupService, name: &str, seconds: u64) -> (u64, u32) {
    let now = seconds * 1000;
    let message = Message::CreatePartition {
        name: name.to_string(),
        kind: "head-only".to_string(),
        caps: TreeCaps::DEFAULT,
    };
    let Some(Message::PartitionCreated { partition_id }) = call(s, message, now) else {
        panic!("not created");
    };
    for member in MEMBERS {
        let stamp = s.partitions.election_stamp(partition_id).unwrap();
        let mut out = Outbox::new();
        let promised = Envelope {
            from: member,
            request_id: stamp,
            message: Message::Promised {
                partition_id,
                epoch: 1,
                promise: 1,
                fresh: true,
                last_epoch: 0,
                length: 0,
            },
        };
        s.handle(promised, Time(now), &mut out);
        s.sync().unwrap();
        if out
            .take()
            .iter()
            .any(|m| matches!(m.message, Message::Appoint { .. }))
        {
            break;
        }
    }
    let name = name.to_string();
    match call(s, Message::LocatePartition { name }, now) {
        Some(Message::PartitionLocated { group, primary, .. }) => {
            assert!(primary.is_some());
            (partition_id, group)
        }
        other => panic!("unexpected reply {other:?}"),
    }
}

/// The `MoveLine` messages in `out`: partition and line.
pub(super) fn moves(out: &[Outgoing]) -> Vec<(u64, u64)> {
    (out.iter())
        .filter_map(|m| match m.message {
            Message::MoveLine {
                partition_id, line, ..
            } => Some((partition_id, line)),
            _ => None,
        })
        .collect()
}

/// A block's seal starts once it has been open for `max_open_age`, by the journaled time of
/// its creation. The time the service was stopped counts.
#[test]
fn a_block_open_too_long_is_sealed_also_across_a_restart() {
    let dir = TempDir::new("line_age");
    let mut s = lined(dir.path());
    let a = next(&mut s, 1, 1);
    tick(&mut s, 10);
    assert_eq!(s.blocks[&a].state, BlockState::Open);
    drop(s);
    let mut s = lined(dir.path());
    assert_eq!(s.blocks[&a].state, BlockState::Open);
    tick(&mut s, 11);
    assert_eq!(s.blocks[&a].state, BlockState::Sealing);
    assert_ne!(next(&mut s, 1, 11), a);
}

/// A block created before the clock was set back is sealed at once. Its age is unknown.
#[test]
fn a_block_from_the_future_is_sealed() {
    let dir = TempDir::new("line_future");
    let mut s = lined(dir.path());
    let a = next(&mut s, 1, 1_000_000);
    tick(&mut s, 5);
    assert_eq!(s.blocks[&a].state, BlockState::Sealing);
}

/// The line stays at a block until the block has been frozen for `unfinished_for`. The start
/// of its seal is not enough, because the block takes writes until a server freezes it. Each
/// group has a line of its own, and the line outlives a restart.
#[test]
fn the_line_waits_for_the_freeze_and_not_for_the_seal_to_start() {
    let dir = TempDir::new("line_freeze");
    let mut s = lined(dir.path());
    let a = next(&mut s, 1, 0);
    let b = next(&mut s, 2, 0);
    tick(&mut s, 10);
    assert_eq!(s.blocks[&a].state, BlockState::Sealing);
    // No server answers the freeze of `a` for a long time.
    frozen(&mut s, b, 11);
    tick(&mut s, 400);
    assert_eq!((s.lines.of(1), s.lines.of(2)), (0, b + 1));

    frozen(&mut s, a, 401);
    // A second answer does not start the wait again.
    frozen(&mut s, a, 450);
    tick(&mut s, 500);
    assert_eq!(s.lines.of(1), 0);
    drop(s);
    let mut s = lined(dir.path());
    assert_eq!((s.lines.of(1), s.lines.of(2)), (0, b + 1));
    tick(&mut s, 505);
    // All blocks of the group are finished, so the line is above the highest one.
    assert_eq!(s.lines.of(1), a + 1);
    // An open block holds the line. The line does not move up to it, as it would pass no
    // other block of the group on the way.
    let c = next(&mut s, 1, 506);
    tick(&mut s, 511);
    assert!(c > a + 1);
    assert_eq!(s.lines.of(1), a + 1);
    frozen_after_seal(&mut s, c, 520);
    let d = next(&mut s, 1, 521);
    tick(&mut s, 620);
    assert_eq!(s.lines.of(1), d);
}

/// The time between two picks counts from the last line that moved, across a restart. Before
/// the first one it counts from the oldest block.
#[test]
fn a_restart_does_not_bring_the_next_pick_forward() {
    let dir = TempDir::new("line_every");
    let mut s = lined(dir.path());
    let a = next(&mut s, 1, 0);
    frozen_after_seal(&mut s, a, 10);
    let b = next(&mut s, 1, 11);
    frozen_after_seal(&mut s, b, 21);
    let c = next(&mut s, 1, 22);
    tick(&mut s, 120);
    assert_eq!(s.lines.of(1), b);
    drop(s);
    // `b` is finished at 121 s, and the next pick is due at 125 s.
    let mut s = lined(dir.path());
    tick(&mut s, 124);
    assert_eq!(s.lines.of(1), b);
    tick(&mut s, 125);
    assert_eq!(s.lines.of(1), c);

    let dir = TempDir::new("line_first");
    let mut s = lined(dir.path());
    let a = next(&mut s, 1, 1000);
    drop(s);
    let mut s = lined(dir.path());
    tick(&mut s, 1002);
    assert_eq!(s.lines.next_due(), Some(Time(1_005_000)));
    assert_eq!(s.blocks[&a].state, BlockState::Open);
}

/// A line goes to the primary of each partition of the group, again every retry interval
/// until the primary says that its log holds it. A partition made later starts with it.
#[test]
fn a_line_is_sent_until_the_primary_has_it() {
    let dir = TempDir::new("line_sent");
    let mut s = lined(dir.path());
    let (one, group) = partition(&mut s, "one", 0);
    let (two, other) = partition(&mut s, "two", 0);
    assert_eq!((group, other), (1, 2));
    let first = next(&mut s, 1, 0);
    let second = next(&mut s, 2, 0);
    frozen_after_seal(&mut s, first, 10);
    frozen(&mut s, second, 12);
    let a = first + 1;
    assert_eq!(moves(&tick(&mut s, 110)), [(one, a)]);
    assert_eq!(moves(&tick(&mut s, 110)), []);
    assert_eq!(moves(&tick(&mut s, 111)), [(one, a)]);
    let moved = |partition_id, line| Message::LineMoved {
        partition_id,
        line,
        cut: 0,
    };
    assert_eq!(
        call_from(&mut s, MEMBERS[0], moved(one, a - 1), 111_500),
        None
    );
    assert_eq!(moves(&tick(&mut s, 112)), [(one, a)]);
    assert_eq!(call_from(&mut s, MEMBERS[0], moved(one, a), 112_500), None);
    assert_eq!(moves(&tick(&mut s, 113)), []);

    assert_eq!(moves(&tick(&mut s, 115)), [(two, second + 1)]);
    let (three, group) = partition(&mut s, "three", 116);
    let line = s.lines.of(group);
    let held = s.partitions.summaries();
    let held = held.iter().find(|p| p.partition_id == three).unwrap();
    assert_eq!((held.meta.line, line > 0), (line, true));

    // After a restart the service does not know what the logs hold, and asks again.
    drop(s);
    let mut s = reopened(dir.path());
    assert_eq!(moves(&tick(&mut s, 117)).len(), 3);
}

/// A group that nobody writes to gets no new line, however often one could be picked. Each line
/// would add an entry to the log of every partition of the group.
#[test]
fn a_group_nobody_writes_to_gets_no_more_lines() {
    let dir = TempDir::new("line_quiet");
    let mut s = lined(dir.path());
    let (one, _) = partition(&mut s, "one", 0);
    let a = next(&mut s, 1, 0);
    // An open block holds the next line back, and does not bring a new one either.
    let _ = next(&mut s, 2, 0);
    frozen_after_seal(&mut s, a, 10);
    assert_eq!(moves(&tick(&mut s, 110)), [(one, a + 1)]);
    let moved = Message::LineMoved {
        partition_id: one,
        line: a + 1,
        cut: 0,
    };
    assert_eq!(call_from(&mut s, MEMBERS[0], moved, 111_000), None);
    let journal = dir.path().join("lookup.journal");
    let length = || std::fs::metadata(&journal).unwrap().len();
    let before = length();
    // The primary is taken for lost after 12 days, as it says nothing more.
    for hour in 1..=10 * 24 {
        assert_eq!(moves(&tick(&mut s, hour * 3600)), []);
    }
    assert_eq!((s.lines.of(1), length()), (a + 1, before));
}

/// With no `unfinished_for`, no line is picked.
#[test]
fn no_line_moves_when_unfinished_for_is_none() {
    let dir = TempDir::new("line_none");
    let mut s = LookupService::open(
        dir.path(),
        LookupConfig {
            unfinished_for: None,
            ..config()
        },
    )
    .unwrap();
    register_servers(&mut s, SERVERS, 0);
    next(&mut s, 1, 0);
    for seconds in [0, 5000, 10_000_000] {
        tick(&mut s, seconds);
    }
    assert_eq!(s.lines.of(1), 0);
}
