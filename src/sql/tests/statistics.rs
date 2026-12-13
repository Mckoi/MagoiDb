//! Statistics in the SQL layer (`docs/sql-statistics-plan.md`, sections 6 to 8):
//! `ANALYZE` of one table, of every table, of none; its refusals (a system table, a
//! missing one, a parameter); in a transaction rolled back; after an index dropped and
//! one built; `system.statistics`' rows after each, and none for a table never
//! analysed; the plan's text. Then what the planner takes of statistics, given and
//! through `ANALYZE`: section 8's rows beside the guesses, a grown table, a count
//! standing, the pick of an analysed table by cost, lookups, made reads, and what a
//! plan reads.

use super::support::{Sim, assert_invalid, assert_name, at, query, run, setup_tables};
use crate::model::tables::{Db, Statistics, Tx, Value};
use crate::sql::exec::note;
use crate::sql::plan::{Analysed, Choices, LoopOrder, Reads};
use crate::sql::{self, Error, NameError, ParameterError, Params};

fn t(s: &str) -> Value {
    Value::text(s)
}

fn i(n: i64) -> Value {
    Value::Integer(n)
}

const NULL: Value = Value::Null;

/// A row of `system.statistics`: the table's own (`index` `None`), or an index's of its
/// first `columns` columns.
fn row(table: &str, index: Option<(&str, i64, i64)>, rows: i64) -> Vec<Value> {
    match index {
        None => vec![t(""), t(table), NULL, NULL, i(rows), NULL],
        Some((index, columns, values)) => {
            vec![t(""), t(table), t(index), i(columns), i(rows), i(values)]
        }
    }
}

/// `users` (6 rows, 3 cities, ages with a NULL twice, an index on `(city, age)` and one
/// on `name` in `nocase`, two names equal there) and `empty`, with an index; committed.
fn make(db: &Db<Sim>) {
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT COLLATE nocase, city TEXT, age INTEGER)",
        "CREATE INDEX users_city_age ON users (city, age)",
        "CREATE INDEX users_name ON users (name)",
        "INSERT INTO users VALUES (1, 'ann', 'oslo', 30), (2, 'Ann', 'oslo', 30), \
         (3, 'bo', 'oslo', NULL), (4, 'cy', 'rome', NULL), (5, 'di', 'rome', NULL), \
         (6, 'ed', 'lima', 41)",
        "CREATE TABLE empty (k INTEGER)",
        "CREATE INDEX empty_k ON empty (k)",
    ] {
        run(&mut tx, text).unwrap();
    }
    tx.commit().unwrap();
}

/// `users`' rows of `system.statistics`, analysed with its six rows.
fn users_rows() -> Vec<Vec<Value>> {
    vec![
        row("users", None, 6),
        row("users", Some(("users_pkey", 1, 6)), 6),
        row("users", Some(("users_city_age", 1, 3)), 6),
        row("users", Some(("users_city_age", 2, 4)), 6),
        row("users", Some(("users_name", 1, 5)), 6),
    ]
}

fn statistics(tx: &mut crate::model::tables::Tx<Sim>) -> Vec<Vec<Value>> {
    query(tx, "SELECT * FROM system.statistics")
}

#[test]
fn analyze_of_one_table_of_every_table_and_of_none() {
    let (_c, _magoi, db) = setup_tables("sql_statistics_analyze");
    // Of no table: nothing, and no error.
    let mut tx = db.begin().unwrap();
    let result = run(&mut tx, "ANALYZE").unwrap();
    assert!(result.columns().is_empty() && result.is_empty());
    assert!(statistics(&mut tx).is_empty());
    tx.commit().unwrap();
    make(&db);
    // A table never analysed has no rows.
    let mut tx = db.begin().unwrap();
    assert!(statistics(&mut tx).is_empty());
    // One table, by the rule of names: no rows given, no row changed.
    let result = run(&mut tx, "analyze USERS;").unwrap();
    assert!(result.columns().is_empty() && result.is_empty());
    assert_eq!(result.rows_changed(), 0);
    assert_eq!(statistics(&mut tx), users_rows());
    tx.commit().unwrap();
    // Every table, in the order of their names; rows written since leave them.
    let mut tx = db.begin().unwrap();
    run(&mut tx, "INSERT INTO users VALUES (7, 'fy', 'oslo', 30)").unwrap();
    run(&mut tx, "INSERT INTO empty VALUES (1)").unwrap();
    assert_eq!(statistics(&mut tx), users_rows());
    run(&mut tx, "ANALYZE").unwrap();
    assert_eq!(
        statistics(&mut tx),
        [
            row("empty", None, 1),
            row("empty", Some(("empty_k", 1, 1)), 1),
            row("users", None, 7),
            row("users", Some(("users_pkey", 1, 7)), 7),
            row("users", Some(("users_city_age", 1, 3)), 7),
            row("users", Some(("users_city_age", 2, 4)), 7),
            row("users", Some(("users_name", 1, 6)), 7),
        ]
    );
    tx.commit().unwrap();
    // Read by any query, as a system table is.
    let mut tx = db.begin().unwrap();
    assert_eq!(
        query(
            &mut tx,
            "SELECT index_name, value_count FROM system.statistics \
             WHERE table_name = 'users' AND column_count = 2"
        ),
        [[t("users_city_age"), i(4)]]
    );
}

#[test]
fn what_analyze_refuses() {
    let (_c, _magoi, db) = setup_tables("sql_statistics_refused");
    make(&db);
    let mut tx = db.begin().unwrap();
    let text = "ANALYZE nosuch";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "nosuch",
        at(text, "nosuch"),
    );
    let text = "ANALYZE \"Users\"";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "Users",
        at(text, "\"Users\""),
    );
    // A system table, found as a read finds it, is not analysed.
    let text = "ANALYZE System.Tables";
    assert_invalid(
        run(&mut tx, text),
        "ANALYZE of a system table",
        at(text, "System.Tables"),
    );
    let text = "ANALYZE system.nosuch";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "nosuch",
        at(text, "nosuch"),
    );
    let text = "ANALYZE other.users";
    assert_name(
        run(&mut tx, text),
        NameError::NoSchema,
        "other",
        at(text, "other"),
    );
    // A parameter is a value no parameter uses.
    let prepared = sql::prepare("ANALYZE users").unwrap();
    let err = sql::execute(&mut tx, &prepared, &Params::positional([i(1)])).unwrap_err();
    assert!(
        matches!(
            err,
            Error::Parameter {
                kind: ParameterError::Unused,
                ..
            }
        ),
        "{err:?}"
    );
    // `EXPLAIN ANALYZE` does not parse.
    assert!(matches!(
        sql::prepare("EXPLAIN ANALYZE users").unwrap_err(),
        Error::Parse(_)
    ));
    // Nothing was analysed by any of them.
    assert!(statistics(&mut tx).is_empty());
    let base = tx.base();
    assert_eq!(tx.commit().unwrap(), base);
}

#[test]
fn analyze_rolled_back_leaves_nothing() {
    let (_c, _magoi, db) = setup_tables("sql_statistics_rolled_back");
    make(&db);
    let mut tx = db.begin().unwrap();
    run(&mut tx, "ANALYZE users").unwrap();
    assert_eq!(statistics(&mut tx), users_rows());
    drop(tx);
    let mut tx = db.begin().unwrap();
    assert!(statistics(&mut tx).is_empty());
}

#[test]
fn an_index_dropped_and_one_built_after_the_analysis() {
    let (_c, _magoi, db) = setup_tables("sql_statistics_schema");
    make(&db);
    let mut tx = db.begin().unwrap();
    run(&mut tx, "ANALYZE users").unwrap();
    tx.commit().unwrap();
    let mut tx = db.begin().unwrap();
    run(&mut tx, "DROP INDEX users_name").unwrap();
    run(&mut tx, "CREATE INDEX users_age ON users (age)").unwrap();
    // The dropped index's rows are gone, the new one has none until the next analysis.
    let mut kept = users_rows();
    kept.truncate(4);
    assert_eq!(statistics(&mut tx), kept);
    run(&mut tx, "ANALYZE users").unwrap();
    kept.push(row("users", Some(("users_age", 1, 3)), 6));
    assert_eq!(statistics(&mut tx), kept);
    tx.commit().unwrap();
    // A table dropped takes its rows; a new one of its name has none.
    let mut tx = db.begin().unwrap();
    run(&mut tx, "DROP TABLE users").unwrap();
    run(&mut tx, "CREATE TABLE users (id INTEGER)").unwrap();
    assert!(statistics(&mut tx).is_empty());
}

#[test]
fn the_plan_of_analyze() {
    let (_c, _magoi, db) = setup_tables("sql_statistics_plan");
    make(&db);
    let tx = db.begin().unwrap();
    let text = |statement: &str| {
        let prepared = sql::prepare(statement).unwrap();
        sql::create_plan(&tx, &prepared, &Params::new())
            .unwrap()
            .to_string()
    };
    assert_eq!(text("ANALYZE users"), "analyze\n  table: users");
    // Of a partition with no table.
    let (_c, _magoi, none) = setup_tables("sql_statistics_plan_none");
    let prepared = sql::prepare("ANALYZE").unwrap();
    let plan = sql::create_plan(&none.begin().unwrap(), &prepared, &Params::new()).unwrap();
    assert_eq!(plan.to_string(), "analyze");
    assert_eq!(text("ANALYZE"), "analyze\n  table: empty\n  table: users");
}

// ---------------------------------------------------------------------------------------
// The planner reads statistics (section 8).

/// The lines of `EXPLAIN ESTIMATE <text>` under `choices` that hold `estimate:`, each
/// plan's text checked.
fn estimates(tx: &Tx<Sim>, text: &str, choices: &Choices) -> Vec<String> {
    let plan = super::support::plan_with(tx, &format!("EXPLAIN ESTIMATE {text}"), choices);
    super::support::check_text(&plan);
    (plan.to_string().lines())
        .filter(|l| l.trim_start().starts_with("estimate:"))
        .map(|l| l.trim().to_string())
        .collect()
}

/// The choices of a statement no test planned, but each source's statistics `given`.
fn given(statistics: Vec<Option<Statistics>>) -> Choices {
    Choices {
        statistics: Some(Analysed::Given(statistics)),
        ..uncounted()
    }
}

/// The choices as chosen but nothing counted: on these short tables a count of an INTEGER
/// index is within the length (`docs/sql-heuristics-plan.md`, section 5) and would stand
/// where these tests read what statistics give.
fn uncounted() -> Choices {
    Choices {
        counts: Some(crate::sql::plan::Counts::Never),
        ..Choices::default()
    }
}

/// `t` (200 rows: `c` = `id % 4`, `d` = `id % 10`, `e` = `id`) with indexes `t_cd` on
/// `(c, d)` and `t_e` on `e`; `p` (200 rows, `c` as `t`'s, `d` = `id % 100`) with `p_c` on
/// `c` before `p_d` on `d`; `bare` (30 rows) with none; `o` (400 rows: `a` = `id % 4`, `b` = `id`) with
/// `o_ab` on `(a, b)`; and `u` (5 rows, `a` = `b` = `id`). Every table is shorter than
/// `COUNTED_ROWS`, but an INTEGER index's count is within their lengths by its price
/// (`docs/sql-heuristics-plan.md`, section 5), so the tests that read what statistics give
/// count nothing ([`uncounted`]).
fn tables(name: &str) -> (impl Sized, impl Sized, Db<Sim>, Tx<Sim>) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    let rows = |n: u64, f: &dyn Fn(u64) -> String| -> String {
        (1..=n).map(f).collect::<Vec<_>>().join(", ")
    };
    for text in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, c INTEGER, d INTEGER, e INTEGER)".to_string(),
        "CREATE INDEX t_cd ON t (c, d)".to_string(),
        "CREATE INDEX t_e ON t (e)".to_string(),
        format!(
            "INSERT INTO t VALUES {}",
            rows(200, &|i| format!("({i}, {}, {}, {i})", i % 4, i % 10))
        ),
        "CREATE TABLE p (id INTEGER PRIMARY KEY, c INTEGER, d INTEGER)".to_string(),
        "CREATE INDEX p_c ON p (c)".to_string(),
        "CREATE INDEX p_d ON p (d)".to_string(),
        format!(
            "INSERT INTO p VALUES {}",
            rows(200, &|i| format!("({i}, {}, {})", i % 4, i % 100))
        ),
        "CREATE TABLE bare (k INTEGER)".to_string(),
        format!(
            "INSERT INTO bare VALUES {}",
            rows(30, &|i| format!("({i})"))
        ),
        "CREATE TABLE o (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER)".to_string(),
        "CREATE INDEX o_ab ON o (a, b)".to_string(),
        format!(
            "INSERT INTO o VALUES {}",
            rows(400, &|i| format!("({i}, {}, {i})", i % 4))
        ),
        "CREATE TABLE u (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER)".to_string(),
        format!(
            "INSERT INTO u VALUES {}",
            rows(5, &|i| format!("({i}, {i}, {i})"))
        ),
    ] {
        run(&mut tx, &text).unwrap();
    }
    tx.commit().unwrap();
    let tx = db.begin().unwrap();
    (c, engine, db, tx)
}

/// `t`'s statistics as an analysis finds them: 200 rows; `t_pkey` 200 values; `t_cd` 4
/// values of `c` and 20 of `(c, d)`; `t_e` 200.
fn t_analysed() -> Statistics {
    Statistics::given(
        200,
        &[("t_pkey", &[200]), ("t_cd", &[4, 20]), ("t_e", &[200])],
    )
}

#[test]
fn an_analysis_gives_the_statistics_a_test_gives() {
    let (_c, _magoi, db, _tx) = tables("sql_statistics_found");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "ANALYZE t").unwrap();
    let t = tx.table("t").unwrap().unwrap();
    assert_eq!(tx.statistics(&t).unwrap(), Some(t_analysed()));
}

/// Section 8's second row: a read of constants on an analysed table takes the rows a value
/// of the columns its ranges hold to points, `R / V(i, k)`, and with a bound on the next
/// column that times the bound's share; not analysed, the shares as before. Read 100 for
/// the search and 64 a row by id, at most the table's 200.
#[test]
fn a_read_of_constants_takes_the_rows_a_value() {
    let (_c, _magoi, _db, tx) = tables("sql_statistics_rows_a_value");
    let analysed = given(vec![Some(t_analysed())]);
    let none = uncounted();
    // One point of `c`: 200 / 4 = 50 rows, where the guess is a tenth of the rows a value,
    // 200 / 20 = 10.
    let one = "SELECT * FROM t WHERE c = 1";
    assert_eq!(
        estimates(&tx, one, &analysed)[0],
        "estimate: 50 rows read (statistics), 50 kept, cost 216"
    );
    assert_eq!(
        estimates(&tx, one, &none)[0],
        "estimate: 10 rows read (guessed), 10 kept, cost 212"
    );
    // Two points, `(c, d)`: 200 / 20 = 10 rows (the guess: 200 / 20 / 20, a half).
    let two = "SELECT * FROM t WHERE c = 1 AND d = 1";
    assert_eq!(
        estimates(&tx, two, &analysed)[0],
        "estimate: 10 rows read (statistics), 10 kept, cost 380"
    );
    assert_eq!(
        estimates(&tx, two, &none)[0],
        "estimate: 1 rows read (guessed), 1 kept, cost 156"
    );
    // A bound on the next column: 50 rows a value of `c`, a quarter of them, 12.5.
    let bound = "SELECT * FROM t WHERE c = 1 AND d > 5";
    assert_eq!(
        estimates(&tx, bound, &analysed)[0],
        "estimate: 13 rows read (statistics), 13 kept, cost 381"
    );
    // A bound on the column with points cuts the points met, 2 and 3, and is weighed no
    // more: two ranges of 50 rows, as `c IN (2, 3)` reads them. One on the next column
    // still weighs a quarter of them, 25.
    for text in [
        "SELECT * FROM t WHERE c IN (1, 2, 3) AND c > 1",
        "SELECT * FROM t WHERE c IN (2, 3)",
    ] {
        assert_eq!(
            estimates(&tx, text, &analysed)[0],
            "estimate: 100 rows read (statistics), 100 kept, cost 232",
            "{text}"
        );
    }
    let both = "SELECT * FROM t WHERE c IN (1, 2, 3) AND c > 1 AND d > 5";
    assert_eq!(
        estimates(&tx, both, &analysed)[0],
        "estimate: 25 rows read (statistics), 25 kept, cost 561"
    );
    // Two points of `c`, each a range: 100 rows; and what the read leaves weighs as before,
    // a conjunct no index answers a half.
    let two_ranges = "SELECT * FROM t WHERE c IN (1, 2) AND id + 0 = 7";
    assert_eq!(
        estimates(&tx, two_ranges, &analysed)[0],
        "estimate: 100 rows read (statistics), 50 kept, cost 232"
    );
}

/// Section 8's first row: a column an index starts with has the table's length over that
/// index's rows a value, as analysed; a grouping by it gives that many groups. And the
/// fourth: a table with no index is as long as its statistics say.
#[test]
fn the_values_of_a_column_and_a_table_with_no_index() {
    let (_c, _magoi, _db, tx) = tables("sql_statistics_values");
    let group = "SELECT c, count(*) FROM t GROUP BY c";
    let analysed = given(vec![Some(t_analysed())]);
    // 200 rows over 50 rows a value: 4 groups kept, where a tenth of the rows is 20.
    assert_eq!(
        estimates(&tx, group, &analysed),
        ["estimate: 200 rows read (guessed), 4 kept, cost 200"]
    );
    assert_eq!(
        estimates(&tx, group, &Choices::default()),
        ["estimate: 200 rows read (guessed), 20 kept, cost 200"]
    );
    let bare = "SELECT * FROM bare";
    let thirty = given(vec![Some(Statistics::given(30, &[]))]);
    assert_eq!(
        estimates(&tx, bare, &thirty)[0],
        "estimate: 30 rows read (guessed), 30 kept, cost 30"
    );
    assert_eq!(
        estimates(&tx, bare, &Choices::default())[0],
        "estimate: 1000 rows read (guessed), 1000 kept, cost 1000"
    );
}

/// A table grown since its analysis keeps its rows a value, not its number of values
/// (assumption 3): `t`, analysed at 50 rows of 4 values of `c`, now 200 long, is taken to
/// have 12.5 rows a value still, and so 16 values.
#[test]
fn a_grown_table_keeps_its_rows_a_value() {
    let (_c, _magoi, _db, tx) = tables("sql_statistics_grown");
    let small = Statistics::given(50, &[("t_pkey", &[50]), ("t_cd", &[4, 20]), ("t_e", &[50])]);
    let grown = given(vec![Some(small)]);
    let group = "SELECT c, count(*) FROM t GROUP BY c";
    assert_eq!(
        estimates(&tx, group, &grown),
        ["estimate: 200 rows read (guessed), 16 kept, cost 200"]
    );
    assert_eq!(
        estimates(&tx, "SELECT * FROM t WHERE c = 1", &grown)[0],
        "estimate: 13 rows read (statistics), 13 kept, cost 213"
    );
}

/// A count stands where a candidate is counted, the table analysed or not: `c = 1` holds
/// 50 rows of `t`, where statistics that gave `c` 2 values would say 100.
#[test]
fn a_count_stands_beside_statistics() {
    let (_c, _magoi, _db, tx) = tables("sql_statistics_count");
    let two = Statistics::given(
        200,
        &[("t_pkey", &[200]), ("t_cd", &[2, 20]), ("t_e", &[200])],
    );
    let counted = Choices {
        counts: Some(crate::sql::plan::Counts::Always),
        ..given(vec![Some(two.clone())])
    };
    let text = "SELECT * FROM t WHERE c = 1";
    assert_eq!(
        estimates(&tx, text, &counted)[0],
        "estimate: 50 rows read (counted), 50 kept, cost 216"
    );
    assert_eq!(
        estimates(&tx, text, &given(vec![Some(two)]))[0],
        "estimate: 100 rows read (statistics), 100 kept, cost 221"
    );
}

/// The pick of an analysed table is by cost, counted or not (assumption 8): of `p_c` and
/// `p_d`, of one point each, the rule takes the first, `p_c`; by its statistics `p_d`
/// reads 2 rows where `p_c` reads 50. Not analysed, the rule's where nothing is counted;
/// as chosen, counted, `p_d` by its count (`docs/sql-heuristics-plan.md`, section 5: a plan
/// its step 4 moved, the rule's `p_c` before).
#[test]
fn an_analysed_short_table_is_picked_by_cost() {
    let (_c, _magoi, _db, tx) = tables("sql_statistics_pick");
    let text = "SELECT * FROM p WHERE c = 1 AND d = 3";
    let p = Statistics::given(200, &[("p_pkey", &[200]), ("p_c", &[4]), ("p_d", &[100])]);
    let index = |choices: &Choices| {
        let plan = super::support::plan_with(&tx, &format!("EXPLAIN {text}"), choices);
        (plan.to_string().lines())
            .find(|l| l.trim_start().starts_with("index "))
            .unwrap()
            .trim()
            .to_string()
    };
    assert_eq!(index(&given(vec![Some(p)])), "index p_d: d = 3");
    assert_eq!(index(&uncounted()), "index p_c: c = 1");
    assert_eq!(index(&Choices::default()), "index p_d: d = 3");
}

/// Section 8's third row: a lookup whose points are outer columns keeps the weights, no
/// more than the rows a value of its points' columns. `o`'s lookup on `(a, b)` weighs a
/// quarter (`o.a`'s 4 values, analysed) times a 40th (`o.b`'s, a tenth of 400): 2.5 rows,
/// where 400 rows over 400 values of `(a, b)` give 1 (not analysed, `o.a`'s 40 values
/// guessed give a quarter of a row); on `a` alone for `u.id`, a fifth of 400 (`u.id`'s 5
/// values) is 80, fewer than the 100 rows a value of `a`.
#[test]
fn a_lookup_keeps_the_lesser_of_its_weights_and_its_rows_a_value() {
    let (_c, _magoi, _db, tx) = tables("sql_statistics_lookup");
    let o = Statistics::given(400, &[("o_pkey", &[400]), ("o_ab", &[4, 400])]);
    // An order and reads given estimate the lengths given.
    let lookups = |statistics: Option<Statistics>| Choices {
        order: LoopOrder::Given(vec![0, 1]),
        reads: Reads::Lookups,
        lengths: Some(vec![5, 400]),
        statistics: Some(Analysed::Given(vec![None, statistics])),
        ..Choices::default()
    };
    let two = "SELECT * FROM u JOIN o ON o.a = u.a AND o.b = u.b";
    let lines = estimates(&tx, two, &lookups(Some(o.clone())));
    assert_eq!(
        lines[1], "estimate: for 5 outer rows, 1 rows read each (statistics), 1 kept, cost 820",
        "{lines:?}"
    );
    let lines = estimates(&tx, two, &lookups(None));
    assert_eq!(
        lines[1], "estimate: for 5 outer rows, 1 rows read each (guessed), 1 kept, cost 580",
        "{lines:?}"
    );
    let one = "SELECT * FROM u JOIN o ON o.a = u.id";
    let lines = estimates(&tx, one, &lookups(Some(o)));
    assert_eq!(
        lines[1], "estimate: for 5 outer rows, 80 rows read each (guessed), 80 kept, cost 2500",
        "{lines:?}"
    );
}

/// What a plan reads (section 8): a table's statistics beside its length, where the gather
/// reads one, and none in the reference or under an order given; a plan of one table of
/// one candidate reads neither.
#[test]
fn what_a_plan_reads() {
    let (_c, _magoi, _db, tx) = tables("sql_statistics_reads");
    let read = |text: &str, choices: &Choices| {
        note::statistics();
        note::lengths();
        super::support::plan_with(&tx, text, choices);
        (note::statistics(), note::lengths())
    };
    let join = "SELECT * FROM t JOIN p ON p.c = t.c";
    assert_eq!(read(join, &Choices::default()), (2, 2));
    let reference = Choices {
        reads: Reads::Held,
        ..Choices::default()
    };
    assert_eq!(read(join, &reference).0, 0);
    let ordered = Choices {
        order: LoopOrder::Given(vec![1, 0]),
        ..Choices::default()
    };
    assert_eq!(read(join, &ordered).0, 0);
    let one = "SELECT * FROM t WHERE c = 1";
    assert_eq!(read(one, &Choices::default()), (0, 0));
    let two = "SELECT * FROM p WHERE c = 1 AND d = 3";
    assert_eq!(read(two, &Choices::default()), (1, 1));
}

/// Through `ANALYZE` and the statistics it keeps, read when the plan is made: a table
/// analysed is estimated by them, one not analysed as before.
#[test]
fn an_analysed_table_is_estimated_by_its_statistics() {
    let (_c, _magoi, db, _tx) = tables("sql_statistics_analysed");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "ANALYZE t").unwrap();
    let none = uncounted();
    assert_eq!(
        estimates(&tx, "SELECT * FROM t WHERE c = 1", &none)[0],
        "estimate: 50 rows read (statistics), 50 kept, cost 216"
    );
    assert_eq!(
        estimates(&tx, "SELECT * FROM p WHERE c = 1", &none)[0],
        "estimate: 10 rows read (guessed), 10 kept, cost 212"
    );
}

/// Section 8's second row for a made read, whose point's value an uncorrelated subquery
/// gives when the read opens: the rows a value of `c`, 50, where the guess is 10; and
/// beside a unique whole key, which keeps its one row a range (`unique`). `bare`'s `max(k)`
/// is the subquery, so that `t`'s read through `t_cd` and `t_pkey` is made; each cost holds
/// its one run, `bare` scanned, 1,000 rows (statistics given are the statement's tables').
#[test]
fn a_made_read_takes_the_rows_a_value() {
    let (_c, _magoi, _db, tx) = tables("sql_statistics_made");
    let analysed = given(vec![Some(t_analysed())]);
    let made = "SELECT * FROM t WHERE c = (SELECT max(k) FROM bare)";
    let line = |choices: &Choices, text: &str| {
        let lines = estimates(&tx, text, choices);
        // The statement's read's line, the last: the subquery's block is written under
        // the line that names it, before it.
        (lines.iter().rev())
            .find(|l| l.contains("rows read"))
            .unwrap_or_else(|| panic!("{lines:?}"))
            .clone()
    };
    assert_eq!(
        line(&analysed, made),
        "estimate: 50 rows read (statistics), 50 kept, cost 1216"
    );
    assert_eq!(
        line(&uncounted(), made),
        "estimate: 10 rows read (guessed), 10 kept, cost 1212"
    );
    let key = "SELECT * FROM t WHERE id = (SELECT max(k) FROM bare)";
    assert_eq!(
        line(&analysed, key),
        "estimate: 1 rows read (unique), 1 kept, cost 1076"
    );
}

/// A made read as a join's later table, held: the rows a value of `c` gathered, 50, held
/// as they stand for the subquery's point, and each outer row given those that
/// `t.d = u.a` keeps of them, a 20th (`t.d`'s values a tenth of 200, no index starting
/// with it): 2.5. Not analysed, 10 rows held and a half kept.
#[test]
fn a_made_read_held_keeps_the_rows_it_gathers() {
    let (_c, _magoi, _db, tx) = tables("sql_statistics_made_held");
    let text = "SELECT * FROM u, t WHERE t.c = (SELECT max(k) FROM bare) AND t.d = u.a";
    let held = |statistics: Option<Statistics>| Choices {
        order: LoopOrder::Given(vec![0, 1]),
        reads: Reads::Chosen,
        lengths: Some(vec![5, 200]),
        statistics: Some(Analysed::Given(vec![None, statistics])),
        ..Choices::default()
    };
    let step = |choices: &Choices| {
        let lines = estimates(&tx, text, choices);
        (lines.iter())
            .find(|l| l.starts_with("estimate: for 5 outer rows"))
            .unwrap_or_else(|| panic!("{lines:?}"))
            .clone()
    };
    assert_eq!(
        step(&held(Some(t_analysed()))),
        "estimate: for 5 outer rows, 50 rows held (statistics), 3 kept, cost 375"
    );
    assert_eq!(
        step(&held(None)),
        "estimate: for 5 outer rows, 10 rows held (guessed), 1 kept, cost 315"
    );
}
