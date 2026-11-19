//! Servers losing power or crashing while appending.

use super::support::cluster;
use crate::block_store::{BlockKey, BlockStore, BlockStoreError, ClientConfig, ClusterBlockStore};
use crate::test_support::{SimCluster, block_of, locate, read_from, sim_client_config};
use crate::transport::sim::SimEndpoint;
use crate::wire::{Message, NodeId};

/// A client with no cache, its first write, and the servers holding its block.
fn crash_setup(
    name: &str,
) -> (
    SimCluster,
    ClusterBlockStore<SimEndpoint>,
    SimEndpoint,
    Vec<NodeId>,
) {
    let mut c = cluster(name);
    let mut store = c.client(ClientConfig {
        cache_budget: 0,
        ..sim_client_config()
    });
    let probe = c.endpoint();
    let first = store.write(b"first").unwrap();
    let set = locate(&probe, block_of(first)).0;
    assert_eq!(set.len(), 3);
    (c, store, probe, set)
}

fn is_write(m: &Message) -> bool {
    matches!(m, Message::WriteTo { .. })
}

/// Reads `key` with a new client that has no cache, so it asks the servers.
fn read_fresh(c: &mut SimCluster, key: BlockKey) -> Result<Vec<u8>, BlockStoreError> {
    c.client(ClientConfig {
        cache_budget: 0,
        ..sim_client_config()
    })
    .read(key)
}

/// A server loses power in the step that appends an allocation, before its sync. It
/// never acknowledged the allocation, so the client sends it again and the server,
/// started again, stores it: its own file holds it before any seal. With the hold
/// rule broken it acknowledged, then lost it.
#[test]
fn a_server_that_loses_power_while_appending_never_acknowledged_the_allocation() {
    use crate::transport::sim::Crash;
    let (mut c, mut store, probe, set) = crash_setup("crash_hold_one");
    c.network.crash_on(set[0], Crash::PowerLoss, is_write);
    let key = store.write(b"second").unwrap();
    assert_eq!(c.network.planned_crashes(), 0);
    assert_eq!(c.network.stats().power_losses, 1);
    assert_eq!(read_from(&probe, set[0], key), Some(b"second".to_vec()));
    assert_eq!(read_fresh(&mut c, key), Ok(b"second".to_vec()));
}

/// A server crashes in the step that appends an allocation, keeping the unsynced
/// tail, and starts again. The client sends the allocation again, and the server
/// answers from its index. Then it loses power in the step of its next write. The
/// file was synced when it was opened, so the allocation it acknowledged survives.
/// With the sync at open skipped, it acknowledged one it then lost.
#[test]
fn a_server_restarted_with_an_unsynced_tail_keeps_what_it_then_acknowledges() {
    use crate::transport::sim::Crash;
    let (c, mut store, probe, set) = crash_setup("crash_open_one");
    c.network.crash_on(set[0], Crash::Process, is_write);
    let key = store.write(b"second").unwrap();
    c.network.crash_on(set[0], Crash::PowerLoss, is_write);
    let later = store.write(b"third").unwrap();
    assert_eq!(c.network.planned_crashes(), 0);
    let stats = c.network.stats();
    assert_eq!((stats.process_crashes, stats.power_losses), (1, 1));
    assert_eq!(read_from(&probe, set[0], key), Some(b"second".to_vec()));
    assert_eq!(read_from(&probe, set[0], later), Some(b"third".to_vec()));
}

/// Every server of the set loses power in the step that appends an allocation. No
/// copy is left to repair from, so a client's read shows whether a write counted
/// before it was durable.
#[test]
fn every_holder_losing_power_while_appending_loses_nothing_acknowledged() {
    use crate::transport::sim::Crash;
    let (mut c, mut store, _probe, set) = crash_setup("crash_hold_all");
    for &server in &set {
        c.network.crash_on(server, Crash::PowerLoss, is_write);
    }
    let key = store.write(b"second").unwrap();
    assert_eq!(c.network.planned_crashes(), 0);
    assert_eq!(c.network.stats().power_losses, 3);
    assert_eq!(read_fresh(&mut c, key), Ok(b"second".to_vec()));
}

/// Every server of the set crashes with an unsynced tail, starts again and answers
/// the resent write from its index. Then every one loses power in the step of its
/// next write. With the sync at open skipped, the acknowledged allocation is gone
/// from every copy.
#[test]
fn every_holder_restarted_with_an_unsynced_tail_keeps_what_it_then_acknowledges() {
    use crate::transport::sim::Crash;
    let (mut c, mut store, _probe, set) = crash_setup("crash_open_all");
    for &server in &set {
        c.network.crash_on(server, Crash::Process, is_write);
    }
    let key = store.write(b"second").unwrap();
    for &server in &set {
        c.network.crash_on(server, Crash::PowerLoss, is_write);
    }
    let later = store.write(b"third").unwrap();
    assert_eq!(c.network.planned_crashes(), 0);
    let stats = c.network.stats();
    assert_eq!((stats.process_crashes, stats.power_losses), (3, 3));
    assert_eq!(read_fresh(&mut c, key), Ok(b"second".to_vec()));
    assert_eq!(read_fresh(&mut c, later), Ok(b"third".to_vec()));
}
