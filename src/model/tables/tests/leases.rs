//! Row ids: leases at the same time, the cache and its clones, a transaction that
//! leases part way, ids a dropped transaction took, and a table created and filled in
//! one transaction.

use super::support::{Sim, model_err, setup_counting, setup_tables};
use crate::collections::Sequence;
use crate::model::tables::lease::{finish, lease, prepare};
use crate::model::tables::{Column, Db, Error, Table, TableDef, Type, Value, sequence_key};

fn create(db: &Db<Sim>, name: &str) -> Table {
    let mut tx = db.begin().unwrap();
    let table = tx
        .create_table(&TableDef {
            name,
            columns: &[Column::new("v", Type::Integer)],
            indexes: &[],
        })
        .unwrap();
    tx.commit().unwrap();
    table
}

#[test]
fn two_leases_at_once_both_go_through_and_the_second_follows_the_first() {
    let (_c, _magoi, db) = setup_tables("tables_leases_two");
    let t = create(&db, "t");
    let a = prepare(db.partition(), &t, 4).unwrap();
    let b = prepare(db.partition(), &t, 5).unwrap();
    assert_eq!(finish(a).unwrap(), (1, 4));
    // Off the head, the merge adds its 5 to what the head's sequence holds.
    assert_eq!(finish(b).unwrap(), (5, 9));
    lease(db.partition(), db.cache(), &t, 4).unwrap();
    assert_eq!(db.cache().held(t.id()), 4);
    let mut tx = db.begin().unwrap();
    assert_eq!(tx.insert(&t, &[Value::Integer(0)]).unwrap(), 10);
    tx.commit().unwrap();
    assert_eq!(
        Sequence::at(sequence_key(t.id()))
            .current(&db.partition().view().unwrap())
            .unwrap(),
        13
    );
}

#[test]
fn reserved_ids_let_a_commit_stay_on_the_head_and_clones_share_them() {
    let (_c, _magoi, db) = setup_tables("tables_leases_reserve");
    let t = create(&db, "t");
    db.reserve_ids(&t, 5).unwrap();
    db.reserve_ids(&t, 0).unwrap();
    assert_eq!(db.cache().held(t.id()), 5);
    let clone = db.clone();
    let mut tx = clone.begin().unwrap();
    let base = tx.base();
    let ids: Vec<u64> = (0..5)
        .map(|v| tx.insert(&t, &[Value::Integer(v)]).unwrap())
        .collect();
    assert_eq!(ids, [1, 2, 3, 4, 5]);
    assert_eq!(db.cache().held(t.id()), 0);
    // No lease moved the head, so the commit is accepted on it.
    let head = tx.commit().unwrap();
    assert_eq!(head.index, base.index + 1);
}

#[test]
fn a_transaction_that_leases_part_way_commits_by_the_whole_table_path() {
    let (_c, _magoi, db, paths) = setup_counting("tables_leases_part_way");
    let db = db.with_lease_size(3);
    let t = create(&db, "t");
    let mut tx = db.begin().unwrap();
    let base = tx.base();
    assert_eq!(tx.insert(&t, &[Value::Integer(1)]).unwrap(), 1);
    // The lease moved the head under the transaction, which only it touched: the
    // commit is merged after the lease.
    let head = tx.commit().unwrap();
    assert_eq!(head.index, base.index + 2);
    assert_eq!((paths.whole(), paths.passes()), (1, 0), "taken whole");
    let view = db.view_at(head.index).unwrap();
    assert_eq!(view.get(&t, 1).unwrap(), Some(vec![Value::Integer(1)]));
    assert_eq!(db.cache().held(t.id()), 2);
}

#[test]
fn ids_a_dropped_transaction_took_are_not_used_again() {
    let (_c, _magoi, db) = setup_tables("tables_leases_dropped");
    let t = create(&db, "t");
    db.reserve_ids(&t, 4).unwrap();
    let mut tx = db.begin().unwrap();
    assert_eq!(tx.insert(&t, &[Value::Integer(1)]).unwrap(), 1);
    drop(tx);
    let mut tx = db.begin().unwrap();
    assert_eq!(tx.insert(&t, &[Value::Integer(1)]).unwrap(), 2);
    tx.commit().unwrap();
}

#[test]
fn a_table_created_and_filled_in_one_transaction_leases_after_the_ids_it_used() {
    let (_c, _magoi, db) = setup_tables("tables_leases_created");
    let mut tx = db.begin().unwrap();
    let base = tx.base();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &[Column::new("v", Type::Integer)],
            indexes: &[],
        })
        .unwrap();
    for v in 1..=3 {
        assert_eq!(tx.insert(&t, &[Value::Integer(v)]).unwrap(), v as u64);
    }
    // No lease: the commit lands on the head it started from.
    let head = tx.commit().unwrap();
    assert_eq!(head.index, base.index + 1);
    assert_eq!(db.cache().held(t.id()), 0);
    db.reserve_ids(&t, 2).unwrap();
    let mut tx = db.begin().unwrap();
    assert_eq!(tx.insert(&t, &[Value::Integer(4)]).unwrap(), 4);
    tx.commit().unwrap();
}

#[test]
fn a_lease_for_a_table_not_on_the_head_is_refused() {
    let (_c, _magoi, db) = setup_tables("tables_leases_no_table");
    let t = create(&db, "t");
    let mut tx = db.begin().unwrap();
    tx.drop_table("t").unwrap();
    tx.commit().unwrap();
    assert!(matches!(
        model_err(prepare(db.partition(), &t, 4)),
        Error::NoTable(_)
    ));
    let mut tx = db.begin().unwrap();
    assert!(matches!(
        model_err(tx.insert(&t, &[Value::Null])),
        Error::NoTable(_)
    ));
}
