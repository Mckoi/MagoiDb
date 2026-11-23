//! Values and rows (section 4): every form read and written back to the same text;
//! the REAL forms; a TEXT over lines; text that is no value or no row; the comparison
//! of values and of rows, on rows given to it directly.

use crate::model::tables::Value;
use crate::sqltest::value::{
    Mismatch, Row, compare_rows, parse_row, parse_value, same, write_row, write_value,
};
use crate::test_support::Rng;

#[test]
fn every_form_reads_and_writes_back() {
    let cases: &[(&str, Value)] = &[
        ("NULL", Value::Null),
        ("0", Value::Integer(0)),
        ("1", Value::Integer(1)),
        ("-1", Value::Integer(-1)),
        ("9223372036854775807", Value::Integer(i64::MAX)),
        ("-9223372036854775808", Value::Integer(i64::MIN)),
        ("1.0", Value::Real(1.0)),
        ("-0.0", Value::Real(-0.0)),
        ("0.1", Value::Real(0.1)),
        ("1e300", Value::Real(1e300)),
        ("1e-7", Value::Real(1e-7)),
        ("1e16", Value::Real(1e16)),
        ("1.5e-300", Value::Real(1.5e-300)),
        ("inf", Value::Real(f64::INFINITY)),
        ("-inf", Value::Real(f64::NEG_INFINITY)),
        ("TRUE", Value::Boolean(true)),
        ("FALSE", Value::Boolean(false)),
        ("''", Value::text("")),
        ("'Ann'", Value::text("Ann")),
        ("'it''s'", Value::text("it's")),
        ("'a, b'", Value::text("a, b")),
        ("'café'", Value::text("café")),
        ("x''", Value::Blob(vec![])),
        ("x'0aff'", Value::Blob(vec![0x0a, 0xff])),
    ];
    for (text, value) in cases {
        let read = parse_value(text).unwrap_or_else(|err| panic!("{text}: {err}"));
        assert!(same(&read, value), "{text}: read {read:?}");
        assert_eq!(write_value(value), *text);
    }
    for (text, nan) in [("NaN", f64::NAN), ("-NaN", -f64::NAN)] {
        let Value::Real(read) = parse_value(text).unwrap() else {
            panic!("{text} is not a REAL");
        };
        assert!(read.is_nan());
        assert_eq!(read.is_sign_negative(), nan.is_sign_negative());
        assert_eq!(write_value(&Value::Real(nan)), text);
    }
}

/// Other spellings of one value are one expectation.
#[test]
fn other_spellings() {
    let cases: &[(&str, Value)] = &[
        ("null", Value::Null),
        ("true", Value::Boolean(true)),
        ("False", Value::Boolean(false)),
        ("1.50", Value::Real(1.5)),
        ("1E3", Value::Real(1000.0)),
        ("1e+3", Value::Real(1000.0)),
        ("15e-1", Value::Real(1.5)),
        ("X'0AFF'", Value::Blob(vec![0x0a, 0xff])),
        ("INF", Value::Real(f64::INFINITY)),
        ("  1  ", Value::Integer(1)),
    ];
    for (text, value) in cases {
        let read = parse_value(text).unwrap_or_else(|err| panic!("{text}: {err}"));
        assert!(same(&read, value), "{text}: read {read:?}");
    }
}

/// Rust's shortest text of an `f64` always has a point or an exponent, and reads
/// back as the same bits: over random bits, and over powers of ten.
#[test]
fn reals_write_with_a_point_or_an_exponent() {
    let mut rng = Rng::new(7);
    let random = (0..20_000).map(|_| f64::from_bits(rng.next()));
    let powers = (-320..=308).map(|e| format!("1e{e}").parse::<f64>().unwrap());
    let edges = [
        f64::MIN_POSITIVE,
        f64::MAX,
        f64::MIN,
        f64::EPSILON,
        5e-324,
        123456789.0,
    ];
    for x in random.chain(powers).chain(edges) {
        let text = write_value(&Value::Real(x));
        if x.is_finite() {
            assert!(text.contains(['.', 'e']), "{x:e} is written {text}");
        }
        let read = parse_value(&text).unwrap_or_else(|err| panic!("{text}: {err}"));
        assert!(same(&read, &Value::Real(x)), "{text} read back as {read:?}");
    }
}

/// A TEXT value can run over lines, the line feed part of it.
#[test]
fn a_text_over_lines() {
    let value = Value::text("a\nb'c\n");
    assert_eq!(write_value(&value), "'a\nb''c\n'");
    assert_eq!(parse_value("'a\nb''c\n'").unwrap(), value);
    assert_eq!(
        parse_row("1, 'x\ny', 2").unwrap(),
        vec![Value::Integer(1), Value::text("x\ny"), Value::Integer(2)]
    );
}

#[test]
fn rows_read_and_write_back() {
    let row = vec![
        Value::Null,
        Value::Integer(-3),
        Value::Real(2.5),
        Value::Boolean(true),
        Value::text("a, 'b'"),
        Value::Blob(vec![1, 2]),
    ];
    let text = "NULL, -3, 2.5, TRUE, 'a, ''b''', x'0102'";
    assert_eq!(write_row(&row), text);
    assert_eq!(parse_row(text).unwrap(), row);
    assert_eq!(
        parse_row("NULL,-3 ,2.5,  TRUE,'a, ''b''',x'0102'").unwrap(),
        row
    );
}

/// Text that is no value, or no row.
#[test]
fn the_wrong_text() {
    for text in [
        "",
        "abc",
        "1.",
        ".5",
        "1.e3",
        "1e",
        "--1",
        "1x",
        "'a",
        "x'0'",
        "x'0g'",
        "\"a\"",
        "9223372036854775808",
        "-9223372036854775809",
        "1e999",
        "1 2",
    ] {
        assert!(parse_value(text).is_err(), "{text:?} reads as a value");
    }
    for text in ["1,", "1,,2", ", 1", "1 2", "1; 2", "'a' 'b'"] {
        assert!(parse_row(text).is_err(), "{text:?} reads as a row");
    }
}

/// `1` is not `1.0`, `TRUE` is not `1`, `''` is not `NULL`, `0.0` is not `-0.0`, a
/// NaN matches a NaN of its sign whatever its payload, and `x'31'` is not `'1'`.
#[test]
fn values_are_compared_with_their_types() {
    let differ = [
        (Value::Integer(1), Value::Real(1.0)),
        (Value::Boolean(true), Value::Integer(1)),
        (Value::text(""), Value::Null),
        (Value::text("1"), Value::Integer(1)),
        (Value::Real(0.0), Value::Real(-0.0)),
        (Value::Real(f64::NAN), Value::Real(-f64::NAN)),
        (Value::Blob(b"1".to_vec()), Value::text("1")),
    ];
    for (a, b) in differ {
        assert!(!same(&a, &b), "{a:?} and {b:?}");
        assert!(!same(&b, &a), "{b:?} and {a:?}");
    }
    let payload = f64::from_bits(f64::NAN.to_bits() | 1);
    assert!(same(&Value::Real(payload), &Value::Real(f64::NAN)));
    assert!(same(&Value::Null, &Value::Null));
}

fn rows(text: &[&str]) -> Vec<Row> {
    text.iter().map(|t| parse_row(t).unwrap()).collect()
}

fn texts(rows: &[Row]) -> Vec<String> {
    rows.iter().map(|r| write_row(r)).collect()
}

fn strings(text: &[&str]) -> Vec<String> {
    text.iter().map(|t| t.to_string()).collect()
}

#[test]
fn rows_in_any_order() {
    let expected = rows(&["1, 1.5", "2, x'00'", "3, NaN"]);
    let shuffled = rows(&["3, NaN", "1, 1.5", "2, x'00'"]);
    assert_eq!(compare_rows(&expected, &shuffled, false), None);
    assert_eq!(compare_rows(&[], &[], false), None);

    let check = |expected: &[&str], got: &[&str], missing: &[&str], unexpected: &[&str]| {
        match compare_rows(&rows(expected), &rows(got), false) {
            Some(Mismatch::Rows {
                missing: m,
                unexpected: u,
            }) => {
                assert_eq!(
                    (texts(&m), texts(&u)),
                    (strings(missing), strings(unexpected))
                );
            }
            other => panic!("{expected:?} against {got:?}: {other:?}"),
        }
    };
    // A wrong value: a REAL for an INTEGER, a BLOB for a TEXT, a NaN of the other
    // sign, a NULL for an empty TEXT.
    check(&["1, 1.0"], &["1, 1"], &["1, 1.0"], &["1, 1"]);
    check(&["x'31'"], &["'1'"], &["x'31'"], &["'1'"]);
    check(&["NaN"], &["-NaN"], &["NaN"], &["-NaN"]);
    check(&["''"], &["NULL"], &["''"], &["NULL"]);
    // A row missing, and one not expected.
    check(&["1", "2"], &["1"], &["2"], &[]);
    check(&["1"], &["1", "2"], &[], &["2"]);
    // A row there twice and expected once, and the reverse.
    check(&["1", "2"], &["1", "2", "1"], &[], &["1"]);
    check(&["1", "1", "2"], &["2", "1"], &["1"], &[]);
}

#[test]
fn rows_in_order() {
    let expected = rows(&["1", "2", "1"]);
    assert_eq!(compare_rows(&expected, &expected, true), None);
    for got in [&["1", "1", "2"][..], &["1", "2"], &["1", "2", "1", "1"]] {
        let got = rows(got);
        assert_eq!(
            compare_rows(&expected, &got, true),
            Some(Mismatch::Order {
                expected: expected.clone(),
                got: got.clone()
            })
        );
    }
}
