//! Large values on their way in (`docs/sql-server-plan.md`, section 7): an upload is stored as it
//! comes, on a thread of the pool, with no transaction open, and is then a parameter of any
//! transaction on its database for as long as the connection lives.
//!
//! The reader's thread hands each piece over and never waits: what the client may send ahead of the
//! last `More` bounds what waits here.

use std::collections::{HashMap, VecDeque};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use magoidb::engine::{Connector, StopReason, Uploaded};

use crate::profiles::Action;
use crate::protocol::{Answer, Code, Failure};
use crate::session::{Connection, Pending, Working};
use crate::{Permit, failures, lock};

/// How many of a connection's uploads that failed last are known still.
const FAILED: u64 = 1_000;

/// What a client sent of an upload, waiting to be stored.
#[derive(Default)]
struct Coming {
    pieces: VecDeque<Vec<u8>>,
    /// The bytes sent, and how many of them the last `More` said were taken.
    sent: u64,
    taken: u64,
    finished: bool,
    /// Nothing more is stored: it was let go of, or the connection ends.
    closed: bool,
}

#[derive(Default)]
struct Upload {
    coming: Mutex<Coming>,
    more: Condvar,
}

enum Next {
    Piece(Vec<u8>),
    Finish,
    Closed,
    /// Nothing came in time.
    Idle,
}

impl Upload {
    fn next(&self, idle: Duration) -> Next {
        let start = Instant::now();
        let mut coming = lock(&self.coming);
        loop {
            if coming.closed {
                return Next::Closed;
            }
            if let Some(piece) = coming.pieces.pop_front() {
                return Next::Piece(piece);
            }
            if coming.finished {
                return Next::Finish;
            }
            let Some(left) = idle.checked_sub(start.elapsed()) else {
                return Next::Idle;
            };
            let waited = self.more.wait_timeout(coming, left);
            coming = waited.unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn close(&self) {
        let mut coming = lock(&self.coming);
        coming.closed = true;
        coming.pieces.clear();
        drop(coming);
        self.more.notify_one();
    }
}

/// An upload of a connection, by its request's number.
#[derive(Clone)]
enum Known {
    Running(Arc<Upload>),
    Done(Uploaded),
    /// It failed, as the connection's failure of this number. What its client still sends, not
    /// knowing yet, is passed over.
    Failed(u64),
}

/// A connection's uploads.
#[derive(Default)]
pub(crate) struct Uploads {
    known: Mutex<HashMap<u32, Known>>,
    failures: AtomicU64,
}

impl Uploads {
    /// Whether the number `number` is an upload's, and so no other request's. One that failed
    /// gives it back.
    pub(crate) fn holds(&self, number: u32) -> bool {
        let mut known = lock(&self.known);
        match known.get(&number) {
            None => false,
            Some(Known::Failed(_)) => {
                known.remove(&number);
                false
            }
            Some(_) => true,
        }
    }

    fn running(&self) -> usize {
        let known = lock(&self.known);
        (known.values())
            .filter(|known| matches!(known, Known::Running(_)))
            .count()
    }

    /// The upload `number`, if it is finished.
    pub(crate) fn finished(&self, number: u32) -> Option<Uploaded> {
        match lock(&self.known).get(&number) {
            Some(Known::Done(uploaded)) => Some(uploaded.clone()),
            _ => None,
        }
    }

    /// Takes `bytes` of the upload `number`, `ahead` past the last `More` at the most. An error
    /// closes the connection.
    pub(crate) fn data(&self, number: u32, bytes: Vec<u8>, ahead: u64) -> Result<(), Failure> {
        let known = lock(&self.known).get(&number).cloned();
        let upload = match known {
            Some(Known::Running(upload)) => upload,
            Some(Known::Failed(_)) => return Ok(()),
            _ => return Err(no_upload(number)),
        };
        let mut coming = lock(&upload.coming);
        if coming.finished {
            return Err(Failure::new(Code::Unexpected, "`Data` after its `Finish`"));
        }
        coming.sent += bytes.len() as u64;
        if coming.sent > coming.taken + ahead {
            let text = format!("more than {ahead} bytes sent ahead of the last `More`");
            return Err(Failure::new(Code::TooFarAhead, text));
        }
        if !coming.closed {
            coming.pieces.push_back(bytes);
        }
        drop(coming);
        upload.more.notify_one();
        Ok(())
    }

    /// All of the upload `number` has been sent. An error closes the connection.
    pub(crate) fn finish(&self, number: u32) -> Result<(), Failure> {
        match lock(&self.known).get(&number) {
            Some(Known::Running(upload)) => {
                lock(&upload.coming).finished = true;
                upload.more.notify_one();
                Ok(())
            }
            Some(Known::Failed(_)) => Ok(()),
            _ => Err(no_upload(number)),
        }
    }

    /// Lets go of the upload `number`, finished or not: whether there was one.
    pub(crate) fn discard(&self, number: u32) -> bool {
        let mut known = lock(&self.known);
        match known.get(&number) {
            Some(Known::Running(upload)) => upload.close(),
            Some(Known::Done(_)) => drop(known.remove(&number)),
            Some(Known::Failed(_)) | None => return false,
        }
        true
    }

    /// The connection ends.
    pub(crate) fn close(&self) {
        for known in lock(&self.known).values() {
            if let Known::Running(upload) = known {
                upload.close();
            }
        }
    }

    /// The upload `number` is stored: false if it was let go of meanwhile, and so has failed.
    fn done(&self, number: u32, upload: &Upload, uploaded: Uploaded) -> bool {
        let mut known = lock(&self.known);
        if lock(&upload.coming).closed {
            return false;
        }
        known.insert(number, Known::Done(uploaded));
        true
    }

    /// The upload `number` has failed, or was refused: its client may have sent more of it.
    pub(crate) fn failed(&self, number: u32) {
        let at = self.failures.fetch_add(1, Ordering::Relaxed);
        let mut known = lock(&self.known);
        if at.is_multiple_of(FAILED) {
            known.retain(|_, known| !matches!(known, Known::Failed(then) if *then + FAILED < at));
        }
        known.insert(number, Known::Failed(at));
    }
}

fn no_upload(number: u32) -> Failure {
    Failure::new(Code::Unexpected, format!("{number} is no upload that runs"))
}

/// Starts the upload `number` of `database`, or says why not.
pub(crate) fn start<C: Connector>(
    conn: &Arc<Connection<C>>,
    number: u32,
    pending: Arc<Pending>,
    database: String,
) -> Result<(), Failure> {
    let most = conn.server.limits().uploads;
    if conn.uploads.running() >= most {
        let text = format!("{most} uploads run on the connection");
        return Err(Failure::new(Code::TooManyUploads, text).retry());
    }
    let permit = Permit::transaction(&conn.server)?;
    let upload = Arc::new(Upload::default());
    lock(&conn.uploads.known).insert(number, Known::Running(Arc::clone(&upload)));
    let worker = Working::new(conn);
    let started = conn.server.pool.run(move || {
        let store = AssertUnwindSafe(|| store(&worker, number, &pending, &upload, &database));
        let stored = panic::catch_unwind(store);
        let stored = stored.unwrap_or_else(|_| Err(failures::internal(&"the upload failed")));
        let stored = stored.and_then(|uploaded| {
            let len = uploaded.len();
            match worker.uploads.done(number, &upload, uploaded) {
                true => Ok(len),
                false => Err(let_go(&pending)),
            }
        });
        let answer = match stored {
            Ok(len) => Answer::Uploaded { len },
            Err(failure) => {
                worker.uploads.failed(number);
                Answer::Error(failure)
            }
        };
        drop(permit);
        worker.answered(number);
        let _ = worker.out.send(answer.encode(number, 0), None);
    });
    match started {
        true => Ok(()),
        false => Err(failures::internal(&"no thread could be started")),
    }
}

/// Why an upload that was closed ends.
fn let_go(pending: &Pending) -> Failure {
    failures::stopped(pending.stop.reason().unwrap_or(StopReason::Cancelled))
}

/// Stores what comes of an upload, until it is finished.
fn store<C: Connector>(
    conn: &Connection<C>,
    number: u32,
    pending: &Pending,
    upload: &Upload,
    database: &str,
) -> Result<Uploaded, Failure> {
    let (server, limits) = (&conn.server, conn.server.limits());
    let action = Action::Upload(database);
    server.profiles.check(conn.profile(), &action)?;
    let db = server.database(database);
    let mut storing = db
        .map_err(|err| failures::database(&err, database))?
        .upload();
    let mut said = 0;
    loop {
        let piece = match upload.next(limits.idle_transaction) {
            Next::Piece(piece) => piece,
            Next::Finish => return storing.finish().map_err(|err| failures::below(&err)),
            Next::Closed => return Err(let_go(pending)),
            Next::Idle => {
                let text = "nothing of the upload came for too long";
                return Err(Failure::new(Code::Idle, text));
            }
        };
        if storing.len() + piece.len() as u64 > limits.upload {
            let text = format!("an upload is at most {} bytes", limits.upload);
            return Err(Failure::new(Code::UploadTooLong, text));
        }
        storing
            .append(&piece)
            .map_err(|err| failures::below(&err))?;
        // Often enough that the client need not stop.
        if storing.len() - said >= limits.ahead / 4 {
            said = storing.len();
            lock(&upload.coming).taken = said;
            let more = Answer::More { taken: said };
            let _ = conn.out.send(more.encode(number, 0), None);
        }
    }
}
