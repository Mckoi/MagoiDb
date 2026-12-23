//! Servers losing power or crashing while appending, while a sync is in flight, and once
//! they rely on the name of a file they made.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::support::{aging, cluster, tell, wait_until_sealed};
use crate::block_store::{BlockKey, BlockStore, BlockStoreError, ClientConfig, ClusterBlockStore};
use crate::test_support::{
    SimCluster, block_of, locate, read_from, sim_client_config, sim_lookup_config,
    single_lookup_config, tiny_server_config,
};
use crate::transport::Endpoint;
use crate::transport::sim::{Crash, SimConfig, SimEndpoint};
use crate::wire::{
    AllocId, Message, NO_GROUP, NodeId, allocation_checksum, decode_frame, encode_frame,
};

/// A client with no cache, its first write, and the servers holding its block.
fn crash_setup(
    name: &str,
) -> (
    SimCluster,
    ClusterBlockStore<SimEndpoint>,
    SimEndpoint,
    Vec<NodeId>,
) {
    setup_in(cluster(name))
}

/// `crash_setup` on the cluster `c`.
fn setup_in(
    mut c: SimCluster,
) -> (
    SimCluster,
    ClusterBlockStore<SimEndpoint>,
    SimEndpoint,
    Vec<NodeId>,
) {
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

/// How long each block server's sync takes in the tests below, so that a message can
/// arrive while one is in flight.
const SYNC: Duration = Duration::from_millis(10);

/// `crash_setup`, on a network whose block servers' syncs each take `SYNC`.
fn timed_setup(
    name: &str,
) -> (
    SimCluster,
    ClusterBlockStore<SimEndpoint>,
    SimEndpoint,
    Vec<NodeId>,
) {
    let sim = SimConfig {
        min_sync: SYNC,
        max_sync: SYNC,
        ..SimConfig::default()
    };
    let c = SimCluster::new(name, sim, 3, tiny_server_config(), sim_lookup_config());
    setup_in(c)
}

/// Matches the `n`th `WriteTo` the server is given from now on, counting from 1.
fn nth_write(n: u64) -> impl Fn(&Message) -> bool + Send + 'static {
    let seen = AtomicU64::new(0);
    move |m| is_write(m) && seen.fetch_add(1, Ordering::Relaxed) + 1 == n
}

fn is_ping(m: &Message) -> bool {
    matches!(m, Message::Ping { .. })
}

/// Two writes sent together, in one window, which every server takes in one step
/// after the other: the first begins a sync, and the second is handled during it.
fn write_two(store: &mut ClusterBlockStore<SimEndpoint>) -> [(BlockKey, &'static [u8]); 2] {
    let bytes: [&'static [u8]; 2] = [b"covered", b"after"];
    let keys = store.write_many(&bytes);
    [
        (*keys[0].as_ref().unwrap(), bytes[0]),
        (*keys[1].as_ref().unwrap(), bytes[1]),
    ]
}

/// Plans a power loss of each of `servers` in the step that delivers a ping sent
/// now, which reaches them just after the first sync of `write_two` has ended, with
/// the second in flight.
fn lose_power_after_the_first_sync(c: &SimCluster, probe: &SimEndpoint, servers: &[NodeId]) {
    for &server in servers {
        // Sent now, it arrives at 15 ms. The first sync runs from 1 to 11 ms, the
        // second from 11 to 21 ms.
        c.network
            .set_link_delay(probe.id(), server, Duration::from_millis(14));
        tell(probe, server, Message::Ping { token: 1 });
        c.network.crash_on(server, Crash::PowerLoss, is_ping);
    }
}

/// Lets every planned crash happen, and takes the link delays away.
fn after_the_crashes(c: &SimCluster, probe: &SimEndpoint, servers: &[NodeId]) {
    c.network.run_for(Duration::from_millis(100));
    assert_eq!(c.network.planned_crashes(), 0);
    assert_eq!(c.network.stats().power_losses, servers.len() as u64);
    for &server in servers {
        c.network.set_link_delay(probe.id(), server, Duration::ZERO);
    }
}

/// A server loses power while a sync is in flight: the second write of a window
/// arrives during it. The allocation the sync covers is cut, since the sync never
/// ended, and so is the one after it. Neither was acknowledged, so the client sends
/// both again, and the server, started again, stores them. With the hold rule broken
/// it acknowledged them, then lost them.
#[test]
fn a_server_that_loses_power_during_a_sync_never_acknowledged_what_it_covers() {
    let (c, mut store, probe, set) = timed_setup("crash_during_sync_one");
    c.network.crash_on(set[0], Crash::PowerLoss, nth_write(2));
    let written = write_two(&mut store);
    after_the_crashes(&c, &probe, &set[..1]);
    for (key, bytes) in written {
        assert_eq!(read_from(&probe, set[0], key).as_deref(), Some(bytes));
    }
}

/// Every server of the set loses power while a sync is in flight, as above. No copy
/// is left to repair from, so a client's read shows whether a write counted before
/// it was durable.
#[test]
fn every_holder_losing_power_during_a_sync_loses_nothing_acknowledged() {
    let (mut c, mut store, probe, set) = timed_setup("crash_during_sync_all");
    for &server in &set {
        c.network.crash_on(server, Crash::PowerLoss, nth_write(2));
    }
    let written = write_two(&mut store);
    after_the_crashes(&c, &probe, &set);
    for (key, bytes) in written {
        assert_eq!(read_fresh(&mut c, key), Ok(bytes.to_vec()));
    }
}

/// A server loses power just after a sync ends, with the next in flight. Of a window
/// of two writes, the sync that ended covered the first; the second was handled
/// during it, and only the sync in flight covers it. The second is cut. It was never
/// acknowledged, so the client sends it again. With the cover rule broken, the end
/// of the first sync acknowledged it, and the server then lost it.
#[test]
fn a_server_that_loses_power_just_after_a_sync_never_acknowledged_what_followed_it() {
    let (c, mut store, probe, set) = timed_setup("crash_after_sync_one");
    lose_power_after_the_first_sync(&c, &probe, &set[..1]);
    let written = write_two(&mut store);
    after_the_crashes(&c, &probe, &set[..1]);
    for (key, bytes) in written {
        assert_eq!(read_from(&probe, set[0], key).as_deref(), Some(bytes));
    }
}

/// Every server of the set loses power just after a sync ends, as above.
#[test]
fn every_holder_losing_power_just_after_a_sync_loses_nothing_acknowledged() {
    let (mut c, mut store, probe, set) = timed_setup("crash_after_sync_all");
    lose_power_after_the_first_sync(&c, &probe, &set);
    let written = write_two(&mut store);
    after_the_crashes(&c, &probe, &set);
    for (key, bytes) in written {
        assert_eq!(read_fresh(&mut c, key), Ok(bytes.to_vec()));
    }
}

/// Every server of `c` loses power after it has acknowledged the first write to a new
/// block, or, with `sealed`, once each has put the block's sealed file in place and
/// deleted the open one. The allocation still reads back.
///
/// The step that loses power does nothing itself: what is at stake is whether the name
/// an earlier step made was durable before the server relied on it. With the
/// directory's sync skipped (`DB_SKIP_DIR_SYNC`) the open file's creation, or the
/// sealed file's rename, is undone on every server, and nothing holds the block.
fn every_server_loses_power_relying_on_a_name(mut c: SimCluster, sealed: bool) {
    let mut store = c.client(ClientConfig {
        cache_budget: 0,
        ..sim_client_config()
    });
    let probe = c.endpoint();
    let key = store.write(b"acknowledged").unwrap();
    let block = block_of(key);
    if sealed {
        tell(
            &probe,
            NodeId::LOOKUP,
            Message::RequestSeal { block_id: block },
        );
        wait_until_sealed(&c, &probe, block);
    }
    let set = locate(&probe, block).0;
    assert_eq!(set, c.servers);
    for &server in &set {
        c.network.crash_on_step(server, Crash::PowerLoss, is_ping);
        tell(&probe, server, Message::Ping { token: 1 });
    }
    after_the_crashes(&c, &probe, &set);
    assert_eq!(read_fresh(&mut c, key), Ok(b"acknowledged".to_vec()));
}

fn single(name: &str) -> SimCluster {
    let (sim, server) = (SimConfig::default(), tiny_server_config());
    SimCluster::new(name, sim, 1, server, single_lookup_config())
}

#[test]
fn every_holder_losing_power_keeps_a_new_block_it_acknowledged_a_write_to() {
    every_server_loses_power_relying_on_a_name(cluster("crash_name_new"), false);
}

#[test]
fn every_holder_losing_power_keeps_the_sealed_file_it_put_in_place() {
    every_server_loses_power_relying_on_a_name(cluster("crash_name_sealed"), true);
}

#[test]
fn the_only_server_losing_power_keeps_a_new_block_it_acknowledged_a_write_to() {
    every_server_loses_power_relying_on_a_name(single("crash_name_new_one"), false);
}

#[test]
fn the_only_server_losing_power_keeps_the_sealed_file_it_put_in_place() {
    every_server_loses_power_relying_on_a_name(single("crash_name_sealed_one"), true);
}

/// A read of a sealed block is answered while the server's sync is in flight, long
/// before it ends: the server's thread no longer waits in the sync. A read of what
/// that sync covers waits for its end (the hold rule), and a read of what was appended
/// during it waits for the end of the next (the cover rule).
#[test]
fn a_read_of_sealed_data_is_answered_during_a_sync() {
    let long = Duration::from_millis(100);
    let sim = SimConfig {
        min_sync: long,
        max_sync: long,
        ..SimConfig::default()
    };
    let mut c = SimCluster::new(
        "read_during_sync",
        sim,
        3,
        tiny_server_config(),
        aging(sim_lookup_config()),
    );
    let mut store = c.client(ClientConfig {
        cache_budget: 0,
        request_timeout: Duration::from_secs(1),
        ..sim_client_config()
    });
    let probe = c.endpoint();
    let sealed = store.write(b"sealed").unwrap();
    wait_until_sealed(&c, &probe, block_of(sealed));
    let open = store.write(b"open").unwrap();
    let server = locate(&probe, block_of(open)).0[0];
    // An orphan in the open block begins a sync on the server, which runs for 100 ms.
    let orphan_id = AllocId {
        block_id: block_of(open),
        client_id: 999,
        seq: 0,
    };
    let bytes = b"begins a sync";
    tell(
        &probe,
        server,
        Message::WriteTo {
            alloc_id: orphan_id.as_u128(),
            checksum: allocation_checksum(orphan_id, bytes),
            bytes: bytes.to_vec(),
            group: NO_GROUP,
        },
    );
    let started = c.network.now();
    assert_eq!(read_from(&probe, server, sealed), Some(b"sealed".to_vec()));
    let took = c.network.now().0 - started.0;
    assert!(took < 20, "answered after {took} ms");
    // A second orphan, appended during the sync, which only the next sync covers, and
    // a read of it sent during the first sync too.
    let after_id = AllocId {
        seq: 1,
        ..orphan_id
    };
    let after = b"appended during it";
    tell(
        &probe,
        server,
        Message::WriteTo {
            alloc_id: after_id.as_u128(),
            checksum: allocation_checksum(after_id, after),
            bytes: after.to_vec(),
            group: NO_GROUP,
        },
    );
    let reader = c.endpoint();
    let read_after = Message::Read {
        alloc_id: after_id.as_u128(),
        neighbours: false,
    };
    reader.send(server, encode_frame(1, reader.id(), &read_after));
    // The orphan is durable only once the sync ends, so a read of it waits for that.
    let orphan = BlockKey::from_u128(orphan_id.as_u128());
    assert_eq!(read_from(&probe, server, orphan), Some(bytes.to_vec()));
    let took = c.network.now().0 - started.0;
    assert!(took >= 100, "the sync ended after {took} ms");
    // The second waits for the next sync, from 100 ms to 200.
    let (_, frame) = reader.recv(Duration::from_millis(300)).expect("an answer");
    match decode_frame(&frame).unwrap().message {
        Message::Allocation { bytes, .. } => assert_eq!(bytes, after),
        other => panic!("unexpected {other:?}"),
    }
    let took = c.network.now().0 - started.0;
    assert!(took >= 200, "the next sync ended after {took} ms");
}
