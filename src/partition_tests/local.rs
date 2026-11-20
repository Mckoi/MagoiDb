//! The partition service on `LocalNetwork` threads.

use std::time::Duration;

use super::support::{caps, rk};
use crate::block_store::ClusterBlockStore;
use crate::btree::BTree;
use crate::lookup::LookupConfig;
use crate::model::{self, named};
use crate::partition::{CommitError, PartitionClient, tree_config};
use crate::test_support::tiny_server_config;
use crate::wire::NodeId;

/// The whole system on real threads: a lookup service, three block servers, three
/// partition servers with their workers, and four clients committing at once.
#[test]
fn on_local_threads() {
    use crate::block_server::{BlockServer, BlockServerConfig};
    use crate::block_store::ClientConfig;
    use crate::lookup::LookupService;
    use crate::partition::{
        LocalHost, PartitionClientConfig, PartitionServer, PartitionServerConfig,
    };
    use crate::test_support::TempDir;
    use crate::transport::LocalNetwork;

    let dir = TempDir::new("partition_threads");
    let network = LocalNetwork::new();
    let tick = Duration::from_millis(10);
    let lookup_config = LookupConfig {
        heartbeat_timeout: Duration::from_secs(2),
        retry_interval: Duration::from_millis(50),
        sync_journal: false,
        ..LookupConfig::default()
    };
    let lookup = LookupService::open(dir.sub("lookup"), lookup_config).unwrap();
    let mut services = vec![network.spawn(NodeId::LOOKUP, lookup, tick)];
    let block_config = BlockServerConfig {
        sync_writes: false,
        heartbeat_interval: Duration::from_millis(50),
        retry_interval: Duration::from_millis(50),
        ..tiny_server_config()
    };
    // One host for every worker, so that each gets an address of its own.
    let host = LocalHost::new(network.clone());
    let mut blocks = Vec::new();
    for i in 1..=3 {
        let server = BlockServer::open(
            dir.sub(&format!("block-{i}")),
            block_config.clone(),
            NodeId::LOOKUP,
            host.clone(),
        )
        .unwrap();
        blocks.push(network.spawn(NodeId(i), server, tick));
    }
    let partition_config = PartitionServerConfig {
        heartbeat_interval: Duration::from_millis(50),
        retry_interval: Duration::from_millis(50),
        sync_log: false,
        worker_request_timeout: Duration::from_millis(500),
        ..PartitionServerConfig::default()
    };
    let mut partitions = Vec::new();
    for i in 0..3 {
        let id = NodeId(500 + i);
        let server = PartitionServer::open(
            dir.sub(&format!("partition-{i}")),
            partition_config.clone(),
            id,
            NodeId::LOOKUP,
            host.clone(),
            crate::model::registry(),
        )
        .unwrap();
        partitions.push(network.spawn(id, server, tick));
    }

    let client_config = PartitionClientConfig {
        request_timeout: Duration::from_millis(500),
        commit_timeout: Duration::from_secs(20),
    };
    let block_client = ClientConfig {
        request_timeout: Duration::from_millis(500),
        ..ClientConfig::default()
    };
    // Created once three partition servers have registered.
    let mut admin = PartitionClient::new(
        network.endpoint(NodeId(1000)),
        NodeId::LOOKUP,
        client_config.clone(),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while let Err(err) = admin.create("db", named::KIND, caps()) {
        assert!(std::time::Instant::now() < deadline, "create: {err}");
        std::thread::sleep(Duration::from_millis(50));
    }

    let clients: Vec<_> = (0..4u64)
        .map(|n| {
            let partition = network.endpoint(NodeId(2000 + 2 * n));
            let store = ClusterBlockStore::new(
                network.endpoint(NodeId(2001 + 2 * n)),
                NodeId::LOOKUP,
                block_client.clone(),
            );
            let config = client_config.clone();
            std::thread::spawn(move || {
                let mut partitions = PartitionClient::new(partition, NodeId::LOOKUP, config);
                let info = partitions.open("db").unwrap();
                let mut head = partitions.head("db").unwrap();
                let mut tree = BTree::open(store, head.root, tree_config(info.caps)).unwrap();
                for k in 0..5u128 {
                    let key = rk(u128::from(n) * 100 + k);
                    loop {
                        tree.reopen(head.root);
                        tree.write(key, 0, format!("client {n} record {k}").as_bytes())
                            .unwrap();
                        named::write_metadata(
                            &mut tree,
                            head.index,
                            &[(key, model::Change::Replaced)],
                        )
                        .unwrap();
                        let root = tree.flush().unwrap().root();
                        match partitions.commit("db", head, root) {
                            Ok(new_head) => {
                                head = new_head;
                                break;
                            }
                            Err(CommitError::Rejected { head: newer, .. }) => head = newer,
                            Err(err) => panic!("client {n}: {err}"),
                        }
                    }
                }
            })
        })
        .collect();
    for client in clients {
        client.join().unwrap();
    }

    // Every client's records are in the head.
    let head = admin.head("db").unwrap();
    let store =
        ClusterBlockStore::new(network.endpoint(NodeId(1001)), NodeId::LOOKUP, block_client);
    let tree = BTree::open(store, head.root, tree_config(caps())).unwrap();
    for n in 0..4u128 {
        for k in 0..5u128 {
            let key = rk(n * 100 + k);
            let len = tree.record_len(key).unwrap();
            assert_eq!(
                tree.read(key, 0, len).unwrap(),
                format!("client {n} record {k}").as_bytes()
            );
        }
    }
    assert!(head.index >= 21, "{head:?}");

    // Stopping the partition servers stops their workers.
    for i in 0..3 {
        network.close(NodeId(500 + i));
    }
    for server in partitions {
        server.join().unwrap().1.unwrap();
    }
    for i in 1..=3 {
        network.close(NodeId(i));
    }
    network.close(NodeId::LOOKUP);
    for service in blocks {
        service.join().unwrap().1.unwrap();
    }
    for service in services.drain(..) {
        service.join().unwrap().1.unwrap();
    }
}
