//! The format (section 3): every form read into data; each error of the format with
//! its line; either line ending; a statement over lines; the two limits of the `;`
//! rule, each pinned as what it does.

use super::support::{assert_refused, parse};
use crate::model::tables::{Type, Value};
use crate::sql::{NameError, ParameterError, Span};
use crate::sqltest::format::{
    Columns, Detail, ErrorExpect, Expect, ParamValues, Rows, SpanExpect, Statement, Step, Variant,
};

/// A script of every form.
const EVERY_FORM: &str = r#"# A comment between blocks.

setup people {
    CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT);
    @insert people {
        1, 'Ann'
        # A comment between rows.
        2, 'Bob'
    }
}

setup more {
    @params 1
    CREATE TABLE more (a INTEGER);
}

@setup people
@setup more
# A comment before a test.
test every-step {
    SELECT * FROM system.tables;
    @columns schema, "a ""b"""
    @rows {
        '', 'people'
    }

    SELECT * FROM system.tables;
    @rows ordered {}
    SELECT * FROM system.tables;
    @columns a INTEGER, b NULL
    @count 4

    DROP TABLE nope;
               ^^^^
    @error Name NoTable "nope"

    @params 1, 'a,b', :a = NULL, $b = x'00'
    DROP TABLE nope;
    @error Parameter Unused ?1
    @span none

    @parse
    SELECT;
    @error Parse
    @span 6..6

    DROP TABLE t;
    @error Db Duplicate { index: "i", row: 1 }

    SELECT 1;
    @bless

    @begin a
    @in a
    @insert "my table" {}
    @commit a rejected serialization catalog
    @begin b
    @commit b
    @begin a
    @rollback a
    @commit
    @rollback
}

@skip "not yet"
test empty {
}
"#;

fn statement(step: &Step) -> &Statement {
    match step {
        Step::Statement(s) => s,
        other => panic!("not a statement: {other:?}"),
    }
}

#[test]
fn every_form_is_read() {
    let script = parse(EVERY_FORM);
    assert_eq!(script.setups.len(), 2);
    let people = &script.setups[0];
    assert_eq!((people.name.as_str(), people.line), ("people", 3));
    assert_eq!(people.steps.len(), 2);
    assert_eq!(
        statement(&people.steps[0]).text,
        "    CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT)"
    );
    match &people.steps[1] {
        Step::Insert(insert) => {
            assert_eq!(
                (insert.line, insert.table.as_str(), insert.tx.as_ref()),
                (5, "people", None)
            );
            assert_eq!(
                insert.rows,
                [
                    vec![Value::Integer(1), Value::text("Ann")],
                    vec![Value::Integer(2), Value::text("Bob")]
                ]
            );
        }
        other => panic!("not an insert: {other:?}"),
    }
    let more = statement(&script.setups[1].steps[0]);
    assert_eq!(
        more.params,
        Some(ParamValues {
            positional: vec![Value::Integer(1)],
            named: vec![]
        })
    );

    assert_eq!(script.tests.len(), 2);
    let test = &script.tests[0];
    assert_eq!(
        (test.name.as_str(), test.line, test.end_line),
        ("every-step", 20, 63)
    );
    assert_eq!(test.setups, ["people", "more"]);
    assert_eq!(test.skip, None);
    let steps = &test.steps;

    let s = statement(&steps[0]);
    assert_eq!(
        (s.line, s.text.as_str()),
        (21, "    SELECT * FROM system.tables")
    );
    assert_eq!(
        s.expect,
        Expect::Result {
            columns: Some(Columns {
                names: vec!["schema".into(), "a \"b\"".into()],
                types: None
            }),
            rows: Rows::Rows {
                ordered: false,
                rows: vec![vec![Value::text(""), Value::text("people")]]
            },
        }
    );
    assert_eq!(
        (s.place.start, s.place.end, s.place.indent.as_str()),
        (20, 25, "    ")
    );
    assert_eq!(s.place.text_lines, [20]);

    assert_eq!(
        statement(&steps[1]).expect,
        Expect::Result {
            columns: None,
            rows: Rows::Rows {
                ordered: true,
                rows: vec![]
            }
        }
    );
    assert_eq!(
        statement(&steps[2]).expect,
        Expect::Result {
            columns: Some(Columns {
                names: vec!["a".into(), "b".into()],
                types: Some(vec![Some(Type::Integer), None]),
            }),
            rows: Rows::Count(4),
        }
    );

    let s = statement(&steps[3]);
    assert_eq!(
        s.expect,
        Expect::Error(ErrorExpect {
            variant: Variant::Name,
            detail: Some(Detail::Name(NameError::NoTable, Some("nope".into()))),
            span: SpanExpect::At(Span::new(15, 19)),
        })
    );
    assert_eq!(&s.text[15..19], "nope");
    assert_eq!((s.place.start, s.place.end), (32, 35));

    let s = statement(&steps[4]);
    assert_eq!(
        s.params,
        Some(ParamValues {
            positional: vec![Value::Integer(1), Value::text("a,b")],
            named: vec![
                (":a".into(), Value::Null),
                ("$b".into(), Value::Blob(vec![0])),
            ],
        })
    );
    assert_eq!(
        s.expect,
        Expect::Error(ErrorExpect {
            variant: Variant::Parameter,
            detail: Some(Detail::Parameter(ParameterError::Unused, Some("?1".into()))),
            span: SpanExpect::None,
        })
    );

    let s = statement(&steps[5]);
    assert!(s.parse_only);
    assert_eq!(
        s.expect,
        Expect::Error(ErrorExpect {
            variant: Variant::Parse,
            detail: None,
            span: SpanExpect::At(Span::new(6, 6)),
        })
    );
    assert_eq!(
        statement(&steps[6]).expect,
        Expect::Error(ErrorExpect {
            variant: Variant::Db,
            detail: Some(Detail::Db("Duplicate { index: \"i\", row: 1 }".into())),
            span: SpanExpect::Unchecked,
        })
    );
    assert_eq!(statement(&steps[7]).expect, Expect::Bless);

    match &steps[9] {
        Step::Insert(insert) => {
            assert_eq!(insert.table, "my table");
            assert_eq!(insert.tx.as_deref(), Some("a"));
            assert!(insert.rows.is_empty());
        }
        other => panic!("not an insert: {other:?}"),
    }
    let rest: Vec<String> = [&steps[8]]
        .into_iter()
        .chain(&steps[10..])
        .map(|s| format!("{s:?}"))
        .collect();
    assert_eq!(
        rest,
        [
            r#"Begin { line: 53, name: "a" }"#,
            concat!(
                r#"Commit { line: 56, name: Some("a"), rejected: "#,
                r#"Some(Serialization { table: Some(Catalog), row: None }) }"#
            ),
            r#"Begin { line: 57, name: "b" }"#,
            r#"Commit { line: 58, name: Some("b"), rejected: None }"#,
            r#"Begin { line: 59, name: "a" }"#,
            r#"Rollback { line: 60, name: Some("a") }"#,
            r#"Commit { line: 61, name: None, rejected: None }"#,
            r#"Rollback { line: 62, name: None }"#,
        ]
    );
    assert!(script.tests[1].steps.is_empty());
    assert_eq!(script.tests[1].skip.as_deref(), Some("not yet"));
}

/// `@changed <n>`, and a write with no expectation.
#[test]
fn changed_is_read() {
    let script = parse(
        "test t {
    DELETE FROM t;
    @changed 12
    INSERT INTO t VALUES (1);
}
",
    );
    let steps = &script.tests[0].steps;
    assert_eq!(statement(&steps[0]).expect, Expect::Changed(12));
    assert_eq!(statement(&steps[1]).expect, Expect::Nothing);
}

#[test]
fn either_line_ending_reads_the_same() {
    let crlf = EVERY_FORM.replace('\n', "\r\n");
    assert_eq!(parse(&crlf), parse(EVERY_FORM));
}

/// The lines as written, indentation included, joined by a line feed; the script's
/// `;` cut off, and the spaces before it kept.
#[test]
fn a_statement_over_lines() {
    let script =
        parse("test t {\n  CREATE TABLE t (\n      a INTEGER\n\n  )  ;  \n    @error Name\n}\n");
    let s = statement(&script.tests[0].steps[0]);
    assert_eq!(s.text, "  CREATE TABLE t (\n      a INTEGER\n\n  )  ");
    assert_eq!(s.place.text_lines, [1, 2, 3, 4]);
    assert_eq!((s.place.start, s.place.end), (1, 6));
}

/// A `;` of the statement's own is written as a second one.
#[test]
fn the_statements_own_semicolon() {
    let script = parse("test t {\n    SELECT 1;;\n}\n");
    assert_eq!(statement(&script.tests[0].steps[0]).text, "    SELECT 1;");
}

/// The rule knows no SQL: a `;` that ends a line inside a string ends the statement
/// there, and the next line begins another.
#[test]
fn a_semicolon_in_a_string_ends_the_statement() {
    let script = parse("test t {\n    SELECT 'a;\n    b';\n}\n");
    let steps = &script.tests[0].steps;
    assert_eq!(steps.len(), 2);
    assert_eq!(statement(&steps[0]).text, "    SELECT 'a");
    assert_eq!(statement(&steps[1]).text, "    b'");
}

/// A comment after the `;` keeps the statement open, and the next line joins it.
#[test]
fn a_comment_after_the_semicolon_keeps_the_statement_open() {
    let script = parse("test t {\n    SELECT 1; -- one\n    FROM t;\n}\n");
    let steps = &script.tests[0].steps;
    assert_eq!(steps.len(), 1);
    assert_eq!(
        statement(&steps[0]).text,
        "    SELECT 1; -- one\n    FROM t"
    );
}

/// A caret line inside a statement marks the line above it and is not text; a span
/// over two lines.
#[test]
fn carets_inside_a_statement() {
    let text = "test t {\n    SELECT a,\n           ^^\n      b FROM t;\n^^^^^^^\n    @error Unsupported\n}\n";
    let script = parse(text);
    let s = statement(&script.tests[0].steps[0]);
    assert_eq!(s.text, "    SELECT a,\n      b FROM t");
    let span = Span::new(11, 21);
    assert_eq!(&s.text[11..21], "a,\n      b");
    assert_eq!(
        s.expect,
        Expect::Error(ErrorExpect {
            variant: Variant::Unsupported,
            detail: None,
            span: SpanExpect::At(span)
        })
    );
    assert_eq!(s.place.text_lines, [1, 3]);
}

/// A line inside a statement can begin with `@`.
#[test]
fn a_parameter_at_the_start_of_a_line() {
    let script = parse("test t {\n    SELECT a FROM t WHERE a =\n    @a;\n}\n");
    assert_eq!(
        statement(&script.tests[0].steps[0]).text,
        "    SELECT a FROM t WHERE a =\n    @a"
    );
}

/// A TEXT value over lines, the line feed part of it, and a `#` and a `}` inside it.
#[test]
fn a_text_over_lines_in_rows() {
    let text = "test t {\n    SELECT 1;\n    @rows {\n        'a\n# b\n}', 1\n    }\n}\n";
    let script = parse(text);
    let s = statement(&script.tests[0].steps[0]);
    assert_eq!(
        s.expect,
        Expect::Result {
            columns: None,
            rows: Rows::Rows {
                ordered: false,
                rows: vec![vec![Value::text("a\n# b\n}"), Value::Integer(1)]]
            }
        }
    );
    assert_eq!(s.place.end, 7);
}

#[test]
fn errors_of_the_format() {
    let cases: &[(&str, usize, &str)] = &[
        ("test t {\n    SELECT 1;\n", 1, "not closed"),
        ("test t {\n}\ntest t {\n}\n", 3, "a second test"),
        ("setup s {\n}\nsetup s {\n}\n", 3, "a second setup"),
        ("@setup s\ntest t {\n}\n", 2, "names no setup `s`"),
        (
            "test t {\n    @rows {}\n}\n",
            2,
            "an expectation with no statement",
        ),
        (
            "test t {\n    SELECT 1;\n\n    @count 1\n}\n",
            4,
            "an expectation with no statement",
        ),
        (
            "test t {\n    @commit\n    @count 1\n}\n",
            3,
            "an expectation with no statement",
        ),
        (
            "test t {\n    SELECT 1;\n    @count 1\n    @rows {}\n}\n",
            4,
            "two expectations",
        ),
        (
            "test t {\n    SELECT 1;\n    @count 1\n    @error Parse\n}\n",
            2,
            "rows and an error",
        ),
        (
            "test t {\n    SELECT 1;\n    @error Parse\n    @error Parse\n}\n",
            4,
            "two expectations",
        ),
        (
            "test t {\n    DELETE FROM t;\n    @changed 1\n    @changed 1\n}\n",
            4,
            "two expectations",
        ),
        (
            "test t {\n    DELETE FROM t;\n    @changed one\n}\n",
            3,
            "not a count of rows",
        ),
        (
            "test t {\n    DELETE FROM t;\n    @changed -1\n}\n",
            3,
            "not a count of rows",
        ),
        (
            "test t {\n    DELETE FROM t;\n    @changed 1\n    @count 1\n}\n",
            2,
            "`@changed` and rows or an error",
        ),
        (
            "test t {\n    DELETE FROM t;\n    @changed 1\n    @error Parse\n}\n",
            2,
            "`@changed` and rows or an error",
        ),
        (
            "test t {\n    DELETE FROM t;\n    @changed 1\n    @bless\n}\n",
            2,
            "`@bless` stands alone",
        ),
        (
            "test t {\n    @changed 1\n}\n",
            2,
            "an expectation with no statement",
        ),
        (
            "setup s {\n    DELETE FROM t;\n    @changed 1\n}\n",
            2,
            "a statement of a setup has no expectation",
        ),
        (
            "test t {\n    SELECT 1;\n    @bless\n    @count 1\n}\n",
            2,
            "`@bless` stands alone",
        ),
        (
            "test t {\n    SELECT 1;\n    @rows {\n        1 2\n    }\n}\n",
            4,
            "not a row",
        ),
        (
            "test t {\n    SELECT 1;\n    @rows {\n        1,\n    }\n}\n",
            4,
            "not a row",
        ),
        (
            "test t {\n    SELECT 1;\n    @rows {\n        1\n",
            3,
            "`@rows` not closed",
        ),
        (
            "test t {\n    SELECT x;\n           ^\n    @error Name\n    @span 7..8\n}\n",
            2,
            "carets and `@span` both",
        ),
        ("test t {\n    SELECT 1\n}\n", 2, "no line ending in `;`"),
        (
            "test t {\n    SELECT 1;\n           ^\n}\n",
            2,
            "carets with no `@error`",
        ),
        (
            "test t {\n    SELECT 1;\n    @span none\n}\n",
            2,
            "`@span` with no `@error`",
        ),
        (
            "test t {\n    SELECT 1;\n    @columns a\n}\n",
            2,
            "needs `@rows` or `@count`",
        ),
        (
            "test t {\n    SELECT 1;\n    @columns a INTEGER, b\n    @count 1\n}\n",
            3,
            "all or none",
        ),
        ("test t {\n    @nope\n}\n", 2, "no directive `@nope`"),
        (
            "test t {\n    @params 1\n    @parse\n    SELECT 1;\n}\n",
            2,
            "`@params` on a `@parse`",
        ),
        (
            "test t {\n    @parse\n    SELECT 1;\n    @count 1\n}\n",
            3,
            "a `@parse` statement expects",
        ),
        (
            "test t {\n    @parse\n    SELECT 1;\n    @error Name\n}\n",
            3,
            "a `@parse` statement expects",
        ),
        (
            "test t {\n    @params 1\n}\n",
            2,
            "a directive with no statement",
        ),
        (
            "test t {\n           ^\n}\n",
            2,
            "a caret line with no statement",
        ),
        (
            "test t {\n    SELECT 1;\n    @error Nope\n}\n",
            3,
            "not a variant",
        ),
        (
            "test t {\n    SELECT 1;\n    @error Name Nope\n}\n",
            3,
            "not a `NameError`",
        ),
        (
            "test t {\n    SELECT 1;\n    @error Parse message\n}\n",
            3,
            "in double quotes",
        ),
        (
            "test t {\n    SELECT 1;\n    @error Parse \"a\" b\n}\n",
            3,
            "more after the detail",
        ),
        (
            "test t {\n    SELECT 1;\n    @span 2..1\n    @error Parse\n}\n",
            3,
            "@span",
        ),
        (
            "test t {\n    SELECT 1;\n           ^ ^\n    @error Parse\n}\n",
            2,
            "two runs",
        ),
        (
            "test t {\n    SELECT 1;\n                ^\n    @error Parse\n}\n",
            2,
            "past the end",
        ),
        (
            "test t {\n    SELECT a,\n    ^\n      b;\n      ^\n    @error Parse\n}\n",
            2,
            "draw no span",
        ),
        (
            "test t {\n    SELECT 1;\n           ^\n           ^\n    @error Parse\n}\n",
            4,
            "a second caret line",
        ),
        (
            "setup s {\n    SELECT 1;\n    @count 1\n}\n",
            2,
            "a setup has no expectation",
        ),
        ("setup s {\n    @commit\n}\n", 2, "in a setup"),
        (
            "test t {\n    @params :a = 1, 2\n    SELECT 1;\n}\n",
            2,
            "a positional value after a named one",
        ),
        ("@skip \"a\"\nsetup s {\n}\n", 1, "go before a test"),
        ("@skip \"a\"\n", 1, "no test after it"),
        ("test t\n", 1, "expected `test <name> {`"),
        ("test a.b {\n}\n", 1, "expected `test <name> {`"),
        ("SELECT 1;\n", 1, "expected `setup`, `test`"),
        // A statement without its `;` stops at the `}` of its block, and does not run on
        // into the next test.
        (
            "test a {\n    SELECT 1\n}\n\ntest b {\n    SELECT 2;\n    @error Parse\n}\n",
            2,
            "before the `}` of its block",
        ),
        // A line that begins with `^` and is not a caret line, at the step level, inside a
        // statement and under its last line.
        ("test t {\n\t^\n}\n", 2, "no tabs"),
        (
            "test t {\n    SELECT a,\n\t       ^\n    b;\n}\n",
            3,
            "no tabs",
        ),
        (
            "test t {\n\tDROP TABLE nope;\n\t           ^^^^\n\t@error Name\n}\n",
            3,
            "no tabs",
        ),
        (
            "test t {\n    SELECT 1;\n           ^ x\n    @error Parse\n}\n",
            3,
            "nothing after the carets",
        ),
        (
            "@skip \"later\"\ntest t {\n    SELECT 1;\n    @bless\n}\n",
            2,
            "a skipped test holds `@bless`",
        ),
        (
            "test t {\n    @commit rejected\n}\n",
            2,
            "not a transaction's name: `rejected`",
        ),
        (
            "test t {\n    SELECT 1;\n    @columns 1abc\n    @count 1\n}\n",
            3,
            "starts with a digit",
        ),
        ("test t {\n    @insert 1t {}\n}\n", 2, "starts with a digit"),
        (
            "test t {\n    SELECT x;\n    @error Db\n    @span 7..8\n}\n",
            2,
            "have no span",
        ),
        // Named transactions, checked as the test is read.
        (
            "test t {\n    @begin a\n    @begin a\n    @commit a\n}\n",
            3,
            "`@begin a`, and `a` is open",
        ),
        (
            "test t {\n    @commit a\n}\n",
            2,
            "no transaction `a` is open",
        ),
        (
            "test t {\n    @rollback a\n}\n",
            2,
            "no transaction `a` is open",
        ),
        (
            "test t {\n    @in a\n    SELECT * FROM t;\n}\n",
            3,
            "`@in a`, and no transaction `a` is open",
        ),
        (
            "test t {\n    @in a\n    @insert t {}\n}\n",
            3,
            "`@in a`, and no transaction `a` is open",
        ),
        (
            "test t {\n    @begin a\n    @commit a\n    @in a\n    SELECT * FROM t;\n}\n",
            5,
            "no transaction `a` is open",
        ),
        ("test t {\n    @begin a\n}\n", 2, "still open at the end"),
        (
            "test t {\n    @begin a\n    @begin b\n    @rollback a\n}\n",
            3,
            "`b`, begun here, is still open",
        ),
        (
            "@skip \"later\"\ntest t {\n    @begin a\n}\n",
            3,
            "still open at the end",
        ),
        (
            "test t {\n    @begin a\n    @in a\n    @parse\n    SELECT 1;\n    @rollback a\n}\n",
            3,
            "`@in` on a `@parse` statement",
        ),
        (
            "test t {\n    @begin a\n    @commit a done\n}\n",
            3,
            "expected `rejected`",
        ),
        (
            "test t {\n    @begin a\n    @commit a rejected serialisation\n}\n",
            3,
            "expected `serialization`, `constraint`",
        ),
        (
            "test t {\n    @begin a\n    @commit a rejected constraint t row 2\n}\n",
            3,
            "expected `index`",
        ),
        (
            "test t {\n    @begin a\n    @commit a rejected serialization t row x\n}\n",
            3,
            "not a number after `row`",
        ),
        (
            "test t {\n    @begin a\n    @commit a rejected serialization t row 1 more\n}\n",
            3,
            "more after the rejection's detail",
        ),
        (
            "test t {\n    @begin a\n    @commit a rejected constraint t index 70000\n}\n",
            3,
            "not an index's id",
        ),
        (
            "test t {\n    @begin a\n    @commit a rejected serialization #x\n}\n",
            3,
            "not a table's id",
        ),
    ];
    for &(text, line, holds) in cases {
        assert_refused(text, line, holds);
    }
}

/// `@span none` is allowed on the variants that never have a span or may have none;
/// a quoted name of `@columns` that starts with a digit is read.
#[test]
fn errors_with_no_span_and_quoted_names() {
    let script = parse(
        "test t {\n    SELECT x;\n    @error Db\n    @span none\n    SELECT 1;\n    @columns \"1abc\"\n    @count 1\n}\n",
    );
    let steps = &script.tests[0].steps;
    assert!(matches!(
        &statement(&steps[0]).expect,
        Expect::Error(ErrorExpect {
            variant: Variant::Db,
            span: SpanExpect::None,
            ..
        })
    ));
    assert!(matches!(
        &statement(&steps[1]).expect,
        Expect::Result { columns: Some(Columns { names, .. }), .. } if names == &["1abc"]
    ));
}

/// The details of `Type`, `Evaluation` and `Parameter`: `Type`'s `what` and the types
/// found, `NULL` for none; `Evaluation`'s `what`; `Parameter`'s kind and the
/// parameter, with a span or `@span none`.
#[test]
fn the_details_of_the_expressions_errors() {
    let script = parse(concat!(
        "test t {
",
        "    SELECT 1;
",
        "    @error Type \"`=` takes two values of one type\" TEXT, NULL
",
        "    SELECT 1;
",
        "    @error Type \"`WHERE` takes a BOOLEAN\" integer
",
        "    SELECT 1;
",
        "    @error Evaluation \"integer overflow\"
",
        "    SELECT ?;
",
        "           ^
",
        "    @error Parameter NoValue ?1
",
        "    SELECT 1;
",
        "    @error Parameter Unused :a b
",
        "    @span none
",
        "    SELECT 1;
",
        "    @error Parameter Unused
",
        "}
",
    ));
    let details: Vec<Option<Detail>> = script.tests[0]
        .steps
        .iter()
        .map(|step| match &statement(step).expect {
            Expect::Error(e) => e.detail.clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        details,
        [
            Some(Detail::Type {
                what: "`=` takes two values of one type".into(),
                found: vec![Some(Type::Text), None],
            }),
            Some(Detail::Type {
                what: "`WHERE` takes a BOOLEAN".into(),
                found: vec![Some(Type::Integer)],
            }),
            Some(Detail::Message("integer overflow".into())),
            Some(Detail::Parameter(
                ParameterError::NoValue,
                Some("?1".into())
            )),
            Some(Detail::Parameter(
                ParameterError::Unused,
                Some(":a b".into())
            )),
            Some(Detail::Parameter(ParameterError::Unused, None)),
        ]
    );
    let Expect::Error(e) = &statement(&script.tests[0].steps[3]).expect else {
        unreachable!()
    };
    assert_eq!(e.span, SpanExpect::At(Span::new(11, 12)));
    for (text, holds) in [
        ("@error Type 1", "`Type`'s detail is its `what`"),
        ("@error Type \"x\"", "ends with the types found"),
        (
            "@error Type \"x\" TEXT INTEGER",
            "expected `,` after a type",
        ),
        ("@error Type \"x\" WORD", "not a type"),
        ("@error Evaluation x", "in double quotes"),
        ("@error Parameter Gone ?1", "not a `ParameterError`"),
    ] {
        let script = format!(
            "test t {{
    SELECT 1;
    {text}
}}
"
        );
        assert_refused(&script, 3, holds);
    }
}
