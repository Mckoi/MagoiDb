//! A correlated subquery's result kept by its captured values
//! (`docs/sql-subquery-joins-plan.md`, section 14), by hand: a hit for each form, by the
//! runs `exec::note` counts; the keys (`-0.0` and `0.0` two, a NaN one, NULL one, an `IN`'s
//! operand in it); the bound of `KEPT_RUNS` and of `KEPT_BYTES`; a nested subquery; a
//! write's subquery; and a run that fails, as it failed before.

use super::support::{Sim, run, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::exec::note;
use crate::sql::exec::subquery::{KEPT_BYTES, KEPT_RUNS};

/// `t`, six rows of three values of `k` (NULL among them), and `v`, rows it is correlated
/// with.
fn setup(tx: &mut Tx<Sim>) {
    for statement in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, r REAL, s TEXT)",
        "CREATE TABLE v (id INTEGER PRIMARY KEY, k INTEGER, r REAL, s TEXT)",
        "INSERT INTO t VALUES (1, 1, -0.0, 'a'), (2, 1, 0.0, 'a'), (3, 2, 0.0 / 0.0, 'b'), \
         (4, 2, 0.0 / 0.0, 'b'), (5, NULL, NULL, NULL), (6, NULL, NULL, NULL)",
        "INSERT INTO v VALUES (1, 1, 0.0, 'x'), (2, 2, 1.0, 'y'), (3, 2, -0.0, 'z')",
    ] {
        run(tx, statement).unwrap_or_else(|e| panic!("{statement}: {e:?}"));
    }
}

/// The runs and the runs saved of `text`, and its rows, planned under `Rewrites::Merges`:
/// no subquery made a join, so that each is run (`docs/sql-subquery-joins-plan.md`,
/// section 18).
fn runs(tx: &mut Tx<Sim>, text: &str) -> (u64, u64, Vec<Vec<Value>>) {
    note::runs();
    note::saved_runs();
    let rows = super::support::query_runs(tx, text);
    (note::runs(), note::saved_runs(), rows)
}

/// A hit for each form: a scalar, `EXISTS`, `IN` and a quantified comparison, each run
/// once for each set of values it captures and of its operand.
#[test]
fn each_form_is_run_once_a_key() {
    let (_c, _magoi, db) = setup_tables("sql_kept_forms");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    for (text, ran, saved) in [
        // Three values of `k` among six rows.
        (
            "SELECT (SELECT count(*) FROM v WHERE v.k = t.k) FROM t",
            3,
            3,
        ),
        (
            "SELECT id FROM t WHERE EXISTS (SELECT 1 FROM v WHERE v.k = t.k)",
            3,
            3,
        ),
        // The operand in the key: six values of `id`, three of `k`.
        (
            "SELECT id FROM t WHERE id IN (SELECT v.id FROM v WHERE v.k = t.k)",
            6,
            0,
        ),
        (
            "SELECT id FROM t WHERE k IN (SELECT v.k FROM v WHERE v.k = t.k)",
            3,
            3,
        ),
        (
            "SELECT t.k > ANY (SELECT v.id FROM v WHERE v.k = t.k) FROM t",
            3,
            3,
        ),
        (
            "SELECT t.id > ANY (SELECT v.id FROM v WHERE v.k = t.k) FROM t",
            6,
            0,
        ),
        // `-0.0` and `0.0` two keys, two NaNs one, two NULLs one.
        (
            "SELECT (SELECT count(*) FROM v WHERE v.r = t.r) FROM t",
            4,
            2,
        ),
        // Uncorrelated: once a statement, as before.
        ("SELECT (SELECT count(*) FROM v) FROM t", 1, 0),
    ] {
        let (got, kept, _) = runs(&mut tx, text);
        assert_eq!((got, kept), (ran, saved), "{text}");
    }
    // The rows are the statement's: `-0.0` is not `0.0` in the comparison (a REAL's order is
    // `total_cmp`'s), as in the keys. With one `-0.0` and two `0.0` in `v`, a key the two
    // shared would give one count for both.
    run(&mut tx, "INSERT INTO v VALUES (4, 3, 0.0, 'w')").unwrap();
    let (_, _, rows) = runs(
        &mut tx,
        "SELECT id, (SELECT count(*) FROM v WHERE v.r = t.r) FROM t ORDER BY id",
    );
    let counts: Vec<Value> = rows.into_iter().map(|r| r[1].clone()).collect();
    let int = Value::Integer;
    assert_eq!(counts, [int(1), int(2), int(0), int(0), int(0), int(0)]);
}

/// The bounds: `KEPT_RUNS` answers a subquery, the one after run each time; an answer of
/// more than `KEPT_BYTES` with its key not kept, and a key that no answer could be kept
/// beside, at its edge.
#[test]
fn the_bounds() {
    let (_c, _magoi, db) = setup_tables("sql_kept_bounds");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    run(
        &mut tx,
        "CREATE TABLE w (id INTEGER PRIMARY KEY, k INTEGER)",
    )
    .unwrap();
    let n = KEPT_RUNS as i64 + 1;
    let rows: Vec<String> = (0..2 * n)
        .map(|i| format!("({}, {})", i + 1, i % n))
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO w VALUES {}", rows.join(", ")),
    )
    .unwrap();
    // `KEPT_RUNS + 1` values, each twice: every one kept but the last.
    let text = "SELECT (SELECT count(*) FROM v WHERE v.k = w.k) FROM w";
    let (got, saved, _) = runs(&mut tx, text);
    assert_eq!((got, saved), (n as u64 + 1, n as u64 - 1));
    // `KEPT_RUNS` values: every one kept.
    let text = "SELECT (SELECT count(*) FROM v WHERE v.k = w.k) FROM w WHERE w.k > 0";
    let (got, saved, _) = runs(&mut tx, text);
    assert_eq!((got, saved), (KEPT_RUNS as u64, KEPT_RUNS as u64));
    // An answer past `KEPT_BYTES`: run for each row.
    let long = "x".repeat(KEPT_BYTES);
    run(&mut tx, &format!("UPDATE v SET s = '{long}'")).unwrap();
    let text = "SELECT length((SELECT v.s FROM v WHERE v.id = t.k)) FROM t";
    let (got, saved, _) = runs(&mut tx, text);
    assert_eq!(
        (got, saved),
        (5, 1),
        "the NULL answer kept, the long ones not"
    );
    // A long TEXT captured: a key of a tag, a length and 999 bytes, with an INTEGER's
    // answer of 16, is `KEPT_BYTES`, and kept; one byte more is not.
    let text = "SELECT (SELECT count(*) FROM v WHERE v.s = t.s) FROM t";
    for (length, want) in [(KEPT_BYTES - 16 - 9, (2, 4)), (KEPT_BYTES - 16 - 8, (5, 1))] {
        let long = "y".repeat(length);
        run(
            &mut tx,
            &format!("UPDATE t SET s = '{long}' WHERE s IS NOT NULL"),
        )
        .unwrap();
        let (got, saved, _) = runs(&mut tx, text);
        assert_eq!((got, saved), want, "a key of {length} bytes of TEXT");
    }
}

/// A nested correlated subquery keeps its answers by its own captured values; a write's
/// subquery keeps its answers; a run that fails fails the statement as it did.
#[test]
fn nested_written_and_failing() {
    let (_c, _magoi, db) = setup_tables("sql_kept_nested");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // The middle once a value of `t.k` (three), the inner once a value of `w.k` it reads.
    let text = "SELECT (SELECT max((SELECT count(*) FROM v x WHERE x.k = w.k)) FROM v w \
                WHERE w.k = t.k) FROM t";
    let (got, _, rows) = runs(&mut tx, text);
    assert_eq!(got, 3 + 2, "{rows:?}");
    // A write's subquery.
    note::runs();
    note::saved_runs();
    run(
        &mut tx,
        "UPDATE t SET s = (SELECT max(v.s) FROM v WHERE v.k = t.k)",
    )
    .unwrap();
    assert_eq!((note::runs(), note::saved_runs()), (3, 3));
    // A run that fails, the first value of `k` that makes it: the statement's error.
    let text = "SELECT (SELECT 10 / (t.k - 2) FROM v WHERE v.id = 1) FROM t ORDER BY id";
    let prepared = crate::sql::prepare(text).unwrap();
    let err = crate::sql::execute(&mut tx, &prepared, &crate::sql::Params::new()).unwrap_err();
    assert!(format!("{err:?}").contains("division by zero"), "{err:?}");
}
