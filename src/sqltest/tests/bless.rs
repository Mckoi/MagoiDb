//! Blessing (section 8): a file with `@bless` steps and failing expectations rewritten
//! to one that passes, byte for byte against an expected text, for both line endings;
//! a write blessed with `@changed`, and one that changed no row with nothing;
//! rows written sorted, but under `ordered`; an expectation that is no longer needed
//! removed; a second blessing changes nothing; and a TEXT over lines.

use super::support::{assert_passed, parse, run_in};
use crate::model::tables::Value;
use crate::sqltest::bless::{apply, bless as checked};
use crate::sqltest::format::{Expect, Rows, Step};
use crate::sqltest::report::Problem;
use crate::sqltest::run::{Blessing, Env, Options};

const BEFORE: &str = r#"setup t {
    CREATE TABLE t (a INTEGER PRIMARY KEY, b TEXT);
    CREATE INDEX a_idx ON t (b);
}

# A comment that stays.
@setup t
test blessed {
    SELECT * FROM system.indexes;
    @bless

    # The order given, kept.
    SELECT * FROM system.indexes;
    @rows ordered {}

    DROP TABLE nope;
    @bless

    @params 1
    SELECT * FROM system.tables;
    @bless

    SELECT * FROM system.tables;
    @columns schema, name
    @count 2

    DROP INDEX t_pkey;
               ^^^^^^
    @error Name

    CREATE TABLE u (a INTEGER);
    @rows {}

    INSERT INTO t VALUES (1, 'x'), (2, 'y');
    @bless

    INSERT INTO t VALUES (3);
    @bless

    DELETE FROM t WHERE a = 2;
    @changed 2

    DELETE FROM t WHERE a > 100;
    @bless

    SELECT a,
           b FROM t;
    @bless

    SELECT * FROM system.index_columns;
    @rows {
        '', 't', 'a_idx', 1, 'b'
        '', 't', 't_pkey', 1, 'a'
    }

    DROP TABLE t;
    @error Name
}

test passes {
    SELECT * FROM system.indexes;
    @rows {}
}
"#;

const AFTER: &str = r#"setup t {
    CREATE TABLE t (a INTEGER PRIMARY KEY, b TEXT);
    CREATE INDEX a_idx ON t (b);
}

# A comment that stays.
@setup t
test blessed {
    SELECT * FROM system.indexes;
    @columns schema TEXT, name TEXT, table_name TEXT, is_unique BOOLEAN, is_primary BOOLEAN, is_constraint BOOLEAN, has_prefix BOOLEAN
    @rows {
        '', 'a_idx', 't', FALSE, FALSE, FALSE, FALSE
        '', 't_pkey', 't', TRUE, TRUE, TRUE, TRUE
    }

    # The order given, kept.
    SELECT * FROM system.indexes;
    @columns schema TEXT, name TEXT, table_name TEXT, is_unique BOOLEAN, is_primary BOOLEAN, is_constraint BOOLEAN, has_prefix BOOLEAN
    @rows ordered {
        '', 't_pkey', 't', TRUE, TRUE, TRUE, TRUE
        '', 'a_idx', 't', FALSE, FALSE, FALSE, FALSE
    }

    DROP TABLE nope;
               ^^^^
    @error Name NoTable "nope"

    @params 1
    SELECT * FROM system.tables;
    @error Parameter Unused ?1
    @span none

    SELECT * FROM system.tables;
    @columns schema TEXT, name TEXT
    @count 5

    DROP INDEX t_pkey;
               ^^^^^^
    @error Invalid "the index of a PRIMARY KEY or UNIQUE constraint is dropped only with its table"

    CREATE TABLE u (a INTEGER);

    INSERT INTO t VALUES (1, 'x'), (2, 'y');
    @changed 2

    INSERT INTO t VALUES (3);
                          ^
    @error Invalid "a row of VALUES does not have a value for each column"

    DELETE FROM t WHERE a = 2;
    @changed 1

    DELETE FROM t WHERE a > 100;

    SELECT a,
           b FROM t;
    @columns a INTEGER, b TEXT
    @rows {
        1, 'x'
    }

    SELECT * FROM system.index_columns;
    @rows {
        '', 't', 'a_idx', 1, 'b'
        '', 't', 't_pkey', 1, 'a'
    }

    DROP TABLE t;
}

test passes {
    SELECT * FROM system.indexes;
    @rows {}
}
"#;

/// Blesses `text` in `env`: the text rewritten.
fn bless(env: &mut Env, text: &str) -> String {
    let options = Options {
        filter: None,
        bless: true,
    };
    let run = run_in(env, text, &options);
    assert!(run.failures.is_empty(), "{:#?}", run.failures);
    checked(text, &parse(text), &run.blessings).unwrap_or_else(|why| panic!("{why}"))
}

#[test]
fn a_file_is_blessed_byte_for_byte() {
    let mut env = Env::new("sqltest-bless");
    for (before, after) in [
        (BEFORE.to_string(), AFTER.to_string()),
        (BEFORE.replace('\n', "\r\n"), AFTER.replace('\n', "\r\n")),
    ] {
        let blessed = bless(&mut env, &before);
        assert_eq!(blessed, after);
        // Blessed again, nothing changes; and the blessed file passes.
        assert_eq!(bless(&mut env, &blessed), blessed);
        assert_passed(&run_in(&mut env, &blessed, &Options::default()), 2);
    }
}

/// A blessed `Db` error, written with its `Debug` form and no span; and a span carets
/// cannot draw, a string not closed over an empty line, written `@span`.
const MORE_BEFORE: &str = r#"test db-error {
    CREATE TABLE t (a INTEGER);
    @commit
    @insert t {
        1
    }
    CREATE INDEX i ON t (a);
    @bless
}

test a-span-carets-cannot-draw {
    @parse
    SELECT 'a

      b;
    @bless
}
"#;

const MORE_AFTER: &str = r#"test db-error {
    CREATE TABLE t (a INTEGER);
    @commit
    @insert t {
        1
    }
    CREATE INDEX i ON t (a);
    @error Db BuildWithRows("t")
}

test a-span-carets-cannot-draw {
    @parse
    SELECT 'a

      b;
    @error Parse "unterminated string literal"
    @span 11..22
}
"#;

#[test]
fn a_db_error_and_a_span_carets_cannot_draw() {
    let mut env = Env::new("sqltest-bless-more");
    let blessed = bless(&mut env, MORE_BEFORE);
    assert_eq!(blessed, MORE_AFTER);
    assert_passed(&run_in(&mut env, &blessed, &Options::default()), 2);
}

/// What a blessing does not write: a setup's failure, an `@insert`'s and a named
/// commit's still fail a run that blesses, and nothing is blessed for them.
const NOT_BLESSED: &str = r#"setup bad {
    DROP TABLE nope;
}

@setup bad
test a-setup-that-fails {
    SELECT * FROM system.tables;
    @bless
}

test an-insert-that-fails {
    @insert nope {
        1
    }
    SELECT * FROM system.tables;
    @bless
}

test a-commit-not-rejected {
    @begin a
    @commit a rejected
}
"#;

#[test]
fn what_a_blessing_does_not_write() {
    let mut env = Env::new("sqltest-not-blessed");
    let options = Options {
        filter: None,
        bless: true,
    };
    let run = run_in(&mut env, NOT_BLESSED, &options);
    let failed: Vec<(&str, &Problem)> = run
        .failures
        .iter()
        .map(|f| (f.test.as_str(), &f.problem))
        .collect();
    assert_eq!(failed.len(), 3, "{failed:#?}");
    assert!(matches!(
        failed[0],
        ("a-setup-that-fails", Problem::Setup { .. })
    ));
    assert!(matches!(
        failed[1],
        ("an-insert-that-fails", Problem::Insert(_))
    ));
    assert!(matches!(
        failed[2],
        ("a-commit-not-rejected", Problem::NotRejected { .. })
    ));
    assert!(run.blessings.is_empty(), "{:#?}", run.blessings);
    assert!(run.passed.is_empty());
}

/// A blessed TEXT over lines is written with its line feed, in the file's ending,
/// and reads back as it was.
#[test]
fn a_text_over_lines_is_blessed() {
    let before = "test t {\n    SELECT 1;\n    @bless\n}\n";
    let script = parse(before);
    let Step::Statement(statement) = &script.tests[0].steps[0] else {
        panic!("not a statement");
    };
    let rows = vec![vec![Value::text("a\nb"), Value::Integer(1)]];
    let blessing = Blessing {
        statement: statement.clone(),
        expect: Expect::Result {
            columns: None,
            rows: Rows::Rows {
                ordered: false,
                rows: rows.clone(),
            },
        },
    };
    let after = "test t {\n    SELECT 1;\n    @rows {\n        'a\nb', 1\n    }\n}\n";
    assert_eq!(apply(before, std::slice::from_ref(&blessing)), after);
    let crlf = apply(&before.replace('\n', "\r\n"), &[blessing]);
    assert_eq!(crlf, after.replace('\n', "\r\n"));
    let Step::Statement(read) = &parse(&crlf).tests[0].steps[0] else {
        panic!("not a statement");
    };
    assert_eq!(
        read.expect,
        Expect::Result {
            columns: None,
            rows: Rows::Rows {
                ordered: false,
                rows
            }
        }
    );
}

/// A name that holds a line feed cannot be written in a detail, which stands on one
/// line: the blessing writes the kind alone, and its carets, and the file passes.
const A_NAME_OVER_LINES: &str = "test t {\n    DROP TABLE \"a\nb\";\n    @bless\n}\n";

#[test]
fn a_detail_over_lines_is_left_out() {
    let mut env = Env::new("sqltest-bless-lines");
    let blessed = bless(&mut env, A_NAME_OVER_LINES);
    assert_eq!(
        blessed,
        "test t {\n    DROP TABLE \"a\n               ^^\nb\";\n^^\n    @error Name NoTable\n}\n"
    );
    assert_passed(&run_in(&mut env, &blessed, &Options::default()), 1);
}

/// A blessing whose file would not read back as written is refused: a TEXT value that
/// holds a carriage return reads back without it.
#[test]
fn a_blessing_that_would_not_read_back_is_refused() {
    let before = "test t {\n    SELECT 1;\n    @bless\n}\n";
    let script = parse(before);
    let Step::Statement(statement) = &script.tests[0].steps[0] else {
        panic!("not a statement");
    };
    let blessing = Blessing {
        statement: statement.clone(),
        expect: Expect::Result {
            columns: None,
            rows: Rows::Rows {
                ordered: false,
                rows: vec![vec![Value::text("a\r\nb")]],
            },
        },
    };
    let err = checked(before, &script, &[blessing]).unwrap_err();
    assert_eq!(
        err,
        "the statement at line 2 would read back with another expectation"
    );
}
