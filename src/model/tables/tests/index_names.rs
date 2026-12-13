//! The record of index names (`docs/sql-layer-plan.md`, section 7): an index's name is
//! unique in the partition. The record after each call that writes it, on the head
//! and merged off it; `IndexExists` from each call that makes an index, before any
//! edit; a name free again after its drop; the two reads on a transaction and a view;
//! the log's coverage of the record; a record that names a table without the index;
//! and two builds of one name on two tables from one head.

use super::support::{Sim, conflict, model_err, serialization, setup_tables, transact};
use crate::model::tables::catalog::INDEXES;
use crate::model::tables::handle::{Covered, LogEntry};
use crate::model::tables::{
    Column, Db, Error, INDEX_NAMES, Index, Table, TableDef, Tx, Type, Value,
};

fn columns() -> Vec<Column> {
    vec![
        Column::new("k", Type::Integer).not_null(),
        Column::new("name", Type::Text),
    ]
}

fn row(k: i64) -> Vec<Value> {
    vec![Value::Integer(k), Value::text(format!("n{k}"))]
}

/// Creates the table `name` with `indexes` in `tx`.
fn create(tx: &mut Tx<Sim>, name: &str, indexes: &[Index]) -> Result<Table, crate::engine::Error> {
    tx.create_table(&TableDef {
        name,
        columns: &columns(),
        indexes,
    })
}

/// Every index's name and the name of the table `index_table` gives for it, read from
/// the transaction, which must agree with each table's own indexes.
fn names_in(tx: &Tx<Sim>) -> Vec<(String, String)> {
    let names = tx.index_names().unwrap();
    let mut from_tables: Vec<String> = Vec::new();
    for table in tx.tables().unwrap() {
        let t = tx.table(&table).unwrap().unwrap();
        from_tables.extend(t.indexes().map(|i| i.name().to_string()));
    }
    from_tables.sort();
    assert_eq!(names, from_tables, "the record and the schemas agree");
    names
        .into_iter()
        .map(|name| {
            let table = tx.index_table(&name).unwrap().unwrap();
            assert_eq!(Some(&table), tx.table(table.name()).unwrap().as_ref());
            (name, table.name().to_string())
        })
        .collect()
}

/// [`names_in`] of a view at the head.
fn names_at_head(db: &Db<Sim>) -> Vec<(String, String)> {
    let view = db.view().unwrap();
    view.index_names()
        .unwrap()
        .into_iter()
        .map(|name| {
            let table = view.index_table(&name).unwrap().unwrap();
            assert_eq!(Some(&table), view.table(table.name()).unwrap().as_ref());
            (name, table.name().to_string())
        })
        .collect()
}

fn pairs(names: &[(&str, &str)]) -> Vec<(String, String)> {
    names
        .iter()
        .map(|(i, t)| (i.to_string(), t.to_string()))
        .collect()
}

#[test]
fn the_record_follows_each_call_that_writes_it() {
    let (_c, _magoi, db) = setup_tables("tables_index_names_calls");
    let mut tx = db.begin().unwrap();
    assert!(tx.index_names().unwrap().is_empty());
    create(
        &mut tx,
        "t",
        &[Index::new("t_k", &["k"]), Index::new("t_name", &["name"])],
    )
    .unwrap();
    let want = pairs(&[("t_k", "t"), ("t_name", "t")]);
    assert_eq!(names_in(&tx), want);
    assert!(names_at_head(&db).is_empty(), "not before the commit");
    tx.commit().unwrap();
    assert_eq!(names_at_head(&db), want);

    let mut tx = db.begin().unwrap();
    tx.load_table(
        &TableDef {
            name: "u",
            columns: &columns(),
            indexes: &[Index::new("a_u", &["k"]).unique()],
        },
        (1..=3).map(row),
    )
    .unwrap();
    let want = pairs(&[("a_u", "u"), ("t_k", "t"), ("t_name", "t")]);
    assert_eq!(names_in(&tx), want);
    tx.commit().unwrap();
    assert_eq!(names_at_head(&db), want);

    let mut tx = db.begin().unwrap();
    let t = tx.table("t").unwrap().unwrap();
    let t = tx
        .create_index(&t, &Index::new("j", &["name", "k"]))
        .unwrap();
    assert_eq!(tx.index_table("j").unwrap(), Some(t.clone()));
    let want = pairs(&[("a_u", "u"), ("j", "t"), ("t_k", "t"), ("t_name", "t")]);
    assert_eq!(names_in(&tx), want);
    tx.commit().unwrap();
    assert_eq!(names_at_head(&db), want);

    let mut tx = db.begin().unwrap();
    tx.drop_index(&t, "t_name").unwrap();
    let want = pairs(&[("a_u", "u"), ("j", "t"), ("t_k", "t")]);
    assert_eq!(names_in(&tx), want);
    assert_eq!(tx.index_table("t_name").unwrap(), None);
    tx.commit().unwrap();
    assert_eq!(names_at_head(&db), want);

    let mut tx = db.begin().unwrap();
    tx.drop_table("t").unwrap();
    let want = pairs(&[("a_u", "u")]);
    assert_eq!(names_in(&tx), want);
    assert_eq!(tx.index_table("j").unwrap(), None);
    tx.commit().unwrap();
    assert_eq!(names_at_head(&db), want);
}

/// Each call that writes the record, off the head: a row commit on another table lands
/// first, and the merge takes the record.
#[test]
fn the_record_merges_off_the_head() {
    let (_c, _magoi, db) = setup_tables("tables_index_names_merge");
    let mut tx = db.begin().unwrap();
    let r = create(&mut tx, "r", &[]).unwrap();
    create(&mut tx, "t", &[Index::new("a", &["k"])]).unwrap();
    tx.commit().unwrap();
    db.reserve_ids(&r, 16).unwrap();
    let mut k = 0;
    let mut off_the_head = |change: &dyn Fn(&mut Tx<Sim>)| {
        let mut b = db.begin().unwrap();
        let mut a = db.begin().unwrap();
        k += 1;
        a.insert(&r, &row(k)).unwrap();
        let ha = a.commit().unwrap();
        change(&mut b);
        let hb = b.commit().unwrap();
        assert_eq!(hb.index, ha.index + 1, "merged");
        names_at_head(&db)
    };
    let fetch = |tx: &Tx<Sim>| tx.table("t").unwrap().unwrap();
    assert_eq!(
        off_the_head(&|tx| {
            create(tx, "x", &[Index::new("x_a", &["k"])]).unwrap();
        }),
        pairs(&[("a", "t"), ("x_a", "x")])
    );
    assert_eq!(
        off_the_head(&|tx| {
            tx.load_table(
                &TableDef {
                    name: "y",
                    columns: &columns(),
                    indexes: &[Index::new("y_a", &["name"])],
                },
                (1..=2).map(row),
            )
            .unwrap();
        }),
        pairs(&[("a", "t"), ("x_a", "x"), ("y_a", "y")])
    );
    assert_eq!(
        off_the_head(&|tx| {
            tx.create_index(&fetch(tx), &Index::new("b", &["name"]))
                .unwrap();
        }),
        pairs(&[("a", "t"), ("b", "t"), ("x_a", "x"), ("y_a", "y")])
    );
    assert_eq!(
        off_the_head(&|tx| {
            tx.drop_index(&fetch(tx), "a").unwrap();
        }),
        pairs(&[("b", "t"), ("x_a", "x"), ("y_a", "y")])
    );
    assert_eq!(
        off_the_head(&|tx| tx.drop_table("x").unwrap()),
        pairs(&[("b", "t"), ("y_a", "y")])
    );
}

#[test]
fn a_name_any_index_has_is_refused_before_any_edit() {
    let (_c, _magoi, db) = setup_tables("tables_index_names_refused");
    let mut tx = db.begin().unwrap();
    let t = create(&mut tx, "t", &[Index::new("i", &["k"])]).unwrap();
    let u = create(&mut tx, "u", &[]).unwrap();
    tx.commit().unwrap();

    let mut tx = db.begin().unwrap();
    let base = tx.base();
    let exists = |err: Error| assert!(matches!(&err, Error::IndexExists(n) if n == "i"), "{err:?}");
    exists(model_err(create(
        &mut tx,
        "v",
        &[Index::new("v_k", &["k"]), Index::new("i", &["name"])],
    )));
    // Refused before a row is read.
    exists(model_err(tx.load_table(
        &TableDef {
            name: "v",
            columns: &columns(),
            indexes: &[Index::new("i", &["k"])],
        },
        std::iter::from_fn(|| -> Option<Vec<Value>> { panic!("a row read") }),
    )));
    exists(model_err(tx.create_index(&u, &Index::new("i", &["k"]))));
    exists(model_err(tx.create_index(&t, &Index::new("i", &["name"]))));
    // Two of one name in one definition are a bad definition, as before.
    assert!(matches!(
        model_err(create(
            &mut tx,
            "v",
            &[Index::new("w", &["k"]), Index::new("w", &["name"])],
        )),
        Error::BadDefinition(_)
    ));
    // Nothing changed, and nothing marked the transaction.
    assert_eq!(tx.tables().unwrap(), ["t", "u"]);
    assert_eq!(tx.commit().unwrap(), base);

    // Names are matched byte for byte.
    let mut tx = db.begin().unwrap();
    tx.create_index(&u, &Index::new("I", &["k"])).unwrap();
    tx.commit().unwrap();
    assert_eq!(names_at_head(&db), pairs(&[("I", "u"), ("i", "t")]));
}

#[test]
fn a_name_is_free_again_after_its_drop() {
    let (_c, _magoi, db) = setup_tables("tables_index_names_free");
    let mut tx = db.begin().unwrap();
    let t = create(&mut tx, "t", &[Index::new("i", &["k"])]).unwrap();
    create(&mut tx, "u", &[Index::new("j", &["k"])]).unwrap();
    tx.commit().unwrap();

    // In one transaction: after drop_index, and after drop_table.
    let mut tx = db.begin().unwrap();
    tx.drop_index(&t, "i").unwrap();
    let u = tx.table("u").unwrap().unwrap();
    tx.create_index(&u, &Index::new("i", &["name"])).unwrap();
    tx.drop_table("u").unwrap();
    create(
        &mut tx,
        "v",
        &[Index::new("i", &["k"]), Index::new("j", &["name"])],
    )
    .unwrap();
    assert_eq!(names_in(&tx), pairs(&[("i", "v"), ("j", "v")]));
    tx.commit().unwrap();
    assert_eq!(names_at_head(&db), pairs(&[("i", "v"), ("j", "v")]));

    // After a commit.
    let mut tx = db.begin().unwrap();
    tx.drop_table("v").unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let t = tx.table("t").unwrap().unwrap();
    let t = tx.create_index(&t, &Index::new("i", &["k"])).unwrap();
    tx.create_index(&t, &Index::new("j", &["name"])).unwrap();
    tx.commit().unwrap();
    assert_eq!(names_at_head(&db), pairs(&[("i", "t"), ("j", "t")]));
}

#[test]
fn the_reads_on_a_transaction_and_a_view() {
    let (_c, _magoi, db) = setup_tables("tables_index_names_reads");
    let mut tx = db.begin().unwrap();
    let t = create(&mut tx, "t", &[Index::primary("pk", &["k"])]).unwrap();
    let head = tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let t2 = tx
        .create_index(&t, &Index::new("by_name", &["name"]))
        .unwrap();
    let view = db.view_at(head.index).unwrap();
    // The transaction sees its own index, and the table as it now is.
    assert_eq!(tx.index_table("by_name").unwrap(), Some(t2.clone()));
    assert_eq!(tx.index_table("pk").unwrap(), Some(t2));
    assert_eq!(tx.index_names().unwrap(), ["by_name", "pk"]);
    // The view sees the committed entry.
    assert_eq!(view.index_table("by_name").unwrap(), None);
    assert_eq!(view.index_table("pk").unwrap(), Some(t));
    assert_eq!(view.index_names().unwrap(), ["pk"]);
    assert_eq!(view.index_table("nope").unwrap(), None);
    assert_eq!(tx.index_table("nope").unwrap(), None);
}

/// The log covers the record under `Create`, `Drop` and `Alter`, and under no entry
/// that is not a change of schema; and a commit that writes it under each goes through.
#[test]
fn the_record_is_covered_by_each_change_of_schema() {
    let covers = |entry: LogEntry| Covered::of(&[entry]).contains(INDEX_NAMES);
    let name = String::from("t");
    assert!(covers(LogEntry::Create {
        table: 1,
        name: name.clone()
    }));
    assert!(covers(LogEntry::Drop { table: 1, name }));
    assert!(covers(LogEntry::Alter { table: 1 }));
    assert!(!covers(LogEntry::Lease { table: 1, n: 1 }));
    assert!(!covers(LogEntry::Table { table: 1 }));
    assert!(!covers(LogEntry::Row {
        table: 1,
        row: 1,
        seen: None
    }));
    assert!(!covers(LogEntry::Large {
        table: 1,
        column: 1,
        row: 1
    }));

    let (_c, _magoi, db) = setup_tables("tables_index_names_covered");
    let mut tx = db.begin().unwrap();
    let t = create(&mut tx, "t", &[Index::new("i", &["k"])]).unwrap();
    create(&mut tx, "u", &[Index::new("j", &["k"])]).unwrap();
    tx.commit().unwrap();
    // Alter alone.
    let mut tx = db.begin().unwrap();
    tx.create_index(&t, &Index::new("i2", &["name"])).unwrap();
    assert!(
        tx.entries()
            .iter()
            .all(|e| matches!(e, LogEntry::Alter { .. }))
    );
    tx.commit().unwrap();
    // Drop alone.
    let mut tx = db.begin().unwrap();
    tx.drop_table("u").unwrap();
    assert!(
        tx.entries()
            .iter()
            .all(|e| matches!(e, LogEntry::Drop { .. }))
    );
    tx.commit().unwrap();
    // Create alone.
    let mut tx = db.begin().unwrap();
    create(&mut tx, "v", &[Index::new("j", &["k"])]).unwrap();
    assert!(
        tx.entries()
            .iter()
            .all(|e| matches!(e, LogEntry::Create { .. }))
    );
    tx.commit().unwrap();
    assert_eq!(
        names_at_head(&db),
        pairs(&[("i", "t"), ("i2", "t"), ("j", "v")])
    );
}

#[test]
fn a_name_whose_table_lacks_the_index_is_malformed() {
    let (_c, _magoi, db) = setup_tables("tables_index_names_malformed");
    let mut tx = db.begin().unwrap();
    let t = create(&mut tx, "t", &[Index::new("i", &["k"])]).unwrap();
    INDEXES.add(tx.raw(), "ghost", t.id()).unwrap();
    INDEXES.add(tx.raw(), "lost", 99).unwrap();
    for name in ["ghost", "lost"] {
        assert!(matches!(
            model_err(tx.index_table(name)),
            Error::Malformed { key, .. } if key == INDEX_NAMES
        ));
    }
    // The names alone read from the record.
    assert_eq!(tx.index_names().unwrap(), ["ghost", "i", "lost"]);
    assert_eq!(tx.index_table("i").unwrap(), Some(t));
}

/// Two transactions from one head build an index of one name on two tables: each
/// checked the name against its base, and the second commit is a serialization failure
/// of the catalog, which run again is `IndexExists`.
#[test]
fn two_builds_of_one_name_on_two_tables_conflict() {
    let (_c, _magoi, db) = setup_tables("tables_index_names_two_builds");
    let mut tx = db.begin().unwrap();
    let t = create(&mut tx, "t", &[]).unwrap();
    let u = create(&mut tx, "u", &[]).unwrap();
    tx.commit().unwrap();
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.create_index(&t, &Index::new("n", &["k"])).unwrap();
    b.create_index(&u, &Index::new("n", &["k"])).unwrap();
    a.commit().unwrap();
    assert_eq!(conflict(b.commit()), serialization(0, 0));
    let again = transact(&db, |tx| {
        let u = tx.table("u").unwrap().unwrap();
        tx.create_index(&u, &Index::new("n", &["k"]))
    });
    assert!(matches!(model_err(again), Error::IndexExists(n) if n == "n"));
    assert_eq!(names_at_head(&db), pairs(&[("n", "t")]));
}
