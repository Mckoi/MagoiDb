//! Shared helpers: running a statement, making tables through the Rust API, the spans
//! of a statement's parts, and the errors inside a result.

use crate::model::tables::{self, Column, Db, Index, TableDef, Tx, Type, Value};
use crate::sql::{self, Error, NameError, Params, ResultSet, Span};
use crate::test_support::SimConnector;

pub(super) use crate::test_support::setup_tables;

pub(super) type Sim = SimConnector;

/// Prepares `text` and runs it in `tx` with no parameters.
pub(super) fn run(tx: &mut Tx<Sim>, text: &str) -> Result<ResultSet, Error> {
    let prepared = sql::prepare(text)?;
    sql::execute(tx, &prepared, &Params::new())
}

/// Runs the query `text` in `tx` with `params`, and gives its rows.
#[track_caller]
pub(super) fn query_with(tx: &mut Tx<Sim>, text: &str, params: &Params) -> Vec<Vec<Value>> {
    let prepared = sql::prepare(text).unwrap();
    match sql::execute(tx, &prepared, params) {
        Ok(result) => result.rows().to_vec(),
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// Runs the query `text` in `tx` with no parameters, and gives its rows.
#[track_caller]
pub(super) fn query(tx: &mut Tx<Sim>, text: &str) -> Vec<Vec<Value>> {
    query_with(tx, text, &Params::new())
}

/// Runs `text` in a transaction of its own, and commits it.
pub(super) fn run_committed(db: &Db<Sim>, text: &str) -> Result<ResultSet, Error> {
    let mut tx = db.begin()?;
    let result = run(&mut tx, text)?;
    tx.commit()?;
    Ok(result)
}

/// The span of the last `needle` in `text`.
pub(super) fn at(text: &str, needle: &str) -> Span {
    let start = text.rfind(needle).expect("the needle is in the text");
    Span::new(start, start + needle.len())
}

/// The span of the first `needle` in `text`.
pub(super) fn first(text: &str, needle: &str) -> Span {
    let start = text.find(needle).expect("the needle is in the text");
    Span::new(start, start + needle.len())
}

/// Asserts that `result` is a [`Error::Name`] of `kind`, for `name` as written at
/// `span`.
#[track_caller]
pub(super) fn assert_name<T: std::fmt::Debug>(
    result: Result<T, Error>,
    kind: NameError,
    name: &str,
    span: Span,
) {
    match result.unwrap_err() {
        Error::Name {
            kind: k,
            name: n,
            span: s,
        } => assert_eq!((k, n.as_str(), s), (kind, name, span)),
        err => panic!("not a name error: {err:?}"),
    }
}

/// The text of `plan` (`docs/sql-explain-plan.md`, section 11), checked as each oracle
/// checks every plan it makes: it is not empty, no line holds a line break, and the
/// indexes its `index` lines name are the indexes its `Debug` form names.
#[track_caller]
pub(super) fn check_text(plan: &crate::sql::Plan) -> String {
    let lines = crate::sql::explain::lines(&plan.0);
    assert!(!lines.is_empty(), "{plan:?}");
    for line in &lines {
        assert!(!line.contains(['\n', '\r']), "{line:?}");
        assert!(!line.trim().is_empty(), "an empty line: {plan:?}");
    }
    let mut written = std::collections::BTreeSet::new();
    for line in &lines {
        let line = line.trim_start();
        let name = if let Some(rest) = line.strip_prefix("index ") {
            &rest[..rest.find([':', ',']).expect("an index line has a colon")]
        } else if let Some(rest) = line.strip_prefix("drop index ") {
            &rest[..rest.find(" on ").expect("a drop index line has its table")]
        } else {
            continue;
        };
        let name = match name.strip_prefix('"').and_then(|n| n.strip_suffix('"')) {
            Some(quoted) => quoted.replace("\"\"", "\""),
            None => name.to_string(),
        };
        written.insert(name);
    }
    let debug = format!("{plan:?}");
    let mut named = std::collections::BTreeSet::new();
    let mut rest = debug.as_str();
    while let Some(i) = rest.find("index: \"") {
        let start = i + "index: \"".len();
        let end = start + rest[start..].find('"').expect("a name ends");
        named.insert(rest[start..end].to_string());
        rest = &rest[end..];
    }
    assert_eq!(written, named, "{}\n{debug}", lines.join("\n"));
    lines.join("\n")
}

/// Asserts that `result` is [`Error::Unsupported`] for `what`, at `span`.
#[track_caller]
pub(super) fn assert_unsupported<T: std::fmt::Debug>(
    result: Result<T, Error>,
    what: &str,
    span: Option<Span>,
) {
    match result.unwrap_err() {
        Error::Unsupported { what: w, span: s } => assert_eq!((w, s), (what, span)),
        err => panic!("not unsupported: {err:?}"),
    }
}

/// Asserts that `result` is [`Error::Invalid`] for `what`, at `span`.
#[track_caller]
pub(super) fn assert_invalid<T: std::fmt::Debug>(result: Result<T, Error>, what: &str, span: Span) {
    match result.unwrap_err() {
        Error::Invalid { what: w, span: s } => assert_eq!((w, s), (what, span)),
        err => panic!("not invalid: {err:?}"),
    }
}

/// The model's error inside `result`'s [`Error::Db`].
#[track_caller]
pub(super) fn model_err<T: std::fmt::Debug>(result: Result<T, Error>) -> tables::Error {
    match result.unwrap_err() {
        Error::Db(crate::magoi::Error::Model(inner)) => *inner.downcast::<tables::Error>().unwrap(),
        err => panic!("not the model's error: {err:?}"),
    }
}

/// Makes, through the Rust API and in one commit, a table of each name, each with one
/// INTEGER column `a` and no index.
pub(super) fn make_tables(db: &Db<Sim>, names: &[&str]) {
    let columns = [Column::new("a", Type::Integer)];
    let mut tx = db.begin().unwrap();
    for name in names {
        tx.create_table(&TableDef {
            name,
            columns: &columns,
            indexes: &[] as &[Index],
        })
        .unwrap();
    }
    tx.commit().unwrap();
}

/// Every table's name, read in a new transaction.
pub(super) fn table_names(db: &Db<Sim>) -> Vec<String> {
    db.begin().unwrap().tables().unwrap()
}

/// The plan of `text` in `tx`, a join planned by `choices`.
#[track_caller]
pub(super) fn plan_with(
    tx: &Tx<Sim>,
    text: &str,
    choices: &crate::sql::plan::Choices,
) -> crate::sql::Plan {
    let prepared = sql::prepare(text).unwrap();
    match sql::create_plan_with(tx, &prepared, &Params::new(), choices) {
        Ok(plan) => plan,
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// What `text` gives in `tx`, a join planned by `choices` and run with `factor` and
/// `budget`: its rows, or its error.
#[track_caller]
pub(super) fn rows_with(
    tx: &mut Tx<Sim>,
    text: &str,
    choices: &crate::sql::plan::Choices,
    factor: u64,
    budget: u64,
) -> Result<Vec<Vec<Value>>, Error> {
    let plan = plan_with(tx, text, choices);
    crate::sql::exec::run_held(tx, plan, factor, budget).map(|r| r.rows().to_vec())
}
