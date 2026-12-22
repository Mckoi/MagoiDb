//! A TCP server for SQL clients over `magoidb::sql` (`docs/sql-server-plan.md`): a client logs in,
//! begins transactions, runs SQL in them, and commits or rolls back. Several transactions can
//! be open on one connection, each on a thread of its own.
//! `docs/client-implementors/sql-protocol.md` is what a client speaks.
//!
//! ```no_run
//! use std::net::TcpListener;
//!
//! use magoidb::engine::{LocalConfig, Engine};
//! use magoidb::model;
//! use magoidb_server::{Config, Server};
//!
//! let config = Config::default();
//! let mut system = LocalConfig::single();
//! system.registry = model::registry();
//! system.settings.max_idle_sets = config.limits.transactions;
//! let engine = Engine::local("data", system)?;
//! let server = Server::start(engine, TcpListener::bind("127.0.0.1:5480")?, config)?;
//! server.wait();
//! # Ok::<_, Box<dyn std::error::Error>>(())
//! ```

mod failures;
mod outgoing;
mod pool;
pub mod profiles;
pub mod protocol;
mod session;
pub mod stream;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
mod uploads;
mod worker;

pub mod client;

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::num::NonZeroU32;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use magoidb::engine::{self, Connector, Engine, LocalConnector, TreeCaps};
use magoidb::model::tables::{self, Db};

use pool::Pool;
use profiles::Profiles;
use protocol::{Code, Failure, MAX_FRAME};

/// The most requests other than transactions' that threads of the pool are at.
const TASKS: usize = 16;

/// Locks a mutex even if a thread panicked while it held it: what it guards is valid between
/// calls.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a server allows (`docs/sql-server-plan.md`, section 5).
#[derive(Debug, Clone)]
pub struct Limits {
    pub connections: usize,
    /// The transactions open at once, and on one connection.
    pub transactions: usize,
    pub transactions_each: usize,
    /// The requests waiting at once for a transaction.
    pub requests: usize,
    /// The bytes of their bodies at which the next is refused, 1 or more: one alone may be longer.
    pub request_bytes: usize,
    /// How long a client may take to log in.
    pub login: Duration,
    /// How long a transaction stays open with no request.
    pub idle_transaction: Duration,
    /// How long a connection stays open with no frame and nothing running.
    pub idle_connection: Duration,
    /// How long a write to a client may wait.
    pub write: Duration,
    /// How long the transactions open are waited for when the server stops.
    pub stop: Duration,
    /// The bytes of rows a statement may hold.
    pub memory: u64,
    /// The bytes of results held for a transaction.
    pub results: u64,
    /// The longest large value that a statement loads whole.
    pub loaded: u64,
    /// The uploads that run at once on a connection, and the bytes of one that a client may send
    /// ahead of what the server said it has taken.
    pub uploads: usize,
    pub ahead: u64,
    /// The longest upload: `u64::MAX`, as it is unless an operator sets one, for no limit.
    pub upload: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 256,
            transactions: 64,
            transactions_each: 32,
            requests: 64,
            request_bytes: MAX_FRAME,
            login: Duration::from_secs(10),
            idle_transaction: Duration::from_secs(5 * 60),
            idle_connection: Duration::from_secs(10 * 60),
            write: Duration::from_secs(30),
            stop: Duration::from_secs(10),
            memory: 128 << 20,
            results: 64 << 20,
            loaded: 64 << 20,
            uploads: 4,
            ahead: 1 << 20,
            upload: u64::MAX,
        }
    }
}

/// How a server runs.
#[derive(Clone)]
pub struct Config {
    /// What encrypts the connections. A listener off the loopback address needs it.
    pub tls: Option<Arc<rustls::ServerConfig>>,
    pub limits: Limits,
    /// The rounds a new password is hashed by.
    pub iterations: NonZeroU32,
}

impl Default for Config {
    /// No encryption, so on the loopback address alone.
    fn default() -> Self {
        Self {
            tls: None,
            limits: Limits::default(),
            iterations: NonZeroU32::new(profiles::ITERATIONS).expect("not zero"),
        }
    }
}

/// How far a server is from its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    Running,
    /// An administrator asked it to stop.
    Asked,
    /// No transaction is begun, and those open are waited for.
    Draining,
    /// Every connection is closed.
    Ending,
}

struct State {
    phase: Phase,
    connections: usize,
    transactions: usize,
    /// The other requests that threads of the pool are at.
    tasks: usize,
}

/// What the connections share.
struct Inner<C: Connector> {
    engine: Engine<C>,
    config: Config,
    profiles: Profiles<C>,
    /// The databases used so far: the clones of a handle share its row ids.
    databases: Mutex<HashMap<String, Db<C>>>,
    pool: Pool,
    state: Mutex<State>,
    changed: Condvar,
}

impl<C: Connector> Inner<C> {
    fn limits(&self) -> &Limits {
        &self.config.limits
    }

    fn phase(&self) -> Phase {
        lock(&self.state).phase
    }

    /// Goes on to `phase`, if it is not past it.
    fn go_to(&self, phase: Phase) {
        let mut state = lock(&self.state);
        state.phase = state.phase.max(phase);
        drop(state);
        self.changed.notify_all();
    }

    /// Waits until `done`, `most` at the longest.
    fn wait_until(&self, most: Duration, done: impl Fn(&State) -> bool) {
        let start = Instant::now();
        let mut state = lock(&self.state);
        while !done(&state) {
            let Some(left) = most.checked_sub(start.elapsed()) else {
                return;
            };
            let waited = self.changed.wait_timeout(state, left);
            state = waited.unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// The database `name`.
    fn database(&self, name: &str) -> Result<Db<C>, engine::Error> {
        if let Some(db) = lock(&self.databases).get(name) {
            return Ok(db.clone());
        }
        let db = Db::new(&self.engine.partition(name)?)?;
        // Another thread's may be there by now: its row ids are the ones to share.
        let mut databases = lock(&self.databases);
        Ok(databases.entry(name.to_string()).or_insert(db).clone())
    }

    fn create_database(&self, name: &str) -> Result<(), engine::Error> {
        self.engine
            .create_partition(name, tables::KIND, TreeCaps::DEFAULT)
    }
}

/// A count of the server's, held: of its connections or its open transactions.
struct Permit<C: Connector> {
    server: Arc<Inner<C>>,
    of: fn(&mut State) -> &mut usize,
}

impl<C: Connector> Permit<C> {
    fn connection(server: &Arc<Inner<C>>) -> Option<Self> {
        let most = server.limits().connections;
        Self::take(server, |state| &mut state.connections, most, Phase::Asked)
    }

    /// One of the server's open transactions, or why there is none to be had.
    fn transaction(server: &Arc<Inner<C>>) -> Result<Self, Failure> {
        let most = server.limits().transactions;
        match Self::take(server, |state| &mut state.transactions, most, Phase::Asked) {
            Some(permit) => Ok(permit),
            None if server.phase() > Phase::Asked => {
                Err(Failure::new(Code::Closing, "the server is stopping"))
            }
            None => {
                let text = "the server has no room for another transaction now";
                Err(Failure::new(Code::TooManyTransactions, text).retry())
            }
        }
    }

    /// A request that runs on a thread of the pool, and is none of a transaction's.
    fn task(server: &Arc<Inner<C>>) -> Option<Self> {
        Self::take(server, |state| &mut state.tasks, TASKS, Phase::Draining)
    }

    fn take(
        server: &Arc<Inner<C>>,
        of: fn(&mut State) -> &mut usize,
        most: usize,
        last: Phase,
    ) -> Option<Self> {
        let mut state = lock(&server.state);
        if state.phase > last || *of(&mut state) >= most {
            return None;
        }
        *of(&mut state) += 1;
        Some(Self {
            server: Arc::clone(server),
            of,
        })
    }
}

impl<C: Connector> Drop for Permit<C> {
    fn drop(&mut self) {
        *(self.of)(&mut lock(&self.server.state)) -= 1;
        self.server.changed.notify_all();
    }
}

/// A server that runs. Dropped, it stops at once.
pub struct Server<C: Connector = LocalConnector> {
    inner: Arc<Inner<C>>,
    address: SocketAddr,
    accepting: Option<JoinHandle<()>>,
}

impl<C: Connector> Server<C> {
    /// Serves the system `engine` to the clients that connect to `listener`. Fails as
    /// [`InvalidInput`](io::ErrorKind::InvalidInput) for a listener off the loopback address
    /// with no encryption, and for a [`Limits::request_bytes`] of 0, with which every request
    /// behind a `Begin` would be refused.
    ///
    /// The system's `max_idle_sets` is to be [`Limits::transactions`] or more: past it, each
    /// transaction takes two addresses that are never given out again.
    pub fn start(engine: Engine<C>, listener: TcpListener, config: Config) -> io::Result<Self> {
        let address = listener.local_addr()?;
        if config.tls.is_none() && !address.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{address} is not a loopback address: it needs a certificate"),
            ));
        }
        if config.limits.request_bytes == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the limit `request_bytes` is 0: it is 1 or more",
            ));
        }
        let profiles = Profiles::open(&engine, config.iterations)?;
        let inner = Arc::new(Inner {
            engine,
            config,
            profiles,
            databases: Mutex::default(),
            pool: Pool::default(),
            state: Mutex::new(State {
                phase: Phase::Running,
                connections: 0,
                transactions: 0,
                tasks: 0,
            }),
            changed: Condvar::new(),
        });
        let server = Arc::clone(&inner);
        let accepting = thread::Builder::new()
            .name("magoidb-server listener".into())
            .spawn(move || accept(&server, &listener))?;
        Ok(Self {
            inner,
            address,
            accepting: Some(accepting),
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Waits until an administrator stops the server, and stops it.
    pub fn wait(self) {
        let asked = |state: &State| state.phase >= Phase::Asked;
        while self.inner.phase() < Phase::Asked {
            self.inner.wait_until(Duration::from_secs(3_600), asked);
        }
        self.stop();
    }

    /// Stops the server: begins no more transactions, waits [`Limits::stop`] at the longest for
    /// those open, stops the statements still running, and closes every connection. Returns
    /// once nothing runs: a commit that has started runs to its end.
    pub fn stop(self) {
        self.inner.go_to(Phase::Draining);
        let wait = self.inner.limits().stop;
        self.inner.wait_until(wait, |state| state.transactions == 0);
        // Dropped, it ends.
    }

    fn end(&mut self) {
        self.inner.go_to(Phase::Ending);
        // The listener waits for a connection, and looks at the phase once it has one.
        let mut wake = self.address;
        if wake.ip().is_unspecified() {
            // One of IPv6 may take no connection of IPv4.
            wake.set_ip(match wake.is_ipv6() {
                true => Ipv6Addr::LOCALHOST.into(),
                false => Ipv4Addr::LOCALHOST.into(),
            });
        }
        let woken = TcpStream::connect_timeout(&wake, Duration::from_secs(1));
        if let Some(accepting) = self.accepting.take()
            && woken.is_ok()
        {
            let _ = accepting.join();
        }
        let ended = |state: &State| state.connections + state.transactions + state.tasks == 0;
        while !ended(&lock(&self.inner.state)) {
            self.inner.wait_until(Duration::from_secs(3_600), ended);
        }
        // The threads that were at something let go of the server, and so of its system, which
        // stops with its last handle.
        for _ in 0..1_000 {
            if Arc::strong_count(&self.inner) == 1 {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }
}

impl<C: Connector> Drop for Server<C> {
    fn drop(&mut self) {
        self.end();
    }
}

/// Gives each connection a thread, until the server ends.
fn accept<C: Connector>(server: &Arc<Inner<C>>, listener: &TcpListener) {
    for socket in listener.incoming() {
        if server.phase() == Phase::Ending {
            return;
        }
        let Ok(socket) = socket else {
            // Out of sockets, say: those open go on.
            thread::sleep(Duration::from_millis(20));
            continue;
        };
        let Some(permit) = Permit::connection(server) else {
            session::refuse(server, socket);
            continue;
        };
        let server = Arc::clone(server);
        // With no thread to be had, the socket is dropped, and its client sees it end.
        let _ = thread::Builder::new()
            .name("magoidb-server connection".into())
            .spawn(move || session::serve(server, socket, permit));
    }
}
