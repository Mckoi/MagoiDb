//! The error codes. `docs/client-implementors/sql-protocol.md` says what each means to a client.

macro_rules! codes {
    ($($(#[$doc:meta])* $name:ident = $code:literal,)*) => {
        /// What went wrong, for a program.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[repr(u16)]
        pub enum Code {
            $($(#[$doc])* $name = $code,)*
        }

        impl Code {
            pub const ALL: &[Code] = &[$(Code::$name,)*];
        }
    };
}

codes! {
    // 1xx: the connection.
    /// A frame that is not one. The connection is closed, as it is for the next three.
    Malformed = 100,
    /// Another version than the server's.
    Version = 101,
    /// A message out of its place, such as one before login.
    Unexpected = 102,
    /// A request's number that is 0 or still waiting, or a transaction's that does not rise.
    Number = 103,
    /// No transaction of this number is open.
    NoTransaction = 104,
    /// No result, upload, reference or commit in doubt of this number.
    NoSuch = 105,

    // 2xx: access.
    LoginFailed = 200,
    NotAllowed = 201,
    NoDatabase = 202,
    /// `CreateDatabase`: a partition of this name exists that is no database.
    DatabaseExists = 203,
    NoProfile = 204,
    /// A name or a password that cannot be one.
    BadName = 205,
    /// A change that would leave no enabled administrator. Nothing was changed.
    LastAdministrator = 206,
    /// `Retention`: old versions kept for less time than a transaction may take. Nothing was
    /// changed.
    WindowTooShort = 207,
    /// `Retention`: snapshots closer together than the server allows. Nothing was changed.
    SnapshotsTooClose = 208,

    // 3xx: the statement.
    Parse = 300,
    Unsupported = 301,
    Invalid = 302,
    Type = 303,
    Evaluation = 304,
    NoTable = 310,
    TableExists = 311,
    NoIndex = 312,
    IndexExists = 313,
    NoColumn = 314,
    DuplicateColumn = 315,
    NoCollation = 316,
    NoSchema = 317,
    NoFunction = 318,
    Ambiguous = 319,
    NoValue = 320,
    UnusedValue = 321,
    /// A NULL in a column that takes none.
    NotNull = 330,
    /// A unique key another row holds.
    Duplicate = 331,
    /// A unique key two rows of the statement would hold.
    DuplicateRows = 332,
    RowTooLong = 333,
    /// Rows written of a table the transaction built an index on.
    BuildWithRows = 334,
    /// A row at its last version.
    LastVersion = 335,
    /// Row ids could not be had: the statement can be sent again.
    LeaseInDoubt = 336,
    /// A table or an index that cannot be defined so.
    BadDefinition = 337,
    /// An upload where one cannot be stored.
    BadUpload = 338,
    /// A value too long for an index.
    ValueTooLong = 339,
    /// An upload too old to be stored. Its bytes have to be uploaded again.
    UploadExpired = 340,
    /// The transaction's version of the database is not kept any more.
    Reclaimed = 341,

    // 4xx: the commit.
    Conflict = 400,
    UniqueViolation = 401,
    CommitRefused = 402,
    /// The commit may have been made: `Resume` asks again.
    InDoubt = 403,
    /// Nothing was committed, and the same again would fail so.
    CommitFailed = 404,
    /// A `Commit` only if no statement failed: one did, and all was rolled back.
    StatementFailed = 405,
    /// The transaction, or an upload it stored, wrote its data too long ago.
    Expired = 406,

    // 5xx: limits.
    Cancelled = 500,
    TimedOut = 501,
    TooMuchMemory = 502,
    ResultTooLong = 503,
    Closing = 504,
    TooManyTransactions = 505,
    TooManyRequests = 506,
    TooManyConnections = 507,
    /// Nothing was asked for, for too long.
    Idle = 508,
    TooManyUploads = 509,
    UploadTooLong = 510,
    /// An upload's bytes sent past what `More` allows.
    TooFarAhead = 511,

    // 6xx: the server.
    /// The system did not answer.
    Unavailable = 600,
    Internal = 601,
}

impl Code {
    pub fn from_u16(code: u16) -> Option<Self> {
        Self::ALL.iter().copied().find(|c| *c as u16 == code)
    }
}
