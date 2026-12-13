//! `SELECT DISTINCT` (`docs/sql-aggregates-plan.md`, sections 11 and 12,
//! `distinct`): result rows equal and not, by each type and each collation; NULLs; the
//! row kept, its spelling and its sort keys; with a `GROUP BY`; an alias as a sort key;
//! the window; and an output that fails on a row outside the window, raised. What a
//! script file can hold of them is in `sqltests/select/distinct.sqltest`.

use super::support::{Sim, query, run, setup_tables};
use crate::model::tables::{Db, Value};
use crate::sql::Error;

fn setup(
    name: &str,
) -> (
    crate::test_support::SimCluster,
    crate::engine::Engine<Sim>,
    Db<Sim>,
) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE t (id INTEGER, i INTEGER, r REAL, s TEXT, n TEXT COLLATE nocase, \
         b BLOB, o BOOLEAN)",
        "INSERT INTO t VALUES (1, 2, 0.0, 'a', 'Ann', x'01', TRUE), \
         (2, 1, -0.0, 'A', 'ANN', x'01', NULL), \
         (3, 2, 0.0, 'a', 'bob', NULL, TRUE), \
         (4, NULL, NULL, NULL, 'ann', NULL, NULL), \
         (5, 1, 1.5, 'b', 'Bob', x'', FALSE)",
    ] {
        run(&mut tx, text).unwrap_or_else(|err| panic!("{text}: {err:?}"));
    }
    tx.commit().unwrap();
    (c, engine, db)
}

fn int(i: i64) -> Value {
    Value::Integer(i)
}

fn text(s: &str) -> Value {
    Value::text(s)
}

#[test]
fn equal_rows_by_each_type_and_collation() {
    let (_c, _magoi, db) = setup("sql_distinct_types");
    let mut tx = db.begin().unwrap();
    // With no `ORDER BY`, in the order of the columns, NULL first.
    assert_eq!(
        query(&mut tx, "SELECT DISTINCT i FROM t"),
        vec![vec![Value::Null], vec![int(1)], vec![int(2)]]
    );
    // `-0.0` is not `0.0`.
    assert_eq!(query(&mut tx, "SELECT DISTINCT r FROM t").len(), 4);
    assert_eq!(query(&mut tx, "SELECT DISTINCT s FROM t").len(), 4);
    // `nocase`: one row for `Ann`, `ANN` and `ann`, the spelling of the row of lowest id.
    assert_eq!(
        query(&mut tx, "SELECT DISTINCT n FROM t"),
        vec![vec![text("Ann")], vec![text("bob")]]
    );
    assert_eq!(
        query(&mut tx, "SELECT DISTINCT n COLLATE binary FROM t").len(),
        5
    );
    assert_eq!(
        query(&mut tx, "SELECT DISTINCT s COLLATE nocase FROM t"),
        vec![vec![Value::Null], vec![text("a")], vec![text("b")]]
    );
    assert_eq!(query(&mut tx, "SELECT DISTINCT b FROM t").len(), 3);
    assert_eq!(
        query(&mut tx, "SELECT DISTINCT o FROM t"),
        vec![
            vec![Value::Null],
            vec![Value::Boolean(false)],
            vec![Value::Boolean(true)]
        ]
    );
    // Rows equal only when every column is.
    assert_eq!(
        query(&mut tx, "SELECT DISTINCT i, o FROM t"),
        vec![
            vec![Value::Null, Value::Null],
            vec![int(1), Value::Null],
            vec![int(1), Value::Boolean(false)],
            vec![int(2), Value::Boolean(true)]
        ]
    );
    // `*` with no two rows equal; `SELECT ALL` the default.
    assert_eq!(query(&mut tx, "SELECT DISTINCT * FROM t").len(), 5);
    assert_eq!(query(&mut tx, "SELECT ALL i FROM t").len(), 5);
}

#[test]
fn sort_keys_of_the_row_kept() {
    let (_c, _magoi, db) = setup("sql_distinct_order");
    let mut tx = db.begin().unwrap();
    // Each `i` placed by the `id` of its row of lowest id: 2 (id 1), 1 (id 2), NULL (4).
    assert_eq!(
        query(&mut tx, "SELECT DISTINCT i FROM t ORDER BY id"),
        vec![vec![int(2)], vec![int(1)], vec![Value::Null]]
    );
    assert_eq!(
        query(&mut tx, "SELECT DISTINCT i FROM t ORDER BY id DESC"),
        vec![vec![Value::Null], vec![int(1)], vec![int(2)]]
    );
    // An alias as a sort key, and inside one.
    assert_eq!(
        query(
            &mut tx,
            "SELECT DISTINCT i + 1 AS x FROM t WHERE i IS NOT NULL ORDER BY x DESC"
        ),
        vec![vec![int(3)], vec![int(2)]]
    );
    assert_eq!(
        query(
            &mut tx,
            "SELECT DISTINCT i + 1 AS x FROM t WHERE i IS NOT NULL ORDER BY -x"
        ),
        vec![vec![int(3)], vec![int(2)]]
    );
    // The window counts the rows that differ.
    assert_eq!(
        query(
            &mut tx,
            "SELECT DISTINCT n FROM t ORDER BY n LIMIT 1 OFFSET 1"
        ),
        vec![vec![text("bob")]]
    );
    assert_eq!(
        query(&mut tx, "SELECT DISTINCT i FROM t LIMIT 2"),
        vec![vec![Value::Null], vec![int(1)]]
    );
    // With a `GROUP BY`: the group rows the `HAVING` keeps; a sort key from the first
    // group of equal result rows, in its keys' order.
    assert_eq!(
        query(&mut tx, "SELECT DISTINCT count(*) FROM t GROUP BY i"),
        vec![vec![int(1)], vec![int(2)]]
    );
    assert_eq!(
        query(
            &mut tx,
            "SELECT DISTINCT count(*) FROM t GROUP BY i ORDER BY i DESC"
        ),
        vec![vec![int(2)], vec![int(1)]]
    );
    assert_eq!(
        query(
            &mut tx,
            "SELECT DISTINCT count(*) AS c FROM t GROUP BY i HAVING c > 1"
        ),
        vec![vec![int(2)]]
    );
}

#[test]
fn every_output_is_made() {
    let (_c, _magoi, db) = setup("sql_distinct_fails");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "INSERT INTO t (id, i) VALUES (6, 0)").unwrap();
    // Without `DISTINCT` the outputs are made for the window's rows alone; with it, for
    // every row kept, so `10 / i` fails on the last row though the window is the first.
    assert_eq!(
        query(&mut tx, "SELECT 10 / i FROM t WHERE i IS NOT NULL LIMIT 1").len(),
        1
    );
    match run(
        &mut tx,
        "SELECT DISTINCT 10 / i FROM t WHERE i IS NOT NULL LIMIT 1",
    ) {
        Err(Error::Evaluation { what, .. }) => assert_eq!(what, "division by zero"),
        other => panic!("{other:?}"),
    }
}

/// `SELECT DISTINCT` over a join (`docs/sql-joins-plan.md`, section 13): the first of
/// equal result rows in the loops' order kept, with its sort keys.
#[test]
fn distinct_over_a_join() {
    let (_c, _magoi, db) = setup_tables("sql_distinct_join");
    let mut tx = db.begin().unwrap();
    super::joins::abc(&mut tx);
    let int = Value::Integer;
    let text = "SELECT DISTINCT a.x FROM a CROSS JOIN b WHERE b.a_id = a.id ORDER BY b.y DESC";
    assert_eq!(query(&mut tx, text), [[int(20)], [int(10)]]);
    let text = "SELECT DISTINCT a.x FROM a CROSS JOIN b WHERE b.a_id = a.id ORDER BY b.y";
    assert_eq!(query(&mut tx, text), [[int(10)], [int(20)]]);
    let text = "SELECT DISTINCT * FROM a CROSS JOIN a b WHERE a.x < b.x LIMIT 2";
    assert_eq!(
        query(&mut tx, text),
        [
            [int(1), int(10), int(2), int(20)],
            [int(1), int(10), int(3), int(30)]
        ]
    );
}
