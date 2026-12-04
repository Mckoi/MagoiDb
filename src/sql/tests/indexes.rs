//! `CREATE INDEX` and `DROP INDEX` (`docs/sql-layer-plan.md`, section 6): every row of
//! their tables, each read back from a new transaction; a unique build the rows break;
//! a build in a transaction that wrote rows; an index made and dropped in one
//! transaction; a table and its index made in one; and `DROP INDEX` refused for a key
//! constraint's index, with `IF EXISTS` too, and taken for a `CREATE UNIQUE INDEX`'s
//! on the same columns.

use super::support::{
    Sim, assert_invalid, assert_name, assert_unsupported, at, first, model_err, run, run_committed,
    setup_tables,
};
use crate::model::tables::{Column, Db, Error as TablesError, Index, Table, TableDef, Type, Value};
use crate::sql::plan::Node;
use crate::sql::{self, NameError, Params, Span};

const CONSTRAINT: &str =
    "the index of a PRIMARY KEY or UNIQUE constraint is dropped only with its table";

/// The table `name` read from a new transaction.
fn read(db: &Db<Sim>, name: &str) -> Table {
    db.begin().unwrap().table(name).unwrap().unwrap()
}

/// An index's name, columns, whether it is unique, primary and a constraint's, and its
/// form of slots.
type Shown = (String, Vec<String>, bool, bool, bool, Option<bool>);

/// Each index of `table`, as [`Shown`].
fn indexes_of(table: &Table) -> Vec<Shown> {
    table
        .indexes()
        .map(|i| {
            (
                i.name().to_string(),
                i.columns().to_vec(),
                i.is_unique(),
                i.is_primary(),
                i.is_constraint(),
                i.has_prefix(),
            )
        })
        .collect()
}

fn ix(name: &str, columns: &[&str], unique: bool, prefix: bool) -> Shown {
    (
        name.to_string(),
        columns.iter().map(|c| c.to_string()).collect(),
        unique,
        false,
        false,
        Some(prefix),
    )
}

/// Table `t` (`a INTEGER NOT NULL`, `b TEXT COLLATE nocase`, `c BLOB`), made through
/// SQL with no index, and ids reserved.
fn make_t(db: &Db<Sim>) -> Table {
    run_committed(
        db,
        "CREATE TABLE t (a INTEGER NOT NULL, b TEXT COLLATE nocase, c BLOB)",
    )
    .unwrap();
    let t = read(db, "t");
    db.reserve_ids(&t, 32).unwrap();
    t
}

#[test]
fn create_index_makes_the_index_asked_for() {
    let (_c, _magoi, db) = setup_tables("sql_indexes_create");
    let t = make_t(&db);
    let mut tx = db.begin().unwrap();
    for k in 0..3 {
        tx.insert(
            &t,
            &[Value::Integer(k), Value::text(format!("N{k}")), Value::Null],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE INDEX by_a ON t (a)").unwrap();
    run(
        &mut tx,
        "CREATE UNIQUE INDEX By_B ON T (B COLLATE NOCASE, a ASC)",
    )
    .unwrap();
    run(&mut tx, "CREATE INDEX by_c ON t (c COLLATE binary)").unwrap();
    tx.commit().unwrap();
    let t = read(&db, "t");
    assert_eq!(
        indexes_of(&t),
        [
            ix("by_a", &["a"], false, true),
            ix("By_B", &["b", "a"], true, false),
            ix("by_c", &["c"], false, false),
        ]
    );
    // The index holds the rows, in its order: `nocase` puts `n0` with `N0`.
    let view = db.view().unwrap();
    let found: Vec<u64> = view
        .index_from(&t, "By_B", &[Value::text("n1")])
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(found, [2, 3]);
}

#[test]
fn what_create_index_refuses() {
    let (_c, _magoi, db) = setup_tables("sql_indexes_create_refused");
    make_t(&db);
    run_committed(&db, "CREATE INDEX i ON t (a)").unwrap();
    let mut tx = db.begin().unwrap();
    let text = "CREATE INDEX j ON nope (a)";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "nope",
        at(text, "nope"),
    );
    let text = "CREATE INDEX j ON t (d)";
    assert_name(run(&mut tx, text), NameError::NoColumn, "d", at(text, "d"));
    let text = "CREATE INDEX j ON t (\"A\")";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "A",
        at(text, "\"A\""),
    );
    let text = "CREATE INDEX j ON t (a, A)";
    assert_invalid(
        run(&mut tx, text),
        "a key or an index that names a column twice",
        at(text, "A"),
    );
    let text = "CREATE INDEX j ON t (b COLLATE binary)";
    assert_unsupported(
        run(&mut tx, text),
        "a COLLATE other than the column's",
        Some(at(text, "binary")),
    );
    let text = "CREATE INDEX j ON t (a DESC)";
    let a = text.find("a DESC").unwrap();
    assert_unsupported(run(&mut tx, text), "DESC", Some(Span::new(a, a + 1)));
    let text = "CREATE INDEX j ON t (a) WHERE a > 0";
    assert_unsupported(run(&mut tx, text), "WHERE", Some(at(text, "a > 0")));
    // The name: one any index has, without regard to ASCII case, quoted or not.
    for name in ["i", "I", "\"I\""] {
        let text = format!("CREATE INDEX {name} ON t (b)");
        let written = name.trim_matches('"');
        let start = "CREATE INDEX ".len();
        let span = Span::new(start, start + name.len());
        assert_name(run(&mut tx, &text), NameError::IndexExists, written, span);
        let text = format!("CREATE INDEX IF NOT EXISTS {name} ON t (b)");
        let prepared = sql::prepare(&text).unwrap();
        let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
        assert_eq!(plan.0, Node::Nothing);
        run(&mut tx, &text).unwrap();
    }
    // The statement is checked before the name.
    let text = "CREATE INDEX IF NOT EXISTS i ON t (d)";
    assert_name(run(&mut tx, text), NameError::NoColumn, "d", at(text, "d"));
    // Qualifiers.
    let text = "CREATE INDEX main.j ON t (a)";
    assert_name(
        run(&mut tx, text),
        NameError::NoSchema,
        "main",
        at(text, "main"),
    );
    let text = "CREATE INDEX j ON main.t (a)";
    assert_name(
        run(&mut tx, text),
        NameError::NoSchema,
        "main",
        at(text, "main"),
    );
    let text = "CREATE INDEX j ON system.tables (name)";
    assert_invalid(
        run(&mut tx, text),
        "the tables of the schema `system` cannot be changed",
        at(text, "system"),
    );
    let text = "CREATE INDEX system.j ON t (a)";
    assert_invalid(
        run(&mut tx, text),
        "the tables of the schema `system` cannot be changed",
        first(text, "system"),
    );
    // Nothing changed.
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
    assert_eq!(read(&db, "t").indexes().count(), 1);
}

#[test]
fn what_tables_refuses_comes_back_as_db() {
    let (_c, _magoi, db) = setup_tables("sql_indexes_db");
    let t = make_t(&db);
    let mut tx = db.begin().unwrap();
    for k in [1, 2, 1] {
        tx.insert(&t, &[Value::Integer(k), Value::Null, Value::Null])
            .unwrap();
    }
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    // A unique key the rows break.
    assert!(matches!(
        model_err(run(&mut tx, "CREATE UNIQUE INDEX u ON t (a)")),
        TablesError::Duplicate { index, .. } if index == "u"
    ));
    // A build in a transaction that wrote rows of its table.
    tx.insert(&t, &[Value::Integer(9), Value::Null, Value::Null])
        .unwrap();
    assert!(matches!(
        model_err(run(&mut tx, "CREATE INDEX i ON t (a)")),
        TablesError::BuildWithRows(name) if name == "t"
    ));
    // A name too long for `tables`, and the longest there is.
    let long = format!("CREATE INDEX {} ON t (a)", "i".repeat(256));
    let mut other = db.begin().unwrap();
    run(&mut other, &long.replacen('i', "", 1)).unwrap();
    assert!(matches!(
        model_err(run(&mut other, &long)),
        TablesError::BadDefinition("an index's name is 1 to 255 bytes")
    ));
    // The transaction goes on.
    tx.commit().unwrap();
    assert_eq!(read(&db, "t").indexes().count(), 0);
}

#[test]
fn an_index_made_and_dropped_in_one_transaction() {
    let (_c, _magoi, db) = setup_tables("sql_indexes_made_dropped");
    make_t(&db);
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE INDEX i ON t (a)").unwrap();
    assert_eq!(tx.index_names().unwrap(), ["i"]);
    run(&mut tx, "DROP INDEX I").unwrap();
    assert!(tx.index_names().unwrap().is_empty());
    run(&mut tx, "CREATE INDEX i ON t (b)").unwrap();
    tx.commit().unwrap();
    assert_eq!(indexes_of(&read(&db, "t")), [ix("i", &["b"], false, false)]);
}

#[test]
fn a_table_and_its_index_made_in_one_transaction() {
    let (_c, _magoi, db) = setup_tables("sql_indexes_table_and_index");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
    let t = tx.table("t").unwrap().unwrap();
    tx.insert(&t, &[Value::Integer(1), Value::text("x")])
        .unwrap();
    // A table the transaction made takes rows and a build together.
    run(&mut tx, "CREATE INDEX t_b ON t (b)").unwrap();
    run(&mut tx, "CREATE UNIQUE INDEX t_a ON t (a)").unwrap();
    tx.commit().unwrap();
    let t = read(&db, "t");
    assert_eq!(
        indexes_of(&t),
        [
            ix("t_b", &["b"], false, false),
            ix("t_a", &["a"], true, true)
        ]
    );
    assert_eq!(db.view().unwrap().index_len(&t, "t_b").unwrap(), 1);
}

#[test]
fn drop_index_finds_its_index_by_the_rule() {
    let (_c, _magoi, db) = setup_tables("sql_indexes_drop");
    let mut tx = db.begin().unwrap();
    tx.create_table(&TableDef {
        name: "t",
        columns: &[
            Column::new("a", Type::Integer),
            Column::new("b", Type::Text),
        ],
        indexes: &[
            Index::new("Ix", &["a"]),
            Index::new("iX", &["b"]),
            Index::new("ByA", &["a"]),
            Index::new("plain", &["b"]),
        ],
    })
    .unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    for (text, name) in [
        ("DROP INDEX nope", "nope"),
        ("DROP INDEX \"bya\"", "\"bya\""),
    ] {
        let written = name.trim_matches('"');
        assert_name(
            run(&mut tx, text),
            NameError::NoIndex,
            written,
            at(text, name),
        );
    }
    let text = "DROP INDEX IF EXISTS nope";
    let plan = sql::create_plan(&tx, &sql::prepare(text).unwrap(), &Params::new()).unwrap();
    assert_eq!(plan.0, Node::Nothing);
    run(&mut tx, text).unwrap();
    // Two names that differ only in case, as the Rust API can make: neither spelled as
    // written is ambiguous; one spelled exactly is taken.
    for text in ["DROP INDEX ix", "DROP INDEX IF EXISTS IX"] {
        let name = &text[text.len() - 2..];
        assert_name(
            run(&mut tx, text),
            NameError::Ambiguous,
            name,
            at(text, name),
        );
    }
    let text = "DROP INDEX bya";
    let plan = sql::create_plan(&tx, &sql::prepare(text).unwrap(), &Params::new()).unwrap();
    let t = tx.table("t").unwrap().unwrap();
    assert_eq!(
        plan.0,
        Node::DropIndex {
            table: t,
            index: "ByA".to_string()
        }
    );
    run(&mut tx, text).unwrap();
    run(&mut tx, "DROP INDEX iX").unwrap();
    run(&mut tx, "DROP INDEX ix").unwrap();
    run(&mut tx, "DROP INDEX \"plain\"").unwrap();
    // Qualifiers.
    let text = "DROP INDEX main.x";
    assert_name(
        run(&mut tx, text),
        NameError::NoSchema,
        "main",
        at(text, "main"),
    );
    let text = "DROP INDEX IF EXISTS system.x";
    assert_invalid(
        run(&mut tx, text),
        "the tables of the schema `system` cannot be changed",
        at(text, "system"),
    );
    tx.commit().unwrap();
    assert_eq!(read(&db, "t").indexes().count(), 0);
    assert!(db.view().unwrap().index_names().unwrap().is_empty());
}

#[test]
fn drop_index_refuses_a_constraints_index_and_takes_a_unique_indexs() {
    let (_c, _magoi, db) = setup_tables("sql_indexes_drop_constraint");
    run_committed(
        &db,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, email TEXT, UNIQUE (email))",
    )
    .unwrap();
    run_committed(&db, "CREATE UNIQUE INDEX t_email_unique ON t (email)").unwrap();
    let mut tx = db.begin().unwrap();
    for name in ["t_pkey", "T_EMAIL_KEY"] {
        for text in [
            format!("DROP INDEX {name}"),
            format!("DROP INDEX IF EXISTS {name}"),
        ] {
            assert_invalid(run(&mut tx, &text), CONSTRAINT, at(&text, name));
        }
    }
    // Made through the Rust API with the mark, refused the same way; and the Rust API
    // still drops them all.
    let t = tx.table("t").unwrap().unwrap();
    let t = tx
        .create_index(&t, &Index::unique_key("rust_key", &["id"]))
        .unwrap();
    assert_invalid(
        run(&mut tx, "DROP INDEX rust_key"),
        CONSTRAINT,
        Span::new(11, 19),
    );
    // The unique index on the same columns as the unique key is dropped.
    run(&mut tx, "DROP INDEX t_email_unique").unwrap();
    assert!(
        t.indexes().any(|i| i.name() == "t_email_unique"),
        "a handle from before"
    );
    let t = tx.table("t").unwrap().unwrap();
    let t = tx.drop_index(&t, "rust_key").unwrap();
    let t = tx.drop_index(&t, "t_email_key").unwrap();
    tx.drop_index(&t, "t_pkey").unwrap();
    tx.commit().unwrap();
    assert_eq!(read(&db, "t").indexes().count(), 0);
}
