//! An index and its table that disagree, which no write of the layer makes: a row lost under an
//! index's entry, read by a join's walk, and a row whose values its index has no entry at, read
//! by the aggregates and the groupings that look for it. Each is `Malformed` at the chunk that
//! holds the row, or would.

use super::new_reads::forced;
use super::support::{Sim, model_err, plan_with, rows_with, run, setup_tables};
use crate::engine::Snapshot;
use crate::model::tables::{self, Db, Table, Tx, chunk_key};
use crate::sql::plan::{Choices, LoopOrder, Node, Reads};

const NO_ROW: &str = "an index names a row the table does not have";
const NO_ENTRY: &str = "an index lacks the entry of a row the table has";

/// `text` under `choices`, every index's ids walked, fails with `why` at the chunk of `row`,
/// which is not the table's first, so that no other id's would do.
#[track_caller]
fn fails(tx: &mut Tx<Sim>, table: &Table, text: &str, choices: &Choices, row: u64, why: &str) {
    let end = chunk_key(table.id(), u64::MAX);
    let first = |from: u64| {
        let mut above = tx.keys(chunk_key(table.id(), from)..=end);
        above.next().map_or(end, Result::unwrap)
    };
    let of = first(row);
    assert!(first(0) < of, "row {row} is in the first chunk");
    match model_err(rows_with(tx, text, choices, u64::MAX, u64::MAX)) {
        tables::Error::Malformed { key, why: got } => assert_eq!((key, got), (of, why), "{text}"),
        other => panic!("{text}: {other:?}"),
    }
}

/// `h` of 20 rows, five a group of `g`, `s` the id, and `p` of the one row `g`.
fn made(db: &Db<Sim>, g: u64) -> (Tx<Sim>, Table) {
    let mut tx = db.begin().unwrap();
    let rows: Vec<String> = (1..=20)
        .map(|id| format!("({id}, {}, {id}, 'row {id}')", (id - 1) / 5))
        .collect();
    for text in [
        "CREATE TABLE h (id INTEGER PRIMARY KEY, g INTEGER, s INTEGER, n TEXT)",
        "CREATE INDEX h_gs ON h (g, s)",
        "CREATE INDEX h_s ON h (s)",
        "CREATE INDEX h_g ON h (g)",
        &format!("INSERT INTO h VALUES {}", rows.join(", ")),
        "CREATE TABLE p (g INTEGER)",
        &format!("INSERT INTO p VALUES ({g})"),
    ] {
        run(&mut tx, text).unwrap();
    }
    let table = tx.table("h").unwrap().unwrap();
    (tx, table)
}

/// A join's walk of the ids its lookup gave names the row lost: one the walk passes, and the
/// table's last, which it ends before.
#[test]
fn a_joins_walk_names_the_row_lost() {
    let (_c, _magoi, db) = setup_tables("sql_damaged_joins");
    let lookups = Choices {
        order: LoopOrder::Written,
        reads: Reads::Lookups,
        ..Choices::default()
    };
    let text = "SELECT h.id, h.n FROM p JOIN h ON h.g = p.g";
    for (g, lost) in [(1, 8), (3, 20)] {
        let (mut tx, h) = made(&db, g);
        let whole = rows_with(&mut tx, text, &lookups, u64::MAX, u64::MAX);
        assert_eq!(whole.unwrap().len(), 5);
        tx.lose_row(&h, lost);
        fails(&mut tx, &h, text, &lookups, lost, NO_ROW);
    }
}

/// A row an index gave, whose own values the index has no entry at, is the one named, and not as
/// a row the table lacks: by a `max` that shows its row, over a table and within a group read by
/// hops, and by a hop read backwards that looks for its group's first row.
#[test]
fn a_row_its_index_has_no_entry_of_is_named() {
    let (_c, _magoi, db) = setup_tables("sql_damaged_entries");
    for (text, hops, row) in [
        ("SELECT max(s), n FROM h", false, 20),
        ("SELECT g, max(s), n FROM h GROUP BY g", true, 10),
        (
            "SELECT g, n, count(*) FROM h GROUP BY g ORDER BY g DESC",
            true,
            10,
        ),
    ] {
        let (mut tx, h) = made(&db, 1);
        let Node::Query {
            group: Some(group), ..
        } = &plan_with(&tx, text, &forced()).0
        else {
            panic!("{text}: not grouped");
        };
        assert_eq!(
            (group.from_index.is_some(), group.hops.is_some()),
            (!hops, hops),
            "{text}"
        );
        rows_with(&mut tx, text, &forced(), u64::MAX, u64::MAX).unwrap();
        // The last entry's row, of the index or of its group, takes the values of a row that then
        // goes with its entries.
        run(&mut tx, "INSERT INTO h VALUES (21, 9, 99, 'stray')").unwrap();
        tx.overwrite_row(&h, row, 21);
        assert!(tx.delete(&h, 21).unwrap());
        fails(&mut tx, &h, text, &forced(), row, NO_ENTRY);
    }
}
