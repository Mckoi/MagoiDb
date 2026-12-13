//! The row calls of the handle: insert, update, delete and the reads, what each
//! refuses (and that a refusal leaves the transaction to commit), the version a row
//! carries, and the version rule after random transactions.

use std::collections::BTreeMap;
use std::io::Read;

use super::support::{Sim, model_err, setup_tables, transact, value};
use crate::model::tables::{Column, Db, Error, Table, TableDef, Type, Value};
use crate::test_support::Rng;

fn columns() -> Vec<Column> {
    vec![
        Column::new("k", Type::Integer).not_null(),
        Column::new("name", Type::Text).collate("nocase"),
        Column::new("data", Type::Blob),
        Column::new("flag", Type::Boolean),
        Column::new("score", Type::Real),
    ]
}

fn create(db: &Db<Sim>, name: &str) -> Table {
    let cols = columns();
    let mut tx = db.begin().unwrap();
    let table = tx
        .create_table(&TableDef {
            name,
            columns: &cols,
            indexes: &[],
        })
        .unwrap();
    tx.commit().unwrap();
    table
}

/// The version a row is stored with, as `s` sees it.
fn version(s: &impl crate::engine::Snapshot, table: &Table, row: u64) -> u32 {
    table.shape().get(s, row).unwrap().unwrap().version
}

fn row(k: i64, name: &str) -> Vec<Value> {
    vec![
        Value::Integer(k),
        Value::text(name),
        Value::Null,
        Value::Boolean(k % 2 == 0),
        Value::Real(k as f64 / 2.0),
    ]
}

#[test]
fn rows_are_inserted_updated_deleted_and_read() {
    let (_c, _magoi, db) = setup_tables("tables_rows_calls");
    let cols = columns();
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &cols,
            indexes: &[],
        })
        .unwrap();
    // A table created in this transaction takes ids from its own sequence.
    let ids: Vec<u64> = (1..=3)
        .map(|k| tx.insert(&t, &row(k, "x")).unwrap())
        .collect();
    assert_eq!(ids, [1, 2, 3]);
    let photo = vec![0xFF; 1000];
    tx.update(
        &t,
        2,
        &[
            ("name", Value::text("two")),
            ("data", Value::blob(photo.clone())),
        ],
    )
    .unwrap();
    // A column named twice takes the last value.
    tx.update(
        &t,
        1,
        &[("name", Value::text("p")), ("name", Value::text("x"))],
    )
    .unwrap();
    assert!(tx.delete(&t, 3).unwrap());
    assert!(!tx.delete(&t, 3).unwrap());
    assert_eq!(tx.get(&t, 3).unwrap(), None);
    let mut two = row(2, "two");
    two[2] = Value::blob(photo.clone());
    assert_eq!(tx.get(&t, 2).unwrap(), Some(two.clone()));
    let all: Vec<(u64, Vec<Value>)> = tx.rows(&t, 0).unwrap().map(Result::unwrap).collect();
    assert_eq!(all, [(1, row(1, "x")), (2, two.clone())]);
    let from: Vec<u64> = tx.rows(&t, 2).unwrap().map(|r| r.unwrap().0).collect();
    assert_eq!(from, [2]);
    let head = tx.commit().unwrap();

    let view = db.view_at(head.index).unwrap();
    assert_eq!(view.get(&t, 2).unwrap(), Some(two));
    let mut bytes = Vec::new();
    view.large(&t, 2, "data")
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    assert_eq!(bytes, photo);
    assert_eq!(view.large(&t, 1, "data").unwrap().len(), 0);
    assert!(matches!(
        model_err(view.large(&t, 1, "nope")),
        Error::NoColumn(_)
    ));
    assert_eq!(view.rows(&t, 0).unwrap().count(), 2);
}

#[test]
fn what_the_row_calls_refuse_changes_nothing() {
    let (_c, _magoi, db) = setup_tables("tables_rows_refusals");
    let t = create(&db, "t");
    db.reserve_ids(&t, 8).unwrap();
    let mut tx = db.begin().unwrap();
    let id = tx.insert(&t, &row(1, "a")).unwrap();
    let mut no_k = row(1, "a");
    no_k[0] = Value::Null;
    assert!(matches!(model_err(tx.insert(&t, &no_k)), Error::NotNull(name) if name == "k"));
    let mut wrong = row(1, "a");
    wrong[3] = Value::Integer(1);
    assert!(matches!(
        model_err(tx.insert(&t, &wrong)),
        Error::WrongValue {
            column: 4,
            expected: Type::Boolean
        }
    ));
    assert!(matches!(
        model_err(tx.insert(&t, &row(1, "a")[..2])),
        Error::ColumnCount {
            given: 2,
            expected: 5
        }
    ));
    assert!(matches!(
        model_err(tx.update(&t, 99, &[])),
        Error::NoRow(99)
    ));
    assert!(matches!(
        model_err(tx.update(&t, id, &[("nope", Value::Null)])),
        Error::NoColumn(name) if name == "nope"
    ));
    assert!(matches!(
        model_err(tx.update(&t, id, &[("k", Value::Null)])),
        Error::NotNull(_)
    ));
    assert!(matches!(
        model_err(tx.update(&t, id, &[("k", Value::text("x"))])),
        Error::WrongValue { column: 1, .. }
    ));
    assert_eq!(tx.get(&t, id).unwrap(), Some(row(1, "a")));
    // Each refusal edited nothing, so the transaction commits as if they had not been
    // made.
    let head = tx.commit().unwrap();
    let view = db.view_at(head.index).unwrap();
    assert_eq!(view.rows(&t, 0).unwrap().count(), 1);
}

#[test]
fn a_row_too_long_is_refused_and_the_transaction_still_commits() {
    let (_c, _magoi, db) = setup_tables("tables_rows_too_long");
    let cols: Vec<Column> = (0..110)
        .map(|i| Column::new(format!("c{i}"), Type::Integer))
        .collect();
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "wide",
            columns: &cols,
            indexes: &[],
        })
        .unwrap();
    let big = vec![Value::Integer(i64::MIN); 110];
    assert!(matches!(
        model_err(tx.insert(&t, &big)),
        Error::RowTooLong { .. }
    ));
    let small = vec![Value::Integer(1); 110];
    let id = tx.insert(&t, &small).unwrap();
    // The refused insert edited nothing, the table's sequence included.
    assert_eq!(id, 1);
    tx.commit().unwrap();
}

/// A table is refused unless its smallest row fits, so the widest table of NOT NULL
/// columns that is accepted takes a row.
#[test]
fn the_widest_table_of_not_null_columns_takes_a_row() {
    let (_c, _magoi, db) = setup_tables("tables_rows_widest");
    let cols: Vec<Column> = (0..895)
        .map(|i| Column::new(format!("c{i}"), Type::Boolean).not_null())
        .collect();
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "flags",
            columns: &cols,
            indexes: &[],
        })
        .unwrap();
    for value in [false, true] {
        let row = vec![Value::Boolean(value); 895];
        let id = tx.insert(&t, &row).unwrap();
        assert_eq!(tx.get(&t, id).unwrap(), Some(row));
    }
    tx.commit().unwrap();
}

#[test]
fn a_rows_version_goes_up_once_for_each_transaction_that_writes_it() {
    let (_c, _magoi, db) = setup_tables("tables_rows_versions");
    let t = create(&db, "t");
    db.reserve_ids(&t, 8).unwrap();
    let mut tx = db.begin().unwrap();
    let id = tx.insert(&t, &row(1, "a")).unwrap();
    tx.update(&t, id, &[("name", Value::text("b"))]).unwrap();
    assert_eq!(version(&tx, &t, id), 1, "inserted in this transaction");
    tx.commit().unwrap();

    let mut tx = db.begin().unwrap();
    tx.update(&t, id, &[("name", Value::text("c"))]).unwrap();
    tx.update(&t, id, &[("flag", Value::Null)]).unwrap();
    assert_eq!(version(&tx, &t, id), 2, "once, however many changes");
    tx.commit().unwrap();

    // Changed and changed back: the content is as it was, the version is not.
    let before = db.view().unwrap().get(&t, id).unwrap();
    let mut tx = db.begin().unwrap();
    tx.update(&t, id, &[("name", Value::text("z"))]).unwrap();
    tx.update(&t, id, &[("name", Value::text("c"))]).unwrap();
    let head = tx.commit().unwrap();
    let view = db.view_at(head.index).unwrap();
    assert_eq!(view.get(&t, id).unwrap(), before);
    assert_eq!(version(&view, &t, id), 3);

    // A large value changed alone: the row's entry is written again, a version up.
    let mut tx = db.begin().unwrap();
    tx.update(&t, id, &[("data", Value::blob(vec![1; 600]))])
        .unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    tx.update(&t, id, &[("data", Value::blob(vec![2; 600]))])
        .unwrap();
    let head = tx.commit().unwrap();
    assert_eq!(version(&db.view_at(head.index).unwrap(), &t, id), 5);

    // Two batches that write the row, in one transaction: one version up.
    let mut tx = db.begin().unwrap();
    for name in ["d", "e"] {
        tx.update_rows(&t, &["name"], &[(id, vec![Value::text(name)])])
            .unwrap();
    }
    let head = tx.commit().unwrap();
    assert_eq!(version(&db.view_at(head.index).unwrap(), &t, id), 6);

    // A transaction that only reads writes nothing.
    let tx = db.begin().unwrap();
    let base = tx.base();
    assert_eq!(tx.get(&t, id).unwrap().unwrap()[0], Value::Integer(1));
    assert_eq!(tx.commit().unwrap(), base);
}

/// The model of one table: each row's values.
type Model = BTreeMap<u64, Vec<Value>>;

/// A random row of the test's columns.
fn random_row(rng: &mut Rng) -> Vec<Value> {
    columns()
        .iter()
        .map(|c| value(rng, c.ty(), c.is_nullable()))
        .collect()
}

/// Random transactions on two tables through the tests' commit loop, by the single
/// calls and in batches (one call in three), with leases of
/// eight ids, so that many transactions lease part way: each such commit is off the
/// head its lease made, and is merged by the whole-table path, never run again. After
/// each commit the head is checked against the model, and against the head before it:
/// a row whose content differs has a higher version, and no row's version goes down.
/// Every commit also passed the handle's coverage check.
#[test]
fn random_transactions_keep_the_version_rule() {
    let (_c, _magoi, db) = setup_tables("tables_rows_model");
    let db = db.with_lease_size(8);
    let tables = [create(&db, "a"), create(&db, "b")];
    let mut models = [Model::new(), Model::new()];
    let mut rng = Rng::new(31);
    let mut last = db.view().unwrap().head();
    let (mut reruns, mut merged, mut batches) = (0, 0, 0);
    for _ in 0..24 {
        let seed = rng.next();
        let mut runs = 0;
        let (changed, head) = transact(&db, |tx| {
            runs += 1;
            let mut rng = Rng::new(seed);
            let mut models = models.clone();
            for _ in 0..6 {
                let which = rng.below(2) as usize;
                let (t, model) = (&tables[which], &mut models[which]);
                let existing: Vec<u64> = model.keys().copied().collect();
                let pick = (!existing.is_empty())
                    .then(|| existing[rng.below(existing.len() as u64) as usize]);
                if rng.one_in(3) {
                    batch(tx, t, model, &existing, &mut rng)?;
                    batches += 1;
                    continue;
                }
                match (rng.below(4), pick) {
                    (0, _) | (_, None) => {
                        let values = random_row(&mut rng);
                        let id = tx.insert(t, &values)?;
                        assert!(model.insert(id, values).is_none(), "an id used twice");
                    }
                    (1, Some(id)) => {
                        assert!(tx.delete(t, id)?);
                        model.remove(&id);
                    }
                    (_, Some(id)) => {
                        // Some of the columns, now and then only the large one.
                        let values = random_row(&mut rng);
                        let only_data = rng.one_in(4);
                        let names = ["k", "name", "data", "flag", "score"];
                        let mut changes = Vec::new();
                        for (i, name) in names.iter().enumerate() {
                            if (only_data && i == 2) || (!only_data && rng.one_in(2)) {
                                changes.push((*name, values[i].clone()));
                                model.get_mut(&id).unwrap()[i] = values[i].clone();
                            }
                        }
                        tx.update(t, id, &changes)?;
                    }
                }
                for (t, model) in tables.iter().zip(&models) {
                    let rows: Model = tx.rows(t, 0)?.map(Result::unwrap).collect();
                    assert_eq!(&rows, model);
                }
            }
            Ok((models, tx.base()))
        })
        .unwrap();
        reruns += runs - 1;
        let (changed, base) = changed;
        if head.index > base.index + 1 {
            merged += 1;
        }
        models = changed;
        let before = db.view_at(last.index).unwrap();
        let after = db.view_at(head.index).unwrap();
        for (t, model) in tables.iter().zip(&models) {
            let rows: Model = after.rows(t, 0).unwrap().map(Result::unwrap).collect();
            assert_eq!(&rows, model);
            for (&id, values) in model {
                let Some(old) = before.get(t, id).unwrap() else {
                    continue;
                };
                let (v0, v1) = (version(&before, t, id), version(&after, t, id));
                assert!(v1 >= v0, "a version went down");
                if &old != values {
                    assert!(v1 > v0, "row {id} changed with its version {v0}");
                }
            }
        }
        last = head;
    }
    assert_eq!(reruns, 0, "a transaction was run again");
    assert!(merged > 3, "few transactions leased part way: {merged}");
    assert!(batches > 10, "few batch calls: {batches}");
}

/// One random batch call on `t`: `insert_rows` of up to three rows, `update_rows` of up
/// to three rows on some of the columns, or `delete_rows` of up to two, applied to the
/// model too. The table has no unique index, so none is refused.
fn batch(
    tx: &mut crate::model::tables::Tx<Sim>,
    t: &Table,
    model: &mut Model,
    existing: &[u64],
    rng: &mut Rng,
) -> Result<(), crate::engine::Error> {
    let mut picked = existing.to_vec();
    for i in (1..picked.len()).rev() {
        picked.swap(i, rng.below(i as u64 + 1) as usize);
    }
    match rng.below(3) {
        0 => {
            let rows: Vec<Vec<Value>> = (0..1 + rng.below(3)).map(|_| random_row(rng)).collect();
            let ids = tx.insert_rows(t, &rows)?;
            for (id, values) in ids.into_iter().zip(rows) {
                assert!(model.insert(id, values).is_none(), "an id used twice");
            }
        }
        1 => {
            picked.truncate(1 + rng.below(3) as usize);
            let names = ["k", "name", "data", "flag", "score"];
            let columns: Vec<usize> = (0..names.len()).filter(|_| rng.one_in(2)).collect();
            let rows: Vec<(u64, Vec<Value>)> = picked
                .iter()
                .map(|&id| {
                    let values = random_row(rng);
                    (id, columns.iter().map(|&c| values[c].clone()).collect())
                })
                .collect();
            let names: Vec<&str> = columns.iter().map(|&c| names[c]).collect();
            tx.update_rows(t, &names, &rows)?;
            for (id, values) in &rows {
                for (&c, v) in columns.iter().zip(values) {
                    model.get_mut(id).unwrap()[c] = v.clone();
                }
            }
        }
        _ => {
            picked.truncate(1 + rng.below(2) as usize);
            tx.delete_rows(t, &picked)?;
            for id in &picked {
                model.remove(id);
            }
        }
    }
    Ok(())
}

/// An update refused for its length, of a row whose indexed column it also changes,
/// changes nothing: the row stays in its index, and the transaction commits.
#[test]
fn an_update_refused_for_its_length_leaves_the_indexes_alone() {
    let (_c, _magoi, db) = setup_tables("tables_rows_update_too_long");
    let mut cols = vec![Column::new("k", Type::Integer).not_null()];
    cols.extend((0..110).map(|i| Column::new(format!("c{i}"), Type::Integer)));
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "wide",
            columns: &cols,
            indexes: &[crate::model::tables::Index::new("k", &["k"]).unique()],
        })
        .unwrap();
    let small = |k| {
        let mut v = vec![Value::Integer(k)];
        v.extend((0..110).map(|_| Value::Integer(1)));
        v
    };
    let a = tx.insert(&t, &small(1)).unwrap();
    let b = tx.insert(&t, &small(2)).unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    tx.update(&t, b, &[("c0", Value::Integer(5))]).unwrap();
    let mut changes: Vec<(String, Value)> = vec![("k".into(), Value::Integer(9))];
    changes.extend((0..110).map(|i| (format!("c{i}"), Value::Integer(i64::MIN))));
    let changes: Vec<(&str, Value)> = changes
        .iter()
        .map(|(n, v)| (n.as_str(), v.clone()))
        .collect();
    assert!(matches!(
        model_err(tx.update(&t, a, &changes)),
        Error::RowTooLong { .. }
    ));
    assert_eq!(tx.get(&t, a).unwrap(), Some(small(1)));
    let head = tx.commit().unwrap();
    let view = db.view_at(head.index).unwrap();
    assert_eq!(view.index_len(&t, "k").unwrap(), 2);
    let ids: Vec<u64> = view
        .index_from(&t, "k", &[])
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(ids, [a, b]);
    // And the row can still be deleted.
    let mut tx = db.begin().unwrap();
    assert!(tx.delete(&t, a).unwrap());
    tx.commit().unwrap();
}
