//! What a client and the server send each other (`docs/client-implementors/sql-protocol.md`):
//! frames, messages, values and error codes. No I/O.
//!
//! ```text
//! [length u32] [kind u8] [request u32] [transaction u32] [body]
//! ```
//!
//! Integers are little-endian, and `length` counts what follows it. Nothing is allocated on the
//! word of a length or a count that the bytes received do not bear out.

mod code;
mod codec;

#[cfg(test)]
mod tests;

use std::fmt;

use magoidb::engine::{RetentionChange, RetentionReport, Space};
use magoidb::model::tables::{self, Type};

pub use code::Code;
pub use codec::{Frames, Raw, RowsFrame, encoded_len};

/// The protocol's version. There is one, and nothing is negotiated.
pub const VERSION: u16 = 1;

/// What a `Hello` begins with.
pub const MAGIC: [u8; 4] = *b"DBSQ";

/// The longest frame, its `length` not counted.
pub const MAX_FRAME: usize = 64 << 20;

/// The longest frame before login.
pub const MAX_EARLY_FRAME: usize = 4 << 10;

/// What a frame holds before its body, its `length` not counted.
pub const HEADER: usize = 9;

/// The most values a frame from a client may hold: one in memory takes far more than the byte
/// a NULL takes in a frame.
pub const MAX_VALUES: usize = 1 << 20;

/// The most parts of a batch.
pub const MAX_PARTS: usize = 1_000;

/// About how many bytes of rows go in a frame, so that results interleave.
pub const ROWS_FRAME: usize = 64 << 10;

/// A frame whose bytes are not one, and why. The connection cannot go on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Malformed(pub &'static str);

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a malformed frame: {}", self.0)
    }
}

impl std::error::Error for Malformed {}

/// A value: a parameter's, or one of a result's.
#[derive(Debug, Clone)]
pub enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
    Boolean(bool),
    /// A parameter only: the upload of this request.
    Upload(u32),
    /// A result's only: a large BLOB, not sent, of which `Read` gives parts while the
    /// transaction is open.
    Reference {
        id: u64,
        len: u64,
    },
}

impl Value {
    pub fn text(text: impl Into<String>) -> Self {
        Value::Text(text.into())
    }
}

/// A REAL is compared by its bits, as `tables` has it.
impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::Null, Value::Null) => true,
            (Value::Integer(a), Value::Integer(b)) => a == b,
            (Value::Real(a), Value::Real(b)) => a.to_bits() == b.to_bits(),
            (Value::Text(a), Value::Text(b)) => a == b,
            (Value::Blob(a), Value::Blob(b)) => a == b,
            (Value::Boolean(a), Value::Boolean(b)) => a == b,
            (Value::Upload(a), Value::Upload(b)) => a == b,
            (Value::Reference { id: a, len: n }, Value::Reference { id: b, len: m }) => {
                a == b && n == m
            }
            _ => false,
        }
    }
}

impl Value {
    /// A result's value as it is sent: `refer` numbers one given by reference.
    pub(crate) fn of(value: tables::Value, refer: impl FnOnce(tables::StoredBlob) -> u64) -> Self {
        match value {
            tables::Value::Stored(blob) => Value::Reference {
                len: blob.len(),
                id: refer(*blob),
            },
            tables::Value::Null => Value::Null,
            tables::Value::Integer(n) => Value::Integer(n),
            tables::Value::Real(r) => Value::Real(r),
            tables::Value::Text(text) => Value::Text(text),
            tables::Value::Blob(bytes) => Value::Blob(bytes),
            tables::Value::Boolean(b) => Value::Boolean(b),
        }
    }
}

/// A statement and its parameters.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Execute {
    pub sql: String,
    /// Whether large values are to come as references ([`Value::Reference`]).
    pub references: bool,
    /// The bytes of rows sent before `Paused`: 0 for all of them.
    pub window: u32,
    /// How long the statement may run: 0 for as long as it takes.
    pub timeout_ms: u32,
    /// The values of `?1`, `?2` and on.
    pub positional: Vec<Value>,
    /// Values by name, its prefix included.
    pub named: Vec<(String, Value)>,
}

impl Execute {
    /// `sql`, with no parameters, the whole of its result at once and no limit of time.
    pub fn new(sql: impl Into<String>) -> Self {
        Self {
            sql: sql.into(),
            ..Self::default()
        }
    }

    /// The same, with the values of `?1`, `?2` and on.
    pub fn with(self, positional: impl IntoIterator<Item = Value>) -> Self {
        Self {
            positional: positional.into_iter().collect(),
            ..self
        }
    }
}

/// A part of a batch: a message as it is sent alone.
#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    Begin { database: String },
    Execute(Execute),
    Commit { unless_failed: bool },
    Rollback,
}

/// A profile as an administrator sees one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileInfo {
    pub name: String,
    pub admin: bool,
    pub enabled: bool,
}

/// What a client sends.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Hello {
        version: u16,
        client: String,
    },
    Login {
        profile: String,
        password: String,
    },
    Ping,
    Begin {
        database: String,
    },
    Execute(Execute),
    Fetch {
        of: u32,
        window: u32,
    },
    Discard {
        of: u32,
    },
    Upload {
        database: String,
    },
    Data(Vec<u8>),
    Finish,
    Read {
        id: u64,
        offset: u64,
        len: u32,
    },
    Commit {
        unless_failed: bool,
    },
    Rollback,
    Resume,
    Batch(Vec<Part>),
    Cancel {
        of: u32,
    },
    CreateDatabase {
        name: String,
    },
    PutProfile {
        name: String,
        /// Kept as it is, for a profile there is, if none is given.
        password: Option<String>,
        admin: bool,
        enabled: bool,
    },
    DropProfile {
        name: String,
    },
    ListProfiles,
    /// What the stored bytes are used for, as the sweeper last found it.
    GetSpace,
    /// How long old versions of a database are kept, or, if none is named, those of every one
    /// and of those made later. Without `apply` the answer says what `change` would do.
    Retention {
        database: Option<String>,
        change: RetentionChange,
        apply: bool,
    },
    Stop,
}

/// A column of a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    /// `None` for an expression with no type.
    pub ty: Option<Type>,
}

/// What the server allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Welcome {
    pub version: u16,
    /// The longest frame.
    pub frame: u32,
    /// The transactions open at once on a connection.
    pub transactions: u32,
    /// The requests waiting at once for a transaction.
    pub requests: u32,
    /// The bytes of results held for a transaction.
    pub results: u64,
    /// The bytes of an upload sent ahead of its last `More`.
    pub ahead: u32,
    /// The longest upload: `u64::MAX` for no limit.
    pub upload: u64,
    /// The uploads that run at once on a connection.
    pub uploads: u32,
    /// The transactions open at once on the whole server, every client's, running uploads among
    /// them.
    pub server_transactions: u32,
    /// The bytes of request bodies waiting for a transaction at which the next is refused.
    pub request_bytes: u64,
    /// How long a transaction stays open with no request, and an upload with no `Data`, in ms:
    /// `u32::MAX` for no limit that matters.
    pub idle_transaction: u32,
    /// How long a connection stays open with no frame from the client and nothing running, in ms,
    /// by the same.
    pub idle_connection: u32,
}

/// Why a request failed, or a transaction or the connection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub code: Code,
    pub text: String,
    /// The part of the statement's text it is about, in bytes of UTF-8.
    pub span: Option<(u32, u32)>,
    /// What it names: `table`, `index`, `column`, `name`, `found`, `part`.
    pub details: Vec<(String, String)>,
    /// The transaction is over.
    pub ended: bool,
    /// The same transaction, run again from `Begin`, may succeed.
    pub retry: bool,
}

impl Failure {
    pub fn new(code: Code, text: impl Into<String>) -> Self {
        Self {
            code,
            text: text.into(),
            span: None,
            details: Vec::new(),
            ended: false,
            retry: false,
        }
    }

    /// The same, and a detail more.
    pub fn with(mut self, name: &str, value: impl ToString) -> Self {
        self.details.push((name.to_string(), value.to_string()));
        self
    }

    /// The same, its transaction over.
    pub fn ended(self) -> Self {
        Self {
            ended: true,
            ..self
        }
    }

    /// The same, worth another attempt.
    pub fn retry(self) -> Self {
        Self {
            retry: true,
            ..self
        }
    }

    /// The detail named `name`.
    pub fn detail(&self, name: &str) -> Option<&str> {
        let found = self.details.iter().find(|(n, _)| n == name);
        found.map(|(_, value)| value.as_str())
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({:?})", self.text, self.code)
    }
}

impl std::error::Error for Failure {}

/// What the server sends.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    Welcome(Welcome),
    Ok,
    Began,
    Columns(Vec<Column>),
    Rows(Vec<Vec<Value>>),
    /// The statement's end, and the rows it changed.
    Done {
        changed: u64,
    },
    /// The window is full: `Fetch` gives more.
    Paused,
    /// How many bytes of an upload the server has taken.
    More {
        taken: u64,
    },
    Uploaded {
        len: u64,
    },
    Data(Vec<u8>),
    Committed {
        index: u64,
    },
    Profiles(Vec<ProfileInfo>),
    Space(Space),
    Retentions(RetentionReport),
    Error(Failure),
    /// Unasked: the server ended the transaction.
    Ended(Failure),
    /// Unasked: the server is closing the connection.
    Goodbye(Failure),
}

/// A message with the numbers of its request and its transaction.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame<M> {
    pub request: u32,
    pub transaction: u32,
    pub message: M,
}
