//! Statistics (`docs/sql-statistics-plan.md`, sections 3 to 5): the record's codec and
//! every malformed record; the analysis against a model over the fifteen indexes, with
//! NULLs, `nocase`, large values in an indexed column and an empty table, and an index
//! whose collation the handle lacks; the record after rows written and after each change
//! of schema; stale handles; the `Stats` entry, its place and its coverage; and each row
//! of section 5's table off the head, beside a commit of rows, an alter, a drop, another
//! analysis and a create, a table created and analysed in one transaction, and a log
//! with the entry out of place.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use super::support::{
    Sim, conflict, fifteen_columns, fifteen_indexes, model_err, pick, reference_cmp, setup_tables,
};
use crate::engine;
use crate::model::tables::handle::LogEntry;
use crate::model::tables::stats::Kept;
use crate::model::tables::{
    Collations, Column, Db, Error, Index, LOG, STAMP, Statistics, Table, TableDef, Type, Value,
    stats_key,
};
use crate::model::{Entry, Log};
use crate::test_support::Rng;

/// The entries of a stored log: each `[len u32 little-endian][bytes]`.
fn decode_log(bytes: &[u8]) -> Vec<LogEntry> {
    let mut entries = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        entries.push(LogEntry::decode(&bytes[at + 4..at + 4 + len]).unwrap());
        at += 4 + len;
    }
    entries
}

/// The head's log.
fn head_log(db: &Db<Sim>) -> Vec<LogEntry> {
    decode_log(&db.partition().view().unwrap().get(LOG).unwrap())
}

/// The bytes of the table's statistics record at the head.
fn raw_record(db: &Db<Sim>, table: &Table) -> Vec<u8> {
    db.partition()
        .view()
        .unwrap()
        .get(stats_key(table.id()))
        .unwrap()
}

/// The head's statistics of the table named `name`.
fn head_statistics(db: &Db<Sim>, name: &str) -> Option<Statistics> {
    let view = db.view().unwrap();
    let table = view.table(name).unwrap().unwrap();
    view.statistics(&table).unwrap()
}

fn is_malformed(err: &engine::Error, key: crate::engine::RecordKey) -> bool {
    matches!(Error::of(err), Some(Error::Malformed { key: k, .. }) if *k == key)
}

#[test]
fn a_record_round_trips_and_one_that_does_not_read_is_malformed() {
    let key = stats_key(3);
    let kept = [
        Kept {
            rows: 0,
            indexes: vec![],
        },
        Kept {
            rows: 0,
            indexes: vec![(1, vec![0]), (2, vec![0, 0])],
        },
        Kept {
            rows: 5,
            indexes: vec![(1, vec![2, 5]), (7, vec![5])],
        },
        Kept {
            rows: u64::MAX,
            indexes: vec![(u16::MAX, vec![1, u64::MAX, u64::MAX])],
        },
    ];
    for kept in &kept {
        assert_eq!(&Kept::decode(key, &kept.encode()).unwrap(), kept);
    }
    // As section 4 has it: the rows, then each index's id, its columns and a number a
    // column, the numbers seven bits to a byte.
    assert_eq!(kept[2].encode(), [0x85, 0, 1, 2, 0x82, 0x85, 0, 7, 1, 0x85]);
    let mut too_wide = vec![0x7F; 9];
    too_wide.push(0x82);
    let bad: [&[u8]; 12] = [
        &[],
        &[0x05],
        too_wide.as_slice(),
        &[0x85, 0],
        &[0x85, 0, 1],
        &[0x85, 0, 1, 1],
        &[0x85, 0, 1, 2, 0x82],
        &[0x85, 0, 1, 0],
        &[0x85, 0, 2, 1, 0x81, 0, 1, 1, 0x81],
        &[0x85, 0, 1, 1, 0x81, 0, 1, 1, 0x81],
        &[0x85, 0, 1, 1, 0x86],
        &[0x85, 0, 1, 2, 0x83, 0x82],
    ];
    for bytes in bad {
        let err = Kept::decode(key, bytes).unwrap_err();
        assert!(is_malformed(&err, key), "{bytes:?}: {err:?}");
    }
}

#[test]
fn a_record_is_read_against_the_schema() {
    let (_c, _magoi, db) = setup_tables("tables_stats_read");
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &[Column::new("k", Type::Integer)],
            indexes: &[Index::new("by_k", &["k"])],
        })
        .unwrap();
    let id = t.schema.indexes[0].id;
    assert_eq!(tx.statistics(&t).unwrap(), None);
    // An entry of an index the schema lacks is skipped: ids are never used again.
    let skipped = Kept {
        rows: 1,
        indexes: vec![(id, vec![1]), (id + 1, vec![1, 1])],
    };
    tx.raw().put(stats_key(t.id()), &skipped.encode()).unwrap();
    let read = tx.statistics(&t).unwrap().unwrap();
    assert_eq!(read.rows(), 1);
    assert_eq!(read.values("by_k"), Some(&[1][..]));
    assert_eq!(read.values("nothing"), None);
    // An entry of an index the schema has, of another number of columns.
    let wide = Kept {
        rows: 1,
        indexes: vec![(id, vec![1, 1])],
    };
    tx.raw().put(stats_key(t.id()), &wide.encode()).unwrap();
    assert!(is_malformed(
        &tx.statistics(&t).unwrap_err(),
        stats_key(t.id())
    ));
    // Bytes that do not read.
    tx.raw().put(stats_key(t.id()), &[0x85, 0, 1, 0]).unwrap();
    assert!(is_malformed(
        &tx.statistics(&t).unwrap_err(),
        stats_key(t.id())
    ));
}

/// The numbers of `index` from the model: the rows sorted by the index's order, and for
/// each `k` the rows whose first `k` values differ from the row before's.
fn expected(table: &Table, index: &Index, rows: &BTreeMap<u64, Vec<Value>>) -> Vec<u64> {
    let cols: Vec<(usize, bool)> = index
        .columns()
        .iter()
        .map(|name| {
            let i = table
                .columns()
                .iter()
                .position(|c| c.name() == name)
                .unwrap();
            (i, table.columns()[i].collation() == Some("nocase"))
        })
        .collect();
    let mut sorted: Vec<&Vec<Value>> = rows.values().collect();
    sorted.sort_by(|a, b| {
        cols.iter()
            .map(|&(i, nocase)| reference_cmp(nocase, &a[i], &b[i]))
            .find(|o| o.is_ne())
            .unwrap_or(Ordering::Equal)
    });
    let mut values = vec![0; cols.len()];
    for (n, row) in sorted.iter().enumerate() {
        let same = match n {
            0 => 0,
            _ => cols
                .iter()
                .take_while(|&&(i, nocase)| {
                    reference_cmp(nocase, &sorted[n - 1][i], &row[i]).is_eq()
                })
                .count(),
        };
        for v in &mut values[same..] {
            *v += 1;
        }
    }
    values
}

/// A row of the fifteen indexes' columns, its unique `u` given.
fn model_row(rng: &mut Rng, u: Value) -> Vec<Value> {
    let mut row: Vec<Value> = fifteen_columns()
        .iter()
        .map(|c| pick(rng, c.ty()))
        .collect();
    row[6] = u;
    row
}

#[test]
fn the_analysis_counts_each_index_against_a_model() {
    let (_c, _magoi, db) = setup_tables("tables_stats_model");
    let cols = fifteen_columns();
    let idx = fifteen_indexes();
    let mut tx = db.begin().unwrap();
    let table = tx
        .create_table(&TableDef {
            name: "t",
            columns: &cols,
            indexes: &idx,
        })
        .unwrap();
    // An empty table: every number 0.
    let empty = tx.analyze(&table).unwrap();
    assert_eq!(empty.rows(), 0);
    for index in &idx {
        assert_eq!(
            empty.values(index.name()).unwrap(),
            vec![0; index.columns().len()]
        );
    }
    tx.commit().unwrap();
    assert_eq!(head_statistics(&db, "t"), Some(empty));
    let mut rng = Rng::new(61);
    let mut model: BTreeMap<u64, Vec<Value>> = BTreeMap::new();
    let mut next_u = 0i64;
    let mut unique = |rng: &mut Rng| {
        if rng.one_in(4) {
            Value::Null
        } else {
            next_u += 1;
            Value::Integer(next_u)
        }
    };
    let names = ["i", "r", "b", "t", "n", "x"];
    let (mut nulls, mut large) = (0, 0);
    for round in 0..6 {
        db.reserve_ids(&table, 40).unwrap();
        let mut tx = db.begin().unwrap();
        for _ in 0..30 {
            let some = (!model.is_empty()).then(|| {
                *model
                    .keys()
                    .nth(rng.below(model.len() as u64) as usize)
                    .unwrap()
            });
            match (rng.below(4), some) {
                (0, Some(id)) => {
                    assert!(tx.delete(&table, id).unwrap());
                    model.remove(&id);
                }
                (1, Some(id)) => {
                    let row = model_row(&mut rng, Value::Null);
                    let changes: Vec<(&str, Value)> = names
                        .iter()
                        .zip(&row)
                        .map(|(&n, v)| (n, v.clone()))
                        .collect();
                    tx.update(&table, id, &changes).unwrap();
                    model.get_mut(&id).unwrap()[..6].clone_from_slice(&row[..6]);
                }
                _ => {
                    let u = unique(&mut rng);
                    let row = model_row(&mut rng, u);
                    let id = tx.insert(&table, &row).unwrap();
                    model.insert(id, row);
                }
            }
        }
        for row in model.values() {
            nulls += row.iter().filter(|v| v.is_null()).count();
            large += row
                .iter()
                .filter(|v| v.string_bytes().is_some_and(|b| b.len() > 255))
                .count();
        }
        let got = tx.analyze(&table).unwrap();
        assert_eq!(got.rows(), model.len() as u64, "round {round}");
        for index in &idx {
            assert_eq!(
                got.values(index.name()).unwrap(),
                expected(&table, index, &model),
                "round {round}, index {}",
                index.name()
            );
        }
        assert_eq!(tx.statistics(&table).unwrap().as_ref(), Some(&got));
        let head = tx.commit().unwrap();
        let view = db.view_at(head.index).unwrap();
        assert_eq!(view.statistics(&table).unwrap(), Some(got));
    }
    // Worth its time: NULLs and large values in indexed columns, and keys equal under
    // `nocase` alone.
    assert!(nulls > 50 && large > 5, "{nulls} {large}");
    let nocase_only = model.values().any(|a| {
        model
            .values()
            .any(|b| a[4] != b[4] && reference_cmp(true, &a[4], &b[4]).is_eq())
    });
    assert!(nocase_only);
}

#[test]
fn an_index_whose_collation_the_handle_lacks_gets_no_entry() {
    let (_c, _magoi, db) = setup_tables("tables_stats_collation");
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &[
                Column::new("a", Type::Text),
                Column::new("b", Type::Text).collate("nocase"),
            ],
            indexes: &[Index::new("by_a", &["a"]), Index::new("by_b", &["b", "a"])],
        })
        .unwrap();
    for (a, b) in [("x", "Y"), ("x", "y"), ("z", "y")] {
        tx.insert(&t, &[Value::text(a), Value::text(b)]).unwrap();
    }
    tx.commit().unwrap();
    let lacking = Db::with_collations(db.partition(), Collations::new().without("nocase")).unwrap();
    let mut tx = lacking.begin().unwrap();
    let t = tx.table("t").unwrap().unwrap();
    let got = tx.analyze(&t).unwrap();
    assert_eq!(got.rows(), 3);
    assert_eq!(got.values("by_a"), Some(&[2][..]));
    assert_eq!(got.values("by_b"), None);
    tx.commit().unwrap();
    // The full set counts both, `b`'s two spellings one value.
    let mut tx = db.begin().unwrap();
    let got = tx.analyze(&t).unwrap();
    assert_eq!(got.values("by_b"), Some(&[1, 2][..]));
    tx.commit().unwrap();
}

fn two_columns() -> Vec<Column> {
    vec![
        Column::new("k", Type::Integer).not_null(),
        Column::new("name", Type::Text),
    ]
}

/// Table `t`, with indexes on `k` and on `name` and four rows of two names, analysed
/// and committed, and ids reserved.
fn analysed_table(db: &Db<Sim>) -> (Table, Statistics) {
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &two_columns(),
            indexes: &[Index::new("by_k", &["k"]), Index::new("by_name", &["name"])],
        })
        .unwrap();
    for k in 1..=4 {
        tx.insert(&t, &row(k)).unwrap();
    }
    tx.commit().unwrap();
    db.reserve_ids(&t, 32).unwrap();
    let mut tx = db.begin().unwrap();
    let got = tx.analyze(&t).unwrap();
    assert_eq!(got.rows(), 4);
    assert_eq!(got.values("by_k"), Some(&[4][..]));
    assert_eq!(got.values("by_name"), Some(&[2][..]));
    tx.commit().unwrap();
    (t, got)
}

fn row(k: i64) -> Vec<Value> {
    vec![Value::Integer(k), Value::text(format!("n{}", k % 2))]
}

#[test]
fn the_record_is_as_the_analysis_left_it_until_the_next() {
    let (_c, _magoi, db) = setup_tables("tables_stats_ages");
    let (t, analysed) = analysed_table(&db);
    let bytes = raw_record(&db, &t);
    let unchanged = |db: &Db<Sim>, t: &Table| {
        assert_eq!(raw_record(db, t), bytes);
    };
    // Rows written, each way: the record stays.
    let mut tx = db.begin().unwrap();
    let r = tx.insert(&t, &row(9)).unwrap();
    tx.update(&t, 1, &[("name", Value::text("other"))]).unwrap();
    assert!(tx.delete(&t, 2).unwrap());
    tx.insert_rows(&t, &[row(10), row(11)]).unwrap();
    tx.update_rows(&t, &["k"], &[(r, vec![Value::Integer(12)])])
        .unwrap();
    tx.delete_rows(&t, &[3]).unwrap();
    tx.commit().unwrap();
    unchanged(&db, &t);
    assert_eq!(head_statistics(&db, "t"), Some(analysed.clone()));
    // A column added, an index built: the new index has no entry.
    let mut tx = db.begin().unwrap();
    let t = tx
        .add_column(&t, &Column::new("extra", Type::Integer), &Value::Null)
        .unwrap();
    let t = tx
        .create_index(&t, &Index::new("by_extra", &["extra"]))
        .unwrap();
    tx.commit().unwrap();
    unchanged(&db, &t);
    let read = head_statistics(&db, "t").unwrap();
    assert_eq!(read.values("by_extra"), None);
    assert_eq!(read.values("by_k"), analysed.values("by_k"));
    // An index dropped and one of the same columns built: the dropped one's entry is
    // skipped, and read for no other index.
    let mut tx = db.begin().unwrap();
    let t = tx.drop_index(&t, "by_name").unwrap();
    let t = tx
        .create_index(&t, &Index::new("by_name_2", &["name"]))
        .unwrap();
    let t = tx.drop_index(&t, "by_extra").unwrap();
    let t = tx.drop_column(&t, "extra").unwrap();
    tx.commit().unwrap();
    unchanged(&db, &t);
    let read = head_statistics(&db, "t").unwrap();
    assert_eq!(read.rows(), 4);
    assert_eq!(read.values("by_name"), None);
    assert_eq!(read.values("by_name_2"), None);
    assert_eq!(read.values("by_k"), Some(&[4][..]));
    // Analysed again: the rows now, each index there now.
    let mut tx = db.begin().unwrap();
    let again = tx.analyze(&t).unwrap();
    assert_eq!(again.rows(), 5);
    assert_eq!(again.values("by_name_2"), Some(&[3][..]));
    tx.commit().unwrap();
    // A drop takes the record with the table; a new table of the name has none.
    let mut tx = db.begin().unwrap();
    tx.drop_table("t").unwrap();
    tx.commit().unwrap();
    assert!(raw_record(&db, &t).is_empty());
    let mut tx = db.begin().unwrap();
    tx.create_table(&TableDef {
        name: "t",
        columns: &two_columns(),
        indexes: &[],
    })
    .unwrap();
    tx.commit().unwrap();
    assert_eq!(head_statistics(&db, "t"), None);
}

#[test]
fn a_stale_handle_is_refused_as_a_read_is() {
    let (_c, _magoi, db) = setup_tables("tables_stats_stale");
    let (old, _) = analysed_table(&db);
    let mut tx = db.begin().unwrap();
    let new = tx
        .add_column(&old, &Column::new("extra", Type::Integer), &Value::Null)
        .unwrap();
    assert!(matches!(
        model_err(tx.analyze(&old)),
        Error::TableChanged(_)
    ));
    assert!(matches!(
        model_err(tx.statistics(&old)),
        Error::TableChanged(_)
    ));
    tx.drop_table("t").unwrap();
    assert!(matches!(model_err(tx.analyze(&new)), Error::NoTable(_)));
    assert!(matches!(model_err(tx.statistics(&new)), Error::NoTable(_)));
    // Nothing analysed, nothing to commit but the drop: no `Stats` entry.
    tx.commit().unwrap();
    assert!(
        !head_log(&db)
            .iter()
            .any(|e| matches!(e, LogEntry::Stats { .. }))
    );
    let view = db.view().unwrap();
    assert!(matches!(
        model_err(view.statistics(&old)),
        Error::NoTable(_)
    ));
}

#[test]
fn the_stats_entry_comes_after_the_alters_and_covers_its_key() {
    let (_c, _magoi, db) = setup_tables("tables_stats_log");
    let cols = two_columns();
    let mut tx = db.begin().unwrap();
    let a = tx
        .create_table(&TableDef {
            name: "a",
            columns: &cols,
            indexes: &[Index::new("a_k", &["k"])],
        })
        .unwrap();
    let b = tx
        .create_table(&TableDef {
            name: "b",
            columns: &cols,
            indexes: &[],
        })
        .unwrap();
    tx.insert(&a, &row(1)).unwrap();
    tx.commit().unwrap();
    db.reserve_ids(&a, 8).unwrap();
    let mut tx = db.begin().unwrap();
    let c = tx
        .create_table(&TableDef {
            name: "c",
            columns: &cols,
            indexes: &[],
        })
        .unwrap();
    // Analysed, then dropped: no entry.
    tx.analyze(&b).unwrap();
    tx.drop_table("b").unwrap();
    tx.analyze(&c).unwrap();
    let a = tx
        .add_column(&a, &Column::new("extra", Type::Integer), &Value::Null)
        .unwrap();
    tx.analyze(&a).unwrap();
    tx.analyze(&a).unwrap();
    let r = tx
        .insert(&a, &[Value::Integer(2), Value::Null, Value::Null])
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        head_log(&db),
        [
            LogEntry::Create {
                table: c.id(),
                name: "c".into()
            },
            LogEntry::Drop {
                table: b.id(),
                name: "b".into()
            },
            LogEntry::Alter { table: a.id() },
            LogEntry::Stats { table: a.id() },
            LogEntry::Stats { table: c.id() },
            LogEntry::Table { table: a.id() },
            LogEntry::Row {
                table: a.id(),
                row: r,
                seen: None
            },
        ]
    );
    assert_eq!(head_statistics(&db, "a").unwrap().rows(), 1);
    assert_eq!(head_statistics(&db, "c").unwrap().rows(), 0);
    // A log that leaves the entry out does not cover the record.
    let mut tx = db.begin().unwrap();
    tx.analyze(&a).unwrap();
    tx.forget_stats();
    assert!(matches!(
        model_err(tx.commit()),
        Error::Uncovered(key) if key == stats_key(a.id())
    ));
}

/// Analyses `t` in a transaction from one base while `other` commits first from the
/// same base, then commits the analysis off the head, which must go through. Returns
/// what the analysis found.
fn analysed_beside(
    db: &Db<Sim>,
    t: &Table,
    other: impl FnOnce(&mut crate::model::tables::Tx<Sim>),
) -> Statistics {
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    let found = a.analyze(t).unwrap();
    other(&mut b);
    let hb = b.commit().unwrap();
    let ha = a.commit().unwrap();
    assert_eq!(ha.index, hb.index + 1, "merged off the head");
    found
}

#[test]
fn off_the_head_the_proposals_record_is_taken_where_the_head_left_it() {
    // Beside a commit of rows of the table: taken, as stale as the wait made it.
    let (_c, _magoi, db) = setup_tables("tables_stats_beside_rows");
    let (t, _) = analysed_table(&db);
    let found = analysed_beside(&db, &t, |b| {
        b.insert(&t, &row(20)).unwrap();
        b.insert(&t, &row(21)).unwrap();
    });
    assert_eq!(head_statistics(&db, "t"), Some(found));
    assert!(head_log(&db).contains(&LogEntry::Stats { table: t.id() }));
    // Rows and an analysis in one commit, beside rows the head wrote: the rows merged
    // by the passes, the record taken.
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.insert(&t, &row(30)).unwrap();
    let found = a.analyze(&t).unwrap();
    assert_eq!(found.rows(), 7);
    b.insert(&t, &row(31)).unwrap();
    b.commit().unwrap();
    a.commit().unwrap();
    assert_eq!(head_statistics(&db, "t"), Some(found));

    // Beside an alter: taken; the entry of an index the head dropped is skipped when
    // read, and the head's new index has none.
    let (_c, _magoi, db) = setup_tables("tables_stats_beside_alter");
    let (t, _) = analysed_table(&db);
    let found = analysed_beside(&db, &t, |b| {
        let t = b.drop_index(&t, "by_name").unwrap();
        b.create_index(&t, &Index::new("by_name_2", &["name"]))
            .unwrap();
    });
    let read = head_statistics(&db, "t").unwrap();
    assert_eq!(read.rows(), found.rows());
    assert_eq!(read.values("by_k"), found.values("by_k"));
    assert_eq!(read.values("by_name"), None);
    assert_eq!(read.values("by_name_2"), None);

    // Beside a create of another table: taken.
    let (_c, _magoi, db) = setup_tables("tables_stats_beside_create");
    let (t, _) = analysed_table(&db);
    let mut tx = db.begin().unwrap();
    tx.insert(&t, &row(5)).unwrap();
    tx.commit().unwrap();
    let found = analysed_beside(&db, &t, |b| {
        b.create_table(&TableDef {
            name: "u",
            columns: &two_columns(),
            indexes: &[],
        })
        .unwrap();
    });
    assert_eq!(found.rows(), 5);
    assert_eq!(head_statistics(&db, "t"), Some(found));
}

#[test]
fn off_the_head_a_newer_analysis_or_a_drop_wins_and_nothing_is_refused() {
    // The head analysed the table since: the head's record stays, and the entry is
    // dropped from the stored log.
    let (_c, _magoi, db) = setup_tables("tables_stats_beside_analysis");
    let (t, _) = analysed_table(&db);
    let mut newer = None;
    let found = analysed_beside(&db, &t, |b| {
        b.insert(&t, &row(40)).unwrap();
        newer = Some(b.analyze(&t).unwrap());
    });
    let newer = newer.unwrap();
    assert_eq!(found.rows(), 4);
    assert_eq!(newer.rows(), 5);
    assert_eq!(head_statistics(&db, "t"), Some(newer));
    assert!(head_log(&db).is_empty(), "{:?}", head_log(&db));

    // The head dropped the table: nothing refused, nothing kept.
    let (_c, _magoi, db) = setup_tables("tables_stats_beside_drop");
    let (t, _) = analysed_table(&db);
    analysed_beside(&db, &t, |b| b.drop_table("t").unwrap());
    assert!(raw_record(&db, &t).is_empty());
    assert!(head_log(&db).is_empty(), "{:?}", head_log(&db));
    assert_eq!(db.view().unwrap().table("t").unwrap(), None);
}

#[test]
fn a_table_created_and_analysed_in_one_transaction_merges_off_the_head() {
    let (_c, _magoi, db) = setup_tables("tables_stats_created");
    let (t, _) = analysed_table(&db);
    let mut a = db.begin().unwrap();
    let n = a
        .create_table(&TableDef {
            name: "n",
            columns: &two_columns(),
            indexes: &[Index::new("n_name", &["name"])],
        })
        .unwrap();
    for k in 0..3 {
        a.insert(&n, &row(k)).unwrap();
    }
    let found = a.analyze(&n).unwrap();
    assert_eq!(found.values("n_name"), Some(&[2][..]));
    let mut b = db.begin().unwrap();
    b.insert(&t, &row(50)).unwrap();
    let hb = b.commit().unwrap();
    let ha = a.commit().unwrap();
    assert_eq!(ha.index, hb.index + 1);
    assert_eq!(head_statistics(&db, "n"), Some(found));
    assert!(head_log(&db).contains(&LogEntry::Stats { table: n.id() }));
}

#[test]
fn a_stats_entry_after_a_table_entry_is_a_violation() {
    let (_c, _magoi, db) = setup_tables("tables_stats_out_of_place");
    let (t, _) = analysed_table(&db);
    let mut bare = db.partition().begin().unwrap();
    let base = bare.base().index;
    // Move the head with rows of the table.
    let mut other = db.begin().unwrap();
    other.insert(&t, &row(60)).unwrap();
    other.commit().unwrap();
    bare.put(
        stats_key(t.id()),
        &Kept {
            rows: 1,
            indexes: vec![],
        }
        .encode(),
    )
    .unwrap();
    let mut log = Log::new(LOG);
    for entry in [
        LogEntry::Table { table: t.id() },
        LogEntry::Stats { table: t.id() },
    ] {
        log.push(&mut bare, &entry).unwrap();
    }
    log.finish(&mut bare).unwrap();
    bare.put(STAMP, &base.to_le_bytes()).unwrap();
    assert_eq!(conflict(bare.commit()), Vec::<u8>::new());
}

/// An analysis in a transaction that builds an index on a table of its base (section 17's
/// unchecked point): no `BuildWithRows`, since it writes no row; the new index has its
/// entry; and the commit goes through, on the head and off it beside rows of another table.
#[test]
fn an_analysis_beside_a_build() {
    let (_c, _magoi, db) = setup_tables("tables_stats_build");
    let (t, _) = analysed_table(&db);
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_index(&t, &Index::new("by_both", &["name", "k"]))
        .unwrap();
    let found = tx.analyze(&t).unwrap();
    assert_eq!(found.values("by_both"), Some(&[2, 4][..]));
    tx.commit().unwrap();
    assert_eq!(head_statistics(&db, "t"), Some(found));
    // Off the head: built and analysed, beside another table's rows.
    let mut tx = db.begin().unwrap();
    tx.create_table(&TableDef {
        name: "u",
        columns: &two_columns(),
        indexes: &[],
    })
    .unwrap();
    tx.commit().unwrap();
    let mut a = db.begin().unwrap();
    let t = a.table("t").unwrap().unwrap();
    let t = a
        .create_index(&t, &Index::new("by_name_k", &["k", "name"]))
        .unwrap();
    let found = a.analyze(&t).unwrap();
    let mut b = db.begin().unwrap();
    let u = b.table("u").unwrap().unwrap();
    b.insert(&u, &row(1)).unwrap();
    b.commit().unwrap();
    a.commit().unwrap();
    assert_eq!(head_statistics(&db, "t"), Some(found));
}
