//! An `UPDATE` never reads what it wrote (`docs/sql-writes-plan.md`, section 3): through
//! an index on the column it changes each row moves once; `SET id = id + 1` through the
//! primary key runs whether the rows come in the index's order or in row id order;
//! every assignment sees the row as read; `INSERT INTO t SELECT ... FROM t` reads `t`
//! whole before it inserts; and an `UPDATE` with an `ORDER BY` and a `LIMIT` read in
//! the order of the index it changes moves only the window's rows.

use super::support::{Sim, query, run, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::exec::run_with;
use crate::sql::{self, Params};

fn ints(rows: Vec<Vec<Value>>) -> Vec<Vec<i64>> {
    rows.into_iter()
        .map(|row| {
            row.into_iter()
                .map(|v| match v {
                    Value::Integer(i) => i,
                    v => panic!("{v:?}"),
                })
                .collect()
        })
        .collect()
}

/// Runs `text` with `factor`, asserting its plan reads through `index`.
fn run_through(tx: &mut Tx<Sim>, text: &str, index: &str, factor: u64) -> u64 {
    let prepared = sql::prepare(text).unwrap();
    let plan = sql::create_plan(tx, &prepared, &Params::new()).unwrap();
    let debug = format!("{plan:?}");
    assert!(debug.contains(&format!("index: \"{index}\"")), "{debug}");
    run_with(tx, plan, factor).unwrap().rows_changed()
}

/// Through an index on the column it changes, read by id and by a walk: each row moves
/// once, though its new place in the index is ahead of the read.
#[test]
fn an_update_through_the_index_it_changes_moves_each_row_once() {
    let (_c, _magoi, db) = setup_tables("sql_halloween_index");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER)",
    )
    .unwrap();
    run(&mut tx, "CREATE INDEX t_a ON t (a)").unwrap();
    let values: Vec<String> = (1..=60).map(|i| format!("({i}, {i})")).collect();
    run(
        &mut tx,
        &format!("INSERT INTO t VALUES {}", values.join(", ")),
    )
    .unwrap();
    tx.commit().unwrap();
    for factor in [0, u64::MAX] {
        let mut tx = db.begin().unwrap();
        let changed = run_through(&mut tx, "UPDATE t SET a = a + 5 WHERE a > 0", "t_a", factor);
        assert_eq!(changed, 60);
        let rows = ints(query(&mut tx, "SELECT id, a FROM t"));
        assert_eq!(rows, (1..=60).map(|i| vec![i, i + 5]).collect::<Vec<_>>());
        let changed = run_through(
            &mut tx,
            "UPDATE t SET a = a - 100 WHERE a < 1000",
            "t_a",
            factor,
        );
        assert_eq!(changed, 60);
        let rows = ints(query(&mut tx, "SELECT id, a FROM t WHERE a < 0"));
        assert_eq!(rows, (1..=60).map(|i| vec![i, i - 95]).collect::<Vec<_>>());
    }
}

/// A write whose `WHERE` the rewrite changes (`docs/sql-conditions-plan.md`, section 11),
/// through the index it changes: a condition inferred through an equality, an `OR` of
/// points, points met, and a common factor; read by id and by a walk, each row moves
/// once, and a `DELETE` takes the rows the `WHERE` keeps.
#[test]
fn a_write_rewritten_through_the_index_it_changes() {
    let (_c, _magoi, db) = setup_tables("sql_halloween_rewritten");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER)",
    )
    .unwrap();
    run(&mut tx, "CREATE INDEX t_a ON t (a)").unwrap();
    let values: Vec<String> = (1..=40).map(|i| format!("({i}, {i}, {i})")).collect();
    run(
        &mut tx,
        &format!("INSERT INTO t VALUES {}", values.join(", ")),
    )
    .unwrap();
    tx.commit().unwrap();
    for factor in [0, u64::MAX] {
        let mut tx = db.begin().unwrap();
        // `a <= 30`, inferred from `a = b AND b <= 30`, read through `t_a`.
        let text = "UPDATE t SET a = a + 5 WHERE a = b AND b <= 30";
        assert_eq!(run_through(&mut tx, text, "t_a", factor), 30);
        let rows = ints(query(&mut tx, "SELECT id, a FROM t WHERE id <= 30"));
        assert_eq!(rows, (1..=30).map(|i| vec![i, i + 5]).collect::<Vec<_>>());
        // An `OR` of points, and two `IN`s met: the rows of `a` 36 to 39 and 40, once.
        let text = "UPDATE t SET a = a + 100 WHERE a = 36 OR a = 37 OR a IN (38, 39)";
        assert_eq!(run_through(&mut tx, text, "t_a", factor), 4);
        let text = "UPDATE t SET a = a + 100 WHERE a IN (40, 140, 240) AND a IN (40, 41)";
        assert_eq!(run_through(&mut tx, text, "t_a", factor), 1);
        let rows = ints(query(&mut tx, "SELECT id, a FROM t WHERE id > 35"));
        assert_eq!(
            rows,
            (36..=40).map(|i| vec![i, i + 100]).collect::<Vec<_>>()
        );
        // A common factor, `a > 100`, read through `t_a`.
        let text = "DELETE FROM t WHERE (a > 100 AND b < 38) OR (a > 100 AND b = 40)";
        assert_eq!(run_through(&mut tx, text, "t_a", factor), 3);
        let rows = ints(query(&mut tx, "SELECT id FROM t WHERE id > 35"));
        assert_eq!(rows, [[38], [39]]);
    }
}

/// `SET id = id + 1` through the primary key: with a factor of 0 the rows come in the
/// index's order, each read by its id; with `u64::MAX` in row id order, by a walk; and
/// the rows were inserted in descending key order, so the two differ. Either way each
/// key moves up once, checked as the statement leaves the table.
#[test]
fn a_key_shifted_in_either_order() {
    let (_c, _magoi, db) = setup_tables("sql_halloween_shift");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)",
    )
    .unwrap();
    let values: Vec<String> = (1..=30).rev().map(|i| format!("({i}, {i})")).collect();
    run(
        &mut tx,
        &format!("INSERT INTO t VALUES {}", values.join(", ")),
    )
    .unwrap();
    tx.commit().unwrap();
    for factor in [0, u64::MAX] {
        let mut tx = db.begin().unwrap();
        for step in [1, -1, 7] {
            let text = format!("UPDATE t SET id = id + ({step}) WHERE id > -100");
            assert_eq!(run_through(&mut tx, &text, "t_pkey", factor), 30);
        }
        let mut rows = ints(query(&mut tx, "SELECT id, v FROM t"));
        rows.sort();
        assert_eq!(rows, (1..=30).map(|i| vec![i + 7, i]).collect::<Vec<_>>());
        // And by a scan.
        run(&mut tx, "UPDATE t SET id = id - 7").unwrap();
        let mut rows = ints(query(&mut tx, "SELECT id, v FROM t"));
        rows.sort();
        assert_eq!(rows, (1..=30).map(|i| vec![i, i]).collect::<Vec<_>>());
        tx.commit().unwrap();
    }
}

/// Every assignment sees the row as read: two columns swap, both of them unique keys,
/// and a column assigned from itself and from the other sees the old values.
#[test]
fn a_swap_of_two_columns() {
    let (_c, _magoi, db) = setup_tables("sql_halloween_swap");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "CREATE TABLE t (a INTEGER UNIQUE, b INTEGER UNIQUE)",
    )
    .unwrap();
    run(&mut tx, "INSERT INTO t VALUES (1, 2), (2, 3), (3, 1)").unwrap();
    run(&mut tx, "UPDATE t SET a = b, b = a").unwrap();
    assert_eq!(
        ints(query(&mut tx, "SELECT a, b FROM t")),
        [[2, 1], [3, 2], [1, 3]]
    );
    run(
        &mut tx,
        "UPDATE t SET a = a * 10 + b, b = b * 10 + a WHERE b > 0",
    )
    .unwrap();
    assert_eq!(
        ints(query(&mut tx, "SELECT a, b FROM t")),
        [[21, 12], [32, 23], [13, 31]]
    );
    tx.commit().unwrap();
}

/// `INSERT INTO t SELECT ... FROM t` reads `t` whole before it inserts: the rows it
/// inserts are those that were there, once each.
#[test]
fn an_insert_from_its_own_table() {
    let (_c, _magoi, db) = setup_tables("sql_halloween_insert");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (a INTEGER)").unwrap();
    run(&mut tx, "INSERT INTO t VALUES (1), (2), (3)").unwrap();
    for (n, expected) in [(3, 6), (6, 12), (12, 24)] {
        let changed = run(&mut tx, "INSERT INTO t SELECT a + 10 FROM t")
            .unwrap()
            .rows_changed();
        assert_eq!(changed, n);
        assert_eq!(query(&mut tx, "SELECT a FROM t").len(), expected);
    }
    tx.commit().unwrap();
}

/// `SET a = a + 100 ORDER BY a LIMIT 3` through the index on `a`, read in its order by
/// id (a factor of 0) and sorted (the largest): the three lowest move once each,
/// though their new places are ahead of the read.
#[test]
fn an_ordered_update_through_the_index_it_changes() {
    let (_c, _magoi, db) = setup_tables("sql_halloween_ordered");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER)",
    )
    .unwrap();
    run(&mut tx, "CREATE INDEX t_a ON t (a)").unwrap();
    let values: Vec<String> = (1..=60).map(|i| format!("({i}, {})", 61 - i)).collect();
    run(
        &mut tx,
        &format!("INSERT INTO t VALUES {}", values.join(", ")),
    )
    .unwrap();
    tx.commit().unwrap();
    for (factor, text) in [
        (0, "UPDATE t SET a = a + 100 ORDER BY a LIMIT 3"),
        (u64::MAX, "UPDATE t SET a = a + 100 ORDER BY a LIMIT 3"),
        (0, "UPDATE t SET a = a + 100 WHERE a > 0 ORDER BY a LIMIT 3"),
        (
            u64::MAX,
            "UPDATE t SET a = a + 100 WHERE a > 0 ORDER BY a LIMIT 3",
        ),
    ] {
        let mut tx = db.begin().unwrap();
        assert_eq!(run_through(&mut tx, text, "t_a", factor), 3);
        let moved = ints(query(
            &mut tx,
            "SELECT id, a FROM t WHERE a > 100 ORDER BY id",
        ));
        assert_eq!(
            moved,
            [vec![58, 103], vec![59, 102], vec![60, 101]],
            "{text}"
        );
        assert_eq!(query(&mut tx, "SELECT a FROM t WHERE a <= 100").len(), 57);
    }
}

/// A subquery that reads the target sees it as the statement found it
/// (`docs/sql-subqueries-plan.md`, section 12): every row gathered, and every subquery run
/// for the last time, before the first is written.
#[test]
fn a_subquery_reads_the_target_as_the_statement_found_it() {
    let (_c, _magoi, db) = setup_tables("sql_halloween_subquery");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, x INTEGER)",
        "CREATE INDEX t_x ON t (x)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let values: Vec<String> = (1..=300).map(|i| format!("({i}, {})", i * 10)).collect();
    run(
        &mut tx,
        &format!("INSERT INTO t VALUES {}", values.join(", ")),
    )
    .unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    // Every row takes the maximum the table had: 3001, not 3002 and on.
    let changed = run(&mut tx, "UPDATE t SET x = (SELECT max(x) FROM t) + 1")
        .unwrap()
        .rows_changed();
    assert_eq!(changed, 300);
    assert_eq!(ints(query(&mut tx, "SELECT DISTINCT x FROM t")), [[3001]]);
    // A correlated one reads the rows as they were, too.
    run(&mut tx, "UPDATE t SET x = id * 10").unwrap();
    run(
        &mut tx,
        "UPDATE t SET x = (SELECT count(*) FROM t u WHERE u.x < t.x) + 100",
    )
    .unwrap();
    assert_eq!(
        ints(query(&mut tx, "SELECT id, x FROM t WHERE id <= 3")),
        [[1, 100], [2, 101], [3, 102]]
    );
    // A quantified comparison of the target (`docs/sql-quantified-plan.md`, section 6):
    // `x >= ALL` of the table as found keeps the one greatest row, and an `UPDATE` through
    // the index it changes, which would find a new greatest at each row, changes it alone.
    run(&mut tx, "UPDATE t SET x = id * 10").unwrap();
    let changed = run(
        &mut tx,
        "UPDATE t SET x = x + 1000 WHERE x >= ALL (SELECT x FROM t)",
    )
    .unwrap()
    .rows_changed();
    assert_eq!(changed, 1);
    assert_eq!(
        ints(query(&mut tx, "SELECT id, x FROM t WHERE x > 3000")),
        [[300, 4000]]
    );
    // And correlated: each row against the rows before it as found, each above them all;
    // had the first written been seen, the second would be below it.
    let changed = run(
        &mut tx,
        "UPDATE t SET x = 100000 WHERE id <= 20 AND x > ALL (SELECT u.x FROM t u WHERE u.id < t.id)",
    )
    .unwrap()
    .rows_changed();
    assert_eq!(changed, 20);
    assert_eq!(
        ints(query(&mut tx, "SELECT count(*) FROM t WHERE x = 100000")),
        [[20]]
    );
    drop(tx);
    // A `DELETE` whose `IN` reads the target through the index it deletes from, its set
    // of two values read as two points of 300 rows, by id and by a walk.
    for factor in [0, u64::MAX] {
        let mut tx = db.begin().unwrap();
        let changed = run_through(
            &mut tx,
            "DELETE FROM t WHERE x IN (SELECT x FROM t WHERE x < 30)",
            "t_x",
            factor,
        );
        assert_eq!(changed, 2);
        assert_eq!(
            query(&mut tx, "SELECT id FROM t WHERE id < 4"),
            [[Value::Integer(3)]]
        );
        let changed = run(&mut tx, "DELETE FROM t WHERE x = (SELECT max(x) FROM t)")
            .unwrap()
            .rows_changed();
        assert_eq!(changed, 1);
        assert_eq!(
            query(&mut tx, "SELECT count(*) FROM t"),
            [[Value::Integer(297)]]
        );
    }
}

/// `SET (a, b) = (b, a)` swaps (`docs/sql-row-values-plan.md`, section 11): each value
/// is evaluated against the row as read, on two unique keys; and a row subquery that
/// reads the target sees it as the statement found it.
#[test]
fn a_swap_of_two_columns_by_a_row() {
    let (_c, _magoi, db) = setup_tables("sql_halloween_row_swap");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER UNIQUE, b INTEGER UNIQUE)",
    )
    .unwrap();
    run(
        &mut tx,
        "INSERT INTO t VALUES (1, 1, 2), (2, 2, 3), (3, 3, 1)",
    )
    .unwrap();
    run(&mut tx, "UPDATE t SET (a, b) = (b, a)").unwrap();
    assert_eq!(
        ints(query(&mut tx, "SELECT a, b FROM t ORDER BY id")),
        [[2, 1], [3, 2], [1, 3]]
    );
    // Each row takes its neighbour's pair, as the statement found them, not as written.
    run(
        &mut tx,
        "UPDATE t SET (a, b) = (SELECT u.b, u.a FROM t u WHERE u.id = mod(t.id, 3) + 1)",
    )
    .unwrap();
    assert_eq!(
        ints(query(&mut tx, "SELECT a, b FROM t ORDER BY id")),
        [[2, 3], [3, 1], [1, 2]]
    );
    tx.commit().unwrap();
}

/// An `INSERT` from a compound of its own table reads it as the statement found it
/// (`docs/sql-union-plan.md`, section 7): each arm the rows there before, none of those
/// the statement writes.
#[test]
fn an_insert_from_a_compound_of_its_own_table() {
    let (_c, _magoi, db) = setup_tables("sql_halloween_union");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (a INTEGER)").unwrap();
    run(&mut tx, "INSERT INTO t VALUES (1), (2), (3)").unwrap();
    let text = "INSERT INTO t SELECT a + 10 FROM t UNION ALL SELECT a + 10 FROM t WHERE a > 10";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 3);
    let text = "INSERT INTO t SELECT a FROM t UNION SELECT a + 100 FROM t";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 12);
    assert_eq!(query(&mut tx, "SELECT a FROM t").len(), 18);
}
