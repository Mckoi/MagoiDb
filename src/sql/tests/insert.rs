//! `INSERT` (`docs/sql-writes-plan.md`, sections 6, 7 and 12), what the script files of
//! `sqltests/writes/` cannot hold: the rows as `tables` stored them, the plan's `Debug`
//! form, `create_plan` reading no row and editing nothing, parameters in the order of
//! the text, a dropped and an added column, large values, a table created in the
//! transaction, leases, and `BuildWithRows` both ways.

use super::support::{
    Sim, assert_invalid, at, make_tables, model_err, query, query_with, run, setup_tables,
};
use crate::model::tables::{self, Column, Tx, Type, Value};
use crate::sql::{self, Error, Params, Span};

fn rows(tx: &Tx<Sim>, name: &str) -> Vec<(u64, Vec<Value>)> {
    let table = tx.table(name).unwrap().unwrap();
    tx.rows(&table, 0).unwrap().map(Result::unwrap).collect()
}

/// The rows as `tables` stored them, with the ids it gave, and `rows_changed`.
#[test]
fn an_insert_writes_its_rows_and_counts_them() {
    let (_c, _magoi, db) = setup_tables("sql_insert_rows");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    let result = run(
        &mut tx,
        "INSERT INTO t VALUES (1, 'x'), (2, NULL), (3, 'z')",
    )
    .unwrap();
    assert_eq!(result.rows_changed(), 3);
    assert!(result.columns().is_empty() && result.is_empty());
    let result = run(&mut tx, "INSERT INTO t (b) VALUES ('w')").unwrap();
    assert_eq!(result.rows_changed(), 1);
    // A lease gave ids 1 on, in the order of the rows.
    assert_eq!(
        rows(&tx, "t"),
        [
            (1, vec![Value::Integer(1), Value::text("x")]),
            (2, vec![Value::Integer(2), Value::Null]),
            (3, vec![Value::Integer(3), Value::text("z")]),
            (4, vec![Value::Null, Value::text("w")]),
        ]
    );
    // A query and a schema statement change no rows.
    assert_eq!(run(&mut tx, "SELECT * FROM t").unwrap().rows_changed(), 0);
    assert_eq!(
        run(&mut tx, "CREATE TABLE u (a INTEGER)")
            .unwrap()
            .rows_changed(),
        0
    );
    let head = tx.commit().unwrap();
    let view = db.view_at(head.index).unwrap();
    let t = view.table("t").unwrap().unwrap();
    assert_eq!(view.rows(&t, 0).unwrap().count(), 4);
}

/// The plan of an `INSERT` holds each row in the table's column order, NULL for a
/// column left out, its constants folded; `create_plan` reads no row and edits
/// nothing, and a value that fails is found only when the statement runs.
#[test]
fn the_plan_of_an_insert_and_create_plan() {
    let (_c, _magoi, db) = setup_tables("sql_insert_plan");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (a INTEGER, b TEXT, c REAL)").unwrap();
    tx.commit().unwrap();
    let tx = db.begin().unwrap();
    let prepared = sql::prepare("INSERT INTO t (c, a) VALUES (1.5, 2 * 3), (NULL, ?)").unwrap();
    let params = Params::positional([Value::Integer(9)]);
    let plan = sql::create_plan(&tx, &prepared, &params).unwrap();
    assert_eq!(
        format!("{plan:?}"),
        "Insert { table: Table(\"t\"), rows: Values([[Const(Integer(6)), Const(Null), \
         Const(Real(1.5))], [Const(Integer(9)), Const(Null), Const(Null)]]) }"
    );
    let failing = sql::prepare("INSERT INTO t (a) VALUES (1), (1 / 0)").unwrap();
    sql::create_plan(&tx, &failing, &Params::new()).unwrap();
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
    let mut tx = db.begin().unwrap();
    match sql::execute(&mut tx, &failing, &Params::new()) {
        Err(Error::Evaluation { what, span }) => assert_eq!(
            (what, span),
            (
                "division by zero",
                at("INSERT INTO t (a) VALUES (1), (1 / 0)", "1 / 0")
            )
        ),
        other => panic!("{other:?}"),
    }
    // Nothing was written, and the transaction goes on.
    assert!(rows(&tx, "t").is_empty());
    sql::execute(&mut tx, &prepared, &params).unwrap();
    assert_eq!(rows(&tx, "t").len(), 2);
    tx.commit().unwrap();
}

/// Parameters are numbered in the order of the text, row by row.
#[test]
fn parameters_in_the_order_of_the_text() {
    let (_c, _magoi, db) = setup_tables("sql_insert_params");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
    let prepared = sql::prepare("INSERT INTO t VALUES (?, ?), (?, :name), (?1, ?)").unwrap();
    let params = Params::positional([
        Value::Integer(1),
        Value::text("one"),
        Value::Integer(3),
        Value::Integer(4),
        Value::text("four"),
    ])
    .named(":name", Value::text("named"));
    // `?1` takes the first value, and the bare `?` after it the next after the
    // largest so far, the fourth... which is an INTEGER, for the TEXT column.
    match sql::execute(&mut tx, &prepared, &params) {
        Err(Error::Type { what, span, .. }) => {
            let last = "INSERT INTO t VALUES (?, ?), (?, :name), (?1, ?)"
                .rfind('?')
                .unwrap();
            assert_eq!(
                (what, span),
                ("a value for a TEXT column", Span::new(last, last + 1))
            );
        }
        other => panic!("{other:?}"),
    }
    let prepared = sql::prepare("INSERT INTO t VALUES (?, ?), (?, :name), (?1, ?)").unwrap();
    let params = Params::positional([
        Value::Integer(1),
        Value::text("one"),
        Value::Integer(3),
        Value::text("four"),
    ])
    .named(":name", Value::text("named"));
    assert_eq!(
        sql::execute(&mut tx, &prepared, &params)
            .unwrap()
            .rows_changed(),
        3
    );
    let got: Vec<Vec<Value>> = rows(&tx, "t").into_iter().map(|(_, r)| r).collect();
    assert_eq!(
        got,
        [
            vec![Value::Integer(1), Value::text("one")],
            vec![Value::Integer(3), Value::text("named")],
            vec![Value::Integer(1), Value::text("four")],
        ]
    );
}

/// A dropped column is no column of the statement, and an added one takes NULL when an
/// `INSERT` leaves it out: its fill value is what rows written before it read as, not
/// a default.
#[test]
fn a_dropped_and_an_added_column() {
    let (_c, _magoi, db) = setup_tables("sql_insert_columns");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (a INTEGER, b TEXT, c INTEGER)").unwrap();
    run(&mut tx, "INSERT INTO t VALUES (1, 'x', 10)").unwrap();
    let table = tx.table("t").unwrap().unwrap();
    let table = tx.drop_column(&table, "b").unwrap();
    tx.add_column(&table, &Column::new("d", Type::Integer), &Value::Integer(7))
        .unwrap();
    run(&mut tx, "INSERT INTO t VALUES (2, 20, 200)").unwrap();
    run(&mut tx, "INSERT INTO t (a) VALUES (3)").unwrap();
    let text = "INSERT INTO t VALUES (4, 'x', 40, 400)";
    assert_invalid(
        run(&mut tx, text),
        "a row of VALUES does not have a value for each column",
        at(text, "4, 'x', 40, 400"),
    );
    assert_eq!(
        query(&mut tx, "SELECT * FROM t"),
        [
            [1, 10, 7].map(Value::Integer).to_vec(),
            [2, 20, 200].map(Value::Integer).to_vec(),
            vec![Value::Integer(3), Value::Null, Value::Null],
        ]
    );
    tx.commit().unwrap();
}

/// A value over 255 bytes is stored large by `tables`, and reads back whole.
#[test]
fn large_values() {
    let (_c, _magoi, db) = setup_tables("sql_insert_large");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (a INTEGER, b TEXT, c BLOB)").unwrap();
    let text = "é".repeat(400);
    let blob = vec![0xFE; 2000];
    let prepared = sql::prepare("INSERT INTO t VALUES (1, ?, ?)").unwrap();
    let params = Params::positional([Value::text(text.as_str()), Value::blob(blob.clone())]);
    sql::execute(&mut tx, &prepared, &params).unwrap();
    let head = tx.commit().unwrap();
    let view = db.view_at(head.index).unwrap();
    let t = view.table("t").unwrap().unwrap();
    assert_eq!(view.large(&t, 1, "b").unwrap().len(), 800);
    let mut tx = db.begin().unwrap();
    assert_eq!(
        query_with(&mut tx, "SELECT b, c FROM t WHERE a = 1", &Params::new()),
        [[Value::text(text.as_str()), Value::blob(blob)]]
    );
}

/// A table created in the transaction takes ids from its own sequence, with no lease,
/// so the commit lands on the head it began from; a table of the base leases once a
/// statement, however many rows it inserts.
#[test]
fn ids_and_leases() {
    let (_c, _magoi, db) = setup_tables("sql_insert_ids");
    let mut tx = db.begin().unwrap();
    let base = tx.base();
    run(&mut tx, "CREATE TABLE t (a INTEGER)").unwrap();
    run(&mut tx, "INSERT INTO t VALUES (1), (2), (3)").unwrap();
    assert_eq!(
        rows(&tx, "t").iter().map(|r| r.0).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert_eq!(tx.commit().unwrap().index, base.index + 1);
    let db = db.with_lease_size(4);
    let mut tx = db.begin().unwrap();
    let base = tx.base();
    let values: Vec<String> = (0..10).map(|i| format!("({i})")).collect();
    run(
        &mut tx,
        &format!("INSERT INTO t VALUES {}", values.join(", ")),
    )
    .unwrap();
    // One lease commit, of the larger of the lease size and the ten ids.
    assert_eq!(db.partition().view().unwrap().head().index, base.index + 1);
    assert_eq!(
        rows(&tx, "t").iter().map(|r| r.0).collect::<Vec<_>>(),
        (1..=13).collect::<Vec<u64>>()
    );
    tx.commit().unwrap();
}

/// A transaction that built an index on a table of its base writes no rows of it, and
/// one that wrote rows of it builds no index: `BuildWithRows`, as `Db`, from the batch
/// call, with nothing written.
#[test]
fn build_with_rows_both_ways() {
    let (_c, _magoi, db) = setup_tables("sql_insert_built");
    make_tables(&db, &["t"]);
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE INDEX t_a ON t (a)").unwrap();
    let err = model_err(run(&mut tx, "INSERT INTO t VALUES (1)"));
    assert!(
        matches!(&err, tables::Error::BuildWithRows(n) if n == "t"),
        "{err:?}"
    );
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    run(&mut tx, "INSERT INTO t VALUES (1)").unwrap();
    let err = model_err(run(&mut tx, "CREATE INDEX t_b ON t (a)"));
    assert!(
        matches!(&err, tables::Error::BuildWithRows(n) if n == "t"),
        "{err:?}"
    );
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    assert_eq!(query(&mut tx, "SELECT a FROM t"), [[Value::Integer(1)]]);
}

/// The plan of an `INSERT` from a query: the query's plan, through an index where its
/// `WHERE` answers one, and for each column of the table the result column it takes.
/// A type error on a column of `*` is at the target's name, which a `t.*` shares.
#[test]
fn the_plan_of_an_insert_from_a_query() {
    let (_c, _magoi, db) = setup_tables("sql_insert_query_plan");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT, w REAL)",
    )
    .unwrap();
    let prepared =
        sql::prepare("INSERT INTO t (w, id) SELECT w, id + 1 FROM t WHERE id = 3").unwrap();
    let plan = format!(
        "{:?}",
        sql::create_plan(&tx, &prepared, &Params::new()).unwrap()
    );
    assert!(
        plan.starts_with(
            "Insert { table: Table(\"t\"), rows: Query { query: Query { source: Table(\"t\"), \
             access: Index { index: \"t_pkey\""
        ) && plan.ends_with("places: [Some(1), None, Some(0)] } }"),
        "{plan}"
    );
    run(&mut tx, "CREATE TABLE u (a INTEGER, b INTEGER, c REAL)").unwrap();
    let text = "INSERT INTO u SELECT q.* FROM t AS q";
    match run(&mut tx, text) {
        Err(Error::Type { what, span, .. }) => {
            assert_eq!(what, "a value for an INTEGER column");
            assert_eq!(span, at(text, "u"));
        }
        other => panic!("{other:?}"),
    }
}

/// A source query with a tail: its plan holds the keys and the window, and its rows
/// are inserted in its order, so that their row ids rise with it.
#[test]
fn a_source_query_with_a_tail() {
    let (_c, _magoi, db) = setup_tables("sql_insert_tail");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE s (k INTEGER, v TEXT)").unwrap();
    run(
        &mut tx,
        "INSERT INTO s VALUES (3, 'c'), (1, 'a'), (4, 'd'), (2, 'b')",
    )
    .unwrap();
    run(&mut tx, "CREATE TABLE u (k INTEGER, v TEXT)").unwrap();
    let text = "INSERT INTO u SELECT k, v FROM s ORDER BY k DESC LIMIT 3 OFFSET 0";
    let prepared = sql::prepare(text).unwrap();
    let plan = format!(
        "{:?}",
        sql::create_plan(&tx, &prepared, &Params::new()).unwrap()
    );
    assert!(
        plan.contains(
            "descending: true }], window: Some(Window { offset: 0, count: 3 }), group: None, \
             distinct: None, estimate: NONE }"
        ),
        "{plan}"
    );
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 3);
    let stored = rows(&tx, "u");
    let ids: Vec<u64> = stored.iter().map(|(id, _)| *id).collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "{ids:?}");
    let values: Vec<Vec<Value>> = stored.into_iter().map(|(_, v)| v).collect();
    let want = [(4, "d"), (3, "c"), (2, "b")].map(|(k, v)| vec![Value::Integer(k), Value::text(v)]);
    assert_eq!(values, want);
}

/// A source query that groups, and one with `DISTINCT` (`docs/sql-aggregates-plan.md`,
/// section 14): its rows inserted in the order it gives them; the type of a result
/// column refused at its select item.
#[test]
fn a_grouped_and_a_distinct_source_query() {
    let (_c, _magoi, db) = setup_tables("sql_insert_grouped");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE s (k INTEGER, v TEXT)",
        "INSERT INTO s VALUES (1, 'b'), (2, 'a'), (3, 'b'), (4, 'c')",
        "CREATE TABLE u (v TEXT, n INTEGER)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let text = "INSERT INTO u SELECT v, count(*) FROM s GROUP BY v ORDER BY count(*) DESC, v";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 3);
    let values: Vec<Vec<Value>> = rows(&tx, "u").into_iter().map(|(_, v)| v).collect();
    assert_eq!(
        values,
        vec![
            vec![Value::text("b"), Value::Integer(2)],
            vec![Value::text("a"), Value::Integer(1)],
            vec![Value::text("c"), Value::Integer(1)]
        ]
    );
    let text = "INSERT INTO u (v) SELECT DISTINCT v FROM s WHERE k > 1";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 3);
    // `max(id) + 1` runs, and makes a key no guard protects.
    let text = "INSERT INTO u SELECT 'z', max(n) + 1 FROM u";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 1);
    let text = "INSERT INTO u (n) SELECT avg(k) FROM s";
    match run(&mut tx, text).unwrap_err() {
        crate::sql::Error::Type { what, span, .. } => {
            assert_eq!(
                (what, &text[span.start..span.end]),
                ("a value for an INTEGER column", "avg(k)")
            );
        }
        err => panic!("{err:?}"),
    }
}

/// A source query that is a join (`docs/sql-joins-plan.md`, section 14), and one that
/// reads its own target: an `INSERT` gathers every row before it writes one.
#[test]
fn a_source_query_that_is_a_join() {
    let (_c, _magoi, db) = super::support::setup_tables("sql_insert_join");
    let mut tx = db.begin().unwrap();
    super::joins::abc(&mut tx);
    super::support::run(&mut tx, "CREATE TABLE t (k INTEGER, v INTEGER)").unwrap();
    let int = Value::Integer;
    let text = "INSERT INTO t SELECT a.id, b.y FROM a JOIN b ON b.a_id = a.id";
    assert_eq!(
        super::support::run(&mut tx, text).unwrap().rows_changed(),
        3
    );
    let text = "INSERT INTO a SELECT a.id * 10 + b.id, b.y FROM a JOIN b ON b.a_id = a.id";
    assert_eq!(
        super::support::run(&mut tx, text).unwrap().rows_changed(),
        3
    );
    let got = super::support::query(&mut tx, "SELECT id, x FROM a ORDER BY id");
    assert_eq!(
        got,
        [
            [int(1), int(10)],
            [int(2), int(20)],
            [int(3), int(30)],
            [int(11), int(100)],
            [int(12), int(200)],
            [int(23), int(300)]
        ]
    );
    // A type refused at a select item of the join; a count of columns that differs at
    // the target, for `*` over several sources too.
    let text = "INSERT INTO t SELECT a.id, b.id = 1 FROM a, b";
    match super::support::run(&mut tx, text).unwrap_err() {
        Error::Type { span, .. } => assert_eq!(span, super::support::at(text, "b.id = 1")),
        err => panic!("{err:?}"),
    }
    // The target's name for a count of columns that differs, with `*` over several
    // sources too.
    let target = Span::new(12, 13);
    for text in [
        "INSERT INTO t SELECT * FROM a, b",
        "INSERT INTO t SELECT a.*, s.* FROM a JOIN system.tables s ON FALSE",
    ] {
        match super::support::run(&mut tx, text).unwrap_err() {
            Error::Invalid { span, .. } => assert_eq!(span, target, "{text}"),
            err => panic!("{err:?}"),
        }
    }
    // A type: at the target's name for a column of `*` or `t.*`, at the item for an
    // expression, whatever the widths of the sources before it.
    run_text(
        &mut tx,
        "CREATE TABLE w (p INTEGER, q INTEGER, r INTEGER, s TEXT, u TEXT, v INTEGER)",
    );
    let text = "INSERT INTO w SELECT b.*, s.*, a.x = 1 FROM a, b, system.tables s";
    match super::support::run(&mut tx, text).unwrap_err() {
        Error::Type { span, .. } => assert_eq!(span, super::support::at(text, "a.x = 1")),
        err => panic!("{err:?}"),
    }
    let text = "INSERT INTO w SELECT s.*, b.*, a.x FROM a, b, system.tables s";
    match super::support::run(&mut tx, text).unwrap_err() {
        Error::Type { span, .. } => assert_eq!(span, target),
        err => panic!("{err:?}"),
    }
}

fn run_text(tx: &mut Tx<super::support::Sim>, text: &str) {
    super::support::run(tx, text).unwrap();
}

/// An `INSERT` from a compound (`docs/sql-union-plan.md`, section 7): its rows, a plain
/// `UNION`'s once; one that reads its target, as the statement found it; each result
/// column's type checked at the item that gave it its type; its width at the target's
/// name.
#[test]
fn an_insert_from_a_compound() {
    let (_c, _magoi, db) = setup_tables("sql_insert_union");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE t (a INTEGER, s TEXT)",
        "CREATE TABLE u (b INTEGER, x TEXT)",
        "INSERT INTO u VALUES (1, 'p'), (2, 'q'), (1, 'p')",
    ] {
        run(&mut tx, text).unwrap();
    }
    let text = "INSERT INTO t SELECT b, x FROM u UNION SELECT b + 10, x FROM u WHERE b = 2";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 3);
    let values = |rows: Vec<(u64, Vec<Value>)>| -> Vec<Vec<Value>> {
        rows.into_iter().map(|(_, r)| r).collect()
    };
    let row = |a: i64, s: &str| vec![Value::Integer(a), Value::text(s)];
    assert_eq!(
        values(rows(&tx, "t")),
        [row(1, "p"), row(2, "q"), row(12, "q")]
    );
    // Its own rows as the statement found them: `u`'s two, then `t`'s three, each once.
    let text = "INSERT INTO t SELECT * FROM u UNION SELECT a, s FROM t";
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 3);
    assert_eq!(rows(&tx, "t").len(), 6);
    let text = "INSERT INTO t (a) SELECT NULL FROM u UNION ALL SELECT x FROM u";
    match run(&mut tx, text).unwrap_err() {
        Error::Type { what, found, span } => assert_eq!(
            (what, found, span),
            (
                "a value for an INTEGER column",
                vec![Some(Type::Text)],
                at(text, "x")
            )
        ),
        err => panic!("{err:?}"),
    }
    let text = "INSERT INTO t SELECT b FROM u UNION SELECT a FROM t";
    let target = at(text, "INTO t");
    assert_invalid(
        run(&mut tx, text),
        "the query does not give a value for each column",
        Span::new(target.start + 5, target.start + 6),
    );
    // The compound's own refusals come first, before the target's.
    let text = "INSERT INTO t SELECT b FROM u UNION SELECT a, s FROM t";
    assert_invalid(
        run(&mut tx, text),
        crate::sql::plan::union::COUNTS,
        at(text, "t"),
    );
}
