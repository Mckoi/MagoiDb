//! Quantified comparisons (`docs/sql-quantified-plan.md`, sections 4 to 6): each of the
//! twelve by hand over the cases of section 4, uncorrelated and correlated; `SOME` and
//! `!=`; the types, an INTEGER against REALs, and TEXT under `nocase`; each place an
//! expression stands, the writes among them; `= ANY` and `<> ALL` planned as `IN` and
//! `NOT IN`; how often one is run and how far a correlated one reads (by `exec::note`,
//! this plan's way, which a rewrite into joins would change); the refusals and their
//! order; nesting; the ten correlated against the same with the outer values written in;
//! and the twelve against the same statement written with `EXISTS`.

use super::joins::{rows_of, sorted, without_spans};
use super::subqueries::assert_evaluation;
use super::support::{
    Sim, assert_invalid, assert_name, assert_unsupported, at, query, run, setup_tables,
};
use crate::model::tables::{Tx, Type, Value};
use crate::sql::exec::note;
use crate::sql::{self, Error, NameError, Params};

/// The operands, `x.v` for `x.id` 1 to 6.
const OPERANDS: [Option<i64>; 6] = [Some(5), Some(10), Some(15), Some(20), Some(25), None];

/// The groups of `q.c`, by `q.g`: no row; two values; one value twice; a value and a
/// NULL; NULLs alone.
const GROUPS: [&str; 5] = [
    "none",
    "10 and 20",
    "20 twice",
    "10 and NULL",
    "NULLs alone",
];

/// Each of the twelve, and its value for each operand of [`OPERANDS`] over each group of
/// [`GROUPS`], by section 4's first table, worked by hand: `T`, `F` or `N` for NULL.
const TWELVE: [(&str, &str, [&str; 5]); 12] = [
    (
        "<",
        "ANY",
        ["FFFFFF", "TTTFFN", "TTTFFN", "TNNNNN", "NNNNNN"],
    ),
    (
        "<=",
        "ANY",
        ["FFFFFF", "TTTTFN", "TTTTFN", "TTNNNN", "NNNNNN"],
    ),
    (
        ">",
        "ANY",
        ["FFFFFF", "FFTTTN", "FFFFTN", "NNTTTN", "NNNNNN"],
    ),
    (
        ">=",
        "ANY",
        ["FFFFFF", "FTTTTN", "FFFTTN", "NTTTTN", "NNNNNN"],
    ),
    (
        "<>",
        "ANY",
        ["FFFFFF", "TTTTTN", "TTTFTN", "TNTTTN", "NNNNNN"],
    ),
    (
        "=",
        "ANY",
        ["FFFFFF", "FTFTFN", "FFFTFN", "NTNNNN", "NNNNNN"],
    ),
    (
        "<",
        "ALL",
        ["TTTTTT", "TFFFFN", "TTTFFN", "NFFFFN", "NNNNNN"],
    ),
    (
        "<=",
        "ALL",
        ["TTTTTT", "TTFFFN", "TTTTFN", "NNFFFN", "NNNNNN"],
    ),
    (
        ">",
        "ALL",
        ["TTTTTT", "FFFFTN", "FFFFTN", "FFNNNN", "NNNNNN"],
    ),
    (
        ">=",
        "ALL",
        ["TTTTTT", "FFFTTN", "FFFTTN", "FNNNNN", "NNNNNN"],
    ),
    (
        "=",
        "ALL",
        ["TTTTTT", "FFFFFN", "FFFTFN", "FNFFFN", "NNNNNN"],
    ),
    (
        "<>",
        "ALL",
        ["TTTTTT", "TFTFTN", "TTTFTN", "NFNNNN", "NNNNNN"],
    ),
];

/// `q (id, g, c)`, the groups; `x (id, v)`, the operands; `xg (id, g, v)`, every operand
/// in every group, its id `g * 10 + x.id`; `w (id, g, c)`, of no index, for the rows a
/// run reads; `e (v)`, empty; `f (id, i, r, s, n)`, of each type, TEXT of the two
/// collations.
fn setup(tx: &mut Tx<Sim>) {
    for text in [
        "CREATE TABLE q (id INTEGER PRIMARY KEY, g INTEGER, c INTEGER)",
        "INSERT INTO q VALUES (1, 2, 10), (2, 2, 20), (3, 3, 20), (4, 3, 20), (5, 4, 10), (6, 4, NULL), (7, 5, NULL), (8, 5, NULL)",
        "CREATE TABLE x (id INTEGER PRIMARY KEY, v INTEGER)",
        "INSERT INTO x VALUES (1, 5), (2, 10), (3, 15), (4, 20), (5, 25), (6, NULL)",
        "CREATE TABLE gs (g INTEGER)",
        "INSERT INTO gs VALUES (1), (2), (3), (4), (5)",
        "CREATE TABLE xg (id INTEGER PRIMARY KEY, g INTEGER, v INTEGER)",
        "INSERT INTO xg SELECT gs.g * 10 + x.id, gs.g, x.v FROM x, gs",
        "CREATE TABLE w (id INTEGER PRIMARY KEY, g INTEGER, c INTEGER)",
        "INSERT INTO w VALUES (1, 1, 1), (2, 1, 100), (3, 1, 2), (4, 1, 3)",
        "CREATE TABLE o (id INTEGER PRIMARY KEY, g INTEGER, v INTEGER)",
        "INSERT INTO o VALUES (1, 1, 50)",
        "CREATE TABLE e (v INTEGER)",
        "CREATE TABLE f (id INTEGER PRIMARY KEY, i INTEGER, r REAL, s TEXT, n TEXT COLLATE nocase, b BLOB, l BOOLEAN)",
        "INSERT INTO f VALUES (1, 1, 1.5, 'a', 'a', x'01', FALSE), (2, 3, 2.5, 'B', 'B', x'03', TRUE)",
    ] {
        if let Err(err) = run(tx, text) {
            panic!("{text}: {err:?}");
        }
    }
}

fn truth(c: char) -> Value {
    match c {
        'T' => Value::Boolean(true),
        'F' => Value::Boolean(false),
        _ => Value::Null,
    }
}

/// The one column of `text`'s rows.
#[track_caller]
fn column(tx: &mut Tx<Sim>, text: &str) -> Vec<Value> {
    query(tx, text)
        .into_iter()
        .map(|mut r| r.remove(0))
        .collect()
}

/// The one value of the one row of `text`.
#[track_caller]
fn one(tx: &mut Tx<Sim>, text: &str) -> Value {
    let rows = query(tx, text);
    assert_eq!(rows.len(), 1, "{text}: {rows:?}");
    rows[0][0].clone()
}

#[test]
fn the_twelve_by_hand() {
    let (_c, _magoi, db) = setup_tables("sql_quantified_twelve");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let operands: Vec<Value> = (OPERANDS.iter())
        .map(|v| v.map_or(Value::Null, Value::Integer))
        .collect();
    assert_eq!(column(&mut tx, "SELECT v FROM x ORDER BY id"), operands);
    for (op, quantifier, groups) in TWELVE {
        for (g, want) in groups.iter().enumerate() {
            let want: Vec<Value> = want.chars().map(truth).collect();
            let g = g + 1;
            // Uncorrelated: the group a constant.
            let text = format!(
                "SELECT v {op} {quantifier} (SELECT c FROM q WHERE g = {g}) FROM x ORDER BY id"
            );
            assert_eq!(column(&mut tx, &text), want, "{text} ({})", GROUPS[g - 1]);
            // Correlated: the group the outer row's.
            let text = format!(
                "SELECT v {op} {quantifier} (SELECT c FROM q WHERE q.g = xg.g) FROM xg \
                 WHERE xg.g = {g} ORDER BY id"
            );
            assert_eq!(column(&mut tx, &text), want, "{text} ({})", GROUPS[g - 1]);
        }
    }
}

#[test]
fn some_is_any_and_bang_eq_is_not_eq() {
    let (_c, _magoi, db) = setup_tables("sql_quantified_some");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    for (op, quantifier, groups) in TWELVE {
        for (g, want) in groups.iter().enumerate() {
            let want: Vec<Value> = want.chars().map(truth).collect();
            let g = g + 1;
            let mut spellings = vec![(op, quantifier)];
            if quantifier == "ANY" {
                spellings.push((op, "SOME"));
                spellings.push((op, "some"));
            }
            if op == "<>" {
                spellings.push(("!=", quantifier));
            }
            for (op, quantifier) in spellings {
                let text = format!(
                    "SELECT v {op} {quantifier} (SELECT c FROM q WHERE g = {g}) FROM x ORDER BY id"
                );
                assert_eq!(column(&mut tx, &text), want, "{text}");
            }
        }
    }
}

#[test]
fn the_types_and_the_collations() {
    let (_c, _magoi, db) = setup_tables("sql_quantified_types");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let (t, f, n) = (truth('T'), truth('F'), truth('N'));
    let cases: Vec<(&str, Value)> = vec![
        // An INTEGER against REALs, 1.5 and 2.5, and a REAL against INTEGERs, 1 and 3,
        // exactly, as numbers.
        ("2 > ALL (SELECT r FROM f)", f.clone()),
        ("3 > ALL (SELECT r FROM f)", t.clone()),
        ("2 > ANY (SELECT r FROM f)", t.clone()),
        ("1 > ANY (SELECT r FROM f)", f.clone()),
        ("2 <> ALL (SELECT r FROM f)", t.clone()),
        ("2 = ALL (SELECT r FROM f WHERE id = 1)", f.clone()),
        ("1.5 < ALL (SELECT i FROM f)", f.clone()),
        ("0.5 < ALL (SELECT i FROM f)", t.clone()),
        ("3.0 <= ALL (SELECT i FROM f WHERE id = 2)", t.clone()),
        ("3.0 = ALL (SELECT i FROM f WHERE id = 2)", t.clone()),
        ("2.9 >= ANY (SELECT i FROM f)", t.clone()),
        // TEXT by its collation: `n` is `nocase`, so its least is 'a' and its greatest
        // 'B', where `binary` would have them the other way round.
        ("'aa' > ANY (SELECT n FROM f)", t.clone()),
        ("'b' > ALL (SELECT n FROM f)", f.clone()),
        ("'A' <= ALL (SELECT n FROM f)", t.clone()),
        ("'A' < ALL (SELECT n FROM f)", f.clone()),
        ("'A' = ANY (SELECT n FROM f)", t.clone()),
        // `s` is `binary`: 'A' is below both, and 'c' above.
        ("'A' < ALL (SELECT s FROM f)", t.clone()),
        ("'c' > ALL (SELECT s FROM f)", t.clone()),
        ("'A' COLLATE binary < ALL (SELECT n FROM f)", t.clone()),
        ("'A' = ANY (SELECT s FROM f)", f.clone()),
        // BLOB and BOOLEAN by their own orders.
        (
            "x'02' > ANY (SELECT b FROM f) AND x'02' < ANY (SELECT b FROM f)",
            t.clone(),
        ),
        ("TRUE >= ALL (SELECT l FROM f)", t.clone()),
        ("FALSE = ALL (SELECT l FROM f)", f.clone()),
        // An untyped NULL's column: every comparison NULL.
        ("1 > ALL (SELECT NULL FROM f)", n.clone()),
    ];
    for (form, want) in cases {
        let text = format!("SELECT {form} FROM x WHERE id = 1");
        assert_eq!(one(&mut tx, &text), want, "{text}");
    }
    // Two columns of different collations, as `=` refuses them; a `COLLATE` settles it.
    let text = "SELECT id FROM f WHERE s > ALL (SELECT n FROM f)";
    assert_invalid(
        run(&mut tx, text),
        "two columns of different collations compared: write `COLLATE`",
        at(text, "s > ALL (SELECT n FROM f)"),
    );
    let text = "SELECT id FROM f WHERE s COLLATE nocase >= ALL (SELECT n FROM f)";
    assert_eq!(query(&mut tx, text), rows_of(&[&[2]]));
    // The type's refusal is the operator's own, at the whole form, for `= ANY` and
    // `<> ALL` too.
    for (form, what) in [
        (
            "'x' > ALL (SELECT i FROM f)",
            "`>` takes two values of one type",
        ),
        (
            "'x' = ANY (SELECT i FROM f)",
            "`=` takes two values of one type",
        ),
        (
            "'x' = SOME (SELECT i FROM f)",
            "`=` takes two values of one type",
        ),
        (
            "'x' <> ALL (SELECT i FROM f)",
            "`<>` takes two values of one type",
        ),
        (
            "'x' != ANY (SELECT i FROM f)",
            "`<>` takes two values of one type",
        ),
        (
            "TRUE <= ANY (SELECT i FROM f)",
            "`<=` takes two values of one type",
        ),
    ] {
        let text = format!("SELECT {form} FROM x");
        match run(&mut tx, &text).unwrap_err() {
            Error::Type {
                what: w,
                found,
                span,
            } => {
                assert_eq!(w, what, "{text}");
                assert_eq!(found.len(), 2, "{text}");
                assert_eq!(found[1], Some(Type::Integer), "{text}");
                assert_eq!(span, at(&text, form), "{text}");
            }
            err => panic!("{text}: {err:?}"),
        }
    }
    // Its type is BOOLEAN, and the select item is named by its text.
    let result = run(&mut tx, "SELECT v > ALL (SELECT c FROM q) FROM x").unwrap();
    assert_eq!(result.types(), [Some(Type::Boolean)]);
    assert_eq!(result.columns(), ["v > ALL (SELECT c FROM q)"]);
}

#[test]
fn in_each_place() {
    let (_c, _magoi, db) = setup_tables("sql_quantified_places");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // Over group 2, 10 and 20: `x.v > ALL` is TRUE for 25 alone.
    let all = "> ALL (SELECT c FROM q WHERE g = 2)";
    let cases: Vec<(String, Vec<Vec<Value>>)> = vec![
        (
            format!("SELECT id, v {all} FROM x WHERE id >= 4 ORDER BY id"),
            vec![
                vec![Value::Integer(4), Value::Boolean(false)],
                vec![Value::Integer(5), Value::Boolean(true)],
                vec![Value::Integer(6), Value::Null],
            ],
        ),
        (format!("SELECT id FROM x WHERE v {all}"), rows_of(&[&[5]])),
        (
            format!("SELECT x.id, f.id FROM x JOIN f ON f.i = 1 AND x.v {all}"),
            rows_of(&[&[5, 1]]),
        ),
        (
            format!("SELECT count(*) FROM x GROUP BY v {all} ORDER BY count(*)"),
            rows_of(&[&[1], &[1], &[4]]),
        ),
        (
            "SELECT g FROM q GROUP BY g HAVING count(*) >= ALL (SELECT count(*) FROM q GROUP BY g) ORDER BY g"
                .into(),
            rows_of(&[&[2], &[3], &[4], &[5]]),
        ),
        (
            format!("SELECT id FROM x WHERE id <= 5 ORDER BY v {all} DESC, id LIMIT 1"),
            rows_of(&[&[5]]),
        ),
        (
            format!("SELECT coalesce(v {all}, FALSE) FROM x WHERE id = 6"),
            vec![vec![Value::Boolean(false)]],
        ),
        (
            format!("SELECT count(*) FROM x WHERE NOT (v {all}) AND (v {all}) IS NOT NULL"),
            rows_of(&[&[4]]),
        ),
        (
            "SELECT id FROM x WHERE v < ANY (SELECT c FROM q WHERE c > ALL (SELECT v FROM x WHERE v < 15)) ORDER BY id"
                .into(),
            rows_of(&[&[1], &[2], &[3]]),
        ),
        (
            format!("SELECT sum(v) FROM x WHERE (SELECT max(c) FROM q) {all}"),
            vec![vec![Value::Null]],
        ),
        (
            format!("SELECT (SELECT max(c) FROM q WHERE q.c {all}) FROM x WHERE id = 1"),
            vec![vec![Value::Null]],
        ),
    ];
    for (text, want) in cases {
        assert_eq!(query(&mut tx, &text), want, "{text}");
    }
    // In each write: a value, an assignment, a `WHERE`, and a source query.
    run(
        &mut tx,
        "CREATE TABLE y (id INTEGER PRIMARY KEY, v INTEGER, k BOOLEAN)",
    )
    .unwrap();
    run(
        &mut tx,
        &format!("INSERT INTO y VALUES (1, 5, 30 {all}), (2, 25, 15 {all})"),
    )
    .unwrap();
    run(
        &mut tx,
        &format!("INSERT INTO y SELECT id + 10, v, v {all} FROM x WHERE v {all}"),
    )
    .unwrap();
    run(&mut tx, &format!("UPDATE y SET v = v + 100 WHERE v {all}")).unwrap();
    run(
        &mut tx,
        "UPDATE y SET k = v < ANY (SELECT c FROM q WHERE g = 2) WHERE id = 2",
    )
    .unwrap();
    run(
        &mut tx,
        "DELETE FROM y WHERE v = ANY (SELECT v FROM x WHERE id = 1)",
    )
    .unwrap();
    assert_eq!(
        query(&mut tx, "SELECT id, v, k FROM y ORDER BY id"),
        [
            vec![
                Value::Integer(2),
                Value::Integer(125),
                Value::Boolean(false)
            ],
            vec![
                Value::Integer(15),
                Value::Integer(125),
                Value::Boolean(true)
            ],
        ]
    );
}

#[test]
fn eq_any_is_in_and_not_eq_all_is_not_in() {
    let (_c, _magoi, db) = setup_tables("sql_quantified_in");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // Under `Rewrites::Merges`: the forms bound, none made a join
    // (`docs/sql-subquery-joins-plan.md`, section 18).
    let plan = |tx: &Tx<Sim>, text: &str| {
        let prepared = sql::prepare(text).unwrap();
        let merges = crate::sql::plan::Choices {
            rewrites: crate::sql::plan::Rewrites::Merges,
            ..crate::sql::plan::Choices::default()
        };
        without_spans(&sql::create_plan_with(tx, &prepared, &Params::new(), &merges).unwrap())
    };
    for (quantified, membership) in [
        (
            "SELECT id FROM x WHERE v = ANY (SELECT c FROM q)",
            "SELECT id FROM x WHERE v IN (SELECT c FROM q)",
        ),
        (
            "SELECT id FROM x WHERE v = SOME (SELECT c FROM q WHERE g = x.id)",
            "SELECT id FROM x WHERE v IN (SELECT c FROM q WHERE g = x.id)",
        ),
        (
            "SELECT id FROM x WHERE v <> ALL (SELECT c FROM q)",
            "SELECT id FROM x WHERE v NOT IN (SELECT c FROM q)",
        ),
        (
            "SELECT v != ALL (SELECT c FROM q) AS k FROM x",
            "SELECT v NOT IN (SELECT c FROM q) AS k FROM x",
        ),
    ] {
        assert_eq!(plan(&tx, quantified), plan(&tx, membership), "{quantified}");
        assert!(plan(&tx, quantified).contains("InSubquery"), "{quantified}");
        assert_eq!(
            query(&mut tx, quantified),
            query(&mut tx, membership),
            "{quantified}"
        );
    }
    // The other ten are a form of their own.
    let text = "SELECT id FROM x WHERE v <> ANY (SELECT c FROM q)";
    assert!(plan(&tx, text).contains("Quantified"));
}

#[test]
fn how_often_it_is_run_and_how_far_it_reads() {
    // How often a subquery is run, and how many rows a run reads, are this plan's way
    // (section 6), not a rule of the results.
    let (_c, _magoi, db) = setup_tables("sql_quantified_runs");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let runs = |tx: &mut Tx<Sim>, text: &str| {
        note::runs();
        query(tx, text);
        note::runs()
    };
    // Uncorrelated: once a statement, wherever it stands.
    assert_eq!(runs(&mut tx, "SELECT v > ALL (SELECT c FROM q) FROM x"), 1);
    assert_eq!(
        runs(
            &mut tx,
            "SELECT id FROM x WHERE v < ANY (SELECT c FROM q) OR v >= ALL (SELECT c FROM q)"
        ),
        2
    );
    // Not at all where nothing reaches it.
    for text in [
        "SELECT id FROM x WHERE FALSE AND v > ALL (SELECT c FROM q)",
        "SELECT v > ALL (SELECT c FROM q) FROM e",
        "SELECT id FROM x WHERE id > 100 AND v <> ANY (SELECT c FROM q)",
    ] {
        assert_eq!(runs(&mut tx, text), 0, "{text}");
    }
    // Run even for a NULL operand: over no rows it is not NULL.
    assert_eq!(
        one(
            &mut tx,
            "SELECT v > ALL (SELECT c FROM q WHERE g = 1) FROM x WHERE id = 6"
        ),
        Value::Boolean(true)
    );
    // Correlated: each time it is evaluated.
    assert_eq!(
        runs(
            &mut tx,
            "SELECT v > ALL (SELECT c FROM q WHERE q.g = xg.g) FROM xg"
        ),
        30
    );
    // What a run reads of `w`, whose values for `o`'s group are 1, 100, 2 and 3, by
    // `exec::note`: `o` is one row read, and each run scans `w`.
    let read = |tx: &mut Tx<Sim>, text: &str| {
        note::take();
        let rows = query(tx, text);
        (rows, note::take().1)
    };
    let correlated =
        |op: &str| format!("SELECT id FROM o WHERE {op} (SELECT c FROM w WHERE w.g = o.g)");
    // `50 > ALL` is decided FALSE at the second value, 100.
    assert_eq!(read(&mut tx, &correlated("v > ALL")), (vec![], 1 + 2));
    // `50 > ANY` is decided TRUE at the first, 1.
    assert_eq!(
        read(&mut tx, &correlated("v > ANY")),
        (rows_of(&[&[1]]), 1 + 1)
    );
    // `50 < ALL` at the first; `50 < ANY` at the second.
    assert_eq!(read(&mut tx, &correlated("v < ALL")), (vec![], 1 + 1));
    assert_eq!(
        read(&mut tx, &correlated("v < ANY")),
        (rows_of(&[&[1]]), 1 + 2)
    );
    // Undecided, every row: `200 > ALL` is TRUE.
    assert_eq!(
        read(&mut tx, &correlated("v + 150 > ALL")),
        (rows_of(&[&[1]]), 1 + 4)
    );
    // A NULL operand stops at the first row: the answer is NULL.
    assert_eq!(read(&mut tx, &correlated("NULL > ALL")), (vec![], 1 + 1));
    // Uncorrelated, every row, once, though the first value decides every row.
    assert_eq!(
        read(
            &mut tx,
            "SELECT id FROM o WHERE v > ANY (SELECT c FROM w WHERE g = 1)"
        ),
        (rows_of(&[&[1]]), 1 + 4)
    );
}

#[test]
fn the_refusals_and_their_order() {
    let (_c, _magoi, db) = setup_tables("sql_quantified_refusals");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // One column, for each quantifier and spelling, at the whole form.
    for form in [
        "v > ALL (SELECT id, c FROM q)",
        "v = ANY (SELECT * FROM q)",
        "v < SOME (SELECT id, c FROM q)",
        "v <> ALL (SELECT id, c FROM q)",
    ] {
        let text = format!("SELECT id FROM x WHERE {form}");
        assert_invalid(
            run(&mut tx, &text),
            "a subquery of more than one column after ANY or ALL",
            at(&text, form),
        );
    }
    // In a `LIMIT` or an `OFFSET`, at the form.
    for text in [
        "SELECT id FROM x LIMIT CAST(1 > ALL (SELECT c FROM q) AS INTEGER)",
        "SELECT id FROM x LIMIT 1 OFFSET CAST(1 > ALL (SELECT c FROM q) AS INTEGER)",
        "DELETE FROM x LIMIT CAST(1 > ALL (SELECT c FROM q) AS INTEGER)",
    ] {
        assert_unsupported(
            run(&mut tx, text),
            "a subquery in LIMIT or OFFSET",
            Some(at(text, "1 > ALL (SELECT c FROM q)")),
        );
    }
    // The walk first: a form refused inside the subquery before any name, and in the
    // operand before the subquery.
    let text = "SELECT id FROM x WHERE nope > ALL (SELECT c FROM q WHERE c REGEXP 'y')";
    assert_unsupported(run(&mut tx, text), "REGEXP", Some(at(text, "c REGEXP 'y'")));
    let text =
        "SELECT id FROM x WHERE (v REGEXP 'y') = ANY (SELECT TRUE FROM q FULL JOIN f ON TRUE)";
    assert_unsupported(
        run(&mut tx, text),
        "REGEXP",
        Some(at(text, "(v REGEXP 'y')")),
    );
    // Then the binder: the operand first, then the subquery.
    let text = "SELECT id FROM x WHERE nope > ALL (SELECT nothere FROM q)";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "nope",
        at(text, "nope"),
    );
    let text = "SELECT id FROM x WHERE v > ALL (SELECT nothere FROM q)";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "nothere",
        at(text, "nothere"),
    );
    // The column count before the type.
    let text = "SELECT id FROM x WHERE 'x' > ALL (SELECT id, c FROM q)";
    assert_invalid(
        run(&mut tx, text),
        "a subquery of more than one column after ANY or ALL",
        at(text, "'x' > ALL (SELECT id, c FROM q)"),
    );
    // An aggregate in the operand is placed as in any operand; one in the subquery is
    // the subquery's.
    let text = "SELECT id FROM x WHERE count(*) > ALL (SELECT c FROM q)";
    assert_invalid(
        run(&mut tx, text),
        "an aggregate function in `WHERE`",
        at(text, "count(*)"),
    );
    let text = "SELECT count(*) > ALL (SELECT count(*) FROM q GROUP BY g) FROM x";
    assert_eq!(one(&mut tx, text), Value::Boolean(true));
    // A scalar of two rows inside fails where the run reaches it.
    let text = "SELECT id FROM x WHERE v > ALL (SELECT (SELECT c FROM q) FROM x)";
    assert_evaluation(
        run(&mut tx, text),
        "a subquery of more than one row where a value stands",
        at(text, "(SELECT c FROM q)"),
    );
}

#[test]
fn nested_three_deep() {
    let (_c, _magoi, db) = setup_tables("sql_quantified_nested");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // Values of `q` above every operand under 15 and below some value of group 2.
    let text = "SELECT id FROM x WHERE v >= ALL (SELECT c FROM q WHERE c > ALL (SELECT v FROM x WHERE v < ANY (SELECT c FROM q WHERE g = 4))) ORDER BY id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[4], &[5]]));
    // Correlated through three: each names the statement's row.
    let text = "SELECT id FROM xg WHERE xg.g = 2 AND v > ANY (SELECT c FROM q WHERE q.g = xg.g AND c <> ALL (SELECT v FROM x WHERE x.v = xg.v AND x.v < ANY (SELECT c FROM q WHERE g = 2))) ORDER BY id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[23], &[24], &[25]]));
}

#[test]
fn correlated_against_the_values_written_in() {
    // Section 6's two ways: each of the ten, correlated, folded by a run that stops; the
    // same statement with the outer row's values written in is uncorrelated, and answered
    // from the edges. Row by row, the same value.
    let (_c, _magoi, db) = setup_tables("sql_quantified_two_ways");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let rows = query(&mut tx, "SELECT id, g, v FROM xg ORDER BY id");
    assert_eq!(rows.len(), 30);
    let literal = |v: &Value| match v {
        Value::Integer(i) => i.to_string(),
        _ => "NULL".into(),
    };
    let mut checked = 0;
    for (op, quantifier, _) in TWELVE {
        if (op, quantifier) == ("=", "ANY") || (op, quantifier) == ("<>", "ALL") {
            continue;
        }
        let correlated = format!(
            "SELECT id, v {op} {quantifier} (SELECT c FROM q WHERE q.g = xg.g) FROM xg ORDER BY id"
        );
        let got = query(&mut tx, &correlated);
        for (row, got) in rows.iter().zip(&got) {
            let alone = format!(
                "SELECT CAST({} AS INTEGER) {op} {quantifier} (SELECT c FROM q WHERE q.g = {}) FROM x WHERE id = 1",
                literal(&row[2]),
                literal(&row[1])
            );
            assert_eq!(got[0], row[0]);
            assert_eq!(one(&mut tx, &alone), got[1], "{alone}");
            checked += 1;
        }
    }
    assert_eq!(checked, 10 * 30);
}

#[test]
fn the_same_rows_as_with_exists() {
    // Each of the twelve in a `WHERE` keeps the rows the same statement written with
    // `EXISTS` keeps: `ANY` as `EXISTS (... WHERE x op c)`, `ALL` as `NOT EXISTS (...
    // WHERE (x op c) IS NOT TRUE)`; correlated and not.
    let (_c, _magoi, db) = setup_tables("sql_quantified_exists");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    for (op, quantifier, _) in TWELVE {
        for g in 1..=5 {
            for filter in [format!("q.g = {g}"), "q.g = xg.g".into()] {
                let quantified = format!(
                    "SELECT id FROM xg WHERE xg.g = {g} AND v {op} {quantifier} (SELECT c FROM q WHERE {filter})"
                );
                let written = if quantifier == "ANY" {
                    format!(
                        "SELECT id FROM xg WHERE xg.g = {g} AND EXISTS (SELECT 1 FROM q WHERE {filter} AND v {op} c)"
                    )
                } else {
                    format!(
                        "SELECT id FROM xg WHERE xg.g = {g} AND NOT EXISTS (SELECT 1 FROM q WHERE {filter} AND (v {op} c) IS NOT TRUE)"
                    )
                };
                assert_eq!(
                    sorted(query(&mut tx, &quantified)),
                    sorted(query(&mut tx, &written)),
                    "{quantified}"
                );
            }
        }
    }
    // A spot check of the plain reading: over group 4, 10 and NULL, `v > ALL` keeps
    // nothing, and `v > ANY` the operands above 10.
    let text = "SELECT id FROM xg WHERE xg.g = 4 AND v > ALL (SELECT c FROM q WHERE q.g = 4)";
    assert!(query(&mut tx, text).is_empty());
    let text =
        "SELECT id FROM xg WHERE xg.g = 4 AND v > ANY (SELECT c FROM q WHERE q.g = 4) ORDER BY id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[43], &[44], &[45]]));
}

/// A quantified comparison over a compound (`docs/sql-union-plan.md`, section 7),
/// uncorrelated and correlated, each against the same statement written with `EXISTS`:
/// the compound's values are its arms' rows, each once under a plain `UNION`.
#[test]
fn over_a_compound() {
    let (_c, _magoi, db) = setup_tables("sql_quantified_union");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // `x`'s values against the groups' `c`s: 10, 20 and NULL, and `w`'s.
    for (form, exists) in [
        (
            "x.v > ALL (SELECT c FROM q WHERE g = 2 UNION SELECT c FROM w WHERE c < 3)",
            "NOT EXISTS (SELECT 1 FROM q WHERE g = 2 AND NOT (x.v > c)) \
             AND NOT EXISTS (SELECT 1 FROM w WHERE c < 3 AND NOT (x.v > c))",
        ),
        (
            "x.v < ANY (SELECT c FROM q WHERE g = 3 UNION ALL SELECT c FROM w WHERE c = 100)",
            "EXISTS (SELECT 1 FROM q WHERE g = 3 AND x.v < c) \
             OR EXISTS (SELECT 1 FROM w WHERE c = 100 AND x.v < c)",
        ),
        (
            "x.v >= ALL (SELECT c FROM q WHERE g = x.id - 1 UNION SELECT c * 10 FROM w WHERE w.id = x.id)",
            "NOT EXISTS (SELECT 1 FROM q WHERE g = x.id - 1 AND NOT (x.v >= c)) \
             AND NOT EXISTS (SELECT 1 FROM w WHERE w.id = x.id AND NOT (x.v >= c * 10)) \
             AND NOT EXISTS (SELECT 1 FROM q WHERE g = x.id - 1 AND c IS NULL)",
        ),
    ] {
        let text = format!("SELECT id FROM x WHERE x.v IS NOT NULL AND {form} ORDER BY id");
        let want = format!("SELECT id FROM x WHERE x.v IS NOT NULL AND ({exists}) ORDER BY id");
        let got = query(&mut tx, &text);
        assert_eq!(got, query(&mut tx, &want), "{text}");
    }
    // Over a NULL among the values, a `> ALL` that no value fails is NULL, not TRUE.
    let text = "SELECT x.v > ALL (SELECT c FROM q WHERE g = 4 UNION SELECT 1 FROM w WHERE id = 1) \
        FROM x WHERE id = 4";
    assert_eq!(query(&mut tx, text), [[Value::Null]]);
}
