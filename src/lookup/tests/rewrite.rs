//! Which blocks may be rewritten or deleted, which server does it and when, and answers
//! that come late or not at all.

use super::support::{
    CLIENT, call, config, register_partition_servers, register_servers, send_with_id, state,
};
use crate::lookup::*;
use crate::service::Outgoing;
use crate::test_support::TempDir;
use crate::wire::runs::{Run, pieces};
use crate::wire::{RewriteEnd, TreeCaps};

const SERVERS: [u64; 3] = [1, 2, 3];
const OLD: (u64, u32) = (1000, 7);
const NEW: (u64, u32) = (400, 8);

/// Lines pass a block as soon as it is closed. A server reads 1000 bytes of the files it
/// rewrites a second.
fn opened(dir: &Path) -> LookupService {
    let config = LookupConfig {
        open_pool_size: 1,
        groups: 2,
        heartbeat_timeout: Duration::from_secs(60),
        seal_timeout: Duration::from_secs(5),
        unfinished_for: Some(Duration::ZERO),
        line_every: Duration::from_millis(1),
        rewrite_rate: 1000,
        ..config()
    };
    LookupService::open(dir, config).unwrap()
}

fn service(dir: &Path) -> LookupService {
    let mut s = opened(dir);
    register_servers(&mut s, SERVERS, 0);
    s
}

fn tick(s: &mut LookupService, now: u64) -> Vec<Outgoing> {
    let mut out = Outbox::new();
    s.tick(Time(now), &mut out);
    s.sync().unwrap();
    out.take()
}

/// Makes a block of `group`, sealed as [`OLD`] on all three servers.
fn sealed_block(s: &mut LookupService, group: u32) -> u64 {
    let next = Message::NextBlock {
        group,
        full: None,
        failed: None,
    };
    let Some(Message::BlockAssigned { block_id, .. }) = call(s, next, 0) else {
        panic!("no block");
    };
    s.start_seal(block_id, Time(0), &mut Outbox::new()).unwrap();
    for id in SERVERS {
        let message = Message::AlreadySealed {
            block_id,
            length: OLD.0,
            checksum: OLD.1,
        };
        send_with_id(s, NodeId(id), u64::MAX, message, 0);
    }
    assert!(s.blocks[&block_id].holders.len() == 3);
    block_id
}

/// The same, with the line of group 1 above it.
fn old_block(s: &mut LookupService) -> u64 {
    let block_id = sealed_block(s, 1);
    tick(s, 10);
    tick(s, 20);
    assert!(s.lines.of(1) > block_id);
    block_id
}

fn some_ids() -> Vec<Run> {
    (1..=4)
        .map(|n| Run {
            client_id: n,
            first_seq: 0,
            count: 2,
        })
        .collect()
}

/// Sends the whole request from `from`, and returns what that made the service send.
fn ask_from(
    s: &mut LookupService,
    (from, request): (NodeId, u64),
    block_id: u64,
    version: (u64, u32),
    keep: &[Run],
    now: u64,
) -> Vec<Outgoing> {
    let mut out = Vec::new();
    for keep in pieces(keep) {
        let message = Message::Rewrite {
            block_id,
            length: version.0,
            checksum: version.1,
            keep,
        };
        out.extend(send_with_id(s, from, request, message, now));
    }
    out
}

fn ask(s: &mut LookupService, block_id: u64, keep: &[Run], now: u64) -> Vec<Outgoing> {
    ask_from(s, (CLIENT, 3), block_id, OLD, keep, now)
}

/// The answers to those who asked: to whom, under which request, and what.
fn ends(out: &[Outgoing]) -> Vec<(NodeId, u64, RewriteEnd)> {
    out.iter()
        .filter_map(|m| match m.message {
            Message::RewriteEnded { end, .. } => Some((m.to, m.request_id, end)),
            _ => None,
        })
        .collect()
}

fn refused(out: &[Outgoing]) -> bool {
    ends(out) == [(CLIENT, 3, RewriteEnd::Refused)]
}

/// The server told to rewrite, and the stamp, if `out` tells one. All pieces go to one
/// server under one stamp.
fn writer(out: &[Outgoing]) -> Option<(NodeId, u64)> {
    let mut to: Vec<(NodeId, u64)> = (out.iter())
        .filter(|m| matches!(m.message, Message::Rewrite { .. }))
        .map(|m| (m.to, m.request_id))
        .collect();
    to.dedup();
    assert!(to.len() <= 1, "{to:?}");
    to.pop()
}

/// The server's answer to the request `stamp`: it now has the file [`NEW`], or another end.
fn answer(
    s: &mut LookupService,
    (server, stamp): (NodeId, u64),
    block_id: u64,
    end: RewriteEnd,
    now: u64,
) -> Vec<Outgoing> {
    let message = Message::RewriteEnded {
        block_id,
        length: OLD.0,
        checksum: OLD.1,
        end,
    };
    send_with_id(s, server, stamp, message, now)
}

fn sealed(version: (u64, u32)) -> RewriteEnd {
    RewriteEnd::Sealed {
        length: version.0,
        checksum: version.1,
    }
}

fn state_of(version: (u64, u32)) -> BlockState {
    BlockState::Sealed {
        length: version.0,
        checksum: version.1,
    }
}

/// The servers told to delete `block_id`, each with the stamp.
fn drops(out: &[Outgoing], block_id: u64) -> Vec<(NodeId, u64)> {
    out.iter()
        .filter(|m| m.message == Message::Drop { block_id })
        .map(|m| (m.to, m.request_id))
        .collect()
}

fn held_as(
    s: &mut LookupService,
    server: NodeId,
    block_id: u64,
    state: BlockState,
    now: u64,
) -> Vec<Outgoing> {
    let blocks = vec![(block_id, state)];
    send_with_id(s, server, 1, Message::RegisterServer { blocks }, now)
}

#[test]
fn one_server_writes_the_new_file_and_the_others_copy_it() {
    let dir = TempDir::new("rewrite_one_writer");
    let mut s = service(dir.path());
    let block = old_block(&mut s);
    // Nothing happens before the whole list has come.
    let first = Message::Rewrite {
        block_id: block,
        length: OLD.0,
        checksum: OLD.1,
        keep: pieces(&some_ids()).remove(0),
    };
    assert!(send_with_id(&mut s, CLIENT, 3, first, 30).is_empty());
    let to = writer(&ask(&mut s, block, &some_ids(), 30)).expect("a writer");
    // Repeats of the request change nothing, and a second asker is answered too.
    assert!(ask(&mut s, block, &some_ids(), 31).is_empty());
    let other = (NodeId(101), 9);
    assert!(ask_from(&mut s, other, block, OLD, &some_ids()[..1], 32).is_empty());
    // An unanswered request is sent again to the same server.
    let again = writer(&tick(&mut s, 1040)).expect("sent again");
    assert_eq!(again.0, to.0);
    assert!(again.1 > to.1);

    let out = answer(&mut s, again, block, sealed(NEW), 1050);
    let both = [(CLIENT, 3, sealed(NEW)), (NodeId(101), 9, sealed(NEW))];
    assert_eq!(ends(&out), both);
    assert_eq!(state(&mut s, block), state_of(NEW));
    assert_eq!(s.blocks[&block].holders, BTreeSet::from([to.0]));
    let mut fetching: Vec<u64> = (out.iter())
        .filter(|m| matches!(m.message, Message::Fetch { from, length: 400, .. } if from == to.0))
        .map(|m| m.to.0)
        .collect();
    fetching.push(to.0.0);
    fetching.sort();
    assert_eq!(fetching, SERVERS);
    // The old version is nothing to rewrite any more.
    assert!(refused(&ask(&mut s, block, &[], 1060)));
    drop(s);
    let s = opened(dir.path());
    assert_eq!(s.block_state(block), Some(state_of(NEW)));
}

/// The line of the block's group must be in a committed entry of every partition of the
/// group. Until then a partition could still take a commit that wrote to the block.
#[test]
fn every_partition_of_the_group_must_have_the_line() {
    let dir = TempDir::new("rewrite_partitions");
    let mut s = service(dir.path());
    let members = [NodeId(501), NodeId(502), NodeId(503)];
    register_partition_servers(&mut s, &members, 0);
    for name in ["a", "b", "c"] {
        let message = Message::CreatePartition {
            name: name.to_string(),
            kind: "head-only".to_string(),
            caps: TreeCaps::DEFAULT,
        };
        call(&mut s, message, 0);
    }
    // Of two groups, the first and the third partition are in the first.
    let ids: Vec<u64> = s.partitions.of_group(1).collect();
    assert_eq!(ids.len(), 2);
    let block = old_block(&mut s);
    let line = s.lines.of(1);
    let moved = |s: &mut LookupService, partition_id: u64, line: u64| {
        let message = Message::LineMoved {
            partition_id,
            line,
            cut: 0,
        };
        send_with_id(s, members[0], 1, message, 25);
    };
    assert!(refused(&ask(&mut s, block, &[], 30)));
    moved(&mut s, ids[0], line);
    assert!(refused(&ask(&mut s, block, &[], 30)));
    // A line that is not above the block does not count.
    moved(&mut s, ids[1], block);
    assert!(refused(&ask(&mut s, block, &some_ids(), 30)));
    moved(&mut s, ids[1], line);
    let out = ask(&mut s, block, &[], 30);
    assert_eq!(ends(&out), [(CLIENT, 3, RewriteEnd::Freed)]);
}

#[test]
fn blocks_that_may_be_in_use_are_refused() {
    let dir = TempDir::new("rewrite_refuses");
    let mut s = service(dir.path());
    let of_none = sealed_block(&mut s, NO_GROUP);
    let block = old_block(&mut s);
    // Above the line, which waits for the next pick.
    s.lines = Lines::default();
    assert!(refused(&ask(&mut s, block, &[], 30)));
    let s = &mut service(dir.path());
    assert!(refused(&ask(s, of_none, &[], 30)));
    assert!(refused(&ask(s, 0, &[], 30)));
    let never = s.next_block_id;
    assert!(refused(&ask(s, never, &[], 30)));
    // One being sealed again, which has no version while that lasts.
    s.record(Record::SealStarted { block_id: block }).unwrap();
    assert!(refused(&ask(s, block, &[], 30)));
}

/// With a member lost, or without the file, the others would not all be there to fall
/// back on. A rewrite does not start then, but a deletion does.
#[test]
fn a_rewrite_starts_only_while_every_server_of_the_set_has_the_file() {
    let dir = TempDir::new("rewrite_whole_set");
    let mut s = service(dir.path());
    let block = old_block(&mut s);
    held_as(&mut s, NodeId(2), block, BlockState::Open, 30);
    assert!(refused(&ask(&mut s, block, &some_ids(), 40)));
    held_as(&mut s, NodeId(2), block, state_of(OLD), 50);
    assert!(writer(&ask(&mut s, block, &some_ids(), 60)).is_some());

    let dir = TempDir::new("rewrite_whole_set_lost");
    let mut s = service(dir.path());
    let block = old_block(&mut s);
    for id in [1, 3] {
        send_with_id(&mut s, NodeId(id), 1, Message::Heartbeat, 30_000);
    }
    assert!(refused(&ask(&mut s, block, &some_ids(), 60_500)));
    let out = ask(&mut s, block, &[], 60_500);
    assert_eq!(ends(&out), [(CLIENT, 3, RewriteEnd::Freed)]);
}

/// A server has one rewrite at a time. After one of 1000 bytes, at 1000 bytes a second,
/// the next one waits a second from the start of the first.
#[test]
fn a_server_rewrites_one_block_at_a_time_at_the_rate_it_is_given() {
    let dir = TempDir::new("rewrite_pace");
    let mut s = service(dir.path());
    let blocks: Vec<u64> = (0..5).map(|_| sealed_block(&mut s, 1)).collect();
    tick(&mut s, 10);
    tick(&mut s, 20);
    let started: Vec<Option<(NodeId, u64)>> = (blocks.iter())
        .map(|&block| writer(&ask(&mut s, block, &some_ids(), 100)))
        .collect();
    let busy: BTreeSet<NodeId> = started.iter().flatten().map(|w| w.0).collect();
    assert_eq!(busy.len(), 3, "{started:?}");
    assert_eq!(started[3..], [None, None]);

    // One is done at once. Its server still waits out the second.
    let first = started[0].unwrap();
    answer(&mut s, first, blocks[0], sealed(NEW), 200);
    let starts = |out: &[Outgoing], block: u64| {
        let of_block: Vec<Outgoing> = (out.iter())
            .filter(|m| matches!(m.message, Message::Rewrite { block_id, .. } if block_id == block))
            .cloned()
            .collect();
        writer(&of_block)
    };
    assert_eq!(starts(&tick(&mut s, 1099), blocks[3]), None);
    let out = tick(&mut s, 1100);
    let next = starts(&out, blocks[3]).expect("its turn");
    assert_eq!(next.0, first.0);
    // The second is over for the other two as well, but they are still at work. So the last
    // block waits for as long as they are.
    assert_eq!(starts(&out, blocks[4]), None);
    assert_eq!(starts(&tick(&mut s, 2099), blocks[4]), None);
    answer(
        &mut s,
        started[1].unwrap(),
        blocks[1],
        RewriteEnd::Missing { id: 5 },
        2100,
    );
    let last = starts(&tick(&mut s, 2100), blocks[4]).expect("its turn");
    assert_eq!(last.0, started[1].unwrap().0);
}

/// A server that fails, or stays silent for `seal_timeout`, is passed over for another. An
/// allocation that is not in the file is missing from every copy, so no other is asked.
#[test]
fn another_server_is_asked_unless_the_request_is_at_fault() {
    let dir = TempDir::new("rewrite_next_server");
    let mut s = service(dir.path());
    let block = old_block(&mut s);
    let first = writer(&ask(&mut s, block, &some_ids(), 100)).unwrap();
    let second = writer(&answer(&mut s, first, block, RewriteEnd::Failed, 200)).unwrap();
    assert_ne!(first.0, second.0);
    // A repeat of the first server's answer says nothing about the second.
    assert!(answer(&mut s, first, block, RewriteEnd::Failed, 210).is_empty());
    assert_eq!(writer(&tick(&mut s, 5100)).unwrap().0, second.0);
    let third = writer(&tick(&mut s, 5200)).unwrap();
    assert!(third.0 != first.0 && third.0 != second.0);
    let out = answer(&mut s, third, block, RewriteEnd::Failed, 5300);
    assert_eq!(ends(&out), [(CLIENT, 3, RewriteEnd::Failed)]);
    assert_eq!(state(&mut s, block), state_of(OLD));

    let writes = writer(&ask(&mut s, block, &some_ids(), 9000)).unwrap();
    let missing = RewriteEnd::Missing { id: 5 };
    let out = answer(&mut s, writes, block, missing, 9100);
    assert_eq!(ends(&out), [(CLIENT, 3, missing)]);
}

/// The first server is given up as silent, and answers after all. Its file is as good as
/// the one of the server asked after it.
#[test]
fn a_late_answer_counts_while_the_block_is_unchanged() {
    let dir = TempDir::new("rewrite_late");
    let mut s = service(dir.path());
    let block = old_block(&mut s);
    let first = writer(&ask(&mut s, block, &some_ids(), 100)).unwrap();
    let second = writer(&tick(&mut s, 5100)).unwrap();
    assert_ne!(first.0, second.0);
    let out = answer(&mut s, first, block, sealed(NEW), 5200);
    assert_eq!(ends(&out), [(CLIENT, 3, sealed(NEW))]);
    assert_eq!(s.blocks[&block].holders, BTreeSet::from([first.0]));
    // The second made the same file.
    assert!(ends(&answer(&mut s, second, block, sealed(NEW), 5300)).is_empty());
    assert_eq!(
        s.blocks[&block].holders,
        BTreeSet::from([first.0, second.0])
    );
    assert_eq!(state(&mut s, block), state_of(NEW));
}

/// The block was sealed again meanwhile, from another server's old file. The late answer
/// shows only that its server has another file than the one on record.
#[test]
fn an_answer_after_the_block_was_sealed_again_changes_no_version() {
    let dir = TempDir::new("rewrite_resealed");
    let mut s = service(dir.path());
    let block = old_block(&mut s);
    let first = writer(&ask(&mut s, block, &some_ids(), 100)).unwrap();
    s.record(Record::SealStarted { block_id: block }).unwrap();
    assert!(refused(&tick(&mut s, 110)));
    s.record(Record::Sealed {
        block_id: block,
        length: OLD.0,
        checksum: OLD.1,
    })
    .unwrap();
    let other = NodeId(1 + first.0.0 % 3);
    s.record(Record::CopyHeld {
        block_id: block,
        server: other,
    })
    .unwrap();
    answer(&mut s, first, block, sealed(NEW), 120);
    assert_eq!(state(&mut s, block), state_of(OLD));
    assert_eq!(s.blocks[&block].holders, BTreeSet::from([other]));
    assert!(s.needs_repair.contains(&block));
}

/// A block is rewritten twice, and the first answer comes a second time after that. It says
/// that its server has a file that is not on record, and the server is asked to copy the one
/// that is. The version stays.
#[test]
fn a_repeated_answer_about_an_older_version_changes_no_version() {
    let dir = TempDir::new("rewrite_twice");
    let mut s = service(dir.path());
    let block = old_block(&mut s);
    let first = writer(&ask(&mut s, block, &some_ids(), 100)).unwrap();
    answer(&mut s, first, block, sealed(NEW), 200);
    let newest = (300, 9);
    s.record_sealed(
        block,
        newest.0,
        newest.1,
        first.0,
        Time(300),
        &mut Outbox::new(),
    );
    assert!(s.blocks[&block].holders.contains(&first.0));
    answer(&mut s, first, block, sealed(NEW), 400);
    assert_eq!(state(&mut s, block), state_of(newest));
    assert!(!s.blocks[&block].holders.contains(&first.0));
    assert!(s.needs_repair.contains(&block));
}

/// The service restarts after a server put the new file in place and before it heard so.
/// The answer is to a request of the run before, and is ignored. The server registers with
/// the new file, and copies the one on record.
#[test]
fn an_answer_to_the_run_before_is_ignored_and_the_registration_corrects_the_record() {
    let dir = TempDir::new("rewrite_restarted");
    let mut s = service(dir.path());
    let block = old_block(&mut s);
    let first = writer(&ask(&mut s, block, &some_ids(), 100)).unwrap();
    drop(s);
    let mut s = opened(dir.path());
    tick(&mut s, 200);
    assert!(answer(&mut s, first, block, sealed(NEW), 210).is_empty());
    assert_eq!(state(&mut s, block), state_of(OLD));
    held_as(&mut s, first.0, block, state_of(NEW), 220);
    assert!(!s.blocks[&block].holders.contains(&first.0));
    for id in SERVERS.into_iter().filter(|&id| NodeId(id) != first.0) {
        held_as(&mut s, NodeId(id), block, state_of(OLD), 230);
    }
    let out = tick(&mut s, 1300);
    let fetch = |m: &Outgoing| {
        m.to == first.0 && matches!(m.message, Message::Fetch { length, .. } if length == OLD.0)
    };
    assert!(out.iter().any(fetch), "{out:?}");
}

/// A deletion is sent to a server until it says that it has deleted the block, and to one
/// that registers with the block. A block the service never knew is left alone.
#[test]
fn a_freed_block_is_dropped_until_every_server_says_it_is_gone() {
    let dir = TempDir::new("rewrite_drops");
    let mut s = service(dir.path());
    let block = old_block(&mut s);
    let first = drops(&ask(&mut s, block, &[], 100), block);
    assert_eq!(first.len(), 3);
    assert!(s.blocks.is_empty() || !s.blocks.contains_key(&block));
    let dropped = |s: &mut LookupService, (server, stamp): (NodeId, u64), now: u64| {
        let message = Message::Dropped { block_id: block };
        send_with_id(s, server, stamp, message, now);
    };
    dropped(&mut s, first[0], 110);
    let second = drops(&tick(&mut s, 1200), block);
    assert_eq!(second.len(), 2);
    // An answer to an older request does not count, since the next one is under way.
    dropped(&mut s, first[1], 1210);
    assert_eq!(drops(&tick(&mut s, 2300), block).len(), 2);
    let third = drops(&tick(&mut s, 3400), block);
    dropped(&mut s, third[0], 3410);
    dropped(&mut s, third[1], 3410);
    assert!(drops(&tick(&mut s, 4500), block).is_empty());
    assert!(s.dropped_stamp.is_empty());

    drop(s);
    let mut s = opened(dir.path());
    tick(&mut s, 5000);
    let blocks = vec![(block, state_of(OLD)), (1 << 40, state_of(OLD))];
    let out = send_with_id(
        &mut s,
        NodeId(2),
        1,
        Message::RegisterServer { blocks },
        5010,
    );
    assert_eq!(drops(&out, block).len(), 1);
    assert!(drops(&out, 1 << 40).is_empty());
    assert_eq!(
        drops(&tick(&mut s, 6100), block).len(),
        1,
        "not confirmed yet"
    );
}

/// The rest of a list never comes. What there is of it is forgotten, so that it is not
/// kept for good.
#[test]
fn a_list_that_never_becomes_whole_is_forgotten() {
    let dir = TempDir::new("rewrite_cut_short");
    let mut s = service(dir.path());
    let block = old_block(&mut s);
    let message = Message::Rewrite {
        block_id: block,
        length: OLD.0,
        checksum: OLD.1,
        keep: pieces(&some_ids()).remove(0),
    };
    send_with_id(&mut s, CLIENT, 3, message, 100);
    assert!(format!("{:?}", s.rewrites).contains("Job"));
    tick(&mut s, 5099);
    assert!(format!("{:?}", s.rewrites).contains("Job"));
    tick(&mut s, 5100);
    assert!(!format!("{:?}", s.rewrites).contains("Job"));
}
