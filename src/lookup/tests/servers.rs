//! Block servers: silent ones, registration, locating blocks, and counting servers.

use super::support::{
    call, call_from, config, next_block, register_partition_servers, register_servers, service,
};
use crate::lookup::*;
use crate::test_support::TempDir;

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
                failed: None,
                group: NO_GROUP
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
    let newest = *s.pool(NO_GROUP).iter().max().unwrap();
    let after = Some(Message::ServerRegistered {
        existing_below: newest + 1,
    });
    assert_eq!(register(&mut s, 4), after);
    // After a restart as well.
    drop(s);
    let mut s = service(dir.path());
    assert_eq!(register(&mut s, 1), after);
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
