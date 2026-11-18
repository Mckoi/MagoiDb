//! Helpers shared by the tests of every module: a seeded generator, temporary
//! directories and a simulated cluster.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::block_server::{BlockServer, BlockServerConfig};
use crate::block_store::{BlockKey, ClientConfig, ClusterBlockStore};
use crate::lookup::{LookupConfig, LookupService};
use crate::transport::Endpoint;
use crate::transport::sim::{SimConfig, SimEndpoint, SimNetwork};
use crate::wire::chunk::{self, Codec};
use crate::wire::{AllocId, BlockState, Message, NodeId, crc32c, decode_frame, encode_frame};

/// splitmix64: a small seeded generator, since the crate has no dependencies.
#[derive(Debug, Clone)]
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A value in `0..n`, or 0 when `n` is 0.
    pub(crate) fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }

    /// A value in `0..=n`.
    pub(crate) fn upto(&mut self, n: u64) -> u64 {
        self.below(n + 1)
    }

    /// Whether an event with odds of one in `n` happens. Never when `n` is 0.
    pub(crate) fn one_in(&mut self, n: u64) -> bool {
        n != 0 && self.below(n) == 0
    }

    /// Random bytes, never zero, so stray zeros from holes show up.
    pub(crate) fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| (self.next() % 255) as u8 + 1).collect()
    }

    /// Up to `max` random bytes.
    pub(crate) fn bytes_upto(&mut self, max: u64) -> Vec<u8> {
        let n = self.upto(max) as usize;
        self.bytes(n)
    }
}

/// A directory under the system's temporary directory, removed with everything in it
/// when dropped. Anything holding a file inside it must be dropped first.
#[derive(Debug)]
pub(crate) struct TempDir(PathBuf);

impl TempDir {
    pub(crate) fn new(name: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("db-test-{}-{n}-{name}", std::process::id()));
        // A directory left by an earlier run with the same process id.
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create a temporary directory");
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    /// A subdirectory, created if missing.
    pub(crate) fn sub(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::create_dir_all(&path).expect("create a temporary subdirectory");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// How often services tick on a simulated network.
pub(crate) const TICK: Duration = Duration::from_millis(25);

/// The tiny block limits the plan suggests for tests.
pub(crate) fn tiny_server_config() -> BlockServerConfig {
    BlockServerConfig {
        soft_limit: 1024,
        hard_limit: 1536,
        max_allocation: 256,
        chunk_size: 128,
        max_open_age: Duration::from_secs(60),
        sync_writes: false,
        heartbeat_interval: Duration::from_millis(100),
        retry_interval: Duration::from_millis(100),
    }
}

/// A lookup service config for simulated networks: no syncing, a server is lost
/// after ten missed heartbeats, and a seal waits 2 seconds for silent servers.
pub(crate) fn sim_lookup_config() -> LookupConfig {
    LookupConfig {
        heartbeat_timeout: Duration::from_millis(1000),
        seal_timeout: Duration::from_secs(2),
        retry_interval: Duration::from_millis(100),
        sync_journal: false,
        ..LookupConfig::default()
    }
}

/// A client config for simulated networks, where a round trip takes at most 12 ms.
pub(crate) fn sim_client_config() -> ClientConfig {
    ClientConfig {
        request_timeout: Duration::from_millis(50),
        ..ClientConfig::default()
    }
}

/// A lookup service and block servers on a [`SimNetwork`], each with a directory
/// under one temporary directory.
pub(crate) struct SimCluster {
    pub(crate) network: SimNetwork,
    /// The block servers' addresses: server `i` is `NodeId(i + 1)`.
    pub(crate) servers: Vec<NodeId>,
    server_config: BlockServerConfig,
    lookup_config: LookupConfig,
    next_node: u64,
    // Last, so it is removed after the services above have closed their files.
    dir: TempDir,
}

impl SimCluster {
    /// Starts the services and runs the network for a second of simulated time, so
    /// that every server has registered.
    pub(crate) fn new(
        name: &str,
        sim: SimConfig,
        servers: usize,
        server_config: BlockServerConfig,
        lookup_config: LookupConfig,
    ) -> Self {
        let cluster = Self {
            network: SimNetwork::new(sim),
            servers: (1..=servers as u64).map(NodeId).collect(),
            server_config,
            lookup_config,
            next_node: 1000,
            dir: TempDir::new(name),
        };
        cluster.start_lookup();
        for i in 0..servers {
            cluster.start_server(i);
        }
        cluster.network.run_for(Duration::from_secs(1));
        cluster
    }

    pub(crate) fn server_dir(&self, i: usize) -> PathBuf {
        self.dir.path().join(format!("server-{i}"))
    }

    /// Starts server `i` from its directory.
    pub(crate) fn start_server(&self, i: usize) {
        let server = BlockServer::open(
            self.server_dir(i),
            self.server_config.clone(),
            NodeId::LOOKUP,
        )
        .expect("open a block server");
        self.network.add_service(self.servers[i], server, TICK);
    }

    pub(crate) fn stop_server(&self, i: usize) {
        self.network.stop(self.servers[i]);
    }

    /// Starts the lookup service from its journal.
    pub(crate) fn start_lookup(&self) {
        let lookup =
            LookupService::open(self.dir.path().join("lookup"), self.lookup_config.clone())
                .expect("open the lookup service");
        self.network.add_service(NodeId::LOOKUP, lookup, TICK);
    }

    pub(crate) fn stop_lookup(&self) {
        self.network.stop(NodeId::LOOKUP);
    }

    /// An endpoint at a new address.
    pub(crate) fn endpoint(&mut self) -> SimEndpoint {
        self.next_node += 1;
        self.network.endpoint(NodeId(self.next_node))
    }

    /// A new client.
    pub(crate) fn client(&mut self, config: ClientConfig) -> ClusterBlockStore<SimEndpoint> {
        ClusterBlockStore::new(self.endpoint(), NodeId::LOOKUP, config)
    }
}

impl Drop for SimCluster {
    fn drop(&mut self) {
        // Close every file before the directory is removed.
        self.stop_lookup();
        for i in 0..self.servers.len() {
            self.stop_server(i);
        }
    }
}

/// The block an allocation key is in.
pub(crate) fn block_of(key: BlockKey) -> u64 {
    AllocId::from_u128(key.as_u128()).block_id
}

/// Sends one request from `endpoint` and waits for its reply, sending it again every
/// 200 ms of simulated time, up to ten times.
pub(crate) fn ask(endpoint: &SimEndpoint, to: NodeId, message: Message) -> Message {
    // Its own id, so that a late or repeated reply to an earlier request is not taken
    // for this one's.
    static NEXT: AtomicU64 = AtomicU64::new(1 << 40);
    let request = NEXT.fetch_add(1, Ordering::Relaxed);
    for _ in 0..10 {
        endpoint.send(to, encode_frame(request, endpoint.id(), &message));
        while let Some((_, frame)) = endpoint.recv(Duration::from_millis(200)) {
            let frame = decode_frame(&frame).unwrap();
            if frame.request_id == request {
                return frame.message;
            }
        }
    }
    panic!("no reply to {message:?} from {to}");
}

/// Reads an allocation straight from one server, without its neighbours.
pub(crate) fn read_from(endpoint: &SimEndpoint, server: NodeId, key: BlockKey) -> Option<Vec<u8>> {
    let message = Message::Read {
        alloc_id: key.as_u128(),
        neighbours: false,
    };
    match ask(endpoint, server, message) {
        Message::Allocation { bytes, .. } => Some(bytes),
        Message::NotFound => None,
        other => panic!("unexpected reply {other:?}"),
    }
}

/// Reads the chunk holding an allocation straight from one server, and returns every
/// allocation in it, or `None` if the server does not have it.
pub(crate) fn chunk_from(
    endpoint: &SimEndpoint,
    server: NodeId,
    key: BlockKey,
) -> Option<Vec<(u64, Vec<u8>)>> {
    let message = Message::Read {
        alloc_id: key.as_u128(),
        neighbours: true,
    };
    match ask(endpoint, server, message) {
        Message::Chunk {
            codec,
            raw_length,
            checksum,
            bytes,
            ..
        } => {
            assert_eq!(crc32c(&bytes), checksum);
            let codec = Codec::from_u8(codec).unwrap();
            let raw = codec.decompress(&bytes, raw_length as usize).unwrap();
            Some(chunk::decode(&raw).unwrap())
        }
        Message::NotFound => None,
        other => panic!("unexpected reply {other:?}"),
    }
}

/// A block's server set and state, from the lookup service.
pub(crate) fn locate(endpoint: &SimEndpoint, block_id: u64) -> (Vec<NodeId>, BlockState) {
    match ask(endpoint, NodeId::LOOKUP, Message::Locate { block_id }) {
        Message::Located { servers, state, .. } => (servers, state),
        other => panic!("unexpected reply {other:?}"),
    }
}
