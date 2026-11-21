//! The model test with faults (`docs/table-model-plan.md`, section 13): rounds of
//! clients that open transactions from one head, write rows of two tables at random
//! (inserts, updates and deletes, through a unique index and an index that reads rows,
//! with large values), and commit in a random order, while partition servers stop
//! and start, the primary among them, and now and then a commit ends in doubt and is
//! resumed. Each commit's answer is checked against a model in memory: an accepted
//! commit must have seen every row it wrote as the model has it (so the entry is a
//! serial run of the commits before it and this one), a serialization failure must name
//! a row another commit wrote since its base, and a constraint violation must be a key
//! the model already holds for another row. After every commit the head's rows,
//! versions and indexes are checked against the model.
//!
//! The merge runs with the cache of probed rows in one seed and without it in the other.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::time::Duration;

use super::support::{Sim, reference_cmp};
use crate::magoi::{self, CommitRejection, Head};
use crate::model::named;
use crate::model::tables::merge::Tables;
use crate::model::tables::{
    self, Collations, Column, Db, Error, Index, Rejection, Table, TableDef, Tx, Type, Value,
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

fn indexes() -> Vec<Index> {
    vec![
        Index::new("k", &["k"]).unique(),
        Index::new("name", &["name"]),
        Index::new("name_k", &["name", "k"]).with_prefix(),
    ]
}

/// A row as the model holds it.
#[derive(Debug, Clone, PartialEq)]
struct Row {
    version: u32,
    values: Vec<Value>,
}

type Model = Vec<BTreeMap<u64, Row>>;

/// What a transaction did to one row: the version it saw (`None` for an insert), and
/// the row's values after (`None` if it is gone).
type Touched = BTreeMap<(usize, u64), (Option<u32>, Option<Vec<Value>>)>;

fn random_values(rng: &mut Rng) -> Vec<Value> {
    let names = ["a", "B", "b", "c", "dd", "E"];
    vec![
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
    ]
}

/// The version `tx` sees of a row.
fn version(tx: &Tx<Sim>, table: &Table, row: u64) -> u32 {
    table.shape().get(tx, row).unwrap().unwrap().version
}

/// One to three random calls; refusals at the call (a unique key the transaction's tree
/// holds) are left out, as an application would.
fn client(tx: &mut Tx<Sim>, tables: &[Table], rng: &mut Rng) -> Touched {
    let mut touched = Touched::new();
    for _ in 0..1 + rng.below(3) {
        let which = rng.below(tables.len() as u64) as usize;
        let t = &tables[which];
        let rows: Vec<u64> = tx.rows(t, 0).unwrap().map(|r| r.unwrap().0).collect();
        let pick = (!rows.is_empty()).then(|| rows[rng.below(rows.len() as u64) as usize]);
        match (rng.below(4), pick) {
            (0, _) | (_, None) => {
                let values = random_values(rng);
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
                let new = random_values(rng);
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

/// Checks the head against the model: every row, its version, and both indexes in
/// order.
fn check(db: &Db<Sim>, head: Head, tables: &[Table], model: &Model, context: &str) {
    let view = db.view_at(head.index).unwrap();
    for (t, rows) in tables.iter().zip(model) {
        let got: BTreeMap<u64, Vec<Value>> = view.rows(t, 0).unwrap().map(Result::unwrap).collect();
        let want: BTreeMap<u64, Vec<Value>> =
            rows.iter().map(|(&id, r)| (id, r.values.clone())).collect();
        assert_eq!(got, want, "{context}: table {}", t.name());
        for (&id, r) in rows {
            let v = t.shape().get(&view, id).unwrap().unwrap().version;
            assert_eq!(v, r.version, "{context}: row {id} of {}", t.name());
        }
        let k = |a: &Row, b: &Row| reference_cmp(false, &a.values[0], &b.values[0]);
        let name = |a: &Row, b: &Row| reference_cmp(true, &a.values[1], &b.values[1]);
        type Order<'a> = Box<dyn Fn(&Row, &Row) -> Ordering + 'a>;
        let orders: [(&str, Order); 3] = [
            ("k", Box::new(k)),
            ("name", Box::new(name)),
            ("name_k", Box::new(move |a, b| name(a, b).then(k(a, b)))),
        ];
        for (index, order) in orders {
            let mut ids: Vec<u64> = rows.keys().copied().collect();
            ids.sort_by(|a, b| order(&rows[a], &rows[b]).then(a.cmp(b)));
            let found: Vec<u64> = view
                .index_from(t, index, &[])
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
}

/// Checks a commit's answer against the model, and applies an accepted one.
fn settle(
    model: &mut Model,
    counts: &mut Counts,
    touched: &Touched,
    base: Head,
    result: Result<Head, magoi::Error>,
    context: &str,
) {
    match result {
        Ok(head) => {
            assert!(
                fits(model, touched),
                "{context}: accepted, but a row it wrote had moved"
            );
            apply(model, touched);
            assert!(!duplicate_k(model), "{context}: accepted a duplicate key");
            counts.accepted += 1;
            counts.merged += u64::from(head.index > base.index + 1);
        }
        Err(err) => match (Rejection::of(&err), &err) {
            (Some(Rejection::Serialization { table, row }), _) => {
                // A row it wrote that the model has moved since (or, for row 0, the
                // table; neither commit here changes a schema).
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
                magoi::Error::Rejected {
                    reason: CommitRejection::BaseTooOld,
                    ..
                },
            ) => counts.too_old += 1,
            _ => panic!("{context}: {err:?}"),
        },
    }
}

/// The model's table of a table id: the two tables are made first, as ids 1 and 2.
fn model_table(id: u32) -> usize {
    assert!((1..=2).contains(&id), "table {id}");
    id as usize - 1
}

fn run(seed: u64, probe_cache: bool) -> Counts {
    let mut registry = Registry::new();
    crate::model::register::<named::Named>(&mut registry);
    Tables::new(Collations::new())
        .with_probe_cache(probe_cache)
        .register(&mut registry);
    let c = client_cluster_with(&format!("tables_faults_{seed}"), |c| c.registry = registry);
    let mut settings = client_settings();
    settings.partition_client.commit_timeout = Duration::from_secs(2);
    let magoi = c.magoi(settings);
    let db = Db::new(&client_partition(&magoi, "db", tables::KIND)).unwrap();
    let cols = columns();
    let idx = indexes();
    let mut tx = db.begin().unwrap();
    let mut rng = Rng::new(seed);
    let mut model: Model = vec![BTreeMap::new(), BTreeMap::new()];
    let mut tables = Vec::new();
    for (i, name) in ["a", "b"].into_iter().enumerate() {
        let rows: Vec<Vec<Value>> = (0..6)
            .map(|k| {
                let mut v = random_values(&mut rng);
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
        let t = tx
            .load_table(
                &TableDef {
                    name,
                    columns: &cols,
                    indexes: &idx,
                },
                rows,
            )
            .unwrap();
        tables.push(t);
    }
    tx.commit().unwrap();
    let mut counts = Counts::default();
    let mut down: Option<usize> = None;
    for round in 0..25 {
        // Ids for the round, while every partition server it needs is up.
        for t in &tables {
            db.reserve_ids(t, 12).unwrap();
        }
        let clients = 2 + rng.below(3) as usize;
        let mut txs: Vec<(Tx<Sim>, Touched)> = (0..clients)
            .map(|_| {
                let mut tx = db.begin().unwrap();
                let touched = client(&mut tx, &tables, &mut rng);
                (tx, touched)
            })
            .collect();
        while !txs.is_empty() {
            let (tx, touched) = txs.swap_remove(rng.below(txs.len() as u64) as usize);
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
            if let Err(magoi::Error::InDoubt(pending)) = result {
                counts.in_doubt += 1;
                if let Some(i) = down.take() {
                    c.start_partition_server(i);
                }
                c.network.run_for(Duration::from_secs(1));
                result = db.partition().resume(pending);
            }
            settle(&mut model, &mut counts, &touched, base, result, &context);
            if !touched.is_empty() {
                let head = db.view().unwrap().head();
                check(&db, head, &tables, &model, &context);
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
    for (seed, cache) in [(1, false), (2, true)] {
        let counts = run(seed, cache);
        eprintln!("seed {seed}, probe cache {cache}: {counts:?}");
        totals.accepted += counts.accepted;
        totals.merged += counts.merged;
        totals.serialization += counts.serialization;
        totals.constraint += counts.constraint;
        totals.in_doubt += counts.in_doubt;
    }
    // The test is worth its time only if each answer came up.
    assert!(totals.merged > 10, "{totals:?}");
    assert!(totals.serialization > 3, "{totals:?}");
    assert!(totals.constraint > 0, "{totals:?}");
    assert!(totals.in_doubt > 0, "{totals:?}");
}
