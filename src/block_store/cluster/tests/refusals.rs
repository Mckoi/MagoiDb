//! Blocks that other clients filled or closed before a write reached them: they use
//! no attempt within the write's budget, and every other failure does.

use super::support::uncached;
use crate::block_store::cluster::*;
use crate::lookup::LookupConfig;
use crate::test_support::{
    SimCluster, ask, block_of, sim_client_config, sim_lookup_config, tiny_server_config,
};
use crate::transport::sim::{SimConfig, SimNetwork};

/// A network with one node that plays the lookup service and the only block server. It
/// hands out blocks 1, 2, 3 and so on, and answers every write to block `b` as
/// `refuse(b)` says, storing nothing: `None` accepts it.
fn scripted(refuse: impl Fn(u64) -> Option<RejectReason> + Send + 'static) -> (SimNetwork, NodeId) {
    let network = SimNetwork::new(SimConfig::default());
    let node = network.start_thread(move |a, _| {
        let mut blocks = 0;
        while !a.is_closed() {
            let Some((client, frame)) = a.recv(Duration::from_secs(10)) else {
                continue;
            };
            let frame = decode_frame(&frame).unwrap();
            let reply = match frame.message {
                Message::RegisterClient => Message::ClientRegistered { client_id: 1 },
                Message::NextBlock { .. } => {
                    blocks += 1;
                    Message::BlockAssigned {
                        block_id: blocks,
                        servers: vec![a.id()],
                    }
                }
                Message::NewBlock { .. } => Message::Ok,
                Message::WriteTo { alloc_id, .. } => {
                    match refuse(AllocId::from_u128(alloc_id).block_id) {
                        Some(reason) => Message::Rejected { reason },
                        None => Message::Written { full: false },
                    }
                }
                other => panic!("unexpected message {other:?}"),
            };
            a.send(client, encode_frame(frame.request_id, a.id(), &reply));
        }
    });
    (network, node)
}

/// More blocks in a row than `max_attempts` are full, or closed to be sealed, by the
/// time a window reaches them. The servers are well, so the window goes on to the next
/// block, and all of it is stored there.
#[test]
fn a_write_passes_over_any_number_of_blocks_others_filled_or_closed() {
    for reason in [RejectReason::Full, RejectReason::NotOpen] {
        let (network, node) = scripted(move |block| (block <= 5).then_some(reason));
        let config = uncached();
        assert!(config.max_attempts < 5);
        let mut store = ClusterBlockStore::new(network.endpoint(NodeId(2000)), node, config);
        for key in store.write_many(&[b"one", b"two", b"three"]) {
            assert_eq!(block_of(key.unwrap()), 6, "{reason:?}");
        }
        let stats = store.stats();
        assert_eq!((stats.writes, stats.moved_on), (3, 5), "{reason:?}");
        network.shutdown();
    }
}

/// Where every block is refused for ever, the write ends `Unavailable` once its budget
/// of `max_attempts` request timeouts is spent, and not before.
#[test]
fn a_write_gives_up_on_refusals_once_its_budget_is_spent() {
    for reason in [RejectReason::Full, RejectReason::NotOpen] {
        let (network, node) = scripted(move |_| Some(reason));
        let mut store = ClusterBlockStore::new(network.endpoint(NodeId(2000)), node, uncached());
        let started = network.now();
        assert_eq!(store.write(b"never"), Err(BlockStoreError::Unavailable));
        let spent = network.now().since(started);
        // Three timeouts of 50 ms, then three blocks more, each of three round trips.
        assert!(spent >= Duration::from_millis(150), "{reason:?}: {spent:?}");
        assert!(spent < Duration::from_millis(300), "{reason:?}: {spent:?}");
        network.shutdown();
    }
}

/// A refusal that says something against the server still uses an attempt.
#[test]
fn other_refusals_use_attempts() {
    for reason in [RejectReason::Io, RejectReason::UnknownBlock] {
        let (network, node) = scripted(move |_| Some(reason));
        let mut store = ClusterBlockStore::new(network.endpoint(NodeId(2000)), node, uncached());
        assert_eq!(store.write(b"never"), Err(BlockStoreError::Unavailable));
        let attempts = sim_client_config().max_attempts as u64;
        assert_eq!(store.stats().batches, attempts, "{reason:?}");
        network.shutdown();
    }
}

/// The same on a real cluster: another writer fills every block of the open pool on
/// one server and reports none of them, so the client is handed one full block after
/// another, until it is given one made since.
#[test]
fn a_write_passes_over_a_pool_of_full_blocks() {
    let pool = 8;
    let mut c = SimCluster::new(
        "client_full_pool",
        SimConfig::default(),
        3,
        tiny_server_config(),
        LookupConfig {
            open_pool_size: pool,
            ..sim_lookup_config()
        },
    );
    let probe = c.endpoint();
    let mut filled = Vec::new();
    for _ in 0..pool {
        let next = Message::NextBlock {
            full: None,
            failed: None,
            group: NO_GROUP,
        };
        let Message::BlockAssigned { block_id, servers } = ask(&probe, NodeId::LOOKUP, next) else {
            panic!("no block assigned");
        };
        for &server in &servers {
            let created = ask(
                &probe,
                server,
                Message::NewBlock {
                    block_id,
                    group: NO_GROUP,
                },
            );
            assert_eq!(created, Message::Ok);
        }
        for seq in 0.. {
            let id = AllocId {
                block_id,
                client_id: 9999,
                seq,
            };
            let bytes = vec![5; 200];
            let message = Message::WriteTo {
                alloc_id: id.as_u128(),
                checksum: allocation_checksum(id, &bytes),
                bytes,
                group: NO_GROUP,
            };
            match ask(&probe, servers[0], message) {
                Message::Written { .. } => {}
                Message::Rejected {
                    reason: RejectReason::Full,
                } => break,
                other => panic!("unexpected reply {other:?}"),
            }
        }
        filled.push(block_id);
    }
    let mut store = c.client(ClientConfig {
        // Room for every block of the pool, at three round trips each.
        request_timeout: Duration::from_millis(500),
        ..uncached()
    });
    let bytes = vec![6; 256];
    let key = store.write(&bytes).unwrap();
    assert!(!filled.contains(&block_of(key)));
    let stats = store.stats();
    let attempts = sim_client_config().max_attempts as u64;
    assert!(stats.moved_on > attempts, "{stats:?}");
    assert_eq!(store.read(key), Ok(bytes));
}
