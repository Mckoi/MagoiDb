//! Scripts that must fail, each test of them asserting the failure it reports
//! (section 12): rows, values, counts, columns, statements that fail or succeed where
//! they should not, errors by their variant, detail and span, a setup that fails, a
//! `@bless` left in, the forms not built, and `@insert` and `@params` that fail. Every
//! test of a script fails, so each failure is the runner's to report: the first
//! failure of a file does not end its run.

use super::support::{failure, problem, run};
use crate::sqltest::report::{ErrorPart, Problem};

/// Tests of the rows and values a statement gives.
const ROWS: &str = r#"
setup t {
    CREATE TABLE t (a INTEGER PRIMARY KEY, b TEXT);
}

@setup t
test a-wrong-value {
    SELECT * FROM system.tables;
    @rows {
        'system', 'columns'
        'system', 'index_columns'
        'system', 'indexes'
        'system', 'tables'
        '', 'u'
    }
}

@setup t
test a-row-missing {
    SELECT * FROM system.tables;
    @rows {
        'system', 'columns'
        'system', 'index_columns'
        'system', 'indexes'
        'system', 'tables'
        '', 't'
        '', 'u'
    }
}

@setup t
test a-row-not-expected {
    SELECT * FROM system.tables;
    @rows {
        'system', 'columns'
        'system', 'index_columns'
        'system', 'indexes'
        'system', 'tables'
    }
}

@setup t
test a-row-expected-twice {
    SELECT * FROM system.index_columns;
    @rows {
        '', 't', 't_pkey', 1, 'a'
        '', 't', 't_pkey', 1, 'a'
    }
}

@setup t
test a-text-for-an-integer {
    SELECT * FROM system.index_columns;
    @rows {
        '', 't', 't_pkey', '1', 'a'
    }
}

@setup t
test a-real-for-an-integer {
    SELECT * FROM system.index_columns;
    @rows {
        '', 't', 't_pkey', 1.0, 'a'
    }
}

@setup t
test null-for-an-empty-text {
    SELECT * FROM system.index_columns;
    @rows {
        NULL, 't', 't_pkey', 1, 'a'
    }
}

@setup t
test an-integer-for-a-boolean {
    SELECT * FROM system.indexes;
    @rows {
        '', 't_pkey', 't', 1, TRUE, TRUE, TRUE
    }
}

@setup t
test rows-in-another-order {
    SELECT * FROM system.tables;
    @rows ordered {
        'system', 'columns'
        'system', 'index_columns'
        'system', 'indexes'
        'system', 'tables'
        '', 't'
    }
}

@setup t
test a-wrong-count {
    SELECT * FROM system.tables;
    @count 4
}

@setup t
test a-wrong-column-name {
    SELECT * FROM system.tables;
    @columns schema, table_name
    @count 5
}

test a-query-with-no-expectation {
    SELECT * FROM system.tables;
}

test rows-of-a-statement-that-is-no-query {
    CREATE TABLE u (a INTEGER);
    @rows {}
}
"#;

#[test]
fn rows_and_values() {
    let run = run(ROWS);
    assert!(run.passed.is_empty(), "passed: {:?}", run.passed);
    let rows = |test: &str| match problem(&run, test).1 {
        Problem::Rows {
            missing,
            unexpected,
        } => (missing.clone(), unexpected.clone()),
        other => panic!("{test}: {other:?}"),
    };
    let s = |t: &[&str]| t.iter().map(|t| t.to_string()).collect::<Vec<_>>();
    assert_eq!(rows("a-wrong-value"), (s(&["'', 'u'"]), s(&["'', 't'"])));
    assert_eq!(rows("a-row-missing"), (s(&["'', 'u'"]), s(&[])));
    assert_eq!(rows("a-row-not-expected"), (s(&[]), s(&["'', 't'"])));
    assert_eq!(
        rows("a-row-expected-twice"),
        (s(&["'', 't', 't_pkey', 1, 'a'"]), s(&[]))
    );
    for (test, wrong) in [
        ("a-text-for-an-integer", "'', 't', 't_pkey', '1', 'a'"),
        ("a-real-for-an-integer", "'', 't', 't_pkey', 1.0, 'a'"),
        ("null-for-an-empty-text", "NULL, 't', 't_pkey', 1, 'a'"),
    ] {
        assert_eq!(rows(test), (s(&[wrong]), s(&["'', 't', 't_pkey', 1, 'a'"])));
    }
    assert_eq!(
        rows("an-integer-for-a-boolean"),
        (
            s(&["'', 't_pkey', 't', 1, TRUE, TRUE, TRUE"]),
            s(&["'', 't_pkey', 't', TRUE, TRUE, TRUE, TRUE"])
        )
    );
    match problem(&run, "rows-in-another-order") {
        (line, Problem::Order { expected, got }) => {
            assert_eq!(line, 85);
            assert_eq!(expected[4], "'', 't'");
            assert_eq!(got[0], "'', 't'");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        problem(&run, "a-wrong-count").1,
        &Problem::Count {
            expected: 4,
            got: 5
        }
    );
    assert_eq!(
        problem(&run, "a-wrong-column-name").1,
        &Problem::Columns {
            expected: s(&["schema", "table_name"]),
            got: s(&["schema", "name"])
        }
    );
    match problem(&run, "a-query-with-no-expectation").1 {
        Problem::Unchecked(got) => assert_eq!(got[1], "    @columns schema, name"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        problem(&run, "rows-of-a-statement-that-is-no-query").1,
        &Problem::NoColumns
    );
    let failure = failure(&run, "a-wrong-value");
    assert_eq!(
        (failure.file.as_str(), failure.line, failure.step.as_str()),
        ("test/script", 8, "    SELECT * FROM system.tables;")
    );
}

/// Tests of errors, and of statements that fail or succeed where they should not.
const ERRORS: &str = r#"
setup t {
    CREATE TABLE t (a INTEGER);
}

test a-statement-that-fails {
    DROP TABLE nope;
}

@setup t
test an-error-that-does-not-come {
    DROP TABLE t;
    @error Name
}

test the-wrong-variant {
    DROP TABLE nope;
    @error Invalid
}

test a-wrong-detail {
    DROP TABLE nope;
    @error Name NoTable "nop"
}

test a-wrong-kind {
    DROP TABLE nope;
    @error Name NoIndex
}

test a-caret-to-the-left {
    CREATE INDEX i ON nope (a);
                     ^^^^
    @error Name
}

test a-caret-to-the-right {
    CREATE INDEX i ON nope (a);
                       ^^^^
    @error Name
}

test a-caret-too-short {
    CREATE INDEX i ON nope (a);
                      ^^^
    @error Name
}

test span-none-on-an-error-with-a-span {
    DROP TABLE nope;
    @error Name
    @span none
}

test a-span-on-an-error-with-none {
    INSERT INTO t VALUES (1);
    @error Unsupported
    @span 0..6
}

test a-wrong-parse-message {
    @parse
    SELECT a FROM;
    @error Parse "expected a table"
}

test the-rest-is-not-run {
    DROP TABLE nope;
    SELECT * FROM system.tables;
}
"#;

#[test]
fn errors() {
    let run = run(ERRORS);
    assert!(run.passed.is_empty(), "passed: {:?}", run.passed);
    match problem(&run, "a-statement-that-fails") {
        (7, Problem::Failed(got)) => assert_eq!(
            got,
            &[
                "    DROP TABLE nope;",
                "               ^^^^",
                "    @error Name NoTable \"nope\""
            ]
        ),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        problem(&run, "an-error-that-does-not-come").1,
        Problem::Succeeded(_)
    ));
    let part = |test: &str| match problem(&run, test).1 {
        Problem::Error { part, .. } => *part,
        other => panic!("{test}: {other:?}"),
    };
    assert_eq!(part("the-wrong-variant"), ErrorPart::Variant);
    assert_eq!(part("a-wrong-detail"), ErrorPart::Detail);
    assert_eq!(part("a-wrong-kind"), ErrorPart::Detail);
    for test in [
        "a-caret-to-the-left",
        "a-caret-to-the-right",
        "a-caret-too-short",
        "span-none-on-an-error-with-a-span",
        "a-span-on-an-error-with-none",
    ] {
        assert_eq!(part(test), ErrorPart::Span, "{test}");
    }
    assert_eq!(part("a-wrong-parse-message"), ErrorPart::Detail);
    match problem(&run, "a-caret-to-the-left").1 {
        Problem::Error { expected, got, .. } => {
            assert_eq!(expected[1], "                     ^^^^");
            assert_eq!(got[1], "                      ^^^^");
        }
        other => panic!("{other:?}"),
    }
    // The first step failed, and the second, which would fail too, did not run.
    assert_eq!(failure(&run, "the-rest-is-not-run").line, 68);
}

/// Tests of setups, of `@bless` left in, and of what is not built.
const OTHERS: &str = r#"
setup bad {
    CREATE TABLE t (a INTEGER);
    DROP TABLE nope;
}

@setup bad
test a-setup-that-fails {
    SELECT * FROM system.tables;
    @count 4
}

test a-bless-left-in {
    SELECT * FROM system.tables;
    @bless
}

test a-named-transaction {
    @begin a
}

test a-statement-in-a-named-transaction {
    @in a
    SELECT * FROM system.tables;
    @count 4
}

test types-in-columns {
    SELECT * FROM system.tables;
    @columns schema TEXT, name TEXT
    @count 4
}
"#;

#[test]
fn setups_blessings_and_what_is_not_built() {
    let run = run(OTHERS);
    assert!(run.passed.is_empty(), "passed: {:?}", run.passed);
    match problem(&run, "a-setup-that-fails") {
        (4, Problem::Setup { setup, problem }) => {
            assert_eq!(setup, "bad");
            assert!(matches!(**problem, Problem::Failed(_)), "{problem:?}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(problem(&run, "a-bless-left-in").1, &Problem::Bless);
    for test in [
        "a-named-transaction",
        "a-statement-in-a-named-transaction",
        "types-in-columns",
    ] {
        assert!(
            matches!(problem(&run, test).1, Problem::NotBuilt(_)),
            "{test}"
        );
    }
}

/// `@insert` and `@params` that fail.
const DIRECTIVES: &str = r#"
setup g {
    CREATE TABLE g (a INTEGER NOT NULL);
}

@setup g
test an-insert-of-the-wrong-type {
    @insert g {
        'x'
    }
}

@setup g
test an-insert-of-too-many-values {
    @insert g {
        1, 2
    }
}

@setup g
test an-insert-of-a-null {
    @insert g {
        1
        NULL
    }
}

test an-insert-into-no-table {
    @insert g {
        1
    }
}

test params-with-a-wrong-detail {
    @params 1, :a = 'x'
    SELECT * FROM system.tables;
    @error Parameters expected 0 given 1
}

test params-where-none-are-taken {
    @params 1
    SELECT * FROM system.tables;
    @count 4
}
"#;

#[test]
fn inserts_and_params() {
    let run = run(DIRECTIVES);
    assert!(run.passed.is_empty(), "passed: {:?}", run.passed);
    let insert = |test: &str| match problem(&run, test) {
        (line, Problem::Insert(why)) => (line, why.clone()),
        other => panic!("{test}: {other:?}"),
    };
    assert_eq!(
        insert("an-insert-of-the-wrong-type"),
        (
            8,
            "the row 'x': WrongValue { column: 1, expected: Integer }".to_string()
        )
    );
    assert_eq!(
        insert("an-insert-of-too-many-values"),
        (
            15,
            "the row 1, 2: ColumnCount { given: 2, expected: 1 }".to_string()
        )
    );
    assert_eq!(
        insert("an-insert-of-a-null"),
        (22, "the row NULL: NotNull(\"a\")".to_string())
    );
    assert_eq!(
        insert("an-insert-into-no-table"),
        (29, "no table \"g\"".to_string())
    );
    assert_eq!(
        failure(&run, "params-with-a-wrong-detail").step,
        "    @params 1, :a = 'x'\n    SELECT * FROM system.tables;"
    );
    match problem(&run, "params-with-a-wrong-detail") {
        (36, Problem::Error { part, got, .. }) => {
            assert_eq!(*part, ErrorPart::Detail);
            assert_eq!(got[1], "    @error Parameters expected 0 given 2");
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        problem(&run, "params-where-none-are-taken").1,
        Problem::Failed(_)
    ));
}
