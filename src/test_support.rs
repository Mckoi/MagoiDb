//! Helpers shared by the tests of every module: a seeded generator, temporary
//! directories, a simulated cluster, and the client API on one.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::block_server::{BlockServer, BlockServerConfig};
use crate::block_store::{BlockKey, ClientConfig, ClusterBlockStore};
use crate::engine::{
    self, Connector, Engine, Head, Partition, RecordKey, Settings, Shape, TreeCaps,
};
use crate::lookup::{LookupConfig, LookupService};
use crate::model::tables::Value;
use crate::model::{Backoff, named, tables, worth_another_attempt};
use crate::partition::{
    PartitionClient, PartitionClientConfig, PartitionServer, PartitionServerConfig, Registry,
};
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

/// The odds, after each delivery or tick, that the model tests crash the service.
pub(crate) const CRASH_ONE_IN: u64 = 4000;

/// The odds the model tests' runs in the single shape crash a service: higher, since
/// there are fewer services to crash, and a run must crash often enough that a write
/// acknowledged before its sync is caught (`DB_BREAK_HOLD_RULE`).
pub(crate) const SINGLE_CRASH_ONE_IN: u64 = 500;

/// The tiny block limits the plan suggests for tests.
pub(crate) fn tiny_server_config() -> BlockServerConfig {
    BlockServerConfig {
        soft_limit: 1024,
        hard_limit: 1536,
        max_allocation: 256,
        chunk_size: 128,
        sync_writes: false,
        heartbeat_interval: Duration::from_millis(100),
        retry_interval: Duration::from_millis(100),
        // Small, so that tests close and open sealed files again.
        max_open_files: 2,
        disk_timeout: Duration::from_secs(1),
        scrub_rate: BlockServerConfig::default().scrub_rate,
        // Few, so that reads from several clients at once wait for a worker.
        read_workers: 2,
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
        max_open_age: Duration::from_secs(60),
        // A line that moves adds entries to the logs, which most tests count.
        unfinished_for: None,
        ..LookupConfig::default()
    }
}

/// `config` with lines that move within seconds. A block is sealed after a second, and what
/// was written to it can be committed for three seconds more.
pub(crate) fn with_quick_lines(config: LookupConfig) -> LookupConfig {
    LookupConfig {
        max_open_age: Duration::from_secs(1),
        unfinished_for: Some(Duration::from_secs(3)),
        line_every: Duration::from_secs(1),
        ..config
    }
}

/// [`sim_lookup_config`] for the single shape, as [`LocalConfig::single`] makes it:
/// one copy of each block, one member for each partition, and a heartbeat timeout out
/// of reach, so that no server is ever taken as lost.
///
/// [`LocalConfig::single`]: crate::engine::LocalConfig::single
pub(crate) fn single_lookup_config() -> LookupConfig {
    let single = crate::engine::LocalConfig::single().lookup;
    LookupConfig {
        replication: single.replication,
        partition_replication: single.partition_replication,
        heartbeat_timeout: single.heartbeat_timeout,
        ..sim_lookup_config()
    }
}

/// A client config for simulated networks, where a round trip takes at most 12 ms.
/// Its windows are the gap between the soft and hard limits of
/// [`tiny_server_config`], as the defaults are.
pub(crate) fn sim_client_config() -> ClientConfig {
    ClientConfig {
        request_timeout: Duration::from_millis(50),
        max_in_flight: 512,
        ..ClientConfig::default()
    }
}

/// A partition server config for simulated networks: tiny `Append` batches, bases
/// that age in five seconds, a log that moves entries out once it holds eight, and a
/// worker block client as quick as a test client.
pub(crate) fn sim_partition_config() -> PartitionServerConfig {
    PartitionServerConfig {
        heartbeat_interval: Duration::from_millis(100),
        retry_interval: Duration::from_millis(100),
        sync_log: false,
        max_base_age: Duration::from_secs(5),
        max_queue: 64,
        evaluate_timeout: Duration::from_secs(2),
        max_between: crate::partition::MAX_BETWEEN,
        append_batch: 2,
        log_tail: 4,
        worker_memory_budget: 1 << 20,
        worker_cache_budget: 64 << 10,
        worker_request_timeout: Duration::from_millis(50),
    }
}

/// A partition client config for simulated networks.
pub(crate) fn sim_partition_client_config() -> PartitionClientConfig {
    PartitionClientConfig {
        request_timeout: Duration::from_millis(200),
        commit_timeout: Duration::from_secs(10),
    }
}

/// The address of partition server `i`.
pub(crate) fn partition_server_id(i: usize) -> NodeId {
    NodeId(500 + i as u64)
}

/// A lookup service and block servers on a [`SimNetwork`], each with a directory
/// under one temporary directory.
pub(crate) struct SimCluster {
    pub(crate) network: SimNetwork,
    /// The block servers' addresses: server `i` is `NodeId(i + 1)`.
    pub(crate) servers: Vec<NodeId>,
    /// The partition servers' addresses: server `i` is `NodeId(500 + i)`.
    pub(crate) partition_servers: Vec<NodeId>,
    server_config: BlockServerConfig,
    lookup_config: LookupConfig,
    pub(crate) partition_config: PartitionServerConfig,
    /// The merge functions every partition server starts with.
    pub(crate) registry: Registry<ClusterBlockStore<SimEndpoint>>,
    next_node: u64,
    /// The next address a [`SimConnector`] of this cluster gives out.
    connector_addresses: Arc<AtomicU64>,
    /// The addresses its connectors have released, in order.
    released: Arc<Mutex<Vec<NodeId>>>,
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
        Self::in_dir(
            TempDir::new(name),
            sim,
            servers,
            server_config,
            lookup_config,
        )
    }

    /// [`new`](Self::new) in `dir`, starting each service from what its directory
    /// already holds: `lookup`, `server-i` for the block server at `1 + i`, and, once
    /// added, `partition-i` for the partition server at `500 + i`.
    pub(crate) fn in_dir(
        dir: TempDir,
        sim: SimConfig,
        servers: usize,
        server_config: BlockServerConfig,
        lookup_config: LookupConfig,
    ) -> Self {
        let cluster = Self {
            network: SimNetwork::new(sim),
            servers: (1..=servers as u64).map(NodeId).collect(),
            partition_servers: Vec::new(),
            server_config,
            lookup_config,
            partition_config: sim_partition_config(),
            registry: crate::model::registry(),
            next_node: 1000,
            connector_addresses: Arc::new(AtomicU64::new(FIRST_CONNECTOR_ADDRESS)),
            released: Arc::new(Mutex::new(Vec::new())),
            dir,
        };
        cluster.start_lookup();
        for i in 0..servers {
            cluster.start_server(i);
        }
        cluster.network.run_for(Duration::from_secs(1));
        cluster
    }

    /// A cluster of `shape`: its block servers, with `lookup_config`'s two
    /// replication counts set to the shape's, then its partition servers.
    pub(crate) fn with_shape(
        name: &str,
        sim: SimConfig,
        shape: Shape,
        server_config: BlockServerConfig,
        lookup_config: LookupConfig,
    ) -> Self {
        let lookup_config = LookupConfig {
            replication: shape.replication,
            partition_replication: shape.partition_replication,
            ..lookup_config
        };
        let mut cluster = Self::new(name, sim, shape.block_servers, server_config, lookup_config);
        if shape.partition_servers > 0 {
            cluster.add_partition_servers(shape.partition_servers);
        }
        cluster
    }

    /// The directory the services' directories are in.
    pub(crate) fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// Stops every service, keeping their files, and keeps the directory.
    pub(crate) fn stop_all(&self) {
        self.stop_lookup();
        for i in 0..self.servers.len() {
            self.stop_server(i);
        }
        for i in 0..self.partition_servers.len() {
            self.stop_partition_server(i);
        }
    }

    pub(crate) fn server_dir(&self, i: usize) -> PathBuf {
        self.dir.path().join(format!("server-{i}"))
    }

    /// Starts server `i` from its directory. If the network crashes it, it starts again
    /// from its files.
    pub(crate) fn start_server(&self, i: usize) {
        let dir = self.server_dir(i);
        let config = self.server_config.clone();
        let host = self.network.host();
        let open_dir = dir.clone();
        self.network
            .add_restartable(self.servers[i], TICK, dir, move || {
                let server =
                    BlockServer::open(&open_dir, config.clone(), NodeId::LOOKUP, host.clone())
                        .expect("open a block server");
                Box::new(server)
            });
    }

    pub(crate) fn stop_server(&self, i: usize) {
        self.network.stop(self.servers[i]);
    }

    /// Starts the lookup service from its journal. If the network crashes it, it starts
    /// again from its journal.
    pub(crate) fn start_lookup(&self) {
        let dir = self.dir.path().join("lookup");
        let config = self.lookup_config.clone();
        let open_dir = dir.clone();
        self.network
            .add_restartable(NodeId::LOOKUP, TICK, dir, move || {
                let lookup = LookupService::open(&open_dir, config.clone())
                    .expect("open the lookup service");
                Box::new(lookup)
            });
    }

    pub(crate) fn stop_lookup(&self) {
        self.network.stop(NodeId::LOOKUP);
    }

    /// Starts `n` partition servers, and runs the network for a second of simulated
    /// time so that each has registered.
    pub(crate) fn add_partition_servers(&mut self, n: usize) {
        for _ in 0..n {
            let i = self.partition_servers.len();
            self.partition_servers.push(partition_server_id(i));
            self.start_partition_server(i);
        }
        self.network.run_for(Duration::from_secs(1));
    }

    pub(crate) fn partition_server_dir(&self, i: usize) -> PathBuf {
        self.dir.path().join(format!("partition-{i}"))
    }

    /// Starts partition server `i` from its directory. If the network crashes it, it
    /// starts again from its logs.
    pub(crate) fn start_partition_server(&self, i: usize) {
        let id = self.partition_servers[i];
        let dir = self.partition_server_dir(i);
        let config = self.partition_config.clone();
        let host = self.network.host();
        let registry = self.registry.clone();
        let open_dir = dir.clone();
        self.network.add_restartable(id, TICK, dir, move || {
            let server = PartitionServer::open(
                &open_dir,
                config.clone(),
                id,
                NodeId::LOOKUP,
                host.clone(),
                registry.clone(),
            )
            .expect("open a partition server");
            Box::new(server)
        });
    }

    /// Stops partition server `i`, and with it its workers.
    pub(crate) fn stop_partition_server(&self, i: usize) {
        self.network.stop(self.partition_servers[i]);
    }

    /// A new partition client.
    pub(crate) fn partition_client(&mut self) -> PartitionClient<SimEndpoint> {
        PartitionClient::new(
            self.endpoint(),
            NodeId::LOOKUP,
            sim_partition_client_config(),
        )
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

    /// A [`Engine`] over this cluster. Every one of this cluster's handles gives out
    /// addresses from one counter.
    pub(crate) fn engine(&self, settings: Settings) -> Engine<SimConnector> {
        let connector = SimConnector {
            network: self.network.clone(),
            next: Arc::clone(&self.connector_addresses),
            released: Arc::clone(&self.released),
        };
        Engine::with_connector(connector, settings)
    }

    /// The addresses this cluster's connectors have released, in order.
    pub(crate) fn released(&self) -> Vec<NodeId> {
        self.released
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Leaves of 16 bytes and branches of 4 entries, the caps the client API's tests and
/// the collections' use: every root fits a tiny allocation, and a record of more than a
/// few bytes spans several leaves and levels.
pub(crate) fn client_caps() -> TreeCaps {
    TreeCaps {
        max_leaf_size: 16,
        max_branch_entries: 4,
        max_root_entries: 4,
    }
}

pub(crate) fn rk(n: u128) -> RecordKey {
    RecordKey::from_u128(n)
}

/// The commit loop the tests use, made of the model library's parts as
/// `docs/data-model-plan.md` section 11 says a model writes one, with `transact`'s old
/// rules: runs `f` on a new `named` transaction and commits it; a rejection worth
/// another attempt runs `f` again on the new head after `backoff`'s wait, up to its
/// `max_attempts`; a commit in doubt is resumed once, and if the resume answers a
/// rejection, it was not added and is handled as any other, while one still in doubt
/// is returned. `f` never runs again while a commit's outcome is unknown, and an error
/// from `f` is returned as it is.
pub(crate) fn transact_with<C: Connector, T, E: From<engine::Error>>(
    db: &Partition<C>,
    backoff: &Backoff,
    mut f: impl FnMut(&mut named::Tx<C>) -> Result<T, E>,
) -> Result<(T, Head), E> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut tx = named::begin(db)?;
        let value = f(&mut tx)?;
        let result = match tx.commit() {
            Err(engine::Error::InDoubt(pending)) => db.resume(pending),
            other => other,
        };
        match result {
            Ok(head) => return Ok((value, head)),
            Err(engine::Error::Rejected { reason, .. })
                if backoff.another_after(attempt) && worth_another_attempt(&reason) =>
            {
                backoff.wait(db, attempt);
            }
            Err(err) => return Err(err.into()),
        }
    }
}

/// [`transact_with`] with the default backoff.
pub(crate) fn transact<C: Connector, T, E: From<engine::Error>>(
    db: &Partition<C>,
    f: impl FnMut(&mut named::Tx<C>) -> Result<T, E>,
) -> Result<(T, Head), E> {
    transact_with(db, &Backoff::default(), f)
}

/// The type of the tests' partitions that take only commits built on the head.
pub(crate) const PLAIN: &str = "plain";

/// The client API's settings on a simulated network, with a write buffer of 64 bytes.
pub(crate) fn client_settings() -> Settings {
    Settings {
        block_client: sim_client_config(),
        partition_client: sim_partition_client_config(),
        write_buffer: 64,
        ..Settings::default()
    }
}

/// Three block servers and three partition servers, each partition held by all of
/// them, for the client API. `setup` runs before the partition servers start.
pub(crate) fn client_cluster_with(name: &str, setup: impl FnOnce(&mut SimCluster)) -> SimCluster {
    client_cluster_shaped(name, Shape::whole(3, 3), setup)
}

/// A cluster of `shape` for the client API, with [`single_lookup_config`]'s heartbeat
/// timeout for a shape with one server of each kind. `setup` runs before the partition
/// servers start.
pub(crate) fn client_cluster_shaped(
    name: &str,
    shape: Shape,
    setup: impl FnOnce(&mut SimCluster),
) -> SimCluster {
    let lookup = if shape == Shape::single() {
        single_lookup_config()
    } else {
        sim_lookup_config()
    };
    let lookup = LookupConfig {
        replication: shape.replication,
        partition_replication: shape.partition_replication,
        ..lookup
    };
    let mut c = SimCluster::new(
        name,
        SimConfig::default(),
        shape.block_servers,
        tiny_server_config(),
        lookup,
    );
    setup(&mut c);
    c.add_partition_servers(shape.partition_servers);
    c
}

pub(crate) fn client_cluster(name: &str) -> SimCluster {
    client_cluster_with(name, |_| {})
}

/// [`client_cluster`] with the lines of [`with_quick_lines`], for tests of work that has
/// become too old to commit.
pub(crate) fn client_cluster_with_lines(name: &str) -> SimCluster {
    let lookup = with_quick_lines(sim_lookup_config());
    let sim = SimConfig::default();
    let mut c = SimCluster::new(name, sim, 3, tiny_server_config(), lookup);
    c.add_partition_servers(3);
    c
}

/// Runs the network until every block written so far is below its partition's line.
pub(crate) fn outlive_the_line(c: &SimCluster) {
    c.network.run_for(Duration::from_secs(10));
}

/// A partition of type `kind` with [`client_caps`], created and found.
pub(crate) fn client_partition(
    engine: &Engine<SimConnector>,
    name: &str,
    kind: &str,
) -> Partition<SimConnector> {
    engine.create_partition(name, kind, client_caps()).unwrap();
    engine.partition(name).unwrap()
}

/// A cluster, a system on it and a handle on a `tables` partition named "db", for the
/// tests of the table model and of the SQL layer. Bind all three, so that they drop in
/// reverse order.
pub(crate) fn setup_tables(
    name: &str,
) -> (SimCluster, Engine<SimConnector>, tables::Db<SimConnector>) {
    let c = client_cluster(name);
    let engine = c.engine(client_settings());
    let db = tables::Db::new(&client_partition(&engine, "db", tables::KIND)).unwrap();
    (c, engine, db)
}

/// How two values of one column are ordered in an index, written apart from the code
/// under test: NULL first; INTEGER and REAL as numbers (REAL by `total_cmp`); false
/// before true; TEXT as bytes, or for `nocase` as bytes with ASCII letters in lower case;
/// BLOB as bytes. Shared by the tests of the table model and of the SQL layer.
pub(crate) fn reference_cmp(nocase: bool, a: &Value, b: &Value) -> std::cmp::Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => std::cmp::Ordering::Equal,
        (Value::Null, _) => std::cmp::Ordering::Less,
        (_, Value::Null) => std::cmp::Ordering::Greater,
        (Value::Integer(x), Value::Integer(y)) => x.cmp(y),
        (Value::Real(x), Value::Real(y)) => x.total_cmp(y),
        (Value::Boolean(x), Value::Boolean(y)) => x.cmp(y),
        (Value::Text(x), Value::Text(y)) if nocase => x
            .to_ascii_lowercase()
            .as_bytes()
            .cmp(y.to_ascii_lowercase().as_bytes()),
        (Value::Text(x), Value::Text(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Value::Blob(x), Value::Blob(y)) => x.cmp(y),
        (a, b) => panic!("values of two types: {a:?} {b:?}"),
    }
}

/// Where a [`SimConnector`]'s addresses start: above [`SimCluster::endpoint`]'s and
/// below the simulator's hosted threads'.
const FIRST_CONNECTOR_ADDRESS: u64 = 1 << 20;

/// A [`Connector`] over a [`SimNetwork`], so that the client API runs under faults.
pub(crate) struct SimConnector {
    network: SimNetwork,
    next: Arc<AtomicU64>,
    released: Arc<Mutex<Vec<NodeId>>>,
}

impl Connector for SimConnector {
    type Endpoint = SimEndpoint;

    fn endpoint(&self) -> SimEndpoint {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.network.endpoint(NodeId(id))
    }

    fn lookup(&self) -> NodeId {
        NodeId::LOOKUP
    }

    fn release(&self, id: NodeId) {
        self.network.close(id);
        self.released
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(id);
    }
}

impl Drop for SimCluster {
    fn drop(&mut self) {
        // Close every file before the directory is removed.
        self.stop_lookup();
        for i in 0..self.servers.len() {
            self.stop_server(i);
        }
        for i in 0..self.partition_servers.len() {
            self.stop_partition_server(i);
        }
        self.network.shutdown();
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

/// The synced length of every append-only file the services write, by path.
///
/// Each service's one function that makes a file durable reports here, whether or not
/// syncing is on, so the tests can tell what a power loss may cut. It outlives the
/// services: starting one again does not reset it, and only that function moves a
/// length up.
/// Files whose syncs a test makes fail, as a disk error would.
pub(crate) mod failing_syncs {
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, MutexGuard};

    static PATHS: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

    fn paths() -> MutexGuard<'static, BTreeSet<PathBuf>> {
        PATHS.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every sync of `path` fails from now on, until `heal`.
    pub(crate) fn fail(path: &Path) {
        paths().insert(path.to_path_buf());
    }

    pub(crate) fn heal(path: &Path) {
        paths().remove(path);
    }

    pub(crate) fn contains(path: &Path) -> bool {
        paths().contains(path)
    }
}

/// The names in each directory that a power loss may still undo: the files created and
/// renamed through `service::names` since the directory was last synced.
///
/// Kept whether or not syncing is on, as `synced` is, and outliving the services too. A
/// deletion is not noted: it stays done, the worst order POSIX allows.
pub(crate) mod names {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, MutexGuard};

    use super::synced as lengths;
    use crate::service::names::dir_of;

    /// One name not yet durable.
    struct Change {
        /// The name made.
        to: PathBuf,
        /// The name it had, for a rename.
        from: Option<PathBuf>,
        /// The bytes of the file a rename replaced, and its synced length.
        replaced: Option<(Vec<u8>, Option<u64>)>,
    }

    /// The changes in each directory, the first made first.
    static CHANGES: Mutex<BTreeMap<PathBuf, Vec<Change>>> = Mutex::new(BTreeMap::new());

    fn changes() -> MutexGuard<'static, BTreeMap<PathBuf, Vec<Change>>> {
        CHANGES.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn note(change: Change) {
        let dir = dir_of(&change.to).to_path_buf();
        changes().entry(dir).or_default().push(change);
    }

    /// Notes that `path` was created.
    pub(crate) fn created(path: &Path) {
        note(Change {
            to: path.to_path_buf(),
            from: None,
            replaced: None,
        });
    }

    /// Notes that `from` was renamed to `to`, over a file that held `replaced` if
    /// there was one.
    pub(crate) fn renamed(from: &Path, to: &Path, replaced: Option<Vec<u8>>) {
        note(Change {
            to: to.to_path_buf(),
            from: Some(from.to_path_buf()),
            replaced: replaced.map(|bytes| (bytes, lengths::get(to))),
        });
    }

    /// The names in `dir` are durable.
    pub(crate) fn synced(dir: &Path) {
        changes().remove(dir);
    }

    /// The names made in `dir` that are not durable, in the order they were made.
    pub(crate) fn pending(dir: &Path) -> Vec<PathBuf> {
        changes()
            .get(dir)
            .map(|c| c.iter().map(|c| c.to.clone()).collect())
            .unwrap_or_default()
    }

    /// [`pending`], in `dir` and every directory under it.
    pub(crate) fn pending_under(dir: &Path) -> Vec<PathBuf> {
        changes()
            .iter()
            .filter(|(d, _)| d.starts_with(dir))
            .flat_map(|(_, c)| c.iter().map(|c| c.to.clone()))
            .collect()
    }

    /// Loses power over `dir` and what is under it: each name not yet durable is
    /// undone if `lost` says so, the last made first, and is durable otherwise.
    pub(crate) fn undo(dir: &Path, mut lost: impl FnMut() -> bool) {
        let mut changes = changes();
        let under: Vec<PathBuf> = changes
            .keys()
            .filter(|d| d.starts_with(dir))
            .cloned()
            .collect();
        for dir in under {
            for change in changes.remove(&dir).expect("listed above").iter().rev() {
                if lost() {
                    undo_one(change);
                }
            }
        }
    }

    /// Undoes one change. A file since deleted or renamed away stays so.
    fn undo_one(change: &Change) {
        let Some(from) = &change.from else {
            if change.to.is_dir() {
                std::fs::remove_dir_all(&change.to).expect("undo a directory's creation");
            } else if change.to.exists() {
                std::fs::remove_file(&change.to).expect("undo a file's creation");
            }
            return;
        };
        if !change.to.exists() {
            return;
        }
        std::fs::rename(&change.to, from).expect("undo a rename");
        if let Some((bytes, synced)) = &change.replaced {
            std::fs::write(&change.to, bytes).expect("put back a file renamed over");
            if let Some(len) = synced {
                lengths::set(&change.to, *len);
            }
        }
    }
}

pub(crate) mod synced {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, MutexGuard};

    static LENGTHS: Mutex<BTreeMap<PathBuf, u64>> = Mutex::new(BTreeMap::new());

    fn lengths() -> MutexGuard<'static, BTreeMap<PathBuf, u64>> {
        LENGTHS.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records that `path` is durable up to `len`.
    pub(crate) fn set(path: &Path, len: u64) {
        lengths().insert(path.to_path_buf(), len);
    }

    /// How much of `path` is known to be durable.
    pub(crate) fn get(path: &Path) -> Option<u64> {
        lengths().get(path).copied()
    }

    /// Every recorded file under `dir`, with its synced length.
    pub(crate) fn under(dir: &Path) -> Vec<(PathBuf, u64)> {
        lengths()
            .iter()
            .filter(|(path, _)| path.starts_with(dir))
            .map(|(path, &len)| (path.clone(), len))
            .collect()
    }
}

/// Rules the tests can break on purpose, to check that the model tests notice. Each is
/// set by an environment variable when the tests start, and is off otherwise.
pub(crate) mod switches {
    use std::sync::OnceLock;

    fn on(name: &str, cell: &OnceLock<bool>) -> bool {
        *cell.get_or_init(|| std::env::var_os(name).is_some())
    }

    /// `DB_BREAK_HOLD_RULE`: held messages leave as their handler returns, before any
    /// sync (`service::HeldQueue`): in the simulator, before it may crash the service.
    pub(crate) fn release_held_early() -> bool {
        static CELL: OnceLock<bool> = OnceLock::new();
        on("DB_BREAK_HOLD_RULE", &CELL)
    }

    /// `DB_BREAK_SYNC_COVER`: a held message produced while a sync is in flight waits
    /// only for that sync (`service::HeldQueue`), so it leaves with it although it
    /// follows an append that sync does not cover. With no sync in flight the rule
    /// holds, so the break changes nothing else in a run.
    pub(crate) fn break_sync_cover() -> bool {
        static CELL: OnceLock<bool> = OnceLock::new();
        on("DB_BREAK_SYNC_COVER", &CELL)
    }

    /// `DB_SKIP_SYNC_AT_OPEN`: opening an append-only file takes it as synced without
    /// syncing it.
    pub(crate) fn skip_sync_at_open() -> bool {
        static CELL: OnceLock<bool> = OnceLock::new();
        on("DB_SKIP_SYNC_AT_OPEN", &CELL)
    }

    /// `DB_SKIP_DIR_SYNC`: syncing a directory (`service::names::sync_dir`) does nothing,
    /// so a power loss may undo the names in it.
    pub(crate) fn skip_dir_sync() -> bool {
        static CELL: OnceLock<bool> = OnceLock::new();
        on("DB_SKIP_DIR_SYNC", &CELL)
    }

    /// `DB_BREAK_APPEND_HEAD_CHECK`: the record-level merge (`model::Merge::check_one`)
    /// grafts an append without checking that the head kept the base's first bytes.
    pub(crate) fn break_append_head_check() -> bool {
        static CELL: OnceLock<bool> = OnceLock::new();
        on("DB_BREAK_APPEND_HEAD_CHECK", &CELL)
    }
}

/// A [`WorkerHost`](crate::host::WorkerHost) for services that tests drive by hand,
/// which never start a worker: a block server opened with `open_inline` does its disk
/// jobs itself.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct NoHost;

impl crate::host::WorkerHost for NoHost {
    type Endpoint = crate::transport::LocalEndpoint;

    fn start(&self, _body: Box<dyn FnOnce(Self::Endpoint, Self::Endpoint) + Send>) -> NodeId {
        unreachable!("a service driven by hand starts no worker")
    }

    fn stop(&self, _worker: NodeId) {}
}
