//! The operator's tool: what shape a system's directory records, what its space is used
//! for, and a reshape of a stopped system into a new directory
//! (`docs/operators/operations.md`).
//!
//! ```text
//! admin shape DIR
//! admin space DIR
//! admin reshape SOURCE TARGET --servers N
//! admin reshape SOURCE TARGET --block-servers B --partition-servers P
//! ```
//!
//! `shape` prints the shape the directory records and whether its journal fits it.
//! `space` starts the system in DIR, looks at every version it has not seen, prints what the
//! stored bytes are used for, and stops it again. `reshape` makes TARGET, a new system of the whole shape asked for, from the stopped
//! system in SOURCE, which it reads and does not change, and prints what it copied and
//! what it left behind. Each exits 1 on a failure, with the reason, and 2 on a command
//! line it does not understand.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use magoidb::engine::{Engine, Error, LocalConfig, Shape, Space, reshape, shape_of};

const USAGE: &str = "\
usage:
  admin shape DIR
      Print the cluster shape recorded in DIR and check journal compatibility.
  admin space DIR
      Start the system in DIR, print what its stored bytes are used for, and
      stop it. The first run on a large system may take long.
  admin reshape SOURCE TARGET --servers N
  admin reshape SOURCE TARGET --block-servers B --partition-servers P
      Copy a stopped data directory SOURCE into a new directory TARGET with
      the requested shape (SOURCE is left unmodified).

Reshape options:
  --servers N              Set both block and partition server counts to N
  --block-servers B        Number of block servers (with --partition-servers)
  --partition-servers P    Number of partition servers (with --block-servers)";

enum Command {
    Shape(PathBuf),
    Space(PathBuf),
    Reshape {
        source: PathBuf,
        target: PathBuf,
        to: Shape,
    },
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Command, String> {
    match args.next().as_deref() {
        Some(name @ ("shape" | "space")) => {
            let dir = args.next().ok_or(format!("{name} needs a directory"))?;
            if let Some(extra) = args.next() {
                return Err(format!("unexpected argument {extra}"));
            }
            let dir = PathBuf::from(dir);
            Ok(match name {
                "shape" => Command::Shape(dir),
                _ => Command::Space(dir),
            })
        }
        Some("reshape") => {
            let source = args.next().ok_or("reshape needs a source")?;
            let target = args.next().ok_or("reshape needs a target")?;
            let (mut servers, mut blocks, mut partitions) = (None, None, None);
            while let Some(arg) = args.next() {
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

/// Starts the system in `dir` and asks what its space is used for. A directory that holds no
/// system is refused, where [`Engine::local`] would make one.
fn space(dir: &Path) -> Result<Space, Error> {
    let shape = shape_of(dir)?.shape;
    Engine::local(dir, LocalConfig::of_shape(shape))?.space_now()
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
        Command::Space(dir) => space(&dir).map(|space| space.to_string()),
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
