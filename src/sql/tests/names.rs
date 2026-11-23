//! The rule of names (`docs/sql-layer-plan.md`, section 4): quoted and unquoted, the
//! exact spelling before another, names made ambiguous through the Rust API, and
//! schema qualifiers.

use super::support::{
    assert_invalid, assert_name, at, first, make_tables, run, run_committed, setup_tables,
    table_names,
};
use crate::sql::NameError;

#[test]
fn a_quoted_name_matches_exactly() {
    let (_c, _magoi, db) = setup_tables("sql_names_quoted");
    make_tables(&db, &["Users"]);
    let text = r#"DROP TABLE "users""#;
    let mut tx = db.begin().unwrap();
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "users",
        at(text, r#""users""#),
    );
    assert_name(
        run(&mut tx, r#"DROP TABLE "USERS""#),
        NameError::NoTable,
        "USERS",
        at(r#"DROP TABLE "USERS""#, r#""USERS""#),
    );
    run(&mut tx, r#"DROP TABLE "Users""#).unwrap();
    tx.commit().unwrap();
    assert!(table_names(&db).is_empty());
}

#[test]
fn an_unquoted_name_matches_without_regard_to_ascii_case() {
    let (_c, _magoi, db) = setup_tables("sql_names_unquoted");
    make_tables(&db, &["Users", "orders", "café"]);
    run_committed(&db, "DROP TABLE USERS").unwrap();
    run_committed(&db, "DROP TABLE Orders").unwrap();
    assert_eq!(table_names(&db), ["café"]);
    // Only ASCII letters are folded.
    let text = "DROP TABLE CAFÉ";
    let mut tx = db.begin().unwrap();
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "CAFÉ",
        at(text, "CAFÉ"),
    );
    run(&mut tx, "DROP TABLE CAFé").unwrap();
    tx.commit().unwrap();
    assert!(table_names(&db).is_empty());
}

#[test]
fn the_exact_spelling_is_taken_before_another() {
    let (_c, _magoi, db) = setup_tables("sql_names_exact_first");
    make_tables(&db, &["t", "T"]);
    run_committed(&db, "DROP TABLE T").unwrap();
    assert_eq!(table_names(&db), ["t"]);
    make_tables(&db, &["T"]);
    run_committed(&db, "DROP TABLE t").unwrap();
    assert_eq!(table_names(&db), ["T"]);
}

#[test]
fn names_that_differ_only_in_case_are_ambiguous_unless_one_is_spelled_as_written() {
    let (_c, _magoi, db) = setup_tables("sql_names_ambiguous");
    make_tables(&db, &["Ab", "aB"]);
    let mut tx = db.begin().unwrap();
    for text in ["DROP TABLE ab", "DROP TABLE IF EXISTS AB"] {
        let name = &text[text.len() - 2..];
        assert_name(
            run(&mut tx, text),
            NameError::Ambiguous,
            name,
            at(text, name),
        );
    }
    let text = r#"DROP TABLE "ab""#;
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "ab",
        at(text, r#""ab""#),
    );
    run(&mut tx, "DROP TABLE aB").unwrap();
    // One left: no longer ambiguous.
    run(&mut tx, "DROP TABLE AB").unwrap();
    tx.commit().unwrap();
    assert!(table_names(&db).is_empty());
}

#[test]
fn a_qualifier_on_a_schema_statement_is_refused() {
    let (_c, _magoi, db) = setup_tables("sql_names_qualifier");
    make_tables(&db, &["t", "tables", "system"]);
    let mut tx = db.begin().unwrap();
    for text in [
        "DROP TABLE main.t",
        "DROP TABLE IF EXISTS main.nope",
        r#"DROP TABLE "System".t"#,
    ] {
        let schema = if text.contains("main") {
            "main"
        } else {
            "System"
        };
        let span = if text.contains('"') {
            first(text, r#""System""#)
        } else {
            first(text, schema)
        };
        assert_name(run(&mut tx, text), NameError::NoSchema, schema, span);
    }
    for (text, schema) in [
        ("DROP TABLE system.tables", "system"),
        ("DROP TABLE IF EXISTS SYSTEM.nope", "SYSTEM"),
        (r#"DROP TABLE "system".t"#, r#""system""#),
    ] {
        assert_invalid(
            run(&mut tx, text),
            "the tables of the schema `system` cannot be changed",
            first(text, schema),
        );
    }
    // Without a qualifier a name never finds a system table.
    run(&mut tx, "DROP TABLE tables").unwrap();
    run(&mut tx, "DROP TABLE system").unwrap();
    tx.commit().unwrap();
    assert_eq!(table_names(&db), ["t"]);
}
