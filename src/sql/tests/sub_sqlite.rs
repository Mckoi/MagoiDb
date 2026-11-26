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
