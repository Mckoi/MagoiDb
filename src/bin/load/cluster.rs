//! The cluster the scenarios run against: a lookup service, `--servers` block servers
//! (three by default) and, for commits, as many partition servers, each on a thread of
//! its own.

use std::collections::BTreeSet;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use magoidb::block_server::{BlockServer, BlockServerConfig};
use magoidb::block_store::{
    BlockKey, BlockStore, BlockStoreError, ClientConfig, ClusterBlockStore,
};
use magoidb::lookup::LookupService;
use magoidb::partition::{
    LocalHost, PartitionClient, PartitionClientConfig, PartitionServer, PartitionServerConfig,
};
use magoidb::reclaim::{ReclaimConfig, Space, Sweeper};
use magoidb::service::{RunCounters, RunSettings, RunStats};
use magoidb::transport::{Endpoint, LocalEndpoint, LocalNetwork};
use magoidb::wire::{AllocId, BlockState, Message, NodeId, decode_frame, encode_frame};

use crate::Result;
use crate::options::Options;

/// The lookup service's address is `NodeId::LOOKUP`; block servers are 1 to
/// `--servers`.
const FIRST_PARTITION_SERVER: u64 = 500;
const FIRST_SWEEPER: u64 = 5000;
const FIRST_CLIENT: u64 = 10_000;
const TICK: Duration = Duration::from_millis(10);

trait Joinable: Send {
    fn wait(self: Box<Self>);
}

impl<T: Send> Joinable for JoinHandle<T> {
    fn wait(self: Box<Self>) {
        let _ = JoinHandle::join(*self);
    }
}

struct Running {
    name: String,
    id: NodeId,
    stats: RunStats,
    thread: Box<dyn Joinable>,
}

/// A lookup service, `--servers` block servers and, if asked for, partition servers,
/// each on its own thread, in `dir`.
pub(crate) struct Cluster {
    network: LocalNetwork,
    dir: PathBuf,
    /// Whether `dir` is removed when the cluster stops.
    temporary: bool,
    services: Vec<Running>,
    next_node: AtomicU64,
    /// The sweeper, with `--sweep`. It is stopped before the services.
    sweeper: Option<Sweeper>,
    /// Whether each service's syncs run on a sync thread (`--sync-thread`).
    sync_thread: bool,
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

impl Cluster {
    /// A cluster in a new directory under `--dir`, removed when it stops.
    pub(crate) fn temporary(options: &Options, partition_servers: u64) -> Result<Self> {
        let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = options
            .dir
            .join(format!("db-load-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self::start(dir, true, options, partition_servers)
    }

    pub(crate) fn start(
        dir: PathBuf,
        temporary: bool,
        options: &Options,
        partition_servers: u64,
    ) -> Result<Self> {
        let sync = options.sync;
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let mut cluster = Cluster {
            network: LocalNetwork::new(),
            dir,
            temporary,
            services: Vec::new(),
            sweeper: None,
            next_node: AtomicU64::new(FIRST_CLIENT),
            sync_thread: options.sync_thread,
        };
        let io = |what: &str, e: io::Error| format!("opening {what}: {e}");
        let lookup = LookupService::open(cluster.dir.join("lookup"), options.lookup_config())
            .map_err(|e| io("the lookup service", e))?;
        // Every block server reads its open files and its sealed files' metadata when
        // it opens, so they open together, and only then start, so that the lookup
        // service does not hear from some long before the others.
        // One host, so that every worker gets an address of its own.
        let host = LocalHost::new(cluster.network.clone());
        type Opened = std::result::Result<BlockServer<LocalHost>, io::Error>;
        let servers: Vec<(String, Opened)> = std::thread::scope(|scope| {
            let opening: Vec<_> = (1..=options.servers as u64)
                .map(|i| {
                    let name = format!("block-{i}");
                    let dir = cluster.dir.join(&name);
                    let config = BlockServerConfig {
                        sync_writes: sync,
                        scrub_rate: options.scrub_rate,
                        read_workers: options.read_workers,
                        ..BlockServerConfig::default()
                    };
                    let host = host.clone();
                    (
                        name,
                        scope.spawn(move || BlockServer::open(dir, config, NodeId::LOOKUP, host)),
                    )
                })
                .collect();
            opening
                .into_iter()
                .map(|(name, t)| (name, t.join().expect("opening a block server panicked")))
                .collect()
        });
        let mut opened = Vec::new();
        for (name, server) in servers {
            opened.push((name.clone(), server.map_err(|e| io(&name, e))?));
        }
        cluster.add("lookup", NodeId::LOOKUP, lookup);
        for (i, (name, server)) in (1..).zip(opened) {
            cluster.add(&name, NodeId(i), server);
        }
        if partition_servers > 0 {
            for i in 0..partition_servers {
                let name = format!("partition-{i}");
                let id = NodeId(FIRST_PARTITION_SERVER + i);
                let server = PartitionServer::open(
                    cluster.dir.join(&name),
                    PartitionServerConfig {
                        sync_log: sync,
                        ..PartitionServerConfig::default()
                    },
                    id,
                    NodeId::LOOKUP,
                    host.clone(),
                    magoidb::model::registry(),
                )
                .map_err(|e| io(&name, e))?;
                cluster.add(&name, id, server);
            }
        }
        cluster.wait_for_block_servers()?;
        if let Some(look_every) = options.sweep {
            cluster.start_sweeper(look_every)?;
        }
        Ok(cluster)
    }

    fn start_sweeper(&mut self, look_every: Duration) -> Result<()> {
        let config = ReclaimConfig {
            look_every,
            ..ReclaimConfig::default()
        };
        let sweeper = Sweeper::start(
            &self.network,
            NodeId(FIRST_SWEEPER),
            &self.dir.join("reclaim"),
            &config,
            &ClientConfig::default(),
            &PartitionClientConfig::default(),
        );
        self.sweeper = Some(sweeper.map_err(|e| format!("starting the sweeper: {e}"))?);
        Ok(())
    }

    /// How many versions the sweeper has not looked at yet, and how long it takes to look at
    /// them now that nothing else runs. `None` without a sweeper.
    pub(crate) fn sweeper_lag(&self, partitions: usize) -> Result<Option<String>> {
        let Some(sweeper) = &self.sweeper else {
            return Ok(None);
        };
        let io = |e: io::Error| format!("the sweeper: {e}");
        let mut client = self.partitions();
        let mut heads = 0;
        for p in 0..partitions {
            let head = client.head(&format!("p{p}"));
            heads += head.map_err(|e| format!("head: {e}"))?.index;
        }
        let marked = |space: &Space| space.partitions.iter().map(|p| p.marked).sum::<u64>();
        let (asks, polls) = (self.endpoint(), self.endpoint());
        let behind = heads - marked(&sweeper.space(&polls, false).map_err(io)?);
        std::thread::scope(|scope| {
            let started = Instant::now();
            let whole = scope.spawn(move || sweeper.space(&asks, true));
            while marked(&sweeper.space(&polls, false).map_err(io)?) < heads {
                std::thread::sleep(Duration::from_millis(1));
            }
            let took = started.elapsed().as_secs_f64();
            whole
                .join()
                .expect("asking the sweeper panicked")
                .map_err(io)?;
            let all = started.elapsed().as_secs_f64();
            Ok(Some(format!(
                "{behind} of {heads} versions behind at the end, looked at in {took:.2} s \
                 ({:.0} a second); the sums and the check took {:.2} s more",
                behind as f64 / took,
                all - took
            )))
        })
    }

    fn add<S: magoidb::service::Service + Send + 'static>(&mut self, name: &str, id: NodeId, s: S) {
        let stats = RunStats::new();
        let settings = RunSettings {
            stats: Some(stats.clone()),
            sync_thread: self.sync_thread,
            ..RunSettings::new(TICK)
        };
        let thread = self.network.spawn_with(id, s, settings);
        self.services.push(Running {
            name: name.to_string(),
            id,
            stats,
            thread: Box::new(thread),
        });
    }

    fn endpoint(&self) -> LocalEndpoint {
        let id = self.next_node.fetch_add(1, Ordering::Relaxed);
        self.network.endpoint(NodeId(id))
    }

    /// A block client with no cache, so that every read goes to a server.
    pub(crate) fn store(&self) -> ClusterBlockStore<LocalEndpoint> {
        self.store_with(ClientConfig::default().max_in_flight)
    }

    /// A block client with no cache, whose windows are `max_in_flight` bytes.
    pub(crate) fn store_with(&self, max_in_flight: usize) -> ClusterBlockStore<LocalEndpoint> {
        let config = ClientConfig {
            cache_budget: 0,
            neighbours: false,
            max_in_flight,
            ..ClientConfig::default()
        };
        ClusterBlockStore::new(self.endpoint(), NodeId::LOOKUP, config)
    }

    pub(crate) fn partitions(&self) -> PartitionClient<LocalEndpoint> {
        PartitionClient::new(
            self.endpoint(),
            NodeId::LOOKUP,
            PartitionClientConfig::default(),
        )
    }

    /// Waits until the block servers have registered, by writing until a write works.
    fn wait_for_block_servers(&self) -> Result<()> {
        let mut probe = self.store();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match probe.write(b"probe") {
                Ok(_) => return Ok(()),
                Err(BlockStoreError::Unavailable) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => return Err(format!("the block servers did not start: {err}")),
            }
        }
    }

    /// Every service's counters, which start again from zero.
    pub(crate) fn take_counters(&self) -> Vec<(String, RunCounters)> {
        self.services
            .iter()
            .map(|s| (s.name.clone(), s.stats.take()))
            .collect()
    }

    pub(crate) fn reset_counters(&self) {
        self.take_counters();
    }

    /// The state of every block the lookup service knows, by id: ids are issued from 1
    /// in turn, so the first one it does not know ends them.
    pub(crate) fn all_block_states(&self) -> Result<Vec<(u64, BlockState)>> {
        let probe = self.endpoint();
        let mut states = Vec::new();
        for block_id in 1.. {
            match ask(
                &probe,
                NodeId::LOOKUP,
                block_id,
                &Message::Locate { block_id },
            ) {
                Some(Message::Located { state, .. }) => states.push((block_id, state)),
                Some(Message::NotFound) => return Ok(states),
                other => return Err(format!("locating block {block_id}: {other:?}")),
            }
        }
        unreachable!("block ids end")
    }

    /// Asks the lookup service to seal `block_id`, if it is in its open pool.
    pub(crate) fn request_seal(&self, block_id: u64) {
        let probe = self.endpoint();
        probe.send(
            NodeId::LOOKUP,
            encode_frame(1, probe.id(), &Message::RequestSeal { block_id }),
        );
    }

    /// The lookup service's state of each block.
    fn block_states(&self, blocks: &BTreeSet<u64>) -> Result<Vec<BlockState>> {
        let probe = self.endpoint();
        blocks
            .iter()
            .map(|&block_id| {
                match ask(
                    &probe,
                    NodeId::LOOKUP,
                    block_id,
                    &Message::Locate { block_id },
                ) {
                    Some(Message::Located { state, .. }) => Ok(state),
                    other => Err(format!("locating block {block_id}: {other:?}")),
                }
            })
            .collect()
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        self.sweeper = None;
        // Partition servers first, which stops their workers, then the block servers,
        // then the lookup service.
        let mut services = std::mem::take(&mut self.services);
        services.reverse();
        for service in services {
            self.network.close(service.id);
            service.thread.wait();
        }
        if self.temporary {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// Sends `message` and waits up to 5 seconds for its reply.
fn ask(
    endpoint: &LocalEndpoint,
    to: NodeId,
    request_id: u64,
    message: &Message,
) -> Option<Message> {
    endpoint.send(to, encode_frame(request_id, endpoint.id(), message));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let left = deadline.checked_duration_since(Instant::now())?;
        let (from, frame) = endpoint.recv(left)?;
        match decode_frame(&frame) {
            Ok(frame) if from == to && frame.request_id == request_id => {
                return Some(frame.message);
            }
            _ => {}
        }
    }
}

fn blocks_of(keys: &[BlockKey]) -> BTreeSet<u64> {
    keys.iter()
        .map(|k| AllocId::from_u128(k.as_u128()).block_id)
        .collect()
}

pub(crate) fn describe_blocks(cluster: &Cluster, keys: &[BlockKey]) -> Result<String> {
    let blocks = blocks_of(keys);
    let states = cluster.block_states(&blocks)?;
    let sealed: BTreeSet<u64> = blocks
        .iter()
        .zip(&states)
        .filter(|(_, s)| matches!(s, BlockState::Sealed { .. }))
        .map(|(&b, _)| b)
        .collect();
    let in_sealed = keys
        .iter()
        .filter(|k| sealed.contains(&AllocId::from_u128(k.as_u128()).block_id))
        .count();
    Ok(format!(
        "{} blocks, {} of them sealed, holding {:.0}% of the allocations",
        blocks.len(),
        sealed.len(),
        100.0 * in_sealed as f64 / keys.len().max(1) as f64
    ))
}
