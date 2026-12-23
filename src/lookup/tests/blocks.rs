//! Clients and blocks: client ids, the open pool, and placement on live servers.

use super::support::{call, client_id, config, next_block, register_servers, service, state};
use crate::lookup::*;
use crate::test_support::TempDir;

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
                failed: None,
                group: NO_GROUP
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
                failed: None,
                group: NO_GROUP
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
    assert_eq!(s.pool(NO_GROUP), &[1, 2]);
    assert_eq!(state(&mut s, 1), BlockState::Open);
}

#[test]
fn a_full_block_leaves_the_pool_to_be_sealed() {
    let dir = TempDir::new("pool_full");
    let mut s = service(dir.path());
    register_servers(&mut s, [1, 2, 3], 0);
    assert_eq!(next_block(&mut s, None, None, 0).0, 1);
    let (block, _) = next_block(&mut s, Some(1), None, 0);
    assert_eq!(s.pool(NO_GROUP), &[2, 3]);
    assert!(block == 2 || block == 3);
    assert_eq!(state(&mut s, 1), BlockState::Sealing);

    // A repeated report changes nothing.
    next_block(&mut s, Some(1), None, 0);
    assert_eq!(s.pool(NO_GROUP), &[2, 3]);
    // Nor does a report of a block outside the pool.
    next_block(&mut s, Some(99), None, 0);
    assert_eq!(s.pool(NO_GROUP), &[2, 3]);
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
    assert_eq!(s.pool(NO_GROUP), &[1, 2]);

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
