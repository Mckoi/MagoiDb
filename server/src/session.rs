//! One connection: its login, and each request given to its transaction.
//!
//! **The reader's thread** runs [`Session`]. It takes frames, and hands each to its transaction's
//! queue. It runs no SQL and waits for no queue, so that a `Cancel` always gets through, and at
//! every [`TICK`](crate::stream::TICK) at the longest it looks at what may have to end: a
//! statement out of time, a client gone quiet, the server stopping. Before login alone it does
//! slow work, the password's hash: nothing else runs on the connection then.

use std::collections::HashMap;
use std::net::TcpStream;
use std::ops::Deref;
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use magoidb::engine::{self, Connector, PendingCommit, StopFlag, StopReason};
use magoidb::model::tables::Db;

use crate::outgoing::Outgoing;
use crate::profiles::Action;
use crate::protocol::{
    Answer, Code, Failure, Frame, Frames, MAX_EARLY_FRAME, MAX_FRAME, Malformed, Part, Request,
    VERSION, Welcome,
};
use crate::stream::{self, Reader, Side};
use crate::uploads::{self, Uploads};
use crate::worker::{self, Asked, Queue, Refused, Worker};
use crate::{Inner, Permit, Phase, failures, lock};

/// How long a closed connection's client is given to take what it was sent last.
const LINGER: Duration = Duration::from_secs(1);

/// A request not answered yet.
#[derive(Default)]
pub(crate) struct Pending {
    /// Set once the request is cancelled or its connection ends.
    pub(crate) stop: StopFlag,
    /// The statement that runs, if it has a time.
    timed: Mutex<Option<Timed>>,
}

/// A statement's flag and when it is out of time. The flag is its own, so that the time of one part
/// of a batch never stops the next.
struct Timed {
    stop: StopFlag,
    until: Instant,
}

impl Pending {
    /// Stops the request, and the statement it runs.
    pub(crate) fn stop_for(&self, why: StopReason) {
        let timed = lock(&self.timed);
        self.stop.stop(why);
        if let Some(timed) = &*timed {
            timed.stop.stop(why);
        }
    }

    /// A statement starts, which may run for `timeout_ms`, or for as long as it takes: what stops
    /// it.
    pub(crate) fn start(&self, timeout_ms: u32) -> StopFlag {
        if timeout_ms == 0 {
            return self.stop.clone();
        }
        let mut timed = lock(&self.timed);
        let stop = StopFlag::new();
        if let Some(why) = self.stop.reason() {
            stop.stop(why);
        }
        *timed = Some(Timed {
            stop: stop.clone(),
            until: Instant::now() + Duration::from_millis(u64::from(timeout_ms)),
        });
        stop
    }

    /// The statement has ended.
    pub(crate) fn end(&self) {
        *lock(&self.timed) = None;
    }

    /// Stops a statement that is out of time.
    fn look(&self, now: Instant) {
        if let Some(timed) = &*lock(&self.timed)
            && timed.until <= now
        {
            timed.stop.stop(StopReason::TimedOut);
        }
    }
}

/// What a connection's threads share.
pub(crate) struct Connection<C: Connector> {
    pub(crate) server: Arc<Inner<C>>,
    pub(crate) out: Outgoing,
    /// The requests not answered yet, by number.
    waiting: Mutex<HashMap<u32, Arc<Pending>>>,
    /// The transactions open, by number.
    open: Mutex<HashMap<u32, Arc<Queue>>>,
    /// The threads of the pool that have an answer to send yet ([`Working`]).
    working: Mutex<usize>,
    /// One of them is done.
    ended: Condvar,
    /// The commits whose outcome is not known, by their transaction's number: `None` while one is
    /// being asked after.
    in_doubt: Mutex<HashMap<u32, Option<InDoubt<C>>>>,
    /// The profile's name, once logged in.
    profile: OnceLock<String>,
    pub(crate) uploads: Uploads,
}

/// A commit whose outcome is not known.
pub(crate) struct InDoubt<C: Connector> {
    pub(crate) db: Db<C>,
    pub(crate) pending: PendingCommit,
}

impl<C: Connector> Connection<C> {
    pub(crate) fn profile(&self) -> &str {
        self.profile.get().map_or("", |name| name)
    }

    /// The request `number` is about to be answered for the last time: its number is free.
    pub(crate) fn answered(&self, number: u32) {
        lock(&self.waiting).remove(&number);
    }

    /// The transaction has ended.
    pub(crate) fn close_transaction(&self, transaction: u32) {
        lock(&self.open).remove(&transaction);
    }

    pub(crate) fn keep_in_doubt(&self, transaction: u32, commit: InDoubt<C>) {
        lock(&self.in_doubt).insert(transaction, Some(commit));
    }

    /// Asks again for the outcome of the transaction's commit, on a thread of the pool: the commit
    /// is taken only here, so that a request refused before it leaves it to be asked after again.
    fn resume(&self, transaction: u32) -> Answer {
        let commit = match lock(&self.in_doubt).get_mut(&transaction) {
            None => {
                let text = "no commit of this transaction is in doubt";
                return Answer::Error(Failure::new(Code::NoSuch, text));
            }
            Some(commit) => commit.take(),
        };
        let Some(commit) = commit else {
            let text = "the commit is being asked after already";
            return Answer::Error(Failure::new(Code::InDoubt, text).ended());
        };
        let answer = worker::resume(self, commit, transaction);
        let mut in_doubt = lock(&self.in_doubt);
        // Still in doubt, it was put back.
        if matches!(in_doubt.get(&transaction), Some(None)) {
            in_doubt.remove(&transaction);
        }
        answer
    }

    /// Answers a request from the reader's thread, which never waits.
    fn answer(&self, number: u32, transaction: u32, answer: &Answer) {
        self.answered(number);
        self.out.send_now(answer.encode(number, transaction));
    }

    /// Stops every statement, and has each transaction end after the request it is at.
    fn abandon(&self) {
        // The queues first, so that no request behind a statement stopped here is begun.
        for queue in lock(&self.open).values() {
            queue.close();
        }
        for pending in lock(&self.waiting).values() {
            pending.stop_for(StopReason::Closing);
        }
        self.uploads.close();
    }

    /// Waits until every answer there is has been queued: a commit that has started is waited for,
    /// and a client that takes nothing for `most` is not.
    fn wait_for_answers(&self, most: Duration) {
        let start = Instant::now();
        let mut working = lock(&self.working);
        while *working > 0 {
            let waited = self.ended.wait_timeout(working, stream::TICK);
            working = waited.unwrap_or_else(|e| e.into_inner()).0;
            if start.elapsed() >= most && self.out.is_full() {
                self.out.close();
            }
        }
    }
}

/// A thread of the pool at work for a connection, until it has sent its last answer: the
/// connection's end waits for it, so that its goodbye overtakes none.
pub(crate) struct Working<C: Connector>(Arc<Connection<C>>);

impl<C: Connector> Working<C> {
    pub(crate) fn new(conn: &Arc<Connection<C>>) -> Self {
        *lock(&conn.working) += 1;
        Self(Arc::clone(conn))
    }
}

impl<C: Connector> Deref for Working<C> {
    type Target = Connection<C>;

    fn deref(&self) -> &Connection<C> {
        &self.0
    }
}

impl<C: Connector> Drop for Working<C> {
    fn drop(&mut self) {
        *lock(&self.0.working) -= 1;
        self.0.ended.notify_all();
    }
}

/// Tells a client that there is no room for it, where no handshake has to be made first and a
/// thread can be had.
pub(crate) fn refuse<C: Connector>(server: &Arc<Inner<C>>, socket: TcpStream) {
    let failure = match server.phase() > Phase::Asked {
        true => failures::stopped(StopReason::Closing),
        false => Failure::new(Code::TooManyConnections, "too many connections"),
    };
    if server.config.tls.is_some() {
        return;
    }
    let Some(permit) = Permit::task(server) else {
        return;
    };
    server.pool.run(move || {
        if let Ok((mut reader, mut writer)) =
            stream::split(socket, Side::Plain, stream::TICK, || false)
        {
            let goodbye = Answer::Goodbye(failure).encode(0, 0);
            let _ = writer.send(&goodbye).and_then(|()| writer.finish());
            linger(&mut reader);
        }
        drop(permit);
    });
}

/// Gives a client a moment to take what it was sent last: a socket closed with bytes not read can
/// lose them.
fn linger(reader: &mut Reader) {
    let start = Instant::now();
    while start.elapsed() < LINGER {
        let mut passed_over = Vec::new();
        match reader.read(&mut passed_over) {
            Ok(stream::Read::Data | stream::Read::Idle) => {}
            _ => return,
        }
    }
}

/// Serves a connection to its end, on a thread of its own.
pub(crate) fn serve<C: Connector>(server: Arc<Inner<C>>, socket: TcpStream, permit: Permit<C>) {
    let start = Instant::now();
    let limits = server.limits();
    let side = match &server.config.tls {
        None => Side::Plain,
        Some(config) => Side::Server(Arc::clone(config)),
    };
    let give_up = || start.elapsed() >= limits.login || server.phase() == Phase::Ending;
    let Ok((reader, writer)) = stream::split(socket, side, limits.write, give_up) else {
        return;
    };
    let conn = Arc::new(Connection {
        server: Arc::clone(&server),
        out: Outgoing::default(),
        waiting: Mutex::default(),
        open: Mutex::default(),
        working: Mutex::default(),
        ended: Condvar::new(),
        in_doubt: Mutex::default(),
        profile: OnceLock::new(),
        uploads: Uploads::default(),
    });
    let sending = Arc::clone(&conn);
    let writing = thread::Builder::new()
        .name("magoidb-server writer".into())
        .spawn(move || sending.out.write_to(writer));
    let Ok(writing) = writing else {
        return;
    };
    let mut session = Session {
        conn: Arc::clone(&conn),
        reader,
        frames: Frames::default(),
        stage: Stage::Hello,
        start,
        heard: start,
        last: 0,
    };
    let end = panic::catch_unwind(AssertUnwindSafe(|| session.run()));
    conn.abandon();
    let goodbye = match end {
        Ok(End::Lost) => None,
        Ok(End::Say(failure)) => Some(failure),
        Err(_) => Some(failures::internal(&"the connection's thread failed")),
    };
    match &goodbye {
        None => conn.out.close(),
        Some(failure) => {
            conn.wait_for_answers(limits.write);
            let goodbye = Answer::Goodbye(failure.clone());
            conn.out.finish_with(goodbye.encode(0, 0));
            // A client that takes a little now and then is not waited for longer than one that
            // takes nothing.
            let start = Instant::now();
            while !writing.is_finished() && start.elapsed() < limits.write {
                thread::sleep(Duration::from_millis(1));
            }
        }
    }
    if goodbye.is_some() && writing.is_finished() {
        linger(&mut session.reader);
    }
    // A write that still waits ends, at the latest with its own timeout.
    session.reader.close();
    let _ = writing.join();
    drop(permit);
}

/// How a connection ended.
enum End {
    /// The client is gone, or cannot be written to.
    Lost,
    /// The server closes it, and says why.
    Say(Failure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Hello,
    Login,
    Open,
}

struct Session<C: Connector> {
    conn: Arc<Connection<C>>,
    reader: Reader,
    frames: Frames,
    stage: Stage,
    start: Instant,
    /// When the last frame came.
    heard: Instant,
    /// The last transaction's number: they rise.
    last: u32,
}

impl From<Malformed> for Failure {
    fn from(err: Malformed) -> Self {
        Failure::new(Code::Malformed, err.to_string())
    }
}

impl<C: Connector> Session<C> {
    fn run(&mut self) -> End {
        loop {
            match self.reader.read(self.frames.room()) {
                Ok(stream::Read::Data | stream::Read::Idle) => {}
                Ok(stream::Read::End) | Err(_) => return End::Lost,
            }
            if self.reader.has_output() {
                self.conn.out.flush();
            }
            if let Err(failure) = self.take_frames().and_then(|()| self.look()) {
                return End::Say(failure);
            }
            if self.conn.out.is_closed() {
                return End::Lost;
            }
        }
    }

    /// Takes every whole frame that has come.
    fn take_frames(&mut self) -> Result<(), Failure> {
        loop {
            let most = match self.stage {
                Stage::Open => MAX_FRAME,
                _ => MAX_EARLY_FRAME,
            };
            let Some(raw) = self.frames.next(most)? else {
                return Ok(());
            };
            let bytes = raw.body.len();
            let frame = Request::decode(&raw)?;
            self.heard = Instant::now();
            self.take(frame, bytes)?;
        }
    }

    /// Looks at whatever may have to end.
    fn look(&self) -> Result<(), Failure> {
        let now = Instant::now();
        let limits = self.conn.server.limits();
        if self.conn.server.phase() == Phase::Ending {
            return Err(failures::stopped(StopReason::Closing));
        }
        if self.stage != Stage::Open {
            return match now.duration_since(self.start) < limits.login {
                true => Ok(()),
                false => Err(Failure::new(Code::Idle, "no login in time")),
            };
        }
        let waiting = lock(&self.conn.waiting);
        for pending in waiting.values() {
            pending.look(now);
        }
        if waiting.is_empty() && now.duration_since(self.heard) >= limits.idle_connection {
            return Err(Failure::new(Code::Idle, "nothing was asked for too long"));
        }
        Ok(())
    }

    /// Takes a frame, whose body had `bytes`. An error closes the connection.
    fn take(&mut self, frame: Frame<Request>, bytes: usize) -> Result<(), Failure> {
        let (number, transaction) = (frame.request, frame.transaction);
        let unexpected = |what| Err(Failure::new(Code::Unexpected, what));
        if let Request::Cancel { of } = frame.message {
            if let Some(pending) = lock(&self.conn.waiting).get(&of) {
                pending.stop_for(StopReason::Cancelled);
            }
            return Ok(());
        }
        // They have their upload's number, which waits already.
        if self.stage == Stage::Open {
            match frame.message {
                Request::Data(bytes) => {
                    let ahead = self.conn.server.limits().ahead;
                    return self.conn.uploads.data(number, bytes, ahead);
                }
                Request::Finish => return self.conn.uploads.finish(number),
                _ => {}
            }
        }
        let pending = self.wait_for(number)?;
        match (self.stage, frame.message) {
            (Stage::Hello, Request::Hello { version, .. }) => {
                if version != VERSION {
                    let text = format!("the server speaks version {VERSION}, not {version}");
                    return Err(Failure::new(Code::Version, text));
                }
                self.stage = Stage::Login;
                let welcome = Answer::Welcome(self.welcome());
                self.conn.answer(number, transaction, &welcome);
            }
            (Stage::Hello, _) => return unexpected("a `Hello` comes first"),
            (Stage::Login, Request::Login { profile, password }) => {
                let answer = match self.conn.server.profiles.login(&profile, &password) {
                    Ok(profile) => {
                        let _ = self.conn.profile.set(profile.name);
                        self.stage = Stage::Open;
                        Answer::Ok
                    }
                    Err(failure) => Answer::Error(failure),
                };
                self.conn.answer(number, transaction, &answer);
            }
            (Stage::Login, _) => return unexpected("a `Login` comes after the `Hello`"),
            (Stage::Open, Request::Hello { .. } | Request::Login { .. }) => {
                return unexpected("logged in already");
            }
            (Stage::Open, Request::Ping) => self.conn.answer(number, transaction, &Answer::Ok),
            (Stage::Open, request) => {
                let asked = Asked {
                    number,
                    pending,
                    request,
                    bytes,
                };
                return self.give(asked, transaction);
            }
        }
        Ok(())
    }

    /// The request `number` waits for its answer from here on.
    fn wait_for(&self, number: u32) -> Result<Arc<Pending>, Failure> {
        let mut waiting = lock(&self.conn.waiting);
        if number == 0 || waiting.contains_key(&number) || self.conn.uploads.holds(number) {
            let text = format!("the request number {number} is 0, still waiting or an upload's");
            return Err(Failure::new(Code::Number, text));
        }
        let pending = Arc::new(Pending::default());
        waiting.insert(number, Arc::clone(&pending));
        Ok(pending)
    }

    fn welcome(&self) -> Welcome {
        let limits = self.conn.server.limits();
        let short = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        // Rounded down, so that a client is never told more than it has.
        let millis = |time: Duration| u32::try_from(time.as_millis()).unwrap_or(u32::MAX);
        Welcome {
            version: VERSION,
            frame: MAX_FRAME as u32,
            transactions: short(limits.transactions_each),
            requests: short(limits.requests),
            results: limits.results,
            ahead: u32::try_from(limits.ahead).unwrap_or(u32::MAX),
            upload: limits.upload,
            uploads: short(limits.uploads),
            server_transactions: short(limits.transactions),
            request_bytes: limits.request_bytes as u64,
            idle_transaction: millis(limits.idle_transaction),
            idle_connection: millis(limits.idle_connection),
        }
    }

    /// Gives a request to its transaction, or to a thread of the pool. An error closes the
    /// connection.
    fn give(&mut self, asked: Asked, transaction: u32) -> Result<(), Failure> {
        match &asked.request {
            Request::Begin { .. } => self.begin(asked, transaction),
            Request::Batch(parts) if matches!(parts.first(), Some(Part::Begin { .. })) => {
                self.begin(asked, transaction)
            }
            Request::Discard { of } if transaction == 0 => {
                let answer = match self.conn.uploads.discard(*of) {
                    true => Answer::Ok,
                    false => Answer::Error(Failure::new(Code::NoSuch, format!("no upload {of}"))),
                };
                self.conn.answer(asked.number, 0, &answer);
                Ok(())
            }
            Request::Upload { database } => {
                let (number, pending) = (asked.number, asked.pending);
                let started = uploads::start(&self.conn, number, pending, database.clone());
                if let Err(failure) = started {
                    self.conn.uploads.failed(number);
                    self.refuse(number, 0, failure);
                }
                Ok(())
            }
            Request::Execute(_)
            | Request::Fetch { .. }
            | Request::Discard { .. }
            | Request::Read { .. }
            | Request::Commit { .. }
            | Request::Rollback
            | Request::Batch(_) => {
                let limits = self.conn.server.limits();
                let queue = lock(&self.conn.open).get(&transaction).map(Arc::clone);
                let refused = match queue {
                    None => Some((asked.number, Refused::Over)),
                    Some(queue) => {
                        let pushed = queue.push(asked, limits.requests, limits.request_bytes);
                        pushed.err()
                    }
                };
                if let Some((number, why)) = refused {
                    self.refuse(number, transaction, why.failure());
                }
                Ok(())
            }
            Request::Resume => {
                self.task(asked.number, transaction, move |conn| {
                    conn.resume(transaction)
                });
                Ok(())
            }
            _ => {
                self.administer(asked, transaction);
                Ok(())
            }
        }
    }

    /// Begins a transaction with `asked`, a `Begin` or a batch that has one.
    fn begin(&mut self, asked: Asked, transaction: u32) -> Result<(), Failure> {
        if transaction <= self.last {
            let text = format!("a transaction's number rises: {transaction} does not");
            return Err(Failure::new(Code::Number, text));
        }
        self.last = transaction;
        let number = asked.number;
        let each = self.conn.server.limits().transactions_each;
        if lock(&self.conn.open).len() >= each {
            let text = format!("{each} transactions are open on the connection");
            let failure = Failure::new(Code::TooManyTransactions, text);
            self.refuse(number, transaction, failure.ended().retry());
            return Ok(());
        }
        let permit = match Permit::transaction(&self.conn.server) {
            Ok(permit) => permit,
            Err(failure) => {
                self.refuse(number, transaction, failure.ended());
                return Ok(());
            }
        };
        let queue = Arc::new(Queue::of(asked));
        lock(&self.conn.open).insert(transaction, Arc::clone(&queue));
        let worker = Worker::new(Working::new(&self.conn), transaction, queue, permit);
        if !self.conn.server.pool.run(move || worker.run()) {
            self.conn.close_transaction(transaction);
            let failure = failures::internal(&"no thread could be started");
            self.refuse(number, transaction, failure.ended().retry());
        }
        Ok(())
    }

    fn refuse(&self, number: u32, transaction: u32, failure: Failure) {
        let answer = Answer::Error(failure);
        self.conn.answer(number, transaction, &answer);
    }

    /// Runs `task` on a thread of the pool, which gives the answer to the request `number`.
    fn task(
        &self,
        number: u32,
        transaction: u32,
        task: impl FnOnce(&Connection<C>) -> Answer + Send + 'static,
    ) {
        let Some(permit) = Permit::task(&self.conn.server) else {
            // With no **retry**, which would have a transaction in doubt run a second time.
            let failure = Failure::new(Code::TooManyRequests, "too many requests at once");
            return self.refuse(number, transaction, failure);
        };
        let conn = Working::new(&self.conn);
        let started = self.conn.server.pool.run(move || {
            let answer = panic::catch_unwind(AssertUnwindSafe(|| task(&conn)));
            let answer =
                answer.unwrap_or_else(|_| Answer::Error(failures::internal(&"the request failed")));
            drop(permit);
            conn.answered(number);
            let _ = conn.out.send(answer.encode(number, transaction), None);
        });
        if !started {
            let failure = failures::internal(&"no thread could be started");
            self.refuse(number, transaction, failure);
        }
    }

    /// An administrator's request.
    fn administer(&self, asked: Asked, transaction: u32) {
        let number = asked.number;
        self.task(number, transaction, move |conn| {
            match administer(conn, asked.request) {
                Ok(answer) => answer,
                Err(failure) => Answer::Error(failure),
            }
        });
    }
}

fn administer<C: Connector>(conn: &Connection<C>, request: Request) -> Result<Answer, Failure> {
    let server = &conn.server;
    let profiles = &server.profiles;
    let check = |action| profiles.check(conn.profile(), &action);
    if let Request::CreateDatabase { name } = &request {
        check(Action::CreateDatabase(name))?;
        let made = server.create_database(name);
        return match made {
            Ok(()) => Ok(Answer::Ok),
            Err(err) => Err(failures::database(&err, name)),
        };
    }
    check(Action::Administer)?;
    match request {
        Request::PutProfile {
            name,
            password,
            admin,
            enabled,
        } => profiles.put(&name, password.as_deref(), admin, enabled)?,
        Request::DropProfile { name } => profiles.remove(&name)?,
        Request::ListProfiles => return Ok(Answer::Profiles(profiles.list()?)),
        Request::GetSpace => {
            let space = server.engine.space();
            return space
                .map(Answer::Space)
                .map_err(|err| failures::sweeper(&err));
        }
        Request::Retention {
            database,
            change,
            apply,
        } => {
            let name = database.as_deref();
            let report = match apply {
                true => server.engine.change_retention(name, change),
                false => server.engine.try_retention(name, change),
            };
            return report.map(Answer::Retentions).map_err(|err| match name {
                Some(name) if !matches!(err, engine::Error::Io(_)) => {
                    failures::database(&err, name)
                }
                _ => failures::sweeper(&err),
            });
        }
        Request::Stop => server.go_to(Phase::Asked),
        _ => return Err(failures::internal(&"a request of no one's")),
    }
    Ok(Answer::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A part that has ended well may be found out of time before its thread says that it has
    /// ended. The next part, a commit perhaps, is not stopped for it.
    #[test]
    fn a_parts_time_never_stops_the_next() {
        let pending = Pending::default();
        let first = pending.start(1);
        pending.look(Instant::now() + Duration::from_secs(1));
        assert_eq!(first.reason(), Some(StopReason::TimedOut));
        pending.end();
        assert_eq!(pending.stop.reason(), None);
        let second = pending.start(60_000);
        assert_eq!(second.reason(), None);
        // A cancel stops what runs and all after it, also after a part out of time.
        pending.look(Instant::now() + Duration::from_secs(100));
        pending.stop_for(StopReason::Cancelled);
        assert_eq!(second.reason(), Some(StopReason::TimedOut));
        pending.end();
        for timeout_ms in [0, 1] {
            let next = pending.start(timeout_ms);
            assert_eq!(next.reason(), Some(StopReason::Cancelled));
        }
        // And one that runs with a time of its own.
        let pending = Pending::default();
        let timed = pending.start(60_000);
        pending.stop_for(StopReason::Closing);
        assert_eq!(timed.reason(), Some(StopReason::Closing));
    }
}
