//! Rows in the merge (build step 6): two clients begin from the same head, A commits
//! first and B second, as in section 10's table of the plan, on a table whose rows
//! both write, so that B's commit goes by the four passes; swaps of unique keys; the
//! four passes and the whole-table path giving the same records; a server without a
//! collation an index uses; and `Rejection`.

use std::io::Read;

use std::sync::Arc;

use super::support::{
    Sim, check_chunks, chunks, conflict, model_err, serialization, setup_counting,
};
use crate::block_store::ClusterBlockStore;
use crate::engine::{self, CommitRejection, Engine, Head, RecordKey};
use crate::model::named;
use crate::model::tables::merge::Paths;
use crate::model::tables::merge::Tables;
use crate::model::tables::store::DEFAULT_CHUNK_MAX;
use crate::model::tables::{
    self, Collations, Column, Db, Error, Index, Rejection, Table, TableDef, Type, Value, index_key,
    large_key, worth_another_attempt,
};
use crate::partition::Registry;
use crate::test_support::{
    SimCluster, client_cluster, client_cluster_with, client_partition, client_settings,
};
use crate::transport::sim::SimEndpoint;

fn columns() -> Vec<Column> {
    vec![
        Column::new("k", Type::Integer).not_null(),
        Column::new("name", Type::Text).collate("nocase"),
        Column::new("data", Type::Blob),
    ]
}

/// A unique index on `k` (id 1) and one on `name` with no prefix (id 2), whose
/// comparisons read rows, each named for its column after `prefix`: an index's name is
/// unique in the partition.
fn indexes(prefix: &str) -> Vec<Index> {
    vec![
        Index::new(format!("{prefix}k"), &["k"]).unique(),
        Index::new(format!("{prefix}name"), &["name"]),
    ]
}

fn row(k: i64, name: &str, data: Value) -> Vec<Value> {
    vec![Value::Integer(k), Value::text(name), data]
}

/// A handle on a `tables` partition of a cluster whose partition servers have
/// `registry`, or the crate's.
fn setup(
    name: &str,
    registry: Option<Registry<ClusterBlockStore<SimEndpoint>>>,
) -> (SimCluster, Engine<Sim>, Db<Sim>) {
    let c = match registry {
        Some(registry) => client_cluster_with(name, |c| c.registry = registry),
        None => client_cluster(name),
    };
    let engine = c.engine(client_settings());
    let db = Db::new(&client_partition(&engine, "db", tables::KIND)).unwrap();
    (c, engine, db)
}

/// Tables `t` and `u`, each with four rows (k 1 to 4, names `a` to `d`, row 1 with a
/// large value) and ids reserved. `t`'s indexes are `k` and `name`, `u`'s `u_k` and
/// `u_name`.
fn two_tables(db: &Db<Sim>) -> (Table, Table) {
    let cols = columns();
    let mut tx = db.begin().unwrap();
    let mut load = |name, prefix| {
        tx.load_table(
            &TableDef {
                name,
                columns: &cols,
                indexes: &indexes(prefix),
            },
            [
                row(1, "a", Value::blob(vec![1; 500])),
                row(2, "b", Value::Null),
                row(3, "c", Value::Null),
                row(4, "d", Value::Null),
            ],
        )
        .unwrap()
    };
    let (t, u) = (load("t", ""), load("u", "u_"));
    tx.commit().unwrap();
    db.reserve_ids(&t, 32).unwrap();
    db.reserve_ids(&u, 32).unwrap();
    (t, u)
}

/// The row ids of index `index`, in its order, at `head`.
fn order(db: &Db<Sim>, head: Head, table: &Table, index: &str) -> Vec<u64> {
    db.view_at(head.index)
        .unwrap()
        .index_from(table, index, &[])
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn get(db: &Db<Sim>, head: Head, table: &Table, row: u64) -> Option<Vec<Value>> {
    db.view_at(head.index).unwrap().get(table, row).unwrap()
}

#[test]
fn changes_to_different_rows_of_one_table_merge() {
    let (_c, _magoi, db) = setup("tables_rows_merge_different", None);
    let (t, _) = two_tables(&db);
    // A updates row 1, moving it in both indexes; B updates row 2, deletes row 3 and
    // inserts a row between them in both.
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.update(
        &t,
        1,
        &[("k", Value::Integer(10)), ("name", Value::text("Z"))],
    )
    .unwrap();
    b.update(&t, 2, &[("data", Value::blob(vec![2; 400]))])
        .unwrap();
    assert!(b.delete(&t, 3).unwrap());
    let rb = b.insert(&t, &row(5, "BB", Value::Null)).unwrap();
    a.commit().unwrap();
    let head = b.commit().unwrap();
    assert_eq!(
        get(&db, head, &t, 1),
        Some(row(10, "Z", Value::blob(vec![1; 500])))
    );
    assert_eq!(
        get(&db, head, &t, 2),
        Some(row(2, "b", Value::blob(vec![2; 400])))
    );
    assert_eq!(get(&db, head, &t, 3), None);
    assert_eq!(order(&db, head, &t, "k"), [2, 4, rb, 1]);
    assert_eq!(order(&db, head, &t, "name"), [2, rb, 4, 1]);
    let mut bytes = Vec::new();
    db.view_at(head.index)
        .unwrap()
        .large(&t, 2, "data")
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    assert_eq!(bytes, vec![2; 400]);
}

#[test]
fn reads_are_not_checked() {
    let (_c, _magoi, db) = setup("tables_rows_merge_reads", None);
    let (t, _) = two_tables(&db);
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.update(&t, 1, &[("k", Value::Integer(10))]).unwrap();
    assert_eq!(b.get(&t, 1).unwrap().unwrap()[0], Value::Integer(1));
    b.update(&t, 2, &[("k", Value::Integer(20))]).unwrap();
    a.commit().unwrap();
    let head = b.commit().unwrap();
    assert_eq!(order(&db, head, &t, "k"), [3, 4, 1, 2]);
}

/// B's commit is refused as a serialization failure of `row`, worth running again.
fn refused(result: Result<Head, engine::Error>, t: &Table, row: u64) {
    let detail = conflict(result);
    assert_eq!(detail, serialization(t.id(), row));
    assert_eq!(
        Rejection::decode(&detail),
        Some(Rejection::Serialization { table: t.id(), row })
    );
    assert!(worth_another_attempt(&CommitRejection::Conflict(detail)));
}

#[test]
fn a_row_two_commits_wrote_is_a_serialization_failure() {
    let (_c, _magoi, db) = setup("tables_rows_merge_same_row", None);
    let (t, _) = two_tables(&db);
    // Updates row 1 | updates row 1, another column.
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.update(&t, 1, &[("k", Value::Integer(10))]).unwrap();
    b.update(&t, 1, &[("name", Value::text("q"))]).unwrap();
    a.commit().unwrap();
    refused(b.commit(), &t, 1);

    // Updates row 2, then back again in a later commit | updates row 2.
    let mut b = db.begin().unwrap();
    b.update(&t, 2, &[("name", Value::text("q"))]).unwrap();
    let mut a = db.begin().unwrap();
    a.update(&t, 2, &[("k", Value::Integer(20))]).unwrap();
    a.commit().unwrap();
    let mut a = db.begin().unwrap();
    a.update(&t, 2, &[("k", Value::Integer(2))]).unwrap();
    a.commit().unwrap();
    refused(b.commit(), &t, 2);

    // Replaces row 1's large value | updates row 1.
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.update(&t, 1, &[("data", Value::blob(vec![9; 700]))])
        .unwrap();
    b.update(&t, 1, &[("k", Value::Integer(11))]).unwrap();
    a.commit().unwrap();
    refused(b.commit(), &t, 1);

    // Deletes row 3 | updates row 3.
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    assert!(a.delete(&t, 3).unwrap());
    b.update(&t, 3, &[("k", Value::Integer(30))]).unwrap();
    a.commit().unwrap();
    refused(b.commit(), &t, 3);

    // Updates row 4 | deletes row 4.
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.update(&t, 4, &[("name", Value::text("e"))]).unwrap();
    assert!(b.delete(&t, 4).unwrap());
    a.commit().unwrap();
    refused(b.commit(), &t, 4);
}

#[test]
fn a_unique_key_two_commits_inserted_is_a_constraint_violation() {
    let (_c, _magoi, db) = setup("tables_rows_merge_unique", None);
    let (t, _) = two_tables(&db);
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.insert(&t, &row(7, "x", Value::Null)).unwrap();
    let rb = b.insert(&t, &row(7, "y", Value::Null)).unwrap();
    a.commit().unwrap();
    let err = b.commit().unwrap_err();
    assert_eq!(
        Rejection::of(&err),
        Some(Rejection::Constraint {
            table: t.id(),
            index: 1,
            row: rb
        })
    );
    // The table's handle names what the rejection gives by id.
    assert_eq!(t.index_by_id(1), t.indexes().next());
    assert_eq!(t.index_by_id(u16::MAX), None);
    let engine::Error::Rejected { reason, .. } = &err else {
        panic!("{err:?}");
    };
    assert!(!worth_another_attempt(reason));
    let mut detail = vec![2];
    detail.extend_from_slice(&t.id().to_be_bytes());
    detail.extend_from_slice(&1u16.to_be_bytes());
    detail.extend_from_slice(&rb.to_be_bytes());
    assert_eq!(*reason, CommitRejection::Conflict(detail));

    // An update that moves a row onto a key another commit inserted, too.
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.insert(&t, &row(8, "x", Value::Null)).unwrap();
    b.update(&t, 2, &[("k", Value::Integer(8))]).unwrap();
    a.commit().unwrap();
    assert_eq!(
        Rejection::of(&b.commit().unwrap_err()),
        Some(Rejection::Constraint {
            table: t.id(),
            index: 1,
            row: 2
        })
    );
}

#[test]
fn a_key_deleted_by_a_commit_after_the_base_is_refused_at_the_call() {
    let (_c, _magoi, db) = setup("tables_rows_merge_deleted_key", None);
    let (t, _) = two_tables(&db);
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    assert!(a.delete(&t, 3).unwrap());
    a.commit().unwrap();
    // B's base still has row 3, which holds key 3.
    assert!(matches!(
        model_err(b.insert(&t, &row(3, "x", Value::Null))),
        Error::Duplicate { row: 3, .. }
    ));
}

#[test]
fn swaps_of_unique_keys_merge_beside_another_change_to_the_table() {
    let (_c, _magoi, db) = setup("tables_rows_merge_swaps", None);
    let (t, _) = two_tables(&db);
    // B swaps the keys of rows 1 and 2, in an order that keeps the key at each call,
    // and deletes row 3 and inserts another row with its key; A inserts a row.
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    let ra = a.insert(&t, &row(9, "m", Value::Null)).unwrap();
    b.update(&t, 1, &[("k", Value::Integer(100))]).unwrap();
    b.update(&t, 2, &[("k", Value::Integer(1))]).unwrap();
    b.update(&t, 1, &[("k", Value::Integer(2))]).unwrap();
    assert!(b.delete(&t, 3).unwrap());
    let rb = b.insert(&t, &row(3, "c2", Value::Null)).unwrap();
    a.commit().unwrap();
    let head = b.commit().unwrap();
    assert_eq!(order(&db, head, &t, "k"), [2, 1, rb, 4, ra]);
    assert_eq!(order(&db, head, &t, "name"), [1, 2, rb, 4, ra]);
    let view = db.view_at(head.index).unwrap();
    for (k, expected) in [(1, 2), (2, 1), (3, rb)] {
        let found: Vec<u64> = view
            .index_range(
                &t,
                "k",
                std::ops::Bound::Included(&[Value::Integer(k)]),
                std::ops::Bound::Included(&[Value::Integer(k)]),
            )
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(found, [expected]);
    }
}

/// The records of table `t` at `head`: its rows as one, each index and each large
/// value's record, with the keys made relative to the table. The two paths may cut the rows
/// into chunks differently, so the chunks are checked and put together.
fn records(db: &Db<Sim>, head: Head, t: &Table) -> Vec<(u128, Vec<u8>)> {
    let raw = db.partition().view_at(head.index).unwrap();
    check_chunks(&raw, t.id(), DEFAULT_CHUNK_MAX);
    let rows: Vec<u8> = chunks(&raw, t.id())
        .into_iter()
        .flat_map(|(_, bytes)| bytes)
        .collect();
    let mut keys: Vec<RecordKey> = vec![index_key(t.id(), 1), index_key(t.id(), 2)];
    keys.extend(
        raw.keys(large_key(t.id(), 0, 0)..=large_key(t.id(), u16::MAX, u64::MAX))
            .map(Result::unwrap),
    );
    let others = (keys.into_iter()).map(|k| (k.as_u128() & ((1 << 96) - 1), raw.get(k).unwrap()));
    std::iter::once((2 << 88, rows)).chain(others).collect()
}

/// The same commits on two clusters: one whose merge takes a table the head left alone
/// whole, and one whose merge always replays its rows. The records come out the same.
#[test]
fn the_four_passes_and_the_whole_table_path_give_the_same_records() {
    let script = |db: &Db<Sim>| -> (Head, Table) {
        let (t, u) = two_tables(db);
        // A writes u; B writes t, which the head left alone: every kind of change.
        let mut a = db.begin().unwrap();
        let mut b = db.begin().unwrap();
        a.insert(&u, &row(9, "m", Value::Null)).unwrap();
        b.update(&t, 1, &[("k", Value::Integer(100)), ("data", Value::Null)])
            .unwrap();
        b.update(
            &t,
            2,
            &[
                ("name", Value::text("Ö")),
                ("data", Value::blob(vec![5; 600])),
            ],
        )
        .unwrap();
        assert!(b.delete(&t, 3).unwrap());
        b.insert(&t, &row(3, "c", Value::blob(vec![6; 300])))
            .unwrap();
        b.insert(&t, &row(-1, "A", Value::Null)).unwrap();
        // Inserted and deleted: its entries do nothing in the merge.
        let gone = b
            .insert(&t, &row(50, "g", Value::blob(vec![8; 300])))
            .unwrap();
        assert!(b.delete(&t, gone).unwrap());
        a.commit().unwrap();
        (b.commit().unwrap(), t)
    };
    let (_c1, _m1, whole, whole_paths) = setup_counting("tables_rows_merge_whole");
    let passes_paths = Arc::new(Paths::default());
    let mut registry = Registry::new();
    crate::model::register::<named::Named>(&mut registry);
    Tables::without_whole_table_path(Collations::new())
        .counting(passes_paths.clone())
        .register(&mut registry);
    let (_c2, _m2, passes) = setup("tables_rows_merge_passes", Some(registry));
    let (h1, t1) = script(&whole);
    let (h2, t2) = script(&passes);
    // Each cluster took the path it was meant to: B's table whole on the first, and
    // by the passes on the second.
    assert_eq!((whole_paths.whole(), whole_paths.passes()), (1, 0));
    assert_eq!((passes_paths.whole(), passes_paths.passes()), (0, 1));
    let (r1, r2) = (records(&whole, h1, &t1), records(&passes, h2, &t2));
    assert!(
        r1.iter().any(|(k, _)| *k >> 88 == 4),
        "large values in the run"
    );
    assert_eq!(r1, r2);
}

/// A server whose set lacks a collation an index uses cannot replay rows: a violation
/// with no detail. A table the head left alone still merges whole.
#[test]
fn a_merge_without_a_collation_an_index_uses_refuses_the_commit() {
    let mut registry = Registry::new();
    crate::model::register::<named::Named>(&mut registry);
    tables::register_with(&mut registry, Collations::new().without("nocase"));
    let (_c, _magoi, db) = setup("tables_rows_merge_no_collation", Some(registry));
    let (t, u) = two_tables(&db);
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.insert(&t, &row(9, "m", Value::Null)).unwrap();
    b.insert(&u, &row(9, "m", Value::Null)).unwrap();
    a.commit().unwrap();
    b.commit().unwrap();
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.insert(&t, &row(10, "n", Value::Null)).unwrap();
    b.insert(&t, &row(11, "o", Value::Null)).unwrap();
    a.commit().unwrap();
    let err = b.commit().unwrap_err();
    assert_eq!(Rejection::of(&err), None);
    assert_eq!(conflict::<Head>(Err(err)), Vec::<u8>::new());
}

#[test]
fn rejections_decode_and_others_do_not() {
    let s = Rejection::Serialization { table: 7, row: 9 };
    let mut detail = vec![1, 0, 0, 0, 7];
    detail.extend_from_slice(&9u64.to_be_bytes());
    assert_eq!(Rejection::decode(&detail), Some(s));
    assert_eq!(Rejection::decode(&[]), None);
    assert_eq!(Rejection::decode(&detail[..12]), None);
    let mut long = detail.clone();
    long.push(0);
    assert_eq!(Rejection::decode(&long), None);
    detail[0] = 3;
    assert_eq!(Rejection::decode(&detail), None);
    assert!(!worth_another_attempt(&CommitRejection::Conflict(
        Vec::new()
    )));
    assert!(worth_another_attempt(&CommitRejection::BaseTooOld));
    assert!(worth_another_attempt(&CommitRejection::Expired));
    assert!(worth_another_attempt(&CommitRejection::Stale));
    assert!(!worth_another_attempt(&CommitRejection::Busy));
    let err = engine::Error::Io(std::io::Error::other("x"));
    assert_eq!(Rejection::of(&err), None);
}

/// Equal values in an index that is not unique, one row from each commit: the rows ids
/// decide, compared in the merge with rows read from the merged tree.
#[test]
fn equal_values_from_two_commits_are_in_row_id_order() {
    let (_c, _magoi, db) = setup("tables_rows_merge_ties", None);
    let (t, _) = two_tables(&db);
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    let rb = b.insert(&t, &row(20, "SAME", Value::Null)).unwrap();
    let ra = a.insert(&t, &row(21, "same", Value::Null)).unwrap();
    assert!(rb < ra);
    a.commit().unwrap();
    let head = b.commit().unwrap();
    let found: Vec<u64> = db
        .view_at(head.index)
        .unwrap()
        .index_from(&t, "name", &[Value::text("same")])
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(found, [rb, ra]);
}

/// One commit whose tables go by both paths: `t`, which the head also wrote, by the
/// four passes, and `u`, which it left alone, whole. A conflict in `t` refuses the
/// whole commit, `u` included.
#[test]
fn one_commit_takes_both_paths_and_is_refused_whole() {
    let (_c, _magoi, db, paths) = setup_counting("tables_rows_merge_both_paths");
    let (t, u) = two_tables(&db);
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.update(&t, 1, &[("name", Value::text("y"))]).unwrap();
    b.update(&t, 2, &[("name", Value::text("x"))]).unwrap();
    b.update(&u, 3, &[("k", Value::Integer(30))]).unwrap();
    a.commit().unwrap();
    let head = b.commit().unwrap();
    assert_eq!(
        (paths.whole(), paths.passes()),
        (1, 1),
        "u whole, t by the passes"
    );
    assert_eq!(order(&db, head, &t, "name"), [3, 4, 2, 1]);
    assert_eq!(order(&db, head, &u, "u_k"), [1, 2, 4, 3]);

    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.update(&t, 2, &[("k", Value::Integer(20))]).unwrap();
    b.update(&t, 2, &[("k", Value::Integer(21))]).unwrap();
    b.update(&u, 4, &[("k", Value::Integer(40))]).unwrap();
    let ha = a.commit().unwrap();
    refused(b.commit(), &t, 2);
    assert_eq!(paths.passes(), 2, "t by the passes again");
    assert_eq!(get(&db, ha, &u, 4), Some(row(4, "d", Value::Null)));
    assert_eq!(db.view().unwrap().head(), ha);
}

/// One commit that moves many rows of an index whose comparisons read rows, merged by
/// the four passes with and without the merge's cache of probed rows: pass 2 reads the
/// rows with their old values, and the cache must forget them before pass 4.
#[test]
fn many_rows_moved_in_one_merge_keep_the_index_in_order() {
    for cache in [false, true] {
        let mut registry = Registry::new();
        crate::model::register::<named::Named>(&mut registry);
        Tables::new(Collations::new())
            .with_probe_cache(cache)
            .register(&mut registry);
        let (_c, _magoi, db) = setup(&format!("tables_rows_merge_many_{cache}"), Some(registry));
        let cols = columns();
        let idx = indexes("");
        let mut tx = db.begin().unwrap();
        let names: Vec<String> = (0..40).map(|i| format!("n{i:02}")).collect();
        let t = tx
            .load_table(
                &TableDef {
                    name: "t",
                    columns: &cols,
                    indexes: &idx,
                },
                (0..40).map(|i| row(i, &names[i as usize], Value::Null)),
            )
            .unwrap();
        tx.commit().unwrap();
        db.reserve_ids(&t, 8).unwrap();
        let mut a = db.begin().unwrap();
        let mut b = db.begin().unwrap();
        let ra = a.insert(&t, &row(100, "m", Value::Null)).unwrap();
        // B reverses the names of every other row. The names each row must end with,
        // worked out from the calls.
        let mut names_now: Vec<(u64, String)> = (0..40u64)
            .map(|i| {
                let name = if i % 2 == 0 { 39 - i } else { i };
                (i + 1, format!("n{name:02}"))
            })
            .collect();
        names_now.push((ra, "m".to_string()));
        for i in (0..40u64).step_by(2) {
            let name = format!("n{:02}", 39 - i);
            b.update(&t, i + 1, &[("name", Value::text(&name))])
                .unwrap();
        }
        a.commit().unwrap();
        let head = b.commit().unwrap();
        let view = db.view_at(head.index).unwrap();
        for (id, name) in &names_now {
            assert_eq!(view.get(&t, *id).unwrap().unwrap()[1], Value::text(name));
        }
        let mut want: Vec<(String, u64)> = names_now
            .iter()
            .map(|(id, name)| (name.to_lowercase(), *id))
            .collect();
        want.sort();
        let want: Vec<u64> = want.into_iter().map(|(_, id)| id).collect();
        assert_eq!(order(&db, head, &t, "name"), want, "cache {cache}");
    }
}
