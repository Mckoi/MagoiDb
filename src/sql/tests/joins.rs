//! Joins (`docs/sql-joins-plan.md`, sections 3 to 7): the kinds of join, the joined row
//! and its result columns, each `ON`'s place, the loops' order by every read, what is
//! read, parameters, and the refusals and their order.

use super::support::{
    Sim, assert_invalid, assert_unsupported, at, plan_with, query, query_with, rows_with, run,
    setup_tables,
};
use crate::model::tables::{Tx, Type, Value};
use crate::sql::exec::{HOLD_BYTES, WALK_FACTOR, note};
use crate::sql::expr::bind::OUTSIDE;
use crate::sql::plan::{Choices, LoopOrder, Reads};
use crate::sql::{Error, NameError, Params};

/// The tables of section 21: `a (id, x)` of 3 rows, `b (id, a_id, y)` of 4 and `c (id,
/// b_id, z)` of 4, two rows of `c` matching no row of `b`; each with its primary key's
/// index and no other.
pub(super) fn abc(tx: &mut Tx<Sim>) {
    for text in [
        "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER)",
        "CREATE TABLE b (id INTEGER PRIMARY KEY, a_id INTEGER, y INTEGER)",
        "CREATE TABLE c (id INTEGER PRIMARY KEY, b_id INTEGER, z INTEGER)",
        "INSERT INTO a VALUES (1, 10), (2, 20), (3, 30)",
        "INSERT INTO b VALUES (1, 1, 100), (2, 1, 200), (3, 2, 300), (4, NULL, 400)",
        "INSERT INTO c VALUES (1, 1, 7), (2, 3, 8), (3, 9, 9), (4, NULL, 6)",
    ] {
        run(tx, text).unwrap();
    }
}

/// A row of INTEGERs, `None` a NULL.
pub(super) fn ints(values: &[Option<i64>]) -> Vec<Value> {
    values
        .iter()
        .map(|v| v.map_or(Value::Null, Value::Integer))
        .collect()
}

/// Rows of INTEGERs that are never NULL.
pub(super) fn rows_of(rows: &[&[i64]]) -> Vec<Vec<Value>> {
    rows.iter()
        .map(|r| r.iter().map(|&i| Value::Integer(i)).collect())
        .collect()
}

/// `rows` sorted, for a comparison that does not rest on their order.
pub(super) fn sorted(mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    rows.sort_by_key(|r| format!("{r:?}"));
    rows
}

/// A plan's `Debug` form with every span left out, so that two statements whose texts
/// differ can be compared.
pub(super) fn without_spans(plan: &crate::sql::Plan) -> String {
    let text = format!("{plan:?}");
    let mut out = String::new();
    let mut rest = text.as_str();
    while let Some(i) = rest.find("span: Span {") {
        out.push_str(&rest[..i]);
        let end = rest[i..].find('}').expect("a span ends") + i + 1;
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// The choices of an order given and the reads.
pub(super) fn given(order: &[usize], reads: Reads) -> Choices {
    Choices {
        order: LoopOrder::Given(order.to_vec()),
        reads,
        lengths: None,
        ..Default::default()
    }
}

#[test]
fn a_cross_join_by_a_comma_and_by_cross_join() {
    let (_c, _magoi, db) = setup_tables("sql_joins_cross");
    let mut tx = db.begin().unwrap();
    abc(&mut tx);
    // `CROSS JOIN` holds its order: `a` outside `b`, each by row id.
    let mut want = Vec::new();
    for a in 1..=3 {
        for b in 1..=4 {
            want.push(vec![Value::Integer(a), Value::Integer(b)]);
        }
    }
    let cross = query(&mut tx, "SELECT a.id, b.id FROM a CROSS JOIN b");
    assert_eq!(cross, want);
    let comma = query(&mut tx, "SELECT a.id, b.id FROM a, b");
    assert_eq!(sorted(comma), sorted(want.clone()));
    // In the order `b` outside `a`, the comma's rows come `b` by `b`.
    let text = "SELECT a.id, b.id FROM a, b";
    let got = rows_with(&mut tx, text, &given(&[1, 0], Reads::Held), 0, u64::MAX).unwrap();
    let mut by_b = want.clone();
    by_b.sort_by_key(|r| format!("{:?}{:?}", r[1], r[0]));
    assert_eq!(got, by_b);
    // `JOIN ... ON TRUE` is a cross join too.
    let on = query(&mut tx, "SELECT a.id, b.id FROM a JOIN b ON TRUE");
    assert_eq!(sorted(on), sorted(want));
}

#[test]
fn an_on_and_a_where_are_one_plan() {
    let (_c, _magoi, db) = setup_tables("sql_joins_one_plan");
    let mut tx = db.begin().unwrap();
    abc(&mut tx);
    let on = "SELECT * FROM a JOIN b ON b.a_id = a.id AND a.x > 5";
    let comma = "SELECT * FROM a, b WHERE b.a_id = a.id AND a.x > 5";
    let plans = [on, comma].map(|text| without_spans(&plan_with(&tx, text, &Choices::default())));
    assert_eq!(plans[0], plans[1]);
    let want = rows_of(&[
        &[1, 10, 1, 1, 100],
        &[1, 10, 2, 1, 200],
        &[2, 20, 3, 2, 300],
    ]);
    assert_eq!(sorted(query(&mut tx, on)), want);
    assert_eq!(sorted(query(&mut tx, comma)), want);
}

#[test]
fn three_and_four_tables_and_a_table_joined_to_itself() {
    let (_c, _magoi, db) = setup_tables("sql_joins_three");
    let mut tx = db.begin().unwrap();
    abc(&mut tx);
    let three = "SELECT a.id, b.id, c.id FROM a JOIN b ON b.a_id = a.id JOIN c ON c.b_id = b.id";
    assert_eq!(
        sorted(query(&mut tx, three)),
        rows_of(&[&[1, 1, 1], &[2, 3, 2]])
    );
    let four = "SELECT a.id, b.id, c.id, d.x FROM a JOIN b ON b.a_id = a.id \
        JOIN c ON c.b_id = b.id JOIN a AS d ON d.id = c.id + 1";
    assert_eq!(
        sorted(query(&mut tx, four)),
        rows_of(&[&[1, 1, 1, 20], &[2, 3, 2, 30]])
    );
    let itself = "SELECT x.id, y.id FROM a x JOIN a y ON y.id = x.id + 1";
    assert_eq!(sorted(query(&mut tx, itself)), rows_of(&[&[1, 2], &[2, 3]]));
    let itself = "SELECT x.id, y.id FROM a x, a y WHERE x.id < y.id";
    assert_eq!(
        sorted(query(&mut tx, itself)),
        rows_of(&[&[1, 2], &[1, 3], &[2, 3]])
    );
}

#[test]
fn system_tables_joined() {
    let (_c, _magoi, db) = setup_tables("sql_joins_system");
    let mut tx = db.begin().unwrap();
    abc(&mut tx);
    // A system table joined to a table of the partition.
    let text = "SELECT t.name, a.id FROM system.tables t JOIN a ON t.name = 'a' AND a.x = 20";
    assert_eq!(
        query(&mut tx, text),
        vec![vec![Value::text("a"), Value::Integer(2)]]
    );
    // Each table of the partition with its count of columns.
    let text = "SELECT t.name, c.name FROM system.tables t, system.columns c \
        WHERE c.schema = t.schema AND c.table_name = t.name AND t.schema = '' AND c.position = 2";
    let mut got = query(&mut tx, text);
    got.sort_by_key(|r| format!("{r:?}"));
    let want: Vec<Vec<Value>> = [("a", "x"), ("b", "a_id"), ("c", "b_id")]
        .iter()
        .map(|(t, c)| vec![Value::text(*t), Value::text(*c)])
        .collect();
    assert_eq!(got, want);
}

#[test]
fn the_result_columns() {
    let (_c, _magoi, db) = setup_tables("sql_joins_columns");
    let mut tx = db.begin().unwrap();
    abc(&mut tx);
    run(&mut tx, "CREATE TABLE n (t TEXT, r REAL)").unwrap();
    run(&mut tx, "INSERT INTO n VALUES ('one', 1.5)").unwrap();
    let names = |tx: &mut Tx<Sim>, text: &str| {
        let result = run(tx, text).unwrap();
        (result.columns().to_vec(), result.types().to_vec())
    };
    let int = Some(Type::Integer);
    // `*`: every column, in the order written, whatever the loops; two named `id`.
    assert_eq!(
        names(&mut tx, "SELECT * FROM b, n"),
        (
            ["id", "a_id", "y", "t", "r"].map(String::from).to_vec(),
            vec![int, int, int, Some(Type::Text), Some(Type::Real)]
        )
    );
    // `t.*` the columns of one source; a column its stored name; an expression its text.
    assert_eq!(
        names(&mut tx, "SELECT n.*, A.ID, b.y + 1, b.id AS k FROM a, n, b").0,
        ["t", "r", "id", "b.y + 1", "k"].map(String::from).to_vec()
    );
    // The columns in the order written under an order of the loops that is not.
    let text = "SELECT * FROM a CROSS JOIN n";
    let want = vec![
        vec![
            Value::Integer(1),
            Value::Integer(10),
            Value::text("one"),
            Value::Real(1.5),
        ],
        vec![
            Value::Integer(2),
            Value::Integer(20),
            Value::text("one"),
            Value::Real(1.5),
        ],
        vec![
            Value::Integer(3),
            Value::Integer(30),
            Value::text("one"),
            Value::Real(1.5),
        ],
    ];
    assert_eq!(query(&mut tx, text), want);
    let text = "SELECT * FROM a, n";
    let got = rows_with(&mut tx, text, &given(&[1, 0], Reads::Held), 0, u64::MAX).unwrap();
    assert_eq!(got, want);
}

#[test]
fn each_on_in_its_place() {
    let (_c, _magoi, db) = setup_tables("sql_joins_on");
    let mut tx = db.begin().unwrap();
    abc(&mut tx);
    // An `ON` after a comma names the table before it: the flat reading.
    let text = "SELECT a.id, b.id, c.id FROM a, b JOIN c ON c.b_id = b.id AND a.id = 1";
    assert_eq!(
        sorted(query(&mut tx, text)),
        rows_of(&[&[1, 1, 1], &[1, 3, 2]])
    );
    // An `ON` of constants alone: a cross join, or nothing.
    let text = "SELECT a.id, b.id FROM a JOIN b ON 1 = 0";
    assert!(query(&mut tx, text).is_empty());
    let text = "SELECT a.id, b.id FROM a JOIN b ON NULL";
    assert!(query(&mut tx, text).is_empty());
    // A NULL in a joined column matches nothing.
    let text = "SELECT b.id, c.id FROM b JOIN c ON c.b_id = b.id";
    assert_eq!(sorted(query(&mut tx, text)), rows_of(&[&[1, 1], &[3, 2]]));
    // A conjunct of the `WHERE` on the first table and one of an `ON` on the second, a
    // joining one in each.
    let text = "SELECT a.id, b.id FROM a JOIN b ON b.y > 150 AND b.a_id = a.id WHERE a.x < 25";
    assert_eq!(sorted(query(&mut tx, text)), rows_of(&[&[1, 2], &[2, 3]]));
}

#[test]
fn the_loops_order_by_every_read() {
    let (_c, _magoi, db) = setup_tables("sql_joins_reads");
    let mut tx = db.begin().unwrap();
    abc(&mut tx);
    run(&mut tx, "CREATE INDEX b_a ON b (a_id)").unwrap();
    run(&mut tx, "CREATE INDEX c_b ON c (b_id)").unwrap();
    let text = "SELECT a.id, b.id, c.id FROM a, b, c WHERE b.a_id = a.id AND c.b_id = b.id \
        OR c.z > 6";
    let orders: [&[usize]; 3] = [&[0, 1, 2], &[2, 1, 0], &[1, 0, 2]];
    for order in orders {
        let held = rows_with(&mut tx, text, &given(order, Reads::Held), 0, u64::MAX).unwrap();
        assert!(held.len() > 3, "{held:?}");
        for reads in [Reads::Held, Reads::Lookups, Reads::Chosen] {
            for factor in [0, WALK_FACTOR, u64::MAX] {
                for budget in [0, 64, HOLD_BYTES] {
                    let got = rows_with(&mut tx, text, &given(order, reads), factor, budget);
                    assert_eq!(got.unwrap(), held, "{order:?} {reads:?} {factor} {budget}");
                }
            }
        }
    }
    // A join looked up through an index, in either order.
    let text = "SELECT a.id, b.id FROM a JOIN b ON b.a_id = a.id";
    let ab = rows_with(&mut tx, text, &given(&[0, 1], Reads::Lookups), 0, u64::MAX).unwrap();
    assert_eq!(ab, rows_of(&[&[1, 1], &[1, 2], &[2, 3]]));
    let ba = rows_with(&mut tx, text, &given(&[1, 0], Reads::Lookups), 0, u64::MAX).unwrap();
    assert_eq!(ba, rows_of(&[&[1, 1], &[1, 2], &[2, 3]]));
}

#[test]
fn a_later_table_is_read_once_and_not_when_no_row_reaches_it() {
    let (_c, _magoi, db) = setup_tables("sql_joins_read_once");
    let mut tx = db.begin().unwrap();
    abc(&mut tx);
    let choices = given(&[0, 1], Reads::Held);
    note::take();
    let text = "SELECT a.id, b.id FROM a CROSS JOIN b";
    assert_eq!(
        rows_with(&mut tx, text, &choices, 0, u64::MAX)
            .unwrap()
            .len(),
        12
    );
    // `a`'s 3 rows, and `b`'s 4 once.
    assert_eq!(note::take(), (0, 7));
    let text = "SELECT a.id, b.id FROM a CROSS JOIN b WHERE a.x > 100";
    assert!(
        rows_with(&mut tx, text, &choices, 0, u64::MAX)
            .unwrap()
            .is_empty()
    );
    assert_eq!(note::take(), (0, 3));
    // A conjunct on `b` that would fail is never evaluated.
    let text = "SELECT a.id, b.id FROM a CROSS JOIN b WHERE a.x > 100 AND 1 / (b.y - b.y) = 1";
    assert!(
        rows_with(&mut tx, text, &choices, 0, u64::MAX)
            .unwrap()
            .is_empty()
    );
    // Read again under a budget of no bytes: `b`'s 4 rows for each of `a`'s 3.
    let text = "SELECT a.id, b.id FROM a CROSS JOIN b";
    note::take();
    assert_eq!(rows_with(&mut tx, text, &choices, 0, 0).unwrap().len(), 12);
    // The first read of `b`, to hold it, stops at its first row.
    assert_eq!(note::take(), (0, 3 + 1 + 3 * 4));
}

#[test]
fn parameters_in_the_order_of_the_text() {
    let (_c, _magoi, db) = setup_tables("sql_joins_params");
    let mut tx = db.begin().unwrap();
    abc(&mut tx);
    let text = "SELECT ?, a.id FROM a JOIN b ON b.a_id = a.id AND b.y > ? WHERE a.x < ?";
    let params = Params::positional([5, 150, 15].map(Value::Integer));
    assert_eq!(query_with(&mut tx, text, &params), rows_of(&[&[5, 1]]));
}

#[test]
fn the_refusals_and_their_order() {
    let (_c, _magoi, db) = setup_tables("sql_joins_refused");
    let mut tx = db.begin().unwrap();
    abc(&mut tx);
    let text = "SELECT * FROM a FULL JOIN b ON TRUE";
    assert_unsupported(run(&mut tx, text), "FULL JOIN", Some(at(text, "b")));
    // A subquery in `FROM` runs (`docs/sql-subqueries-plan.md`), and so does a `UNION`
    // inside it (`docs/sql-union-plan.md`): `b`'s four rows and `c`'s, none equal, for
    // each row of `a`.
    let text = "SELECT * FROM a JOIN (SELECT * FROM b UNION SELECT * FROM c) s ON TRUE";
    assert_eq!(query(&mut tx, text).len(), 3 * 8);
    // The parts before the forms, in the order written.
    let text = "SELECT max(nope) FROM a LEFT JOIN b ON TRUE FULL JOIN c ON sum(1) = 1, \
        (SELECT 1 FROM a) s";
    assert_unsupported(run(&mut tx, text), "FULL JOIN", Some(at(text, "c")));
    // The forms before the tables: an aggregate in an `ON`, at the call.
    let text = "SELECT * FROM nope JOIN b ON sum(b.y) > 1";
    assert_invalid(run(&mut tx, text), OUTSIDE, at(text, "sum(b.y)"));
    // The select items' forms before an `ON`'s, and an `ON`'s before the `WHERE`'s.
    let text = "SELECT * FROM a JOIN b ON max(b.y) > 1 WHERE count(*) > 1";
    assert_invalid(run(&mut tx, text), OUTSIDE, at(text, "max(b.y)"));
    // Every table before a name, and before a second source of one name.
    let text = "SELECT nocol FROM a, a JOIN nope ON TRUE";
    super::support::assert_name(
        run(&mut tx, text),
        NameError::NoTable,
        "nope",
        at(text, "nope"),
    );
    // Two sources of one name: at the alias, or at the name.
    let what = "two tables of one name in FROM: give one an alias";
    let text = "SELECT * FROM a, b AS a";
    assert_invalid(run(&mut tx, text), what, at(text, "a"));
    let text = "SELECT * FROM a, A";
    assert_invalid(run(&mut tx, text), what, at(text, "A"));
    let text = "SELECT * FROM a x, b \"X\"";
    assert_invalid(run(&mut tx, text), what, at(text, "\"X\""));
    let text = "SELECT * FROM system.tables, system.tables";
    assert_invalid(run(&mut tx, text), what, at(text, "tables"));
    // The names before an `ON`'s type; the select items bound before the `ON`.
    let text = "SELECT nocol FROM a JOIN b ON b.y";
    super::support::assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "nocol",
        at(text, "nocol"),
    );
    let text = "SELECT a.id FROM a JOIN b ON b.y";
    match run(&mut tx, text).unwrap_err() {
        Error::Type { what, found, span } => {
            assert_eq!(
                (what, found, span),
                (
                    "`ON` takes a BOOLEAN",
                    vec![Some(Type::Integer)],
                    at(text, "b.y")
                )
            );
        }
        err => panic!("{err:?}"),
    }
    // Each `ON` from left to right, then the `WHERE`.
    let text = "SELECT a.id FROM a JOIN b ON nope1 = 1 JOIN c ON nope2 = 1 WHERE nope3 = 1";
    super::support::assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "nope1",
        at(text, "nope1"),
    );
    let text = "SELECT a.id FROM a JOIN b ON TRUE JOIN c ON nope2 = 1 WHERE nope3 = 1";
    super::support::assert_name(
        run(&mut tx, text),
        NameError::NoColumn,
        "nope2",
        at(text, "nope2"),
    );
}

/// A `LIMIT` with no `ORDER BY` stops the loops once the window is full, and `LIMIT 0`
/// reads nothing (`docs/sql-joins-plan.md`, section 13).
#[test]
fn a_limit_stops_the_loops() {
    let (_c, _magoi, db) = setup_tables("sql_joins_limit");
    let mut tx = db.begin().unwrap();
    abc(&mut tx);
    let choices = given(&[0, 1], Reads::Held);
    note::take();
    let text = "SELECT a.id, b.id FROM a CROSS JOIN b LIMIT 2";
    let got = rows_with(&mut tx, text, &choices, 0, u64::MAX).unwrap();
    assert_eq!(got, rows_of(&[&[1, 1], &[1, 2]]));
    // `a`'s first row, and `b` held whole.
    assert_eq!(note::take(), (0, 1 + 4));
    let text = "SELECT a.id, b.id FROM a CROSS JOIN b LIMIT 2 OFFSET 4";
    let got = rows_with(&mut tx, text, &choices, 0, u64::MAX).unwrap();
    assert_eq!(got, rows_of(&[&[2, 1], &[2, 2]]));
    assert_eq!(note::take(), (0, 2 + 4));
    for text in [
        "SELECT a.id, b.id FROM a CROSS JOIN b LIMIT 0",
        "SELECT a.id, b.id FROM a CROSS JOIN b ORDER BY b.y LIMIT 0",
        "SELECT a.id, count(*) FROM a CROSS JOIN b GROUP BY a.id LIMIT 0",
        "SELECT DISTINCT a.id FROM a CROSS JOIN b LIMIT 0",
    ] {
        assert!(
            rows_with(&mut tx, text, &choices, 0, u64::MAX)
                .unwrap()
                .is_empty()
        );
        assert_eq!(note::take(), (0, 0), "{text}");
    }
}

/// Every index read of a join asks for its ids sorted, the first table's among them, so
/// that every read gives its rows in row id order (section 7).
#[test]
fn every_index_read_is_sorted() {
    let (_c, _magoi, db) = setup_tables("sql_joins_sorted");
    let mut tx = db.begin().unwrap();
    abc(&mut tx);
    run(&mut tx, "CREATE INDEX b_y ON b (y)").unwrap();
    // Through `b_y`, its ids in the index's order are 4, 3, 2 for `y > 150` read
    // backwards from what row id order gives; by id at a factor of 0.
    run(&mut tx, "UPDATE b SET y = 1000 - y").unwrap();
    let text = "SELECT b.id, a.id FROM b CROSS JOIN a WHERE b.y > 650 AND a.id = 1";
    for reads in [Reads::Lookups, Reads::Chosen] {
        let got = rows_with(&mut tx, text, &given(&[0, 1], reads), 0, u64::MAX).unwrap();
        assert_eq!(got, rows_of(&[&[1, 1], &[2, 1], &[3, 1]]), "{reads:?}");
    }
    let plan = plan_with(&tx, text, &given(&[0, 1], Reads::Lookups));
    assert!(format!("{plan:?}").contains("ids: Sorted"), "{plan:?}");
}

/// Which of two failing conjuncts raises its error follows the order of the loops, a
/// rule of the dialect (section 5, assumption 7): `WHERE b.k = 1 AND 10 / a.x > 0`
/// divides for a row of `a` before any row of `b` is tried where `a` is read first, and
/// gives no rows where `b` is, since no row of `b` has `k = 1` and `a` is never read.
#[test]
fn which_error_follows_the_order_of_the_loops() {
    let (_c, _magoi, db) = setup_tables("sql_joins_which_error");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE a (x INTEGER)",
        "CREATE TABLE b (k INTEGER)",
        "INSERT INTO a VALUES (0)",
        "INSERT INTO b VALUES (2), (3)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let text = "SELECT * FROM a, b WHERE b.k = 1 AND 10 / a.x > 0";
    for reads in [Reads::Held, Reads::Chosen] {
        match rows_with(&mut tx, text, &given(&[0, 1], reads), 0, u64::MAX) {
            Err(Error::Evaluation { what, span }) => {
                assert_eq!((what, span), ("division by zero", at(text, "10 / a.x")));
            }
            other => panic!("{other:?}"),
        }
        let got = rows_with(&mut tx, text, &given(&[1, 0], reads), 0, u64::MAX);
        assert_eq!(got.unwrap(), Vec::<Vec<Value>>::new());
    }
    note::take();
    let _ = rows_with(&mut tx, text, &given(&[1, 0], Reads::Held), 0, u64::MAX);
    // `b`'s 2 rows; `a` never read.
    assert_eq!(note::take(), (0, 2));
}
