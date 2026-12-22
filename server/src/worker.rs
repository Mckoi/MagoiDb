//! One transaction, on a thread of its own: its queue of requests, its statements and its end.
//!
//! The transaction's place among those open is given back, and its queue closed, before its last
//! answer is sent, so that a client can begin another on that answer. Requests that still waited
//! are answered `NoTransaction` after it.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use std::vec;

use magoidb::engine::{self, Connector, StopFlag, StopReason};
use magoidb::model::tables::{self, Db, StoredBlob, Tx};
use magoidb::sql::{self, Params, Prepared, ResultSet};

use crate::failures::{self, Named};
use crate::outgoing::Unsent;
use crate::profiles::{Action, Profile};
use crate::protocol::{
    Answer, Code, Column, Execute, Failure, HEADER, MAX_FRAME, Part, ROWS_FRAME, Request,
    RowsFrame, Value, encoded_len,
};
use crate::session::{Connection, InDoubt, Pending, Working};
use crate::uploads::Uploads;
use crate::{Permit, lock};

/// A statement that panics, for the tests.
#[cfg(test)]
pub(crate) const PANICS: &str = "SELECT NULL FROM t /* panics */";

/// A request given to its transaction.
pub(crate) struct Asked {
    pub(crate) number: u32,
    pub(crate) pending: Arc<Pending>,
    pub(crate) request: Request,
    /// The bytes it came in.
    pub(crate) bytes: usize,
}

#[derive(Default)]
struct Waiting {
    asked: VecDeque<Asked>,
    bytes: usize,
    /// The transaction has ended.
    over: bool,
    /// The connection ends: the transaction ends once its request is answered.
    closing: bool,
}

/// The requests waiting for a transaction.
#[derive(Default)]
pub(crate) struct Queue {
    waiting: Mutex<Waiting>,
    more: Condvar,
}

/// Why a transaction took no request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refused {
    /// It is not open.
    Over,
    /// Too many wait for it.
    Full,
}

impl Refused {
    pub(crate) fn failure(self) -> Failure {
        match self {
            Refused::Over => Failure::new(Code::NoTransaction, "no such transaction is open"),
            Refused::Full => Failure::new(
                Code::TooManyRequests,
                "too many requests wait for the transaction",
            ),
        }
    }
}

enum Next {
    Asked(Asked),
    /// Nothing was asked for in time, and the queue is closed.
    Idle,
    /// The connection ends.
    Closing,
}

impl Queue {
    pub(crate) fn of(first: Asked) -> Self {
        let queue = Self::default();
        lock(&queue.waiting).asked.push_back(first);
        queue
    }

    /// Adds `asked`, behind fewer than `most` requests that wait and fewer than `most_bytes` of
    /// their bytes. A request refused is given by its number.
    pub(crate) fn push(
        &self,
        asked: Asked,
        most: usize,
        most_bytes: usize,
    ) -> Result<(), (u32, Refused)> {
        let mut waiting = lock(&self.waiting);
        if waiting.over {
            return Err((asked.number, Refused::Over));
        }
        if waiting.asked.len() >= most || waiting.bytes >= most_bytes {
            return Err((asked.number, Refused::Full));
        }
        waiting.bytes += asked.bytes;
        waiting.asked.push_back(asked);
        drop(waiting);
        self.more.notify_one();
        Ok(())
    }

    pub(crate) fn close(&self) {
        lock(&self.waiting).closing = true;
        self.more.notify_one();
    }

    fn next(&self, idle: Duration) -> Next {
        let start = Instant::now();
        let mut waiting = lock(&self.waiting);
        loop {
            if waiting.closing {
                return Next::Closing;
            }
            if let Some(asked) = waiting.asked.pop_front() {
                waiting.bytes = waiting.bytes.saturating_sub(asked.bytes);
                return Next::Asked(asked);
            }
            let Some(left) = idle.checked_sub(start.elapsed()) else {
                waiting.over = true;
                return Next::Idle;
            };
            let waited = self.more.wait_timeout(waiting, left);
            waiting = waited.unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Takes no more, and gives the requests that still waited.
    fn end(&self) -> VecDeque<Asked> {
        let mut waiting = lock(&self.waiting);
        waiting.over = true;
        std::mem::take(&mut waiting.asked)
    }
}

/// A statement's result as it is sent.
struct Held {
    /// The request it is the result of.
    of: u32,
    /// Not sent yet.
    columns: Option<Vec<Column>>,
    rows: vec::IntoIter<Vec<tables::Value>>,
    changed: u64,
    /// What the rows left take in memory, as `magoidb::sql` counts a result.
    bytes: u64,
}

fn held_bytes(row: &[tables::Value]) -> u64 {
    let value = size_of::<tables::Value>() as u64;
    let string = |v: &tables::Value| match v {
        tables::Value::Text(text) => text.len() as u64,
        tables::Value::Blob(bytes) => bytes.len() as u64,
        tables::Value::Stored(_) => size_of::<StoredBlob>() as u64,
        _ => 0,
    };
    row.iter().map(|v| value + string(v)).sum()
}

/// The bytes a row takes in a frame.
fn row_len(row: &[tables::Value]) -> usize {
    row.iter().map(encoded_len).sum()
}

impl Held {
    /// The result of the request `number`.
    fn new(number: u32, result: ResultSet) -> Result<Self, Failure> {
        // The frame's own numbers go with the row.
        let most = MAX_FRAME - HEADER - 8;
        if result.rows().iter().any(|row| row_len(row) > most) {
            let text = "a row is longer than a frame";
            return Err(Failure::new(Code::ResultTooLong, text));
        }
        let columns = (result.columns().iter().zip(result.types()))
            .map(|(name, ty)| Column {
                name: name.clone(),
                ty: *ty,
            })
            .collect();
        Ok(Self {
            of: number,
            columns: (!result.columns().is_empty()).then_some(columns),
            changed: result.rows_changed(),
            bytes: result.rows().iter().map(|row| held_bytes(row)).sum(),
            rows: result.into_rows().into_iter(),
        })
    }

    /// The next frame of rows, about `most` bytes of them at the longest but one row at least;
    /// none when there are no more.
    /// Its values by reference are added to `references`.
    fn frame(
        &mut self,
        number: u32,
        transaction: u32,
        most: usize,
        references: &mut Vec<StoredBlob>,
    ) -> Option<RowsFrame> {
        let mut refer = |blob| {
            references.push(blob);
            u64::from(self.of) << 32 | (references.len() - 1) as u64
        };
        let mut frame = RowsFrame::new(number, transaction);
        while let Some(row) = self.rows.as_slice().first() {
            if !frame.is_empty() && frame.len() + row_len(row) > most {
                break;
            }
            self.bytes -= held_bytes(row);
            let row = self.rows.next().expect("the first");
            let row: Vec<Value> = (row.into_iter())
                .map(|value| Value::of(value, &mut refer))
                .collect();
            frame.push(&row);
        }
        (!frame.is_empty()).then_some(frame)
    }
}

/// A part of an answer.
enum Reply {
    Plain(Answer),
    /// A result, and the bytes of it to send before `Paused`: 0 for all of it.
    Result(Held, u32),
}

impl From<Failure> for Reply {
    fn from(failure: Failure) -> Self {
        Reply::Plain(Answer::Error(failure))
    }
}

impl From<Result<Answer, Failure>> for Reply {
    fn from(answer: Result<Answer, Failure>) -> Self {
        Reply::Plain(answer.unwrap_or_else(Answer::Error))
    }
}

pub(crate) struct Worker<C: Connector> {
    conn: Working<C>,
    number: u32,
    queue: Arc<Queue>,
    /// Its place among the server's open transactions.
    permit: Option<Permit<C>>,
    /// The transaction, while it is open, and the profile that began it, as it was then.
    tx: Option<Tx<C>>,
    profile: Option<Profile>,
    /// Whether a statement of it has failed.
    failed: bool,
    /// The results paused, by the number of their `Execute`.
    results: HashMap<u32, Held>,
    /// The large values given by reference, by the same.
    references: HashMap<u32, Vec<StoredBlob>>,
}

impl<C: Connector> Worker<C> {
    pub(crate) fn new(conn: Working<C>, number: u32, queue: Arc<Queue>, permit: Permit<C>) -> Self {
        Self {
            conn,
            number,
            queue,
            permit: Some(permit),
            tx: None,
            profile: None,
            failed: false,
            results: HashMap::new(),
            references: HashMap::new(),
        }
    }

    /// Runs the transaction's requests until it ends.
    pub(crate) fn run(mut self) {
        let idle = self.conn.server.limits().idle_transaction;
        loop {
            match self.queue.next(idle) {
                Next::Asked(asked) => {
                    if self.take(asked) {
                        return;
                    }
                }
                Next::Idle => {
                    self.end();
                    let text = "nothing was asked of the transaction for too long";
                    let ended = Answer::Ended(Failure::new(Code::Idle, text).ended());
                    let _ = self.conn.out.send(ended.encode(0, self.number), None);
                    return;
                }
                Next::Closing => {
                    let closing = failures::stopped(StopReason::Closing).ended();
                    let rest = self.end();
                    return self.refuse(rest, &closing);
                }
            }
        }
    }

    /// Answers a request: whether the transaction has ended with it.
    fn take(&mut self, asked: Asked) -> bool {
        let Asked {
            number,
            pending,
            request,
            ..
        } = asked;
        let batch = matches!(request, Request::Batch(_));
        let replies =
            panic::catch_unwind(AssertUnwindSafe(|| self.answer(number, request, &pending)));
        let replies = replies.unwrap_or_else(|_| {
            // Whatever it was at, nothing of it is kept.
            let tx = self.tx.take();
            let _ = panic::catch_unwind(AssertUnwindSafe(|| drop(tx)));
            vec![failures::internal(&"the request failed").ended().into()]
        });
        let rest = match self.tx {
            Some(_) => None,
            None => Some(self.end()),
        };
        // A batch has run by now, and sends all it has.
        let stop = (!batch).then_some(&pending.stop);
        self.send(number, replies, stop);
        match rest {
            None => false,
            Some(rest) => {
                self.refuse(rest, &Refused::Over.failure());
                true
            }
        }
    }

    /// The transaction is over: it is dropped, if it is still there, and its place given back.
    /// The requests that still waited.
    fn end(&mut self) -> VecDeque<Asked> {
        self.tx = None;
        self.results.clear();
        let rest = self.queue.end();
        self.permit = None;
        self.conn.close_transaction(self.number);
        rest
    }

    fn refuse(&self, rest: VecDeque<Asked>, why: &Failure) {
        for asked in rest {
            self.conn.answered(asked.number);
            let answer = Answer::Error(why.clone()).encode(asked.number, self.number);
            let _ = self.conn.out.send(answer, None);
        }
    }

    /// Sends `replies`, the answer to the request `number`. `stop` stops a result being sent.
    fn send(&mut self, number: u32, replies: Vec<Reply>, stop: Option<&StopFlag>) {
        let last = replies.len().saturating_sub(1);
        for (i, reply) in replies.into_iter().enumerate() {
            let answer = match reply {
                Reply::Plain(answer) => answer,
                Reply::Result(held, window) => match self.send_result(number, held, window, stop) {
                    Ok(answer) => answer,
                    Err(Unsent::Closed) => return,
                    Err(Unsent::Stopped) => {
                        let why = stop.and_then(StopFlag::reason);
                        Answer::Error(failures::stopped(why.unwrap_or(StopReason::Cancelled)))
                    }
                },
            };
            if i == last {
                self.conn.answered(number);
            }
            let frame = answer.encode(number, self.number);
            if self.conn.out.send(frame, None).is_err() {
                return;
            }
        }
    }

    /// Sends a result's rows, as many as `window` allows: what comes after them.
    fn send_result(
        &mut self,
        number: u32,
        mut held: Held,
        window: u32,
        stop: Option<&StopFlag>,
    ) -> Result<Answer, Unsent> {
        let out = &self.conn.out;
        let send = |frame| out.send(frame, stop);
        if let Some(columns) = held.columns.take() {
            send(Answer::Columns(columns).encode(number, self.number))?;
        }
        let mut left = match window {
            0 => usize::MAX,
            window => window as usize,
        };
        let mut references = self.references.remove(&held.of).unwrap_or_default();
        let mut sent = Ok(());
        while left > 0 && sent.is_ok() {
            let (most, given) = (left.min(ROWS_FRAME), references.len());
            let Some(frame) = held.frame(number, self.number, most, &mut references) else {
                break;
            };
            left = left.saturating_sub(frame.len());
            sent = send(frame.end());
            if sent.is_err() {
                references.truncate(given);
            }
        }
        // Stopped, the rows left are let go of, and what the client was given stays good.
        if !references.is_empty() {
            self.references.insert(held.of, references);
        }
        sent?;
        if held.rows.as_slice().is_empty() {
            return Ok(Answer::Done {
                changed: held.changed,
            });
        }
        self.results.insert(held.of, held);
        Ok(Answer::Paused)
    }

    fn answer(&mut self, number: u32, request: Request, pending: &Pending) -> Vec<Reply> {
        let reply = match request {
            Request::Begin { database } => self.begin(&database).into(),
            // A number used again lets go of what is held under it.
            Request::Execute(execute) => {
                self.let_go(number);
                self.execute(number, execute, pending)
            }
            Request::Batch(parts) => {
                self.let_go(number);
                return self.batch(number, parts, pending);
            }
            Request::Fetch { of, window } => match self.results.remove(&of) {
                Some(held) => Reply::Result(held, window),
                None => no_result(of).into(),
            },
            Request::Discard { of } => match self.let_go(of) {
                true => Reply::Plain(Answer::Ok),
                false => no_result(of).into(),
            },
            Request::Read { id, offset, len } => self.read(id, offset, len, pending).into(),
            Request::Commit { unless_failed } => self.commit(unless_failed).into(),
            Request::Rollback => {
                self.tx = None;
                Reply::Plain(Answer::Ok)
            }
            _ => failures::internal(&"a request of no transaction").into(),
        };
        vec![reply]
    }

    /// Lets go of what is held of the result of the request `of`: whether there was anything.
    fn let_go(&mut self, of: u32) -> bool {
        let paused = self.results.remove(&of).is_some();
        self.references.remove(&of).is_some() || paused
    }

    /// Part of a large value given by reference, up to a frame of it.
    fn read(
        &mut self,
        id: u64,
        offset: u64,
        len: u32,
        pending: &Pending,
    ) -> Result<Answer, Failure> {
        let references = self.references.get(&((id >> 32) as u32));
        let blob = references.and_then(|of| of.get(id as u32 as usize));
        let (Some(blob), Some(tx)) = (blob, &mut self.tx) else {
            let text = format!("no reference {id} of the transaction's");
            return Err(Failure::new(Code::NoSuch, text));
        };
        let most = (len as usize).min(MAX_FRAME - HEADER - 4) as u64;
        tx.stoppable(&pending.stop, |tx| {
            let mut record = tx.open_stored(blob)?;
            let mut bytes = Vec::new();
            if offset < record.len() {
                record.seek(SeekFrom::Start(offset))?;
                record.take(most).read_to_end(&mut bytes)?;
            }
            Ok(Answer::Data(bytes))
        })
        .map_err(|err| match pending.stop.reason() {
            Some(why) => failures::stopped(why),
            None => failures::below(&err),
        })
    }

    /// Begins the transaction. A failure leaves none open.
    fn begin(&mut self, database: &str) -> Result<Answer, Failure> {
        let server = &self.conn.server;
        let begin = || {
            let profile = (server.profiles).check(self.conn.profile(), &Action::Begin(database))?;
            let tx = (server.database(database)).and_then(|db| db.begin());
            let tx = tx.map_err(|err| failures::database(&err, database))?;
            Ok((profile, tx))
        };
        let (profile, tx) = begin().map_err(Failure::ended)?;
        let mut tx: Tx<C> = tx;
        tx.set_most_loaded(server.limits().loaded);
        self.profile = Some(profile);
        self.tx = Some(tx);
        Ok(Answer::Began)
    }

    /// The statement `sql`, if it parses and the profile may run it.
    fn prepare(&self, sql: &str, references: bool) -> Result<Prepared, Failure> {
        let prepared = sql::prepare(sql).map_err(|err| failures::statement(&err))?;
        if let Some(profile) = &self.profile {
            profile.allows(&Action::Execute(&prepared))?;
        }
        Ok(match references {
            false => prepared,
            true => prepared.by_reference(),
        })
    }

    fn execute(&mut self, number: u32, mut execute: Execute, pending: &Pending) -> Reply {
        let prepared = self.prepare(&execute.sql, execute.references);
        match prepared
            .and_then(|prepared| self.run_statement(number, &mut execute, &prepared, pending, 0))
        {
            Ok(held) => Reply::Result(held, execute.window),
            Err(failure) => {
                self.failed = true;
                failure.into()
            }
        }
    }

    /// Runs a statement, its parameters taken from `execute`, where `taken` bytes of results are
    /// held beside those paused.
    fn run_statement(
        &mut self,
        number: u32,
        execute: &mut Execute,
        prepared: &Prepared,
        pending: &Pending,
        taken: u64,
    ) -> Result<Held, Failure> {
        #[cfg(test)]
        assert!(execute.sql != PANICS, "as a test asks");
        // Cancelled while it waited.
        if let Some(why) = pending.stop.reason() {
            return Err(failures::stopped(why));
        }
        let params = params(execute, &self.conn.uploads)?;
        let limits = self.conn.server.limits();
        // A reference takes its place among the results until it is let go of.
        let references: usize = self.references.values().map(Vec::len).sum();
        let references = (references * size_of::<StoredBlob>()) as u64;
        let paused: u64 = self.results.values().map(|held| held.bytes).sum();
        let taken = taken + references;
        let tx = self.tx.as_mut().ok_or_else(|| Refused::Over.failure())?;
        let limits = sql::Limits {
            stop: pending.start(execute.timeout_ms),
            memory: limits.memory,
            result: limits.results.saturating_sub(paused + taken),
        };
        let result = sql::execute_with(tx, prepared, &params, &limits);
        pending.end();
        result
            .map_err(|err| failures::statement(&err))
            .and_then(|result| Held::new(number, result))
            .map_err(|failure| self.ended_by(failure))
    }

    /// `failure`, the transaction over if it ended it.
    fn ended_by(&mut self, failure: Failure) -> Failure {
        if self.tx.as_ref().is_some_and(Tx::is_ended) {
            self.tx = None;
            return failure.ended();
        }
        failure
    }

    fn commit(&mut self, unless_failed: bool) -> Result<Answer, Failure> {
        let tx = self.tx.take().ok_or_else(|| Refused::Over.failure())?;
        if unless_failed && self.failed {
            let text = "a statement of the transaction failed, and all of it was rolled back";
            return Err(Failure::new(Code::StatementFailed, text).ended());
        }
        let db = tx.db().clone();
        let committed = match tx.commit() {
            Err(engine::Error::InDoubt(pending)) => db.partition().resume(pending),
            committed => committed,
        };
        settle(&self.conn, db, committed, self.number)
    }

    /// Runs a batch, its answers given once it has ended.
    fn batch(&mut self, number: u32, mut parts: Vec<Part>, pending: &Pending) -> Vec<Reply> {
        let prepared = match self.prepare_parts(&parts) {
            Ok(prepared) => prepared,
            Err((i, failure)) => return vec![self.part_failed(i, failure)],
        };
        let mut replies = Vec::with_capacity(parts.len());
        let mut taken = 0;
        for (i, (part, prepared)) in parts.iter_mut().zip(&prepared).enumerate() {
            let answer = match pending.stop.reason() {
                Some(why) => Err(failures::stopped(why)),
                None => match (part, prepared) {
                    (Part::Begin { database }, _) => self.begin(database).map(Reply::Plain),
                    (Part::Execute(execute), Some(prepared)) => self
                        .run_statement(number, execute, prepared, pending, taken)
                        .map(|held| {
                            taken += held.bytes;
                            Reply::Result(held, 0)
                        }),
                    (Part::Execute(_), None) => Err(failures::internal(&"a part not prepared")),
                    (Part::Commit { unless_failed }, _) => {
                        self.commit(*unless_failed).map(Reply::Plain)
                    }
                    (Part::Rollback, _) => {
                        self.tx = None;
                        Ok(Reply::Plain(Answer::Ok))
                    }
                },
            };
            match answer {
                Ok(reply) => replies.push(reply),
                Err(failure) => {
                    replies.push(self.part_failed(i, failure));
                    break;
                }
            }
        }
        replies
    }

    /// The answer of a batch whose part `i` failed. Without a transaction open after it, it is
    /// over, or was never begun.
    fn part_failed(&mut self, i: usize, failure: Failure) -> Reply {
        self.failed = true;
        let failure = failure.with("part", i);
        match self.tx {
            Some(_) => failure.into(),
            None => failure.ended().into(),
        }
    }

    /// A batch's statements, parsed before any part of it runs, or the part that is refused: one
    /// that does not parse, or is out of its place.
    fn prepare_parts(&mut self, parts: &[Part]) -> Result<Vec<Option<Prepared>>, (usize, Failure)> {
        let last = parts.len().saturating_sub(1);
        let misplaced = |text: &str| Failure::new(Code::Invalid, text);
        if parts.is_empty() {
            return Err((0, misplaced("a batch of no parts")));
        }
        let refuse = |text: &str| Err(misplaced(text));
        if let Part::Begin { database } = &parts[0] {
            let (server, action) = (&self.conn.server, Action::Begin(database));
            let profile = server.profiles.check(self.conn.profile(), &action);
            self.profile = Some(profile.map_err(|failure| (0, failure))?);
        }
        let ends = matches!(parts[last], Part::Commit { .. } | Part::Rollback);
        let prepare = |(i, part): (usize, &Part)| {
            let prepared = match part {
                Part::Begin { .. } if i > 0 => {
                    refuse("a batch begins with its `Begin`, or has none")
                }
                Part::Commit { .. } | Part::Rollback if i < last => {
                    refuse("a batch ends with its `Commit` or `Rollback`, or has none")
                }
                Part::Execute(execute) if execute.window > 0 => {
                    refuse("a batch's results are sent whole")
                }
                Part::Execute(execute) if execute.references && ends => {
                    refuse("references end with their transaction, which the batch ends")
                }
                Part::Execute(execute) => {
                    (self.prepare(&execute.sql, execute.references)).map(Some)
                }
                _ => Ok(None),
            };
            prepared.map_err(|failure| (i, failure))
        };
        parts.iter().enumerate().map(prepare).collect()
    }
}

fn no_result(of: u32) -> Failure {
    let text = format!("no result of request {of} is paused");
    Failure::new(Code::NoSuch, text)
}

/// The parameters of `execute`, taken from it.
fn params(execute: &mut Execute, uploads: &Uploads) -> Result<Params, Failure> {
    let value = |value| {
        Ok(match value {
            Value::Null => tables::Value::Null,
            Value::Integer(n) => tables::Value::Integer(n),
            Value::Real(r) => tables::Value::Real(r),
            Value::Text(text) => tables::Value::Text(text),
            Value::Blob(bytes) => tables::Value::Blob(bytes),
            Value::Boolean(b) => tables::Value::Boolean(b),
            Value::Upload(number) => match uploads.finished(number) {
                Some(uploaded) => tables::Value::upload(uploaded),
                None => {
                    let text = format!("{number} is no upload that is finished");
                    return Err(Failure::new(Code::NoSuch, text));
                }
            },
            // The frame would not have been one.
            Value::Reference { .. } => {
                return Err(failures::internal(&"a reference as a parameter"));
            }
        })
    };
    let positional = std::mem::take(&mut execute.positional);
    let positional: Vec<tables::Value> = positional
        .into_iter()
        .map(value)
        .collect::<Result<_, _>>()?;
    let mut params = Params::positional(positional);
    for (name, named) in execute.named.drain(..) {
        params = params.named(name, value(named)?);
    }
    Ok(params)
}

/// The answer to a commit whose outcome is `committed`: one in doubt is kept for `Resume`.
fn settle<C: Connector>(
    conn: &Connection<C>,
    db: Db<C>,
    committed: Result<engine::Head, engine::Error>,
    transaction: u32,
) -> Result<Answer, Failure> {
    let err = match committed {
        Ok(head) => return Ok(Answer::Committed { index: head.index }),
        Err(err) => err,
    };
    let failure = failures::commit(&err, &Named::of(&db, &err));
    if let engine::Error::InDoubt(pending) = err {
        conn.keep_in_doubt(transaction, InDoubt { db, pending });
    }
    Err(failure)
}

/// Asks again for the outcome of `commit`.
pub(crate) fn resume<C: Connector>(
    conn: &Connection<C>,
    commit: InDoubt<C>,
    transaction: u32,
) -> Answer {
    let InDoubt { db, pending } = commit;
    let committed = db.partition().resume(pending);
    settle(conn, db, committed, transaction).unwrap_or_else(Answer::Error)
}
