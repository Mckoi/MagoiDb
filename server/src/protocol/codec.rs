//! Messages to bytes and back, and what comes cut into frames.

use std::time::Duration;

use magoidb::engine::{
    GroupSpace, Keep, PartitionRetention, PartitionSpace, Picked, Retention, RetentionChange,
    RetentionReport, SnapshotSpan, Snapshots, Space, Time,
};
use magoidb::model::tables::{self, Type};

use super::{
    Answer, Code, Column, Execute, Failure, Frame, HEADER, MAGIC, MAX_EARLY_FRAME, MAX_PARTS,
    MAX_VALUES, Malformed, Part, ProfileInfo, Request, Value, Welcome,
};

/// A column's type as a byte.
fn type_code(ty: Option<Type>) -> u8 {
    match ty {
        None => 0,
        Some(Type::Integer) => 1,
        Some(Type::Real) => 2,
        Some(Type::Text) => 3,
        Some(Type::Blob) => 4,
        Some(Type::Boolean) => 5,
    }
}

fn type_of(code: u8) -> Option<Option<Type>> {
    Some(match code {
        0 => None,
        1 => Some(Type::Integer),
        2 => Some(Type::Real),
        3 => Some(Type::Text),
        4 => Some(Type::Blob),
        5 => Some(Type::Boolean),
        _ => return None,
    })
}

/// The messages' kinds.
mod kind {
    pub const HELLO: u8 = 1;
    pub const LOGIN: u8 = 2;
    pub const PING: u8 = 3;
    pub const BEGIN: u8 = 4;
    pub const EXECUTE: u8 = 5;
    pub const FETCH: u8 = 6;
    pub const DISCARD: u8 = 7;
    pub const UPLOAD: u8 = 8;
    pub const DATA: u8 = 9;
    pub const FINISH: u8 = 10;
    pub const READ: u8 = 11;
    pub const COMMIT: u8 = 12;
    pub const ROLLBACK: u8 = 13;
    pub const RESUME: u8 = 14;
    pub const BATCH: u8 = 15;
    pub const CANCEL: u8 = 16;
    pub const CREATE_DATABASE: u8 = 32;
    pub const PUT_PROFILE: u8 = 33;
    pub const DROP_PROFILE: u8 = 34;
    pub const LIST_PROFILES: u8 = 35;
    pub const STOP: u8 = 36;
    pub const GET_SPACE: u8 = 37;
    pub const RETENTION: u8 = 38;

    pub const WELCOME: u8 = 128;
    pub const OK: u8 = 129;
    pub const BEGAN: u8 = 130;
    pub const COLUMNS: u8 = 131;
    pub const ROWS: u8 = 132;
    pub const DONE: u8 = 133;
    pub const PAUSED: u8 = 134;
    pub const MORE: u8 = 135;
    pub const UPLOADED: u8 = 136;
    pub const PIECE: u8 = 137;
    pub const COMMITTED: u8 = 138;
    pub const PROFILES: u8 = 139;
    pub const ERROR: u8 = 140;
    pub const ENDED: u8 = 141;
    pub const GOODBYE: u8 = 142;
    pub const SPACE: u8 = 143;
    pub const RETENTIONS: u8 = 144;
}

/// A frame as it is written.
struct Out(Vec<u8>);

impl Out {
    /// A frame begun, its length to be put in by [`end`](Self::end).
    fn begin(kind: u8, request: u32, transaction: u32) -> Self {
        let mut out = Self(vec![0; 4]);
        out.u8(kind);
        out.u32(request);
        out.u32(transaction);
        out
    }

    fn end(mut self) -> Vec<u8> {
        let len = u32::try_from(self.0.len() - 4).expect("a frame under 4 GiB");
        self.0[..4].copy_from_slice(&len.to_le_bytes());
        self.0
    }

    fn u8(&mut self, n: u8) {
        self.0.push(n);
    }

    fn flag(&mut self, flag: bool) {
        self.u8(u8::from(flag));
    }

    fn u16(&mut self, n: u16) {
        self.0.extend_from_slice(&n.to_le_bytes());
    }

    fn u32(&mut self, n: u32) {
        self.0.extend_from_slice(&n.to_le_bytes());
    }

    fn u64(&mut self, n: u64) {
        self.0.extend_from_slice(&n.to_le_bytes());
    }

    fn count(&mut self, n: usize) {
        self.u32(u32::try_from(n).expect("a count of 32 bits"));
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.count(bytes.len());
        self.0.extend_from_slice(bytes);
    }

    fn text(&mut self, text: &str) {
        self.bytes(text.as_bytes());
    }

    /// A flag, and `item` if there is one.
    fn option<T>(&mut self, item: Option<T>, write: impl FnOnce(&mut Self, T)) {
        self.flag(item.is_some());
        if let Some(item) = item {
            write(self, item);
        }
    }

    fn retention(&mut self, retention: Retention) {
        self.u64(retention.versions.millis());
        self.u64(retention.at_least);
        self.option(retention.snapshots, Self::snapshots);
    }

    fn snapshots(&mut self, snapshots: Snapshots) {
        self.u64(Keep::For(snapshots.every).millis());
        self.u64(snapshots.keep.millis());
        self.u64(snapshots.at_least);
    }

    fn span(&mut self, span: SnapshotSpan) {
        for n in [span.count, span.oldest, span.since.0] {
            self.u64(n);
        }
    }

    fn space(&mut self, space: &Space) {
        self.count(space.groups.len());
        for g in &space.groups {
            self.u32(g.group);
            for n in [g.line, g.live, g.old, g.unfinished, g.dead, g.given_back] {
                self.u64(n);
            }
            self.option(g.looked_at, |out, at| out.u64(at.0));
            self.option(g.held_by.as_deref(), Self::text);
            self.option(g.stopped.as_deref(), Self::text);
        }
        self.count(space.partitions.len());
        for p in &space.partitions {
            self.text(&p.name);
            self.u32(p.group);
            for n in [p.head, p.marked, p.live] {
                self.u64(n);
            }
            self.retention(p.retention);
            for n in [p.kept_from, p.since.0, p.versions] {
                self.u64(n);
            }
            self.span(p.snapshots);
        }
    }

    fn retentions(&mut self, report: &RetentionReport) {
        self.count(report.partitions.len());
        for p in &report.partitions {
            self.text(&p.name);
            self.retention(p.retention);
            for n in [p.picked.cut, p.picked.since.0, p.picked.left, p.picked.gone] {
                self.u64(n);
            }
            self.span(p.picked.snapshots);
        }
        self.option(report.later, Self::retention);
    }

    fn value(&mut self, value: &Value) {
        match value {
            Value::Null => self.u8(0),
            Value::Integer(n) => {
                self.u8(1);
                self.u64(*n as u64);
            }
            Value::Real(r) => {
                self.u8(2);
                self.u64(r.to_bits());
            }
            Value::Text(text) => {
                self.u8(3);
                self.text(text);
            }
            Value::Blob(bytes) => {
                self.u8(4);
                self.bytes(bytes);
            }
            Value::Boolean(b) => self.u8(5 + u8::from(*b)),
            Value::Upload(request) => {
                self.u8(7);
                self.u32(*request);
            }
            Value::Reference { id, len } => {
                self.u8(8);
                self.u64(*id);
                self.u64(*len);
            }
        }
    }

    fn execute(&mut self, execute: &Execute) {
        self.text(&execute.sql);
        self.flag(execute.references);
        self.u32(execute.window);
        self.u32(execute.timeout_ms);
        self.count(execute.positional.len());
        for value in &execute.positional {
            self.value(value);
        }
        self.count(execute.named.len());
        for (name, value) in &execute.named {
            self.text(name);
            self.value(value);
        }
    }

    fn part(&mut self, part: &Part) {
        match part {
            Part::Begin { database } => {
                self.u8(kind::BEGIN);
                self.text(database);
            }
            Part::Execute(execute) => {
                self.u8(kind::EXECUTE);
                self.execute(execute);
            }
            Part::Commit { unless_failed } => {
                self.u8(kind::COMMIT);
                self.flag(*unless_failed);
            }
            Part::Rollback => self.u8(kind::ROLLBACK),
        }
    }

    fn failure(&mut self, failure: &Failure) {
        self.u16(failure.code as u16);
        self.u8(u8::from(failure.ended) | u8::from(failure.retry) << 1);
        self.text(&failure.text);
        self.flag(failure.span.is_some());
        if let Some((start, end)) = failure.span {
            self.u32(start);
            self.u32(end);
        }
        self.count(failure.details.len());
        for (name, value) in &failure.details {
            self.text(name);
            self.text(value);
        }
    }
}

type Read<T> = Result<T, Malformed>;

/// A frame's body as it is read.
struct In<'a> {
    rest: &'a [u8],
    /// The values it may still hold.
    values: usize,
}

impl<'a> In<'a> {
    fn take(&mut self, n: usize) -> Read<&'a [u8]> {
        let cut = self.rest.split_at_checked(n);
        let (taken, rest) = cut.ok_or(Malformed("it is cut short"))?;
        self.rest = rest;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Read<[u8; N]> {
        Ok(self.take(N)?.try_into().expect("as many as asked for"))
    }

    fn u8(&mut self) -> Read<u8> {
        Ok(self.array::<1>()?[0])
    }

    fn flag(&mut self) -> Read<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Malformed("a flag that is neither 0 nor 1")),
        }
    }

    fn u16(&mut self) -> Read<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Read<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Read<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn bytes(&mut self) -> Read<Vec<u8>> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }

    fn text(&mut self) -> Read<String> {
        String::from_utf8(self.bytes()?).map_err(|_| Malformed("a text that is not UTF-8"))
    }

    /// `count` items: no room is made that the bytes left could not fill, every item taking
    /// one at least.
    fn items<T>(
        &mut self,
        count: usize,
        mut item: impl FnMut(&mut Self) -> Read<T>,
    ) -> Read<Vec<T>> {
        if count > self.rest.len() {
            return Err(Malformed("more items than it has bytes"));
        }
        let mut items = Vec::with_capacity(count.min(1 << 10));
        for _ in 0..count {
            items.push(item(self)?);
        }
        Ok(items)
    }

    /// A count, and as many items.
    fn list<T>(&mut self, item: impl FnMut(&mut Self) -> Read<T>) -> Read<Vec<T>> {
        let count = self.u32()? as usize;
        self.items(count, item)
    }

    /// A flag, and an item if it says that there is one.
    fn option<T>(&mut self, item: impl FnOnce(&mut Self) -> Read<T>) -> Read<Option<T>> {
        match self.flag()? {
            false => Ok(None),
            true => item(self).map(Some),
        }
    }

    fn retention(&mut self) -> Read<Retention> {
        Ok(Retention {
            versions: Keep::from_millis(self.u64()?),
            at_least: self.u64()?,
            snapshots: self.option(In::snapshots)?,
        })
    }

    fn snapshots(&mut self) -> Read<Snapshots> {
        Ok(Snapshots {
            every: Duration::from_millis(self.u64()?),
            keep: Keep::from_millis(self.u64()?),
            at_least: self.u64()?,
        })
    }

    fn span(&mut self) -> Read<SnapshotSpan> {
        Ok(SnapshotSpan {
            count: self.u64()?,
            oldest: self.u64()?,
            since: Time(self.u64()?),
        })
    }

    fn space(&mut self) -> Read<Space> {
        Ok(Space {
            groups: self.list(|from| {
                Ok(GroupSpace {
                    group: from.u32()?,
                    line: from.u64()?,
                    live: from.u64()?,
                    old: from.u64()?,
                    unfinished: from.u64()?,
                    dead: from.u64()?,
                    given_back: from.u64()?,
                    looked_at: from.option(In::u64)?.map(Time),
                    held_by: from.option(In::text)?,
                    stopped: from.option(In::text)?,
                })
            })?,
            partitions: self.list(|from| {
                Ok(PartitionSpace {
                    name: from.text()?,
                    group: from.u32()?,
                    head: from.u64()?,
                    marked: from.u64()?,
                    live: from.u64()?,
                    retention: from.retention()?,
                    kept_from: from.u64()?,
                    since: Time(from.u64()?),
                    versions: from.u64()?,
                    snapshots: from.span()?,
                })
            })?,
        })
    }

    fn retentions(&mut self) -> Read<RetentionReport> {
        Ok(RetentionReport {
            partitions: self.list(|from| {
                Ok(PartitionRetention {
                    name: from.text()?,
                    retention: from.retention()?,
                    picked: Picked {
                        cut: from.u64()?,
                        since: Time(from.u64()?),
                        left: from.u64()?,
                        gone: from.u64()?,
                        snapshots: from.span()?,
                    },
                })
            })?,
            later: self.option(In::retention)?,
        })
    }

    fn value(&mut self) -> Read<Value> {
        self.values = (self.values.checked_sub(1)).ok_or(Malformed("too many values"))?;
        Ok(match self.u8()? {
            0 => Value::Null,
            1 => Value::Integer(self.u64()? as i64),
            2 => Value::Real(f64::from_bits(self.u64()?)),
            3 => Value::Text(self.text()?),
            4 => Value::Blob(self.bytes()?),
            5 => Value::Boolean(false),
            6 => Value::Boolean(true),
            7 => Value::Upload(self.u32()?),
            8 => Value::Reference {
                id: self.u64()?,
                len: self.u64()?,
            },
            _ => return Err(Malformed("a value of no type")),
        })
    }

    fn parameter(&mut self) -> Read<Value> {
        match self.value()? {
            Value::Reference { .. } => Err(Malformed("a reference as a parameter")),
            value => Ok(value),
        }
    }

    fn execute(&mut self) -> Read<Execute> {
        Ok(Execute {
            sql: self.text()?,
            references: self.flag()?,
            window: self.u32()?,
            timeout_ms: self.u32()?,
            positional: self.list(Self::parameter)?,
            named: self.list(|from| Ok((from.text()?, from.parameter()?)))?,
        })
    }

    fn part(&mut self) -> Read<Part> {
        Ok(match self.u8()? {
            kind::BEGIN => Part::Begin {
                database: self.text()?,
            },
            kind::EXECUTE => Part::Execute(self.execute()?),
            kind::COMMIT => Part::Commit {
                unless_failed: self.flag()?,
            },
            kind::ROLLBACK => Part::Rollback,
            _ => return Err(Malformed("a message that is no part of a batch")),
        })
    }

    fn failure(&mut self) -> Read<Failure> {
        let code = Code::from_u16(self.u16()?).ok_or(Malformed("an error of no code"))?;
        let flags = self.u8()?;
        if flags > 3 {
            return Err(Malformed("flags that are none"));
        }
        let text = self.text()?;
        let span = match self.flag()? {
            false => None,
            true => Some((self.u32()?, self.u32()?)),
        };
        Ok(Failure {
            code,
            text,
            span,
            details: self.list(|from| Ok((from.text()?, from.text()?)))?,
            ended: flags & 1 != 0,
            retry: flags & 2 != 0,
        })
    }

    /// `message`, if nothing is left.
    fn end<M>(self, raw: &Raw<'_>, message: M) -> Read<Frame<M>> {
        if !self.rest.is_empty() {
            return Err(Malformed("bytes after its end"));
        }
        Ok(Frame {
            request: raw.request,
            transaction: raw.transaction,
            message,
        })
    }
}

impl Request {
    /// The message as a frame.
    pub fn encode(&self, request: u32, transaction: u32) -> Vec<u8> {
        let begin = |kind| Out::begin(kind, request, transaction);
        let mut out;
        match self {
            Request::Hello { version, client } => {
                out = begin(kind::HELLO);
                out.0.extend_from_slice(&MAGIC);
                out.u16(*version);
                out.text(client);
            }
            Request::Login { profile, password } => {
                out = begin(kind::LOGIN);
                out.text(profile);
                out.text(password);
            }
            Request::Ping => out = begin(kind::PING),
            Request::Begin { database } => {
                out = begin(kind::BEGIN);
                out.text(database);
            }
            Request::Execute(execute) => {
                out = begin(kind::EXECUTE);
                out.execute(execute);
            }
            Request::Fetch { of, window } => {
                out = begin(kind::FETCH);
                out.u32(*of);
                out.u32(*window);
            }
            Request::Discard { of } => {
                out = begin(kind::DISCARD);
                out.u32(*of);
            }
            Request::Upload { database } => {
                out = begin(kind::UPLOAD);
                out.text(database);
            }
            Request::Data(bytes) => {
                out = begin(kind::DATA);
                out.bytes(bytes);
            }
            Request::Finish => out = begin(kind::FINISH),
            Request::Read { id, offset, len } => {
                out = begin(kind::READ);
                out.u64(*id);
                out.u64(*offset);
                out.u32(*len);
            }
            Request::Commit { unless_failed } => {
                out = begin(kind::COMMIT);
                out.flag(*unless_failed);
            }
            Request::Rollback => out = begin(kind::ROLLBACK),
            Request::Resume => out = begin(kind::RESUME),
            Request::Batch(parts) => {
                out = begin(kind::BATCH);
                out.count(parts.len());
                for part in parts {
                    out.part(part);
                }
            }
            Request::Cancel { of } => {
                out = begin(kind::CANCEL);
                out.u32(*of);
            }
            Request::CreateDatabase { name } => {
                out = begin(kind::CREATE_DATABASE);
                out.text(name);
            }
            Request::PutProfile {
                name,
                password,
                admin,
                enabled,
            } => {
                out = begin(kind::PUT_PROFILE);
                out.text(name);
                out.option(password.as_deref(), Out::text);
                out.flag(*admin);
                out.flag(*enabled);
            }
            Request::DropProfile { name } => {
                out = begin(kind::DROP_PROFILE);
                out.text(name);
            }
            Request::ListProfiles => out = begin(kind::LIST_PROFILES),
            Request::Stop => out = begin(kind::STOP),
            Request::GetSpace => out = begin(kind::GET_SPACE),
            Request::Retention {
                database,
                change,
                apply,
            } => {
                out = begin(kind::RETENTION);
                out.option(database.as_deref(), Out::text);
                out.option(change.versions.map(Keep::millis), Out::u64);
                out.option(change.at_least, Out::u64);
                out.option(change.snapshots, |out, s| out.option(s, Out::snapshots));
                out.flag(*apply);
            }
        }
        out.end()
    }

    /// The message of a frame a client sent.
    pub fn decode(raw: &Raw<'_>) -> Read<Frame<Self>> {
        let mut from = In {
            rest: raw.body,
            values: MAX_VALUES,
        };
        let message = match raw.kind {
            kind::HELLO => {
                if from.array()? != MAGIC {
                    return Err(Malformed("a client of something else"));
                }
                Request::Hello {
                    version: from.u16()?,
                    client: from.text()?,
                }
            }
            kind::LOGIN => Request::Login {
                profile: from.text()?,
                password: from.text()?,
            },
            kind::PING => Request::Ping,
            kind::BEGIN => Request::Begin {
                database: from.text()?,
            },
            kind::EXECUTE => Request::Execute(from.execute()?),
            kind::FETCH => Request::Fetch {
                of: from.u32()?,
                window: from.u32()?,
            },
            kind::DISCARD => Request::Discard { of: from.u32()? },
            kind::UPLOAD => Request::Upload {
                database: from.text()?,
            },
            kind::DATA => Request::Data(from.bytes()?),
            kind::FINISH => Request::Finish,
            kind::READ => Request::Read {
                id: from.u64()?,
                offset: from.u64()?,
                len: from.u32()?,
            },
            kind::COMMIT => Request::Commit {
                unless_failed: from.flag()?,
            },
            kind::ROLLBACK => Request::Rollback,
            kind::RESUME => Request::Resume,
            kind::BATCH => {
                let count = from.u32()? as usize;
                // A part takes far more in memory than the byte it can take here.
                if count > MAX_PARTS {
                    return Err(Malformed("a batch of too many parts"));
                }
                Request::Batch(from.items(count, In::part)?)
            }
            kind::CANCEL => Request::Cancel { of: from.u32()? },
            kind::CREATE_DATABASE => Request::CreateDatabase { name: from.text()? },
            kind::PUT_PROFILE => Request::PutProfile {
                name: from.text()?,
                password: from.option(In::text)?,
                admin: from.flag()?,
                enabled: from.flag()?,
            },
            kind::DROP_PROFILE => Request::DropProfile { name: from.text()? },
            kind::LIST_PROFILES => Request::ListProfiles,
            kind::STOP => Request::Stop,
            kind::GET_SPACE => Request::GetSpace,
            kind::RETENTION => Request::Retention {
                database: from.option(In::text)?,
                change: RetentionChange {
                    versions: from.option(In::u64)?.map(Keep::from_millis),
                    at_least: from.option(In::u64)?,
                    snapshots: from.option(|from| from.option(In::snapshots))?,
                },
                apply: from.flag()?,
            },
            _ => return Err(Malformed("a message a client does not send")),
        };
        from.end(raw, message)
    }
}

impl Answer {
    /// The message as a frame.
    pub fn encode(&self, request: u32, transaction: u32) -> Vec<u8> {
        let begin = |kind| Out::begin(kind, request, transaction);
        let mut out;
        match self {
            Answer::Welcome(welcome) => {
                out = begin(kind::WELCOME);
                out.u16(welcome.version);
                out.u32(welcome.frame);
                out.u32(welcome.transactions);
                out.u32(welcome.requests);
                out.u64(welcome.results);
                out.u32(welcome.ahead);
                out.u64(welcome.upload);
                out.u32(welcome.uploads);
                out.u32(welcome.server_transactions);
                out.u64(welcome.request_bytes);
                out.u32(welcome.idle_transaction);
                out.u32(welcome.idle_connection);
            }
            Answer::Ok => out = begin(kind::OK),
            Answer::Began => out = begin(kind::BEGAN),
            Answer::Columns(columns) => {
                out = begin(kind::COLUMNS);
                out.count(columns.len());
                for column in columns {
                    out.text(&column.name);
                    out.u8(type_code(column.ty));
                }
            }
            Answer::Rows(rows) => {
                let mut frame = RowsFrame::new(request, transaction);
                for row in rows {
                    frame.push(row);
                }
                return frame.end();
            }
            Answer::Done { changed } => {
                out = begin(kind::DONE);
                out.u64(*changed);
            }
            Answer::Paused => out = begin(kind::PAUSED),
            Answer::More { taken } => {
                out = begin(kind::MORE);
                out.u64(*taken);
            }
            Answer::Uploaded { len } => {
                out = begin(kind::UPLOADED);
                out.u64(*len);
            }
            Answer::Data(bytes) => {
                out = begin(kind::PIECE);
                out.bytes(bytes);
            }
            Answer::Committed { index } => {
                out = begin(kind::COMMITTED);
                out.u64(*index);
            }
            Answer::Profiles(profiles) => {
                out = begin(kind::PROFILES);
                out.count(profiles.len());
                for profile in profiles {
                    out.text(&profile.name);
                    out.flag(profile.admin);
                    out.flag(profile.enabled);
                }
            }
            Answer::Space(space) => {
                out = begin(kind::SPACE);
                out.space(space);
            }
            Answer::Retentions(report) => {
                out = begin(kind::RETENTIONS);
                out.retentions(report);
            }
            Answer::Error(failure) => {
                out = begin(kind::ERROR);
                out.failure(failure);
            }
            Answer::Ended(failure) => {
                out = begin(kind::ENDED);
                out.failure(failure);
            }
            Answer::Goodbye(failure) => {
                out = begin(kind::GOODBYE);
                out.failure(failure);
            }
        }
        out.end()
    }

    /// The message of a frame the server sent.
    pub fn decode(raw: &Raw<'_>) -> Read<Frame<Self>> {
        // A client does not count what its own server sends.
        let mut from = In {
            rest: raw.body,
            values: usize::MAX,
        };
        let message = match raw.kind {
            kind::WELCOME => Answer::Welcome(Welcome {
                version: from.u16()?,
                frame: from.u32()?,
                transactions: from.u32()?,
                requests: from.u32()?,
                results: from.u64()?,
                ahead: from.u32()?,
                upload: from.u64()?,
                uploads: from.u32()?,
                server_transactions: from.u32()?,
                request_bytes: from.u64()?,
                idle_transaction: from.u32()?,
                idle_connection: from.u32()?,
            }),
            kind::OK => Answer::Ok,
            kind::BEGAN => Answer::Began,
            kind::COLUMNS => Answer::Columns(from.list(|from| {
                Ok(Column {
                    name: from.text()?,
                    ty: type_of(from.u8()?).ok_or(Malformed("a column of no type"))?,
                })
            })?),
            kind::ROWS => {
                let (rows, width) = (from.u32()? as usize, from.u32()? as usize);
                if width == 0 && rows > 0 {
                    return Err(Malformed("rows of no columns"));
                }
                Answer::Rows(from.items(rows, |from| from.items(width, In::value))?)
            }
            kind::DONE => Answer::Done {
                changed: from.u64()?,
            },
            kind::PAUSED => Answer::Paused,
            kind::MORE => Answer::More { taken: from.u64()? },
            kind::UPLOADED => Answer::Uploaded { len: from.u64()? },
            kind::PIECE => Answer::Data(from.bytes()?),
            kind::COMMITTED => Answer::Committed { index: from.u64()? },
            kind::PROFILES => Answer::Profiles(from.list(|from| {
                Ok(ProfileInfo {
                    name: from.text()?,
                    admin: from.flag()?,
                    enabled: from.flag()?,
                })
            })?),
            kind::SPACE => Answer::Space(from.space()?),
            kind::RETENTIONS => Answer::Retentions(from.retentions()?),
            kind::ERROR => Answer::Error(from.failure()?),
            kind::ENDED => Answer::Ended(from.failure()?),
            kind::GOODBYE => Answer::Goodbye(from.failure()?),
            _ => return Err(Malformed("a message a server does not send")),
        };
        from.end(raw, message)
    }
}

/// A frame of rows as it is filled.
pub struct RowsFrame {
    out: Out,
    rows: u32,
    width: u32,
}

impl RowsFrame {
    /// Where the count of rows is, the width behind it.
    const COUNT: usize = 4 + HEADER;

    pub fn new(request: u32, transaction: u32) -> Self {
        let mut out = Out::begin(kind::ROWS, request, transaction);
        out.u64(0);
        Self {
            out,
            rows: 0,
            width: 0,
        }
    }

    pub fn push(&mut self, row: &[Value]) {
        debug_assert!(self.rows == 0 || self.width as usize == row.len());
        self.rows += 1;
        self.width = row.len() as u32;
        for value in row {
            self.out.value(value);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rows == 0
    }

    /// How long the frame is so far, its `length` not counted.
    pub fn len(&self) -> usize {
        self.out.0.len() - 4
    }

    pub fn end(mut self) -> Vec<u8> {
        let numbers = &mut self.out.0[Self::COUNT..Self::COUNT + 8];
        numbers[..4].copy_from_slice(&self.rows.to_le_bytes());
        numbers[4..].copy_from_slice(&self.width.to_le_bytes());
        self.out.end()
    }
}

/// How many bytes `value` takes in a frame.
pub fn encoded_len(value: &tables::Value) -> usize {
    match value {
        tables::Value::Null | tables::Value::Boolean(_) => 1,
        tables::Value::Integer(_) | tables::Value::Real(_) => 9,
        tables::Value::Stored(_) => 17,
        tables::Value::Text(text) => 5 + text.len(),
        tables::Value::Blob(bytes) => 5 + bytes.len(),
    }
}

/// A whole frame, its body not read yet.
#[derive(Debug)]
pub struct Raw<'a> {
    pub kind: u8,
    pub request: u32,
    pub transaction: u32,
    pub body: &'a [u8],
}

/// Cuts what comes into frames.
#[derive(Debug, Default)]
pub struct Frames {
    /// What has come, of which the first `given` bytes were given.
    bytes: Vec<u8>,
    given: usize,
}

impl Frames {
    /// Where the next bytes to come are to be added.
    pub fn room(&mut self) -> &mut Vec<u8> {
        self.bytes.drain(..std::mem::take(&mut self.given));
        // One long frame does not keep its room for good.
        if self.bytes.len() < MAX_EARLY_FRAME && self.bytes.capacity() > 1 << 20 {
            self.bytes.shrink_to(1 << 18);
        }
        &mut self.bytes
    }

    /// The next whole frame, if there is one. A frame longer than `most` is refused as soon as
    /// its length has come.
    pub fn next(&mut self, most: usize) -> Read<Option<Raw<'_>>> {
        let Some((len, rest)) = self.bytes[self.given..].split_first_chunk() else {
            return Ok(None);
        };
        let len = u32::from_le_bytes(*len) as usize;
        if len > most {
            return Err(Malformed("it is too long"));
        }
        if len < HEADER {
            return Err(Malformed("it is shorter than its header"));
        }
        let Some(frame) = rest.get(..len) else {
            return Ok(None);
        };
        self.given += 4 + len;
        let number = |at: usize| {
            let bytes = frame[at..at + 4].try_into().expect("four bytes");
            u32::from_le_bytes(bytes)
        };
        Ok(Some(Raw {
            kind: frame[0],
            request: number(1),
            transaction: number(5),
            body: &frame[HEADER..],
        }))
    }
}
