//! Tests that drive a lookup service and block servers by calling their handlers,
//! choosing exactly which message arrives when: late, repeated or out of order.

use crate::block_server::BlockServer;
use crate::lookup::LookupService;
use crate::service::{Envelope, Outbox, Outgoing, Service};
use crate::test_support::{TempDir, sim_lookup_config, tiny_server_config};
use crate::wire::runs::{Piece, Run, pieces};
use crate::wire::{
    AllocId, BlockState, Message, NO_GROUP, NodeId, Time, allocation_checksum, encode_frame,
};

const CLIENT: u64 = 100;

/// Hands `message` to `service` as sent by `from` with `request_id` at `now`, and
/// returns what the service sends.
fn deliver(
    service: &mut impl Service,
    from: u64,
    request_id: u64,
    message: Message,
    now: u64,
) -> Vec<Outgoing> {
    let mut out = Outbox::new();
    let envelope = Envelope {
        from: NodeId(from),
        request_id,
        message,
    };
    service.handle(envelope, Time(now), &mut out);
    service.sync().unwrap();
    out.take()
}

/// Hands a message one service sent to another, keeping its request id.
fn pass(service: &mut impl Service, from: u64, sent: &Outgoing, now: u64) -> Vec<Outgoing> {
    deliver(service, from, sent.request_id, sent.message.clone(), now)
}

fn tick(service: &mut impl Service, now: u64) -> Vec<Outgoing> {
    let mut out = Outbox::new();
    service.tick(Time(now), &mut out);
    service.sync().unwrap();
    out.take()
}

/// The temporary file of the copy of `block_id` under way in `dir`. Its name carries
/// the copy's own request id, so it is found by the block's prefix.
fn copy_file(dir: &std::path::Path, block_id: u64) -> std::path::PathBuf {
    let prefix = format!("{block_id:016x}.");
    let files: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension().is_some_and(|e| e == "fetch")
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&prefix))
        })
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    files[0].clone()
}

fn lookup(dir: &TempDir) -> LookupService {
    LookupService::open(dir.sub("lookup"), sim_lookup_config()).unwrap()
}

fn register(l: &mut LookupService, ids: impl IntoIterator<Item = u64>, now: u64) {
    for id in ids {
        deliver(l, id, 1, Message::RegisterServer { blocks: vec![] }, now);
    }
}

fn heartbeats(l: &mut LookupService, ids: &[u64], now: u64) {
    for &id in ids {
        assert!(deliver(l, id, 1, Message::Heartbeat, now).is_empty());
    }
}

fn located(l: &mut LookupService, block: u64) -> (Vec<NodeId>, BlockState) {
    match deliver(l, CLIENT, 1, Message::Locate { block_id: block }, 0)
        .pop()
        .map(|m| m.message)
    {
        Some(Message::Located { servers, state, .. }) => (servers, state),
        other => panic!("{other:?}"),
    }
}

fn new_block(l: &mut LookupService) -> (u64, Vec<NodeId>) {
    let next = Message::NextBlock {
        full: None,
        failed: None,
        group: NO_GROUP,
    };
    for m in deliver(l, CLIENT, 1, next, 0) {
        if let Message::BlockAssigned { block_id, servers } = m.message {
            return (block_id, servers);
        }
    }
    panic!("no block assigned");
}

/// The `Fetch` requests among `out`.
fn fetches(out: &[Outgoing]) -> Vec<&Outgoing> {
    out.iter()
        .filter(|m| matches!(m.message, Message::Fetch { .. }))
        .collect()
}

fn fetch_to(out: &[Outgoing]) -> Vec<u64> {
    fetches(out).iter().map(|m| m.to.0).collect()
}

fn empty_list() -> Piece {
    pieces(&[]).remove(0)
}

/// A list of one id, so that the server listing it holds the most and builds.
fn one_id() -> Piece {
    pieces(&[Run {
        client_id: 1,
        first_seq: 0,
        count: 1,
    }])
    .remove(0)
}

const LENGTH: u64 = 48;
const CHECKSUM: u32 = 7;

fn fetched(block: u64) -> Message {
    Message::Fetched {
        block_id: block,
        length: LENGTH,
        checksum: CHECKSUM,
    }
}

/// Seals a new block on servers 1 to 3 with empty lists, as if server 1 built it.
/// Returns the block and the `Fetch` requests sent to the other two.
fn seal_by_hand(l: &mut LookupService) -> (u64, Vec<Outgoing>) {
    let (block, set) = new_block(l);
    assert_eq!(set, vec![NodeId(1), NodeId(2), NodeId(3)]);
    deliver(l, CLIENT, 1, Message::RequestSeal { block_id: block }, 0);
    let mut out = Vec::new();
    for id in [1, 2, 3] {
        // Server 1 holds the most, so it builds whatever turn the block's id gives.
        let piece = if id == 1 { one_id() } else { empty_list() };
        let frozen = Message::Frozen {
            block_id: block,
            complete: true,
            piece,
        };
        out = deliver(l, id, 1, frozen, 1);
    }
    let build = out
        .iter()
        .find(|m| matches!(m.message, Message::Build { .. }))
        .expect("a build");
    let builder = build.to.0;
    assert_eq!(builder, 1);
    let built = Message::Built {
        block_id: block,
        attempt: 1,
        length: LENGTH,
        checksum: CHECKSUM,
    };
    let out = deliver(l, builder, 1, built, 2);
    assert!(matches!(located(l, block).1, BlockState::Sealed { .. }));
    let copies: Vec<Outgoing> = fetches(&out).into_iter().cloned().collect();
    assert_eq!(copies.len(), 2, "{out:?}");
    (block, copies)
}

#[test]
fn a_server_replacing_one_lost_member_is_not_offered_for_another() {
    let dir = TempDir::new("by_hand_one_replacement_each");
    let mut l = lookup(&dir);
    register(&mut l, 1..=4, 0);
    let (block, copies) = seal_by_hand(&mut l);
    for fetch in &copies {
        pass(
            &mut l,
            fetch.to.0,
            &Outgoing {
                message: fetched(block),
                ..fetch.clone()
            },
            3,
        );
    }

    // Server 3 is last heard at 0 and server 2 at 50: 3 is lost first.
    heartbeats(&mut l, &[2], 50);
    heartbeats(&mut l, &[1, 4], 600);
    assert_eq!(fetch_to(&tick(&mut l, 1001)), vec![4], "4 replaces 3");
    // Server 2 is lost too, while 4 is still copying: 4 is not offered for it.
    let out = tick(&mut l, 1101);
    assert_eq!(fetch_to(&out), vec![4], "4 is still asked for 3 only");
    let copy = fetches(&out)[0].clone();
    pass(
        &mut l,
        4,
        &Outgoing {
            message: fetched(block),
            ..copy
        },
        1102,
    );
    assert_eq!(
        located(&mut l, block).0,
        vec![NodeId(1), NodeId(2), NodeId(4)]
    );

    // A fifth server takes the place of server 2.
    register(&mut l, [5], 1103);
    let mut now = 1200;
    let mut copied = false;
    while now <= 5000 {
        heartbeats(&mut l, &[1, 4, 5], now);
        for copy in fetches(&tick(&mut l, now)) {
            assert_eq!(copy.to, NodeId(5));
            assert!(!copied, "asked again after it copied");
            pass(
                &mut l,
                5,
                &Outgoing {
                    message: fetched(block),
                    ..copy.clone()
                },
                now,
            );
            copied = true;
        }
        now += 100;
    }
    assert!(copied);
    assert_eq!(
        located(&mut l, block).0,
        vec![NodeId(1), NodeId(5), NodeId(4)]
    );
}

#[test]
fn a_drop_overtaken_by_a_later_fetch_is_ignored() {
    let dir = TempDir::new("by_hand_drop_then_fetch");
    let mut l = lookup(&dir);
    let mut b = BlockServer::open_inline(dir.sub("server-1"), tiny_server_config(), NodeId::LOOKUP)
        .unwrap();
    register(&mut l, 1..=4, 0);
    let (block, set) = new_block(&mut l);
    assert_eq!(set, vec![NodeId(1), NodeId(2), NodeId(3)]);
    // The real server 1 holds one allocation.
    assert_eq!(
        deliver(
            &mut b,
            CLIENT,
            1,
            Message::NewBlock {
                block_id: block,
                group: NO_GROUP
            },
            0
        )[0]
        .message,
        Message::Ok
    );
    let id = AllocId {
        block_id: block,
        client_id: 1,
        seq: 0,
    };
    let write = Message::WriteTo {
        alloc_id: id.as_u128(),
        checksum: allocation_checksum(id, b"payload"),
        bytes: b"payload".to_vec(),
        group: NO_GROUP,
    };
    assert!(matches!(
        deliver(&mut b, CLIENT, 1, write, 0)[0].message,
        Message::Written { .. }
    ));

    // The seal: server 1 builds, and 2 and 3, played by hand, copy.
    let freezes = deliver(
        &mut l,
        CLIENT,
        1,
        Message::RequestSeal { block_id: block },
        0,
    );
    assert_eq!(freezes.len(), 3);
    let mut out = Vec::new();
    for freeze in freezes {
        if freeze.to == NodeId(1) {
            for frozen in pass(&mut b, 0, &freeze, 1) {
                out.extend(pass(&mut l, 1, &frozen, 1));
            }
        } else {
            let frozen = Message::Frozen {
                block_id: block,
                complete: true,
                piece: empty_list(),
            };
            out.extend(deliver(&mut l, freeze.to.0, freeze.request_id, frozen, 1));
        }
    }
    let build = out
        .iter()
        .find(|m| matches!(m.message, Message::Build { .. }))
        .expect("a build");
    assert_eq!(build.to, NodeId(1));
    let built = pass(&mut b, 0, build, 2).pop().expect("built");
    let Message::Built {
        length, checksum, ..
    } = built.message
    else {
        panic!("{built:?}");
    };
    let version = |block_id| Message::Fetched {
        block_id,
        length,
        checksum,
    };
    for copy in fetches(&pass(&mut l, 1, &built, 3)) {
        pass(
            &mut l,
            copy.to.0,
            &Outgoing {
                message: version(block),
                ..copy.clone()
            },
            4,
        );
    }
    assert_eq!(b.sealed_blocks(), vec![block]);

    // Server 1 falls silent and is replaced by server 4.
    heartbeats(&mut l, &[2, 3, 4], 600);
    let out = tick(&mut l, 1001);
    assert_eq!(fetch_to(&out), vec![4]);
    pass(
        &mut l,
        4,
        &Outgoing {
            message: version(block),
            ..fetches(&out)[0].clone()
        },
        1002,
    );
    assert_eq!(
        located(&mut l, block).0,
        vec![NodeId(4), NodeId(2), NodeId(3)]
    );

    // Server 2 is lost too, and no spare is alive to take its place.
    heartbeats(&mut l, &[3, 4], 900);
    heartbeats(&mut l, &[3, 4], 1700);
    assert_eq!(fetch_to(&tick(&mut l, 1700)), Vec::<u64>::new());

    // Server 1 comes back still holding its sealed file. Registering gets it a
    // `Drop`, and the next repair pass a `Fetch` to take server 2's place.
    let register = deliver(&mut b, 0, 1, Message::Reregister, 2000);
    let at_registration = pass(&mut l, 1, &register[0], 2000);
    let drop = at_registration
        .iter()
        .find(|m| matches!(m.message, Message::Drop { .. }))
        .expect("a drop")
        .clone();
    let out = tick(&mut l, 2001);
    let fetch = fetches(&out)
        .into_iter()
        .find(|m| m.to == NodeId(1))
        .expect("a fetch to server 1")
        .clone();

    // The two arrive in the other order. The late `Drop` is older than the `Fetch`
    // that server 1 answered, so it keeps its copy.
    let answer = pass(&mut b, 0, &fetch, 2002);
    assert_eq!(answer.len(), 1);
    assert_eq!(answer[0].message, version(block));
    pass(&mut l, 1, &answer[0], 2003);
    assert!(pass(&mut b, 0, &drop, 2004).is_empty());
    assert_eq!(b.sealed_blocks(), vec![block]);
    let read = Message::Read {
        alloc_id: id.as_u128(),
        neighbours: false,
    };
    assert!(matches!(
        deliver(&mut b, CLIENT, 1, read, 2005)[0].message,
        Message::Allocation { .. }
    ));
    assert_eq!(
        located(&mut l, block).0,
        vec![NodeId(4), NodeId(1), NodeId(3)]
    );

    // A repeat of the `Fetch` is still acted on, and a newer `Drop` deletes the copy.
    assert_eq!(pass(&mut b, 0, &fetch, 2006)[0].message, version(block));
    let newer = Outgoing {
        request_id: fetch.request_id + 1,
        ..drop.clone()
    };
    pass(&mut b, 0, &newer, 2007);
    assert!(b.sealed_blocks().is_empty());
}

#[test]
fn a_late_fetched_from_before_a_restart_is_ignored() {
    let dir = TempDir::new("by_hand_late_fetched");
    let mut l = lookup(&dir);
    register(&mut l, 1..=3, 0);
    let (block, copies) = seal_by_hand(&mut l);
    let to_2 = copies.iter().find(|m| m.to == NodeId(2)).unwrap();
    let to_3 = copies.iter().find(|m| m.to == NodeId(3)).unwrap();
    let from_2 = Outgoing {
        message: fetched(block),
        ..to_2.clone()
    };
    pass(&mut l, 2, &from_2, 3);
    pass(
        &mut l,
        3,
        &Outgoing {
            message: fetched(block),
            ..to_3.clone()
        },
        3,
    );
    assert_eq!(
        fetch_to(&tick(&mut l, 200)),
        Vec::<u64>::new(),
        "all hold it"
    );

    // Server 2 restarts without the file, and then a repeat of its old `Fetched`
    // arrives. It must not count: server 2 is asked to copy the file again.
    register(&mut l, [2], 300);
    pass(&mut l, 2, &from_2, 301);
    heartbeats(&mut l, &[1, 3], 400);
    assert_eq!(fetch_to(&tick(&mut l, 400)), vec![2]);
}

#[test]
fn a_source_without_the_file_is_reported_and_another_is_named() {
    let dir = TempDir::new("by_hand_source_missing");

    // The copying server's side: a `NotFound` for its `ReadSealed` stops the copy and
    // is reported.
    let mut b = BlockServer::open_inline(dir.sub("server-3"), tiny_server_config(), NodeId::LOOKUP)
        .unwrap();
    let fetch = Message::Fetch {
        block_id: 9,
        from: NodeId(1),
        length: LENGTH,
        checksum: CHECKSUM,
    };
    let read = deliver(&mut b, 0, 77, fetch, 0).pop().expect("a read");
    assert!(matches!(read.message, Message::ReadSealed { .. }));
    let fetch_file = copy_file(&dir.sub("server-3"), 9);
    assert!(fetch_file.exists());
    // A `NotFound` for another request is not the answer.
    assert!(deliver(&mut b, 1, read.request_id + 1, Message::NotFound, 1).is_empty());
    let report = deliver(&mut b, 1, read.request_id, Message::NotFound, 1);
    assert_eq!(
        report
            .iter()
            .map(|m| (m.to, &m.message))
            .collect::<Vec<_>>(),
        vec![(
            NodeId::LOOKUP,
            &Message::FetchFailed {
                block_id: 9,
                source: NodeId(1),
                length: LENGTH,
                checksum: CHECKSUM,
            }
        )]
    );
    assert!(!fetch_file.exists());

    // The lookup service's side: server 1 and 2 hold the block and 3 is copying from
    // 1, which turns out not to have it.
    let mut l = lookup(&dir);
    register(&mut l, 1..=3, 0);
    let (block, copies) = seal_by_hand(&mut l);
    // With equal lists, the lowest id builds.
    assert_eq!(fetch_to(&copies), vec![2, 3]);
    pass(
        &mut l,
        2,
        &Outgoing {
            message: fetched(block),
            ..copies[0].clone()
        },
        3,
    );
    let source_of = |m: &Outgoing| match m.message {
        Message::Fetch { from, .. } => from.0,
        _ => unreachable!(),
    };
    let copy = tick(&mut l, 200);
    assert_eq!(fetch_to(&copy), vec![3]);
    let first = source_of(fetches(&copy)[0]);
    assert_eq!(first, 1);
    let failed = Message::FetchFailed {
        block_id: block,
        source: NodeId(first),
        length: LENGTH,
        checksum: CHECKSUM,
    };
    deliver(&mut l, 3, 5, failed, 201);
    heartbeats(&mut l, &[1, 2, 3], 300);
    let out = tick(&mut l, 300);
    let mut to: Vec<(u64, u64)> = fetches(&out)
        .into_iter()
        .map(|m| (m.to.0, source_of(m)))
        .collect();
    to.sort();
    // Server 3 copies from server 2, and server 1 is asked to show it holds the file.
    assert_eq!(to, vec![(1, 2), (3, 2)]);
}

#[test]
fn a_lost_server_that_sends_a_heartbeat_registers_again() {
    let dir = TempDir::new("by_hand_lost_heartbeat");
    let mut l = lookup(&dir);
    register(&mut l, 1..=2, 0);
    heartbeats(&mut l, &[2], 900);
    tick(&mut l, 1001);
    heartbeats(&mut l, &[2], 1002);
    let reply = deliver(&mut l, 1, 1, Message::Heartbeat, 1003);
    assert_eq!(reply.len(), 1);
    assert_eq!(reply[0].message, Message::Reregister);
}

#[test]
fn a_list_claiming_billions_of_ids_is_never_used() {
    let dir = TempDir::new("by_hand_huge_list");
    let mut l = lookup(&dir);
    register(&mut l, 1..=3, 0);
    let (block, _) = new_block(&mut l);
    deliver(
        &mut l,
        CLIENT,
        1,
        Message::RequestSeal { block_id: block },
        0,
    );
    let huge = Message::Frozen {
        block_id: block,
        complete: true,
        piece: pieces(&[Run {
            client_id: 1,
            first_seq: 0,
            count: u32::MAX,
        }])
        .remove(0),
    };
    // It crosses the wire as a valid frame of a few dozen bytes.
    let frame = encode_frame(1, NodeId(1), &huge);
    assert!(frame.len() < 100);
    let huge = crate::wire::decode_frame(&frame).unwrap().message;
    assert!(deliver(&mut l, 1, 1, huge, 1).is_empty());
    for id in [2, 3] {
        let frozen = Message::Frozen {
            block_id: block,
            complete: true,
            piece: empty_list(),
        };
        assert!(deliver(&mut l, id, 1, frozen, 1).is_empty());
    }
    // Server 1's list never completes, so the seal decides without it once the
    // seal timeout has passed.
    heartbeats(&mut l, &[1, 2, 3], 1900);
    let out = tick(&mut l, 2100);
    let build = out
        .iter()
        .find(|m| matches!(m.message, Message::Build { .. }))
        .expect("a build");
    assert_ne!(build.to, NodeId(1));
}

#[test]
fn a_drop_stops_a_copy_under_way_and_removes_its_file() {
    let dir = TempDir::new("by_hand_drop_copy");
    let mut b =
        BlockServer::open_inline(dir.sub("server"), tiny_server_config(), NodeId::LOOKUP).unwrap();
    let fetch = Message::Fetch {
        block_id: 9,
        from: NodeId(1),
        length: LENGTH,
        checksum: CHECKSUM,
    };
    let read = deliver(&mut b, 0, 10, fetch, 0).pop().expect("a read");
    let fetch_file = copy_file(&dir.sub("server"), 9);
    assert!(fetch_file.exists());
    let out = deliver(&mut b, 0, 11, Message::Drop { block_id: 9 }, 1);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].message, Message::Dropped { block_id: 9 });
    assert!(!fetch_file.exists());
    // A piece that arrives afterwards is not written anywhere.
    let piece = Message::SealedPiece {
        block_id: 9,
        offset: 0,
        bytes: vec![0; 8],
    };
    assert!(deliver(&mut b, 1, read.request_id, piece, 2).is_empty());
    assert!(!fetch_file.exists());
}

#[test]
fn a_freeze_stops_a_copy_of_an_older_version() {
    let dir = TempDir::new("by_hand_freeze_copy");
    let mut b =
        BlockServer::open_inline(dir.sub("server"), tiny_server_config(), NodeId::LOOKUP).unwrap();
    let fetch = Message::Fetch {
        block_id: 9,
        from: NodeId(1),
        length: LENGTH,
        checksum: CHECKSUM,
    };
    let read = deliver(&mut b, 0, 10, fetch.clone(), 0)
        .pop()
        .expect("a read");
    let fetch_file = copy_file(&dir.sub("server"), 9);
    assert!(fetch_file.exists());
    // The block is being sealed again: the copy stops.
    let frozen = deliver(&mut b, 0, 11, Message::Freeze { block_id: 9 }, 1);
    assert!(matches!(frozen[0].message, Message::Frozen { .. }));
    assert!(!fetch_file.exists());
    let piece = Message::SealedPiece {
        block_id: 9,
        offset: 0,
        bytes: vec![0; 8],
    };
    assert!(deliver(&mut b, 1, read.request_id, piece, 2).is_empty());
    // A late repeat of the older `Fetch` does not start it again.
    assert!(deliver(&mut b, 0, 10, fetch, 3).is_empty());
    assert!(!fetch_file.exists());
}

fn four_ids() -> Piece {
    pieces(&[Run {
        client_id: 1,
        first_seq: 0,
        count: 4,
    }])
    .remove(0)
}

/// Three of the four ids of [`four_ids`].
fn three_ids() -> Piece {
    pieces(&[Run {
        client_id: 1,
        first_seq: 0,
        count: 3,
    }])
    .remove(0)
}

fn frozen(block_id: u64, complete: bool, piece: Piece) -> Message {
    Message::Frozen {
        block_id,
        complete,
        piece,
    }
}

fn builds_of(out: &[Outgoing], block: u64) -> Vec<Outgoing> {
    out.iter()
        .filter(|m| matches!(m.message, Message::Build { block_id, .. } if block_id == block))
        .cloned()
        .collect()
}

/// Seals a new block on servers 1 to 3, with four ids, and server 1 building it:
/// it lists all four, and the others three of them, so it holds the most.
fn seal_four_ids(l: &mut LookupService) -> u64 {
    let (block, set) = new_block(l);
    assert_eq!(set, vec![NodeId(1), NodeId(2), NodeId(3)]);
    deliver(l, CLIENT, 1, Message::RequestSeal { block_id: block }, 0);
    let mut out = Vec::new();
    for id in [1, 2, 3] {
        let piece = if id == 1 { four_ids() } else { three_ids() };
        out = deliver(l, id, 1, frozen(block, true, piece), 1);
    }
    assert_eq!(builds_of(&out, block)[0].to, NodeId(1));
    let built = Message::Built {
        block_id: block,
        attempt: 1,
        length: LENGTH,
        checksum: CHECKSUM,
    };
    deliver(l, 1, 1, built, 2);
    block
}

/// The only holder is lost before anyone copies, and a member that lost its disk
/// answers the second seal's freeze before its registration arrives. Its list is
/// empty and incomplete, so it never decides that seal, not even after the lookup
/// service restarts. A complete list does.
#[test]
fn a_second_seal_decides_only_from_a_complete_list() {
    let dir = TempDir::new("by_hand_complete_lists");
    let mut l = lookup(&dir);
    register(&mut l, 1..=3, 0);
    let block = seal_four_ids(&mut l);
    heartbeats(&mut l, &[2, 3], 900);

    // Server 3 restarts with an empty directory, and its registration is delayed.
    let mut b3 =
        BlockServer::open_inline(dir.sub("server-3"), tiny_server_config(), NodeId::LOOKUP)
            .unwrap();
    assert!(matches!(
        tick(&mut b3, 950)[0].message,
        Message::RegisterServer { ref blocks } if blocks.is_empty()
    ));

    // Server 1, the only holder, is lost: the block is sealed again.
    let mut now = 1001;
    let again = Message::Freeze { block_id: block };
    let freeze = loop {
        let out = tick(&mut l, now);
        if let Some(f) = out.iter().find(|m| m.to == NodeId(3) && m.message == again) {
            break f.clone();
        }
        now += 100;
        assert!(now < 1900);
    };
    assert_eq!(located(&mut l, block).1, BlockState::Sealing);
    let answer = pass(&mut b3, 0, &freeze, now);
    assert!(matches!(
        answer[0].message,
        Message::Frozen {
            complete: false,
            ..
        }
    ));
    for frozen in &answer {
        pass(&mut l, 3, frozen, now);
    }
    // Its registration arrives now, listing the block.
    let listing = tick(&mut b3, now + 200)
        .into_iter()
        .find(|m| matches!(m.message, Message::RegisterServer { ref blocks } if !blocks.is_empty()))
        .expect("a registration listing the block");
    for reply in pass(&mut l, 3, &listing, now + 200) {
        pass(&mut b3, 0, &reply, now + 200);
    }

    // Server 2 stays silent well past the seal timeout: nothing is built.
    let mut t = now + 200;
    while t < now + 4000 {
        t += 100;
        heartbeats(&mut l, &[3], t);
        assert!(builds_of(&tick(&mut l, t), block).is_empty());
    }
    assert_eq!(located(&mut l, block).1, BlockState::Sealing);

    // The lookup service restarts, and still waits for a complete list.
    drop(l);
    let mut l = lookup(&dir);
    register(&mut l, [2, 3], t);
    let freezes = tick(&mut l, t + 1);
    assert!(freezes.iter().any(|m| m.message == again));
    deliver(&mut l, 3, 1, frozen(block, false, empty_list()), t + 1);
    let mut u = t + 1;
    while u < t + 4000 {
        u += 100;
        heartbeats(&mut l, &[2, 3], u);
        assert!(builds_of(&tick(&mut l, u), block).is_empty());
    }

    // Server 2's complete list decides it at once, with the four ids.
    let out = deliver(&mut l, 2, 1, frozen(block, true, four_ids()), u + 1);
    let build = builds_of(&out, block);
    assert_eq!(build.len(), 1);
    assert_eq!(build[0].to, NodeId(2));
    let Message::Build { ref piece, .. } = build[0].message else {
        unreachable!()
    };
    assert_eq!(piece.runs, four_ids().runs);
}

/// A block is in the journal before any server has it, since only a client creates
/// it on the servers. Servers registering again in between, or the lookup service
/// restarting, does not stop the block being sealed again later.
#[test]
fn blocks_no_client_had_written_yet_can_be_sealed_again() {
    for mode in 0..3 {
        let dir = TempDir::new(&format!("by_hand_unwritten_{mode}"));
        let mut l = lookup(&dir);
        register(&mut l, 1..=3, 0);
        let (block, _) = new_block(&mut l);
        match mode {
            1 => register(&mut l, 1..=3, 0),
            2 => {
                drop(l);
                l = lookup(&dir);
                register(&mut l, 1..=3, 0);
            }
            _ => {}
        }
        deliver(
            &mut l,
            CLIENT,
            1,
            Message::RequestSeal { block_id: block },
            0,
        );
        let mut out = Vec::new();
        for id in [1, 2, 3] {
            // Server 1 holds the most, so it builds.
            let piece = if id == 1 { four_ids() } else { three_ids() };
            out = deliver(&mut l, id, 1, frozen(block, true, piece), 1);
        }
        assert_eq!(builds_of(&out, block)[0].to, NodeId(1));
        let built = Message::Built {
            block_id: block,
            attempt: 1,
            length: LENGTH,
            checksum: CHECKSUM,
        };
        deliver(&mut l, 1, 1, built, 2);

        // The builder is lost before anyone copies.
        let again = Message::Freeze { block_id: block };
        let mut now = 1100;
        let decided = loop {
            heartbeats(&mut l, &[2, 3], now);
            let out = tick(&mut l, now);
            if out.iter().any(|m| m.message == again) {
                for id in [2, 3] {
                    deliver(&mut l, id, 1, frozen(block, true, four_ids()), now);
                }
            }
            if !builds_of(&out, block).is_empty() {
                break true;
            }
            now += 100;
            if now > 6000 {
                break false;
            }
        };
        assert!(decided, "mode {mode}");
    }
}

/// The only holder's sealed file is cut short on disk. It answers a copier's read with
/// `NotFound` and sets the file aside, so the block is sealed again once, from the
/// others' complete lists, rather than adopting the unreadable file again and again.
#[test]
fn a_sole_holder_whose_file_is_cut_short_is_sealed_again_once() {
    let dir = TempDir::new("by_hand_cut_short");
    let mut l = lookup(&dir);
    let mut b = BlockServer::open_inline(dir.sub("server-1"), tiny_server_config(), NodeId::LOOKUP)
        .unwrap();
    register(&mut l, 1..=3, 0);
    let (block, set) = new_block(&mut l);
    assert_eq!(set, vec![NodeId(1), NodeId(2), NodeId(3)]);
    deliver(
        &mut b,
        CLIENT,
        1,
        Message::NewBlock {
            block_id: block,
            group: NO_GROUP,
        },
        0,
    );
    let id = AllocId {
        block_id: block,
        client_id: 1,
        seq: 0,
    };
    let write = Message::WriteTo {
        alloc_id: id.as_u128(),
        checksum: allocation_checksum(id, b"payload"),
        bytes: b"payload".to_vec(),
        group: NO_GROUP,
    };
    deliver(&mut b, CLIENT, 1, write, 0);
    // A second allocation, only on server 1: it holds the most, so it builds.
    let orphan = AllocId { seq: 1, ..id };
    let write = Message::WriteTo {
        alloc_id: orphan.as_u128(),
        checksum: allocation_checksum(orphan, b"orphan"),
        bytes: b"orphan".to_vec(),
        group: NO_GROUP,
    };
    deliver(&mut b, CLIENT, 1, write, 0);
    let list = pieces(&[Run {
        client_id: 1,
        first_seq: 0,
        count: 1,
    }])
    .remove(0);
    let mut out = Vec::new();
    for freeze in deliver(
        &mut l,
        CLIENT,
        1,
        Message::RequestSeal { block_id: block },
        0,
    ) {
        if freeze.to == NodeId(1) {
            for answer in pass(&mut b, 0, &freeze, 1) {
                out.extend(pass(&mut l, 1, &answer, 1));
            }
        } else {
            let answer = frozen(block, true, list.clone());
            out.extend(deliver(&mut l, freeze.to.0, freeze.request_id, answer, 1));
        }
    }
    let build = &builds_of(&out, block)[0];
    assert_eq!(build.to, NodeId(1));
    let built = pass(&mut b, 0, build, 2).pop().expect("built");
    let Message::Built {
        length, checksum, ..
    } = built.message
    else {
        panic!("{built:?}");
    };
    pass(&mut l, 1, &built, 3);

    // The sealed file is cut short on disk.
    std::fs::OpenOptions::new()
        .write(true)
        .open(b.sealed_path(block))
        .unwrap()
        .set_len(8)
        .unwrap();

    let mut reseals = 0;
    let mut now = 100;
    while now < 3000 {
        heartbeats(&mut l, &[1, 2, 3], now);
        for m in tick(&mut l, now) {
            match m.message {
                // Server 3, copying, asks server 1 for the file and reports the answer.
                Message::Fetch { from, .. } if m.to == NodeId(3) && from == NodeId(1) => {
                    let read = Message::ReadSealed {
                        block_id: block,
                        checksum,
                        offset: 0,
                        length: 200,
                    };
                    let answer = deliver(&mut b, 3, 1, read, now);
                    assert_eq!(answer[0].message, Message::NotFound);
                    let failed = Message::FetchFailed {
                        block_id: block,
                        source: NodeId(1),
                        length,
                        checksum,
                    };
                    deliver(&mut l, 3, 1, failed, now);
                }
                Message::Freeze { block_id } if block_id == block && m.to == NodeId(1) => {
                    reseals += 1;
                    for other in [2, 3] {
                        let answer = frozen(block, true, list.clone());
                        deliver(&mut l, other, m.request_id, answer, now);
                    }
                    // Server 1 no longer offers the version it cannot read.
                    let answer = pass(&mut b, 0, &m, now);
                    assert!(matches!(
                        answer[0].message,
                        Message::Frozen {
                            complete: false,
                            ..
                        }
                    ));
                    for a in &answer {
                        let out = pass(&mut l, 1, a, now);
                        for build in builds_of(&out, block) {
                            assert_ne!(build.to, NodeId(1));
                            let Message::Build { attempt, .. } = build.message else {
                                unreachable!()
                            };
                            let built = Message::Built {
                                block_id: block,
                                attempt,
                                length: 99,
                                checksum: 98,
                            };
                            deliver(&mut l, build.to.0, 1, built, now);
                        }
                    }
                }
                _ => {}
            }
        }
        now += 100;
    }
    assert_eq!(reseals, 1);
    assert!(b.sealed_blocks().is_empty());
    assert!(
        dir.sub("server-1")
            .join(format!("{block:016x}.corrupt"))
            .exists()
    );
    assert_eq!(
        located(&mut l, block).1,
        BlockState::Sealed {
            length: 99,
            checksum: 98
        }
    );
}

/// A replacement's `Fetched` from before it was told to drop its copy never makes it
/// a member, even when it arrives after it is asked to copy again.
#[test]
fn a_fetched_older_than_a_drop_is_ignored() {
    let dir = TempDir::new("by_hand_fetched_before_drop");
    let mut l = lookup(&dir);
    register(&mut l, 1..=4, 0);
    let (block, copies) = seal_by_hand(&mut l);
    for fetch in &copies {
        let answer = Outgoing {
            message: fetched(block),
            ..fetch.clone()
        };
        pass(&mut l, fetch.to.0, &answer, 3);
    }
    // Server 3 is lost, and server 4 is asked to take its place.
    heartbeats(&mut l, &[1, 2, 4], 600);
    let out = tick(&mut l, 1001);
    assert_eq!(fetch_to(&out), vec![4]);
    let first = Outgoing {
        message: fetched(block),
        ..fetches(&out)[0].clone()
    };
    // Server 3 comes back with its copy, so server 4 is told to drop what it has.
    let sealed = BlockState::Sealed {
        length: LENGTH,
        checksum: CHECKSUM,
    };
    let listing = Message::RegisterServer {
        blocks: vec![(block, sealed)],
    };
    deliver(&mut l, 3, 1, listing, 1050);
    heartbeats(&mut l, &[1, 2, 4], 1100);
    let out = tick(&mut l, 1101);
    let drop = Message::Drop { block_id: block };
    assert!(out.iter().any(|m| m.to == NodeId(4) && m.message == drop));
    assert!(fetch_to(&out).is_empty());
    // Server 4's answer arrives afterwards, and is ignored.
    assert!(pass(&mut l, 4, &first, 1102).is_empty());

    // Server 3 is lost again, and server 4 is asked again. A repeat of its old answer
    // arrives before it has copied anything.
    heartbeats(&mut l, &[1, 2, 4], 1700);
    heartbeats(&mut l, &[1, 2, 4], 2000);
    assert_eq!(fetch_to(&tick(&mut l, 2100)), vec![4]);
    assert!(pass(&mut l, 4, &first, 2101).is_empty());
    assert_eq!(
        located(&mut l, block).0,
        vec![NodeId(1), NodeId(2), NodeId(3)]
    );
    heartbeats(&mut l, &[1, 2, 4], 2200);
    assert_eq!(fetch_to(&tick(&mut l, 2200)), vec![4], "still asked");
}

/// A lost member comes back with its copy while a replacement is copying: the
/// replacement's answer gets it told to drop its copy, and the set is unchanged.
#[test]
fn a_member_that_comes_back_is_not_replaced() {
    let dir = TempDir::new("by_hand_member_back");
    let mut l = lookup(&dir);
    register(&mut l, 1..=4, 0);
    let (block, copies) = seal_by_hand(&mut l);
    for fetch in &copies {
        let answer = Outgoing {
            message: fetched(block),
            ..fetch.clone()
        };
        pass(&mut l, fetch.to.0, &answer, 3);
    }
    heartbeats(&mut l, &[1, 2, 4], 600);
    let out = tick(&mut l, 1001);
    assert_eq!(fetch_to(&out), vec![4]);
    let answer = Outgoing {
        message: fetched(block),
        ..fetches(&out)[0].clone()
    };
    let sealed = BlockState::Sealed {
        length: LENGTH,
        checksum: CHECKSUM,
    };
    let listing = Message::RegisterServer {
        blocks: vec![(block, sealed)],
    };
    deliver(&mut l, 3, 1, listing, 1050);
    // Server 4 answers before the next repair pass.
    let out = pass(&mut l, 4, &answer, 1051);
    let drop = Message::Drop { block_id: block };
    assert!(out.iter().any(|m| m.to == NodeId(4) && m.message == drop));
    assert_eq!(
        located(&mut l, block).0,
        vec![NodeId(1), NodeId(2), NodeId(3)]
    );
    heartbeats(&mut l, &[1, 2, 3, 4], 1100);
    assert!(fetch_to(&tick(&mut l, 1101)).is_empty());
}

/// The only holder is lost while a server copies its file in place of another lost
/// member, and the block is sealed again. The copy finishes afterwards: it is kept and
/// adopted, which ends the second seal, rather than dropped.
#[test]
fn a_second_seal_adopts_a_replacement_that_finishes_copying() {
    let dir = TempDir::new("by_hand_reseal_adopts");
    let mut l = lookup(&dir);
    register(&mut l, 1..=4, 0);
    let (block, _) = seal_by_hand(&mut l);
    // Server 2 is lost, and server 4 starts copying from server 1 in its place.
    heartbeats(&mut l, &[1, 3, 4], 600);
    let out = tick(&mut l, 1001);
    let to_4 = fetches(&out)
        .into_iter()
        .find(|m| m.to == NodeId(4))
        .expect("a fetch to server 4")
        .clone();
    // Server 1, the only holder, is lost too: the block is sealed again, and server
    // 4 is not told to drop its copy.
    heartbeats(&mut l, &[3, 4], 1500);
    let out = tick(&mut l, 1700);
    let drop = Message::Drop { block_id: block };
    assert!(!out.iter().any(|m| m.message == drop), "{out:?}");
    let again = Message::Freeze { block_id: block };
    assert!(out.iter().any(|m| m.to == NodeId(3) && m.message == again));
    assert_eq!(located(&mut l, block).1, BlockState::Sealing);
    // Server 3's list is incomplete, so it cannot decide the seal.
    deliver(&mut l, 3, 1, frozen(block, false, empty_list()), 1701);
    // Server 4's copy finishes: it takes server 2's place and holds the version.
    let answer = Outgoing {
        message: fetched(block),
        ..to_4
    };
    pass(&mut l, 4, &answer, 1702);
    assert_eq!(
        located(&mut l, block),
        (
            vec![NodeId(1), NodeId(4), NodeId(3)],
            BlockState::Sealed {
                length: LENGTH,
                checksum: CHECKSUM
            }
        )
    );
    // Repair goes on from server 4: server 3 copies, and server 1 is replaced.
    heartbeats(&mut l, &[3, 4], 1800);
    let out = tick(&mut l, 1800);
    assert!(fetches(&out).iter().all(|m| matches!(
        m.message,
        Message::Fetch { from, .. } if from == NodeId(4)
    )));
    assert!(fetch_to(&out).contains(&3));
}

/// A holder whose copy was thought lost registers with it during a second seal that
/// is waiting for a complete list: its copy is adopted, and the seal ends.
#[test]
fn a_holder_registering_during_a_second_seal_is_adopted() {
    let dir = TempDir::new("by_hand_adopt_at_registration");
    let mut l = lookup(&dir);
    register(&mut l, 1..=3, 0);
    let block = seal_four_ids(&mut l);
    let failed = Message::FetchFailed {
        block_id: block,
        source: NodeId(1),
        length: LENGTH,
        checksum: CHECKSUM,
    };
    deliver(&mut l, 3, 1, failed, 10);
    let again = Message::Freeze { block_id: block };
    let mut now = 10;
    loop {
        now += 100;
        heartbeats(&mut l, &[1, 2, 3], now);
        if tick(&mut l, now).iter().any(|m| m.message == again) {
            break;
        }
        assert!(now < 3000);
    }
    for id in [1, 2, 3] {
        deliver(&mut l, id, 1, frozen(block, false, empty_list()), now);
    }
    let sealed = BlockState::Sealed {
        length: LENGTH,
        checksum: CHECKSUM,
    };
    let listing = Message::RegisterServer {
        blocks: vec![(block, sealed)],
    };
    deliver(&mut l, 1, 1, listing, now + 1);
    assert_eq!(located(&mut l, block).1, sealed);
}

/// An `AlreadySealed` a server sent before it restarted without its copy does not
/// count it as a holder.
#[test]
fn a_stale_already_sealed_is_ignored() {
    let dir = TempDir::new("by_hand_stale_already_sealed");
    let mut l = lookup(&dir);
    register(&mut l, 1..=3, 0);
    let (block, copies) = seal_by_hand(&mut l);
    for fetch in &copies {
        let answer = Outgoing {
            message: fetched(block),
            ..fetch.clone()
        };
        pass(&mut l, fetch.to.0, &answer, 3);
    }
    let to_2 = copies.iter().find(|m| m.to == NodeId(2)).unwrap();
    deliver(
        &mut l,
        2,
        1,
        Message::RegisterServer { blocks: vec![] },
        300,
    );
    let stale = Message::AlreadySealed {
        block_id: block,
        length: LENGTH,
        checksum: CHECKSUM,
    };
    deliver(&mut l, 2, to_2.request_id, stale, 301);
    heartbeats(&mut l, &[1, 3], 400);
    assert_eq!(fetch_to(&tick(&mut l, 400)), vec![2]);
}

/// No server answers a first seal's freeze before its timeout. When they do, the first
/// list in does not decide alone: the seal still keeps the union of all three.
#[test]
fn a_late_first_seal_keeps_the_union() {
    let dir = TempDir::new("by_hand_late_first_seal");
    let mut l = lookup(&dir);
    register(&mut l, 1..=3, 0);
    let (block, _) = new_block(&mut l);
    deliver(
        &mut l,
        CLIENT,
        1,
        Message::RequestSeal { block_id: block },
        0,
    );
    let mut now = 0;
    while now < 2500 {
        now += 100;
        heartbeats(&mut l, &[1, 2, 3], now);
        assert!(builds_of(&tick(&mut l, now), block).is_empty());
    }
    let one = pieces(&[Run {
        client_id: 1,
        first_seq: 0,
        count: 1,
    }])
    .remove(0);
    assert!(builds_of(&deliver(&mut l, 1, 1, frozen(block, true, one), now), block).is_empty());
    assert!(
        builds_of(
            &deliver(&mut l, 2, 1, frozen(block, true, four_ids()), now),
            block
        )
        .is_empty()
    );
    let out = deliver(&mut l, 3, 1, frozen(block, true, four_ids()), now);
    let build = builds_of(&out, block);
    assert_eq!(build.len(), 1);
    let Message::Build { ref piece, .. } = build[0].message else {
        unreachable!()
    };
    assert_eq!(piece.runs, four_ids().runs);
}

/// A copy whose source never answers gives up after a few tries, removing its file,
/// rather than asking forever.
#[test]
fn a_copy_from_a_silent_source_gives_up() {
    let dir = TempDir::new("by_hand_silent_source");
    let mut b =
        BlockServer::open_inline(dir.sub("server"), tiny_server_config(), NodeId::LOOKUP).unwrap();
    let fetch = Message::Fetch {
        block_id: 9,
        from: NodeId(1),
        length: LENGTH,
        checksum: CHECKSUM,
    };
    let read = deliver(&mut b, 0, 10, fetch, 0).pop().expect("a read");
    assert!(matches!(read.message, Message::ReadSealed { .. }));
    let fetch_file = copy_file(&dir.sub("server"), 9);
    let mut reads = 1;
    let mut now = 0;
    while now < 2000 {
        now += 50;
        reads += tick(&mut b, now)
            .iter()
            .filter(|m| matches!(m.message, Message::ReadSealed { .. }))
            .count();
    }
    // The first read, and three more.
    assert_eq!(reads, 4);
    assert!(!fetch_file.exists());
}

/// Copies the version sealed before to server 4 in place of lost server 2, then loses
/// server 1, the only holder, so that the block is sealed again. Returns the block and
/// the `Fetch` requests sent before the second seal, to servers 3 and 4.
fn second_seal_with_copies_under_way(l: &mut LookupService) -> (u64, Vec<Outgoing>) {
    register(l, 1..=4, 0);
    let (block, copies) = seal_by_hand(l);
    heartbeats(l, &[1, 3, 4], 600);
    let mut under_way: Vec<Outgoing> = copies.into_iter().filter(|m| m.to == NodeId(3)).collect();
    under_way.extend(
        fetches(&tick(l, 1001))
            .into_iter()
            .filter(|m| m.to == NodeId(4))
            .cloned(),
    );
    heartbeats(l, &[3, 4], 1500);
    let again = Message::Freeze { block_id: block };
    assert!(tick(l, 1700).iter().any(|m| m.message == again));
    assert_eq!(located(l, block).1, BlockState::Sealing);
    (block, under_way)
}

/// A member whose copy finishes during the second seal is adopted.
#[test]
fn a_member_copy_finishing_during_a_second_seal_is_adopted() {
    let dir = TempDir::new("by_hand_member_copy_adopted");
    let mut l = lookup(&dir);
    let (block, under_way) = second_seal_with_copies_under_way(&mut l);
    let to_3 = under_way.iter().find(|m| m.to == NodeId(3)).unwrap();
    let answer = Outgoing {
        message: fetched(block),
        ..to_3.clone()
    };
    pass(&mut l, 3, &answer, 1701);
    assert_eq!(
        located(&mut l, block),
        (
            vec![NodeId(1), NodeId(2), NodeId(3)],
            BlockState::Sealed {
                length: LENGTH,
                checksum: CHECKSUM
            }
        )
    );
}

/// A server outside the set reporting the old version, when no member is lost, is
/// told to drop it.
#[test]
fn a_late_copy_with_no_lost_member_to_replace_is_dropped() {
    let dir = TempDir::new("by_hand_late_copy_dropped");
    let mut l = lookup(&dir);
    let (block, under_way) = second_seal_with_copies_under_way(&mut l);
    // Servers 1 and 2 come back without the block, so no member is lost.
    for id in [1, 2] {
        deliver(
            &mut l,
            id,
            1,
            Message::RegisterServer { blocks: vec![] },
            1750,
        );
    }
    let to_4 = under_way.iter().find(|m| m.to == NodeId(4)).unwrap();
    let answer = Outgoing {
        message: fetched(block),
        ..to_4.clone()
    };
    let out = pass(&mut l, 4, &answer, 1751);
    let drop = Message::Drop { block_id: block };
    assert!(out.iter().any(|m| m.to == NodeId(4) && m.message == drop));
    assert_eq!(
        located(&mut l, block),
        (vec![NodeId(1), NodeId(2), NodeId(3)], BlockState::Sealing)
    );
}

/// A replacement that registers holding the old version during the second seal is
/// adopted, whether this service still knows it was a replacement or has restarted
/// since and does not.
#[test]
fn a_replacement_registering_during_a_second_seal_is_adopted() {
    for restart in [false, true] {
        let dir = TempDir::new(&format!("by_hand_replacement_registers_{restart}"));
        let mut l = lookup(&dir);
        let (block, _) = second_seal_with_copies_under_way(&mut l);
        if restart {
            drop(l);
            l = lookup(&dir);
            register(&mut l, [3], 1701);
        }
        let sealed = BlockState::Sealed {
            length: LENGTH,
            checksum: CHECKSUM,
        };
        let listing = Message::RegisterServer {
            blocks: vec![(block, sealed)],
        };
        // After a restart, server 1 and 2 count as lost only once the service has run
        // for the heartbeat timeout.
        let now = if restart { 1701 + 1100 } else { 1702 };
        if restart {
            heartbeats(&mut l, &[3], now);
            tick(&mut l, now);
        }
        let out = deliver(&mut l, 4, 1, listing, now);
        let drop = Message::Drop { block_id: block };
        assert!(
            !out.iter().any(|m| m.message == drop),
            "restart {restart}: {out:?}"
        );
        let (set, state) = located(&mut l, block);
        assert_eq!(state, sealed, "restart {restart}");
        assert!(
            set.contains(&NodeId(4)) && set.contains(&NodeId(3)),
            "{set:?}"
        );
    }
}

/// A copy's count of unanswered resends starts again when a piece arrives, and when
/// the lookup service names another source.
#[test]
fn a_copy_counts_its_resends_afresh_after_progress_or_a_new_source() {
    let dir = TempDir::new("by_hand_copy_tries");
    let mut b =
        BlockServer::open_inline(dir.sub("server"), tiny_server_config(), NodeId::LOOKUP).unwrap();
    let fetch = |from| Message::Fetch {
        block_id: 9,
        from: NodeId(from),
        length: 1000,
        checksum: CHECKSUM,
    };
    let reads_to = |out: &[Outgoing], to: u64| {
        out.iter()
            .filter(|m| m.to == NodeId(to) && matches!(m.message, Message::ReadSealed { .. }))
            .cloned()
            .collect::<Vec<_>>()
    };
    let first = reads_to(&deliver(&mut b, 0, 10, fetch(1), 0), 1);
    assert_eq!(first.len(), 1);
    let fetch_file = copy_file(&dir.sub("server"), 9);
    // Two resends go unanswered, then a piece arrives.
    let mut last = first[0].clone();
    for now in [100, 200] {
        last = reads_to(&tick(&mut b, now), 1).pop().expect("a resend");
    }
    let piece = Message::SealedPiece {
        block_id: 9,
        offset: 0,
        bytes: vec![0; 200],
    };
    assert_eq!(
        reads_to(&deliver(&mut b, 1, last.request_id, piece, 250), 1).len(),
        1
    );
    // Three more resends are allowed before it gives up.
    for now in [350, 450] {
        assert_eq!(reads_to(&tick(&mut b, now), 1).len(), 1, "at {now}");
    }
    // The lookup service names another source: the count starts again.
    assert_eq!(reads_to(&deliver(&mut b, 0, 11, fetch(2), 500), 2).len(), 1);
    for now in [600, 700, 800] {
        assert_eq!(reads_to(&tick(&mut b, now), 2).len(), 1, "at {now}");
    }
    assert!(fetch_file.exists());
    assert!(reads_to(&tick(&mut b, 900), 2).is_empty());
    assert!(!fetch_file.exists());
}

/// Builds spread over the servers when every server holds the same ids: a seal goes to
/// a server with the fewest builds under way, and then by the block's turn round its
/// set. Three seals under way at once go to three servers, and so do seals answered
/// one after another.
#[test]
fn builds_spread_over_the_servers() {
    let dir = TempDir::new("by_hand_spread_builds");
    let mut l = lookup(&dir);
    register(&mut l, 1..=3, 0);
    let seal = |l: &mut LookupService| {
        let (block, set) = new_block(l);
        assert_eq!(set.len(), 3);
        deliver(l, CLIENT, 1, Message::RequestSeal { block_id: block }, 0);
        let mut out = Vec::new();
        for id in [1, 2, 3] {
            out = deliver(l, id, 1, frozen(block, true, four_ids()), 1);
        }
        (block, builds_of(&out, block)[0].to)
    };
    let under_way: std::collections::BTreeSet<NodeId> = (0..3).map(|_| seal(&mut l).1).collect();
    assert_eq!(under_way.len(), 3, "{under_way:?}");

    let dir = TempDir::new("by_hand_spread_builds_in_turn");
    let mut l = lookup(&dir);
    register(&mut l, 1..=3, 0);
    let mut in_turn = std::collections::BTreeSet::new();
    for _ in 0..6 {
        let (block, builder) = seal(&mut l);
        in_turn.insert(builder);
        let built = Message::Built {
            block_id: block,
            attempt: 1,
            length: LENGTH,
            checksum: CHECKSUM,
        };
        deliver(&mut l, builder.0, 1, built, 2);
    }
    assert_eq!(in_turn.len(), 3, "{in_turn:?}");
}
