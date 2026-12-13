//! Aggregates over one group (`docs/sql-aggregates-plan.md`, sections 3, 4 and 7,
//! `aggregates`): each aggregate over no rows, one row, NULLs alone and NULLs among
//! values; each type of argument; `sum` at `i64`'s edges, exact whatever the order,
//! and its overflow; a REAL `sum` with an infinity and a NaN; `avg`; `min` and `max`
//! of each type against `reference_cmp`, by a collation, and of ties; `DISTINCT`
//! inside each; the refusals and their order; the name by the rule; a result column's
//! name and type; and a column beside an aggregate, the shown row's. What a script
//! file can hold of them is in `sqltests/select/aggregates.sqltest`.

use super::support::{Sim, assert_invalid, assert_name, at, first, query, run, setup_tables};
use crate::model::tables::{Collations, Db, Tx, Type, Value};
use crate::sql::{self, Error, NameError, Params};
use crate::test_support::{Rng, reference_cmp};

/// A database with `t`, a column of each type and three rows, NULLs in the third;
/// `none`, a table of no rows with a NOT NULL column; and `big`, INTEGERs at the
/// edges of `i64`.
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
        "CREATE TABLE t (id INTEGER, i INTEGER, r REAL, s TEXT, n TEXT COLLATE nocase, \
         b BLOB, o BOOLEAN)",
        "INSERT INTO t VALUES (1, -7, -2.5, 'b', 'Ann', x'0102', TRUE), \
         (2, 9, 0.5, 'a', 'ann', x'', FALSE), \
         (3, NULL, NULL, NULL, NULL, NULL, NULL)",
        "CREATE TABLE none (k INTEGER NOT NULL, v TEXT)",
        "CREATE TABLE big (id INTEGER, i INTEGER)",
    ] {
        run(&mut tx, text).unwrap_or_else(|err| panic!("{text}: {err:?}"));
    }
    tx.commit().unwrap();
    (c, engine, db)
}

/// The one row of `text`.
#[track_caller]
fn row(tx: &mut Tx<Sim>, text: &str) -> Vec<Value> {
    let rows = query(tx, text);
    assert_eq!(rows.len(), 1, "{text}: {rows:?}");
    rows.into_iter().next().unwrap()
}

/// The error of `text`.
#[track_caller]
fn error(tx: &mut Tx<Sim>, text: &str) -> Error {
    let prepared = sql::prepare(text).unwrap();
    match sql::execute(tx, &prepared, &Params::new()) {
        Ok(result) => panic!("{text}: {:?}", result.rows()),
        Err(err) => err,
    }
}

fn int(i: i64) -> Value {
    Value::Integer(i)
}

fn real(r: f64) -> Value {
    Value::Real(r)
}

#[test]
fn each_over_no_rows_one_row_and_nulls() {
    let (_c, _magoi, db) = setup("sql_agg_null");
    let mut tx = db.begin().unwrap();
    let all = "count(*), count(i), sum(i), avg(i), min(i), max(i), sum(r), avg(r)";
    // No rows: `count` 0, the others NULL; one row with no `GROUP BY` all the same.
    assert_eq!(
        row(&mut tx, &format!("SELECT {all} FROM t WHERE FALSE")),
        [
            int(0),
            int(0),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null
        ]
        .into_iter()
        .chain([Value::Null, Value::Null])
        .collect::<Vec<_>>()
    );
    // One row.
    assert_eq!(
        row(&mut tx, &format!("SELECT {all} FROM t WHERE id = 2")),
        vec![
            int(1),
            int(1),
            int(9),
            real(9.0),
            int(9),
            int(9),
            real(0.5),
            real(0.5)
        ]
    );
    // NULLs alone: `count(*)` counts the row, the rest pass it over.
    assert_eq!(
        row(&mut tx, &format!("SELECT {all} FROM t WHERE id = 3")),
        vec![
            int(1),
            int(0),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null
        ]
    );
    // NULLs among values.
    assert_eq!(
        row(&mut tx, &format!("SELECT {all} FROM t")),
        vec![
            int(3),
            int(2),
            int(2),
            real(1.0),
            int(-7),
            int(9),
            real(-2.0),
            real(-1.0)
        ]
    );
    // An untyped NULL: `count(NULL)` is 0, `sum(NULL)` and `min(NULL)` untyped NULLs,
    // `avg(NULL)` a REAL NULL.
    let prepared =
        sql::prepare("SELECT count(NULL), sum(NULL), min(NULL), avg(NULL) FROM t").unwrap();
    let result = sql::execute(&mut tx, &prepared, &Params::new()).unwrap();
    assert_eq!(
        result.types(),
        [Some(Type::Integer), None, None, Some(Type::Real)]
    );
    assert_eq!(
        result.rows(),
        [vec![int(0), Value::Null, Value::Null, Value::Null]]
    );
}

#[test]
fn every_type_of_argument() {
    let (_c, _magoi, db) = setup("sql_agg_types");
    let mut tx = db.begin().unwrap();
    for (column, ty) in [
        ("i", Type::Integer),
        ("r", Type::Real),
        ("s", Type::Text),
        ("n", Type::Text),
        ("b", Type::Blob),
        ("o", Type::Boolean),
    ] {
        let text = format!("SELECT count({column}), min({column}), max({column}) FROM t");
        let prepared = sql::prepare(&text).unwrap();
        let result = sql::execute(&mut tx, &prepared, &Params::new()).unwrap();
        assert_eq!(
            result.types(),
            [Some(Type::Integer), Some(ty), Some(ty)],
            "{text}"
        );
        assert_eq!(result.rows()[0][0], int(2), "{text}");
        let numbers = matches!(ty, Type::Integer | Type::Real);
        for function in ["sum", "avg"] {
            let text = format!("SELECT {function}({column}) FROM t");
            let result = run(&mut tx, &text);
            if numbers {
                let result = result.unwrap();
                let want = if function == "avg" { Type::Real } else { ty };
                assert_eq!(result.types(), [Some(want)], "{text}");
            } else {
                match result.unwrap_err() {
                    Error::Type { what, found, span } => {
                        let takes = format!("`{function}` takes a number");
                        assert_eq!(
                            (what, found, span),
                            (takes.as_str(), vec![Some(ty)], at(&text, column))
                        );
                    }
                    err => panic!("{text}: {err:?}"),
                }
            }
        }
    }
    // Each against the values read whole: `min` and `max` by `reference_cmp`.
    let all = query(&mut tx, "SELECT i, r, s, n, b, o FROM t");
    for (c, column) in ["i", "r", "s", "n", "b", "o"].iter().enumerate() {
        let values: Vec<&Value> = all.iter().map(|r| &r[c]).filter(|v| !v.is_null()).collect();
        let nocase = *column == "n";
        let least = values
            .iter()
            .copied()
            .reduce(|a, b| {
                if reference_cmp(nocase, b, a).is_lt() {
                    b
                } else {
                    a
                }
            })
            .unwrap();
        let most = values
            .iter()
            .copied()
            .reduce(|a, b| {
                if reference_cmp(nocase, b, a).is_gt() {
                    b
                } else {
                    a
                }
            })
            .unwrap();
        let got = row(
            &mut tx,
            &format!("SELECT min({column}), max({column}) FROM t"),
        );
        assert_eq!(got, vec![least.clone(), most.clone()], "{column}");
    }
}

#[test]
fn sum_is_exact_whatever_the_order() {
    let (_c, _magoi, db) = setup("sql_agg_sum");
    let mut tx = db.begin().unwrap();
    let max = i64::MAX;
    let min = i64::MIN;
    // A running sum that passes `i64::MAX` and comes back, in each order of three rows.
    for order in [[max, 1, -1], [1, max, -1], [-1, 1, max], [1, -1, max]] {
        run(&mut tx, "DELETE FROM big").unwrap();
        for (id, i) in order.iter().enumerate() {
            run(&mut tx, &format!("INSERT INTO big VALUES ({id}, {i})")).unwrap();
        }
        assert_eq!(
            row(&mut tx, "SELECT sum(i) FROM big"),
            vec![int(max)],
            "{order:?}"
        );
        assert_eq!(
            row(&mut tx, "SELECT avg(i) FROM big"),
            vec![real(max as f64 / 3.0)]
        );
    }
    // The edges themselves; the smallest, which the parser makes of a `-`.
    run(&mut tx, "DELETE FROM big").unwrap();
    run(
        &mut tx,
        &format!("INSERT INTO big VALUES (0, {min}), (1, 0)"),
    )
    .unwrap();
    assert_eq!(row(&mut tx, "SELECT sum(i) FROM big"), vec![int(min)]);
    // A sum that ends outside `i64`: `integer overflow`, at the call, though `avg`
    // divides the exact sum.
    for (rows, avg) in [
        (format!("(0, {max}), (1, 1)"), (max as f64 + 1.0) / 2.0),
        (format!("(0, {min}), (1, -1)"), (min as f64 - 1.0) / 2.0),
    ] {
        run(&mut tx, "DELETE FROM big").unwrap();
        run(&mut tx, &format!("INSERT INTO big VALUES {rows}")).unwrap();
        let text = "SELECT count(*), sum(i) FROM big";
        match error(&mut tx, text) {
            Error::Evaluation { what, span } => {
                assert_eq!((what, span), ("integer overflow", at(text, "sum(i)")));
            }
            err => panic!("{err:?}"),
        }
        assert_eq!(row(&mut tx, "SELECT avg(i) FROM big"), vec![real(avg)]);
        // The same sum outside the window is not made.
        assert!(query(&mut tx, "SELECT sum(i) FROM big LIMIT 0").is_empty());
    }
    // `sum(DISTINCT)` adds each value once.
    run(&mut tx, "DELETE FROM big").unwrap();
    run(
        &mut tx,
        "INSERT INTO big VALUES (0, 5), (1, 5), (2, 7), (3, NULL)",
    )
    .unwrap();
    assert_eq!(
        row(
            &mut tx,
            "SELECT sum(DISTINCT i), avg(DISTINCT i), count(DISTINCT i) FROM big"
        ),
        vec![int(12), real(6.0), int(2)]
    );
}

#[test]
fn a_real_sum() {
    let (_c, _magoi, db) = setup("sql_agg_real");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE f (id INTEGER, r REAL)").unwrap();
    let sum = |tx: &mut Tx<Sim>| row(tx, "SELECT sum(r), avg(r) FROM f");
    // Added in row id order: 1e16 + 1 + 1 is 1e16 by twos lost, and 1 + 1 + 1e16 not.
    run(
        &mut tx,
        "INSERT INTO f VALUES (0, 1e16), (1, 1.0), (2, 1.0)",
    )
    .unwrap();
    assert_eq!(sum(&mut tx)[0], real(1e16 + 1.0 + 1.0));
    run(&mut tx, "DELETE FROM f").unwrap();
    run(
        &mut tx,
        "INSERT INTO f VALUES (0, 1.0), (1, 1.0), (2, 1e16)",
    )
    .unwrap();
    assert_eq!(sum(&mut tx)[0], real(1.0 + 1.0 + 1e16));
    // An infinity and a NaN go through as in arithmetic; it never fails.
    run(&mut tx, "DELETE FROM f").unwrap();
    run(&mut tx, "INSERT INTO f VALUES (0, 1e308), (1, 1e308)").unwrap();
    assert_eq!(sum(&mut tx), vec![real(f64::INFINITY), real(f64::INFINITY)]);
    run(&mut tx, "INSERT INTO f VALUES (2, -1e308 * 10)").unwrap();
    let got = sum(&mut tx);
    assert!(matches!(got[0], Value::Real(r) if r.is_nan()), "{got:?}");
    // `-0.0` alone sums to `-0.0`.
    run(&mut tx, "DELETE FROM f").unwrap();
    run(&mut tx, "INSERT INTO f VALUES (0, -0.0)").unwrap();
    assert!(matches!(sum(&mut tx)[0], Value::Real(r) if r == 0.0 && r.is_sign_negative()));
}

#[test]
fn min_and_max_by_a_collation_and_of_ties() {
    let (_c, _magoi, db) = setup("sql_agg_minmax");
    let mut tx = db.begin().unwrap();
    // `n` is `nocase`: 'Ann' and 'ann' tie, and the first read is given.
    assert_eq!(
        row(&mut tx, "SELECT min(n), max(n) FROM t"),
        vec![Value::text("Ann"), Value::text("Ann")]
    );
    assert_eq!(
        row(
            &mut tx,
            "SELECT min(n COLLATE binary), max(n COLLATE binary) FROM t"
        ),
        vec![Value::text("Ann"), Value::text("ann")]
    );
    // A written collation on a `binary` column.
    run(&mut tx, "INSERT INTO t (id, s) VALUES (4, 'B')").unwrap();
    assert_eq!(
        row(
            &mut tx,
            "SELECT min(s), max(s), max(s COLLATE nocase) FROM t"
        ),
        vec![Value::text("B"), Value::text("b"), Value::text("b")]
    );
    // DISTINCT inside changes nothing in `min` and `max`.
    assert_eq!(
        row(&mut tx, "SELECT min(DISTINCT n), max(DISTINCT n) FROM t"),
        vec![Value::text("Ann"), Value::text("Ann")]
    );
    // `count(DISTINCT)` by the argument's collation: `nocase` makes 'Ann' and 'ann' one.
    assert_eq!(
        row(
            &mut tx,
            "SELECT count(DISTINCT n), count(DISTINCT n COLLATE binary) FROM t"
        ),
        vec![int(1), int(2)]
    );
    // The result has no collation: `max(n) = 'ANN'` compares by `binary`.
    assert_eq!(
        row(
            &mut tx,
            "SELECT max(n) = 'ANN', max(n) = 'ANN' COLLATE nocase FROM t"
        ),
        vec![Value::Boolean(false), Value::Boolean(true)]
    );
    // A REAL's order is `total_cmp`: `-0.0` before `0.0`, a NaN after the infinities.
    run(&mut tx, "CREATE TABLE f (id INTEGER, r REAL)").unwrap();
    run(
        &mut tx,
        "INSERT INTO f VALUES (0, 0.0), (1, -0.0), (2, 1e308 * 10), (3, -1e308 * 10)",
    )
    .unwrap();
    let got = row(
        &mut tx,
        "SELECT min(r), max(r), count(DISTINCT r) FROM f WHERE r = 0.0 OR r < 0.0",
    );
    assert!(
        matches!(got[0], Value::Real(r) if r == f64::NEG_INFINITY),
        "{got:?}"
    );
    assert!(
        matches!(got[1], Value::Real(r) if r == 0.0 && r.is_sign_positive()),
        "{got:?}"
    );
    assert_eq!(got[2], int(3));
}

#[test]
fn distinct_inside_each() {
    let (_c, _magoi, db) = setup("sql_agg_distinct");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE d (id INTEGER, i INTEGER, r REAL)").unwrap();
    run(
        &mut tx,
        "INSERT INTO d VALUES (0, 1, 0.0), (1, 1, -0.0), (2, 2, 0.0), (3, NULL, NULL), (4, 2, 1.5)",
    )
    .unwrap();
    assert_eq!(
        row(
            &mut tx,
            "SELECT count(DISTINCT i), sum(DISTINCT i), avg(DISTINCT i), min(DISTINCT i), \
             max(DISTINCT i) FROM d"
        ),
        vec![int(2), int(3), real(1.5), int(1), int(2)]
    );
    // A REAL by its bits' order: `0.0` and `-0.0` differ.
    assert_eq!(
        row(&mut tx, "SELECT count(DISTINCT r), sum(DISTINCT r) FROM d"),
        vec![int(3), real(1.5)]
    );
}

#[test]
fn the_refusals_and_their_order() {
    let (_c, _magoi, db) = setup("sql_agg_refusals");
    let mut tx = db.begin().unwrap();
    // `*` and the count before the argument is bound, at the call.
    let text = "SELECT sum(*) FROM t";
    assert_invalid(
        run(&mut tx, text),
        "`*` as the argument of a function that is not `count`",
        at(text, "sum(*)"),
    );
    let text = "SELECT max(nope, i) FROM t";
    assert_invalid(
        run(&mut tx, text),
        "`max` takes one argument",
        at(text, "max(nope, i)"),
    );
    // Then the argument's names, then its type, then its collation, at the argument.
    let text = "SELECT sum(nope) FROM t";
    assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "nope",
        at(text, "nope"),
    );
    let text = "SELECT avg(s) FROM t";
    match run(&mut tx, text).unwrap_err() {
        Error::Type { what, span, .. } => {
            assert_eq!((what, span), ("`avg` takes a number", at(text, "s")));
        }
        err => panic!("{err:?}"),
    }
    // A misplaced aggregate, before the table; then a placed one's table.
    let text = "SELECT i FROM nope WHERE count(*) > 1";
    assert_invalid(
        run(&mut tx, text),
        "an aggregate function in `WHERE`",
        at(text, "count(*)"),
    );
    let text = "SELECT count(*) FROM nope";
    assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "nope",
        at(text, "nope"),
    );
    // An aggregate where none may stand in a write, and inside another.
    for (text, what, part) in [
        (
            "UPDATE t SET i = max(i)",
            "an aggregate function outside a select item, `HAVING` and `ORDER BY`",
            "max(i)",
        ),
        (
            "DELETE FROM t WHERE sum(i) > 1",
            "an aggregate function outside a select item, `HAVING` and `ORDER BY`",
            "sum(i)",
        ),
        (
            "INSERT INTO t (id) VALUES (count(*))",
            "an aggregate function outside a select item, `HAVING` and `ORDER BY`",
            "count(*)",
        ),
        (
            "SELECT max(min(i)) FROM nope",
            "an aggregate function inside an aggregate function",
            "min(i)",
        ),
        (
            "SELECT i FROM t ORDER BY max(i)",
            "an aggregate function in the `ORDER BY` of a query that groups nothing",
            "max(i)",
        ),
        (
            "SELECT i FROM t LIMIT count(*)",
            "an aggregate function outside a select item, `HAVING` and `ORDER BY`",
            "count(*)",
        ),
    ] {
        assert_invalid(run(&mut tx, text), what, at(text, part));
    }
}

#[test]
fn the_name_by_the_rule() {
    let (_c, _magoi, db) = setup("sql_agg_names");
    let mut tx = db.begin().unwrap();
    assert_eq!(
        row(
            &mut tx,
            r#"SELECT COUNT(*), Sum(i), "count"(i), "max"(i) FROM t"#
        ),
        vec![int(3), int(2), int(2), int(9)]
    );
    let text = r#"SELECT "COUNT"(i) FROM t"#;
    assert_name(
        run(&mut tx, text),
        NameError::NoFunction,
        "COUNT",
        at(text, r#""COUNT""#),
    );
}

#[test]
fn a_result_columns_name_and_type() {
    let (_c, _magoi, db) = setup("sql_agg_columns");
    let mut tx = db.begin().unwrap();
    let text = "SELECT count(*), COUNT( i ), sum(r) AS total, max(s), avg(i) + 1, min(o) FROM t";
    let prepared = sql::prepare(text).unwrap();
    let result = sql::execute(&mut tx, &prepared, &Params::new()).unwrap();
    assert_eq!(
        result.columns(),
        [
            "count(*)",
            "COUNT( i )",
            "total",
            "max(s)",
            "avg(i) + 1",
            "min(o)"
        ]
    );
    assert_eq!(
        result.types(),
        [
            Some(Type::Integer),
            Some(Type::Integer),
            Some(Type::Real),
            Some(Type::Text),
            Some(Type::Real),
            Some(Type::Boolean)
        ]
    );
    // An aggregate is never folded: `count(1)` counts the rows.
    assert_eq!(
        row(&mut tx, "SELECT count(1), sum(2) FROM t"),
        vec![int(3), int(6)]
    );
}

#[test]
fn a_column_beside_an_aggregate() {
    let (_c, _magoi, db) = setup("sql_agg_column");
    let mut tx = db.begin().unwrap();
    // The group's first row, the row of lowest id.
    assert_eq!(
        row(&mut tx, "SELECT id, s, count(*) FROM t"),
        vec![int(1), Value::text("b"), int(3)]
    );
    assert_eq!(
        row(&mut tx, "SELECT *, count(*) FROM t WHERE id > 1"),
        vec![
            int(2),
            int(9),
            real(0.5),
            Value::text("a"),
            Value::text("ann"),
            Value::blob(Vec::new()),
            Value::Boolean(false),
            int(2)
        ]
    );
    // Of one `min` or `max`, its row.
    assert_eq!(
        row(&mut tx, "SELECT id, max(i) FROM t"),
        vec![int(2), int(9)]
    );
    // `count`, `sum` and `avg` beside it do not count among them.
    assert_eq!(
        row(
            &mut tx,
            "SELECT id, max(i), count(*), sum(i), avg(r) FROM t"
        ),
        vec![int(2), int(9), int(3), int(2), real(-1.0)]
    );
    // Of two, the first row.
    assert_eq!(
        row(&mut tx, "SELECT id, max(i), max(r) FROM t"),
        vec![int(1), int(9), real(0.5)]
    );
    // Over no rows, every column NULL, a NOT NULL one included, and an expression of
    // them evaluated on those NULLs.
    let prepared = sql::prepare("SELECT k, v, k + 1, count(*) FROM none").unwrap();
    let result = sql::execute(&mut tx, &prepared, &Params::new()).unwrap();
    assert_eq!(
        result.rows(),
        [vec![Value::Null, Value::Null, Value::Null, int(0)]]
    );
    assert_eq!(result.types()[0], Some(Type::Integer));
}

/// Random rows: each aggregate against plain Rust over the values read, by a scan and
/// through an index, whatever order the rows were inserted in.
#[test]
fn against_the_values_read() {
    let (_c, _magoi, db) = setup("sql_agg_random");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "CREATE TABLE x (id INTEGER, i INTEGER, r REAL, k INTEGER)",
    )
    .unwrap();
    run(&mut tx, "CREATE INDEX x_k ON x (k)").unwrap();
    let mut rng = Rng::new(0x05ee_da66);
    let mut ids: Vec<i64> = (0..200).collect();
    for i in (1..ids.len()).rev() {
        ids.swap(i, rng.below(i as u64 + 1) as usize);
    }
    for id in ids {
        let i = match rng.below(5) {
            0 => "NULL".to_string(),
            _ => (rng.below(2001) as i64 - 1000).to_string(),
        };
        let r = match rng.below(5) {
            0 => "NULL".to_string(),
            _ => format!("{:?}", (rng.below(2001) as f64 - 1000.0) / 8.0),
        };
        let k = rng.below(10);
        run(
            &mut tx,
            &format!("INSERT INTO x VALUES ({id}, {i}, {r}, {k})"),
        )
        .unwrap();
    }
    for filter in ["", " WHERE k >= 3", " WHERE k = 4"] {
        let mut rows = query(&mut tx, &format!("SELECT id, i, r FROM x{filter}"));
        rows.sort_by(|a, b| reference_cmp(false, &a[0], &b[0]));
        let ints: Vec<i64> = rows
            .iter()
            .filter_map(|r| match r[1] {
                Value::Integer(i) => Some(i),
                _ => None,
            })
            .collect();
        let reals: Vec<f64> = rows
            .iter()
            .filter_map(|r| match r[2] {
                Value::Real(f) => Some(f),
                _ => None,
            })
            .collect();
        let sum_i: i64 = ints.iter().sum();
        let sum_r: f64 = reals.iter().sum();
        let want = vec![
            int(rows.len() as i64),
            int(ints.len() as i64),
            int(sum_i),
            real(sum_i as f64 / ints.len() as f64),
            int(*ints.iter().min().unwrap()),
            int(*ints.iter().max().unwrap()),
            real(sum_r),
            real(sum_r / reals.len() as f64),
        ];
        let text = format!(
            "SELECT count(*), count(i), sum(i), avg(i), min(i), max(i), sum(r), avg(r) FROM x{filter}"
        );
        assert_eq!(row(&mut tx, &text), want, "{text}");
    }
}

/// A collation the handle lacks, where an aggregate query or a `SELECT DISTINCT` needs
/// one: `NoCollation` at the argument of `min`, `max` and a `DISTINCT`, at a key, at an
/// item, and for `*` at the table's name or the qualifier of `t.*`. What needs none of
/// it runs.
#[test]
fn a_collation_the_handle_lacks() {
    let (_c, _magoi, db) = setup("sql_agg_lacks");
    let lacking = Db::with_collations(db.partition(), Collations::new().without("nocase"));
    let mut tx = lacking.unwrap().begin().unwrap();
    for (text, span) in [
        ("SELECT max(n) FROM t", at("SELECT max(n) FROM t", "n")),
        (
            "SELECT count(DISTINCT n) FROM t",
            at("SELECT count(DISTINCT n) FROM t", "n"),
        ),
        (
            "SELECT count(*) FROM t GROUP BY n",
            at("SELECT count(*) FROM t GROUP BY n", "n"),
        ),
        (
            "SELECT DISTINCT n FROM t",
            at("SELECT DISTINCT n FROM t", "n"),
        ),
        (
            "SELECT DISTINCT * FROM t",
            at("SELECT DISTINCT * FROM t", "t"),
        ),
        (
            "SELECT DISTINCT x.* FROM t x",
            first("SELECT DISTINCT x.* FROM t x", "x"),
        ),
    ] {
        assert_name(run(&mut tx, text), NameError::NoCollation, "nocase", span);
    }
    assert_eq!(
        row(
            &mut tx,
            "SELECT count(n), max(n COLLATE binary), count(*) FROM t GROUP BY 'x'"
        ),
        vec![int(2), Value::text("ann"), int(3)]
    );
}

/// Aggregates over a join (`docs/sql-joins-plan.md`, section 13): over the joined rows;
/// the one group over no rows NULL in every column of every source; an aggregate's
/// position after the last source's last column.
#[test]
fn aggregates_over_a_join() {
    let (_c, _magoi, db) = setup_tables("sql_aggregates_join");
    let mut tx = db.begin().unwrap();
    super::joins::abc(&mut tx);
    let text =
        "SELECT count(*), sum(b.y), min(a.x), max(b.y), avg(a.x) FROM a JOIN b ON b.a_id = a.id";
    assert_eq!(
        query(&mut tx, text),
        [[
            Value::Integer(3),
            Value::Integer(600),
            Value::Integer(10),
            Value::Integer(300),
            Value::Real(40.0 / 3.0)
        ]]
    );
    let text = "SELECT a.id, b.id, count(*), count(b.id) FROM a JOIN b ON FALSE";
    assert_eq!(
        query(&mut tx, text),
        [[
            Value::Null,
            Value::Null,
            Value::Integer(0),
            Value::Integer(0)
        ]]
    );
    let text = "SELECT *, count(*) FROM a LEFT JOIN b ON b.a_id = a.id AND FALSE WHERE a.id = 3";
    assert_eq!(
        query(&mut tx, text),
        [[
            Value::Integer(3),
            Value::Integer(30),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Integer(1)
        ]]
    );
    // Two columns of `a` and three of `b`: the first aggregate stands for the sixth.
    let prepared = sql::prepare("SELECT count(*), max(b.y) FROM a, b").unwrap();
    let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
    let crate::sql::plan::Node::Join { output, .. } = &plan.0 else {
        panic!("{plan:?}");
    };
    let positions: Vec<_> = output.iter().map(|o| o.value.clone()).collect();
    use crate::sql::expr::Bound;
    assert_eq!(positions, [Bound::Column(5), Bound::Column(6)]);
}
