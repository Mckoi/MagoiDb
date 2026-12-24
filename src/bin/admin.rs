//! The operator's tool: what shape a system's directory records, what its space is used for,
//! how long it keeps old versions, and a reshape of a stopped system into a new directory
//! (`docs/operators/operations.md`).
//!
//! ```text
//! admin shape DIR
//! admin space DIR [--restart GROUP]
//! admin retention DIR [--partition NAME] [--versions WINDOW] [--at-least N]
//!                 [--snapshots RULE] [--yes]
//! admin reshape SOURCE TARGET --servers N
//! admin reshape SOURCE TARGET --block-servers B --partition-servers P
//! ```
//!
//! `shape` prints the shape the directory records and whether its journal fits it.
//! `space` starts the system in DIR, looks at every version it has not seen, prints what the
//! stored bytes are used for, and stops it again. With `--restart` it first starts a group
//! again whose clean-up a fault has stopped. `retention` prints how long each partition keeps
//! its old versions. Given a new window, least number or rule for snapshots, it prints how many
//! versions that would drop, and makes the change only with `--yes`. `reshape` makes TARGET, a new
//! system of the whole shape asked for, from the stopped system in SOURCE, which it reads and
//! does not change, and prints what it copied and what it left behind. Each exits 1 on a
//! failure, with the reason, and 2 on a command line it does not understand.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use magoidb::engine::{
    Engine, Error, LocalConfig, LocalConnector, RetentionChange, Shape, Snapshots, Space, reshape,
    shape_of,
};

const USAGE: &str = "\
usage:
  admin shape DIR
      Print the cluster shape recorded in DIR and check journal compatibility.
  admin space DIR [--restart GROUP]
      Start the system in DIR, print what its stored bytes are used for, and
      stop it. The first run on a large system may take long.
      --restart: first start group GROUP again, which the report shows as
      STOPPED by a fault. All its versions are read again.
  admin retention DIR [--partition NAME] [--versions WINDOW] [--at-least N]
                  [--snapshots RULE] [--yes]
      Start the system in DIR, print how long each partition keeps its old
      versions, and stop it. With a new WINDOW, N or RULE, print what the
      change would drop. Nothing is changed without --yes.
  admin reshape SOURCE TARGET --servers N
  admin reshape SOURCE TARGET --block-servers B --partition-servers P
      Copy a stopped data directory SOURCE into a new directory TARGET with
      the requested shape (SOURCE is left unmodified).

Retention options:
  --partition NAME    Only this partition. Without it, every partition, and
                      those created later
  --versions WINDOW   Keep old versions this long: 90d, 36h, or forever
  --at-least N        Never keep fewer versions than this
  --snapshots RULE    Which versions older than WINDOW are kept: 1d:180d:10
                      for one a day, for 180 days, 10 at least; or none
  --yes               Make the change. Versions it drops are gone for good

Reshape options:
  --servers N              Set both block and partition server counts to N
  --block-servers B        Number of block servers (with --partition-servers)
  --partition-servers P    Number of partition servers (with --block-servers)";

enum Command {
    Shape(PathBuf),
    Space {
        dir: PathBuf,
        /// The stopped group to start again.
        restart: Option<u32>,
    },
    Retention {
        dir: PathBuf,
        /// The partition it is about, or every one.
        partition: Option<String>,
        change: RetentionChange,
        /// Whether the change is made. Without it the command only says what it would do.
        yes: bool,
    },
    Reshape {
        source: PathBuf,
        target: PathBuf,
        to: Shape,
    },
}

/// Refuses an option that is among those `given` already, and adds it to them.
fn once(given: &mut BTreeSet<String>, option: &str) -> Result<(), String> {
    match given.insert(option.to_string()) {
        true => Ok(()),
        false => Err(format!("{option} is given twice")),
    }
}

fn parse(args: impl Iterator<Item = String>) -> Result<Command, String> {
    let mut args = args.peekable();
    match args.next().as_deref() {
        Some(name @ ("shape" | "space")) => {
            let dir = args.next().ok_or(format!("{name} needs a directory"))?;
            let mut restart = None;
            if name == "space" && args.next_if_eq("--restart").is_some() {
                let group = args.next().ok_or("--restart needs a group")?;
                restart = Some(
                    group
                        .parse()
                        .map_err(|_| format!("bad --restart {group}"))?,
                );
            }
            if let Some(extra) = args.next() {
                return Err(format!("unexpected argument {extra}"));
            }
            let dir = PathBuf::from(dir);
            Ok(match name {
                "shape" => Command::Shape(dir),
                _ => Command::Space { dir, restart },
            })
        }
        Some("retention") => {
            let dir = args.next().ok_or("retention needs a directory")?;
            let (mut partition, mut yes) = (None, false);
            let mut change = RetentionChange::default();
            let mut given = BTreeSet::new();
            while let Some(arg) = args.next() {
                once(&mut given, &arg)?;
                let mut value = || args.next().ok_or(format!("{arg} needs a value"));
                match arg.as_str() {
                    "--partition" => partition = Some(value()?),
                    "--versions" => change.versions = Some(value()?.parse()?),
                    "--at-least" => {
                        let v = value()?;
                        change.at_least = Some(v.parse().map_err(|_| format!("bad {arg} {v}"))?);
                    }
                    "--snapshots" => change.snapshots = Some(Snapshots::or_none(&value()?)?),
                    "--yes" => yes = true,
                    _ => return Err(format!("unexpected argument {arg}")),
                }
            }
            if yes && change.is_empty() {
                return Err("--yes needs --versions, --at-least or --snapshots".to_string());
            }
            Ok(Command::Retention {
                dir: PathBuf::from(dir),
                partition,
                change,
                yes,
            })
        }
        Some("reshape") => {
            let source = args.next().ok_or("reshape needs a source")?;
            let target = args.next().ok_or("reshape needs a target")?;
            let (mut servers, mut blocks, mut partitions) = (None, None, None);
            let mut given = BTreeSet::new();
            while let Some(arg) = args.next() {
                once(&mut given, &arg)?;
                let mut value = || -> Result<usize, String> {
                    let v = args.next().ok_or(format!("{arg} needs a value"))?;
                    v.parse::<usize>()
                        .ok()
                        .filter(|&n| n > 0)
                        .ok_or(format!("bad {arg} {v}"))
                };
                match arg.as_str() {
                    "--servers" => servers = Some(value()?),
                    "--block-servers" => blocks = Some(value()?),
                    "--partition-servers" => partitions = Some(value()?),
                    _ => return Err(format!("unexpected argument {arg}")),
                }
            }
            let to = match (servers, blocks, partitions) {
                (Some(n), None, None) => Shape::whole(n, n),
                (None, Some(b), Some(p)) => Shape::whole(b, p),
                _ => {
                    return Err("give --servers, or both --block-servers and \
                                --partition-servers"
                        .to_string());
                }
            };
            Ok(Command::Reshape {
                source: PathBuf::from(source),
                target: PathBuf::from(target),
                to,
            })
        }
        Some(other) => Err(format!("unknown command {other}")),
        None => Err("no command".to_string()),
    }
}

/// Starts the system in `dir`. Nothing is dropped or given back while it runs. A directory that
/// holds no system is refused, where [`Engine::local`] would make one.
fn open(dir: &Path) -> Result<Engine<LocalConnector>, Error> {
    let mut config = LocalConfig::of_shape(shape_of(dir)?.shape);
    config.reclaim.clear = false;
    Engine::local(dir, config)
}

/// What the space of the system in `dir` is used for, after starting the group `restart`
/// again.
fn space(dir: &Path, restart: Option<u32>) -> Result<Space, Error> {
    let engine = open(dir)?;
    match restart {
        Some(group) => engine.restart_group(group),
        None => engine.space_now(),
    }
}

/// What the system in `dir` keeps of old versions once `change` is made. The change is made
/// only if `yes` is set.
fn retention(
    dir: &Path,
    partition: Option<&str>,
    change: RetentionChange,
    yes: bool,
) -> Result<String, Error> {
    let engine = open(dir)?;
    if yes {
        let report = engine.change_retention(partition, change)?;
        let when = match report.partitions.iter().any(|p| p.picked.gone > 0) {
            true => "Changed. The versions go once the system runs again.",
            false => "Changed. No version is dropped now.",
        };
        return Ok(format!("{report}\n{when}"));
    }
    let report = engine.try_retention(partition, change)?;
    Ok(match change.is_empty() {
        true => report.to_string(),
        false => format!("{report}\nNothing was changed. Give --yes to make the change."),
    })
}

fn main() -> ExitCode {
    let command = match parse(std::env::args().skip(1)) {
        Ok(command) => command,
        Err(why) => {
            eprintln!("{why}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let result = match command {
        Command::Shape(dir) => shape_of(&dir).map(|report| report.to_string()),
        Command::Space { dir, restart } => space(&dir, restart).map(|space| space.to_string()),
        Command::Retention {
            dir,
            partition,
            change,
            yes,
        } => retention(&dir, partition.as_deref(), change, yes),
        Command::Reshape { source, target, to } => {
            reshape(&source, &target, to).map(|done| done.to_string())
        }
    };
    match result {
        Ok(report) => {
            println!("{report}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}
