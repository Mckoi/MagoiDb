//! A client that blocks, for the command line and the tests. It sends and waits apart, so that
//! requests can go out with the answers before them still to come, and has a call for each thing
//! commonly done that does both.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io::{self, ErrorKind};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

use magoidb::engine::{RetentionChange, RetentionReport, Space};
use rustls::ClientConfig;
use rustls::pki_types::ServerName;

use crate::protocol::{
    Answer, Column, Execute, Failure, Frame, Frames, MAX_FRAME, Malformed, Part, ProfileInfo,
    Request, VERSION, Value, Welcome,
};
use crate::stream::{self, Read, Reader, Side, Writer};

/// Why a call failed.
#[derive(Debug)]
pub enum Error {
    /// The connection.
    Io(io::Error),
    /// The server sent what is no frame.
    Malformed(Malformed),
    /// The server refused the request, or it failed there.
    Failed(Failure),
    /// The server closed the connection.
    Closed(Failure),
}

impl Error {
    /// What the server said of it, if it is the server's.
    pub fn failure(&self) -> Option<&Failure> {
        match self {
            Error::Failed(failure) | Error::Closed(failure) => Some(failure),
            Error::Io(_) | Error::Malformed(_) => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(err) => write!(f, "{err}"),
            Error::Malformed(err) => write!(f, "{err}"),
            Error::Failed(failure) => write!(f, "{failure}"),
            Error::Closed(failure) => write!(f, "the server closed the connection: {failure}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Error::Io(err)
    }
}

impl From<Malformed> for Error {
    fn from(err: Malformed) -> Self {
        Error::Malformed(err)
    }
}

/// A statement's result, as much of it as was sent.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rows {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Value>>,
    pub changed: u64,
    /// The window was full: [`Request::Fetch`] gives more.
    pub paused: bool,
}

impl Rows {
    fn of(answers: &mut impl Iterator<Item = Answer>) -> Self {
        let mut result = Self::default();
        for answer in answers {
            match answer {
                Answer::Columns(columns) => result.columns = columns,
                Answer::Rows(rows) => result.rows.extend(rows),
                Answer::Done { changed } => {
                    result.changed = changed;
                    break;
                }
                Answer::Paused => {
                    result.paused = true;
                    break;
                }
                _ => break,
            }
        }
        result
    }
}

/// What encrypts a connection, and the name the server's certificate is to have.
pub type Tls = (Arc<ClientConfig>, ServerName<'static>);

/// A connection to a server.
pub struct Client {
    reader: Reader,
    writer: Writer,
    frames: Frames,
    /// Answers taken from the socket while others were waited for.
    kept: VecDeque<Frame<Answer>>,
    /// The batches not answered yet, with the answers each is still to get.
    batches: HashMap<u32, usize>,
    /// The transactions the server ended unasked, and why.
    pub ended: HashMap<u32, Failure>,
    requests: u32,
    transactions: u32,
    /// What the server allows.
    pub welcome: Welcome,
    /// How long an answer is waited for, if not for as long as it takes.
    pub timeout: Option<Duration>,
}

impl Client {
    /// Connects to `address`, with encryption where `tls` is given, and not logged in yet.
    pub fn connect(address: impl ToSocketAddrs, tls: Option<Tls>) -> Result<Self, Error> {
        const TIMEOUT: Duration = Duration::from_secs(30);
        let socket = TcpStream::connect(address)?;
        let side = match tls {
            None => Side::Plain,
            Some((config, name)) => Side::Client(config, name),
        };
        let start = Instant::now();
        let (reader, writer) = stream::split(socket, side, TIMEOUT, || start.elapsed() >= TIMEOUT)?;
        let mut client = Self {
            reader,
            writer,
            frames: Frames::default(),
            kept: VecDeque::new(),
            batches: HashMap::new(),
            ended: HashMap::new(),
            requests: 0,
            transactions: 0,
            welcome: Welcome {
                version: VERSION,
                frame: 0,
                transactions: 0,
                requests: 0,
                results: 0,
                ahead: 0,
                upload: 0,
                uploads: 0,
                server_transactions: 0,
                request_bytes: 0,
                idle_transaction: 0,
                idle_connection: 0,
            },
            timeout: Some(TIMEOUT),
        };
        let hello = Request::Hello {
            version: VERSION,
            client: "magoidb-server".into(),
        };
        match client.ask(0, &hello)? {
            Answer::Welcome(welcome) => client.welcome = welcome,
            _ => return Err(Malformed("no welcome").into()),
        }
        client.timeout = None;
        Ok(client)
    }

    /// The password goes out only now that the server has answered, as one that speaks TLS
    /// does not to a client that does not.
    pub fn login(&mut self, profile: &str, password: &str) -> Result<(), Error> {
        let login = Request::Login {
            profile: profile.into(),
            password: password.into(),
        };
        self.ask(0, &login).map(|_| ())
    }

    /// Sends `request` of `transaction`, 0 for none: its number.
    pub fn send(&mut self, transaction: u32, request: &Request) -> Result<u32, Error> {
        self.requests += 1;
        self.send_as(self.requests, transaction, request)
    }

    /// Sends `requests` of `transaction` in one write: their numbers.
    pub fn send_all(&mut self, transaction: u32, requests: &[Request]) -> Result<Vec<u32>, Error> {
        let mut frames = Vec::new();
        let mut numbers = Vec::with_capacity(requests.len());
        for request in requests {
            self.requests += 1;
            if let Request::Batch(parts) = request {
                self.batches.insert(self.requests, parts.len());
            }
            frames.extend(request.encode(self.requests, transaction));
            numbers.push(self.requests);
        }
        self.writer.send(&frames)?;
        Ok(numbers)
    }

    /// Sends `request` under the number `number`.
    pub fn send_as(
        &mut self,
        number: u32,
        transaction: u32,
        request: &Request,
    ) -> Result<u32, Error> {
        if let Request::Batch(parts) = request {
            self.batches.insert(number, parts.len());
        }
        self.writer.send(&request.encode(number, transaction))?;
        Ok(number)
    }

    /// The next answer of those that come, in the order they came.
    pub fn next_answer(&mut self) -> Result<Frame<Answer>, Error> {
        match self.kept.pop_front() {
            Some(frame) => Ok(frame),
            None => self.receive(),
        }
    }

    fn receive(&mut self) -> Result<Frame<Answer>, Error> {
        let start = Instant::now();
        loop {
            if let Some(raw) = self.frames.next(MAX_FRAME)? {
                let frame = Answer::decode(&raw)?;
                match frame.message {
                    Answer::Goodbye(failure) => return Err(Error::Closed(failure)),
                    Answer::Ended(failure) => {
                        self.ended.insert(frame.transaction, failure);
                        continue;
                    }
                    _ => return Ok(frame),
                }
            }
            match self.reader.read(self.frames.room())? {
                Read::Data | Read::Idle => {}
                Read::End => return Err(io::Error::from(ErrorKind::UnexpectedEof).into()),
            }
            if self.reader.has_output() {
                self.writer.flush()?;
            }
            if self.timeout.is_some_and(|most| start.elapsed() >= most) {
                return Err(io::Error::from(ErrorKind::TimedOut).into());
            }
        }
    }

    /// Every answer to the request `number`, up to the last. A failure is the last there is, and
    /// the answers before it are given with it.
    pub fn answers(&mut self, number: u32) -> Result<(Vec<Answer>, Option<Failure>), Error> {
        let mut left = self.batches.remove(&number).unwrap_or(1);
        let mut answers = Vec::new();
        let mut passed_over = VecDeque::new();
        let result = loop {
            let frame = match self.next_answer() {
                Ok(frame) => frame,
                Err(err) => break Err(err),
            };
            if frame.request != number {
                passed_over.push_back(frame);
                continue;
            }
            match frame.message {
                Answer::Error(failure) => break Ok(Some(failure)),
                answer @ (Answer::Columns(_) | Answer::Rows(_) | Answer::More { .. }) => {
                    answers.push(answer);
                }
                answer => {
                    answers.push(answer);
                    left -= 1;
                    if left == 0 {
                        break Ok(None);
                    }
                }
            }
        };
        passed_over.append(&mut self.kept);
        self.kept = passed_over;
        result.map(|failure| (answers, failure))
    }

    /// The answers to the request `number`, if it succeeded.
    pub fn wait(&mut self, number: u32) -> Result<Vec<Answer>, Error> {
        match self.answers(number)? {
            (answers, None) => Ok(answers),
            (_, Some(failure)) => Err(Error::Failed(failure)),
        }
    }

    /// Sends `request` and waits for its one answer.
    pub fn ask(&mut self, transaction: u32, request: &Request) -> Result<Answer, Error> {
        let number = self.send(transaction, request)?;
        let answer = self.wait(number)?.pop();
        answer.ok_or_else(|| Malformed("no answer").into())
    }

    /// The last number a request was sent under.
    pub fn requests_sent(&self) -> u32 {
        self.requests
    }

    /// A number for a transaction to be begun.
    pub fn new_transaction(&mut self) -> u32 {
        self.transactions += 1;
        self.transactions
    }

    /// Begins a transaction: its number.
    pub fn begin(&mut self, database: &str) -> Result<u32, Error> {
        let transaction = self.new_transaction();
        let database = database.into();
        self.ask(transaction, &Request::Begin { database })?;
        Ok(transaction)
    }

    /// Runs a statement, and gives its result whole, or up to its window.
    pub fn execute(&mut self, transaction: u32, execute: Execute) -> Result<Rows, Error> {
        let number = self.send(transaction, &Request::Execute(execute))?;
        self.rows(number)
    }

    /// The result of the statement sent as the request `number`.
    pub fn rows(&mut self, number: u32) -> Result<Rows, Error> {
        let answers = self.wait(number)?;
        Ok(Rows::of(&mut answers.into_iter()))
    }

    /// Commits: the index of the entry.
    pub fn commit(&mut self, transaction: u32) -> Result<u64, Error> {
        let unless_failed = false;
        match self.ask(transaction, &Request::Commit { unless_failed })? {
            Answer::Committed { index } => Ok(index),
            _ => Err(Malformed("no answer to a commit").into()),
        }
    }

    pub fn rollback(&mut self, transaction: u32) -> Result<(), Error> {
        self.ask(transaction, &Request::Rollback).map(|_| ())
    }

    /// Runs a batch: each statement's result. A failure is the batch's, and what came before it
    /// is lost to the caller; [`answers`](Self::answers) gives it.
    pub fn batch(&mut self, transaction: u32, parts: Vec<Part>) -> Result<Vec<Rows>, Error> {
        let statements = (parts.iter())
            .filter(|part| matches!(part, Part::Execute(_)))
            .count();
        let number = self.send(transaction, &Request::Batch(parts))?;
        let mut answers = (self.wait(number)?.into_iter())
            .filter(|answer| !matches!(answer, Answer::Began))
            .peekable();
        Ok((0..statements).map(|_| Rows::of(&mut answers)).collect())
    }

    /// Stores what `from` gives as a large value for the transactions of `database`: the number it
    /// is a parameter by ([`Value::Upload`]), and its length.
    pub fn upload(&mut self, database: &str, mut from: impl io::Read) -> Result<(u32, u64), Error> {
        let database = database.into();
        let number = self.send(0, &Request::Upload { database })?;
        let ahead = u64::from(self.welcome.ahead);
        let (mut sent, mut taken) = (0, 0);
        let mut piece = vec![0; (ahead / 4).max(1) as usize];
        loop {
            let len = from.read(&mut piece)?;
            if len == 0 {
                break;
            }
            while sent + len as u64 > taken + ahead {
                match self.answer_to(number)? {
                    Answer::More { taken: now } => taken = now,
                    // It failed, and the rest would be sent for nothing.
                    Answer::Error(failure) => return Err(Error::Failed(failure)),
                    _ => return Err(Malformed("an upload that ends by itself").into()),
                }
            }
            self.send_as(number, 0, &Request::Data(piece[..len].to_vec()))?;
            sent += len as u64;
        }
        self.send_as(number, 0, &Request::Finish)?;
        match self.wait(number)?.pop() {
            Some(Answer::Uploaded { len }) => Ok((number, len)),
            _ => Err(Malformed("no answer to an upload").into()),
        }
    }

    /// The next answer to the request `number`, the others kept.
    pub fn answer_to(&mut self, number: u32) -> Result<Answer, Error> {
        if let Some(at) = self.kept.iter().position(|frame| frame.request == number) {
            let frame = self.kept.remove(at).expect("found there");
            return Ok(frame.message);
        }
        loop {
            let frame = self.receive()?;
            if frame.request == number {
                return Ok(frame.message);
            }
            self.kept.push_back(frame);
        }
    }

    /// `len` bytes from `offset` of a large value given by reference, or as many as there are.
    pub fn read(
        &mut self,
        transaction: u32,
        id: u64,
        offset: u64,
        len: u32,
    ) -> Result<Vec<u8>, Error> {
        match self.ask(transaction, &Request::Read { id, offset, len })? {
            Answer::Data(bytes) => Ok(bytes),
            _ => Err(Malformed("no answer to a read").into()),
        }
    }

    pub fn profiles(&mut self) -> Result<Vec<ProfileInfo>, Error> {
        match self.ask(0, &Request::ListProfiles)? {
            Answer::Profiles(profiles) => Ok(profiles),
            _ => Err(Malformed("no profiles").into()),
        }
    }

    /// What the stored bytes are used for, as the server last found it.
    pub fn space(&mut self) -> Result<Space, Error> {
        match self.ask(0, &Request::GetSpace)? {
            Answer::Space(space) => Ok(space),
            _ => Err(Malformed("no space").into()),
        }
    }

    /// What `change` does to the old versions of `database`, or of every one. It is made only
    /// if `apply` is set.
    pub fn retention(
        &mut self,
        database: Option<&str>,
        change: RetentionChange,
        apply: bool,
    ) -> Result<RetentionReport, Error> {
        let request = Request::Retention {
            database: database.map(str::to_string),
            change,
            apply,
        };
        match self.ask(0, &request)? {
            Answer::Retentions(report) => Ok(report),
            _ => Err(Malformed("no retention").into()),
        }
    }

    /// Waits for the server to close the connection, and gives what it said.
    pub fn goodbye(&mut self) -> Result<Failure, Error> {
        loop {
            match self.next_answer() {
                Ok(_) => {}
                Err(Error::Closed(failure)) => return Ok(failure),
                Err(err) => return Err(err),
            }
        }
    }
}
