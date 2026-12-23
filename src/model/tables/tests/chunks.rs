//! The chunks of a table's rows (`docs/chunked-rows-plan.md`, sections 1 and 3): random
//! writes against a model at three limits, each kind of cut and of join by hand, what a
//! load builds against what inserts do, and who sets the limit.

use std::collections::BTreeMap;
use std::io::Read;
use std::sync::Arc;

use super::support::{Sim, check_chunks, chunks, ids_of, setup, setup_tables, text, value};
use crate::engine::{Edit, Snapshot};
use crate::model::named;
use crate::model::tables::merge::{Paths, Tables};
use crate::model::tables::store::{CHUNK_MAX, DEFAULT_CHUNK_MAX, Layout, Shape};
use crate::model::tables::value::Cell;
use crate::model::tables::{
    self, Collations, Column, Db, TableDef, Type, Value, chunk_key, index_key, rows_keys,
};
use crate::partition::Registry;
use crate::test_support::{Rng, client_cluster_with, client_partition, client_settings};

const TABLE: u32 = 7;

/// A shape of one TEXT column that cuts at `max`: a row of `n` characters takes `20 + n`
/// bytes of its chunk.
fn shape(max: usize) -> Shape {
    Shape::new(TABLE, Layout::Rows, &[(1, Type::Text)]).cutting_at(max)
}

fn put(shape: &Shape, tx: &mut impl Edit, row: u64, n: usize) {
    let old = shape.get(tx, row).unwrap();
    let version = old.as_ref().map_or(1, |old| old.version + 1);
    let cells = [Cell::Value(Value::text("x".repeat(n)))];
    shape.put(tx, row, version, &cells, old.as_ref()).unwrap();
}

/// The chunks as they should be: each one's fence and row ids.
fn assert_chunks(tx: &impl Snapshot, max: usize, expected: &[(u64, &[u64])]) {
    let found = check_chunks(tx, TABLE, max);
    let expected: Vec<(u64, Vec<u64>)> = (expected.iter())
        .map(|&(fence, ids)| (fence, ids.to_vec()))
        .collect();
    assert_eq!(found, expected);
}

const END: u64 = u64::MAX;

/// Random writes and removals, each checked: the chunks' rules, a scan from every id there
/// is and those beside it, and every row by id. The table has an index's record above its
/// chunks and another table's rows above that, which nothing of it reads or changes.
#[test]
fn random_writes_against_a_model_at_three_limits() {
    let (_c, _magoi, db) = setup("tables_chunks_model");
    for (max, seed) in [(64, 1), (200, 2), (CHUNK_MAX, 3)] {
        let mut rng = Rng::new(seed);
        let shape = shape(max);
        let mut model: BTreeMap<u64, usize> = BTreeMap::new();
        let mut most = 0;
        for _ in 0..4 {
            let mut tx = named::begin(&db).unwrap();
            tx.put(index_key(TABLE, 1), b"an index").unwrap();
            tx.put(chunk_key(TABLE + 1, 3), b"another table's").unwrap();
            // Rounds that mostly add and rounds that mostly remove.
            for step in 0..200 {
                let row = match rng.below(12) {
                    0 => u64::MAX - rng.below(3),
                    1 => rng.below(3),
                    _ => 10 + rng.below(90),
                };
                if rng.one_in(if step < 120 { 5 } else { 2 }) {
                    let removed = shape.remove(&mut tx, row).unwrap();
                    assert_eq!(removed.is_some(), model.remove(&row).is_some());
                } else {
                    let n = match rng.below(4) {
                        0 => rng.below(250) as usize,
                        _ => rng.below(30) as usize,
                    };
                    put(&shape, &mut tx, row, n);
                    model.insert(row, n);
                }
                let found = check_chunks(&tx, TABLE, max);
                most = most.max(found.len());
                let ids: Vec<u64> = found.into_iter().flat_map(|(_, ids)| ids).collect();
                assert!(ids.iter().eq(model.keys()), "{ids:?}");
                if step % 10 == 0 {
                    check(&shape, &tx, &model);
                }
            }
            assert_eq!(tx.get(index_key(TABLE, 1)).unwrap(), b"an index");
            assert_eq!(tx.get(chunk_key(TABLE + 1, 3)).unwrap(), b"another table's");
            let head = tx.commit().unwrap();
            check(&shape, &db.view_at(head.index).unwrap(), &model);
        }
        assert!(most > 2, "{most} chunks at {max}");
        // Every row goes, and every chunk.
        let mut tx = named::begin(&db).unwrap();
        for &row in model.keys() {
            assert!(shape.remove(&mut tx, row).unwrap().is_some());
        }
        assert_eq!(chunks(&tx, TABLE), []);
        check(&shape, &tx, &BTreeMap::new());
        tx.commit().unwrap();
    }
}

/// Every row by id, and a scan from each id, the one below and the one above.
fn check(shape: &Shape, s: &impl Snapshot, model: &BTreeMap<u64, usize>) {
    let len = |cells: &[Cell]| match &cells[0] {
        Cell::Value(Value::Text(text)) => text.len(),
        cell => panic!("{cell:?}"),
    };
    let mut from = vec![0, u64::MAX];
    for &id in model.keys() {
        from.extend([id.saturating_sub(1), id, id.saturating_add(1)]);
    }
    for from in from {
        let row = shape.get(s, from).unwrap();
        assert_eq!(row.map(|row| len(&row.cells)), model.get(&from).copied());
        let rows: Vec<(u64, usize)> = (shape.scan(s, from).unwrap())
            .map(|row| row.map(|(id, row)| (id, len(&row.cells))).unwrap())
            .collect();
        assert!(
            rows.into_iter()
                .eq(model.range(from..).map(|(&k, &v)| (k, v)))
        );
    }
}

/// Rows of 25 bytes in chunks of 100: a new row that is its chunk's last is cut off before
/// it, one among others after it, and the part below has the highest fence it can.
#[test]
fn a_new_row_cuts_its_chunk() {
    let (_c, _magoi, db) = setup("tables_chunks_new_row");
    let mut tx = named::begin(&db).unwrap();
    let shape = shape(100);
    // In order, each chunk is full.
    for row in 1..=4 {
        put(&shape, &mut tx, row, 5);
    }
    assert_eq!(chunks(&tx, TABLE)[0].1.len(), 100);
    assert_chunks(&tx, 100, &[(END, &[1, 2, 3, 4])]);
    for row in [5, 6, 7, 8, 20] {
        put(&shape, &mut tx, row, 5);
    }
    assert_chunks(
        &tx,
        100,
        &[(4, &[1, 2, 3, 4]), (19, &[5, 6, 7, 8]), (END, &[20])],
    );
    // A row below the fence goes under it, and is the last there: cut before it.
    put(&shape, &mut tx, 10, 5);
    let expected: [(u64, &[u64]); 4] = [
        (4, &[1, 2, 3, 4]),
        (9, &[5, 6, 7, 8]),
        (19, &[10]),
        (END, &[20]),
    ];
    assert_chunks(&tx, 100, &expected);

    // Among others: cut after it, so that the ids after it go on in its chunk.
    for row in 1..=20 {
        shape.remove(&mut tx, row).unwrap();
    }
    for row in [10, 20, 30, 40] {
        put(&shape, &mut tx, row, 5);
    }
    put(&shape, &mut tx, 25, 5);
    assert_chunks(&tx, 100, &[(29, &[10, 20, 25]), (END, &[30, 40])]);
    put(&shape, &mut tx, 26, 5);
    assert_chunks(&tx, 100, &[(29, &[10, 20, 25, 26]), (END, &[30, 40])]);
    put(&shape, &mut tx, 27, 5);
    assert_chunks(
        &tx,
        100,
        &[(26, &[10, 20, 25, 26]), (29, &[27]), (END, &[30, 40])],
    );
    // The first of its chunk: alone below the rest.
    put(&shape, &mut tx, 5, 5);
    let expected: [(u64, &[u64]); 4] = [
        (9, &[5]),
        (26, &[10, 20, 25, 26]),
        (29, &[27]),
        (END, &[30, 40]),
    ];
    assert_chunks(&tx, 100, &expected);
    // The highest id there is.
    for row in [u64::MAX - 1, u64::MAX] {
        put(&shape, &mut tx, row, 5);
    }
    put(&shape, &mut tx, 50, 10);
    let found = check_chunks(&tx, TABLE, 100);
    assert_eq!(found.last().unwrap(), &(END, vec![END - 1, END]));
    assert_eq!(found[found.len() - 2], (END - 2, vec![30, 40, 50]));
}

/// A row that grew cuts its chunk at the first row's end past the middle, or before the last
/// row where that is the chunk's end; a part still too long is cut again; and a row longer
/// than a chunk has one of its own.
#[test]
fn a_row_that_grew_cuts_its_chunk() {
    let (_c, _magoi, db) = setup("tables_chunks_grown");
    let mut tx = named::begin(&db).unwrap();
    let shape = shape(100);
    let mut grown = |row: u64, n: usize, expected: &[(u64, &[u64])]| {
        for row in 1..=9 {
            shape.remove(&mut tx, row).unwrap();
        }
        for row in 1..=4 {
            put(&shape, &mut tx, row, 5);
        }
        put(&shape, &mut tx, row, n);
        assert_chunks(&tx, 100, expected);
        check(
            &shape,
            &tx,
            &(1..=4).map(|r| (r, if r == row { n } else { 5 })).collect(),
        );
    };
    grown(1, 5, &[(END, &[1, 2, 3, 4])]);
    grown(1, 2, &[(END, &[1, 2, 3, 4])]);
    grown(1, 10, &[(2, &[1, 2]), (END, &[3, 4])]);
    grown(4, 6, &[(3, &[1, 2, 3]), (END, &[4])]);
    grown(3, 6, &[(3, &[1, 2, 3]), (END, &[4])]);
    grown(4, 200, &[(3, &[1, 2, 3]), (END, &[4])]);
    grown(2, 70, &[(1, &[1]), (2, &[2]), (END, &[3, 4])]);
    grown(1, 200, &[(1, &[1]), (END, &[2, 3, 4])]);
    // Alone, and longer still.
    for row in 2..=4 {
        shape.remove(&mut tx, row).unwrap();
    }
    put(&shape, &mut tx, 1, 250);
    assert_chunks(&tx, 100, &[(1, &[1])]);
}

/// A removal that leaves a chunk below half puts its rows in front of the next one's, where
/// the two fit; the chunk before is not looked at.
#[test]
fn a_removal_joins_a_short_chunk_with_the_next() {
    let (_c, _magoi, db) = setup("tables_chunks_join");
    let mut tx = named::begin(&db).unwrap();
    let shape = shape(100);
    for row in 1..=10 {
        put(&shape, &mut tx, row, 5);
    }
    let gone = |tx: &mut named::Tx<Sim>, rows: &[u64]| {
        for &row in rows {
            assert!(shape.remove(tx, row).unwrap().is_some());
        }
    };
    assert_chunks(
        &tx,
        100,
        &[(4, &[1, 2, 3, 4]), (8, &[5, 6, 7, 8]), (END, &[9, 10])],
    );
    // At half: left. Below it, with a full one next: left.
    gone(&mut tx, &[1, 2]);
    assert_chunks(
        &tx,
        100,
        &[(4, &[3, 4]), (8, &[5, 6, 7, 8]), (END, &[9, 10])],
    );
    gone(&mut tx, &[4]);
    assert_chunks(&tx, 100, &[(4, &[3]), (8, &[5, 6, 7, 8]), (END, &[9, 10])]);
    // The next one a row shorter: that removal looks at its own next, not at the one before.
    gone(&mut tx, &[6]);
    assert_chunks(&tx, 100, &[(4, &[3]), (8, &[5, 7, 8]), (END, &[9, 10])]);
    // Below half, and the two fit: in front of the next one's rows, under its fence.
    gone(&mut tx, &[7, 5]);
    assert_chunks(&tx, 100, &[(4, &[3]), (END, &[8, 9, 10])]);
    // A chunk's one row: the chunk goes, and its ids fall to the next one.
    gone(&mut tx, &[3]);
    assert_chunks(&tx, 100, &[(END, &[8, 9, 10])]);
    put(&shape, &mut tx, 2, 5);
    assert_chunks(&tx, 100, &[(END, &[2, 8, 9, 10])]);
    // At half, left alone though the two would fit.
    for row in 1..=10 {
        shape.remove(&mut tx, row).unwrap();
    }
    for row in 1..=6 {
        put(&shape, &mut tx, row, 5);
    }
    gone(&mut tx, &[1, 2]);
    assert_chunks(&tx, 100, &[(4, &[3, 4]), (END, &[5, 6])]);
    // The two at the limit fit, and a byte more does not.
    for (n, joined) in [(5, true), (6, false)] {
        for row in 1..=10 {
            shape.remove(&mut tx, row).unwrap();
        }
        for row in 1..=7 {
            put(&shape, &mut tx, row, 5);
        }
        put(&shape, &mut tx, 7, n);
        gone(&mut tx, &[1, 2, 3]);
        if joined {
            assert_chunks(&tx, 100, &[(END, &[4, 5, 6, 7])]);
        } else {
            assert_chunks(&tx, 100, &[(4, &[4]), (END, &[5, 6, 7])]);
        }
    }
}

/// The last chunk gone, rows past the last fence find none, and the next makes it again.
#[test]
fn the_last_chunk_goes_and_comes_back() {
    let (_c, _magoi, db) = setup("tables_chunks_last");
    let mut tx = named::begin(&db).unwrap();
    let shape = shape(100);
    tx.put(index_key(TABLE, 1), b"an index").unwrap();
    for row in 1..=5 {
        put(&shape, &mut tx, row, 5);
    }
    shape.remove(&mut tx, 5).unwrap();
    assert_chunks(&tx, 100, &[(4, &[1, 2, 3, 4])]);
    assert_eq!(shape.get(&tx, 5).unwrap(), None);
    assert_eq!(shape.scan(&tx, 5).unwrap().count(), 0);
    assert!(shape.remove(&mut tx, 5).unwrap().is_none());
    assert_eq!(shape.chunk_of(&tx, 4).unwrap(), chunk_key(TABLE, 4));
    assert_eq!(shape.chunk_of(&tx, 5).unwrap(), chunk_key(TABLE, END));
    put(&shape, &mut tx, 6, 5);
    assert_chunks(&tx, 100, &[(4, &[1, 2, 3, 4]), (END, &[6])]);
    assert_eq!(shape.scan(&tx, 5).unwrap().count(), 1);
}

/// With the last chunk gone, the record after a short chunk is not the table's rows' but an
/// index's: the chunk is not joined with it, though the two would fit.
#[test]
fn a_join_stays_among_the_rows() {
    let (_c, _magoi, db) = setup("tables_chunks_bound");
    let mut tx = named::begin(&db).unwrap();
    let shape = shape(100);
    let index = index_key(TABLE, 1);
    tx.put(index, b"an index").unwrap();
    for row in 1..=5 {
        put(&shape, &mut tx, row, 5);
    }
    for row in [5, 1, 2, 3] {
        assert!(shape.remove(&mut tx, row).unwrap().is_some());
    }
    assert_chunks(&tx, 100, &[(4, &[4])]);
    let mut bytes = Vec::new();
    tx.record(index).unwrap().read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"an index");
}

/// A write that fits, and one of the same length, change their own chunk alone.
#[test]
fn a_write_changes_its_own_chunk_alone() {
    let (_c, _magoi, db) = setup("tables_chunks_alone");
    let mut tx = named::begin(&db).unwrap();
    let shape = shape(100);
    for row in 1..=12 {
        put(&shape, &mut tx, row, 5);
    }
    let base = tx.commit().unwrap();
    let mut tx = named::begin(&db).unwrap();
    put(&shape, &mut tx, 6, 5);
    put(&shape, &mut tx, 7, 3);
    let head = tx.commit().unwrap();
    let (base, head) = (
        db.view_at(base.index).unwrap(),
        db.view_at(head.index).unwrap(),
    );
    let (before, after) = (chunks(&base, TABLE), chunks(&head, TABLE));
    let changed: Vec<u64> = (before.iter().zip(&after))
        .filter(|(a, b)| a != b)
        .map(|(a, _)| a.0)
        .collect();
    assert_eq!((before.len(), after.len(), changed), (3, 3, vec![8]));
}

/// A load builds the chunks that inserting the rows in order does, at both limits, every
/// one as full as it can be.
#[test]
fn a_load_cuts_as_inserts_in_order_do() {
    let (_c, _magoi, db) = setup_tables("tables_chunks_load");
    let mut rng = Rng::new(5);
    for (max, n) in [(DEFAULT_CHUNK_MAX, 60), (CHUNK_MAX, 300), (CHUNK_MAX, 1)] {
        let db = db.clone().with_chunk_max(max);
        let columns = [
            Column::new("a", Type::Text),
            Column::new("b", Type::Blob),
            Column::new("c", Type::Integer),
        ];
        let rows: Vec<Vec<Value>> = (0..n)
            .map(|_| {
                let len = rng.below(120) as usize;
                vec![
                    Value::Text(text(&mut rng, len)),
                    value(&mut rng, Type::Blob, true),
                    value(&mut rng, Type::Integer, true),
                ]
            })
            .collect();
        let mut tx = db.begin().unwrap();
        let def = |name| TableDef {
            name,
            columns: &columns,
            indexes: &[],
        };
        let loaded = tx.load_table(&def("loaded"), rows.clone()).unwrap();
        let inserted = tx.create_table(&def("inserted")).unwrap();
        for row in &rows {
            tx.insert(&inserted, row).unwrap();
        }
        let found = chunks(&tx, loaded.id());
        assert!(found.len() > 5 || n == 1, "{} chunks", found.len());
        assert_eq!(found, chunks(&tx, inserted.id()));
        check_chunks(&tx, loaded.id(), max);
        // The first row of each chunk did not fit in the one before.
        for pair in found.windows(2) {
            let first = pair[1].1.iter().position(|&b| b == 0xFF).unwrap() + 1;
            assert!(pair[0].1.len() + first > max);
            assert_eq!(pair[0].0, ids_of(&pair[1].1)[0] - 1);
        }
        // No rows, no chunk.
        let none = tx.load_table(&def("none"), []).unwrap();
        assert_eq!(tx.keys(rows_keys(none.id())).count(), 0);
        for name in ["loaded", "inserted", "none"] {
            tx.drop_table(name).unwrap();
            assert_eq!(tx.keys(rows_keys(loaded.id())).count(), 0);
        }
    }
}

/// The tests' tables are cut at 64 bytes, by the handle and by the merge; a handle and a
/// merge function may each be given another limit, and either reads what the other cut.
#[test]
fn the_handle_and_the_merge_each_cut_at_their_own_limit() {
    let columns = [Column::new("a", Type::Text)];
    let row = || [Value::text("x".repeat(10))];
    // The handle's limit, the merge's, and the chunks after 6 rows and then after a merge
    // by the four passes that adds 6: of 30 bytes a row, two to a chunk of 64. A merge that
    // finds a longer chunk than its own limit cuts all of it (1 2, 3, 4, 5 6), where it
    // writes in it.
    for (handle, merge, first, then) in [
        (None, None, 3, 6),
        (Some(CHUNK_MAX), Some(CHUNK_MAX), 1, 1),
        (Some(CHUNK_MAX), None, 1, 7),
        (None, Some(CHUNK_MAX), 3, 3),
    ] {
        let paths = Arc::new(Paths::default());
        let mut function = Tables::new(Collations::new()).counting(paths.clone());
        if let Some(max) = merge {
            function = function.with_chunk_max(max);
        }
        let mut registry = Registry::new();
        function.register(&mut registry);
        let c = client_cluster_with("tables_chunks_limits", |c| c.registry = registry);
        let engine = c.engine(client_settings());
        let mut db = Db::new(&client_partition(&engine, "db", tables::KIND)).unwrap();
        if let Some(max) = handle {
            db = db.with_chunk_max(max);
        }
        let mut tx = db.begin().unwrap();
        let def = TableDef {
            name: "t",
            columns: &columns,
            indexes: &[],
        };
        let t = tx.create_table(&def).unwrap();
        for _ in 0..6 {
            tx.insert(&t, &row()).unwrap();
        }
        tx.commit().unwrap();
        db.reserve_ids(&t, 20).unwrap();
        let view = db.view().unwrap();
        assert_eq!(chunks(&view, t.id()).len(), first);
        let (mut a, mut b) = (db.begin().unwrap(), db.begin().unwrap());
        a.update(&t, 1, &[("a", Value::text("y".repeat(10)))])
            .unwrap();
        for _ in 0..6 {
            b.insert(&t, &row()).unwrap();
        }
        a.commit().unwrap();
        b.commit().unwrap();
        assert_eq!((paths.whole(), paths.passes()), (0, 1));
        let view = db.view().unwrap();
        assert_eq!(chunks(&view, t.id()).len(), then, "{handle:?} {merge:?}");
        let ids: Vec<u64> = (view.rows(&t, 0).unwrap()).map(|r| r.unwrap().0).collect();
        assert_eq!(ids, (1..=12).collect::<Vec<_>>());
    }
}
