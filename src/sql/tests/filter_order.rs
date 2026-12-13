//! A filter's conjuncts that cannot fail evaluated first (`docs/sql-filter-order-plan.md`):
//! the switch (section 8); the order of each list of its section 1 in the plan's text, for
//! lists of conjuncts that all cannot fail, that all can, and mixed, an alias of an `AND`
//! moving whole, the inferred conditions after the written ones, and a keyed hold whose key's
//! part and known value point at the right conjuncts; the errors of section 2's table, and
//! each kind of list (an `ON`, inner and an outer join's own, a `HAVING`, an `UPDATE`'s and a
//! `DELETE`'s `WHERE`, a lookup, a held table keyed and not, a merged subquery's `WHERE` with a
//! condition around it, an outer join made inner), each running with the switch on and
//! failing as written with it off; the same conjuncts as a value, unchanged (section 4);
//! `Bound::fails` held against the evaluator, a property test of its own seed (section 9);
//! and a read the order moves, which meets a row the read as written does not (step 2's
//! report).

use super::model::{self, Gen};
use super::support::{Sim, check_text, plan_with, run, setup_tables};
use crate::model::tables::{Db, Tx, Type, Value};
use crate::sql::exec::{self, note};
use crate::sql::plan::{Choices, FilterOrder, LoopOrder, NewReads, Node, Reading, Reads, Rewrites};
use crate::sql::{self, Error, Params};
use crate::test_support::Rng;

/// What a statement gives: its rows, or its evaluation error's `what` and the text at its
/// span.
type Outcome = Result<Vec<Vec<Value>>, (String, String)>;

/// The choices of a test with the filter's order `order`, the rest as `choices` has them.
fn with(choices: &Choices, order: FilterOrder) -> Choices {
    Choices {
        filter_order: Some(order),
        ..choices.clone()
    }
}

/// The order written, the rest the default.
fn written() -> Choices {
    with(&Choices::default(), FilterOrder::Written)
}

fn make(db: &Db<Sim>, statements: &[&str]) {
    let mut tx = db.begin().unwrap();
    for text in statements {
        run(&mut tx, text).unwrap_or_else(|err| panic!("{text}: {err:?}"));
    }
    tx.commit().unwrap();
}

/// What `text` gives in `tx` planned by `choices`, its rows sorted.
#[track_caller]
fn outcome(tx: &mut Tx<Sim>, text: &str, choices: &Choices) -> Outcome {
    let plan = plan_with(tx, text, choices);
    check_text(&plan);
    match exec::run(tx, plan) {
        Ok(result) => {
            let mut rows = result.rows().to_vec();
            rows.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
            Ok(rows)
        }
        Err(Error::Evaluation { what, span }) => {
            Err((what.to_string(), text[span.start..span.end].to_string()))
        }
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// The lines of the plan of `text` in `tx` planned by `choices`, each trimmed.
#[track_caller]
fn lines(tx: &Tx<Sim>, text: &str, choices: &Choices) -> Vec<String> {
    let plan = plan_with(tx, text, choices);
    check_text(&plan)
        .lines()
        .map(|l| l.trim().to_string())
        .collect()
}

/// Asserts that the plan of `text` by `choices` holds the line `line`.
#[track_caller]
fn has_line(tx: &Tx<Sim>, text: &str, choices: &Choices, line: &str) {
    let lines = lines(tx, text, choices);
    assert!(
        lines.iter().any(|l| l == line),
        "{text}: no line `{line}` in\n{}",
        lines.join("\n")
    );
}

/// Asserts that `text` gives `rows` with the switch on, by `choices` and the default, and
/// fails with `what` at `at` with it off, as written: the statement written so fails today.
#[track_caller]
fn runs_where_written_fails(
    tx: &mut Tx<Sim>,
    text: &str,
    choices: &Choices,
    rows: &[&[Value]],
    (what, at): (&str, &str),
) {
    let mut want: Vec<Vec<Value>> = rows.iter().map(|r| r.to_vec()).collect();
    want.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
    for on in [choices.clone(), with(choices, FilterOrder::CannotFailFirst)] {
        assert_eq!(outcome(tx, text, &on), Ok(want.clone()), "{text}: {on:?}");
    }
    let off = with(choices, FilterOrder::Written);
    assert_eq!(
        outcome(tx, text, &off),
        Err((what.to_string(), at.to_string())),
        "{text}, as written"
    );
}

fn int(i: i64) -> Value {
    Value::Integer(i)
}

/// The reference's choices: every table scanned and every later one held.
fn held() -> Choices {
    Choices {
        reads: Reads::Held,
        ..Choices::default()
    }
}

/// `t`: `x` 0 on rows 1 and 3, `y` the least INTEGER on row 2, `kind` 3 on rows 1, 2
/// and 4; `u`: the second table of the joins, `k` joining `t.k`.
const SCHEMA: [&str; 6] = [
    "CREATE TABLE t (id INTEGER PRIMARY KEY, kind INTEGER, x INTEGER, y INTEGER, \
     body TEXT, k INTEGER)",
    "INSERT INTO t VALUES (1, 3, 0, 5, 'a needle', 1), \
     (2, 3, 5, -9223372036854775808, 'b', 2), (3, 1, 0, 1, 'c', 3), \
     (4, 3, 5, 2, 'needle', 4)",
    "CREATE TABLE u (id INTEGER PRIMARY KEY, k INTEGER, x INTEGER, y INTEGER)",
    "INSERT INTO u VALUES (10, 1, 1, 1), (11, 2, 0, 5), (12, 4, 2, 5), (13, 9, 4, 7)",
    "CREATE INDEX u_k ON u (k)",
    "CREATE TABLE one (a INTEGER)",
];

fn tables(name: &str) -> (Db<Sim>, impl Sized, impl Sized) {
    let (c, engine, db) = setup_tables(name);
    make(&db, &SCHEMA);
    make(&db, &["INSERT INTO one VALUES (1)"]);
    (db, c, engine)
}

/// The switch (section 8): those that cannot fail first by default, in the reference and
/// under an order, reads or lengths given too; as written where a test says, and passed on
/// to a subquery's choices.
#[test]
fn the_switch_is_on_but_where_a_test_says() {
    let given = Choices {
        order: LoopOrder::Given(vec![1, 0]),
        reads: Reads::Lookups,
        lengths: Some(vec![1, 2]),
        ..Choices::default()
    };
    for choices in [Choices::default(), held(), given] {
        assert_eq!(choices.filter_order(), FilterOrder::CannotFailFirst);
        let sub = choices.for_subqueries();
        assert_eq!(sub.filter_order(), FilterOrder::CannotFailFirst);
        let off = with(&choices, FilterOrder::Written);
        assert_eq!(off.filter_order(), FilterOrder::Written);
        assert_eq!(off.for_subqueries().filter_order(), FilterOrder::Written);
    }
}

/// One table's filter (section 2): all that cannot fail, all that can and mixed, each in the
/// order written among its kind; the conditions rewritten or not; the same as a select item,
/// a value, left as written (section 4).
#[test]
fn one_tables_filter_in_the_order_evaluated() {
    let (db, _c, _m) = tables("sql_filter_order_one");
    let tx = db.begin().unwrap();
    let off = Choices {
        rewrites: Rewrites::Off,
        ..Choices::default()
    };
    for choices in [Choices::default(), held(), off] {
        // Each statement, its list in the order evaluated, and as written.
        for (text, line, as_written) in [
            (
                "SELECT id FROM t WHERE y > 1 AND x <> 0 AND kind = 3",
                "filter: y > 1 AND x <> 0 AND kind = 3",
                "filter: y > 1 AND x <> 0 AND kind = 3",
            ),
            (
                "SELECT id FROM t WHERE 10 / x = 2 AND abs(y) > 0",
                "filter: 10 / x = 2 AND abs(y) > 0",
                "filter: 10 / x = 2 AND abs(y) > 0",
            ),
            (
                "SELECT id FROM t WHERE 10 / x = 2 AND x <> 0 AND abs(y) > 0 AND kind = 3",
                "filter: x <> 0 AND kind = 3 AND 10 / x = 2 AND abs(y) > 0",
                "filter: 10 / x = 2 AND x <> 0 AND abs(y) > 0 AND kind = 3",
            ),
            (
                "SELECT id FROM t WHERE body LIKE '%a%' AND kind = 3",
                "filter: kind = 3 AND body LIKE '%a%' COLLATE binary",
                "filter: body LIKE '%a%' COLLATE binary AND kind = 3",
            ),
            (
                "SELECT id FROM t WHERE (SELECT a FROM one WHERE a = t.y) > 0 AND x = 1",
                "filter: x = 1 AND (subquery 0) > 0",
                "filter: (subquery 0) > 0 AND x = 1",
            ),
        ] {
            has_line(&tx, text, &choices, line);
            has_line(&tx, text, &with(&choices, FilterOrder::Written), as_written);
        }
        // A value keeps the order written.
        has_line(
            &tx,
            "SELECT 10 / x = 2 AND x <> 0 FROM t",
            &choices,
            "output: \"10 / x = 2 AND x <> 0\" BOOLEAN = 10 / x = 2 AND x <> 0",
        );
    }
}

/// An alias of `a AND b` named in an `AND` is one conjunct (section 2, "Eight things"): it
/// moves whole, after one that cannot fail, and can fail where any part can; named alone it
/// is the filter's top `AND`, whose parts move each on its own.
#[test]
fn an_alias_of_an_and_moves_whole() {
    let (db, _c, _m) = tables("sql_filter_order_alias");
    let mut tx = db.begin().unwrap();
    let choices = held();
    has_line(
        &tx,
        "SELECT 10 / x = 2 AND x <> 0 AS m FROM t WHERE m AND kind = 3",
        &choices,
        "filter: kind = 3 AND 10 / x = 2 AND x <> 0",
    );
    // Whole, it divides on row 1, of kind 3 and `x` 0.
    assert_eq!(
        outcome(
            &mut tx,
            "SELECT id, 10 / x = 2 AND x <> 0 AS m FROM t WHERE m AND kind = 3",
            &choices
        ),
        Err(("division by zero".into(), "10 / x".into()))
    );
    // Alone it is the filter's `AND`: its parts move.
    has_line(
        &tx,
        "SELECT x <> 0 AND 10 / x = 2 AS m FROM t WHERE m",
        &choices,
        "filter: x <> 0 AND 10 / x = 2",
    );
    has_line(
        &tx,
        "SELECT 10 / x = 2 AND x <> 0 AS m FROM t WHERE m",
        &choices,
        "filter: x <> 0 AND 10 / x = 2",
    );
}

/// Section 2's table, one table's rows: each statement with the switch on and off.
#[test]
fn section_twos_table() {
    let (db, _c, _m) = tables("sql_filter_order_table");
    let mut tx = db.begin().unwrap();
    for choices in [Choices::default(), held()] {
        // A guard written after what it guards.
        runs_where_written_fails(
            &mut tx,
            "SELECT id FROM t WHERE 10 / x = 2 AND x <> 0",
            &choices,
            &[&[int(2)], &[int(4)]],
            ("division by zero", "10 / x"),
        );
        // A guard written first, as before.
        for order in [FilterOrder::Written, FilterOrder::CannotFailFirst] {
            assert_eq!(
                outcome(
                    &mut tx,
                    "SELECT id FROM t WHERE x <> 0 AND 10 / x = 2",
                    &with(&choices, order)
                ),
                Ok(vec![vec![int(2)], vec![int(4)]])
            );
        }
        // A value: divides, either way.
        for order in [FilterOrder::Written, FilterOrder::CannotFailFirst] {
            assert_eq!(
                outcome(
                    &mut tx,
                    "SELECT 10 / x = 2 AND x <> 0 FROM t",
                    &with(&choices, order)
                ),
                Err(("division by zero".into(), "10 / x".into()))
            );
        }
        // A correlated subquery for the rows of `x` 5 alone: row 2's `y` overflows `abs`.
        runs_where_written_fails(
            &mut tx,
            "SELECT id FROM t WHERE (SELECT abs(t.y) FROM one) > 0 AND x = 0",
            &choices,
            &[&[int(1)], &[int(3)]],
            ("integer overflow", "abs(t.y)"),
        );
        // Two that can fail: in the order written.
        for order in [FilterOrder::Written, FilterOrder::CannotFailFirst] {
            // Row 2 fails at either: at the first written.
            assert_eq!(
                outcome(
                    &mut tx,
                    "SELECT id FROM t WHERE abs(y) > 0 AND 10 / (x - 5) = 2",
                    &with(&choices, order)
                ),
                Err(("integer overflow".into(), "abs(y)".into()))
            );
            assert_eq!(
                outcome(
                    &mut tx,
                    "SELECT id FROM t WHERE 10 / (x - 5) = 2 AND abs(y) > 0",
                    &with(&choices, order)
                ),
                Err(("division by zero".into(), "10 / (x - 5)".into()))
            );
        }
    }
    // By a scan, as the read of `id`'s key does.
    runs_where_written_fails(
        &mut tx,
        "SELECT id FROM t WHERE 1 / (id - 3) = 1 AND id = 4",
        &held(),
        &[&[int(4)]],
        ("division by zero", "1 / (id - 3)"),
    );
    for order in [FilterOrder::Written, FilterOrder::CannotFailFirst] {
        assert_eq!(
            outcome(
                &mut tx,
                "SELECT id FROM t WHERE 1 / (id - 3) = 1 AND id = 4",
                &with(&Choices::default(), order)
            ),
            Ok(vec![vec![int(4)]])
        );
    }
}

/// A `HAVING` (section 5): a list of its own, of one table with a `GROUP BY` and without,
/// with the rewrites and without, and of a join.
#[test]
fn a_having() {
    let (db, _c, _m) = tables("sql_filter_order_having");
    let mut tx = db.begin().unwrap();
    let off = Choices {
        rewrites: Rewrites::Off,
        ..Choices::default()
    };
    for choices in [Choices::default(), held(), off] {
        // Kind 1's group has `x` 0 alone; kind 3's least `x` is 0 too, but its sum is 10.
        has_line(
            &tx,
            "SELECT kind FROM t GROUP BY kind HAVING sum(x) / count(*) > 2 AND max(y) IS NOT NULL",
            &choices,
            "having max(y) IS NOT NULL AND sum(x) / count(*) > 2",
        );
        runs_where_written_fails(
            &mut tx,
            "SELECT kind FROM t GROUP BY kind HAVING 10 / max(x) > 1 AND max(x) > 0",
            &choices,
            &[&[int(3)]],
            ("division by zero", "10 / max(x)"),
        );
        // With no `GROUP BY`: one group.
        runs_where_written_fails(
            &mut tx,
            "SELECT count(*) FROM t WHERE x = 0 HAVING 10 / max(x) > 1 AND max(x) > 0",
            &choices,
            &[],
            ("division by zero", "10 / max(x)"),
        );
        // A join's `HAVING`, which stays.
        runs_where_written_fails(
            &mut tx,
            "SELECT t.kind FROM t JOIN u ON u.k = t.k GROUP BY t.kind \
             HAVING 10 / min(u.x) > 1 AND min(u.x) > 0",
            &choices,
            &[],
            ("division by zero", "10 / min(u.x)"),
        );
    }
}

/// A join's lists (section 1): a step's own filter, its joining conjuncts, an outer join's
/// fill, each ordered on its own; the inferred conditions after the written ones.
#[test]
fn a_joins_lists() {
    let (db, _c, _m) = tables("sql_filter_order_joins");
    let mut tx = db.begin().unwrap();
    let choices = held();
    // An inner `ON`: `u`'s own and the joining ones.
    let text = "SELECT t.id, u.id FROM t JOIN u ON 10 / u.x > 0 AND u.x <> 0 \
                AND 10 / (t.x - u.x - 1) > 0 AND t.k = u.k";
    has_line(&tx, text, &choices, "filter: u.x <> 0 AND 10 / u.x > 0");
    has_line(
        &tx,
        text,
        &choices,
        "joining: t.k = u.k AND 10 / (t.x - u.x - 1) > 0",
    );
    runs_where_written_fails(
        &mut tx,
        text,
        &choices,
        &[&[int(4), int(12)]],
        ("division by zero", "10 / u.x"),
    );
    // A held table not keyed: the pairs whose `k`s are equal alone divide, and none of them
    // by zero; row 2 of `t` and row 13 of `u` do.
    runs_where_written_fails(
        &mut tx,
        "SELECT t.id, u.id FROM t JOIN u ON 10 / (t.x - u.x - 1) > 0 AND t.k = u.k",
        &choices,
        &[&[int(2), int(11)], &[int(4), int(12)]],
        ("division by zero", "10 / (t.x - u.x - 1)"),
    );
    // An outer join's own `ON`, on its table and on the table before it.
    runs_where_written_fails(
        &mut tx,
        "SELECT t.id, u.id FROM t LEFT JOIN u ON 10 / u.x > 0 AND u.x <> 0 AND u.k = t.k",
        &choices,
        &[
            &[int(1), int(10)],
            &[int(2), Value::Null],
            &[int(3), Value::Null],
            &[int(4), int(12)],
        ],
        ("division by zero", "10 / u.x"),
    );
    let text = "SELECT t.id, u.id FROM t LEFT JOIN u ON 10 / t.x > 0 AND t.x <> 0 AND u.k = t.k";
    has_line(&tx, text, &choices, "before: t.x <> 0 AND 10 / t.x > 0");
    runs_where_written_fails(
        &mut tx,
        text,
        &choices,
        &[
            &[int(1), Value::Null],
            &[int(2), int(11)],
            &[int(3), Value::Null],
            &[int(4), int(12)],
        ],
        ("division by zero", "10 / t.x"),
    );
    // What waits for an outer join's rows.
    let text = "SELECT t.id, u.id FROM t LEFT JOIN u ON u.k = t.k \
                WHERE 10 / coalesce(u.x, 1) > 0 AND u.id IS NULL";
    has_line(
        &tx,
        text,
        &choices,
        "after: u.id IS NULL AND 10 / coalesce(u.x, 1) > 0",
    );
    // The inferred conditions after the written ones (section 2): `u.x = 4`, copied from
    // `t.x = 4`, at `u`, read first, after `abs(u.y) > 0`, which can fail.
    let first_u = Choices {
        order: LoopOrder::Given(vec![1, 0]),
        reads: Reads::Lookups,
        ..Choices::default()
    };
    let text = "SELECT t.id, u.id FROM t JOIN u ON t.x = u.x WHERE abs(u.y) > 0 AND t.x = 4";
    has_line(&tx, text, &first_u, "filter: abs(u.y) > 0 AND u.x = 4");
}

/// A keyed hold whose joining conjunct that can fail is written before its key's equality
/// (section 9): the key's part points at the equality, after it in the order evaluated, and
/// the rows are those of the reference; a lookup's own filter and joining conjuncts, ordered
/// each on its own; and a lookup's value known from the outer row that can fail, which stays
/// in `joining`, pointing at its conjunct there (`Known::Joining`) both ways.
#[test]
fn a_keyed_hold_and_a_lookup() {
    let (db, _c, _m) = tables("sql_filter_order_keyed");
    make(
        &db,
        &["CREATE TABLE v (id INTEGER PRIMARY KEY, k INTEGER, y INTEGER)"],
    );
    make(
        &db,
        &["INSERT INTO v VALUES (20, 1, 1), (21, 2, 4), (22, 4, 3), (23, 4, 7), (24, 9, 5)"],
    );
    let mut tx = db.begin().unwrap();
    let keyed = Choices {
        order: LoopOrder::Given(vec![0, 1]),
        reads: Reads::Lookups,
        new_reads: Some(NewReads::ALL),
        ..Choices::default()
    };
    let text = "SELECT t.id, v.id FROM t JOIN v ON 10 / (t.x - v.y) > 0 AND t.k = v.k";
    let plan = plan_with(&tx, text, &keyed);
    let Node::Join { steps, .. } = &plan.0 else {
        panic!("{plan:?}");
    };
    let Reading::Held {
        keyed: Some(key),
        joining: Some(joining),
        ..
    } = &steps[1].read
    else {
        panic!("not keyed: {plan:?}");
    };
    let part = &key.parts[0];
    assert_eq!(part.conjunct, 0, "{plan:?}");
    assert_eq!(
        format!("{:?}", part.value(joining)),
        format!("{:?}", crate::sql::expr::Bound::Column(5)),
        "{plan:?}"
    );
    has_line(
        &tx,
        text,
        &keyed,
        "joining: t.k = v.k AND 10 / (t.x - v.y) > 0",
    );
    // As written, the part points at the second; the key finds the pairs whose `k`s are
    // equal, so either way the division meets none of row 24's, whose `y` is row 2's `x`.
    let plan = plan_with(&tx, text, &with(&keyed, FilterOrder::Written));
    let Node::Join { steps, .. } = &plan.0 else {
        panic!("{plan:?}");
    };
    let Reading::Held {
        keyed: Some(key), ..
    } = &steps[1].read
    else {
        panic!("not keyed: {plan:?}");
    };
    assert_eq!(key.parts[0].conjunct, 1, "{plan:?}");
    let want = Ok(vec![vec![int(2), int(21)], vec![int(4), int(22)]]);
    for order in [FilterOrder::Written, FilterOrder::CannotFailFirst] {
        assert_eq!(outcome(&mut tx, text, &with(&keyed, order)), want);
    }
    assert_eq!(outcome(&mut tx, text, &held()), want);
    assert!(outcome(&mut tx, text, &with(&held(), FilterOrder::Written)).is_err());
    // A lookup through `u_k`: its own filter and its joining conjuncts.
    let lookups = Choices {
        order: LoopOrder::Given(vec![0, 1]),
        reads: Reads::Lookups,
        ..Choices::default()
    };
    let text = "SELECT t.id, u.id FROM t JOIN u ON u.k = t.k AND 10 / u.x > 0 AND u.x <> 0 \
                AND 10 / (u.y - t.x) > 0 AND u.y <> t.x";
    has_line(&tx, text, &lookups, "filter: u.x <> 0 AND 10 / u.x > 0");
    has_line(
        &tx,
        text,
        &lookups,
        "joining: u.y <> t.x AND 10 / (u.y - t.x) > 0",
    );
    runs_where_written_fails(
        &mut tx,
        text,
        &lookups,
        &[&[int(1), int(10)]],
        ("division by zero", "10 / u.x"),
    );
    // A value known from the outer row that can fail stays in `joining` (`Known::Joining`),
    // pointing at its conjunct there: second in the order evaluated, first as written.
    let known = Choices {
        new_reads: Some(NewReads::ALL),
        ..lookups
    };
    let text = "SELECT t.id, u.id FROM t JOIN u ON u.k = t.k + 1 AND u.y <> t.x";
    let read = "index u_k, for each outer row: k = t.k + 1";
    for (order, joining, at) in [
        (
            FilterOrder::CannotFailFirst,
            "joining: u.y <> t.x AND u.k = t.k + 1",
            "Joining(1, Right)",
        ),
        (
            FilterOrder::Written,
            "joining: u.k = t.k + 1 AND u.y <> t.x",
            "Joining(0, Right)",
        ),
    ] {
        let choices = with(&known, order);
        let got = lines(&tx, text, &choices);
        assert!(got.iter().any(|l| l == read), "{got:#?}");
        assert!(got.iter().any(|l| l == joining), "{got:#?}");
        let plan = format!("{:?}", plan_with(&tx, text, &choices));
        assert!(plan.contains(at), "{order:?}: {plan}");
        assert_eq!(
            outcome(&mut tx, text, &choices),
            Ok(vec![vec![int(1), int(11)], vec![int(3), int(12)]])
        );
    }
}

/// Writes (section 5): an `UPDATE`'s and a `DELETE`'s `WHERE`, each running with the switch
/// on, failing and changing nothing as written.
#[test]
fn an_update_and_a_delete() {
    let (db, _c, _m) = tables("sql_filter_order_writes");
    let mut tx = db.begin().unwrap();
    for (text, count) in [
        ("UPDATE t SET y = 0 WHERE 10 / x = 2 AND x <> 0", 2),
        ("DELETE FROM t WHERE 10 / x = 2 AND x <> 0", 2),
    ] {
        let plan = plan_with(&tx, text, &written());
        assert!(
            matches!(
                exec::run(&mut tx, plan),
                Err(Error::Evaluation {
                    what: "division by zero",
                    ..
                })
            ),
            "{text}"
        );
        has_line(
            &tx,
            text,
            &Choices::default(),
            "filter: x <> 0 AND 10 / x = 2",
        );
        let plan = plan_with(&tx, text, &Choices::default());
        let result = exec::run(&mut tx, plan).unwrap_or_else(|err| panic!("{text}: {err:?}"));
        assert_eq!(result.rows_changed(), count, "{text}");
    }
}

/// A merged subquery's `WHERE` before a condition around it, and an outer join made inner
/// (section 3): each conjunct that can fail keeps every conjunct it had before it, and one
/// that cannot fail goes ahead of it.
#[test]
fn a_merged_subquery_and_an_outer_join_made_inner() {
    let (db, _c, _m) = tables("sql_filter_order_merged");
    let mut tx = db.begin().unwrap();
    let choices = Choices::default();
    runs_where_written_fails(
        &mut tx,
        "SELECT s.id FROM (SELECT * FROM t WHERE 10 / x > 1) s WHERE s.x <> 0",
        &choices,
        &[&[int(2)], &[int(4)]],
        ("division by zero", "10 / x"),
    );
    // A condition around it that can fail, after its `WHERE`, as before.
    for order in [FilterOrder::Written, FilterOrder::CannotFailFirst] {
        assert_eq!(
            outcome(
                &mut tx,
                "SELECT s.id FROM (SELECT * FROM t WHERE x <> 0) s WHERE 10 / s.x > 1",
                &with(&choices, order)
            ),
            Ok(vec![vec![int(2)], vec![int(4)]])
        );
    }
    // Made inner by the `WHERE`, which refuses NULL: its conjunct that can fail after the
    // `ON`'s, its joining one that cannot ahead of it.
    let text = "SELECT t.id, u.id FROM t LEFT JOIN u ON u.k = t.k \
                WHERE 10 / u.x > 0 AND u.y <> t.x";
    let fired = note::rules_after(|| plan_with(&tx, text, &choices));
    assert!(fired[note::Rule::Inner as usize] > 0, "{text}");
    runs_where_written_fails(
        &mut tx,
        text,
        &choices,
        &[&[int(1), int(10)]],
        ("division by zero", "10 / u.x"),
    );
}

/// `Bound::fails` against the evaluator (section 9): every expression of `model`'s generator
/// the layer binds whose `fails()` is false, evaluated over every row of its table, raises
/// nothing. A good share of them cannot fail, so that the test is not passed by none.
#[test]
fn what_cannot_fail_raises_nothing() {
    let (_c, _magoi, db) = setup_tables("sql_filter_order_fails");
    let mut rng = Rng::new(0x4649_4c54);
    let mut tx = db.begin().unwrap();
    let rows = model::rows(&mut rng, 30);
    model::setup(&mut tx, &rows);
    let (mut safe, mut failing) = (0, 0);
    for _ in 0..1_500 {
        let mut g = Gen { rng: &mut rng };
        let ty = match g.rng.one_in(2) {
            true => Type::Boolean,
            false => g.any_type(),
        };
        let depth = 1 + g.rng.below(4) as u32;
        let mut x = g.of(ty, depth);
        let mut text = String::from("SELECT ");
        model::write(&mut x, &mut text);
        text.push_str(" FROM m");
        let prepared = sql::prepare(&text).unwrap();
        let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
        let Node::Query { output, .. } = &plan.0 else {
            panic!("{text}");
        };
        if output[0].value.fails() {
            failing += 1;
            continue;
        }
        safe += 1;
        if let Err(err) = exec::run(&mut tx, plan) {
            panic!("{text}: cannot fail, and failed: {err:?}");
        }
    }
    eprintln!("fails: {safe} cannot fail, {failing} can");
    assert!(
        safe > 300 && failing > 300,
        "{safe} cannot fail, {failing} can"
    );
}

/// A read the order moves (`docs/sql-filter-order-plan.md`, step 2's report): section 3 holds
/// over one read, and the walk takes a column's conjuncts in turn, so a conjunct that cannot
/// fail, moved ahead of a row form, which `Bound::fails` does not list, gives the read its
/// range. As written the read reads nothing and runs; in the order evaluated it reads the
/// NULLs of `r` and divides by row 1's `x`, as a scan does either way. What this build does,
/// before the user's decision at the plan's gate 1.
#[test]
fn a_read_the_order_moves() {
    let (_c, _magoi, db) = setup_tables("sql_filter_order_moved_read");
    make(
        &db,
        &[
            "CREATE TABLE w (id INTEGER PRIMARY KEY, i INTEGER, r REAL, x INTEGER)",
            "CREATE INDEX w_r ON w (r)",
            "INSERT INTO w VALUES (1, 1, NULL, 0), (2, 2, 1.0, 5), (3, 3, 2.0, 5)",
        ],
    );
    let mut tx = db.begin().unwrap();
    let text = "SELECT id FROM w WHERE 10 / x = 2 AND (i, r) IN () AND r IS NULL";
    has_line(&tx, text, &written(), "index w_r: nothing");
    assert_eq!(outcome(&mut tx, text, &written()), Ok(vec![]));
    has_line(&tx, text, &Choices::default(), "index w_r: r IS NULL");
    let divides = Err(("division by zero".into(), "10 / x".into()));
    assert_eq!(outcome(&mut tx, text, &Choices::default()), divides);
    // A scan divides either way.
    for order in [FilterOrder::Written, FilterOrder::CannotFailFirst] {
        assert_eq!(outcome(&mut tx, text, &with(&held(), order)), divides);
    }
}
