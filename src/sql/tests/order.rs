//! `ORDER BY` (`docs/sql-order-limit-plan.md`, sections 3, 4 and 7, build step 1):
//! each type's order against `reference_cmp` in both directions, several keys, the
//! collation of a key, aliases, a position refused, constant keys dropped from the
//! plan, ties by row id by a scan and through an index, a system table, a dropped and
//! an added column, a large value as a key, and `create_plan` reading no row.

use std::cmp::Ordering;

use super::model::{self, COLUMNS};
use super::oracle::twins;
use super::support::{
    Sim, assert_name, assert_unsupported, at, query, query_with, run, run_committed, setup_tables,
};
use crate::model::tables::{Collations, Db, Tx, Value};
use crate::sql::exec::note;
use crate::sql::{self, NameError, Params};
use crate::test_support::{Rng, reference_cmp};

/// The `Debug` form of the plan of `text`.
fn plan(tx: &Tx<Sim>, text: &str, params: &Params) -> String {
    let prepared = sql::prepare(text).unwrap();
    format!("{:?}", sql::create_plan(tx, &prepared, params).unwrap())
}

/// The `order` of a plan's `Debug` form.
fn order(debug: &str) -> &str {
    let start = debug.find(", order: ").expect("an order") + ", order: ".len();
    let end = debug.find(", window: ").expect("a window");
    &debug[start..end]
}

/// The ids of `rows`, sorted by the columns of `keys` (a position among `COLUMNS` and
/// whether it is `DESC`), then by id, which is row id order here.
fn sorted_ids(rows: &[Vec<Value>], keys: &[(usize, bool)]) -> Vec<Vec<Value>> {
    let mut sorted: Vec<&Vec<Value>> = rows.iter().collect();
    sorted.sort_by(|a, b| {
        for &(c, desc) in keys {
            let o = reference_cmp(COLUMNS[c].2 == Some("nocase"), &a[c], &b[c]);
            let o = if desc { o.reverse() } else { o };
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    });
    sorted.into_iter().map(|r| vec![r[0].clone()]).collect()
}

/// Every column's order, ascending and descending, by one key and by two or three
/// random ones, against a sort the test writes with `reference_cmp`: by a scan of the
/// twin with no index, of the indexed one, and through its index on `id` (ties, and
/// rows equal in every key, in row id order: a stable sort of what a scan reads).
#[test]
fn each_type_in_both_directions_and_several_keys() {
    let (_c, _magoi, db) = setup_tables("sql_order_types");
    let mut rng = Rng::new(701);
    let rows = model::rows(&mut rng, 60);
    let mut tx = db.begin().unwrap();
    twins(&mut tx, &rows);
    let mut cases: Vec<Vec<(usize, bool)>> = Vec::new();
    for c in 0..COLUMNS.len() {
        cases.push(vec![(c, false)]);
        cases.push(vec![(c, true)]);
    }
    for _ in 0..40 {
        let n = 2 + rng.below(2) as usize;
        let keys = (0..n)
            .map(|_| (rng.below(COLUMNS.len() as u64) as usize, rng.one_in(2)))
            .collect();
        cases.push(keys);
    }
    for keys in cases {
        let written: Vec<String> = keys
            .iter()
            .map(|&(c, desc)| format!("{}{}", COLUMNS[c].0, if desc { " DESC" } else { "" }))
            .collect();
        let want = sorted_ids(&rows, &keys);
        for from in ["sc", "ix", "ix WHERE id >= 0"] {
            let text = format!("SELECT id FROM {from} ORDER BY {}", written.join(", "));
            assert_eq!(query(&mut tx, &text), want, "{text}");
        }
    }
}

/// A TEXT key's collation: a written one, else the column's, else `binary`; one the
/// handle lacks is `NoCollation`, at the key.
#[test]
fn the_collation_of_a_key() {
    let (_c, _magoi, db) = setup_tables("sql_order_collation");
    run_committed(&db, "CREATE TABLE t (id INTEGER, n TEXT COLLATE nocase)").unwrap();
    run_committed(
        &db,
        "INSERT INTO t VALUES (1, 'b'), (2, 'A'), (3, 'a'), (4, 'B')",
    )
    .unwrap();
    let mut tx = db.begin().unwrap();
    let ids = |rows: Vec<Vec<Value>>| -> Vec<i64> {
        rows.iter()
            .map(|r| match r[0] {
                Value::Integer(i) => i,
                _ => unreachable!(),
            })
            .collect()
    };
    let cases = [
        ("SELECT id FROM t ORDER BY n", [2, 3, 1, 4]),
        ("SELECT id FROM t ORDER BY n COLLATE binary", [2, 4, 3, 1]),
        ("SELECT id FROM t ORDER BY CAST(n AS TEXT)", [2, 4, 3, 1]),
        (
            "SELECT id, n COLLATE binary AS k FROM t ORDER BY k DESC",
            [1, 3, 4, 2],
        ),
        ("SELECT id FROM t ORDER BY n DESC", [1, 4, 2, 3]),
    ];
    for (text, want) in cases {
        assert_eq!(ids(query(&mut tx, text)), want, "{text}");
    }
    let debug = plan(
        &tx,
        "SELECT id FROM t ORDER BY n, CAST(n AS TEXT)",
        &Params::new(),
    );
    assert!(
        order(&debug).contains(r#"collation: Some("nocase")"#),
        "{debug}"
    );
    assert!(
        order(&debug).contains(r#"collation: Some("binary")"#),
        "{debug}"
    );
    drop(tx);
    let lacking = Db::with_collations(db.partition(), Collations::new().without("nocase"));
    let mut tx = lacking.unwrap().begin().unwrap();
    let text = "SELECT id FROM t ORDER BY n";
    assert_name(
        run(&mut tx, text),
        NameError::NoCollation,
        "nocase",
        at(text, "n"),
    );
    // A key that is not TEXT, or TEXT by another collation, needs nothing of it.
    assert_eq!(query(&mut tx, "SELECT id FROM t ORDER BY id DESC").len(), 4);
    assert_eq!(
        ids(query(&mut tx, "SELECT id FROM t ORDER BY n COLLATE binary")),
        [2, 4, 3, 1]
    );
}

/// A bare name finds an alias before a column, as the whole key only; two aliases it
/// finds are `Ambiguous`; the key takes the item's `COLLATE` (`binary` would give 2, 3,
/// 1); and an aliased parameter
/// is bound once, by its item, so that it is used once and numbered there.
#[test]
fn aliases() {
    let (_c, _magoi, db) = setup_tables("sql_order_alias");
    run_committed(&db, "CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
    run_committed(&db, "INSERT INTO t VALUES (1, 'b'), (2, 'C'), (3, 'a')").unwrap();
    let mut tx = db.begin().unwrap();
    let col =
        |rows: Vec<Vec<Value>>| -> Vec<Value> { rows.into_iter().map(|r| r[0].clone()).collect() };
    let i = Value::Integer;
    assert_eq!(
        col(query(&mut tx, "SELECT a, -a AS a FROM t ORDER BY a")),
        [i(3), i(2), i(1)]
    );
    assert_eq!(
        col(query(&mut tx, "SELECT a, -a AS a FROM t ORDER BY a + 0")),
        [i(1), i(2), i(3)]
    );
    assert_eq!(
        col(query(
            &mut tx,
            "SELECT a, b COLLATE nocase AS k FROM t ORDER BY k, a"
        )),
        [i(3), i(1), i(2)]
    );
    let text = "SELECT a AS k, b AS k FROM t ORDER BY k";
    assert_name(run(&mut tx, text), NameError::Ambiguous, "k", at(text, "k"));
    // The alias's bound value is the key: the plan holds the item's expression.
    let debug = plan(&tx, "SELECT -a AS a FROM t ORDER BY a DESC", &Params::new());
    assert!(order(&debug).starts_with("[Key { value: Negate"), "{debug}");
    // A parameter in an aliased item is bound once: `?2` follows it in the WHERE.
    let params = Params::positional([Value::Integer(7), Value::Integer(1)]);
    let rows = query_with(
        &mut tx,
        "SELECT a + ? AS p FROM t WHERE a > ? ORDER BY p DESC",
        &params,
    );
    assert_eq!(col(rows), [i(10), i(9)]);
}

/// A bare integer is refused at the literal, in parentheses too; another constant
/// key is dropped from the plan once checked, and a plan whose keys are all dropped
/// has none and reads as a statement with no tail.
#[test]
fn positions_and_constant_keys() {
    let (_c, _magoi, db) = setup_tables("sql_order_constants");
    run_committed(&db, "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER)").unwrap();
    let mut tx = db.begin().unwrap();
    for (text, part) in [
        ("SELECT a FROM t ORDER BY 1", "1"),
        ("SELECT a FROM t ORDER BY a, (2) DESC", "(2)"),
        ("DELETE FROM t ORDER BY 3 LIMIT 1", "3"),
    ] {
        let what = "a column's position in ORDER BY";
        assert_unsupported(run(&mut tx, text), what, Some(at(text, part)));
    }
    let params = Params::positional([Value::Integer(4)]);
    for text in [
        "SELECT a FROM t ORDER BY 'x'",
        "SELECT a FROM t ORDER BY 1 + 1, NULL",
        "SELECT a FROM t ORDER BY ?",
        "SELECT a FROM t ORDER BY -1",
        // The smallest INTEGER, which the parser makes one literal, is a negation too.
        "SELECT a FROM t ORDER BY -9223372036854775808",
    ] {
        let p = if text.contains('?') {
            &params
        } else {
            &Params::new()
        };
        let debug = plan(&tx, text, p);
        assert_eq!(order(&debug), "[]", "{debug}");
        assert!(
            debug.ends_with("window: None, group: None, distinct: None, estimate: NONE }"),
            "{debug}"
        );
    }
    // One whose fold fails stays, to fail at a row.
    let debug = plan(&tx, "SELECT a FROM t ORDER BY 1 / 0, a", &Params::new());
    assert!(
        order(&debug).starts_with("[Key { value: Arithmetic"),
        "{debug}"
    );
    assert!(order(&debug).contains("Key { value: Column(1)"), "{debug}");
}

/// Rows that tie come in row id order by a scan and through an index alike, since
/// the read under a sort is `Sorted`: here the index's order is not row id order.
#[test]
fn ties_by_row_id_by_a_scan_and_through_an_index() {
    let (_c, _magoi, db) = setup_tables("sql_order_ties");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER)",
    )
    .unwrap();
    run(
        &mut tx,
        "INSERT INTO t VALUES (5, 1), (2, 0), (4, 1), (1, 0), (3, 1)",
    )
    .unwrap();
    let want = [[2], [1], [5], [4], [3]].map(|[i]| vec![Value::Integer(i)]);
    assert_eq!(query(&mut tx, "SELECT id FROM t ORDER BY k"), want);
    let text = "SELECT id FROM t WHERE id > 0 ORDER BY k";
    let debug = plan(&tx, text, &Params::new());
    assert!(debug.contains("ids: Sorted"), "{debug}");
    assert_eq!(query(&mut tx, text), want);
}

/// A system table, a dropped and an added column, and a large value as a key.
#[test]
fn a_system_table_changed_columns_and_large_values() {
    let (_c, _magoi, db) = setup_tables("sql_order_columns");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE b (x INTEGER)").unwrap();
    run(&mut tx, "CREATE TABLE a (x INTEGER)").unwrap();
    let names = query(
        &mut tx,
        "SELECT name FROM system.tables WHERE schema = '' ORDER BY name",
    );
    assert_eq!(names, [[Value::text("a")], [Value::text("b")]]);
    // A column dropped and one added: the keys are bound against the live columns.
    run(&mut tx, "CREATE TABLE t (a INTEGER, b TEXT, c INTEGER)").unwrap();
    run(
        &mut tx,
        "INSERT INTO t VALUES (1, 'x', 3), (2, 'y', 1), (3, 'z', 2)",
    )
    .unwrap();
    let table = tx.table("t").unwrap().unwrap();
    let table = tx.drop_column(&table, "b").unwrap();
    let added = crate::model::tables::Column::new("d", crate::model::tables::Type::Integer);
    tx.add_column(&table, &added, &Value::Integer(9)).unwrap();
    run(&mut tx, "INSERT INTO t VALUES (4, 0, 1)").unwrap();
    let rows = query(&mut tx, "SELECT a FROM t ORDER BY d, c DESC");
    let a: Vec<Value> = rows.into_iter().map(|r| r[0].clone()).collect();
    assert_eq!(a, [4, 1, 3, 2].map(Value::Integer));
    let text = "SELECT a FROM t ORDER BY b";
    assert_name(run(&mut tx, text), NameError::NoColumn, "b", at(text, "b"));
    // Large values, read whole and compared whole: they differ in their last byte.
    run(&mut tx, "CREATE TABLE l (id INTEGER, v TEXT)").unwrap();
    let l = tx.table("l").unwrap().unwrap();
    let long = |last: char| format!("{}{last}", "v".repeat(3000));
    for (id, last) in [(1, 'c'), (2, 'a'), (3, 'b')] {
        tx.insert(&l, &[Value::Integer(id), Value::text(long(last))])
            .unwrap();
    }
    let rows = query(&mut tx, "SELECT id, v FROM l ORDER BY v DESC");
    let ids: Vec<Value> = rows.iter().map(|r| r[0].clone()).collect();
    assert_eq!(ids, [1, 3, 2].map(Value::Integer));
    assert_eq!(rows[0][1], Value::text(long('c')));
}

/// `create_plan` binds the keys and settles the window, and reads no row.
#[test]
fn create_plan_reads_no_row() {
    let (_c, _magoi, db) = setup_tables("sql_order_plan");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER)",
    )
    .unwrap();
    run(&mut tx, "INSERT INTO t VALUES (1, 2), (2, 1)").unwrap();
    note::take();
    for text in [
        "SELECT a FROM t ORDER BY a DESC LIMIT 1 OFFSET 1",
        "SELECT a FROM t WHERE id > 0 ORDER BY id LIMIT 1",
        "UPDATE t SET a = 0 ORDER BY a LIMIT 1",
        "DELETE FROM t WHERE id = 1 LIMIT 0",
    ] {
        plan(&tx, text, &Params::new());
    }
    assert_eq!(note::take(), (0, 0));
    let rows = query(&mut tx, "SELECT a FROM t ORDER BY a DESC LIMIT 1 OFFSET 1");
    assert_eq!(rows, [[Value::Integer(1)]]);
}

/// A select item's alias inside a sort key's expression (`docs/sql-aggregates-plan.md`,
/// section 10, assumption 22): found after a column, in a plain query and in an
/// aggregate query; as the whole key, before the column; several that match are
/// `Ambiguous`; the key is the item's bound value copied, which `held` does not take
/// for a column.
#[test]
fn an_alias_inside_a_sort_key() {
    let (_c, _magoi, db) = setup_tables("sql_order_alias_inside");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER)",
        "CREATE INDEX t_a ON t (a)",
        "INSERT INTO t VALUES (1, 3, 10), (2, 1, 30), (3, 2, 20)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let ids = |tx: &mut Tx<Sim>, text: &str| -> Vec<Value> {
        query(tx, text).into_iter().map(|r| r[0].clone()).collect()
    };
    let int = Value::Integer;
    // Inside an expression: the alias, where no column has the name.
    assert_eq!(
        ids(&mut tx, "SELECT id, a + b AS s FROM t ORDER BY s * -1"),
        [int(2), int(3), int(1)]
    );
    // A column before an alias of its name inside one; the alias first as the whole key.
    assert_eq!(
        ids(&mut tx, "SELECT id, b AS a FROM t ORDER BY a + 0"),
        [int(2), int(3), int(1)]
    );
    assert_eq!(
        ids(&mut tx, "SELECT id, b AS a FROM t ORDER BY a"),
        [int(1), int(3), int(2)]
    );
    // In an aggregate query.
    assert_eq!(
        ids(
            &mut tx,
            "SELECT a, count(*) AS n FROM t GROUP BY a ORDER BY -n, a DESC"
        ),
        [int(3), int(2), int(1)]
    );
    // Several that match: no exact spelling, two without regard to case.
    let text = "SELECT a AS ab, b AS AB FROM t ORDER BY Ab + 1";
    assert_name(
        run(&mut tx, text),
        NameError::Ambiguous,
        "Ab",
        at(text, "Ab"),
    );
    // The key's `Debug` form: the item's bound value, copied.
    let debug = plan(
        &tx,
        "SELECT a + b AS s FROM t ORDER BY s * 2",
        &Params::new(),
    );
    assert_eq!(
        order(&debug),
        "[Key { value: Arithmetic { op: Multiply, left: Arithmetic { op: Add, left: \
         Column(1), right: Column(2), span: Span { start: 7, end: 12 } }, right: \
         Const(Integer(2)), span: Span { start: 34, end: 39 } }, collation: None, \
         descending: false }]"
    );
    // An alias of a bare column as the whole key is that column, which an index holds;
    // inside an expression it is not.
    let debug = plan(
        &tx,
        "SELECT a AS x FROM t ORDER BY x LIMIT 1",
        &Params::new(),
    );
    assert!(debug.contains("ids: InIndexOrder"), "{debug}");
    let debug = plan(
        &tx,
        "SELECT a AS x FROM t ORDER BY x + 0 LIMIT 1",
        &Params::new(),
    );
    assert!(debug.contains("access: Scan"), "{debug}");
    // A write has no alias to find.
    let text = "DELETE FROM t ORDER BY x + 0 LIMIT 1";
    assert_name(run(&mut tx, text), NameError::NoColumn, "x", at(text, "x"));
}
