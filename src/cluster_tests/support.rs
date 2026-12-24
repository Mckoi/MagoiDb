//! Shared helpers: clusters, writes, and checks of what every server holds.

use std::time::Duration;

use crate::block_server::BlockServerConfig;
use crate::block_store::{BlockKey, BlockStore};
use crate::lookup::LookupConfig;
use crate::test_support::{
    Rng, SimCluster, ask, block_of, chunk_from, locate, read_from, sim_lookup_config,
    tiny_server_config,
};
use crate::transport::Endpoint;
use crate::transport::sim::{SimConfig, SimEndpoint};
use crate::wire::{
    AllocId, BlockState, Message, NO_GROUP, NodeId, allocation_checksum, crc32c, encode_frame,
};

pub(super) fn cluster_with(name: &str, server: BlockServerConfig) -> SimCluster {
    SimCluster::new(name, SimConfig::default(), 3, server, sim_lookup_config())
}

pub(super) fn cluster(name: &str) -> SimCluster {
    cluster_with(name, tiny_server_config())
}

/// `lookup` with the seal of every block started a second after it was created.
pub(super) fn aging(lookup: LookupConfig) -> LookupConfig {
    LookupConfig {
        max_open_age: Duration::from_secs(1),
        ..lookup
    }
}

/// A cluster whose blocks are sealed a second after they are created.
pub(super) fn cluster_aging(name: &str, server: BlockServerConfig) -> SimCluster {
    let lookup = aging(sim_lookup_config());
    SimCluster::new(name, SimConfig::default(), 3, server, lookup)
}

pub(super) type Written = Vec<(BlockKey, Vec<u8>)>;

pub(super) fn write_some(store: &mut impl BlockStore, n: usize, most: u64, seed: u64) -> Written {
    let mut rng = Rng::new(seed);
    (0..n)
        .map(|_| {
            let bytes = rng.bytes_upto(most);
            (store.write(&bytes).unwrap(), bytes)
        })
        .collect()
}

/// A server's sealed file for `block`, if it has one.
pub(super) fn sealed_file(c: &SimCluster, server: usize, block: u64) -> Option<Vec<u8>> {
    std::fs::read(c.server_dir(server).join(format!("{block:016x}.sealed"))).ok()
}

pub(super) fn open_file_exists(c: &SimCluster, server: usize, block: u64) -> bool {
    c.server_dir(server)
        .join(format!("{block:016x}.open"))
        .exists()
}

pub(super) fn index_of(c: &SimCluster, node: NodeId) -> usize {
    c.servers.iter().position(|&s| s == node).unwrap()
}

/// Runs the network until the lookup service has sealed `block` and every server in
/// its set holds the sealed file, byte for byte the same. Returns that file. After a
/// rewrite, a server holds an older and longer file until it has copied the new one.
pub(super) fn wait_until_sealed(c: &SimCluster, probe: &SimEndpoint, block: u64) -> Vec<u8> {
    for _ in 0..100 {
        let (servers, state) = locate(probe, block);
        if let BlockState::Sealed { length, checksum } = state {
            let files: Vec<Option<Vec<u8>>> = servers
                .iter()
                .map(|&s| sealed_file(c, index_of(c, s), block))
                .collect();
            let copied = |f: &Option<Vec<u8>>| f.as_ref().is_some_and(|f| f.len() as u64 == length);
            if files.iter().all(copied) {
                let file = files[0].clone().unwrap();
                assert_eq!(crc32c(&file[..file.len() - 8]), checksum);
                for other in &files {
                    assert_eq!(other.as_ref(), Some(&file), "copies differ");
                }
                for &s in &servers {
                    assert!(!open_file_exists(c, index_of(c, s), block));
                }
                return file;
            }
        }
        c.network.run_for(Duration::from_millis(100));
    }
    panic!("block {block} was never sealed everywhere");
}

/// Checks that every allocation reads back from every server in its block's set.
pub(super) fn assert_everywhere(probe: &SimEndpoint, written: &Written) {
    for (key, bytes) in written {
        let (servers, state) = locate(probe, block_of(*key));
        for server in servers {
            assert_eq!(
                read_from(probe, server, *key).as_ref(),
                Some(bytes),
                "{key} on {server}"
            );
            if let BlockState::Sealed { .. } = state {
                let local = AllocId::from_u128(key.as_u128()).local();
                let chunk = chunk_from(probe, server, *key).unwrap();
                assert!(chunk.contains(&(local, bytes.clone())));
            }
        }
    }
}

/// Sends a message that needs no reply.
pub(super) fn tell(probe: &SimEndpoint, to: NodeId, message: Message) {
    probe.send(to, encode_frame(1 << 41, probe.id(), &message));
}

/// Writes an orphan: an allocation sent to one server only.
pub(super) fn orphan(probe: &SimEndpoint, server: NodeId, id: AllocId, bytes: &[u8]) -> Message {
    let message = Message::WriteTo {
        alloc_id: id.as_u128(),
        checksum: allocation_checksum(id, bytes),
        bytes: bytes.to_vec(),
        group: NO_GROUP,
    };
    ask(probe, server, message)
}
