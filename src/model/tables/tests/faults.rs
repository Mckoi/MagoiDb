//! The model test with faults (`docs/table-model-plan.md`, section 13): rounds of
//! clients that open transactions from one head, write rows of two tables at random,
//! by the single calls and in batches (inserts, updates and deletes, through a unique
//! index and an index that reads rows, with large values), and commit in a random order, while partition servers stop
//! and start, the primary among them, and now and then a commit ends in doubt and is
//! resumed. Each commit's answer is checked against a model in memory: an accepted
//! commit must have seen every row it wrote as the model has it (so the entry is a
//! serial run of the commits before it and this one), a serialization failure must name
//! a row another commit wrote since its base, and a constraint violation must be a key
//! the model already holds for another row. After every commit the head's rows,
//! versions and indexes are checked against the model.
//!
//! Some rounds have a client that alters a table instead (`docs/schema-change-plan.md`,
//! build step 7): it builds an index of a random form, drops the one it built, or adds
//! a column with a fill value. A build merged beside the round's row commits is caught
//! up, and the head's index is checked against the model's rows like the others; a row
//! client whose table an alter changed since its base is a serialization failure of the
//! table.
//!
//! A row client analyses a table too, now and then, by a generator of its own so that
//! the rest is drawn as before (`docs/sql-statistics-plan.md`, section 5): its commit
//! is answered as its rows are, never refused over the statistics, and after every
//! commit the head's statistics of each table are the last accepted analysis', where
//! none was accepted after its base, whatever row commits, builds and columns added
//! merged beside it.
//!
//! The merge runs with the cache of probed rows in some seeds and without it in others, and
//! the clients and the merge cut their chunks at the same limit or at two.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::time::Duration;

use super::support::{Sim, check_chunks, reference_cmp};
use crate::engine::{self, CommitRejection, Head};
use crate::model::named;
use crate::model::tables::merge::Tables;
use crate::model::tables::store::{CHUNK_MAX, DEFAULT_CHUNK_MAX};
use crate::model::tables::{
    self, Collations, Column, Db, Error, Index, Rejection, Statistics, Table, TableDef, Tx, Type,
    Value,
};
use crate::partition::Registry;
use crate::test_support::{Rng, client_cluster_with, client_partition, client_settings};

fn columns() -> Vec<Column> {
    vec![
        Column::new("k", Type::Integer),
        Column::new("name", Type::Text).collate("nocase"),
        Column::new("data", Type::Blob),
    ]
}

/// The indexes of the table `table`, each named for its columns after the table's
/// name: an index's name is unique in the partition.
fn indexes(table: &str) -> Vec<Index> {
    vec![
        Index::new(format!("{table}_k"), &["k"]).unique(),
        Index::new(format!("{table}_name"), &["name"]),
        Index::new(format!("{table}_name_k"), &["name", "k"]).with_prefix(),
    ]
}

/// The name of the extra index of the table `table`.
fn extra_name(table: &str) -> String {
    format!("{table}_extra")
}

/// The forms of index an altering client builds on `table`, each named
/// [`extra_name`]: on columns of the base, by their positions, in the index's order.
fn extra(form: u64, table: &str) -> (Index, Vec<usize>) {
    let name = extra_name(table);
    match form {
        0 => (Index::new(name, &["name"]).with_prefix(), vec![1]),
        1 => (Index::new(name, &["data"]).with_prefix(), vec![2]),
        2 => (Index::new(name, &["data", "k"]), vec![2, 0]),
        _ => (Index::new(name, &["k"]).without_prefix(), vec![0]),
    }
}

/// A row as the model holds it.
#[derive(Debug, Clone, PartialEq)]
struct Row {
    version: u32,
    values: Vec<Value>,
}

type Model = Vec<BTreeMap<u64, Row>>;

/// What the model knows of each table's schema besides its first columns: the columns
/// added, and the extra index, as its columns' positions.
#[derive(Debug, Clone, Default)]
struct Schema {
    added: usize,
    extra: Option<Vec<usize>>,
}

/// What a transaction did to one row: the version it saw (`None` for an insert), and
/// the row's values after (`None` if it is gone).
type Touched = BTreeMap<(usize, u64), (Option<u32>, Option<Vec<Value>>)>;

/// What a client did: wrote rows, or changed a table's schema.
#[derive(Debug, Clone)]
enum Work {
    Rows(Touched),
    /// Built the extra index of these columns' positions.
    Build(usize, Vec<usize>),
    /// Dropped the extra index.
    DropExtra(usize),
    /// Added a column with this fill value.
    AddColumn(usize, Value),
}

/// The first columns' values, and one for each added column.
fn random_values(rng: &mut Rng, added: usize) -> Vec<Value> {
    let names = ["a", "B", "b", "c", "dd", "E"];
    let mut values = vec![
        if rng.one_in(6) {
            Value::Null
        } else {
            Value::Integer(rng.below(12) as i64)
        },
        Value::text(names[rng.below(names.len() as u64) as usize]),
        match rng.below(4) {
            0 => Value::Null,
            1 => Value::blob(vec![rng.next() as u8; 300]),
            _ => Value::blob(vec![rng.next() as u8; 3]),
        },
    ];
    values.extend((0..added).map(|_| {
        if rng.one_in(3) {
            Value::Null
        } else {
            Value::Integer(rng.below(100) as i64)
        }
    }));
    values
}

/// The version `tx` sees of a row.
fn version(tx: &Tx<Sim>, table: &Table, row: u64) -> u32 {
    table.shape().get(tx, row).unwrap().unwrap().version
}

/// One to three random calls; refusals at the call (a unique key the transaction's tree
/// holds) are left out, as an application would.
fn client(tx: &mut Tx<Sim>, tables: &[Table], schemas: &[Schema], rng: &mut Rng) -> Touched {
    let mut touched = Touched::new();
    for _ in 0..1 + rng.below(3) {
        let which = rng.below(tables.len() as u64) as usize;
        let t = &tables[which];
        let rows: Vec<u64> = tx.rows(t, 0).unwrap().map(|r| r.unwrap().0).collect();
        if rng.one_in(4) {
            batch_client(tx, t, which, &schemas[which], &rows, rng, &mut touched);
            continue;
        }
        let pick = (!rows.is_empty()).then(|| rows[rng.below(rows.len() as u64) as usize]);
        match (rng.below(4), pick) {
            (0, _) | (_, None) => {
                let values = random_values(rng, schemas[which].added);
                match tx.insert(t, &values) {
                    Ok(row) => {
                        touched.insert((which, row), (None, Some(values)));
                    }
                    Err(err) => assert!(
                        matches!(tables::Error::of(&err), Some(Error::Duplicate { .. })),
                        "{err:?}"
                    ),
                }
            }
            (1, Some(row)) => {
                let seen = version(tx, t, row);
                assert!(tx.delete(t, row).unwrap());
                let entry = touched.entry((which, row)).or_insert((Some(seen), None));
                entry.1 = None;
            }
            (_, Some(row)) => {
                let seen = version(tx, t, row);
                let new = random_values(rng, 0);
                let names = ["k", "name", "data"];
                let changes: Vec<(&str, Value)> = names
                    .iter()
                    .zip(new)
                    .filter(|_| rng.one_in(2))
                    .map(|(n, v)| (*n, v))
                    .collect();
                match tx.update(t, row, &changes) {
                    Ok(()) => {
                        let after = tx.get(t, row).unwrap();
                        let entry = touched.entry((which, row)).or_insert((Some(seen), None));
                        entry.1 = after;
                    }
                    Err(err) => assert!(
                        matches!(tables::Error::of(&err), Some(Error::Duplicate { .. })),
                        "{err:?}"
                    ),
                }
            }
        }
    }
    touched
}

/// One random batch call on table `which`: `insert_rows` of up to three rows, or
/// `update_rows` or `delete_rows` of up to two; a refusal of a unique key (held, or
/// taken twice in the batch) is left out, as an application would.
fn batch_client(
    tx: &mut Tx<Sim>,
    t: &Table,
    which: usize,
    schema: &Schema,
    rows: &[u64],
    rng: &mut Rng,
    touched: &mut Touched,
) {
    let mut picked = rows.to_vec();
    for i in (1..picked.len()).rev() {
        picked.swap(i, rng.below(i as u64 + 1) as usize);
    }
    picked.truncate(1 + rng.below(2) as usize);
    let refused = |err: &engine::Error| {
        assert!(
            matches!(
                tables::Error::of(err),
                Some(Error::Duplicate { .. } | Error::DuplicateRows { .. })
            ),
            "{err:?}"
        )
    };
    match rng.below(3) {
        0 => {
            let new: Vec<Vec<Value>> = (0..1 + rng.below(3))
                .map(|_| random_values(rng, schema.added))
                .collect();
            match tx.insert_rows(t, &new) {
                Ok(ids) => {
                    for (row, values) in ids.into_iter().zip(new) {
                        touched.insert((which, row), (None, Some(values)));
                    }
                }
                Err(err) => refused(&err),
            }
        }
        1 => {
            let seen: Vec<u32> = picked.iter().map(|&row| version(tx, t, row)).collect();
            let names = ["k", "name", "data"];
            let columns: Vec<usize> = (0..names.len()).filter(|_| rng.one_in(2)).collect();
            let batch: Vec<(u64, Vec<Value>)> = picked
                .iter()
                .map(|&row| {
                    let new = random_values(rng, 0);
                    (row, columns.iter().map(|&c| new[c].clone()).collect())
                })
                .collect();
            let names: Vec<&str> = columns.iter().map(|&c| names[c]).collect();
            match tx.update_rows(t, &names, &batch) {
                Ok(()) => {
                    for (&row, seen) in picked.iter().zip(seen) {
                        let after = tx.get(t, row).unwrap();
                        let entry = touched.entry((which, row)).or_insert((Some(seen), None));
                        entry.1 = after;
                    }
                }
                Err(err) => refused(&err),
            }
        }
        _ => {
            let seen: Vec<u32> = picked.iter().map(|&row| version(tx, t, row)).collect();
            tx.delete_rows(t, &picked).unwrap();
            for (&row, seen) in picked.iter().zip(seen) {
                let entry = touched.entry((which, row)).or_insert((Some(seen), None));
                entry.1 = None;
            }
        }
    }
}

/// A change of schema to one table, at random: a build of the extra index if the table
/// has none, otherwise its drop or a column added.
fn alter(tx: &mut Tx<Sim>, tables: &[Table], schemas: &[Schema], rng: &mut Rng) -> Work {
    let which = rng.below(tables.len() as u64) as usize;
    let t = &tables[which];
    match (&schemas[which].extra, rng.below(3)) {
        (_, 0) => {
            let fill = if rng.one_in(2) {
                Value::Null
            } else {
                Value::Integer(rng.below(100) as i64)
            };
            let name = format!("x{}", schemas[which].added);
            tx.add_column(t, &Column::new(name, Type::Integer), &fill)
                .unwrap();
            Work::AddColumn(which, fill)
        }
        (None, _) => {
            let (index, positions) = extra(rng.below(4), t.name());
            tx.create_index(t, &index).unwrap();
            Work::Build(which, positions)
        }
        (Some(_), _) => {
            tx.drop_index(t, &extra_name(t.name())).unwrap();
            Work::DropExtra(which)
        }
    }
}

/// Whether the model holds every touched row as the transaction saw it.
fn fits(model: &Model, touched: &Touched) -> bool {
    touched
        .iter()
        .all(|(&(t, row), &(seen, _))| model[t].get(&row).map(|r| r.version) == seen)
}

fn apply(model: &mut Model, touched: &Touched) {
    for (&(t, row), (seen, after)) in touched {
        match after {
            Some(values) => {
                let version = seen.map_or(1, |v| v + 1);
                model[t].insert(
                    row,
                    Row {
                        version,
                        values: values.clone(),
                    },
                );
            }
            None => {
                model[t].remove(&row);
            }
        }
    }
}

/// Whether two rows of one table of `model` hold one key `k`. NULLs are equal to no
/// other key.
fn duplicate_k(model: &Model) -> bool {
    model.iter().any(|rows| {
        let mut ks: Vec<&Value> = rows
            .values()
            .map(|r| &r.values[0])
            .filter(|k| !k.is_null())
            .collect();
        let n = ks.len();
        ks.sort_by(|a, b| reference_cmp(false, a, b));
        ks.dedup();
        ks.len() != n
    })
}

/// How two rows compare in an index of the columns at `positions`, `name` (position
/// 1) by its `nocase` collation.
fn by(positions: &[usize], a: &Row, b: &Row) -> Ordering {
    for &p in positions {
        let ord = reference_cmp(p == 1, &a.values[p], &b.values[p]);
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

/// Checks the head against the model: every row, once and in order, in chunks of at most
/// `chunk_max` bytes, its version, and every index in order.
fn check(
    db: &Db<Sim>,
    head: Head,
    model: &Model,
    schemas: &[Schema],
    stats: &[Option<Statistics>],
    chunk_max: usize,
    context: &str,
) {
    let view = db.view_at(head.index).unwrap();
    for (((name, rows), schema), want) in ["a", "b"].iter().zip(model).zip(schemas).zip(stats) {
        let t = view.table(name).unwrap().unwrap();
        // The last accepted analysis' statistics: the three first indexes, which no
        // client drops, as it found them; the extra index's as it found them, or none
        // where it was built or dropped since.
        let got = view.statistics(&t).unwrap();
        assert_eq!(
            got.is_some(),
            want.is_some(),
            "{context}: {name}'s statistics"
        );
        if let (Some(got), Some(want)) = (got, want) {
            assert_eq!(got.rows(), want.rows(), "{context}: {name}'s statistics");
            for index in [
                format!("{name}_k"),
                format!("{name}_name"),
                format!("{name}_name_k"),
            ] {
                assert_eq!(
                    got.values(&index),
                    want.values(&index),
                    "{context}: {index}"
                );
            }
            let extra = extra_name(name);
            assert!(
                got.values(&extra).is_none() || got.values(&extra) == want.values(&extra),
                "{context}: {extra}"
            );
        }
        // As lists, so that a row held by two chunks is seen.
        let got: Vec<(u64, Vec<Value>)> = view.rows(&t, 0).unwrap().map(Result::unwrap).collect();
        let want: Vec<(u64, Vec<Value>)> =
            rows.iter().map(|(&id, r)| (id, r.values.clone())).collect();
        assert_eq!(got, want, "{context}: table {}", t.name());
        let held: Vec<u64> = (check_chunks(&view, t.id(), chunk_max).into_iter())
            .flat_map(|(_, ids)| ids)
            .collect();
        assert!(held.iter().eq(rows.keys()), "{context}: {held:?}");
        for (&id, r) in rows {
            let v = t.shape().get(&view, id).unwrap().unwrap().version;
            assert_eq!(v, r.version, "{context}: row {id} of {}", t.name());
        }
        let mut orders: Vec<(String, Vec<usize>)> = vec![
            (format!("{name}_k"), vec![0]),
            (format!("{name}_name"), vec![1]),
            (format!("{name}_name_k"), vec![1, 0]),
        ];
        if let Some(positions) = &schema.extra {
            orders.push((extra_name(name), positions.clone()));
        }
        assert_eq!(t.indexes().count(), orders.len(), "{context}");
        for (index, positions) in orders {
            let mut ids: Vec<u64> = rows.keys().copied().collect();
            ids.sort_by(|a, b| by(&positions, &rows[a], &rows[b]).then(a.cmp(b)));
            let found: Vec<u64> = view
                .index_from(&t, &index, &[])
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert_eq!(found, ids, "{context}: index {index} of {}", t.name());
        }
    }
}

/// What became of a commit, from the model's side.
#[derive(Debug, Default)]
struct Counts {
    accepted: u64,
    merged: u64,
    serialization: u64,
    constraint: u64,
    too_old: u64,
    in_doubt: u64,
    alters: u64,
    builds_merged: u64,
    /// Analyses accepted, taken off the head, and left for a newer one the head had.
    analyses: u64,
    analyses_merged: u64,
    analyses_lost: u64,
}

/// Checks a row commit's answer against the model, and applies an accepted one.
/// `altered` says which tables an alter changed since the commit's base.
#[allow(clippy::too_many_arguments)]
fn settle(
    model: &mut Model,
    counts: &mut Counts,
    touched: &Touched,
    altered: &[bool],
    base: Head,
    result: Result<Head, engine::Error>,
    context: &str,
) {
    match result {
        Ok(head) => {
            assert!(
                fits(model, touched),
                "{context}: accepted, but a row it wrote had moved"
            );
            assert!(
                !touched.keys().any(|&(t, _)| altered[t]),
                "{context}: accepted beside an alter of its table"
            );
            apply(model, touched);
            assert!(!duplicate_k(model), "{context}: accepted a duplicate key");
            counts.accepted += 1;
            counts.merged += u64::from(head.index > base.index + 1);
        }
        Err(err) => match (Rejection::of(&err), &err) {
            (Some(Rejection::Serialization { table, row: 0 }), _) => {
                // The table's schema, which an alter changed since.
                let t = model_table(table);
                assert!(
                    altered[t] && touched.keys().any(|&(w, _)| w == t),
                    "{context}: refused for table {table}, which no alter changed"
                );
                counts.serialization += 1;
            }
            (Some(Rejection::Serialization { table, row }), _) => {
                // A row it wrote that the model has moved since.
                let t = model_table(table);
                assert!(
                    touched.get(&(t, row)).is_some_and(|&(seen, _)| {
                        model[t].get(&row).map(|r| r.version) != seen
                    }),
                    "{context}: refused for row {row} of table {table}, which had not moved"
                );
                counts.serialization += 1;
            }
            (Some(Rejection::Constraint { table, index, row }), _) => {
                let t = model_table(table);
                assert!(touched.contains_key(&(t, row)), "{context}");
                // The unique index is `k`, id 1, and the row's new key is held by
                // another row of its table in the model.
                assert_eq!(index, 1, "{context}");
                let key = touched[&(t, row)].1.as_ref().expect("a row put in")[0].clone();
                assert!(
                    !key.is_null()
                        && model[t].iter().any(|(&id, r)| id != row
                            && r.values[0] == key
                            && !touched.get(&(t, id)).is_some_and(|(_, after)| {
                                after.as_ref().map(|v| &v[0]) != Some(&key)
                            })),
                    "{context}: row {row}'s key {key:?} is held by no other row"
                );
                assert!(
                    fits(model, touched),
                    "{context}: a constraint, but rows had moved"
                );
                let mut after = model.clone();
                apply(&mut after, touched);
                assert!(
                    duplicate_k(&after),
                    "{context}: a constraint with no duplicate"
                );
                counts.constraint += 1;
            }
            (
                None,
                engine::Error::Rejected {
                    reason: CommitRejection::BaseTooOld,
                    ..
                },
            ) => counts.too_old += 1,
            _ => panic!("{context}: {err:?}"),
        },
    }
}

/// Checks an alter's answer, and applies an accepted one to the model: the round's
/// one alter merges beside the row commits before it.
fn settle_alter(
    model: &mut Model,
    schemas: &mut [Schema],
    counts: &mut Counts,
    work: &Work,
    base: Head,
    result: Result<Head, engine::Error>,
    context: &str,
) {
    match result {
        Ok(head) => {
            counts.alters += 1;
            match work {
                Work::Build(t, positions) => {
                    schemas[*t].extra = Some(positions.clone());
                    counts.builds_merged += u64::from(head.index > base.index + 1);
                }
                Work::DropExtra(t) => schemas[*t].extra = None,
                Work::AddColumn(t, fill) => {
                    schemas[*t].added += 1;
                    for row in model[*t].values_mut() {
                        row.values.push(fill.clone());
                    }
                }
                Work::Rows(_) => unreachable!("an alter"),
            }
        }
        Err(engine::Error::Rejected {
            reason: CommitRejection::BaseTooOld,
            ..
        }) => counts.too_old += 1,
        Err(err) => panic!("{context}: an alter refused: {err:?}"),
    }
}

/// The model's table of a table id: the two tables are made first, as ids 1 and 2.
fn model_table(id: u32) -> usize {
    assert!((1..=2).contains(&id), "table {id}");
    id as usize - 1
}

/// `handle_max` is where the clients' writes cut a chunk, and `merge_max` where the merge's do.
fn run(seed: u64, probe_cache: bool, handle_max: usize, merge_max: usize) -> Counts {
    let mut registry = Registry::new();
    crate::model::register::<named::Named>(&mut registry);
    Tables::new(Collations::new())
        .with_probe_cache(probe_cache)
        .with_chunk_max(merge_max)
        .register(&mut registry);
    let c = client_cluster_with(&format!("tables_faults_{seed}"), |c| c.registry = registry);
    let mut settings = client_settings();
    settings.partition_client.commit_timeout = Duration::from_secs(2);
    let engine = c.engine(settings);
    let db = Db::new(&client_partition(&engine, "db", tables::KIND)).unwrap();
    let db = db.with_chunk_max(handle_max);
    let longest = handle_max.max(merge_max);
    let cols = columns();
    let mut tx = db.begin().unwrap();
    let mut rng = Rng::new(seed);
    let mut model: Model = vec![BTreeMap::new(), BTreeMap::new()];
    let mut schemas = vec![Schema::default(), Schema::default()];
    for (i, name) in ["a", "b"].into_iter().enumerate() {
        let rows: Vec<Vec<Value>> = (0..6)
            .map(|k| {
                let mut v = random_values(&mut rng, 0);
                v[0] = Value::Integer(k);
                v
            })
            .collect();
        for (id, values) in (1..).zip(&rows) {
            model[i].insert(
                id,
                Row {
                    version: 1,
                    values: values.clone(),
                },
            );
        }
        tx.load_table(
            &TableDef {
                name,
                columns: &cols,
                indexes: &indexes(name),
            },
            rows,
        )
        .unwrap();
    }
    tx.commit().unwrap();
    let mut counts = Counts::default();
    let mut down: Option<usize> = None;
    // The analyses, drawn apart from the rest: the last accepted of each table, and the
    // head it was committed at.
    let mut analyses = Rng::new(seed.wrapping_mul(7919).wrapping_add(17));
    let mut stats: Vec<Option<Statistics>> = vec![None, None];
    let mut last_analysis = [0u64; 2];
    for round in 0..25 {
        // The tables as the head has them, and ids for the round, while every
        // partition server it needs is up.
        let view = db.view().unwrap();
        let tables: Vec<Table> = ["a", "b"]
            .iter()
            .map(|name| view.table(name).unwrap().unwrap())
            .collect();
        drop(view);
        for t in &tables {
            db.reserve_ids(t, 12).unwrap();
        }
        let clients = 2 + rng.below(3) as usize;
        // One round in three has a client that alters.
        let altering = rng.one_in(3).then(|| rng.below(clients as u64) as usize);
        type Analysed = Option<(usize, Statistics)>;
        let mut txs: Vec<(Tx<Sim>, Work, Analysed)> = (0..clients)
            .map(|i| {
                let mut tx = db.begin().unwrap();
                let work = if altering == Some(i) {
                    alter(&mut tx, &tables, &schemas, &mut rng)
                } else {
                    Work::Rows(client(&mut tx, &tables, &schemas, &mut rng))
                };
                let analysed = (altering != Some(i) && analyses.one_in(3)).then(|| {
                    let t = analyses.below(2) as usize;
                    (t, tx.analyze(&tables[t]).unwrap())
                });
                (tx, work, analysed)
            })
            .collect();
        let mut altered = [false, false];
        while !txs.is_empty() {
            let (tx, work, analysed) = txs.swap_remove(rng.below(txs.len() as u64) as usize);
            let context = format!("seed {seed} round {round}");
            // A fault before the commit: a partition server stops or starts again
            // (the primary, one time in three); or the majority is lost, so that the
            // commit ends in doubt, and is resumed once it is back.
            if let Some(i) = down
                && rng.one_in(2)
            {
                c.start_partition_server(i);
                down = None;
            } else if down.is_none() && rng.one_in(4) {
                let i = rng.below(3) as usize;
                c.stop_partition_server(i);
                down = Some(i);
            }
            let lose_majority = down.is_none() && rng.one_in(10);
            if lose_majority {
                c.stop_partition_server(0);
                c.stop_partition_server(1);
            }
            let base = tx.base();
            let mut result = tx.commit();
            if lose_majority {
                c.start_partition_server(0);
                c.start_partition_server(1);
            }
            if let Err(engine::Error::InDoubt(pending)) = result {
                counts.in_doubt += 1;
                if let Some(i) = down.take() {
                    c.start_partition_server(i);
                }
                c.network.run_for(Duration::from_secs(1));
                result = db.partition().resume(pending);
            }
            let accepted = result.as_ref().ok().copied();
            let wrote = match &work {
                Work::Rows(touched) => {
                    let wrote = !touched.is_empty();
                    settle(
                        &mut model,
                        &mut counts,
                        touched,
                        &altered,
                        base,
                        result,
                        &context,
                    );
                    wrote
                }
                Work::Build(t, _) | Work::DropExtra(t) | Work::AddColumn(t, _) => {
                    let ok = result.is_ok();
                    settle_alter(
                        &mut model,
                        &mut schemas,
                        &mut counts,
                        &work,
                        base,
                        result,
                        &context,
                    );
                    altered[*t] |= ok;
                    true
                }
            };
            let analysed = match (accepted, analysed) {
                (Some(head), Some((t, found))) => {
                    counts.analyses += 1;
                    if last_analysis[t] > base.index {
                        // The head analysed the table since: its record stays.
                        counts.analyses_lost += 1;
                    } else {
                        counts.analyses_merged += u64::from(head.index > base.index + 1);
                        stats[t] = Some(found);
                        last_analysis[t] = head.index;
                    }
                    true
                }
                _ => false,
            };
            if wrote || analysed {
                let head = db.view().unwrap().head();
                check(&db, head, &model, &schemas, &stats, longest, &context);
            }
        }
    }
    if let Some(i) = down {
        c.start_partition_server(i);
    }
    counts
}

#[test]
fn clients_on_tables_with_faults_against_a_model() {
    let mut totals = Counts::default();
    // Two runs with chunks of a row or two, one with them as outside the tests, and two where
    // the clients and the merge cut at different limits.
    for (seed, cache, handle, merge) in [
        (1, false, DEFAULT_CHUNK_MAX, DEFAULT_CHUNK_MAX),
        (2, true, DEFAULT_CHUNK_MAX, DEFAULT_CHUNK_MAX),
        (3, false, CHUNK_MAX, CHUNK_MAX),
        (4, true, CHUNK_MAX, DEFAULT_CHUNK_MAX),
        (5, false, DEFAULT_CHUNK_MAX, CHUNK_MAX),
    ] {
        let counts = run(seed, cache, handle, merge);
        eprintln!("seed {seed}, probe cache {cache}, chunks of {handle} and {merge}: {counts:?}");
        totals.accepted += counts.accepted;
        totals.merged += counts.merged;
        totals.serialization += counts.serialization;
        totals.constraint += counts.constraint;
        totals.in_doubt += counts.in_doubt;
        totals.alters += counts.alters;
        totals.builds_merged += counts.builds_merged;
        totals.analyses += counts.analyses;
        totals.analyses_merged += counts.analyses_merged;
        totals.analyses_lost += counts.analyses_lost;
    }
    // The test is worth its time only if each answer came up.
    assert!(totals.merged > 10, "{totals:?}");
    assert!(totals.serialization > 3, "{totals:?}");
    assert!(totals.constraint > 0, "{totals:?}");
    assert!(totals.in_doubt > 0, "{totals:?}");
    assert!(totals.alters > 5, "{totals:?}");
    assert!(totals.builds_merged > 0, "{totals:?}");
    assert!(totals.analyses_merged > 3, "{totals:?}");
    assert!(totals.analyses_lost > 0, "{totals:?}");
}
