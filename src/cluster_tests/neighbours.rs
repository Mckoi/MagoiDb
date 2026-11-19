//! Neighbours sent with chunk replies.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use super::support::{cluster_with, wait_until_sealed};
use crate::block_server::BlockServerConfig;
use crate::block_store::{ClientConfig, ClusterBlockStore};
use crate::btree::{BTree, BTreeConfig, RecordKey};
use crate::test_support::{Rng, block_of, sim_client_config, tiny_server_config};
use crate::transport::sim::SimEndpoint;

#[test]
fn neighbours_come_with_chunk_replies() {
    let server = BlockServerConfig {
        soft_limit: 4096,
        hard_limit: 6144,
        max_allocation: 1024,
        chunk_size: 512,
        max_open_age: Duration::from_secs(1),
        ..tiny_server_config()
    };
    let mut c = cluster_with("neighbours", server);
    let probe = c.endpoint();
    let config = BTreeConfig::new(64, 8);
    let mut rng = Rng::new(8);
    let records: BTreeMap<u128, Vec<u8>> = (0..12)
        .map(|key| {
            let n = 1 + rng.below(1500) as usize;
            (key, rng.bytes(n))
        })
        .collect();
    let mut tree = BTree::with_config(c.client(sim_client_config()), config.clone()).unwrap();
    for (key, bytes) in &records {
        tree.write(RecordKey::from_u128(*key), 0, bytes).unwrap();
    }
    tree.flush().unwrap();
    let root = tree.root();
    let blocks: BTreeSet<u64> = BTreeSet::from([block_of(root.unwrap())]);
    drop(tree);

    // The root's block ages and is sealed.
    c.network.run_for(Duration::from_secs(4));
    for &block in &blocks {
        wait_until_sealed(&c, &probe, block);
    }

    let walk = |store: ClusterBlockStore<SimEndpoint>| {
        let tree = BTree::open(store, root, config.clone()).unwrap();
        tree.verify().unwrap();
        for (key, bytes) in &records {
            let key = RecordKey::from_u128(*key);
            assert_eq!(tree.read(key, 0, bytes.len() as u64).unwrap(), *bytes);
        }
        tree
    };
    let with = walk(c.client(sim_client_config()));
    let without = walk(c.client(ClientConfig {
        neighbours: false,
        ..sim_client_config()
    }));
    let (a, b) = (with.store().stats(), without.store().stats());
    assert!(a.neighbours_received > 0, "{a:?}");
    assert!(a.neighbours_used > 0, "{a:?}");
    assert_eq!(b.neighbours_received, 0);
    assert!(a.cache_misses < b.cache_misses, "{a:?} {b:?}");
    eprintln!(
        "neighbours: {} received, {} used ({:.0}%); reads from servers: {} with, {} without",
        a.neighbours_received,
        a.neighbours_used,
        100.0 * a.neighbours_used as f64 / a.neighbours_received as f64,
        a.cache_misses,
        b.cache_misses,
    );
}
