//! `ALTER TABLE ... ADD` and `DROP` (`docs/sql-alter-table-plan.md`): the rows after each
//! action, a `DEFAULT` of each form the fill of the rows before the column and not a default,
//! every refusal with its kind, text and span and the order where two meet, each refused
//! statement changing nothing, the statements of one transaction around an `ADD` and two
//! clients, `system.columns` and `system.statistics` after each, `EXPLAIN`, a prepared
//! `ADD` run twice, and a value no parameter uses.

use super::support::{
    Sim, assert_invalid, assert_name, assert_unsupported, at, first, model_err, plan_with, query,
    rows_with, run, setup_tables,
};
use crate::model::tables::{self, Db, Table, Tx, Type, Value};
use crate::sql::exec::{HOLD_BYTES, WALK_FACTOR};
use crate::sql::plan::{Choices, LoopOrder, NewReads, Reads};
use crate::sql::{self, Error, NameError, ParameterError, Params, Span};

/// The table `name` as `tx` has it.
fn table(tx: &Tx<Sim>, name: &str) -> Table {
    tx.table(name).unwrap().unwrap()
}

/// The rows of `text`, run in a transaction of its own from the head, dropped.
fn query_head(db: &Db<Sim>, text: &str) -> Vec<Vec<Value>> {
    let mut tx = db.begin().unwrap();
    query(&mut tx, text)
}

/// Each line of `EXPLAIN` `text` (or of `EXPLAIN ESTIMATE` where `estimate` says).
fn plan_lines(tx: &mut Tx<Sim>, text: &str, estimate: bool) -> Vec<String> {
    let explain = if estimate {
        "EXPLAIN ESTIMATE"
    } else {
        "EXPLAIN"
    };
    query(tx, &format!("{explain} {text}"))
        .into_iter()
        .map(|row| match &row[0] {
            Value::Text(line) => line.clone(),
            other => panic!("a line: {other:?}"),
        })
        .collect()
}

fn int(i: i64) -> Value {
    Value::Integer(i)
}

/// A transaction of a new database holding `t (a INTEGER, b TEXT)` with two rows,
/// `(1, 'x')` and `(2, 'y')`, committed.
fn two_rows(name: &str) -> (impl Sized, Db<Sim>) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
    run(&mut tx, "INSERT INTO t VALUES (1, 'x'), (2, 'y')").unwrap();
    tx.commit().unwrap();
    ((c, engine), db)
}

#[test]
fn add_of_each_type_reads_its_fill() {
    let (_keep, db) = two_rows("sql_alter_add_types");
    let mut tx = db.begin().unwrap();
    for text in [
        "ALTER TABLE t ADD COLUMN i INTEGER DEFAULT 7",
        "ALTER TABLE t ADD n INTEGER NOT NULL DEFAULT -3",
        "ALTER TABLE t ADD p INTEGER DEFAULT (1 + 2)",
        "ALTER TABLE t ADD r REAL DEFAULT (CAST(1 AS REAL))",
        "ALTER TABLE t ADD s TEXT COLLATE nocase DEFAULT (upper('a'))",
        "ALTER TABLE t ADD f BOOLEAN DEFAULT TRUE",
        "ALTER TABLE t ADD x BLOB DEFAULT x'00ff'",
        "ALTER TABLE t ADD z TEXT",
        "ALTER TABLE t ADD q TEXT DEFAULT NULL",
    ] {
        let result = run(&mut tx, text).unwrap();
        assert!(
            result.columns().is_empty() && result.rows().is_empty(),
            "{text}"
        );
        assert_eq!(result.rows_changed(), 0, "{text}");
    }
    let filled = |a: i64, b: &str| {
        vec![
            int(a),
            Value::text(b),
            int(7),
            int(-3),
            int(3),
            Value::Real(1.0),
            Value::text("A"),
            Value::Boolean(true),
            Value::blob(vec![0x00, 0xff]),
            Value::Null,
            Value::Null,
        ]
    };
    assert_eq!(
        query(&mut tx, "SELECT * FROM t ORDER BY a"),
        [filled(1, "x"), filled(2, "y")]
    );
    let t = table(&tx, "t");
    let columns: Vec<(&str, Type, bool, Option<&str>)> = (t.columns().iter())
        .map(|c| (c.name(), c.ty(), c.is_nullable(), c.collation()))
        .collect();
    assert_eq!(
        columns[2..],
        [
            ("i", Type::Integer, true, None),
            ("n", Type::Integer, false, None),
            ("p", Type::Integer, true, None),
            ("r", Type::Real, true, None),
            ("s", Type::Text, true, Some("nocase")),
            ("f", Type::Boolean, true, None),
            ("x", Type::Blob, true, None),
            ("z", Type::Text, true, Some("binary")),
            ("q", Type::Text, true, Some("binary")),
        ]
    );
    // The column's collation compares the fill as any other value.
    assert_eq!(
        query(&mut tx, "SELECT a FROM t WHERE s = 'a' ORDER BY a"),
        [[int(1)], [int(2)]]
    );
    tx.commit().unwrap();
    assert_eq!(
        query_head(&db, "SELECT a, i, s FROM t WHERE a = 2"),
        [[int(2), int(7), Value::text("A")]]
    );
}

/// The fill is not a default (assumption 2): an `INSERT` that leaves the column out gives
/// NULL, refused for a NOT NULL column; one that gives it, its own value.
#[test]
fn the_fill_is_not_a_default() {
    let (_keep, db) = two_rows("sql_alter_not_default");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "ALTER TABLE t ADD c INTEGER DEFAULT 5").unwrap();
    run(&mut tx, "ALTER TABLE t ADD d TEXT NOT NULL DEFAULT 'free'").unwrap();
    run(&mut tx, "INSERT INTO t VALUES (3, 'z', 6, 'paid')").unwrap();
    run(&mut tx, "INSERT INTO t (a, d) VALUES (4, 'paid')").unwrap();
    assert_eq!(
        query(&mut tx, "SELECT a, c, d FROM t ORDER BY a"),
        [
            [int(1), int(5), Value::text("free")],
            [int(2), int(5), Value::text("free")],
            [int(3), int(6), Value::text("paid")],
            [int(4), Value::Null, Value::text("paid")],
        ]
    );
    // A `WHERE` on the column, and an index built on it after, read the fill.
    assert_eq!(
        query(&mut tx, "SELECT a FROM t WHERE c = 5 ORDER BY a"),
        [[int(1)], [int(2)]]
    );
    tx.commit().unwrap();
    // A build, in a transaction that writes no row of the table.
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE INDEX t_c ON t (c)").unwrap();
    let lines = plan_lines(&mut tx, "SELECT a FROM t WHERE c = 5", false);
    assert!(lines.iter().any(|l| l.contains("index t_c")), "{lines:?}");
    assert_eq!(
        query(&mut tx, "SELECT a FROM t WHERE c = 5 ORDER BY a"),
        [[int(1)], [int(2)]]
    );
    tx.commit().unwrap();
    // A row written again holds the fill as its own value.
    let mut tx = db.begin().unwrap();
    run(&mut tx, "UPDATE t SET b = 'w' WHERE a = 1").unwrap();
    assert_eq!(
        query(&mut tx, "SELECT c, d FROM t WHERE a = 1"),
        [[int(5), Value::text("free")]]
    );
    tx.commit().unwrap();
}

/// An `INSERT` that leaves a NOT NULL added column out is refused, as for any NOT NULL
/// column: the fill is not its value.
#[test]
fn an_insert_leaving_a_not_null_added_column_out() {
    let (_keep, db) = two_rows("sql_alter_insert_not_null");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "ALTER TABLE t ADD d TEXT NOT NULL DEFAULT 'free'").unwrap();
    let text = "INSERT INTO t (a, b) VALUES (3, 'z')";
    assert_invalid(
        run(&mut tx, text),
        "the column list leaves out a column that is NOT NULL",
        at(text, "a, b"),
    );
    assert_eq!(query(&mut tx, "SELECT count(*) FROM t"), [[int(2)]]);
}

#[test]
fn drop_and_the_name_taken_again() {
    let (_keep, db) = two_rows("sql_alter_drop");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "ALTER TABLE t ADD c INTEGER DEFAULT 1").unwrap();
    run(&mut tx, "INSERT INTO t VALUES (3, 'z', 30)").unwrap();
    for text in ["ALTER TABLE t DROP COLUMN c", "ALTER TABLE t DROP B"] {
        let result = run(&mut tx, text).unwrap();
        assert!(result.columns().is_empty() && result.rows().is_empty());
    }
    assert_eq!(
        query(&mut tx, "SELECT * FROM t ORDER BY a"),
        [[int(1)], [int(2)], [int(3)]]
    );
    let text = "SELECT c FROM t";
    assert_name(run(&mut tx, text), NameError::NoColumn, "c", at(text, "c"));
    // The name is free, and the new column reads its own fill, not the dropped values.
    run(&mut tx, "ALTER TABLE t ADD c TEXT").unwrap();
    run(&mut tx, "ALTER TABLE t ADD b INTEGER DEFAULT 9").unwrap();
    assert_eq!(
        query(&mut tx, "SELECT * FROM t ORDER BY a"),
        [
            [int(1), Value::Null, int(9)],
            [int(2), Value::Null, int(9)],
            [int(3), Value::Null, int(9)],
        ]
    );
    run(&mut tx, "INSERT INTO t VALUES (4, 'n', 40)").unwrap();
    tx.commit().unwrap();
    assert_eq!(
        query_head(&db, "SELECT * FROM t WHERE a > 2 ORDER BY a"),
        [
            [int(3), Value::Null, int(9)],
            [int(4), Value::text("n"), int(40)],
        ]
    );
}

/// What the table refuses (section 3): a qualifier, `system`'s tables, a table not there;
/// either `RENAME` refused whole, before any name is looked up.
#[test]
fn the_table_and_the_renames() {
    let (_keep, db) = two_rows("sql_alter_table_refused");
    let mut tx = db.begin().unwrap();
    let before = table(&tx, "t");
    let text = "ALTER TABLE system.tables ADD c INTEGER";
    assert_invalid(
        run(&mut tx, text),
        "the tables of the schema `system` cannot be changed",
        at(text, "system"),
    );
    let text = "ALTER TABLE other.t DROP a";
    assert_name(
        run(&mut tx, text),
        NameError::NoSchema,
        "other",
        at(text, "other"),
    );
    let text = "ALTER TABLE nope ADD c INTEGER PRIMARY KEY";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "nope",
        at(text, "nope"),
    );
    let text = "ALTER TABLE nope DROP a";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "nope",
        at(text, "nope"),
    );
    let text = r#"ALTER TABLE "T" DROP a"#;
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "T",
        at(text, r#""T""#),
    );
    for text in [
        "ALTER TABLE t RENAME TO u",
        "ALTER TABLE t RENAME COLUMN a TO c",
        "ALTER TABLE t RENAME a TO c",
        "ALTER TABLE nope RENAME TO u",
        "ALTER TABLE system.tables RENAME TO u",
        "ALTER TABLE other.t RENAME COLUMN a TO b",
    ] {
        assert_unsupported(run(&mut tx, text), "ALTER TABLE ... RENAME", None);
    }
    // Found by the rule of names.
    run(&mut tx, "ALTER TABLE T ADD c INTEGER").unwrap();
    assert_eq!(table(&tx, "t").columns().len(), 3);
    assert_ne!(table(&tx, "t"), before);
}

/// What `ADD` refuses (sections 4 and 6), each changing nothing.
#[test]
fn what_add_refuses() {
    let (_keep, db) = two_rows("sql_alter_add_refused");
    let mut tx = db.begin().unwrap();
    let before = table(&tx, "t");
    // A live column's name, by the rule: `A` beside `a`.
    for (text, name) in [
        ("ALTER TABLE t ADD a INTEGER", "a"),
        ("ALTER TABLE t ADD A TEXT", "A"),
        (r#"ALTER TABLE t ADD "B" TEXT"#, "B"),
    ] {
        let written = if name == "B" { r#""B""# } else { name };
        assert_name(
            run(&mut tx, text),
            NameError::DuplicateColumn,
            name,
            first(text, &format!("ADD {written}")).shifted(4),
        );
    }
    let unsupported = [
        (
            "ALTER TABLE t ADD c INTEGER PRIMARY KEY",
            "PRIMARY KEY",
            "a PRIMARY KEY or UNIQUE column added to a table",
        ),
        (
            "ALTER TABLE t ADD c INTEGER CONSTRAINT k UNIQUE",
            "CONSTRAINT k UNIQUE",
            "a PRIMARY KEY or UNIQUE column added to a table",
        ),
        (
            "ALTER TABLE t ADD c INTEGER CHECK (c > 0)",
            "CHECK (c > 0)",
            "CHECK",
        ),
        (
            "ALTER TABLE t ADD c INTEGER REFERENCES t (a)",
            "REFERENCES t (a)",
            "REFERENCES",
        ),
        (
            "ALTER TABLE t ADD c INTEGER DEFAULT ((SELECT a FROM t))",
            "(SELECT a FROM t)",
            "a subquery in DEFAULT",
        ),
        (
            "ALTER TABLE t ADD c BOOLEAN DEFAULT (EXISTS (SELECT a FROM t))",
            "EXISTS (SELECT a FROM t)",
            "a subquery in DEFAULT",
        ),
        (
            "ALTER TABLE t ADD c BOOLEAN DEFAULT (1 IN (SELECT a FROM t))",
            "1 IN (SELECT a FROM t)",
            "a subquery in DEFAULT",
        ),
        (
            "ALTER TABLE t ADD c BOOLEAN DEFAULT (1 = ANY (SELECT a FROM t))",
            "1 = ANY (SELECT a FROM t)",
            "a subquery in DEFAULT",
        ),
        (
            "ALTER TABLE t ADD c BOOLEAN DEFAULT ((1, 2) = (SELECT a, a FROM t))",
            "(1, 2) = (SELECT a, a FROM t)",
            "a subquery in DEFAULT",
        ),
        (
            "ALTER TABLE t ADD c INTEGER DEFAULT (1 + ?)",
            "?",
            "a parameter in DEFAULT",
        ),
        (
            "ALTER TABLE t ADD c INTEGER DEFAULT (abs(?2))",
            "?2",
            "a parameter in DEFAULT",
        ),
        (
            "ALTER TABLE t ADD c INTEGER DEFAULT (:a)",
            ":a",
            "a parameter in DEFAULT",
        ),
        (
            "ALTER TABLE t ADD c TEXT DEFAULT ('a' REGEXP 'b')",
            "'a' REGEXP 'b'",
            "REGEXP",
        ),
        // Its `CHECK` written first.
        (
            "ALTER TABLE t ADD c INTEGER CHECK (c > 0) COLLATE nope",
            "CHECK (c > 0)",
            "CHECK",
        ),
    ];
    for (text, part, what) in unsupported {
        assert_unsupported(run(&mut tx, text), what, Some(at(text, part)));
    }
    // A parameter given a value is refused as one given none: the walk reads no value.
    let text = "ALTER TABLE t ADD c INTEGER DEFAULT (?)";
    let prepared = sql::prepare(text).unwrap();
    assert_unsupported(
        sql::execute(&mut tx, &prepared, &Params::positional([int(1)])),
        "a parameter in DEFAULT",
        Some(at(text, "?")),
    );
    let invalid = [
        (
            "ALTER TABLE t ADD c INTEGER COLLATE binary",
            "COLLATE binary",
            "a COLLATE on a column that is not TEXT",
        ),
        (
            "ALTER TABLE t ADD c TEXT COLLATE binary COLLATE nocase",
            "COLLATE nocase",
            "a second COLLATE on a column",
        ),
        // A second `DEFAULT`, before its expression is walked or evaluated.
        (
            "ALTER TABLE t ADD c INTEGER DEFAULT 1 DEFAULT (1 / 0)",
            "DEFAULT (1 / 0)",
            "a second DEFAULT on a column",
        ),
        (
            "ALTER TABLE t ADD c INTEGER DEFAULT 1 DEFAULT ((SELECT a FROM t))",
            "DEFAULT ((SELECT a FROM t))",
            "a second DEFAULT on a column",
        ),
        // A first `DEFAULT` of NULL is a `DEFAULT` all the same.
        (
            "ALTER TABLE t ADD c INTEGER DEFAULT NULL DEFAULT 1",
            "DEFAULT 1",
            "a second DEFAULT on a column",
        ),
        (
            "ALTER TABLE t ADD c INTEGER DEFAULT (count(*))",
            "count(*)",
            "an aggregate function outside a select item, `HAVING` and `ORDER BY`",
        ),
        (
            "ALTER TABLE t ADD c INTEGER DEFAULT ((1, 2))",
            "(1, 2)",
            "a row value where one value stands",
        ),
    ];
    for (text, part, what) in invalid {
        assert_invalid(run(&mut tx, text), what, at(text, part));
    }
    let text = "ALTER TABLE t ADD c TEXT COLLATE klingon";
    assert_name(
        run(&mut tx, text),
        NameError::NoCollation,
        "klingon",
        at(text, "klingon"),
    );
    // A column, bare or qualified, names nothing in a `DEFAULT`.
    let text = "ALTER TABLE t ADD c INTEGER DEFAULT (a + 1)";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "a",
        at(text, "a + 1").cut(1),
    );
    let text = "ALTER TABLE t ADD c INTEGER DEFAULT (t.a)";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "t",
        at(text, "t.a").cut(1),
    );
    // Its type: the column's, or an untyped NULL.
    for (text, part, what, found) in [
        (
            "ALTER TABLE t ADD c REAL DEFAULT 1",
            "1",
            "a value for a REAL column",
            Type::Integer,
        ),
        (
            "ALTER TABLE t ADD c INTEGER DEFAULT 'x'",
            "'x'",
            "a value for an INTEGER column",
            Type::Text,
        ),
        (
            "ALTER TABLE t ADD c BOOLEAN DEFAULT 1",
            "1",
            "a value for a BOOLEAN column",
            Type::Integer,
        ),
        // The type before the value: the division is not run.
        (
            "ALTER TABLE t ADD c TEXT DEFAULT (1 / 0)",
            "1 / 0",
            "a value for a TEXT column",
            Type::Integer,
        ),
    ] {
        match run(&mut tx, text).unwrap_err() {
            Error::Type {
                what: w,
                found: f,
                span,
            } => assert_eq!((w, f, span), (what, vec![Some(found)], at(text, part))),
            err => panic!("{text}: {err:?}"),
        }
    }
    // Its value: an evaluation that fails is its error.
    let text = "ALTER TABLE t ADD c INTEGER DEFAULT (1 / 0)";
    match run(&mut tx, text).unwrap_err() {
        Error::Evaluation { what, span } => {
            assert_eq!((what, span), ("division by zero", at(text, "1 / 0")))
        }
        err => panic!("{err:?}"),
    }
    // Its length: over 255 bytes refused, a TEXT (counted in bytes) and a BLOB.
    for (text, literal) in [
        (
            format!("ALTER TABLE t ADD c TEXT DEFAULT '{}'", "é".repeat(128)),
            format!("'{}'", "é".repeat(128)),
        ),
        (
            format!(
                "ALTER TABLE t ADD c TEXT DEFAULT (concat('{}', 'b'))",
                "a".repeat(255)
            ),
            format!("concat('{}', 'b')", "a".repeat(255)),
        ),
        (
            format!("ALTER TABLE t ADD c BLOB DEFAULT x'{}'", "ab".repeat(256)),
            format!("x'{}'", "ab".repeat(256)),
        ),
    ] {
        assert_invalid(
            run(&mut tx, &text),
            "a DEFAULT over 255 bytes",
            at(&text, &literal),
        );
    }
    // NOT NULL with no fill, or a NULL one, in either order, whatever the rows.
    for text in [
        "ALTER TABLE t ADD c INTEGER NOT NULL",
        "ALTER TABLE t ADD c INTEGER NOT NULL DEFAULT NULL",
        "ALTER TABLE t ADD c INTEGER DEFAULT NULL NOT NULL",
        "ALTER TABLE t ADD c INTEGER NOT NULL DEFAULT (CAST(NULL AS INTEGER))",
        "ALTER TABLE t ADD c INTEGER NOT NULL DEFAULT (nullif(1, 1))",
    ] {
        assert_invalid(
            run(&mut tx, text),
            "a NOT NULL column added with no DEFAULT, or a NULL one",
            first(text, "ADD c").shifted(4),
        );
    }
    run(&mut tx, "CREATE TABLE e (a INTEGER)").unwrap();
    let text = "ALTER TABLE e ADD c INTEGER NOT NULL";
    assert_invalid(
        run(&mut tx, text),
        "a NOT NULL column added with no DEFAULT, or a NULL one",
        first(text, "ADD c").shifted(4),
    );
    // A refusal of a constraint comes before NOT NULL's, its constraints all read.
    let text = "ALTER TABLE t ADD c INTEGER NOT NULL CHECK (c > 0)";
    assert_unsupported(run(&mut tx, text), "CHECK", Some(at(text, "CHECK (c > 0)")));
    // The name before the constraints.
    let text = "ALTER TABLE t ADD a INTEGER CHECK (a > 0)";
    assert_name(
        run(&mut tx, text),
        NameError::DuplicateColumn,
        "a",
        first(text, "ADD a").shifted(4),
    );
    assert_eq!(table(&tx, "t"), before);
    assert_eq!(
        query(&mut tx, "SELECT * FROM t ORDER BY a"),
        [[int(1), Value::text("x")], [int(2), Value::text("y")]]
    );
}

/// The longest fill `tables` keeps, 255 bytes, is taken, a TEXT and a BLOB.
#[test]
fn a_fill_of_255_bytes() {
    let (_keep, db) = two_rows("sql_alter_long_fill");
    let mut tx = db.begin().unwrap();
    let text = "a".repeat(255);
    run(
        &mut tx,
        &format!("ALTER TABLE t ADD c TEXT DEFAULT '{text}'"),
    )
    .unwrap();
    let blob = "ab".repeat(255);
    run(
        &mut tx,
        &format!("ALTER TABLE t ADD d BLOB DEFAULT x'{blob}'"),
    )
    .unwrap();
    assert_eq!(
        query(&mut tx, "SELECT c, d FROM t WHERE a = 1"),
        [[Value::text(text), Value::blob(vec![0xab; 255])]]
    );
}

/// The constraints in either order: `DEFAULT 'x' COLLATE nocase` and `COLLATE nocase
/// DEFAULT 'x'` both a `nocase` column filled with `'x'`.
#[test]
fn constraints_in_either_order() {
    let (_keep, db) = two_rows("sql_alter_either_order");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "ALTER TABLE t ADD c TEXT DEFAULT 'x' COLLATE nocase",
    )
    .unwrap();
    run(
        &mut tx,
        "ALTER TABLE t ADD d TEXT COLLATE nocase DEFAULT 'x'",
    )
    .unwrap();
    run(&mut tx, "ALTER TABLE t ADD e INTEGER DEFAULT 4 NOT NULL").unwrap();
    let t = table(&tx, "t");
    for column in &t.columns()[2..4] {
        assert_eq!(column.collation(), Some("nocase"));
    }
    assert!(!t.columns()[4].is_nullable());
    assert_eq!(
        query(
            &mut tx,
            "SELECT c, d, e FROM t WHERE c = 'X' AND d = 'X' ORDER BY a"
        ),
        [
            [Value::text("x"), Value::text("x"), int(4)],
            [Value::text("x"), Value::text("x"), int(4)],
        ]
    );
}

/// What `DROP` refuses (sections 5 and 6), each changing nothing.
#[test]
fn what_drop_refuses() {
    let (_c, _magoi, db) = setup_tables("sql_alter_drop_refused");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, u INTEGER UNIQUE, k INTEGER, b TEXT)",
    )
    .unwrap();
    run(&mut tx, "CREATE INDEX t_a ON t (a)").unwrap();
    run(&mut tx, "CREATE UNIQUE INDEX t_k ON t (k)").unwrap();
    // A column named by a constraint's index and another: the constraint's text.
    run(&mut tx, "CREATE INDEX t_u ON t (u, a)").unwrap();
    run(&mut tx, "CREATE TABLE one (x INTEGER)").unwrap();
    // The last column of a table, named by an index too: the index's refusal first.
    run(&mut tx, "CREATE TABLE keyed (x INTEGER PRIMARY KEY)").unwrap();
    run(&mut tx, "CREATE TABLE indexed (x INTEGER)").unwrap();
    run(&mut tx, "CREATE INDEX indexed_x ON indexed (x)").unwrap();
    let before = table(&tx, "t");
    let constraint =
        "a column of a PRIMARY KEY or UNIQUE constraint is dropped only with its table";
    let index = "a column an index names: drop the index first";
    for (text, name, what) in [
        ("ALTER TABLE t DROP id", "id", constraint),
        ("ALTER TABLE t DROP COLUMN U", "U", constraint),
        ("ALTER TABLE t DROP a", "a", index),
        ("ALTER TABLE t DROP k", "k", index),
        ("ALTER TABLE one DROP x", "x", "the last column of a table"),
        ("ALTER TABLE keyed DROP x", "x", constraint),
        ("ALTER TABLE indexed DROP x", "x", index),
    ] {
        assert_invalid(run(&mut tx, text), what, at(text, name));
    }
    let text = "ALTER TABLE t DROP nope";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "nope",
        at(text, "nope"),
    );
    let text = r#"ALTER TABLE t DROP "B""#;
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "B",
        at(text, r#""B""#),
    );
    assert_eq!(table(&tx, "t"), before);
    // With the index dropped, the column goes.
    run(&mut tx, "DROP INDEX t_k").unwrap();
    run(&mut tx, "ALTER TABLE t DROP k").unwrap();
    let names: Vec<String> = (table(&tx, "t").columns().iter())
        .map(|c| c.name().to_string())
        .collect();
    assert_eq!(names, ["id", "a", "u", "b"]);
}

/// One transaction (section 7): an insert, an `ADD`, an insert, committed; the rows read
/// on the head, and after a commit off the head beside another client's rows.
#[test]
fn one_transaction_around_an_add() {
    let (_keep, db) = two_rows("sql_alter_one_transaction");
    let mut a = db.begin().unwrap();
    let mut b = db.begin().unwrap();
    run(&mut a, "INSERT INTO t VALUES (3, 'z')").unwrap();
    run(&mut a, "ALTER TABLE t ADD c INTEGER DEFAULT 5").unwrap();
    // A statement after the `ADD` plans against the new schema.
    run(&mut a, "INSERT INTO t VALUES (4, 'w', 40)").unwrap();
    let text = "INSERT INTO t VALUES (5, 'v')";
    assert_invalid(
        run(&mut a, text),
        "a row of VALUES does not have a value for each column",
        at(text, "5, 'v'"),
    );
    assert_eq!(
        query(&mut a, "SELECT * FROM t ORDER BY a"),
        [
            [int(1), Value::text("x"), int(5)],
            [int(2), Value::text("y"), int(5)],
            [int(3), Value::text("z"), int(5)],
            [int(4), Value::text("w"), int(40)],
        ]
    );
    // The other client's rows, committed first, from the same head.
    run(&mut b, "INSERT INTO t VALUES (10, 'b')").unwrap();
    b.commit().unwrap();
    a.commit().unwrap();
    assert_eq!(
        query_head(&db, "SELECT * FROM t ORDER BY a"),
        [
            [int(1), Value::text("x"), int(5)],
            [int(2), Value::text("y"), int(5)],
            [int(3), Value::text("z"), int(5)],
            [int(4), Value::text("w"), int(40)],
            [int(10), Value::text("b"), int(5)],
        ]
    );
    // On the head: a second client's rows read the fill too.
    let (_keep, db) = two_rows("sql_alter_one_transaction_head");
    let mut a = db.begin().unwrap();
    run(&mut a, "INSERT INTO t VALUES (3, 'z')").unwrap();
    run(&mut a, "ALTER TABLE t ADD c INTEGER DEFAULT 5").unwrap();
    run(&mut a, "INSERT INTO t VALUES (4, 'w', 40)").unwrap();
    a.commit().unwrap();
    assert_eq!(
        query_head(&db, "SELECT a, c FROM t ORDER BY a"),
        [
            [int(1), int(5)],
            [int(2), int(5)],
            [int(3), int(5)],
            [int(4), int(40)],
        ]
    );
}

/// `system.columns` after an `ADD` and a `DROP`, positions renumbered;
/// `system.statistics` unchanged by either.
#[test]
fn system_tables_after_each() {
    let (_keep, db) = two_rows("sql_alter_system");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE INDEX t_a ON t (a)").unwrap();
    run(&mut tx, "ANALYZE t").unwrap();
    let statistics = "SELECT * FROM system.statistics";
    let analysed = query(&mut tx, statistics);
    assert!(!analysed.is_empty());
    let columns = "SELECT position, name, type, nullable, collation FROM system.columns \
                   WHERE schema = '' ORDER BY position";
    let text = |s: &str| Value::text(s);
    run(&mut tx, "ALTER TABLE t ADD c INTEGER NOT NULL DEFAULT 0").unwrap();
    assert_eq!(
        query(&mut tx, columns),
        [
            vec![
                int(1),
                text("a"),
                text("INTEGER"),
                Value::Boolean(true),
                Value::Null
            ],
            vec![
                int(2),
                text("b"),
                text("TEXT"),
                Value::Boolean(true),
                text("binary")
            ],
            vec![
                int(3),
                text("c"),
                text("INTEGER"),
                Value::Boolean(false),
                Value::Null
            ],
        ]
    );
    assert_eq!(query(&mut tx, statistics), analysed);
    run(&mut tx, "ALTER TABLE t DROP b").unwrap();
    assert_eq!(
        query(&mut tx, columns),
        [
            vec![
                int(1),
                text("a"),
                text("INTEGER"),
                Value::Boolean(true),
                Value::Null
            ],
            vec![
                int(2),
                text("c"),
                text("INTEGER"),
                Value::Boolean(false),
                Value::Null
            ],
        ]
    );
    assert_eq!(query(&mut tx, statistics), analysed);
}

/// `EXPLAIN` and `EXPLAIN ESTIMATE` of each action (section 8): the change written, and
/// nothing altered.
#[test]
fn explained() {
    let (_keep, db) = two_rows("sql_alter_explain");
    let mut tx = db.begin().unwrap();
    let before = table(&tx, "t");
    for estimate in [false, true] {
        assert_eq!(
            plan_lines(
                &mut tx,
                "ALTER TABLE T ADD COLUMN plan TEXT NOT NULL DEFAULT 'free'",
                estimate
            ),
            [
                "alter table t",
                "  add column: plan TEXT NOT NULL",
                "  fill: 'free'",
            ]
        );
        assert_eq!(
            plan_lines(
                &mut tx,
                "ALTER TABLE t ADD note TEXT COLLATE nocase",
                estimate
            ),
            ["alter table t", "  add column: note TEXT COLLATE nocase"]
        );
        assert_eq!(
            plan_lines(
                &mut tx,
                "ALTER TABLE t ADD n INTEGER DEFAULT NULL",
                estimate
            ),
            ["alter table t", "  add column: n INTEGER"]
        );
        assert_eq!(
            plan_lines(
                &mut tx,
                "ALTER TABLE t ADD r REAL DEFAULT (-(1.5 * 2))",
                estimate
            ),
            ["alter table t", "  add column: r REAL", "  fill: -3.0"]
        );
        assert_eq!(
            plan_lines(
                &mut tx,
                "ALTER TABLE t ADD x BLOB DEFAULT x'0aff'",
                estimate
            ),
            ["alter table t", "  add column: x BLOB", "  fill: x'0aff'"]
        );
        assert_eq!(
            plan_lines(&mut tx, "ALTER TABLE t DROP COLUMN B", estimate),
            ["alter table t", "  drop column: b"]
        );
    }
    // Under `EXPLAIN` each refusal is the statement's.
    let text = "EXPLAIN ALTER TABLE t ADD c INTEGER NOT NULL";
    assert_invalid(
        run(&mut tx, text),
        "a NOT NULL column added with no DEFAULT, or a NULL one",
        first(text, "ADD c").shifted(4),
    );
    let text = "EXPLAIN ALTER TABLE t DROP nope";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "nope",
        at(text, "nope"),
    );
    assert_eq!(table(&tx, "t"), before);
    // A plan's text and `Debug` form, as the oracles check every plan.
    for text in [
        "ALTER TABLE t ADD c INTEGER DEFAULT 1",
        "ALTER TABLE t DROP b",
    ] {
        let prepared = sql::prepare(text).unwrap();
        let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
        super::support::check_text(&plan);
    }
}

/// A prepared `ADD` run twice: the second is `DuplicateColumn`, each run planned against
/// the schema it is run on. A value given to an `ALTER TABLE` is `Unused`.
#[test]
fn prepared_and_parameters() {
    let (_keep, db) = two_rows("sql_alter_prepared");
    let mut tx = db.begin().unwrap();
    let text = "ALTER TABLE t ADD c INTEGER DEFAULT 1";
    let prepared = sql::prepare(text).unwrap();
    sql::execute(&mut tx, &prepared, &Params::new()).unwrap();
    assert_name(
        sql::execute(&mut tx, &prepared, &Params::new()),
        NameError::DuplicateColumn,
        "c",
        first(text, "ADD c").shifted(4),
    );
    for text in ["ALTER TABLE t ADD d INTEGER", "ALTER TABLE t DROP c"] {
        let prepared = sql::prepare(text).unwrap();
        for params in [
            Params::positional([int(1)]),
            Params::new().named(":a", int(1)),
        ] {
            match sql::execute(&mut tx, &prepared, &params).unwrap_err() {
                Error::Parameter {
                    kind: ParameterError::Unused,
                    span: None,
                    ..
                } => {}
                err => panic!("{text}: {err:?}"),
            }
        }
    }
    assert_eq!(table(&tx, "t").columns().len(), 3);
}

/// A span moved by `n` bytes, and cut to `n` bytes, for the tests' needles.
trait Moved {
    fn shifted(self, n: usize) -> Span;
    fn cut(self, n: usize) -> Span;
}

impl Moved for Span {
    fn shifted(self, n: usize) -> Span {
        Span::new(self.start + n, self.end)
    }

    fn cut(self, n: usize) -> Span {
        Span::new(self.start, self.start + n)
    }
}

/// What `tables` refuses of an `ADD`: a name past 255 bytes, and a column past the 4,024 of
/// the table's life, the dropped ones counted.
#[test]
fn what_tables_refuses_of_an_add() {
    let (_keep, db) = two_rows("sql_alter_tables_refuses");
    let mut tx = db.begin().unwrap();
    let text = format!("ALTER TABLE t ADD {} INTEGER", "c".repeat(256));
    assert!(matches!(
        model_err(run(&mut tx, &text)),
        tables::Error::BadDefinition("a column's name is 1 to 255 bytes")
    ));
    run(
        &mut tx,
        &format!("ALTER TABLE t ADD {} INTEGER", "c".repeat(255)),
    )
    .unwrap();
    let columns: Vec<String> = (0..4022).map(|i| format!("c{i} BOOLEAN")).collect();
    run(
        &mut tx,
        &format!("CREATE TABLE wide ({})", columns.join(", ")),
    )
    .unwrap();
    for text in [
        "ALTER TABLE wide ADD a BOOLEAN",
        "ALTER TABLE wide DROP c0",
        "ALTER TABLE wide ADD b BOOLEAN",
    ] {
        run(&mut tx, text).unwrap_or_else(|err| panic!("{text}: {err:?}"));
    }
    let text = "ALTER TABLE wide ADD c BOOLEAN";
    assert!(matches!(
        model_err(run(&mut tx, text)),
        tables::Error::BadDefinition("no slot left in the table")
    ));
    // A drop gives no slot back.
    run(&mut tx, "ALTER TABLE wide DROP b").unwrap();
    assert!(matches!(
        model_err(run(&mut tx, text)),
        tables::Error::BadDefinition("no slot left in the table")
    ));
    run(&mut tx, "ALTER TABLE t ADD c BOOLEAN").unwrap();
}

/// An altered table read each way a join, a subquery and an aggregate read one: held, keyed,
/// looked up through an index of an added column, and its index alone. The rows are the
/// same, the fill of the rows before the column among them.
#[test]
fn an_altered_table_read_each_way() {
    let (_c, _magoi, db) = setup_tables("sql_alter_each_way");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE r (id INTEGER PRIMARY KEY, dead TEXT, v INTEGER)",
        "INSERT INTO r VALUES (1, 'x', 10), (2, 'y', 20)",
        "CREATE TABLE names (id INTEGER PRIMARY KEY, name TEXT COLLATE nocase)",
        "INSERT INTO names VALUES (1, 'INIT'), (2, 'new'), (3, 'gone')",
        "ALTER TABLE r DROP dead",
        "ALTER TABLE r ADD tag TEXT COLLATE nocase NOT NULL DEFAULT 'Init'",
        "ALTER TABLE r ADD opt INTEGER",
        "ALTER TABLE r ADD n INTEGER NOT NULL DEFAULT 7",
        "INSERT INTO r VALUES (3, 30, 'new', 3, 8), (4, 40, 'INIT', NULL, 7), \
         (5, 50, 'NEW', 5, 9)",
    ] {
        run(&mut tx, text).unwrap_or_else(|err| panic!("{text}: {err:?}"));
    }
    let forced = Choices {
        order: LoopOrder::Written,
        new_reads: Some(NewReads {
            margin: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    };
    let ways = [
        ("chosen", Choices::default()),
        (
            "held",
            Choices {
                order: LoopOrder::Written,
                reads: Reads::Held,
                ..Choices::default()
            },
        ),
        (
            "looked up",
            Choices {
                order: LoopOrder::Written,
                reads: Reads::Lookups,
                ..Choices::default()
            },
        ),
        ("forced", forced),
    ];
    let pairs = |pairs: &[(i64, Option<i64>)]| -> Vec<Vec<Value>> {
        (pairs.iter())
            .map(|(a, b)| vec![int(*a), b.map_or(Value::Null, int)])
            .collect()
    };
    let cases = [
        (
            "SELECT names.id, r.id FROM names JOIN r ON r.tag = names.name ORDER BY 1 + r.id",
            pairs(&[
                (1, Some(1)),
                (1, Some(2)),
                (2, Some(3)),
                (1, Some(4)),
                (2, Some(5)),
            ]),
        ),
        (
            "SELECT names.id, r.id FROM names LEFT JOIN r ON r.tag = names.name AND r.n > 7 \
             ORDER BY names.id, r.id",
            pairs(&[(1, None), (2, Some(3)), (2, Some(5)), (3, None)]),
        ),
        (
            "SELECT names.id, (SELECT sum(r.n) FROM r WHERE r.tag = names.name) FROM names \
             ORDER BY names.id",
            pairs(&[(1, Some(21)), (2, Some(17)), (3, None)]),
        ),
        (
            "SELECT names.id, r.id FROM names JOIN r ON r.n = names.id + 6 ORDER BY r.id",
            pairs(&[
                (1, Some(1)),
                (1, Some(2)),
                (2, Some(3)),
                (1, Some(4)),
                (3, Some(5)),
            ]),
        ),
        (
            "SELECT count(*), min(n) FROM r WHERE n >= 7",
            pairs(&[(5, Some(7))]),
        ),
        (
            "SELECT count(*), opt FROM r GROUP BY opt ORDER BY opt",
            pairs(&[(3, None), (1, Some(3)), (1, Some(5))]),
        ),
        (
            "SELECT n, n + 1 FROM r WHERE n >= 7 ORDER BY n",
            pairs(&[
                (7, Some(8)),
                (7, Some(8)),
                (7, Some(8)),
                (8, Some(9)),
                (9, Some(10)),
            ]),
        ),
    ];
    // With no index of the added columns, then with one of each.
    for indexed in [false, true] {
        if indexed {
            tx.commit().unwrap();
            tx = db.begin().unwrap();
            for text in [
                "CREATE INDEX r_tag ON r (tag)",
                "CREATE INDEX r_opt ON r (opt)",
                "CREATE INDEX r_n ON r (n)",
            ] {
                run(&mut tx, text).unwrap();
            }
        }
        for (text, want) in &cases {
            for (way, choices) in &ways {
                let rows = rows_with(&mut tx, text, choices, WALK_FACTOR, HOLD_BYTES);
                assert_eq!(&rows.unwrap(), want, "{text}, {way}, indexed {indexed}");
            }
        }
        // The reads meant: `(case, way, what its plan holds)`.
        let reads: &[(usize, usize, &str)] = if indexed {
            &[
                (
                    0,
                    2,
                    "index r_tag, for each outer row: tag COLLATE nocase = names.name",
                ),
                (
                    1,
                    2,
                    "index r_tag, for each outer row: tag COLLATE nocase = names.name",
                ),
                (4, 3, "from: index r_n"),
                (5, 3, "by hops of index r_opt"),
                (6, 3, "rows: n from the index"),
            ]
        } else {
            &[
                (0, 3, "keyed by: r.tag COLLATE nocase = names.name"),
                (3, 3, "keyed by: r.n = names.id + 6"),
            ]
        };
        for (case, way, read) in reads {
            let text = format!("EXPLAIN {}", cases[*case].0);
            let plan = plan_with(&tx, &text, &ways[*way].1).to_string();
            assert!(plan.contains(read), "{read} in {plan}");
        }
    }
}
