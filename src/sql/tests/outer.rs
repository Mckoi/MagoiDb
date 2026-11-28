//! Outer joins (`docs/sql-joins-plan.md`, section 11): `LEFT` and `RIGHT`, alone and
//! together, a conjunct before a group, at a table of it and waiting for it, `IS NULL`
//! on a `NOT NULL` column, a group of several tables filled with NULLs at once, an inner
//! `ON` before a `RIGHT` join, a comma before one, `count(*)` against `count(b.id)`; each
//! held, looked up and read again, in every order the runs allow and in the order the
//! planner chooses, against the rows SQLite 3.50.4 gave for the same statement on the
//! same tables (section 21; run on 25 November 2026 through Python's `sqlite3`), as a
//! set. Conditions inferred in each scope of an outer join's (`docs/sql-conditions-plan.md`,
//! section 8) among them; and the proofs' joins (`docs/sql-proofs-plan.md`, sections 12 to
//! 14: a `LEFT` join dropped, under a grouping and in the middle of three, outer joins made
//! inner, a chain and a `RIGHT` join, a division that waits for the `ON`, the `WHERE` lent
//! to an `ON`), run on 28 November 2026. Each order given is the written layout's, under
//! which no join is dropped; the planner's order drops it.

use super::joins::{abc, given, ints, sorted};
use super::support::{query, rows_with, run, setup_tables};
use crate::model::tables::Value;
use crate::sql::exec::HOLD_BYTES;
use crate::sql::plan::Reads;
use crate::sql::plan::join::{Joined, Layout};
use crate::sql::plan::query::flat;

/// Each statement, and the rows SQLite gave for it.
const CASES: &[(&str, &[&[Option<i64>]])] = &[
    (
        "SELECT a.id, a.x FROM a LEFT JOIN b ON b.id = a.id",
        &[
            &[Some(1), Some(10)],
            &[Some(2), Some(20)],
            &[Some(3), Some(30)],
        ],
    ),
    (
        "SELECT a.x, count(*) FROM a LEFT JOIN c ON c.id = a.id GROUP BY a.x",
        &[
            &[Some(10), Some(1)],
            &[Some(20), Some(1)],
            &[Some(30), Some(1)],
        ],
    ),
    (
        "SELECT b.id, c.z FROM b LEFT JOIN a ON a.id = b.a_id JOIN c ON c.b_id = b.id",
        &[&[Some(1), Some(7)], &[Some(3), Some(8)]],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a LEFT JOIN b ON b.a_id = a.id \
         LEFT JOIN c ON c.b_id = b.id WHERE c.z > 6",
        &[&[Some(1), Some(1), Some(1)], &[Some(2), Some(3), Some(2)]],
    ),
    (
        "SELECT a.id, b.id FROM b RIGHT JOIN a ON b.a_id = a.id WHERE b.y >= 200",
        &[&[Some(1), Some(2)], &[Some(2), Some(3)]],
    ),
    // SQLite's division by zero is NULL: here it is never met.
    (
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.a_id = a.id AND b.y <> 200 \
         WHERE 100 / (b.y - 200) < 0",
        &[&[Some(1), Some(1)]],
    ),
    (
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.a_id = a.id WHERE a.id = 1",
        &[&[Some(1), Some(1)], &[Some(1), Some(2)]],
    ),
    (
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.a_id = a.id",
        &[
            &[Some(1), Some(1)],
            &[Some(1), Some(2)],
            &[Some(2), Some(3)],
            &[Some(3), None],
        ],
    ),
    (
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.a_id = a.id AND a.x = 10",
        &[
            &[Some(1), Some(1)],
            &[Some(1), Some(2)],
            &[Some(2), None],
            &[Some(3), None],
        ],
    ),
    (
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.a_id = a.id AND b.y > 150",
        &[&[Some(1), Some(2)], &[Some(2), Some(3)], &[Some(3), None]],
    ),
    (
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.a_id = a.id WHERE b.y > 100",
        &[&[Some(1), Some(2)], &[Some(2), Some(3)]],
    ),
    (
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.a_id = a.id WHERE b.id IS NULL",
        &[&[Some(3), None]],
    ),
    (
        "SELECT a.id, b.id FROM a LEFT JOIN b ON 1 = 0",
        &[&[Some(1), None], &[Some(2), None], &[Some(3), None]],
    ),
    (
        "SELECT a.id, b.id FROM a LEFT JOIN b ON NULL",
        &[&[Some(1), None], &[Some(2), None], &[Some(3), None]],
    ),
    (
        "SELECT a.id, b.id FROM a RIGHT JOIN b ON b.a_id = a.id",
        &[
            &[None, Some(4)],
            &[Some(1), Some(1)],
            &[Some(1), Some(2)],
            &[Some(2), Some(3)],
        ],
    ),
    (
        "SELECT count(*), count(a.id) FROM a RIGHT JOIN b ON b.a_id = a.id",
        &[&[Some(4), Some(3)]],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a JOIN b ON b.a_id = a.id RIGHT JOIN c ON c.b_id = b.id",
        &[
            &[None, None, Some(3)],
            &[None, None, Some(4)],
            &[Some(1), Some(1), Some(1)],
            &[Some(2), Some(3), Some(2)],
        ],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a JOIN b ON b.a_id = a.id AND a.x = 20 RIGHT JOIN c ON c.b_id = b.id",
        &[
            &[None, None, Some(1)],
            &[None, None, Some(3)],
            &[None, None, Some(4)],
            &[Some(2), Some(3), Some(2)],
        ],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a JOIN b ON b.a_id = a.id RIGHT JOIN c ON c.b_id = b.id AND c.z = 8",
        &[
            &[None, None, Some(1)],
            &[None, None, Some(3)],
            &[None, None, Some(4)],
            &[Some(2), Some(3), Some(2)],
        ],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a JOIN b ON b.a_id = a.id RIGHT JOIN c ON c.b_id = b.id WHERE a.x = 10",
        &[&[Some(1), Some(1), Some(1)]],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a JOIN b ON b.a_id = a.id RIGHT JOIN c ON c.b_id = b.id WHERE a.id IS NULL",
        &[&[None, None, Some(3)], &[None, None, Some(4)]],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a LEFT JOIN b ON b.a_id = a.id AND b.y > 100 RIGHT JOIN c ON c.z = 9",
        &[
            &[None, None, Some(1)],
            &[None, None, Some(2)],
            &[None, None, Some(4)],
            &[Some(1), Some(2), Some(3)],
            &[Some(2), Some(3), Some(3)],
            &[Some(3), None, Some(3)],
        ],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a RIGHT JOIN b ON b.a_id = a.id RIGHT JOIN c ON c.b_id = b.id",
        &[
            &[None, None, Some(3)],
            &[None, None, Some(4)],
            &[Some(1), Some(1), Some(1)],
            &[Some(2), Some(3), Some(2)],
        ],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a RIGHT JOIN b ON b.a_id = a.id JOIN c ON c.b_id = b.id",
        &[&[Some(1), Some(1), Some(1)], &[Some(2), Some(3), Some(2)]],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a RIGHT JOIN b ON b.a_id = a.id LEFT JOIN c ON c.b_id = b.id",
        &[
            &[None, Some(4), None],
            &[Some(1), Some(1), Some(1)],
            &[Some(1), Some(2), None],
            &[Some(2), Some(3), Some(2)],
        ],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a, b RIGHT JOIN c ON c.b_id = b.id",
        &[
            &[None, None, Some(3)],
            &[None, None, Some(4)],
            &[Some(1), Some(1), Some(1)],
            &[Some(1), Some(3), Some(2)],
            &[Some(2), Some(1), Some(1)],
            &[Some(2), Some(3), Some(2)],
            &[Some(3), Some(1), Some(1)],
            &[Some(3), Some(3), Some(2)],
        ],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a CROSS JOIN b RIGHT JOIN c ON c.b_id = b.id",
        &[
            &[None, None, Some(3)],
            &[None, None, Some(4)],
            &[Some(1), Some(1), Some(1)],
            &[Some(1), Some(3), Some(2)],
            &[Some(2), Some(1), Some(1)],
            &[Some(2), Some(3), Some(2)],
            &[Some(3), Some(1), Some(1)],
            &[Some(3), Some(3), Some(2)],
        ],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a LEFT JOIN b ON b.a_id = a.id LEFT JOIN c ON c.b_id = b.id",
        &[
            &[Some(1), Some(1), Some(1)],
            &[Some(1), Some(2), None],
            &[Some(2), Some(3), Some(2)],
            &[Some(3), None, None],
        ],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a LEFT JOIN b ON b.a_id = a.id JOIN c ON c.b_id = b.id",
        &[&[Some(1), Some(1), Some(1)], &[Some(2), Some(3), Some(2)]],
    ),
    (
        "SELECT a.id, count(*), count(b.id) FROM a LEFT JOIN b ON b.a_id = a.id GROUP BY a.id",
        &[
            &[Some(1), Some(2), Some(2)],
            &[Some(2), Some(1), Some(1)],
            &[Some(3), Some(1), Some(0)],
        ],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a LEFT JOIN b ON b.a_id = a.id RIGHT JOIN c ON c.b_id = b.id",
        &[
            &[None, None, Some(3)],
            &[None, None, Some(4)],
            &[Some(1), Some(1), Some(1)],
            &[Some(2), Some(3), Some(2)],
        ],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a LEFT JOIN b ON b.a_id = a.id RIGHT JOIN c ON c.b_id = b.id OR c.z = 6",
        &[
            &[None, None, Some(3)],
            &[Some(1), Some(1), Some(1)],
            &[Some(1), Some(1), Some(4)],
            &[Some(1), Some(2), Some(4)],
            &[Some(2), Some(3), Some(2)],
            &[Some(2), Some(3), Some(4)],
            &[Some(3), None, Some(4)],
        ],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a LEFT JOIN b ON b.a_id = a.id RIGHT JOIN c ON c.z = 9 WHERE b.id IS NULL",
        &[
            &[None, None, Some(1)],
            &[None, None, Some(2)],
            &[None, None, Some(4)],
            &[Some(3), None, Some(3)],
        ],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a RIGHT JOIN b ON b.a_id = a.id RIGHT JOIN c ON c.b_id = b.id AND a.x = 10",
        &[
            &[None, None, Some(2)],
            &[None, None, Some(3)],
            &[None, None, Some(4)],
            &[Some(1), Some(1), Some(1)],
        ],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a JOIN b ON b.a_id = a.id LEFT JOIN c ON c.b_id = b.id WHERE c.id IS NULL",
        &[&[Some(1), Some(2), None]],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a LEFT JOIN b ON b.a_id = a.id LEFT JOIN c ON c.b_id = b.id AND a.x = 20",
        &[
            &[Some(1), Some(1), None],
            &[Some(1), Some(2), None],
            &[Some(2), Some(3), Some(2)],
            &[Some(3), None, None],
        ],
    ),
    // Conditions inferred in each scope (`docs/sql-conditions-plan.md`, section 8; SQLite
    // run on 27 November 2026): a `LEFT` join's `ON` alone, its copy onto the outer table
    // never read, its copy onto its own table read; the `WHERE` carried into no `ON`; an
    // inner join's `ON` and the `WHERE` one scope; a `RIGHT` join's `ON` alone and after an
    // inner join, its copies onto the table it keeps never read; three tables in a chain;
    // two `LEFT` joins, each its own scope.
    (
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.a_id = a.id AND b.a_id = 1",
        &[
            &[Some(1), Some(1)],
            &[Some(1), Some(2)],
            &[Some(2), None],
            &[Some(3), None],
        ],
    ),
    (
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.id = a.id AND a.id = 2",
        &[&[Some(1), None], &[Some(2), Some(2)], &[Some(3), None]],
    ),
    (
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.id = a.id WHERE a.id = 2",
        &[&[Some(2), Some(2)]],
    ),
    (
        "SELECT a.id, b.id FROM a JOIN b ON b.id = a.id WHERE a.id = 2",
        &[&[Some(2), Some(2)]],
    ),
    (
        "SELECT a.id, b.id FROM a RIGHT JOIN b ON b.id = a.id AND b.id = 3",
        &[
            &[Some(3), Some(3)],
            &[None, Some(1)],
            &[None, Some(2)],
            &[None, Some(4)],
        ],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a JOIN b ON b.a_id = a.id \
         RIGHT JOIN c ON c.b_id = b.id AND b.id = 1",
        &[
            &[Some(1), Some(1), Some(1)],
            &[None, None, Some(2)],
            &[None, None, Some(3)],
            &[None, None, Some(4)],
        ],
    ),
    (
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.a_id = a.id WHERE b.a_id = 1",
        &[&[Some(1), Some(1)], &[Some(1), Some(2)]],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a JOIN b ON b.a_id = a.id JOIN c ON c.b_id = b.a_id \
         WHERE a.id = 1",
        &[&[Some(1), Some(1), Some(1)], &[Some(1), Some(2), Some(1)]],
    ),
    (
        "SELECT a.id, b.id, c.id FROM a LEFT JOIN b ON b.a_id = a.id AND a.id < 2 \
         LEFT JOIN c ON c.b_id = b.id AND b.id > 1",
        &[
            &[Some(1), Some(1), None],
            &[Some(1), Some(2), None],
            &[Some(2), None, None],
            &[Some(3), None, None],
        ],
    ),
    // Subqueries in `FROM` across outer joins (`docs/sql-from-merge-plan.md`, section 7),
    // run on 28 November 2026: a `WHERE` inside a `LEFT`-joined one, merged into its
    // `ON`; a constant item and a `coalesce` past a `LEFT JOIN`, NULL in a filled row,
    // which SQLite merges and this dialect leaves; a `RIGHT`-joined one; one merged
    // beside a `LEFT JOIN`; and one of two tables under a `LEFT JOIN`, left.
    (
        "SELECT a.id, t.y FROM a LEFT JOIN (SELECT * FROM b WHERE y > 150) t ON t.a_id = a.id",
        &[
            &[Some(1), Some(200)],
            &[Some(2), Some(300)],
            &[Some(3), None],
        ],
    ),
    (
        "SELECT a.id, t.one FROM a LEFT JOIN (SELECT a_id, 1 AS one FROM b) t ON t.a_id = a.id",
        &[
            &[Some(1), Some(1)],
            &[Some(1), Some(1)],
            &[Some(2), Some(1)],
            &[Some(3), None],
        ],
    ),
    (
        "SELECT a.id, t.k FROM a LEFT JOIN (SELECT a_id, coalesce(y, 0) AS k FROM b \
         WHERE y > 150) t ON t.a_id = a.id",
        &[
            &[Some(1), Some(200)],
            &[Some(2), Some(300)],
            &[Some(3), None],
        ],
    ),
    (
        "SELECT a.id, t.y FROM a RIGHT JOIN (SELECT * FROM b WHERE y > 150) t ON t.a_id = a.id",
        &[
            &[Some(1), Some(200)],
            &[Some(2), Some(300)],
            &[None, Some(400)],
        ],
    ),
    (
        "SELECT a.id, t.y, c.id FROM a JOIN (SELECT * FROM b WHERE y < 350) t ON t.a_id = a.id \
         LEFT JOIN c ON c.b_id = t.id",
        &[
            &[Some(1), Some(100), Some(1)],
            &[Some(1), Some(200), None],
            &[Some(2), Some(300), Some(2)],
        ],
    ),
    (
        "SELECT a.id, t.bid FROM a LEFT JOIN (SELECT b.id AS bid, b.a_id AS aid FROM b \
         JOIN c ON c.b_id = b.id) t ON t.aid = a.id",
        &[&[Some(1), Some(1)], &[Some(2), Some(3)], &[Some(3), None]],
    ),
];

/// Every order of the loops of `text` its layout allows.
fn orders(text: &str) -> Vec<Vec<usize>> {
    let sqlparse::ast::Statement::Query(query) = sqlparse::parse(text).unwrap() else {
        panic!("not a query: {text}");
    };
    let joined: Vec<Joined> = flat(&query.select)
        .into_iter()
        .map(|(_, joined, _)| joined.unwrap())
        .collect();
    let layout = Layout::of(&joined);
    let mut all = Vec::new();
    let mut order: Vec<usize> = (0..joined.len()).collect();
    permutations(&mut order, 0, &mut all);
    all.into_iter().filter(|o| layout.allows(o)).collect()
}

fn permutations(order: &mut Vec<usize>, k: usize, all: &mut Vec<Vec<usize>>) {
    if k == order.len() {
        all.push(order.clone());
        return;
    }
    for i in k..order.len() {
        order.swap(k, i);
        permutations(order, k + 1, all);
        order.swap(k, i);
    }
}

#[test]
fn each_case_against_sqlite() {
    let (_c, _magoi, db) = setup_tables("sql_outer_sqlite");
    let mut tx = db.begin().unwrap();
    abc(&mut tx);
    run(&mut tx, "CREATE INDEX b_a ON b (a_id)").unwrap();
    run(&mut tx, "CREATE INDEX c_b ON c (b_id)").unwrap();
    let mut tried = 0;
    for (text, want) in CASES {
        let want: Vec<Vec<Value>> = sorted(want.iter().map(|r| ints(r)).collect());
        assert_eq!(sorted(query(&mut tx, text)), want, "{text}");
        let all = orders(text);
        assert!(!all.is_empty(), "{text}");
        for order in all {
            for reads in [Reads::Held, Reads::Lookups, Reads::Chosen] {
                for budget in [0, HOLD_BYTES] {
                    let got = rows_with(&mut tx, text, &given(&order, reads), 0, budget).unwrap();
                    assert_eq!(sorted(got), want, "{text}: {order:?} {reads:?} {budget}");
                    tried += 1;
                }
            }
        }
    }
    assert!(tried > 200, "{tried}");
}

/// The rows of a group come in the loops' order, the outer row's place kept: a row of
/// `a` with no match is where its row is, not last.
#[test]
fn the_row_of_nulls_keeps_its_place() {
    let (_c, _magoi, db) = setup_tables("sql_outer_place");
    let mut tx = db.begin().unwrap();
    abc(&mut tx);
    run(&mut tx, "INSERT INTO a VALUES (0, 0)").unwrap();
    let text = "SELECT a.id, b.id FROM a LEFT JOIN b ON b.a_id = a.id";
    let got = rows_with(&mut tx, text, &given(&[0, 1], Reads::Held), 0, u64::MAX).unwrap();
    let want: Vec<Vec<Value>> = [
        [Some(1), Some(1)],
        [Some(1), Some(2)],
        [Some(2), Some(3)],
        [Some(3), None],
        [Some(0), None],
    ]
    .iter()
    .map(|r| ints(r))
    .collect();
    assert_eq!(got, want);
    // `a RIGHT JOIN b`: `a`'s columns first, NULL where a row of `b` found none, in `b`'s
    // order.
    let text = "SELECT * FROM a RIGHT JOIN b ON b.a_id = a.id";
    let got = query(&mut tx, text);
    let want: Vec<Vec<Value>> = [
        [Some(1), Some(10), Some(1), Some(1), Some(100)],
        [Some(1), Some(10), Some(2), Some(1), Some(200)],
        [Some(2), Some(20), Some(3), Some(2), Some(300)],
        [None, None, Some(4), None, Some(400)],
    ]
    .iter()
    .map(|r| ints(r))
    .collect();
    assert_eq!(got, want);
}

/// A conjunct that waits for a group can drop a match, which stays a match: no row of
/// NULLs takes its place. One before a group that is never TRUE leaves the group's
/// tables unread.
#[test]
fn a_dropped_match_and_a_group_never_read() {
    let (_c, _magoi, db) = setup_tables("sql_outer_dropped");
    let mut tx = db.begin().unwrap();
    abc(&mut tx);
    let text =
        "SELECT a.id, b.id FROM a LEFT JOIN b ON b.a_id = a.id WHERE b.y <> 100 OR b.y IS NULL";
    let want: Vec<Vec<Value>> = [[Some(1), Some(2)], [Some(2), Some(3)], [Some(3), None]]
        .iter()
        .map(|r| ints(r))
        .collect();
    assert_eq!(sorted(query(&mut tx, text)), want);
    crate::sql::exec::note::take();
    let text = "SELECT a.id, b.id FROM a LEFT JOIN b ON a.x > 100 AND b.a_id = a.id";
    let got = rows_with(&mut tx, text, &given(&[0, 1], Reads::Held), 0, u64::MAX).unwrap();
    assert_eq!(got.len(), 3);
    // `a`'s 3 rows; `b` never read.
    assert_eq!(crate::sql::exec::note::take(), (0, 3));
}
