//! Changes of schema on the client (`docs/schema-change-plan.md`, build step 4): what
//! each of the four calls refuses, with nothing changed; a handle made before a call,
//! refused after it at every write and read; several calls in one transaction; the
//! calls on a table the transaction created; rows across random changes against a
//! model; fill values; an index built as declaring it builds, byte for byte; and the
//! rule on builds and rows.

use std::collections::BTreeMap;
use std::ops::Bound;

use super::support::{Sim, model_err, setup_tables, text, value};
use crate::model::tables::handle::LogEntry;
use crate::model::tables::store::{Layout, Shape};
use crate::model::tables::{
    Column, Db, Error, Index, LOG, SCHEMA_CHANGES, Table, TableDef, Type, Value, index_key,
    large_key,
};
use crate::model::{Entry, MAX_LOG_ENTRY};
use crate::test_support::Rng;

fn columns() -> Vec<Column> {
    vec![
        Column::new("k", Type::Integer).not_null(),
        Column::new("name", Type::Text),
        Column::new("data", Type::Blob),
    ]
}

/// Table `t` of [`columns`], with an index on `k`, and ids reserved.
fn create(db: &Db<Sim>) -> Table {
    let cols = columns();
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &cols,
            indexes: &[Index::new("by_k", &["k"])],
        })
        .unwrap();
    tx.commit().unwrap();
    db.reserve_ids(&t, 64).unwrap();
    t
}

fn row(k: i64) -> Vec<Value> {
    vec![Value::Integer(k), Value::text(format!("n{k}")), Value::Null]
}

/// The entries of the log of the head.
fn head_log(db: &Db<Sim>) -> Vec<LogEntry> {
    let bytes = db.partition().view().unwrap().get(LOG).unwrap();
    let mut entries = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        assert!(len <= MAX_LOG_ENTRY);
        entries.push(LogEntry::decode(&bytes[at + 4..at + 4 + len]).unwrap());
        at += 4 + len;
    }
    entries
}

fn ids(rows: Result<crate::model::tables::IndexRows<'_>, crate::engine::Error>) -> Vec<u64> {
    rows.unwrap().map(Result::unwrap).collect()
}

#[test]
fn what_each_call_refuses_changes_nothing() {
    let (_c, _magoi, db) = setup_tables("tables_alter_refused");
    let t = create(&db);
    let mut tx = db.begin().unwrap();
    let base = tx.base();
    let int = Column::new("x", Type::Integer);
    let refused = [
        // add_column
        model_err(tx.add_column(&t, &Column::new("name", Type::Text), &Value::Null)),
        model_err(tx.add_column(&t, &int, &Value::text("1"))),
        model_err(tx.add_column(&t, &int.clone().not_null(), &Value::Null)),
        model_err(tx.add_column(
            &t,
            &Column::new("s", Type::Text),
            &Value::text("s".repeat(256)),
        )),
        model_err(tx.add_column(
            &t,
            &Column::new("b", Type::Blob),
            &Value::blob(vec![0; 256]),
        )),
        model_err(tx.add_column(&t, &int.clone().collate("binary"), &Value::Null)),
        model_err(tx.add_column(
            &t,
            &Column::new("s", Type::Text).collate("klingon"),
            &Value::Null,
        )),
        model_err(tx.add_column(&t, &Column::new("", Type::Text), &Value::Null)),
        // drop_column
        model_err(tx.drop_column(&t, "missing")),
        model_err(tx.drop_column(&t, "k")),
        // create_index
        model_err(tx.create_index(&t, &Index::new("ix", &["missing"]))),
        model_err(tx.create_index(&t, &Index::new("by_k", &["name"]))),
        model_err(tx.create_index(&t, &Index::primary("pk", &["name"]))),
        // drop_index
        model_err(tx.drop_index(&t, "missing")),
    ];
    let expected = [
        "DuplicateColumn",
        "WrongValue",
        "NotNull",
        "BadDefinition",
        "BadDefinition",
        "BadDefinition",
        "NoCollation",
        "BadDefinition",
        "NoColumn",
        "ColumnInUse",
        "NoColumn",
        "IndexExists",
        "BadDefinition",
        "NoIndex",
    ];
    for (err, name) in refused.iter().zip(expected) {
        assert!(
            format!("{err:?}").starts_with(name),
            "{err:?} is not {name}"
        );
    }
    assert!(matches!(
        &refused[9],
        Error::ColumnInUse { column, index } if column == "k" && index == "by_k"
    ));
    assert!(matches!(
        &refused[1],
        Error::WrongValue {
            column: 4,
            expected: Type::Integer
        }
    ));
    // Nothing was written, and the handle is still the table's.
    assert!(!tx.raw().has_pending());
    tx.insert(&t, &row(1)).unwrap();
    drop(tx);
    let mut tx = db.begin().unwrap();
    assert_eq!(tx.base(), base);
    // The last live column cannot go.
    let one = tx
        .create_table(&TableDef {
            name: "one",
            columns: &[
                Column::new("a", Type::Integer),
                Column::new("b", Type::Integer),
            ],
            indexes: &[],
        })
        .unwrap();
    let one = tx.drop_column(&one, "a").unwrap();
    assert!(matches!(
        model_err(tx.drop_column(&one, "b")),
        Error::BadDefinition(_)
    ));
    // A unique index the rows would break.
    let mut tx = db.begin().unwrap();
    tx.insert(&t, &row(1)).unwrap();
    tx.insert(&t, &row(1)).unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let base = tx.base();
    assert!(matches!(
        model_err(tx.create_index(&t, &Index::new("u", &["k"]).unique())),
        Error::Duplicate { index, .. } if index == "u"
    ));
    assert_eq!(tx.commit().unwrap(), base);
}

/// After a call, the handle given is refused at every write and every read, in the
/// transaction and in views of later entries, and the new handle works.
#[test]
fn a_handle_made_before_a_call_is_refused_after_it() {
    let (_c, _magoi, db) = setup_tables("tables_alter_stale_handle");
    let t = create(&db);
    let mut tx = db.begin().unwrap();
    let r = tx.insert(&t, &row(1)).unwrap();
    tx.commit().unwrap();

    let mut tx = db.begin().unwrap();
    let t2 = tx
        .add_column(&t, &Column::new("extra", Type::Integer), &Value::Integer(5))
        .unwrap();
    let stale = |err: Error| assert!(matches!(err, Error::TableChanged(name) if name == "t"));
    stale(model_err(tx.insert(&t, &row(2))));
    stale(model_err(tx.update(&t, r, &[("name", Value::Null)])));
    stale(model_err(tx.delete(&t, r)));
    stale(model_err(tx.get(&t, r)));
    stale(model_err(tx.rows(&t, 0)));
    stale(model_err(tx.large(&t, r, "data")));
    stale(model_err(tx.index_from(&t, "by_k", &[])));
    stale(model_err(tx.index_range(
        &t,
        "by_k",
        Bound::Unbounded,
        Bound::Unbounded,
    )));
    stale(model_err(tx.index_len(&t, "by_k")));
    stale(model_err(tx.index_at(&t, "by_k", 0)));
    stale(model_err(tx.add_column(
        &t,
        &Column::new("y", Type::Integer),
        &Value::Null,
    )));
    let mut with = row(1);
    with.push(Value::Integer(5));
    assert_eq!(tx.get(&t2, r).unwrap(), Some(with.clone()));
    assert_eq!(tx.index_len(&t2, "by_k").unwrap(), 1);
    assert_eq!(tx.table("t").unwrap().unwrap(), t2);
    tx.commit().unwrap();

    // A view of the head, and another transaction, refuse the old handle too.
    let view = db.view().unwrap();
    stale(model_err(view.get(&t, r)));
    stale(model_err(view.rows(&t, 0)));
    stale(model_err(view.large(&t, r, "data")));
    stale(model_err(view.index_from(&t, "by_k", &[])));
    stale(model_err(view.index_len(&t, "by_k")));
    stale(model_err(view.index_at(&t, "by_k", 0)));
    assert_eq!(view.get(&t2, r).unwrap(), Some(with));
    let mut tx = db.begin().unwrap();
    stale(model_err(tx.insert(&t, &row(3))));
    // A view of the entry before the change reads the schema of then.
    let earlier = db.view_at(view.head().index - 1).unwrap();
    assert_eq!(earlier.get(&t, r).unwrap(), Some(row(1)));
    stale(model_err(earlier.get(&t2, r)));
    // A dropped index is refused through a handle that still has it.
    let t3 = tx.drop_index(&t2, "by_k").unwrap();
    stale(model_err(tx.index_from(&t2, "by_k", &[])));
    assert!(matches!(
        model_err(tx.index_from(&t3, "by_k", &[])),
        Error::NoIndex(_)
    ));
    // And a dropped column through the new handle.
    let t4 = tx.drop_column(&t3, "name").unwrap();
    assert!(matches!(
        model_err(tx.large(&t4, r, "name")),
        Error::NoColumn(_)
    ));
    assert!(matches!(
        model_err(tx.update(&t4, r, &[("name", Value::Null)])),
        Error::NoColumn(_)
    ));
}

/// Several calls commit as one entry, with one `Alter` and the schema count added to
/// once.
#[test]
fn several_calls_commit_as_one_entry() {
    let (_c, _magoi, db) = setup_tables("tables_alter_several");
    let t = create(&db);
    let mut tx = db.begin().unwrap();
    for k in [3, 1, 2] {
        tx.insert(&t, &row(k)).unwrap();
    }
    tx.commit().unwrap();
    let count = |db: &Db<Sim>| db.partition().view().unwrap().get(SCHEMA_CHANGES).unwrap();
    let before = count(&db);
    assert_eq!(before, 1u64.to_be_bytes(), "the create added 1");

    let mut tx = db.begin().unwrap();
    let base = tx.base();
    let t = tx
        .add_column(&t, &Column::new("w", Type::Real), &Value::Real(0.5))
        .unwrap();
    let t = tx.create_index(&t, &Index::new("by_w", &["w"])).unwrap();
    let t = tx
        .create_index(&t, &Index::new("by_name", &["name"]))
        .unwrap();
    let t = tx.drop_index(&t, "by_k").unwrap();
    let t = tx.drop_column(&t, "data").unwrap();
    let head = tx.commit().unwrap();
    assert_eq!(head.index, base.index + 1);
    assert_eq!(head_log(&db), [LogEntry::Alter { table: t.id() }]);
    assert_eq!(count(&db), 2u64.to_be_bytes());
    let view = db.view().unwrap();
    let found = view.table("t").unwrap().unwrap();
    assert_eq!(found, t);
    let names: Vec<&str> = found.columns().iter().map(Column::name).collect();
    assert_eq!(names, ["k", "name", "w"]);
    let indexes: Vec<&str> = found.indexes().map(Index::name).collect();
    assert_eq!(indexes, ["by_w", "by_name"]);
    assert_eq!(found.column_id("w"), Some(4));
    assert_eq!(found.column_id("data"), None);
    let raw = db.partition().view().unwrap();
    assert!(raw.get(index_key(t.id(), 1)).unwrap().is_empty());
    assert_eq!(ids(view.index_from(&t, "by_name", &[])), [2, 3, 1]);
    assert_eq!(ids(view.index_from(&t, "by_w", &[])), [1, 2, 3]);
    assert_eq!(
        view.get(&t, 1).unwrap(),
        Some(vec![Value::Integer(3), Value::text("n3"), Value::Real(0.5)])
    );
}

/// A table created in the transaction takes all four calls, with rows written before
/// and after a build, and needs no `Alter`: `Create` takes its schema as it ends. With
/// no row, a build writes no index record and a drop of an index removes none.
#[test]
fn the_calls_on_a_table_created_in_the_transaction() {
    let (_c, _magoi, db) = setup_tables("tables_alter_created");
    let cols = columns();
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &cols,
            indexes: &[],
        })
        .unwrap();
    let a = tx.insert(&t, &row(2)).unwrap();
    let t = tx.create_index(&t, &Index::new("by_k", &["k"])).unwrap();
    let b = tx.insert(&t, &row(1)).unwrap();
    let t = tx
        .add_column(&t, &Column::new("x", Type::Boolean), &Value::Boolean(true))
        .unwrap();
    let t = tx.drop_column(&t, "name").unwrap();
    let c = tx
        .insert(&t, &[Value::Integer(0), Value::Null, Value::Boolean(false)])
        .unwrap();
    let empty = tx
        .create_table(&TableDef {
            name: "empty",
            columns: &cols,
            indexes: &[],
        })
        .unwrap();
    let empty = tx
        .create_index(&empty, &Index::new("ix", &["name"]))
        .unwrap();
    let empty = tx.drop_index(&empty, "ix").unwrap();
    tx.commit().unwrap();
    assert!(
        !head_log(&db)
            .iter()
            .any(|e| matches!(e, LogEntry::Alter { .. }))
    );
    let view = db.view().unwrap();
    assert_eq!(view.table("t").unwrap().unwrap(), t);
    assert_eq!(view.table("empty").unwrap().unwrap(), empty);
    assert_eq!(ids(view.index_from(&t, "by_k", &[])), [c, b, a]);
    assert_eq!(
        view.get(&t, a).unwrap(),
        Some(vec![Value::Integer(2), Value::Null, Value::Boolean(true)])
    );
    assert_eq!(view.index_len(&empty, "ix").ok(), None);
}

/// A table written by random transactions of inserts, updates, deletes, added and
/// dropped columns, with large values, reads as a model in memory has it after each.
#[test]
fn rows_across_random_changes_read_as_a_model() {
    let (_c, _magoi, db) = setup_tables("tables_alter_model");
    let mut rng = Rng::new(61);
    let mut tx = db.begin().unwrap();
    let mut t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &[Column::new("c0", Type::Integer)],
            indexes: &[],
        })
        .unwrap();
    tx.commit().unwrap();
    db.reserve_ids(&t, 500).unwrap();
    // The live columns, each with its type and fill value, and the rows by id.
    let mut model: Vec<(String, Type, Value)> = vec![("c0".into(), Type::Integer, Value::Null)];
    let mut rows: BTreeMap<u64, Vec<Value>> = BTreeMap::new();
    let types = [
        Type::Integer,
        Type::Real,
        Type::Text,
        Type::Blob,
        Type::Boolean,
    ];
    let mut next = 1;
    for _ in 0..40 {
        let mut tx = db.begin().unwrap();
        for _ in 0..1 + rng.below(4) {
            match rng.below(6) {
                0 => {
                    let ty = types[rng.below(5) as usize];
                    let fill = if rng.one_in(2) {
                        Value::Null
                    } else {
                        value(&mut rng, ty, false)
                    };
                    let fill = match fill.string_bytes() {
                        Some(b) if b.len() > 255 => Value::Null,
                        _ => fill,
                    };
                    let name = format!("c{next}");
                    next += 1;
                    t = tx.add_column(&t, &Column::new(&name, ty), &fill).unwrap();
                    for values in rows.values_mut() {
                        values.push(fill.clone());
                    }
                    model.push((name, ty, fill));
                }
                1 if model.len() > 1 => {
                    let i = rng.below(model.len() as u64) as usize;
                    t = tx.drop_column(&t, &model[i].0).unwrap();
                    model.remove(i);
                    for values in rows.values_mut() {
                        values.remove(i);
                    }
                }
                2 | 3 => {
                    let values: Vec<Value> = model
                        .iter()
                        .map(|(_, ty, _)| value(&mut rng, *ty, true))
                        .collect();
                    let id = tx.insert(&t, &values).unwrap();
                    rows.insert(id, values);
                }
                4 if !rows.is_empty() => {
                    let id = *rows
                        .keys()
                        .nth(rng.below(rows.len() as u64) as usize)
                        .unwrap();
                    let i = rng.below(model.len() as u64) as usize;
                    let v = value(&mut rng, model[i].1, true);
                    tx.update(&t, id, &[(model[i].0.as_str(), v.clone())])
                        .unwrap();
                    rows.get_mut(&id).unwrap()[i] = v;
                }
                5 if !rows.is_empty() => {
                    let id = *rows
                        .keys()
                        .nth(rng.below(rows.len() as u64) as usize)
                        .unwrap();
                    assert!(tx.delete(&t, id).unwrap());
                    rows.remove(&id);
                }
                _ => {}
            }
        }
        tx.commit().unwrap();
        let view = db.view().unwrap();
        let found: Vec<(u64, Vec<Value>)> = view.rows(&t, 0).unwrap().map(Result::unwrap).collect();
        let expected: Vec<(u64, Vec<Value>)> = rows.clone().into_iter().collect();
        assert_eq!(found, expected);
        for (&id, values) in &rows {
            assert_eq!(view.get(&t, id).unwrap().as_ref(), Some(values));
        }
    }
}

/// A row written after its column was dropped has lost the value, and the record of its
/// large value, with a `Large` entry in the log; a row not written since keeps both.
#[test]
fn a_row_written_after_a_drop_loses_the_dropped_value() {
    let (_c, _magoi, db) = setup_tables("tables_alter_dropped_value");
    let t = create(&db);
    let big = vec![0xFE; 700];
    let mut tx = db.begin().unwrap();
    let a = tx
        .insert(
            &t,
            &[Value::Integer(1), Value::Null, Value::blob(big.clone())],
        )
        .unwrap();
    let b = tx
        .insert(
            &t,
            &[Value::Integer(2), Value::Null, Value::blob(big.clone())],
        )
        .unwrap();
    tx.commit().unwrap();
    let data = t.column_id("data").unwrap();
    let mut tx = db.begin().unwrap();
    let t = tx.drop_column(&t, "data").unwrap();
    tx.commit().unwrap();
    let raw = db.partition().view().unwrap();
    assert_eq!(raw.get(large_key(t.id(), data, a)).unwrap(), big);
    let mut tx = db.begin().unwrap();
    tx.update(&t, a, &[("name", Value::text("x"))]).unwrap();
    tx.commit().unwrap();
    let raw = db.partition().view().unwrap();
    assert!(raw.get(large_key(t.id(), data, a)).unwrap().is_empty());
    assert_eq!(raw.get(large_key(t.id(), data, b)).unwrap(), big);
    assert!(head_log(&db).contains(&LogEntry::Large {
        table: t.id(),
        column: data,
        row: a
    }));
    // The stored row holds NULL in the dropped slot; the other still holds the mark.
    let shape = Shape::new(
        t.id(),
        Layout::Rows,
        &[(1, Type::Integer), (2, Type::Text), (3, Type::Blob)],
    );
    let view = db.view().unwrap();
    let cells = |row| shape.get(&view, row).unwrap().unwrap().cells;
    assert_eq!(
        cells(a)[2],
        crate::model::tables::value::Cell::Value(Value::Null)
    );
    assert!(cells(b)[2].is_large());
    assert_eq!(
        view.get(&t, b).unwrap(),
        Some(vec![Value::Integer(2), Value::Null])
    );
    // A delete removes the record of a dropped column's large value.
    let mut tx = db.begin().unwrap();
    assert!(tx.delete(&t, b).unwrap());
    tx.commit().unwrap();
    let raw = db.partition().view().unwrap();
    assert!(raw.get(large_key(t.id(), data, b)).unwrap().is_empty());
}

/// A fill value of every type: a row written before the column reads it, and holds it
/// once written again; an index built on the column reads it as any value, so a unique
/// one is refused when two rows hold it.
#[test]
fn fill_values_of_every_type() {
    let (_c, _magoi, db) = setup_tables("tables_alter_fill");
    let t = create(&db);
    let mut tx = db.begin().unwrap();
    for k in 1..=3 {
        tx.insert(&t, &row(k)).unwrap();
    }
    tx.commit().unwrap();
    let mut rng = Rng::new(62);
    let fills = [
        Value::Integer(-7),
        Value::Real(f64::NAN),
        Value::text(text(&mut rng, 40)),
        Value::blob(vec![0xFF; 255]),
        Value::Boolean(true),
    ];
    let mut tx = db.begin().unwrap();
    let mut t = t;
    for (i, fill) in fills.iter().enumerate() {
        let column = Column::new(format!("f{i}"), fill.type_of().unwrap()).not_null();
        t = tx.add_column(&t, &column, fill).unwrap();
    }
    t = tx
        .add_column(&t, &Column::new("none", Type::Integer), &Value::Null)
        .unwrap();
    tx.commit().unwrap();
    let view = db.view().unwrap();
    let old = |k: i64| {
        let mut values = row(k);
        values.extend(fills.iter().cloned());
        values.push(Value::Null);
        values
    };
    for k in 1..=3 {
        assert_eq!(view.get(&t, k as u64).unwrap(), Some(old(k)));
    }
    // An insert gives every value: the fill value is not a default.
    let mut tx = db.begin().unwrap();
    assert!(matches!(
        model_err(tx.insert(&t, &row(4))),
        Error::ColumnCount { .. }
    ));
    let mut nulls = row(4);
    nulls.extend((0..6).map(|_| Value::Null));
    assert!(matches!(
        model_err(tx.insert(&t, &nulls)),
        Error::NotNull(_)
    ));
    // Written again, the row holds the fill values itself: a shape with no fill values
    // reads them.
    tx.update(&t, 1, &[("name", Value::text("again"))]).unwrap();
    tx.commit().unwrap();
    let bare = Shape::new(
        t.id(),
        Layout::Rows,
        &(1..=9u16)
            .map(|id| {
                let ty = match id {
                    1 | 4 | 9 => Type::Integer,
                    2 | 6 => Type::Text,
                    3 | 7 => Type::Blob,
                    5 => Type::Real,
                    _ => Type::Boolean,
                };
                (id, ty)
            })
            .collect::<Vec<_>>(),
    );
    let view = db.view().unwrap();
    let cells = bare.get(&view, 1).unwrap().unwrap().cells;
    assert_eq!(
        cells[3],
        crate::model::tables::value::Cell::Value(fills[0].clone())
    );
    assert_eq!(
        cells[7],
        crate::model::tables::value::Cell::Value(fills[4].clone())
    );
    let unwritten = bare.get(&view, 2).unwrap().unwrap().cells;
    assert_eq!(
        unwritten[3],
        crate::model::tables::value::Cell::Value(Value::Null)
    );
    // An index on a filled column: every old row reads the fill value; a unique one is
    // refused.
    let mut tx = db.begin().unwrap();
    let t2 = tx.create_index(&t, &Index::new("by_f0", &["f0"])).unwrap();
    assert_eq!(
        ids(tx.index_from(&t2, "by_f0", &[Value::Integer(-7)])),
        [1, 2, 3]
    );
    assert!(matches!(
        model_err(tx.create_index(&t2, &Index::new("u", &["f4"]).unique())),
        Error::Duplicate { row: 1, .. }
    ));
    tx.commit().unwrap();
}

/// `create_index` on a table gives the record that declaring the index at
/// `create_table` and inserting the same rows gives, byte for byte, for both forms of
/// slot, an index of two columns, a unique one, and large values in indexed columns.
#[test]
fn a_built_index_is_what_inserts_build() {
    let (_c, _magoi, db) = setup_tables("tables_alter_build_bytes");
    let cols = [
        Column::new("i", Type::Integer),
        Column::new("t", Type::Text).collate("nocase"),
        Column::new("x", Type::Blob),
        Column::new("u", Type::Integer),
    ];
    let indexes = [
        Index::new("i", &["i"]),
        Index::new("i_np", &["i"]).without_prefix(),
        Index::new("t", &["t"]),
        Index::new("t_p", &["t"]).with_prefix(),
        Index::new("x_p", &["x"]).with_prefix(),
        Index::new("t_i", &["t", "i"]),
        Index::new("u", &["u"]).unique(),
    ];
    let mut rng = Rng::new(63);
    let rows: Vec<Vec<Value>> = (0..80)
        .map(|n| {
            let len = if rng.one_in(8) { 300 } else { 3 };
            vec![
                value(&mut rng, Type::Integer, true),
                Value::text(text(&mut rng, len)),
                value(&mut rng, Type::Blob, true),
                Value::Integer(n),
            ]
        })
        .collect();
    let mut tx = db.begin().unwrap();
    let declared = tx
        .create_table(&TableDef {
            name: "declared",
            columns: &cols,
            indexes: &indexes,
        })
        .unwrap();
    let built = tx
        .create_table(&TableDef {
            name: "built",
            columns: &cols,
            indexes: &[],
        })
        .unwrap();
    for values in &rows {
        tx.insert(&declared, values).unwrap();
        tx.insert(&built, values).unwrap();
    }
    tx.commit().unwrap();
    // On a table of the base, and committed: each index built in its own transaction,
    // under a name of its own, since an index's name is unique in the partition.
    let mut built = built;
    for index in &indexes {
        let mut tx = db.begin().unwrap();
        let index = index.clone().renamed(format!("built_{}", index.name()));
        built = tx.create_index(&built, &index).unwrap();
        tx.commit().unwrap();
    }
    let raw = db.partition().view().unwrap();
    for id in 1..=indexes.len() as u16 {
        let a = raw.get(index_key(declared.id(), id)).unwrap();
        assert!(!a.is_empty());
        assert_eq!(a, raw.get(index_key(built.id(), id)).unwrap(), "index {id}");
    }
}

/// The constraint mark through `create_table`, `load_table` and `create_index`, read
/// back from a new transaction; and `drop_index` drops a marked index as any other.
#[test]
fn the_constraint_mark_is_kept_and_enforces_nothing() {
    let (_c, _magoi, db) = setup_tables("tables_alter_mark");
    let cols = columns();
    let mut tx = db.begin().unwrap();
    tx.create_table(&TableDef {
        name: "made",
        columns: &cols,
        indexes: &[
            Index::primary("made_pk", &["k"]),
            Index::unique_key("made_key", &["name"]),
            Index::new("made_unique", &["name"]).unique(),
        ],
    })
    .unwrap();
    let loaded = tx
        .load_table(
            &TableDef {
                name: "loaded",
                columns: &cols,
                indexes: &[Index::unique_key("loaded_key", &["k"])],
            },
            (1..=3).map(row),
        )
        .unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    tx.create_index(&loaded, &Index::unique_key("built_key", &["name"]))
        .unwrap();
    tx.commit().unwrap();
    let tx = db.begin().unwrap();
    let marks = |name: &str| -> Vec<(String, bool, bool, bool)> {
        tx.table(name)
            .unwrap()
            .unwrap()
            .indexes()
            .map(|i| {
                (
                    i.name().to_string(),
                    i.is_unique(),
                    i.is_primary(),
                    i.is_constraint(),
                )
            })
            .collect()
    };
    let owned = |s: &str| s.to_string();
    assert_eq!(
        marks("made"),
        [
            (owned("made_pk"), true, true, true),
            (owned("made_key"), true, false, true),
            (owned("made_unique"), true, false, false),
        ]
    );
    assert_eq!(
        marks("loaded"),
        [
            (owned("loaded_key"), true, false, true),
            (owned("built_key"), true, false, true),
        ]
    );
    // A marked index is unique as any other, and the Rust API drops it.
    drop(tx);
    let mut tx = db.begin().unwrap();
    let loaded = tx.table("loaded").unwrap().unwrap();
    assert!(matches!(
        model_err(tx.insert(&loaded, &row(1))),
        Error::Duplicate { index, .. } if index == "loaded_key"
    ));
    let made = tx.table("made").unwrap().unwrap();
    let made = tx.drop_index(&made, "made_pk").unwrap();
    let made = tx.drop_index(&made, "made_key").unwrap();
    assert_eq!(made.indexes().count(), 1);
    tx.commit().unwrap();
}

/// A transaction that builds an index on a table of its base writes no rows of it,
/// before the build or after; other tables, and a table it created, take both.
#[test]
fn a_build_and_rows_of_its_table_are_refused_together() {
    let (_c, _magoi, db) = setup_tables("tables_alter_build_rows");
    let t = create(&db);
    let mut tx = db.begin().unwrap();
    tx.insert(&t, &row(1)).unwrap();
    assert!(matches!(
        model_err(tx.create_index(&t, &Index::new("ix", &["name"]))),
        Error::BuildWithRows(name) if name == "t"
    ));
    drop(tx);
    let mut tx = db.begin().unwrap();
    let t2 = tx.create_index(&t, &Index::new("ix", &["name"])).unwrap();
    let refused = |err: Error| assert!(matches!(err, Error::BuildWithRows(_)), "{err:?}");
    refused(model_err(tx.insert(&t2, &row(2))));
    refused(model_err(tx.update(&t2, 1, &[("name", Value::Null)])));
    refused(model_err(tx.delete(&t2, 1)));
    // Other changes of schema to the table are allowed.
    let t3 = tx
        .add_column(&t2, &Column::new("z", Type::Integer), &Value::Null)
        .unwrap();
    refused(model_err(tx.insert(&t3, &row(2))));
    tx.commit().unwrap();
    // A row read as written by the build's base, after the commit.
    let view = db.view().unwrap();
    assert_eq!(view.index_len(&t3, "ix").unwrap(), 0);
}

/// An alter alone commits, covered by its `Alter`; a log made to leave the entry out
/// is refused `Uncovered`.
#[test]
fn an_alter_is_covered_by_its_entry() {
    let (_c, _magoi, db) = setup_tables("tables_alter_coverage");
    let t = create(&db);
    let mut tx = db.begin().unwrap();
    tx.insert(&t, &row(1)).unwrap();
    tx.commit().unwrap();
    for call in 0..4 {
        let mut tx = db.begin().unwrap();
        let table = tx.table("t").unwrap().unwrap();
        match call {
            0 => tx.add_column(&table, &Column::new("a0", Type::Real), &Value::Null),
            1 => tx.drop_column(&table, "data"),
            2 => tx.create_index(&table, &Index::new("ix", &["name"])),
            _ => tx.drop_index(&table, "ix"),
        }
        .unwrap();
        let mut forgetful = db.begin().unwrap();
        let other = forgetful.table("t").unwrap().unwrap();
        forgetful
            .add_column(
                &other,
                &Column::new("forgotten", Type::Integer),
                &Value::Null,
            )
            .unwrap();
        forgetful.forget_alter();
        let err = model_err(forgetful.commit());
        assert!(
            matches!(err, Error::Uncovered(key) if key == SCHEMA_CHANGES || key == crate::model::tables::schema_key(t.id())),
            "{err:?}"
        );
        tx.commit().unwrap();
    }
    let view = db.view().unwrap();
    let found = view.table("t").unwrap().unwrap();
    assert_eq!(found.indexes().count(), 1);
    assert_eq!(found.column_id("a0"), Some(4));
}

/// An insert into a table the transaction altered leases ids as any insert does, and
/// the transaction, off the head after the lease, merges.
#[test]
fn an_insert_after_an_alter_leases_and_merges() {
    let (_c, _magoi, db) = setup_tables("tables_alter_lease");
    let cols = columns();
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &cols,
            indexes: &[],
        })
        .unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let base = tx.base();
    let t = tx
        .add_column(&t, &Column::new("x", Type::Integer), &Value::Integer(1))
        .unwrap();
    let mut values = row(1);
    values.push(Value::Integer(2));
    let r = tx.insert(&t, &values).unwrap();
    let head = tx.commit().unwrap();
    assert!(head.index > base.index + 1, "the lease moved the head");
    let view = db.view().unwrap();
    assert_eq!(view.get(&t, r).unwrap(), Some(values));
}

/// An index built and dropped again in one transaction is no build: the table's rows
/// can be written after it, and the commit merges beside another's rows.
#[test]
fn an_index_built_and_dropped_again_lets_rows_be_written() {
    let (_c, _magoi, db) = setup_tables("tables_alter_build_dropped");
    let t = create(&db);
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    let t2 = b.create_index(&t, &Index::new("ix", &["name"])).unwrap();
    assert!(matches!(
        model_err(b.insert(&t2, &row(1))),
        Error::BuildWithRows(_)
    ));
    let t3 = b.drop_index(&t2, "ix").unwrap();
    let r = b.insert(&t3, &row(2)).unwrap();
    a.insert(&t, &row(3)).unwrap();
    a.commit().unwrap();
    b.commit().unwrap();
    let view = db.view().unwrap();
    assert_eq!(view.table("t").unwrap().unwrap(), t3);
    assert_eq!(view.get(&t3, r).unwrap(), Some(row(2)));
    // With two built, dropping one leaves the rule.
    let mut b = db.begin().unwrap();
    let t4 = b.create_index(&t3, &Index::new("i1", &["name"])).unwrap();
    let t4 = b.create_index(&t4, &Index::new("i2", &["k"])).unwrap();
    let t4 = b.drop_index(&t4, "i1").unwrap();
    assert!(matches!(
        model_err(b.insert(&t4, &row(4))),
        Error::BuildWithRows(_)
    ));
}

/// Running out of table ids refuses `create_table` before any edit: the schema count is
/// added after the catalog's checks.
#[test]
fn a_create_refused_for_table_ids_edits_nothing() {
    let (_c, _magoi, db) = setup_tables("tables_alter_ids_out");
    let mut tx = db.begin().unwrap();
    tx.raw()
        .put(
            crate::model::tables::TABLE_IDS,
            &(u64::from(u32::MAX) - 1).to_be_bytes(),
        )
        .unwrap();
    let cols = columns();
    assert!(matches!(
        model_err(tx.create_table(&TableDef {
            name: "late",
            columns: &cols,
            indexes: &[],
        })),
        Error::BadDefinition(_)
    ));
    let edited: Vec<_> = tx.raw().edits().map(|(key, _)| key).collect();
    assert_eq!(edited, [crate::model::tables::TABLE_IDS]);
}
