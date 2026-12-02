//! An index that holds the order (`docs/sql-order-limit-plan.md`, sections 8, 9 and
//! 11, build steps 4 to 6): every row of section 8's table and section 11's cases, read
//! from the plan's `Debug` form; a statement with no `LIMIT` never asking for the
//! index's order; an index the handle cannot open passed over; and the budget, by a
//! count of the rows read by id and walked: exactly `w` with no filter left, the edge
//! one row either side, `w` past it going straight to the sort, a statement that gives
//! up returning the sort's rows; several ranges, NULLs, and backwards.
//!
//! Each statement is planned with the heuristics plan's section 6 off
//! (`docs/sql-heuristics-plan.md`), so that an index that holds the order is read in it as
//! the order-and-limit plan has it: with the section, the weighing of a counted table reads
//! a short table's ordered read past the budget sorted from the start
//! (`numbers::the_index_that_holds_the_order` and `ordered` hold that).

use super::support::{Sim, model_err, query, run, run_committed, setup_tables};
use crate::collections::AsciiCaseInsensitive;
use crate::model::tables::{self, Collations, Column, Db, Tx, Type, Value};
use crate::sql::exec::{self, WALK_FACTOR, note};
use crate::sql::plan::{Choices, Tuning};
use crate::sql::{self, Params, ResultSet};

/// The choices every statement here is planned by: section 6 of the heuristics plan off.
fn held() -> Choices {
    Choices {
        tuning: Some(Tuning {
            ordered: false,
            ..Tuning::ALL
        }),
        ..Choices::default()
    }
}

/// The `Debug` form of the plan of `text`.
fn plan(tx: &Tx<Sim>, text: &str) -> String {
    let prepared = sql::prepare(text).unwrap();
    format!(
        "{:?}",
        sql::create_plan_with(tx, &prepared, &Params::new(), &held()).unwrap()
    )
}

/// The ids the plan of `text` asks of its index, `scan` for a scan, and its index.
fn ids_of(tx: &Tx<Sim>, text: &str) -> String {
    let debug = plan(tx, text);
    if debug.contains("access: Scan") {
        return "scan".to_string();
    }
    let index = debug
        .split("index: \"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let ids = debug
        .split("ids: ")
        .nth(1)
        .unwrap()
        .split(' ')
        .next()
        .unwrap();
    format!("{index} {ids}")
}

fn run_with(tx: &mut Tx<Sim>, text: &str, factor: u64) -> ResultSet {
    let prepared = sql::prepare(text).unwrap();
    let plan = sql::create_plan_with(tx, &prepared, &Params::new(), &held()).unwrap();
    exec::run_with(tx, plan, factor).unwrap()
}

/// A table `t` of 24 rows, an index on `(a, b, c)` and one on `a`, `b` TEXT.
fn table_t(db: &Db<Sim>) {
    run_committed(
        db,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b TEXT, c INTEGER, d INTEGER, \
         n TEXT COLLATE nocase)",
    )
    .unwrap();
    run_committed(db, "CREATE INDEX t_abc ON t (a, b, c)").unwrap();
    run_committed(db, "CREATE INDEX t_n ON t (n)").unwrap();
    let mut tx = db.begin().unwrap();
    for i in 0..24 {
        let b = if i % 7 == 3 {
            "NULL".to_string()
        } else {
            format!("'{}'", (b'a' + (i * 5 % 11) as u8) as char)
        };
        let text = format!(
            "INSERT INTO t VALUES ({}, {}, {b}, {}, {}, '{}')",
            100 - i,
            i % 3,
            i * 7 % 5,
            i % 2,
            (b'a' + (i % 4) as u8) as char,
        );
        run(&mut tx, &text).unwrap();
    }
    tx.commit().unwrap();
}

/// Section 8's table, row by row, and the rows each gives against the scan's sort.
#[test]
fn section_8s_table() {
    let (_c, _magoi, db) = setup_tables("sql_held_table");
    table_t(&db);
    let mut tx = db.begin().unwrap();
    let cases = [
        ("a = 1", "b", "t_abc InIndexOrder"),
        ("a = 1", "b, c", "t_abc InIndexOrder"),
        ("a = 1", "a DESC, b", "t_abc InIndexOrder"),
        ("a = 1 AND b > 'e'", "b DESC", "t_abc InReverseOrder"),
        ("a > 0", "a, b", "t_abc InIndexOrder"),
        ("a IN (1, 2)", "a, b", "t_abc InIndexOrder"),
        (
            "a IN (1, 2)",
            "a DESC, b DESC, c DESC",
            "t_abc InReverseOrder",
        ),
        (
            "a = 1 AND b IN ('a', 'c', 'h', 'j')",
            "b, c",
            "t_abc InIndexOrder",
        ),
        ("a = 1 AND b = 'c'", "c DESC", "t_abc InReverseOrder"),
        ("a = 1", "b, b DESC, c", "t_abc InIndexOrder"),
        // `b` has one point after `a`'s two: every range holds it, so it is fixed.
        ("a IN (0, 1) AND b = 'c'", "a, c", "t_abc InIndexOrder"),
        (
            "a IN (0, 1) AND b = 'c'",
            "a DESC, b, c DESC",
            "t_abc InReverseOrder",
        ),
        ("a IN (0, 1) AND b = 'c'", "c", "t_abc Sorted"),
        ("a IN (1, 2)", "b", "t_abc Sorted"),
        ("a = 1", "c", "t_abc Sorted"),
        ("a = 1", "b, c DESC", "t_abc Sorted"),
        ("a = 1", "b COLLATE nocase", "t_abc Sorted"),
        ("a = 1", "CAST(b AS TEXT)", "t_abc Sorted"),
        ("a = 1", "b, d", "t_abc Sorted"),
        ("a = 1 AND b IN ('a', 'c', 'h', 'j')", "c", "t_abc Sorted"),
    ];
    for (selection, keys, want) in cases {
        // The keys' values as the result, so that rows that tie are alike.
        let columns = keys.replace(" DESC", "");
        let sorted = query(
            &mut tx,
            &format!("SELECT {columns} FROM t WHERE {selection} ORDER BY {keys}"),
        );
        for (tail, offset, count) in [("LIMIT 3", 0, 3), ("LIMIT 2 OFFSET 2", 2, 2)] {
            let text = format!("SELECT {columns} FROM t WHERE {selection} ORDER BY {keys} {tail}");
            assert_eq!(ids_of(&tx, &text), want, "{text}");
            let want: Vec<Vec<Value>> = sorted.iter().skip(offset).take(count).cloned().collect();
            assert!(
                offset > 0 || want.len() == count.min(sorted.len()),
                "{text}"
            );
            for factor in [0, WALK_FACTOR, u64::MAX] {
                assert_eq!(
                    run_with(&mut tx, &text, factor).rows(),
                    want,
                    "{text} with {factor}"
                );
            }
        }
    }
    // Every key on a fixed column: every row ties, and the statement is a LIMIT
    // alone, its keys dropped.
    let debug = plan(&tx, "SELECT id FROM t WHERE a = 1 ORDER BY a DESC LIMIT 2");
    assert!(
        debug.contains("ids: Sorted") && debug.contains("order: []"),
        "{debug}"
    );
    assert_eq!(
        query(
            &mut tx,
            "SELECT id FROM t WHERE a = 1 ORDER BY a DESC LIMIT 2"
        ),
        query(&mut tx, "SELECT id FROM t WHERE a + 0 = 1 LIMIT 2")
    );
}

/// The id of a result row whose first column is `id`.
fn sorted_id(row: &[Value]) -> i64 {
    match row[0] {
        Value::Integer(i) => i,
        _ => unreachable!(),
    }
}

/// Without a `LIMIT` the statement always sorts: the index's order is never asked
/// for, and the read under the sort is `Sorted`.
#[test]
fn no_limit_never_asks_for_the_order() {
    let (_c, _magoi, db) = setup_tables("sql_held_no_limit");
    table_t(&db);
    let tx = db.begin().unwrap();
    for text in [
        "SELECT id FROM t WHERE a = 1 ORDER BY b",
        "SELECT id FROM t WHERE a = 1 ORDER BY b DESC",
        "UPDATE t SET d = 0 WHERE a = 1 ORDER BY b LIMIT 1",
    ] {
        let want = if text.contains("LIMIT") {
            "t_abc InIndexOrder"
        } else {
            "t_abc Sorted"
        };
        assert_eq!(ids_of(&tx, text), want, "{text}");
    }
    assert_eq!(ids_of(&tx, "SELECT id FROM t ORDER BY a"), "scan");
    assert_eq!(
        ids_of(&tx, "DELETE FROM t WHERE a = 1 ORDER BY b DESC LIMIT 1"),
        "t_abc InReverseOrder"
    );
}

/// Section 11: with no `WHERE` an index the handle can open is picked for the order
/// alone, the fewest columns first, read whole; with a `WHERE` that picks no index, the
/// same with the whole `WHERE` as the filter; with one that picks another index, that
/// index is kept and the statement sorts.
#[test]
fn an_index_for_the_order_alone() {
    let (_c, _magoi, db) = setup_tables("sql_held_alone");
    table_t(&db);
    run_committed(&db, "CREATE INDEX t_a ON t (a)").unwrap();
    let mut tx = db.begin().unwrap();
    let cases = [
        ("", "a", "t_a InIndexOrder"),
        ("", "a DESC", "t_a InReverseOrder"),
        ("", "a, b", "t_abc InIndexOrder"),
        ("", "id DESC", "t_pkey InReverseOrder"),
        ("", "n", "t_n InIndexOrder"),
        ("WHERE d = 1", "a DESC, b DESC", "t_abc InReverseOrder"),
        ("WHERE d = 1", "b", "scan"),
        ("", "n COLLATE binary", "scan"),
        ("WHERE n = 'a'", "a", "t_n Sorted"),
    ];
    for (selection, keys, want) in cases {
        let text = format!("SELECT id FROM t {selection} ORDER BY {keys} LIMIT 3");
        assert_eq!(ids_of(&tx, &text), want, "{text}");
        // The keys' values as the result, so that rows that tie are alike.
        let columns = keys.replace(" DESC", "").replace(" COLLATE binary", "");
        let sorted = query(
            &mut tx,
            &format!("SELECT {columns} FROM t {selection} ORDER BY {keys}"),
        );
        let text = format!("SELECT {columns} FROM t {selection} ORDER BY {keys} LIMIT 3");
        for factor in [0, WALK_FACTOR, u64::MAX] {
            assert_eq!(
                run_with(&mut tx, &text, factor).rows(),
                &sorted[..3],
                "{text}"
            );
        }
    }
    let debug = plan(&tx, "SELECT id FROM t WHERE d = 1 ORDER BY a LIMIT 3");
    assert!(
        debug.contains("ranges: [Range { from: Unbounded, to: Unbounded }]")
            && debug.contains("filter: Some(Compare"),
        "{debug}"
    );
    // A handle without an index's collation passes it over.
    run_committed(&db, "CREATE INDEX t_dn ON t (d, n)").unwrap();
    let tx = db.begin().unwrap();
    assert_eq!(
        ids_of(&tx, "SELECT id FROM t ORDER BY d LIMIT 1"),
        "t_dn InIndexOrder"
    );
    let lacking = Db::with_collations(db.partition(), Collations::new().without("nocase"));
    let tx = lacking.unwrap().begin().unwrap();
    assert_eq!(ids_of(&tx, "SELECT id FROM t ORDER BY d LIMIT 1"), "scan");
}

/// The known limit, reached by a new road: a handle with a collation's name but not
/// the prefix function an index was built with picks the index for the order, and
/// fails where a sort would have run.
#[test]
fn the_known_limit_of_a_missing_prefix_function() {
    let (_c, _magoi, db) = setup_tables("sql_held_no_prefix");
    let mut tx = db.begin().unwrap();
    let table = tx
        .create_table(&tables::TableDef {
            name: "p",
            columns: &[Column::new("n", Type::Text).collate("nocase")],
            indexes: &[tables::Index::new("p_n", &["n"]).with_prefix()],
        })
        .unwrap();
    tx.insert(&table, &[Value::text("a")]).unwrap();
    tx.commit().unwrap();
    let no_prefix = Collations::new().with("nocase", AsciiCaseInsensitive);
    let handle = Db::with_collations(db.partition(), no_prefix).unwrap();
    let mut tx = handle.begin().unwrap();
    assert_eq!(
        ids_of(&tx, "SELECT n FROM p ORDER BY n LIMIT 1"),
        "p_n InIndexOrder"
    );
    let err = model_err(run(&mut tx, "SELECT n FROM p ORDER BY n LIMIT 1"));
    assert!(
        matches!(err, tables::Error::NoCollation(ref n) if n == "nocase"),
        "{err:?}"
    );
    assert_eq!(query(&mut tx, "SELECT n FROM p ORDER BY n").len(), 1);
}

/// A table `k` of `n` rows, `k` from 0 up in row id order and indexed, `f` 1 where
/// `marked` holds of `k`.
fn table_k(tx: &mut Tx<Sim>, n: i64, marked: impl Fn(i64) -> bool) {
    run(tx, "CREATE TABLE k (k INTEGER, f INTEGER)").unwrap();
    run(tx, "CREATE INDEX k_k ON k (k)").unwrap();
    let table = tx.table("k").unwrap().unwrap();
    for k in 0..n {
        let f = i64::from(marked(k));
        tx.insert(&table, &[Value::Integer(k), Value::Integer(f)])
            .unwrap();
    }
}

/// The rows a run read by id and walked.
fn counted(tx: &mut Tx<Sim>, text: &str, factor: u64) -> ((u64, u64), Vec<Vec<Value>>) {
    note::take();
    let rows = run_with(tx, text, factor).rows().to_vec();
    (note::take(), rows)
}

fn column(rows: &[Vec<Value>]) -> Vec<i64> {
    rows.iter().map(|r| sorted_id(r)).collect()
}

/// The budget: `w` rows read by id with no filter left; the edge one row either side
/// (100 rows, a factor of 10: at most 9 rows by id); `w` past the budget straight to
/// the sort; and a statement that gives up returning the sort's rows, none twice.
#[test]
fn the_budget() {
    let (_c, _magoi, db) = setup_tables("sql_held_budget");
    let mut tx = db.begin().unwrap();
    // `f` is 1 at 8, 9, 40 and 41. Named beside `k` where nothing else names it, so that the
    // reads of `k_k` read their rows, not its entries alone (`docs/sql-new-reads-plan.md`,
    // section 14).
    table_k(&mut tx, 100, |k| [8, 9, 40, 41].contains(&k));
    let (reads, rows) = counted(&mut tx, "SELECT k, f FROM k ORDER BY k LIMIT 9", 10);
    assert_eq!((reads, column(&rows)), ((9, 0), (0..9).collect()));
    let (reads, rows) = counted(
        &mut tx,
        "SELECT k, f FROM k ORDER BY k DESC LIMIT 3 OFFSET 2",
        10,
    );
    assert_eq!((reads, column(&rows)), ((5, 0), vec![97, 96, 95]));
    // `w` past the budget: the sort at once, the index read whole as a scan.
    let (reads, rows) = counted(&mut tx, "SELECT k, f FROM k ORDER BY k LIMIT 10", 10);
    assert_eq!((reads, column(&rows)), ((0, 100), (0..10).collect()));
    // The 9th row read is the first kept: within the budget.
    let (reads, rows) = counted(
        &mut tx,
        "SELECT k FROM k WHERE f = 1 ORDER BY k LIMIT 1",
        10,
    );
    assert_eq!((reads, column(&rows)), ((9, 0), vec![8]));
    // The 10th would be: the read gives up after 9 and starts again on the sort path.
    let (reads, rows) = counted(
        &mut tx,
        "SELECT k FROM k WHERE f = 1 ORDER BY k LIMIT 2",
        10,
    );
    assert_eq!((reads, column(&rows)), ((9, 100), vec![8, 9]));
    let text = "SELECT k FROM k WHERE f = 1 ORDER BY k DESC LIMIT 3";
    let (reads, rows) = counted(&mut tx, text, 10);
    assert_eq!((reads, column(&rows)), ((9, 100), vec![41, 40, 9]));
    // A factor of 0 never gives up; the largest always sorts.
    let (reads, rows) = counted(&mut tx, "SELECT k FROM k WHERE f = 1 ORDER BY k LIMIT 3", 0);
    assert_eq!((reads, column(&rows)), ((41, 0), vec![8, 9, 40]));
    let (reads, _) = counted(&mut tx, "SELECT k, f FROM k ORDER BY k LIMIT 1", u64::MAX);
    assert_eq!(reads, (0, 100));
    // Through ranges: the sort path reads the same ranges as `Sorted`, by id or walked.
    let text = "SELECT k FROM k WHERE k IN (5, 50, 60, 70) AND f = 0 ORDER BY k DESC LIMIT 2";
    assert_eq!(ids_of(&tx, text), "k_k InReverseOrder");
    let (reads, rows) = counted(&mut tx, text, 0);
    assert_eq!((reads, column(&rows)), ((2, 0), vec![70, 60]));
    let text = "SELECT k FROM k WHERE k IN (8, 9, 40, 41) AND f = 0 ORDER BY k LIMIT 1";
    // Three read by id, the budget's; then, carrying on (`docs/sql-ordered-reads-plan.md`,
    // section 10), the one id of the four gathered that the read had not read, by id;
    // before it, the four walked from the first to the last, rows 8 to 41.
    let (reads, rows) = counted(&mut tx, text, 30);
    assert_eq!((reads, column(&rows)), ((4, 0), Vec::<i64>::new()));
}

/// Several ranges and NULLs: an `IN` on the first column with a range or points after
/// it, NULL first ascending and last descending, both ways, against the scan's sort.
#[test]
fn several_ranges_nulls_and_backwards() {
    let (_c, _magoi, db) = setup_tables("sql_held_ranges");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE r (id INTEGER, a INTEGER, b INTEGER)").unwrap();
    run(&mut tx, "CREATE INDEX r_ab ON r (a, b)").unwrap();
    let table = tx.table("r").unwrap().unwrap();
    for id in 0..200 {
        let a = if id % 11 == 0 {
            Value::Null
        } else {
            Value::Integer(id % 4)
        };
        let b = if id % 7 == 0 {
            Value::Null
        } else {
            Value::Integer(id * 37 % 50)
        };
        tx.insert(&table, &[Value::Integer(id), a, b]).unwrap();
    }
    let cases = [
        "WHERE a IN (1, 3) ORDER BY a, b",
        "WHERE a IN (1, 3) ORDER BY a DESC, b DESC",
        "WHERE a IN (0, 2) AND b > 10 ORDER BY a DESC, b DESC",
        "WHERE a = 2 ORDER BY b DESC",
        "WHERE a = 2 ORDER BY b",
        "WHERE a IS NULL ORDER BY b DESC",
        "WHERE a IN (1, 2) AND b IN (3, 11, 37) ORDER BY a DESC, b DESC",
        "ORDER BY a, b",
        "ORDER BY a DESC, b DESC",
    ];
    for case in cases {
        for tail in ["LIMIT 5", "LIMIT 4 OFFSET 7", "LIMIT 1"] {
            let text = format!("SELECT a, b FROM r {case} {tail}");
            let debug = ids_of(&tx, &text);
            assert!(debug.contains("Order"), "{text}: {debug}");
            let sorted = query(&mut tx, &format!("SELECT a, b FROM r {case}"));
            let (offset, count) = if tail == "LIMIT 4 OFFSET 7" {
                (7, 4)
            } else if tail == "LIMIT 5" {
                (0, 5)
            } else {
                (0, 1)
            };
            let want: Vec<Vec<Value>> = sorted.into_iter().skip(offset).take(count).collect();
            for factor in [0, WALK_FACTOR, u64::MAX] {
                assert_eq!(
                    run_with(&mut tx, &text, factor).rows(),
                    want,
                    "{text} with {factor}"
                );
            }
        }
    }
}

/// A `LIKE`'s stem is a range as a `BETWEEN`'s is (`docs/sql-functions-plan.md`,
/// section 10): an index that holds the order is read in it, forwards and backwards,
/// the `LIKE` in the filter, and gives the sort's rows at three factors.
#[test]
fn a_like_read_in_the_indexs_order() {
    let (_c, _magoi, db) = setup_tables("sql_held_like");
    table_t(&db);
    let mut tx = db.begin().unwrap();
    let cases = [
        ("n LIKE 'B%'", "n", "t_n InIndexOrder"),
        ("n LIKE 'b%'", "n DESC", "t_n InReverseOrder"),
        ("n LIKE 'b%' OR n LIKE 'c%'", "n", "t_n InIndexOrder"),
        ("a = 1 AND b LIKE 'c%'", "b", "t_abc InIndexOrder"),
        (
            "a = 1 AND b LIKE 'c%'",
            "b DESC, c DESC",
            "t_abc InReverseOrder",
        ),
        ("a = 1 AND b LIKE '_'", "b, c", "t_abc InIndexOrder"),
        ("a = 1 AND b LIKE 'c%'", "c", "t_abc Sorted"),
    ];
    for (selection, keys, want) in cases {
        let columns = keys.replace(" DESC", "");
        let sorted = query(
            &mut tx,
            &format!("SELECT {columns} FROM t WHERE {selection} ORDER BY {keys}"),
        );
        // `n` holds each of four letters six times; `b` after `a = 1` each letter once.
        let fewest = if selection.contains("b LIKE 'c%'") {
            1
        } else {
            3
        };
        assert!(sorted.len() >= fewest, "{selection}: {sorted:?}");
        for (tail, offset, count) in [("LIMIT 3", 0, 3), ("LIMIT 2 OFFSET 1", 1, 2)] {
            let text = format!("SELECT {columns} FROM t WHERE {selection} ORDER BY {keys} {tail}");
            let ids = ids_of(&tx, &text);
            // An `OR` of two is no usable conjunct: the index for the order alone.
            assert_eq!(ids, want, "{text}");
            let want: Vec<Vec<Value>> = sorted.iter().skip(offset).take(count).cloned().collect();
            for factor in [0, WALK_FACTOR, u64::MAX] {
                assert_eq!(
                    run_with(&mut tx, &text, factor).rows(),
                    want,
                    "{text} at {factor}"
                );
            }
        }
    }
}
