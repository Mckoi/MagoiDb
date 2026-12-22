//! Stopping a statement (`docs/sql-stop-plan.md`, sections 2 to 5): stopped at any look at
//! its flag, it changed nothing, or its transaction is over; and each place the layer looks
//! at the flag, with a test of its own that fails if it does not.

use std::time::Duration;

use super::subqueries::assert_evaluation;
use super::support::{Sim, at, query, run, run_committed, setup_tables};
use crate::engine::{Engine, LocalConfig, StopFlag, StopReason, TreeCaps};
use crate::model::tables::{self, Db, Tx, Value};
use crate::sql::exec::join::LOOK_ROWS;
use crate::sql::{self, Error, Limits, Params, ResultSet};

/// Runs `text` in `tx`, which `stop` stops.
fn run_under(tx: &mut Tx<Sim>, text: &str, stop: &StopFlag) -> Result<ResultSet, Error> {
    let prepared = sql::prepare(text)?;
    let limits = Limits {
        stop: stop.clone(),
        ..Limits::default()
    };
    sql::execute_with(tx, &prepared, &Params::new(), &limits)
}

/// How many looks at its flag `text` takes in `tx`.
fn looks(tx: &mut Tx<Sim>, text: &str) -> u64 {
    let stop = StopFlag::after(u64::MAX);
    run_under(tx, text, &stop).unwrap_or_else(|e| panic!("{text}: {e:?}"));
    u64::MAX - stop.left()
}

fn is_stopped<T: std::fmt::Debug>(result: &Result<T, Error>, why: StopReason) -> bool {
    matches!(result, Err(Error::Stopped(reason)) if *reason == why)
}

fn made(db: &Db<Sim>) {
    for text in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, data TEXT)",
        "CREATE INDEX t_name ON t (name)",
        "CREATE TABLE u (id INTEGER, name TEXT)",
        "INSERT INTO t VALUES (1, 'a', 'x'), (2, 'b', NULL), (3, 'a', 'y'), (4, 'c', 'z'), \
         (5, 'b', 'x'), (6, 'a', NULL)",
        "INSERT INTO u VALUES (2, 'a'), (3, 'c'), (9, 'd')",
    ] {
        run_committed(db, text).unwrap();
    }
}

/// Everything the transaction's tables hold: the system tables, and each table's rows with
/// their ids.
fn all(tx: &mut Tx<Sim>) -> Vec<String> {
    let mut out: Vec<String> = [
        "tables",
        "columns",
        "indexes",
        "index_columns",
        "statistics",
    ]
    .iter()
    .map(|name| format!("{:?}", query(tx, &format!("SELECT * FROM system.{name}"))))
    .collect();
    for name in tx.tables().unwrap() {
        let t = tx.table(&name).unwrap().unwrap();
        let rows: Vec<_> = tx.rows(&t, 0).unwrap().map(Result::unwrap).collect();
        out.push(format!("{name} {rows:?}"));
    }
    out
}

/// The rows of the transaction's tables, in the order of their ids, which are not told: two
/// runs of one insert take different ones.
fn values(tx: &mut Tx<Sim>) -> Vec<Vec<Vec<Value>>> {
    (tx.tables().unwrap().iter())
        .map(|name| {
            let t = tx.table(name).unwrap().unwrap();
            let rows = tx.rows(&t, 0).unwrap();
            rows.map(|row| row.unwrap().1).collect()
        })
        .collect()
}

const QUERIES: &[&str] = &[
    "SELECT a.id, b.id FROM t a JOIN t b ON a.name = b.name WHERE a.id < 5 ORDER BY b.id, a.id",
    "SELECT name, count(DISTINCT data) FROM t GROUP BY name HAVING count(*) > 1 ORDER BY name",
    "SELECT id FROM t WHERE id IN (SELECT id FROM u) OR EXISTS (SELECT 1 FROM u WHERE \
     u.name = t.name AND u.id < t.id)",
];

const WRITES: &[&str] = &[
    "INSERT INTO t VALUES (20, 'q', 'r'), (21, 'a', NULL)",
    "INSERT INTO t (id, name) SELECT id + 30, name FROM u ORDER BY id",
    "UPDATE t SET id = id + 10, name = 'm' WHERE name <> 'b'",
    "UPDATE t SET data = (SELECT max(name) FROM u) WHERE id > 2",
    "DELETE FROM t WHERE id IN (SELECT id FROM u)",
    "CREATE TABLE new (id INTEGER PRIMARY KEY, name TEXT UNIQUE)",
    "DROP TABLE t",
    "CREATE INDEX two ON t (data, id)",
    "DROP INDEX t_name",
    "ALTER TABLE t ADD more INTEGER DEFAULT 7",
    "ALTER TABLE t DROP data",
    "ANALYZE t",
    "ANALYZE",
];

/// Section 5's rule, at each look of each statement, over rows committed, and over rows of
/// the transaction's own, which are read from no block.
#[test]
fn a_statement_stopped_at_any_look_changed_nothing_or_its_transaction_is_over() {
    let (_c, _magoi, db) = setup_tables("sql_stop_every");
    made(&db);
    for own in [false, true] {
        let begin = || {
            let mut tx = db.begin().unwrap();
            if own {
                run(&mut tx, "CREATE TABLE w (id INTEGER, name TEXT)").unwrap();
                run(&mut tx, "INSERT INTO w SELECT id, name FROM t").unwrap();
            }
            tx
        };
        let before = all(&mut begin());
        // Over rows of its own, the statements that read a table read that one.
        let texts: Vec<String> = match own {
            false => (QUERIES.iter().chain(WRITES))
                .map(|s| s.to_string())
                .collect(),
            true => [
                "SELECT * FROM w",
                "CREATE INDEX w_name ON w (name)",
                "ANALYZE w",
                "UPDATE w SET id = id + 1",
            ]
            .map(str::to_string)
            .to_vec(),
        };
        for text in &texts {
            let is_query = text.starts_with("SELECT");
            let mut tx = begin();
            let wanted = run(&mut tx, text).unwrap();
            let after = values(&mut tx);
            let (mut went_on, mut ended) = (0, 0);
            for n in 1.. {
                let mut tx = begin();
                let result = run_under(&mut tx, text, &StopFlag::after(n));
                assert!(tx.stop_flag().is_none());
                if let Ok(result) = result {
                    assert_eq!(result.rows(), wanted.rows(), "{text} {n}");
                    assert!(!tx.is_ended(), "{text} {n}");
                    break;
                }
                assert!(
                    is_stopped(&result, StopReason::Cancelled),
                    "{text} {n}: {result:?}"
                );
                if tx.is_ended() {
                    ended += 1;
                    let refused = run(&mut tx, "SELECT * FROM u");
                    assert!(is_interrupted(refused.map(drop)), "{text} {n}");
                    assert!(is_interrupted(tx.commit().map(drop).map_err(Error::Db)));
                    continue;
                }
                went_on += 1;
                assert_eq!(all(&mut tx), before, "{text} {n}");
                if n % 2 == 0 && !own {
                    // Nothing to send.
                    let base = tx.base();
                    assert_eq!(tx.commit().unwrap(), base);
                    continue;
                }
                let again = run(&mut tx, text).unwrap();
                assert_eq!(again.rows(), wanted.rows(), "{text} {n}");
                assert_eq!(again.rows_changed(), wanted.rows_changed(), "{text} {n}");
                assert_eq!(values(&mut tx), after, "{text} {n}");
            }
            println!("{text}: {went_on} went on, {ended} ended");
            assert!(
                went_on > 3 && (ended > 0) != is_query,
                "{text}: {went_on}, {ended}"
            );
        }
    }
}

/// A subquery in `FROM` whose rows are handed on (`docs/sql-from-rows-plan.md`): stopped at any
/// look, in each form handed on, by one source and by the loops, a batch's rows gathered among
/// them, the transaction goes on, and the statement run again gives its rows.
#[test]
fn a_subquery_handing_its_rows_on_stopped_at_any_look() {
    let (_c, _magoi, db) = setup_tables("sql_stop_from_rows");
    let mut tx = numbered(&db, 40);
    run(
        &mut tx,
        "CREATE TABLE p (id INTEGER PRIMARY KEY, name TEXT)",
    )
    .unwrap();
    run(&mut tx, "INSERT INTO p SELECT id, 'a' FROM n").unwrap();
    let choices = super::new_reads::batched(true);
    let within = |tx: &mut Tx<Sim>, text: &str, stop: &StopFlag| {
        let prepared = sql::prepare(text).unwrap();
        tx.stoppable(stop, |tx| {
            let plan = sql::create_plan_with(tx, &prepared, &Params::new(), &choices)?;
            sql::exec::run(tx, plan)
        })
    };
    for form in [
        "SELECT id, k FROM n LIMIT 30",
        "SELECT id, k FROM n UNION ALL SELECT id, k FROM n",
        "SELECT id, k FROM n UNION SELECT id, k FROM n",
        "SELECT DISTINCT id, k FROM n",
        "SELECT id, count(*) AS k FROM n GROUP BY id",
        "SELECT id, k FROM n ORDER BY k LIMIT 30",
    ] {
        for text in [
            format!("SELECT s.k FROM ({form}) s WHERE s.id >= 0"),
            format!("SELECT s.k, p.name FROM ({form}) s LEFT JOIN p ON p.id = s.id"),
        ] {
            let wanted = within(&mut tx, &text, &StopFlag::new()).unwrap();
            let mut stopped = 0;
            for n in 1.. {
                let stop = StopFlag::after(n);
                let result = within(&mut tx, &text, &stop);
                assert!(!tx.is_ended(), "{text} {n}");
                if let Ok(result) = result {
                    assert_eq!(result.rows(), wanted.rows(), "{text} {n}");
                    break;
                }
                assert_eq!(stop.reason(), Some(StopReason::Cancelled), "{text} {n}");
                stopped += 1;
            }
            // Once at least for each row of it, and for each it gives.
            assert!(stopped > 60, "{text}: {stopped}");
            let again = within(&mut tx, &text, &StopFlag::new()).unwrap();
            assert_eq!(again.rows(), wanted.rows(), "{text}");
        }
    }
}

fn is_interrupted(result: Result<(), Error>) -> bool {
    match result {
        Err(Error::Db(err)) => {
            matches!(tables::Error::of(&err), Some(tables::Error::Interrupted))
        }
        _ => false,
    }
}

/// A transaction with a table `n` of its own, of `rows` rows `(id, k)`, `k` in no order.
fn numbered(db: &Db<Sim>, rows: u64) -> Tx<Sim> {
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE n (id INTEGER, k INTEGER)").unwrap();
    let t = tx.table("n").unwrap().unwrap();
    let rows: Vec<Vec<Value>> = (0..rows as i64)
        .map(|i| vec![Value::Integer(i), Value::Integer(i * 7 % 1009)])
        .collect();
    tx.insert_rows(&t, &rows).unwrap();
    tx
}

#[test]
fn the_rows_a_join_of_held_tables_tries_look_at_the_flag() {
    let (_c, _magoi, db) = setup_tables("sql_stop_join");
    let mut tx = numbered(&db, 50);
    // 125,000 joined rows of three tables held, and no filter: a look every 64.
    let text = "SELECT count(*) FROM n a, n b, n c";
    let every = 125_000 / u64::from(LOOK_ROWS);
    let found = looks(&mut tx, text);
    assert!(found > every && found < every + 500, "{found}");
    let result = run_under(&mut tx, text, &StopFlag::after(every));
    assert!(is_stopped(&result, StopReason::Cancelled));
    assert_eq!(query(&mut tx, text), [[Value::Integer(125_000)]]);
}

#[test]
fn each_row_filtered_and_given_and_the_end_of_a_sort_look_at_the_flag() {
    let (_c, _magoi, db) = setup_tables("sql_stop_sort");
    const ROWS: u64 = 2_500;
    let mut tx = numbered(&db, ROWS);
    // Once a row given, over the same reads and the same filter.
    let kept = looks(&mut tx, "SELECT id FROM n WHERE id >= 0");
    let none = looks(&mut tx, "SELECT id FROM n WHERE id < 0");
    assert_eq!(kept - none, ROWS);
    // Once a row a filter tries, read from no block: here the groups a `HAVING` drops.
    let many = looks(
        &mut tx,
        "SELECT count(*) FROM n GROUP BY id HAVING count(*) > 1",
    );
    let one = looks(
        &mut tx,
        "SELECT count(*) FROM n GROUP BY id - id HAVING count(*) < 1",
    );
    assert_eq!(many - one, ROWS - 1);
    // Every 1,024 rows sorted, in each place that sorts.
    let sorted = ROWS.div_ceil(1_024);
    for (more, less, wanted) in [
        (
            "SELECT id FROM n ORDER BY k, id",
            "SELECT id FROM n",
            sorted,
        ),
        (
            "SELECT id FROM n UNION ALL SELECT id FROM n WHERE id < 0 ORDER BY id",
            "SELECT id FROM n UNION ALL SELECT id FROM n WHERE id < 0",
            sorted,
        ),
        // A grouping's and a `DISTINCT`'s rows go through the sort whether or not they have
        // a key: here each group handed to it and each result row, less the same read with
        // none.
        (
            "SELECT id, count(*) FROM n GROUP BY id HAVING count(*) > 0",
            "SELECT id, count(*) FROM n GROUP BY id HAVING count(*) > 1",
            2 * ROWS + sorted,
        ),
        (
            "SELECT DISTINCT id FROM n WHERE k >= 0",
            "SELECT DISTINCT id FROM n WHERE k < 0",
            ROWS + sorted,
        ),
    ] {
        let found = looks(&mut tx, more) - looks(&mut tx, less);
        assert_eq!(found, wanted, "{more}");
    }
}

/// A value and a pattern whose match takes some 2,000,000 steps.
fn long_like() -> (String, String) {
    ("a".repeat(2_000), format!("%{}b", "a".repeat(1_000)))
}

#[test]
fn one_long_like_looks_at_the_flag() {
    let (_c, _magoi, db) = setup_tables("sql_stop_like");
    let (value, pattern) = long_like();
    run_committed(&db, "CREATE TABLE s (v TEXT, p TEXT)").unwrap();
    run_committed(
        &db,
        &format!("INSERT INTO s VALUES ('{value}', '{pattern}')"),
    )
    .unwrap();
    let mut tx = db.begin().unwrap();
    // A transaction's first read of a table reads its schema too.
    looks(&mut tx, "SELECT v FROM s");
    for (text, short) in [
        ("SELECT v LIKE p FROM s".to_string(), "SELECT v = p FROM s"),
        // Between constants: not folded when the plan is made, but left for the row.
        (
            format!("SELECT '{value}' LIKE '{pattern}' FROM s"),
            "SELECT FALSE FROM s",
        ),
    ] {
        let short = looks(&mut tx, short);
        let long = looks(&mut tx, &text);
        assert!(long > short + 10, "{short} {long}");
        let result = run_under(&mut tx, &text, &StopFlag::after(long - 8));
        assert!(is_stopped(&result, StopReason::Cancelled));
        assert_eq!(query(&mut tx, &text), [[Value::Boolean(false)]]);
    }
}

#[test]
fn a_long_like_of_constants_waits_for_a_row_or_is_refused() {
    let (_c, _magoi, db) = setup_tables("sql_stop_constants");
    run_committed(&db, "CREATE TABLE s (v INTEGER)").unwrap();
    let (value, pattern) = long_like();
    let long = format!("'{value}' LIKE '{pattern}'");
    let mut tx = db.begin().unwrap();
    // No row reaches it: nothing is matched.
    assert!(query(&mut tx, &format!("SELECT {long} FROM s")).is_empty());
    let plan = query(&mut tx, &format!("EXPLAIN SELECT {long} AS x FROM s"));
    assert!(
        format!("{plan:?}").contains("LIKE"),
        "left as it is: {plan:?}"
    );
    let plan = query(&mut tx, "EXPLAIN SELECT 'aaa' LIKE '%ab' AS x FROM s");
    assert!(!format!("{plan:?}").contains("LIKE"), "folded: {plan:?}");
    // As a whole condition, in each place one stands, over rows that reach it.
    run(&mut tx, "INSERT INTO s VALUES (1), (2)").unwrap();
    for (from, rows) in [
        (format!("s WHERE {long}"), 0),
        (format!("s WHERE NOT ({long})"), 2),
        (format!("s WHERE v = 1 OR {long}"), 1),
        (format!("s JOIN s b ON {long}"), 0),
        (format!("s LEFT JOIN s b ON {long}"), 2),
        (format!("s JOIN s b ON s.v = b.v AND NOT ({long})"), 2),
        (format!("s GROUP BY s.v HAVING {long}"), 0),
        (
            format!("s WHERE s.v IN (SELECT v FROM s WHERE NOT ({long}))"),
            2,
        ),
    ] {
        let found = query(&mut tx, &format!("SELECT s.v FROM {from}"));
        assert_eq!(found.len(), rows, "{}", &from[..20]);
    }
    // Settled while the plan is made: refused, with no flag either.
    for text in [
        format!("ALTER TABLE s ADD b BOOLEAN DEFAULT ({long})"),
        format!("SELECT v FROM s LIMIT CAST({long} AS INTEGER)"),
    ] {
        assert_evaluation(
            run(&mut tx, &text),
            "a `LIKE` too long to evaluate while the statement is planned",
            at(&text, &long),
        );
    }
    assert!(!tx.is_ended());
}

#[test]
fn a_flag_stops_its_own_statement_alone() {
    let (_c, _magoi, db) = setup_tables("sql_stop_flag");
    made(&db);
    let mut tx = db.begin().unwrap();
    let text = "SELECT id FROM t ORDER BY id";
    // Set before: its first look. Twice: the first reason.
    let stop = StopFlag::new();
    stop.stop(StopReason::TimedOut);
    stop.stop(StopReason::Cancelled);
    let result = run_under(&mut tx, text, &stop);
    assert!(is_stopped(&result, StopReason::TimedOut));
    assert_eq!(result.unwrap_err().to_string(), "stopped: it ran too long");
    // The next statement has a flag of its own, and `execute` none.
    let stop = StopFlag::new();
    assert_eq!(run_under(&mut tx, text, &stop).unwrap().len(), 6);
    // Set after: nothing is stopped, and the result stands.
    stop.stop(StopReason::Cancelled);
    assert_eq!(query(&mut tx, text).len(), 6);
    // Any other error, while the flag is set.
    let refused = run_under(&mut tx, "COMMIT", &StopFlag::new());
    assert!(matches!(refused, Err(Error::Unsupported { .. })));
    let refused = run_under(&mut tx, "COMMIT", &stop);
    assert!(is_stopped(&refused, StopReason::Cancelled));
    // `execute` inside `stoppable` is stopped too.
    let result = tx.stoppable(&stop, |tx| run(tx, text));
    assert!(is_stopped(&result, StopReason::Cancelled));
    assert!(!tx.is_ended());
}

/// One thread stops a statement another runs, on a system of threads.
#[test]
fn another_thread_stops_a_statement() {
    let dir = crate::test_support::TempDir::new("sql_stop_threads");
    let config = LocalConfig {
        registry: crate::model::registry(),
        ..LocalConfig::single()
    };
    let engine = Engine::local(dir.path(), config).unwrap();
    engine
        .create_partition("db", tables::KIND, TreeCaps::DEFAULT)
        .unwrap();
    let db = Db::new(&engine.partition("db").unwrap()).unwrap();
    let mut tx = db.begin().unwrap();
    let run = |tx: &mut Tx, text: &str, limits: &Limits| {
        sql::execute_with(tx, &sql::prepare(text).unwrap(), &Params::new(), limits)
    };
    run(&mut tx, "CREATE TABLE n (id INTEGER)", &Limits::default()).unwrap();
    let t = tx.table("n").unwrap().unwrap();
    let rows: Vec<Vec<Value>> = (0..400).map(|i| vec![Value::Integer(i)]).collect();
    tx.insert_rows(&t, &rows).unwrap();
    // 64,000,000 joined rows: minutes, if it is not stopped.
    let text = "SELECT count(*) FROM n a, n b, n c";
    let limits = Limits::default();
    let result = std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(100));
            limits.stop.stop(StopReason::Cancelled);
        });
        run(&mut tx, text, &limits)
    });
    assert!(is_stopped(&result, StopReason::Cancelled));
    // The transaction goes on, and commits.
    let count = run(&mut tx, "SELECT count(*) FROM n", &Limits::default()).unwrap();
    assert_eq!(count.rows(), [[Value::Integer(400)]]);
    tx.commit().unwrap();
}
