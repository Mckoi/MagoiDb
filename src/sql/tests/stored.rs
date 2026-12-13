//! Large BLOB values that no statement holds in memory (`docs/sql-server-plan.md`, section 7): an
//! upload given as a parameter, which is only ever stored, and a result's values by reference.

use std::io::Read;

use super::support::{assert_invalid, at, check_text, model_err, run, setup_tables};
use crate::model::tables::{self, Db, StoredBlob, Value, loaded};
use crate::sql::{self, Error, Limits, Params, Prepared};
use crate::test_support::SimConnector as Sim;

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i ^ (i >> 7) ^ 0x27) as u8).collect()
}

fn upload(db: &Db<Sim>, len: usize) -> Value {
    let mut upload = db.upload();
    upload.append(&pattern(len)).unwrap();
    Value::upload(upload.finish().unwrap())
}

fn prepared(text: &str) -> Prepared {
    sql::prepare(text).unwrap_or_else(|err| panic!("{text}: {err}"))
}

const FILES: &str = "CREATE TABLE files (id INTEGER PRIMARY KEY, name TEXT, data BLOB, tag BLOB)";

#[test]
fn an_upload_is_stored_by_values_and_set() {
    let (_c, _magoi, db) = setup_tables("sql_stored_writes");
    let mut tx = db.begin().unwrap();
    run(&mut tx, FILES).unwrap();
    let given = Params::positional([upload(&db, 2_000)]);
    let write = |tx: &mut _, text: &str| sql::execute(tx, &prepared(text), &given);
    // One in two rows, by its number and in parentheses; alone; and among several assigned.
    let insert = "INSERT INTO files (id, data) VALUES (1, ?1), (2, (?1)), (3, x'01')";
    assert_eq!(write(&mut tx, insert).unwrap().rows_changed(), 3);
    write(&mut tx, "UPDATE files SET data = ?1 WHERE id = 3").unwrap();
    write(
        &mut tx,
        "UPDATE files SET (name, tag) = ('both', ?1) WHERE id > 1",
    )
    .unwrap();
    let rows = run(&mut tx, "SELECT data, tag FROM files ORDER BY id").unwrap();
    let data = || Value::Blob(pattern(2_000));
    let expected = [[data(), Value::Null], [data(), data()], [data(), data()]];
    assert_eq!(rows.rows(), expected);
    let plan = sql::create_plan(
        &tx,
        &prepared("INSERT INTO files (id, data) VALUES (4, ?)"),
        &given,
    );
    assert!(check_text(&plan.unwrap()).contains("an upload of 2000 bytes"));
    tx.commit().unwrap();
}

/// Wherever the value would have to be in memory, at the parameter, with nothing changed.
#[test]
fn an_upload_is_refused_in_an_expression() {
    let (_c, _magoi, db) = setup_tables("sql_stored_refused");
    let mut tx = db.begin().unwrap();
    run(&mut tx, FILES).unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let given = Params::positional([upload(&db, 500)]);
    let what = "an upload is only stored: it is the whole value of a column in `VALUES` or `SET`";
    for text in [
        "SELECT ? FROM files",
        "SELECT id FROM files WHERE data = ?",
        "SELECT id FROM files WHERE data IN (x'01', ?)",
        "SELECT length(?) FROM files",
        "SELECT id FROM files ORDER BY ?",
        "SELECT id FROM files LIMIT ?",
        "SELECT (SELECT ?) FROM files",
        "INSERT INTO files (id, data) SELECT id, ? FROM files",
        "INSERT INTO files (id, data) VALUES (1, coalesce(?, x'01'))",
        "INSERT INTO files (id, data) VALUES (1, CAST(? AS BLOB))",
        "UPDATE files SET data = coalesce(data, ?)",
        "UPDATE files SET id = 1 WHERE tag = ?",
        "DELETE FROM files WHERE data IS ?",
    ] {
        let refused = sql::prepare(text)
            .and_then(|prepared| sql::execute(&mut tx, &prepared, &given))
            .map(|_| ());
        // A form the grammar does not take says so; the others at the parameter.
        if !matches!(refused, Err(Error::Parse(_))) {
            assert_invalid(refused, what, at(text, "?"));
        }
    }
    // A column of another type, as any value.
    let text = "INSERT INTO files (id, name) VALUES (1, ?)";
    let wrong = sql::execute(&mut tx, &prepared(text), &given);
    assert!(matches!(wrong, Err(Error::Type { .. })), "{wrong:?}");
    // One an index names, by `tables`, before its first edit.
    run(&mut tx, "CREATE INDEX by_tag ON files (tag)").unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let text = "INSERT INTO files (id, tag) VALUES (1, ?)";
    let indexed = model_err(sql::execute(&mut tx, &prepared(text), &given));
    assert!(
        matches!(indexed, tables::Error::NotStorable { .. }),
        "{indexed}"
    );
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
}

/// `files` of four rows, `data` large in all but the last, and `t` of their ids.
fn filled(
    name: &str,
) -> (
    crate::test_support::SimCluster,
    crate::engine::Engine<Sim>,
    Db<Sim>,
) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    run(&mut tx, FILES).unwrap();
    run(&mut tx, "CREATE TABLE t (id INTEGER PRIMARY KEY)").unwrap();
    let values = "VALUES (1, 'a', ?1, ?1), (2, 'b', ?1, ?1), (3, 'c', ?1, ?1), (4, 'd', ?2, ?2)";
    let params = Params::positional([Value::Blob(pattern(1_500)), Value::blob([7])]);
    let insert = prepared(&format!("INSERT INTO files {values}"));
    sql::execute(&mut tx, &insert, &params).unwrap();
    run(&mut tx, "INSERT INTO t VALUES (1), (2), (3), (4)").unwrap();
    tx.commit().unwrap();
    (c, engine, db)
}

/// Each with how many large values it gives by reference and how many it reads whole, and its rows
/// the same as without, once the references are read.
#[test]
fn a_query_on_one_table_gives_large_values_by_reference() {
    let (_c, _magoi, db) = filled("sql_stored_references");
    let mut tx = db.begin().unwrap();
    let cases = [
        ("SELECT * FROM files", 6, 0),
        ("SELECT data, data FROM files WHERE id = 2", 2, 0),
        (
            "SELECT id, data FROM files ORDER BY name DESC LIMIT 2",
            1,
            0,
        ),
        (
            "SELECT data AS d FROM files WHERE id > 1 AND name <> 'c'",
            1,
            0,
        ),
        // Merged into a block of one table.
        ("SELECT data FROM (SELECT * FROM files) f", 3, 0),
        // What the statement does more with is read, and the other column is not.
        ("SELECT data, tag, length(data) FROM files", 3, 3),
        ("SELECT data, tag FROM files WHERE tag <> x'00'", 3, 3),
        ("SELECT tag FROM files ORDER BY tag, id", 0, 3),
        (
            "SELECT data FROM files WHERE (SELECT count(*) FROM t WHERE length(data) > 0) > 0",
            0,
            3,
        ),
        // No query on one table, or one that keeps its rows apart by their values.
        ("SELECT DISTINCT data FROM files", 0, 3),
        ("SELECT min(id), data FROM files GROUP BY name", 0, 3),
        ("SELECT f.data FROM files f JOIN t ON t.id = f.id", 0, 3),
        (
            "SELECT data FROM files UNION ALL SELECT tag FROM files",
            0,
            6,
        ),
        (
            "SELECT id, (SELECT data FROM files WHERE id = t.id) FROM t",
            0,
            3,
        ),
    ];
    for (text, referred, read) in cases {
        let plain = run(&mut tx, text).unwrap();
        let given = prepared(text).by_reference();
        loaded();
        let result = sql::execute(&mut tx, &given, &Params::new()).unwrap();
        assert_eq!(
            (result.columns(), result.types()),
            (plain.columns(), plain.types())
        );
        let mut references = 0;
        let rows: Vec<Vec<Value>> = (result.rows().iter())
            .map(|row| {
                let value = |value: &Value| match value {
                    Value::Stored(blob) => {
                        references += 1;
                        let mut bytes = Vec::new();
                        let mut record = tx.open_stored(blob).unwrap();
                        record.read_to_end(&mut bytes).unwrap();
                        assert_eq!(blob.len(), bytes.len() as u64);
                        Value::Blob(bytes)
                    }
                    value => value.clone(),
                };
                row.iter().map(value).collect()
            })
            .collect();
        assert_eq!((references, loaded()), (referred, read), "{text}");
        assert_eq!(rows, plain.rows(), "{text}");
    }
}

/// Through an index, in its order and alone, the same; the plan's text says which columns are so.
#[test]
fn references_come_through_an_index_too() {
    let (_c, _magoi, db) = filled("sql_stored_indexed");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE INDEX by_name ON files (name)").unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    for text in [
        "SELECT data FROM files WHERE name = 'b'",
        "SELECT data FROM files WHERE name BETWEEN 'b' AND 'b' ORDER BY name LIMIT 1",
        "SELECT data FROM files WHERE id = 2",
    ] {
        loaded();
        let given = prepared(text).by_reference();
        let result = sql::execute(&mut tx, &given, &Params::new()).unwrap();
        assert!(
            matches!(result.rows(), [row] if matches!(row[0], Value::Stored(_))),
            "{text}"
        );
        assert_eq!(loaded(), 0, "{text}");
        let plan = sql::create_plan(&tx, &given, &Params::new()).unwrap();
        let text = check_text(&plan);
        assert!(text.contains("data by reference"), "{text}");
    }
    let explain = prepared("EXPLAIN SELECT data FROM files").by_reference();
    let lines = sql::execute(&mut tx, &explain, &Params::new()).unwrap();
    let line = Value::text("  columns: data by reference");
    assert!(lines.rows().contains(&vec![line]), "{lines:?}");
}

/// A reference counts as what it takes in memory, not as its value's bytes.
#[test]
fn references_count_towards_a_results_length() {
    let (_c, _magoi, db) = filled("sql_stored_counted");
    let mut tx = db.begin().unwrap();
    let select = prepared("SELECT data FROM files WHERE id < 4").by_reference();
    let takes = 3 * (size_of::<Value>() + size_of::<StoredBlob>()) as u64;
    for (result, whole) in [(takes, true), (takes - 1, false)] {
        let limits = Limits {
            result,
            ..Limits::default()
        };
        let result = sql::execute_with(&mut tx, &select, &Params::default(), &limits);
        assert_eq!(result.is_ok(), whole);
    }
}

/// A value too long to be loaded stops the statements that would read it, and no others.
#[test]
fn a_statement_that_would_load_too_long_a_value_is_refused() {
    let (_c, _magoi, db) = filled("sql_stored_most");
    let mut tx = db.begin().unwrap();
    tx.set_most_loaded(1_000);
    for text in [
        "SELECT data FROM files",
        "SELECT id FROM files WHERE data = x'07'",
        "UPDATE files SET id = length(data)",
    ] {
        let refused = model_err(run(&mut tx, text));
        assert!(matches!(
            refused,
            tables::Error::ValueTooLong { len: 1_500, .. }
        ));
    }
    for text in [
        "SELECT count(*) FROM files",
        "SELECT id FROM files ORDER BY name",
        "UPDATE files SET name = 'x'",
        "DELETE FROM files WHERE id < 3",
    ] {
        run(&mut tx, text).unwrap_or_else(|err| panic!("{text}: {err}"));
    }
    tx.commit().unwrap();
}
