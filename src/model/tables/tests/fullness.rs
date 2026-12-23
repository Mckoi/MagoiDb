//! How full a table's chunks stay (`docs/chunked-rows-plan.md`, section 5): four workloads
//! of heavy change with chunks of the size clients have, each held to a least share. The
//! draws are fixed, so a share moves only with the rules of cutting and joining.

use super::support::{Sim, check_chunks, chunks, setup};
use crate::model::named;
use crate::model::tables::store::{CHUNK_MAX, Layout, Shape};
use crate::model::tables::value::Cell;
use crate::model::tables::{LEASE_IDS, Type, Value};
use crate::test_support::Rng;

const TABLE: u32 = 1;

/// The rows a workload begins with, or ends with where it only inserts: some 150 chunks.
const ROWS: u64 = 10_000;

fn shape() -> Shape {
    let columns = [
        (1, Type::Integer),
        (2, Type::Integer),
        (3, Type::Text),
        (4, Type::Text),
    ];
    Shape::new(TABLE, Layout::Rows, &columns).cutting_at(CHUNK_MAX)
}

/// Writes `row`, new or in place of the one there, with a text of 0 to 29 characters: some
/// 65 bytes.
fn put(tx: &mut named::Tx<Sim>, rng: &mut Rng, row: u64) {
    let shape = shape();
    let old = shape.get(tx, row).unwrap();
    let cells = [
        Value::Integer(row as i64),
        Value::Integer(rng.next() as i64),
        Value::text(format!("{:016x}", rng.next())),
        Value::text("z".repeat(rng.below(30) as usize)),
    ]
    .map(Cell::Value);
    let version = old.as_ref().map_or(1, |old| old.version + 1);
    shape.put(tx, row, version, &cells, old.as_ref()).unwrap();
}

/// Runs `change` on a table of rows 1 to `first`, and checks that the chunks are as they
/// should be, with `rows` rows, and at least `least` in 100 of their limit full together.
fn holds(
    name: &str,
    first: u64,
    change: impl FnOnce(&mut named::Tx<Sim>, &mut Rng),
    (rows, least): (u64, usize),
) {
    let (_c, _magoi, db) = setup(name);
    let mut rng = Rng::new(31);
    let mut tx = named::begin(&db).unwrap();
    for row in 1..=first {
        put(&mut tx, &mut rng, row);
    }
    change(&mut tx, &mut rng);
    let ids = check_chunks(&tx, TABLE, CHUNK_MAX);
    assert_eq!(
        ids.iter().map(|(_, ids)| ids.len() as u64).sum::<u64>(),
        rows
    );
    let found = chunks(&tx, TABLE);
    let bytes: usize = found.iter().map(|(_, bytes)| bytes.len()).sum();
    let share = bytes * 100 / (found.len() * CHUNK_MAX);
    eprintln!("{name}: {} chunks, {share}% full", found.len());
    assert!(share >= least, "{share}% full, not {least}%");
}

/// A row drawn from `live` and taken out of it.
fn draw(live: &mut Vec<u64>, rng: &mut Rng) -> u64 {
    let at = rng.below(live.len() as u64) as usize;
    live.swap_remove(at)
}

#[test]
fn rows_inserted_in_order_fill_their_chunks() {
    holds("tables_fullness_order", ROWS, |_, _| (), (ROWS, 98));
}

/// Every row updated about once, its length changed.
#[test]
fn updates_leave_chunks_half_full_and_more() {
    let updates = |tx: &mut named::Tx<Sim>, rng: &mut Rng| {
        for _ in 0..ROWS {
            let row = 1 + rng.below(ROWS);
            put(tx, rng, row);
        }
    };
    holds("tables_fullness_updates", ROWS, updates, (ROWS, 55));
}

/// As many rows deleted as there were, each with a new one at the end.
#[test]
fn turnover_joins_what_it_empties() {
    let turnover = |tx: &mut named::Tx<Sim>, rng: &mut Rng| {
        let mut live: Vec<u64> = (1..=ROWS).collect();
        for new in ROWS + 1..=2 * ROWS {
            let gone = draw(&mut live, rng);
            assert!(shape().remove(tx, gone).unwrap().is_some());
            put(tx, rng, new);
            live.push(new);
        }
    };
    holds("tables_fullness_turnover", ROWS, turnover, (ROWS, 67));
}

/// Four of five rows deleted.
#[test]
fn deletes_join_what_they_empty() {
    let deletes = |tx: &mut named::Tx<Sim>, rng: &mut Rng| {
        let mut live: Vec<u64> = (1..=ROWS).collect();
        for _ in 0..ROWS * 8 / 10 {
            let gone = draw(&mut live, rng);
            assert!(shape().remove(tx, gone).unwrap().is_some());
        }
    };
    holds("tables_fullness_deletes", ROWS, deletes, (ROWS / 5, 63));
}

/// Four clients inserting in turn, 20 rows a commit, each from leases of its own.
#[test]
fn clients_inserting_in_turn_leave_chunks_mostly_full() {
    let clients = |tx: &mut named::Tx<Sim>, rng: &mut Rng| {
        // Each client's next id, and how many its lease has left.
        let mut leases = [(0, 0); 4];
        let mut leased = 0;
        for i in 0..ROWS {
            let (next, left) = &mut leases[(i / 20 % 4) as usize];
            if *left == 0 {
                (*next, *left) = (leased + 1, LEASE_IDS);
                leased += LEASE_IDS;
            }
            put(tx, rng, *next);
            *next += 1;
            *left -= 1;
        }
    };
    holds("tables_fullness_clients", 0, clients, (ROWS, 80));
}
