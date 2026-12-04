//! The `sql` binary (`src/bin/sql.rs`) run as a process on a system in a directory: its
//! command line, the statements of its arguments and of its standard input, its commands,
//! what it prints and how it exits.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// A directory that is missing, removed when it is dropped.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let name = format!("{name}-{}", std::process::id());
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = std::fs::remove_dir_all(&dir);
        Dir(dir)
    }

    fn path(&self) -> &str {
        self.0.to_str().expect("a path of UTF-8")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// How a run ended: its exit code, its standard output and its standard error.
struct Ran {
    code: i32,
    out: String,
    err: String,
}

impl Ran {
    /// Asserts that it succeeded and printed `out`.
    #[track_caller]
    fn printed(&self, out: &str) {
        assert_eq!(self.out, out, "{}", self.err);
        assert_eq!(self.code, 0, "{}", self.err);
    }

    /// Asserts that it failed with `code`, its last words `err`.
    #[track_caller]
    fn failed(&self, code: i32, err: &str) {
        assert!(self.err.ends_with(err), "{:?}", self.err);
        assert_eq!(self.code, code, "{}", self.err);
    }
}

/// Runs `sql` with `args`, `input` its standard input.
fn run(args: &[&str], input: impl AsRef<[u8]>) -> Ran {
    let mut child = Command::new(env!("CARGO_BIN_EXE_sql"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the binary starts");
    // A run that ends before it reads its input closes the pipe.
    let _ = child.stdin.take().unwrap().write_all(input.as_ref());
    let output = child.wait_with_output().unwrap();
    let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
    Ran {
        code: output.status.code().expect("it exits"),
        out: text(output.stdout),
        err: text(output.stderr),
    }
}

/// A command line it does not understand: 2, with the usage.
#[test]
fn a_command_line_it_does_not_understand() {
    let dir = Dir::new("sql_shell_arguments");
    for (args, why) in [
        (&[][..], "no directory\n"),
        (&["--nope", dir.path()], "unexpected option --nope\n"),
        (&[dir.path(), "--partition"], "--partition needs a name\n"),
        (
            &["--partition", "a", dir.path(), "--partition", "b"],
            "--partition given twice\n",
        ),
        (&["--partition", "a"], "no directory\n"),
    ] {
        let ran = run(args, "");
        assert!(
            ran.err.starts_with(&format!("{why}\nusage:\n  sql DIR")),
            "{args:?}: {}",
            ran.err
        );
        assert_eq!((ran.code, ran.out.as_str()), (2, ""), "{args:?}");
    }
    assert!(!dir.0.exists());
}

/// Each argument a statement, in order, in a system made and then opened again; what each
/// kind of statement prints; and the first that fails ends the run, what came before it
/// committed.
#[test]
fn statements_of_the_command_line() {
    let dir = Dir::new("sql_shell_statements");
    let made = run(
        &[
            dir.path(),
            "CREATE TABLE t (a INTEGER, b TEXT)",
            "INSERT INTO t VALUES (1, 'x')",
            "INSERT INTO t VALUES (2, 'y'), (3, NULL);",
            "SELECT a FROM t WHERE a = 1",
        ],
        "",
    );
    made.printed("ok\n1 row changed\n2 rows changed\na\n-\n1\n(1 row)\n");
    assert!(
        made.err.starts_with("making a new system in "),
        "{}",
        made.err
    );
    let opened = run(
        &[
            dir.path(),
            "SELECT * FROM t ORDER BY a DESC",
            "SELECT a FROM t WHERE a > 9",
            "EXPLAIN SELECT a FROM t WHERE a = 1",
            "ANALYZE t",
            "UPDATE t SET b = 'z' WHERE a > 9",
            "\\exit",
            "DROP TABLE t",
        ],
        "",
    );
    opened.printed(
        "a | b\n--+-----\n3 | NULL\n2 | y\n1 | x\n(3 rows)\n\
         a\n-\n(0 rows)\n\
         scan t\n  columns: a\n  filter: a = 1\noutput: a INTEGER = a\n\
         ok\n0 rows changed\n",
    );
    assert_eq!(opened.err, "");
    let failing = run(
        &[
            dir.path(),
            "DELETE FROM t WHERE a = 3",
            "SELECT nope FROM t",
            "DELETE FROM t",
        ],
        "",
    );
    assert_eq!(failing.out, "1 row changed\n");
    failing.failed(1, "\n  SELECT nope FROM t\n         ^^^^\n");
    run(&[dir.path(), "SELECT count(*) FROM t"], "").printed("count(*)\n--------\n2\n(1 row)\n");
}

/// Commands among the statements: `\help` goes on to the next, and an unknown one ends the
/// run.
#[test]
fn commands_of_the_command_line() {
    let dir = Dir::new("sql_shell_commands");
    let ran = run(
        &[
            dir.path(),
            "\\help",
            "CREATE TABLE t (a INTEGER)",
            "\\nope",
            "DROP TABLE t",
        ],
        "",
    );
    assert!(ran.out.starts_with("A statement ends with"), "{}", ran.out);
    assert!(ran.out.ends_with("\nok\n"), "{}", ran.out);
    ran.failed(1, "error: no command \\nope: \\help lists the commands\n");
    run(&[dir.path(), "SELECT a FROM t"], "").printed("a\n-\n(0 rows)\n");
}

/// Each partition its own database, made when it is named.
#[test]
fn a_partition_by_name() {
    let dir = Dir::new("sql_shell_partition");
    let other = ["--partition", "other", dir.path()];
    let create = "CREATE TABLE t (a INTEGER)";
    run(&[dir.path(), create], "").printed("ok\n");
    run(&[&other[..], &[create][..]].concat(), "").printed("ok\n");
    run(
        &[&other[..], &["INSERT INTO t VALUES (1)"][..]].concat(),
        "",
    )
    .printed("1 row changed\n");
    run(&[dir.path(), "SELECT a FROM t"], "").printed("a\n-\n(0 rows)\n");
    run(&[dir.path(), "SELECT a FROM t", "--partition", "other"], "").printed("a\n-\n1\n(1 row)\n");
}

/// A directory of something else is left alone; a new system is made in an empty one.
#[test]
fn a_directory_that_is_no_system() {
    let dir = Dir::new("sql_shell_empty");
    std::fs::create_dir_all(&dir.0).unwrap();
    run(&[dir.path(), "CREATE TABLE t (a INTEGER)"], "").printed("ok\n");
    let dir = Dir::new("sql_shell_no_system");
    std::fs::create_dir_all(&dir.0).unwrap();
    std::fs::write(dir.0.join("notes.txt"), "mine").unwrap();
    run(&[dir.path(), "CREATE TABLE t (a INTEGER)"], "").failed(
        1,
        "holds files and no system: give a directory that is missing, empty or a system's\n",
    );
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
}

/// Standard input: a byte order mark, either line ending, comments before a statement, one
/// over lines, a command between two, and a last one with no `;`.
#[test]
fn statements_of_standard_input() {
    let dir = Dir::new("sql_shell_input");
    let input = "\u{feff}-- a note\r\n\r\nCREATE TABLE t (\r\n  a INTEGER\r\n);\r\n\
                 INSERT INTO t\n\\help\nVALUES (1), (2);\n-- another\nSELECT a FROM t ORDER BY a";
    let ran = run(&[dir.path()], input);
    assert_eq!(ran.code, 0, "{}", ran.err);
    let (before, after) = ran.out.split_once("A statement ends with").unwrap();
    assert_eq!(before, "ok\n");
    assert!(
        after.ends_with("2 rows changed\na\n-\n1\n2\n(2 rows)\n"),
        "{after}"
    );
    // The byte order mark on a statement's own line.
    run(&[dir.path()], "\u{feff}SELECT a FROM t WHERE a = 2;\n").printed("a\n-\n2\n(1 row)\n");
    // Nothing at all, and blank lines alone.
    run(&[dir.path()], "").printed("");
    run(&[dir.path()], "\n  \n-- nothing\n").printed("");
}

/// From a pipe, the first failure ends the run, an unknown command's and bytes that are no
/// text among them; `\exit` ends it and succeeds, whatever follows, a statement half written
/// not run.
#[test]
fn how_standard_input_ends() {
    let dir = Dir::new("sql_shell_ends");
    run(&[dir.path(), "CREATE TABLE t (a INTEGER UNIQUE)"], "").printed("ok\n");
    let ran = run(
        &[dir.path()],
        "INSERT INTO t VALUES (1);\n\\nope\nDELETE FROM t;\n",
    );
    assert_eq!(ran.out, "1 row changed\n");
    ran.failed(1, "error: no command \\nope: \\help lists the commands\n");
    let ran = run(
        &[dir.path()],
        "INSERT INTO t VALUES (2);\n\\exit\nDELETE FROM t;\n",
    );
    ran.printed("1 row changed\n");
    run(&[dir.path()], "DELETE FROM t\n\\exit\n").printed("");
    let ran = run(
        &[dir.path()],
        b"INSERT INTO t VALUES (3);\n\xff\nDELETE FROM t;\n",
    );
    assert_eq!((ran.code, ran.out.as_str()), (1, "1 row changed\n"));
    assert!(
        ran.err.starts_with("error: reading standard input: "),
        "{}",
        ran.err
    );
    let ran = run(&[dir.path()], "SELECT FROM t;\nDELETE FROM t;\n");
    assert_eq!((ran.code, ran.out.as_str()), (1, ""));
    // The last statement, with no `;`, fails as any other.
    assert_eq!(run(&[dir.path()], "INSERT INTO t VALUES (1)").code, 1);
    run(&[dir.path(), "SELECT a FROM t ORDER BY a"], "").printed("a\n-\n1\n2\n3\n(3 rows)\n");
}

/// A failure's message: the line it names and a caret under the part, a tab a space and a
/// carriage return left out; the first line of a part over several; and no line for an
/// error that names no part.
#[test]
fn what_a_failure_prints() {
    let dir = Dir::new("sql_shell_failures");
    run(&[dir.path(), "CREATE TABLE t (a INTEGER UNIQUE)"], "").printed("ok\n");
    for (text, err) in [
        ("SELECT a,\r\n\tnope\r\nFROM t", "\n   nope\n   ^^^^\n"),
        (
            "SELECT a FROM t WHERE a IN (1,\n 'x')",
            "\n  SELECT a FROM t WHERE a IN (1,\n                        ^^^^^^^^\n",
        ),
        (
            "SELECT a FROM t WHERE a IN (1,\r\n 'x')",
            "\n  SELECT a FROM t WHERE a IN (1,\n                        ^^^^^^^^\n",
        ),
        ("SELECT a FROM", "\n  SELECT a FROM\n               ^\n"),
    ] {
        run(&[dir.path(), text], "").failed(1, err);
    }
    // No part named: the error alone.
    for text in ["ALTER TABLE t RENAME TO u", "INSERT INTO t VALUES (1), (1)"] {
        let ran = run(&[dir.path(), text], "");
        assert!(ran.err.starts_with("error: "), "{}", ran.err);
        assert_eq!((ran.code, ran.err.lines().count()), (1, 1), "{}", ran.err);
    }
}
