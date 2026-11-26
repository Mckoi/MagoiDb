//! The budget of held rows (`docs/sql-joins-plan.md`, section 8): at 0 every later table
//! is read again for each outer row, at `u64::MAX` none is, and at a number between, the
//! table that passes it is read again and those held before it stay held; the rows and
//! their order are the same each way. A lookup's rows are not counted.

use super::joins::{abc, given};
use super::support::{rows_with, run, setup_tables};
use crate::sql::exec::join::held_bytes;
use crate::sql::exec::note;
use crate::sql::plan::Reads;

#[test]
fn held_and_read_again() {
    let (_c, _magoi, db) = setup_tables("sql_join_budget");
    let mut tx = db.begin().unwrap();
    abc(&mut tx);
    let text = "SELECT a.id, b.id, c.id FROM a CROSS JOIN b CROSS JOIN c";
    let choices = given(&[0, 1, 2], Reads::Held);
    note::take();
    let held = rows_with(&mut tx, text, &choices, 0, u64::MAX).unwrap();
    assert_eq!(held.len(), 3 * 4 * 4);
    // `a`'s 3 rows, `b`'s 4 and `c`'s 4, each read once.
    assert_eq!(note::take(), (0, 3 + 4 + 4));
    // Under no budget: each later table's first row read and dropped, then the table
    // read for each outer row.
    let again = rows_with(&mut tx, text, &choices, 0, 0).unwrap();
    assert_eq!(again, held);
    assert_eq!(note::take(), (0, 3 + (1 + 3 * 4) + (1 + 12 * 4)));
    // A budget of `b`'s bytes exactly: `b` held, `c` past what is left.
    let b: u64 = super::support::query(&mut tx, "SELECT * FROM b")
        .iter()
        .map(|r| held_bytes(r))
        .sum();
    note::take();
    let between = rows_with(&mut tx, text, &choices, 0, b).unwrap();
    assert_eq!(between, held);
    assert_eq!(note::take(), (0, 3 + 4 + (1 + 12 * 4)));
    // One byte short: `b` past it at its last row and read again, and so is `c`, of
    // the same bytes.
    let between = rows_with(&mut tx, text, &choices, 0, b - 1).unwrap();
    assert_eq!(between, held);
    assert_eq!(note::take(), (0, 3 + (4 + 3 * 4) + (4 + 12 * 4)));
}

#[test]
fn a_lookups_rows_are_not_counted() {
    let (_c, _magoi, db) = setup_tables("sql_join_budget_lookup");
    let mut tx = db.begin().unwrap();
    abc(&mut tx);
    run(&mut tx, "CREATE INDEX b_a ON b (a_id)").unwrap();
    let text = "SELECT a.id, b.id FROM a JOIN b ON b.a_id = a.id";
    let choices = given(&[0, 1], Reads::Lookups);
    note::take();
    let none = rows_with(&mut tx, text, &choices, 0, 0).unwrap();
    let all = rows_with(&mut tx, text, &choices, 0, u64::MAX).unwrap();
    assert_eq!(none, all);
    let (n, _) = note::take();
    assert_eq!(n, 2 * 3);
}

/// The opening's query of the plan gives the same rows in the same order at a budget of
/// 0 and of `u64::MAX`, in every order and with every read.
#[test]
fn the_openings_query_at_both_budgets() {
    let (_c, _magoi, db) = setup_tables("sql_join_budget_opening");
    let mut tx = db.begin().unwrap();
    for text in [
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, country TEXT)",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER)",
        "CREATE INDEX users_country ON users (country)",
        "CREATE INDEX orders_user ON orders (user_id)",
        "INSERT INTO users VALUES (1, 'Ann', 'NZ'), (2, 'Bob', 'AU'), (3, 'Cy', 'NZ'), (4, 'Ann', 'NZ')",
        "INSERT INTO orders VALUES (10, 1), (11, 3), (12, 3), (13, 2), (14, 4), (15, 1), (16, 9)",
    ] {
        run(&mut tx, text).unwrap();
    }
    let text = "SELECT u.name, count(*) FROM orders o JOIN users u ON u.id = o.user_id \
        WHERE u.country = 'NZ' GROUP BY u.name";
    for order in [[0, 1], [1, 0]] {
        for reads in [Reads::Held, Reads::Lookups, Reads::Chosen] {
            let choices = given(&order, reads);
            let held = rows_with(&mut tx, text, &choices, 0, u64::MAX).unwrap();
            let again = rows_with(&mut tx, text, &choices, 0, 0).unwrap();
            assert_eq!(again, held, "{order:?} {reads:?}");
            let int = crate::model::tables::Value::Integer;
            let text_of = crate::model::tables::Value::text;
            assert_eq!(held, [[text_of("Ann"), int(3)], [text_of("Cy"), int(2)]]);
        }
    }
}

/// Each arm of a compound has its own budget of held tables (`docs/sql-union-plan.md`,
/// assumption 7): two arms that each hold `b`, under a budget of `b`'s bytes, hold it
/// both times, each arm's rows dropped before the next is read.
#[test]
fn each_arm_of_a_compound_has_its_own_budget() {
    let (_c, _magoi, db) = setup_tables("sql_join_budget_union");
    let mut tx = db.begin().unwrap();
    abc(&mut tx);
    let b: u64 = super::support::query(&mut tx, "SELECT * FROM b")
        .iter()
        .map(|r| held_bytes(r))
        .sum();
    let text =
        "SELECT a.id, b.id FROM a CROSS JOIN b UNION ALL SELECT a.id, b.id FROM a CROSS JOIN b";
    let choices = given(&[0, 1], Reads::Held);
    note::take();
    let rows = rows_with(&mut tx, text, &choices, 0, b).unwrap();
    assert_eq!(rows.len(), 2 * 3 * 4);
    // `a`'s 3 rows and `b`'s 4 held, in each arm.
    assert_eq!(note::take(), (0, 2 * (3 + 4)));
}
