//! `NoServers`: waiting it out within the budget, and giving up.

use std::sync::{Arc, Mutex};

use super::support::{cluster, uncached};
use crate::block_store::cluster::*;
use crate::test_support::{SimCluster, ask};
use crate::transport::sim::SimConfig;

/// Stops server 0 until the lookup service counts it lost, then reports every open
/// block full, so that the pool is empty and no block can be placed.
fn empty_the_pool(c: &mut SimCluster) {
    c.stop_server(0);
    c.network.run_for(Duration::from_millis(1500));
    let probe = c.endpoint();
    let mut full = None;
    loop {
        let message = Message::NextBlock {
            full,
            failed: None,
            group: NO_GROUP,
        };
        match ask(&probe, NodeId::LOOKUP, message) {
            Message::BlockAssigned { block_id, .. } => full = Some(block_id),
            Message::NoServers => return,
            other => panic!("unexpected reply {other:?}"),
        }
    }
}

/// While too few servers are alive to place a block, a write waits within its
/// budget, and succeeds once the lost server is back.
#[test]
fn a_write_waits_out_no_servers_while_a_lost_server_comes_back() {
    let mut c = cluster("client_no_servers_back", SimConfig::default());
    empty_the_pool(&mut c);
    let config = ClientConfig {
        request_timeout: Duration::from_millis(400),
        ..uncached()
    };
    let out = Arc::new(Mutex::new(None));
    let result = out.clone();
    let started = c.network.now();
    let id = c.network.start_thread(move |a, _| {
        let now = a.clone();
        let mut store = ClusterBlockStore::new(a, NodeId::LOOKUP, config);
        let key = store.write(b"waited");
        *result.lock().unwrap() = Some((key, now.now(), store.stats()));
    });
    // The write's budget is three sends of 400 ms. The server is back after 300 ms.
    c.network.run_for(Duration::from_millis(300));
    c.start_server(0);
    while !c.network.thread_finished(id) {
        c.network.run_for(Duration::from_millis(10));
    }
    let (key, finished, stats) = out.lock().unwrap().take().unwrap();
    let key = key.unwrap();
    assert!(finished.since(started) > Duration::from_millis(300));
    assert_eq!(stats.moved_on, 0);
    assert_eq!(c.client(uncached()).read(key).unwrap(), b"waited");
}

/// With the lost server not back, the write fails `Unavailable` once its budget of
/// `max_attempts` request timeouts is spent, and not before.
#[test]
fn a_write_gives_up_on_no_servers_once_its_budget_is_spent() {
    let mut c = cluster("client_no_servers_lost", SimConfig::default());
    empty_the_pool(&mut c);
    let mut store = c.client(ClientConfig {
        request_timeout: Duration::from_millis(100),
        ..uncached()
    });
    let started = c.network.now();
    assert_eq!(store.write(b"never"), Err(BlockStoreError::Unavailable));
    let spent = c.network.now().since(started);
    assert!(spent >= Duration::from_millis(300), "{spent:?}");
    assert!(spent < Duration::from_millis(400), "{spent:?}");
}

/// A client whose endpoint is closed gives up at once: a hosted thread stopped in the
/// middle of its writes ends, with no simulated time passed. It once asked for
/// another block for ever, since its budget was in simulated time, which does not
/// pass for a stopped thread (`docs/model-test-hang-plan.md`).
#[test]
fn a_thread_stopped_in_a_write_gives_up_at_once() {
    let c = cluster("client_stopped_in_a_write", SimConfig::default());
    let out = Arc::new(Mutex::new(None));
    let result = out.clone();
    let id = c.network.start_thread(move |a, _| {
        let mut store = ClusterBlockStore::new(a, NodeId::LOOKUP, uncached());
        let mut written = 0;
        let failed = loop {
            match store.write(b"until stopped") {
                Ok(_) => written += 1,
                Err(err) => break err,
            }
        };
        *result.lock().unwrap() = Some((written, failed));
    });
    // Stopped while a write waits for its servers.
    c.network.run_for(Duration::from_millis(50));
    assert!(!c.network.thread_finished(id));
    let before = c.network.now();
    c.network.stop_thread(id);
    assert_eq!(c.network.now(), before);
    let (written, failed) = out.lock().unwrap().take().unwrap();
    assert!(written > 0);
    assert_eq!(failed, BlockStoreError::Unavailable);
}
