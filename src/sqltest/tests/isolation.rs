//! Each test from an empty database (section 7): a table made by one test is not there
//! in the next; a setup applied by two tests; a partition a test; and the check of the
//! files with a filter that selects no test.

use super::support::{assert_passed, run};
use crate::sqltest::{check_files, check_layout};
use crate::test_support::TempDir;

const ISOLATION: &str = r#"
setup s {
    CREATE TABLE t (a INTEGER);
}

test makes-a-table {
    CREATE TABLE u (a INTEGER);
    @commit
    SELECT * FROM system.tables;
    @count 6
}

test sees-no-table {
    SELECT * FROM system.tables;
    @count 5
    CREATE TABLE u (a INTEGER);
}

@setup s
test with-the-setup {
    CREATE TABLE v (a INTEGER);
    SELECT * FROM system.tables;
    @rows {
        '', 't'
        '', 'v'
        'system', 'columns'
        'system', 'index_columns'
        'system', 'indexes'
        'system', 'statistics'
        'system', 'tables'
    }
}

@setup s
test with-the-setup-again {
    SELECT * FROM system.tables;
    @rows {
        '', 't'
        'system', 'columns'
        'system', 'index_columns'
        'system', 'indexes'
        'system', 'statistics'
        'system', 'tables'
    }
}
"#;

#[test]
fn every_test_starts_from_an_empty_database() {
    let run = run(ISOLATION);
    assert_passed(&run, 4);
    let mut partitions: Vec<&str> = run.partitions.iter().map(|(_, p)| p.as_str()).collect();
    assert_eq!(partitions.len(), 4);
    partitions.dedup();
    assert_eq!(partitions.len(), 4, "a partition a test: {partitions:?}");
}

/// The check that reads every file: a file that does not read, and a filter that
/// selects no test of any file, each fail it.
#[test]
fn the_check_of_the_files() {
    let dir = TempDir::new("sqltest-check");
    std::fs::create_dir_all(dir.path().join("a")).unwrap();
    std::fs::create_dir_all(dir.path().join("b")).unwrap();
    std::fs::write(
        dir.path().join("a/one.sqltest"),
        "test x {\n}\ntest y {\n}\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("b/two.sqltest"), "test z {\n}\n").unwrap();
    std::fs::write(dir.path().join("b/notes.txt"), "not a script").unwrap();
    let folders = ["a", "b"];
    assert_eq!(check_files(dir.path(), &folders, None), Ok(3));
    assert_eq!(check_files(dir.path(), &folders, Some("a/one::")), Ok(2));
    assert_eq!(check_files(dir.path(), &folders, Some("::z")), Ok(1));
    let none = check_files(dir.path(), &folders, Some("nothing"));
    assert_eq!(
        none,
        Err("SQLTEST=nothing matches no test of any file".to_string())
    );

    std::fs::write(dir.path().join("b/three.sqltest"), "test w {\n").unwrap();
    let err = check_files(dir.path(), &folders, None).unwrap_err();
    assert_eq!(
        err,
        "sqltests/b/three.sqltest:1: a block not closed with `}`"
    );
}

/// The check of the layout: a folder not listed, a file outside a folder (other than
/// `README.md`), a folder in a folder and a file that is not a script each fail it.
#[test]
fn the_check_of_the_layout() {
    let dir = TempDir::new("sqltest-layout");
    std::fs::create_dir_all(dir.path().join("a")).unwrap();
    std::fs::write(dir.path().join("README.md"), "").unwrap();
    std::fs::write(dir.path().join("a/one.sqltest"), "").unwrap();
    assert_eq!(check_layout(dir.path(), &["a"]), Ok(()));
    let err = check_layout(dir.path(), &["a", "b"]).unwrap_err();
    assert!(
        err.contains(r#"are ["a"], and src/sqltest.rs lists ["a", "b"]"#),
        "{err}"
    );

    std::fs::write(dir.path().join("stray.sqltest"), "").unwrap();
    std::fs::create_dir_all(dir.path().join("a/nested")).unwrap();
    std::fs::write(dir.path().join("a/notes.txt"), "").unwrap();
    let err = check_layout(dir.path(), &["a"]).unwrap_err();
    assert_eq!(
        err,
        "sqltests/stray.sqltest: a file outside a folder, never run\n\
         sqltests/a/nested: not a `.sqltest` file, never run\n\
         sqltests/a/notes.txt: not a `.sqltest` file, never run"
    );
}
