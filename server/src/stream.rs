//! A connected socket, plain or TLS, cut into one [`Reader`] and one [`Writer`], each for a
//! thread of its own.
//!
//! **Reads.** On Windows a blocked `read` is not woken by a `shutdown` from another thread,
//! and a `read` with a timeout can fail with OS error 997 (`docs/sql-server-plan.md`, section
//! 15). So the socket's read timeout, [`TICK`], is met by `peek` alone, and a `read` is made
//! only once there is something to take. Whoever reads gets [`Read::Idle`] at each tick, and
//! looks then at whatever may end the connection.
//!
//! **TLS.** `rustls` has one state for both directions, behind a lock that is never held
//! across a socket call: the reader takes bytes from the socket, then the lock; the writer
//! seals under the lock into a buffer, lets go, and sends. After the handshake the writer
//! alone sends, what TLS itself has to say among it ([`Reader::has_output`]), so that its
//! records leave in order.

use std::io::{self, ErrorKind, Read as _, Write as _};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

#[cfg(test)]
mod tests;

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, Connection, ServerConfig, ServerConnection};

/// The longest a read waits before it gives [`Read::Idle`].
pub const TICK: Duration = Duration::from_millis(250);

/// The most bytes taken from the socket at a time.
const PIECE: usize = 64 << 10;

/// What one read gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Read {
    /// Bytes, added to the buffer given.
    Data,
    /// None within [`TICK`], or none of the application's.
    Idle,
    /// The other side has ended the connection.
    End,
}

/// The side of a connection whose TLS handshake is made.
pub enum Side {
    Plain,
    Server(Arc<ServerConfig>),
    Client(Arc<ClientConfig>, ServerName<'static>),
}

struct Shared {
    socket: TcpStream,
    tls: Option<Mutex<Connection>>,
}

impl Shared {
    /// The TLS state, locked even if a thread panicked while it held it: it is valid between
    /// calls.
    fn tls(&self) -> Option<MutexGuard<'_, Connection>> {
        let tls = self.tls.as_ref()?;
        Some(tls.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// The half of a connection that receives.
pub struct Reader {
    shared: Arc<Shared>,
    /// Where the socket's bytes are taken.
    raw: Vec<u8>,
    /// What came with the handshake's last flight.
    early: Vec<u8>,
    /// Whether TLS said that nothing more comes.
    ended: bool,
}

/// The half of a connection that sends.
pub struct Writer {
    shared: Arc<Shared>,
    /// What is sealed and not yet sent.
    sealed: Vec<u8>,
}

/// Cuts `socket` in two, its TLS handshake made first on the thread that calls. The handshake
/// is given up, as [`ErrorKind::TimedOut`], once `give_up` says so, which it is asked at each
/// [`TICK`] and at each piece received. A write that cannot go on for `write_timeout` fails,
/// and the connection is not to be used after it.
pub fn split(
    socket: TcpStream,
    side: Side,
    write_timeout: Duration,
    give_up: impl Fn() -> bool,
) -> io::Result<(Reader, Writer)> {
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(TICK))?;
    socket.set_write_timeout(Some(write_timeout))?;
    let tls = match side {
        Side::Plain => None,
        Side::Server(config) => Some(ServerConnection::new(config).map(Connection::from)),
        Side::Client(config, name) => {
            Some(ClientConnection::new(config, name).map(Connection::from))
        }
    };
    let tls = tls.transpose().map_err(io::Error::other)?;
    let shared = Arc::new(Shared {
        socket,
        tls: tls.map(Mutex::new),
    });
    let mut reader = Reader {
        shared: Arc::clone(&shared),
        raw: vec![0; PIECE],
        early: Vec::new(),
        ended: false,
    };
    let mut writer = Writer {
        shared,
        sealed: Vec::new(),
    };
    let mut early = Vec::new();
    while reader.shared.tls().is_some_and(|tls| tls.is_handshaking()) {
        writer.flush()?;
        // What the last flush sent may have been the end of it.
        if !reader.shared.tls().is_some_and(|tls| tls.is_handshaking()) {
            break;
        }
        if give_up() {
            return Err(ErrorKind::TimedOut.into());
        }
        match reader.read(&mut early) {
            Ok(Read::Data | Read::Idle) => {}
            Ok(Read::End) => return Err(ErrorKind::UnexpectedEof.into()),
            Err(err) => {
                // The alert that says why.
                let _ = writer.flush();
                return Err(err);
            }
        }
    }
    writer.flush()?;
    reader.early = early;
    Ok((reader, writer))
}

impl Reader {
    /// Adds what has come to `into`, waiting up to [`TICK`] for it. An error ends the
    /// connection; TLS may have an alert to send about it ([`has_output`](Self::has_output)).
    pub fn read(&mut self, into: &mut Vec<u8>) -> io::Result<Read> {
        if !self.early.is_empty() {
            into.append(&mut self.early);
            return Ok(Read::Data);
        }
        if self.ended {
            return Ok(Read::End);
        }
        match self.shared.socket.peek(&mut [0]) {
            Ok(0) => return Ok(Read::End),
            Ok(_) => {}
            Err(err) if is_wait(&err) => return Ok(Read::Idle),
            Err(err) => return Err(err),
        }
        let n = match (&self.shared.socket).read(&mut self.raw) {
            Ok(0) => return Ok(Read::End),
            Ok(n) => n,
            Err(err) if is_wait(&err) => return Ok(Read::Idle),
            Err(err) => return Err(err),
        };
        let before = into.len();
        match self.shared.tls() {
            None => into.extend_from_slice(&self.raw[..n]),
            Some(mut tls) => self.ended = open(&mut tls, &self.raw[..n], into)?,
        }
        Ok(match (into.len() > before, self.ended) {
            (true, _) => Read::Data,
            (false, true) => Read::End,
            (false, false) => Read::Idle,
        })
    }

    /// Ends both halves, a write that waits among them where the system lets it.
    pub fn close(&self) {
        let _ = self.shared.socket.shutdown(Shutdown::Both);
    }

    /// Whether TLS has something of its own to send, such as an alert: the writer's
    /// [`flush`](Writer::flush) sends it.
    pub fn has_output(&self) -> bool {
        self.shared.tls().is_some_and(|tls| tls.wants_write())
    }
}

/// Opens `raw`, as received, adding the application's bytes to `into`: whether the other side
/// said that nothing more comes.
fn open(tls: &mut Connection, mut raw: &[u8], into: &mut Vec<u8>) -> io::Result<bool> {
    while !raw.is_empty() {
        tls.read_tls(&mut raw)?;
        let state = tls
            .process_new_packets()
            .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
        // What was opened is taken each time: `read_tls` takes no more until it is.
        let at = into.len();
        into.resize(at + state.plaintext_bytes_to_read(), 0);
        tls.reader().read_exact(&mut into[at..])?;
        if state.peer_has_closed() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a read ended for want of something to take.
fn is_wait(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
    )
}

impl Writer {
    /// Sends `bytes`, after what TLS has of its own to send.
    pub fn send(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        if self.shared.tls.is_none() {
            return (&self.shared.socket).write_all(bytes);
        }
        loop {
            self.sealed.clear();
            if let Some(mut tls) = self.shared.tls() {
                // It takes as much as its buffer has room for. A connection that failed takes
                // nothing, and still has its alert to send.
                if !bytes.is_empty() {
                    let taken = tls.writer().write(bytes)?;
                    bytes = &bytes[taken..];
                }
                while tls.wants_write() {
                    tls.write_tls(&mut self.sealed)?;
                }
            }
            if self.sealed.is_empty() {
                return Ok(());
            }
            (&self.shared.socket).write_all(&self.sealed)?;
            if bytes.is_empty() {
                return Ok(());
            }
        }
    }

    /// Sends what TLS has of its own to send, if anything.
    pub fn flush(&mut self) -> io::Result<()> {
        self.send(&[])
    }

    /// Says that nothing more comes, and ends the sending half.
    pub fn finish(&mut self) -> io::Result<()> {
        if let Some(mut tls) = self.shared.tls() {
            tls.send_close_notify();
        }
        self.flush()?;
        self.shared.socket.shutdown(Shutdown::Write)
    }
}

impl Drop for Writer {
    /// Ends both halves: the reader's next read ends.
    fn drop(&mut self) {
        let _ = self.shared.socket.shutdown(Shutdown::Both);
    }
}
