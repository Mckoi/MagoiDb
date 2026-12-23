//! A whole system in this process, on a [`LocalNetwork`].
//!
//! Addresses are fixed, because the lookup journal and the partition logs keep them:
//! the lookup service is at 0, block server `i` at `1 + i`, partition server `i` at
//! `2^16 + i`, the sweeper just below `2^24`, and clients from `2^24` up to below `2^32`,
//! where [`LocalHost`]'s
//! worker addresses start. Each server's directory is named by its number, so a
//! restart from the same directory gives each server its files and its address back.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::shape::{self, Shape};
use super::{Connector, Engine, Error, Settings};
use crate::block_server::{BlockServer, BlockServerConfig};
use crate::block_store::ClusterBlockStore;
use crate::host::LocalHost;
use crate::lookup::{LookupConfig, LookupService};
use crate::partition::{PartitionServer, PartitionServerConfig, Registry};
use crate::reclaim::{RECLAIM_DIR, ReclaimConfig, Space, Sweeper};
use crate::service::{RunSettings, Service, names};
use crate::transport::{Endpoint, LocalEndpoint, LocalNetwork};
use crate::wire::{Message, NodeId, decode_frame, encode_frame};

pub(super) const FIRST_BLOCK_SERVER: u64 = 1;
pub(super) const FIRST_PARTITION_SERVER: u64 = 1 << 16;
/// The collector, and after it three addresses for each marker.
const COLLECTOR: u64 = FIRST_CLIENT - (1 << 16);
const FIRST_CLIENT: u64 = 1 << 24;
/// The most markers that have addresses.
const MAX_MARKERS: usize = 1 << 14;
/// Where [`LocalHost`] starts giving out worker addresses.
const CLIENTS_END: u64 = 1 << 32;

/// The name of the lock file in a system's directory.
const LOCK_FILE: &str = "magoi.lock";

/// How a system in this process is made up.
#[derive(Clone)]
pub struct LocalConfig {
    pub block_servers: usize,
    pub partition_servers: usize,
    /// The lookup service's settings, the two replication counts among them.
    pub lookup: LookupConfig,
    pub block_server: BlockServerConfig,
    pub partition_server: PartitionServerConfig,
    /// The merge functions the partition servers know, by type. The default knows
    /// none; pass [`model::registry()`](crate::model::registry) for the models of
    /// this crate.
    pub registry: Registry<ClusterBlockStore<LocalEndpoint>>,
    /// The clients' settings.
    pub settings: Settings,
    /// The settings of the sweeper, which finds out what space is still in use. Its
    /// `unfinished_for` and `sweep_every` take the place of the lookup service's
    /// `unfinished_for` and `line_every`.
    pub reclaim: ReclaimConfig,
    /// How long [`Engine::local`] waits for every server to register.
    pub start_timeout: Duration,
    /// How often each service ticks.
    pub tick: Duration,
    /// Whether every service syncs its files on a thread of its own, going on with
    /// its messages meanwhile ([`RunSettings::sync_thread`]). Off by default: on the
    /// second machine it made reads beside writers four to five times as fast, but
    /// the writes beside them a quarter to a half slower.
    pub sync_thread: bool,
}

impl Default for LocalConfig {
    /// Three block servers and three partition servers, each kind replicated three
    /// ways, every service at its defaults, syncing included, an empty registry, 20
    /// seconds to start, and no sync thread.
    fn default() -> Self {
        Self {
            block_servers: 3,
            partition_servers: 3,
            lookup: LookupConfig::default(),
            block_server: BlockServerConfig::default(),
            partition_server: PartitionServerConfig::default(),
            registry: Registry::new(),
            settings: Settings::default(),
            reclaim: ReclaimConfig::default(),
            start_timeout: Duration::from_secs(20),
            tick: Duration::from_millis(10),
            sync_thread: false,
        }
    }
}

impl LocalConfig {
    /// One block server and one partition server, one copy of each block and one
    /// member for each partition: [`default`](Self::default) with those four numbers
    /// changed, and the lookup service's `heartbeat_timeout` out of reach (`u32::MAX`
    /// seconds, about 136 years).
    ///
    /// The timeout exists so that another server can take over from one gone silent;
    /// with one server of each kind none can, and a false alarm (a disk that stalls,
    /// a process stopped in a debugger, a machine that sleeps) would seal every open
    /// block early and make the primary step down. The registry stays empty, as in the
    /// default.
    pub fn single() -> Self {
        let defaults = Self::default();
        Self {
            block_servers: 1,
            partition_servers: 1,
            lookup: LookupConfig {
                replication: 1,
                partition_replication: 1,
                heartbeat_timeout: Duration::from_secs(u64::from(u32::MAX)),
                ..defaults.lookup.clone()
            },
            ..defaults
        }
    }

    /// The config of a system of `shape`, with everything else as [`single`](Self::single)
    /// has it for the single shape, and as [`default`](Self::default) for any other. With
    /// [`shape_of`](super::shape_of) it opens a directory in the shape it records. The
    /// registry stays empty, as in both.
    pub fn of_shape(shape: Shape) -> Self {
        let base = if shape == Self::single().shape() {
            Self::single()
        } else {
            Self::default()
        };
        Self {
            block_servers: shape.block_servers,
            partition_servers: shape.partition_servers,
            lookup: LookupConfig {
                replication: shape.replication,
                partition_replication: shape.partition_replication,
                ..base.lookup.clone()
            },
            ..base
        }
    }

    /// The four numbers that say how the system is made up.
    pub fn shape(&self) -> Shape {
        Shape {
            block_servers: self.block_servers,
            partition_servers: self.partition_servers,
            replication: self.lookup.replication,
            partition_replication: self.lookup.partition_replication,
        }
    }

    /// How the runner runs each service of the system.
    pub(crate) fn run_settings(&self) -> RunSettings {
        RunSettings {
            sync_thread: self.sync_thread,
            ..RunSettings::new(self.tick)
        }
    }

    /// Refuses a config that cannot make a working system.
    fn check(&self) -> io::Result<()> {
        let refuse = |why: &str| Err(io::Error::new(io::ErrorKind::InvalidInput, why.to_string()));
        if self.block_servers < self.lookup.replication {
            return refuse("fewer block servers than the lookup service's replication");
        }
        if self.partition_servers < self.lookup.partition_replication {
            return refuse("fewer partition servers than the partition replication");
        }
        if self.block_servers as u64 >= FIRST_PARTITION_SERVER - FIRST_BLOCK_SERVER {
            return refuse("too many block servers for their addresses");
        }
        if self.partition_servers as u64 >= COLLECTOR - FIRST_PARTITION_SERVER {
            return refuse("too many partition servers for their addresses");
        }
        if self.reclaim.markers > MAX_MARKERS {
            return refuse("too many markers for their addresses");
        }
        self.reclaim.validate().or_else(refuse)?;
        if self.tick.is_zero() {
            return refuse("the tick must be longer than zero");
        }
        self.lookup.validate().or_else(refuse)
    }
}

/// The connector of a system in this process: endpoints on its [`LocalNetwork`], at
/// addresses from a counter that no other part of the system uses.
#[derive(Debug)]
pub struct LocalConnector {
    network: LocalNetwork,
    next: AtomicU64,
    /// The system's sweeper, if it has one. The engine drops the connector, and so stops the
    /// sweeper, before it stops the services.
    sweeper: Option<Sweeper>,
}

impl Connector for LocalConnector {
    type Endpoint = LocalEndpoint;

    /// A new endpoint. Addresses are never given out twice.
    ///
    /// # Panics
    ///
    /// Once every one of the 4,278,190,080 client addresses has been given out.
    fn endpoint(&self) -> LocalEndpoint {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        assert!(
            id < CLIENTS_END,
            "the system has given out every client address"
        );
        self.network.endpoint(NodeId(id))
    }

    fn lookup(&self) -> NodeId {
        NodeId::LOOKUP
    }

    fn release(&self, id: NodeId) {
        self.network.close(id);
    }
}

/// Waits for a service's thread to finish.
type Join = Box<dyn FnOnce() + Send>;

/// The services of a system in this process, stopped when it is dropped: each in turn,
/// from the last started, closing its address and waiting for its thread. Then the
/// directory's lock is released.
struct LocalSystem {
    network: LocalNetwork,
    services: Mutex<Vec<(NodeId, Join)>>,
    _lock: File,
}

impl LocalSystem {
    fn spawn<S: Service + Send + 'static>(&mut self, id: NodeId, service: S, run: &RunSettings) {
        let thread = self.network.spawn_with(id, service, run.clone());
        let join = Box::new(move || {
            // A service that panicked or stopped on a failed sync has already stopped.
            let _ = thread.join();
        });
        super::lock(&self.services).push((id, join));
    }
}

impl Drop for LocalSystem {
    fn drop(&mut self) {
        let services = std::mem::take(&mut *super::lock(&self.services));
        for (id, join) in services.into_iter().rev() {
            self.network.close(id);
            join();
        }
    }
}

/// Takes the lock on `dir`, or fails if another system holds it, in this process or
/// another.
pub(super) fn lock_dir(dir: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK_FILE))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            format!("{} is in use by another system", dir.display()),
        )),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

impl Engine<LocalConnector> {
    /// Starts a whole system in this process, in `dir`: a lookup service, block servers
    /// and partition servers, each on its own thread and in a subdirectory of its own.
    /// Starting again from the same directory recovers from the files.
    ///
    /// The directory records the [`Shape`] it was made with, in its file `magoi.shape`,
    /// written before any service starts in a directory that holds no system. A config
    /// of any other shape is refused, more servers included: only a reshape changes a
    /// system's shape (`docs/operators/operations.md`).
    ///
    /// It returns once every server has registered with the lookup service. It holds a
    /// lock on `dir` while the system runs. Every failure is an [`Error::Io`]: a config
    /// that cannot work, a directory in use, a shape that is not the directory's
    /// (`InvalidInput`), a directory that holds a system and no shape file or a damaged
    /// one (`InvalidData`), a service that cannot open its files, a directory whose names
    /// cannot be made durable, or servers that do not register within `start_timeout`.
    pub fn local(dir: impl AsRef<Path>, config: LocalConfig) -> Result<Self, Error> {
        Self::start_local(dir.as_ref(), config).map_err(Error::Io)
    }

    fn start_local(dir: &Path, config: LocalConfig) -> io::Result<Self> {
        config.check()?;
        names::create_dirs_synced(dir)?;
        let lock = lock_dir(dir)?;
        // Before the lookup service opens: it makes its subdirectory, which marks a
        // directory that holds a system.
        shape::settle(dir, config.shape())?;
        let network = LocalNetwork::new();
        // Built first, so that a failure part way stops what has started.
        let mut system = LocalSystem {
            network: network.clone(),
            services: Mutex::new(Vec::new()),
            _lock: lock,
        };
        let run = config.run_settings();
        let reclaim = &config.reclaim;
        let lookup = LookupConfig {
            unfinished_for: reclaim.enabled.then_some(reclaim.unfinished_for),
            line_every: reclaim.sweep_every,
            ..config.lookup.clone()
        };
        let lookup = LookupService::open(dir.join(shape::LOOKUP_DIR), lookup)?;
        system.spawn(NodeId::LOOKUP, lookup, &run);
        // One host, so that every worker gets an address of its own.
        let host = LocalHost::new(network.clone());
        for i in 0..config.block_servers as u64 {
            let server = BlockServer::open(
                dir.join(format!("block-{i}")),
                config.block_server.clone(),
                NodeId::LOOKUP,
                host.clone(),
            )?;
            system.spawn(NodeId(FIRST_BLOCK_SERVER + i), server, &run);
        }
        for i in 0..config.partition_servers as u64 {
            let id = NodeId(FIRST_PARTITION_SERVER + i);
            let server = PartitionServer::open(
                dir.join(format!("partition-{i}")),
                config.partition_server.clone(),
                id,
                NodeId::LOOKUP,
                host.clone(),
                config.registry.clone(),
            )?;
            system.spawn(id, server, &run);
        }
        let sweeper = if config.reclaim.enabled {
            Some(Sweeper::start(
                &network,
                NodeId(COLLECTOR),
                &dir.join(RECLAIM_DIR),
                &config.reclaim,
                &config.settings.block_client,
                &config.settings.partition_client,
            )?)
        } else {
            None
        };
        // The names of the services' directories, before anything is written for a
        // client. At every start: the last may have died before its sync.
        names::sync_dir(dir, true)?;
        let connector = LocalConnector {
            network,
            next: AtomicU64::new(FIRST_CLIENT),
            sweeper,
        };
        let engine = Self::assemble(connector, config.settings, Some(Box::new(system)));
        engine.wait_for_servers(
            config.block_servers,
            config.partition_servers,
            config.start_timeout,
        )?;
        Ok(engine)
    }

    /// What the stored bytes are used for, as the sweeper last found it. Until its first
    /// look, a minute after the start, it knows nothing.
    pub fn space(&self) -> Result<Space, Error> {
        self.ask_space(false).map_err(Error::Io)
    }

    /// Has the sweeper look at everything now, and returns what the stored bytes are used
    /// for. It reads every version it has not seen yet, and the branches of the newest one
    /// of each partition that has changed.
    pub fn space_now(&self) -> Result<Space, Error> {
        self.ask_space(true).map_err(Error::Io)
    }

    fn ask_space(&self, fresh: bool) -> io::Result<Space> {
        let connector = &self.inner.connector;
        let Some(sweeper) = &connector.sweeper else {
            let why = "the system runs without a sweeper";
            return Err(io::Error::new(io::ErrorKind::Unsupported, why));
        };
        let endpoint = connector.endpoint();
        let id = endpoint.id();
        let result = sweeper.space(&endpoint, fresh);
        drop(endpoint);
        connector.release(id);
        result
    }
}

impl<C: Connector> Engine<C> {
    /// Asks the lookup service how many servers are alive until there are `blocks`
    /// block servers and `partitions` partition servers, or `timeout` passes.
    pub(super) fn wait_for_servers(
        &self,
        blocks: usize,
        partitions: usize,
        timeout: Duration,
    ) -> io::Result<()> {
        let connector = &self.inner.connector;
        let endpoint = connector.endpoint();
        let id = endpoint.id();
        let result = count_until(&endpoint, connector.lookup(), blocks, partitions, timeout);
        drop(endpoint);
        connector.release(id);
        result
    }
}

fn count_until<E: Endpoint>(
    endpoint: &E,
    lookup: NodeId,
    blocks: usize,
    partitions: usize,
    timeout: Duration,
) -> io::Result<()> {
    const POLL: Duration = Duration::from_millis(50);
    let deadline = endpoint.now().after(timeout);
    let mut seen = (0, 0);
    let mut request = 0;
    loop {
        let now = endpoint.now();
        if now >= deadline || endpoint.is_closed() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "{} of {blocks} block servers and {} of {partitions} partition servers \
                     registered within {timeout:?}",
                    seen.0, seen.1
                ),
            ));
        }
        request += 1;
        endpoint.send(
            lookup,
            encode_frame(request, endpoint.id(), &Message::CountServers),
        );
        let until = now.after(POLL).min(deadline);
        // Waits out the poll interval whatever comes, so a quick answer that is not
        // yet enough does not ask again at once.
        loop {
            let now = endpoint.now();
            if now >= until {
                break;
            }
            let Some((from, frame)) = endpoint.recv(until.since(now)) else {
                break;
            };
            let Ok(frame) = decode_frame(&frame) else {
                continue;
            };
            if from != lookup || frame.request_id != request {
                continue;
            }
            if let Message::ServerCount {
                block_servers,
                partition_servers,
            } = frame.message
            {
                seen = (block_servers as usize, partition_servers as usize);
                if seen.0 >= blocks && seen.1 >= partitions {
                    return Ok(());
                }
            }
        }
    }
}
