//! Changes of schema in the merge (`docs/schema-change-plan.md`, sections 6 and 7):
//! every pair of create, drop and alter from one base, on one table and on two, with
//! one committed and the other a serialization failure that goes through when run
//! again; a row commit beside each; the rows of section 7's table that need no
//! catch-up; a lease beside an alter; and logs and schemas the handle would not write,
//! each a violation with no detail.

use super::support::{Sim, conflict, model_err, serialization, setup_tables, transact};
use crate::engine;
use crate::model::Log;
use crate::model::tables::catalog;
use crate::model::tables::handle::LogEntry;
use crate::model::tables::lease::{finish, prepare};
use crate::model::tables::{
    Column, Db, Error, Index, LOG, SCHEMA_CHANGES, STAMP, Table, TableDef, Type, Value, index_key,
    schema_key,
};

fn columns() -> Vec<Column> {
    vec![
        Column::new("k", Type::Integer).not_null(),
        Column::new("name", Type::Text),
    ]
}

/// Tables `t` and `u`, each with an index on `k` (`by_k` on `t`, `u_by_k` on `u`: an
/// index's name is unique in the partition) and three rows, and ids reserved.
fn two_tables(db: &Db<Sim>) -> (Table, Table) {
    let cols = columns();
    let mut tx = db.begin().unwrap();
    let mut make = |name, index: &str| {
        tx.create_table(&TableDef {
            name,
            columns: &cols,
            indexes: &[Index::new(index, &["k"])],
        })
        .unwrap()
    };
    let (t, u) = (make("t", "by_k"), make("u", "u_by_k"));
    for k in [3, 1, 2] {
        tx.insert(&t, &row(k)).unwrap();
        tx.insert(&u, &row(k)).unwrap();
    }
    tx.commit().unwrap();
    db.reserve_ids(&t, 32).unwrap();
    db.reserve_ids(&u, 32).unwrap();
    (t, u)
}

fn row(k: i64) -> Vec<Value> {
    vec![Value::Integer(k), Value::text(format!("n{k}"))]
}

/// A change of schema a client makes, from one base.
#[derive(Debug, Clone, Copy)]
enum Change {
    /// Creates a table of this name.
    Create(&'static str),
    /// Drops the table of this name.
    Drop(&'static str),
    /// Adds a column to the table of this name.
    Alter(&'static str),
}

/// Makes `change` in `tx`, fetching the table it names.
fn make(tx: &mut crate::model::tables::Tx<Sim>, change: Change) -> Result<(), engine::Error> {
    match change {
        Change::Create(name) => tx
            .create_table(&TableDef {
                name,
                columns: &columns(),
                indexes: &[],
            })
            .map(drop),
        Change::Drop(name) => tx.drop_table(name),
        Change::Alter(name) => {
            let Some(table) = tx.table(name)? else {
                return Err(Error::NoTable(name.to_string()).into());
            };
            let column = Column::new(format!("c{}", tx.base().index), Type::Integer);
            tx.add_column(&table, &column, &Value::Integer(9)).map(drop)
        }
    }
}

/// Every pair of changes of schema from one base: the second is a serialization
/// failure, of the catalog or (for a drop after an alter of its table) of the table,
/// and goes through when run again.
#[test]
fn every_change_of_schema_conflicts_with_every_other() {
    use Change::*;
    let cases = [
        (Alter("t"), Alter("t"), 0),
        (Alter("t"), Alter("u"), 0),
        (Create("x"), Alter("t"), 0),
        (Alter("t"), Create("x"), 0),
        (Drop("u"), Alter("t"), 0),
        (Alter("t"), Drop("u"), 0),
        (Drop("t"), Alter("t"), 0),
        (Alter("t"), Drop("t"), 1),
        (Create("x"), Drop("u"), 0),
        (Drop("u"), Create("x"), 0),
        (Create("x"), Create("y"), 0),
        (Drop("t"), Drop("u"), 0),
    ];
    for (i, &(first, second, table)) in cases.iter().enumerate() {
        let (_c, _magoi, db) = setup_tables(&format!("tables_alter_merge_pairs_{i}"));
        let (t, _) = two_tables(&db);
        let mut a = db.begin().unwrap();
        let mut b = db.begin().unwrap();
        make(&mut a, first).unwrap();
        make(&mut b, second).unwrap();
        a.commit().unwrap();
        let expected = if table == 1 {
            serialization(t.id(), 0)
        } else {
            serialization(0, 0)
        };
        assert_eq!(conflict(b.commit()), expected, "{first:?} then {second:?}");
        let again = transact(&db, |tx| make(tx, second));
        match (first, second) {
            // The table is gone: run again, the alter finds no table.
            (Drop("t"), Alter("t")) => {
                assert!(matches!(model_err(again), Error::NoTable(_)));
            }
            _ => {
                again.unwrap();
            }
        }
    }
}

/// A row commit merges beside each kind of change of schema, in either order, but for
/// an alter of its own table committed first.
#[test]
fn a_row_commit_merges_beside_changes_of_schema() {
    use Change::*;
    for (i, change) in [Create("x"), Drop("u"), Alter("t"), Alter("u")]
        .into_iter()
        .enumerate()
    {
        let (_c, _magoi, db) = setup_tables(&format!("tables_alter_merge_rows_{i}"));
        let (t, _) = two_tables(&db);
        // The row first, then the change.
        let mut a = db.begin().unwrap();
        let mut b = db.begin().unwrap();
        let r = a.insert(&t, &row(7)).unwrap();
        make(&mut b, change).unwrap();
        a.commit().unwrap();
        b.commit().unwrap();
        let view = db.view().unwrap();
        let t_now = view.table("t").unwrap().unwrap();
        let read = view.get(&t_now, r).unwrap().unwrap();
        assert_eq!(read[..2], row(7)[..]);
        if matches!(change, Alter("t")) {
            assert_eq!(read[2], Value::Integer(9), "the fill value");
        }
        // On a cluster of its own, the change first, then the row.
        let (_c, _magoi, db) = setup_tables(&format!("tables_alter_merge_rows_back_{i}"));
        let (t, _) = two_tables(&db);
        let mut a = db.begin().unwrap();
        let mut b = db.begin().unwrap();
        make(&mut a, change).unwrap();
        let r = b.insert(&t, &row(8)).unwrap();
        a.commit().unwrap();
        let result = b.commit();
        if matches!(change, Alter("t")) {
            assert_eq!(conflict(result), serialization(t.id(), 0));
            // Run again with the table fetched again, it goes through.
            let (r, _) = transact(&db, |tx| {
                let t = tx.table("t")?.unwrap();
                let mut values = row(8);
                values.push(Value::Null);
                tx.insert(&t, &values)
            })
            .unwrap();
            let view = db.view().unwrap();
            let t = view.table("t").unwrap().unwrap();
            assert_eq!(view.get(&t, r).unwrap().unwrap()[2], Value::Null);
        } else {
            result.unwrap();
            let view = db.view().unwrap();
            let t = view.table("t").unwrap().unwrap();
            assert_eq!(view.get(&t, r).unwrap().unwrap()[..2], row(8)[..]);
        }
    }
}

/// Section 7's rows that need no catch-up, beside a write to the table's rows: a drop
/// of a column and of an index merge, and a build on another table's base is taken
/// whole.
#[test]
fn drops_and_builds_merge_beside_rows() {
    let (_c, _magoi, db) = setup_tables("tables_alter_merge_drops");
    let (t, u) = two_tables(&db);
    // Inserts into t | drops a column of t.
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    let r = a.insert(&t, &row(10)).unwrap();
    let t2 = b.drop_column(&t, "name").unwrap();
    a.commit().unwrap();
    b.commit().unwrap();
    let view = db.view().unwrap();
    assert_eq!(view.get(&t2, r).unwrap(), Some(vec![Value::Integer(10)]));
    // Inserts into t | drops an index of t: its record goes.
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.insert(&t2, &[Value::Integer(11)]).unwrap();
    let t3 = b.drop_index(&t2, "by_k").unwrap();
    a.commit().unwrap();
    b.commit().unwrap();
    let raw = db.partition().view().unwrap();
    assert!(raw.get(index_key(t.id(), 1)).unwrap().is_empty());
    assert_eq!(db.view().unwrap().table("t").unwrap().unwrap(), t3);
    // Inserts into u | builds an index on t: taken whole.
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.insert(&u, &row(12)).unwrap();
    let t4 = b.create_index(&t3, &Index::new("by_k2", &["k"])).unwrap();
    let built = b
        .index_from(&t4, "by_k2", &[])
        .unwrap()
        .map(Result::unwrap)
        .collect::<Vec<_>>();
    a.commit().unwrap();
    b.commit().unwrap();
    let view = db.view().unwrap();
    let found: Vec<u64> = view
        .index_from(&t4, "by_k2", &[])
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(found, built);
    assert_eq!(found.len(), 5);
}

/// A build that loses to a change of schema elsewhere is a serialization failure of the
/// catalog, and is built again; a row commit after a build of its table, from the same
/// base, is a serialization failure of the table. (A build after row commits is caught
/// up: `catch_up.rs`.)
#[test]
fn a_build_loses_to_a_change_of_schema_anywhere() {
    let (_c, _magoi, db) = setup_tables("tables_alter_merge_build_lost");
    let (t, _) = two_tables(&db);
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    make(&mut a, Change::Create("x")).unwrap();
    b.create_index(&t, &Index::new("by_name", &["name"]))
        .unwrap();
    a.commit().unwrap();
    assert_eq!(conflict(b.commit()), serialization(0, 0));
    transact(&db, |tx| {
        let t = tx.table("t")?.unwrap();
        tx.create_index(&t, &Index::new("by_name", &["name"]))
    })
    .unwrap();
    // Builds an index on t | inserts into t.
    let t = db.view().unwrap().table("t").unwrap().unwrap();
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.create_index(&t, &Index::new("by_k2", &["k"])).unwrap();
    b.insert(&t, &row(20)).unwrap();
    a.commit().unwrap();
    assert_eq!(conflict(b.commit()), serialization(t.id(), 0));
}

/// A lease of a table's ids merges beside an alter of it, in either order: it needs
/// only that the table is there.
#[test]
fn a_lease_merges_beside_an_alter() {
    let (_c, _magoi, db) = setup_tables("tables_alter_merge_lease");
    let (t, _) = two_tables(&db);
    let lease = prepare(db.partition(), &t, 8).unwrap();
    let mut a = db.begin().unwrap();
    let t2 = a
        .add_column(&t, &Column::new("x", Type::Integer), &Value::Null)
        .unwrap();
    a.commit().unwrap();
    finish(lease).unwrap();
    let lease = prepare(db.partition(), &t2, 8).unwrap();
    let mut a = db.begin().unwrap();
    a.drop_column(&t2, "x").unwrap();
    finish(lease).unwrap();
    a.commit().unwrap();
}

/// A commit's merged log keeps its `Alter`.
#[test]
fn the_merged_log_keeps_the_alter() {
    let (_c, _magoi, db) = setup_tables("tables_alter_merge_log");
    let (t, u) = two_tables(&db);
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    a.insert(&u, &row(4)).unwrap();
    b.add_column(&t, &Column::new("x", Type::Integer), &Value::Null)
        .unwrap();
    let ha = a.commit().unwrap();
    let hb = b.commit().unwrap();
    assert_eq!(hb.index, ha.index + 1);
    let log = db.partition().view().unwrap().get(LOG).unwrap();
    let mut alter = Vec::new();
    use crate::model::Entry;
    LogEntry::Alter { table: t.id() }.encode(&mut alter);
    assert_eq!(log[4..], alter[..]);
}

/// A bare commit off the head, with its log and stamp written by hand: `edit` makes
/// its changes and `entries` its log.
fn bare_commit(
    db: &Db<Sim>,
    u: &Table,
    edit: impl FnOnce(&mut engine::Tx<Sim>),
    entries: &[LogEntry],
) -> Result<engine::Head, engine::Error> {
    let mut bare = db.partition().begin().unwrap();
    let base = bare.base().index;
    // Move the head, leaving t alone.
    let mut a = db.begin().unwrap();
    a.insert(u, &row(30)).unwrap();
    a.commit().unwrap();
    edit(&mut bare);
    let mut log = Log::new(LOG);
    for entry in entries {
        log.push(&mut bare, entry).unwrap();
    }
    log.finish(&mut bare).unwrap();
    bare.put(STAMP, &base.to_le_bytes()).unwrap();
    bare.commit()
}

/// An index of the base changed only in the constraint mark is a violation with no
/// detail, as any changed index is: the handle never changes one.
#[test]
fn an_index_changed_only_in_its_mark_is_a_violation() {
    let (_c, _magoi, db) = setup_tables("tables_alter_merge_mark");
    let (t, u) = two_tables(&db);
    let mut tx = db.begin().unwrap();
    tx.create_index(&t, &Index::new("uq", &["k"]).unique())
        .unwrap();
    tx.commit().unwrap();
    let alter = [LogEntry::Alter { table: t.id() }];
    let result = bare_commit(
        &db,
        &u,
        |tx| {
            let mut schema = catalog::schema(tx, t.id()).unwrap().unwrap();
            let at = schema
                .indexes
                .iter()
                .position(|i| i.def.name() == "uq")
                .unwrap();
            assert!(!schema.indexes[at].def.is_constraint());
            schema.indexes[at].def = Index::unique_key("uq", &["k"]).with_prefix();
            tx.put(schema_key(t.id()), &schema.encode()).unwrap();
        },
        &alter,
    );
    assert_eq!(conflict(result), Vec::<u8>::new());
}

/// A schema that does not follow from the base's, and a log with rows of a table its
/// `Alter` built an index on, are violations with no detail: the handle writes neither.
#[test]
fn what_the_handle_does_not_write_is_a_violation() {
    let (_c, _magoi, db) = setup_tables("tables_alter_merge_violations");
    let (t, u) = two_tables(&db);
    let schema_of = |tx: &engine::Tx<Sim>| catalog::schema(tx, t.id()).unwrap().unwrap();
    let alter = [LogEntry::Alter { table: t.id() }];
    // A change as the handle makes it goes through, written by hand the same way.
    bare_commit(
        &db,
        &u,
        |tx| {
            let schema = schema_of(tx)
                .with_column(
                    &Column::new("by_hand", Type::Integer),
                    &Value::Null,
                    &crate::model::tables::Collations::new(),
                )
                .unwrap();
            tx.put(schema_key(t.id()), &schema.encode()).unwrap();
        },
        &alter,
    )
    .unwrap();
    let t = db.view().unwrap().table("t").unwrap().unwrap();
    assert!(t.column_id("by_hand").is_some());
    // An old column's type changed.
    let result = bare_commit(
        &db,
        &u,
        |tx| {
            let mut schema = schema_of(tx);
            schema.slots[1].column = Column::new("name", Type::Blob);
            tx.put(schema_key(t.id()), &schema.encode()).unwrap();
        },
        &alter,
    );
    assert_eq!(conflict(result), Vec::<u8>::new());
    // A new column NOT NULL with no fill value.
    let result = bare_commit(
        &db,
        &u,
        |tx| {
            let schema = schema_of(tx)
                .with_column(
                    &Column::new("x", Type::Integer).not_null(),
                    &Value::Integer(1),
                    &crate::model::tables::Collations::new(),
                )
                .unwrap();
            let mut schema = schema;
            schema.slots.last_mut().unwrap().fill = None;
            tx.put(schema_key(t.id()), &schema.encode()).unwrap();
        },
        &alter,
    );
    assert_eq!(conflict(result), Vec::<u8>::new());
    // A dropped column brought back.
    let mut tx = db.begin().unwrap();
    tx.drop_column(&t, "name").unwrap();
    tx.commit().unwrap();
    let result = bare_commit(
        &db,
        &u,
        |tx| {
            let mut schema = schema_of(tx);
            schema.slots[1].dropped = false;
            let schema = crate::model::tables::schema::Schema::decode(&schema.encode()).unwrap();
            tx.put(schema_key(t.id()), &schema.encode()).unwrap();
        },
        &alter,
    );
    assert_eq!(conflict(result), Vec::<u8>::new());
    // An index of the base changed.
    let result = bare_commit(
        &db,
        &u,
        |tx| {
            let mut schema = schema_of(tx);
            schema.indexes[0].def = Index::new("by_k", &["k"]).unique().with_prefix();
            tx.put(schema_key(t.id()), &schema.encode()).unwrap();
        },
        &alter,
    );
    assert_eq!(conflict(result), Vec::<u8>::new());
    // A build, and rows of its table in the same log.
    let result = bare_commit(
        &db,
        &u,
        |tx| {
            let (schema, id) = schema_of(tx)
                .with_index(
                    &Index::new("ix", &["k"]),
                    &crate::model::tables::Collations::new(),
                )
                .unwrap();
            tx.put(schema_key(t.id()), &schema.encode()).unwrap();
            tx.put(index_key(t.id(), id), &[]).unwrap();
        },
        &[
            LogEntry::Alter { table: t.id() },
            LogEntry::Table { table: t.id() },
            LogEntry::Row {
                table: t.id(),
                row: 99,
                seen: None,
            },
        ],
    );
    assert_eq!(conflict(result), Vec::<u8>::new());
    // An `Alter` of a table that is not in the base.
    let result = bare_commit(&db, &u, |_| {}, &[LogEntry::Alter { table: 77 }]);
    assert_eq!(conflict(result), Vec::<u8>::new());
    // And the count is as the handle left it: one for each change committed.
    let count = db.partition().view().unwrap().get(SCHEMA_CHANGES).unwrap();
    assert_eq!(count, 2u64.to_be_bytes());
}

/// An alter and rows of the same table in one transaction, merged by the four passes
/// beside another commit's insert into the table: a column added with a fill value, a
/// column holding a large value dropped, an index dropped, a row updated in the indexed
/// column, a row written again over its dropped large value, and a row inserted. The
/// other commit's row reads the fill value, the dropped large value's record is gone,
/// the dropped index's record is gone, and the index left is in order.
#[test]
fn an_alter_and_rows_of_its_table_merge_by_the_four_passes() {
    let (_c, _magoi, db, paths) = super::support::setup_counting("tables_alter_merge_passes");
    let cols = [
        Column::new("k", Type::Integer).not_null(),
        Column::new("name", Type::Text),
        Column::new("data", Type::Blob),
    ];
    let big = vec![0xFE; 700];
    let mut tx = db.begin().unwrap();
    let t = tx
        .create_table(&TableDef {
            name: "t",
            columns: &cols,
            indexes: &[Index::new("by_k", &["k"]), Index::new("by_name", &["name"])],
        })
        .unwrap();
    for (k, data) in [
        (1, Value::blob(big.clone())),
        (2, Value::Null),
        (3, Value::Null),
    ] {
        tx.insert(&t, &[Value::Integer(k), Value::text(format!("n{k}")), data])
            .unwrap();
    }
    tx.commit().unwrap();
    db.reserve_ids(&t, 16).unwrap();
    let data = t.column_id("data").unwrap();
    let by_name = t.schema.index("by_name").unwrap().id;

    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    let ra = a
        .insert(&t, &[Value::Integer(10), Value::text("z"), Value::Null])
        .unwrap();
    let t2 = b
        .add_column(
            &t,
            &Column::new("x", Type::Integer).not_null(),
            &Value::Integer(5),
        )
        .unwrap();
    let t2 = b.drop_column(&t2, "data").unwrap();
    let t2 = b.drop_index(&t2, "by_name").unwrap();
    b.update(&t2, 2, &[("k", Value::Integer(99))]).unwrap();
    b.update(&t2, 1, &[("name", Value::text("w"))]).unwrap();
    let rb = b
        .insert(
            &t2,
            &[Value::Integer(50), Value::text("y"), Value::Integer(7)],
        )
        .unwrap();
    a.commit().unwrap();
    let before = paths.passes();
    b.commit().unwrap();
    assert_eq!(paths.passes(), before + 1, "merged by the four passes");

    let view = db.view().unwrap();
    let t = view.table("t").unwrap().unwrap();
    assert_eq!(t, t2);
    let rows: Vec<(u64, Vec<Value>)> = view.rows(&t, 0).unwrap().map(Result::unwrap).collect();
    let row =
        |k: i64, name: &str, x: i64| vec![Value::Integer(k), Value::text(name), Value::Integer(x)];
    assert_eq!(
        rows,
        [
            (1, row(1, "w", 5)),
            (2, row(99, "n2", 5)),
            (3, row(3, "n3", 5)),
            (ra, row(10, "z", 5)),
            (rb, row(50, "y", 7)),
        ]
    );
    let by_k: Vec<u64> = view
        .index_from(&t, "by_k", &[])
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(by_k, [1, 3, ra, rb, 2]);
    let raw = db.partition().view().unwrap();
    assert!(
        raw.get(crate::model::tables::large_key(t.id(), data, 1))
            .unwrap()
            .is_empty()
    );
    assert!(raw.get(index_key(t.id(), by_name)).unwrap().is_empty());
}

/// An `Alter` after a `Table` entry, which the handle never writes, is a violation with
/// no detail; so is an index built with a collation the merge function lacks, on the
/// path that takes the index whole.
#[test]
fn an_alter_out_of_place_or_with_an_unknown_collation_is_a_violation() {
    let (_c, _magoi, db) = setup_tables("tables_alter_merge_out_of_place");
    let (t, u) = two_tables(&db);
    let schema_of = |tx: &engine::Tx<Sim>| catalog::schema(tx, t.id()).unwrap().unwrap();
    let result = bare_commit(
        &db,
        &u,
        |tx| {
            let schema = schema_of(tx)
                .with_column(
                    &Column::new("x", Type::Integer),
                    &Value::Null,
                    &crate::model::tables::Collations::new(),
                )
                .unwrap();
            tx.put(schema_key(t.id()), &schema.encode()).unwrap();
        },
        &[
            LogEntry::Table { table: t.id() },
            LogEntry::Alter { table: t.id() },
        ],
    );
    assert_eq!(conflict(result), Vec::<u8>::new());
    // A collation the servers lack: the handle has it, the merge function does not.
    let reverse =
        crate::model::tables::Collations::new().with("reverse", |a: &str, b: &str| b.cmp(a));
    let handle = Db::with_collations(db.partition(), reverse).unwrap();
    let mut tx = handle.begin().unwrap();
    let r = tx
        .create_table(&TableDef {
            name: "r",
            columns: &[Column::new("s", Type::Text).collate("reverse")],
            indexes: &[],
        })
        .unwrap();
    tx.insert(&r, &[Value::text("a")]).unwrap();
    tx.commit().unwrap();
    let mut b = handle.begin().unwrap();
    b.create_index(&r, &Index::new("by_s", &["s"])).unwrap();
    let mut a = db.begin().unwrap();
    a.insert(&u, &row(40)).unwrap();
    a.commit().unwrap();
    assert_eq!(conflict(b.commit()), Vec::<u8>::new());
}
