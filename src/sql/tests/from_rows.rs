//! A subquery in `FROM` read as its rows are made (`docs/sql-from-rows-plan.md`): how much of
//! each form is read under a query that stops early, by how many are open (section 4); how often
//! one is run in each place one stands (section 1); the rows gathered for a batched lookup,
//! served though the subquery ends, stops or fails (section 3); and the errors met and not met
//! (section 5), one that is caught and the subquery run again among them.

use super::new_reads::{batched, forced, lines, lookups, reference, shop};
use super::support::{
    Sim, first, open_at_most, query, query_runs, rows_with, run, setup_tables, subjoined,
};
use crate::engine::Engine;
use crate::model::tables::{Tx, Value};
use crate::sql::exec::order::budget as order_budget;
use crate::sql::exec::subquery::OPEN;
use crate::sql::exec::{HOLD_BYTES, WALK_FACTOR, note};
use crate::sql::plan::{Choices, InOrder, NewReads, Rewrites};
use crate::sql::{Error, ResultSet};
use crate::test_support::SimCluster;

/// The line of a subquery whose rows are read as they are made, but for its number.
const AS_MADE: &str = "in FROM, run once, its rows read as they are made";

/// `n` and `m`, 60 rows `(id, k)` each, `k` the ids in another order; `z`, `x` 0 in its fourth
/// row of eight; and `p`, two rows.
fn tables(name: &str) -> (SimCluster, Engine<Sim>, Tx<Sim>) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE n (id INTEGER, k INTEGER)",
        "CREATE TABLE m (id INTEGER, k INTEGER)",
        "CREATE TABLE z (id INTEGER, x INTEGER)",
        "CREATE TABLE p (y INTEGER)",
        "INSERT INTO z VALUES (1, 1), (2, 2), (3, 3), (4, 0), (5, 5), (6, 6), (7, 7), (8, 8)",
        "INSERT INTO p VALUES (1), (2)",
    ] {
        run(&mut tx, text).unwrap();
    }
    for name in ["n", "m"] {
        let t = tx.table(name).unwrap().unwrap();
        let rows: Vec<Vec<Value>> = (0..60)
            .map(|i| vec![Value::Integer(i), Value::Integer(i * 7 % 60)])
            .collect();
        tx.insert_rows(&t, &rows).unwrap();
    }
    (c, engine, tx)
}

/// The rows walked by `text`, no more than `open` subqueries in `FROM` open at a time.
fn walked(tx: &mut Tx<Sim>, text: &str, choices: &Choices, open: usize) -> u64 {
    note::take();
    open_at_most(open, || {
        rows_with(tx, text, choices, WALK_FACTOR, HOLD_BYTES).unwrap()
    });
    let (by_id, walked) = note::take();
    assert_eq!(by_id, 0, "{text}");
    walked
}

/// Section 1's second table: a query that stops early stops a subquery that holds nothing, or
/// the rows seen alone; one that groups or sorts reads everything first. With none open at a
/// time each is read whole, as before the plan.
#[test]
fn how_much_is_read() {
    let (_c, _magoi, mut tx) = tables("sql_from_rows_read");
    let n = "SELECT id, k FROM n";
    let m = "SELECT id, k FROM m";
    let chosen = Choices::default();
    // One the merge would take, left where it stands.
    let unmerged = Choices {
        rewrites: Rewrites::Proofs,
        ..Choices::default()
    };
    for (choices, text, as_made, held) in [
        (
            &chosen,
            format!("SELECT * FROM ({n} LIMIT 50) s LIMIT 1"),
            1,
            50,
        ),
        (
            &chosen,
            format!("SELECT * FROM ({n} LIMIT 50 OFFSET 3) s LIMIT 1"),
            4,
            53,
        ),
        (&unmerged, format!("SELECT * FROM ({n}) s LIMIT 1"), 1, 60),
        (
            &chosen,
            format!("SELECT * FROM ({n} UNION ALL {m}) s LIMIT 1"),
            1,
            120,
        ),
        // An arm past the window is not run, and one it ends in is stopped.
        (
            &chosen,
            format!("SELECT * FROM ({n} UNION ALL {m}) s LIMIT 60"),
            60,
            120,
        ),
        (
            &chosen,
            format!("SELECT * FROM ({n} UNION ALL {m}) s LIMIT 2 OFFSET 59"),
            61,
            120,
        ),
        (
            &chosen,
            format!("SELECT * FROM ({n} UNION {n} WHERE k > 3) s LIMIT 1"),
            1,
            120,
        ),
        // The first of the loops: a row of it, and `m` held whole.
        (
            &chosen,
            format!("SELECT s.id FROM ({n} LIMIT 50) s CROSS JOIN m LIMIT 1"),
            61,
            110,
        ),
        // Its groups or its rows, until it gives them.
        (
            &chosen,
            "SELECT * FROM (SELECT DISTINCT id, k FROM n) s LIMIT 1".to_string(),
            60,
            60,
        ),
        (
            &chosen,
            "SELECT * FROM (SELECT k, count(*) AS c FROM n GROUP BY k) s LIMIT 1".to_string(),
            60,
            60,
        ),
        (
            &chosen,
            format!("SELECT * FROM ({n} ORDER BY k LIMIT 50) s LIMIT 1"),
            60,
            60,
        ),
        // A subquery of an expression that stops early.
        (
            &chosen,
            format!("SELECT EXISTS (SELECT 1 FROM ({n} LIMIT 50) s) FROM p LIMIT 1"),
            2,
            51,
        ),
    ] {
        assert_eq!(walked(&mut tx, &text, choices, OPEN), as_made, "{text}");
        assert_eq!(walked(&mut tx, &text, choices, 0), held, "{text}, held");
    }
}

/// Section 4: the third of three nested is held, and so read whole; with one more open it is
/// not. One that ends leaves its place: two side by side in turn, each of two.
#[test]
fn no_more_than_two_are_open() {
    let (_c, _magoi, mut tx) = tables("sql_from_rows_open");
    let text = "SELECT * FROM (SELECT * FROM (SELECT * FROM (SELECT id, k FROM n LIMIT 50) a \
                LIMIT 40) b LIMIT 30) c LIMIT 1";
    assert_eq!(OPEN, 2);
    for (open, wanted) in [(0, 50), (1, 50), (2, 50), (3, 1)] {
        assert_eq!(
            walked(&mut tx, text, &Choices::default(), open),
            wanted,
            "{open}"
        );
    }
    let two = "SELECT * FROM (SELECT id, k FROM n LIMIT 50) a LIMIT 40";
    let text = format!(
        "SELECT * FROM (SELECT * FROM ({two}) x UNION ALL SELECT * FROM ({two}) y) c LIMIT 41"
    );
    // Three deep: `c` and `x` open, `a` held; then `c` and `y`, `a` held again.
    assert_eq!(walked(&mut tx, &text, &Choices::default(), OPEN), 100);
    assert_eq!(walked(&mut tx, &text, &Choices::default(), 3), 41);
}

/// The runs of `text`'s subqueries under `choices`, and its rows.
fn runs(tx: &mut Tx<Sim>, text: &str, choices: &Choices, budget: u64) -> (u64, Vec<Vec<Value>>) {
    note::runs();
    let rows = rows_with(tx, text, choices, WALK_FACTOR, budget).unwrap();
    (note::runs(), rows)
}

/// Section 1's first table: one run a statement wherever it stands, its rows handed on or held;
/// the runs of the expressions' subqueries around it beside.
#[test]
fn run_once_in_every_place() {
    let (_c, _magoi, mut tx) = tables("sql_from_rows_runs");
    let s = "(SELECT id, k FROM m LIMIT 5) s";
    for (text, wanted, as_made) in [
        // The one source, and the first of the loops.
        (format!("SELECT * FROM {s}"), 1, true),
        (format!("SELECT s.id, p.y FROM {s} CROSS JOIN p"), 1, true),
        // The side an outer join keeps.
        (
            format!("SELECT s.id, p.y FROM {s} LEFT JOIN p ON p.y = s.id"),
            1,
            true,
        ),
        // A later step, read again for each outer row past the budget.
        (
            format!("SELECT p.y, s.id FROM p LEFT JOIN {s} ON p.y = s.id"),
            1,
            false,
        ),
        // An arm's, and an uncorrelated subquery's, which is a run of its own.
        (
            format!("SELECT * FROM {s} UNION ALL SELECT id, k FROM n"),
            1,
            true,
        ),
        (
            format!("SELECT (SELECT max(s.id) FROM {s}) FROM p"),
            2,
            true,
        ),
        // Named twice, by its alias.
        (
            format!("SELECT (SELECT max(s.id) FROM {s}) AS a FROM p WHERE a > 0 ORDER BY a + y"),
            2,
            true,
        ),
    ] {
        let written = lines(&tx, &text, &Choices::default());
        assert_eq!(
            written.iter().any(|l| l.ends_with(AS_MADE)),
            as_made,
            "{written:#?}"
        );
        let mut found = Vec::new();
        for (open, budget) in [(OPEN, HOLD_BYTES), (OPEN, 0), (0, HOLD_BYTES)] {
            let ran = open_at_most(open, || runs(&mut tx, &text, &Choices::default(), budget));
            assert_eq!(ran.0, wanted, "{text}, {open} open");
            found.push(ran.1);
        }
        assert_eq!(found[0], found[1], "{text}");
        assert_eq!(found[0], found[2], "{text}");
    }
    // In a correlated subquery, held: two runs of it and one of the subquery in its `FROM`,
    // read first, alone and in a join, in each.
    for from in [s.to_string(), format!("{s} CROSS JOIN z")] {
        let text = format!("SELECT (SELECT count(*) FROM {from} WHERE s.id > p.y) FROM p");
        let written = lines(&tx, &text, &Choices::default());
        assert!(
            !written.iter().any(|l| l.ends_with(AS_MADE)),
            "{written:#?}"
        );
        note::runs();
        let rows = query_runs(&mut tx, &text);
        assert_eq!(note::runs(), 3, "{text}");
        let each = if from.contains("CROSS") { 8 } else { 1 };
        assert_eq!(
            rows,
            [[Value::Integer(3 * each)], [Value::Integer(2 * each)]]
        );
    }
}

/// One planned in a correlated subquery and carried out of it, that subquery made a set: the
/// set runs once, so the one it reads hands its rows on. Whether it may is the reading
/// block's, not the one's it was planned in.
#[test]
fn carried_into_a_set() {
    let (_c, _magoi, mut tx) = tables("sql_from_rows_set");
    let text = "SELECT n.id FROM n WHERE EXISTS (SELECT 1 FROM (SELECT id, k FROM m LIMIT 40) s \
                WHERE s.k = n.k)";
    let made = subjoined(&Choices::default());
    note::rules();
    let written = lines(&tx, text, &made);
    assert!(
        note::rules()[note::Rule::SubSet as usize] > 0,
        "{written:#?}"
    );
    assert!(written.iter().any(|l| l.ends_with(AS_MADE)), "{written:#?}");
    // The set, and the one inside it.
    let (ran, mut rows) = runs(&mut tx, text, &made, HOLD_BYTES);
    assert_eq!((ran, rows.len()), (2, 40));
    let mut wanted = query_runs(&mut tx, text);
    for rows in [&mut rows, &mut wanted] {
        rows.sort_by_key(|r| format!("{r:?}"));
    }
    assert_eq!(rows, wanted);
}

/// "First" is a place in the loops: a join read in its keys' order holds the subquery as its
/// second step, and past its budget falls back on loops that start from it. Where the first
/// attempt reached it, its rows are kept and are read again, not made; where it did not, they
/// are handed on. One run either way.
#[test]
fn first_in_a_fallback_and_later_in_the_loops_given_up() {
    let (_c, _magoi, db) = setup_tables("sql_from_rows_fallback");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE f (id INTEGER PRIMARY KEY, k INTEGER, x INTEGER)",
        "CREATE INDEX f_k ON f (k)",
        "CREATE INDEX f_x ON f (x)",
        "CREATE TABLE g (x INTEGER)",
        "INSERT INTO g VALUES (1), (2), (3)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let t = tx.table("f").unwrap().unwrap();
    let rows: Vec<Vec<Value>> = (0..2_000)
        .map(|i| [i, i, i % 500].map(Value::Integer).to_vec())
        .collect();
    tx.insert_rows(&t, &rows).unwrap();
    let choices = Choices {
        in_order: Some(InOrder {
            margin: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    // The first row in the order of `k` has `k` 0: kept, or not.
    for (filter, reached) in [("f.k >= 0", true), ("f.k + 0 > 0", false)] {
        let text = format!(
            "SELECT f.id FROM (SELECT x FROM g LIMIT 3) s JOIN f ON f.x = s.x WHERE {filter} \
             ORDER BY f.k LIMIT 4"
        );
        let written = lines(&tx, &text, &choices);
        let gives_up = (written.iter()).position(|l| l.starts_with("gives up after"));
        let then = &written[gives_up.unwrap_or_else(|| panic!("{written:#?}")) + 1];
        assert_eq!(then, "scan (subquery 0) AS s", "{written:#?}");
        assert!(
            written.iter().any(|l| l == "hold (subquery 0) AS s"),
            "{written:#?}"
        );
        let was = order_budget::set(true);
        let (ran, rows) = runs(&mut tx, &text, &choices, HOLD_BYTES);
        order_budget::set(was);
        assert_eq!(ran, 1, "{text}, reached: {reached}");
        assert_eq!(
            rows,
            [1, 2, 3, 501].map(|i| vec![Value::Integer(i)]),
            "{text}"
        );
    }
}

/// `text`'s rows, a lookup batched or not, or its error, no more than `budget` bytes held.
fn batch(tx: &mut Tx<Sim>, text: &str, on: bool, budget: u64) -> Result<Vec<Vec<Value>>, String> {
    rows_with(tx, text, &batched(on), 16, budget).map_err(|e| format!("{e:?}"))
}

/// The orders of `shop`, 300, twice over where a compound gives them: rows gathered for a
/// batched lookup over many calls, of 16, 32 and 64 and up, stopped at each side of a batch's
/// end, and failing from the 200th on. The rows, or the error, those of the lookup unbatched:
/// what was gathered before the error is served first.
#[test]
fn a_batched_lookup_over_a_subquery_that_stops_or_fails() {
    let (_c, _magoi, mut tx) = shop("sql_from_rows_batch");
    let all = "SELECT id, user_id, 10 / (id - 200) AS e FROM o";
    for from in [
        format!("{all} LIMIT 1000"),
        format!("{all} UNION ALL {all}"),
    ] {
        for join in [
            "CROSS JOIN u WHERE u.id = o.user_id",
            "LEFT JOIN u ON u.id = o.user_id",
        ] {
            for limit in [1, 15, 16, 17, 112, 113, 150, 199, 200, 201, 1000] {
                let text = format!("SELECT o.id, o.e, u.name FROM ({from}) o {join} LIMIT {limit}");
                let written = lines(&tx, &text, &batched(true));
                assert!(written.iter().any(|l| l == "batched"), "{written:#?}");
                assert!(written.iter().any(|l| l.ends_with(AS_MADE)), "{written:#?}");
                let wanted = batch(&mut tx, &text, false, HOLD_BYTES);
                assert_eq!(
                    wanted.as_ref().map(Vec::len).ok(),
                    (limit < 200).then_some(limit)
                );
                for budget in [HOLD_BYTES, 600] {
                    let found = batch(&mut tx, &text, true, budget);
                    assert_eq!(found, wanted, "{text}, {budget} bytes");
                }
            }
        }
    }
}

/// The rows still gathered when the subquery ends, with no error and no `LIMIT` around: fewer
/// than a batch, a batch and some, and several.
#[test]
fn what_is_gathered_when_the_subquery_ends_is_served() {
    let (_c, _magoi, mut tx) = shop("sql_from_rows_gathered");
    let all = "SELECT id, user_id FROM o";
    for (from, count) in [
        (format!("{all} LIMIT 7"), 7),
        (format!("{all} LIMIT 48"), 48),
        (format!("{all} LIMIT 1000"), 300),
        (format!("{all} UNION ALL {all}"), 600),
    ] {
        for tail in ["", " ORDER BY o.id DESC, u.name LIMIT 5000"] {
            let text = format!(
                "SELECT o.id, u.name FROM ({from}) o CROSS JOIN u WHERE u.id = o.user_id{tail}"
            );
            let found = batch(&mut tx, &text, true, HOLD_BYTES);
            assert_eq!(found, batch(&mut tx, &text, false, HOLD_BYTES), "{text}");
            assert_eq!(found.unwrap().len(), count, "{text}");
        }
    }
}

/// Asserts that `result` is a division by zero at the first `failed` in `text`.
#[track_caller]
fn assert_divides(result: Result<ResultSet, Error>, text: &str, failed: &str) {
    match result {
        Err(Error::Evaluation { what, span }) => {
            assert_eq!(
                (what, span),
                ("division by zero", first(text, failed)),
                "{text}"
            );
        }
        other => panic!("{text}: {other:?}"),
    }
}

/// Section 5: an error in a row the statement does not reach is not raised, and one in a row it
/// reaches is; a grouping, a `DISTINCT` and a sort meet every row. With the rows held, as before
/// the plan, each is raised.
#[test]
fn an_error_not_reached() {
    let (_c, _magoi, mut tx) = tables("sql_from_rows_errors");
    let q = "SELECT id, 6 / x AS v FROM z";
    for (text, runs_as_made) in [
        (format!("SELECT * FROM ({q} LIMIT 900) s LIMIT 3"), true),
        (format!("SELECT * FROM ({q} LIMIT 900) s LIMIT 4"), false),
        (format!("SELECT * FROM ({q} LIMIT 900) s"), false),
        (format!("SELECT * FROM ({q} UNION ALL {q}) s LIMIT 3"), true),
        (
            format!("SELECT s.id FROM ({q} LIMIT 900) s CROSS JOIN p LIMIT 6"),
            true,
        ),
        (
            format!("SELECT s.id FROM ({q} LIMIT 900) s CROSS JOIN p LIMIT 7"),
            false,
        ),
        (
            "SELECT * FROM (SELECT DISTINCT id, 6 / x AS v FROM z) s LIMIT 3".to_string(),
            false,
        ),
        (
            "SELECT * FROM (SELECT 6 / x AS v FROM z GROUP BY id) s LIMIT 3".to_string(),
            false,
        ),
        (
            "SELECT * FROM (SELECT id FROM z ORDER BY 6 / x LIMIT 9) s LIMIT 3".to_string(),
            false,
        ),
        // Beneath a subquery of an expression, which stops early, or reads every row.
        (
            format!("SELECT EXISTS (SELECT 1 FROM ({q} LIMIT 900) s) FROM p"),
            true,
        ),
        (
            format!("SELECT (SELECT s.v FROM ({q} LIMIT 900) s LIMIT 1) FROM p"),
            true,
        ),
        (
            format!("SELECT y IN (SELECT s.v FROM ({q} LIMIT 900) s) FROM p"),
            false,
        ),
    ] {
        let mut ran = |open| open_at_most(open, || run(&mut tx, &text));
        assert_divides(ran(0), &text, "6 / x");
        match runs_as_made {
            true => assert!(ran(OPEN).is_ok(), "{text}"),
            false => assert_divides(ran(OPEN), &text, "6 / x"),
        }
    }
}

/// Section 5: where both the subquery and the query around it fail, the first met, row by row.
#[test]
fn the_first_error_met_is_raised() {
    let (_c, _magoi, mut tx) = tables("sql_from_rows_first_error");
    // The query around fails at row 2, the subquery at row 4.
    let text = "SELECT 1 / (s.id - 2) FROM (SELECT id, 6 / x AS v FROM z LIMIT 900) s";
    assert_divides(run(&mut tx, text), text, "1 / (s.id - 2)");
    let held = open_at_most(0, || run(&mut tx, text));
    assert_divides(held, text, "6 / x");
    // At row 6: the subquery's either way.
    let text = "SELECT 1 / (s.id - 6) FROM (SELECT id, 6 / x AS v FROM z LIMIT 900) s";
    assert_divides(run(&mut tx, text), text, "6 / x");
}

/// A key's or a lookup's value that fails is set aside and evaluated again where a row reaches
/// its conjunct, so that the subquery inside is run again: one that fails as it is made; one
/// that ended, and what holds it then fails, on its group's row, and past its one row, the
/// subquery in `FROM` stopped at the second. The error, as with every table held and scanned;
/// and in a debug build no assertion that it is made twice.
#[test]
fn run_again_after_an_error_that_is_caught() {
    let (_c, _magoi, mut tx) = tables("sql_from_rows_again");
    for text in [
        "CREATE TABLE b (x INTEGER PRIMARY KEY, w INTEGER)",
        "INSERT INTO b VALUES (1, 1), (2, 2), (3, 3)",
    ] {
        run(&mut tx, text).unwrap();
    }
    // A lookup's value, no margin asked.
    let lookups = lookups(NewReads {
        margin: false,
        ..NewReads::ALL
    });
    for sub in [
        "(SELECT max(1 / s.x) FROM (SELECT x FROM z LIMIT 5) s)",
        "(SELECT max(s.v) FROM (SELECT 1 / x AS v FROM z LIMIT 5) s)",
        "(SELECT 1 / (max(s.x) - max(s.x)) FROM (SELECT x FROM z LIMIT 5) s)",
        "(SELECT s.x FROM (SELECT x FROM z LIMIT 5) s)",
        "(SELECT max(t.v) FROM (SELECT 1 / (max(s.x) - 3) AS v FROM (SELECT x FROM z LIMIT 3) s \
         LIMIT 2) t)",
    ] {
        for (column, choices, by) in [
            // A held table's key: `b.w` has no index.
            ("w", forced(), "keyed by:"),
            ("x", lookups.clone(), "index b_pkey, for"),
        ] {
            let text = format!("SELECT * FROM p CROSS JOIN b WHERE b.{column} = p.y + {sub}");
            let written = lines(&tx, &text, &choices);
            assert!(
                written.iter().any(|l| l.starts_with(by)),
                "{by}: {written:#?}"
            );
            assert!(written.iter().any(|l| l.ends_with(AS_MADE)), "{written:#?}");
            let mut ran = |choices: &Choices, open| {
                let ran = open_at_most(open, || {
                    note::runs();
                    rows_with(&mut tx, &text, choices, WALK_FACTOR, HOLD_BYTES)
                });
                (format!("{:?}", ran.unwrap_err()), note::runs())
            };
            let (wanted, _) = ran(&reference(), 0);
            let (found, runs) = ran(&choices, OPEN);
            assert_eq!(found, wanted, "{text}");
            assert!(runs > 2, "run again: {runs}, {text}");
            assert_eq!(ran(&Choices::default(), OPEN).0, wanted, "{text}");
        }
    }
    // One that succeeds is kept, and what it read is made once.
    let text = "SELECT p.y, b.x FROM p CROSS JOIN b \
                WHERE b.w = p.y + (SELECT min(s.x) FROM (SELECT x FROM z LIMIT 3) s)";
    let (ran, rows) = runs(&mut tx, text, &forced(), HOLD_BYTES);
    assert_eq!((ran, rows), (2, query(&mut tx, text)));
}
