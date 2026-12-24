//! The SQL test suite (`docs/sql-test-suite-plan.md`): script files under
//! `sqltests/<folder>/<name>.sqltest`, read and run through `magoidb::sql` on the simulated
//! cluster, one test function a folder.
//!
//! Each file holds named `setup` blocks and named `test` blocks (`format`). Each test
//! starts from a fresh `tables` partition, on one cluster a file, applies the setups
//! it names, and runs its steps: a statement and what it must give, rows or an error
//! (`run`). Values are written as the dialect writes literals, with their types
//! (`value`). Named transactions (`@begin`, `@in`, `@commit`, `@rollback`) put two
//! clients on one head, their commits made in the order the script gives.
//!
//! ```powershell
//! cargo test -p magoidb sqltest
//! ```
//!
//! Two environment variables: `SQLTEST=<text>` runs only the tests whose
//! `<folder>/<file>::<test>` holds the text, and `SQLTEST_BLESS=1` writes what a step
//! gave in place of a `@bless` or of an expectation that failed (`bless`), to be read
//! in the diff before it is kept.
//!
//! A folder of `sqltests/` must be listed in [`folders!`]'s invocation below, a line
//! each: [`every_folder_is_listed`] fails otherwise.

mod bless;
mod format;
mod report;
mod run;
mod value;

mod tests;

use std::path::{Path, PathBuf};

use run::{Env, Options};

/// The folders of `sqltests/`, and a test function for each.
macro_rules! folders {
    ($($folder:ident),* $(,)?) => {
        /// The folders of `sqltests/`, in the order listed.
        const FOLDERS: &[&str] = &[$(stringify!($folder)),*];
        $(
            #[test]
            fn $folder() {
                run_folder(stringify!($folder));
            }
        )*
    };
}

folders!(
    arithmetic,
    cast,
    compare,
    explain,
    grammar,
    index,
    joins,
    logic,
    params,
    refused,
    schema,
    select,
    subqueries,
    system,
    transactions,
    writes,
);

/// `sqltests/`, at the root of the crate.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("sqltests")
}

/// The run the environment asks for.
fn options() -> Options {
    let filter = std::env::var("SQLTEST").ok().filter(|f| !f.is_empty());
    let bless = std::env::var("SQLTEST_BLESS").is_ok_and(|b| b == "1");
    Options { filter, bless }
}

/// The script files of `dir`, by name.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("read {}: {err}", dir.display()))
        .map(|entry| entry.expect("a directory entry").path())
        .filter(|path| path.extension().is_some_and(|e| e == "sqltest"))
        .collect();
    files.sort();
    files
}

/// `<folder>/<name>` for a file of `sqltests/<folder>/`.
fn label(folder: &str, path: &Path) -> String {
    let stem = path.file_stem().expect("a file name").to_string_lossy();
    format!("{folder}/{stem}")
}

/// Runs every file of a folder, and fails with the report if a test failed.
fn run_folder(folder: &str) {
    let options = options();
    let mut report = String::new();
    let mut failures = 0;
    let mut passed = 0;
    let mut skipped = Vec::new();
    for path in files(&root().join(folder)) {
        let label = label(folder, &path);
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
        let script = match format::parse(&source) {
            Ok(script) => script,
            Err(err) => {
                failures += 1;
                report.push_str(&format!(
                    "sqltests/{label}.sqltest:{}: {}\n\n",
                    err.line, err.message
                ));
                continue;
            }
        };
        let mut env = Env::new(&label);
        let run = run::run_script(&mut env, &label, &script, &options);
        drop(env);
        if options.bless && !run.blessings.is_empty() {
            match bless::bless(&source, &script, &run.blessings) {
                Ok(blessed) => {
                    std::fs::write(&path, blessed)
                        .unwrap_or_else(|err| panic!("write {}: {err}", path.display()));
                    eprintln!(
                        "blessed {} step(s) of sqltests/{label}.sqltest: read the diff",
                        run.blessings.len()
                    );
                }
                Err(why) => {
                    failures += 1;
                    report.push_str(&format!(
                        "sqltests/{label}.sqltest: not blessed, nothing written: {why}\n\n"
                    ));
                }
            }
        }
        passed += run.passed.len();
        failures += run.failures.len();
        for failure in &run.failures {
            report.push_str(&format!("{failure}\n"));
        }
        skipped.extend(
            run.skipped
                .into_iter()
                .map(|(test, why)| format!("{label}::{test}: {why}")),
        );
    }
    for skip in &skipped {
        eprintln!("skipped {skip}");
    }
    eprintln!(
        "sqltests/{folder}: {passed} passed, {failures} failed, {} skipped",
        skipped.len()
    );
    if failures > 0 {
        panic!("\n{report}{failures} failure(s) in sqltests/{folder}");
    }
}

/// Reads every file of every folder listed, runs nothing, and counts the tests the
/// filter selects: an error for a file that does not read, or for a filter that
/// selects no test of any file.
fn check_files(root: &Path, folders: &[&str], filter: Option<&str>) -> Result<usize, String> {
    let mut errors = Vec::new();
    let mut selected = 0;
    for folder in folders {
        for path in files(&root.join(folder)) {
            let label = label(folder, &path);
            let source = std::fs::read_to_string(&path)
                .map_err(|err| format!("sqltests/{label}.sqltest: {err}"))?;
            match format::parse(&source) {
                Ok(script) => {
                    selected += script
                        .tests
                        .iter()
                        .filter(|t| {
                            filter.is_none_or(|f| format!("{label}::{}", t.name).contains(f))
                        })
                        .count();
                }
                Err(err) => errors.push(format!(
                    "sqltests/{label}.sqltest:{}: {}",
                    err.line, err.message
                )),
            }
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    if let Some(filter) = filter
        && selected == 0
    {
        return Err(format!("SQLTEST={filter} matches no test of any file"));
    }
    Ok(selected)
}

/// Every file of `sqltests/` reads as a script, and the filter, if given, selects a
/// test. Nothing in a run that blesses, whose folders are rewriting files beside it.
#[test]
fn every_file_parses() {
    let options = options();
    if options.bless {
        return;
    }
    if let Err(err) = check_files(&root(), FOLDERS, options.filter.as_deref()) {
        panic!("{err}");
    }
}

/// Every folder of `sqltests/` is listed, and every folder listed is there.
#[test]
fn every_folder_is_listed() {
    if let Err(err) = check_layout(&root(), FOLDERS) {
        panic!("{err}");
    }
}

/// `root` holds the folders listed (and optionally `README.md`) and nothing else. Each
/// folder holds script files and nothing else: a file the runner would never read is an error.
fn check_layout(root: &Path, folders: &[&str]) -> Result<(), String> {
    let entries = |dir: &Path| -> Result<Vec<PathBuf>, String> {
        let mut paths = std::fs::read_dir(dir)
            .map_err(|err| format!("{}: {err}", dir.display()))?
            .map(|entry| entry.map(|e| e.path()).map_err(|err| err.to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        paths.sort();
        Ok(paths)
    };
    let name = |path: &Path| {
        path.file_name()
            .map_or(String::new(), |n| n.to_string_lossy().into_owned())
    };
    let mut on_disk = Vec::new();
    let mut errors = Vec::new();
    for path in entries(root)? {
        if path.is_dir() {
            on_disk.push(name(&path));
        } else if name(&path) != "README.md" {
            errors.push(format!(
                "sqltests/{}: a file outside a folder, never run",
                name(&path)
            ));
        }
    }
    on_disk.sort();
    let mut listed: Vec<String> = folders.iter().map(|f| f.to_string()).collect();
    listed.sort();
    if on_disk != listed {
        errors.push(format!(
            "the folders of sqltests/ are {on_disk:?}, and src/sqltest.rs lists {listed:?}"
        ));
    }
    for folder in &on_disk {
        for path in entries(&root.join(folder))? {
            if path.is_dir() || path.extension().is_none_or(|e| e != "sqltest") {
                errors.push(format!(
                    "sqltests/{folder}/{}: not a `.sqltest` file, never run",
                    name(&path)
                ));
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}
