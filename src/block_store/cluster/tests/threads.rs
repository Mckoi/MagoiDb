//! Clients on `LocalNetwork` threads.

use std::collections::{BTreeMap, BTreeSet};
use std::thread::JoinHandle;

use super::support::Written;
use crate::block_server::{BlockServer, BlockServerConfig};
use crate::block_store::cluster::*;
use crate::btree::{BTree, BTreeConfig, RecordKey};
use crate::host::LocalHost;
use crate::lookup::{LookupConfig, LookupService};
use crate::service::{RunCounters, RunSettings, RunStats};
use crate::test_support::{Rng, TempDir};
use crate::transport::{LocalEndpoint, LocalNetwork};

/// A lookup service and three block servers, each on its own thread.
struct ThreadCluster {
    network: LocalNetwork,
    lookup: Option<JoinHandle<(LookupService, std::io::Result<()>)>>,
    servers: Vec<JoinHandle<(BlockServer<LocalHost>, std::io::Result<()>)>>,
    /// Each block server's runner counters.
    stats: Vec<RunStats>,
    // Last, so it is removed after the threads have stopped.
    _dir: TempDir,
}

const SERVER_IDS: [NodeId; 3] = [NodeId(1), NodeId(2), NodeId(3)];

impl ThreadCluster {
    fn new(name: &str) -> Self {
        Self::with(name, false, true)
    }

    /// A cluster whose block servers sync their writes if `sync`, on a sync thread if
    /// `sync_thread`.
    fn with(name: &str, sync: bool, sync_thread: bool) -> Self {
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
            sync_writes: sync,
            heartbeat_interval: Duration::from_millis(20),
            ..BlockServerConfig::default()
        };
        let stats: Vec<RunStats> = SERVER_IDS.iter().map(|_| RunStats::new()).collect();
        let host = LocalHost::new(network.clone());
        let servers = SERVER_IDS
            .iter()
            .zip(&stats)
            .map(|(&id, stats)| {
                let server = BlockServer::open(
                    dir.sub(&format!("server-{}", id.0)),
                    config.clone(),
                    NodeId::LOOKUP,
                    host.clone(),
                )
                .unwrap();
                let settings = RunSettings {
                    stats: Some(stats.clone()),
                    sync_thread,
                    ..RunSettings::new(tick)
                };
                network.spawn_with(id, server, settings)
            })
            .collect();
        let cluster = Self {
            network,
            lookup: Some(lookup),
            servers,
            stats,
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

/// Many writers against block servers that sync, each write read back. Returns each
/// server's counters.
fn many_writers(name: &str, sync_thread: bool) -> Vec<RunCounters> {
    let cluster = ThreadCluster::with(name, true, sync_thread);
    let writers: Vec<JoinHandle<Written>> = (0..8u64)
        .map(|t| {
            let mut store = cluster.client(100 + t, 0);
            std::thread::spawn(move || {
                let mut rng = Rng::new(t);
                (0..40)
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
    for (key, bytes) in &written {
        assert_eq!(reader.read(*key).as_ref(), Ok(bytes));
    }
    let counters: Vec<_> = cluster.stats.iter().map(RunStats::snapshot).collect();
    for c in &counters {
        assert!(c.released >= c.handle_all().count() / 2, "{c:?}");
    }
    counters
}

/// With syncs on the service's thread, the writes that arrive while a server syncs
/// wait in its channel and join its next batch, so one sync answers several of them.
#[test]
fn many_writers_share_the_sync_points_of_servers_that_sync() {
    for c in many_writers("threads_synced", false) {
        assert!(c.largest_batch > 1, "{c:?}");
    }
}

/// With a sync thread, the writes that arrive while a server syncs are handled as
/// they come, and the next sync covers them all, so one sync answers several of them.
#[test]
fn many_writers_share_the_syncs_of_servers_with_a_sync_thread() {
    for c in many_writers("threads_sync_thread", true) {
        assert!(c.largest_release > 1, "{c:?}");
        assert!(c.frames_during_sync > 0, "{c:?}");
    }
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
