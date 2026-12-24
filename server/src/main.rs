//! The server as a program, and its operator's commands. `docs/operators/sql-server.md` says how it
//! is run.
//!
//! ```text
//! magoidb-server DIR [--listen 127.0.0.1:5480] [--cert cert.pem --key key.pem]
//! magoidb-server profile DIR NAME
//! magoidb-server admin ADDRESS --as NAME [--ca ca.pem] COMMAND
//! ```
//!
//! Passwords are read from standard input, a line each, never from the command line. Exits 1 on a
//! failure, and 2 on a command line it does not understand.

use std::io::{self, BufRead, IsTerminal, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use magoidb::engine::{self, Engine, LocalConfig, RetentionChange, Snapshots, shape_of};
use magoidb::model;
use magoidb_server::client::{Client, Error, Tls};
use magoidb_server::protocol::{Answer, Code, Request};
use magoidb_server::{Config, Server, profiles};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore, ServerConfig};

const USAGE: &str = "\
usage:
  magoidb-server DIR [--listen ADDRESS] [--cert FILE --key FILE]
      Start the SQL server for data directory DIR (created if missing or
      empty).
  magoidb-server profile DIR NAME
      Create or update an administrator profile in a stopped data directory
      DIR. Reads the password from stdin.
  magoidb-server admin ADDRESS --as NAME [--ca FILE] COMMAND
      Run an admin command against ADDRESS as NAME. Reads the password for
      NAME from the first line of stdin.

Server options:
  --listen ADDRESS          Bind address (default: 127.0.0.1:5480; TLS is
                            required for non-loopback addresses)
  --cert FILE               PEM TLS certificate chain (requires --key)
  --key FILE                PEM TLS private key (requires --cert)

Admin options:
  --as NAME                 Administrator profile name (required)
  --ca FILE                 Enable TLS; verify server against PEM CA FILE

Admin commands:
  profiles                  List all profiles
  put-profile NAME [FLAGS]  Create or update a profile (reads password from
                            next line of stdin unless --keep-password is set)
                            Flags: --admin, --disabled, --keep-password
  drop-profile NAME         Delete a profile
  create-database NAME      Create a database
  space                     Show what the stored bytes are used for
  retention [FLAGS]         Show how long old versions are kept. With a new
                            window or number, show what the change would drop.
                            Flags: --database NAME (default: all, and those
                            created later), --versions 90d|36h|forever,
                            --at-least N, --snapshots 1d:180d:10|none (which
                            versions older than that are kept: one a day, for
                            180 days, 10 at least), --yes (make the change;
                            the versions it drops are gone for good)
  stop                      Gracefully shut down the server (waits up to 10s
                            for open transactions)";

/// What the command line asks for.
#[derive(Debug, PartialEq)]
enum Command {
    Serve {
        dir: PathBuf,
        listen: String,
        /// The certificate's file and its key's.
        tls: Option<(PathBuf, PathBuf)>,
    },
    Profile {
        dir: PathBuf,
        name: String,
    },
    Admin {
        address: String,
        profile: String,
        ca: Option<PathBuf>,
        ask: Ask,
    },
}

#[derive(Debug, PartialEq)]
enum Ask {
    Profiles,
    PutProfile {
        name: String,
        admin: bool,
        enabled: bool,
        keep_password: bool,
    },
    DropProfile(String),
    CreateDatabase(String),
    Space,
    Retention {
        database: Option<String>,
        change: RetentionChange,
        yes: bool,
    },
    Stop,
}

/// The arguments: those that stand alone, and options with a value or without.
struct Arguments {
    alone: Vec<String>,
    options: Vec<(String, Option<String>)>,
}

impl Arguments {
    /// The options named in `valued` take a value.
    fn of(args: impl Iterator<Item = String>, valued: &[&str]) -> Result<Self, String> {
        let (mut alone, mut options) = (Vec::new(), Vec::new());
        let mut args = args;
        while let Some(arg) = args.next() {
            if !arg.starts_with("--") {
                alone.push(arg);
                continue;
            }
            let value = match valued.contains(&arg.as_str()) {
                false => None,
                true => Some(args.next().ok_or(format!("{arg} needs a value"))?),
            };
            if options.iter().any(|(name, _)| *name == arg) {
                return Err(format!("{arg} given twice"));
            }
            options.push((arg, value));
        }
        Ok(Self { alone, options })
    }

    fn flag(&mut self, name: &str) -> bool {
        let before = self.options.len();
        self.options.retain(|(option, _)| option != name);
        self.options.len() < before
    }

    fn value(&mut self, name: &str) -> Option<String> {
        let at = self.options.iter().position(|(option, _)| option == name)?;
        self.options.remove(at).1
    }

    /// The arguments that stand alone, as many as there are to be, once every option is taken.
    fn end<const N: usize>(self) -> Result<[String; N], String> {
        if let Some((option, _)) = self.options.first() {
            return Err(format!("unexpected option {option}"));
        }
        let count = self.alone.len();
        let alone = self.alone.try_into();
        alone.map_err(|_| format!("{count} arguments where {N} are taken"))
    }
}

fn parse(args: Vec<String>) -> Result<Command, String> {
    let mut args = args.into_iter().peekable();
    match args.peek().map(String::as_str) {
        None => Err("nothing to do".to_string()),
        Some("profile") => {
            args.next();
            let [dir, name] = Arguments::of(args, &[])?.end()?;
            let dir = dir.into();
            Ok(Command::Profile { dir, name })
        }
        Some("admin") => {
            args.next();
            let valued = [
                "--as",
                "--ca",
                "--database",
                "--versions",
                "--at-least",
                "--snapshots",
            ];
            let mut args = Arguments::of(args, &valued)?;
            let profile = args.value("--as").ok_or("--as NAME says who asks")?;
            let ca = args.value("--ca").map(PathBuf::from);
            if args.alone.len() < 2 {
                return Err("an address and a command are needed".to_string());
            }
            let address = args.alone.remove(0);
            let ask = match args.alone.remove(0).as_str() {
                "profiles" => {
                    let [] = args.end()?;
                    Ask::Profiles
                }
                "put-profile" => {
                    let (admin, disabled) = (args.flag("--admin"), args.flag("--disabled"));
                    let keep_password = args.flag("--keep-password");
                    let [name] = args.end()?;
                    Ask::PutProfile {
                        name,
                        admin,
                        enabled: !disabled,
                        keep_password,
                    }
                }
                "drop-profile" => {
                    let [name] = args.end()?;
                    Ask::DropProfile(name)
                }
                "create-database" => {
                    let [name] = args.end()?;
                    Ask::CreateDatabase(name)
                }
                "space" => {
                    let [] = args.end()?;
                    Ask::Space
                }
                "retention" => {
                    let database = args.value("--database");
                    let versions = args.value("--versions").map(|v| v.parse()).transpose()?;
                    let at_least = args.value("--at-least");
                    let number = |v: String| v.parse().map_err(|_| format!("bad --at-least {v}"));
                    let change = RetentionChange {
                        versions,
                        at_least: at_least.map(number).transpose()?,
                        snapshots: (args.value("--snapshots"))
                            .map(|rule| Snapshots::or_none(&rule))
                            .transpose()?,
                    };
                    let yes = args.flag("--yes");
                    if yes && change.is_empty() {
                        return Err("--yes needs --versions, --at-least or --snapshots".to_string());
                    }
                    let [] = args.end()?;
                    Ask::Retention {
                        database,
                        change,
                        yes,
                    }
                }
                "stop" => {
                    let [] = args.end()?;
                    Ask::Stop
                }
                other => return Err(format!("no command {other}")),
            };
            Ok(Command::Admin {
                address,
                profile,
                ca,
                ask,
            })
        }
        Some(_) => {
            let mut args = Arguments::of(args, &["--listen", "--cert", "--key"])?;
            let listen = args.value("--listen");
            let tls = match (args.value("--cert"), args.value("--key")) {
                (None, None) => None,
                (Some(cert), Some(key)) => Some((cert.into(), key.into())),
                _ => return Err("--cert and --key go together".to_string()),
            };
            let [dir] = args.end()?;
            Ok(Command::Serve {
                dir: dir.into(),
                listen: listen.unwrap_or_else(|| "127.0.0.1:5480".to_string()),
                tls,
            })
        }
    }
}

/// A failure, and what was being done.
type Failed = Result<(), String>;

fn doing<T, E: std::fmt::Display>(what: &str, result: Result<T, E>) -> Result<T, String> {
    result.map_err(|err| format!("{what}: {err}"))
}

/// Opens the system in `dir`, in the shape it records. A missing or empty directory gets a new one
/// of the single shape.
fn open(dir: &Path, transactions: usize) -> Result<Engine, String> {
    let mut config = match shape_of(dir) {
        Ok(report) => LocalConfig::of_shape(report.shape),
        Err(engine::Error::Io(err)) if err.kind() == io::ErrorKind::NotFound => {
            let empty = match std::fs::read_dir(dir) {
                Ok(mut entries) => entries.next().is_none(),
                Err(err) => err.kind() == io::ErrorKind::NotFound,
            };
            if !empty {
                return Err(format!(
                    "{} holds files and no system: give a directory that is missing, empty or a \
                     system's",
                    dir.display()
                ));
            }
            eprintln!(
                "making a new system in {}, of one block server and one partition server",
                dir.display()
            );
            LocalConfig::single()
        }
        Err(err) => return Err(format!("reading the shape of {}: {err}", dir.display())),
    };
    config.registry = model::registry();
    // Past it, each transaction takes addresses that are never given out again.
    config.settings.max_idle_sets = transactions;
    doing("opening the system", Engine::local(dir, config))
}

fn serve(dir: &Path, listen: &str, tls: Option<&(PathBuf, PathBuf)>) -> Failed {
    let mut config = Config::default();
    if let Some((cert, key)) = tls {
        config.tls = Some(server_tls(cert, key)?);
    }
    let listener = doing("listening", TcpListener::bind(listen))?;
    let engine = open(dir, config.limits.transactions)?;
    let server = doing("starting", Server::start(engine, listener, config))?;
    println!("listening on {}", server.address());
    server.wait();
    // Whoever read the address may be gone.
    let _ = writeln!(io::stdout(), "stopped");
    Ok(())
}

fn server_tls(cert: &Path, key: &Path) -> Result<Arc<ServerConfig>, String> {
    let what = |path: &Path| format!("reading {}", path.display());
    let chain = doing(&what(cert), CertificateDer::pem_file_iter(cert))?;
    let chain = doing(&what(cert), chain.collect::<Result<Vec<_>, _>>())?;
    let key = doing(&what(key), PrivateKeyDer::from_pem_file(key))?;
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(chain, key);
    Ok(Arc::new(doing("the certificate and its key", config)?))
}

/// Encryption to the server at `address`, whose certificate one in `ca` is to have signed.
fn client_tls(ca: &Path, address: &str) -> Result<Tls, String> {
    let what = format!("reading {}", ca.display());
    let mut roots = RootCertStore::empty();
    for cert in doing(&what, CertificateDer::pem_file_iter(ca))? {
        doing(&what, roots.add(doing(&what, cert)?))?;
    }
    let config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    // The host, without its port, and an IPv6 address without its brackets.
    let host = address.rsplit_once(':').map_or(address, |(host, _)| host);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let name = doing("the server's name", ServerName::try_from(host.to_string()))?;
    Ok((Arc::new(config), name))
}

/// The next line of standard input, asked for at a terminal as the password of `of`.
fn password(of: &str) -> Result<String, String> {
    if io::stdin().is_terminal() {
        eprint!("password of {of} (it is shown as it is typed): ");
        let _ = io::stderr().flush();
    }
    let mut line = String::new();
    doing(
        "reading standard input",
        io::stdin().lock().read_line(&mut line),
    )?;
    // Windows PowerShell pipes a byte order mark ahead of the text.
    let line = line.trim_start_matches('\u{feff}');
    match line.trim_end_matches(['\r', '\n']) {
        "" => Err(format!("standard input gives no password of {of}")),
        password => Ok(password.to_string()),
    }
}

fn profile(dir: &Path, name: &str) -> Failed {
    let password = password(name)?;
    let engine = open(dir, 1)?;
    doing(
        "making the profile",
        profiles::put_admin(&engine, name, &password),
    )?;
    println!("{name} is an administrator");
    Ok(())
}

fn admin(address: &str, profile: &str, ca: Option<&Path>, ask: Ask) -> Failed {
    let secret = password(profile)?;
    let tls = ca.map(|ca| client_tls(ca, address)).transpose()?;
    let mut client = doing("connecting", Client::connect(address, tls))?;
    doing("logging in", client.login(profile, &secret))?;
    let request = match ask {
        Ask::Profiles => {
            for profile in doing("listing the profiles", client.profiles())? {
                let admin = if profile.admin {
                    ", an administrator"
                } else {
                    ""
                };
                let disabled = if profile.enabled { "" } else { ", disabled" };
                println!("{}{admin}{disabled}", profile.name);
            }
            return Ok(());
        }
        Ask::PutProfile {
            name,
            admin,
            enabled,
            keep_password,
        } => Request::PutProfile {
            password: match keep_password {
                true => None,
                false => Some(password(&name)?),
            },
            name,
            admin,
            enabled,
        },
        Ask::DropProfile(name) => Request::DropProfile { name },
        Ask::CreateDatabase(name) => Request::CreateDatabase { name },
        Ask::Space => {
            println!("{}", doing("asking", client.space())?);
            return Ok(());
        }
        Ask::Retention {
            database,
            change,
            yes,
        } => {
            let report = client.retention(database.as_deref(), change, yes);
            println!("{}", doing("asking", report)?);
            if !yes && !change.is_empty() {
                println!("Nothing was changed. Give --yes to make the change.");
            }
            return Ok(());
        }
        Ask::Stop => {
            doing("asking", client.ask(0, &Request::Stop))?;
            // It says when it closes the connection, the last thing it does but for its files.
            return match client.goodbye() {
                Ok(said) if said.code != Code::Closing => Err(said.to_string()),
                Ok(_) | Err(Error::Io(_)) => {
                    println!("the server is stopping");
                    Ok(())
                }
                Err(err) => Err(err.to_string()),
            };
        }
    };
    match doing("asking", client.ask(0, &request))? {
        Answer::Ok => println!("ok"),
        answer => return Err(format!("an answer to something else: {answer:?}")),
    }
    Ok(())
}

fn main() -> ExitCode {
    let command = match parse(std::env::args().skip(1).collect()) {
        Ok(command) => command,
        Err(why) => {
            eprintln!("{why}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let done = match command {
        Command::Serve { dir, listen, tls } => serve(&dir, &listen, tls.as_ref()),
        Command::Profile { dir, name } => profile(&dir, &name),
        Command::Admin {
            address,
            profile,
            ca,
            ask,
        } => admin(&address, &profile, ca.as_deref(), ask),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("error: {why}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use magoidb::engine::Keep;

    use super::*;

    fn parsed(line: &str) -> Result<Command, String> {
        parse(line.split_whitespace().map(str::to_string).collect())
    }

    #[test]
    fn the_command_line() {
        let served = Command::Serve {
            dir: "data".into(),
            listen: "127.0.0.1:5480".into(),
            tls: None,
        };
        assert_eq!(parsed("data"), Ok(served));
        let served = Command::Serve {
            dir: "data".into(),
            listen: "0.0.0.0:1".into(),
            tls: Some(("c.pem".into(), "k.pem".into())),
        };
        let line = "data --listen 0.0.0.0:1 --cert c.pem --key k.pem";
        assert_eq!(parsed(line), Ok(served));
        let profile = Command::Profile {
            dir: "data".into(),
            name: "ann".into(),
        };
        assert_eq!(parsed("profile data ann"), Ok(profile));
        let put = Ask::PutProfile {
            name: "bob".into(),
            admin: true,
            enabled: false,
            keep_password: false,
        };
        let asked = Command::Admin {
            address: "host:1".into(),
            profile: "ann".into(),
            ca: Some("ca.pem".into()),
            ask: put,
        };
        let line = "admin host:1 --as ann --ca ca.pem put-profile bob --admin --disabled";
        assert_eq!(parsed(line), Ok(asked));
        let asked = Command::Admin {
            address: "host:1".into(),
            profile: "ann".into(),
            ca: None,
            ask: Ask::Retention {
                database: Some("shop".into()),
                change: RetentionChange {
                    versions: Some(Keep::For(Duration::from_secs(90 * 24 * 3600))),
                    at_least: Some(5),
                    snapshots: Some(None),
                },
                yes: true,
            },
        };
        let line = "admin host:1 --as ann retention --database shop --versions 90d --at-least 5 \
                    --snapshots none --yes";
        assert_eq!(parsed(line), Ok(asked));
        for refused in [
            "",
            "data --cert c.pem",
            "data more",
            "data --nope",
            "data --listen",
            "data --listen a --listen b",
            "profile data",
            "admin host:1 stop",
            "admin host:1 --as ann",
            "admin host:1 --as ann nope",
            "admin host:1 --as ann stop now",
            "admin host:1 --as ann drop-profile bob --admin",
            "admin host:1 --as ann stop --versions 9d",
            "admin host:1 --as ann retention --yes",
            "admin host:1 --as ann retention --versions 9",
            "admin host:1 --as ann retention --snapshots 9",
            "admin host:1 --as ann retention shop",
        ] {
            assert!(parsed(refused).is_err(), "{refused}");
        }
    }
}
