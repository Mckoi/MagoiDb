//! The catch-up (`docs/schema-change-plan.md`, section 8, build step 6): an index built
//! beside commits that wrote its table's rows, brought in line with them in the merge.
//! Section 7's rows for it; the merged index against the one a build alone on the head
//! gives, byte for byte, after random commits, for both forms of slot and a unique
//! index; and the limits, each a serialization failure with nothing committed.

use std::collections::BTreeMap;
use std::io::Read;

use super::support::{Sim, conflict, serialization, value};
use crate::engine::{self, Engine, Snapshot};
use crate::model::named;
use crate::model::tables::merge::Tables;
use crate::model::tables::{
    self, Collations, Column, Db, Index, Rejection, Table, TableDef, Type, Value, index_key,
};
use crate::partition::Registry;
use crate::test_support::{
    Rng, SimCluster, client_cluster_with, client_partition, client_settings,
};

/// A cluster whose merge function has the catch-up limits given, and whose partition
/// servers send up to `max_between` roots. Bind all three, so that they drop in
/// reverse order.
fn setup(
    name: &str,
    limits: (usize, usize),
    max_between: usize,
) -> (SimCluster, Engine<Sim>, Db<Sim>) {
    let function = Tables::new(Collations::new()).with_catch_up_limits(limits.0, limits.1);
    setup_with(name, function, max_between)
}

/// A cluster whose merge function is `function`.
fn setup_with(
    name: &str,
    function: Tables,
    max_between: usize,
) -> (SimCluster, Engine<Sim>, Db<Sim>) {
    let mut registry = Registry::new();
    crate::model::register::<named::Named>(&mut registry);
    function.register(&mut registry);
    let c = client_cluster_with(name, |c| {
        c.registry = registry;
        c.partition_config.max_between = max_between;
    });
    let engine = c.engine(client_settings());
    let db = Db::new(&client_partition(&engine, "db", tables::KIND)).unwrap();
    (c, engine, db)
}

fn columns() -> Vec<Column> {
    vec![
        Column::new("k", Type::Integer),
        Column::new("name", Type::Text).collate("nocase"),
        Column::new("data", Type::Blob),
    ]
}

/// Table `t` of `rows`, with no index, and ids reserved.
fn table(db: &Db<Sim>, rows: &[Vec<Value>]) -> Table {
    let mut tx = db.begin().unwrap();
    let t = tx
        .load_table(
            &TableDef {
                name: "t",
                columns: &columns(),
                indexes: &[],
            },
            rows.to_vec(),
        )
        .unwrap();
    tx.commit().unwrap();
    db.reserve_ids(&t, 400).unwrap();
    t
}

fn row(k: i64, name: &str) -> Vec<Value> {
    vec![Value::Integer(k), Value::text(name), Value::Null]
}

/// The bytes of a record as `s` has it.
fn bytes(s: &impl Snapshot, key: crate::btree::RecordKey) -> Vec<u8> {
    let mut out = Vec::new();
    s.record(key).unwrap().read_to_end(&mut out).unwrap();
    out
}

/// The record that building `index` alone on the head gives, in a transaction that is
/// dropped.
fn built_alone(db: &Db<Sim>, index: &Index) -> Vec<u8> {
    let columns: Vec<&str> = index.columns().iter().map(String::as_str).collect();
    let mut alone = Index::new("alone", &columns);
    if index.is_unique() {
        alone = alone.unique();
    }
    alone = match index.has_prefix() {
        Some(true) => alone.with_prefix(),
        Some(false) => alone.without_prefix(),
        None => alone,
    };
    let mut tx = db.begin().unwrap();
    let t = tx.table("t").unwrap().unwrap();
    let t = tx.create_index(&t, &alone).unwrap();
    bytes(&tx, index_key(t.id(), id_of(&t, "alone")))
}

/// The id of the index named `name`.
fn id_of(t: &Table, name: &str) -> u16 {
    t.schema.index(name).unwrap().id
}

/// Section 7's rows for a build beside writers of its table: an insert is put in, an
/// update of the indexed column moves its row, a delete takes its row out, each merged
/// and the index the one a build alone on the head gives.
#[test]
fn a_build_merges_beside_writes_to_its_table() {
    let (_c, _magoi, db) = setup("tables_catch_up_rows", (512, 32), 4096);
    let rows: Vec<Vec<Value>> = ["d", "b", "e", "a", "c"]
        .iter()
        .enumerate()
        .map(|(i, n)| row(i as i64 * 10, n))
        .collect();
    table(&db, &rows);
    for (case, index) in [
        Index::new("by_name", &["name"]),
        Index::new("by_name_p", &["name"]).with_prefix(),
        Index::new("by_k", &["k"]),
        Index::new("by_name_k", &["name", "k"]),
    ]
    .into_iter()
    .enumerate()
    {
        let t = db.view().unwrap().table("t").unwrap().unwrap();
        let mut b = db.begin().unwrap();
        let built = b.create_index(&t, &index).unwrap();
        // Inserts, an update in the indexed columns and a delete, each its own commit.
        let mut a = db.begin().unwrap();
        a.insert(&t, &row(5 + case as i64, "bb")).unwrap();
        a.commit().unwrap();
        let mut a = db.begin().unwrap();
        a.update(&t, 1, &[("name", Value::text(format!("z{case}")))])
            .unwrap();
        a.update(&t, 2, &[("k", Value::Integer(-1 - case as i64))])
            .unwrap();
        a.commit().unwrap();
        let mut a = db.begin().unwrap();
        let gone = 3 + case as u64;
        assert!(a.delete(&t, gone).unwrap());
        a.commit().unwrap();
        let base = b.base();
        let head = b.commit().unwrap();
        assert!(head.index > base.index + 1, "merged");
        let raw = db.partition().view().unwrap();
        let id = id_of(&built, index.name());
        assert_eq!(
            bytes(&raw, index_key(t.id(), id)),
            built_alone(&db, &index),
            "{index:?}"
        );
        // And it reads as the rows are: the deleted row is not there.
        let view = db.view().unwrap();
        let t = view.table("t").unwrap().unwrap();
        let found: Vec<u64> = view
            .index_from(&t, index.name(), &[])
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(!found.contains(&gone));
        assert_eq!(
            found.len() as u64,
            view.index_len(&t, index.name()).unwrap()
        );
        let mut tx = db.begin().unwrap();
        let t = tx.drop_index(&t, index.name()).unwrap();
        let _ = t;
        tx.commit().unwrap();
    }
}

/// A unique index built while another commit inserted a row whose key another row
/// holds is a constraint violation of the index and that row; one built beside a
/// commit that removed a duplicate goes through.
#[test]
fn a_unique_build_beside_a_duplicate_is_a_constraint_violation() {
    let (_c, _magoi, db) = setup("tables_catch_up_unique", (512, 32), 4096);
    let t = table(&db, &[row(1, "a"), row(2, "b")]);
    let mut b = db.begin().unwrap();
    let built = b
        .create_index(&t, &Index::new("u", &["k"]).unique())
        .unwrap();
    let mut a = db.begin().unwrap();
    let dup = a.insert(&t, &row(2, "c")).unwrap();
    a.commit().unwrap();
    let detail = conflict(b.commit());
    assert_eq!(
        Rejection::decode(&detail),
        Some(Rejection::Constraint {
            table: t.id(),
            index: id_of(&built, "u"),
            row: dup,
        })
    );
    // Not worth another attempt.
    assert!(!tables::worth_another_attempt(
        &engine::CommitRejection::Conflict(detail)
    ));
    // The duplicate goes, beside the build, which then goes through.
    let mut b = db.begin().unwrap();
    assert!(matches!(
        tables::Error::of(
            &b.create_index(&t, &Index::new("u", &["k"]).unique())
                .unwrap_err()
        ),
        Some(tables::Error::Duplicate { .. })
    ));
    drop(b);
    let mut a = db.begin().unwrap();
    a.update(&t, dup, &[("k", Value::Integer(3))]).unwrap();
    a.commit().unwrap();
    // From the new head it builds, beside a swap of two keys, which the merge puts in
    // after taking both out.
    let mut b = db.begin().unwrap();
    b.create_index(&t, &Index::new("u", &["k"]).unique())
        .unwrap();
    let mut a = db.begin().unwrap();
    a.update(&t, 1, &[("k", Value::Integer(2))]).unwrap();
    a.update(&t, 2, &[("k", Value::Integer(1))]).unwrap();
    a.commit().unwrap();
    b.commit().unwrap();
    assert_eq!(
        bytes(
            &db.partition().view().unwrap(),
            index_key(
                t.id(),
                id_of(&db.view().unwrap().table("t").unwrap().unwrap(), "u")
            )
        ),
        built_alone(&db, &Index::new("u", &["k"]).unique())
    );
}

/// The catch-up against a serial run: an index built beside random inserts, updates
/// and deletes of its table, committed meanwhile and in several entries, is the one a
/// build alone on the head gives, byte for byte; a unique one that the rows break is a
/// constraint violation, and the head's rows then hold a duplicate key.
#[test]
fn the_catch_up_gives_what_a_build_on_the_head_gives() {
    let (_c, _magoi, db) = setup("tables_catch_up_serial", (10_000, 10_000), 4096);
    let mut rng = Rng::new(71);
    let names = ["a", "B", "b", "c", "dd", "E", "été"];
    let random = |rng: &mut Rng| -> Vec<Value> {
        vec![
            if rng.one_in(6) {
                Value::Null
            } else {
                Value::Integer(rng.below(400) as i64)
            },
            Value::text(names[rng.below(names.len() as u64) as usize]),
            if rng.one_in(3) {
                value(rng, Type::Blob, true)
            } else {
                Value::Null
            },
        ]
    };
    let rows: Vec<Vec<Value>> = (0..30).map(|_| random(&mut rng)).collect();
    let t = table(&db, &rows);
    let mut live: BTreeMap<u64, ()> = (1..=30).map(|r| (r, ())).collect();
    let indexes = [
        Index::new("k", &["k"]),
        Index::new("k_np", &["k"]).without_prefix(),
        Index::new("name", &["name"]),
        Index::new("name_p", &["name"]).with_prefix(),
        Index::new("data_p", &["data"]).with_prefix(),
        Index::new("name_k", &["name", "k"]).with_prefix(),
        Index::new("k_u", &["k"]).unique(),
    ];
    let (mut merged, mut refused) = (0, 0);
    for round in 0..21 {
        let index = &indexes[round % indexes.len()];
        let current = db.view().unwrap().table("t").unwrap().unwrap();
        let mut b = db.begin().unwrap();
        let built = match b.create_index(&current, index) {
            Ok(built) => built,
            // A unique key the base's rows already break.
            Err(err) => {
                assert!(matches!(
                    tables::Error::of(&err),
                    Some(tables::Error::Duplicate { .. })
                ));
                continue;
            }
        };
        for _ in 0..1 + rng.below(4) {
            let mut a = db.begin().unwrap();
            for _ in 0..1 + rng.below(5) {
                let pick = live
                    .keys()
                    .nth(rng.below(live.len() as u64) as usize)
                    .copied();
                match (rng.below(3), pick) {
                    (0, _) | (_, None) => {
                        let id = a.insert(&current, &random(&mut rng)).unwrap();
                        live.insert(id, ());
                    }
                    (1, Some(id)) => {
                        let values = random(&mut rng);
                        let names = ["k", "name", "data"];
                        let changes: Vec<(&str, Value)> = names
                            .iter()
                            .zip(values)
                            .filter(|_| rng.one_in(2))
                            .map(|(n, v)| (*n, v))
                            .collect();
                        a.update(&current, id, &changes).unwrap();
                    }
                    (_, Some(id)) => {
                        assert!(a.delete(&current, id).unwrap());
                        live.remove(&id);
                    }
                }
            }
            a.commit().unwrap();
        }
        let result = b.commit();
        let raw = db.partition().view().unwrap();
        match result {
            Ok(_) => {
                merged += 1;
                let id = id_of(&built, index.name());
                assert_eq!(
                    bytes(&raw, index_key(t.id(), id)),
                    built_alone(&db, index),
                    "round {round}: {index:?}"
                );
                let mut tx = db.begin().unwrap();
                let t = tx.table("t").unwrap().unwrap();
                tx.drop_index(&t, index.name()).unwrap();
                tx.commit().unwrap();
            }
            Err(err) => {
                assert!(index.is_unique(), "round {round}: {err:?}");
                assert!(matches!(
                    Rejection::of(&err),
                    Some(Rejection::Constraint { .. })
                ));
                // The head's rows break the key.
                let view = db.view().unwrap();
                let t = view.table("t").unwrap().unwrap();
                let mut ks: Vec<i64> = view
                    .rows(&t, 0)
                    .unwrap()
                    .filter_map(|r| match r.unwrap().1[0] {
                        Value::Integer(k) => Some(k),
                        _ => None,
                    })
                    .collect();
                let n = ks.len();
                ks.sort_unstable();
                ks.dedup();
                assert_ne!(ks.len(), n, "round {round}: a constraint with no duplicate");
                refused += 1;
            }
        }
    }
    eprintln!("catch-up against a serial run: {merged} merged, {refused} refused");
    assert!(merged >= 12, "{merged} merged");
}

/// Over a limit, a build is a serialization failure of its table, with nothing
/// committed, and goes through when built again from a later base: more changed rows
/// than the merge fixes, for each form of slot; and a partition that sends no roots,
/// for more entries between than it sends.
#[test]
fn a_build_over_a_limit_is_a_serialization_failure() {
    // Two changed rows at most with a prefix, one without; two entries between.
    let (_c, _magoi, db) = setup("tables_catch_up_limits", (2, 1), 2);
    let t = table(&db, &[row(1, "a"), row(2, "b"), row(3, "c")]);
    let attempt = |index: &Index, commits: &[&[u64]]| {
        let current = db.view().unwrap().table("t").unwrap().unwrap();
        let mut b = db.begin().unwrap();
        b.create_index(&current, index).unwrap();
        for rows in commits {
            let mut a = db.begin().unwrap();
            for &r in *rows {
                a.update(&current, r, &[("data", Value::blob(vec![r as u8]))])
                    .unwrap();
            }
            a.commit().unwrap();
        }
        let before = db.view().unwrap().head();
        let result = b.commit();
        (result, before)
    };
    let refused = |result: Result<engine::Head, engine::Error>, before: engine::Head| {
        assert_eq!(conflict(result), serialization(t.id(), 0));
        assert_eq!(db.view().unwrap().head(), before, "nothing committed");
    };
    // Prefix: two rows pass, three do not.
    let k = Index::new("k", &["k"]);
    let (ok, _) = attempt(&k, &[&[1, 2]]);
    ok.unwrap();
    let drop_index = |name: &str| {
        let mut tx = db.begin().unwrap();
        let t = tx.table("t").unwrap().unwrap();
        tx.drop_index(&t, name).unwrap();
        tx.commit().unwrap();
    };
    drop_index("k");
    let (over, before) = attempt(&k, &[&[1, 2, 3]]);
    refused(over, before);
    // A row written twice counts once.
    let (twice, _) = attempt(&k, &[&[1], &[1, 2]]);
    twice.unwrap();
    drop_index("k");
    // No prefix: one row passes, two do not.
    let name = Index::new("name", &["name"]);
    let (ok, _) = attempt(&name, &[&[1]]);
    ok.unwrap();
    drop_index("name");
    let (over, before) = attempt(&name, &[&[1, 2]]);
    refused(over, before);
    // A transaction that builds both forms takes the smaller limit: two rows refused.
    let current = db.view().unwrap().table("t").unwrap().unwrap();
    let mut b = db.begin().unwrap();
    let both = b.create_index(&current, &k).unwrap();
    b.create_index(&both, &name).unwrap();
    let mut a = db.begin().unwrap();
    for r in [1, 2] {
        a.update(&current, r, &[("data", Value::Null)]).unwrap();
    }
    a.commit().unwrap();
    let before = db.view().unwrap().head();
    refused(b.commit(), before);
    // Three entries between the base and the head: the partition sends no roots.
    let (over, before) = attempt(&k, &[&[1], &[2], &[1], &[2]]);
    refused(over, before);
    // Built again from the head, it goes through.
    let current = db.view().unwrap().table("t").unwrap().unwrap();
    let mut b = db.begin().unwrap();
    b.create_index(&current, &k).unwrap();
    b.commit().unwrap();
}

/// The limits bound a whole merge: two indexes built in one transaction, or indexes on
/// two tables, each spend their changed rows, and together refuse what each alone would
/// pass; and the logs read are bounded in bytes, whatever table they wrote.
#[test]
fn the_limits_bound_the_whole_merge() {
    // Four changed rows with a prefix, two without: one with a prefix spends 2 of 8.
    let (_c, _magoi, db) = setup("tables_catch_up_budget", (4, 2), 4096);
    let t = table(&db, &[row(1, "a"), row(2, "b"), row(3, "c")]);
    let mut tx = db.begin().unwrap();
    let u = tx
        .load_table(
            &TableDef {
                name: "u",
                columns: &columns(),
                indexes: &[],
            },
            vec![row(1, "a"), row(2, "b"), row(3, "c")],
        )
        .unwrap();
    tx.commit().unwrap();
    db.reserve_ids(&u, 16).unwrap();
    let write = |table: &Table, rows: &[u64]| {
        let mut a = db.begin().unwrap();
        let table = a.table(table.name()).unwrap().unwrap();
        for &r in rows {
            a.update(&table, r, &[("data", Value::blob(vec![r as u8]))])
                .unwrap();
        }
        a.commit().unwrap();
    };
    let fetch = |name: &str| db.view().unwrap().table(name).unwrap().unwrap();
    let k = Index::new("a", &["k"]);
    let k_name = Index::new("b", &["k", "name"]);
    // `k` on `u`: an index's name is unique in the partition.
    let k_u = Index::new("c", &["k"]);
    // Two indexes of `t`, three rows: 6 and 6 of 8.
    let mut b = db.begin().unwrap();
    let one = b.create_index(&fetch("t"), &k).unwrap();
    b.create_index(&one, &k_name).unwrap();
    write(&t, &[1, 2, 3]);
    assert_eq!(conflict(b.commit()), serialization(t.id(), 0));
    // Each alone goes through.
    let mut b = db.begin().unwrap();
    b.create_index(&fetch("t"), &k).unwrap();
    write(&t, &[1, 2, 3]);
    b.commit().unwrap();
    // One index on each of two tables, three rows each: 6 and 6, refused at the second.
    let mut b = db.begin().unwrap();
    b.create_index(&fetch("t"), &k_name).unwrap();
    b.create_index(&fetch("u"), &k_u).unwrap();
    write(&t, &[1, 2, 3]);
    write(&u, &[1, 2, 3]);
    assert_eq!(conflict(b.commit()), serialization(u.id(), 0));
    // Two rows each: 4 and 4 of 8.
    let mut b = db.begin().unwrap();
    b.create_index(&fetch("t"), &k_name).unwrap();
    b.create_index(&fetch("u"), &k_u).unwrap();
    write(&t, &[1, 2]);
    write(&u, &[1, 2]);
    b.commit().unwrap();

    // The logs' bytes: a commit of many rows of `u` between makes them too long.
    let function = Tables::new(Collations::new()).with_catch_up_log_bytes(400);
    let (_c, _magoi, db) = setup_with("tables_catch_up_log_bytes", function, 4096);
    let t = table(&db, &[row(1, "a"), row(2, "b")]);
    let mut tx = db.begin().unwrap();
    let u = tx
        .load_table(
            &TableDef {
                name: "u",
                columns: &columns(),
                indexes: &[],
            },
            (0..40).map(|i| row(i, "u")).collect::<Vec<_>>(),
        )
        .unwrap();
    tx.commit().unwrap();
    let fetch = |name: &str| db.view().unwrap().table(name).unwrap().unwrap();
    let attempt = |u_rows: u64| {
        let mut b = db.begin().unwrap();
        b.create_index(&fetch("t"), &Index::new("k", &["k"]))
            .unwrap();
        let mut a = db.begin().unwrap();
        let t = a.table("t").unwrap().unwrap();
        a.update(&t, 1, &[("data", Value::Null)]).unwrap();
        for r in 1..=u_rows {
            a.update(&u, r, &[("data", Value::Null)]).unwrap();
        }
        a.commit().unwrap();
        b.commit()
    };
    // Two rows: a log of a few dozen bytes.
    attempt(1).unwrap();
    let mut tx = db.begin().unwrap();
    let current = tx.table("t").unwrap().unwrap();
    tx.drop_index(&current, "k").unwrap();
    tx.commit().unwrap();
    // Forty-one rows: a log of about 860 bytes, over 400.
    assert_eq!(conflict(attempt(40)), serialization(t.id(), 0));
}

/// A transaction that adds a column and builds two indexes, one on the new column and
/// one on a BLOB column whose values are large, beside commits that change those
/// values, insert and delete: each index is the one a build alone on the head gives.
#[test]
fn two_builds_on_a_new_column_and_large_values_are_caught_up() {
    let (_c, _magoi, db) = setup("tables_catch_up_two", (512, 32), 4096);
    let big = |b: u8| Value::blob(vec![b; 300]);
    let rows = vec![
        vec![Value::Integer(1), Value::text("a"), big(5)],
        vec![Value::Integer(2), Value::text("b"), Value::blob(vec![9; 3])],
        vec![Value::Integer(3), Value::text("c"), big(1)],
        vec![Value::Integer(4), Value::text("d"), Value::Null],
    ];
    let t = table(&db, &rows);
    let mut b = db.begin().unwrap();
    let built = b
        .add_column(&t, &Column::new("x", Type::Integer), &Value::Integer(7))
        .unwrap();
    let built = b
        .create_index(&built, &Index::new("by_x", &["x", "k"]))
        .unwrap();
    let built = b
        .create_index(&built, &Index::new("by_data", &["data"]).with_prefix())
        .unwrap();
    let mut a = db.begin().unwrap();
    a.update(&t, 1, &[("data", big(0))]).unwrap();
    a.update(&t, 2, &[("data", big(9))]).unwrap();
    a.commit().unwrap();
    let mut a = db.begin().unwrap();
    a.insert(&t, &[Value::Integer(0), Value::text("e"), big(3)])
        .unwrap();
    assert!(a.delete(&t, 3).unwrap());
    a.commit().unwrap();
    b.commit().unwrap();
    let raw = db.partition().view().unwrap();
    for index in [
        Index::new("by_x", &["x", "k"]),
        Index::new("by_data", &["data"]).with_prefix(),
    ] {
        assert_eq!(
            bytes(&raw, index_key(t.id(), id_of(&built, index.name()))),
            built_alone(&db, &index),
            "{index:?}"
        );
    }
}
