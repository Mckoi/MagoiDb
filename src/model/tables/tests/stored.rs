//! Values whose bytes are not in memory (`docs/sql-server-plan.md`, section 7): an upload stored
//! by every write, what refuses one, references and what ends them, and the longest values that a
//! read loads and an index holds.

use std::io::Read;

use super::support::{Sim, conflict, setup_tables};
use crate::engine::{self, RecordKey, Snapshot, Uploaded};
use crate::model::tables::store::loaded;
use crate::model::tables::{
    Collations, Column, Db, Error, Index, KIND, MAX_INDEXED, Rejection, StoredBlob, Table,
    TableDef, Type, Value,
};
use crate::test_support::{
    client_cluster_with_lines, client_partition, client_settings, outlive_the_line,
};

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i ^ (i >> 7) ^ 0x35) as u8).collect()
}

fn upload(db: &Db<Sim>, bytes: &[u8]) -> Uploaded {
    let mut upload = db.upload();
    upload.append(bytes).unwrap();
    upload.finish().unwrap()
}

/// `files`: a name, which an index names, and two BLOB columns, of which one names the second.
fn files(db: &Db<Sim>) -> Table {
    let mut tx = db.begin().unwrap();
    let table = tx
        .create_table(&TableDef {
            name: "files",
            columns: &[
                Column::new("name", Type::Text),
                Column::new("data", Type::Blob),
                Column::new("tag", Type::Blob),
            ],
            indexes: &[
                Index::new("by_name", &["name"]).unique(),
                Index::new("by_tag", &["tag"]),
            ],
        })
        .unwrap();
    tx.commit().unwrap();
    table
}

/// The model's own refusal.
fn refusal(err: &engine::Error) -> &Error {
    Error::of(err).unwrap_or_else(|| panic!("not the model's: {err}"))
}

fn row(name: &str, data: Value) -> Vec<Value> {
    vec![Value::text(name), data, Value::Null]
}

fn data(db: &Db<Sim>, table: &Table, row: u64) -> Value {
    let row = db.view().unwrap().get(table, row).unwrap();
    row.unwrap()[1].clone()
}

/// The box keeps a value as wide as it was.
#[test]
fn a_value_is_no_wider_for_one_that_is_stored() {
    assert_eq!(size_of::<Value>(), size_of::<(u64, Vec<u8>)>());
}

/// By an insert, an update and a load, one upload in several rows, and the bytes there after every
/// commit. The insert leases its row ids, so that its commit is off the head and merged.
#[test]
fn an_upload_is_stored_by_every_write() {
    let (_c, _magoi, db) = setup_tables("tables_stored_writes");
    let table = files(&db);
    let bytes = pattern(3_000);
    let value = Value::upload(upload(&db, &bytes));
    assert_eq!(value.type_of(), Some(Type::Blob));
    let mut tx = db.begin().unwrap();
    let before = tx.base().index;
    let rows = [
        row("a", value.clone()),
        row("b", value.clone()),
        row("c", Value::Null),
    ];
    let ids = tx.insert_rows(&table, &rows).unwrap();
    // Read whole, like any large value.
    assert_eq!(
        tx.get(&table, ids[0]).unwrap().unwrap()[1],
        Value::Blob(bytes.clone())
    );
    let head = tx.commit().unwrap();
    assert!(head.index > before + 1, "the lease came first");
    for id in &ids[..2] {
        assert_eq!(data(&db, &table, *id), Value::Blob(bytes.clone()));
    }
    // In place of a large value, of an inline one and of none.
    let other = pattern(900);
    let given = Value::upload(upload(&db, &other));
    for id in &ids {
        let mut tx = db.begin().unwrap();
        tx.update(&table, *id, &[("data", given.clone())]).unwrap();
        tx.commit().unwrap();
        assert_eq!(data(&db, &table, *id), Value::Blob(other.clone()));
        let mut tx = db.begin().unwrap();
        tx.update(&table, *id, &[("data", Value::blob([1]))])
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(data(&db, &table, *id), Value::blob([1]));
    }
    let mut tx = db.begin().unwrap();
    let loaded = tx
        .load_table(
            &TableDef {
                name: "loaded",
                columns: &[Column::new("data", Type::Blob)],
                indexes: &[],
            },
            [vec![value.clone()], vec![Value::blob([2])]],
        )
        .unwrap();
    tx.commit().unwrap();
    let view = db.view().unwrap();
    assert_eq!(view.get(&loaded, 1).unwrap().unwrap(), [Value::Blob(bytes)]);
}

/// Of no bytes, it is the empty value, which is never large.
#[test]
fn an_upload_of_nothing_is_the_empty_value() {
    let (_c, _magoi, db) = setup_tables("tables_stored_empty");
    let table = files(&db);
    let value = Value::upload(upload(&db, b""));
    assert_eq!(value, Value::blob([]));
    let mut tx = db.begin().unwrap();
    let id = tx.insert(&table, &row("a", value)).unwrap();
    tx.commit().unwrap();
    assert_eq!(data(&db, &table, id), Value::blob([]));
}

/// Two transactions that store it conflict, and the second stores it again, nothing sent twice; and
/// a commit between leaves an adopted value to be merged.
#[test]
fn an_upload_serves_a_transaction_run_again() {
    let (_c, _magoi, db) = setup_tables("tables_stored_again");
    let table = files(&db);
    let bytes = pattern(2_000);
    let value = Value::upload(upload(&db, &bytes));
    let mut tx = db.begin().unwrap();
    let id = tx.insert(&table, &row("a", Value::Null)).unwrap();
    tx.commit().unwrap();
    let store = || {
        let mut tx = db.begin().unwrap();
        tx.update(&table, id, &[("data", value.clone())]).unwrap();
        tx
    };
    let (first, second) = (store(), store());
    first.commit().unwrap();
    conflict(second.commit());
    let again = store();
    // Another row's commit, so that the merge replays the rows.
    let mut other = db.begin().unwrap();
    other.insert(&table, &row("b", Value::Null)).unwrap();
    other.commit().unwrap();
    again.commit().unwrap();
    assert_eq!(data(&db, &table, id), Value::Blob(bytes));
}

/// Each refused before any edit: the transaction has nothing to send.
#[test]
fn an_upload_is_refused_where_it_cannot_be_stored() {
    let (_c, engine, db) = setup_tables("tables_stored_refused");
    let table = files(&db);
    engine
        .create_partition("other", "tables", crate::test_support::client_caps())
        .unwrap();
    let other = Db::new(&engine.partition("other").unwrap()).unwrap();
    let here = Value::upload(upload(&db, &pattern(500)));
    let there = Value::upload(upload(&other, &pattern(500)));
    let mut tx = db.begin().unwrap();
    let id = tx.insert(&table, &row("a", here.clone())).unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let chosen = table.choose(&["data"]).unwrap();
    let chosen = chosen.by_reference(&["data"]).unwrap();
    let reference = tx.get_of(&table, &chosen, id).unwrap().unwrap().remove(0);
    let refused = |err: engine::Error, column: &str, because: &str| match Error::of(&err) {
        Some(Error::NotStorable { column: c, why }) => {
            assert_eq!((c.as_str(), why.contains(because)), (column, true), "{err}");
        }
        _ => panic!("{err}"),
    };
    let tagged = vec![Value::text("b"), Value::Null, here.clone()];
    refused(tx.insert(&table, &tagged).unwrap_err(), "tag", "index");
    refused(
        tx.insert(&table, &row("b", there)).unwrap_err(),
        "data",
        "another partition",
    );
    let copied = row("b", reference);
    refused(tx.insert(&table, &copied).unwrap_err(), "data", "reference");
    refused(
        tx.update(&table, id, &[("tag", here.clone())]).unwrap_err(),
        "tag",
        "index",
    );
    let load = tx.load_table(
        &TableDef {
            name: "loaded",
            columns: &[Column::new("data", Type::Blob)],
            indexes: &[Index::new("by_data", &["data"])],
        },
        [vec![here.clone()]],
    );
    refused(load.unwrap_err(), "data", "index");
    // A column of another type, and a fill value, as they refuse any.
    let named = vec![here.clone(), Value::Null, Value::Null];
    let wrong = tx.insert(&table, &named).unwrap_err();
    assert!(matches!(refusal(&wrong), Error::WrongValue { .. }));
    let fill = tx.add_column(&table, &Column::new("more", Type::Blob), &here);
    assert!(matches!(
        refusal(&fill.unwrap_err()),
        Error::BadDefinition(_)
    ));
    assert!(!tx.is_ended());
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
}

fn read(reads: Result<engine::Record<'_, impl engine::BlockStore>, engine::Error>) -> Vec<u8> {
    let mut bytes = Vec::new();
    reads.unwrap().read_to_end(&mut bytes).unwrap();
    bytes
}

fn blob(value: &Value) -> &StoredBlob {
    match value {
        Value::Stored(blob) => blob,
        value => panic!("no reference: {value:?}"),
    }
}

/// A large value given by reference is not read, an inline one is given as it is, and each is the
/// transaction's or the view's that gave it, until the transaction writes the row.
#[test]
fn a_reference_is_read_by_who_was_given_it_until_the_row_changes() {
    let (_c, _magoi, db) = setup_tables("tables_stored_references");
    let table = files(&db);
    let bytes = pattern(2_500);
    let mut tx = db.begin().unwrap();
    let rows = ["a", "b", "c", "d"].map(|name| row(name, Value::Blob(bytes.clone())));
    let ids = tx.insert_rows(&table, &rows).unwrap();
    let small = tx
        .insert(&table, &row("small", Value::blob([1, 2])))
        .unwrap();
    tx.commit().unwrap();

    let chosen = table.choose(&["name", "data"]).unwrap();
    let chosen = chosen.by_reference(&["data"]).unwrap();
    let mut tx = db.begin().unwrap();
    let view = db.view().unwrap();
    loaded();
    let refer = |tx: &crate::model::tables::Tx<Sim>, id| {
        let row = tx.get_of(&table, &chosen, id).unwrap().unwrap();
        assert!(matches!(&row[0], Value::Text(_)));
        row[1].clone()
    };
    assert_eq!(refer(&tx, small), Value::blob([1, 2]));
    let first = refer(&tx, ids[0]);
    let every: Vec<Value> = (tx.rows_of(&table, &chosen, 0).unwrap())
        .map(|row| row.unwrap().1[1].clone())
        .collect();
    assert_eq!(every[0], first);
    assert_eq!(blob(&first).len(), 2_500);
    assert_eq!(loaded(), 0, "a large value read");
    assert_eq!(read(tx.open_stored(blob(&first))), bytes);

    let no_reference = |err: engine::Error| assert!(matches!(refusal(&err), Error::NoReference));
    // Another's, and a view's own.
    let others = view.get_of(&table, &chosen, ids[0]).unwrap().unwrap();
    assert_eq!(read(view.open_stored(blob(&others[1]))), bytes);
    no_reference(tx.open_stored(blob(&others[1])).unwrap_err());
    no_reference(view.open_stored(blob(&first)).unwrap_err());
    // An upload is stored, not read.
    let uploaded = Value::upload(upload(&db, &bytes));
    no_reference(tx.open_stored(blob(&uploaded)).unwrap_err());

    // Written, whatever of it: by an update, twice, so that the row's version says nothing, and by
    // a delete. A reference given since is good, and the other rows' stay so.
    tx.update(&table, ids[0], &[("name", Value::text("z"))])
        .unwrap();
    no_reference(tx.open_stored(blob(&first)).unwrap_err());
    let again = refer(&tx, ids[0]);
    assert_eq!(read(tx.open_stored(blob(&again))), bytes);
    let other = pattern(2_500).into_iter().rev().collect::<Vec<_>>();
    tx.update(&table, ids[0], &[("data", Value::Blob(other.clone()))])
        .unwrap();
    no_reference(tx.open_stored(blob(&again)).unwrap_err());
    assert_eq!(read(tx.open_stored(blob(&refer(&tx, ids[0])))), other);
    tx.delete(&table, ids[1]).unwrap();
    no_reference(tx.open_stored(blob(&every[1])).unwrap_err());
    assert_eq!(read(tx.open_stored(blob(&every[2]))), bytes);
    tx.drop_table("files").unwrap();
    no_reference(tx.open_stored(blob(&every[2])).unwrap_err());
}

/// A write stopped at any moment before its first edit has changed nothing, and takes no reference
/// away.
#[test]
fn a_write_stopped_before_its_edits_keeps_references() {
    let (_c, _magoi, db) = setup_tables("tables_stored_stopped");
    let table = files(&db);
    let bytes = pattern(2_500);
    let mut tx = db.begin().unwrap();
    let id = tx
        .insert(&table, &row("a", Value::Blob(bytes.clone())))
        .unwrap();
    tx.commit().unwrap();
    let chosen = table.choose(&["data"]).unwrap();
    let chosen = chosen.by_reference(&["data"]).unwrap();
    for delete in [false, true] {
        let (mut before, mut part_way, mut done) = (0, 0, false);
        for n in 1.. {
            let mut tx = db.begin().unwrap();
            let given = tx.get_of(&table, &chosen, id).unwrap().unwrap()[0].clone();
            let flag = engine::StopFlag::after(n);
            let written = tx.stoppable(&flag, |tx| match delete {
                true => tx.delete(&table, id).map(|_| ()),
                false => tx.update(&table, id, &[("name", Value::text("z"))]),
            });
            match (written.is_ok(), tx.is_ended()) {
                (true, _) => done = true,
                (false, true) => part_way += 1,
                (false, false) => {
                    before += 1;
                    assert_eq!(read(tx.open_stored(blob(&given))), bytes, "at look {n}");
                }
            }
            if done {
                break;
            }
        }
        assert!(before > 0 && part_way > 0, "{before} and {part_way}");
    }
}

#[test]
fn a_value_not_in_memory_is_not_compared() {
    let (_c, _magoi, db) = setup_tables("tables_stored_compared");
    let table = files(&db);
    let stored = Value::upload(upload(&db, &[30]));
    let tx = db.begin().unwrap();
    let key = std::slice::from_ref(&stored);
    let refused = tx.index_from(&table, "by_tag", key).map(|_| ());
    assert!(matches!(
        refusal(&refused.unwrap_err()),
        Error::WrongValue { .. }
    ));
    let collations = Collations::new();
    for other in [&Value::blob([30]), &stored] {
        assert_eq!(collations.compare(None, other, &stored), None);
        assert_eq!(collations.compare(None, &stored, other), None);
    }
}

#[test]
fn a_reference_is_to_a_blob_column_chosen() {
    let (_c, _magoi, db) = setup_tables("tables_stored_chosen");
    let table = files(&db);
    let chosen = || table.choose(&["name", "data"]).unwrap();
    let refused = |columns: &[&str]| chosen().by_reference(columns).unwrap_err();
    assert!(matches!(refused(&["tag"]), Error::NoColumn(c) if c == "tag"));
    assert!(matches!(refused(&["nosuch"]), Error::NoColumn(_)));
    assert!(matches!(
        refused(&["data", "name"]),
        Error::WrongValue { .. }
    ));
}

/// A value longer than the transaction loads is refused by what would read it, and by nothing else.
#[test]
fn a_read_loads_no_value_longer_than_it_may() {
    let (_c, _magoi, db) = setup_tables("tables_stored_most");
    let table = files(&db);
    let mut tx = db.begin().unwrap();
    let id = tx
        .insert(&table, &row("a", Value::Blob(pattern(1_001))))
        .unwrap();
    let just = tx
        .insert(&table, &row("b", Value::Blob(pattern(1_000))))
        .unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    tx.set_most_loaded(1_000);
    let too_long = |err: engine::Error| {
        let expected = Error::ValueTooLong {
            len: 1_001,
            limit: 1_000,
        };
        assert_eq!(refusal(&err).to_string(), expected.to_string());
    };
    loaded();
    too_long(tx.get(&table, id).unwrap_err());
    too_long(tx.rows(&table, 0).unwrap().next().unwrap().unwrap_err());
    assert_eq!(loaded(), 0);
    assert!(tx.get(&table, just).unwrap().is_some());
    let name = table.choose(&["name"]).unwrap();
    assert!(tx.get_of(&table, &name, id).unwrap().is_some());
    tx.update(&table, id, &[("name", Value::text("z"))])
        .unwrap();
    tx.delete(&table, id).unwrap();
    tx.commit().unwrap();
}

/// An index holds nothing longer than it may: not from a write, nor from a build, each refused from
/// the length alone, before any edit.
#[test]
fn an_index_holds_no_value_longer_than_it_may() {
    let (_c, _magoi, db) = setup_tables("tables_stored_indexed");
    let table = files(&db);
    let long = MAX_INDEXED as usize + 1;
    let too_long = |err: engine::Error| {
        let is = matches!(refusal(&err), Error::TooLongToIndex { len } if *len == MAX_INDEXED + 1);
        assert!(is, "{err}");
    };
    let mut tx = db.begin().unwrap();
    let tagged = |len| vec![Value::text("a"), Value::Null, Value::Blob(vec![7; len])];
    too_long(tx.insert(&table, &tagged(long)).unwrap_err());
    let id = tx.insert(&table, &tagged(long - 1)).unwrap();
    let tag = Value::Blob(vec![8; long]);
    too_long(tx.update(&table, id, &[("tag", tag)]).unwrap_err());
    // In the column no index names it is stored, and then no index is built there.
    tx.update(&table, id, &[("data", Value::Blob(vec![9; long]))])
        .unwrap();
    assert!(!tx.is_ended());
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    loaded();
    let build = tx.create_index(&table, &Index::new("by_data", &["data"]));
    too_long(build.unwrap_err());
    assert_eq!(loaded(), 0);
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
}

/// An index built while another client stores a longer value in its column: whichever commits
/// second is a serialization failure, and refused by the rule when it is run again.
#[test]
fn an_index_built_beside_a_long_value_is_refused_in_either_order() {
    for build_first in [true, false] {
        let name = format!("tables_stored_beside_{build_first}");
        let (_c, _magoi, db) = setup_tables(&name);
        let table = files(&db);
        let mut tx = db.begin().unwrap();
        let id = tx.insert(&table, &row("a", Value::blob([1]))).unwrap();
        tx.commit().unwrap();
        let value = Value::upload(upload(&db, &vec![9; MAX_INDEXED as usize + 1]));
        let index = Index::new("by_data", &["data"]);
        let build = |db: &Db<Sim>| {
            let mut tx = db.begin().unwrap();
            let table = tx.table("files").unwrap().unwrap();
            tx.create_index(&table, &index).map(|_| tx)
        };
        let store = |db: &Db<Sim>| {
            let mut tx = db.begin().unwrap();
            let table = tx.table("files").unwrap().unwrap();
            let written = tx.update(&table, id, &[("data", value.clone())]);
            written.map(|()| tx)
        };
        let (built, stored) = (build(&db).unwrap(), store(&db).unwrap());
        let (first, second) = match build_first {
            true => (built, stored),
            false => (stored, built),
        };
        first.commit().unwrap();
        let err = second.commit().unwrap_err();
        let rejected = Rejection::of(&err);
        assert!(
            matches!(rejected, Some(Rejection::Serialization { table: t, .. }) if t == table.id()),
            "{err}"
        );
        let again = match build_first {
            true => store(&db).map(|_| ()),
            false => build(&db).map(|_| ()),
        };
        let err = again.unwrap_err();
        match build_first {
            true => assert!(matches!(refusal(&err), Error::NotStorable { .. })),
            false => assert!(matches!(refusal(&err), Error::TooLongToIndex { .. })),
        }
    }
}

/// A `Snapshot` of `tables` still reads a large value's record, whatever wrote it.
#[test]
fn an_uploads_record_is_like_any_large_values() {
    let (_c, _magoi, db) = setup_tables("tables_stored_record");
    let table = files(&db);
    let bytes = pattern(700);
    let mut tx = db.begin().unwrap();
    let value = Value::upload(upload(&db, &bytes));
    let id = tx.insert(&table, &row("a", value)).unwrap();
    tx.commit().unwrap();
    let view = db.view().unwrap();
    assert_eq!(read(view.large(&table, id, "data")), bytes);
    let keys: Vec<RecordKey> = crate::model::tables::store::large_keys(&view, table.id());
    assert_eq!(keys.len(), 1);
    assert_eq!(Snapshot::len(&view, keys[0]).unwrap(), 700);
}

/// An upload that is too old is refused before the write's first edit, so the transaction
/// goes on, and commits what else it wrote.
#[test]
fn an_upload_that_expired_changes_nothing() {
    let c = client_cluster_with_lines("tables_stored_expired");
    let engine = c.engine(client_settings());
    let db = Db::new(&client_partition(&engine, "db", KIND)).unwrap();
    let table = files(&db);
    let old = Value::upload(upload(&db, &pattern(500)));
    let mut tx = db.begin().unwrap();
    let id = tx.insert(&table, &row("a", Value::Null)).unwrap();
    tx.commit().unwrap();
    outlive_the_line(&c);

    let mut tx = db.begin().unwrap();
    let expired = |err: &engine::Error| matches!(err, engine::Error::UploadExpired);
    let rows = [row("b", Value::Null), row("c", old.clone())];
    assert!(expired(&tx.insert_rows(&table, &rows).unwrap_err()));
    assert!(expired(
        &tx.update(&table, id, &[("data", old)]).unwrap_err()
    ));
    // A transaction with no changes commits nothing, and gives its base.
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);

    let mut tx = db.begin().unwrap();
    assert_eq!(tx.base(), base);
    assert!(tx.insert_rows(&table, &rows).is_err());
    tx.insert(&table, &row("d", Value::upload(upload(&db, b"new"))))
        .unwrap();
    tx.commit().unwrap();
    let view = db.view().unwrap();
    let names: Vec<_> = (view.rows(&table, 0).unwrap())
        .map(|row| row.unwrap().1[0].clone())
        .collect();
    assert_eq!(names, [Value::text("a"), Value::text("d")]);
}
