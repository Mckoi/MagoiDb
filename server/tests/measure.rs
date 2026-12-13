//! What the server costs beside the same work in process (`docs/sql-server-plan.md`, step 9): a
//! point query and a one-row commit by 1, 8 and 32 clients, plain and encrypted, and 100 one-row
//! inserts as a batch. Run by hand, in release, on the laptop server:
//!
//! ```text
//! MEASURE_DIR=/somewhere MEASURE_SECONDS=10 \
//!     cargo test --release --test measure -- --ignored --nocapture
//! ```

use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use magoidb::engine::{Engine, LocalConfig};
use magoidb::model::{self, tables};
use magoidb::sql::{self, Params};
use magoidb_server::client::{Client, Tls};
use magoidb_server::protocol::{Execute, Part, Request, Value};
use magoidb_server::{Config, Server, profiles};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore, ServerConfig};

const ROWS: i64 = 10_000;
const SELECT: &str = "SELECT n FROM t WHERE id = ?";
const UPDATE: &str = "UPDATE t SET n = n + 1 WHERE id = ?";

/// Runs `one`, given a client and a count, over and over on each of `clients` for a while: how many
/// a second, and the median and the 99th percentile.
fn run<T: Send>(name: &str, clients: Vec<T>, one: impl Fn(&mut T, i64) + Sync) {
    if std::env::var("MEASURE_ONLY").is_ok_and(|only| !name.contains(&only)) {
        return;
    }
    let seconds = std::env::var("MEASURE_SECONDS").map_or(5, |s| s.parse().unwrap());
    let all = clients.len();
    let end = Instant::now() + Duration::from_secs(seconds);
    let mut times: Vec<Duration> = thread::scope(|scope| {
        let threads: Vec<_> = (clients.into_iter().enumerate())
            .map(|(n, mut client)| {
                let one = &one;
                scope.spawn(move || {
                    let mut times = Vec::new();
                    // Each writes rows of its own.
                    let mut id = 1 + n as i64;
                    while Instant::now() < end {
                        let start = Instant::now();
                        one(&mut client, id);
                        times.push(start.elapsed());
                        id = 1 + (id - 1 + all as i64) % (ROWS / all as i64 * all as i64);
                    }
                    times
                })
            })
            .collect();
        (threads.into_iter())
            .flat_map(|thread| thread.join().unwrap())
            .collect()
    });
    times.sort();
    let (rate, at) = (times.len() as u64 / seconds, |n: usize| {
        times[times.len() * n / 100]
    });
    println!(
        "{name:<44} {all:>2} clients {rate:>7} a second, {:>9.1?} {:>9.1?}",
        at(50),
        at(99)
    );
}

fn cert(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/certs")
        .join(name)
}

fn server_tls() -> Arc<ServerConfig> {
    let chain = CertificateDer::pem_file_iter(cert("server.pem")).unwrap();
    let key = PrivateKeyDer::from_pem_file(cert("server.key")).unwrap();
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(chain.map(Result::unwrap).collect(), key);
    Arc::new(config.unwrap())
}

fn client_tls() -> Tls {
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(cert("ca.pem")).unwrap())
        .unwrap();
    let config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    (Arc::new(config), ServerName::try_from("localhost").unwrap())
}

fn connect(address: SocketAddr, tls: bool) -> Client {
    let mut client = Client::connect(address, tls.then(client_tls)).unwrap();
    client.login("root", "secret").unwrap();
    client
}

fn batch(client: &mut Client, sql: &str, id: i64) {
    let begin = Part::Begin {
        database: "shop".into(),
    };
    let commit = Part::Commit {
        unless_failed: false,
    };
    let statement = Part::Execute(Execute::new(sql).with([Value::Integer(id)]));
    let tx = client.new_transaction();
    client.batch(tx, vec![begin, statement, commit]).unwrap();
}

#[test]
#[ignore = "a measurement, some minutes"]
fn the_server_beside_the_same_work_in_process() {
    let under = std::env::var("MEASURE_DIR").map_or(std::env::temp_dir(), PathBuf::from);
    let dir = under.join(format!("magoidb-server-measure-{}", std::process::id()));
    let mut system = LocalConfig::single();
    system.registry = model::registry();
    system.settings.max_idle_sets = 64;
    let engine = Engine::local(&dir, system).unwrap();
    profiles::put_admin(&engine, "root", "secret").unwrap();
    let start = |tls: bool| {
        let config = Config {
            tls: tls.then(server_tls),
            ..Config::default()
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        Server::start(engine.clone(), listener, config).unwrap()
    };
    let (plain, encrypted) = (start(false), start(true));
    let mut client = connect(plain.address(), false);
    let name = "shop".into();
    client.ask(0, &Request::CreateDatabase { name }).unwrap();
    let tx = client.begin("shop").unwrap();
    let table = "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER)";
    client.execute(tx, Execute::new(table)).unwrap();
    for from in (1..=ROWS).step_by(1_000) {
        let rows: Vec<String> = (from..from + 1_000)
            .map(|id| format!("({id}, 0)"))
            .collect();
        let insert = format!("INSERT INTO t VALUES {}", rows.join(", "));
        client.execute(tx, Execute::new(insert)).unwrap();
    }
    client.commit(tx).unwrap();

    let db = tables::Db::new(&engine.partition("shop").unwrap()).unwrap();
    let in_process = |db: &mut tables::Db, sql: &str, id: i64| {
        let mut tx = db.begin().unwrap();
        let prepared = sql::prepare(sql).unwrap();
        let params = Params::positional([tables::Value::Integer(id)]);
        sql::execute(&mut tx, &prepared, &params).unwrap();
        tx.commit().unwrap();
    };
    for (what, sql) in [("a point query", SELECT), ("a one-row commit", UPDATE)] {
        for clients in [1, 8, 32] {
            let handles = vec![db.clone(); clients];
            run(&format!("{what}, in process"), handles, |db, id| {
                in_process(db, sql, id)
            });
            for (server, tls) in [(&plain, false), (&encrypted, true)] {
                let how = if tls { "TLS" } else { "plain" };
                let connected = || {
                    (0..clients)
                        .map(|_| connect(server.address(), tls))
                        .collect()
                };
                run(
                    &format!("{what}, {how}, three requests"),
                    connected(),
                    |client, id| {
                        let tx = client.begin("shop").unwrap();
                        let statement = Execute::new(sql).with([Value::Integer(id)]);
                        client.execute(tx, statement).unwrap();
                        client.commit(tx).unwrap();
                    },
                );
                run(
                    &format!("{what}, {how}, a batch"),
                    connected(),
                    |client, id| {
                        batch(client, sql, id);
                    },
                );
            }
        }
    }

    // 100 one-row inserts in a transaction, each text parsed again.
    let insert = |id: i64| format!("INSERT INTO t VALUES ({id}, 0)");
    let next = std::cell::Cell::new(ROWS + 1);
    let ids = || {
        let from = next.get();
        next.set(from + 100);
        from..from + 100
    };
    let median = |name: &str, run: &mut dyn FnMut()| {
        let mut times: Vec<Duration> = (0..60)
            .map(|_| {
                let start = Instant::now();
                run();
                start.elapsed()
            })
            .collect();
        times.sort();
        println!(
            "100 one-row inserts, {name:<24} {:?} at the median",
            times[30]
        );
    };
    median("in process", &mut || {
        let mut tx = db.begin().unwrap();
        for id in ids() {
            let prepared = sql::prepare(&insert(id)).unwrap();
            sql::execute(&mut tx, &prepared, &Params::new()).unwrap();
        }
        tx.commit().unwrap();
    });
    for (server, tls) in [(&plain, false), (&encrypted, true)] {
        let mut client = connect(server.address(), tls);
        let how = if tls { "TLS" } else { "plain" };
        median(&format!("{how}, a batch"), &mut || {
            let mut parts = vec![Part::Begin {
                database: "shop".into(),
            }];
            parts.extend(ids().map(|id| Part::Execute(Execute::new(insert(id)))));
            parts.push(Part::Commit {
                unless_failed: false,
            });
            let tx = client.new_transaction();
            client.batch(tx, parts).unwrap();
        });
        median(&format!("{how}, one by one"), &mut || {
            let tx = client.begin("shop").unwrap();
            for id in ids() {
                client.execute(tx, Execute::new(insert(id))).unwrap();
            }
            client.commit(tx).unwrap();
        });
    }
    drop((plain, encrypted, db, client, engine));
    let _ = std::fs::remove_dir_all(&dir);
}
