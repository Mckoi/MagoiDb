//! One client that writes for several groups in turn, and its report of what it wrote.

use super::support::{cluster, uncached};
use crate::block_store::cluster::*;
use crate::test_support::{SimCluster, sim_lookup_config, tiny_server_config};
use crate::transport::sim::SimConfig;
use crate::wire::NO_GROUP;

fn grouped(name: &str) -> SimCluster {
    let lookup = crate::lookup::LookupConfig {
        groups: 2,
        ..sim_lookup_config()
    };
    SimCluster::new(name, SimConfig::default(), 3, tiny_server_config(), lookup)
}

fn block(key: BlockKey) -> u64 {
    AllocId::from_u128(key.as_u128()).block_id
}

/// A client keeps an open block for each group, and returns to it when it writes for that
/// group again. No write is tried on another group's block. The servers would refuse one
/// and the client would move on, so the test counts how often it moved on.
#[test]
fn a_client_keeps_a_block_for_each_group() {
    let mut c = grouped("client_groups");
    let mut store = c.client(uncached());
    let mut blocks: HashMap<u32, u64> = HashMap::new();
    let mut written = Vec::new();
    for round in 0..3u8 {
        for group in [NO_GROUP, 1, 2] {
            store.begin_work(group);
            assert_eq!(
                store.written(),
                (Written {
                    group,
                    oldest: None
                })
            );
            let bytes = vec![round * 3 + group as u8; 20];
            let key = store.write(&bytes).unwrap();
            let in_block = *blocks.entry(group).or_insert(block(key));
            assert_eq!(block(key), in_block, "round {round}, group {group}");
            let oldest = Some(in_block);
            assert_eq!(store.written(), (Written { group, oldest }));
            written.push((key, bytes));
        }
    }
    let distinct: std::collections::HashSet<_> = blocks.values().collect();
    assert_eq!(distinct.len(), 3);
    assert_eq!((store.stats().moved_on, store.stats().batches), (0, 9));
    for (key, bytes) in written {
        assert_eq!(store.read(key).unwrap(), bytes);
    }
}

/// `oldest` is the lowest block that stored something since the work began. A block that
/// refused the write does not count, though it is older. The blocks of an upload do count,
/// once they are taken over.
#[test]
fn the_oldest_block_is_one_that_stored_something() {
    let mut c = cluster("client_oldest", SimConfig::default());
    let mut store = c.client(uncached());
    store.begin_work(1);
    let first = block(store.write(b"first").unwrap());
    // Another client fills the block, so it is sealed. The next write tries it in vain.
    let mut other = c.client(uncached());
    other.begin_work(1);
    while block(other.write(&[1; 200]).unwrap()) != first {}
    let blocks: Vec<u64> = (0..20)
        .map(|_| block(other.write(&[2; 200]).unwrap()))
        .collect();
    assert!(blocks.iter().any(|&b| b > first));
    c.network.run_for(Duration::from_secs(5));
    store.begin_work(1);
    let moved = store.stats().moved_on;
    let second = block(store.write(b"second").unwrap());
    assert!(second > first, "{second} after {first}");
    assert!(store.stats().moved_on > moved);
    assert_eq!(store.written().oldest, Some(second));

    store.take_over(None);
    assert_eq!(store.written().oldest, Some(second));
    store.take_over(Some(second + 1));
    assert_eq!(store.written().oldest, Some(second));
    store.take_over(Some(first));
    assert_eq!(store.written().oldest, Some(first));
    store.begin_work(1);
    assert_eq!(store.written().oldest, None);
}
