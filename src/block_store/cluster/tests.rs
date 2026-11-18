//! Tests of the client against real services: on a simulated network, and on threads.

use std::collections::{BTreeMap, BTreeSet};
use std::thread::JoinHandle;

use super::*;
use crate::block_server::{BlockServer, BlockServerConfig};
use crate::btree::{BTree, BTreeConfig, RecordKey};
use crate::lookup::{LookupConfig, LookupService};
use crate::test_support::{
    Rng, SimCluster, TempDir, ask, block_of, locate, read_from, sim_client_config,
    sim_lookup_config, tiny_server_config,
};
use crate::transport::sim::SimConfig;
use crate::transport::{LocalEndpoint, LocalNetwork};
use crate::wire::BlockState;

/// Keys a client returned, with the bytes written under each.
type Written = Vec<(BlockKey, Vec<u8>)>;

fn cluster(name: &str, sim: SimConfig) -> SimCluster {
    SimCluster::new(name, sim, 3, tiny_server_config(), sim_lookup_config())
}

fn uncached() -> ClientConfig {
    ClientConfig {
        cache_budget: 0,
        ..sim_client_config()
    }
}

#[test]
fn writes_read_back_from_every_server() {
    let mut c = cluster("client_every_server", SimConfig::default());
    let mut store = c.client(uncached());
    let probe = c.endpoint();
    let mut rng = Rng::new(1);
    let mut written = Vec::new();
    for _ in 0..60 {
        let bytes = rng.bytes_upto(100);
        let key = store.write(&bytes).unwrap();
        written.push((key, bytes));
    }
    let client_id = store.client_id().unwrap();
    for (n, (key, bytes)) in written.iter().enumerate() {
        assert_eq!(store.read(*key).as_ref(), Ok(bytes), "allocation {n}");
        let (servers, _) = locate(&probe, block_of(*key));
        assert_eq!(servers.len(), 3);
        for server in servers {
            assert_eq!(read_from(&probe, server, *key).as_ref(), Some(bytes));
        }
        assert_eq!(AllocId::from_u128(key.as_u128()).client_id, client_id);
    }
    // Each block's ids count up from 0.
    let mut by_block: BTreeMap<u64, Vec<u32>> = BTreeMap::new();
    for (key, _) in &written {
        let id = AllocId::from_u128(key.as_u128());
        by_block.entry(id.block_id).or_default().push(id.seq);
    }
    for seqs in by_block.values() {
        assert_eq!(*seqs, (0..seqs.len() as u32).collect::<Vec<_>>());
    }
    assert_eq!(store.stats().cache_misses, 60);
}

#[test]
fn a_full_block_is_reported_and_left() {
    let mut c = cluster("client_full", SimConfig::default());
    let mut store = c.client(sim_client_config());
    let probe = c.endpoint();
    let keys: Vec<BlockKey> = (0..50).map(|n| store.write(&[n; 100]).unwrap()).collect();
    let blocks: Vec<u64> = keys.iter().map(|k| block_of(*k)).collect();
    // 50 entries of 116 bytes fill at least four 1024-byte blocks.
    let mut distinct = blocks.clone();
    distinct.dedup();
    assert!(distinct.len() >= 5, "{distinct:?}");
    assert!(store.stats().full_blocks >= 4);
    assert_eq!(store.stats().moved_on, 0);
    // Every block the client left was reported full, and is being sealed or is
    // sealed. The pool holds two blocks, so the client left one only because it
    // filled.
    let last = *distinct.last().unwrap();
    for &block in &distinct[..distinct.len() - 1] {
        assert_ne!(locate(&probe, block).1, BlockState::Open, "block {block}");
    }
    assert_eq!(locate(&probe, last).1, BlockState::Open);
}

#[test]
fn the_cache_answers_without_messages_and_drops_the_oldest() {
    let mut c = cluster("client_cache", SimConfig::default());
    let mut store = c.client(ClientConfig {
        cache_budget: 3 * (100 + CACHE_ENTRY_OVERHEAD),
        ..sim_client_config()
    });
    let keys: Vec<BlockKey> = (0..5).map(|n| store.write(&[n; 100]).unwrap()).collect();
    let sent = c.network.stats().sent;
    for (n, key) in keys.iter().enumerate().skip(2) {
        assert_eq!(store.read(*key).unwrap(), vec![n as u8; 100]);
    }
    assert_eq!(c.network.stats().sent, sent);
    assert_eq!(store.stats().cache_hits, 3);

    assert_eq!(store.read(keys[0]).unwrap(), vec![0; 100]);
    assert_eq!(store.stats().cache_misses, 1);
    assert!(c.network.stats().sent > sent);
}

#[test]
fn unknown_keys_are_not_found() {
    let mut c = cluster("client_not_found", SimConfig::default());
    let mut store = c.client(uncached());
    let key = store.write(b"exists").unwrap();
    let id = AllocId::from_u128(key.as_u128());

    let missing = BlockKey::from_u128(AllocId { seq: 7, ..id }.as_u128());
    assert_eq!(store.read(missing), Err(BlockStoreError::NotFound(missing)));

    let no_block = BlockKey::from_u128(
        AllocId {
            block_id: 999,
            ..id
        }
        .as_u128(),
    );
    assert_eq!(
        store.read(no_block),
        Err(BlockStoreError::NotFound(no_block))
    );
}

#[test]
fn free_is_unsupported_and_large_writes_are_refused() {
    let mut c = cluster("client_refused", SimConfig::default());
    let mut store = c.client(sim_client_config());
    let key = store.write(b"kept").unwrap();
    assert_eq!(store.free(key), Err(BlockStoreError::Unsupported));
    assert_eq!(store.read(key).unwrap(), b"kept");

    // Over the servers' max_allocation, and over what a frame can carry.
    assert_eq!(store.write(&[1; 257]), Err(BlockStoreError::TooLarge));
    assert_eq!(
        store.write(&vec![1; MAX_PAYLOAD + 1]),
        Err(BlockStoreError::TooLarge)
    );
    assert_eq!(store.stats().moved_on, 0);
    assert!(store.write(&[1; 256]).is_ok());
}

#[test]
fn a_faulty_network_loses_no_write() {
    let mut c = cluster("client_faulty", SimConfig::faulty(5));
    let mut store = c.client(uncached());
    let mut rng = Rng::new(5);
    let mut written: Vec<(BlockKey, Vec<u8>)> = Vec::new();
    for step in 0..400 {
        if written.is_empty() || rng.one_in(2) {
            let bytes = rng.bytes_upto(200);
            let key = store
                .write(&bytes)
                .unwrap_or_else(|e| panic!("write at step {step}: {e}"));
            written.push((key, bytes));
        } else {
            let (key, bytes) = &written[rng.below(written.len() as u64) as usize];
            assert_eq!(store.read(*key).as_ref(), Ok(bytes), "step {step}");
        }
    }
    let mut keys: Vec<u128> = written.iter().map(|(k, _)| k.as_u128()).collect();
    keys.sort_unstable();
    keys.dedup();
    assert_eq!(keys.len(), written.len());
    let stats = c.network.stats();
    assert!(stats.dropped > 10 && stats.duplicated > 10, "{stats:?}");
}

#[test]
fn clients_share_open_blocks() {
    let mut c = cluster("client_share", SimConfig::default());
    // The pool holds two blocks, handed out in turn, so three clients share them.
    let mut writers: Vec<_> = (0..3).map(|_| c.client(sim_client_config())).collect();
    let mut reader = c.client(uncached());
    let mut written = Vec::new();
    for n in 0..30u8 {
        let store = &mut writers[usize::from(n) % 3];
        let bytes = vec![n; 30];
        written.push((store.write(&bytes).unwrap(), bytes));
    }
    let ids: Vec<u32> = writers.iter().map(|w| w.client_id().unwrap()).collect();
    assert!(ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2]);
    let mut clients_per_block: BTreeMap<u64, BTreeSet<u32>> = BTreeMap::new();
    for (key, bytes) in &written {
        assert_eq!(reader.read(*key).as_ref(), Ok(bytes));
        let id = AllocId::from_u128(key.as_u128());
        clients_per_block
            .entry(id.block_id)
            .or_default()
            .insert(id.client_id);
    }
    assert_eq!(clients_per_block.len(), 2, "{clients_per_block:?}");
    assert!(
        clients_per_block.values().any(|c| c.len() == 2),
        "{clients_per_block:?}"
    );
    // The reader never wrote, so never registered.
    assert_eq!(reader.client_id(), None);
    reader.write(b"x").unwrap();
    assert!(reader.client_id().is_some());
}

#[test]
fn a_stopped_server_does_not_stop_reads() {
    let mut c = cluster("client_server_down", SimConfig::default());
    let mut store = c.client(uncached());
    let probe = c.endpoint();
    let written: Vec<(BlockKey, Vec<u8>)> = (0..20u8)
        .map(|n| (store.write(&[n; 50]).unwrap(), vec![n; 50]))
        .collect();

    c.stop_server(0);
    let reader = c.client(uncached());
    for (key, bytes) in &written {
        assert_eq!(reader.read(*key).as_ref(), Ok(bytes));
    }
    // Every block is on all three servers, so writes need the stopped one.
    assert_eq!(store.write(b"blocked"), Err(BlockStoreError::Unavailable));

    // Back from its directory, it has everything it acknowledged.
    c.start_server(0);
    for (key, bytes) in &written {
        assert_eq!(read_from(&probe, c.servers[0], *key).as_ref(), Some(bytes));
    }
    let key = store.write(b"unblocked").unwrap();
    assert_eq!(reader.read(key).unwrap(), b"unblocked");
}

#[test]
fn writes_and_reads_carry_on_while_the_lookup_service_is_down() {
    let mut c = cluster("client_lookup_down", SimConfig::default());
    let mut store = c.client(uncached());
    let first = store.write(b"first").unwrap();

    c.stop_lookup();
    // The current block and the known server sets need no lookup service.
    let second = store.write(b"second").unwrap();
    assert_eq!(block_of(first), block_of(second));
    assert_eq!(store.read(first).unwrap(), b"first");
    // A new client knows no server set, and cannot register.
    let mut fresh = c.client(uncached());
    assert_eq!(fresh.read(first), Err(BlockStoreError::Unavailable));
    assert_eq!(fresh.write(b"x"), Err(BlockStoreError::Unavailable));

    c.start_lookup();
    // The servers register again on their next heartbeat.
    c.network.run_for(Duration::from_millis(500));
    assert_eq!(fresh.read(second).unwrap(), b"second");
    let key = fresh.write(b"third").unwrap();
    assert_eq!(store.read(key).unwrap(), b"third");
    // Filling the block makes the client ask for another, from the restarted service.
    let keys: Vec<BlockKey> = (0..20).map(|_| store.write(&[7; 100]).unwrap()).collect();
    assert!(keys.iter().any(|k| block_of(*k) != block_of(first)));
}

/// Flips the last byte of server `i`'s file for `block`, while the server is running.
fn damage_last_byte(c: &SimCluster, i: usize, block: u64) {
    use std::io::{Seek, SeekFrom, Write};
    let path = c.server_dir(i).join(format!("{block:016x}.open"));
    let mut bytes = std::fs::read(&path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(last as u64)).unwrap();
    file.write_all(&bytes[last..]).unwrap();
}

#[test]
fn a_damaged_copy_is_skipped_and_damage_everywhere_is_reported() {
    let mut c = cluster("client_corrupt", SimConfig::default());
    let mut store = c.client(uncached());
    let key = store.write(b"payload").unwrap();
    let block = block_of(key);

    damage_last_byte(&c, 0, block);
    for _ in 0..3 {
        // Whichever server a read starts at, the damaged copy is passed over.
        assert_eq!(store.read(key).unwrap(), b"payload");
    }

    damage_last_byte(&c, 1, block);
    damage_last_byte(&c, 2, block);
    assert_eq!(store.read(key), Err(BlockStoreError::Corrupt(key)));
}

/// The capacity race from the client's side: one server of a block has no room for
/// the allocation, so the client moves on and ends with one id on every server.
#[test]
fn a_write_refused_by_one_server_moves_to_another_block() {
    let mut c = SimCluster::new(
        "client_race",
        SimConfig::default(),
        3,
        tiny_server_config(),
        LookupConfig {
            open_pool_size: 1,
            ..sim_lookup_config()
        },
    );
    let mut store = c.client(uncached());
    let probe = c.endpoint();
    let first = store.write(b"first").unwrap();
    let block = block_of(first);

    // Another writer fills the block on the first server only.
    let mut seq = 0;
    loop {
        let id = AllocId {
            block_id: block,
            client_id: 9999,
            seq,
        };
        let bytes = vec![5; 200];
        let message = Message::WriteTo {
            alloc_id: id.as_u128(),
            checksum: allocation_checksum(id, &bytes),
            bytes,
        };
        seq += 1;
        match ask(&probe, c.servers[0], message) {
            Message::Written { .. } => {}
            Message::Rejected {
                reason: RejectReason::Full,
            } => break,
            other => panic!("unexpected reply {other:?}"),
        }
    }

    let bytes = vec![6; 256];
    let key = store.write(&bytes).unwrap();
    assert_ne!(block_of(key), block);
    assert_eq!(store.stats().moved_on, 1);
    for &server in &c.servers {
        assert_eq!(read_from(&probe, server, key).as_ref(), Some(&bytes));
    }
    // The block was reported full, so it is sealed. The refused attempt left orphans
    // on the other two servers, and the seal keeps the union, so every server now
    // holds the orphan too.
    c.network.run_for(Duration::from_secs(2));
    assert!(matches!(locate(&probe, block).1, BlockState::Sealed { .. }));
    let orphan = BlockKey::from_u128(
        AllocId {
            seq: 1,
            ..AllocId::from_u128(first.as_u128())
        }
        .as_u128(),
    );
    for &server in &c.servers {
        assert_eq!(read_from(&probe, server, orphan).as_ref(), Some(&bytes));
    }
}

/// A lookup service and three block servers, each on its own thread.
struct ThreadCluster {
    network: LocalNetwork,
    lookup: Option<JoinHandle<LookupService>>,
    servers: Vec<JoinHandle<BlockServer>>,
    // Last, so it is removed after the threads have stopped.
    _dir: TempDir,
}

const SERVER_IDS: [NodeId; 3] = [NodeId(1), NodeId(2), NodeId(3)];

impl ThreadCluster {
    fn new(name: &str) -> Self {
        let dir = TempDir::new(name);
        let network = LocalNetwork::new();
        let tick = Duration::from_millis(5);
        let lookup = LookupService::open(
            dir.sub("lookup"),
            LookupConfig {
                heartbeat_timeout: Duration::from_secs(5),
                sync_journal: false,
                ..LookupConfig::default()
            },
        )
        .unwrap();
        let lookup = network.spawn(NodeId::LOOKUP, lookup, tick);
        let config = BlockServerConfig {
            soft_limit: 4096,
            hard_limit: 6144,
            max_allocation: 1024,
            sync_writes: false,
            heartbeat_interval: Duration::from_millis(20),
            ..BlockServerConfig::default()
        };
        let servers = SERVER_IDS
            .iter()
            .map(|&id| {
                let server = BlockServer::open(
                    dir.sub(&format!("server-{}", id.0)),
                    config.clone(),
                    NodeId::LOOKUP,
                )
                .unwrap();
                network.spawn(id, server, tick)
            })
            .collect();
        let cluster = Self {
            network,
            lookup: Some(lookup),
            servers,
            _dir: dir,
        };
        cluster.wait_for_servers();
        cluster
    }

    fn client(&self, id: u64, cache_budget: usize) -> ClusterBlockStore<LocalEndpoint> {
        let config = ClientConfig {
            request_timeout: Duration::from_secs(2),
            cache_budget,
            ..ClientConfig::default()
        };
        ClusterBlockStore::new(self.network.endpoint(NodeId(id)), NodeId::LOOKUP, config)
    }

    /// Waits until the servers have registered, so that blocks can be placed.
    fn wait_for_servers(&self) {
        let mut probe = self.client(999, 0);
        for _ in 0..500 {
            match probe.write(b"probe") {
                Ok(_) => return,
                Err(BlockStoreError::Unavailable) => std::thread::sleep(Duration::from_millis(10)),
                Err(err) => panic!("{err}"),
            }
        }
        panic!("the servers never registered");
    }
}

impl Drop for ThreadCluster {
    fn drop(&mut self) {
        self.network.close(NodeId::LOOKUP);
        for id in SERVER_IDS {
            self.network.close(id);
        }
        if let Some(lookup) = self.lookup.take() {
            let _ = lookup.join();
        }
        for server in self.servers.drain(..) {
            let _ = server.join();
        }
    }
}

#[test]
fn clients_on_threads_write_at_once_and_read_everything_back() {
    let cluster = ThreadCluster::new("threads_clients");
    let writers: Vec<JoinHandle<Written>> = (0..4u64)
        .map(|t| {
            let mut store = cluster.client(100 + t, 1 << 20);
            std::thread::spawn(move || {
                let mut rng = Rng::new(t);
                (0..100)
                    .map(|_| {
                        let n = 1 + rng.below(300) as usize;
                        let bytes = rng.bytes(n);
                        (store.write(&bytes).unwrap(), bytes)
                    })
                    .collect()
            })
        })
        .collect();
    let written: Vec<(BlockKey, Vec<u8>)> = writers
        .into_iter()
        .flat_map(|w| w.join().unwrap())
        .collect();

    let reader = cluster.client(200, 0);
    let mut clients_per_block: BTreeMap<u64, BTreeSet<u32>> = BTreeMap::new();
    for (key, bytes) in &written {
        assert_eq!(reader.read(*key).as_ref(), Ok(bytes));
        let id = AllocId::from_u128(key.as_u128());
        clients_per_block
            .entry(id.block_id)
            .or_default()
            .insert(id.client_id);
    }
    let mut keys: Vec<u128> = written.iter().map(|(k, _)| k.as_u128()).collect();
    keys.sort_unstable();
    keys.dedup();
    assert_eq!(keys.len(), 400);
    assert!(clients_per_block.len() > 4, "{clients_per_block:?}");
    assert!(clients_per_block.values().any(|c| c.len() > 1));
}

#[test]
fn a_btree_runs_on_threads() {
    let cluster = ThreadCluster::new("threads_btree");
    let config = BTreeConfig::new(64, 8);
    let mut rng = Rng::new(9);
    let records: Vec<Vec<u8>> = (0..12)
        .map(|_| {
            let n = 1 + rng.below(2000) as usize;
            rng.bytes(n)
        })
        .collect();

    let mut tree = BTree::with_config(cluster.client(300, 1 << 20), config.clone()).unwrap();
    for (key, bytes) in records.iter().enumerate() {
        tree.write(RecordKey::from_u128(key as u128), 0, bytes)
            .unwrap();
    }
    let first = tree.flush().unwrap();
    tree.replace(RecordKey::from_u128(3), 10, 20, b"replaced")
        .unwrap();
    tree.flush().unwrap();
    let root = tree.root();
    drop(tree);

    // A client with no cache reads the whole tree from the servers.
    let tree = BTree::open(cluster.client(301, 0), root, config).unwrap();
    tree.verify().unwrap();
    for (key, bytes) in records.iter().enumerate() {
        let mut want = bytes.clone();
        if key == 3 {
            want.splice(10..30, b"replaced".iter().copied());
        }
        let key = RecordKey::from_u128(key as u128);
        assert_eq!(tree.record_len(key).unwrap(), want.len() as u64);
        assert_eq!(tree.read(key, 0, want.len() as u64).unwrap(), want);
        assert_eq!(
            tree.read_at(first, key, 0, bytes.len() as u64).unwrap(),
            *bytes
        );
    }
    tree.verify_at(first).unwrap();
}
