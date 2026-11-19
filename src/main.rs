//! A load tool for the block and partition services (`docs/service-throughput-plan.md`,
//! section 3). It runs a real cluster on `LocalNetwork` threads, in directories on
//! disk, with syncing on, and reports what clients saw and what each service's runner
//! counted.
//!
//! ```text
//! cargo run --release -- [scenario] [options]
//!
//! scenarios:
//!   all              writes, reads, seals and commits, one after another (the default)
//!   writes           N clients writing allocations of S bytes
//!   reads            reads of a data set just written, alone and during writes
//!   seals            writes while full blocks are sealed
//!   commits          commits to one partition and to several
//!   flushes          a B-tree flushed with writes in flight together, and one at a time
//!   write-data DIR   writes a data set into DIR, keeps it and exits
//!   read-data DIR    starts the cluster from DIR and reads the data set back
//!
//! options:
//!   --clients N[,N...]  client counts to run (writes, reads; first one for seals)
//!   --size BYTES        allocation size (default 4096; 65536 for seals)
//!   --batch N           allocations each client writes together (writes, seals)
//!   --seconds S         how long each measurement runs
//!   --mib M             most MiB a data set holds (and a flushed tree, default 16)
//!   --dir DIR           where temporary clusters go (default: the system temp dir)
//!   --scrub-rate BYTES  bytes a second each block server scrubs (default 16 MiB)
//!   --read-workers N    read workers on each block server (default 4; 0 reads on its
//!                       own thread)
//!   --no-sync           turns syncing off in every service
//! ```

use std::collections::BTreeSet;
use std::io;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use db::block_server::{BlockServer, BlockServerConfig};
use db::block_store::{BlockKey, BlockStore, BlockStoreError, ClientConfig, ClusterBlockStore};
use db::btree::{BTree, BTreeConfig, RecordKey};
use db::lookup::{LookupConfig, LookupService};
use db::partition::{
    CommitError, LocalHost, PartitionClient, PartitionClientConfig, PartitionError,
    PartitionServer, PartitionServerConfig, RECORDS, Registry, TreeCaps, merge, tree_config,
};
use db::service::{Histogram, RunCounters, RunSettings, RunStats};
use db::transport::{Endpoint, LocalEndpoint, LocalNetwork};
use db::wire::{AllocId, BlockState, Message, NodeId, decode_frame, encode_frame};

type Result<T> = std::result::Result<T, String>;

fn main() {
    let options = match Options::parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(why) => {
            eprintln!("{why}\n\n{}", usage());
            std::process::exit(2);
        }
    };
    if let Err(why) = options.run() {
        eprintln!("error: {why}");
        std::process::exit(1);
    }
}

fn usage() -> &'static str {
    "usage: db [all|writes|reads|seals|commits|flushes|write-data DIR|read-data DIR] \
     [--clients N[,N...]] [--size BYTES] [--batch N] [--seconds S] [--mib M] [--dir DIR] \
     [--scrub-rate BYTES] [--read-workers N] [--no-sync]"
}

// ---------------------------------------------------------------------------------
// Options

#[derive(Debug, Clone, PartialEq)]
enum Command {
    All,
    Writes,
    Reads,
    Seals,
    Commits,
    Flushes,
    WriteData(PathBuf),
    ReadData(PathBuf),
}

#[derive(Debug, Clone)]
struct Options {
    command: Command,
    clients: Option<Vec<usize>>,
    size: Option<usize>,
    batch: usize,
    seconds: Option<f64>,
    mib: Option<u64>,
    dir: PathBuf,
    sync: bool,
    scrub_rate: u64,
    read_workers: usize,
}

impl Options {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Self> {
        let mut options = Options {
            command: Command::All,
            clients: None,
            size: None,
            batch: 1,
            seconds: None,
            mib: None,
            dir: std::env::temp_dir(),
            sync: true,
            scrub_rate: BlockServerConfig::default().scrub_rate,
            read_workers: BlockServerConfig::default().read_workers,
        };
        let mut command: Option<Command> = None;
        while let Some(arg) = args.next() {
            let mut value = |name: &str| args.next().ok_or(format!("{name} needs a value"));
            match arg.as_str() {
                "--clients" => {
                    let list = value("--clients")?;
                    let counts = list
                        .split(',')
                        .map(|n| n.parse::<usize>().ok().filter(|&n| n > 0))
                        .collect::<Option<Vec<_>>>()
                        .ok_or(format!("bad --clients {list}"))?;
                    options.clients = Some(counts);
                }
                "--size" => options.size = Some(number(&value("--size")?)?),
                "--batch" => options.batch = number(&value("--batch")?)?,
                "--seconds" => {
                    let s = value("--seconds")?;
                    let seconds = s
                        .parse::<f64>()
                        .ok()
                        .filter(|s| *s > 0.0)
                        .ok_or(format!("bad --seconds {s}"))?;
                    options.seconds = Some(seconds);
                }
                "--mib" => options.mib = Some(number(&value("--mib")?)?),
                "--dir" => options.dir = PathBuf::from(value("--dir")?),
                "--scrub-rate" => options.scrub_rate = number(&value("--scrub-rate")?)?,
                "--read-workers" => options.read_workers = number(&value("--read-workers")?)?,
                "--no-sync" => options.sync = false,
                "-h" | "--help" => return Err("help".to_string()),
                _ if command.is_some() => return Err(format!("unexpected argument {arg}")),
                "all" => command = Some(Command::All),
                "writes" => command = Some(Command::Writes),
                "reads" => command = Some(Command::Reads),
                "seals" => command = Some(Command::Seals),
                "commits" => command = Some(Command::Commits),
                "flushes" => command = Some(Command::Flushes),
                "write-data" => {
                    command = Some(Command::WriteData(PathBuf::from(value("write-data")?)))
                }
                "read-data" => {
                    command = Some(Command::ReadData(PathBuf::from(value("read-data")?)))
                }
                _ => return Err(format!("unknown argument {arg}")),
            }
        }
        if let Some(command) = command {
            options.command = command;
        }
        if options.size == Some(0) {
            return Err("--size must be at least 1".to_string());
        }
        if options.batch == 0 {
            return Err("--batch must be at least 1".to_string());
        }
        if options.scrub_rate == 0 {
            return Err("--scrub-rate must be at least 1".to_string());
        }
        Ok(options)
    }

    fn seconds(&self, default: f64) -> Duration {
        Duration::from_secs_f64(self.seconds.unwrap_or(default))
    }

    fn run(&self) -> Result<()> {
        print_machine(self);
        match &self.command {
            Command::All => {
                writes(self)?;
                reads(self)?;
                seals(self)?;
                commits(self)?;
                flushes(self)
            }
            Command::Writes => writes(self),
            Command::Reads => reads(self),
            Command::Seals => seals(self),
            Command::Commits => commits(self),
            Command::Flushes => flushes(self),
            Command::WriteData(dir) => write_data(self, dir),
            Command::ReadData(dir) => read_data(self, dir),
        }
    }
}

fn number<T: std::str::FromStr>(s: &str) -> Result<T> {
    s.parse().map_err(|_| format!("bad number {s}"))
}

fn print_machine(options: &Options) {
    let cpus = std::thread::available_parallelism().map_or(0, |n| n.get());
    let dir = match &options.command {
        Command::WriteData(dir) | Command::ReadData(dir) => dir.clone(),
        _ => options.dir.clone(),
    };
    println!(
        "{} {}, {cpus} hardware threads, {} build, syncing {}, {} read workers, data under {}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        if cfg!(debug_assertions) {
            "DEBUG"
        } else {
            "release"
        },
        if options.sync { "on" } else { "OFF" },
        options.read_workers,
        dir.display()
    );
    println!("a lookup service and 3 block servers (3 copies of each block), all on that disk");
}

// ---------------------------------------------------------------------------------
// The cluster

/// The lookup service's address is `NodeId::LOOKUP`; block servers are 1 to 3.
const BLOCK_SERVERS: u64 = 3;
const FIRST_PARTITION_SERVER: u64 = 500;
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

/// A lookup service, three block servers and, if asked for, partition servers, each
/// on its own thread, in `dir`.
struct Cluster {
    network: LocalNetwork,
    dir: PathBuf,
    /// Whether `dir` is removed when the cluster stops.
    temporary: bool,
    services: Vec<Running>,
    next_node: AtomicU64,
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

impl Cluster {
    /// A cluster in a new directory under `--dir`, removed when it stops.
    fn temporary(options: &Options, partition_servers: u64) -> Result<Self> {
        let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = options
            .dir
            .join(format!("db-load-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self::start(dir, true, options, partition_servers)
    }

    fn start(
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
            next_node: AtomicU64::new(FIRST_CLIENT),
        };
        let io = |what: &str, e: io::Error| format!("opening {what}: {e}");
        let lookup = LookupService::open(
            cluster.dir.join("lookup"),
            LookupConfig {
                sync_journal: sync,
                ..LookupConfig::default()
            },
        )
        .map_err(|e| io("the lookup service", e))?;
        // Every block server reads its open files and its sealed files' metadata when
        // it opens, so they open together, and only then start, so that the lookup
        // service does not hear from some long before the others.
        // One host, so that every worker gets an address of its own.
        let host = LocalHost::new(cluster.network.clone());
        type Opened = std::result::Result<BlockServer<LocalHost>, io::Error>;
        let servers: Vec<(String, Opened)> = std::thread::scope(|scope| {
            let opening: Vec<_> = (1..=BLOCK_SERVERS)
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
                    Registry::new(),
                )
                .map_err(|e| io(&name, e))?;
                cluster.add(&name, id, server);
            }
        }
        cluster.wait_for_block_servers()?;
        Ok(cluster)
    }

    fn add<S: db::service::Service + Send + 'static>(&mut self, name: &str, id: NodeId, s: S) {
        let stats = RunStats::new();
        let settings = RunSettings {
            stats: Some(stats.clone()),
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
    fn store(&self) -> ClusterBlockStore<LocalEndpoint> {
        self.store_with(ClientConfig::default().max_in_flight)
    }

    /// A block client with no cache, whose windows are `max_in_flight` bytes.
    fn store_with(&self, max_in_flight: usize) -> ClusterBlockStore<LocalEndpoint> {
        let config = ClientConfig {
            cache_budget: 0,
            neighbours: false,
            max_in_flight,
            ..ClientConfig::default()
        };
        ClusterBlockStore::new(self.endpoint(), NodeId::LOOKUP, config)
    }

    fn partitions(&self) -> PartitionClient<LocalEndpoint> {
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
    fn take_counters(&self) -> Vec<(String, RunCounters)> {
        self.services
            .iter()
            .map(|s| (s.name.clone(), s.stats.take()))
            .collect()
    }

    fn reset_counters(&self) {
        self.take_counters();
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

fn describe_blocks(cluster: &Cluster, keys: &[BlockKey]) -> Result<String> {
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

// ---------------------------------------------------------------------------------
// Running clients against the clock

/// One client's work: each call does one operation and says whether to go on.
type Op = Box<dyn FnMut() -> Result<bool> + Send>;

/// One operation: when it started, after the clock started, and how long it took.
#[derive(Debug, Clone, Copy)]
struct Sample {
    at: Duration,
    took: Duration,
}

/// Runs each op on a thread of its own until it says to stop or `duration` has passed.
/// Each op is called once first, untimed, so that clients have registered. `start`
/// runs once every thread is ready, just before the clock starts. Returns each op's
/// samples and how long the run took.
fn timed(
    ops: Vec<Op>,
    duration: Duration,
    start: impl FnOnce(),
) -> Result<(Vec<Vec<Sample>>, Duration)> {
    let ready = Arc::new(Barrier::new(ops.len() + 1));
    let go = Arc::new(Barrier::new(ops.len() + 1));
    let clock: Arc<OnceLock<Instant>> = Arc::new(OnceLock::new());
    let threads: Vec<JoinHandle<Result<Vec<Sample>>>> = ops
        .into_iter()
        .map(|mut op| {
            let (ready, go, clock) = (ready.clone(), go.clone(), clock.clone());
            std::thread::spawn(move || {
                // A panic in the first call is caught, so that every thread still
                // reaches both barriers and the run is not left waiting for it.
                let warm = std::panic::catch_unwind(AssertUnwindSafe(&mut op))
                    .unwrap_or_else(|_| Err("a client panicked before the run".to_string()));
                ready.wait();
                go.wait();
                let mut samples = Vec::new();
                if !warm? {
                    return Ok(samples);
                }
                let t0 = *clock.get().unwrap();
                loop {
                    let started = Instant::now();
                    let at = started - t0;
                    if at >= duration {
                        return Ok(samples);
                    }
                    let more = op()?;
                    samples.push(Sample {
                        at,
                        took: started.elapsed(),
                    });
                    if !more {
                        return Ok(samples);
                    }
                }
            })
        })
        .collect();
    ready.wait();
    start();
    let t0 = Instant::now();
    clock.set(t0).unwrap();
    go.wait();
    let mut all = Vec::new();
    let mut failed = None;
    for thread in threads {
        match thread.join() {
            Ok(Ok(samples)) => all.push(samples),
            Ok(Err(why)) => failed = failed.or(Some(why)),
            Err(_) => failed = failed.or(Some("a client panicked".to_string())),
        }
    }
    match failed {
        Some(why) => Err(why),
        None => Ok((all, t0.elapsed())),
    }
}

/// A writer of `size`-byte allocations, `batch` of them together in each call, that
/// keeps the keys it wrote and stops once `budget` bytes have been written by every
/// writer sharing it.
fn writer(
    cluster: &Cluster,
    size: usize,
    batch: usize,
    keys: Arc<Mutex<Vec<BlockKey>>>,
    budget: Arc<AtomicU64>,
) -> Op {
    let mut store = cluster.store();
    let mut blocks = vec![vec![0u8; size]; batch];
    let mut n = 0u64;
    Box::new(move || {
        let take = |left: u64| left.checked_sub((size * batch) as u64);
        if budget
            .try_update(Ordering::Relaxed, Ordering::Relaxed, take)
            .is_err()
        {
            return Ok(false);
        }
        for bytes in &mut blocks {
            n += 1;
            let head = bytes.len().min(8);
            bytes[..head].copy_from_slice(&n.to_le_bytes()[..head]);
        }
        let slices: Vec<&[u8]> = blocks.iter().map(Vec::as_slice).collect();
        let written = store.write_many(&slices);
        let mut keys = keys.lock().unwrap();
        for key in written {
            keys.push(key.map_err(|e| format!("write: {e}"))?);
        }
        Ok(true)
    })
}

/// A reader of random keys from `keys`, each `size` bytes long.
fn reader(cluster: &Cluster, keys: Arc<Vec<BlockKey>>, size: usize, seed: u64) -> Op {
    let store = cluster.store();
    let mut rng = Rng::new(seed);
    Box::new(move || {
        let key = keys[rng.below(keys.len() as u64) as usize];
        let bytes = store.read(key).map_err(|e| format!("read: {e}"))?;
        if bytes.len() != size {
            return Err(format!("read {} bytes, wrote {size}", bytes.len()));
        }
        Ok(true)
    })
}

/// A reader that reads `keys[first]`, `keys[first + step]` and so on, once each.
fn reader_once(
    cluster: &Cluster,
    keys: Arc<Vec<BlockKey>>,
    size: usize,
    first: usize,
    step: usize,
) -> Op {
    let store = cluster.store();
    let mut next = first;
    Box::new(move || {
        let Some(&key) = keys.get(next) else {
            return Ok(false);
        };
        next += step;
        let bytes = store.read(key).map_err(|e| format!("read: {e}"))?;
        if bytes.len() != size {
            return Err(format!("read {} bytes, wrote {size}", bytes.len()));
        }
        Ok(next < keys.len())
    })
}

fn unlimited() -> Arc<AtomicU64> {
    Arc::new(AtomicU64::new(u64::MAX))
}

// ---------------------------------------------------------------------------------
// Scenario 1: writes

fn writes(options: &Options) -> Result<()> {
    let size = options.size.unwrap_or(4096);
    let batch = options.batch;
    let duration = options.seconds(5.0);
    println!();
    println!(
        "== writes: allocations of {size} bytes, {batch} to each write, {:.0} s for each \
         client count",
        duration.as_secs_f64()
    );
    println!("{}", Summary::header("clients"));
    let mut details = Vec::new();
    for &n in options.clients.as_deref().unwrap_or(&[1, 4, 16]) {
        let cluster = Cluster::temporary(options, 0)?;
        let keys = Arc::new(Mutex::new(Vec::new()));
        let ops = (0..n)
            .map(|_| writer(&cluster, size, batch, keys.clone(), unlimited()))
            .collect();
        let (samples, elapsed) = timed(ops, duration, || cluster.reset_counters())?;
        let counters = cluster.take_counters();
        let summary = Summary::of(samples.iter().flatten(), elapsed, size * batch);
        println!("{}", summary.row(&n.to_string()));
        let keys = keys.lock().unwrap();
        details.push((n, counters, elapsed, describe_blocks(&cluster, &keys)?));
    }
    for (n, counters, elapsed, blocks) in details {
        println!("-- {n} clients: {blocks}");
        print_services(&counters, elapsed, 4, false);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------
// Scenario 2: reads

fn reads(options: &Options) -> Result<()> {
    let size = options.size.unwrap_or(4096);
    let duration = options.seconds(5.0);
    let budget = options.mib.unwrap_or(64) << 20;
    println!();
    println!(
        "== reads: allocations of {size} bytes, in the page cache (just written), {:.0} s each",
        duration.as_secs_f64()
    );
    let cluster = Cluster::temporary(options, 0)?;
    let (keys, written) = write_data_set(
        &cluster,
        size,
        duration.max(Duration::from_secs(10)),
        budget,
    );
    written?;
    println!(
        "data set: {} allocations, {:.1} MiB, {}",
        keys.len(),
        (keys.len() * size) as f64 / f64::from(1 << 20),
        describe_blocks(&cluster, &keys)?
    );
    let keys = Arc::new(keys);

    println!("{}", Summary::header("readers"));
    let mut details = Vec::new();
    for &n in options.clients.as_deref().unwrap_or(&[1, 4, 16]) {
        let ops = (0..n)
            .map(|i| reader(&cluster, keys.clone(), size, i as u64))
            .collect();
        let (samples, elapsed) = timed(ops, duration, || cluster.reset_counters())?;
        let summary = Summary::of(samples.iter().flatten(), elapsed, size);
        println!("{}", summary.row(&n.to_string()));
        details.push((format!("{n} readers"), cluster.take_counters(), elapsed));
    }

    // Reads while writers write.
    let readers = 4;
    let writers = 4;
    let written = Arc::new(Mutex::new(Vec::new()));
    let mut ops: Vec<Op> = (0..readers)
        .map(|i| reader(&cluster, keys.clone(), size, 100 + i as u64))
        .collect();
    ops.extend((0..writers).map(|_| writer(&cluster, size, 1, written.clone(), unlimited())));
    let (samples, elapsed) = timed(ops, duration, || cluster.reset_counters())?;
    println!("during writes, {readers} readers and {writers} writers:");
    let reads = Summary::of(samples[..readers].iter().flatten(), elapsed, size);
    let writes = Summary::of(samples[readers..].iter().flatten(), elapsed, size);
    println!("{}", reads.row("reads"));
    println!("{}", writes.row("writes"));
    details.push((
        "reads during writes".to_string(),
        cluster.take_counters(),
        elapsed,
    ));

    for (what, counters, elapsed) in details {
        println!("-- {what}:");
        print_services(&counters, elapsed, 3, false);
    }
    Ok(())
}

/// Writes up to `budget` bytes with 16 writers for at most `duration`. Returns the
/// keys written, and an error if the run was cut short. A failed write is reported and
/// the writer carries on.
fn write_data_set(
    cluster: &Cluster,
    size: usize,
    duration: Duration,
    budget: u64,
) -> (Vec<BlockKey>, Result<()>) {
    let keys = Arc::new(Mutex::new(Vec::new()));
    let budget = Arc::new(AtomicU64::new(budget));
    let failures: Failures = Arc::new(Mutex::new(Vec::new()));
    let ops = (0..16)
        .map(|_| {
            let op = writer(cluster, size, 1, keys.clone(), budget.clone());
            tolerant(op, failures.clone())
        })
        .collect();
    let started = Instant::now();
    let done = Arc::new(AtomicBool::new(false));
    let progress = {
        let (keys, failures, done) = (keys.clone(), failures.clone(), done.clone());
        std::thread::spawn(move || progress(started, size, &keys, &failures, &done))
    };
    let result = timed(ops, duration, || {});
    done.store(true, Ordering::Relaxed);
    let _ = progress.join();
    let keys = std::mem::take(&mut *keys.lock().unwrap());
    println!(
        "wrote {} allocations in {:.1} s",
        keys.len(),
        started.elapsed().as_secs_f64()
    );
    let failures = failures.lock().unwrap();
    if !failures.is_empty() {
        println!("{} writes failed and were not kept:", failures.len());
        let at = |(when, why): &(Instant, String)| {
            format!("  at {:.1} s: {why}", (*when - started).as_secs_f64())
        };
        for failure in failures.iter().take(5) {
            println!("{}", at(failure));
        }
        if failures.len() > 10 {
            println!("  ...");
        }
        for failure in failures
            .iter()
            .skip(5.max(failures.len().saturating_sub(5)))
        {
            println!("{}", at(failure));
        }
    }
    (keys, result.map(|_| ()))
}

/// Failed operations: when each failed, and why.
type Failures = Arc<Mutex<Vec<(Instant, String)>>>;

/// `op`, except that a failure is recorded and the op carries on after a second's
/// pause, until 100 operations have failed.
fn tolerant(mut op: Op, failures: Failures) -> Op {
    Box::new(move || match op() {
        Ok(more) => Ok(more),
        Err(why) => {
            let failed = {
                let mut failures = failures.lock().unwrap();
                failures.push((Instant::now(), why.clone()));
                failures.len()
            };
            if failed >= 100 {
                return Err(format!("{failed} operations failed, the last with: {why}"));
            }
            std::thread::sleep(Duration::from_secs(1));
            Ok(true)
        }
    })
}

/// Prints every 30 seconds how much has been written, until `done`.
fn progress(
    started: Instant,
    size: usize,
    keys: &Mutex<Vec<BlockKey>>,
    failures: &Mutex<Vec<(Instant, String)>>,
    done: &AtomicBool,
) {
    let mut last = (0usize, started);
    loop {
        for _ in 0..30 {
            if done.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        let n = keys.lock().unwrap().len();
        let now = Instant::now();
        let mib = |n: usize| (n * size) as f64 / f64::from(1 << 20);
        println!(
            "  {:>5.0} s: {:>9.1} MiB written, {:>6.1} MiB/s over the last {:.0} s, {} failed",
            (now - started).as_secs_f64(),
            mib(n),
            mib(n - last.0) / (now - last.1).as_secs_f64(),
            (now - last.1).as_secs_f64(),
            failures.lock().unwrap().len()
        );
        last = (n, now);
    }
}

// ---------------------------------------------------------------------------------
// Scenario 3: writes while blocks are sealed

fn seals(options: &Options) -> Result<()> {
    let size = options.size.unwrap_or(64 << 10);
    let batch = options.batch;
    let n = options.clients.as_ref().map_or(4, |c| c[0]);
    let duration = options.seconds(20.0);
    println!();
    println!(
        "== seals: {n} clients writing allocations of {size} bytes, {batch} to each \
         write, for {:.0} s, filling 32 MiB blocks",
        duration.as_secs_f64()
    );
    let cluster = Cluster::temporary(options, 0)?;
    let keys = Arc::new(Mutex::new(Vec::new()));
    let ops = (0..n)
        .map(|_| writer(&cluster, size, batch, keys.clone(), unlimited()))
        .collect();
    let (samples, elapsed) = timed(ops, duration, || cluster.reset_counters())?;
    // Let the last seals finish before counting them.
    std::thread::sleep(Duration::from_secs(2));
    let counters = cluster.take_counters();
    let mut all: Vec<Sample> = samples.into_iter().flatten().collect();
    println!("{}", Summary::header(""));
    println!(
        "{}",
        Summary::of(all.iter(), elapsed, size * batch).row("all")
    );
    println!("{}", describe_blocks(&cluster, &keys.lock().unwrap())?);

    // Each second: how many writes, their median and the slowest.
    println!("second  writes      p50      max");
    all.sort_by_key(|s| s.at);
    for second in 0..elapsed.as_secs() + 1 {
        let window: Vec<Sample> = all
            .iter()
            .filter(|s| s.at.as_secs() == second)
            .copied()
            .collect();
        if window.is_empty() {
            continue;
        }
        let summary = Summary::of(window.iter(), Duration::from_secs(1), size * batch);
        println!(
            "{second:>6} {:>7} {:>8} {:>8}",
            summary.count,
            fmt_d(summary.p50),
            fmt_d(summary.max)
        );
    }
    all.sort_by_key(|s| std::cmp::Reverse(s.took));
    let slowest: Vec<String> = all
        .iter()
        .take(8)
        .map(|s| format!("{} at {:.2} s", fmt_d(s.took), s.at.as_secs_f64()))
        .collect();
    println!("slowest writes: {}", slowest.join(", "));
    println!("-- services, kinds by their slowest message:");
    print_services(&counters, elapsed, 8, true);
    Ok(())
}

// ---------------------------------------------------------------------------------
// Scenario 4: commits

fn commits(options: &Options) -> Result<()> {
    let duration = options.seconds(5.0);
    println!();
    println!(
        "== commits: records type, one 100-byte record each, 3 partition servers, \
         {:.0} s each",
        duration.as_secs_f64()
    );
    println!("{}  rejected", Summary::header("clients/partitions"));
    let mut details = Vec::new();
    for (clients, partitions) in [(1, 1), (4, 1), (4, 4)] {
        let cluster = Cluster::temporary(options, 3)?;
        let mut admin = cluster.partitions();
        let caps = TreeCaps::DEFAULT;
        let deadline = Instant::now() + Duration::from_secs(60);
        for p in 0..partitions {
            let name = format!("p{p}");
            loop {
                match admin.create(&name, RECORDS, caps) {
                    Ok(()) => break,
                    Err(PartitionError::NoServers | PartitionError::Unavailable)
                        if Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(err) => return Err(format!("creating {name}: {err}")),
                }
            }
        }
        let rejected = Arc::new(AtomicU64::new(0));
        let ops = (0..clients)
            .map(|c| {
                committer(
                    &cluster,
                    format!("p{}", c % partitions),
                    c,
                    rejected.clone(),
                )
            })
            .collect();
        let (samples, elapsed) = timed(ops, duration, || {
            cluster.reset_counters();
            rejected.store(0, Ordering::Relaxed);
        })?;
        let label = format!("{clients}/{partitions}");
        let summary = Summary::of(samples.iter().flatten(), elapsed, 0);
        println!(
            "{}  {:>8}",
            summary.row(&label),
            rejected.load(Ordering::Relaxed)
        );
        details.push((label, cluster.take_counters(), elapsed));
    }
    for (label, counters, elapsed) in details {
        println!("-- {label}:");
        print_services(&counters, elapsed, 4, false);
    }
    Ok(())
}

/// A client that commits one new record each call, as the `on_local_threads` test does:
/// edit the head's tree, write the write set, flush, commit, and on a rejection start
/// again from the newer head.
fn committer(cluster: &Cluster, name: String, client: usize, rejected: Arc<AtomicU64>) -> Op {
    let mut partitions = cluster.partitions();
    let mut store = Some(cluster.store());
    let mut tree = None;
    let mut head = None;
    let mut k = 0u128;
    let bytes = [b'x'; 100];
    Box::new(move || {
        if tree.is_none() {
            let info = partitions.open(&name).map_err(|e| format!("open: {e}"))?;
            let h = partitions.head(&name).map_err(|e| format!("head: {e}"))?;
            let t = BTree::open(store.take().unwrap(), h.root, tree_config(info.caps))
                .map_err(|e| format!("tree: {e}"))?;
            tree = Some(t);
            head = Some(h);
        }
        let tree = tree.as_mut().unwrap();
        let key = RecordKey::from_u128(((client as u128) << 64) | k);
        k += 1;
        loop {
            let base = head.unwrap();
            tree.reopen(base.root);
            tree.write(key, 0, &bytes)
                .map_err(|e| format!("edit: {e}"))?;
            merge::write_write_set(tree, &[(key, merge::Change::Replaced)])
                .map_err(|e| format!("edit: {e}"))?;
            let root = tree.flush().map_err(|e| format!("flush: {e}"))?.root();
            match partitions.commit(&name, base, root) {
                Ok(new_head) => {
                    head = Some(new_head);
                    return Ok(true);
                }
                Err(CommitError::Rejected { head: newer, .. }) => {
                    rejected.fetch_add(1, Ordering::Relaxed);
                    head = Some(newer);
                }
                Err(err) => return Err(format!("commit: {err}")),
            }
        }
    })
}

// ---------------------------------------------------------------------------------
// Scenario 5: B-tree flushes

/// A tree of `--mib` MiB in records of `--size` bytes, flushed whole, then with 1% of
/// its records changed, five times. Once with windows of 4 MiB, so that each level's
/// blocks are in flight together, and once with windows of one byte, so that each
/// block is written alone, as every flush was before.
fn flushes(options: &Options) -> Result<()> {
    let size = options.size.unwrap_or(4096);
    let mib = options.mib.unwrap_or(16);
    let records = ((mib << 20) / size as u64).max(100);
    let stamp = 8.min(size);
    println!();
    println!(
        "== flushes: a B-tree of {records} records of {size} bytes, flushed whole, then \
         with 1% of its records changed, 5 times"
    );
    println!(
        "{:>18} {:>10} {:>9} {:>11} {:>11}",
        "window", "whole", "MiB/s", "1% p50", "1% max"
    );
    let mut details = Vec::new();
    for (label, window) in [("4 MiB", 4 << 20), ("one block", 1)] {
        let cluster = Cluster::temporary(options, 0)?;
        let mut tree = BTree::with_config(cluster.store_with(window), BTreeConfig::default())
            .map_err(|e| format!("tree: {e}"))?;
        let mut rng = Rng::new(7);
        let mut bytes = vec![0u8; size];
        let key = |r: u64| RecordKey::from_u128(u128::from(r));
        for r in 0..records {
            bytes[..stamp].copy_from_slice(&r.to_le_bytes()[..stamp]);
            tree.write(key(r), 0, &bytes)
                .map_err(|e| format!("edit: {e}"))?;
        }
        cluster.reset_counters();
        let started = Instant::now();
        tree.flush().map_err(|e| format!("flush: {e}"))?;
        let whole = started.elapsed();
        let mut changed = Vec::new();
        for _ in 0..5 {
            for _ in 0..(records / 100).max(1) {
                let r = rng.below(records);
                let new = rng.next().to_le_bytes();
                tree.replace(key(r), 0, stamp as u64, &new[..stamp])
                    .map_err(|e| format!("edit: {e}"))?;
            }
            let started = Instant::now();
            tree.flush().map_err(|e| format!("flush: {e}"))?;
            changed.push(started.elapsed());
        }
        changed.sort_unstable();
        let mib_per_second =
            (records as f64 * size as f64) / f64::from(1 << 20) / whole.as_secs_f64().max(1e-9);
        println!(
            "{label:>18} {:>10} {:>9.1} {:>11} {:>11}",
            fmt_d(whole),
            mib_per_second,
            fmt_d(changed[changed.len() / 2]),
            fmt_d(changed[changed.len() - 1])
        );
        let elapsed = whole + changed.iter().sum::<Duration>();
        details.push((label, cluster.take_counters(), elapsed));
    }
    for (label, counters, elapsed) in details {
        println!("-- {label}:");
        print_services(&counters, elapsed, 4, false);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------
// Reads that miss the page cache: a data set written in one run, read in a later one

const KEYS_FILE: &str = "load-keys";

fn write_data(options: &Options, dir: &Path) -> Result<()> {
    if std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some()) {
        return Err(format!("{} exists and is not empty", dir.display()));
    }
    let size = options.size.unwrap_or(4096);
    let budget = options.mib.unwrap_or(1024) << 20;
    let duration = options.seconds(120.0);
    println!();
    println!(
        "== write-data: up to {} MiB of {size}-byte allocations, for at most {:.0} s",
        budget >> 20,
        duration.as_secs_f64()
    );
    let started = Instant::now();
    let cluster = Cluster::start(dir.to_path_buf(), false, options, 0)?;
    // The keys written are kept even if the run was cut short.
    let (keys, written) = write_data_set(&cluster, size, duration, budget);
    let mut file = Vec::with_capacity(16 + keys.len() * 16);
    file.extend_from_slice(&(size as u64).to_le_bytes());
    file.extend_from_slice(&(keys.len() as u64).to_le_bytes());
    for key in &keys {
        file.extend_from_slice(&key.as_u128().to_le_bytes());
    }
    std::fs::write(dir.join(KEYS_FILE), file).map_err(|e| format!("writing the keys: {e}"))?;
    println!(
        "data set: {} allocations, {:.1} MiB, {}",
        keys.len(),
        (keys.len() * size) as f64 / f64::from(1 << 20),
        describe_blocks(&cluster, &keys)?
    );
    println!("-- services over the whole run, kinds by their slowest message:");
    print_services(&cluster.take_counters(), started.elapsed(), 6, true);
    drop(cluster);
    println!(
        "kept in {}. Read it back with\n  cargo run --release -- read-data {}\n\
         Each block server reads only its sealed files' metadata when it starts, so these \
         reads miss the\npage cache once it no longer holds the files, as after the \
         machine restarts. Its scrub then\nreads each file once, at --scrub-rate.",
        dir.display(),
        dir.display()
    );
    written
}

fn read_data(options: &Options, dir: &Path) -> Result<()> {
    let file = std::fs::read(dir.join(KEYS_FILE))
        .map_err(|e| format!("reading the keys in {}: {e}", dir.display()))?;
    let field = |i: usize| u64::from_le_bytes(file[i * 8..i * 8 + 8].try_into().unwrap());
    if file.len() < 16 || (file.len() - 16) as u64 != field(1).saturating_mul(16) {
        return Err("the keys file is damaged".to_string());
    }
    let size = field(0) as usize;
    let mut keys: Vec<BlockKey> = file[16..]
        .as_chunks::<16>()
        .0
        .iter()
        .map(|c| BlockKey::from_u128(u128::from_le_bytes(*c)))
        .collect();
    Rng::new(7).shuffle(&mut keys);
    let readers = options.clients.as_ref().map_or(4, |c| c[0]);
    let duration = options.seconds(120.0);
    println!();
    println!(
        "== read-data: {} allocations of {size} bytes, each read once in a random order \
         by {readers} readers, half alone and half while 4 clients write",
        keys.len()
    );
    let started = Instant::now();
    let cluster = Cluster::start(dir.to_path_buf(), false, options, 0)?;
    println!(
        "the cluster started in {:.2} s (each block server reads its sealed files' metadata \
         at startup, and scrubs them at {} bytes a second)",
        started.elapsed().as_secs_f64(),
        options.scrub_rate
    );
    println!("{}", describe_blocks(&cluster, &keys)?);
    let half = keys.len() / 2;
    let alone = Arc::new(keys[..half].to_vec());
    let during = Arc::new(keys[half..].to_vec());

    println!("{}", Summary::header("pass"));
    let ops = (0..readers)
        .map(|i| reader_once(&cluster, alone.clone(), size, i, readers))
        .collect();
    let (samples, alone_elapsed) = timed(ops, duration, || cluster.reset_counters())?;
    let reads = Summary::of(samples.iter().flatten(), alone_elapsed, size);
    println!("{}", reads.row("reads alone"));
    let alone_counters = cluster.take_counters();

    // The writers stop when the last reader has read its share.
    let written = Arc::new(Mutex::new(Vec::new()));
    let budget = unlimited();
    let active = Arc::new(AtomicU64::new(readers as u64));
    let mut ops: Vec<Op> = (0..readers)
        .map(|i| {
            let mut read = reader_once(&cluster, during.clone(), size, i, readers);
            let (budget, active) = (budget.clone(), active.clone());
            Box::new(move || {
                let more = read()?;
                if !more && active.fetch_sub(1, Ordering::Relaxed) == 1 {
                    budget.store(0, Ordering::Relaxed);
                }
                Ok(more)
            }) as Op
        })
        .collect();
    ops.extend((0..4).map(|_| writer(&cluster, size, 1, written.clone(), budget.clone())));
    let (samples, elapsed) = timed(ops, duration, || cluster.reset_counters())?;
    let reads = Summary::of(samples[..readers].iter().flatten(), elapsed, size);
    let writes = Summary::of(samples[readers..].iter().flatten(), elapsed, size);
    println!("{}", reads.row("reads with writes"));
    println!("{}", writes.row("the writes"));
    let during_counters = cluster.take_counters();

    println!("-- reads alone:");
    print_services(&alone_counters, alone_elapsed, 3, false);
    println!("-- reads with writes:");
    print_services(&during_counters, elapsed, 3, false);
    Ok(())
}

// ---------------------------------------------------------------------------------
// Reporting

/// What the clients of one run saw.
struct Summary {
    count: usize,
    per_second: f64,
    mib_per_second: f64,
    p50: Duration,
    p99: Duration,
    max: Duration,
}

impl Summary {
    fn of<'a>(samples: impl Iterator<Item = &'a Sample>, elapsed: Duration, size: usize) -> Self {
        let mut took: Vec<Duration> = samples.map(|s| s.took).collect();
        took.sort_unstable();
        let at = |q: f64| match took.len() {
            0 => Duration::ZERO,
            n => took[((q * n as f64).ceil() as usize).clamp(1, n) - 1],
        };
        let seconds = elapsed.as_secs_f64().max(1e-9);
        Summary {
            count: took.len(),
            per_second: took.len() as f64 / seconds,
            mib_per_second: (took.len() * size) as f64 / f64::from(1 << 20) / seconds,
            p50: at(0.5),
            p99: at(0.99),
            max: took.last().copied().unwrap_or_default(),
        }
    }

    fn header(label: &str) -> String {
        format!(
            "{label:>18} {:>8} {:>9} {:>7} {:>9} {:>9} {:>9}",
            "ops", "ops/s", "MiB/s", "p50", "p99", "max"
        )
    }

    fn row(&self, label: &str) -> String {
        format!(
            "{label:>18} {:>8} {:>9.1} {:>7.2} {:>9} {:>9} {:>9}",
            self.count,
            self.per_second,
            self.mib_per_second,
            fmt_d(self.p50),
            fmt_d(self.p99),
            fmt_d(self.max)
        )
    }
}

fn fmt_d(d: Duration) -> String {
    let micros = d.as_secs_f64() * 1e6;
    if micros < 1000.0 {
        format!("{micros:.0}us")
    } else if micros < 1e6 {
        format!("{:.2}ms", micros / 1000.0)
    } else {
        format!("{:.2}s", micros / 1e6)
    }
}

/// Each service's counters: frames, how busy its thread was, and its `top` message
/// kinds, by total time in `handle` or, with `by_max`, by the slowest one.
fn print_services(counters: &[(String, RunCounters)], elapsed: Duration, top: usize, by_max: bool) {
    let seconds = elapsed.as_secs_f64().max(1e-9);
    for (name, c) in counters {
        if c.frames == 0 {
            continue;
        }
        println!(
            "  {name:<12} {:>8} frames {:>9.0}/s  busy {:>5.1}%  tick max {}",
            c.frames,
            c.frames as f64 / seconds,
            100.0 * c.busy.as_secs_f64() / seconds,
            fmt_d(c.ticks.max())
        );
        println!(
            "    {:<18} {:>8}  {:.1} frames each, largest {}; sync p50 {}  p99 {}  max {}",
            "batches",
            c.batches,
            c.frames as f64 / c.batches.max(1) as f64,
            c.largest_batch,
            fmt_d(c.syncs.quantile(0.5)),
            fmt_d(c.syncs.quantile(0.99)),
            fmt_d(c.syncs.max())
        );
        if c.released > 0 {
            println!(
                "    {:<18} {:>8}  mean {:>9}  p50 {:>9}  p99 {:>9}  max {:>9}",
                "held, waited",
                c.released,
                fmt_d(c.held_waits.mean()),
                fmt_d(c.held_waits.quantile(0.5)),
                fmt_d(c.held_waits.quantile(0.99)),
                fmt_d(c.held_waits.max())
            );
        }
        let mut kinds: Vec<(&u8, &Histogram)> = c.handle.iter().collect();
        if by_max {
            kinds.sort_by_key(|(_, h)| std::cmp::Reverse(h.max()));
        } else {
            kinds.sort_by_key(|(_, h)| std::cmp::Reverse(h.total()));
        }
        for (&kind, h) in kinds.into_iter().take(top) {
            println!(
                "    {:<18} {:>8}  mean {:>9}  p50 {:>9}  p99 {:>9}  max {:>9}",
                Message::kind_name(kind),
                h.count(),
                fmt_d(h.mean()),
                fmt_d(h.quantile(0.5)),
                fmt_d(h.quantile(0.99)),
                fmt_d(h.max())
            );
        }
    }
}

// ---------------------------------------------------------------------------------

/// A small seeded generator (SplitMix64).
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i as u64 + 1) as usize;
            items.swap(i, j);
        }
    }
}
