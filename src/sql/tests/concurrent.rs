//! Commits at the same time (`docs/sql-layer-plan.md`, section 7): each row of its
//! table, two transactions from one head, A committed first, then B. A change of
//! schema is refused beside any other, so an index's name checked on B's base holds on
//! the head; a read of a system table is not guarded.

use super::support::{Sim, assert_name, run, run_committed, setup_tables};
use crate::engine::{self, Engine};
use crate::model::tables::{Db, Rejection, Table, Tx, Value, worth_another_attempt};
use crate::sql::{NameError, Span};
use crate::test_support::SimCluster;

/// Tables `t` and `u` (`a INTEGER`), made through SQL, with an index `i` on `t` if
/// `with_i`, and ids reserved for `u`. Bind all four, so that they drop in reverse
/// order.
fn setup(name: &str, with_i: bool) -> (SimCluster, Engine<Sim>, Db<Sim>, Table) {
    let (c, engine, db) = setup_tables(name);
    run_committed(&db, "CREATE TABLE t (a INTEGER)").unwrap();
    run_committed(&db, "CREATE TABLE u (a INTEGER)").unwrap();
    if with_i {
        run_committed(&db, "CREATE INDEX i ON t (a)").unwrap();
    }
    let u = db.begin().unwrap().table("u").unwrap().unwrap();
    db.reserve_ids(&u, 16).unwrap();
    (c, engine, db, u)
}

/// Runs `a` and then commits it, then `b`'s commit from the same head: B's result.
fn race(
    db: &Db<Sim>,
    a: &dyn Fn(&mut Tx<Sim>),
    b: &dyn Fn(&mut Tx<Sim>),
) -> Result<engine::Head, engine::Error> {
    let mut ta = db.begin().unwrap();
    let mut tb = db.begin().unwrap();
    a(&mut ta);
    b(&mut tb);
    ta.commit().unwrap();
    tb.commit()
}

/// A serialization failure of the catalog: `table` 0.
#[track_caller]
fn assert_catalog_conflict(result: Result<engine::Head, engine::Error>) {
    let err = result.unwrap_err();
    assert_eq!(
        Rejection::of(&err),
        Some(Rejection::Serialization { table: 0, row: 0 }),
        "{err:?}"
    );
    match &err {
        engine::Error::Rejected { reason, .. } => {
            assert!(worth_another_attempt(reason))
        }
        other => panic!("not a rejection: {other:?}"),
    }
}

fn sql(text: &'static str) -> impl Fn(&mut Tx<Sim>) {
    move |tx| {
        run(tx, text).unwrap();
    }
}

#[test]
fn two_indexes_of_one_name_on_two_tables() {
    let (_c, _magoi, db, _) = setup("sql_concurrent_two_indexes", false);
    let result = race(
        &db,
        &sql("CREATE INDEX i ON t (a)"),
        &sql("CREATE INDEX i ON u (a)"),
    );
    assert_catalog_conflict(result);
    let text = "CREATE INDEX i ON u (a)";
    assert_name(
        run_committed(&db, text),
        NameError::IndexExists,
        "i",
        Span::new(13, 14),
    );
}

#[test]
fn an_index_and_a_constraint_of_one_name() {
    let (_c, _magoi, db, _) = setup("sql_concurrent_index_constraint", false);
    let text = "CREATE TABLE x (a INTEGER, CONSTRAINT i UNIQUE (a))";
    let result = race(&db, &sql("CREATE INDEX i ON t (a)"), &sql(text));
    assert_catalog_conflict(result);
    let i = text.find(" i ").unwrap() + 1;
    assert_name(
        run_committed(&db, text),
        NameError::IndexExists,
        "i",
        Span::new(i, i + 1),
    );
}

#[test]
fn an_invented_name_and_an_index_of_that_name() {
    let (_c, _magoi, db, _) = setup("sql_concurrent_invented", false);
    let text = "CREATE INDEX x_a_key ON t (a)";
    let result = race(&db, &sql("CREATE TABLE x (a INTEGER UNIQUE)"), &sql(text));
    assert_catalog_conflict(result);
    assert_name(
        run_committed(&db, text),
        NameError::IndexExists,
        "x_a_key",
        Span::new(13, 20),
    );
}

#[test]
fn two_drops_of_one_index() {
    let (_c, _magoi, db, _) = setup("sql_concurrent_two_drops", true);
    let result = race(&db, &sql("DROP INDEX i"), &sql("DROP INDEX i"));
    assert_catalog_conflict(result);
    assert_name(
        run_committed(&db, "DROP INDEX i"),
        NameError::NoIndex,
        "i",
        Span::new(11, 12),
    );
}

#[test]
fn two_indexes_of_two_names() {
    let (_c, _magoi, db, _) = setup("sql_concurrent_two_names", false);
    let result = race(
        &db,
        &sql("CREATE INDEX i ON t (a)"),
        &sql("CREATE INDEX j ON u (a)"),
    );
    assert_catalog_conflict(result);
    run_committed(&db, "CREATE INDEX j ON u (a)").unwrap();
    assert_eq!(db.view().unwrap().index_names().unwrap(), ["i", "j"]);
}

#[test]
fn an_index_beside_rows_of_another_table() {
    let (_c, _magoi, db, u) = setup("sql_concurrent_rows", false);
    let insert = |tx: &mut Tx<Sim>| {
        tx.insert(&u, &[Value::Integer(1)]).unwrap();
    };
    let head = race(&db, &sql("CREATE INDEX i ON t (a)"), &insert).unwrap();
    let view = db.view_at(head.index).unwrap();
    assert_eq!(view.index_names().unwrap(), ["i"]);
    assert_eq!(view.rows(&u, 0).unwrap().count(), 1);
}

/// B reads `system.indexes`, finds no `i`, and writes rows: its read is not guarded,
/// and it merges beside the index it did not see.
#[test]
fn a_read_of_a_system_table_is_not_guarded() {
    let (_c, _magoi, db, u) = setup("sql_concurrent_read", false);
    let read_then_insert = |tx: &mut Tx<Sim>| {
        let indexes = run(tx, "SELECT * FROM system.indexes").unwrap();
        assert!(indexes.is_empty());
        tx.insert(&u, &[Value::Integer(1)]).unwrap();
    };
    let head = race(&db, &sql("CREATE INDEX i ON t (a)"), &read_then_insert).unwrap();
    let view = db.view_at(head.index).unwrap();
    assert_eq!(view.index_names().unwrap(), ["i"]);
    assert_eq!(view.rows(&u, 0).unwrap().count(), 1);
}

/// The rows of `docs/client/tables.md`, section 8, that insert, written as statements
/// (`docs/sql-writes-plan.md`, section 15; the rows that update and delete are in
/// `sqltests/transactions/writes.sqltest`).
#[test]
fn the_two_client_rows_that_insert_written_as_statements() {
    let (_c, _magoi, db, _) = setup("sql_concurrent_inserts", false);
    run_committed(&db, "CREATE TABLE k (a INTEGER UNIQUE)").unwrap();
    let count = |db: &Db<Sim>, name: &str| {
        let view = db.view().unwrap();
        let table = view.table(name).unwrap().unwrap();
        view.rows(&table, 0).unwrap().count()
    };
    race(
        &db,
        &sql("INSERT INTO t VALUES (1)"),
        &sql("INSERT INTO t VALUES (2), (3)"),
    )
    .unwrap();
    assert_eq!(count(&db, "t"), 3);
    race(
        &db,
        &sql("INSERT INTO t VALUES (4)"),
        &sql("INSERT INTO u VALUES (4)"),
    )
    .unwrap();
    assert_eq!((count(&db, "t"), count(&db, "u")), (4, 1));
    let err = race(
        &db,
        &sql("INSERT INTO k VALUES (5)"),
        &sql("INSERT INTO k VALUES (6), (5)"),
    )
    .unwrap_err();
    let k = db.view().unwrap().table("k").unwrap().unwrap();
    assert!(
        matches!(Rejection::of(&err), Some(Rejection::Constraint { table, index: 1, .. }) if table == k.id()),
        "{err:?}"
    );
    match &err {
        engine::Error::Rejected { reason, .. } => assert!(!worth_another_attempt(reason)),
        other => panic!("{other:?}"),
    }
    assert_eq!(count(&db, "k"), 1);
    race(
        &db,
        &sql("CREATE TABLE x (a INTEGER)"),
        &sql("INSERT INTO t VALUES (7)"),
    )
    .unwrap();
    assert_eq!(count(&db, "t"), 5);
    let t = db.view().unwrap().table("t").unwrap().unwrap();
    let err = race(&db, &sql("DROP TABLE t"), &sql("INSERT INTO t VALUES (8)")).unwrap_err();
    assert!(
        matches!(Rejection::of(&err), Some(Rejection::Serialization { table, .. }) if table == t.id() || table == 0),
        "{err:?}"
    );
}
