//! The command line: which scenarios to run, and their options.

use std::path::PathBuf;
use std::time::Duration;

use magoidb::block_server::BlockServerConfig;
use magoidb::engine::{LocalConfig, Snapshots};
use magoidb::lookup::LookupConfig;
use magoidb::reclaim::ReclaimConfig;

use crate::Result;
use crate::build::build_scenario;
use crate::catch_up::catch_up_scenario;
use crate::clearing::clearing;
use crate::history::history;
use crate::probe::sync_probe;
use crate::scenarios::{commits, flushes, read_data, reads, seals, settle, write_data, writes};
use crate::sql_costs::sql_costs_scenario;
use crate::tables::tables_scenario;
use crate::writers::writers_scenario;

#[derive(Debug, Clone, PartialEq)]
enum Command {
    All,
    Writes,
    Reads,
    Seals,
    Commits,
    Flushes,
    Tables,
    TablesWriters,
    Clearing,
    History,
    CatchUpReads,
    IndexBuild,
    SqlCosts,
    WriteData(PathBuf),
    Settle(PathBuf),
    ReadData(PathBuf),
    SyncProbe(PathBuf),
}

#[derive(Debug, Clone)]
pub(crate) struct Options {
    command: Command,
    pub(crate) clients: Option<Vec<usize>>,
    pub(crate) size: Option<usize>,
    pub(crate) batch: usize,
    seconds: Option<f64>,
    pub(crate) mib: Option<u64>,
    pub(crate) dir: PathBuf,
    pub(crate) sync: bool,
    pub(crate) sync_thread: bool,
    /// How often the sweeper looks for new versions, or `None` for no sweeper.
    pub(crate) sweep: Option<Duration>,
    pub(crate) scrub_rate: u64,
    pub(crate) read_workers: usize,
    pub(crate) rows: Option<Vec<u64>>,
    pub(crate) ops: Option<usize>,
    pub(crate) rate: Option<u64>,
    /// Block servers, copies of each block, partition servers and members of each
    /// partition (`--servers`): a whole shape.
    pub(crate) servers: usize,
    /// The lookup service's open pool (`--open-pool`), if not its default.
    pub(crate) open_pool: Option<usize>,
    /// The settings that `clearing` runs, one after another.
    pub(crate) clear: Vec<Clear>,
    /// How long `clearing` protects a block from being cleared.
    pub(crate) unfinished: Duration,
    pub(crate) rewrite_rate: u64,
    /// The days of `history` before a window is set, and the window.
    pub(crate) days: u64,
    pub(crate) keep_days: u64,
    /// The snapshots that `history` keeps besides, and the days that follow.
    pub(crate) snapshots: Option<Snapshots>,
    pub(crate) more_days: u64,
}

/// What the sweeper of a run of `clearing` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Clear {
    /// There is none.
    Off,
    /// It reports and gives nothing back.
    Report,
    /// It has blocks written again once this many percent of them are unused.
    At(u32),
}

impl Clear {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Clear::Off),
            "report" => Some(Clear::Report),
            _ => (s.parse().ok().filter(|p| (1..=100).contains(p))).map(Clear::At),
        }
    }
}

impl std::fmt::Display for Clear {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Clear::Off => write!(f, "off"),
            Clear::Report => write!(f, "report"),
            Clear::At(percent) => write!(f, "{percent}%"),
        }
    }
}

impl Options {
    pub(crate) fn parse(mut args: impl Iterator<Item = String>) -> Result<Self> {
        let mut options = Options {
            command: Command::All,
            clients: None,
            size: None,
            batch: 1,
            seconds: None,
            mib: None,
            dir: std::env::temp_dir(),
            sync: true,
            sync_thread: false,
            sweep: None,
            scrub_rate: BlockServerConfig::default().scrub_rate,
            read_workers: BlockServerConfig::default().read_workers,
            rows: None,
            ops: None,
            rate: None,
            servers: 3,
            open_pool: None,
            clear: vec![Clear::Report, Clear::At(25)],
            unfinished: Duration::from_secs(10),
            rewrite_rate: ReclaimConfig::default().rewrite_rate,
            days: 90,
            keep_days: 30,
            snapshots: None,
            more_days: 3,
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
                "--sweep" => {
                    let s = value("--sweep")?;
                    let seconds = s.parse::<f64>().ok();
                    let every = seconds.and_then(|s| Duration::try_from_secs_f64(s).ok());
                    let every = every.filter(|d| !d.is_zero());
                    options.sweep = Some(every.ok_or(format!("bad --sweep {s}"))?);
                }
                "--clear" => {
                    let list = value("--clear")?;
                    let settings = list.split(',').map(Clear::parse).collect::<Option<_>>();
                    options.clear = settings.ok_or(format!("bad --clear {list}"))?;
                }
                "--unfinished" => {
                    let seconds: u64 = number(&value("--unfinished")?)?;
                    options.unfinished = Duration::from_secs(seconds);
                }
                "--rewrite-rate" => options.rewrite_rate = number(&value("--rewrite-rate")?)?,
                "--days" => options.days = number(&value("--days")?)?,
                "--keep-days" => options.keep_days = number(&value("--keep-days")?)?,
                "--snapshots" => options.snapshots = Snapshots::or_none(&value("--snapshots")?)?,
                "--more-days" => options.more_days = number(&value("--more-days")?)?,
                "--mib" => options.mib = Some(number(&value("--mib")?)?),
                "--rows" => {
                    let list = value("--rows")?;
                    let counts = list
                        .split(',')
                        .map(|n| n.parse::<u64>().ok().filter(|&n| n > 0))
                        .collect::<Option<Vec<_>>>()
                        .ok_or(format!("bad --rows {list}"))?;
                    options.rows = Some(counts);
                }
                "--ops" => options.ops = Some(number(&value("--ops")?)?),
                "--rate" => options.rate = Some(number(&value("--rate")?)?),
                "--servers" => options.servers = number(&value("--servers")?)?,
                "--open-pool" => options.open_pool = Some(number(&value("--open-pool")?)?),
                "--dir" => options.dir = PathBuf::from(value("--dir")?),
                "--scrub-rate" => options.scrub_rate = number(&value("--scrub-rate")?)?,
                "--read-workers" => options.read_workers = number(&value("--read-workers")?)?,
                "--no-sync" => options.sync = false,
                "--sync-thread" => options.sync_thread = true,
                "-h" | "--help" => return Err("help".to_string()),
                _ if command.is_some() => return Err(format!("unexpected argument {arg}")),
                "all" => command = Some(Command::All),
                "writes" => command = Some(Command::Writes),
                "reads" => command = Some(Command::Reads),
                "seals" => command = Some(Command::Seals),
                "commits" => command = Some(Command::Commits),
                "flushes" => command = Some(Command::Flushes),
                "tables" => command = Some(Command::Tables),
                "clearing" => command = Some(Command::Clearing),
                "history" => command = Some(Command::History),
                "tables-writers" => command = Some(Command::TablesWriters),
                "catch-up-reads" => command = Some(Command::CatchUpReads),
                "index-build" => command = Some(Command::IndexBuild),
                "sql-costs" => command = Some(Command::SqlCosts),
                "settle" => command = Some(Command::Settle(PathBuf::from(value("settle")?))),
                "write-data" => {
                    command = Some(Command::WriteData(PathBuf::from(value("write-data")?)))
                }
                "read-data" => {
                    command = Some(Command::ReadData(PathBuf::from(value("read-data")?)))
                }
                "sync-probe" => {
                    command = Some(Command::SyncProbe(PathBuf::from(value("sync-probe")?)))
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
        if options.ops == Some(0) {
            return Err("--ops must be at least 1".to_string());
        }
        if options.rate == Some(0) {
            return Err("--rate must be at least 1".to_string());
        }
        if options.batch == 0 {
            return Err("--batch must be at least 1".to_string());
        }
        if options.scrub_rate == 0 {
            return Err("--scrub-rate must be at least 1".to_string());
        }
        if options.unfinished.is_zero() || options.rewrite_rate == 0 {
            return Err("--unfinished and --rewrite-rate must be at least 1".to_string());
        }
        if options.days == 0 || options.keep_days == 0 {
            return Err("--days and --keep-days must be at least 1".to_string());
        }
        if options.servers == 0 {
            return Err("--servers must be at least 1".to_string());
        }
        if options.open_pool == Some(0) {
            return Err("--open-pool must be at least 1".to_string());
        }
        Ok(options)
    }

    /// The config of a system made with `Engine::local`, with every option that changes a
    /// setting of the services. `--servers` names its shape: `LocalConfig::single()` for
    /// one server of each kind, and otherwise the default with that many servers, copies
    /// and members. It has a sweeper only with `--sweep`, although the library's default
    /// has one, so that the tool's two kinds of system are alike.
    pub(crate) fn local_config(&self) -> LocalConfig {
        let mut config = self.shaped_config();
        config.block_server.sync_writes = self.sync;
        config.block_server.read_workers = self.read_workers;
        config.block_server.scrub_rate = self.scrub_rate;
        config.partition_server.sync_log = self.sync;
        config.lookup.sync_journal = self.sync;
        config.sync_thread = self.sync_thread;
        config.reclaim.enabled = self.sweep.is_some();
        if let Some(every) = self.sweep {
            config.reclaim.look_every = every;
        }
        if let Some(n) = self.open_pool {
            config.lookup.open_pool_size = n;
        }
        config
    }

    fn shaped_config(&self) -> LocalConfig {
        if self.servers == 1 {
            return LocalConfig::single();
        }
        let defaults = LocalConfig::default();
        LocalConfig {
            block_servers: self.servers,
            partition_servers: self.servers,
            lookup: LookupConfig {
                replication: self.servers,
                partition_replication: self.servers,
                ..defaults.lookup.clone()
            },
            ..defaults
        }
    }

    /// The lookup service's settings for the tool's own cluster, in the same shape.
    pub(crate) fn lookup_config(&self) -> LookupConfig {
        self.local_config().lookup
    }

    pub(crate) fn seconds(&self, default: f64) -> Duration {
        Duration::from_secs_f64(self.seconds.unwrap_or(default))
    }

    pub(crate) fn run(&self) -> Result<()> {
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
            Command::Tables => tables_scenario(self),
            Command::TablesWriters => writers_scenario(self),
            Command::Clearing => clearing(self),
            Command::History => history(self),
            Command::CatchUpReads => catch_up_scenario(self),
            Command::IndexBuild => build_scenario(self),
            Command::SqlCosts => sql_costs_scenario(self),
            Command::WriteData(dir) => write_data(self, dir),
            Command::Settle(dir) => settle(self, dir),
            Command::ReadData(dir) => read_data(self, dir),
            Command::SyncProbe(dir) => sync_probe(self, dir),
        }
    }
}

fn number<T: std::str::FromStr>(s: &str) -> Result<T> {
    s.parse().map_err(|_| format!("bad number {s}"))
}

fn print_machine(options: &Options) {
    let cpus = std::thread::available_parallelism().map_or(0, |n| n.get());
    let dir = match &options.command {
        Command::WriteData(dir)
        | Command::ReadData(dir)
        | Command::SyncProbe(dir)
        | Command::Settle(dir) => dir.clone(),
        _ => options.dir.clone(),
    };
    println!(
        "{} {}, {cpus} hardware threads, {} build, syncing {}, sync thread {}, {} read workers, sweeper {}, \
         open pool {}, data under {}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        if cfg!(debug_assertions) {
            "DEBUG"
        } else {
            "release"
        },
        if options.sync { "on" } else { "OFF" },
        if options.sync_thread { "ON" } else { "off" },
        options.read_workers,
        match options.sweep {
            _ if matches!(options.command, Command::Clearing | Command::History) =>
                "as each run says".to_string(),
            Some(every) => format!("every {every:?}"),
            None => "off".to_string(),
        },
        options.local_config().lookup.open_pool_size,
        dir.display()
    );
    if !matches!(options.command, Command::SyncProbe(_)) {
        let n = options.servers;
        let (servers, copies) = if n == 1 {
            ("server", "copy")
        } else {
            ("servers", "copies")
        };
        println!(
            "a lookup service and {n} block {servers} ({n} {copies} of each block), and for \
             commits {n} partition {servers}, all on that disk (--servers {n})"
        );
    }
}
