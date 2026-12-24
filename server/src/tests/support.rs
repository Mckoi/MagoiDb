//! A server on a system of its own, and clients of it.

use std::net::TcpListener;
use std::num::NonZeroU32;
use std::time::Duration;

use magoidb::engine::{Engine, LocalConfig};
use magoidb::model;

use crate::client::{Client, Error, Rows, Tls};
use crate::protocol::{Code, Execute, Failure, Value};
use crate::test_support::TempDir;
use crate::{Config, Limits, Server};

pub(super) const ADMIN: &str = "root";
pub(super) const PASSWORD: &str = "secret";

/// A server, and where its system is. The server goes first.
pub(super) struct Served {
    pub(super) server: Option<Server>,
    pub(super) dir: Option<TempDir>,
}

/// The system's config, with room for every transaction's clients.
pub(super) fn system() -> LocalConfig {
    let mut config = LocalConfig::single();
    config.registry = model::registry();
    config.lookup.sync_journal = false;
    config.block_server.sync_writes = false;
    config.partition_server.sync_log = false;
    config.settings.max_idle_sets = Limits::default().transactions;
    config
}

/// A server's config, its passwords quick to hash.
pub(super) fn config() -> Config {
    Config {
        iterations: NonZeroU32::new(10).unwrap(),
        ..Config::default()
    }
}

fn start(dir: &TempDir, system: LocalConfig, config: Config) -> Server {
    let engine = Engine::local(dir.path(), system).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    Server::start(engine, listener, config).unwrap()
}

/// A server with an administrator, [`ADMIN`], and a database, `shop`, of a table `t` of ids from
/// 1 to `rows` and of nothing else but `n`, 0.
pub(super) fn serve_with(name: &str, config: Config, rows: u32) -> Served {
    serve_by(name, system(), config, rows, None)
}

/// The same of a server that encrypts, its table of 10 rows made through `tls`.
pub(super) fn serve_with_tls(name: &str, config: Config, tls: Option<Tls>) -> Served {
    serve_by(name, system(), config, 10, tls)
}

/// The same of a server on a system of the config `system`.
pub(super) fn serve_on(name: &str, system: LocalConfig, config: Config) -> Served {
    serve_by(name, system, config, 10, None)
}

fn serve_by(
    name: &str,
    system: LocalConfig,
    config: Config,
    rows: u32,
    tls: Option<Tls>,
) -> Served {
    let dir = TempDir::new(name);
    let server = start(&dir, system, config);
    let profiles = &server.inner.profiles;
    profiles.put(ADMIN, Some(PASSWORD), true, true).unwrap();
    server.inner.create_database("shop").unwrap();
    let served = Served {
        server: Some(server),
        dir: Some(dir),
    };
    let mut client = Client::connect(served.server().address(), tls).unwrap();
    client.login(ADMIN, PASSWORD).unwrap();
    let tx = client.begin("shop").unwrap();
    let table = "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER NOT NULL)";
    client.execute(tx, Execute::new(table)).unwrap();
    let ids: Vec<String> = (1..=rows).map(|id| format!("({id}, 0)")).collect();
    for ids in ids.chunks(500) {
        let insert = format!("INSERT INTO t VALUES {}", ids.join(", "));
        client.execute(tx, Execute::new(insert)).unwrap();
    }
    client.commit(tx).unwrap();
    served
}

pub(super) fn serve(name: &str) -> Served {
    serve_with(name, config(), 10)
}

impl Drop for Served {
    /// A test that failed leaves its server: whatever it found still running, the server would
    /// wait for.
    fn drop(&mut self) {
        if std::thread::panicking() {
            std::mem::forget(self.server.take());
        }
    }
}

impl Served {
    /// A server on the system that another had.
    pub(super) fn again(dir: TempDir, system: LocalConfig, config: Config) -> Self {
        Self {
            server: Some(start(&dir, system, config)),
            dir: Some(dir),
        }
    }

    /// Stops the server, and gives its system's directory.
    pub(super) fn stop(mut self) -> TempDir {
        self.server().inner.go_to(crate::Phase::Asked);
        self.wait_for_end()
    }

    /// Waits until the server has been stopped.
    pub(super) fn wait(mut self) -> TempDir {
        self.wait_for_end()
    }

    fn wait_for_end(&mut self) -> TempDir {
        self.server.take().expect("it runs").wait();
        self.dir.take().expect("there until the end")
    }

    pub(super) fn server(&self) -> &Server {
        self.server.as_ref().expect("it runs")
    }

    /// A client logged in as the administrator.
    pub(super) fn client(&self) -> Client {
        let mut client = self.connect();
        client.login(ADMIN, PASSWORD).unwrap();
        client
    }

    /// A client not logged in.
    pub(super) fn connect(&self) -> Client {
        let mut client = Client::connect(self.server().address(), None).unwrap();
        // A test that waits longer has failed.
        client.timeout = Some(Duration::from_secs(60));
        client
    }

    /// The one value `sql` gives, in a transaction of its own.
    pub(super) fn value(&self, sql: &str) -> Value {
        let mut client = self.client();
        let tx = client.begin("shop").unwrap();
        let rows = client.execute(tx, Execute::new(sql)).unwrap();
        one(&rows)
    }

    /// Drops the server, as a program that ends does, and gives its system's directory.
    pub(super) fn drop_server(mut self) -> TempDir {
        drop(self.server.take());
        self.dir.take().expect("there until the end")
    }

    pub(super) fn connections(&self) -> usize {
        crate::lock(&self.server().inner.state).connections
    }

    pub(super) fn transactions(&self) -> usize {
        crate::lock(&self.server().inner.state).transactions
    }
}

pub(super) fn one(rows: &Rows) -> Value {
    assert_eq!(rows.rows.len(), 1, "{rows:?}");
    rows.rows[0][0].clone()
}

/// What the server said went wrong.
pub(super) fn failure<T: std::fmt::Debug>(result: Result<T, Error>) -> Failure {
    match result {
        Err(Error::Failed(failure)) => failure,
        other => panic!("no failure of a request: {other:?}"),
    }
}

/// The code of what went wrong, and whether it ended the transaction.
pub(super) fn code<T: std::fmt::Debug>(result: Result<T, Error>) -> (Code, bool) {
    let failure = failure(result);
    (failure.code, failure.ended)
}

/// A statement that runs until it is stopped: the rows of `t`, with themselves, eight times over.
pub(super) fn endless() -> Execute {
    let from = ["t a", "t b", "t c", "t d", "t e", "t f", "t g", "t h"];
    let from = from.join(", ");
    let sum = "a.id + b.id + c.id + d.id + e.id + f.id + g.id + h.id";
    Execute::new(format!("SELECT count(*) FROM {from} WHERE {sum} < 0"))
}

/// Waits until `done`, which it is soon.
pub(super) fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..1_000 {
        if done() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("not within 10 s: {what}");
}
