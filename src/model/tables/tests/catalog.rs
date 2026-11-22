//! The catalog and the handle's table calls: create, drop, names, what each refuses,
//! a table read back as created, stale table handles, and the partition's type.

use super::support::{model_err, setup, setup_tables};
use crate::model::tables::{
    CATALOG, Column, Db, Error, TABLE_IDS, TableDef, Type, Value, table_keys,
};

fn def<'a>(name: &'a str, columns: &'a [Column]) -> TableDef<'a> {
    TableDef {
        name,
        columns,
        indexes: &[],
    }
}

fn columns() -> Vec<Column> {
    vec![
        Column::new("id", Type::Integer).not_null(),
        Column::new("name", Type::Text).collate("nocase"),
        Column::new("photo", Type::Blob),
    ]
}

#[test]
fn tables_are_created_read_back_and_dropped() {
    let (_c, _magoi, db) = setup_tables("tables_catalog_create");
    let cols = columns();
    let mut tx = db.begin().unwrap();
    let users = tx.create_table(&def("users", &cols)).unwrap();
    let orders = tx.create_table(&def("orders", &cols[..1])).unwrap();
    let aa = tx.create_table(&def("aa", &cols[..2])).unwrap();
    assert_eq!((users.id(), orders.id(), aa.id()), (1, 2, 3));
    assert_eq!(tx.tables().unwrap(), ["aa", "orders", "users"]);
    assert_eq!(tx.table("users").unwrap().as_ref(), Some(&users));
    assert_eq!(tx.table("user").unwrap(), None);
    let head = tx.commit().unwrap();

    let view = db.view_at(head.index).unwrap();
    let read = view.table("users").unwrap().unwrap();
    assert_eq!(read, users);
    assert_eq!(read.name(), "users");
    assert_eq!(read.columns().len(), 3);
    assert_eq!(read.columns()[1].collation(), Some("nocase"));
    assert_eq!(read.column_id("photo"), Some(3));
    assert_eq!(read.column_id("nope"), None);
    assert_eq!(view.tables().unwrap(), ["aa", "orders", "users"]);

    // A drop removes every key of the table; its id is never given again.
    db.reserve_ids(&orders, 4).unwrap();
    let mut tx = db.begin().unwrap();
    tx.insert(&orders, &[Value::Integer(1)]).unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    tx.drop_table("orders").unwrap();
    assert_eq!(tx.table("orders").unwrap(), None);
    let again = tx.create_table(&def("orders", &cols[..1])).unwrap();
    assert_eq!(again.id(), 4);
    let head = tx.commit().unwrap();
    let raw = db.partition().view_at(head.index).unwrap();
    let keys: Vec<_> = raw
        .keys(table_keys(orders.id()))
        .map(Result::unwrap)
        .collect();
    assert!(keys.is_empty(), "{keys:?}");
    let view = db.view_at(head.index).unwrap();
    assert_eq!(view.table("orders").unwrap().unwrap().id(), 4);
    assert_eq!(view.tables().unwrap(), ["aa", "orders", "users"]);
}

#[test]
fn what_the_table_calls_refuse() {
    let (_c, _magoi, db) = setup_tables("tables_catalog_refusals");
    let cols = columns();
    let mut tx = db.begin().unwrap();
    tx.create_table(&def("users", &cols)).unwrap();
    assert!(matches!(
        model_err(tx.create_table(&def("users", &cols))),
        Error::TableExists(name) if name == "users"
    ));
    assert!(matches!(
        model_err(tx.drop_table("nobody")),
        Error::NoTable(_)
    ));
    assert!(matches!(
        model_err(tx.create_table(&def("bad", &[]))),
        Error::BadDefinition(_)
    ));
    // Refusals edit nothing, so the transaction still commits.
    tx.commit().unwrap();
}

#[test]
fn a_stale_table_handle_is_refused() {
    let (_c, _magoi, db) = setup_tables("tables_catalog_stale");
    let cols = columns();
    let mut tx = db.begin().unwrap();
    let users = tx.create_table(&def("users", &cols)).unwrap();
    tx.commit().unwrap();
    db.reserve_ids(&users, 4).unwrap();

    // Dropped in this transaction, or by a commit since the handle was read.
    let mut tx = db.begin().unwrap();
    tx.drop_table("users").unwrap();
    let row = [Value::Integer(1), Value::Null, Value::Null];
    assert!(matches!(
        model_err(tx.insert(&users, &row)),
        Error::NoTable(_)
    ));
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    assert!(matches!(
        model_err(tx.insert(&users, &row)),
        Error::NoTable(_)
    ));
    assert!(matches!(
        model_err(tx.update(&users, 1, &[])),
        Error::NoTable(_)
    ));
    assert!(matches!(model_err(tx.delete(&users, 1)), Error::NoTable(_)));
    // Reads check the handle as writes do.
    assert!(matches!(model_err(tx.get(&users, 1)), Error::NoTable(_)));
    assert!(matches!(model_err(tx.rows(&users, 0)), Error::NoTable(_)));
    drop(tx);
    let view = db.view().unwrap();
    assert!(matches!(model_err(view.get(&users, 1)), Error::NoTable(_)));
    drop(view);
    // And a lease is refused for it.
    assert!(matches!(
        model_err(db.reserve_ids(&users, 4)),
        Error::NoTable(_)
    ));
}

/// A table id is never used again once its table is committed, but one a transaction
/// took and never committed is given to the next table created: a handle on the first
/// table then names another, which only its schema tells apart.
#[test]
fn a_handle_whose_id_went_to_another_table_is_refused() {
    let (_c, _magoi, db) = setup_tables("tables_catalog_id_again");
    let cols = columns();
    let mut tx = db.begin().unwrap();
    let x = tx.create_table(&def("x", &cols)).unwrap();
    drop(tx);
    let mut tx = db.begin().unwrap();
    let y = tx.create_table(&def("y", &cols[..1])).unwrap();
    tx.commit().unwrap();
    assert_eq!(x.id(), y.id());
    let mut tx = db.begin().unwrap();
    let row = [Value::Integer(1), Value::Null, Value::Null];
    assert!(matches!(
        model_err(tx.insert(&x, &row)),
        Error::TableChanged(name) if name == "x"
    ));
    assert!(matches!(
        model_err(tx.delete(&x, 1)),
        Error::TableChanged(_)
    ));
    drop(tx);
    assert!(matches!(
        model_err(db.reserve_ids(&x, 4)),
        Error::NoTable(_)
    ));
    db.reserve_ids(&y, 4).unwrap();
    // Once a transaction has opened the id through `y`, the handle on `x` is refused
    // too, and the refusal edits nothing.
    let mut tx = db.begin().unwrap();
    let row_y = tx.insert(&y, &[Value::Integer(7)]).unwrap();
    assert!(matches!(
        model_err(tx.insert(&x, &row)),
        Error::TableChanged(name) if name == "x"
    ));
    assert!(matches!(
        model_err(tx.update(&x, row_y, &[("name", Value::text("n"))])),
        Error::TableChanged(_)
    ));
    assert!(matches!(
        model_err(tx.delete(&x, row_y)),
        Error::TableChanged(_)
    ));
    let head = tx.commit().unwrap();
    let view = db.view_at(head.index).unwrap();
    let rows: Vec<_> = view.rows(&y, 0).unwrap().map(|r| r.unwrap()).collect();
    assert_eq!(rows, [(row_y, vec![Value::Integer(7)])]);
}

#[test]
fn a_partition_of_another_type_is_refused() {
    let (_c, _magoi, db) = setup("tables_catalog_type");
    assert!(matches!(
        model_err(Db::new(&db)),
        Error::WrongType(kind) if kind == "named"
    ));
}

#[test]
fn the_catalog_and_table_ids_are_stored_as_the_plan_says() {
    let (_c, _magoi, db) = setup_tables("tables_catalog_stored");
    let cols = columns();
    let mut tx = db.begin().unwrap();
    tx.create_table(&def("b", &cols)).unwrap();
    tx.create_table(&def("a", &cols)).unwrap();
    let head = tx.commit().unwrap();
    let view = db.partition().view_at(head.index).unwrap();
    assert_eq!(
        view.get(CATALOG).unwrap(),
        [
            b'a', 0xFE, 0, 0, 0, 0, 2, 0xFF, b'b', 0xFE, 0, 0, 0, 0, 1, 0xFF
        ]
    );
    assert_eq!(view.get(TABLE_IDS).unwrap(), 2u64.to_be_bytes());
}
