//! `LIKE` (`docs/sql-functions-plan.md`, section 8, `like`): the wildcards in every
//! place, the empty pattern and value, characters of one to four bytes, each
//! collation, the escape, NULL in each place, `NOT LIKE`, a pattern from a column and
//! from a call, a constant pattern that fails, the types, and a pattern of fifty `%`
//! that must end. What a script file can hold of them is in
//! `sqltests/compare/like.sqltest`.

use super::support::{Sim, assert_invalid, assert_name, at, query, query_with, run};
use super::support::{run_committed, setup_tables};
use crate::model::tables::{Collations, Db, Tx, Type, Value};
use crate::sql::{self, Error, NameError, Params};

/// A database with `one`, a table of one row, `none`, one of none, and `t`, whose rows
/// hold a value, a pattern and an escape in columns of each collation.
fn setup(
    name: &str,
) -> (
    crate::test_support::SimCluster,
    crate::engine::Engine<Sim>,
    Db<Sim>,
) {
    let (c, engine, db) = setup_tables(name);
    for text in [
        "CREATE TABLE one (i INTEGER)",
        "INSERT INTO one VALUES (0)",
        "CREATE TABLE none (s TEXT)",
        "CREATE TABLE t (id INTEGER, v TEXT, n TEXT COLLATE nocase, p TEXT, e TEXT, b BLOB)",
        "INSERT INTO t VALUES \
         (1, 'Ann', 'Ann', 'A%', '!', x'00'), \
         (2, 'bob', 'bob', 'b_b', NULL, x'01'), \
         (3, NULL, NULL, NULL, '!', NULL), \
         (4, '50%', '50%', '50!%', '!', x'02'), \
         (5, 'a_c', 'A_C', 'a!_c', '!!', x'03')",
    ] {
        run_committed(&db, text).unwrap_or_else(|err| panic!("{text}: {err:?}"));
    }
    (c, engine, db)
}

/// `'value' LIKE 'pattern'`, both written as literals, on the one row of `one`: TRUE,
/// FALSE or NULL as `Some`/`None`.
#[track_caller]
fn like(tx: &mut Tx<Sim>, expr: &str) -> Option<bool> {
    match &query(tx, &format!("SELECT {expr} FROM one"))[0][0] {
        Value::Boolean(b) => Some(*b),
        Value::Null => None,
        other => panic!("{expr}: {other:?}"),
    }
}

/// The value and the pattern as parameters, so that nothing about them is folded by
/// their text: the pattern is still read once, a constant when the plan is made.
#[track_caller]
fn like_params(tx: &mut Tx<Sim>, value: &str, pattern: &str) -> bool {
    let params = Params::positional([Value::text(value), Value::text(pattern)]);
    let rows = query_with(tx, "SELECT ? LIKE ? FROM one", &params);
    rows[0][0] == Value::Boolean(true)
}

#[test]
fn the_wildcards_in_every_place() {
    let (_c, _magoi, db) = setup("sql_like_wildcards");
    let mut tx = db.begin().unwrap();
    let cases: [(&str, &str, bool); 40] = [
        // The whole value must match.
        ("ann", "ann", true),
        ("anna", "ann", false),
        ("an", "ann", false),
        ("", "", true),
        ("a", "", false),
        ("", "a", false),
        // `%` at the start, the middle and the end, matching nothing too.
        ("ann", "%", true),
        ("", "%", true),
        ("ann", "%nn", true),
        ("ann", "%ann", true),
        ("ann", "a%n", true),
        ("an", "a%n", true),
        ("ann", "ann%", true),
        ("ann", "an%x", false),
        ("abcbc", "a%bc", true),
        ("abcbd", "a%bc", false),
        // Several `%` together.
        ("ann", "%%", true),
        ("ann", "a%%n", true),
        ("ann", "%a%%n%", true),
        ("", "%%%", true),
        // `_` at the start, the middle and the end: one character, not none.
        ("ann", "_nn", true),
        ("nn", "_nn", false),
        ("ann", "a_n", true),
        ("ann", "an_", true),
        ("an", "an_", false),
        ("ann", "___", true),
        ("ann", "____", false),
        ("ann", "_%_", true),
        ("a", "_%_", false),
        // Characters of one to four bytes, each one character.
        ("é", "_", true),
        ("e\u{301}", "_", false),
        ("e\u{301}", "__", true),
        ("\u{20AC}", "_", true),
        ("\u{1F600}x", "_x", true),
        ("a\u{1F600}b", "a%b", true),
        ("a\u{1F600}b", "a_b", true),
        ("a\u{1F600}\u{1F600}b", "a_b", false),
        // Literals by the collation, here `binary`: exactly.
        ("Ann", "ann", false),
        ("ann", "a\u{1F600}n", false),
        ("x%y", "x%y", true),
    ];
    for (value, pattern, want) in cases {
        let text = format!("'{value}' LIKE '{pattern}'");
        assert_eq!(like(&mut tx, &text), Some(want), "{text}");
        assert_eq!(like_params(&mut tx, value, pattern), want, "{text}");
        let negated = format!("'{value}' NOT LIKE '{pattern}'");
        assert_eq!(like(&mut tx, &negated), Some(!want), "{negated}");
    }
}

/// The collation is found as a comparison's is: written, else a column's, else
/// `binary`; two columns that differ are `Invalid`, and one the handle lacks is
/// `NoCollation`.
#[test]
fn the_collation() {
    let (_c, _magoi, db) = setup("sql_like_collation");
    let mut tx = db.begin().unwrap();
    let ids = |tx: &mut Tx<Sim>, where_text: &str| -> Vec<i64> {
        let text = format!("SELECT id FROM t WHERE {where_text} ORDER BY id");
        query(tx, &text)
            .into_iter()
            .map(|row| match row[0] {
                Value::Integer(i) => i,
                _ => unreachable!(),
            })
            .collect()
    };
    // `binary` on `v`, `nocase` on `n`.
    assert_eq!(ids(&mut tx, "v LIKE 'a%'"), [5]);
    assert_eq!(ids(&mut tx, "n LIKE 'a%'"), [1, 5]);
    assert_eq!(ids(&mut tx, "n LIKE 'B_b'"), [2]);
    assert_eq!(ids(&mut tx, "v LIKE 'A%' COLLATE nocase"), [1, 5]);
    assert_eq!(ids(&mut tx, "v COLLATE nocase LIKE 'A%'"), [1, 5]);
    assert_eq!(ids(&mut tx, "n COLLATE binary LIKE 'a%'"), []);
    // A pattern from a column of the other collation needs `COLLATE`.
    let text = "SELECT id FROM t WHERE v LIKE n";
    assert_invalid(
        run(&mut tx, text),
        "two columns of different collations compared: write `COLLATE`",
        at(text, "v LIKE n"),
    );
    assert_eq!(ids(&mut tx, "v LIKE n COLLATE nocase"), [1, 2, 4, 5]);
    assert_eq!(ids(&mut tx, "v LIKE n COLLATE binary"), [1, 2, 4]);
    // The escape has no part in it: `e` is a `binary` column beside `n`.
    assert_eq!(ids(&mut tx, "id < 5 AND n LIKE 'a%' ESCAPE e"), [1]);
    // `nocase` on letters, not on a character outside ASCII.
    assert!(like(&mut tx, "'ÉCOLE' LIKE 'école' COLLATE nocase") == Some(false));
    assert!(like(&mut tx, "'École' LIKE 'école' COLLATE nocase") == Some(false));
    assert!(like(&mut tx, "'éCOLE' LIKE 'école' COLLATE nocase") == Some(true));
    assert!(like(&mut tx, "'[' LIKE '{' COLLATE nocase") == Some(false));
    // A collation the handle lacks: a column's at the `LIKE`, a written one at its name.
    let lacking = Db::with_collations(db.partition(), Collations::new().without("nocase")).unwrap();
    let mut tx = lacking.begin().unwrap();
    let text = "SELECT id FROM t WHERE n LIKE 'a%'";
    assert_name(
        run(&mut tx, text),
        NameError::NoCollation,
        "nocase",
        at(text, "n LIKE 'a%'"),
    );
    let text = "SELECT id FROM t WHERE v LIKE 'a%' COLLATE nocase";
    assert_name(
        run(&mut tx, text),
        NameError::NoCollation,
        "nocase",
        at(text, "nocase"),
    );
}

/// The escape: before `%`, `_`, itself and another character; of two characters, empty,
/// at the end of the pattern; a letter under `nocase`, found exactly.
#[test]
fn the_escape() {
    let (_c, _magoi, db) = setup("sql_like_escape");
    let mut tx = db.begin().unwrap();
    let cases: [(&str, Option<bool>); 14] = [
        ("'50%' LIKE '50!%' ESCAPE '!'", Some(true)),
        ("'500' LIKE '50!%' ESCAPE '!'", Some(false)),
        ("'a_c' LIKE 'a!_c' ESCAPE '!'", Some(true)),
        ("'abc' LIKE 'a!_c' ESCAPE '!'", Some(false)),
        ("'a!c' LIKE 'a!!c' ESCAPE '!'", Some(true)),
        ("'abc' LIKE 'a!bc' ESCAPE '!'", Some(true)),
        ("'a!c' LIKE 'a!c' ESCAPE '#'", Some(true)),
        // No escape without `ESCAPE`: a backslash is a backslash.
        ("'a\\%' LIKE 'a\\%'", Some(true)),
        ("'a%' LIKE 'a\\%'", Some(false)),
        // `%` as the escape: then `%%` is a `%`.
        ("'5%' LIKE '5%%' ESCAPE '%'", Some(true)),
        ("'5x' LIKE '5%%' ESCAPE '%'", Some(false)),
        // A letter as the escape under `nocase` is found exactly: `X` escapes, `x` is a
        // literal, which matches `X` and `x` in the value.
        ("'a_' COLLATE nocase LIKE 'aX_' ESCAPE 'X'", Some(true)),
        ("'ax_' COLLATE nocase LIKE 'ax_' ESCAPE 'X'", Some(true)),
        ("'aX' COLLATE nocase LIKE 'ax' ESCAPE 'X'", Some(true)),
    ];
    for (expr, want) in cases {
        assert_eq!(like(&mut tx, expr), want, "{expr}");
    }
    // An escape that is not one character, and a pattern that ends in its escape, fail
    // at a row, at the `LIKE`; with a NULL among the three, nothing is read.
    let failing = [
        (
            "'a' LIKE 'a' ESCAPE 'xy'",
            "a LIKE escape that is not one character",
        ),
        (
            "'a' LIKE 'a' ESCAPE ''",
            "a LIKE escape that is not one character",
        ),
        (
            "'a' LIKE 'a!' ESCAPE '!'",
            "a LIKE pattern that ends in its escape",
        ),
        (
            "'a' LIKE 'a!!!' ESCAPE '!'",
            "a LIKE pattern that ends in its escape",
        ),
    ];
    for (expr, what) in failing {
        let text = format!("SELECT {expr} FROM one");
        match run(&mut tx, &text).unwrap_err() {
            Error::Evaluation { what: w, span } => {
                assert_eq!((w, span), (what, at(&text, expr)), "{text}")
            }
            err => panic!("{text}: {err:?}"),
        }
        // On a table with no rows: no rows, no error.
        let text = format!("SELECT {expr} FROM none");
        assert!(query(&mut tx, &text).is_empty(), "{text}");
    }
    assert_eq!(like(&mut tx, "NULL LIKE 'a' ESCAPE 'xy'"), None);
    assert_eq!(like(&mut tx, "'a' LIKE NULL ESCAPE 'xy'"), None);
    assert_eq!(like(&mut tx, "'a' LIKE 'a!' ESCAPE NULL"), None);
    // From a column, read for each row: row 5's escape is two characters.
    let text = "SELECT id FROM t WHERE v LIKE p ESCAPE e";
    match run(&mut tx, text).unwrap_err() {
        Error::Evaluation { what, span } => assert_eq!(
            (what, span),
            (
                "a LIKE escape that is not one character",
                at(text, "v LIKE p ESCAPE e")
            )
        ),
        err => panic!("{err:?}"),
    }
    assert_eq!(
        query(
            &mut tx,
            "SELECT id FROM t WHERE id < 5 AND v LIKE p ESCAPE e"
        ),
        [[Value::Integer(1)], [Value::Integer(4)]]
    );
    assert_eq!(
        query(&mut tx, "SELECT id FROM t WHERE v LIKE p ESCAPE '!'"),
        [1, 2, 4, 5].map(|i| [Value::Integer(i)])
    );
}

/// NULL in each place gives NULL, `NOT LIKE` too; the value is still evaluated, and
/// its error raised, where the pattern is a constant NULL.
#[test]
fn null_in_each_place() {
    let (_c, _magoi, db) = setup("sql_like_null");
    let mut tx = db.begin().unwrap();
    for expr in [
        "NULL LIKE 'a'",
        "'a' LIKE NULL",
        "'a' LIKE 'a' ESCAPE NULL",
        "NULL NOT LIKE 'a'",
        "'a' NOT LIKE NULL",
        "CAST(NULL AS TEXT) LIKE '%'",
    ] {
        assert_eq!(like(&mut tx, expr), None, "{expr}");
    }
    assert_eq!(
        query(
            &mut tx,
            "SELECT v LIKE 'a%', v LIKE p, n NOT LIKE 'x', 'x' LIKE p ESCAPE e FROM t WHERE id = 3"
        ),
        [[Value::Null, Value::Null, Value::Null, Value::Null]]
    );
    let text = "SELECT CAST(1 / i AS TEXT) LIKE NULL FROM one";
    match run(&mut tx, text).unwrap_err() {
        Error::Evaluation { what, span } => {
            assert_eq!((what, span), ("division by zero", at(text, "1 / i")))
        }
        err => panic!("{err:?}"),
    }
}

/// A pattern from a column and from a call, read for each row; a constant pattern read
/// once when the plan is made, seen in the plan's `Debug` form.
#[test]
fn a_pattern_from_a_column_and_a_call() {
    let (_c, _magoi, db) = setup("sql_like_operands");
    let mut tx = db.begin().unwrap();
    assert_eq!(
        query(&mut tx, "SELECT id FROM t WHERE v LIKE p ORDER BY id"),
        [[Value::Integer(1)], [Value::Integer(2)]]
    );
    assert_eq!(
        query(
            &mut tx,
            "SELECT id FROM t WHERE n LIKE p COLLATE nocase ORDER BY id"
        ),
        [[Value::Integer(1)], [Value::Integer(2)]]
    );
    assert_eq!(
        query(
            &mut tx,
            "SELECT id FROM t WHERE v LIKE concat(substr(v, 1, 1), '%') AND id <> 3 ORDER BY id"
        ),
        [1, 2, 4, 5].map(|i| [Value::Integer(i)])
    );
    let plan = |text: &str| {
        let prepared = sql::prepare(text).unwrap();
        format!(
            "{:?}",
            sql::create_plan(&tx, &prepared, &Params::new()).unwrap()
        )
    };
    let read = plan("SELECT id FROM t WHERE v LIKE 'a!%_' ESCAPE '!'");
    assert!(
        read.contains("Read([Literal('a'), Literal('%'), One])"),
        "{read}"
    );
    let operands = plan("SELECT id FROM t WHERE v LIKE p");
    assert!(operands.contains("Operands"), "{operands}");
    // A constant pattern that cannot be read is left to be read at a row.
    let left = plan("SELECT id FROM t WHERE v LIKE 'a!' ESCAPE '!'");
    assert!(left.contains("Operands"), "{left}");
    // A `LIKE` of three constants is folded.
    let folded = plan("SELECT 'ab' LIKE 'a%' FROM one");
    assert!(folded.contains("Const(Boolean(true))"), "{folded}");
}

/// Each operand is TEXT or an untyped NULL, refused from left to right, each at its
/// own span; a BLOB too.
#[test]
fn the_types() {
    let (_c, _magoi, db) = setup("sql_like_types");
    let mut tx = db.begin().unwrap();
    let cases = [
        (
            "SELECT id FROM t WHERE id LIKE 'a'",
            "id",
            Some(Type::Integer),
        ),
        ("SELECT id FROM t WHERE b LIKE nope", "b", Some(Type::Blob)),
        ("SELECT id FROM t WHERE v LIKE 1", "1", Some(Type::Integer)),
        (
            "SELECT id FROM t WHERE v LIKE 'a' ESCAPE x'21'",
            "x'21'",
            Some(Type::Blob),
        ),
        (
            "SELECT id FROM t WHERE NULL LIKE TRUE ESCAPE 1",
            "TRUE",
            Some(Type::Boolean),
        ),
    ];
    for (text, operand, ty) in cases {
        match run(&mut tx, text).unwrap_err() {
            Error::Type { what, found, span } => assert_eq!(
                (what, found, span),
                ("`LIKE` takes TEXT", vec![ty], at(text, operand)),
                "{text}"
            ),
            err => panic!("{text}: {err:?}"),
        }
    }
    let text = "SELECT id FROM t WHERE v LIKE nope";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "nope",
        at(text, "nope"),
    );
    // The three operands are bound and checked, from left to right, before the
    // collation is found from the value and the pattern (section 11).
    let text = "SELECT id FROM t WHERE v LIKE n ESCAPE 5";
    match run(&mut tx, text).unwrap_err() {
        Error::Type { what, found, span } => assert_eq!(
            (what, found, span),
            (
                "`LIKE` takes TEXT",
                vec![Some(Type::Integer)],
                at(text, "5")
            )
        ),
        err => panic!("{text}: {err:?}"),
    }
    let text = "SELECT id FROM t WHERE v LIKE n ESCAPE nope";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "nope",
        at(text, "nope"),
    );
    // The result is a BOOLEAN; with no `WHERE`, a column of it.
    let prepared = sql::prepare("SELECT v LIKE 'a%' FROM t").unwrap();
    let result = sql::execute(&mut tx, &prepared, &Params::new()).unwrap();
    assert_eq!(result.types(), [Some(Type::Boolean)]);
}

/// A pattern of fifty `%` against a long value it does not match ends: the matcher's
/// work is bounded by the value's length times the pattern's.
#[test]
fn many_percents_end() {
    let (_c, _magoi, db) = setup("sql_like_percents");
    let mut tx = db.begin().unwrap();
    let pattern = format!("{}b", "%a".repeat(50));
    let value = "a".repeat(20_000);
    let started = std::time::Instant::now();
    assert!(!like_params(&mut tx, &value, &pattern));
    assert!(like_params(&mut tx, &format!("{value}b"), &pattern));
    assert!(!like_params(
        &mut tx,
        &value,
        &format!("{}b", "%".repeat(50))
    ));
    assert!(like_params(&mut tx, &value, &"%_".repeat(25)));
    let elapsed = started.elapsed();
    assert!(elapsed.as_secs() < 30, "{elapsed:?}");
}

/// A collation of the handle's own, of a column and written: two characters it calls equal
/// match, a wildcard is a wildcard, and it has no stem to read an index by.
#[test]
fn a_collation_of_the_handles_own() {
    let (_c, _magoi, db) = setup_tables("sql_like_own_collation");
    // Every vowel one letter, the rest as their bytes.
    let vowels = |a: &str, b: &str| {
        let one = |s: &str| s.replace(['a', 'e', 'i', 'o', 'u'], "a");
        one(a).cmp(&one(b))
    };
    let own = Collations::new().with("vowels", vowels);
    let own = Db::with_collations(db.partition(), own).unwrap();
    let mut tx = own.begin().unwrap();
    for text in [
        "CREATE TABLE w (id INTEGER PRIMARY KEY, v TEXT COLLATE vowels UNIQUE, b TEXT)",
        "INSERT INTO w VALUES (1, 'tin', 'tin'), (2, 'bat', 'bat'), (3, 'Tan', 'Tan'), \
         (4, 'tiny', 'tiny'), (5, 'thin', 'thin')",
    ] {
        run(&mut tx, text).unwrap_or_else(|err| panic!("{text}: {err:?}"));
    }
    let mut ids = |condition: &str| {
        let text = format!("SELECT id FROM w WHERE {condition} ORDER BY id");
        (query(&mut tx, &text).into_iter())
            .map(|row| match row[0] {
                Value::Integer(i) => i,
                _ => unreachable!(),
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(ids("v LIKE 'ton'"), [1]);
    assert_eq!(ids("v LIKE 'to%'"), [1, 4]);
    assert_eq!(ids("v LIKE '_u_'"), [1, 2, 3]);
    assert_eq!(ids("v NOT LIKE '%on%'"), [2]);
    assert_eq!(ids("v LIKE 'tin' COLLATE binary"), [1]);
    assert_eq!(ids("v LIKE 'ton' COLLATE nocase"), []);
    assert_eq!(ids("b LIKE 'ton'"), []);
    assert_eq!(ids("b LIKE 'ton' COLLATE vowels"), [1]);
    // A vowel as the escape is found exactly.
    assert_eq!(ids("v LIKE 'ta%' ESCAPE 'e'"), [1, 4]);
    assert_eq!(ids("v LIKE 'te%' ESCAPE 'e'"), []);
    // Read by a stem, up to `'ti'`, the column's index would give nothing: `'ti'` is `'ta'` here,
    // before `'th'`.
    assert_eq!(ids("v LIKE 'th%'"), [5]);
    let plan = query(&mut tx, "EXPLAIN SELECT id FROM w WHERE v LIKE 'th%'");
    assert_eq!(plan[0], [Value::text("scan w")], "{plan:?}");
}
