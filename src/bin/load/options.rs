//! The command line: which scenarios to run, and their options.

use std::path::PathBuf;
use std::time::Duration;

use db::block_server::BlockServerConfig;

use crate::Result;
use crate::scenarios::{commits, flushes, read_data, reads, seals, write_data, writes};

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
pub(crate) struct Options {
    command: Command,
    pub(crate) clients: Option<Vec<usize>>,
    pub(crate) size: Option<usize>,
    pub(crate) batch: usize,
    seconds: Option<f64>,
    pub(crate) mib: Option<u64>,
    pub(crate) dir: PathBuf,
    pub(crate) sync: bool,
    pub(crate) scrub_rate: u64,
    pub(crate) read_workers: usize,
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
