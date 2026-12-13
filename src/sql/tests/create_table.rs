//! `CREATE TABLE` (`docs/sql-layer-plan.md`, section 6): every row of its table, each
//! read back from a new transaction after the commit; invented names, their numbering
//! and the 255-byte refusal; `IF NOT EXISTS`; what `tables` refuses, as `Error::Db`;
//! names of columns and collations by the rule; and the tables made, read back
//! through the system tables.

use super::support::{
    Sim, assert_invalid, assert_name, assert_unsupported, at, make_tables, model_err, run,
    run_committed, setup_tables, table_names,
};
use crate::collections::Bytewise;
use crate::model::tables::{
    Collations, Column, Db, Error as TablesError, Index, Table, TableDef, Type, Value,
};
use crate::sql::plan::Node;
use crate::sql::{self, Error, NameError, Params, Span};

/// The table `name` read from a new transaction.
fn read(db: &Db<Sim>, name: &str) -> Table {
    db.begin().unwrap().table(name).unwrap().unwrap()
}

/// Each column's name, type, nullability and collation.
fn columns_of(table: &Table) -> Vec<(String, Type, bool, Option<String>)> {
    table
        .columns()
        .iter()
        .map(|c| {
            (
                c.name().to_string(),
                c.ty(),
                c.is_nullable(),
                c.collation().map(str::to_string),
            )
        })
        .collect()
}

/// Each index's name, columns, and whether it is unique, primary and a constraint's.
fn indexes_of(table: &Table) -> Vec<(String, Vec<String>, bool, bool, bool)> {
    table
        .indexes()
        .map(|i| {
            (
                i.name().to_string(),
                i.columns().to_vec(),
                i.is_unique(),
                i.is_primary(),
                i.is_constraint(),
            )
        })
        .collect()
}

fn col(
    name: &str,
    ty: Type,
    nullable: bool,
    collation: Option<&str>,
) -> (String, Type, bool, Option<String>) {
    (
        name.to_string(),
        ty,
        nullable,
        collation.map(str::to_string),
    )
}

fn ix(
    name: &str,
    columns: &[&str],
    unique: bool,
    primary: bool,
    constraint: bool,
) -> (String, Vec<String>, bool, bool, bool) {
    (
        name.to_string(),
        columns.iter().map(|c| c.to_string()).collect(),
        unique,
        primary,
        constraint,
    )
}

#[test]
fn columns_of_every_type_with_not_null_and_collate() {
    let (_c, _magoi, db) = setup_tables("sql_create_columns");
    run_committed(
        &db,
        "CREATE TABLE t (i INTEGER NOT NULL, r REAL, s TEXT COLLATE NOCASE, \
         p TEXT, b BLOB, f BOOLEAN CONSTRAINT nn NOT NULL, \
         c TEXT CONSTRAINT cc COLLATE binary NOT NULL)",
    )
    .unwrap();
    let t = read(&db, "t");
    assert_eq!(
        columns_of(&t),
        [
            col("i", Type::Integer, false, None),
            col("r", Type::Real, true, None),
            col("s", Type::Text, true, Some("nocase")),
            col("p", Type::Text, true, Some("binary")),
            col("b", Type::Blob, true, None),
            col("f", Type::Boolean, false, None),
            col("c", Type::Text, false, Some("binary")),
        ]
    );
    assert!(indexes_of(&t).is_empty());
}

#[test]
fn what_a_collate_on_a_column_refuses() {
    let (_c, _magoi, db) = setup_tables("sql_create_collate");
    let mut tx = db.begin().unwrap();
    let text = "CREATE TABLE t (a TEXT COLLATE klingon)";
    assert_name(
        run(&mut tx, text),
        NameError::NoCollation,
        "klingon",
        at(text, "klingon"),
    );
    let text = r#"CREATE TABLE t (a TEXT COLLATE "NOCASE")"#;
    assert_name(
        run(&mut tx, text),
        NameError::NoCollation,
        "NOCASE",
        at(text, r#""NOCASE""#),
    );
    let text = "CREATE TABLE t (a INTEGER COLLATE binary)";
    assert_invalid(
        run(&mut tx, text),
        "a COLLATE on a column that is not TEXT",
        at(text, "COLLATE binary"),
    );
    let text = "CREATE TABLE t (a TEXT COLLATE binary COLLATE nocase)";
    assert_invalid(
        run(&mut tx, text),
        "a second COLLATE on a column",
        at(text, "COLLATE nocase"),
    );
    assert!(tx.tables().unwrap().is_empty());
}

#[test]
fn keys_on_a_column_and_on_the_table() {
    let (_c, _magoi, db) = setup_tables("sql_create_keys");
    run_committed(
        &db,
        "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT UNIQUE, \
         name TEXT COLLATE nocase, UNIQUE (name))",
    )
    .unwrap();
    let users = read(&db, "users");
    // PRIMARY KEY implies NOT NULL.
    assert_eq!(
        columns_of(&users),
        [
            col("id", Type::Integer, false, None),
            col("email", Type::Text, true, Some("binary")),
            col("name", Type::Text, true, Some("nocase")),
        ]
    );
    assert_eq!(
        indexes_of(&users),
        [
            ix("users_pkey", &["id"], true, true, true),
            ix("users_email_key", &["email"], true, false, true),
            ix("users_name_key", &["name"], true, false, true),
        ]
    );
    run_committed(
        &db,
        "CREATE TABLE pairs (a INTEGER, b TEXT, c BLOB, PRIMARY KEY (a, b), UNIQUE (c, a))",
    )
    .unwrap();
    let pairs = read(&db, "pairs");
    assert_eq!(
        columns_of(&pairs),
        [
            col("a", Type::Integer, false, None),
            col("b", Type::Text, false, Some("binary")),
            col("c", Type::Blob, true, None),
        ]
    );
    assert_eq!(
        indexes_of(&pairs),
        [
            ix("pairs_pkey", &["a", "b"], true, true, true),
            ix("pairs_c_a_key", &["c", "a"], true, false, true),
        ]
    );
    // The model's default form of slots: a prefix on INTEGER, none on TEXT or BLOB.
    let prefixes: Vec<Option<bool>> = users.indexes().map(Index::has_prefix).collect();
    assert_eq!(prefixes, [Some(true), Some(false), Some(false)]);
}

#[test]
fn a_second_primary_key_is_refused() {
    let (_c, _magoi, db) = setup_tables("sql_create_second_pk");
    let mut tx = db.begin().unwrap();
    for (text, second) in [
        (
            "CREATE TABLE t (a INTEGER PRIMARY KEY, b INTEGER PRIMARY KEY)",
            "PRIMARY KEY",
        ),
        (
            "CREATE TABLE t (a INTEGER PRIMARY KEY, b INTEGER, PRIMARY KEY (b))",
            "PRIMARY KEY (b)",
        ),
        (
            "CREATE TABLE t (a INTEGER, b INTEGER, PRIMARY KEY (a), CONSTRAINT x PRIMARY KEY (b))",
            "CONSTRAINT x PRIMARY KEY (b)",
        ),
    ] {
        assert_invalid(run(&mut tx, text), "a second primary key", at(text, second));
    }
}

#[test]
fn constraint_names() {
    let (_c, _magoi, db) = setup_tables("sql_create_constraint_names");
    run_committed(
        &db,
        "CREATE TABLE t (a INTEGER CONSTRAINT t_id PRIMARY KEY, \
         b TEXT CONSTRAINT Mixed UNIQUE, CONSTRAINT \"two words\" UNIQUE (b, a))",
    )
    .unwrap();
    assert_eq!(
        indexes_of(&read(&db, "t")),
        [
            ix("t_id", &["a"], true, true, true),
            ix("Mixed", &["b"], true, false, true),
            ix("two words", &["b", "a"], true, false, true),
        ]
    );
    // A name the database has, without regard to ASCII case, quoted or not.
    let mut tx = db.begin().unwrap();
    for (text, name) in [
        ("CREATE TABLE u (a INTEGER CONSTRAINT T_ID UNIQUE)", "T_ID"),
        (
            "CREATE TABLE u (a INTEGER, CONSTRAINT \"mixed\" UNIQUE (a))",
            "\"mixed\"",
        ),
        (
            "CREATE TABLE u (a INTEGER CONSTRAINT mixed PRIMARY KEY)",
            "mixed",
        ),
    ] {
        let written = name.trim_matches('"');
        assert_name(
            run(&mut tx, text),
            NameError::IndexExists,
            written,
            at(text, name),
        );
    }
    // Or one the statement has already.
    let text = "CREATE TABLE u (a INTEGER CONSTRAINT k UNIQUE, b INTEGER CONSTRAINT K UNIQUE)";
    assert_name(
        run(&mut tx, text),
        NameError::IndexExists,
        "K",
        at(text, "K"),
    );
    // With IF NOT EXISTS too: the clause is about the table, which is new.
    let text = "CREATE TABLE IF NOT EXISTS u (a INTEGER CONSTRAINT T_ID UNIQUE)";
    assert_name(
        run(&mut tx, text),
        NameError::IndexExists,
        "T_ID",
        at(text, "T_ID"),
    );
    // A table and an index can share a name.
    run(&mut tx, "CREATE TABLE u (a INTEGER CONSTRAINT u UNIQUE)").unwrap();
    tx.commit().unwrap();
    assert_eq!(
        indexes_of(&read(&db, "u")),
        [ix("u", &["a"], true, false, true)]
    );
}

#[test]
fn invented_names_are_numbered_past_a_name_taken() {
    let (_c, _magoi, db) = setup_tables("sql_create_invented");
    // A name the database has, on another table, and in another case.
    let mut tx = db.begin().unwrap();
    tx.create_table(&TableDef {
        name: "other",
        columns: &[Column::new("a", Type::Integer).not_null()],
        indexes: &[
            Index::new("T_PKEY", &["a"]),
            Index::new("t_a_key_2", &["a"]),
        ],
    })
    .unwrap();
    tx.commit().unwrap();
    run_committed(
        &db,
        "CREATE TABLE t (a INTEGER PRIMARY KEY UNIQUE UNIQUE, b INTEGER UNIQUE, \
         UNIQUE (a), CONSTRAINT t_b_key_2 UNIQUE (b), UNIQUE (b))",
    )
    .unwrap();
    assert_eq!(
        indexes_of(&read(&db, "t")),
        [
            ix("t_pkey_2", &["a"], true, true, true),
            ix("t_a_key", &["a"], true, false, true),
            ix("t_a_key_3", &["a"], true, false, true),
            ix("t_b_key", &["b"], true, false, true),
            ix("t_a_key_4", &["a"], true, false, true),
            ix("t_b_key_2", &["b"], true, false, true),
            ix("t_b_key_3", &["b"], true, false, true),
        ]
    );
    // The stored spellings, of the table and of the columns.
    run_committed(
        &db,
        "CREATE TABLE Mixed (Aa INTEGER, \"b c\" TEXT, UNIQUE (aA, \"b c\"))",
    )
    .unwrap();
    assert_eq!(
        indexes_of(&read(&db, "Mixed")),
        [ix("Mixed_Aa_b c_key", &["Aa", "b c"], true, false, true)]
    );
}

#[test]
fn an_invented_name_over_255_bytes_is_refused() {
    let (_c, _magoi, db) = setup_tables("sql_create_long_name");
    let table = "t".repeat(246);
    let refused = "an invented index name over 255 bytes: name the key with CONSTRAINT";
    let mut tx = db.begin().unwrap();
    // `<246>_pkey` is 251 bytes and `<246>_abcd_key` 255: both fit.
    run(
        &mut tx,
        &format!("CREATE TABLE {table} (ab INTEGER PRIMARY KEY, abcd INTEGER UNIQUE)"),
    )
    .unwrap();
    assert_eq!(
        tx.index_names().unwrap(),
        [format!("{table}_abcd_key"), format!("{table}_pkey")]
    );
    // `<247>_abcdefgh_key` is 260.
    let text = format!("CREATE TABLE {table}x (abcdefgh INTEGER UNIQUE)");
    assert_invalid(run(&mut tx, &text), refused, at(&text, "UNIQUE"));
    // 255 bytes, but taken by another table's index: numbered, it is 257.
    run(&mut tx, &format!("DROP TABLE {table}")).unwrap();
    run(
        &mut tx,
        &format!("CREATE TABLE other (a INTEGER CONSTRAINT {table}_abcd_key UNIQUE)"),
    )
    .unwrap();
    let text = format!("CREATE TABLE {table} (abcd INTEGER, UNIQUE (abcd))");
    assert_invalid(run(&mut tx, &text), refused, at(&text, "UNIQUE (abcd)"));
    // Named with CONSTRAINT, it goes through.
    run(
        &mut tx,
        &format!("CREATE TABLE {table} (abcd INTEGER, CONSTRAINT k UNIQUE (abcd))"),
    )
    .unwrap();
    tx.commit().unwrap();
}

#[test]
fn a_key_columns_collate_and_direction() {
    let (_c, _magoi, db) = setup_tables("sql_create_key_columns");
    // The column's own collation, by the rule; binary for a column with none.
    run_committed(
        &db,
        "CREATE TABLE t (a TEXT COLLATE nocase, b INTEGER, c TEXT, \
         UNIQUE (a COLLATE NOCASE, b COLLATE binary ASC), PRIMARY KEY (c COLLATE BINARY))",
    )
    .unwrap();
    assert_eq!(
        indexes_of(&read(&db, "t")),
        [
            ix("t_a_b_key", &["a", "b"], true, false, true),
            ix("t_pkey", &["c"], true, true, true),
        ]
    );
    let mut tx = db.begin().unwrap();
    let text = "CREATE TABLE u (a TEXT COLLATE nocase, UNIQUE (a COLLATE binary))";
    assert_unsupported(
        run(&mut tx, text),
        "a COLLATE other than the column's",
        Some(at(text, "binary")),
    );
    let text = "CREATE TABLE u (a TEXT COLLATE nocase, UNIQUE (a COLLATE klingon))";
    assert_name(
        run(&mut tx, text),
        NameError::NoCollation,
        "klingon",
        at(text, "klingon"),
    );
    // DESC has no span of its own: the column's.
    let text = "CREATE TABLE u (a INTEGER, b INTEGER, PRIMARY KEY (a, b DESC))";
    let b = text.find("b DESC").unwrap();
    assert_unsupported(run(&mut tx, text), "DESC", Some(Span::new(b, b + 1)));
}

#[test]
fn what_the_layer_does_not_run_is_refused() {
    let (_c, _magoi, db) = setup_tables("sql_create_refused");
    let mut tx = db.begin().unwrap();
    for (text, what, part) in [
        (
            "CREATE TABLE t (a INTEGER CHECK (a > 0))",
            "CHECK",
            "CHECK (a > 0)",
        ),
        (
            "CREATE TABLE t (a INTEGER DEFAULT 1)",
            "DEFAULT",
            "DEFAULT 1",
        ),
        (
            "CREATE TABLE t (a INTEGER CONSTRAINT r REFERENCES u (b))",
            "REFERENCES",
            "CONSTRAINT r REFERENCES u (b)",
        ),
        (
            "CREATE TABLE t (a INTEGER, CHECK (a > 0))",
            "CHECK",
            "CHECK (a > 0)",
        ),
        (
            "CREATE TABLE t (a INTEGER, FOREIGN KEY (a) REFERENCES u (b))",
            "FOREIGN KEY",
            "FOREIGN KEY (a) REFERENCES u (b)",
        ),
    ] {
        assert_unsupported(run(&mut tx, text), what, Some(at(text, part)));
    }
    // A refused part is refused with IF NOT EXISTS too, the table there or not.
    make_tables(&db, &["t"]);
    let mut tx = db.begin().unwrap();
    let text = "CREATE TABLE IF NOT EXISTS t (a INTEGER DEFAULT 1)";
    assert_unsupported(run(&mut tx, text), "DEFAULT", Some(at(text, "DEFAULT 1")));
}

#[test]
fn names_of_columns_by_the_rule() {
    let (_c, _magoi, db) = setup_tables("sql_create_column_names");
    let mut tx = db.begin().unwrap();
    for (text, name) in [
        ("CREATE TABLE t (a INTEGER, b TEXT, A TEXT)", "A"),
        ("CREATE TABLE t (a INTEGER, \"A\" TEXT)", "\"A\""),
        ("CREATE TABLE t (\"A\" INTEGER, a TEXT)", "a"),
    ] {
        let written = name.trim_matches('"');
        assert_name(
            run(&mut tx, text),
            NameError::DuplicateColumn,
            written,
            at(text, name),
        );
    }
    let text = "CREATE TABLE t (a INTEGER, PRIMARY KEY (b))";
    assert_name(run(&mut tx, text), NameError::NoColumn, "b", at(text, "b"));
    let text = "CREATE TABLE t (a INTEGER, UNIQUE (\"A\"))";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "A",
        at(text, "\"A\""),
    );
    let text = "CREATE TABLE t (a INTEGER, UNIQUE (a, A))";
    assert_invalid(
        run(&mut tx, text),
        "a key or an index that names a column twice",
        at(text, "A"),
    );
    // Unquoted, a key column is found without regard to case.
    run(&mut tx, "CREATE TABLE t (Ab INTEGER, PRIMARY KEY (aB))").unwrap();
    tx.commit().unwrap();
    assert_eq!(
        indexes_of(&read(&db, "t")),
        [ix("t_pkey", &["Ab"], true, true, true)]
    );
}

#[test]
fn names_of_collations_by_the_rule() {
    let (_c, engine, _db) = setup_tables("sql_create_collation_names");
    // A handle with two collations that differ only in case, as the Rust API can make.
    let partition = engine.partition("db").unwrap();
    let db = Db::with_collations(&partition, Collations::new().with("NoCase", Bytewise)).unwrap();
    let mut tx = db.begin().unwrap();
    let text = "CREATE TABLE t (a TEXT COLLATE NOCASE)";
    assert_name(
        run(&mut tx, text),
        NameError::Ambiguous,
        "NOCASE",
        at(text, "NOCASE"),
    );
    run(
        &mut tx,
        "CREATE TABLE t (a TEXT COLLATE NoCase, b TEXT COLLATE nocase, c TEXT COLLATE BINARY)",
    )
    .unwrap();
    let t = tx.table("t").unwrap().unwrap();
    let collations: Vec<Option<&str>> = t.columns().iter().map(Column::collation).collect();
    assert_eq!(collations, [Some("NoCase"), Some("nocase"), Some("binary")]);
}

/// A qualifier on the new table's name: `NoSchema`, or `Invalid` for `system`.
#[test]
fn a_qualifier_on_the_name_is_refused() {
    let (_c, _magoi, db) = setup_tables("sql_create_qualifier");
    let mut tx = db.begin().unwrap();
    let text = "CREATE TABLE main.x (a INTEGER)";
    assert_name(
        run(&mut tx, text),
        NameError::NoSchema,
        "main",
        at(text, "main"),
    );
    for (text, schema) in [
        ("CREATE TABLE system.x (a INTEGER)", "system"),
        (
            "CREATE TABLE IF NOT EXISTS SYSTEM.tables (a INTEGER)",
            "SYSTEM",
        ),
    ] {
        assert_invalid(
            run(&mut tx, text),
            "the tables of the schema `system` cannot be changed",
            at(text, schema),
        );
    }
    assert!(tx.tables().unwrap().is_empty());
}

#[test]
fn if_not_exists() {
    let (_c, _magoi, db) = setup_tables("sql_create_if_not_exists");
    make_tables(&db, &["Users"]);
    let mut tx = db.begin().unwrap();
    // The name of a table there, without regard to ASCII case, quoted or not.
    for name in ["Users", "users", "USERS", "\"users\"", "\"Users\""] {
        let text = format!("CREATE TABLE {name} (b TEXT)");
        let written = name.trim_matches('"');
        assert_name(
            run(&mut tx, &text),
            NameError::TableExists,
            written,
            at(&text, name),
        );
        let text = format!("CREATE TABLE IF NOT EXISTS {name} (b TEXT)");
        let prepared = sql::prepare(&text).unwrap();
        let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
        assert_eq!(plan.0, Node::Nothing, "{text}");
        assert!(run(&mut tx, &text).unwrap().is_empty());
    }
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
    assert_eq!(columns_of(&read(&db, "Users")).len(), 1);
    // A new name is created with it.
    run_committed(&db, "CREATE TABLE IF NOT EXISTS orders (b TEXT)").unwrap();
    assert_eq!(table_names(&db), ["Users", "orders"]);
}

#[test]
fn what_tables_refuses_comes_back_as_db() {
    let (_c, _magoi, db) = setup_tables("sql_create_tables_refuses");
    let mut tx = db.begin().unwrap();
    let long = "t".repeat(256);
    for text in [
        format!("CREATE TABLE {long} (a INTEGER)"),
        format!("CREATE TABLE t ({long} INTEGER)"),
        format!("CREATE TABLE t (a INTEGER CONSTRAINT {long} UNIQUE)"),
    ] {
        assert!(
            matches!(
                model_err(run(&mut tx, &text)),
                TablesError::BadDefinition(_)
            ),
            "{text}"
        );
    }
    let columns: Vec<String> = (0..4025).map(|i| format!("c{i} INTEGER")).collect();
    let text = format!("CREATE TABLE t ({})", columns.join(", "));
    assert!(matches!(
        model_err(run(&mut tx, &text)),
        TablesError::BadDefinition("too many columns for a row to fit")
    ));
    // Nothing was made, and the transaction commits.
    assert!(tx.tables().unwrap().is_empty());
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
}

#[test]
fn a_plan_is_made_for_what_tables_then_refuses() {
    let (_c, _magoi, db) = setup_tables("sql_create_plan_refused");
    let long = "t".repeat(256);
    let prepared = sql::prepare(&format!("CREATE TABLE {long} (a INTEGER)")).unwrap();
    let mut tx = db.begin().unwrap();
    let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
    assert_eq!(
        plan.0,
        Node::CreateTable {
            name: long.clone(),
            columns: vec![Column::new("a", Type::Integer)],
            indexes: vec![],
        }
    );
    let err = sql::execute(&mut tx, &prepared, &Params::new());
    assert!(matches!(model_err(err), TablesError::BadDefinition(_)));
    assert!(matches!(
        sql::execute(&mut tx, &prepared, &Params::new()),
        Err(Error::Db(_))
    ));
}

/// What `CREATE TABLE` makes, read back through the system tables.
#[test]
fn the_tables_made_read_back_through_the_system_tables() {
    let (_c, _magoi, db) = setup_tables("sql_create_system");
    run_committed(
        &db,
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT COLLATE nocase, UNIQUE (name))",
    )
    .unwrap();
    let mut tx = db.begin().unwrap();
    let columns = run(&mut tx, "SELECT * FROM system.columns").unwrap();
    let t = Value::text;
    assert_eq!(
        columns.rows()[..2],
        [
            vec![
                t(""),
                t("users"),
                Value::Integer(1),
                t("id"),
                t("INTEGER"),
                Value::Boolean(false),
                Value::Null
            ],
            vec![
                t(""),
                t("users"),
                Value::Integer(2),
                t("name"),
                t("TEXT"),
                Value::Boolean(true),
                t("nocase")
            ],
        ]
    );
    let indexes = run(&mut tx, "SELECT * FROM system.indexes").unwrap();
    let b = Value::Boolean;
    assert_eq!(
        indexes.rows(),
        [
            vec![
                t(""),
                t("users_pkey"),
                t("users"),
                b(true),
                b(true),
                b(true),
                b(true)
            ],
            vec![
                t(""),
                t("users_name_key"),
                t("users"),
                b(true),
                b(false),
                b(true),
                b(false)
            ],
        ]
    );
}
