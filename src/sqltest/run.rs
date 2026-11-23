//! Running a script (`docs/sql-test-suite-plan.md`, sections 6 and 7): one cluster a
//! file, made at the first test that needs a partition, and a fresh `tables`
//! partition a test, made at its first step that needs one.
//!
//! A test runs its setups, each a transaction of its own committed before the test
//! begins, and then its steps in order. Its statements run in one transaction, begun
//! at the first and committed after the last; `@commit` commits it there and
//! `@rollback` drops it, and the next statement begins another from the head. At the
//! first step that fails the test stops; the file goes on with its next test. In a run
//! that blesses, a statement whose expectation failed is blessed and passes, and the
//! test goes on.

use super::format::{
    Columns, Detail, ErrorExpect, Expect, Insert, ParamValues, Rows, Script, SpanExpect, Statement,
    Step, Test,
};
use super::report::{self, ErrorPart, Failure, Problem};
use super::value;
use crate::magoi::Magoi;
use crate::model::tables::{self, Db, Tx};
use crate::sql::{self, Params, ResultSet};
use crate::test_support::{
    SimCluster, SimConnector, client_cluster, client_partition, client_settings,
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

/// The cluster of one file, made when a test first needs a partition.
pub(super) struct Env {
    // Dropped before the cluster.
    magoi: Option<Magoi<Sim>>,
    cluster: Option<SimCluster>,
    name: String,
    partitions: usize,
}

impl Env {
    /// No cluster yet; `name` names its directory.
    pub(super) fn new(name: &str) -> Self {
        Self {
            magoi: None,
            cluster: None,
            name: name.replace(['/', '\\', ':'], "-"),
            partitions: 0,
        }
    }

    /// A new `tables` partition, and its name.
    fn partition(&mut self) -> (String, Db<Sim>) {
        if self.magoi.is_none() {
            let cluster = client_cluster(&format!("sqltest-{}", self.name));
            self.magoi = Some(cluster.magoi(client_settings()));
            self.cluster = Some(cluster);
        }
        let magoi = self.magoi.as_ref().expect("made above");
        self.partitions += 1;
        let name = format!("t{}", self.partitions);
        let db =
            Db::new(&client_partition(magoi, &name, tables::KIND)).expect("a tables partition");
        (name, db)
    }

    /// A handle on the partition `name`, made by a test of this file.
    pub(super) fn db(&self, name: &str) -> Db<Sim> {
        let magoi = self.magoi.as_ref().expect("a test made a partition");
        Db::new(&magoi.partition(name).expect("the partition")).expect("a tables partition")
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
            db: None,
            partition: None,
            env: &mut *env,
            options,
            blessings: Vec::new(),
        };
        let result = test_run.run(script, test);
        let partition = test_run.partition.take();
        let blessings = std::mem::take(&mut test_run.blessings);
        drop(test_run);
        if let Some(partition) = partition {
            run.partitions.push((test.name.clone(), partition));
        }
        run.blessings.extend(blessings);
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
    // Dropped before the handle.
    tx: Option<Tx<Sim>>,
    db: Option<Db<Sim>>,
    partition: Option<String>,
    env: &'e mut Env,
    options: &'e Options,
    blessings: Vec<Blessing>,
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
            Step::Begin { .. } | Step::Commit { .. } | Step::Rollback { .. } => Err((
                line,
                "a step of a named transaction".to_string(),
                Problem::NotBuilt(NAMED),
            )),
        }
    }

    /// The test's transaction, begun from the head if none is open, on the test's
    /// partition, made if it has none.
    fn tx(&mut self) -> Result<&mut Tx<Sim>, Problem> {
        if self.tx.is_none() {
            if self.db.is_none() {
                let (name, db) = self.env.partition();
                self.partition = Some(name);
                self.db = Some(db);
            }
            let db = self.db.as_ref().expect("made above");
            let tx = db
                .begin()
                .map_err(|err| Problem::Begin(report::db_detail(&err)))?;
            self.tx = Some(tx);
        }
        Ok(self.tx.as_mut().expect("begun above"))
    }

    /// Commits the transaction, if one is open.
    fn commit(&mut self) -> Result<(), Problem> {
        if let Some(tx) = self.tx.take() {
            tx.commit()
                .map_err(|err| Problem::Commit(report::db_detail(&err)))?;
        }
        Ok(())
    }

    fn statement(&mut self, statement: &Statement, checked: bool) -> Result<(), Problem> {
        if statement.tx.is_some() {
            return Err(Problem::NotBuilt(NAMED));
        }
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
        let tx = self.tx()?;
        Ok(sql::execute(tx, &prepared, &params))
    }

    fn insert(&mut self, insert: &Insert) -> Result<(), Problem> {
        if insert.tx.is_some() {
            return Err(Problem::NotBuilt(NAMED));
        }
        let tx = self.tx()?;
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

/// What named transactions are, until they are built.
const NAMED: &str = "named transactions (`@begin`, `@in`, `@commit <name>`, `@rollback <name>`), \
                     the plan's step 5";

/// The statement as a script writes it.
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
        Problem::NotBuilt(_)
            | Problem::Insert(_)
            | Problem::Begin(_)
            | Problem::Commit(_)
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
        (Expect::Nothing | Expect::Result { .. }, Err(_)) => Err(Problem::Failed(got())),
        (Expect::Nothing, Ok(result)) if result.columns().is_empty() => Ok(()),
        (Expect::Nothing, Ok(_)) => Err(Problem::Unchecked(got())),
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
