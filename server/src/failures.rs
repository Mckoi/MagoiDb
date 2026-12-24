//! The errors of the layers below as a client is given them.

use magoidb::engine::{self, BTreeError, CommitRejection, Connector, PartitionError, StopReason};
use magoidb::model::tables::{self, Db, Rejection, Type, worth_another_attempt};
use magoidb::sql::{self, NameError, ParameterError, Span};

use crate::protocol::{Code, Failure};

/// Why a statement was stopped.
pub(crate) fn stopped(why: StopReason) -> Failure {
    let (code, text) = match why {
        StopReason::Cancelled => (Code::Cancelled, "the statement was cancelled"),
        StopReason::TimedOut => (Code::TimedOut, "the statement ran out of time"),
        StopReason::Closing => (Code::Closing, "the server is stopping"),
        StopReason::Memory => (Code::TooMuchMemory, "the statement took too much memory"),
        StopReason::ResultTooLong => (
            Code::ResultTooLong,
            "the result is longer than the transaction may hold",
        ),
    };
    Failure::new(code, text)
}

/// Why a statement failed.
pub(crate) fn statement(err: &sql::Error) -> Failure {
    let at = |code, span: Option<Span>| {
        let mut failure = Failure::new(code, err.to_string());
        failure.span = span.map(|span| (clamp(span.start), clamp(span.end)));
        failure
    };
    match err {
        sql::Error::Parse(parse) => at(Code::Parse, Some(parse.span)),
        sql::Error::Unsupported { span, .. } => at(Code::Unsupported, *span),
        sql::Error::Name { kind, name, span } => {
            at(name_code(*kind), Some(*span)).with(name_kind(*kind), name)
        }
        sql::Error::Invalid { span, .. } => at(Code::Invalid, Some(*span)),
        sql::Error::Type { found, span, .. } => {
            let found: Vec<&str> = found.iter().map(|ty| type_name(*ty)).collect();
            at(Code::Type, Some(*span)).with("found", found.join(", "))
        }
        sql::Error::Evaluation { span, .. } => at(Code::Evaluation, Some(*span)),
        sql::Error::Parameter { kind, name, span } => {
            let code = match kind {
                ParameterError::NoValue => Code::NoValue,
                ParameterError::Unused => Code::UnusedValue,
            };
            at(code, *span).with("name", name)
        }
        sql::Error::Db(err) => below(err),
        sql::Error::Stopped(why) => stopped(*why),
    }
}

fn clamp(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn name_code(kind: NameError) -> Code {
    match kind {
        NameError::NoTable => Code::NoTable,
        NameError::TableExists => Code::TableExists,
        NameError::NoIndex => Code::NoIndex,
        NameError::IndexExists => Code::IndexExists,
        NameError::NoColumn => Code::NoColumn,
        NameError::DuplicateColumn => Code::DuplicateColumn,
        NameError::NoCollation => Code::NoCollation,
        NameError::NoSchema => Code::NoSchema,
        NameError::NoFunction => Code::NoFunction,
        NameError::Ambiguous => Code::Ambiguous,
    }
}

/// The detail a name is given as.
fn name_kind(kind: NameError) -> &'static str {
    match kind {
        NameError::NoTable | NameError::TableExists => "table",
        NameError::NoIndex | NameError::IndexExists => "index",
        NameError::NoColumn | NameError::DuplicateColumn => "column",
        NameError::NoCollation
        | NameError::NoSchema
        | NameError::NoFunction
        | NameError::Ambiguous => "name",
    }
}

fn type_name(ty: Option<Type>) -> &'static str {
    match ty {
        None => "NULL",
        Some(Type::Integer) => "INTEGER",
        Some(Type::Real) => "REAL",
        Some(Type::Text) => "TEXT",
        Some(Type::Blob) => "BLOB",
        Some(Type::Boolean) => "BOOLEAN",
    }
}

/// An error of `tables` or of what is below it, met by anything but a commit.
pub(crate) fn below(err: &engine::Error) -> Failure {
    match (tables::Error::of(err), err) {
        (Some(err), _) => of_tables(err),
        (None, engine::Error::Partition(PartitionError::Reclaimed)) => reclaimed(),
        (None, engine::Error::Partition(PartitionError::WindowTooShort(_))) => {
            Failure::new(Code::WindowTooShort, err.to_string())
        }
        (None, engine::Error::Partition(PartitionError::SnapshotsTooClose(_))) => {
            Failure::new(Code::SnapshotsTooClose, err.to_string())
        }
        // A block, or the partition, could not be reached.
        (None, engine::Error::Tree(BTreeError::Store(_)) | engine::Error::Partition(_)) => {
            unavailable(err)
        }
        (None, engine::Error::UploadExpired) => Failure::new(Code::UploadExpired, err.to_string()),
        _ => internal(err),
    }
}

pub(crate) fn internal(err: &dyn std::fmt::Display) -> Failure {
    Failure::new(Code::Internal, err.to_string())
}

/// The transaction is so old that what it reads is gone. A new one begins on a newer version.
fn reclaimed() -> Failure {
    let text = "the transaction reads a version of the database that is not kept any more";
    Failure::new(Code::Reclaimed, text).retry()
}

fn unavailable(err: &engine::Error) -> Failure {
    Failure::new(Code::Unavailable, err.to_string()).retry()
}

/// A refusal of `tables` that the planner does not make first.
fn of_tables(err: &tables::Error) -> Failure {
    use tables::Error;
    let of = |code| Failure::new(code, err.to_string());
    match err {
        Error::NotNull(column) => of(Code::NotNull).with("column", column),
        Error::Duplicate { index, .. } => of(Code::Duplicate).with("index", index),
        Error::DuplicateRows { index, .. } => of(Code::DuplicateRows).with("index", index),
        Error::RowTooLong { .. } => of(Code::RowTooLong),
        Error::ValueTooLong { .. } => of(Code::ResultTooLong),
        Error::TooLongToIndex { .. } => of(Code::ValueTooLong),
        Error::NotStorable { column, .. } => of(Code::BadUpload).with("column", column),
        Error::NoReference => of(Code::NoSuch),
        Error::BuildWithRows(table) => of(Code::BuildWithRows).with("table", table),
        Error::LastVersion(_) => of(Code::LastVersion),
        Error::LeaseInDoubt => of(Code::LeaseInDoubt),
        Error::BadDefinition(_) => of(Code::BadDefinition),
        Error::NoTable(table) => of(Code::NoTable).with("table", table),
        Error::TableExists(table) => of(Code::TableExists).with("table", table),
        Error::NoIndex(index) => of(Code::NoIndex).with("index", index),
        Error::IndexExists(index) => of(Code::IndexExists).with("index", index),
        Error::NoColumn(column) => of(Code::NoColumn).with("column", column),
        Error::DuplicateColumn(column) => of(Code::DuplicateColumn).with("column", column),
        Error::NoCollation(name) => of(Code::NoCollation).with("name", name),
        _ => internal(err),
    }
}

/// Why no transaction could be begun on the database `name`, or made.
pub(crate) fn database(err: &engine::Error, name: &str) -> Failure {
    let no_database =
        || Failure::new(Code::NoDatabase, format!("no database {name:?}")).with("name", name);
    match (tables::Error::of(err), err) {
        (Some(tables::Error::WrongType(_)), _) => no_database(),
        (_, engine::Error::Partition(PartitionError::NotFound | PartitionError::InvalidName)) => {
            no_database()
        }
        (_, engine::Error::Partition(PartitionError::Exists)) => {
            let text = format!("{name:?} is taken by something that is no database");
            Failure::new(Code::DatabaseExists, text).with("name", name)
        }
        _ => below(err),
    }
}

/// Why the sweeper gave no answer. It gives none while it is stopping.
pub(crate) fn sweeper(err: &engine::Error) -> Failure {
    match err {
        engine::Error::Io(_) => Failure::new(Code::Unavailable, err.to_string()),
        _ => below(err),
    }
}

/// What the rejection of a commit names, found on the head: a table dropped meanwhile goes
/// unnamed, and so does one that cannot be read.
pub(crate) struct Named {
    pub(crate) table: Option<String>,
    pub(crate) index: Option<String>,
}

impl Named {
    pub(crate) const NOTHING: Named = Named {
        table: None,
        index: None,
    };

    /// The names of `err`, the error of a commit to `db`.
    pub(crate) fn of<C: Connector>(db: &Db<C>, err: &engine::Error) -> Self {
        let (id, index) = match Rejection::of(err) {
            Some(Rejection::Serialization { table, .. }) => (table, None),
            Some(Rejection::Constraint { table, index, .. }) => (table, Some(index)),
            None => return Self::NOTHING,
        };
        let found = || {
            let view = db.view().ok()?;
            let mut names = view.tables().ok()?.into_iter();
            names.find_map(|name| view.table(&name).ok()?.filter(|table| table.id() == id))
        };
        match found() {
            None => Self::NOTHING,
            Some(table) => Self {
                index: index
                    .and_then(|index| table.index_by_id(index))
                    .map(|index| index.name().to_string()),
                table: Some(table.name().to_string()),
            },
        }
    }
}

/// Why a commit failed: every one ends its transaction (`docs/sql-server-plan.md`, section 6).
pub(crate) fn commit(err: &engine::Error, named: &Named) -> Failure {
    let name = |mut failure: Failure| {
        for (detail, name) in [("table", &named.table), ("index", &named.index)] {
            if let Some(name) = name {
                failure = failure.with(detail, name);
            }
        }
        failure
    };
    let failure = match err {
        engine::Error::Rejected {
            reason: CommitRejection::Expired,
            ..
        } => {
            let text = "the transaction, or an upload it stored, wrote its data too long ago";
            Failure::new(Code::Expired, text).retry()
        }
        engine::Error::Rejected { reason, .. } => match Rejection::of(err) {
            Some(Rejection::Constraint { .. }) => name(Failure::new(
                Code::UniqueViolation,
                "another commit took a unique key this one wrote",
            )),
            _ if worth_another_attempt(reason) => {
                let text = "another commit changed what this one relied on";
                name(Failure::new(Code::Conflict, text)).retry()
            }
            _ => Failure::new(Code::CommitRefused, err.to_string()),
        },
        engine::Error::InDoubt(_) => {
            let text = "the commit may have been made: `Resume` asks again";
            Failure::new(Code::InDoubt, text)
        }
        engine::Error::Partition(PartitionError::Reclaimed) => reclaimed(),
        engine::Error::Partition(_) => unavailable(err),
        _ => Failure::new(Code::CommitFailed, err.to_string()),
    };
    failure.ended()
}
