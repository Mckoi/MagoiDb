//! The pipeline end to end: prepare, parameters, execute, commit; `create_plan`; what
//! the layer does not run; failed statements.

use super::support::{
    assert_name, assert_unsupported, make_tables, run, run_committed, setup_tables, table_names,
};
use crate::model::tables::{Column, Db, TableDef, Type, Value};
use crate::sql::plan::Node;
use crate::sql::{self, Error, NameError, ParameterError, Params, Span};
use crate::test_support::client_partition;

/// Section 3's outline, with `DROP TABLE IF EXISTS`.
#[test]
fn the_outline_runs() {
    let (_c, _magoi, db) = setup_tables("sql_pipeline_outline");
    make_tables(&db, &["users"]);

    let prepared = sql::prepare("DROP TABLE IF EXISTS users").unwrap();
    assert_eq!(prepared.sql(), "DROP TABLE IF EXISTS users");
    let params = Params::new();

    let mut tx = db.begin().unwrap();
    let result = sql::execute(&mut tx, &prepared, &params).unwrap();
    assert!(result.columns().is_empty());
    assert!(result.rows().is_empty());
    assert_eq!((result.len(), result.is_empty()), (0, true));
    assert_eq!(result.rows_changed(), 0);
    tx.commit().unwrap();
    assert!(table_names(&db).is_empty());

    // Again, with nothing to drop: nothing done, and the same result.
    let mut tx = db.begin().unwrap();
    let again = sql::execute(&mut tx, &prepared, &params).unwrap();
    assert_eq!(again, result);
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
}

#[test]
fn one_prepared_statement_runs_in_two_transactions_and_on_two_partitions() {
    let (_c, engine, db) = setup_tables("sql_pipeline_reuse");
    let other = Db::new(&client_partition(
        &engine,
        "other",
        crate::model::tables::KIND,
    ))
    .unwrap();
    make_tables(&db, &["t", "u"]);
    make_tables(&other, &["t"]);

    let drop = sql::prepare("DROP TABLE t").unwrap();
    let mut tx = db.begin().unwrap();
    sql::execute(&mut tx, &drop, &Params::new()).unwrap();
    tx.commit().unwrap();
    let mut tx = other.begin().unwrap();
    sql::execute(&mut tx, &drop, &Params::new()).unwrap();
    tx.commit().unwrap();
    assert_eq!(table_names(&db), ["u"]);
    assert!(table_names(&other).is_empty());

    // The same statement in a second transaction finds no table.
    let mut tx = db.begin().unwrap();
    let result = sql::execute(&mut tx, &drop, &Params::new());
    assert_name(result, NameError::NoTable, "t", Span::new(11, 12));
}

#[test]
fn several_statements_and_rust_calls_commit_as_one() {
    let (_c, _magoi, db) = setup_tables("sql_pipeline_several");
    make_tables(&db, &["a", "b"]);
    let columns = [Column::new("x", Type::Text)];
    let mut tx = db.begin().unwrap();
    run(&mut tx, "DROP TABLE a").unwrap();
    tx.create_table(&TableDef {
        name: "c",
        columns: &columns,
        indexes: &[],
    })
    .unwrap();
    run(&mut tx, "DROP TABLE b").unwrap();
    // The transaction's own changes are what the next statement sees.
    assert_name(
        run(&mut tx, "DROP TABLE a"),
        NameError::NoTable,
        "a",
        Span::new(11, 12),
    );
    run(&mut tx, "DROP TABLE c").unwrap();
    // Nobody else sees them before the commit.
    assert_eq!(table_names(&db), ["a", "b"]);
    tx.commit().unwrap();
    assert!(table_names(&db).is_empty());
}

#[test]
fn a_transaction_dropped_leaves_nothing() {
    let (_c, _magoi, db) = setup_tables("sql_pipeline_dropped");
    make_tables(&db, &["t"]);
    let mut tx = db.begin().unwrap();
    run(&mut tx, "DROP TABLE t").unwrap();
    assert_eq!(tx.tables().unwrap(), Vec::<String>::new());
    drop(tx);
    assert_eq!(table_names(&db), ["t"]);
}

#[test]
fn text_that_does_not_parse_is_refused_by_prepare() {
    match sql::prepare("DROP TABLE") {
        Err(Error::Parse(err)) => {
            assert_eq!(err.span, Span::new(10, 10));
            assert_eq!(
                Error::Parse(err.clone()).to_string(),
                format!("{err}"),
                "the layer's error prints as the parser's"
            );
        }
        other => panic!("not a parse error: {other:?}"),
    }
}

#[test]
fn values_given_to_a_statement_with_no_parameters_are_refused() {
    let (_c, _magoi, db) = setup_tables("sql_pipeline_params");
    make_tables(&db, &["t"]);
    let prepared = sql::prepare("DROP TABLE t").unwrap();
    let positional = Params::positional([Value::Integer(1), Value::Null]);
    let named = Params::new()
        .named(":a", Value::text("x"))
        .named("@a", Value::Integer(2))
        .named(":a", Value::Integer(3));
    assert_eq!((positional.len(), named.len()), (2, 2));
    let mut tx = db.begin().unwrap();
    // The first value no parameter uses: by number, then named ones in the order
    // given, the later value of `:a` taking its place after `@a`.
    for (params, unused) in [(&positional, "?1"), (&named, "@a")] {
        let refused = |result: Result<_, Error>| match result {
            Err(Error::Parameter {
                kind: ParameterError::Unused,
                name,
                span: None,
            }) => assert_eq!(name, unused),
            other => panic!("not refused: {other:?}"),
        };
        refused(sql::execute(&mut tx, &prepared, params).map(|_| ()));
        refused(sql::create_plan(&tx, &prepared, params).map(|_| ()));
    }
    // Nothing was dropped, and a statement the layer does not run is refused as that
    // first, values or not.
    assert_eq!(tx.tables().unwrap(), ["t"]);
    let alter = sql::prepare("ALTER TABLE t RENAME TO u").unwrap();
    assert_unsupported(
        sql::execute(&mut tx, &alter, &positional),
        "ALTER TABLE ... RENAME",
        None,
    );
    sql::execute(&mut tx, &prepared, &Params::new()).unwrap();
    tx.commit().unwrap();
    assert!(table_names(&db).is_empty());
}

#[test]
fn statements_the_layer_does_not_run_are_refused() {
    let (_c, _magoi, db) = setup_tables("sql_pipeline_unsupported");
    make_tables(&db, &["t"]);
    let cases = [
        ("ALTER TABLE t RENAME TO u", "ALTER TABLE ... RENAME"),
        (
            "ALTER TABLE t RENAME COLUMN a TO b",
            "ALTER TABLE ... RENAME",
        ),
        ("CREATE VIEW v AS SELECT * FROM t", "CREATE VIEW"),
        ("DROP VIEW v", "DROP VIEW"),
        (
            "COMMIT",
            "COMMIT: whoever began the transaction commits it, and no statement does",
        ),
        (
            "ROLLBACK",
            "ROLLBACK: whoever began the transaction rolls it back, and no statement does",
        ),
    ];
    let mut tx = db.begin().unwrap();
    for (text, what) in cases {
        assert_unsupported(run(&mut tx, text), what, None);
        let prepared = sql::prepare(text).unwrap();
        assert_unsupported(sql::create_plan(&tx, &prepared, &Params::new()), what, None);
    }
    // Nothing changed.
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
    assert_eq!(table_names(&db), ["t"]);
}

#[test]
fn a_statement_refused_leaves_the_transaction_usable() {
    let (_c, _magoi, db) = setup_tables("sql_pipeline_usable");
    make_tables(&db, &["t"]);
    let mut tx = db.begin().unwrap();
    assert_name(
        run(&mut tx, "DROP TABLE nope"),
        NameError::NoTable,
        "nope",
        Span::new(11, 15),
    );
    assert!(run(&mut tx, "UPDATE t SET a = 'x'").is_err());
    run(&mut tx, "DROP TABLE t").unwrap();
    tx.commit().unwrap();
    assert!(table_names(&db).is_empty());
}

#[test]
fn create_plan_gives_the_plan_execute_runs_and_edits_nothing() {
    let (_c, _magoi, db) = setup_tables("sql_pipeline_create_plan");
    make_tables(&db, &["Users"]);
    let mut tx = db.begin().unwrap();
    let drop_users = sql::prepare("DROP TABLE users").unwrap();
    // A caller holding `&mut Tx` passes it where `&Tx` is asked for.
    let held = &mut tx;
    let plan = sql::create_plan(held, &drop_users, &Params::new()).unwrap();
    assert_eq!(
        plan.0,
        Node::DropTable {
            name: "Users".to_string()
        }
    );
    assert_eq!(format!("{plan:?}"), r#"DropTable { name: "Users" }"#);
    let nothing = sql::prepare("DROP TABLE IF EXISTS nope").unwrap();
    let plan = sql::create_plan(&tx, &nothing, &Params::new()).unwrap();
    assert_eq!(plan.0, Node::Nothing);
    // Planning edited nothing: the transaction commits as one with no change.
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
    assert_eq!(table_names(&db), ["Users"]);

    // Every refusal of the planner is `execute`'s too.
    let refused = [
        "DROP TABLE nope",
        "DROP TABLE \"users\"",
        "DROP TABLE main.users",
        "DROP TABLE system.tables",
        "INSERT INTO users VALUES ('x')",
        "UPDATE users SET a = 1 LIMIT -1",
        "DELETE FROM nope",
        "CREATE TABLE USERS (a INTEGER)",
        "CREATE TABLE x (a INTEGER CHECK (a > 0))",
        "CREATE TABLE x (a INTEGER PRIMARY KEY, b INTEGER PRIMARY KEY)",
        "CREATE TABLE x (a TEXT COLLATE klingon)",
        "CREATE TABLE x (a INTEGER, A TEXT)",
        "SELECT * FROM system.nothing",
        "SELECT nope FROM system.tables",
        "SELECT name FROM system.tables WHERE 1",
        "CREATE INDEX x ON nope (a)",
        "CREATE INDEX x ON users (nope)",
        "CREATE INDEX x ON users (a) WHERE a > 0",
        "DROP INDEX nope",
        "COMMIT",
    ];
    let mut tx = db.begin().unwrap();
    for text in refused {
        let prepared = sql::prepare(text).unwrap();
        let planned = sql::create_plan(&tx, &prepared, &Params::new()).unwrap_err();
        let executed = sql::execute(&mut tx, &prepared, &Params::new()).unwrap_err();
        assert_eq!(format!("{planned:?}"), format!("{executed:?}"), "{text}");
    }
    drop(tx);
    run_committed(&db, "DROP TABLE users").unwrap();
    assert!(table_names(&db).is_empty());
}
