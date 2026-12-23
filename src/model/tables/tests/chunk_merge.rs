//! Merges of commits that write rows in chunks apart, in one chunk, and in chunks the other
//! commit cut, joined or removed; and of a build and a drop beside a row that is not in the
//! table's last chunk (`docs/chunked-rows-plan.md`, sections 4 and 7).

use std::collections::BTreeMap;
use std::sync::Arc;

use super::support::{Sim, check_chunks, conflict, serialization};
use crate::engine::{Engine, Head};
use crate::model::tables::merge::{Paths, Tables};
use crate::model::tables::{self, Collations, Column, Db, Index, Table, TableDef, Tx, Type, Value};
use crate::partition::Registry;
use crate::test_support::{SimCluster, client_cluster_with, client_partition, client_settings};

/// The limit of a chunk here: four rows of [`values`] with a text of 4 characters.
const MAX: usize = 100;

/// What a transaction does to the table.
#[derive(Debug, Clone, Copy)]
enum Op {
    /// Row `id` gets a text of `n` characters: `21 + n` bytes of its chunk.
    Set(u64, usize),
    Delete(u64),
    /// A new row, with a text of `n` characters.
    Insert(usize),
}

/// The rows, by id: the text's length.
type Rows = BTreeMap<u64, usize>;

fn values(n: usize) -> Vec<Value> {
    vec![Value::Integer(n as i64), Value::text("x".repeat(n))]
}

/// A system whose handle and merge both cut at [`MAX`], and the paths its merges take.
fn setup(name: &str) -> (SimCluster, Engine<Sim>, Db<Sim>, Arc<Paths>) {
    let paths = Arc::new(Paths::default());
    let mut registry = Registry::new();
    Tables::new(Collations::new())
        .counting(paths.clone())
        .with_chunk_max(MAX)
        .register(&mut registry);
    let c = client_cluster_with(name, |c| c.registry = registry);
    let engine = c.engine(client_settings());
    let db = Db::new(&client_partition(&engine, "db", tables::KIND)).unwrap();
    (c, engine, db.with_chunk_max(MAX), paths)
}

/// A table `t` of rows 1 to 12 in three chunks, with an index on `n`, the text's length.
fn table(db: &Db<Sim>) -> (Table, Rows) {
    let mut tx = db.begin().unwrap();
    let def = TableDef {
        name: "t",
        columns: &[
            Column::new("n", Type::Integer),
            Column::new("s", Type::Text),
        ],
        indexes: &[Index::new("n", &["n"])],
    };
    let t = tx.load_table(&def, (0..12).map(|_| values(4))).unwrap();
    tx.commit().unwrap();
    db.reserve_ids(&t, 40).unwrap();
    assert_eq!(
        chunks_of(db, &t),
        [&[1, 2, 3, 4], &[5, 6, 7, 8], &[9, 10, 11, 12]]
    );
    (t, (1..=12).map(|row| (row, 4)).collect())
}

/// The chunks of the table on the head: the ids of each.
fn chunks_of(db: &Db<Sim>, t: &Table) -> Vec<Vec<u64>> {
    let found = check_chunks(&db.view().unwrap(), t.id(), MAX);
    found.into_iter().map(|(_, ids)| ids).collect()
}

fn run(tx: &mut Tx<Sim>, t: &Table, ops: &[Op], rows: &mut Rows) {
    for &op in ops {
        match op {
            Op::Set(row, n) => {
                let [n_value, text] = values(n).try_into().unwrap();
                tx.update(t, row, &[("n", n_value), ("s", text)]).unwrap();
                assert!(rows.insert(row, n).is_some());
            }
            Op::Delete(row) => {
                assert!(tx.delete(t, row).unwrap());
                assert!(rows.remove(&row).is_some());
            }
            Op::Insert(n) => {
                let row = tx.insert(t, &values(n)).unwrap();
                assert!(rows.insert(row, n).is_none());
            }
        }
    }
}

/// The table at `head` is `rows`: by a scan, by id, and through the index.
fn check(db: &Db<Sim>, head: Head, t: &Table, rows: &Rows) {
    let view = db.view_at(head.index).unwrap();
    check_chunks(&view, t.id(), MAX);
    let expected: Vec<(u64, Vec<Value>)> = rows.iter().map(|(&row, &n)| (row, values(n))).collect();
    let found: Vec<_> = view.rows(t, 0).unwrap().map(Result::unwrap).collect();
    assert_eq!(found, expected);
    for (row, values) in expected {
        assert_eq!(view.get(t, row).unwrap(), Some(values));
    }
    let mut by_n: Vec<(usize, u64)> = rows.iter().map(|(&row, &n)| (n, row)).collect();
    by_n.sort_unstable();
    let found = view.index_from(t, "n", &[]).unwrap().map(Result::unwrap);
    assert!(found.eq(by_n.into_iter().map(|(_, row)| row)));
}

/// Two transactions on one base, merged by the four passes: the table is what both did,
/// whatever the first to commit did to the chunks the other wrote in, whichever is first.
#[test]
fn commits_merge_whatever_the_other_did_to_their_chunks() {
    use Op::*;
    let (_c, _magoi, db, paths) = setup("tables_chunk_merge");
    // What each case is, what `a` does, the first chunks it leaves, and what `b` does.
    type Case<'a> = (&'a str, &'a [Op], &'a [&'a [u64]], &'a [Op]);
    let cases: &[Case] = &[
        (
            "in chunks apart",
            &[Set(1, 3)],
            &[&[1, 2, 3, 4], &[5, 6, 7, 8]],
            &[Set(12, 3), Set(9, 2)],
        ),
        (
            "in one chunk",
            &[Set(1, 3)],
            &[&[1, 2, 3, 4], &[5, 6, 7, 8]],
            &[Set(2, 3), Delete(3)],
        ),
        (
            "both cutting it",
            &[Set(1, 10)],
            &[&[1, 2], &[3, 4], &[5, 6, 7, 8]],
            &[Set(4, 60), Set(2, 12)],
        ),
        (
            "a chunk removed",
            &[Delete(5), Delete(6), Delete(7), Delete(8)],
            &[&[1, 2, 3, 4], &[9, 10, 11, 12]],
            &[Set(9, 5), Set(4, 6), Delete(1)],
        ),
        (
            "a chunk joined",
            &[Delete(5), Delete(1), Delete(2), Delete(3)],
            &[&[4, 6, 7, 8], &[9, 10, 11, 12]],
            &[Set(4, 30), Delete(8), Set(6, 0)],
        ),
        (
            "a chunk removed by the two together",
            &[Delete(1), Delete(3)],
            &[&[2, 4], &[5, 6, 7, 8]],
            &[Delete(2), Delete(4), Set(5, 9)],
        ),
        (
            "new rows of both, their ids from one lease",
            &[Insert(4), Insert(20)],
            &[&[1, 2, 3, 4], &[5, 6, 7, 8]],
            &[Insert(4), Insert(30), Delete(12), Insert(1)],
        ),
    ];
    for &(case, a_does, then, b_does) in cases {
        for turned in [false, true] {
            let (t, mut rows) = table(&db);
            let (mut a, mut b) = (db.begin().unwrap(), db.begin().unwrap());
            run(&mut a, &t, a_does, &mut rows);
            run(&mut b, &t, b_does, &mut rows);
            if turned {
                std::mem::swap(&mut a, &mut b);
            }
            a.commit().unwrap();
            if !turned {
                assert_eq!(chunks_of(&db, &t)[..then.len()], *then, "{case}");
            }
            let passes = paths.passes();
            let head = b.commit().unwrap();
            assert_eq!(paths.passes(), passes + 1, "{case}");
            check(&db, head, &t, &rows);
            let mut tx = db.begin().unwrap();
            tx.drop_table("t").unwrap();
            tx.commit().unwrap();
        }
    }
}

/// A row written in any one chunk is a change of the table's rows: a drop begun before it is
/// refused, an index built before it catches up, and a commit that wrote the same row,
/// whose chunk the first one cut, is refused.
#[test]
fn a_row_in_any_chunk_changes_the_tables_rows() {
    let (_c, _magoi, db, paths) = setup("tables_chunk_merge_schema");
    for row in [1, 4, 5, 8, 9, 12] {
        let (t, mut rows) = table(&db);
        let mut built = db.begin().unwrap();
        let with = built.create_index(&t, &Index::new("s", &["s"])).unwrap();
        let mut dropped = db.begin().unwrap();
        dropped.drop_table("t").unwrap();
        let mut same = db.begin().unwrap();
        run(&mut same, &t, &[Op::Set(row, 5)], &mut rows.clone());
        let mut tx = db.begin().unwrap();
        run(&mut tx, &t, &[Op::Set(row, 40)], &mut rows);
        tx.commit().unwrap();
        assert!(chunks_of(&db, &t).len() > 3);
        assert_eq!(conflict(dropped.commit()), serialization(t.id(), 0));
        let passes = paths.passes();
        assert_eq!(conflict(same.commit()), serialization(t.id(), row));
        assert_eq!(paths.passes(), passes + 1);
        let head = built.commit().unwrap();
        check(&db, head, &with, &rows);
        let view = db.view_at(head.index).unwrap();
        let long = [Value::text("x".repeat(40))];
        let found: Vec<u64> = (view.index_from(&with, "s", &long).unwrap())
            .map(Result::unwrap)
            .collect();
        assert_eq!(found, [row]);
        let all = view.index_from(&with, "s", &[]).unwrap().count();
        assert_eq!(all, 12);
        let mut tx = db.begin().unwrap();
        tx.drop_table("t").unwrap();
        tx.commit().unwrap();
    }
}

/// A table the head left alone is taken whole, each chunk the proposal cut, joined, removed
/// or changed, and no other.
#[test]
fn a_table_the_head_left_alone_is_taken_whole_with_every_chunk_changed() {
    use Op::*;
    let (_c, _magoi, db, paths) = setup("tables_chunk_merge_whole");
    let other = TableDef {
        name: "other",
        columns: &[Column::new("v", Type::Integer)],
        indexes: &[],
    };
    let mut tx = db.begin().unwrap();
    let other = tx.create_table(&other).unwrap();
    tx.commit().unwrap();
    db.reserve_ids(&other, 40).unwrap();
    let cases: &[&[Op]] = &[
        &[Set(1, 3)],
        &[Set(6, 70), Insert(3)],
        &[Delete(5), Delete(1), Delete(2), Delete(3)],
        &[Delete(9), Delete(10), Delete(11), Delete(12)],
        &[Delete(1), Delete(2), Delete(3), Delete(4), Insert(60)],
    ];
    for ops in cases {
        let (t, mut rows) = table(&db);
        let (mut a, mut b) = (db.begin().unwrap(), db.begin().unwrap());
        a.insert(&other, &[Value::Integer(1)]).unwrap();
        run(&mut b, &t, ops, &mut rows);
        let cut = check_chunks(&b, t.id(), MAX);
        a.commit().unwrap();
        let whole = paths.whole();
        let head = b.commit().unwrap();
        assert_eq!(paths.whole(), whole + 1, "{ops:?}");
        check(&db, head, &t, &rows);
        let view = db.view_at(head.index).unwrap();
        assert_eq!(check_chunks(&view, t.id(), MAX), cut, "{ops:?}");
        let mut tx = db.begin().unwrap();
        tx.drop_table("t").unwrap();
        tx.commit().unwrap();
    }
}
