//! Running a script (`docs/sql-test-suite-plan.md`, sections 6 and 7): one cluster a
//! file, in the single shape (one server of each kind), made at the first test that
//! needs a partition, and a fresh `tables` partition a test, made at its first step
//! that needs one.
//!
//! A test runs its setups, each a transaction of its own committed before the test
//! begins, and then its steps in order. Its statements run in one transaction, begun
//! at the first and committed after the last; `@commit` commits it there and
//! `@rollback` drops it, and the next statement begins another from the head. At the
//! first step that fails the test stops; the file goes on with its next test. In a run
//! that blesses, a statement whose expectation failed is blessed and passes, and the
//! test goes on.
//!
//! Named transactions (section 6) are begun with `@begin <name>` from the head as it
//! is then, take the steps marked `@in <name>`, and end with `@commit <name>`, which
//! must succeed or, with `rejected`, be rejected as it says, or `@rollback <name>`.
//! Nothing runs at the same time: the calls come in the order of the script, so the
//! merge is given the same trees on every run. Before a test's first `@begin`, ids are
//! leased for every table on the head, so that an insert in a named transaction leases
//! none in a commit of its own, which would move the head between the begins and the
//! commits.

use super::format::{
    Columns, Detail, ErrorExpect, Expect, Insert, ParamValues, Rejected, Rows, Script, SpanExpect,
    Statement, Step, TableRef, Test,
};
use super::report::{self, ErrorPart, Failure, Problem};
use super::value;
use crate::engine::{self, Engine, Shape};
use crate::model::tables::{self, Db, LEASE_IDS, Rejection, Tx, View};
use crate::sql::{self, Params, ResultSet};
use crate::test_support::{
    SimCluster, SimConnector, client_cluster_shaped, client_partition, client_settings,
};

type Sim = SimConnector;

/// How a run goes: which tests, and whether it blesses.
#[derive(Debug, Clone, Default)]
pub(super) struct Options {
    /// Run only the tests whose `<folder>/<file>::<test>` holds this text.
    pub(super) filter: Option<String>,
    /// Write what a step gave in place of a `@bless` or of an expectation that failed.
    pub(super) bless: bool,
}

/// The cluster of one file, in the single shape, made when a test first needs a
/// partition.
pub(super) struct Env {
    // Dropped before the cluster.
    engine: Option<Engine<Sim>>,
    cluster: Option<SimCluster>,
    name: String,
    partitions: usize,
}

impl Env {
    /// No cluster yet; `name` names its directory.
    pub(super) fn new(name: &str) -> Self {
        Self {
            engine: None,
            cluster: None,
            name: name.replace(['/', '\\', ':'], "-"),
            partitions: 0,
        }
    }

    /// A new `tables` partition, and its name.
    fn partition(&mut self) -> (String, Db<Sim>) {
        if self.engine.is_none() {
            // The single shape: nothing a script checks depends on the copies, and
            // without them a test runs in well under half the time.
            let cluster =
                client_cluster_shaped(&format!("sqltest-{}", self.name), Shape::single(), |_| {});
            self.engine = Some(cluster.engine(client_settings()));
            self.cluster = Some(cluster);
        }
        let engine = self.engine.as_ref().expect("made above");
        self.partitions += 1;
        let name = format!("t{}", self.partitions);
        let db =
            Db::new(&client_partition(engine, &name, tables::KIND)).expect("a tables partition");
        (name, db)
    }

    /// A handle on the partition `name`, made by a test of this file.
    pub(super) fn db(&self, name: &str) -> Db<Sim> {
        let engine = self.engine.as_ref().expect("a test made a partition");
        Db::new(&engine.partition(name).expect("the partition")).expect("a tables partition")
    }

    /// Whether a cluster was made.
    pub(super) fn has_cluster(&self) -> bool {
        self.cluster.is_some()
    }
}

/// A statement's expectation rewritten with what it gave.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Blessing {
    pub(super) statement: Statement,
    pub(super) expect: Expect,
}

/// The commit of a named transaction, kept for the runner's tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct NamedCommit {
    pub(super) test: String,
    pub(super) name: String,
    /// The index of its base.
    pub(super) base: u64,
    /// The index of the head it made, `None` if it was rejected as expected.
    pub(super) head: Option<u64>,
}

/// What running a file gave.
#[derive(Debug, Default)]
pub(super) struct FileRun {
    pub(super) failures: Vec<Failure>,
    /// The names of the tests that passed.
    pub(super) passed: Vec<String>,
    /// Each test skipped, with its reason.
    pub(super) skipped: Vec<(String, String)>,
    /// Each test that made a partition, with the partition's name.
    pub(super) partitions: Vec<(String, String)>,
    pub(super) blessings: Vec<Blessing>,
    /// Each named transaction's commit that went as its step said, in order.
    pub(super) commits: Vec<NamedCommit>,
}

/// Runs the tests of `script`, the file `<folder>/<file>` that `label` names, that
/// `options`' filter selects.
pub(super) fn run_script(
    env: &mut Env,
    label: &str,
    script: &Script,
    options: &Options,
) -> FileRun {
    let mut run = FileRun::default();
    for test in &script.tests {
        if let Some(filter) = &options.filter
            && !format!("{label}::{}", test.name).contains(filter.as_str())
        {
            continue;
        }
        if let Some(reason) = &test.skip {
            run.skipped.push((test.name.clone(), reason.clone()));
            continue;
        }
        let mut test_run = TestRun {
            tx: None,
            named: Vec::new(),
            reserved: false,
            db: None,
            partition: None,
            env: &mut *env,
            options,
            blessings: Vec::new(),
            commits: Vec::new(),
        };
        let result = test_run.run(script, test);
        let partition = test_run.partition.take();
        let blessings = std::mem::take(&mut test_run.blessings);
        let commits = std::mem::take(&mut test_run.commits);
        drop(test_run);
        if let Some(partition) = partition {
            run.partitions.push((test.name.clone(), partition));
        }
        run.blessings.extend(blessings);
        run.commits
            .extend(commits.into_iter().map(|(name, base, head)| NamedCommit {
                test: test.name.clone(),
                name,
                base,
                head,
            }));
        match result {
            Ok(()) => run.passed.push(test.name.clone()),
            Err((line, step, problem)) => run.failures.push(Failure {
                file: label.to_string(),
                test: test.name.clone(),
                line,
                step,
                problem,
            }),
        }
    }
    run
}

/// A failed step: its line, what it is, and why.
type StepError = (usize, String, Problem);

/// One test as it runs.
struct TestRun<'e> {
    // The transactions are dropped before the handle.
    /// The unnamed transaction, if one is open.
    tx: Option<Tx<Sim>>,
    /// The named transactions open, in the order begun.
    named: Vec<(String, Tx<Sim>)>,
    /// Whether ids were reserved, at the test's first `@begin`.
    reserved: bool,
    db: Option<Db<Sim>>,
    partition: Option<String>,
    env: &'e mut Env,
    options: &'e Options,
    blessings: Vec<Blessing>,
    /// Each named commit that went as its step said: the name, its base, its head.
    commits: Vec<(String, u64, Option<u64>)>,
}

impl TestRun<'_> {
    fn run(&mut self, script: &Script, test: &Test) -> Result<(), StepError> {
        for name in &test.setups {
            let setup = script
                .setups
                .iter()
                .find(|s| &s.name == name)
                .expect("the parser checks a setup is defined");
            for step in &setup.steps {
                self.step(step, false).map_err(|(line, what, problem)| {
                    let problem = Problem::Setup {
                        setup: name.clone(),
                        problem: Box::new(problem),
                    };
                    (line, what, problem)
                })?;
            }
            self.commit().map_err(|problem| {
                let problem = Problem::Setup {
                    setup: name.clone(),
                    problem: Box::new(problem),
                };
                (
                    setup.line,
                    format!("the commit at the end of the setup `{name}`"),
                    problem,
                )
            })?;
        }
        for step in &test.steps {
            self.step(step, true)?;
        }
        self.commit().map_err(|problem| {
            (
                test.end_line,
                "the commit at the end of the test".to_string(),
                problem,
            )
        })
    }

    /// Runs a step; `checked` is false in a setup, where a statement must only succeed.
    fn step(&mut self, step: &Step, checked: bool) -> Result<(), StepError> {
        let line = step.line();
        match step {
            Step::Statement(statement) => self
                .statement(statement, checked)
                .map_err(|problem| (line, statement_text(statement), problem)),
            Step::Insert(insert) => self.insert(insert).map_err(|problem| {
                (
                    line,
                    format!("@insert {}", report::write_name(&insert.table)),
                    problem,
                )
            }),
            Step::Commit { name: None, .. } => self
                .commit()
                .map_err(|problem| (line, "@commit".to_string(), problem)),
            Step::Rollback { name: None, .. } => {
                self.tx = None;
                Ok(())
            }
            Step::Begin { name, .. } => self
                .begin_named(name)
                .map_err(|problem| (line, format!("@begin {name}"), problem)),
            Step::Commit {
                name: Some(name),
                rejected,
                ..
            } => self
                .commit_named(name, rejected.as_ref())
                .map_err(|problem| {
                    let mut what = format!("@commit {name}");
                    if let Some(rejected) = rejected {
                        what = format!("{what} {}", report::write_rejected(rejected));
                    }
                    (line, what, problem)
                }),
            Step::Rollback {
                name: Some(name), ..
            } => {
                self.named.retain(|(n, _)| n != name);
                Ok(())
            }
        }
    }

    /// The test's partition, made if it has none.
    fn db(&mut self) -> &Db<Sim> {
        if self.db.is_none() {
            let (name, db) = self.env.partition();
            self.partition = Some(name);
            self.db = Some(db);
        }
        self.db.as_ref().expect("made above")
    }

    /// The test's unnamed transaction, begun from the head if none is open.
    fn tx(&mut self) -> Result<&mut Tx<Sim>, Problem> {
        if self.tx.is_none() {
            let tx = self
                .db()
                .begin()
                .map_err(|err| Problem::Begin(report::db_detail(&err)))?;
            self.tx = Some(tx);
        }
        Ok(self.tx.as_mut().expect("begun above"))
    }

    /// The transaction `@in` names, or the unnamed one.
    fn tx_in(&mut self, name: Option<&str>) -> Result<&mut Tx<Sim>, Problem> {
        let Some(name) = name else {
            return self.tx();
        };
        let (_, tx) = self
            .named
            .iter_mut()
            .find(|(n, _)| n == name)
            .expect("the parser checks that `@in` names an open transaction");
        Ok(tx)
    }

    /// Commits the unnamed transaction, if one is open.
    fn commit(&mut self) -> Result<(), Problem> {
        if let Some(tx) = self.tx.take() {
            self.finish(tx, None)?;
        }
        Ok(())
    }

    /// `@begin <name>`: a transaction from the head, after ids are reserved if this is
    /// the test's first.
    fn begin_named(&mut self, name: &str) -> Result<(), Problem> {
        if !self.reserved {
            self.reserved = true;
            reserve_ids(self.db())?;
        }
        let tx = self
            .db()
            .begin()
            .map_err(|err| Problem::Begin(report::db_detail(&err)))?;
        self.named.push((name.to_string(), tx));
        Ok(())
    }

    /// `@commit <name> [rejected ...]`.
    fn commit_named(&mut self, name: &str, rejected: Option<&Rejected>) -> Result<(), Problem> {
        let i = self
            .named
            .iter()
            .position(|(n, _)| n == name)
            .expect("the parser checks that `@commit` names an open transaction");
        let (_, tx) = self.named.remove(i);
        let base = tx.base().index;
        let head = self.finish(tx, rejected)?;
        self.commits.push((name.to_string(), base, head));
        Ok(())
    }

    /// Commits `tx`, which must succeed if `expected` is `None`, and otherwise be
    /// rejected as it says: the head it made, or `None` for a rejection.
    fn finish(&self, tx: Tx<Sim>, expected: Option<&Rejected>) -> Result<Option<u64>, Problem> {
        let base = tx.base().index;
        match (expected, tx.commit()) {
            (None, Ok(head)) => Ok(Some(head.index)),
            (None, Err(err)) => Err(Problem::Commit(self.commit_failure(base, &err))),
            (Some(expected), Ok(_)) => Err(Problem::NotRejected {
                expected: report::write_rejected(expected),
            }),
            (Some(expected), Err(err)) => match self.rejected_of(base, &err) {
                Some(got) if rejection_matches(expected, &got) => Ok(None),
                _ => Err(Problem::Rejection {
                    expected: report::write_rejected(expected),
                    got: self.commit_failure(base, &err),
                }),
            },
        }
    }

    /// A failed commit as a report says it: a rejection as `@commit` writes one, or
    /// else what `@error Db` says.
    fn commit_failure(&self, base: u64, err: &engine::Error) -> String {
        match self.rejected_of(base, err) {
            Some(rejected) => report::write_rejected(&rejected),
            None => report::db_detail(err),
        }
    }

    /// The rejection `err` is, every part given, if it is one; `base` is the
    /// transaction's base, where a table's name is looked for first.
    fn rejected_of(&self, base: u64, err: &engine::Error) -> Option<Rejected> {
        let engine::Error::Rejected { reason, .. } = err else {
            return None;
        };
        Some(match Rejection::of(err) {
            Some(Rejection::Serialization { table, row }) => Rejected::Serialization {
                table: Some(self.table_ref(base, table)),
                row: Some(row),
            },
            Some(Rejection::Constraint { table, index, row }) => Rejected::Constraint {
                table: Some(self.table_ref(base, table)),
                index: Some(index),
                row: Some(row),
            },
            None => Rejected::Other(format!("{reason:?}")),
        })
    }

    /// The table `id` of a rejection: the catalog for 0, else its name in the
    /// transaction's base, else its id. A rejection names a table the transaction wrote,
    /// which is in its base (a table the head dropped still is) unless the transaction
    /// made it. The head is not searched: ids come from a sequence in each tree, so a
    /// table another commit made can hold the id of one this transaction made.
    fn table_ref(&self, base: u64, id: u32) -> TableRef {
        if id == 0 {
            return TableRef::Catalog;
        }
        let db = self.db.as_ref().expect("a transaction was begun on it");
        let named = |view: View<Sim>| -> Option<String> {
            view.tables().ok()?.into_iter().find(|name| {
                view.table(name)
                    .ok()
                    .flatten()
                    .is_some_and(|table| table.id() == id)
            })
        };
        db.view_at(base)
            .ok()
            .and_then(named)
            .map_or(TableRef::Id(id), TableRef::Name)
    }

    fn statement(&mut self, statement: &Statement, checked: bool) -> Result<(), Problem> {
        let outcome = self.outcome(statement)?;
        if !checked {
            return match outcome {
                Ok(_) => Ok(()),
                Err(err) => Err(Problem::Failed(report::render(
                    &statement.text,
                    &Expect::Error(report::error_expect(&err)),
                ))),
            };
        }
        let problem = match check(&statement.text, &statement.expect, &outcome) {
            Ok(()) => return Ok(()),
            Err(problem) => problem,
        };
        if self.options.bless && blessable(&problem) {
            self.blessings.push(Blessing {
                statement: statement.clone(),
                expect: report::expect_of(&outcome, &statement.expect),
            });
            return Ok(());
        }
        Err(problem)
    }

    /// Prepares the statement, and runs it unless it is `@parse`.
    fn outcome(&mut self, statement: &Statement) -> Result<Result<ResultSet, sql::Error>, Problem> {
        let prepared = match sql::prepare(&statement.text) {
            Ok(prepared) => prepared,
            Err(err) => return Ok(Err(err)),
        };
        if statement.parse_only {
            return Ok(Ok(ResultSet::default()));
        }
        let params = params(statement.params.as_ref());
        let tx = self.tx_in(statement.tx.as_deref())?;
        Ok(sql::execute(tx, &prepared, &params))
    }

    fn insert(&mut self, insert: &Insert) -> Result<(), Problem> {
        let tx = self.tx_in(insert.tx.as_deref())?;
        let table = tx
            .table(&insert.table)
            .map_err(|err| Problem::Insert(report::db_detail(&err)))?
            .ok_or_else(|| Problem::Insert(format!("no table {}", report::quote(&insert.table))))?;
        for row in &insert.rows {
            tx.insert(&table, row).map_err(|err| {
                Problem::Insert(format!(
                    "the row {}: {}",
                    value::write_row(row),
                    report::db_detail(&err)
                ))
            })?;
        }
        Ok(())
    }
}

/// Leases ids for every table on the head (`docs/sql-test-suite-plan.md`, section 6),
/// each in a commit of its own, so that an insert in a named transaction takes its id
/// from the handle's cache.
fn reserve_ids(db: &Db<Sim>) -> Result<(), Problem> {
    let fail = |err: engine::Error| {
        Problem::Begin(format!("reserving row ids: {}", report::db_detail(&err)))
    };
    let view = db.view().map_err(fail)?;
    for name in view.tables().map_err(fail)? {
        let table = view
            .table(&name)
            .map_err(fail)?
            .expect("a table the view lists");
        db.reserve_ids(&table, LEASE_IDS).map_err(fail)?;
    }
    Ok(())
}

/// Whether the rejection `got`, every part given, is what `expected` says: each part
/// `expected` gives is the same.
pub(super) fn rejection_matches(expected: &Rejected, got: &Rejected) -> bool {
    fn part<T: PartialEq>(expected: &Option<T>, got: &Option<T>) -> bool {
        expected.is_none() || expected == got
    }
    match (expected, got) {
        (Rejected::Any, _) => true,
        (
            Rejected::Serialization { table, row },
            Rejected::Serialization {
                table: got_table,
                row: got_row,
            },
        ) => part(table, got_table) && part(row, got_row),
        (
            Rejected::Constraint { table, index, row },
            Rejected::Constraint {
                table: got_table,
                index: got_index,
                row: got_row,
            },
        ) => part(table, got_table) && part(index, got_index) && part(row, got_row),
        (Rejected::Other(expected), Rejected::Other(got)) => expected == got,
        _ => false,
    }
}

/// The statement as the script writes it, with the directives before it.
fn statement_text(statement: &Statement) -> String {
    let indent = &statement.place.indent;
    let mut text = String::new();
    if let Some(params) = &statement.params {
        text.push_str(&format!(
            "{indent}@params {}\n",
            report::write_params(params)
        ));
    }
    if statement.parse_only {
        text.push_str(&format!("{indent}@parse\n"));
    }
    if let Some(tx) = &statement.tx {
        text.push_str(&format!("{indent}@in {tx}\n"));
    }
    format!("{text}{};", statement.text)
}

/// `@params` as `Params`.
fn params(values: Option<&ParamValues>) -> Params {
    let Some(values) = values else {
        return Params::new();
    };
    values.named.iter().fold(
        Params::positional(values.positional.clone()),
        |p, (name, value)| p.named(name.clone(), value.clone()),
    )
}

/// Whether a blessing writes the step again: a statement's expectation that failed.
fn blessable(problem: &Problem) -> bool {
    !matches!(
        problem,
        Problem::Insert(_)
            | Problem::Begin(_)
            | Problem::Commit(_)
            | Problem::NotRejected { .. }
            | Problem::Rejection { .. }
            | Problem::Setup { .. }
    )
}

/// Whether `outcome` is what `expect` says the statement `text` gives.
pub(super) fn check(
    text: &str,
    expect: &Expect,
    outcome: &Result<ResultSet, sql::Error>,
) -> Result<(), Problem> {
    let got = || report::render(text, &report::expect_of(outcome, expect));
    match (expect, outcome) {
        (Expect::Bless, _) => Err(Problem::Bless),
        (Expect::Nothing | Expect::Changed(_) | Expect::Result { .. }, Err(_)) => {
            Err(Problem::Failed(got()))
        }
        (Expect::Nothing | Expect::Changed(_), Ok(result)) if !result.columns().is_empty() => {
            Err(Problem::Unchecked(got()))
        }
        // With no `@changed`, the count is not checked.
        (Expect::Nothing, Ok(_)) => Ok(()),
        (Expect::Changed(n), Ok(result)) if result.rows_changed() == *n => Ok(()),
        (Expect::Changed(n), Ok(result)) => Err(Problem::Changed {
            expected: *n,
            got: result.rows_changed(),
        }),
        (Expect::Result { .. }, Ok(result)) if result.columns().is_empty() => {
            Err(Problem::NoColumns)
        }
        (Expect::Result { columns, rows }, Ok(result)) => {
            if let Some(columns) = columns {
                // The types are compared only if the expectation gives them.
                let given = Columns {
                    names: result.columns().to_vec(),
                    types: columns.types.as_ref().map(|_| result.types().to_vec()),
                };
                if *columns != given {
                    return Err(Problem::Columns {
                        expected: report::column_items(columns),
                        got: report::column_items(&given),
                    });
                }
            }
            check_rows(rows, result)
        }
        (Expect::Error(_), Ok(_)) => Err(Problem::Succeeded(got())),
        (Expect::Error(expected), Err(err)) => match check_error(expected, err) {
            None => Ok(()),
            Some(part) => Err(Problem::Error {
                part,
                expected: report::render(text, expect),
                got: got(),
            }),
        },
    }
}

fn check_rows(rows: &Rows, result: &ResultSet) -> Result<(), Problem> {
    match rows {
        Rows::Count(n) if *n == result.len() => Ok(()),
        Rows::Count(n) => Err(Problem::Count {
            expected: *n,
            got: result.len(),
        }),
        Rows::Rows { ordered, rows } => match value::compare_rows(rows, result.rows(), *ordered) {
            None => Ok(()),
            Some(value::Mismatch::Rows {
                missing,
                unexpected,
            }) => Err(Problem::Rows {
                missing: report::write_rows(&missing),
                unexpected: report::write_rows(&unexpected),
            }),
            Some(value::Mismatch::Order { expected, got }) => Err(Problem::Order {
                expected: report::write_rows(&expected),
                got: report::write_rows(&got),
            }),
        },
    }
}

/// The first part of `err` that is not what `expected` says, if any.
fn check_error(expected: &ErrorExpect, err: &sql::Error) -> Option<ErrorPart> {
    if report::variant_of(err) != expected.variant {
        return Some(ErrorPart::Variant);
    }
    let detail_matches = match (&expected.detail, report::detail_of(err)) {
        (None, _) => true,
        // A kind written alone checks the kind alone.
        (Some(Detail::Name(kind, None)), Detail::Name(got, _)) => *kind == got,
        (Some(Detail::Parameter(kind, None)), Detail::Parameter(got, _)) => *kind == got,
        (Some(detail), got) => *detail == got,
    };
    if !detail_matches {
        return Some(ErrorPart::Detail);
    }
    let span_matches = match expected.span {
        SpanExpect::Unchecked => true,
        SpanExpect::None => report::span_of(err).is_none(),
        SpanExpect::At(span) => report::span_of(err) == Some(span),
    };
    (!span_matches).then_some(ErrorPart::Span)
}
