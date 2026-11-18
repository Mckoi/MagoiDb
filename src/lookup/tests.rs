//! Tests of the lookup service, driven by calling its handler directly.

use super::*;
use crate::test_support::TempDir;

const CLIENT: NodeId = NodeId(100);

fn config() -> LookupConfig {
    LookupConfig {
        heartbeat_timeout: Duration::from_millis(1000),
        sync_journal: false,
        ..LookupConfig::default()
    }
}

fn service(dir: &Path) -> LookupService {
    LookupService::open(dir, config()).unwrap()
}

/// Sends `message` from `from` at `now` and returns the reply, if any.
fn call_from(s: &mut LookupService, from: NodeId, message: Message, now: u64) -> Option<Message> {
    let mut out = Outbox::new();
    let envelope = Envelope {
        from,
        request_id: 3,
        message,
    };
    s.handle(envelope, Time(now), &mut out);
    s.sync().unwrap();
    // Only the reply: a call may also send seal requests to block servers.
    let mut replies: Vec<_> = out.take().into_iter().filter(|m| m.to == from).collect();
    assert!(replies.len() <= 1, "{replies:?}");
    replies.pop().map(|m| {
        assert_eq!((m.to, m.request_id), (from, 3));
        m.message
    })
}

fn call(s: &mut LookupService, message: Message, now: u64) -> Option<Message> {
    call_from(s, CLIENT, message, now)
}

fn register_servers(s: &mut LookupService, ids: impl IntoIterator<Item = u64>, now: u64) {
    for id in ids {
        let reply = call_from(
            s,
            NodeId(id),
            Message::RegisterServer { blocks: Vec::new() },
            now,
        );
        assert!(matches!(reply, Some(Message::ServerRegistered { .. })));
    }
}

fn client_id(s: &mut LookupService) -> u32 {
    match call(s, Message::RegisterClient, 0) {
        Some(Message::ClientRegistered { client_id }) => client_id,
        other => panic!("unexpected reply {other:?}"),
    }
}

fn next_block(
    s: &mut LookupService,
    full: Option<u64>,
    failed: Option<u64>,
    now: u64,
) -> (u64, Vec<NodeId>) {
    match call(s, Message::NextBlock { full, failed }, now) {
        Some(Message::BlockAssigned { block_id, servers }) => (block_id, servers),
        other => panic!("unexpected reply {other:?}"),
    }
}

fn state(s: &mut LookupService, block_id: u64) -> BlockState {
    match call(s, Message::Locate { block_id }, 0) {
        Some(Message::Located { state, .. }) => state,
        other => panic!("unexpected reply {other:?}"),
    }
}

#[test]
fn client_ids_are_never_reused_across_restarts() {
    let dir = TempDir::new("client_ids");
    let mut seen = Vec::new();
    for _ in 0..3 {
        let mut s = service(dir.path());
        for _ in 0..(CLIENT_ID_BATCH + 5) {
            seen.push(client_id(&mut s));
        }
    }
    let mut sorted = seen.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), seen.len());
    assert!(seen.windows(2).all(|w| w[0] < w[1]));
}

#[test]
fn no_block_without_enough_live_servers() {
    let dir = TempDir::new("no_servers");
    let mut s = service(dir.path());
    assert_eq!(
        call(
            &mut s,
            Message::NextBlock {
                full: None,
                failed: None
            },
            0
        ),
        Some(Message::NoServers)
    );
    register_servers(&mut s, [1, 2], 0);
    assert_eq!(
        call(
            &mut s,
            Message::NextBlock {
                full: None,
                failed: None
            },
            0
        ),
        Some(Message::NoServers)
    );
    register_servers(&mut s, [3], 0);
    let (_, servers) = next_block(&mut s, None, None, 0);
    let mut sorted = servers.clone();
    sorted.sort();
    assert_eq!(sorted, vec![NodeId(1), NodeId(2), NodeId(3)]);
}

#[test]
fn the_pool_is_handed_out_in_turn() {
    let dir = TempDir::new("pool_turns");
    let mut s = service(dir.path());
    register_servers(&mut s, [1, 2, 3], 0);
    let handed: Vec<u64> = (0..6)
        .map(|_| next_block(&mut s, None, None, 0).0)
        .collect();
    assert_eq!(handed, vec![1, 2, 1, 2, 1, 2]);
    assert_eq!(s.pool(), &[1, 2]);
    assert_eq!(state(&mut s, 1), BlockState::Open);
}

#[test]
fn a_full_block_leaves_the_pool_to_be_sealed() {
    let dir = TempDir::new("pool_full");
    let mut s = service(dir.path());
    register_servers(&mut s, [1, 2, 3], 0);
    assert_eq!(next_block(&mut s, None, None, 0).0, 1);
    let (block, _) = next_block(&mut s, Some(1), None, 0);
    assert_eq!(s.pool(), &[2, 3]);
    assert!(block == 2 || block == 3);
    assert_eq!(state(&mut s, 1), BlockState::Sealing);

    // A repeated report changes nothing.
    next_block(&mut s, Some(1), None, 0);
    assert_eq!(s.pool(), &[2, 3]);
    // Nor does a report of a block outside the pool.
    next_block(&mut s, Some(99), None, 0);
    assert_eq!(s.pool(), &[2, 3]);
}

#[test]
fn a_failed_block_is_passed_over_when_there_is_another() {
    let dir = TempDir::new("pool_failed");
    let mut s = service(dir.path());
    register_servers(&mut s, [1, 2, 3], 0);
    for _ in 0..5 {
        assert_eq!(next_block(&mut s, None, Some(1), 0).0, 2);
        assert_eq!(next_block(&mut s, None, Some(2), 0).0, 1);
    }
    // A failed block stays open: only `full` seals.
    assert_eq!(s.pool(), &[1, 2]);

    let dir = TempDir::new("pool_failed_alone");
    let mut s = LookupService::open(
        dir.path(),
        LookupConfig {
            open_pool_size: 1,
            ..config()
        },
    )
    .unwrap();
    register_servers(&mut s, [1, 2, 3], 0);
    assert_eq!(next_block(&mut s, None, Some(1), 0).0, 1);
}

#[test]
fn placement_rotates_over_the_live_servers() {
    let dir = TempDir::new("placement");
    let mut s = service(dir.path());
    register_servers(&mut s, [1, 2, 3, 4], 0);
    let mut full = None;
    for _ in 0..4 {
        full = Some(next_block(&mut s, full, None, 0).0);
    }
    let sets: Vec<Vec<NodeId>> = (1..=4).map(|b| s.blocks[&b].servers.clone()).collect();
    // Every server holds three of the four blocks.
    for id in 1..=4 {
        let count = sets.iter().filter(|set| set.contains(&NodeId(id))).count();
        assert_eq!(count, 3, "{sets:?}");
    }
    for set in &sets {
        let mut sorted = set.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), 3);
    }
}

#[test]
fn silent_servers_get_no_new_blocks() {
    let dir = TempDir::new("silent");
    let mut s = service(dir.path());
    register_servers(&mut s, [1, 2, 3, 4], 0);
    // Server 4 falls silent; the others keep sending heartbeats.
    for now in [500, 1000, 1500] {
        for id in 1..=3 {
            assert_eq!(call_from(&mut s, NodeId(id), Message::Heartbeat, now), None);
        }
    }
    assert_eq!(
        s.live_servers(Time(1500)),
        vec![NodeId(1), NodeId(2), NodeId(3)]
    );
    let mut full = None;
    for _ in 0..4 {
        let (block, servers) = next_block(&mut s, full, None, 1500);
        if block > 2 {
            assert!(!servers.contains(&NodeId(4)), "block {block}: {servers:?}");
        }
        full = Some(block);
    }

    // With too few live servers, an empty pool cannot be refilled.
    let dir = TempDir::new("silent_all");
    let mut s = LookupService::open(
        dir.path(),
        LookupConfig {
            open_pool_size: 1,
            ..config()
        },
    )
    .unwrap();
    register_servers(&mut s, [1, 2, 3], 0);
    let (block, _) = next_block(&mut s, None, None, 0);
    assert_eq!(
        call(
            &mut s,
            Message::NextBlock {
                full: Some(block),
                failed: None
            },
            5000
        ),
        Some(Message::NoServers)
    );
}

#[test]
fn an_unknown_server_is_asked_to_register() {
    let dir = TempDir::new("reregister");
    let mut s = service(dir.path());
    assert_eq!(
        call_from(&mut s, NodeId(7), Message::Heartbeat, 0),
        Some(Message::Reregister)
    );
    assert!(s.live_servers(Time(0)).is_empty());
    register_servers(&mut s, [7], 0);
    assert_eq!(call_from(&mut s, NodeId(7), Message::Heartbeat, 10), None);
    assert_eq!(s.live_servers(Time(10)), vec![NodeId(7)]);
}

#[test]
fn locate_answers_for_known_blocks_only() {
    let dir = TempDir::new("locate");
    let mut s = service(dir.path());
    assert_eq!(
        call(&mut s, Message::Locate { block_id: 1 }, 0),
        Some(Message::NotFound)
    );
    register_servers(&mut s, [1, 2, 3], 0);
    let (block, servers) = next_block(&mut s, None, None, 0);
    assert_eq!(
        call(&mut s, Message::Locate { block_id: block }, 0),
        Some(Message::Located {
            block_id: block,
            servers,
            state: BlockState::Open
        })
    );
}

#[test]
fn a_restarted_service_replays_its_journal() {
    let dir = TempDir::new("restart");
    let (servers_of, sealing, last_client) = {
        let mut s = service(dir.path());
        register_servers(&mut s, [1, 2, 3, 4], 0);
        let mut servers_of = BTreeMap::new();
        let mut full = None;
        for _ in 0..5 {
            let (block, servers) = next_block(&mut s, full, None, 0);
            servers_of.insert(block, servers);
            full = Some(block);
        }
        servers_of.extend(s.pool().iter().map(|&b| (b, s.blocks[&b].servers.clone())));
        let sealing: Vec<u64> = s
            .blocks
            .iter()
            .filter(|(_, b)| b.state == BlockState::Sealing)
            .map(|(&id, _)| id)
            .collect();
        (servers_of, sealing, client_id(&mut s))
    };

    let mut s = service(dir.path());
    assert!(client_id(&mut s) > last_client);
    for (&block, servers) in &servers_of {
        let want_state = if sealing.contains(&block) {
            BlockState::Sealing
        } else {
            BlockState::Open
        };
        assert_eq!(
            call(&mut s, Message::Locate { block_id: block }, 0),
            Some(Message::Located {
                block_id: block,
                servers: servers.clone(),
                state: want_state
            })
        );
    }
    let open: Vec<u64> = servers_of
        .keys()
        .copied()
        .filter(|b| !sealing.contains(b))
        .collect();
    assert_eq!(s.pool(), open.as_slice());

    // Servers register again before new blocks are placed, and block ids carry on.
    assert_eq!(s.live_servers(Time(0)), vec![]);
    register_servers(&mut s, [1, 2, 3], 0);
    let (block, _) = next_block(&mut s, Some(open[0]), None, 0);
    let newest = *servers_of.keys().max().unwrap();
    assert!(block == open[1] || block == newest + 1);
    assert!(s.pool().contains(&(newest + 1)));
}

#[test]
fn bad_configs_are_rejected() {
    for config in [
        LookupConfig {
            replication: 0,
            ..config()
        },
        LookupConfig {
            open_pool_size: 0,
            ..config()
        },
    ] {
        let dir = TempDir::new("bad_lookup");
        let err = LookupService::open(dir.path(), config).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}

#[test]
fn seal_and_repair_records_replay() {
    let dir = TempDir::new("replay_repair");
    let (replaced, resealed, before) = {
        let mut s = service(dir.path());
        register_servers(&mut s, [1, 2, 3, 4], 0);
        let (replaced, set) = next_block(&mut s, None, None, 0);
        let (resealed, _) = next_block(&mut s, None, None, 0);
        assert_ne!(replaced, resealed);
        let sealed = |block_id| Record::Sealed {
            block_id,
            length: 10,
            checksum: 1,
        };
        for record in [
            Record::SealStarted { block_id: replaced },
            sealed(replaced),
            Record::CopyHeld {
                block_id: replaced,
                server: set[0],
            },
            Record::CopyHeld {
                block_id: replaced,
                server: set[1],
            },
            Record::CopyLost {
                block_id: replaced,
                server: set[1],
            },
            Record::ServerReplaced {
                block_id: replaced,
                old: set[2],
                new: NodeId(4),
            },
            Record::SealStarted { block_id: resealed },
            sealed(resealed),
            Record::CopyHeld {
                block_id: resealed,
                server: NodeId(2),
            },
            // No live server held it: sealed again.
            Record::SealStarted { block_id: resealed },
        ] {
            s.record(record).unwrap();
        }
        let block = &s.blocks[&replaced];
        assert_eq!(block.servers, vec![set[0], set[1], NodeId(4)]);
        assert_eq!(block.holders, BTreeSet::from([set[0], NodeId(4)]));
        assert_eq!(block.previous, None);
        let block = &s.blocks[&resealed];
        assert_eq!(block.state, BlockState::Sealing);
        assert!(block.holders.is_empty());
        // Sealed again, so only a complete list decides, and a late copy of the
        // version sealed before is adopted.
        assert_eq!(block.previous, Some((10, 1)));
        (replaced, resealed, s.blocks.clone())
    };

    let s = service(dir.path());
    assert_eq!(s.blocks, before);
    assert_eq!(s.blocks[&resealed].previous, Some((10, 1)));
    // The member that lost its copy is repaired, and the block sealed again carries
    // on from the freeze.
    assert!(s.needs_repair.contains(&replaced));
    assert!(s.seals.contains_key(&resealed));
    assert!(!s.pool().contains(&replaced) && !s.pool().contains(&resealed));
}

#[test]
fn a_registration_names_the_blocks_that_already_exist() {
    let dir = TempDir::new("existing_below");
    let register = |s: &mut LookupService, id| {
        call_from(
            s,
            NodeId(id),
            Message::RegisterServer { blocks: Vec::new() },
            0,
        )
    };
    let mut s = service(dir.path());
    assert_eq!(
        register(&mut s, 1),
        Some(Message::ServerRegistered { existing_below: 1 })
    );
    register_servers(&mut s, [2, 3], 0);
    next_block(&mut s, None, None, 0);
    let newest = *s.pool().iter().max().unwrap();
    let after = Some(Message::ServerRegistered {
        existing_below: newest + 1,
    });
    assert_eq!(register(&mut s, 4), after);
    // After a restart as well.
    drop(s);
    let mut s = service(dir.path());
    assert_eq!(register(&mut s, 1), after);
}

// Partitions.

use crate::service::Outgoing;
use crate::wire::{HeldPartition, TreeCaps};

const P1: NodeId = NodeId(501);
const P2: NodeId = NodeId(502);
const P3: NodeId = NodeId(503);
const P4: NodeId = NodeId(504);

/// A service that sends its requests again every 100 ms.
fn partition_service(dir: &Path) -> LookupService {
    let config = LookupConfig {
        retry_interval: Duration::from_millis(100),
        ..config()
    };
    LookupService::open(dir, config).unwrap()
}

fn caps() -> TreeCaps {
    TreeCaps {
        max_leaf_size: 8,
        max_branch_entries: 4,
        max_root_entries: 4,
    }
}

/// Sends `message` from `from` at `now` and returns everything the service sends.
fn send_all(s: &mut LookupService, from: NodeId, message: Message, now: u64) -> Vec<Outgoing> {
    send_with_id(s, from, 3, message, now)
}

fn send_with_id(
    s: &mut LookupService,
    from: NodeId,
    request_id: u64,
    message: Message,
    now: u64,
) -> Vec<Outgoing> {
    let mut out = Outbox::new();
    s.handle(
        Envelope {
            from,
            request_id,
            message,
        },
        Time(now),
        &mut out,
    );
    s.sync().unwrap();
    out.take()
}

fn tick(s: &mut LookupService, now: u64) -> Vec<Outgoing> {
    let mut out = Outbox::new();
    s.tick(Time(now), &mut out);
    s.sync().unwrap();
    out.take()
}

fn register_partition_servers(s: &mut LookupService, ids: &[NodeId], now: u64) {
    for &id in ids {
        let message = Message::RegisterPartitionServer {
            partitions: Vec::new(),
        };
        let out = send_all(s, id, message, now);
        assert_eq!(out[0].message, Message::PartitionServerRegistered);
    }
}

fn create(s: &mut LookupService, name: &str, kind: &str, now: u64) -> (Message, Vec<Outgoing>) {
    let message = Message::CreatePartition {
        name: name.to_string(),
        kind: kind.to_string(),
        caps: caps(),
    };
    let out = send_all(s, CLIENT, message, now);
    let reply = out
        .iter()
        .find(|m| m.to == CLIENT)
        .expect("a reply")
        .message
        .clone();
    (reply, out.into_iter().filter(|m| m.to != CLIENT).collect())
}

/// The `Promise` messages in `out`: member and epoch.
fn promises(out: &[Outgoing]) -> Vec<(NodeId, u64)> {
    out.iter()
        .filter_map(|m| match m.message {
            Message::Promise { epoch, .. } => Some((m.to, epoch)),
            _ => None,
        })
        .collect()
}

/// The `Appoint` messages in `out`: member, epoch and primary.
fn appoints(out: &[Outgoing]) -> Vec<(NodeId, u64, NodeId)> {
    out.iter()
        .filter_map(|m| match m.message {
            Message::Appoint { epoch, primary, .. } => Some((m.to, epoch, primary)),
            _ => None,
        })
        .collect()
}

/// A member's answer to partition 1's current `Promise`: a promise this election made.
fn promised(
    s: &mut LookupService,
    from: NodeId,
    epoch: u64,
    last: (u64, u64),
    now: u64,
) -> Vec<Outgoing> {
    answer_promise(s, from, (epoch, epoch, true), last, now)
}

/// A member's answer to partition 1's current `Promise`: the epoch asked, the member's
/// promise and whether the request got its vote.
fn answer_promise(
    s: &mut LookupService,
    from: NodeId,
    (epoch, promise, fresh): (u64, u64, bool),
    last: (u64, u64),
    now: u64,
) -> Vec<Outgoing> {
    let stamp = s.partitions.election_stamp(1).expect("an election");
    let message = Message::Promised {
        partition_id: 1,
        epoch,
        promise,
        fresh,
        last_epoch: last.0,
        length: last.1,
    };
    send_with_id(s, from, stamp, message, now)
}

fn located_primary(s: &mut LookupService, name: &str) -> (u64, Option<NodeId>) {
    let message = Message::LocatePartition {
        name: name.to_string(),
    };
    match call(s, message, 0) {
        Some(Message::PartitionLocated { epoch, primary, .. }) => (epoch, primary),
        other => panic!("unexpected reply {other:?}"),
    }
}

fn register_holding(
    s: &mut LookupService,
    from: NodeId,
    held: HeldPartition,
    now: u64,
) -> Vec<Outgoing> {
    let message = Message::RegisterPartitionServer {
        partitions: vec![held],
    };
    send_all(s, from, message, now)
}

#[test]
fn partitions_are_created_on_live_partition_servers_in_rotation() {
    let dir = TempDir::new("partition_create");
    let mut s = partition_service(dir.path());
    register_partition_servers(&mut s, &[P1, P2], 0);
    assert_eq!(create(&mut s, "a", "records", 0).0, Message::NoServers);
    register_partition_servers(&mut s, &[P3, P4], 0);
    // Partition servers are not block servers: they get no blocks.
    let next = Message::NextBlock {
        full: None,
        failed: None,
    };
    assert_eq!(call(&mut s, next, 0), Some(Message::NoServers));

    let (reply, out) = create(&mut s, "a", "records", 0);
    assert_eq!(reply, Message::PartitionCreated { partition_id: 1 });
    assert_eq!(promises(&out), [(P1, 1), (P2, 1), (P3, 1)]);
    let (reply, out) = create(&mut s, "b", "head-only", 0);
    assert_eq!(reply, Message::PartitionCreated { partition_id: 2 });
    assert_eq!(promises(&out), [(P2, 1), (P3, 1), (P4, 1)]);

    // Repeatable with the same type and caps, refused with others.
    let (reply, out) = create(&mut s, "a", "records", 0);
    assert_eq!(reply, Message::PartitionCreated { partition_id: 1 });
    assert!(out.is_empty());
    assert_eq!(create(&mut s, "a", "other", 0).0, Message::PartitionExists);
    let other_caps = Message::CreatePartition {
        name: "a".to_string(),
        kind: "records".to_string(),
        caps: TreeCaps {
            max_leaf_size: 16,
            ..caps()
        },
    };
    assert_eq!(call(&mut s, other_caps, 0), Some(Message::PartitionExists));

    let locate = Message::LocatePartition {
        name: "b".to_string(),
    };
    assert_eq!(
        call(&mut s, locate, 0),
        Some(Message::PartitionLocated {
            partition_id: 2,
            kind: "head-only".to_string(),
            caps: caps(),
            epoch: 1,
            primary: None,
            members: vec![P2, P3, P4],
        })
    );
    let missing = Message::LocatePartition {
        name: "c".to_string(),
    };
    assert_eq!(call(&mut s, missing, 0), Some(Message::NotFound));
}

#[test]
fn the_most_advanced_log_is_appointed_once_the_members_answer() {
    let dir = TempDir::new("partition_appoint");
    let mut s = partition_service(dir.path());
    register_partition_servers(&mut s, &[P1, P2, P3], 0);
    create(&mut s, "a", "records", 0);
    assert!(promised(&mut s, P1, 1, (0, 0), 10).is_empty());
    assert!(promised(&mut s, P3, 1, (0, 0), 10).is_empty());
    assert_eq!(located_primary(&mut s, "a"), (1, None));
    // A tie: the lowest address.
    let out = promised(&mut s, P2, 1, (0, 0), 10);
    assert_eq!(appoints(&out), [(P1, 1, P1), (P2, 1, P1), (P3, 1, P1)]);
    assert_eq!(located_primary(&mut s, "a"), (1, Some(P1)));

    // Unanswered appointments are sent again, every retry interval.
    let ack = |s: &mut LookupService, from| {
        let message = Message::Appointed {
            partition_id: 1,
            epoch: 1,
        };
        send_all(s, from, message, 20)
    };
    ack(&mut s, P1);
    ack(&mut s, P3);
    assert!(appoints(&tick(&mut s, 50)).is_empty());
    assert_eq!(appoints(&tick(&mut s, 120)), [(P2, 1, P1)]);
    ack(&mut s, P2);
    assert!(appoints(&tick(&mut s, 300)).is_empty());

    // P1 goes silent: a new epoch, and the log whose last entry has the latest epoch
    // wins over a longer one.
    for member in [P2, P3] {
        assert!(send_all(&mut s, member, Message::Heartbeat, 900).is_empty());
    }
    assert!(promises(&tick(&mut s, 900)).is_empty());
    assert_eq!(promises(&tick(&mut s, 1001)), [(P1, 2), (P2, 2), (P3, 2)]);
    assert_eq!(located_primary(&mut s, "a"), (2, None));
    promised(&mut s, P3, 2, (1, 9), 1010);
    // A majority, but a retry interval has not passed since the epoch started.
    assert!(appoints(&promised(&mut s, P2, 2, (2, 1), 1010)).is_empty());
    // Silent members are sent their promise again, and then a majority is enough.
    let out = tick(&mut s, 1101);
    assert_eq!(promises(&out), [(P1, 2)]);
    assert_eq!(appoints(&out), [(P1, 2, P2), (P2, 2, P2), (P3, 2, P2)]);
}

#[test]
fn a_restarted_primary_starts_an_epoch_and_a_tie_keeps_it() {
    let dir = TempDir::new("partition_tie");
    let mut s = partition_service(dir.path());
    register_partition_servers(&mut s, &[P1, P2, P3], 0);
    create(&mut s, "a", "records", 0);
    for member in [P2, P3, P1] {
        promised(&mut s, member, 1, (0, 0), 0);
    }
    assert_eq!(located_primary(&mut s, "a"), (1, Some(P1)));
    let held = |primary| HeldPartition {
        partition_id: 1,
        promise: 1,
        last_epoch: 1,
        length: 1,
        primary,
    };
    // A replica that registers is sent the current appointment.
    let out = register_holding(&mut s, P2, held(false), 5);
    assert_eq!(appoints(&out), [(P2, 1, P1)]);
    assert!(promises(&out).is_empty());
    // The primary registers without being primary: it restarted.
    let out = register_holding(&mut s, P1, held(false), 5);
    assert_eq!(promises(&out), [(P1, 2), (P2, 2), (P3, 2)]);
    // Every log alike: the previous primary is kept, though not the lowest address
    // asking last.
    promised(&mut s, P3, 2, (1, 1), 6);
    promised(&mut s, P1, 2, (1, 1), 6);
    let out = promised(&mut s, P2, 2, (1, 1), 6);
    assert_eq!(appoints(&out)[0], (P1, 2, P1));
}

#[test]
fn a_reported_promise_above_the_journal_starts_a_later_epoch() {
    let dir = TempDir::new("partition_promise");
    let mut s = partition_service(dir.path());
    register_partition_servers(&mut s, &[P1, P2, P3], 0);
    create(&mut s, "a", "records", 0);
    let out = answer_promise(&mut s, P2, (1, 7, false), (7, 3), 1);
    assert_eq!(promises(&out), [(P1, 8), (P2, 8), (P3, 8)]);
}

/// A member that voted in the epoch before this election asked may have voted in an
/// election the journal lost: the epoch starts again above it.
#[test]
fn a_member_that_voted_in_the_epoch_already_starts_a_later_one() {
    let dir = TempDir::new("partition_voted");
    let mut s = partition_service(dir.path());
    register_partition_servers(&mut s, &[P1, P2, P3], 0);
    create(&mut s, "a", "records", 0);
    promised(&mut s, P1, 1, (0, 0), 1);
    let out = answer_promise(&mut s, P2, (1, 1, false), (0, 0), 1);
    assert_eq!(promises(&out), [(P1, 2), (P2, 2), (P3, 2)]);
    assert_eq!(located_primary(&mut s, "a"), (2, None));
}

/// A repeat of a vote already counted changes nothing, and an answer to another
/// election's request, or another run's, is not counted.
#[test]
fn only_this_elections_votes_count_and_each_once() {
    let dir = TempDir::new("partition_votes");
    let mut s = partition_service(dir.path());
    register_partition_servers(&mut s, &[P1, P2, P3], 0);
    create(&mut s, "a", "records", 0);
    let stamp = s.partitions.election_stamp(1).unwrap();
    promised(&mut s, P1, 1, (0, 0), 1);
    // P1 answers a resent `Promise`: no longer its vote, but already counted.
    let out = answer_promise(&mut s, P1, (1, 1, false), (0, 0), 1);
    assert!(out.is_empty(), "{out:?}");
    // P2 and P3 vote, in answers to another request.
    for from in [P2, P3] {
        let message = Message::Promised {
            partition_id: 1,
            epoch: 1,
            promise: 1,
            fresh: true,
            last_epoch: 0,
            length: 0,
        };
        let out = send_with_id(&mut s, from, stamp - 1, message, 1);
        assert!(out.is_empty(), "{out:?}");
    }
    assert_eq!(located_primary(&mut s, "a"), (1, None));
    let out = promised(&mut s, P2, 1, (0, 0), 1);
    assert!(appoints(&out).is_empty());
    let out = promised(&mut s, P3, 1, (0, 0), 1);
    assert_eq!(appoints(&out)[0], (P1, 1, P1));
}

/// The service restarts after each step of an appointment. An epoch with no
/// appointment is abandoned for a new one, and an appointment survives.
#[test]
fn the_lookup_service_restarting_during_an_appointment() {
    let dir = TempDir::new("partition_restart");
    let mut s = partition_service(dir.path());
    register_partition_servers(&mut s, &[P1, P2, P3], 0);
    create(&mut s, "a", "records", 0);
    promised(&mut s, P1, 1, (0, 0), 0);

    // Restarted after the promises: epoch 1 had no appointment.
    drop(s);
    let mut s = partition_service(dir.path());
    assert_eq!(located_primary(&mut s, "a"), (1, None));
    assert_eq!(promises(&tick(&mut s, 0)), [(P1, 2), (P2, 2), (P3, 2)]);
    for member in [P1, P2, P3] {
        promised(&mut s, member, 2, (0, 0), 1);
    }
    assert_eq!(located_primary(&mut s, "a"), (2, Some(P1)));

    // Restarted after the appointment: it holds, and a member that registers is sent
    // it.
    drop(s);
    let mut s = partition_service(dir.path());
    assert_eq!(located_primary(&mut s, "a"), (2, Some(P1)));
    assert!(promises(&tick(&mut s, 0)).is_empty());
    let held = HeldPartition {
        partition_id: 1,
        promise: 2,
        last_epoch: 2,
        length: 1,
        primary: true,
    };
    let out = register_holding(&mut s, P1, held, 10);
    assert_eq!(appoints(&out), [(P1, 2, P1)]);
    // Heartbeats keep it primary.
    for now in [500, 1000, 1500] {
        assert!(send_all(&mut s, P1, Message::Heartbeat, now).is_empty());
        assert!(promises(&tick(&mut s, now)).is_empty());
    }
    // An unknown partition server is asked to register.
    let out = send_all(&mut s, P4, Message::Heartbeat, 1500);
    assert_eq!(out[0].message, Message::Reregister);
}

#[test]
fn count_servers_counts_live_servers_of_each_kind() {
    let dir = TempDir::new("count_servers");
    let mut s = service(dir.path());
    let count = |s: &mut LookupService, now| match call(s, Message::CountServers, now) {
        Some(Message::ServerCount {
            block_servers,
            partition_servers,
        }) => (block_servers, partition_servers),
        other => panic!("unexpected reply {other:?}"),
    };
    assert_eq!(count(&mut s, 0), (0, 0));
    register_servers(&mut s, [1, 2, 3], 0);
    register_partition_servers(&mut s, &[NodeId(500), NodeId(501)], 0);
    assert_eq!(count(&mut s, 0), (3, 2));
    // Block server 3 and partition server 501 fall silent.
    for id in [1, 2, 500] {
        assert_eq!(call_from(&mut s, NodeId(id), Message::Heartbeat, 800), None);
    }
    assert_eq!(count(&mut s, 1000), (3, 2));
    assert_eq!(count(&mut s, 1500), (2, 1));
}
