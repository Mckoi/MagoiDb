//! Correlated subqueries (`docs/sql-subqueries-plan.md`, sections 5 to 8 and 11): each
//! form naming an outer column; the captures in the plan, one for a column named twice,
//! a column two queries out; how often one is run (by `exec::note::runs`: one run for
//! each row that reaches it, and in a select item for the window's rows alone, which is
//! this plan's way and a rewrite into joins would change); in an aggregate query, a key
//! and the shown row; a conjunct holding one placed at its table in a join, in every
//! order, and waiting for an outer join's group; the aggregate that reads only the query
//! around it; outer types and collations; and the opening's statement, a made read of
//! the captured value, counted.

use super::joins::{given, rows_of, sorted};
use super::sub_names::setup;
use super::support::{Sim, assert_invalid, at, query, rows_with, run, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::exec::note;
use crate::sql::expr::{Bound, Capture, RowForm};
use crate::sql::plan::{Access, Node, Reads};
use crate::sql::{self, Params};

/// The node of `text`'s plan.
fn node(tx: &Tx<Sim>, text: &str) -> Node {
    let prepared = sql::prepare(text).unwrap();
    sql::create_plan(tx, &prepared, &Params::new()).unwrap().0
}

/// The subqueries of `bound`, outermost first, by a walk of its forms.
fn subqueries(bound: &Bound) -> Vec<&crate::sql::expr::Subquery> {
    let mut found = Vec::new();
    let mut stack = vec![bound];
    while let Some(b) = stack.pop() {
        match b {
            Bound::Scalar(s) | Bound::Exists(s) => found.push(&**s),
            Bound::InSubquery {
                operand, subquery, ..
            } => {
                stack.push(operand);
                found.push(&**subquery);
            }
            Bound::Quantified { operand, rest } => {
                stack.push(operand);
                found.push(&*rest.subquery);
            }
            Bound::Compare { left, right, .. } | Bound::Arithmetic { left, right, .. } => {
                stack.push(left);
                stack.push(right);
            }
            Bound::Not(o) => stack.push(o),
            Bound::Row(form) => match &**form {
                RowForm::InSubquery { subquery, .. } | RowForm::Quantified { subquery, .. } => {
                    found.push(&**subquery)
                }
                RowForm::Element(element) => found.push(&*element.subquery),
                RowForm::Compare { left, right, .. } => stack.extend(left.iter().chain(right)),
                RowForm::Between {
                    operand, low, high, ..
                } => {
                    stack.extend(operand);
                    stack.extend(low.iter().chain(high).map(|(b, _)| b));
                }
                RowForm::In { .. } => {}
            },
            Bound::Logical { operands, .. } => stack.extend(operands),
            _ => {}
        }
    }
    found
}

/// The first select item of a query's node.
fn first_output(node: &Node) -> &Bound {
    &node.output()[0].value
}

#[test]
fn each_form_naming_an_outer_column() {
    let (_c, _magoi, db) = setup_tables("sql_correlated_forms");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let text = "SELECT id, (SELECT max(y) FROM b WHERE b.a_id = a.id) FROM a ORDER BY id";
    assert_eq!(
        query(&mut tx, text),
        [
            vec![Value::Integer(1), Value::Integer(200)],
            vec![Value::Integer(2), Value::Integer(300)],
            vec![Value::Integer(3), Value::Null],
        ]
    );
    let text = "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id) ORDER BY id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1], &[2]]));
    let text = "SELECT id FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id)";
    assert_eq!(query(&mut tx, text), rows_of(&[&[3]]));
    // A correlated `IN`: NULL where a value is NULL and none equals.
    let text = "SELECT id, x * 10 IN (SELECT y FROM b WHERE b.a_id = a.id OR b.a_id IS NULL) FROM a ORDER BY id";
    assert_eq!(
        query(&mut tx, text),
        [
            vec![Value::Integer(1), Value::Boolean(true)],
            vec![Value::Integer(2), Value::Boolean(false)],
            vec![Value::Integer(3), Value::Boolean(false)],
        ]
    );
    let text = "SELECT id, x IN (SELECT a_id * 10 FROM b WHERE b.y > a.x * 10) FROM a ORDER BY id";
    assert_eq!(
        query(&mut tx, text),
        [
            vec![Value::Integer(1), Value::Boolean(true)],
            vec![Value::Integer(2), Value::Boolean(true)],
            vec![Value::Integer(3), Value::Null],
        ]
    );
    // Two rows for one outer row: the error.
    let text = "SELECT (SELECT y FROM b WHERE b.a_id = a.id) FROM a";
    super::subqueries::assert_evaluation(
        run(&mut tx, text),
        "a subquery of more than one row where a value stands",
        at(text, "(SELECT y FROM b WHERE b.a_id = a.id)"),
    );
}

#[test]
fn the_captures() {
    let (_c, _magoi, db) = setup_tables("sql_correlated_captures");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // A column named twice is one capture, a column's position in the query around.
    let text = "SELECT (SELECT count(*) FROM b WHERE b.a_id = a.id AND b.y > a.id) FROM a";
    let plan = node(&tx, text);
    let subs = subqueries(first_output(&plan));
    assert_eq!(subs[0].captures, [Capture::Column(0)]);
    // A column two queries out: the subquery between captures it too, and the inner one
    // takes the value it captured.
    let text =
        "SELECT (SELECT (SELECT a.x + c.z FROM c WHERE c.id = b.id) FROM b WHERE b.id = 1) FROM a";
    let plan = node(&tx, text);
    let middle = subqueries(first_output(&plan))[0];
    assert_eq!(middle.captures, [Capture::Column(1)]);
    let inner = subqueries(first_output(&middle.node))[0];
    // `b.id` is the middle's column 0; `a.x` is its captured value 0.
    let mut captures = inner.captures.clone();
    captures.sort_by_key(|c| format!("{c:?}"));
    assert_eq!(captures, [Capture::Column(0), Capture::Outer(0)]);
    assert_eq!(query(&mut tx, text), rows_of(&[&[17], &[27], &[37]]));
    // A subquery whose own subquery captures only its own columns is not correlated.
    let text = "SELECT (SELECT max((SELECT z FROM c WHERE c.id = b.a_id)) FROM b) FROM a";
    let plan = node(&tx, text);
    assert!(subqueries(first_output(&plan))[0].captures.is_empty());
    note::runs();
    assert_eq!(query(&mut tx, text), rows_of(&[&[8], &[8], &[8]]));
    // Once, and runs of the inner one for its four rows' three values of `a_id`, each
    // kept (`docs/sql-subquery-joins-plan.md`, section 14).
    assert_eq!(note::runs(), 1 + 3);
}

#[test]
fn how_often_one_is_run() {
    // One run for each row that reaches it: this plan's way, not a rule of the results;
    // planned under `Rewrites::Merges`, as a subquery is where none is made a join
    // (`docs/sql-subquery-joins-plan.md`, section 18).
    let (_c, _magoi, db) = setup_tables("sql_correlated_runs");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let runs = |tx: &mut Tx<Sim>, text: &str| {
        note::runs();
        let rows = super::support::query_runs(tx, text);
        (note::runs(), rows.len())
    };
    // Each row of the result, in a select item.
    let text = "SELECT (SELECT count(*) FROM b WHERE b.a_id = a.id) FROM a";
    assert_eq!(runs(&mut tx, text), (3, 3));
    // In a `WHERE`, each row the conjuncts before it keep.
    let text = "SELECT id FROM a WHERE x > 15 AND EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id)";
    assert_eq!(runs(&mut tx, text), (2, 1));
    // In a select item under a tail, the window's rows alone.
    let text =
        "SELECT id, (SELECT count(*) FROM b WHERE b.a_id = a.id) FROM a ORDER BY x DESC LIMIT 1";
    assert_eq!(runs(&mut tx, text), (1, 1));
    // A sort key, for every row kept.
    let text = "SELECT id FROM a ORDER BY (SELECT count(*) FROM b WHERE b.a_id = a.id) LIMIT 1";
    assert_eq!(runs(&mut tx, text), (3, 1));
    // Kept by its captured values (`docs/sql-subquery-joins-plan.md`, section 14): `b`'s
    // four rows hold three values of `a_id`.
    let text = "SELECT (SELECT count(*) FROM a WHERE a.id = b.a_id) FROM b";
    assert_eq!(runs(&mut tx, text), (3, 4));
}

#[test]
fn in_an_aggregate_query() {
    let (_c, _magoi, db) = setup_tables("sql_correlated_aggregate");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // A select item reads the row its group shows: the key, a column of it.
    let text =
        "SELECT a_id, (SELECT x FROM a WHERE a.id = b.a_id) FROM b GROUP BY a_id ORDER BY a_id";
    assert_eq!(
        query(&mut tx, text),
        [
            vec![Value::Null, Value::Null],
            vec![Value::Integer(1), Value::Integer(10)],
            vec![Value::Integer(2), Value::Integer(20)],
        ]
    );
    // The row of the one `max` for a column that is not a key.
    let text =
        "SELECT a_id, max(y), (SELECT b.y - min(z) FROM c) FROM b GROUP BY a_id ORDER BY a_id";
    assert_eq!(
        query(&mut tx, text),
        [
            vec![Value::Null, Value::Integer(400), Value::Integer(393)],
            vec![Value::Integer(1), Value::Integer(200), Value::Integer(193)],
            vec![Value::Integer(2), Value::Integer(300), Value::Integer(293)],
        ]
    );
    // A key: for each source row.
    let text =
        "SELECT count(*) FROM b GROUP BY (SELECT x FROM a WHERE a.id = b.a_id) ORDER BY count(*)";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1], &[1], &[2]]));
    // An aggregate's argument, for each source row.
    let text = "SELECT sum((SELECT x FROM a WHERE a.id = b.a_id)) FROM b";
    assert_eq!(query(&mut tx, text), rows_of(&[&[40]]));
    // An aggregate in a subquery is the subquery's, its argument reading the
    // subquery's columns and the outer ones together; one reading the outer ones alone
    // is refused, at the call.
    let text = "SELECT id, (SELECT sum(b.y * a.x) FROM b WHERE b.a_id = a.id) FROM a ORDER BY id";
    assert_eq!(
        query(&mut tx, text),
        [
            vec![Value::Integer(1), Value::Integer(3000)],
            vec![Value::Integer(2), Value::Integer(6000)],
            vec![Value::Integer(3), Value::Null],
        ]
    );
    for (text, call) in [
        ("SELECT (SELECT sum(a.x) FROM b) FROM a", "sum(a.x)"),
        (
            "SELECT (SELECT count(DISTINCT a.x + 1) FROM b) FROM a",
            "count(DISTINCT a.x + 1)",
        ),
    ] {
        assert_invalid(
            run(&mut tx, text),
            "an aggregate in a subquery that reads only the query around it",
            at(text, call),
        );
    }
    // `count(*)` and an argument of constants are the subquery's.
    let text = "SELECT (SELECT count(*) + sum(1) FROM b WHERE b.a_id = a.id) FROM a WHERE id = 1";
    assert_eq!(query(&mut tx, text), rows_of(&[&[4]]));
}

#[test]
fn a_conjunct_in_a_join() {
    let (_c, _magoi, db) = setup_tables("sql_correlated_join");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // A conjunct that holds a correlated subquery reads the tables it captures, and is
    // placed at them: the same rows by every order and read.
    let text = "SELECT a.id, c.id FROM a, c WHERE EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id AND b.y > c.z * 20)";
    let want = sorted(rows_of(&[&[1, 1], &[1, 2], &[2, 1], &[2, 2]]));
    for order in [[0, 1], [1, 0]] {
        for reads in [Reads::Held, Reads::Lookups, Reads::Chosen] {
            let got = rows_with(&mut tx, text, &given(&order, reads), 16, u64::MAX).unwrap();
            assert_eq!(sorted(got), want, "{order:?} {reads:?}");
        }
    }
    // Placed at `a`'s step, before `c` is read: one run for each row of `a` alone.
    let text = "SELECT a.id, c.id FROM a, c WHERE EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id)";
    note::runs();
    let got = rows_with(&mut tx, text, &given(&[0, 1], Reads::Held), 16, u64::MAX).unwrap();
    assert_eq!((note::runs(), got.len()), (3, 4));
    // Waiting for an outer join's group: it sees the group's NULLs.
    let text = "SELECT a.id, c.id FROM a LEFT JOIN c ON c.id = a.id WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.y = c.z)";
    assert_eq!(
        sorted(query(&mut tx, text)),
        sorted(vec![
            vec![Value::Integer(1), Value::Integer(1)],
            vec![Value::Integer(2), Value::Integer(2)],
            vec![Value::Integer(3), Value::Null],
        ])
    );
}

/// A quantified comparison naming an outer column (`docs/sql-quantified-plan.md`,
/// section 5): its captures in the plan; a conjunct that holds one placed at the tables
/// it reads, by every order and read; waiting for an outer join's group.
#[test]
fn a_quantified_comparison() {
    let (_c, _magoi, db) = setup_tables("sql_correlated_quantified");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let text = "SELECT a.x > ALL (SELECT y / 10 FROM b WHERE b.a_id = a.id AND b.y > a.id) FROM a";
    let plan = node(&tx, text);
    let subs = subqueries(first_output(&plan));
    assert_eq!(subs[0].captures, [Capture::Column(0)]);
    assert!(
        format!("{plan:?}")
            .contains("Quantified { operand: Column(1), rest: Quantified { op: Gt, all: true")
    );
    // `a.x` is 10, 20 and 30; `b.y / 10` of `a`'s rows 10 and 20, 30, and none.
    let text = "SELECT id, x >= ALL (SELECT y / 10 FROM b WHERE b.a_id = a.id) FROM a ORDER BY id";
    assert_eq!(
        query(&mut tx, text),
        [
            vec![Value::Integer(1), Value::Boolean(false)],
            vec![Value::Integer(2), Value::Boolean(false)],
            vec![Value::Integer(3), Value::Boolean(true)],
        ]
    );
    // Placed at the tables it reads: the same rows by every order and read.
    let text =
        "SELECT a.id, c.id FROM a, c WHERE c.z * 20 < ANY (SELECT y FROM b WHERE b.a_id = a.id)";
    let want = sorted(query(&mut tx, text));
    assert_eq!(want, sorted(rows_of(&[&[1, 1], &[1, 2], &[2, 1], &[2, 2]])));
    for order in [[0, 1], [1, 0]] {
        for reads in [Reads::Held, Reads::Lookups, Reads::Chosen] {
            let got = rows_with(&mut tx, text, &given(&order, reads), 16, u64::MAX).unwrap();
            assert_eq!(sorted(got), want, "{order:?} {reads:?}");
        }
    }
    // Waiting for an outer join's group: `c`'s NULLs, `ALL` over no rows TRUE.
    let text = "SELECT a.id, c.id FROM a LEFT JOIN c ON c.id = a.id WHERE c.z > ALL (SELECT y FROM b WHERE b.y = c.z)";
    assert_eq!(
        sorted(query(&mut tx, text)),
        sorted(vec![
            vec![Value::Integer(1), Value::Integer(1)],
            vec![Value::Integer(2), Value::Integer(2)],
            vec![Value::Integer(3), Value::Null],
        ])
    );
}

#[test]
fn outer_types_and_collations() {
    let (_c, _magoi, db) = setup_tables("sql_correlated_collations");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    // `b.name = a.name` in a subquery is compared as in a join: two columns of
    // different collations, refused.
    let text = "SELECT (SELECT count(*) FROM b WHERE b.name = a.name) FROM a";
    assert_invalid(
        run(&mut tx, text),
        "two columns of different collations compared: write `COLLATE`",
        at(text, "b.name = a.name"),
    );
    let text = "SELECT id, (SELECT count(*) FROM b WHERE b.name = a.name COLLATE nocase) FROM a ORDER BY id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1, 1], &[2, 1], &[3, 0]]));
    // An outer column's type: `'x' = a.id` is refused in a subquery as outside one.
    let text = "SELECT (SELECT 1 FROM b WHERE 'x' = a.id) FROM a";
    assert!(matches!(run(&mut tx, text), Err(sql::Error::Type { .. })));
}

#[test]
fn the_openings_select_item() {
    let (_c, _magoi, db) = setup_tables("sql_correlated_opening");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER, total INTEGER)",
        "CREATE INDEX orders_user ON orders (user_id)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let users: Vec<String> = (1..=20).map(|i| format!("({i}, 'u{i}')")).collect();
    run(
        &mut tx,
        &format!("INSERT INTO users VALUES {}", users.join(", ")),
    )
    .unwrap();
    // 20 orders of each user, among 1,600: few enough to be read by id (`20 * 10 <
    // 1,600`).
    let orders: Vec<String> = (1..=1600)
        .map(|i| format!("({i}, {}, {})", i % 80 + 1, i))
        .collect();
    run(
        &mut tx,
        &format!("INSERT INTO orders VALUES {}", orders.join(", ")),
    )
    .unwrap();
    let text = "SELECT u.name, (SELECT count(*) FROM orders o WHERE o.user_id = u.id) AS n FROM users u WHERE u.id <= 3";
    // The subquery reads `orders_user` at the one point its captured value makes.
    let plan = node(&tx, text);
    let sub = subqueries(first_output_named(&plan, "n"))[0];
    assert_eq!(sub.captures, [Capture::Column(0)]);
    match &sub.node {
        Node::Query {
            access: Access::Made { index, values, .. },
            filter: None,
            ..
        } => {
            assert_eq!(index, "orders_user");
            assert_eq!(values.len(), 1);
        }
        other => panic!("{other:?}"),
    }
    // For each row of the result, that user's 20 orders' entries read alone, no row
    // (`docs/sql-new-reads-plan.md`, section 14), and no other; the three users by a walk of
    // their range.
    note::take();
    let rows = query(&mut tx, text);
    let (by_id, walked) = note::take();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|r| r[1] == Value::Integer(20)));
    assert_eq!((by_id, walked), (0, 3));
}

/// The value of the select item named `name`.
fn first_output_named<'a>(node: &'a Node, name: &str) -> &'a Bound {
    &node.output().iter().find(|o| o.name == name).unwrap().value
}

/// A form over rows naming an outer column (`docs/sql-row-values-plan.md`, sections 5 and
/// 6): its captures in the plan, a row subquery's elements one subquery of one number;
/// a conjunct that holds one placed at the tables it reads, by every order and read.
#[test]
fn a_form_over_rows() {
    let (_c, _magoi, db) = setup_tables("sql_correlated_rows");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let text = "SELECT (a.id, a.x) IN (SELECT a_id, y / 10 FROM b WHERE b.a_id = a.id) FROM a";
    let plan = node(&tx, text);
    let subs = subqueries(first_output(&plan));
    assert_eq!(subs[0].captures, [Capture::Column(0)]);
    // A row subquery's elements: one number, the same captures.
    let text = "SELECT (a.x, a.id) < (SELECT max(y), a.id FROM b WHERE b.a_id = a.id) FROM a";
    let plan = node(&tx, text);
    let subs = subqueries(first_output(&plan));
    assert_eq!(subs.len(), 2);
    assert_eq!(subs[0].id, subs[1].id);
    assert_eq!(subs[0].captures, [Capture::Column(0)]);
    // Placed at the tables they read: the same rows by every order and read.
    for text in [
        "SELECT a.id, c.id FROM a, c WHERE (c.z * 20, a.id) < ANY (SELECT y, a_id FROM b WHERE b.a_id = a.id)",
        "SELECT a.id, c.id FROM a, c WHERE (a.id, c.id) IN (SELECT a_id, 1 FROM b WHERE b.y > a.x * 10)",
        "SELECT a.id, c.id FROM a, c WHERE (a.x * 20, c.id) = (SELECT max(y), 2 FROM b WHERE b.a_id = a.id)",
    ] {
        let want = sorted(query(&mut tx, text));
        assert!(!want.is_empty(), "{text}");
        for order in [[0, 1], [1, 0]] {
            for reads in [Reads::Held, Reads::Lookups, Reads::Chosen] {
                let got = rows_with(&mut tx, text, &given(&order, reads), 16, u64::MAX).unwrap();
                assert_eq!(sorted(got), want, "{text}: {order:?} {reads:?}");
            }
        }
    }
    // Waiting for an outer join's group: `c`'s NULLs, a row of them IN nothing.
    let text = "SELECT a.id, c.id FROM a LEFT JOIN c ON c.id = a.id WHERE (c.z, a.id) NOT IN (SELECT y, a_id FROM b WHERE b.y = c.z)";
    assert_eq!(
        sorted(query(&mut tx, text)),
        sorted(vec![
            vec![Value::Integer(1), Value::Integer(1)],
            vec![Value::Integer(2), Value::Integer(2)],
            vec![Value::Integer(3), Value::Null],
        ])
    );
}

/// A correlated compound (`docs/sql-union-plan.md`, sections 5 to 7): both arms naming
/// the outer row, against the same statement with the outer values written in; one
/// capture for the column both arms name, one for each of two; run for each row that
/// reaches it; and `EXISTS` over one.
#[test]
fn a_correlated_compound() {
    let (_c, _magoi, db) = setup_tables("sql_correlated_union");
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    let compound = |id: &str| {
        format!(
            "SELECT y / 10 FROM b WHERE b.a_id = {id} \
             UNION SELECT z * 10 - 50 FROM c WHERE c.id = {id} - 1"
        )
    };
    // `a` (1, 10), (2, 20) and (3, 30): for 1 the first arm gives 10 and 20; for 2 the
    // first 30 and the second 20; for 3 the second 30.
    let text = format!(
        "SELECT id FROM a WHERE x + 10 IN ({}) ORDER BY id",
        compound("a.id")
    );
    let got = query(&mut tx, &text);
    assert_eq!(got, rows_of(&[&[1], &[2]]));
    for (id, x) in [(1, 10), (2, 20), (3, 30)] {
        let alone = format!(
            "SELECT {x} + 10 IN ({}) FROM a WHERE id = 1",
            compound(&id.to_string())
        );
        let kept = got.contains(&vec![Value::Integer(id)]);
        assert_eq!(query(&mut tx, &alone), [[Value::Boolean(kept)]], "{alone}");
    }
    // One capture for the column both arms name, in one numbering.
    let plan = node(&tx, &text);
    let Node::Query {
        filter: Some(filter),
        ..
    } = &plan
    else {
        panic!("{plan:?}");
    };
    let sub = subqueries(filter)[0];
    assert_eq!(sub.captures, [Capture::Column(0)]);
    let text = "SELECT id FROM a WHERE x IN (SELECT y / 10 FROM b WHERE b.a_id = a.id \
        UNION ALL SELECT z FROM c WHERE c.z < a.x) ORDER BY id";
    let plan = node(&tx, text);
    let Node::Query {
        filter: Some(filter),
        ..
    } = &plan
    else {
        panic!("{plan:?}");
    };
    let sub = subqueries(filter)[0];
    assert_eq!(sub.captures, [Capture::Column(0), Capture::Column(1)]);
    assert!(format!("{:?}", sub.node).contains("Outer(1)"));
    // For 1, 10 and 20 then `c`'s 7 and 8 under 10; for 2, 30 then 7 and 8; for 3, 7 and 8.
    assert_eq!(query(&mut tx, text), rows_of(&[&[1]]));
    // Run for each row that reaches it.
    note::runs();
    query(&mut tx, text);
    assert_eq!(note::runs(), 3);
    let text = "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id \
        UNION ALL SELECT 1 FROM c WHERE c.id = a.id + 10) ORDER BY id";
    assert_eq!(query(&mut tx, text), rows_of(&[&[1], &[2]]));
}
