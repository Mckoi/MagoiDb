//! Subqueries against SQLite (`docs/sql-subqueries-plan.md`, section 17, `sub_sqlite`):
//! statements of what the two dialects share, the three forms' values and NULLs, the
//! names of section 5, a subquery in each clause and the writes of section 12, each with
//! the rows SQLite 3.50.4 gave for it (through Python 3.14's `sqlite3`, 26 November 2026),
//! written in here, on `sub_names`'s tables.
//!
//! Left out, as departures: `name IN (SELECT name FROM b)` of two columns of different
//! collations, which SQLite compares by the left one's and this dialect refuses
//! (assumption 12); and `UPDATE a SET x = (SELECT sum(o.x) FROM a o WHERE o.id <> a.id)`,
//! where SQLite's subquery sees the rows the statement has already written (50, 80, 130)
//! and this dialect's every row as the statement found it (50, 40, 30, section 12).

use super::sub_names::setup;
use super::support::{query, run, setup_tables};
use crate::model::tables::Value;

/// A row of SQLite's: INTEGERs, `None` a NULL.
fn row(values: &[Option<i64>]) -> Vec<Value> {
    values
        .iter()
        .map(|v| v.map_or(Value::Null, Value::Integer))
        .collect()
}

const N: Option<i64> = None;

/// A write, and `a`'s and `e`'s rows after it, as `(id, x)` and `(id, v)`.
type Write = (&'static str, Vec<(i64, i64)>, Vec<(i64, i64)>);

fn s(i: i64) -> Option<i64> {
    Some(i)
}

#[test]
fn the_rows_sqlite_gave() {
    let (_c, _magoi, db) = setup_tables("sql_sub_sqlite");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let cases: Vec<(&str, Vec<Vec<Option<i64>>>)> = vec![
        // The three forms' values and NULLs.
        (
            "SELECT id, (SELECT max(y) FROM b WHERE b.a_id = a.id) FROM a ORDER BY id",
            vec![vec![s(1), s(200)], vec![s(2), s(300)], vec![s(3), N]],
        ),
        (
            "SELECT id, (SELECT y FROM b WHERE b.id = a.id * 4) FROM a ORDER BY id",
            vec![vec![s(1), s(400)], vec![s(2), N], vec![s(3), N]],
        ),
        (
            "SELECT id FROM a WHERE id IN (SELECT a_id FROM b) ORDER BY id",
            vec![vec![s(1)], vec![s(2)]],
        ),
        (
            "SELECT id FROM a WHERE id NOT IN (SELECT a_id FROM b) ORDER BY id",
            vec![],
        ),
        (
            "SELECT id FROM a WHERE id NOT IN (SELECT a_id FROM b WHERE a_id IS NOT NULL) ORDER BY id",
            vec![vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE x IN (SELECT v FROM e) OR x NOT IN (SELECT v FROM e) ORDER BY id",
            vec![vec![s(1)], vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id) ORDER BY id",
            vec![vec![s(1)], vec![s(2)]],
        ),
        (
            "SELECT id FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id) ORDER BY id",
            vec![vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE EXISTS (SELECT NULL FROM e) OR id = 2 ORDER BY id",
            vec![vec![s(2)]],
        ),
        (
            "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b LIMIT 1 OFFSET 3) ORDER BY id",
            vec![vec![s(1)], vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b LIMIT 1 OFFSET 4) ORDER BY id",
            vec![],
        ),
        (
            "SELECT id FROM a WHERE (SELECT name FROM b WHERE b.id = 1) = 'ann' ORDER BY id",
            vec![],
        ),
        (
            "SELECT id FROM a WHERE 'ann' IN (SELECT name FROM b) ORDER BY id",
            vec![vec![s(1)], vec![s(2)], vec![s(3)]],
        ),
        // The names of section 5.
        (
            "SELECT id, (SELECT id FROM b WHERE b.a_id = a.id ORDER BY id LIMIT 1) FROM a ORDER BY id",
            vec![vec![s(1), s(1)], vec![s(2), s(3)], vec![s(3), N]],
        ),
        (
            "SELECT (SELECT a.y FROM b AS a WHERE a.id = 2) FROM a ORDER BY id",
            vec![vec![s(200)], vec![s(200)], vec![s(200)]],
        ),
        (
            "SELECT (SELECT b.y AS x FROM b WHERE x > 150 ORDER BY x LIMIT 1) FROM a ORDER BY id",
            vec![vec![s(200)], vec![s(200)], vec![s(200)]],
        ),
        (
            "SELECT id AS k FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.a_id = k) ORDER BY id",
            vec![vec![s(1)], vec![s(2)]],
        ),
        (
            "SELECT id AS x FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.y = x * 10) ORDER BY id",
            vec![vec![s(1)], vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT id, (SELECT (SELECT a.x + c.z FROM c WHERE c.id = 1) FROM b WHERE b.id = 1) FROM a ORDER BY id",
            vec![vec![s(1), s(17)], vec![s(2), s(27)], vec![s(3), s(37)]],
        ),
        (
            "SELECT y AS x FROM b WHERE x > 150 ORDER BY id",
            vec![vec![s(200)], vec![s(300)], vec![s(400)]],
        ),
        ("SELECT y AS id FROM b WHERE id = 2", vec![vec![s(200)]]),
        // A subquery in each clause.
        (
            "SELECT a.id, b.id FROM a JOIN b ON b.a_id = a.id AND b.y > (SELECT min(y) FROM b) ORDER BY a.id, b.id",
            vec![vec![s(1), s(2)], vec![s(2), s(3)]],
        ),
        (
            "SELECT count(*) FROM b GROUP BY y > (SELECT avg(y) FROM b) ORDER BY count(*)",
            vec![vec![s(2)], vec![s(2)]],
        ),
        (
            "SELECT a_id, count(*) FROM b GROUP BY a_id HAVING count(*) = (SELECT max(id) - 2 FROM a) ORDER BY a_id",
            vec![vec![N, s(1)], vec![s(2), s(1)]],
        ),
        (
            "SELECT id FROM a ORDER BY (SELECT count(*) FROM b WHERE b.a_id = a.id), id",
            vec![vec![s(3)], vec![s(2)], vec![s(1)]],
        ),
        (
            "SELECT a_id, (SELECT x FROM a WHERE a.id = b.a_id) FROM b GROUP BY a_id ORDER BY a_id",
            vec![vec![N, N], vec![s(1), s(10)], vec![s(2), s(20)]],
        ),
        (
            "SELECT sum((SELECT x FROM a WHERE a.id = b.a_id)) FROM b",
            vec![vec![s(40)]],
        ),
        (
            "SELECT t.y FROM (SELECT y FROM b ORDER BY y DESC) t",
            vec![vec![s(400)], vec![s(300)], vec![s(200)], vec![s(100)]],
        ),
        (
            "SELECT a.id, t.n FROM a JOIN (SELECT a_id, count(*) AS n FROM b GROUP BY a_id) t ON t.a_id = a.id ORDER BY a.id",
            vec![vec![s(1), s(2)], vec![s(2), s(1)]],
        ),
        (
            "SELECT t.id FROM (SELECT id, name FROM b) t WHERE t.name = 'ann'",
            vec![vec![s(1)]],
        ),
        (
            "SELECT id, (SELECT count(*) FROM (SELECT a_id FROM b) t WHERE t.a_id = a.id) FROM a ORDER BY id",
            vec![vec![s(1), s(2)], vec![s(2), s(1)], vec![s(3), s(0)]],
        ),
        // A captured value copied through an equality (`docs/sql-conditions-plan.md`,
        // section 8; SQLite run on 27 November 2026): into a join's later table, into one
        // table's, and not out of a `LEFT` join's `ON`, which keeps every row of `b`.
        (
            "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b JOIN c ON c.id = b.a_id WHERE c.id = a.id) ORDER BY id",
            vec![vec![s(1)], vec![s(2)]],
        ),
        (
            "SELECT a.id, (SELECT count(*) FROM b, c WHERE b.a_id = c.id AND c.id = a.id) FROM a ORDER BY a.id",
            vec![vec![s(1), s(2)], vec![s(2), s(1)], vec![s(3), s(0)]],
        ),
        (
            "SELECT id, (SELECT count(*) FROM b LEFT JOIN c ON c.id = b.a_id AND b.a_id = a.id) FROM a ORDER BY id",
            vec![vec![s(1), s(4)], vec![s(2), s(4)], vec![s(3), s(4)]],
        ),
        (
            "SELECT id, (SELECT max(b.y) FROM b WHERE b.a_id = b.id AND b.id = a.id) FROM a ORDER BY id",
            vec![vec![s(1), s(100)], vec![s(2), N], vec![s(3), N]],
        ),
    ];
    for (text, want) in &cases {
        let want: Vec<Vec<Value>> = want.iter().map(|r| row(r)).collect();
        assert_eq!(query(&mut tx, text), want, "{text}");
    }
    // The writes of section 12, each from the tables as set up, `a` read back after.
    let writes: Vec<Write> = vec![
        (
            "UPDATE a SET x = (SELECT max(y) FROM b WHERE b.a_id = a.id) WHERE id IN (SELECT a_id FROM b)",
            vec![(1, 200), (2, 300), (3, 30)],
            vec![],
        ),
        (
            "DELETE FROM a WHERE x = (SELECT max(x) FROM a)",
            vec![(1, 10), (2, 20)],
            vec![],
        ),
        (
            "INSERT INTO e VALUES (7, (SELECT max(id) FROM a))",
            vec![(1, 10), (2, 20), (3, 30)],
            vec![(7, 3)],
        ),
    ];
    drop(tx);
    for (text, a, e) in writes {
        let mut tx = db.begin().unwrap();
        setup(&mut tx);
        run(&mut tx, text).unwrap();
        let pairs = |tx: &mut _, q: &str| -> Vec<(i64, i64)> {
            query(tx, q)
                .into_iter()
                .map(|r| match (&r[0], &r[1]) {
                    (Value::Integer(i), Value::Integer(x)) => (*i, *x),
                    other => panic!("{other:?}"),
                })
                .collect()
        };
        assert_eq!(
            pairs(&mut tx, "SELECT id, x FROM a ORDER BY id"),
            a,
            "{text}"
        );
        assert_eq!(
            pairs(&mut tx, "SELECT id, v FROM e ORDER BY id"),
            e,
            "{text}"
        );
    }
}

/// A quantified statement, the text SQLite ran for it, and the rows SQLite gave.
type Written = (&'static str, &'static str, Vec<Vec<Option<i64>>>);

/// Quantified comparisons (`docs/sql-quantified-plan.md`, section 13, `sub_sqlite`).
/// SQLite has none, so each is written there with `EXISTS` or `IN` as section 4 reads
/// it (`ANY` as `EXISTS (... WHERE x op c)`, `ALL` as `NOT EXISTS (... WHERE (x op c) IS
/// NOT TRUE)`, a select item's three values by a `CASE` of two `EXISTS`), and the rows
/// SQLite 3.50.4 gave for that text (through Python 3.14's `sqlite3`, 26 November 2026)
/// are written in here, beside the quantified statement that must give them. Not with
/// `min` or `max`: `x > (SELECT max(c) ...)` is NULL over no rows, where `x > ALL (...)` is
/// TRUE, and passes over a NULL among the values, where `ALL` does not.
#[test]
fn quantified_comparisons_as_sqlite_wrote_them() {
    let (_c, _magoi, db) = setup_tables("sql_sub_sqlite_quantified");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // The quantified statement, the text SQLite ran, and the rows it gave.
    let cases: Vec<Written> = vec![
        (
            "SELECT id FROM a WHERE x * 10 > ALL (SELECT y FROM b WHERE b.a_id = a.id) ORDER BY id",
            "SELECT id FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id AND (a.x * 10 > b.y) IS NOT TRUE) ORDER BY id",
            vec![vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE x * 10 < ANY (SELECT y FROM b) ORDER BY id",
            "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b WHERE a.x * 10 < b.y) ORDER BY id",
            vec![vec![s(1)], vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE x * 10 >= ALL (SELECT y FROM b) ORDER BY id",
            "SELECT id FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE (a.x * 10 >= b.y) IS NOT TRUE) ORDER BY id",
            vec![],
        ),
        (
            "SELECT id FROM a WHERE id <> ALL (SELECT a_id FROM b) ORDER BY id",
            "SELECT id FROM a WHERE id NOT IN (SELECT a_id FROM b) ORDER BY id",
            vec![],
        ),
        (
            "SELECT id FROM a WHERE id = ANY (SELECT a_id FROM b) ORDER BY id",
            "SELECT id FROM a WHERE id IN (SELECT a_id FROM b) ORDER BY id",
            vec![vec![s(1)], vec![s(2)]],
        ),
        (
            "SELECT id FROM a WHERE id <> ANY (SELECT a_id FROM b WHERE a_id IS NOT NULL) ORDER BY id",
            "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.a_id IS NOT NULL AND a.id <> b.a_id) ORDER BY id",
            vec![vec![s(1)], vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE id = ALL (SELECT a_id FROM b WHERE b.y < 250) ORDER BY id",
            "SELECT id FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.y < 250 AND (a.id = b.a_id) IS NOT TRUE) ORDER BY id",
            vec![vec![s(1)]],
        ),
        (
            "SELECT id FROM a WHERE x > ALL (SELECT v FROM e) ORDER BY id",
            "SELECT id FROM a WHERE NOT EXISTS (SELECT 1 FROM e WHERE (a.x > e.v) IS NOT TRUE) ORDER BY id",
            vec![vec![s(1)], vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE x > ANY (SELECT v FROM e) ORDER BY id",
            "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM e WHERE a.x > e.v) ORDER BY id",
            vec![],
        ),
        (
            "SELECT id FROM a WHERE 'ANN' < ALL (SELECT name FROM b WHERE b.id = 3) ORDER BY id",
            "SELECT id FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.id = 3 AND ('ANN' < b.name) IS NOT TRUE) ORDER BY id",
            vec![vec![s(1)], vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT a.id, c.id FROM a, c WHERE c.z * 20 < ANY (SELECT y FROM b WHERE b.a_id = a.id) ORDER BY a.id, c.id",
            "SELECT a.id, c.id FROM a, c WHERE EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id AND c.z * 20 < b.y) ORDER BY a.id, c.id",
            vec![
                vec![s(1), s(1)],
                vec![s(1), s(2)],
                vec![s(2), s(1)],
                vec![s(2), s(2)],
            ],
        ),
    ];
    for (quantified, written, want) in &cases {
        let want: Vec<Vec<Value>> = want.iter().map(|r| row(r)).collect();
        assert_eq!(query(&mut tx, quantified), want, "{quantified}");
        assert_eq!(query(&mut tx, written), want, "{written}");
    }
    // A select item's three values: SQLite's 1, 0 and NULL as TRUE, FALSE and NULL.
    let truths: Vec<(&str, &str, Vec<Option<i64>>)> = vec![
        (
            "SELECT id, x > ALL (SELECT a_id * 10 FROM b) FROM a ORDER BY id",
            "SELECT id, CASE WHEN EXISTS (SELECT 1 FROM b WHERE NOT (a.x > b.a_id * 10)) THEN 0 WHEN EXISTS (SELECT 1 FROM b WHERE (a.x > b.a_id * 10) IS NULL) THEN NULL ELSE 1 END FROM a ORDER BY id",
            vec![s(0), s(0), N],
        ),
        (
            "SELECT id, x > ANY (SELECT a_id * 10 FROM b) FROM a ORDER BY id",
            "SELECT id, CASE WHEN EXISTS (SELECT 1 FROM b WHERE a.x > b.a_id * 10) THEN 1 WHEN EXISTS (SELECT 1 FROM b WHERE (a.x > b.a_id * 10) IS NULL) THEN NULL ELSE 0 END FROM a ORDER BY id",
            vec![N, s(1), s(1)],
        ),
        (
            "SELECT id, x * 10 <= ALL (SELECT y FROM b WHERE b.a_id = a.id) FROM a ORDER BY id",
            "SELECT id, CASE WHEN EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id AND NOT (a.x * 10 <= b.y)) THEN 0 WHEN EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id AND (a.x * 10 <= b.y) IS NULL) THEN NULL ELSE 1 END FROM a ORDER BY id",
            vec![s(1), s(1), s(1)],
        ),
    ];
    for (quantified, _sqlite, want) in &truths {
        let want: Vec<Vec<Value>> = (want.iter().enumerate())
            .map(|(i, t)| {
                let t = t.map_or(Value::Null, |t| Value::Boolean(t == 1));
                vec![Value::Integer(i as i64 + 1), t]
            })
            .collect();
        assert_eq!(query(&mut tx, quantified), want, "{quantified}");
    }
}

/// Row values (`docs/sql-row-values-plan.md`, sections 4, 6 and 17): comparisons,
/// `BETWEEN`, `IN` of a list and of a subquery, a row subquery of one row and of none,
/// on either side, uncorrelated and correlated, an `ON`; with the rows SQLite 3.50.4
/// gave for each (through Python 3.14's `sqlite3`, 26 November 2026). Left out, as
/// departures: a row subquery of two rows, which SQLite takes the first of and this
/// dialect refuses (assumption 1).
#[test]
fn rows_as_sqlite_gave_them() {
    let (_c, _magoi, db) = setup_tables("sql_sub_sqlite_rows");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let cases: Vec<(&str, Vec<Vec<Option<i64>>>)> = vec![
        (
            "SELECT id FROM a WHERE (id, x) > (1, 10) ORDER BY id",
            vec![vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE (x, id) <= (20, 1) ORDER BY id",
            vec![vec![s(1)]],
        ),
        (
            "SELECT id FROM b WHERE (a_id, y) < (2, 0) ORDER BY id",
            vec![vec![s(1)], vec![s(2)]],
        ),
        (
            "SELECT id FROM b WHERE (a_id, y) <> (1, 100) ORDER BY id",
            vec![vec![s(2)], vec![s(3)], vec![s(4)]],
        ),
        (
            "SELECT id FROM b WHERE (a_id, y) >= (1, 200) ORDER BY id",
            vec![vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE (id, x) BETWEEN (1, 15) AND (3, 0) ORDER BY id",
            vec![vec![s(2)]],
        ),
        (
            "SELECT id FROM b WHERE (a_id, y) NOT BETWEEN (1, 150) AND (2, 300) ORDER BY id",
            vec![vec![s(1)]],
        ),
        (
            "SELECT id FROM a WHERE (id, x) IN ((1, 10), (3, 30), (2, NULL)) ORDER BY id",
            vec![vec![s(1)], vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE (id, x) NOT IN ((1, 10), (3, NULL)) ORDER BY id",
            vec![vec![s(2)]],
        ),
        (
            "SELECT id FROM a WHERE (id, x * 10) IN (SELECT a_id, y FROM b) ORDER BY id",
            vec![vec![s(1)]],
        ),
        (
            "SELECT id FROM a WHERE (id, x * 10) NOT IN (SELECT a_id, y FROM b) ORDER BY id",
            vec![vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE (id, x * 10) NOT IN (SELECT a_id, y FROM b WHERE a_id IS NOT NULL) ORDER BY id",
            vec![vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE (x * 10, id) IN (SELECT y, a_id FROM b WHERE b.id >= a.id) ORDER BY id",
            vec![vec![s(1)]],
        ),
        (
            "SELECT id FROM a WHERE (id, x) = (SELECT a_id, y / 10 FROM b WHERE id = 1) ORDER BY id",
            vec![vec![s(1)]],
        ),
        (
            "SELECT id FROM a WHERE (id, x) = (SELECT a_id, y FROM b WHERE id = 9) ORDER BY id",
            vec![],
        ),
        (
            "SELECT id FROM a WHERE ((id, x) = (SELECT a_id, y FROM b WHERE id = 9)) IS NULL ORDER BY id",
            vec![vec![s(1)], vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE (x * 10, id) <= (SELECT max(y), max(a_id) FROM b WHERE b.a_id = a.id) ORDER BY id",
            vec![vec![s(1)], vec![s(2)]],
        ),
        (
            "SELECT id FROM a WHERE (SELECT a_id, y / 10 FROM b WHERE b.id = a.id) < (id, x) ORDER BY id",
            vec![vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT a.id, c.id FROM a JOIN c ON (a.id, a.x) = (c.id, c.z + 3) ORDER BY a.id",
            vec![vec![s(1), s(1)]],
        ),
        (
            "SELECT b.id FROM b WHERE (name, a_id) = ('ann', 1) ORDER BY id",
            vec![vec![s(1)]],
        ),
    ];
    for (text, want) in &cases {
        let want: Vec<Vec<Value>> = want.iter().map(|r| row(r)).collect();
        assert_eq!(query(&mut tx, text), want, "{text}");
    }
    // The quantified comparisons of rows, which SQLite has none of: each written there
    // with `EXISTS` of a comparison of rows, as section 4 reads it, beside the rows it
    // gave.
    let quantified: Vec<Written> = vec![
        (
            "SELECT id FROM a WHERE (id, x * 10) > ALL (SELECT a_id, y FROM b WHERE b.a_id IS NOT NULL) ORDER BY id",
            "SELECT id FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.a_id IS NOT NULL AND ((a.id, a.x * 10) > (b.a_id, b.y)) IS NOT TRUE) ORDER BY id",
            vec![vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE (id, x * 10) < ANY (SELECT a_id, y FROM b) ORDER BY id",
            "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b WHERE (a.id, a.x * 10) < (b.a_id, b.y)) ORDER BY id",
            vec![vec![s(1)], vec![s(2)]],
        ),
        (
            "SELECT id FROM a WHERE (id, x) <> ALL (SELECT a_id, y / 10 FROM b) ORDER BY id",
            "SELECT id FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE ((a.id, a.x) <> (b.a_id, b.y / 10)) IS NOT TRUE) ORDER BY id",
            vec![vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE (id, x * 10) >= ALL (SELECT a_id, y FROM b WHERE b.a_id = a.id) ORDER BY id",
            "SELECT id FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id AND ((a.id, a.x * 10) >= (b.a_id, b.y)) IS NOT TRUE) ORDER BY id",
            vec![vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE (id, x) > ALL (SELECT id, v FROM e) ORDER BY id",
            "SELECT id FROM a WHERE NOT EXISTS (SELECT 1 FROM e WHERE ((a.id, a.x) > (e.id, e.v)) IS NOT TRUE) ORDER BY id",
            vec![vec![s(1)], vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE (id, x * 10) <> SOME (SELECT a_id, y FROM b) ORDER BY id",
            "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b WHERE (a.id, a.x * 10) <> (b.a_id, b.y)) ORDER BY id",
            vec![vec![s(1)], vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE (1, x) = ALL (SELECT a_id, a_id * 10 FROM b WHERE b.id < 3) ORDER BY id",
            "SELECT id FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.id < 3 AND ((1, a.x) = (b.a_id, b.a_id * 10)) IS NOT TRUE) ORDER BY id",
            vec![vec![s(1)]],
        ),
    ];
    for (rows, written, want) in &quantified {
        let want: Vec<Vec<Value>> = want.iter().map(|r| row(r)).collect();
        assert_eq!(query(&mut tx, rows), want, "{rows}");
        assert_eq!(query(&mut tx, written), want, "{written}");
    }
}

/// Assignments to several columns (`docs/sql-row-values-plan.md`, section 11), each from
/// the tables as set up, `a` read back after, with the rows SQLite 3.50.4 gave. Left out,
/// as departures: a row subquery of two rows, whose first SQLite takes, and a column
/// assigned twice, whose last SQLite takes (assumptions 1 and 19).
#[test]
fn row_writes_as_sqlite_gave_them() {
    let (_c, _magoi, db) = setup_tables("sql_sub_sqlite_row_writes");
    let text = |s: &str| Value::text(s);
    let int = Value::Integer;
    let writes: Vec<(&str, Vec<[Value; 3]>)> = vec![
        (
            "UPDATE a SET (x, name) = (x + 1, 'z') WHERE id = 1",
            vec![
                [int(1), int(11), text("z")],
                [int(2), int(20), text("bob")],
                [int(3), int(30), text("cy")],
            ],
        ),
        (
            "UPDATE a SET (x, name) = (SELECT y, name FROM b WHERE b.a_id = a.id AND b.id <> 2)",
            vec![
                [int(1), int(100), text("ANN")],
                [int(2), int(300), text("Bob")],
                [int(3), Value::Null, Value::Null],
            ],
        ),
        (
            "UPDATE a SET (name, x) = (SELECT name, y FROM b WHERE b.id = a.id + 1) WHERE id < 3",
            vec![
                [int(1), int(200), text("x")],
                [int(2), int(300), text("Bob")],
                [int(3), int(30), text("cy")],
            ],
        ),
        (
            "UPDATE a SET (x) = (id * 100), name = 'q' WHERE (id, x) > (1, 0)",
            vec![
                [int(1), int(100), text("q")],
                [int(2), int(200), text("q")],
                [int(3), int(300), text("q")],
            ],
        ),
        (
            "UPDATE a SET (x, name) = (SELECT max(y), min(name) FROM b) WHERE id = 2",
            vec![
                [int(1), int(10), text("ann")],
                [int(2), int(400), text("ANN")],
                [int(3), int(30), text("cy")],
            ],
        ),
    ];
    for (write, want) in writes {
        let mut tx = db.begin().unwrap();
        setup(&mut tx);
        run(&mut tx, write).unwrap();
        let want: Vec<Vec<Value>> = want.into_iter().map(Vec::from).collect();
        assert_eq!(
            query(&mut tx, "SELECT id, x, name FROM a ORDER BY id"),
            want,
            "{write}"
        );
    }
}

/// Compounds against SQLite (`docs/sql-union-plan.md`, sections 3 and 7, and 17): the
/// chains, the window, a compound as each form of subquery SQLite has, correlated and
/// not, in `FROM`, and the writes, each with the rows SQLite 3.50.4 gave for it (through
/// Python 3.14's `sqlite3`, 26 November 2026), each query with an `ORDER BY` of every
/// column, on `sub_names`'s tables. Left out, as a departure: `name IN (SELECT name FROM a
/// ... UNION SELECT 'ann' ...)` of `b`'s `nocase` column, which SQLite compares by the left
/// one's and this dialect refuses (`docs/sql-subqueries-plan.md`, assumption 12).
#[test]
fn compounds_as_sqlite_gave_them() {
    let (_c, _magoi, db) = setup_tables("sql_sub_sqlite_union");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let cases: Vec<(&str, Vec<Vec<Option<i64>>>)> = vec![
        (
            "SELECT x FROM a UNION SELECT y FROM b ORDER BY x",
            vec![
                vec![s(10)],
                vec![s(20)],
                vec![s(30)],
                vec![s(100)],
                vec![s(200)],
                vec![s(300)],
                vec![s(400)],
            ],
        ),
        (
            "SELECT x FROM a UNION ALL SELECT z FROM c UNION ALL SELECT x FROM a ORDER BY x",
            vec![
                vec![s(7)],
                vec![s(8)],
                vec![s(10)],
                vec![s(10)],
                vec![s(20)],
                vec![s(20)],
                vec![s(30)],
                vec![s(30)],
            ],
        ),
        (
            "SELECT a_id FROM b UNION SELECT id FROM c ORDER BY a_id",
            vec![vec![N], vec![s(1)], vec![s(2)]],
        ),
        (
            "SELECT a_id AS n FROM b WHERE a_id IS NULL UNION SELECT NULL FROM c ORDER BY n",
            vec![vec![N]],
        ),
        (
            "SELECT x FROM a UNION SELECT y FROM b ORDER BY x DESC LIMIT 3 OFFSET 1",
            vec![vec![s(300)], vec![s(200)], vec![s(100)]],
        ),
        (
            "SELECT id, x FROM a UNION SELECT a_id, y / 10 FROM b UNION ALL SELECT id, z FROM c ORDER BY id, x",
            vec![
                vec![N, s(40)],
                vec![s(1), s(7)],
                vec![s(1), s(10)],
                vec![s(1), s(20)],
                vec![s(2), s(8)],
                vec![s(2), s(20)],
                vec![s(2), s(30)],
                vec![s(3), s(30)],
            ],
        ),
        (
            "SELECT id FROM a WHERE id IN (SELECT a_id FROM b UNION SELECT id + 1 FROM c) ORDER BY id",
            vec![vec![s(1)], vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE id NOT IN (SELECT a_id FROM b WHERE a_id IS NOT NULL UNION ALL SELECT id + 1 FROM c WHERE id = 1) ORDER BY id",
            vec![vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE id NOT IN (SELECT a_id FROM b UNION SELECT id FROM c) ORDER BY id",
            vec![],
        ),
        (
            "SELECT id, (SELECT y FROM b WHERE b.id = a.id UNION SELECT y FROM b WHERE b.id = a.id) FROM a ORDER BY id",
            vec![vec![s(1), s(100)], vec![s(2), s(200)], vec![s(3), s(300)]],
        ),
        (
            "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id UNION ALL SELECT 1 FROM c WHERE c.id = a.id + 1) ORDER BY id",
            vec![vec![s(1)], vec![s(2)]],
        ),
        (
            "SELECT id FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id UNION SELECT 1 FROM c WHERE c.id = a.id) ORDER BY id",
            vec![vec![s(3)]],
        ),
        (
            "SELECT id FROM a WHERE x IN (SELECT y / 10 FROM b WHERE b.a_id = a.id UNION SELECT z * 10 - 50 FROM c WHERE c.id = a.id - 1) ORDER BY id",
            vec![vec![s(1)], vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT v, count(*) FROM (SELECT a_id AS v FROM b UNION ALL SELECT id FROM c) s GROUP BY v ORDER BY v",
            vec![vec![N, s(1)], vec![s(1), s(3)], vec![s(2), s(2)]],
        ),
        (
            "SELECT s.v, a.x FROM (SELECT id AS v FROM c UNION SELECT a_id FROM b) s JOIN a ON a.id = s.v ORDER BY s.v, a.x",
            vec![vec![s(1), s(10)], vec![s(2), s(20)]],
        ),
        (
            "SELECT id FROM a WHERE (id, x) IN (SELECT a_id, y / 10 FROM b UNION SELECT id, 20 FROM c) ORDER BY id",
            vec![vec![s(1)], vec![s(2)]],
        ),
        (
            "SELECT count(*) FROM (SELECT name FROM b UNION SELECT name FROM b WHERE id = 1) s",
            vec![vec![s(4)]],
        ),
    ];
    for (text, want) in &cases {
        let want: Vec<Vec<Value>> = want.iter().map(|r| row(r)).collect();
        assert_eq!(query(&mut tx, text), want, "{text}");
    }
    drop(tx);
    let writes: Vec<Write> = vec![
        (
            "INSERT INTO e SELECT id, x FROM a UNION SELECT id + 10, z FROM c",
            vec![(1, 10), (2, 20), (3, 30)],
            vec![(1, 10), (2, 20), (3, 30), (11, 7), (12, 8)],
        ),
        (
            "UPDATE a SET x = x + 1 WHERE id IN (SELECT a_id FROM b WHERE a_id > 1 UNION SELECT id + 2 FROM c WHERE id = 1)",
            vec![(1, 10), (2, 21), (3, 31)],
            vec![],
        ),
        (
            "DELETE FROM a WHERE id NOT IN (SELECT id FROM a WHERE id = 1 UNION ALL SELECT a_id FROM b WHERE a_id = 2)",
            vec![(1, 10), (2, 20)],
            vec![],
        ),
        (
            "INSERT INTO a SELECT id + 10, x, name FROM a UNION ALL SELECT id + 20, x + 1, name FROM a WHERE id = 1",
            vec![
                (1, 10),
                (2, 20),
                (3, 30),
                (11, 10),
                (12, 20),
                (13, 30),
                (21, 11),
            ],
            vec![],
        ),
    ];
    for (text, a, e) in writes {
        let mut tx = db.begin().unwrap();
        setup(&mut tx);
        run(&mut tx, text).unwrap();
        let pairs = |tx: &mut _, q: &str| -> Vec<(i64, i64)> {
            query(tx, q)
                .into_iter()
                .map(|r| match (&r[0], &r[1]) {
                    (Value::Integer(i), Value::Integer(x)) => (*i, *x),
                    other => panic!("{other:?}"),
                })
                .collect()
        };
        assert_eq!(
            pairs(&mut tx, "SELECT id, x FROM a ORDER BY id"),
            a,
            "{text}"
        );
        assert_eq!(
            pairs(&mut tx, "SELECT id, v FROM e ORDER BY id"),
            e,
            "{text}"
        );
    }
}

/// Statements the proofs rewrite (`docs/sql-proofs-plan.md`, section 19): a `DISTINCT`
/// proved away (section 7), and what a subquery's holder does not read (section 9), each
/// with the rows SQLite 3.50.4 gave for it (through Python's `sqlite3`, 28 November 2026),
/// as a set, and the same rows with stage 1's rewrites alone.
#[test]
fn the_proofs_as_sqlite_gave_them() {
    let (_c, _magoi, db) = setup_tables("sql_sub_sqlite_proofs");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let cases: Vec<(&str, Vec<Vec<Option<i64>>>)> = vec![
        (
            "SELECT DISTINCT id, x FROM a ORDER BY id, x LIMIT 2",
            vec![vec![s(1), s(10)], vec![s(2), s(20)]],
        ),
        (
            "SELECT DISTINCT b.id, b.y FROM b WHERE b.y > 150",
            vec![vec![s(2), s(200)], vec![s(3), s(300)], vec![s(4), s(400)]],
        ),
        (
            "SELECT id FROM a WHERE EXISTS (SELECT DISTINCT y FROM b WHERE b.a_id = a.id ORDER BY y)",
            vec![vec![s(1)], vec![s(2)]],
        ),
        (
            "SELECT id FROM a WHERE EXISTS (SELECT y FROM b WHERE b.a_id = a.id \
             UNION SELECT z FROM c WHERE c.id = a.id)",
            vec![vec![s(1)], vec![s(2)]],
        ),
        (
            "SELECT id FROM a WHERE id IN (SELECT a_id FROM b ORDER BY y)",
            vec![vec![s(1)], vec![s(2)]],
        ),
        (
            "SELECT id, (SELECT y FROM b WHERE b.id = a.id ORDER BY y) FROM a",
            vec![vec![s(1), s(100)], vec![s(2), s(200)], vec![s(3), s(300)]],
        ),
        (
            "SELECT t.a_id, a.x FROM (SELECT a_id, y FROM b ORDER BY y DESC) t \
             JOIN a ON a.id = t.a_id",
            vec![vec![s(1), s(10)], vec![s(1), s(10)], vec![s(2), s(20)]],
        ),
    ];
    let stage_1 = crate::sql::plan::Choices {
        rewrites: crate::sql::plan::Rewrites::Conditions,
        ..crate::sql::plan::Choices::default()
    };
    let sorted = |mut rows: Vec<Vec<Value>>| {
        rows.sort_by_key(|r| format!("{r:?}"));
        rows
    };
    for (text, want) in &cases {
        let want: Vec<Vec<Value>> = sorted(want.iter().map(|r| row(r)).collect());
        assert_eq!(sorted(query(&mut tx, text)), want, "{text}");
        let before = super::support::rows_with(&mut tx, text, &stage_1, 0, u64::MAX).unwrap();
        assert_eq!(sorted(before), want, "{text}: stage 1 alone");
    }
}

/// Subqueries in `FROM` merged and carried into (`docs/sql-from-merge-plan.md`, sections
/// 5, 7 and 9), each with the rows SQLite 3.50.4 gave for it (through Python's `sqlite3`,
/// 28 November 2026), as a set, and the same rows without the merges and in the
/// reference: a `WHERE` inside a `LEFT`-joined one; a constant item and a `coalesce` past
/// a `LEFT JOIN`; an expression item; a grouping and a `UNION` with a condition around
/// them, and a grouping joined under a condition carried through the equality.
#[test]
fn the_merges_as_sqlite_gave_them() {
    use crate::sql::plan::{Choices, Reads, Rewrites};
    let (_c, _magoi, db) = setup_tables("sql_sub_sqlite_merges");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let cases: Vec<(&str, Vec<Vec<Option<i64>>>)> = vec![
        (
            "SELECT a.id, t.y FROM a LEFT JOIN (SELECT * FROM b WHERE y > 150) t ON t.a_id = a.id",
            vec![vec![s(1), s(200)], vec![s(2), s(300)], vec![s(3), N]],
        ),
        (
            "SELECT a.id, t.one FROM a LEFT JOIN (SELECT a_id, 1 AS one FROM b) t \
             ON t.a_id = a.id",
            vec![
                vec![s(1), s(1)],
                vec![s(1), s(1)],
                vec![s(2), s(1)],
                vec![s(3), N],
            ],
        ),
        (
            "SELECT a.id, t.c FROM a LEFT JOIN (SELECT a_id, coalesce(y, 0) AS c FROM b \
             WHERE y > 150) t ON t.a_id = a.id",
            vec![vec![s(1), s(200)], vec![s(2), s(300)], vec![s(3), N]],
        ),
        (
            "SELECT t.id, t.w FROM (SELECT id, y + 1 AS w FROM b) t WHERE t.w > 150",
            vec![vec![s(2), s(201)], vec![s(3), s(301)], vec![s(4), s(401)]],
        ),
        (
            "SELECT t.a_id, t.n FROM (SELECT a_id, count(*) AS n FROM b GROUP BY a_id) t \
             WHERE t.a_id = 1",
            vec![vec![s(1), s(2)]],
        ),
        (
            "SELECT t.id FROM (SELECT id FROM a UNION SELECT a_id FROM b) t WHERE t.id > 1",
            vec![vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT a.id, t.n FROM a JOIN (SELECT a_id, count(*) AS n FROM b GROUP BY a_id) t \
             ON t.a_id = a.id WHERE a.id = 2",
            vec![vec![s(2), s(1)]],
        ),
        (
            "SELECT a.id, t.y FROM a RIGHT JOIN (SELECT * FROM b WHERE y > 150) t \
             ON t.a_id = a.id",
            vec![vec![s(1), s(200)], vec![s(2), s(300)], vec![N, s(400)]],
        ),
    ];
    let sorted = |mut rows: Vec<Vec<Value>>| {
        rows.sort_by_key(|r| format!("{r:?}"));
        rows
    };
    let unmerged = Choices {
        rewrites: Rewrites::Proofs,
        ..Choices::default()
    };
    let reference = Choices {
        reads: Reads::Held,
        ..Choices::default()
    };
    for (text, want) in &cases {
        let want: Vec<Vec<Value>> = sorted(want.iter().map(|r| row(r)).collect());
        assert_eq!(sorted(query(&mut tx, text)), want, "{text}");
        for choices in [&unmerged, &reference] {
            let got = super::support::rows_with(&mut tx, text, choices, 0, u64::MAX).unwrap();
            assert_eq!(sorted(got), want, "{text}: {choices:?}");
        }
    }
}

/// Correlated subqueries made joins (`docs/sql-subquery-joins-plan.md`, section 18,
/// `sub_sqlite`): on its section 22's tables (`sub_joins::setup`), each form a set takes
/// and the statements beside them, with the rows SQLite 3.50.4 gave (through Python's
/// `sqlite3`, 29 November 2026), written in here; under the default choices, under
/// `Rewrites::Merges`, as the reference, and with every candidate made a join, the loops as
/// written and as chosen, at three factors. A select item `x IN (...)`, BOOLEAN here and 1
/// or 0 in SQLite, is left out.
#[test]
fn subqueries_made_joins_as_sqlite_gave_them() {
    use crate::sql::exec::WALK_FACTOR;
    use crate::sql::plan::{Choices, LoopOrder, Reads, Rewrites, Weigh};
    let (_c, _magoi, db) = setup_tables("sql_sub_sqlite_joins");
    let mut tx = db.begin().unwrap();
    super::sub_joins::setup(&mut tx);
    let cases: Vec<(&str, Vec<Vec<Option<i64>>>)> = vec![
        (
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM notes n \
             WHERE n.user_id = u.id) ORDER BY u.id",
            vec![vec![s(1)], vec![s(3)]],
        ),
        (
            "SELECT u.id FROM users u WHERE NOT EXISTS (SELECT 1 FROM notes n \
             WHERE n.user_id = u.id) ORDER BY u.id",
            vec![vec![s(2)]],
        ),
        (
            "SELECT u.id FROM users u WHERE u.id IN (SELECT n.user_id FROM notes n \
             WHERE n.id >= u.id) ORDER BY u.id",
            vec![vec![s(1)]],
        ),
        (
            "SELECT u.id FROM users u WHERE u.id NOT IN (SELECT n.user_id FROM notes n \
             WHERE n.user_id = u.id) ORDER BY u.id",
            vec![vec![s(2)]],
        ),
        (
            "SELECT u.id FROM users u WHERE u.id NOT IN (SELECT n.user_id FROM notes n) \
             ORDER BY u.id",
            vec![],
        ),
        (
            "SELECT u.id FROM users u WHERE u.age NOT IN (SELECT o.at FROM orders o \
             WHERE o.user_id = u.id) ORDER BY u.id",
            vec![vec![s(1)], vec![s(2)], vec![s(3)]],
        ),
        (
            "SELECT u.id, (SELECT count(*) FROM notes n WHERE n.user_id = u.id) FROM users u \
             ORDER BY u.id",
            vec![vec![s(1), s(1)], vec![s(2), s(0)], vec![s(3), s(1)]],
        ),
        (
            "SELECT u.id, (SELECT max(o.at) FROM orders o WHERE o.user_id = u.id) FROM users u \
             ORDER BY u.id",
            vec![vec![s(1), s(20)], vec![s(2), N], vec![s(3), s(30)]],
        ),
        (
            "SELECT u.id, (SELECT count(*) + 1 FROM orders o WHERE o.user_id = u.id) \
             FROM users u ORDER BY u.id",
            vec![vec![s(1), s(3)], vec![s(2), s(1)], vec![s(3), s(2)]],
        ),
        (
            "SELECT u.id, (SELECT min(o.at) FROM orders o WHERE o.user_id = u.id AND o.at > 10) \
             FROM users u ORDER BY u.id",
            vec![vec![s(1), s(20)], vec![s(2), N], vec![s(3), s(30)]],
        ),
        (
            "SELECT u.id, (SELECT count(DISTINCT o.user_id) FROM orders o \
             WHERE o.user_id = u.id) FROM users u ORDER BY u.id",
            vec![vec![s(1), s(1)], vec![s(2), s(0)], vec![s(3), s(1)]],
        ),
        (
            "SELECT u.id FROM users u WHERE EXISTS (SELECT 1 FROM orders o \
             WHERE o.user_id = u.id AND o.at > 15) ORDER BY u.id",
            vec![vec![s(1)], vec![s(3)]],
        ),
        (
            "SELECT u.age, count(*) FROM users u WHERE EXISTS (SELECT 1 FROM notes n \
             WHERE n.user_id = u.id) GROUP BY u.age ORDER BY u.age",
            vec![vec![s(30), s(1)], vec![s(40), s(1)]],
        ),
        (
            "SELECT u.id FROM users u WHERE NOT EXISTS (SELECT 1 FROM orders o \
             WHERE o.user_id = u.id) AND u.id = 2 ORDER BY u.id",
            vec![vec![s(2)]],
        ),
        (
            "SELECT u.id, (SELECT count(*) FROM notes n WHERE n.user_id = u.id) FROM users u \
             WHERE u.id = 3",
            vec![vec![s(3), s(1)]],
        ),
    ];
    let merges = Choices {
        rewrites: Rewrites::Merges,
        ..Choices::default()
    };
    let reference = Choices {
        reads: Reads::Held,
        ..Choices::default()
    };
    let always = |order: LoopOrder| Choices {
        order,
        weigh: Some(Weigh::Always),
        ..Choices::default()
    };
    for (text, want) in &cases {
        let want: Vec<Vec<Value>> = want.iter().map(|r| row(r)).collect();
        assert_eq!(query(&mut tx, text), want, "{text}");
        for choices in [
            merges.clone(),
            reference.clone(),
            always(LoopOrder::Written),
            always(LoopOrder::Chosen),
        ] {
            for factor in [0, WALK_FACTOR, u64::MAX] {
                let got = super::support::rows_with(&mut tx, text, &choices, factor, u64::MAX);
                assert_eq!(got.unwrap(), want, "{text}: {choices:?} at {factor}");
            }
        }
    }
}
