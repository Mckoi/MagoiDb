//! The system tables (`docs/sql-layer-plan.md`, section 8): each table's columns and
//! rows, in order, for tables made through the Rust API; a column dropped and one
//! added; a database with no tables; the system tables' own rows; the transaction's own
//! changes; the names of the schema and its tables; each refused form of the query; a
//! user table called `tables`; and, over random schemas, the record of index names
//! against `system.indexes`.

use super::support::{
    Sim, assert_invalid, assert_name, assert_unsupported, at, first, make_tables, query, run,
    setup_tables,
};
use crate::model::tables::{Column, Db, Index, Table, TableDef, Tx, Type, Value};
use crate::sql::{NameError, ResultSet, Span};
use crate::test_support::Rng;

fn t(s: &str) -> Value {
    Value::text(s)
}

fn i(n: i64) -> Value {
    Value::Integer(n)
}

fn b(x: bool) -> Value {
    Value::Boolean(x)
}

const NULL: Value = Value::Null;

/// `SELECT * FROM system.<name>` in `tx`.
fn select(tx: &mut Tx<Sim>, name: &str) -> ResultSet {
    run(tx, &format!("SELECT * FROM system.{name}")).unwrap()
}

fn names(columns: &[&str]) -> Vec<String> {
    columns.iter().map(|c| c.to_string()).collect()
}

/// The five system tables' rows of `system.tables`, written apart from the code.
fn system_table_rows() -> Vec<Vec<Value>> {
    [
        "columns",
        "index_columns",
        "indexes",
        "statistics",
        "tables",
    ]
    .iter()
    .map(|name| vec![t("system"), t(name)])
    .collect()
}

/// The system tables' columns as `system.columns` lists them, written apart from the
/// code.
fn system_column_rows() -> Vec<Vec<Value>> {
    let text = |table: &str, n: i64, name: &str| {
        vec![
            t("system"),
            t(table),
            i(n),
            t(name),
            t("TEXT"),
            b(false),
            t("binary"),
        ]
    };
    let typed = |table: &str, n: i64, name: &str, ty: &str| {
        vec![t("system"), t(table), i(n), t(name), t(ty), b(false), NULL]
    };
    vec![
        text("columns", 1, "schema"),
        text("columns", 2, "table_name"),
        typed("columns", 3, "position", "INTEGER"),
        text("columns", 4, "name"),
        text("columns", 5, "type"),
        typed("columns", 6, "nullable", "BOOLEAN"),
        vec![
            t("system"),
            t("columns"),
            i(7),
            t("collation"),
            t("TEXT"),
            b(true),
            t("binary"),
        ],
        text("index_columns", 1, "schema"),
        text("index_columns", 2, "table_name"),
        text("index_columns", 3, "index_name"),
        typed("index_columns", 4, "position", "INTEGER"),
        text("index_columns", 5, "column_name"),
        text("indexes", 1, "schema"),
        text("indexes", 2, "name"),
        text("indexes", 3, "table_name"),
        typed("indexes", 4, "is_unique", "BOOLEAN"),
        typed("indexes", 5, "is_primary", "BOOLEAN"),
        typed("indexes", 6, "is_constraint", "BOOLEAN"),
        typed("indexes", 7, "has_prefix", "BOOLEAN"),
        text("statistics", 1, "schema"),
        text("statistics", 2, "table_name"),
        vec![
            t("system"),
            t("statistics"),
            i(3),
            t("index_name"),
            t("TEXT"),
            b(true),
            t("binary"),
        ],
        vec![
            t("system"),
            t("statistics"),
            i(4),
            t("column_count"),
            t("INTEGER"),
            b(true),
            NULL,
        ],
        typed("statistics", 5, "row_count", "INTEGER"),
        vec![
            t("system"),
            t("statistics"),
            i(6),
            t("value_count"),
            t("INTEGER"),
            b(true),
            NULL,
        ],
        text("tables", 1, "schema"),
        text("tables", 2, "name"),
    ]
}

/// Tables made through the Rust API: `users`, of every type, with a primary key, a
/// unique key and a unique index on the same column, and indexes of both forms of
/// slot; and `orders`, with no index.
fn make_users_and_orders(db: &Db<Sim>) -> (Table, Table) {
    let mut tx = db.begin().unwrap();
    let users = tx
        .create_table(&TableDef {
            name: "users",
            columns: &[
                Column::new("id", Type::Integer).not_null(),
                Column::new("name", Type::Text).not_null().collate("nocase"),
                Column::new("photo", Type::Blob),
                Column::new("score", Type::Real),
                Column::new("active", Type::Boolean).not_null(),
            ],
            indexes: &[
                Index::primary("users_pkey", &["id"]),
                Index::unique_key("users_name_key", &["name"]),
                Index::new("users_name_unique", &["name"]).unique(),
                Index::new("by_name_p", &["name"]).with_prefix(),
                Index::new("by_score", &["score", "id"]),
                Index::new("by_photo", &["photo"]),
                Index::new("by_active", &["active"]).without_prefix(),
            ],
        })
        .unwrap();
    let orders = tx
        .create_table(&TableDef {
            name: "orders",
            columns: &[Column::new("n", Type::Integer)],
            indexes: &[],
        })
        .unwrap();
    tx.commit().unwrap();
    (users, orders)
}

#[test]
fn a_database_with_no_tables_shows_the_system_tables() {
    let (_c, _magoi, db) = setup_tables("sql_system_empty");
    let mut tx = db.begin().unwrap();
    let tables = select(&mut tx, "tables");
    assert_eq!(tables.columns(), names(&["schema", "name"]));
    assert_eq!(tables.rows(), system_table_rows());
    assert_eq!((tables.len(), tables.rows_changed()), (5, 0));
    let columns = select(&mut tx, "columns");
    assert_eq!(
        columns.columns(),
        names(&[
            "schema",
            "table_name",
            "position",
            "name",
            "type",
            "nullable",
            "collation"
        ])
    );
    assert_eq!(columns.rows(), system_column_rows());
    let indexes = select(&mut tx, "indexes");
    assert_eq!(
        indexes.columns(),
        names(&[
            "schema",
            "name",
            "table_name",
            "is_unique",
            "is_primary",
            "is_constraint",
            "has_prefix"
        ])
    );
    assert!(indexes.is_empty());
    let index_columns = select(&mut tx, "index_columns");
    assert_eq!(
        index_columns.columns(),
        names(&[
            "schema",
            "table_name",
            "index_name",
            "position",
            "column_name"
        ])
    );
    assert!(index_columns.is_empty());
    let statistics = select(&mut tx, "statistics");
    assert_eq!(
        statistics.columns(),
        names(&[
            "schema",
            "table_name",
            "index_name",
            "column_count",
            "row_count",
            "value_count"
        ])
    );
    assert!(statistics.is_empty());
    // A read changes nothing.
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
}

/// The columns `system.columns` lists for each system table are the columns of the
/// result its read gives, in order.
#[test]
fn a_system_tables_columns_are_its_results() {
    let (_c, _magoi, db) = setup_tables("sql_system_own_columns");
    let mut tx = db.begin().unwrap();
    let listed = select(&mut tx, "columns");
    for name in [
        "tables",
        "columns",
        "indexes",
        "index_columns",
        "statistics",
    ] {
        let result = select(&mut tx, name);
        let from_columns: Vec<String> = listed
            .rows()
            .iter()
            .filter(|row| row[0] == t("system") && row[1] == t(name))
            .map(|row| match &row[3] {
                Value::Text(column) => column.clone(),
                other => panic!("a name that is not TEXT: {other:?}"),
            })
            .collect();
        assert_eq!(result.columns(), from_columns, "{name}");
    }
}

#[test]
fn the_rows_of_tables_made_through_the_rust_api() {
    let (_c, _magoi, db) = setup_tables("sql_system_rows");
    make_users_and_orders(&db);
    let mut tx = db.begin().unwrap();

    let mut want = vec![vec![t(""), t("orders")], vec![t(""), t("users")]];
    want.extend(system_table_rows());
    assert_eq!(select(&mut tx, "tables").rows(), want);

    let mut want = vec![
        vec![
            t(""),
            t("orders"),
            i(1),
            t("n"),
            t("INTEGER"),
            b(true),
            NULL,
        ],
        vec![
            t(""),
            t("users"),
            i(1),
            t("id"),
            t("INTEGER"),
            b(false),
            NULL,
        ],
        vec![
            t(""),
            t("users"),
            i(2),
            t("name"),
            t("TEXT"),
            b(false),
            t("nocase"),
        ],
        vec![
            t(""),
            t("users"),
            i(3),
            t("photo"),
            t("BLOB"),
            b(true),
            NULL,
        ],
        vec![
            t(""),
            t("users"),
            i(4),
            t("score"),
            t("REAL"),
            b(true),
            NULL,
        ],
        vec![
            t(""),
            t("users"),
            i(5),
            t("active"),
            t("BOOLEAN"),
            b(false),
            NULL,
        ],
    ];
    want.extend(system_column_rows());
    let columns = select(&mut tx, "columns");
    assert_eq!(columns.len(), want.len());
    for (got, want) in columns.rows().iter().zip(&want) {
        assert_eq!(got, want);
    }

    // schema, name, table_name, is_unique, is_primary, is_constraint, has_prefix.
    let index = |name: &str, unique, primary, constraint, prefix| {
        vec![
            t(""),
            t(name),
            t("users"),
            b(unique),
            b(primary),
            b(constraint),
            b(prefix),
        ]
    };
    let indexes = select(&mut tx, "indexes");
    let want = [
        index("users_pkey", true, true, true, true),
        index("users_name_key", true, false, true, false),
        index("users_name_unique", true, false, false, false),
        index("by_name_p", false, false, false, true),
        index("by_score", false, false, false, true),
        index("by_photo", false, false, false, false),
        index("by_active", false, false, false, false),
    ];
    assert_eq!(indexes.len(), want.len());
    for (got, want) in indexes.rows().iter().zip(&want) {
        assert_eq!(got, want);
    }

    let column =
        |index: &str, n: i64, column: &str| vec![t(""), t("users"), t(index), i(n), t(column)];
    assert_eq!(
        select(&mut tx, "index_columns").rows(),
        [
            column("users_pkey", 1, "id"),
            column("users_name_key", 1, "name"),
            column("users_name_unique", 1, "name"),
            column("by_name_p", 1, "name"),
            column("by_score", 1, "score"),
            column("by_score", 2, "id"),
            column("by_photo", 1, "photo"),
            column("by_active", 1, "active"),
        ]
    );
}

/// A system table shows live columns only, numbered among them.
#[test]
fn a_column_dropped_and_one_added() {
    let (_c, _magoi, db) = setup_tables("sql_system_alter");
    let mut tx = db.begin().unwrap();
    let table = tx
        .create_table(&TableDef {
            name: "t",
            columns: &[
                Column::new("a", Type::Integer),
                Column::new("b", Type::Text),
                Column::new("c", Type::Real),
            ],
            indexes: &[Index::new("t_c", &["c"])],
        })
        .unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let table = tx.drop_column(&table, "b").unwrap();
    tx.add_column(&table, &Column::new("d", Type::Text), &Value::text("fill"))
        .unwrap();
    let rows: Vec<Vec<Value>> = select(&mut tx, "columns")
        .rows()
        .iter()
        .filter(|row| row[0] == t(""))
        .cloned()
        .collect();
    assert_eq!(
        rows,
        [
            vec![t(""), t("t"), i(1), t("a"), t("INTEGER"), b(true), NULL],
            vec![t(""), t("t"), i(2), t("c"), t("REAL"), b(true), NULL],
            vec![t(""), t("t"), i(3), t("d"), t("TEXT"), b(true), t("binary")],
        ]
    );
    assert_eq!(
        select(&mut tx, "index_columns").rows(),
        [vec![t(""), t("t"), t("t_c"), i(1), t("c")]]
    );
}

#[test]
fn the_rows_are_the_transactions_own_view() {
    let (_c, _magoi, db) = setup_tables("sql_system_own_view");
    make_tables(&db, &["old"]);
    let user_tables = |tx: &mut Tx<Sim>| -> Vec<Value> {
        select(tx, "tables")
            .rows()
            .iter()
            .filter(|row| row[0] == t(""))
            .map(|row| row[1].clone())
            .collect()
    };
    let mut tx = db.begin().unwrap();
    tx.create_table(&TableDef {
        name: "new",
        columns: &[Column::new("a", Type::Integer)],
        indexes: &[Index::new("new_a", &["a"])],
    })
    .unwrap();
    run(&mut tx, "DROP TABLE old").unwrap();
    assert_eq!(user_tables(&mut tx), [t("new")]);
    assert_eq!(select(&mut tx, "indexes").len(), 1);
    // Another transaction sees the head.
    let mut other = db.begin().unwrap();
    assert_eq!(user_tables(&mut other), [t("old")]);
    assert!(select(&mut other, "indexes").is_empty());
    drop(other);
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    assert_eq!(user_tables(&mut tx), [t("new")]);
}

#[test]
fn the_schema_and_its_tables_are_named_by_the_rule() {
    let (_c, _magoi, db) = setup_tables("sql_system_names");
    let mut tx = db.begin().unwrap();
    for text in [
        "SELECT * FROM SYSTEM.Tables",
        r#"SELECT * FROM "system"."tables""#,
        "select * from System.TABLES;",
    ] {
        assert_eq!(run(&mut tx, text).unwrap().rows(), system_table_rows());
    }
    let text = r#"SELECT * FROM "System".tables"#;
    assert_name(
        run(&mut tx, text),
        NameError::NoSchema,
        "System",
        at(text, r#""System""#),
    );
    let text = "SELECT * FROM main.tables";
    assert_name(
        run(&mut tx, text),
        NameError::NoSchema,
        "main",
        at(text, "main"),
    );
    let text = "SELECT * FROM system.nothing";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "nothing",
        at(text, "nothing"),
    );
    let text = r#"SELECT * FROM system."Tables""#;
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "Tables",
        at(text, r#""Tables""#),
    );
}

#[test]
fn every_other_form_of_query_is_refused() {
    let (_c, _magoi, db) = setup_tables("sql_system_refused");
    make_tables(&db, &["t"]);
    let mut tx = db.begin().unwrap();
    // The statement, what is refused, and the text its span covers, if it has one.
    let cases: &[(&str, &str, Option<&str>)] = &[
        (
            "SELECT * FROM system.tables FULL JOIN system.columns ON 1 = 1",
            "FULL JOIN",
            Some("columns"),
        ),
        (
            "SELECT * FROM system.tables ORDER BY 2",
            "a column's position in ORDER BY",
            Some("2"),
        ),
        (
            "SELECT * FROM system.tables ORDER BY name, (3) LIMIT 1",
            "a column's position in ORDER BY",
            Some("(3)"),
        ),
        // A subquery in `FROM` runs (`docs/sql-subqueries-plan.md`): a part inside it is
        // refused where the walk meets it.
        (
            "SELECT * FROM (SELECT * FROM system.tables FULL JOIN system.columns ON TRUE) s",
            "FULL JOIN",
            Some("columns"),
        ),
    ];
    for &(text, what, part) in cases {
        let span = part.map(|part| at(text, part));
        assert_unsupported(run(&mut tx, text), what, span);
    }
    // What the union plan lifted (`docs/sql-union-plan.md`): a compound of system tables,
    // each row of `system.tables` once.
    let once = query(
        &mut tx,
        "SELECT * FROM system.tables UNION SELECT * FROM system.tables ORDER BY schema, name",
    );
    assert_eq!(
        once,
        query(&mut tx, "SELECT * FROM system.tables ORDER BY schema, name")
    );
    // What the joins plan lifted (`docs/sql-joins-plan.md`): a system table joined to
    // another, by a comma and by `JOIN ... ON`; and `system.columns` joined to
    // `system.tables` on the schema and the name, a row for each column of each table.
    let tables = query(&mut tx, "SELECT * FROM system.tables");
    let columns = query(&mut tx, "SELECT * FROM system.columns");
    let comma = query(&mut tx, "SELECT * FROM system.tables, system.columns");
    assert_eq!(comma.len(), tables.len() * columns.len());
    let on = "SELECT * FROM system.tables JOIN system.columns ON 1 = 1";
    assert_eq!(query(&mut tx, on), comma);
    let text = "SELECT t.schema, t.name, c.name FROM system.tables t JOIN system.columns c \
        ON c.table_name = t.name AND c.schema = t.schema \
        ORDER BY c.schema, c.table_name, c.position";
    let want: Vec<Vec<Value>> = (columns.iter())
        .map(|c| vec![c[0].clone(), c[1].clone(), c[3].clone()])
        .collect();
    assert_eq!(query(&mut tx, text), want);
    // What the aggregates plan lifted: `DISTINCT` and `GROUP BY` run on a system table,
    // each giving its rows here in the order of their first columns, schema and name;
    // and `HAVING` on a query that groups nothing is refused for that.
    let all = query(&mut tx, "SELECT * FROM system.tables");
    assert_eq!(query(&mut tx, "SELECT DISTINCT * FROM system.tables"), all);
    assert_eq!(
        query(&mut tx, "SELECT * FROM system.tables GROUP BY schema, name"),
        all
    );
    let text = "SELECT * FROM system.tables HAVING 1 = 1";
    assert_invalid(
        run(&mut tx, text),
        "`HAVING` in a query with no `GROUP BY` and no aggregate in its select items",
        at(text, "1 = 1"),
    );
    // What the expressions plan lifted: a column list, `*` beside a name, `*, *`, an
    // alias, a `WHERE` and a table of the partition run; a qualifier or a table that
    // names nothing is a name error.
    for text in [
        "SELECT name FROM system.tables",
        "SELECT *, name FROM system.tables",
        "SELECT *, * FROM system.tables",
        "SELECT * FROM system.tables t",
        "SELECT * FROM system.tables AS x",
        "SELECT * FROM system.tables WHERE name = 'x'",
        "SELECT * FROM system.tables ORDER BY name DESC LIMIT 1 OFFSET 1",
        "SELECT * FROM t",
    ] {
        run(&mut tx, text).unwrap();
    }
    let text = "SELECT x.* FROM system.tables";
    assert_name(run(&mut tx, text), NameError::NoTable, "x", at(text, "x"));
    let text = "SELECT * FROM nothing";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "nothing",
        at(text, "nothing"),
    );
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
}

/// A user table called `tables` is a row of `system.tables` beside the system table,
/// told apart by `schema`; with no qualifier the name is the user table's.
#[test]
fn a_user_table_called_tables() {
    let (_c, _magoi, db) = setup_tables("sql_system_user_tables");
    make_tables(&db, &["tables", "system"]);
    let mut tx = db.begin().unwrap();
    let mut want = vec![vec![t(""), t("system")], vec![t(""), t("tables")]];
    want.extend(system_table_rows());
    assert_eq!(select(&mut tx, "tables").rows(), want);
    // With no qualifier, the user's table: its one column, and no rows.
    tx.insert(&tx.table("tables").unwrap().unwrap(), &[Value::Integer(7)])
        .unwrap();
    let result = run(&mut tx, "SELECT * FROM tables").unwrap();
    assert_eq!(result.columns(), ["a"]);
    assert_eq!(result.rows(), [[Value::Integer(7)]]);
    // A name with no qualifier never finds a system table.
    let text = "SELECT * FROM columns";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "columns",
        first(text, "columns"),
    );
    assert_eq!(first(text, "columns"), Span::new(14, 21));
}

/// Over random schemas made through the Rust API, the names `index_names` gives are
/// the `name`s of `system.indexes`, and `index_table` of each is its `table_name`.
#[test]
fn the_record_of_index_names_agrees_with_system_indexes() {
    let (_c, _magoi, db) = setup_tables("sql_system_random");
    let types = [
        Type::Integer,
        Type::Real,
        Type::Text,
        Type::Blob,
        Type::Boolean,
    ];
    let mut rng = Rng::new(83);
    let mut next = 0;
    let mut seen = 0;
    for round in 0..12 {
        let mut tx = db.begin().unwrap();
        for _ in 0..1 + rng.below(3) {
            let existing = tx.tables().unwrap();
            match rng.below(4) {
                // A new table with up to three indexes.
                0 | 1 => {
                    let n = 1 + rng.below(4) as usize;
                    let columns: Vec<Column> = (0..n)
                        .map(|c| Column::new(format!("c{c}"), types[rng.below(5) as usize]))
                        .collect();
                    let indexes: Vec<Index> = (0..rng.below(4))
                        .map(|_| {
                            next += 1;
                            let column = format!("c{}", rng.below(n as u64));
                            let index = Index::new(format!("ix{next}"), &[&column]);
                            if rng.one_in(3) { index.unique() } else { index }
                        })
                        .collect();
                    next += 1;
                    tx.create_table(&TableDef {
                        name: &format!("t{next}"),
                        columns: &columns,
                        indexes: &indexes,
                    })
                    .unwrap();
                }
                // An index built on a table.
                2 if !existing.is_empty() => {
                    let name = &existing[rng.below(existing.len() as u64) as usize];
                    let table = tx.table(name).unwrap().unwrap();
                    next += 1;
                    let column = table.columns()[0].name().to_string();
                    tx.create_index(&table, &Index::new(format!("ix{next}"), &[&column]))
                        .unwrap();
                }
                // A table dropped, or an index of one.
                _ if !existing.is_empty() => {
                    let name = &existing[rng.below(existing.len() as u64) as usize];
                    let table = tx.table(name).unwrap().unwrap();
                    let index = table.indexes().next().map(|i| i.name().to_string());
                    match index {
                        Some(index) if rng.one_in(2) => {
                            tx.drop_index(&table, &index).unwrap();
                        }
                        _ => tx.drop_table(name).unwrap(),
                    }
                }
                _ => {}
            }
        }
        let rows = select(&mut tx, "indexes");
        let mut from_rows: Vec<(String, String)> = rows
            .rows()
            .iter()
            .map(|row| match (&row[1], &row[2]) {
                (Value::Text(index), Value::Text(table)) => (index.clone(), table.clone()),
                other => panic!("not names: {other:?}"),
            })
            .collect();
        from_rows.sort();
        let from_record: Vec<(String, String)> = tx
            .index_names()
            .unwrap()
            .into_iter()
            .map(|name| {
                let table = tx.index_table(&name).unwrap().unwrap();
                (name, table.name().to_string())
            })
            .collect();
        assert_eq!(from_record, from_rows, "round {round}");
        seen += from_rows.len();
        tx.commit().unwrap();
    }
    assert!(seen > 20, "the schemas had indexes: {seen}");
}

/// `count(*)` over each system table: its rows, as a scan reads them.
#[test]
fn count_over_each_system_table() {
    let (_c, _magoi, db) = setup_tables("sql_system_count");
    make_tables(&db, &["t", "u"]);
    let mut tx = db.begin().unwrap();
    for name in [
        "tables",
        "columns",
        "indexes",
        "index_columns",
        "statistics",
    ] {
        let all = query(&mut tx, &format!("SELECT * FROM system.{name}")).len();
        let counted = query(&mut tx, &format!("SELECT count(*) FROM system.{name}"));
        assert_eq!(counted, vec![vec![Value::Integer(all as i64)]], "{name}");
    }
}

/// The system tables in subqueries of each kind (`docs/sql-subqueries-plan.md`): as a
/// value, under `EXISTS`, after `IN` and in `FROM`, uncorrelated and correlated.
#[test]
fn system_tables_in_subqueries() {
    let (_c, _magoi, db) = setup_tables("sql_system_subqueries");
    make_tables(&db, &["p", "q"]);
    let mut tx = db.begin().unwrap();
    let names = |rows: Vec<Vec<Value>>| -> Vec<Value> {
        rows.into_iter().map(|mut r| r.remove(0)).collect()
    };
    let text = "SELECT name FROM system.tables WHERE schema = '' AND name IN         (SELECT table_name FROM system.columns WHERE name = 'a') ORDER BY name";
    assert_eq!(names(query(&mut tx, text)), [t("p"), t("q")]);
    let text = "SELECT t.name FROM system.tables t WHERE EXISTS         (SELECT 1 FROM system.indexes i WHERE i.table_name = t.name) ORDER BY t.name";
    let with_indexes = names(query(&mut tx, text));
    assert!(!with_indexes.contains(&t("p")), "{with_indexes:?}");
    let text = "SELECT (SELECT count(*) FROM system.columns c WHERE c.table_name = t.name AND c.schema = t.schema)         FROM system.tables t WHERE t.name = 'p'";
    assert_eq!(query(&mut tx, text), [[i(1)]]);
    let text = "SELECT count(*) FROM (SELECT * FROM system.tables WHERE schema = '') t";
    assert_eq!(query(&mut tx, text), [[i(2)]]);
}
