//! The two reads of an index's ids (`docs/index-picking-plan.md`, section 8, build step
//! 3): the choice at its edge, seen in the order of the rows a plan with `Ids::Any`
//! gives; the read by id and the walk against each other on a table with gaps in its
//! ids, ids at both ends and large values; and a walk that reads no row before the
//! first id or after the last, by a count of what `Tx::rows` gave.

use std::cell::Cell;
use std::ops::ControlFlow;

use super::support::{Sim, model_err, query, run, setup_tables};
use crate::engine::Snapshot;
use crate::model::tables::{self, Table, Tx, Value, chunk_key};
use crate::sql::exec::{self, Span, WALK_FACTOR, by_id, get, walk};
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
    assert!(by_id(1, 11, WALK_FACTOR));
    assert!(!by_id(1, 10, WALK_FACTOR));
    assert!(by_id(2, 21, WALK_FACTOR));
    assert!(!by_id(2, 20, WALK_FACTOR));
    // A table of one row: its one id is walked.
    assert!(!by_id(1, 1, WALK_FACTOR));
    // The tests' two ends: always by id, always a walk.
    assert!(by_id(1_000_000, 1_000_001, 0));
    assert!(!by_id(1, u64::MAX, u64::MAX));
    assert_eq!(WALK_FACTOR, 10);
}

/// The choice, seen by what was read: in a table of 30 rows whose `a` falls as the row id
/// rises, two rows at the table's two ends are read by id (`2 * 10 < 30`, their span the
/// table) and three by a walk (`3 * 10 = 30`); two side by side are walked (`20 >= 2 +
/// 10`: their span and a walk's start, `docs/sql-heuristics-plan.md`, section 3). Every
/// read gives row id order, by id as well (its gate 1's decision 9: the ids sorted first;
/// by id they came in the index's order before). One id, no id, and a table of one row.
#[test]
fn the_choice_in_the_order_of_the_rows() {
    let (_c, _magoi, db) = setup_tables("sql_reads_choice");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE t (id INTEGER, a INTEGER)").unwrap();
    run(&mut tx, "CREATE INDEX t_a ON t (a)").unwrap();
    let table = tx.table("t").unwrap().unwrap();
    // `a` is `2 * (300 - id)`, but row 0's is 543, between rows 29's and 28's.
    for id in 0..30 {
        let a = if id == 0 { 543 } else { 2 * (300 - id) };
        tx.insert(&table, &[Value::Integer(id), Value::Integer(a)])
            .unwrap();
    }
    // `a < 544` holds of ids 29 and 0, at the two ends: by id, in row id order.
    exec::note::take();
    assert_eq!(
        ints(&query(&mut tx, "SELECT id FROM t WHERE a < 544")),
        [0, 29]
    );
    assert_eq!(exec::note::take(), (2, 0), "by id");
    // `a < 545` holds of 29, 0 and 28: a walk of the table, in row id order.
    assert_eq!(
        ints(&query(&mut tx, "SELECT id FROM t WHERE a < 545")),
        [0, 28, 29]
    );
    assert_eq!(exec::note::take(), (0, 30), "a walk of the table");
    // 29 and 28 alone, side by side: a walk of the two rows, in row id order.
    assert_eq!(
        ints(&query(&mut tx, "SELECT id FROM t WHERE a IN (542, 544)")),
        [28, 29]
    );
    assert_eq!(exec::note::take(), (0, 2), "a walk of two rows");
    assert_eq!(
        ints(&query(&mut tx, "SELECT id FROM t WHERE a = 560")),
        [20]
    );
    assert!(query(&mut tx, "SELECT id FROM t WHERE a = 999").is_empty());
    assert!(query(&mut tx, "SELECT id FROM t WHERE a > 600").is_empty());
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
) -> impl Iterator<Item = Result<(u64, Vec<Value>), crate::engine::Error>> + 'a {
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
        walk(&tx, rows, &ids, &table, |id, values| {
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
    for (ids, missed) in [
        (vec![row_ids[19], gone, row_ids[21]], gone),
        (vec![row_ids[19], gone], gone),
        (vec![row_ids[48], past], past),
    ] {
        let rows = tx.rows(&table, ids[0]).unwrap();
        let err = model_err(walk(&tx, rows, &ids, &table, |_, _| {
            Ok(ControlFlow::Continue(()))
        }));
        assert_no_row(err, &tx, &table, missed);
    }
    // And read by its id.
    assert_no_row(model_err(get(&tx, &table, gone)), &tx, &table, gone);
    assert_no_row(model_err(get(&tx, &table, past)), &tx, &table, past);
    // Of many chunks, each error names its row's.
    let of = |row| table.chunk_of(&tx, row).unwrap();
    assert!(of(row_ids[0]) < of(gone) && of(gone) < of(past));
    assert_eq!(get(&tx, &table, row_ids[21]).unwrap(), [Value::Integer(21)]);
}

/// `err` is the `Malformed` of `row`, an id with no row, at the chunk that would hold it: the
/// first whose key is the row's or above.
#[track_caller]
fn assert_no_row(err: tables::Error, tx: &Tx<Sim>, table: &Table, row: u64) {
    match err {
        tables::Error::Malformed { key, why } => {
            let from = chunk_key(table.id(), row);
            let mut above = tx.keys(from..=chunk_key(table.id(), u64::MAX));
            assert_eq!(key, above.next().unwrap().unwrap());
            assert_eq!(why, "an index names a row the table does not have");
        }
        other => panic!("{other:?}"),
    }
}

/// The rows a walk of the ids gathered costs (`docs/sql-heuristics-plan.md`, section 3):
/// their span and a walk's start, one row by id, never more than the table; none
/// gathered, the table.
#[test]
fn the_span_of_the_ids() {
    let span = |ids: &[u64]| {
        let mut span = Span::default();
        for &id in ids {
            span.take(id);
        }
        span
    };
    let f = WALK_FACTOR;
    assert_eq!(span(&[]).walked(1_000, f), 1_000);
    assert_eq!(span(&[7]).walked(1_000, f), 1 + f);
    // Taken in any order.
    assert_eq!(span(&[12, 10, 11]).walked(1_000, f), 3 + f);
    assert_eq!(span(&[0, 999]).walked(1_000, f), 1_000);
    assert_eq!(span(&[0, u64::MAX]).walked(1_000, f), 1_000);
    // One id is read by id (`10 < 11`), two side by side walked (`20 >= 12`), and a
    // thousand of 100,000 in one run walked, spread read by id.
    assert!(by_id(1, span(&[7]).walked(100_000, f), f));
    assert!(!by_id(2, span(&[7, 8]).walked(100_000, f), f));
    let run: Vec<u64> = (5_000..6_000).collect();
    assert!(!by_id(1_000, span(&run).walked(100_000, f), f));
    let spread: Vec<u64> = (0..1_000).map(|i| i * 100).collect();
    assert!(by_id(1_000, span(&spread).walked(100_000, f), f));
    // The tests' two ends stand: 0 always by id, `u64::MAX` always a walk.
    for ids in [&[7][..], &[7, 8], &[0, u64::MAX]] {
        let n = ids.len() as u64;
        assert!(by_id(n, span(ids).walked(1_000, 0), 0), "{ids:?}");
        assert!(
            !by_id(n, span(ids).walked(1_000, u64::MAX), u64::MAX),
            "{ids:?}"
        );
    }
}

/// The walk bounded by its ids, read through a plan, by the rows read by id and walked:
/// one run walked, one id by id, ids spread by id, two runs at the table's two ends by
/// id, ids side by side with a gap of deleted rows walked over the rows left; factors 0
/// and `u64::MAX` each way; the rows the same whichever read.
#[test]
fn a_walk_bounded_by_its_ids() {
    let (_c, _magoi, db) = setup_tables("sql_reads_span");
    let mut tx = db.begin().unwrap();
    run(&mut tx, "CREATE TABLE s (id INTEGER, a INTEGER, b INTEGER)").unwrap();
    run(&mut tx, "CREATE INDEX s_a ON s (a)").unwrap();
    run(&mut tx, "CREATE INDEX s_b ON s (b)").unwrap();
    run(&mut tx, "CREATE INDEX s_id ON s (id)").unwrap();
    let table = tx.table("s").unwrap().unwrap();
    // 1,000 rows: `a` runs of ten side by side, `b` of a hundred values spread.
    let mut row_ids = Vec::new();
    for id in 0..1_000 {
        let row = [id, id / 10, id % 100].map(Value::Integer);
        row_ids.push(tx.insert(&table, &row).unwrap());
    }
    // Rows 501 and 502 deleted: a gap in the run of 500 to 503.
    for k in [501, 502] {
        assert!(tx.delete(&table, row_ids[k]).unwrap());
    }
    let cases: [(&str, (u64, u64)); 6] = [
        // 100 ids in one run: a walk of the 100 (`1,000 >= 110`), as by the table's
        // length; and 10 in one run, walked (`100 >= 20`) where by the table's length
        // they were read by id (`100 < 998`).
        ("a < 10", (0, 100)),
        ("a = 3", (0, 10)),
        // One id: by id (`10 < 11`).
        ("id = 700", (1, 0)),
        // Ten ids spread over the table: by id (`100 < 911`, their span 901).
        ("b = 7", (10, 0)),
        // Four ids at the two ends: by id (`40 < 998`, their span the table).
        ("id IN (0, 1, 998, 999)", (4, 0)),
        // Ids 500 and 503, a gap of two deleted rows between: walked, two rows passed.
        ("id IN (500, 503)", (0, 2)),
    ];
    for (w, want) in cases {
        // `a` named beside `id`, so that `s_id`'s reads read their rows, not its entries alone
        // (`docs/sql-new-reads-plan.md`, section 14).
        let text = format!("SELECT id, a FROM s WHERE {w}");
        let scan = query(&mut tx, &format!("SELECT id, a FROM s WHERE {w} OR FALSE"));
        exec::note::take();
        let rows = run_plan(&mut tx, &text, Ids::Sorted, WALK_FACTOR);
        assert_eq!(exec::note::take(), want, "{text}");
        assert_eq!(rows.rows(), scan, "{text}");
        // Factor 0 reads every id by id, `u64::MAX` walks from the first to the last.
        let by_id = run_plan(&mut tx, &text, Ids::Sorted, 0);
        assert_eq!(exec::note::take().1, 0, "{text} at 0");
        assert_eq!(by_id.rows(), scan, "{text} at 0");
        let walked = run_plan(&mut tx, &text, Ids::Sorted, u64::MAX);
        assert_eq!(exec::note::take().0, 0, "{text} at u64::MAX");
        assert_eq!(walked.rows(), scan, "{text} at u64::MAX");
        // `Any`: its ids sorted, by id in row id order (the heuristics plan's gate 1,
        // decision 9), else a walk in row id order; the same rows.
        let mut any = run_plan(&mut tx, &text, Ids::Any, WALK_FACTOR)
            .rows()
            .to_vec();
        assert_eq!(exec::note::take(), want, "{text}, Any");
        any.sort_by_key(|r| ints(std::slice::from_ref(r))[0]);
        assert_eq!(any, scan, "{text}, Any");
    }
}
