//! Shared helpers: a script read, or refused, or run on a cluster of its own.

use crate::sqltest::format::{self, FormatError, Script};
use crate::sqltest::report::{Failure, Problem};
use crate::sqltest::run::{self, Env, FileRun, Options};

/// `text` read as a script.
#[track_caller]
pub(super) fn parse(text: &str) -> Script {
    format::parse(text).unwrap_or_else(|err| panic!("{err}"))
}

/// Why `text` does not read as a script.
#[track_caller]
pub(super) fn parse_err(text: &str) -> FormatError {
    match format::parse(text) {
        Ok(script) => panic!("read as a script: {script:?}"),
        Err(err) => err,
    }
}

/// Asserts that `text` is refused at `line` with a message holding `holds`.
#[track_caller]
pub(super) fn assert_refused(text: &str, line: usize, holds: &str) {
    let err = parse_err(text);
    assert_eq!(err.line, line, "{err}");
    assert!(err.message.contains(holds), "{err}");
}

/// Runs `text` in `env`, as the file `test/script`.
#[track_caller]
pub(super) fn run_in(env: &mut Env, text: &str, options: &Options) -> FileRun {
    run::run_script(env, "test/script", &parse(text), options)
}

/// Runs `text` on a cluster of its own, made if a test needs it.
#[track_caller]
pub(super) fn run(text: &str) -> FileRun {
    let mut env = Env::new("sqltest-runner");
    run_in(&mut env, text, &Options::default())
}

/// Asserts that every test of `run` passed, and that there were `n`.
#[track_caller]
pub(super) fn assert_passed(run: &FileRun, n: usize) {
    let report: Vec<String> = run.failures.iter().map(|f| f.to_string()).collect();
    assert!(run.failures.is_empty(), "{}", report.join("\n"));
    assert_eq!(run.passed.len(), n, "passed: {:?}", run.passed);
}

/// The failure of the test `test`, which must be its only one.
#[track_caller]
pub(super) fn failure<'a>(run: &'a FileRun, test: &str) -> &'a Failure {
    let found: Vec<&Failure> = run.failures.iter().filter(|f| f.test == test).collect();
    match found.as_slice() {
        [one] => one,
        _ => panic!(
            "{} failures of `{test}`; passed: {:?}; failures: {:#?}",
            found.len(),
            run.passed,
            run.failures
        ),
    }
}

/// The problem of the test `test`'s failure, and its line.
#[track_caller]
pub(super) fn problem<'a>(run: &'a FileRun, test: &str) -> (usize, &'a Problem) {
    let failure = failure(run, test);
    (failure.line, &failure.problem)
}
