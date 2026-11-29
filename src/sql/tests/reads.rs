//! The two reads of an index's ids (`docs/index-picking-plan.md`, section 8, build step
//! 3): the choice at its edge, seen in the order of the rows a plan with `Ids::Any`
//! gives; the read by id and the walk against each other on a table with gaps in its
//! ids, ids at both ends and large values; and a walk that reads no row before the
//! first id or after the last, by a count of what `Tx::rows` gave.

use std::cell::Cell;
use std::ops::ControlFlow;

use super::support::{Sim, model_err, query, run, setup_tables};
use crate::model::tables::{self, Table, Tx, Value, rows_key};
use crate::sql::exec::{self, WALK_FACTOR, by_id, get, walk};
use crate::sql::plan::{Access, Ids, Node, Plan};
use crate::sql::{self, Params, ResultSet};

/// The plan of `text`, with its ids set to `ids`.
fn plan_with_ids(tx: &Tx<Sim>, text: &str, ids: Ids) -> Plan {
    let prepared = sql::prepare(text).unwrap();
    let mut plan = sql::create_plan(tx, &prepared, &Params::new()).unwrap();
    match &mut plan.0 {
        Node::Query {
            access: Access::Index { ids: made, .. },
            ..
        } => *made = ids,
        other => panic!("{text}: no index: {other:?}"),
    }
    plan
}

fn run_plan(tx: &mut Tx<Sim>, text: &str, ids: Ids, factor: u64) -> ResultSet {
    let plan = plan_with_ids(tx, text, ids);
    exec::run_with(tx, plan, factor).unwrap_or_else(|err| panic!("{text}: {err:?}"))
}

fn ints(rows: &[Vec<Value>]) -> Vec<i64> {
    rows.iter()
        .map(|r| match r[0] {
            Value::Integer(i) => i,
            _ => panic!("{r:?}"),
        })
        .collect()
}

/// `ids * factor` against the table's rows: below is by id, at or above a walk.
#[test]
fn the_choice_at_its_edge() {
    assert!(by_id(1, 65, WALK_FACTOR));
    assert!(!by_id(1, 64, WALK_FACTOR));
    assert!(by_id(2, 129, WALK_FACTOR));
    assert!(!by_id(2, 128, WALK_FACTOR));
    // A table of one row: its one id is walked.
    assert!(!by_id(1, 1, WALK_FACTOR));
    // The tests' two ends: always by id, always a walk.
    assert!(by_id(1_000_000, 1_000_001, 0));
    assert!(!by_id(1, u64::MAX, u64::MAX));
    assert_eq!(WALK_FACTOR, 64);
}

/// The choice seen in the order of the rows: by id, the index's; by a walk, row id
/// order. In a table of 192 rows whose `a` falls as the row id rises, two rows are read
/// by id (`2 * 64 < 192`) and three by a walk (`3 * 64 = 192`). One id, no id, and a
/// table of one row.
#[test]
fn the_choice_in_the_order_of_the_rows() {
    let (_c, _magoi, db) = setup_tables("sql_reads_choice");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (id INTEGER, a INTEGER)").unwrap();
    run(&mut tx, "CREATE INDEX t_a ON t (a)").unwrap();
    let table = tx.table("t").unwrap().unwrap();
    for id in 0..192 {
        tx.insert(&table, &[Value::Integer(id), Value::Integer(300 - id)])
            .unwrap();
    }
    // `a < 111` holds of ids 191 and 190; `a < 112` of 191, 190 and 189.
    assert_eq!(
        ints(&query(&mut tx, "SELECT id FROM t WHERE a < 111")),
        [191, 190]
    );
    assert_eq!(
        ints(&query(&mut tx, "SELECT id FROM t WHERE a < 112")),
        [189, 190, 191]
    );
    assert_eq!(
        ints(&query(&mut tx, "SELECT id FROM t WHERE a = 280")),
        [20]
    );
    assert!(query(&mut tx, "SELECT id FROM t WHERE a = 999").is_empty());
    assert!(query(&mut tx, "SELECT id FROM t WHERE a > 300").is_empty());
    // A table of one row.
    run(&mut tx, "CREATE TABLE one (id INTEGER, a INTEGER)").unwrap();
    run(&mut tx, "CREATE INDEX one_a ON one (a)").unwrap();
    let table = tx.table("one").unwrap().unwrap();
    tx.insert(&table, &[Value::Integer(7), Value::Integer(1)])
        .unwrap();
    assert_eq!(ints(&query(&mut tx, "SELECT id FROM one WHERE a = 1")), [7]);
    assert!(query(&mut tx, "SELECT id FROM one WHERE a = 2").is_empty());
    for ids in [
        Ids::Any,
        Ids::Sorted,
        Ids::InIndexOrder,
        Ids::InReverseOrder,
    ] {
        for factor in [0, WALK_FACTOR, u64::MAX] {
            let result = run_plan(&mut tx, "SELECT id FROM one WHERE a >= 1", ids, factor);
            assert_eq!(ints(result.rows()), [7], "{ids:?} {factor}");
        }
    }
}

/// A table with gaps in its ids, its first and last rows among those read, and large
/// values: the read by id and the walk give the same rows.
#[test]
fn the_two_reads_agree() {
    let (_c, _magoi, db) = setup_tables("sql_reads_agree");
    let mut tx = db.begin().unwrap();
    run(
        &mut tx,
        "CREATE TABLE g (id INTEGER, a INTEGER, s TEXT, x BLOB)",
    )
    .unwrap();
    run(&mut tx, "CREATE INDEX g_a ON g (a)").unwrap();
    let table = tx.table("g").unwrap().unwrap();
    let mut row_ids = Vec::new();
    for id in 0..90 {
        let s = if id % 7 == 0 {
            "s".repeat(2_000 + id as usize)
        } else {
            format!("s{id}")
        };
        let x: Vec<u8> = (0..if id % 5 == 0 { 3_000 } else { 3 })
            .map(|i| (i + id) as u8)
            .collect();
        let row = [
            Value::Integer(id),
            Value::Integer((id * 37) % 11),
            Value::text(s),
            Value::blob(x),
        ];
        row_ids.push(tx.insert(&table, &row).unwrap());
    }
    // Gaps: every third row deleted, the first and the last kept.
    for (k, &row) in row_ids.iter().enumerate() {
        if k % 3 == 1 {
            assert!(tx.delete(&table, row).unwrap());
        }
    }
    let wheres = [
        "a >= 0",
        "a IS NOT NULL",
        "a = 0",
        "a > 3",
        "a < 2",
        "a > 2 AND a < 8",
        "a = 99",
    ];
    let mut walked = 0;
    for w in wheres {
        let text = format!("SELECT id, a, s, x FROM g WHERE {w}");
        let by_id = run_plan(&mut tx, &text, Ids::Sorted, 0);
        let by_walk = run_plan(&mut tx, &text, Ids::Sorted, u64::MAX);
        assert_eq!(by_id.rows(), by_walk.rows(), "{text}");
        let scan = query(
            &mut tx,
            &format!("SELECT id, a, s, x FROM g WHERE {w} OR FALSE"),
        );
        assert_eq!(by_walk.rows(), scan, "{text}");
        // `Any` by id, in the index's order: the same rows.
        let mut any = run_plan(&mut tx, &text, Ids::Any, 0).rows().to_vec();
        any.sort_by_key(|r| ints(std::slice::from_ref(r))[0]);
        assert_eq!(any, scan, "{text}");
        // The index's order and its reverse: `a`, then the row id, which is `id`'s
        // order here; and the same, reversed.
        let mut in_order = scan.clone();
        let int = |v: &Value| match v {
            Value::Integer(i) => *i,
            v => unreachable!("{v:?}"),
        };
        in_order.sort_by_key(|r| (int(&r[1]), int(&r[0])));
        let forward = run_plan(&mut tx, &text, Ids::InIndexOrder, 0);
        assert_eq!(forward.rows(), in_order, "{text}");
        in_order.reverse();
        let backward = run_plan(&mut tx, &text, Ids::InReverseOrder, 0);
        assert_eq!(backward.rows(), in_order, "{text}");
        walked += by_walk.len();
    }
    assert!(walked > 100, "{walked}");
    // The first and the last row are read.
    let all = ints(
        run_plan(
            &mut tx,
            "SELECT id FROM g WHERE a >= 0",
            Ids::Sorted,
            u64::MAX,
        )
        .rows(),
    );
    assert_eq!((all[0], *all.last().unwrap()), (0, 89));
}

/// A table's rows, counting each one `Tx::rows` gives.
fn counted<'a>(
    tx: &'a Tx<Sim>,
    table: &Table,
    from: u64,
    count: &'a Cell<usize>,
) -> impl Iterator<Item = Result<(u64, Vec<Value>), crate::magoi::Error>> + 'a {
    tx.rows(table, from)
        .unwrap()
        .inspect(move |_| count.set(count.get() + 1))
}

/// A walk reads from the first id to the last and nothing past either, passes over the
/// rows between that were not gathered, and refuses an id with no row.
#[test]
fn a_walk_reads_from_the_first_id_to_the_last() {
    let (_c, _magoi, db) = setup_tables("sql_reads_walk");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE w (id INTEGER)").unwrap();
    let table = tx.table("w").unwrap().unwrap();
    let row_ids: Vec<u64> = (0..50)
        .map(|id| tx.insert(&table, &[Value::Integer(id)]).unwrap())
        .collect();
    for (first, last, step) in [(5, 40, 3), (0, 49, 7), (12, 12, 1), (48, 49, 1)] {
        let ids: Vec<u64> = (first..=last).step_by(step).map(|k| row_ids[k]).collect();
        let count = Cell::new(0);
        let mut given = Vec::new();
        let rows = counted(&tx, &table, ids[0], &count);
        walk(rows, &ids, &table, |id, values| {
            given.push((id.unwrap(), values));
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
        let want: Vec<(u64, Vec<Value>)> = ids
            .iter()
            .map(|&id| {
                let k = row_ids.iter().position(|&r| r == id).unwrap();
                (id, vec![Value::Integer(k as i64)])
            })
            .collect();
        assert_eq!(given, want);
        // Every row from the first id to the last, and none past it.
        let last_k = *ids.last().unwrap();
        let between = row_ids
            .iter()
            .filter(|&&r| r >= ids[0] && r <= last_k)
            .count();
        assert_eq!(count.get(), between, "{first}..={last} by {step}");
    }
    // An id with no row: one deleted, and one past the last.
    let gone = row_ids[20];
    assert!(tx.delete(&table, gone).unwrap());
    let past = row_ids[49] + 1;
    for ids in [
        vec![row_ids[19], gone, row_ids[21]],
        vec![row_ids[19], gone],
        vec![row_ids[48], past],
    ] {
        let rows = tx.rows(&table, ids[0]).unwrap();
        let err = model_err(walk(rows, &ids, &table, |_, _| {
            Ok(ControlFlow::Continue(()))
        }));
        assert_no_row(err, &table);
    }
    // And read by its id.
    assert_no_row(model_err(get(&tx, &table, gone)), &table);
    assert_no_row(model_err(get(&tx, &table, past)), &table);
    assert_eq!(get(&tx, &table, row_ids[21]).unwrap(), [Value::Integer(21)]);
}

/// `err` is the `Malformed` of an id with no row, at the table's rows record, the key
/// the layer makes from the layout `tables` documents.
#[track_caller]
fn assert_no_row(err: tables::Error, table: &Table) {
    match err {
        tables::Error::Malformed { key, why } => {
            assert_eq!(key, rows_key(table.id()));
            assert_eq!(why, "an index names a row the table does not have");
        }
        other => panic!("{other:?}"),
    }
}
