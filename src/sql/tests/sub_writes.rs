//! Subqueries in writes (`docs/sql-subqueries-plan.md`, section 12): in each place a
//! write takes one; reading the target, in a `WHERE` and in an assignment, against the
//! rows worked out by hand; a refused statement changing nothing; and the plan.

use super::joins::rows_of;
use super::sub_names::setup;
use super::support::{query, run, setup_tables};
use crate::model::tables::Value;
use crate::sql::plan::{Access, Node, Rows};
use crate::sql::{self, Params};

fn int(i: i64) -> Value {
    Value::Integer(i)
}

#[test]
fn in_each_place() {
    let (_c, _magoi, db) = setup_tables("sql_sub_writes_places");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // A value of `VALUES`, uncorrelated, since a value sees no column.
    run(
        &mut tx,
        "INSERT INTO e VALUES (7, (SELECT max(id) FROM a)), (8, (SELECT count(*) FROM b))",
    )
    .unwrap();
    assert_eq!(
        query(&mut tx, "SELECT * FROM e ORDER BY id"),
        rows_of(&[&[7, 3], &[8, 4]])
    );
    // The source query of an `INSERT`, as any query.
    let text = "INSERT INTO e SELECT id + 10, (SELECT count(*) FROM b WHERE b.a_id = a.id) FROM a";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 3);
    assert_eq!(
        query(&mut tx, "SELECT * FROM e WHERE id > 10 ORDER BY id"),
        rows_of(&[&[11, 2], &[12, 1], &[13, 0]])
    );
    // An `UPDATE`'s assignment, `WHERE` and sort key, seeing the target's columns.
    let text = "UPDATE a SET x = (SELECT max(y) FROM b WHERE b.a_id = a.id) WHERE id IN (SELECT a_id FROM b)";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 2);
    assert_eq!(
        query(&mut tx, "SELECT x FROM a ORDER BY id"),
        rows_of(&[&[200], &[300], &[30]])
    );
    let text = "UPDATE a SET x = 0 ORDER BY (SELECT count(*) FROM b WHERE b.a_id = a.id) LIMIT 1";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 1);
    assert_eq!(
        query(&mut tx, "SELECT x FROM a ORDER BY id"),
        rows_of(&[&[200], &[300], &[0]])
    );
    // A `DELETE`'s `WHERE` and sort key.
    let text = "DELETE FROM e WHERE EXISTS (SELECT 1 FROM a WHERE a.id + 10 = e.id AND a.x = 0)";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 1);
    let text = "DELETE FROM e ORDER BY (SELECT max(y) FROM b) - id LIMIT 1";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 1);
    assert_eq!(
        query(&mut tx, "SELECT id FROM e ORDER BY id"),
        rows_of(&[&[7], &[8], &[11]])
    );
}

#[test]
fn reading_the_target() {
    let (_c, _magoi, db) = setup_tables("sql_sub_writes_target");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // The rows by hand: `a.x` is 10, 20, 30. Each `x` becomes the sum of the others as
    // the statement found them: 50, 40, 30.
    let text = "UPDATE a SET x = (SELECT sum(o.x) FROM a o WHERE o.id <> a.id)";
    run(&mut tx, text).unwrap();
    assert_eq!(
        query(&mut tx, "SELECT x FROM a ORDER BY id"),
        rows_of(&[&[50], &[40], &[30]])
    );
    // Every row above the mean as found, 40: the first alone, though the mean moves as
    // rows go.
    let text = "DELETE FROM a WHERE x > (SELECT avg(x) FROM a)";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 1);
    assert_eq!(
        query(&mut tx, "SELECT id FROM a ORDER BY id"),
        rows_of(&[&[2], &[3]])
    );
    // An `INSERT` of the target's rows, read whole before the first is inserted.
    let text = "INSERT INTO a SELECT id + (SELECT max(id) FROM a), x, name FROM a";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 2);
    assert_eq!(
        query(&mut tx, "SELECT id FROM a ORDER BY id"),
        rows_of(&[&[2], &[3], &[5], &[6]])
    );
}

#[test]
fn a_refused_write_changes_nothing() {
    let (_c, _magoi, db) = setup_tables("sql_sub_writes_refused");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let before = query(&mut tx, "SELECT * FROM a ORDER BY id");
    // A subquery of two rows at the last row's assignment.
    let text = "UPDATE a SET x = (SELECT y FROM b WHERE b.a_id = a.id OR a.id = 3)";
    assert!(matches!(
        run(&mut tx, text),
        Err(sql::Error::Evaluation { .. })
    ));
    // One that fails in a `DELETE`'s `WHERE`.
    let text = "DELETE FROM a WHERE x = (SELECT y / (a.id - 3) FROM b WHERE b.id = 1)";
    assert!(matches!(
        run(&mut tx, text),
        Err(sql::Error::Evaluation { .. })
    ));
    // In an `INSERT`'s value.
    let text = "INSERT INTO a VALUES (9, (SELECT y FROM b), 'z')";
    assert!(matches!(
        run(&mut tx, text),
        Err(sql::Error::Evaluation { .. })
    ));
    assert_eq!(query(&mut tx, "SELECT * FROM a ORDER BY id"), before);
    tx.commit().unwrap();
}

#[test]
fn the_plan() {
    let (_c, _magoi, db) = setup_tables("sql_sub_writes_plan");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let plan = |text: &str| {
        let prepared = sql::prepare(text).unwrap();
        sql::create_plan(&tx, &prepared, &Params::new()).unwrap().0
    };
    // An `UPDATE`'s `WHERE` takes a made read as a query's does.
    match plan("UPDATE a SET x = 1 WHERE id IN (SELECT a_id FROM b)") {
        Node::Update {
            access: Access::Made { index, .. },
            filter: Some(_),
            ..
        } => assert_eq!(index, "a_pkey"),
        other => panic!("{other:?}"),
    }
    // A value's subquery, in the plan's `Debug` form where it stands.
    let node = plan("INSERT INTO e VALUES (1, (SELECT max(y) FROM b))");
    let Node::Insert {
        rows: Rows::Values(rows),
        ..
    } = &node
    else {
        panic!("{node:?}");
    };
    let debug = format!("{:?}", rows[0][1]);
    assert!(
        debug.starts_with("Scalar(Subquery { id: 0, node: Query { source: Table(\"b\")"),
        "{debug}"
    );
    assert!(debug.contains("captures: []"), "{debug}");
    let _ = int(0);
}

/// An assignment to several columns from a row subquery (`docs/sql-row-values-plan.md`,
/// section 11), reading the target and another table, against the rows worked out by
/// hand: each row's values from the rows as the statement found them.
#[test]
fn an_assignment_of_a_row_subquery() {
    let (_c, _magoi, db) = setup_tables("sql_sub_writes_rows");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // `b`'s rows of `a`'s id, but the second: (1, 100, 'ANN') and (2, 300, 'Bob').
    run(
        &mut tx,
        "UPDATE a SET (x, name) = (SELECT y, name FROM b WHERE b.a_id = a.id AND b.id <> 2)",
    )
    .unwrap();
    assert_eq!(
        query(&mut tx, "SELECT id, x, name FROM a ORDER BY id"),
        [
            vec![int(1), int(100), Value::text("ANN")],
            vec![int(2), int(300), Value::text("Bob")],
            vec![int(3), Value::Null, Value::Null],
        ]
    );
    // The target as found: each row the next one's `x`, the last none.
    run(
        &mut tx,
        "UPDATE a SET (name, x) = (SELECT 'n', o.x FROM a o WHERE o.id = a.id + 1)",
    )
    .unwrap();
    assert_eq!(
        query(&mut tx, "SELECT id, x, name FROM a ORDER BY id"),
        [
            vec![int(1), int(300), Value::text("n")],
            vec![int(2), Value::Null, Value::text("n")],
            vec![int(3), Value::Null, Value::Null],
        ]
    );
}

/// A compound in a write (`docs/sql-union-plan.md`, section 7): a subquery of an
/// `UPDATE`'s and a `DELETE`'s `WHERE` and of a `SET`, reading the target as the
/// statement found it, and an `INSERT` from one that reads its target.
#[test]
fn a_compound_in_a_write() {
    let (_c, _magoi, db) = setup_tables("sql_sub_writes_union");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // `a` (1, 10), (2, 20), (3, 30); `b`'s `a_id`s 1, 1, 2, NULL; `c`'s ids 1, 2.
    let text = "UPDATE a SET x = x + 1 WHERE id IN (SELECT a_id FROM b WHERE a_id > 1 \
        UNION SELECT id + 2 FROM c WHERE id = 1)";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 2);
    assert_eq!(
        query(&mut tx, "SELECT id, x FROM a ORDER BY id"),
        rows_of(&[&[1, 10], &[2, 21], &[3, 31]])
    );
    // Every row's `x` the greatest of `a`'s as found and `c`'s.
    let text = "UPDATE a SET x = (SELECT max(x) FROM a UNION ALL SELECT z FROM c WHERE z > 99)";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 3);
    assert_eq!(
        query(&mut tx, "SELECT id, x FROM a ORDER BY id"),
        rows_of(&[&[1, 31], &[2, 31], &[3, 31]])
    );
    let text = "DELETE FROM a WHERE id NOT IN (SELECT id FROM a WHERE id = 1 \
        UNION ALL SELECT a_id FROM b WHERE a_id = 2)";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 1);
    assert_eq!(
        query(&mut tx, "SELECT id FROM a ORDER BY id"),
        rows_of(&[&[1], &[2]])
    );
    let text =
        "INSERT INTO a SELECT id + 10, x, name FROM a UNION ALL SELECT id + 20, x, name FROM a";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 4);
    assert_eq!(
        query(&mut tx, "SELECT id FROM a ORDER BY id"),
        rows_of(&[&[1], &[2], &[11], &[12], &[21], &[22]])
    );
}
