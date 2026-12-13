//! Functions (`docs/sql-functions-plan.md`, sections 3 to 7, `functions`): each
//! function at its edges, NULL in each place of each, the refusals and their order,
//! the name by the rule, `coalesce` stopping, a call folded and one left to fail at a
//! row, the 16 MiB edge, a call in every place an expression stands, and a result
//! column's name and type. What a script file can hold of them is in
//! `sqltests/select/functions.sqltest`, `arithmetic/functions.sqltest` and
//! `logic/null.sqltest`.

use super::support::{Sim, assert_invalid, assert_name, assert_unsupported, at, first, query};
use super::support::{query_with, run, setup_tables};
use crate::engine::Engine;
use crate::model::tables::{Collations, Db, Tx, Type, Value};
use crate::sql::{self, Error, MAX_TEXT, NameError, Params, Span};
use crate::test_support::SimCluster;

/// A transaction with `one`, a table of one row, `none`, a table of none, and `t`, a
/// table of three rows with a column of each type, NULLs in the third.
fn setup(name: &str) -> (SimCluster, Engine<Sim>, Db<Sim>) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE one (i INTEGER)",
        "INSERT INTO one VALUES (0)",
        "CREATE TABLE none (i INTEGER)",
        "CREATE TABLE t (id INTEGER, i INTEGER, r REAL, s TEXT, n TEXT COLLATE nocase, \
         b BLOB, o BOOLEAN)",
        "INSERT INTO t VALUES (1, -7, -2.5, 'héllo', 'Ann', x'0102', TRUE), \
         (2, 9, 0.5, 'ab', 'ann', x'', FALSE), \
         (3, NULL, NULL, NULL, NULL, NULL, NULL)",
    ] {
        run(&mut tx, text).unwrap_or_else(|err| panic!("{text}: {err:?}"));
    }
    tx.commit().unwrap();
    (c, engine, db)
}

/// The value of `expr` on the one row of `one`.
#[track_caller]
fn value(tx: &mut Tx<Sim>, expr: &str) -> Value {
    let rows = query(tx, &format!("SELECT {expr} FROM one"));
    rows[0][0].clone()
}

/// The error of `SELECT <expr> FROM one`.
#[track_caller]
fn error(tx: &mut Tx<Sim>, expr: &str) -> Error {
    let text = format!("SELECT {expr} FROM one");
    let prepared = sql::prepare(&text).unwrap();
    match sql::execute(tx, &prepared, &Params::new()) {
        Ok(result) => panic!("{text}: {:?}", result.rows()),
        Err(err) => err,
    }
}

/// Asserts that `SELECT <expr> FROM one` fails when the row reaches `call` with the
/// evaluation error `what`, at `call`'s span.
#[track_caller]
fn assert_fails(tx: &mut Tx<Sim>, expr: &str, call: &str, what: &str) {
    let text = format!("SELECT {expr} FROM one");
    match error(tx, expr) {
        Error::Evaluation { what: w, span } => {
            assert_eq!((w, span), (what, at(&text, call)), "{text}")
        }
        err => panic!("{text}: {err:?}"),
    }
}

fn text(s: &str) -> Value {
    Value::text(s)
}

fn int(i: i64) -> Value {
    Value::Integer(i)
}

fn real(r: f64) -> Value {
    Value::Real(r)
}

fn blob(b: &[u8]) -> Value {
    Value::blob(b)
}

/// Each function at the edges of section 4's notes.
#[test]
fn each_function_at_its_edges() {
    let (_c, _magoi, db) = setup("sql_functions_edges");
    let mut tx = db.begin().unwrap();
    let cases: Vec<(&str, Value)> = vec![
        // `length` counts characters, not bytes, and not what a reader sees as one.
        ("length('héllo')", int(5)),
        ("length('e\u{301}')", int(2)),
        ("length('')", int(0)),
        ("length(x'0102ff')", int(3)),
        ("length(x'')", int(0)),
        // ASCII letters alone.
        ("lower('AbÉ1')", text("abÉ1")),
        ("upper('aBé1')", text("ABé1")),
        // The positions that exist; a `start` below 1 allowed.
        ("substr('hello', 0, 3)", text("he")),
        ("substr('hello', 4, 10)", text("lo")),
        ("substr('hello', 9)", text("")),
        ("substr('hello', 2)", text("ello")),
        ("substr('hello', 1, 0)", text("")),
        ("substr('hello', -1, 3)", text("h")),
        ("substr('héllo', 2, 2)", text("él")),
        ("substr(x'01020304', 2, 2)", blob(&[2, 3])),
        ("substr(x'01020304', 0)", blob(&[1, 2, 3, 4])),
        // `start + count` worked out without overflow.
        (
            "substr('hello', 9223372036854775807, 9223372036854775807)",
            text(""),
        ),
        (
            "substr('hello', -9223372036854775808, 9223372036854775807)",
            text(""),
        ),
        (
            "substr('hello', -9223372036854775807, 9223372036854775807)",
            text(""),
        ),
        (
            "substr('hello', -9223372036854775805, 9223372036854775807)",
            text("h"),
        ),
        // The spaces alone, or the characters given, exactly, from each end.
        ("trim('  a b  ')", text("a b")),
        ("ltrim('  a b  ')", text("a b  ")),
        ("rtrim('  a b  ')", text("  a b")),
        ("trim(' \ta\t ')", text("\ta\t")),
        ("trim('xxaxx', 'x')", text("a")),
        ("trim('abcba', 'ab')", text("c")),
        ("ltrim('abcba', 'ab')", text("cba")),
        ("rtrim('abcba', 'ab')", text("abc")),
        ("trim('XxaxX', 'x')", text("XxaxX")),
        ("trim('ééaé', 'é')", text("a")),
        ("trim('aa', '')", text("aa")),
        ("trim('aa', 'a')", text("")),
        // From the left, not overlapping, exactly; an empty `from` gives `s`.
        ("replace('aaa', 'aa', 'b')", text("ba")),
        ("replace('abcabc', 'bc', '')", text("aa")),
        ("replace('abc', '', 'x')", text("abc")),
        ("replace('aXa', 'x', 'y')", text("aXa")),
        ("replace('é', 'é', 'e')", text("e")),
        // A position in characters; 0 if none; 1 for an empty `part`.
        ("instr('hello', 'l')", int(3)),
        ("instr('héllo', 'l')", int(3)),
        ("instr('abc', '')", int(1)),
        ("instr('', '')", int(1)),
        ("instr('abc', 'd')", int(0)),
        ("instr('aBc', 'b')", int(0)),
        ("concat('a', 'b')", text("ab")),
        ("concat('a', '', 'é', 'c')", text("aéc")),
        ("abs(-5)", int(5)),
        ("abs(5)", int(5)),
        ("abs(9223372036854775807)", int(i64::MAX)),
        ("abs(-9223372036854775807)", int(i64::MAX)),
        ("abs(-2.5)", real(2.5)),
        ("abs(-0.0)", real(0.0)),
        ("abs(0.0)", real(0.0)),
        // A half away from zero.
        ("round(2.5)", real(3.0)),
        ("round(-2.5)", real(-3.0)),
        ("round(2.4)", real(2.0)),
        ("round(-0.4)", real(-0.0)),
        ("round(1e300)", real(1e300)),
        ("floor(-1.5)", real(-2.0)),
        ("floor(1.5)", real(1.0)),
        ("ceil(-1.5)", real(-1.0)),
        ("ceil(1.2)", real(2.0)),
        // The sign of `a`.
        ("mod(7, 2)", int(1)),
        ("mod(-7, 2)", int(-1)),
        ("mod(7, -2)", int(1)),
        ("mod(-7, -2)", int(-1)),
        ("mod(-9223372036854775808, -1)", int(0)),
        ("mod(-9223372036854775808, 9223372036854775807)", int(-1)),
        ("coalesce(NULL, 2, 3)", int(2)),
        ("coalesce(1, NULL)", int(1)),
        ("coalesce(NULL, NULL)", Value::Null),
        ("coalesce(NULL, 'a')", text("a")),
        // As `=` compares: an INTEGER against a REAL exactly, TEXT by the collation.
        ("nullif(1, 1)", Value::Null),
        ("nullif(1, 2)", int(1)),
        ("nullif(1, 1.0)", Value::Null),
        (
            "nullif(9007199254740993, 9007199254740992.0)",
            int(9_007_199_254_740_993),
        ),
        ("nullif('a', 'A')", text("a")),
        ("nullif('a', 'A' COLLATE nocase)", Value::Null),
        ("nullif('a' COLLATE nocase, 'A')", Value::Null),
        ("nullif(x'01', x'01')", Value::Null),
        ("nullif(TRUE, FALSE)", Value::Boolean(true)),
        // A function of a function.
        ("upper(substr(concat('ab', 'cd'), 2, 2))", text("BC")),
        ("length(replace(trim('  aXa  '), 'X', 'yy'))", int(4)),
    ];
    for (expr, want) in cases {
        assert_eq!(value(&mut tx, expr), want, "{expr}");
    }
    // A REAL's sign: `abs` clears it, of a zero and of a NaN too.
    let Value::Real(zero) = value(&mut tx, "abs(-0.0)") else {
        panic!("a REAL");
    };
    assert!(zero.is_sign_positive());
    let Value::Real(round) = value(&mut tx, "round(-0.4)") else {
        panic!("a REAL");
    };
    assert!(round.is_sign_negative());
    let inf = Params::positional([Value::Real(f64::NEG_INFINITY)]);
    let rows = query_with(&mut tx, "SELECT abs(?), ceil(?1), round(?1) FROM one", &inf);
    let want = [f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY].map(Value::Real);
    assert_eq!(rows, [want]);
    let nan = Params::positional([Value::Real(-f64::NAN)]);
    let rows = query_with(
        &mut tx,
        "SELECT abs(?), round(?1), floor(?1) FROM one",
        &nan,
    );
    let Value::Real(abs) = rows[0][0] else {
        panic!("a REAL");
    };
    assert!(abs.is_nan() && abs.is_sign_positive());
    for v in &rows[0][1..] {
        assert!(matches!(v, Value::Real(r) if r.is_nan() && r.is_sign_negative()));
    }
}

/// The errors of section 6, each at the call's span, when a row reaches it.
#[test]
fn errors_at_a_row() {
    let (_c, _magoi, db) = setup("sql_functions_errors");
    let mut tx = db.begin().unwrap();
    let abs = "abs(-9223372036854775808)";
    assert_fails(&mut tx, abs, abs, "integer overflow");
    assert_fails(&mut tx, "mod(1, 0)", "mod(1, 0)", "division by zero");
    assert_fails(&mut tx, "mod(i, 0)", "mod(i, 0)", "division by zero");
    let substr = "substr('abc', 1, -1)";
    assert_fails(&mut tx, substr, substr, "a negative length");
    // Inside another call, at its own span.
    let expr = "length(substr('abc', 1, -1))";
    assert_fails(&mut tx, expr, substr, "a negative length");
    // NULL comes before a function's own error, but an argument after the NULL is
    // still evaluated, and its error raised.
    assert_eq!(value(&mut tx, "substr(NULL, 1, -1)"), Value::Null);
    assert_eq!(value(&mut tx, "mod(NULL, 0)"), Value::Null);
    assert_eq!(value(&mut tx, "abs(NULL + i)"), Value::Null);
    assert_fails(&mut tx, "mod(NULL, 1 / 0)", "1 / 0", "division by zero");
    assert_fails(
        &mut tx,
        "concat(NULL, lower(substr('a', 1, -1)))",
        "substr('a', 1, -1)",
        "a negative length",
    );
    // A constant that fails is left to fail at a row: no rows, no error.
    for expr in [abs, "mod(1, 0)", substr, "concat('a', substr('a', 1, -1))"] {
        let text = format!("SELECT {expr} FROM none");
        assert!(query(&mut tx, &text).is_empty(), "{text}");
    }
}

/// NULL in each place of each function gives NULL, but in `coalesce`, and as the
/// second argument of `nullif`; and the type of each such NULL.
#[test]
fn null_in_each_place() {
    let (_c, _magoi, db) = setup("sql_functions_null");
    let mut tx = db.begin().unwrap();
    let calls: [(&str, &[&str]); 17] = [
        ("length", &["'a'"]),
        ("lower", &["'a'"]),
        ("upper", &["'a'"]),
        ("substr", &["'abc'", "1", "2"]),
        ("trim", &["'a'", "'b'"]),
        ("ltrim", &["'a'", "'b'"]),
        ("rtrim", &["'a'", "'b'"]),
        ("replace", &["'a'", "'b'", "'c'"]),
        ("instr", &["'a'", "'b'"]),
        ("concat", &["'a'", "'b'", "'c'"]),
        ("abs", &["1"]),
        ("round", &["1.5"]),
        ("floor", &["1.5"]),
        ("ceil", &["1.5"]),
        ("mod", &["7", "2"]),
        ("coalesce", &["1", "2"]),
        ("nullif", &["1", "2"]),
    ];
    let mut checked = 0;
    for (name, args) in calls {
        for k in 0..args.len() {
            // An untyped NULL, and a NULL of the argument's type from the third row.
            for null in ["NULL", "nul"] {
                let mut written: Vec<String> = args.iter().map(|a| a.to_string()).collect();
                written[k] = if null == "NULL" {
                    "NULL".to_string()
                } else {
                    let column = match args[k] {
                        a if a.starts_with('\'') => "s",
                        a if a.contains('.') => "r",
                        _ => "i",
                    };
                    column.to_string()
                };
                let expr = format!("{name}({})", written.join(", "));
                let text = format!("SELECT {expr} FROM t WHERE id = 3");
                let got = query(&mut tx, &text)[0][0].clone();
                let want = match (name, k) {
                    ("coalesce", 0) => int(2),
                    ("coalesce", _) => int(1),
                    ("nullif", 1) => int(1),
                    _ => Value::Null,
                };
                assert_eq!(got, want, "{text}");
                checked += 1;
            }
        }
    }
    assert_eq!(checked, 2 * 30);
    // The types: one that follows an argument's has none when every such argument is
    // an untyped NULL; the others the table's.
    let types = |tx: &mut Tx<Sim>, text: &str| {
        let prepared = sql::prepare(text).unwrap();
        let result = sql::execute(tx, &prepared, &Params::new()).unwrap();
        result.types().to_vec()
    };
    assert_eq!(
        types(
            &mut tx,
            "SELECT abs(NULL), substr(NULL, 1), coalesce(NULL, NULL), nullif(NULL, 1), \
             length(NULL), lower(NULL), round(NULL), mod(NULL, NULL), instr(NULL, 'a') \
             FROM one"
        ),
        [
            None,
            None,
            None,
            None,
            Some(Type::Integer),
            Some(Type::Text),
            Some(Type::Real),
            Some(Type::Integer),
            Some(Type::Integer),
        ]
    );
    assert_eq!(
        types(
            &mut tx,
            "SELECT abs(r), substr(b, 1), coalesce(NULL, s, NULL), nullif(o, NULL) FROM t"
        ),
        [
            Some(Type::Real),
            Some(Type::Blob),
            Some(Type::Text),
            Some(Type::Boolean),
        ]
    );
}

/// `coalesce` stops at its first argument that is not NULL: an argument after it that
/// fails is not evaluated. Every other function evaluates all its arguments.
#[test]
fn coalesce_stops() {
    let (_c, _magoi, db) = setup("sql_functions_coalesce");
    let mut tx = db.begin().unwrap();
    assert_eq!(
        query(&mut tx, "SELECT coalesce(i, 1 / 0) FROM t WHERE id < 3"),
        [[int(-7)], [int(9)]]
    );
    let text = "SELECT coalesce(i, 1 / 0) FROM t";
    match run(&mut tx, text).unwrap_err() {
        Error::Evaluation { what, span } => {
            assert_eq!((what, span), ("division by zero", at(text, "1 / 0")))
        }
        err => panic!("{err:?}"),
    }
    // A constant first argument: folded where every argument is one, else not.
    assert_eq!(value(&mut tx, "coalesce(1, 1 / 0)"), int(1));
    assert_eq!(value(&mut tx, "coalesce(NULL, NULL, 3)"), int(3));
    // `nullif` evaluates both.
    assert_fails(&mut tx, "nullif(NULL, 1 / 0)", "1 / 0", "division by zero");
}

/// The name, by the rule of names: an unquoted one in any case, a quoted one exactly;
/// an aggregate refused by the walk before the table is looked for, and an unknown name
/// found by the binder after it.
#[test]
fn the_name_by_the_rule() {
    let (_c, _magoi, db) = setup("sql_functions_names");
    let mut tx = db.begin().unwrap();
    assert_eq!(
        query(
            &mut tx,
            r#"SELECT LENGTH(s), Length(s), "length"(s), lEnGtH(s) FROM t WHERE id = 2"#
        ),
        [[int(2), int(2), int(2), int(2)]]
    );
    let text = r#"SELECT "LENGTH"(s) FROM t"#;
    assert_name(
        run(&mut tx, text),
        NameError::NoFunction,
        "LENGTH",
        at(text, r#""LENGTH""#),
    );
    let text = "SELECT f(s) FROM t";
    assert_name(
        run(&mut tx, text),
        NameError::NoFunction,
        "f",
        Span::new(7, 8),
    );
    // An aggregate where none may stand is refused by the walk, before the table; one
    // in a select item, and an unknown name, after it.
    let text = "SELECT s FROM nope WHERE count(*) > 1";
    assert_invalid(
        run(&mut tx, text),
        "an aggregate function in `WHERE`",
        at(text, "count(*)"),
    );
    let text = "SELECT MAX(s) FROM nope";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "nope",
        at(text, "nope"),
    );
    let text = "SELECT f(s) FROM nope";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "nope",
        at(text, "nope"),
    );
    let text = "SELECT nocol, f(s) FROM t";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "nocol",
        at(text, "nocol"),
    );
    // A name the table lacks and a subquery inside it holding a `REGEXP`: the walk goes
    // into the call, and into the subquery.
    let text = "SELECT f((SELECT 1 FROM t WHERE s REGEXP 'x')) FROM nope";
    assert_unsupported(run(&mut tx, text), "REGEXP", Some(at(text, "s REGEXP 'x'")));
}

/// The refusals of a call, in section 3's order, with their spans.
#[test]
fn the_refusals_of_a_call() {
    let (_c, _magoi, db) = setup("sql_functions_refusals");
    let mut tx = db.begin().unwrap();
    let text = "SELECT length(*) FROM t";
    assert_invalid(
        run(&mut tx, text),
        "`*` as the argument of a function that is not `count`",
        at(text, "length(*)"),
    );
    let text = "SELECT upper(DISTINCT s) FROM t";
    assert_invalid(
        run(&mut tx, text),
        "`DISTINCT` in a function that is not an aggregate",
        at(text, "upper(DISTINCT s)"),
    );
    // The count before any argument is bound.
    let text = "SELECT length(nocol, 1) FROM t";
    assert_invalid(
        run(&mut tx, text),
        "`length` takes one argument",
        at(text, "length(nocol, 1)"),
    );
    let text = "SELECT abs('a', nocol) FROM t";
    assert_invalid(
        run(&mut tx, text),
        "`abs` takes one argument",
        at(text, "abs('a', nocol)"),
    );
    let counts = [
        ("lower()", "`lower` takes one argument"),
        ("upper(s, s)", "`upper` takes one argument"),
        ("substr(s)", "`substr` takes two or three arguments"),
        (
            "substr(s, 1, 2, 3)",
            "`substr` takes two or three arguments",
        ),
        ("trim()", "`trim` takes one or two arguments"),
        ("ltrim(s, s, s)", "`ltrim` takes one or two arguments"),
        ("rtrim()", "`rtrim` takes one or two arguments"),
        ("replace(s, s)", "`replace` takes three arguments"),
        ("instr(s)", "`instr` takes two arguments"),
        ("concat(s)", "`concat` takes two or more arguments"),
        ("round(r, 1)", "`round` takes one argument"),
        ("floor()", "`floor` takes one argument"),
        ("ceil(r, r)", "`ceil` takes one argument"),
        ("mod(i)", "`mod` takes two arguments"),
        ("coalesce(i)", "`coalesce` takes two or more arguments"),
        ("nullif(i, i, i)", "`nullif` takes two arguments"),
    ];
    for (call, what) in counts {
        let text = format!("SELECT {call} FROM t");
        assert_invalid(run(&mut tx, &text), what, at(&text, call));
    }
    // Then each argument, from left to right.
    let text = "SELECT substr(5, nocol) FROM t";
    match run(&mut tx, text).unwrap_err() {
        Error::Type { what, found, span } => assert_eq!(
            (what, found, span),
            (
                "`substr` takes TEXT or a BLOB, then INTEGERs",
                vec![Some(Type::Integer)],
                Span::new(14, 15)
            )
        ),
        err => panic!("{err:?}"),
    }
    let text = "SELECT substr(s, nocol, 'x') FROM t";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "nocol",
        at(text, "nocol"),
    );
    let text = "SELECT coalesce(1, 'a') FROM t";
    match run(&mut tx, text).unwrap_err() {
        Error::Type { what, found, span } => assert_eq!(
            (what, found, span),
            (
                "`coalesce` takes values of one type",
                vec![Some(Type::Integer), Some(Type::Text)],
                at(text, "coalesce(1, 'a')")
            )
        ),
        err => panic!("{err:?}"),
    }
    // An INTEGER and a REAL disagree too: `CAST` one.
    let text = "SELECT coalesce(i, NULL, r) FROM t";
    match run(&mut tx, text).unwrap_err() {
        Error::Type { found, span, .. } => assert_eq!(
            (found, span),
            (
                vec![Some(Type::Integer), Some(Type::Real)],
                at(text, "coalesce(i, NULL, r)")
            )
        ),
        err => panic!("{err:?}"),
    }
    // `nullif` compares as `=` does: two types that do not compare, at the call; two
    // collations of columns that differ.
    let text = "SELECT nullif(s, i) FROM t";
    match run(&mut tx, text).unwrap_err() {
        Error::Type { what, found, span } => assert_eq!(
            (what, found, span),
            (
                "`nullif` takes two values of one type",
                vec![Some(Type::Text), Some(Type::Integer)],
                at(text, "nullif(s, i)")
            )
        ),
        err => panic!("{err:?}"),
    }
    let text = "SELECT nullif(s, n) FROM t";
    assert_invalid(
        run(&mut tx, text),
        "two columns of different collations compared: write `COLLATE`",
        at(text, "nullif(s, n)"),
    );
    let text = "SELECT nullif(s, n COLLATE nope) FROM t";
    assert_name(
        run(&mut tx, text),
        NameError::NoCollation,
        "nope",
        at(text, "nope"),
    );
    // A column's collation the handle lacks, at the call, whose result is compared by it.
    let lacking = Db::with_collations(db.partition(), Collations::new().without("nocase"));
    let mut without = lacking.unwrap().begin().unwrap();
    let text = "SELECT nullif(n, 'a') FROM t";
    assert_name(
        run(&mut without, text),
        NameError::NoCollation,
        "nocase",
        at(text, "nullif(n, 'a')"),
    );
    assert_eq!(
        query(&mut without, "SELECT coalesce(n, 'a') FROM t WHERE id = 1"),
        [[Value::text("Ann")]]
    );
    // `round` takes a REAL alone: nothing converts by itself.
    let text = "SELECT round(5) FROM t";
    match run(&mut tx, text).unwrap_err() {
        Error::Type { what, found, span } => assert_eq!(
            (what, found, span),
            (
                "`round` takes a REAL",
                vec![Some(Type::Integer)],
                at(text, "5")
            )
        ),
        err => panic!("{err:?}"),
    }
}

/// A call whose arguments are all constants is folded when the plan is made, and one
/// that fails is left as it is, to fail at a row.
#[test]
fn a_call_folded() {
    let (_c, _magoi, db) = setup("sql_functions_folded");
    let tx = db.begin().unwrap();
    let plan = |text: &str| {
        let prepared = sql::prepare(text).unwrap();
        let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
        format!("{plan:?}")
    };
    let folded = plan("SELECT abs(-5), upper(concat('a', 'b')) FROM one");
    assert!(folded.contains("Const(Integer(5))"), "{folded}");
    assert!(folded.contains(r#"Const(Text("AB"))"#), "{folded}");
    assert!(!folded.contains("Call"), "{folded}");
    let left = plan("SELECT abs(-9223372036854775808), length(s) FROM t");
    assert!(left.contains("Call { function: Abs"), "{left}");
    assert!(left.contains("Call { function: Length"), "{left}");
    // A parameter is a constant when the plan is made.
    let prepared = sql::prepare("SELECT i FROM t WHERE s = lower(?)").unwrap();
    let params = Params::positional([Value::text("AB")]);
    let plan = format!("{:?}", sql::create_plan(&tx, &prepared, &params).unwrap());
    assert!(plan.contains(r#"Const(Text("ab"))"#), "{plan}");
}

/// A result longer than `MAX_TEXT` is `a value too long`, by one byte either side.
#[test]
fn the_16_mib_edge() {
    let (_c, _magoi, db) = setup("sql_functions_max_text");
    let mut tx = db.begin().unwrap();
    assert_eq!(MAX_TEXT, 16 * 1024 * 1024);
    let long = Params::positional([Value::text("a".repeat(MAX_TEXT - 1))]);
    let ok = [
        "length(concat(?, 'b'))",
        "length(replace(?, 'a', 'a'))",
        "length(replace(concat(?, 'b'), 'b', 'c'))",
    ];
    for expr in ok {
        let text = format!("SELECT {expr} FROM one");
        let rows = query_with(&mut tx, &text, &long);
        let want = if expr.contains("concat") {
            MAX_TEXT
        } else {
            MAX_TEXT - 1
        };
        assert_eq!(rows, [[int(want as i64)]], "{text}");
    }
    let too_long = [
        ("length(concat(?, 'bc'))", "concat(?, 'bc')"),
        (
            "length(replace(concat(?, 'b'), 'b', 'cd'))",
            "replace(concat(?, 'b'), 'b', 'cd')",
        ),
        ("length(concat(?, 'b', ?1))", "concat(?, 'b', ?1)"),
    ];
    for (expr, call) in too_long {
        let text = format!("SELECT {expr} FROM one");
        let prepared = sql::prepare(&text).unwrap();
        match sql::execute(&mut tx, &prepared, &long) {
            Err(Error::Evaluation { what, span }) => {
                assert_eq!(
                    (what, span),
                    ("a value too long", at(&text, call)),
                    "{text}"
                )
            }
            other => panic!("{text}: {:?}", other.map(|r| r.len())),
        }
    }
    // Every function's result is held to the limit, whatever its arguments: one given a
    // value past it fails, if what it gives is past it too.
    let text_past = Params::positional([Value::text("a".repeat(MAX_TEXT + 1))]);
    let blob_past = Params::positional([Value::blob(vec![1; MAX_TEXT + 1])]);
    for (expr, call, params) in [
        ("length(upper(?))", "upper(?)", &text_past),
        ("length(lower(?))", "lower(?)", &text_past),
        ("length(trim(?))", "trim(?)", &text_past),
        ("length(substr(?, 1))", "substr(?, 1)", &text_past),
        ("length(substr(?, 1))", "substr(?, 1)", &blob_past),
        (
            "length(replace(?, 'q', 'r'))",
            "replace(?, 'q', 'r')",
            &text_past,
        ),
        ("length(coalesce(?, 'b'))", "coalesce(?, 'b')", &text_past),
        ("length(coalesce(NULL, ?))", "coalesce(NULL, ?)", &blob_past),
        ("length(nullif(?, 'b'))", "nullif(?, 'b')", &text_past),
    ] {
        let text = format!("SELECT {expr} FROM one");
        let prepared = sql::prepare(&text).unwrap();
        match sql::execute(&mut tx, &prepared, params) {
            Err(Error::Evaluation { what, span }) => {
                assert_eq!(
                    (what, span),
                    ("a value too long", at(&text, call)),
                    "{text}"
                )
            }
            other => panic!("{text}: {:?}", other.map(|r| r.len())),
        }
    }
    let within = [
        ("length(substr(?, 2))", &text_past, int(MAX_TEXT as i64)),
        ("length(substr(?, 2))", &blob_past, int(MAX_TEXT as i64)),
        ("length(?)", &text_past, int(MAX_TEXT as i64 + 1)),
        ("instr(?, 'b')", &text_past, int(0)),
        ("length(nullif(?, ?1))", &text_past, Value::Null),
    ];
    for (expr, params, want) in within {
        let text = format!("SELECT {expr} FROM one");
        assert_eq!(query_with(&mut tx, &text, params), [[want]], "{text}");
    }
    // An argument past the limit made short enough.
    let shrunk = [
        ("length(replace(?, 'a', ''))", int(0)),
        ("length(trim(?, 'a'))", int(0)),
        ("length(ltrim(?, 'a'))", int(0)),
        ("length(rtrim(?, 'a'))", int(0)),
    ];
    for (expr, want) in shrunk {
        let text = format!("SELECT {expr} FROM one");
        assert_eq!(query_with(&mut tx, &text, &text_past), [[want]], "{text}");
    }
    // The limit is of bytes, not characters: `two` is at it, with half as many.
    let two = Params::positional([Value::text("é".repeat(MAX_TEXT / 2))]);
    let half = MAX_TEXT as i64 / 2;
    for (expr, want) in [
        ("length(?)", half),
        ("length(upper(?))", half),
        ("length(concat(?, ''))", half),
        ("length(replace(?, 'é', 'ee'))", 2 * half),
    ] {
        let text = format!("SELECT {expr} FROM one");
        assert_eq!(query_with(&mut tx, &text, &two), [[int(want)]], "{text}");
    }
    for (expr, params) in [
        ("concat(?, 'b')", &two),
        ("replace(?, 'é', 'eee')", &two),
        // An empty `from` gives the text back, which is held to the limit all the same.
        ("replace(?, '', 'x')", &text_past),
        ("ltrim(?)", &text_past),
        ("rtrim(?)", &text_past),
    ] {
        let text = format!("SELECT length({expr}) FROM one");
        let prepared = sql::prepare(&text).unwrap();
        match sql::execute(&mut tx, &prepared, params) {
            Err(Error::Evaluation { what, span }) => {
                assert_eq!((what, span), ("a value too long", at(&text, expr)))
            }
            other => panic!("{text}: {:?}", other.map(|r| r.len())),
        }
    }
    // One of constants fails where a row reaches it, and `none` has no row.
    let text = "SELECT concat(?, 'bc') FROM none";
    assert!(query_with(&mut tx, text, &long).is_empty());
    // Thirty `replace`s nested, each doubling its text, stop at the limit.
    let mut expr = "'ab'".to_string();
    for _ in 0..30 {
        expr = format!("replace({expr}, 'a', 'aa')");
    }
    let text = format!("SELECT length({expr}) FROM one");
    match run(&mut tx, &text).unwrap_err() {
        Error::Evaluation { what, .. } => assert_eq!(what, "a value too long"),
        err => panic!("{err:?}"),
    }
}

/// A call in every place an expression stands: a select item, a `WHERE`, a sort key,
/// a `LIMIT`, a value of `VALUES`, an assignment; and a result column's name and type.
#[test]
fn a_call_in_every_place() {
    let (_c, _magoi, db) = setup("sql_functions_places");
    let mut tx = db.begin().unwrap();
    let select = "SELECT id, length(s), upper(n) AS u FROM t WHERE length(s) > 2";
    let prepared = sql::prepare(select).unwrap();
    let result = sql::execute(&mut tx, &prepared, &Params::new()).unwrap();
    assert_eq!(result.columns(), ["id", "length(s)", "u"]);
    assert_eq!(
        result.types(),
        [Some(Type::Integer), Some(Type::Integer), Some(Type::Text)]
    );
    assert_eq!(result.rows(), [[int(1), int(5), text("ANN")]]);
    assert_eq!(
        query(&mut tx, "SELECT id FROM t ORDER BY coalesce(i, 0) DESC, id"),
        [[int(2)], [int(3)], [int(1)]]
    );
    assert_eq!(
        query(
            &mut tx,
            "SELECT id FROM t ORDER BY id LIMIT abs(-2) OFFSET mod(5, 4)"
        ),
        [[int(2)], [int(3)]]
    );
    run(
        &mut tx,
        "INSERT INTO t (id, s) VALUES (abs(-4), upper('x'))",
    )
    .unwrap();
    run(
        &mut tx,
        "UPDATE t SET s = concat(s, '!'), i = length(s) WHERE id = 4",
    )
    .unwrap();
    run(&mut tx, "DELETE FROM t WHERE instr(s, 'é') > 0").unwrap();
    assert_eq!(
        query(&mut tx, "SELECT id, i, s FROM t ORDER BY id"),
        [
            [int(2), int(9), text("ab")],
            [int(3), Value::Null, Value::Null],
            [int(4), int(1), text("X!")],
        ]
    );
    // A stored value is checked as now: `length` gives an INTEGER.
    let insert = "INSERT INTO t (s) VALUES (length('a'))";
    match run(&mut tx, insert).unwrap_err() {
        Error::Type { what, span, .. } => assert_eq!(
            (what, span),
            ("a value for a TEXT column", first(insert, "length('a')"))
        ),
        err => panic!("{err:?}"),
    }
}

/// A long set of characters trims as a short one does, and in time that grows with the two
/// lengths' sum: nothing stops a call part way (`docs/sql-stop-plan.md`, section 7).
#[test]
fn trim_of_a_long_set_of_characters() {
    let (_c, _magoi, db) = setup("functions_long_trim");
    let mut tx = db.begin().unwrap();
    let long = "b".repeat(400_000);
    let params = Params::positional([
        Value::text(format!("{long}é€ab{long}")),
        Value::text("a".repeat(400_000) + "éb"),
    ]);
    for (function, left) in [
        ("trim", "€".to_string()),
        ("ltrim", format!("€ab{long}")),
        ("rtrim", format!("{long}é€")),
    ] {
        let text = format!("SELECT {function}(?, ?) FROM one");
        assert!(
            query_with(&mut tx, &text, &params) == [[Value::text(left)]],
            "{function}"
        );
    }
}
