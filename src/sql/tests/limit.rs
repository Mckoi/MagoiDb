//! `LIMIT` and `OFFSET` (`docs/sql-order-limit-plan.md`, sections 5 to 7, build step
//! 2): the window at each edge, the largest counts and offsets, the values refused
//! and where; a `LIMIT`
//! alone in row id order by a scan and through each index, at both factors, with
//! `ids: Sorted` in the plan; the read stopping, by a count of the rows read; and what
//! is evaluated for which rows.

use super::model::{self, COLUMNS};
use super::oracle::{indexes, twins};
use super::support::{Sim, assert_invalid, at, query, run, run_committed, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::exec::{self, note};
use crate::sql::plan::{Choices, Rewrites};
use crate::sql::{self, Error, Params, ResultSet};
use crate::test_support::Rng;

fn ids(rows: &[Vec<Value>]) -> Vec<i64> {
    rows.iter()
        .map(|r| match r[0] {
            Value::Integer(i) => i,
            _ => unreachable!("{r:?}"),
        })
        .collect()
}

fn run_with(tx: &mut Tx<Sim>, text: &str, factor: u64) -> Result<ResultSet, Error> {
    let prepared = sql::prepare(text).unwrap();
    let plan = sql::create_plan(tx, &prepared, &Params::new())?;
    exec::run_with(tx, plan, factor)
}

/// The window at each edge: a count of 0, 1, the rows, one past them and the most; an
/// offset at each edge, the largest among them. (`Window::wanted` saturates, but two
/// numbers of `i64` never pass `u64::MAX`: the saturation is a guard.)
#[test]
fn the_window_at_its_edges() {
    let (_c, _magoi, db) = setup_tables("sql_limit_edges");
    run_committed(&db, "CREATE TABLE t (id INTEGER)").unwrap();
    run_committed(&db, "INSERT INTO t VALUES (1), (2), (3), (4), (5)").unwrap();
    let mut tx = db.begin().unwrap();
    let cases: [(&str, &[i64]); 12] = [
        ("LIMIT 0", &[]),
        ("LIMIT 1", &[1]),
        ("LIMIT 5", &[1, 2, 3, 4, 5]),
        ("LIMIT 6", &[1, 2, 3, 4, 5]),
        ("LIMIT 2 OFFSET 0", &[1, 2]),
        ("LIMIT 2 OFFSET 1", &[2, 3]),
        ("LIMIT 2 OFFSET 4", &[5]),
        ("LIMIT 2 OFFSET 5", &[]),
        ("LIMIT 0 OFFSET 1", &[]),
        ("LIMIT 1 OFFSET 9223372036854775807", &[]),
        ("LIMIT 9223372036854775807 OFFSET 3", &[4, 5]),
        ("LIMIT 9223372036854775807 OFFSET 9223372036854775807", &[]),
    ];
    for (tail, want) in cases {
        for (keys, order) in [
            ("", false),
            (" ORDER BY id", false),
            (" ORDER BY id DESC", true),
        ] {
            let text = format!("SELECT id FROM t{keys} {tail}");
            let mut want = want.to_vec();
            if order {
                // The window of the reverse: the same counts from the other end.
                let all: Vec<i64> = (1..=5).rev().collect();
                let (offset, count) = window_of(tail);
                want = all.into_iter().skip(offset).take(count).collect();
            }
            assert_eq!(ids(&query(&mut tx, &text)), want, "{text}");
        }
    }
}

/// The offset and count of a tail the test wrote, as `usize`s.
fn window_of(tail: &str) -> (usize, usize) {
    let words: Vec<&str> = tail.split(' ').collect();
    let n = |s: &str| s.parse::<u64>().unwrap().min(usize::MAX as u64) as usize;
    let count = n(words[1]);
    let offset = words.get(3).map_or(0, |w| n(w));
    (offset, count)
}

/// Each value refused, at its span, from `create_plan`: below zero or NULL is
/// `Invalid`, another type `Type`, a column's name `Name`, and one that cannot be
/// computed `Evaluation`, on a table with no rows too.
#[test]
fn values_refused_when_the_plan_is_made() {
    let (_c, _magoi, db) = setup_tables("sql_limit_values");
    run_committed(&db, "CREATE TABLE t (a INTEGER)").unwrap();
    let tx = db.begin().unwrap();
    let plan = |text: &str, params: &Params| {
        let prepared = sql::prepare(text).unwrap();
        sql::create_plan(&tx, &prepared, params)
    };
    let none = Params::new();
    let text = "SELECT a FROM t LIMIT -1";
    assert_invalid(plan(text, &none), "`LIMIT` is below zero", at(text, "-1"));
    let text = "SELECT a FROM t LIMIT 1 OFFSET 0 - 1";
    assert_invalid(
        plan(text, &none),
        "`OFFSET` is below zero",
        at(text, "0 - 1"),
    );
    let text = "SELECT a FROM t LIMIT ?";
    let null = Params::positional([Value::Null]);
    assert_invalid(plan(text, &null), "`LIMIT` is NULL", at(text, "?"));
    let text = "DELETE FROM t LIMIT 1 OFFSET CAST(NULL AS INTEGER)";
    let span = at(text, "CAST(NULL AS INTEGER)");
    assert_invalid(plan(text, &none), "`OFFSET` is NULL", span);
    let text = "SELECT a FROM t LIMIT 'x'";
    match plan(text, &none).unwrap_err() {
        Error::Type { what, found, span } => {
            assert_eq!(what, "`LIMIT` takes an INTEGER");
            assert_eq!(found, [Some(crate::model::tables::Type::Text)]);
            assert_eq!(span, at(text, "'x'"));
        }
        err => panic!("{err:?}"),
    }
    let text = "UPDATE t SET a = 1 LIMIT 1 OFFSET a";
    match plan(text, &none).unwrap_err() {
        Error::Name { name, span, .. } => assert_eq!((name.as_str(), span), ("a", at(text, "a"))),
        err => panic!("{err:?}"),
    }
    let text = "SELECT a FROM t LIMIT 1 / 0";
    match plan(text, &none).unwrap_err() {
        Error::Evaluation { what, span } => {
            assert_eq!((what, span), ("division by zero", at(text, "1 / 0")));
        }
        err => panic!("{err:?}"),
    }
    // A parameter has its value, and a constant folds.
    let two = Params::positional([Value::Integer(2)]);
    let debug = format!(
        "{:?}",
        plan("SELECT a FROM t LIMIT ? OFFSET 1 + 2", &two).unwrap()
    );
    assert!(
        debug.ends_with(
            "window: Some(Window { offset: 3, count: 2 }), group: None, distinct: None, \
             estimate: NONE }"
        ),
        "{debug}"
    );
}

/// A `LIMIT` alone takes the rows of lowest row id that the `WHERE` keeps: by a scan,
/// and through each index of `oracle`'s twin, whose plans ask for `ids: Sorted`, read
/// by id and by a walk.
#[test]
fn a_limit_alone_takes_the_rows_of_lowest_id_by_any_access() {
    let (_c, _magoi, db) = setup_tables("sql_limit_alone");
    let mut rng = Rng::new(733);
    let rows = model::rows(&mut rng, 120);
    let mut tx = db.begin().unwrap();
    twins(&mut tx, &rows);
    for index in indexes() {
        // A WHERE this index answers best.
        let selection = match index.name() {
            "ix_n_i" => "n IS NULL AND i IS NOT NULL".to_string(),
            "ix_i_r_n" => "i IS NULL AND r IS NOT NULL".to_string(),
            name => {
                let column = index.columns()[0].as_str();
                assert!(COLUMNS.iter().any(|c| c.0 == column), "{name}");
                format!("{column} IS NOT NULL")
            }
        };
        for tail in ["LIMIT 7", "LIMIT 4 OFFSET 3"] {
            let scan = format!("SELECT id FROM sc WHERE {selection} {tail}");
            let want = query(&mut tx, &scan);
            assert!(!want.is_empty(), "{scan}");
            let text = format!("SELECT id FROM ix WHERE {selection} {tail}");
            let prepared = sql::prepare(&text).unwrap();
            let debug = format!(
                "{:?}",
                sql::create_plan(&tx, &prepared, &Params::new()).unwrap()
            );
            assert!(
                debug.contains(&format!("index: \"{}\"", index.name())),
                "{debug}"
            );
            assert!(debug.contains("ids: Sorted"), "{debug}");
            for factor in [0, u64::MAX] {
                let got = run_with(&mut tx, &text, factor).unwrap();
                assert_eq!(got.rows(), want, "{text} with {factor}");
            }
        }
    }
}

/// A read stops once the window is full: a scan at `offset + count` rows kept, and
/// through an index read by id at as many rows; and `LIMIT 0` reads nothing.
#[test]
fn the_read_stops_at_the_rows_wanted() {
    let (_c, _magoi, db) = setup_tables("sql_limit_stops");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER)",
    )
    .unwrap();
    for i in 0..40 {
        run(&mut tx, &format!("INSERT INTO t VALUES ({i}, {})", i % 4)).unwrap();
    }
    let mut counted = |text: &str, factor: u64| {
        note::take();
        run_with(&mut tx, text, factor).unwrap();
        note::take()
    };
    assert_eq!(counted("SELECT id FROM t LIMIT 3", 16), (0, 3));
    assert_eq!(counted("SELECT id FROM t LIMIT 3 OFFSET 2", 16), (0, 5));
    // `a = 0` keeps one row in four.
    assert_eq!(counted("SELECT id FROM t WHERE a = 0 LIMIT 2", 16), (0, 5));
    // `a` named beside `id`, so that the key's read reads its rows, not its entries alone
    // (`docs/sql-new-reads-plan.md`, section 14).
    assert_eq!(
        counted("SELECT id, a FROM t WHERE id >= 10 LIMIT 3", 0),
        (3, 0)
    );
    assert_eq!(
        counted("SELECT id, a FROM t WHERE id >= 10 LIMIT 3", u64::MAX),
        (0, 3)
    );
    assert_eq!(counted("SELECT id FROM t LIMIT 0", 16), (0, 0));
    assert_eq!(
        counted("SELECT id FROM t WHERE id > 3 LIMIT 0 OFFSET 2", 0),
        (0, 0)
    );
    // With a sort, every row the WHERE keeps is read.
    assert_eq!(counted("SELECT id FROM t ORDER BY a LIMIT 1", 16), (0, 40));
    assert_eq!(counted("UPDATE t SET a = 9 LIMIT 2", 16), (0, 2));
    // Rows 0 and 1 now hold 9: the first row of `a = 1` is the sixth.
    assert_eq!(counted("DELETE FROM t WHERE a = 1 LIMIT 1", 16), (0, 6));
}

/// A `LIMIT` alone gives its rows as they come (`docs/sql-from-rows-plan.md`, section 2), so
/// the first error met, row by row, is the one raised: an output's of a row given before the
/// filter's of a row after it, as with no `LIMIT`; of one table and of a join. A write
/// evaluates its assignments so too, and changes nothing.
#[test]
fn the_first_error_met_is_raised() {
    let (_c, _magoi, db) = setup_tables("sql_limit_errors");
    run_committed(&db, "CREATE TABLE t (a INTEGER, b INTEGER)").unwrap();
    run_committed(&db, "INSERT INTO t VALUES (1, 1), (0, 1), (1, 0)").unwrap();
    let mut tx = db.begin().unwrap();
    for (text, failed) in [
        ("SELECT 1 / a FROM t WHERE 2 / b > 0", "1 / a"),
        ("SELECT 1 / a FROM t WHERE 2 / b > 0 LIMIT 5", "1 / a"),
        (
            "SELECT 1 / a FROM t WHERE 2 / b > 0 LIMIT 5 OFFSET 1",
            "1 / a",
        ),
        (
            "SELECT 1 / a FROM t WHERE 2 / b > 0 LIMIT 5 OFFSET 2",
            "2 / b",
        ),
        (
            "SELECT 1 / t.a FROM t CROSS JOIN t o WHERE o.a = 0 AND 2 / t.b > 0 LIMIT 5",
            "1 / t.a",
        ),
        ("UPDATE t SET b = 1 / a WHERE 2 / b > 0 LIMIT 5", "1 / a"),
    ] {
        match run(&mut tx, text) {
            Err(Error::Evaluation { what, span }) => {
                assert_eq!(
                    (what, span),
                    ("division by zero", at(text, failed)),
                    "{text}"
                );
            }
            other => panic!("{text}: {other:?}"),
        }
    }
    assert_eq!(
        query(&mut tx, "SELECT b FROM t LIMIT 1"),
        [[Value::Integer(1)]]
    );
    // The rows before the first that fails.
    assert_eq!(
        query(&mut tx, "SELECT 1 / a FROM t WHERE 2 / b > 0 LIMIT 1"),
        [[Value::Integer(1)]]
    );
}

/// An `EXISTS` whose sort keys are cleared keeps its read in their index's order, with its
/// budget: past it, it gives up onto its fallback, though it is then a `LIMIT` alone.
#[test]
fn a_read_in_order_whose_keys_are_cleared_keeps_its_budget() {
    let (_c, _magoi, db) = setup_tables("sql_limit_cleared");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (k INTEGER, a INTEGER)").unwrap();
    run(&mut tx, "CREATE INDEX t_k ON t (k)").unwrap();
    for i in 0..40 {
        run(&mut tx, &format!("INSERT INTO t VALUES ({i}, 0)")).unwrap();
    }
    let text = "SELECT EXISTS (SELECT 1 FROM t WHERE a > 0 ORDER BY k LIMIT 3) FROM t LIMIT 1";
    let prepared = sql::prepare(text).unwrap();
    // Stage 1's rewrites alone: with the proofs its keys are gone before its read is chosen.
    let choices = Choices {
        rewrites: Rewrites::Conditions,
        ..Choices::default()
    };
    let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &choices).unwrap();
    let debug = format!("{plan:?}");
    assert!(debug.contains("ids: InIndexOrder"), "{debug}");
    let was = exec::order::budget::set(true);
    note::take();
    let rows = exec::run_with(&mut tx, plan, 0);
    exec::order::budget::set(was);
    assert_eq!(rows.unwrap().rows(), [[Value::Boolean(false)]]);
    // One row by id, then the scan; and the row of the statement's own.
    assert_eq!(note::take(), (1, 41));
}

/// The outputs are evaluated for the rows returned alone, the filter for the rows
/// read until the window is full, and a sort key for every row the filter keeps.
#[test]
fn what_is_evaluated_for_which_rows() {
    let (_c, _magoi, db) = setup_tables("sql_limit_evaluated");
    run_committed(&db, "CREATE TABLE t (a INTEGER)").unwrap();
    run_committed(&db, "INSERT INTO t VALUES (3), (2), (1), (0), (5)").unwrap();
    let mut tx = db.begin().unwrap();
    let fails = |r: Result<ResultSet, Error>| matches!(r, Err(Error::Evaluation { .. }));
    // An output's error outside the window is not raised; inside it is.
    assert_eq!(query(&mut tx, "SELECT 6 / a FROM t LIMIT 3").len(), 3);
    assert!(fails(run(&mut tx, "SELECT 6 / a FROM t LIMIT 1 OFFSET 3")));
    assert_eq!(
        query(&mut tx, "SELECT 6 / a FROM t ORDER BY a DESC LIMIT 4"),
        [[1], [2], [3], [6]].map(|[i]| vec![Value::Integer(i)])
    );
    assert!(fails(run(
        &mut tx,
        "SELECT 6 / a FROM t ORDER BY a LIMIT 1"
    )));
    // A filter's error past the last row kept is not raised.
    assert_eq!(
        query(&mut tx, "SELECT a FROM t WHERE 6 / a > 0 LIMIT 3").len(),
        3
    );
    assert!(fails(run(
        &mut tx,
        "SELECT a FROM t WHERE 6 / a > 0 LIMIT 4"
    )));
    // A key's error is raised whatever the window.
    assert!(fails(run(
        &mut tx,
        "SELECT a FROM t ORDER BY 6 / a LIMIT 1"
    )));
    // `LIMIT 0` reads nothing, and so evaluates nothing.
    assert!(!fails(run(
        &mut tx,
        "SELECT a FROM t ORDER BY 6 / a LIMIT 0"
    )));
}
