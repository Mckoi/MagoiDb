//! `GROUP BY`, the row a group shows, `HAVING` and the tail of an aggregate query
//! (`docs/sql-aggregates-plan.md`, sections 5 to 10 and 12, `group`): keys of each
//! type, the NULL group and the zeros, a `nocase` key and the spelling shown; the plan's
//! section 7 table row by row; the first row and the row of one `min` or `max`, by a
//! scan and through an index at both factors; `*`; a constant key over no rows; a
//! select item's alias in a key, a `HAVING` and inside a sort key, a column before it;
//! the order of the groups and the tail over them; `HAVING` in each form; and the
//! reads, `create_plan` reading no row and `LIMIT 0` reading none. What a script file
//! can hold of them is in `sqltests/select/group-by.sqltest`.

use super::support::{Sim, assert_invalid, assert_name, at, query, query_with, run, setup_tables};
use crate::model::tables::{Db, Tx, Type, Value};
use crate::sql::exec::{self, note};
use crate::sql::{self, Error, NameError, Params, ResultSet};

/// `users` of the plan's section 7, each row's id its row id, and an index on `city`
/// and one on `joined`, whose order is not the rows'.
fn setup(
    name: &str,
) -> (
    crate::test_support::SimCluster,
    crate::engine::Engine<Sim>,
    Db<Sim>,
) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE users (id INTEGER, name TEXT, city TEXT, joined INTEGER)",
        "INSERT INTO users VALUES (1, 'Ann', 'Leeds', 300), (2, 'Bob', 'Leeds', 100), \
         (3, 'Cy', 'York', 200), (4, 'Dee', 'Leeds', 400)",
        "CREATE INDEX users_city ON users (city)",
        "CREATE INDEX users_joined ON users (joined)",
    ] {
        run(&mut tx, text).unwrap_or_else(|err| panic!("{text}: {err:?}"));
    }
    tx.commit().unwrap();
    (c, engine, db)
}

fn int(i: i64) -> Value {
    Value::Integer(i)
}

fn text(s: &str) -> Value {
    Value::text(s)
}

/// Runs `text` with `factor` in place of `WALK_FACTOR`.
fn run_with(tx: &mut Tx<Sim>, text: &str, factor: u64) -> Result<ResultSet, Error> {
    let prepared = sql::prepare(text).unwrap();
    let plan = sql::create_plan(tx, &prepared, &Params::new())?;
    exec::run_with(tx, plan, factor)
}

/// The plan's `Debug` form.
fn plan(tx: &Tx<Sim>, text: &str) -> String {
    let prepared = sql::prepare(text).unwrap();
    format!(
        "{:?}",
        sql::create_plan(tx, &prepared, &Params::new()).unwrap()
    )
}

/// The plan's section 7 table, row by row, by a scan and through an index at both
/// factors: the same rows in the same order.
#[test]
fn the_row_a_group_shows() {
    let (_c, _magoi, db) = setup("sql_group_shown");
    let mut tx = db.begin().unwrap();
    let cases: [(&str, Vec<Vec<Value>>); 6] = [
        (
            "SELECT city, count(*) FROM users GROUP BY city",
            vec![vec![text("Leeds"), int(3)], vec![text("York"), int(1)]],
        ),
        (
            "SELECT name, count(*) FROM users GROUP BY city",
            vec![vec![text("Ann"), int(3)], vec![text("Cy"), int(1)]],
        ),
        (
            "SELECT name, max(joined) FROM users GROUP BY city",
            vec![vec![text("Dee"), int(400)], vec![text("Cy"), int(200)]],
        ),
        (
            "SELECT name, min(joined), max(joined) FROM users GROUP BY city",
            vec![
                vec![text("Ann"), int(100), int(400)],
                vec![text("Cy"), int(200), int(200)],
            ],
        ),
        (
            "SELECT *, count(*) FROM users",
            vec![vec![int(1), text("Ann"), text("Leeds"), int(300), int(4)]],
        ),
        (
            "SELECT name, count(*) FROM users WHERE joined > 999",
            vec![vec![Value::Null, int(0)]],
        ),
    ];
    for (query_text, want) in &cases {
        assert_eq!(&query(&mut tx, query_text), want, "{query_text}");
        // Through the index on `city` or `joined`, at both factors.
        for filter in ["city >= 'A'", "joined >= 0", "joined > 999"] {
            let narrowed = if query_text.contains("WHERE") {
                query_text.to_string()
            } else if let Some(at) = query_text.find(" GROUP BY") {
                format!("{} WHERE {filter}{}", &query_text[..at], &query_text[at..])
            } else {
                format!("{query_text} WHERE {filter}")
            };
            let scanned = query(
                &mut tx,
                &narrowed.replace(filter, &format!("({filter}) OR FALSE")),
            );
            for factor in [0, u64::MAX] {
                let got = run_with(&mut tx, &narrowed, factor).unwrap();
                assert_eq!(got.rows(), scanned.as_slice(), "{narrowed} at {factor}");
            }
            assert!(plan(&tx, &narrowed).contains("ids: Sorted") || narrowed == *query_text);
        }
    }
}

/// The row of one `min` or `max`: of ties the first read, of NULLs alone the first
/// row; `count` beside it; a second one anywhere, or the same one twice, shows the
/// first row; an alias names one without a second.
#[test]
fn the_row_of_one_min_or_max() {
    let (_c, _magoi, db) = setup("sql_group_extreme");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "INSERT INTO users VALUES (6, 'Fay', 'York', 200), (5, 'Eve', 'Hull', NULL), (7, 'Gus', 'Hull', NULL)").unwrap();
    let cases: [(&str, Vec<Vec<Value>>); 7] = [
        // Of ties the first read: Cy (3) before Fay (6).
        (
            "SELECT city, name, max(joined) FROM users GROUP BY city",
            vec![
                vec![text("Hull"), text("Eve"), Value::Null],
                vec![text("Leeds"), text("Dee"), int(400)],
                vec![text("York"), text("Cy"), int(200)],
            ],
        ),
        (
            "SELECT name, count(*), min(joined) FROM users GROUP BY city",
            vec![
                vec![text("Eve"), int(2), Value::Null],
                vec![text("Bob"), int(3), int(100)],
                vec![text("Cy"), int(2), int(200)],
            ],
        ),
        // A second in the `HAVING`: the first row.
        (
            "SELECT name, max(joined) FROM users GROUP BY city HAVING min(joined) > 0",
            vec![vec![text("Ann"), int(400)], vec![text("Cy"), int(200)]],
        ),
        // A second in a sort key.
        (
            "SELECT name, max(joined) FROM users GROUP BY city ORDER BY min(joined)",
            vec![
                vec![text("Eve"), Value::Null],
                vec![text("Ann"), int(400)],
                vec![text("Cy"), int(200)],
            ],
        ),
        // The same one twice is two.
        (
            "SELECT name, max(joined) FROM users GROUP BY city HAVING max(joined) > 0",
            vec![vec![text("Ann"), int(400)], vec![text("Cy"), int(200)]],
        ),
        // An alias names it once.
        (
            "SELECT name, max(joined) AS m FROM users GROUP BY city HAVING m > 0",
            vec![vec![text("Dee"), int(400)], vec![text("Cy"), int(200)]],
        ),
        // In the `HAVING` alone.
        (
            "SELECT name FROM users GROUP BY city HAVING max(joined) > 300",
            vec![vec![text("Dee")]],
        ),
    ];
    for (query_text, want) in &cases {
        assert_eq!(&query(&mut tx, query_text), want, "{query_text}");
    }
    // A `DISTINCT` inside the `max` changes nothing.
    assert_eq!(
        query(
            &mut tx,
            "SELECT name, max(DISTINCT joined) FROM users WHERE city = 'Leeds'"
        ),
        vec![vec![text("Dee"), int(400)]]
    );
}

/// A key of each type, the NULL group, the zeros, a `nocase` key and the spelling
/// shown, an expression and a constant as a key, several keys, and no aggregate.
#[test]
fn the_keys() {
    let (_c, _magoi, db) = setup("sql_group_keys");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "CREATE TABLE k (id INTEGER, i INTEGER, r REAL, s TEXT, n TEXT COLLATE nocase, b BLOB, o BOOLEAN)",
    )
    .unwrap();
    run(
        &mut tx,
        "INSERT INTO k VALUES (1, 1, 0.0, 'a', 'ANN', x'01', TRUE), (2, NULL, -0.0, 'A', 'Ann', x'01', NULL), \
         (3, 1, 0.0, NULL, 'bob', NULL, FALSE), (4, NULL, NULL, 'a', 'ann', x'', TRUE)",
    )
    .unwrap();
    let count = |tx: &mut Tx<Sim>, key: &str| -> Vec<Vec<Value>> {
        query(
            tx,
            &format!("SELECT {key}, count(*), min(id) FROM k GROUP BY {key}"),
        )
    };
    assert_eq!(
        count(&mut tx, "i"),
        vec![
            vec![Value::Null, int(2), int(2)],
            vec![int(1), int(2), int(1)]
        ]
    );
    // `-0.0` and `0.0` are two groups.
    let reals = count(&mut tx, "r");
    assert_eq!(reals.len(), 3, "{reals:?}");
    assert!(matches!(reals[1][0], Value::Real(r) if r == 0.0 && r.is_sign_negative()));
    assert_eq!(
        count(&mut tx, "s"),
        vec![
            vec![Value::Null, int(1), int(3)],
            vec![text("A"), int(1), int(2)],
            vec![text("a"), int(2), int(1)]
        ]
    );
    // `nocase`: one group, the spelling of its first row.
    assert_eq!(
        count(&mut tx, "n"),
        vec![
            vec![text("ANN"), int(3), int(1)],
            vec![text("bob"), int(1), int(3)]
        ]
    );
    assert_eq!(
        count(&mut tx, "s COLLATE nocase"),
        vec![
            vec![Value::Null, int(1), int(3)],
            vec![text("a"), int(3), int(1)]
        ]
    );
    assert_eq!(count(&mut tx, "b").len(), 3);
    assert_eq!(
        count(&mut tx, "o"),
        vec![
            vec![Value::Null, int(1), int(2)],
            vec![Value::Boolean(false), int(1), int(3)],
            vec![Value::Boolean(true), int(2), int(1)]
        ]
    );
    assert_eq!(
        count(&mut tx, "id / 3"),
        vec![vec![int(0), int(2), int(1)], vec![int(1), int(2), int(3)]]
    );
    assert_eq!(
        query(&mut tx, "SELECT i, o, count(*) FROM k GROUP BY i, o"),
        vec![
            vec![Value::Null, Value::Null, int(1)],
            vec![Value::Null, Value::Boolean(true), int(1)],
            vec![int(1), Value::Boolean(false), int(1)],
            vec![int(1), Value::Boolean(true), int(1)]
        ]
    );
    // No aggregate: one row a group.
    assert_eq!(
        query(&mut tx, "SELECT o FROM k GROUP BY o"),
        vec![
            vec![Value::Null],
            vec![Value::Boolean(false)],
            vec![Value::Boolean(true)]
        ]
    );
    // A constant key divides nothing; over no rows it gives none, where no key gives
    // one group.
    assert_eq!(
        query(&mut tx, "SELECT count(*) FROM k GROUP BY 'x'"),
        vec![vec![int(4)]]
    );
    assert!(query(&mut tx, "SELECT count(*) FROM k WHERE FALSE GROUP BY 'x'").is_empty());
    assert!(query(&mut tx, "SELECT count(*) FROM k WHERE FALSE GROUP BY i").is_empty());
    assert_eq!(
        query(&mut tx, "SELECT count(*) FROM k WHERE FALSE"),
        vec![vec![int(0)]]
    );
    // `*` and `t.*` are the shown row's columns.
    assert_eq!(
        query(&mut tx, "SELECT x.*, count(*) FROM k x GROUP BY o HAVING o")[0][..2],
        [int(1), int(1)]
    );
}

/// A select item's alias in a key, a `HAVING` and a sort key: a column of its name
/// first; one of an aggregate refused in a key and inside an aggregate; a parameter of
/// the item bound once.
#[test]
fn aliases() {
    let (_c, _magoi, db) = setup("sql_group_aliases");
    let mut tx = db.begin().unwrap();
    // In a key, alone and inside a larger one.
    assert_eq!(
        query(
            &mut tx,
            "SELECT joined / 200 AS d, count(*) FROM users GROUP BY d"
        ),
        vec![
            vec![int(0), int(1)],
            vec![int(1), int(2)],
            vec![int(2), int(1)]
        ]
    );
    assert_eq!(
        query(
            &mut tx,
            "SELECT joined / 200 AS d, count(*) FROM users GROUP BY d + 1 ORDER BY d DESC"
        ),
        vec![
            vec![int(2), int(1)],
            vec![int(1), int(2)],
            vec![int(0), int(1)]
        ]
    );
    // A column before an alias of its name: `GROUP BY city` groups by the column.
    assert_eq!(
        query(
            &mut tx,
            "SELECT name AS city, count(*) FROM users GROUP BY city"
        ),
        vec![vec![text("Ann"), int(3)], vec![text("Cy"), int(1)]]
    );
    // In a `HAVING`, and inside an aggregate's argument there; a column first.
    assert_eq!(
        query(
            &mut tx,
            "SELECT city, count(*) AS n FROM users GROUP BY city HAVING n > 1"
        ),
        vec![vec![text("Leeds"), int(3)]]
    );
    assert_eq!(
        query(
            &mut tx,
            "SELECT city, joined AS j FROM users GROUP BY city HAVING sum(j) > 500"
        ),
        vec![vec![text("Leeds"), int(300)]]
    );
    assert_eq!(
        query(
            &mut tx,
            "SELECT city, id AS joined FROM users GROUP BY city HAVING max(joined) = 400"
        ),
        vec![vec![text("Leeds"), int(4)]]
    );
    // Inside a sort key's expression: the alias, after a column; as the whole key, the
    // alias first.
    assert_eq!(
        query(
            &mut tx,
            "SELECT city, count(*) AS n FROM users GROUP BY city ORDER BY -n"
        ),
        vec![vec![text("Leeds"), int(3)], vec![text("York"), int(1)]]
    );
    assert_eq!(
        query(
            &mut tx,
            "SELECT id, joined AS id FROM users ORDER BY id + 0 LIMIT 2"
        ),
        vec![vec![int(1), int(300)], vec![int(2), int(100)]]
    );
    assert_eq!(
        query(
            &mut tx,
            "SELECT id, joined AS id FROM users ORDER BY id LIMIT 2"
        ),
        vec![vec![int(2), int(100)], vec![int(3), int(200)]]
    );
    // Two aliases that match: `Ambiguous`, by the rule of names (an exact spelling
    // first, so `x` takes the one of `x` and `X`).
    let t = "SELECT city AS x, name AS x FROM users GROUP BY x";
    assert_name(run(&mut tx, t), NameError::Ambiguous, "x", at(t, "x"));
    let t = "SELECT city AS x, name AS X FROM users GROUP BY x";
    assert_eq!(query(&mut tx, t).len(), 2);
    let t = "SELECT city AS ab, name AS AB FROM users GROUP BY Ab + 0";
    assert_name(run(&mut tx, t), NameError::Ambiguous, "Ab", at(t, "Ab"));
    // An alias of an aggregate in a key, and inside an aggregate's argument.
    let t = "SELECT count(*) AS n FROM users GROUP BY n";
    assert_invalid(
        run(&mut tx, t),
        "an aggregate function outside a select item, `HAVING` and `ORDER BY`",
        at(t, "n"),
    );
    let t = "SELECT count(*) AS n FROM users GROUP BY city HAVING sum(n) > 1";
    assert_invalid(
        run(&mut tx, t),
        "an aggregate function inside an aggregate function",
        sql::Span::new(at(t, "n)").start, at(t, "n)").start + 1),
    );
    // A name that is neither.
    let t = "SELECT city FROM users GROUP BY nope";
    assert_name(run(&mut tx, t), NameError::NoColumn, "nope", at(t, "nope"));
    // A `WHERE` finds an alias too, after a column (`docs/sql-subqueries-plan.md`,
    // section 5): the same rows as the item written out.
    let t = "SELECT city AS c FROM users WHERE c = 'York' GROUP BY c";
    let written = "SELECT city AS c FROM users WHERE city = 'York' GROUP BY c";
    assert_eq!(query(&mut tx, t), query(&mut tx, written));
    assert_eq!(query(&mut tx, t).len(), 1);
    // A bare `?` in an aliased item takes one number, however often it is named.
    let params = Params::positional([int(200), int(1)]);
    assert_eq!(
        query_with(
            &mut tx,
            "SELECT joined / ? AS d, count(*) FROM users GROUP BY d HAVING d > 0 AND count(*) >= ? ORDER BY d",
            &params,
        ),
        vec![vec![int(1), int(2)], vec![int(2), int(1)]]
    );
}

/// The order of the groups, and the tail over them: a sort key that is a key, an
/// aggregate, an alias, a column of the shown row; ties in the keys' order; a window.
#[test]
fn the_tail() {
    let (_c, _magoi, db) = setup("sql_group_tail");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "INSERT INTO users VALUES (5, 'Eve', 'Hull', 50), (6, 'Fay', 'Bath', 600)",
    )
    .unwrap();
    let q = |tx: &mut Tx<Sim>, tail: &str| -> Vec<Vec<Value>> {
        query(
            tx,
            &format!("SELECT city, count(*) AS n, max(joined) FROM users GROUP BY city {tail}"),
        )
    };
    let cities =
        |rows: Vec<Vec<Value>>| -> Vec<Value> { rows.into_iter().map(|r| r[0].clone()).collect() };
    // With no `ORDER BY`, the keys' order.
    assert_eq!(
        cities(q(&mut tx, "")),
        ["Bath", "Hull", "Leeds", "York"].map(text)
    );
    assert_eq!(
        cities(q(&mut tx, "LIMIT 2 OFFSET 1")),
        ["Hull", "Leeds"].map(text)
    );
    assert_eq!(
        cities(q(&mut tx, "ORDER BY city DESC")),
        ["York", "Leeds", "Hull", "Bath"].map(text)
    );
    // Ties in the keys' order: three groups of one.
    assert_eq!(
        cities(q(&mut tx, "ORDER BY count(*) DESC")),
        ["Leeds", "Bath", "Hull", "York"].map(text)
    );
    assert_eq!(
        cities(q(&mut tx, "ORDER BY n DESC LIMIT 2")),
        ["Leeds", "Bath"].map(text)
    );
    assert_eq!(
        cities(q(&mut tx, "ORDER BY max(joined) - min(joined), city DESC")),
        ["York", "Hull", "Bath", "Leeds"].map(text)
    );
    // A column of the shown row: the max's row's name, Cy, Dee, Eve and Fay.
    assert_eq!(
        cities(q(&mut tx, "ORDER BY name")),
        ["York", "Leeds", "Hull", "Bath"].map(text)
    );
    // `LIMIT 0` gives no row, with no `GROUP BY` too, and reads nothing.
    note::take();
    assert!(q(&mut tx, "LIMIT 0").is_empty());
    assert!(query(&mut tx, "SELECT count(*) FROM users LIMIT 0").is_empty());
    assert_eq!(note::take(), (0, 0));
    // A `LIMIT` does not stop the read: a `sum`, which no index answers.
    let all = query(&mut tx, "SELECT sum(joined) FROM users");
    note::take();
    assert_eq!(query(&mut tx, "SELECT sum(joined) FROM users LIMIT 1"), all);
    assert_eq!(note::take(), (0, 6));
    // A count answered from an index's length reads no row (`docs/sql-new-reads-plan.md`,
    // section 9).
    assert_eq!(
        query(&mut tx, "SELECT count(*) FROM users LIMIT 1"),
        vec![vec![int(6)]]
    );
    assert_eq!(note::take(), (0, 0));
}

/// `HAVING`: TRUE kept, FALSE and NULL dropped; with no `GROUP BY` one row or none; a
/// column of the shown row; its type; refused on a query that groups nothing.
#[test]
fn having() {
    let (_c, _magoi, db) = setup("sql_group_having");
    let mut tx = db.begin().unwrap();
    let cities = |tx: &mut Tx<Sim>, having: &str| -> Vec<Vec<Value>> {
        query(
            tx,
            &format!("SELECT city FROM users GROUP BY city HAVING {having}"),
        )
    };
    assert_eq!(cities(&mut tx, "count(*) > 1"), vec![vec![text("Leeds")]]);
    assert_eq!(cities(&mut tx, "NULL"), Vec::<Vec<Value>>::new());
    assert_eq!(cities(&mut tx, "max(joined) > 999 IS NOT TRUE").len(), 2);
    assert_eq!(cities(&mut tx, "sum(NULL) > 1"), Vec::<Vec<Value>>::new());
    assert_eq!(cities(&mut tx, "name > 'B'"), vec![vec![text("York")]]);
    assert_eq!(cities(&mut tx, "city = 'Leeds'"), vec![vec![text("Leeds")]]);
    assert_eq!(
        query(&mut tx, "SELECT count(*) FROM users HAVING count(*) > 3"),
        vec![vec![int(4)]]
    );
    assert!(query(&mut tx, "SELECT count(*) FROM users HAVING count(*) > 4").is_empty());
    let t = "SELECT city FROM users GROUP BY city HAVING count(*)";
    match run(&mut tx, t).unwrap_err() {
        Error::Type { what, found, span } => {
            assert_eq!(
                (what, found, span),
                (
                    "`HAVING` takes a BOOLEAN",
                    vec![Some(Type::Integer)],
                    at(t, "count(*)")
                )
            );
        }
        err => panic!("{err:?}"),
    }
    for t in [
        "SELECT city FROM users HAVING TRUE",
        "SELECT city FROM users HAVING count(*) > 1",
    ] {
        let having = &t[t.find("HAVING ").unwrap() + 7..];
        assert_invalid(
            run(&mut tx, t),
            "`HAVING` in a query with no `GROUP BY` and no aggregate in its select items",
            at(t, having),
        );
    }
    // An aggregate in a plain query's `ORDER BY` does not make it an aggregate query.
    let t = "SELECT city FROM users ORDER BY max(joined)";
    assert_invalid(
        run(&mut tx, t),
        "an aggregate function in the `ORDER BY` of a query that groups nothing",
        at(t, "max(joined)"),
    );
}

/// The read: an aggregate query's `WHERE` through its index, `ids: Sorted`; a scan
/// with keys and a `LIMIT` an index holds the order of stays a scan; `create_plan`
/// reads no row.
#[test]
fn the_read() {
    let (_c, _magoi, db) = setup("sql_group_read");
    let mut tx = db.begin().unwrap();
    let debug = plan(
        &tx,
        "SELECT city, count(*) FROM users WHERE joined > 100 GROUP BY city",
    );
    assert!(
        debug.contains("access: Index { index: \"users_joined\""),
        "{debug}"
    );
    assert!(debug.contains("ids: Sorted"), "{debug}");
    assert!(debug.contains("group: Some(Group { keys: [Key { value: Column(2), collation: Some(\"binary\"), descending: false }]"), "{debug}");
    let debug = plan(
        &tx,
        "SELECT city, count(*) FROM users GROUP BY city ORDER BY city LIMIT 1",
    );
    assert!(debug.contains("access: Scan"), "{debug}");
    let debug = plan(&tx, "SELECT DISTINCT city FROM users ORDER BY city LIMIT 1");
    assert!(debug.contains("access: Scan"), "{debug}");
    assert!(
        debug.ends_with("group: None, distinct: Some([Some(\"binary\")]), estimate: NONE }"),
        "{debug}"
    );
    // The aggregates after the columns, the one `max` shown.
    let debug = plan(&tx, "SELECT name, count(*), max(joined) FROM users");
    assert!(
        debug.contains(
            "output: [Output { name: \"name\", ty: Some(Text), value: Column(1) }, \
        Output { name: \"count(*)\", ty: Some(Integer), value: Column(4) }, \
        Output { name: \"max(joined)\", ty: Some(Integer), value: Column(5) }]"
        ),
        "{debug}"
    );
    assert!(debug.contains("shown: Some(1)"), "{debug}");
    note::take();
    for text in [
        "SELECT city, count(*) FROM users WHERE joined > 100 GROUP BY city HAVING n > 1 ORDER BY n",
        "SELECT DISTINCT city FROM users ORDER BY name",
    ] {
        let prepared = sql::prepare(text).unwrap();
        let _ = sql::create_plan(&tx, &prepared, &Params::new());
    }
    assert_eq!(note::take(), (0, 0));
    // Through the index, by id and by a walk, the scan's rows.
    let text = "SELECT city, name, count(*), sum(joined) FROM users WHERE joined > 0 GROUP BY city ORDER BY count(*) DESC, city LIMIT 3";
    let scanned = query(&mut tx, &text.replace("joined > 0", "joined > 0 OR FALSE"));
    for factor in [0, u64::MAX] {
        assert_eq!(
            run_with(&mut tx, text, factor).unwrap().rows(),
            scanned.as_slice()
        );
    }
}

/// Which error a statement raises (the plan's section 12): the first row read's, and in
/// a row the first expression in the executor's order: its `WHERE`, then its keys, then
/// its aggregates' arguments; for a plain `SELECT DISTINCT`, its `WHERE`, its outputs,
/// then a new result row's sort keys. So an earlier row's key or argument fails before a
/// later row's `WHERE`.
#[test]
fn the_error_of_the_first_row_read() {
    let (_c, _magoi, db) = setup("sql_group_errors");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE e (id INTEGER, a INTEGER, b INTEGER)").unwrap();
    run(&mut tx, "INSERT INTO e VALUES (1, 0, 1), (2, 1, 0)").unwrap();
    for (text, part) in [
        (
            "SELECT count(*) FROM e WHERE 10 / b > 0 GROUP BY 10 / a",
            "10 / a",
        ),
        ("SELECT sum(10 / a) FROM e WHERE 10 / b > 0", "10 / a"),
        (
            "SELECT sum(10 / a) FROM e GROUP BY 10 / (a + 0)",
            "10 / (a + 0)",
        ),
        (
            "SELECT DISTINCT a FROM e WHERE 10 / b > 0 ORDER BY 10 / a",
            "10 / a",
        ),
        (
            "SELECT DISTINCT 10 / a FROM e WHERE 10 / b > 0 ORDER BY 10 / (a - 1)",
            "10 / a",
        ),
    ] {
        match run(&mut tx, text) {
            Err(Error::Evaluation { what, span }) => {
                assert_eq!((what, span), ("division by zero", at(text, part)), "{text}");
            }
            other => panic!("{text}: {other:?}"),
        }
    }
}

/// A grouping over a join (`docs/sql-joins-plan.md`, section 13): the group row the
/// joined row's columns, then the aggregates; a group's first row its first in the
/// loops' order, or the row of its one `max`; `HAVING`, sort keys and a window over the
/// groups.
#[test]
fn a_grouping_over_a_join() {
    let (_c, _magoi, db) = setup_tables("sql_group_join");
    let mut tx = db.begin().unwrap();
    super::joins::abc(&mut tx);
    let int = Value::Integer;
    // `CROSS JOIN` holds the order: each group's first row is its first of `b`.
    let text = "SELECT a.id, b.id, count(*) FROM a CROSS JOIN b WHERE b.a_id = a.id GROUP BY a.id";
    assert_eq!(
        query(&mut tx, text),
        [[int(1), int(1), int(2)], [int(2), int(3), int(1)]]
    );
    let text = "SELECT a.id, b.id, max(b.y) FROM a JOIN b ON b.a_id = a.id GROUP BY a.id";
    assert_eq!(
        query(&mut tx, text),
        [[int(1), int(2), int(200)], [int(2), int(3), int(300)]]
    );
    let text = "SELECT a.x, sum(c.z) FROM a JOIN b ON b.a_id = a.id LEFT JOIN c ON c.b_id = b.id \
        GROUP BY a.x HAVING count(*) > 1 ORDER BY a.x DESC LIMIT 1";
    assert_eq!(query(&mut tx, text), [[int(10), int(7)]]);
    let text = "SELECT b.a_id AS k, count(*) FROM a RIGHT JOIN b ON b.a_id = a.id GROUP BY k \
        ORDER BY count(*) DESC, k";
    assert_eq!(
        query(&mut tx, text),
        [[int(1), int(2)], [Value::Null, int(1)], [int(2), int(1)]]
    );
}

/// A `HAVING` on a key (`docs/sql-conditions-plan.md`, section 10) moves to the `WHERE`:
/// read through the key's index, its groups the same; and a statement whose other groups'
/// aggregates fail runs, since their rows are never read (section 12), where the
/// reference, which reads every row, fails.
#[test]
fn a_having_on_a_key_moves() {
    let (_c, _magoi, db) = setup("sql_group_having_moves");
    let mut tx = db.begin().unwrap();
    let text = "SELECT city, sum(joined) FROM users GROUP BY city HAVING city = 'York'";
    let prepared = sql::prepare(text).unwrap();
    let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
    let debug = format!("{plan:?}");
    assert!(
        debug.contains("index: \"users_city\"") && debug.contains("having: None"),
        "{debug}"
    );
    assert_eq!(
        query(&mut tx, text),
        vec![vec![Value::text("York"), int(200)]]
    );
    // Bob's `joined` is 100, in Leeds.
    let text = "SELECT city, sum(1 / (joined - 100)) FROM users GROUP BY city HAVING city = 'York'";
    assert_eq!(
        query(&mut tx, text),
        vec![vec![Value::text("York"), int(0)]]
    );
    let reference = crate::sql::plan::Choices {
        reads: crate::sql::plan::Reads::Held,
        ..Default::default()
    };
    let plan = super::support::plan_with(&tx, text, &reference);
    match exec::run_with(&mut tx, plan, 0).unwrap_err() {
        Error::Evaluation { what, .. } => assert_eq!(what, "division by zero"),
        err => panic!("{err:?}"),
    }
}
