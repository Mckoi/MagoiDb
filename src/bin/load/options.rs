//! The command line: which scenarios to run, and their options.

use std::path::PathBuf;
use std::time::Duration;

use db::block_server::BlockServerConfig;

use crate::Result;
use crate::build::build_scenario;
use crate::catch_up::catch_up_scenario;
use crate::probe::sync_probe;
use crate::scenarios::{commits, flushes, read_data, reads, seals, write_data, writes};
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
    CatchUpReads,
    IndexBuild,
    WriteData(PathBuf),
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
    pub(crate) scrub_rate: u64,
    pub(crate) read_workers: usize,
    pub(crate) rows: Option<Vec<u64>>,
    pub(crate) ops: Option<usize>,
    pub(crate) rate: Option<u64>,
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
            scrub_rate: BlockServerConfig::default().scrub_rate,
            read_workers: BlockServerConfig::default().read_workers,
            rows: None,
            ops: None,
            rate: None,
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
                "tables-writers" => command = Some(Command::TablesWriters),
                "catch-up-reads" => command = Some(Command::CatchUpReads),
                "index-build" => command = Some(Command::IndexBuild),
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
        Ok(options)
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
            Command::CatchUpReads => catch_up_scenario(self),
            Command::IndexBuild => build_scenario(self),
            Command::WriteData(dir) => write_data(self, dir),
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
        Command::WriteData(dir) | Command::ReadData(dir) | Command::SyncProbe(dir) => dir.clone(),
        _ => options.dir.clone(),
    };
    println!(
        "{} {}, {cpus} hardware threads, {} build, syncing {}, sync thread {}, {} read workers, \
         data under {}",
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
        dir.display()
    );
    if !matches!(options.command, Command::SyncProbe(_)) {
        println!("a lookup service and 3 block servers (3 copies of each block), all on that disk");
    }
}
