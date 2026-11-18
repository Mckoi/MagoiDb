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
