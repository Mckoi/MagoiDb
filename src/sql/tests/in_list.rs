//! A list of constants searched (`docs/sql-in-list-plan.md`, section 4), what the unit tests
//! of `expr/list/tests.rs` and the script files cannot hold: that the search runs from
//! `SEARCHED_FROM` elements and only for constants; an operand of no type; a list sorted
//! once a statement, under a join and a correlated subquery too, and never where no value
//! reaches it; and a list the planner made or changed.

use super::support::{Sim, check_text, plan_with, query_with, run, setup_tables};
use crate::model::tables::{Db, Tx, Value};
use crate::sql::exec;
use crate::sql::expr::list::{LISTS_SORTED, VALUES_SEARCHED, searching_from};
use crate::sql::plan::{Choices, Reads, Rewrites};
use crate::sql::{self, Params};

/// `t` of 20 rows, `x` the id but NULL on row 20, `s` a letter; `u` of 10, `k` twice the id.
fn tables(name: &str) -> (Db<Sim>, impl Sized, impl Sized) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    let rows: Vec<String> = (1..=20)
        .map(|i| {
            let x = if i == 20 {
                "NULL".into()
            } else {
                i.to_string()
            };
            let s = char::from(b'a' + i as u8);
            format!("({i}, {x}, '{s}')")
        })
        .collect();
    for text in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, x INTEGER, s TEXT)".to_string(),
        format!("INSERT INTO t VALUES {}", rows.join(", ")),
        "CREATE TABLE u (id INTEGER PRIMARY KEY, k INTEGER)".to_string(),
        "INSERT INTO u SELECT id, id * 2 FROM t WHERE id <= 10".to_string(),
    ] {
        run(&mut tx, &text).unwrap_or_else(|err| panic!("{text}: {err:?}"));
    }
    tx.commit().unwrap();
    (db, c, engine)
}

/// What `text` gives by `choices`, its first column, sorted; the lists sorted while it ran
/// (not while it was planned); and the values searched for.
#[track_caller]
fn counted(tx: &mut Tx<Sim>, text: &str, choices: &Choices) -> (Vec<Value>, u64, u64) {
    let plan = plan_with(tx, text, choices);
    check_text(&plan);
    let was = (LISTS_SORTED.get(), VALUES_SEARCHED.get());
    let result = exec::run(tx, plan).unwrap_or_else(|err| panic!("{text}: {err:?}"));
    let mut first: Vec<Value> = result.rows().iter().map(|r| r[0].clone()).collect();
    first.sort_by_key(|v| format!("{v:?}"));
    (
        first,
        LISTS_SORTED.get() - was.0,
        VALUES_SEARCHED.get() - was.1,
    )
}

/// Asserts that `text` gives `ids` as chosen, as written with nothing rewritten, and with
/// every table scanned and held, its list searched and in turn; and that it sorted `sorted`
/// lists as chosen.
#[track_caller]
fn gives(tx: &mut Tx<Sim>, text: &str, ids: &[i64], sorted: u64) {
    let mut want: Vec<Value> = ids.iter().map(|&i| Value::Integer(i)).collect();
    want.sort_by_key(|v| format!("{v:?}"));
    let unwritten = Choices {
        rewrites: Rewrites::Off,
        ..Choices::default()
    };
    let held = Choices {
        reads: Reads::Held,
        ..Choices::default()
    };
    for choices in [Choices::default(), held, unwritten] {
        let (got, lists, _) = counted(tx, text, &choices);
        assert_eq!(got, want, "{text}: {choices:?}");
        // With nothing rewritten, as in the reference (`Held`) too, an `OR` is no list.
        if choices.reads == Reads::Chosen && choices.rewrites != Rewrites::Off {
            assert_eq!(lists, sorted, "{text}: {choices:?}");
        }
        let (got, lists, searches) = searching_from(usize::MAX, || counted(tx, text, &choices));
        assert_eq!((got, lists, searches), (want.clone(), 0, 0), "{text}");
    }
}

#[test]
fn searched_from_four_constants() {
    let (db, _c, _magoi) = tables("sql_in_list_from");
    let mut tx = db.begin().unwrap();
    let default = Choices::default();
    // 19 values that are not NULL reach the list.
    for (list, lists, searches) in [
        ("1, 2, 99", 0, 0),
        ("1, 2, 99, 98", 1, 19),
        ("1, 2, 99, NULL", 1, 19),
        ("1, 2, 99.0, 98", 1, 19),
        ("1, 2, 50 + 49, 98", 1, 19),
        ("1, 2, 99, 98, id + 100", 0, 0),
    ] {
        let text = format!("SELECT id FROM t WHERE x IN ({list})");
        let want = vec![Value::Integer(1), Value::Integer(2)];
        assert_eq!(counted(&mut tx, &text, &default), (want, lists, searches));
    }
    // One that fails is left in its place, and fails where it is reached.
    let text = "SELECT id FROM t WHERE x IN (1, 2, 3, 4, 1 / 0) AND id <= 4";
    assert_eq!(counted(&mut tx, text, &default).1, 0);
    // No value that is not NULL reaches it.
    let text = "SELECT id FROM t WHERE id = 20 AND x IN (1, 2, 3, 4)";
    assert_eq!(counted(&mut tx, text, &default), (vec![], 0, 0));
}

/// An operand of no type compares with anything, so its list may hold two types, which no
/// one order sorts: it is NULL whenever it is evaluated, and the list is never sorted.
#[test]
fn an_operand_of_no_type() {
    let (db, _c, _magoi) = tables("sql_in_list_untyped");
    let mut tx = db.begin().unwrap();
    for from in [1, 4, usize::MAX] {
        searching_from(from, || {
            for (list, not) in [("1, TRUE, 2, FALSE", ""), ("'a', 1, 2.5, TRUE", "NOT ")] {
                let text = format!(
                    "SELECT (SELECT NULL FROM t LIMIT 1) {not}IN ({list}) FROM t WHERE id = 1"
                );
                let got = counted(&mut tx, &text, &Choices::default());
                assert_eq!(got, (vec![Value::Null], 0, 0), "{text}");
            }
        });
    }
}

/// A list the planner made of an `OR`, one copied through an equality of a join, and one a
/// merged subquery's constant was put in.
#[test]
fn after_a_rewrite() {
    let (db, _c, _magoi) = tables("sql_in_list_rewrites");
    let mut tx = db.begin().unwrap();
    let text = "SELECT id FROM t WHERE x = 3 OR x = 19 OR 5 = x OR x IN (7, 3) OR x = 21";
    gives(&mut tx, text, &[3, 5, 7, 19], 1);
    // Written on the later table, the list is copied to the first: each sorted for itself.
    // (Written on the first it is not: what it keeps and the equality imply the copy.)
    let text = "SELECT t.id FROM t JOIN u ON t.x = u.k WHERE u.k IN (2, 3, 4, 5, 18)";
    let plan = check_text(&plan_with(&tx, text, &Choices::default()));
    for filter in ["t.x IN (2, 3, 4, 5, 18)", "u.k IN (2, 3, 4, 5, 18)"] {
        assert!(plan.contains(&format!("filter: {filter}")), "{plan}");
    }
    let (got, lists, _) = counted(&mut tx, text, &Choices::default());
    assert_eq!((got.len(), lists), (3, 2), "{got:?}");
    gives_rows(&mut tx, text, &[2, 4, 18]);
    let text = "SELECT w.id FROM (SELECT id, x, 5 AS c FROM t) w WHERE w.x IN (1, w.c, 9, 30)";
    gives(&mut tx, text, &[1, 5, 9], 1);
}

/// [`gives`], the lists sorted not counted.
#[track_caller]
fn gives_rows(tx: &mut Tx<Sim>, text: &str, ids: &[i64]) {
    let mut want: Vec<Value> = ids.iter().map(|&i| Value::Integer(i)).collect();
    want.sort_by_key(|v| format!("{v:?}"));
    for from in [1, 4, usize::MAX] {
        let (got, ..) = searching_from(from, || counted(tx, text, &Choices::default()));
        assert_eq!(got, want, "{text}");
    }
}

/// One prepared statement run with two sets of values: each run's plan has its own list.
#[test]
fn a_parameters_values() {
    let (db, _c, _magoi) = tables("sql_in_list_params");
    let mut tx = db.begin().unwrap();
    let prepared = sql::prepare("SELECT id FROM t WHERE x IN (?, ?, ?, ?)").unwrap();
    for values in [[4, 3, 2, 1], [9, 8, 7, 6], [4, 3, 2, 1]] {
        let params = Params::positional(values.map(Value::Integer));
        let before = LISTS_SORTED.get();
        let result = sql::execute(&mut tx, &prepared, &params).unwrap();
        let got: Vec<Value> = result.rows().iter().map(|r| r[0].clone()).collect();
        let mut want = values;
        want.sort();
        assert_eq!(got, want.map(Value::Integer));
        assert_eq!(LISTS_SORTED.get(), before + 1);
    }
    let nulls = Params::positional([Value::Integer(1), Value::Null, Value::Null, Value::Null]);
    let text = "SELECT x IN (?, ?, ?, ?) FROM t WHERE id IN (1, 2)";
    assert_eq!(
        query_with(&mut tx, text, &nulls),
        [[Value::Boolean(true)], [Value::Null]]
    );
}

/// A plan is evaluated where it stands: a list inside a correlated subquery run for every
/// row, in a join's `ON`, a `HAVING`, a select item and an assignment is sorted once.
#[test]
fn sorted_once_a_statement() {
    let (db, _c, _magoi) = tables("sql_in_list_once");
    let mut tx = db.begin().unwrap();
    // Correlated by `<`, so that no rewrite makes a join of it.
    let text = "SELECT id, (SELECT count(*) FROM u WHERE u.id < t.id AND u.k IN (2, 4, 6, 8)) \
                FROM t";
    let (got, lists, searches) = counted(&mut tx, text, &Choices::default());
    assert_eq!((got.len(), lists), (20, 1));
    assert!(searches > 50, "{searches}");
    let text = "SELECT id FROM t WHERE EXISTS \
                (SELECT 1 FROM u WHERE u.id < t.id AND u.k + t.x IN (5, 7, 9, 11))";
    let (_, lists, searches) = counted(&mut tx, text, &Choices::default());
    assert_eq!(lists, 1);
    assert!(searches > 50, "{searches}");
    let text = "SELECT t.id FROM t JOIN u ON t.x + u.k IN (5, 7, 9, 11)";
    let (_, lists, searches) = counted(&mut tx, text, &Choices::default());
    assert_eq!((lists, searches), (1, 190));
    let text = "SELECT x / 5 FROM t GROUP BY x / 5 HAVING max(x) IN (4, 9, 14, 15)";
    let (got, lists, _) = counted(&mut tx, text, &Choices::default());
    assert_eq!((got.len(), lists), (3, 1));
    let text = "SELECT s IN ('b', 'c', 'd', 'e') FROM t";
    let (got, lists, searches) = counted(&mut tx, text, &Choices::default());
    let yes = got.iter().filter(|v| **v == Value::Boolean(true)).count();
    assert_eq!((yes, lists, searches), (4, 1, 20));
    let before = LISTS_SORTED.get();
    run(&mut tx, "UPDATE t SET x = 0 WHERE x IN (1, 2, 3, 4)").unwrap();
    assert_eq!(LISTS_SORTED.get(), before + 1);
    let text = "SELECT count(*) FROM t WHERE x = 0";
    assert_eq!(
        counted(&mut tx, text, &Choices::default()).0,
        [Value::Integer(4)]
    );
}
