//! Ranges made when a read opens (`docs/sql-subqueries-plan.md`, section 8), from the
//! plan: a captured value, an uncorrelated scalar subquery and a set, in each usable
//! form; a plan of constants unchanged; the rank and the 64 with them; a set stopping the
//! walk and staying in the filter; the rule of the set at its edge, by the rows read; a
//! NULL value reading nothing; what is not usable; a made read under a tail, a grouping,
//! an `UPDATE` and a `DELETE`; and at each step of a join. Each read's rows are held to
//! the same statement on a table with no index. The counts of rows read hold this plan's
//! way of reading, which a rewrite of subqueries into joins would change.

use super::joins::{given, sorted};
use super::support::{Sim, plan_with, query, rows_with, run, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::exec::note;
use crate::sql::plan::index::{Form, Operand, Template};
use crate::sql::plan::{Access, Ids, Node, Reading, Reads};
use crate::sql::{self, Params};

/// `t (id, a, b, k)` with indexes on `a`, on `b` and on `(k, b)`, and its twin `s` with
/// none; `v (x)` the values subqueries read; `users` and `orders` of the opening.
fn setup(tx: &mut Tx<Sim>) {
    for text in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, k INTEGER)",
        "CREATE INDEX t_a ON t (a)",
        "CREATE INDEX t_b ON t (b)",
        "CREATE INDEX t_k ON t (k, b)",
        "CREATE TABLE s (id INTEGER, a INTEGER, b INTEGER, k INTEGER)",
        "CREATE TABLE v (x INTEGER)",
        "INSERT INTO v VALUES (2), (4), (NULL), (4)",
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER, total INTEGER)",
        "CREATE INDEX orders_user ON orders (user_id)",
    ] {
        run(tx, text).unwrap();
    }
    let rows: Vec<String> = (1..=200)
        .map(|i| format!("({i}, {}, {}, {})", i % 10, i % 7, i % 3))
        .collect();
    for table in ["t", "s"] {
        run(
            tx,
            &format!("INSERT INTO {table} VALUES {}", rows.join(", ")),
        )
        .unwrap();
    }
    let users: Vec<String> = (1..=1000).map(|i| format!("({i}, 'u{i}')")).collect();
    run(
        tx,
        &format!("INSERT INTO users VALUES {}", users.join(", ")),
    )
    .unwrap();
    let orders: Vec<String> = (1..=300)
        .map(|i| format!("({i}, {}, {})", i % 100 + 1, i % 150 + 1))
        .collect();
    run(
        tx,
        &format!("INSERT INTO orders VALUES {}", orders.join(", ")),
    )
    .unwrap();
}

/// The node of `text`'s plan.
#[track_caller]
fn node(tx: &Tx<Sim>, text: &str) -> Node {
    let prepared = sql::prepare(text).unwrap();
    match sql::create_plan(tx, &prepared, &Params::new()) {
        Ok(plan) => plan.0,
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// How the plan of `text`, a query on one table, reads: `scan`, `index <name>` or `made
/// <name>`, and for a made read its templates' forms in short.
#[track_caller]
fn read(tx: &Tx<Sim>, text: &str) -> String {
    let (access, filter) = match node(tx, text) {
        Node::Query { access, filter, .. }
        | Node::Update { access, filter, .. }
        | Node::Delete { access, filter, .. } => (access, filter),
        other => panic!("{text}: {other:?}"),
    };
    let kept = if filter.is_some() { "" } else { ", no filter" };
    match access {
        Access::Scan => format!("scan{kept}"),
        Access::Index { index, ids, .. } => format!("index {index} {ids:?}{kept}"),
        Access::Made {
            index, values, ids, ..
        } => {
            let forms: Vec<String> = values.iter().map(form).collect();
            format!("made {index} {ids:?} [{}]{kept}", forms.join(", "))
        }
        Access::Merged(merged) => format!("merged {merged:?}{kept}"),
        Access::Skipped(skipped) => format!("skipped {skipped:?}{kept}"),
    }
}

/// A template's form, in short.
fn form(t: &Template) -> String {
    let operand = |o: &Operand| match o {
        Operand::Const(_) => "const",
        Operand::Outer(_) => "outer",
        Operand::Captured(_) => "captured",
        Operand::Scalar(_) => "scalar",
        Operand::Known(_) => "known",
    };
    match &t.form {
        Form::Gives(_) => "gives".into(),
        Form::Compare { op, .. } => format!("{op:?} outer"),
        Form::Value { op, value, .. } => format!("{op:?} {}", operand(value)),
        Form::Between { low, high, .. } => format!("between {} {}", operand(low), operand(high)),
        Form::In(list) => {
            let list: Vec<&str> = list.iter().map(|(o, _)| operand(o)).collect();
            format!("in {}", list.join(" "))
        }
        Form::Set { .. } => "set".into(),
        Form::RowSet { .. } => "row set".into(),
        Form::Quantified { op, all, .. } => {
            format!("{op:?} {}", if *all { "all" } else { "any" })
        }
        Form::Stem { .. } => "stem".into(),
    }
}

/// Asserts that `text` on `t` gives the rows the same statement gives on its twin `s`,
/// at both factors of the two reads.
#[track_caller]
fn same_rows_as_the_twin(tx: &mut Tx<Sim>, text: &str) {
    let twin = text.replace(" FROM t ", " FROM s ");
    let want = sorted(query(tx, &twin));
    for factor in [0, u64::MAX] {
        let plan = node(tx, text);
        let got = crate::sql::exec::run_with(
            tx,
            crate::sql::Plan(plan, crate::sql::plan::Explain::No),
            factor,
        )
        .unwrap()
        .rows()
        .to_vec();
        assert_eq!(sorted(got), want, "{text} at {factor}");
    }
}

#[test]
fn each_usable_form_with_a_value_known_when_the_read_opens() {
    let (_c, _magoi, db) = setup_tables("sql_sub_picking_forms");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let max = "(SELECT max(x) FROM v)";
    let cases = [
        (
            format!("SELECT id FROM t WHERE a = {max}"),
            "made t_a Any [Eq scalar], no filter",
        ),
        (
            format!("SELECT id FROM t WHERE {max} = a"),
            "made t_a Any [Eq scalar], no filter",
        ),
        (
            format!("SELECT id FROM t WHERE a < {max}"),
            "made t_a Any [Lt scalar], no filter",
        ),
        (
            format!("SELECT id FROM t WHERE a <= {max}"),
            "made t_a Any [LtEq scalar], no filter",
        ),
        (
            format!("SELECT id FROM t WHERE {max} < a"),
            "made t_a Any [Gt scalar], no filter",
        ),
        (
            format!("SELECT id FROM t WHERE a >= {max}"),
            "made t_a Any [GtEq scalar], no filter",
        ),
        (
            format!("SELECT id FROM t WHERE a BETWEEN 1 AND {max}"),
            "made t_a Any [between const scalar], no filter",
        ),
        (
            format!("SELECT id FROM t WHERE a IN (1, {max})"),
            "made t_a Any [in const scalar], no filter",
        ),
        // A set: points on its column, and the `IN` stays in the filter.
        (
            "SELECT id FROM t WHERE a IN (SELECT x FROM v)".into(),
            "made t_a Any [set]",
        ),
        // `<>` and a negated `IN` are not usable.
        (format!("SELECT id FROM t WHERE a <> {max}"), "scan"),
        (
            "SELECT id FROM t WHERE a NOT IN (SELECT x FROM v)".into(),
            "scan",
        ),
    ];
    for (text, want) in &cases {
        assert_eq!(read(&tx, text), *want, "{text}");
        same_rows_as_the_twin(&mut tx, text);
    }
    // Constants alone: the plan of today.
    assert_eq!(
        read(&tx, "SELECT id FROM t WHERE a = 4"),
        "index t_a Any, no filter"
    );
    assert_eq!(
        read(
            &tx,
            "SELECT id FROM t WHERE a = 4 AND b < (SELECT 9 FROM v WHERE x = 2)"
        ),
        "index t_a Any"
    );
}

#[test]
fn the_rank_and_the_64() {
    let (_c, _magoi, db) = setup_tables("sql_sub_picking_rank");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // A scalar subquery's value counts as a constant: its points before a range.
    let text = "SELECT id FROM t WHERE b > 3 AND a = (SELECT max(x) FROM v)";
    assert_eq!(read(&tx, text), "made t_a Any [Eq scalar]");
    // A set counts as a range of both bounds: an index with a constant's point first.
    let text = "SELECT id FROM t WHERE a IN (SELECT x FROM v) AND b = 5";
    assert_eq!(read(&tx, text), "index t_b Any");
    let text = "SELECT id FROM t WHERE a IN (SELECT x FROM v) AND b > 5";
    assert_eq!(read(&tx, text), "made t_a Any [set]");
    // Points then a set on the next column, which ends the walk.
    let text = "SELECT id FROM t WHERE k = 1 AND b IN (SELECT x + 1 FROM v)";
    assert_eq!(read(&tx, text), "made t_k Any [gives, set]");
    same_rows_as_the_twin(&mut tx, text);
    // The 64 counts the values the plan can count: 64 points and one value fit; two
    // values take the number past it, and the walk stops before them.
    let list: Vec<String> = (0..64).map(|i| i.to_string()).collect();
    let text = format!(
        "SELECT id FROM t WHERE k IN ({}) AND b = (SELECT max(x) FROM v)",
        list.join(", ")
    );
    assert_eq!(
        read(&tx, &text),
        "made t_k Any [gives, Eq scalar], no filter"
    );
    let text = format!(
        "SELECT id FROM t WHERE k IN ({}) AND b IN ((SELECT max(x) FROM v), (SELECT min(x) FROM v))",
        list.join(", ")
    );
    // On `t_k` the walk stops at `k`; `t_b`, of fewer columns, takes the same rank.
    assert_eq!(read(&tx, &text), "made t_b Any [in scalar scalar]");
    same_rows_as_the_twin(&mut tx, &text);
    // The set is not counted in the 64.
    let text = format!(
        "SELECT id FROM t WHERE k IN ({}) AND b IN (SELECT x FROM v)",
        list.join(", ")
    );
    assert_eq!(read(&tx, &text), "made t_k Any [gives, set]");
    same_rows_as_the_twin(&mut tx, &text);
    // A set's column ends the walk: a point on the column after it is not taken, and
    // an index on that column alone ranks first.
    let text = "SELECT id FROM t WHERE k IN (SELECT x - 3 FROM v WHERE x = 4) AND b = 4";
    assert_eq!(read(&tx, text), "index t_b Any");
    same_rows_as_the_twin(&mut tx, text);
}

/// The plan of `text`, its search of a set priced at `SEARCH`, 100, as before the
/// heuristics plan (`docs/sql-heuristics-plan.md`, section 5: its section off).
fn node_unpriced(tx: &Tx<Sim>, text: &str) -> Node {
    let choices = crate::sql::plan::Choices {
        tuning: Some(crate::sql::plan::Tuning::NONE),
        ..Default::default()
    };
    super::support::plan_with(tx, text, &choices).0
}

/// The rule of the set at its edge with a search priced at `SEARCH`, 100: the section of
/// the heuristics plan that prices it by what it reads taken out.
#[test]
fn the_rule_of_the_set_at_its_edge() {
    let (_c, _magoi, db) = setup_tables("sql_sub_picking_rule");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // `t` has 200 rows: a set's ranges are read where `n * 100 < 200`, one range, and
    // the table is scanned at two.
    let reads = |tx: &mut Tx<Sim>, text: &str| {
        let plan = node_unpriced(tx, text);
        note::take();
        let rows = crate::sql::exec::run_with(
            tx,
            crate::sql::Plan(plan, crate::sql::plan::Explain::No),
            16,
        )
        .unwrap()
        .rows()
        .to_vec();
        (note::take(), rows)
    };
    // One value: one entry of the key read alone, no row (`docs/sql-new-reads-plan.md`,
    // section 14), and `v`'s four rows by the subquery's scan.
    let text = "SELECT id FROM t WHERE id IN (SELECT x FROM v WHERE x = 2)";
    let ((by_id, walked), rows) = reads(&mut tx, text);
    assert_eq!((by_id, walked, rows.len()), (0, 4, 1));
    // Two values: `n * SEARCH` is the table's length, and it is scanned.
    let text = "SELECT id FROM t WHERE id IN (SELECT x FROM v)";
    let ((by_id, walked), rows) = reads(&mut tx, text);
    assert_eq!((by_id, walked, rows.len()), (0, 4 + 200, 2));
    // With a column before the set, each row read by its id: two values, its point's
    // range alone; one value, the ranges of both.
    let by_ids = |tx: &mut Tx<Sim>, text: &str| {
        let plan = node_unpriced(tx, text);
        note::take();
        let rows = crate::sql::exec::run_with(
            tx,
            crate::sql::Plan(plan, crate::sql::plan::Explain::No),
            0,
        )
        .unwrap()
        .rows()
        .to_vec();
        (note::take(), rows)
    };
    let text = "SELECT id FROM t WHERE k = 2 AND b IN (SELECT x FROM v)";
    let ((by_id, walked), rows) = by_ids(&mut tx, text);
    let k2 = (1..=200).filter(|i| i % 3 == 2).count() as u64;
    assert_eq!((by_id, walked), (k2, 4), "the rows of k = 2");
    same_rows_as_the_twin(&mut tx, text);
    assert!(!rows.is_empty());
    let text = "SELECT id FROM t WHERE k = 2 AND b IN (SELECT x FROM v WHERE x = 2)";
    let ((by_id, walked), rows) = by_ids(&mut tx, text);
    let both = (1..=200).filter(|i| i % 3 == 2 && i % 7 == 2).count() as u64;
    assert_eq!((by_id, walked, rows.len() as u64), (both, 4, both));
    // The opening's statement: one row of `users` by its id for each value.
    let text = "SELECT * FROM users WHERE id IN (SELECT user_id FROM orders WHERE total = 150)";
    assert_eq!(read(&tx, text), "made users_pkey Any [set]");
    let ((by_id, walked), rows) = reads(&mut tx, text);
    assert_eq!((by_id, walked), (rows.len() as u64, 300));
    assert_eq!(rows.len(), 2);
    let text = "SELECT * FROM users WHERE id IN (SELECT user_id FROM orders WHERE total > 100)";
    let ((by_id, walked), _) = reads(&mut tx, text);
    assert_eq!(
        (by_id, walked),
        (0, 300 + 1000),
        "past the rule's edge, a scan"
    );
}

/// The rule of the set priced by what its search reads and the table's length
/// (`docs/sql-heuristics-plan.md`, section 5), as the plan's template carries it: on `t`
/// of 200 rows a search of its key costs 11 (`SEARCH_BY_LENGTH`), so a set of 18 values is
/// read as ranges (`198 < 200`) and one of 19 scanned (`209`); under `SEARCH`, 100, both
/// scanned. A made read's template says what its search reads, which its `Debug` form
/// leaves out.
#[test]
fn the_rule_of_the_set_priced_by_its_search() {
    use crate::model::tables::SearchReads;
    use crate::sql::plan::choose::SEARCH_BY_LENGTH;
    let (_c, _magoi, db) = setup_tables("sql_sub_picking_priced");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    assert_eq!(SEARCH_BY_LENGTH.at(200.0), 11.0);
    let walked = |tx: &mut Tx<Sim>, plan: Node| {
        note::take();
        let rows = crate::sql::exec::run_with(
            tx,
            crate::sql::Plan(plan, crate::sql::plan::Explain::No),
            16,
        )
        .unwrap()
        .rows()
        .to_vec();
        (note::take().1, rows.len())
    };
    // Read as ranges, `t`'s rows are its key's entries alone (`docs/sql-new-reads-plan.md`,
    // section 14): `s`'s 200 walked alone.
    for (n, priced, unpriced) in [(18, 200, 200 + 200), (19, 200 + 200, 200 + 200)] {
        let text = format!("SELECT id FROM t WHERE id IN (SELECT id FROM s WHERE id <= {n})");
        let plan = node(&tx, &text);
        let Node::Query {
            access: Access::Made { values, .. },
            ..
        } = &plan
        else {
            panic!("{text}: {plan:?}");
        };
        assert_eq!(values[0].search, Some((SearchReads::None, 10.0)), "{text}");
        assert!(!format!("{plan:?}").contains("search:"), "{text}");
        assert_eq!(walked(&mut tx, plan), (priced, n), "{text}");
        let plan = node_unpriced(&tx, &text);
        assert_eq!(walked(&mut tx, plan), (unpriced, n), "{text}, unpriced");
    }
}

#[test]
fn a_null_value_reads_nothing() {
    let (_c, _magoi, db) = setup_tables("sql_sub_picking_null");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    for text in [
        "SELECT id FROM t WHERE a = (SELECT x FROM v WHERE x IS NULL)",
        "SELECT id FROM t WHERE a BETWEEN (SELECT x FROM v WHERE x IS NULL) AND 5",
        "SELECT id FROM t WHERE a IN (SELECT x FROM v WHERE x IS NULL)",
    ] {
        note::take();
        assert!(query(&mut tx, text).is_empty(), "{text}");
        let (by_id, walked) = note::take();
        assert_eq!((by_id, walked), (0, 4), "{text}: the subquery's scan alone");
    }
    // An `IN` list's NULL is dropped.
    let text = "SELECT id FROM t WHERE a IN ((SELECT x FROM v WHERE x IS NULL), 3)";
    assert_eq!(query(&mut tx, text).len(), 20);
    // A NULL captured value, or a scalar subquery's, finds no row that is NULL in the
    // column.
    for text in [
        "CREATE TABLE n (id INTEGER PRIMARY KEY, a INTEGER)",
        "CREATE INDEX n_a ON n (a)",
        "INSERT INTO n VALUES (1, NULL), (2, 2), (3, NULL)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let text = "SELECT id FROM n WHERE a = (SELECT x FROM v WHERE x IS NULL)";
    assert_eq!(read(&tx, text), "made n_a Any [Eq scalar], no filter");
    assert!(query(&mut tx, text).is_empty());
    let text = "SELECT v.x, (SELECT count(*) FROM n WHERE n.a = v.x) FROM v";
    assert_eq!(
        query(&mut tx, text),
        [
            [Value::Integer(2), Value::Integer(1)],
            [Value::Integer(4), Value::Integer(0)],
            [Value::Null, Value::Integer(0)],
            [Value::Integer(4), Value::Integer(0)],
        ]
    );
}

#[test]
fn what_is_not_usable() {
    let (_c, _magoi, db) = setup_tables("sql_sub_picking_not");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // A correlated subquery is run for each row, and stays in the filter.
    let text = "SELECT id FROM t o WHERE a = (SELECT max(x) FROM v WHERE x < o.b)";
    assert_eq!(read(&tx, text), "scan");
    same_rows_as_the_twin(&mut tx, text);
    // An expression over a subquery's value is not a value.
    let text = "SELECT id FROM t WHERE a = (SELECT max(x) FROM v) + 1";
    assert_eq!(read(&tx, text), "scan");
    // A correlated `IN` is not a set.
    let text = "SELECT id FROM t o WHERE a IN (SELECT x FROM v WHERE x > o.b)";
    assert_eq!(read(&tx, text), "scan");
    same_rows_as_the_twin(&mut tx, text);
}

#[test]
fn a_made_read_under_a_tail_a_grouping_and_a_write() {
    let (_c, _magoi, db) = setup_tables("sql_sub_picking_tail");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // In the index's order, the keys kept, where the index holds them
    // (`docs/sql-ordered-reads-plan.md`, section 9; before it never, the subqueries plan's
    // assumption 18); with the section off, sorted, and the same rows.
    let text = "SELECT a FROM t WHERE a IN (SELECT x FROM v) ORDER BY a LIMIT 3";
    assert_eq!(read(&tx, text), "made t_a InIndexOrder [set]");
    let Node::Query { order, .. } = node(&tx, text) else {
        unreachable!()
    };
    assert_eq!(order.len(), 1);
    let off = crate::sql::plan::Choices {
        in_order: Some(crate::sql::plan::InOrder {
            made: false,
            ..crate::sql::plan::InOrder::ALL
        }),
        ..Default::default()
    };
    let Node::Query { access, .. } = plan_with(&tx, text, &off).0 else {
        unreachable!()
    };
    assert!(
        matches!(
            access,
            Access::Made {
                ids: Ids::Sorted,
                ..
            }
        ),
        "{access:?}"
    );
    let plan = plan_with(&tx, text, &off);
    let sorted = crate::sql::exec::run(&mut tx, plan).unwrap();
    assert_eq!(query(&mut tx, text), sorted.rows());
    let text = "SELECT id FROM t WHERE a = (SELECT max(x) FROM v) LIMIT 3";
    assert_eq!(read(&tx, text), "made t_a Sorted [Eq scalar], no filter");
    let rows = query(&mut tx, text);
    assert_eq!(
        rows,
        [
            [Value::Integer(4)],
            [Value::Integer(14)],
            [Value::Integer(24)]
        ]
    );
    // A `LIMIT` alone takes the rows of lowest id, which a set's two points read in the
    // index's order would not give: orders 1, 101 and 201 are user 2's, 3, 103 and 203
    // user 4's.
    let text = "SELECT id FROM orders WHERE user_id IN (SELECT x FROM v) LIMIT 3";
    assert_eq!(read(&tx, text), "made orders_user Sorted [set]");
    assert_eq!(
        query(&mut tx, text),
        [
            [Value::Integer(1)],
            [Value::Integer(3)],
            [Value::Integer(101)]
        ]
    );
    let text = "SELECT a, count(*) FROM t WHERE a IN (SELECT x FROM v) GROUP BY a";
    assert_eq!(read(&tx, text), "made t_a Sorted [set]");
    same_rows_as_the_twin(&mut tx, text);
    // A write's `WHERE`.
    let text = "UPDATE t SET b = 0 WHERE a = (SELECT max(x) FROM v)";
    assert_eq!(read(&tx, text), "made t_a Any [Eq scalar], no filter");
    let text = "DELETE FROM t WHERE id IN (SELECT x FROM v)";
    assert_eq!(read(&tx, text), "made t_pkey Any [set]");
    assert_eq!(run(&mut tx, text).unwrap().rows_changed(), 2);
    let text = "DELETE FROM t WHERE id IN (SELECT x FROM v) ORDER BY id LIMIT 1";
    assert_eq!(read(&tx, text), "made t_pkey InIndexOrder [set]");
}

#[test]
fn at_each_step_of_a_join() {
    let (_c, _magoi, db) = setup_tables("sql_sub_picking_join");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let steps = |tx: &Tx<Sim>, text: &str| -> Vec<String> {
        let Node::Join { steps, .. } = plan_with(tx, text, &given(&[0, 1], Reads::Lookups)).0
        else {
            unreachable!()
        };
        (steps.iter())
            .map(|s| match &s.read {
                Reading::Held {
                    access: Access::Scan,
                    ..
                } => "scan".to_string(),
                Reading::Held {
                    access: Access::Index { index, .. },
                    ..
                } => format!("held {index}"),
                Reading::Held {
                    access: Access::Made { index, ids, .. },
                    ..
                } => {
                    assert_eq!(*ids, Ids::Sorted);
                    format!("made {index}")
                }
                Reading::Held {
                    access: Access::Merged(merged),
                    ..
                } => format!("merged {merged:?}"),
                Reading::Held {
                    access: Access::Skipped(skipped),
                    ..
                } => format!("skipped {skipped:?}"),
                Reading::Lookup { index, values, .. } => {
                    let forms: Vec<String> = values.iter().map(form).collect();
                    format!("lookup {index} [{}]", forms.join(", "))
                }
            })
            .collect()
    };
    let check = |tx: &mut Tx<Sim>, text: &str, want: &[&str]| {
        assert_eq!(steps(tx, text), want, "{text}");
        let held = rows_with(tx, text, &given(&[0, 1], Reads::Held), 0, u64::MAX).unwrap();
        for factor in [0, u64::MAX] {
            let got = rows_with(tx, text, &given(&[0, 1], Reads::Lookups), factor, u64::MAX);
            assert_eq!(got.unwrap(), held, "{text} at {factor}");
        }
        assert!(!held.is_empty(), "{text}");
    };
    // The first table's read, made at the start.
    let text =
        "SELECT t.id, users.id FROM t JOIN users ON users.id = t.a WHERE t.a IN (SELECT x FROM v)";
    check(&mut tx, text, &["made t_a", "lookup users_pkey [Eq outer]"]);
    // A later table whose values are a subquery's alone: held through a made read, made
    // once.
    let text = "SELECT users.id, t.id FROM users JOIN t ON t.a = (SELECT max(x) FROM v) WHERE users.id < 3";
    check(&mut tx, text, &["held users_pkey", "made t_a"]);
    // A later table looked up from the outer row and a set together.
    let text = "SELECT users.id, t.id FROM users JOIN t ON t.k = users.id AND t.b IN (SELECT x FROM v) WHERE users.id < 3";
    check(
        &mut tx,
        text,
        &["held users_pkey", "lookup t_k [Eq outer, set]"],
    );
}

/// Quantified comparisons (`docs/sql-quantified-plan.md`, section 7): the eight usable
/// forms, each one bound on its column from the least or the greatest value when the read
/// opens, out of the filter; each row of section 7's table by the rows read (by id, so
/// that the count is the range's rows); a column of points before it; an INTEGER column
/// against REAL values at a cut; the forms not usable; under a tail, a grouping and the
/// writes. `w` holds 3 and 6, `rv` 2.5 and 5.5, `z` nothing and `nn` NULLs alone; `v` 2,
/// 4, NULL and 4. `a` is `i % 10`, 20 rows of each value.
#[test]
fn quantified_comparisons_read_from_their_edges() {
    let (_c, _magoi, db) = setup_tables("sql_sub_picking_quantified");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    quantified_tables(&mut tx);
    // The rows read by id and walked, and the rows given, read by id.
    let by_ids = |tx: &mut Tx<Sim>, text: &str| {
        let plan = node(tx, text);
        note::take();
        let rows = crate::sql::exec::run_with(
            tx,
            crate::sql::Plan(plan, crate::sql::plan::Explain::No),
            0,
        )
        .unwrap()
        .rows()
        .len() as u64;
        let (by_id, walked) = note::take();
        (by_id, walked, rows)
    };
    let count = |f: &dyn Fn(i64) -> bool| (1..=200).filter(|&i| f(i % 10)).count() as u64;
    // The eight, by `w`'s two values: `w`'s scan, 2 rows, and the range's rows by id.
    let eight: [(&str, &str, Kept); 9] = [
        ("a > ANY", "Gt any", &|a| a > 3),
        ("a >= ANY", "GtEq any", &|a| a >= 3),
        ("a < ANY", "Lt any", &|a| a < 6),
        ("a <= ANY", "LtEq any", &|a| a <= 6),
        ("a > ALL", "Gt all", &|a| a > 6),
        ("a >= ALL", "GtEq all", &|a| a >= 6),
        ("a < ALL", "Lt all", &|a| a < 3),
        ("a <= ALL", "LtEq all", &|a| a <= 3),
        ("a <= SOME", "LtEq any", &|a| a <= 6),
    ];
    for (form, short, kept) in eight {
        let text = format!("SELECT id FROM t WHERE {form} (SELECT x FROM w)");
        assert_eq!(
            read(&tx, &text),
            format!("made t_a Any [{short}], no filter"),
            "{text}"
        );
        let n = count(kept);
        assert_eq!(by_ids(&mut tx, &text), (n, 2, n), "{text}");
        same_rows_as_the_twin(&mut tx, &text);
    }
    // The rest of section 7's table: an `ANY` of no value and an `ALL` over a NULL read
    // nothing; an `ALL` over no rows reads every row, a NULL in the column included.
    let from_two = count(&|a| a >= 2);
    for (text, want) in [
        (
            "SELECT id FROM t WHERE a > ANY (SELECT x FROM z)",
            (0, 0, 0),
        ),
        (
            "SELECT id FROM t WHERE a < ANY (SELECT x FROM nn)",
            (0, 2, 0),
        ),
        (
            "SELECT id FROM t WHERE a > ALL (SELECT x FROM v)",
            (0, 4, 0),
        ),
        (
            "SELECT id FROM t WHERE a <= ALL (SELECT x FROM nn)",
            (0, 2, 0),
        ),
        (
            "SELECT id FROM t WHERE a > ALL (SELECT x FROM z)",
            (0, 200, 200),
        ),
        (
            "SELECT id FROM t WHERE a >= ANY (SELECT x FROM v)",
            (from_two, 4, from_two),
        ),
    ] {
        assert_eq!(by_ids(&mut tx, text), want, "{text}");
        same_rows_as_the_twin(&mut tx, text);
    }
    // An `ALL` over no rows keeps a row NULL in its column, which a bound would not.
    let text = "SELECT id FROM n WHERE a > ALL (SELECT x FROM z)";
    assert_eq!(read(&tx, text), "made n_a Any [Gt all], no filter");
    assert_eq!(query(&mut tx, text).len(), 3);
    // A column of points before it: `t_k` on `(k, b)`; over no rows the points' ranges
    // alone, every `b` of them.
    let k1b = |f: &dyn Fn(i64) -> bool| (1..=200).filter(|i| i % 3 == 1 && f(i % 7)).count() as u64;
    for (text, want) in [
        (
            "SELECT id FROM t WHERE k = 1 AND b > ALL (SELECT x FROM w WHERE x < 5)",
            k1b(&|b| b > 3),
        ),
        (
            "SELECT id FROM t WHERE k = 1 AND b <= ANY (SELECT x FROM w)",
            k1b(&|b| b <= 6),
        ),
        (
            "SELECT id FROM t WHERE k = 1 AND b > ALL (SELECT x FROM z)",
            k1b(&|_| true),
        ),
        (
            "SELECT id FROM t WHERE k = 1 AND b > ANY (SELECT x FROM z)",
            0,
        ),
    ] {
        assert!(read(&tx, text).starts_with("made t_k Any"), "{text}");
        let (by_id, _, rows) = by_ids(&mut tx, text);
        assert_eq!((by_id, rows), (want, want), "{text}");
        same_rows_as_the_twin(&mut tx, text);
    }
    // Beside a bound of its own column: over no rows the other bound alone, which gives
    // no NULL.
    let text = "SELECT id FROM t WHERE a > ALL (SELECT x FROM z) AND a < 4";
    let n = count(&|a| a < 4);
    assert_eq!(by_ids(&mut tx, text), (n, 0, n));
    same_rows_as_the_twin(&mut tx, text);
    // An INTEGER column against REAL values: cut in the column's order.
    let cuts: [(&str, Kept); 4] = [
        ("a > ANY", &|a| a > 2),
        ("a < ALL", &|a| a < 3),
        ("a <= ANY", &|a| a <= 5),
        ("a >= ALL", &|a| a >= 6),
    ];
    for (form, kept) in cuts {
        let text = format!("SELECT id FROM t WHERE {form} (SELECT x FROM rv)");
        let n = count(kept);
        assert_eq!(by_ids(&mut tx, &text), (n, 2, n), "{text}");
        same_rows_as_the_twin(&mut tx, &text);
    }
    // Not usable: `= ALL`, `<> ANY`, `<> ALL` (`NOT IN`), a correlated one, an operand
    // that is not a bare column; `= ANY` is a set.
    for (text, want) in [
        ("SELECT id FROM t WHERE a = ALL (SELECT x FROM w)", "scan"),
        ("SELECT id FROM t WHERE a <> ANY (SELECT x FROM w)", "scan"),
        ("SELECT id FROM t WHERE a <> ALL (SELECT x FROM w)", "scan"),
        (
            "SELECT id FROM t o WHERE a > ALL (SELECT x FROM w WHERE x < o.b)",
            "scan",
        ),
        (
            "SELECT id FROM t WHERE a + 0 > ALL (SELECT x FROM w)",
            "scan",
        ),
        (
            "SELECT id FROM t WHERE a = ANY (SELECT x FROM w)",
            "made t_a Any [set]",
        ),
        // Usable, but not taken: another index ranks first, and it stays in the filter.
        (
            "SELECT id FROM t WHERE k = (SELECT min(x) FROM v) AND a > ALL (SELECT x FROM w)",
            "made t_k Any [Eq scalar]",
        ),
    ] {
        assert_eq!(read(&tx, text), want, "{text}");
        same_rows_as_the_twin(&mut tx, text);
    }
    // Under a tail and a grouping, sorted; in a write's `WHERE`.
    let text = "SELECT id FROM t WHERE a > ALL (SELECT x FROM w) ORDER BY id LIMIT 3";
    assert_eq!(read(&tx, text), "made t_a Sorted [Gt all], no filter");
    assert_eq!(
        query(&mut tx, text),
        [
            [Value::Integer(7)],
            [Value::Integer(8)],
            [Value::Integer(9)]
        ]
    );
    let text = "SELECT a, count(*) FROM t WHERE a < ANY (SELECT x FROM w) GROUP BY a";
    assert_eq!(read(&tx, text), "made t_a Sorted [Lt any], no filter");
    same_rows_as_the_twin(&mut tx, text);
    let text = "UPDATE t SET b = b WHERE a >= ALL (SELECT x FROM w)";
    assert_eq!(read(&tx, text), "made t_a Any [GtEq all], no filter");
    assert_eq!(
        run(&mut tx, text).unwrap().rows_changed(),
        count(&|a| a >= 6)
    );
    let text = "DELETE FROM t WHERE a > ALL (SELECT x FROM w)";
    assert_eq!(read(&tx, text), "made t_a Any [Gt all], no filter");
    assert_eq!(
        run(&mut tx, text).unwrap().rows_changed(),
        count(&|a| a > 6)
    );
}

/// Which values of a column a quantified comparison keeps.
type Kept<'a> = &'a dyn Fn(i64) -> bool;

/// `w`, `rv`, `z` and `nn` of [`quantified_comparisons_read_from_their_edges`], and `n`,
/// indexed on `a`, with two rows NULL in it.
fn quantified_tables(tx: &mut Tx<Sim>) {
    for text in [
        "CREATE TABLE w (x INTEGER)",
        "INSERT INTO w VALUES (3), (6)",
        "CREATE TABLE rv (x REAL)",
        "INSERT INTO rv VALUES (2.5), (5.5)",
        "CREATE TABLE z (x INTEGER)",
        "CREATE TABLE nn (x INTEGER)",
        "INSERT INTO nn VALUES (NULL), (NULL)",
        "CREATE TABLE n (id INTEGER PRIMARY KEY, a INTEGER)",
        "CREATE INDEX n_a ON n (a)",
        "INSERT INTO n VALUES (1, NULL), (2, 2), (3, NULL)",
    ] {
        run(tx, text).unwrap();
    }
}

/// A quantified comparison's bound at a join's first table, at a later table held
/// through a made read, and in a later table's lookup: the same rows by every read.
#[test]
fn a_quantified_comparison_at_each_step_of_a_join() {
    let (_c, _magoi, db) = setup_tables("sql_sub_picking_quantified_join");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    quantified_tables(&mut tx);
    // Each with the rows it gives, where they are known: an `ALL` over no rows (`z`)
    // reads every row of its table, or the lookup's points whole; an `ALL` over a NULL
    // (`v`) and an `ANY` of NULLs alone (`nn`) read nothing.
    let k = |k: i64| (1..=200).filter(|i| i % 3 == k).count();
    let cases = [
        (
            "SELECT t.id, users.id FROM t JOIN users ON users.id = t.id WHERE t.a > ALL (SELECT x FROM w)",
            "Made { index: \"t_a\"",
            None,
        ),
        (
            "SELECT users.id, t.id FROM users JOIN t ON t.a < ANY (SELECT x FROM w) WHERE users.id < 3",
            "Made { index: \"t_a\"",
            None,
        ),
        (
            "SELECT users.id, t.id FROM users JOIN t ON t.k = users.id AND t.b >= ALL (SELECT x FROM w) WHERE users.id < 3",
            "Lookup { index: \"t_k\"",
            None,
        ),
        (
            "SELECT users.id, t.id FROM users JOIN t ON t.a > ALL (SELECT x FROM z) WHERE users.id < 3",
            "Made { index: \"t_a\"",
            Some(2 * 200),
        ),
        (
            "SELECT users.id, t.id FROM users JOIN t ON t.k = users.id AND t.b >= ALL (SELECT x FROM z) WHERE users.id < 3",
            "Lookup { index: \"t_k\"",
            Some(k(1) + k(2)),
        ),
        (
            "SELECT users.id, t.id FROM users JOIN t ON t.k = users.id AND t.b > ALL (SELECT x FROM v) WHERE users.id < 3",
            "Lookup { index: \"t_k\"",
            Some(0),
        ),
        (
            "SELECT t.id, users.id FROM t JOIN users ON users.id = t.id WHERE t.a < ANY (SELECT x FROM nn)",
            "Made { index: \"t_a\"",
            Some(0),
        ),
    ];
    for (text, shown, rows) in cases {
        let plan = format!(
            "{:?}",
            plan_with(&tx, text, &given(&[0, 1], Reads::Lookups)).0
        );
        assert!(plan.contains(shown), "{text}: {plan}");
        assert!(plan.contains("Quantified { subquery"), "{text}: {plan}");
        let want =
            sorted(rows_with(&mut tx, text, &given(&[0, 1], Reads::Held), 0, u64::MAX).unwrap());
        match rows {
            Some(n) => assert_eq!(want.len(), n, "{text}"),
            None => assert!(!want.is_empty(), "{text}"),
        }
        for reads in [Reads::Lookups, Reads::Chosen] {
            for factor in [0, u64::MAX] {
                let got = rows_with(&mut tx, text, &given(&[0, 1], reads), factor, u64::MAX);
                assert_eq!(sorted(got.unwrap()), want, "{text} {reads:?} at {factor}");
            }
        }
    }
}

/// The quantified plan's opening (`docs/sql-quantified-plan.md`): a made read of the
/// index on `price` from the greatest `basic` price, the rows above it read by id and no
/// other; every row where no product is `basic`; none where a `basic` price is NULL. The
/// subquery's scan of `products` is the 100 rows walked each time.
#[test]
fn the_openings_statement() {
    let (_c, _magoi, db) = setup_tables("sql_sub_picking_opening_all");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE products (id INTEGER PRIMARY KEY, category TEXT, price INTEGER)",
        "CREATE INDEX products_price ON products (price)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let rows: Vec<String> = (1..=100)
        .map(|i| {
            let category = if i <= 5 { "basic" } else { "other" };
            format!("({i}, '{category}', {})", i * 10)
        })
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO products VALUES {}", rows.join(", ")),
    )
    .unwrap();
    let text = "SELECT * FROM products WHERE price > ALL (SELECT price FROM products WHERE category = 'basic')";
    assert_eq!(
        read(&tx, text),
        "made products_price Any [Gt all], no filter"
    );
    let reads = |tx: &mut Tx<Sim>| {
        let plan = node(tx, text);
        note::take();
        let rows = crate::sql::exec::run_with(
            tx,
            crate::sql::Plan(plan, crate::sql::plan::Explain::No),
            0,
        )
        .unwrap()
        .rows()
        .len() as u64;
        let (by_id, walked) = note::take();
        (by_id, walked, rows)
    };
    // Above 50, the greatest `basic` price: 95 rows by id.
    assert_eq!(reads(&mut tx), (95, 100, 95));
    // No `basic` product: every row, by a scan.
    run(
        &mut tx,
        "UPDATE products SET category = 'other' WHERE category = 'basic'",
    )
    .unwrap();
    assert_eq!(reads(&mut tx), (0, 100 + 100, 100));
    // A `basic` price that is NULL: no row is above every price, and none is read.
    run(&mut tx, "INSERT INTO products VALUES (101, 'basic', NULL)").unwrap();
    assert_eq!(reads(&mut tx), (0, 101, 0));
}
