//! The limits on what a statement holds and on a result (`docs/sql-stop-plan.md`, section
//! 6): each holder of rows, under the least limit its rows fit in and one byte less.

use super::new_reads;
use super::support::{Sim, run, setup_tables};
use crate::engine::{StopFlag, StopReason};
use crate::model::tables::{Db, Tx, Value};
use crate::sql::exec::{self, memory::Most};
use crate::sql::expr::aggregate::State;
use crate::sql::plan::{Choices, InOrder};
use crate::sql::{self, Error, Limits, Params, ResultSet};

/// The rows of `n` and of `m`.
const ROWS: u64 = 60;

/// The bytes a value is counted as.
const V: u64 = size_of::<Value>() as u64;

/// The bytes an entry of an index read alone is.
const ENTRY: u64 = size_of::<exec::Entry>() as u64;

/// The bytes an aggregate's state is.
const STATE: u64 = size_of::<State<'static>>() as u64;

/// A transaction with two tables of its own, of `ROWS` rows `(id, k)`, `k` the ids in
/// another order, `m`'s past those of `n`.
fn made(db: &Db<Sim>) -> Tx<Sim> {
    let mut tx = db.begin().unwrap();
    for (name, from) in [("n", 0), ("m", 1_000)] {
        run(
            &mut tx,
            &format!("CREATE TABLE {name} (id INTEGER, k INTEGER)"),
        )
        .unwrap();
        let t = tx.table(name).unwrap().unwrap();
        let n = ROWS as i64;
        let rows: Vec<Vec<Value>> = (0..n)
            .map(|i| vec![Value::Integer(from + i), Value::Integer(from + i * 7 % n)])
            .collect();
        tx.insert_rows(&t, &rows).unwrap();
    }
    tx
}

fn run_within(tx: &mut Tx<Sim>, text: &str, limits: Limits) -> Result<ResultSet, Error> {
    let prepared = sql::prepare(text).unwrap();
    sql::execute_with(tx, &prepared, &Params::new(), &limits)
}

/// Asserts that `text` runs with `memory` bytes, and is stopped for its memory with one less,
/// the transaction going on.
#[track_caller]
fn assert_takes(tx: &mut Tx<Sim>, text: &str, memory: u64) {
    let within = |memory| Limits {
        memory,
        ..Limits::default()
    };
    let short = run_within(tx, text, within(memory - 1));
    let stopped = matches!(short, Err(Error::Stopped(StopReason::Memory)));
    assert!(stopped, "{text}, {} bytes: {short:?}", memory - 1);
    assert!(!tx.is_ended(), "{text}");
    if let Err(err) = run_within(tx, text, within(memory)) {
        panic!("{text}, {memory} bytes: {err:?}");
    }
}

#[test]
fn each_holder_of_rows_is_counted() {
    let (_c, _magoi, db) = setup_tables("sql_memory_holders");
    let mut tx = made(&db);
    // A row read is two values wide, and a group is its states and the row it shows.
    let group = STATE + 2 * V;
    for (text, wanted) in [
        // A result.
        ("SELECT id FROM n", ROWS * V),
        // A sort: each row with its key, until it hands them on.
        ("SELECT id FROM n ORDER BY k", ROWS * 3 * V),
        // Less the rows a `LIMIT` drops, each once the next is in.
        ("SELECT id FROM n ORDER BY k LIMIT 10", 11 * 3 * V),
        // A `LIMIT` alone, of one table and of a join, holds nothing: the result
        // (`docs/sql-from-rows-plan.md`, section 2).
        ("SELECT id FROM n LIMIT 1000", ROWS * V),
        ("SELECT n.id FROM n, m LIMIT 50", 50 * V),
        // Groups: each its key, its state and its row.
        ("SELECT k, count(*) FROM n GROUP BY k", ROWS * (V + group)),
        // What a `DISTINCT` aggregate keeps, and the value of a `min`.
        ("SELECT count(DISTINCT id) FROM n", group + ROWS * V),
        ("SELECT min(id) FROM n", group + V),
        // `SELECT DISTINCT`: its result rows, then the sort's.
        ("SELECT DISTINCT id FROM n", ROWS * V),
        // A `UNION`'s rows seen, beside its result; not those of arms given whole.
        (
            "SELECT id FROM n UNION SELECT id FROM m",
            2 * (2 * ROWS * V),
        ),
        ("SELECT id FROM n UNION ALL SELECT id FROM m", 2 * ROWS * V),
        // A subquery in `FROM` read first, its rows handed on: what is left of them beside the
        // result, and in a join beside the row in hand's group (`docs/sql-from-rows-plan.md`).
        (
            "SELECT s.id, s.k FROM (SELECT DISTINCT id, k FROM n) s",
            ROWS * 2 * V,
        ),
        (
            "SELECT count(*) FROM (SELECT DISTINCT id, k FROM n) s, m",
            (ROWS - 1) * 2 * V + STATE + 4 * V,
        ),
        // One read later in the loops: kept to the end, with the copy its step reads and the one
        // it holds not counted.
        (
            "SELECT count(*) FROM m LEFT JOIN (SELECT DISTINCT id, k FROM n) s ON s.id = m.id",
            2 * (ROWS * 2 * V),
        ),
        // An `IN`'s set, of values and of rows.
        ("SELECT id FROM n WHERE id IN (SELECT k FROM m)", ROWS * V),
        (
            "SELECT id FROM n WHERE (id, k) IN (SELECT id, k FROM m)",
            ROWS * 2 * V,
        ),
        // The rows a write gathers.
        ("INSERT INTO m VALUES (1, 2), (3, 4), (5, 6)", 3 * 2 * V),
        ("INSERT INTO m SELECT id, k FROM n", ROWS * 2 * V),
        ("INSERT INTO m (k) SELECT id FROM n", ROWS * 2 * V),
        ("UPDATE n SET k = k + 1", ROWS * V),
        ("DELETE FROM n WHERE id < 50 ORDER BY k LIMIT 5", 6 * 3 * V),
    ] {
        assert_takes(&mut tx, text, wanted);
    }
}

/// A sort for each outer row gives back what it held: one fits where all of them together
/// do not.
#[test]
fn what_a_run_of_a_subquery_held_is_given_back() {
    let (_c, _magoi, db) = setup_tables("sql_memory_runs");
    let mut tx = made(&db);
    let text = "SELECT id, (SELECT m.id FROM m WHERE m.id > n.id ORDER BY m.k LIMIT 1 OFFSET 20)                 FROM n";
    // The last run's sort, of 22 rows and their keys, beside the rows given before it.
    assert_takes(&mut tx, text, (ROWS - 1) * 2 * V + 22 * 3 * V);
}

/// A sort's rows are counted until each is taken (`docs/sql-from-rows-plan.md`, section 2): an
/// item that holds rows of its own, run for the first of them, holds them beside the rest, of
/// one table, of a join and of a compound. (A grouping's: the join over a `DISTINCT` of
/// [`each_holder_of_rows_is_counted`].)
#[test]
fn what_is_left_of_the_rows_handed_on_is_counted() {
    let (_c, _magoi, db) = setup_tables("sql_memory_handed");
    let mut tx = made(&db);
    // It holds 22 rows of two values and a key at a time.
    let item =
        |id: &str| format!("(SELECT m.id FROM m WHERE m.id > {id} ORDER BY m.k LIMIT 1 OFFSET 20)");
    let run = 22 * 3 * V;
    for (text, wanted) in [
        (
            format!("SELECT {} FROM n ORDER BY k", item("n.id")),
            (ROWS - 1) * 2 * V + run,
        ),
        (
            format!(
                "SELECT {} FROM n CROSS JOIN n o WHERE o.id = n.id ORDER BY n.k",
                item("n.id")
            ),
            (ROWS - 1) * 4 * V + run,
        ),
        // Under a query that holds nothing but its group, there from the second row on; and that
        // of a compound's sort.
        (
            format!(
                "SELECT count({}) FROM (SELECT id, k FROM n ORDER BY k LIMIT 1000) s",
                item("s.id")
            ),
            (ROWS - 2) * 2 * V + STATE + 2 * V + run,
        ),
        (
            format!(
                "SELECT count({}) FROM (SELECT id, k FROM n WHERE id < 20 UNION ALL \
                 SELECT id, k FROM n WHERE id >= 40 ORDER BY k LIMIT 1000) s",
                item("s.id")
            ),
            (2 * 20 - 2) * 2 * V + STATE + 2 * V + run,
        ),
    ] {
        assert_takes(&mut tx, &text, wanted);
    }
}

/// A `LIMIT` alone gives each row as it comes: a statement past its memory reads no more, and
/// not the rest of the window.
#[test]
fn a_limit_alone_past_its_memory_reads_no_more() {
    let (_c, _magoi, db) = setup_tables("sql_memory_limit");
    let mut tx = made(&db);
    for text in [
        "SELECT id FROM n LIMIT 50",
        "SELECT id FROM n LIMIT 50 OFFSET 0",
    ] {
        let limits = Limits {
            memory: 10 * V,
            ..Limits::default()
        };
        exec::note::take();
        let stopped = run_within(&mut tx, text, limits);
        assert!(matches!(stopped, Err(Error::Stopped(StopReason::Memory))));
        // The eleventh row passes the limit, and the next meets the flag.
        assert_eq!(exec::note::take(), (0, 12), "{text}");
    }
}

#[test]
fn a_result_has_a_limit_of_its_own() {
    let (_c, _magoi, db) = setup_tables("sql_memory_result");
    let mut tx = made(&db);
    let within = |result| Limits {
        result,
        ..Limits::default()
    };
    let too_long = |result: Result<ResultSet, Error>| {
        matches!(result, Err(Error::Stopped(StopReason::ResultTooLong)))
    };
    let text = "SELECT id FROM n ORDER BY k";
    assert!(too_long(run_within(&mut tx, text, within(ROWS * V - 1))));
    let result = run_within(&mut tx, text, within(ROWS * V)).unwrap();
    assert_eq!(result.len() as u64, ROWS);
    // A row with nothing after it to look at the flag.
    let text = format!("SELECT '{}' FROM n LIMIT 1", "a".repeat(100));
    assert!(too_long(run_within(&mut tx, &text, within(99))));
    // A query whose rows are stored has no result.
    let text = "INSERT INTO m SELECT id, k FROM n";
    let result = run_within(&mut tx, text, within(0)).unwrap();
    assert_eq!(result.rows_changed(), ROWS);
}

/// The looks at its flag `text` takes within `memory` bytes, until it ends or is stopped.
fn looks(tx: &mut Tx<Sim>, text: &str, memory: u64) -> u64 {
    let stop = StopFlag::after(u64::MAX);
    let limits = Limits {
        stop: stop.clone(),
        memory,
        ..Limits::default()
    };
    let result = run_within(tx, text, limits);
    assert_eq!(result.is_err(), stop.reason() == Some(StopReason::Memory));
    u64::MAX - stop.left()
}

/// A grouping makes every result row before it gives the first: they are counted as they are
/// made, so that one past the limit stops there, and not once they are all in memory.
#[test]
fn the_result_rows_of_a_grouping_are_counted_as_they_are_made() {
    let (_c, _magoi, db) = setup_tables("sql_memory_grouped");
    let mut tx = made(&db);
    let text = format!("SELECT '{}' FROM n GROUP BY id", "a".repeat(1_000));
    let whole = looks(&mut tx, &text, u64::MAX);
    let short = looks(&mut tx, &text, 20_000);
    assert!(whole - short > ROWS / 2, "{whole} {short}");
}

/// A write stops at the row that passes the limit, and does not gather the rest: here ten rows
/// more under twice the limit, each with a look of its own.
#[test]
fn a_write_stops_at_the_row_that_passes_the_limit() {
    let (_c, _magoi, db) = setup_tables("sql_memory_gathered");
    let mut tx = made(&db);
    run(&mut tx, "CREATE TABLE s (v TEXT)").unwrap();
    let long = "a".repeat(1_000);
    run(&mut tx, "INSERT INTO s SELECT 'a' FROM n").unwrap();
    let rows = vec![format!("('{long}')"); ROWS as usize].join(", ");
    for text in [
        format!("INSERT INTO s VALUES {rows}"),
        format!("UPDATE s SET v = '{long}' ORDER BY v LIMIT 100"),
    ] {
        let short = looks(&mut tx, &text, 10 * (1_000 + V));
        let longer = looks(&mut tx, &text, 20 * (1_000 + V));
        assert_eq!(longer - short, 10, "{}", &text[..6]);
    }
}

/// The reads of an index, taken wherever they can be: the rows it gives in its order, sorted in
/// runs where it holds the first keys, a join's, and a grouping's rows read in order and by
/// hops; and the entries of one read alone, gathered to be sorted by row id.
#[test]
fn what_an_index_gives_is_counted() {
    let (_c, _magoi, db) = setup_tables("sql_memory_index");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE i (id INTEGER, k INTEGER)").unwrap();
    let t = tx.table("i").unwrap().unwrap();
    let rows: Vec<Vec<Value>> = (0..600)
        .map(|i| vec![Value::Integer(i), Value::Integer(i / 3)])
        .collect();
    tx.insert_rows(&t, &rows).unwrap();
    run(&mut tx, "CREATE INDEX i_k ON i (k)").unwrap();
    let forced = Choices {
        in_order: Some(InOrder {
            margin: false,
            ..InOrder::ALL
        }),
        ..new_reads::forced()
    };
    // The looks at the flag, until `text` ends (`Ok`) or is stopped.
    let mut runs = |text: &str, memory: u64| {
        let stop = StopFlag::after(u64::MAX);
        let most = Most {
            memory,
            ..Most::ANY
        };
        let prepared = sql::prepare(text).unwrap();
        let ran = tx.stoppable(&stop, |tx| {
            let plan = sql::create_plan_with(tx, &prepared, &Params::new(), &forced)?;
            exec::run_within(tx, plan, most)
        });
        assert_eq!(ran.is_err(), stop.reason() == Some(StopReason::Memory));
        let looks = u64::MAX - stop.left();
        ran.map(|_| looks).map_err(|_| looks)
    };
    for (text, wanted) in [
        ("SELECT id FROM i ORDER BY k LIMIT 4", 4 * 2 * V),
        (
            "SELECT a.id FROM i a JOIN i b ON a.k = b.id ORDER BY a.k LIMIT 4",
            4 * 4 * V,
        ),
        // The first run's three rows given, and two of the next, with their keys, one wanted.
        (
            "SELECT id FROM i ORDER BY k, id LIMIT 4",
            (3 * 2 + 2 * 4) * V,
        ),
        // A group given, and the next in hand: its key, its state and its row.
        (
            "SELECT k, sum(id) FROM i GROUP BY k ORDER BY k LIMIT 2",
            3 * V + V + STATE + 2 * V,
        ),
        // By hops, whole and as far as a `LIMIT`.
        ("SELECT k, count(*) FROM i GROUP BY k", 200 * 3 * V),
        (
            "SELECT k, count(*) FROM i GROUP BY k ORDER BY k LIMIT 2",
            2 * 3 * V,
        ),
        // Alone, of one table and of a join's: each entry, and the row made of it.
        ("SELECT k FROM i WHERE k < 100", 300 * (ENTRY + V)),
        (
            "SELECT count(*) FROM i a LEFT JOIN i b ON b.k < 100 WHERE a.id < 1",
            300 * (ENTRY + 2 * V),
        ),
    ] {
        assert!(runs(text, wanted - 1).is_err(), "{text}");
        assert!(runs(text, wanted).is_ok(), "{text}");
    }
    // The join's is stopped at the entry's row that passes the limit, not once all are made.
    let text = "SELECT count(*) FROM i a LEFT JOIN i b ON b.k < 100 WHERE a.id < 1";
    let [short, longer] = [10, 20].map(|rows| runs(text, 300 * ENTRY + rows * 2 * V).unwrap_err());
    assert_eq!(longer - short, 10);
    // A read in order that gives up after its first row: that row, beside the sort of the rest.
    let text = "SELECT id FROM i ORDER BY k LIMIT 4";
    let was = exec::order::budget::set(true);
    let found = [14 * V - 1, 14 * V].map(|memory| runs(text, memory).is_ok());
    exec::order::budget::set(was);
    assert_eq!(found, [false, true]);
}
