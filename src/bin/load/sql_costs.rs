//! The `sql-costs` scenario (`docs/sql-counts-plan.md`, section 9, part one): what the
//! reads the SQL planner costs cost, in rows walked, through the public calls of
//! `tables` alone.
//!
//! For each `--rows` size it starts a system with `Engine::local` and loads one table,
//! `c`: an INTEGER key `id` (its primary key), `few` (an INTEGER of 100 values, each
//! held by one row in 100), `many` (an INTEGER, distinct), `t` (12 random letters, TEXT,
//! an index without a prefix, as `CREATE INDEX` makes it), an index on each and one on
//! `(few, many)`. Then, in rounds, each its own transaction:
//!
//! - **a row walked**: the whole table by `Tx::rows`, its time over its rows: the unit
//!   every other line is given in;
//! - **a row by its id**: `Tx::get` of a random id;
//! - **a search** of each index: `index_range` of a random key opened and its first id
//!   read, as the executor's read begins;
//! - **a count** of the same range by `index_count`, with the cache of probed rows off,
//!   on, and on with the search of the same key after it (the executor's search after the
//!   planner's count), each call with the cache in a transaction of its own, begun
//!   untimed, so that its cache starts empty; and a count of a range of half the table,
//!   which costs what a point does;
//! - **the crossing**: the ids of 1 row in 4, 8, 16, 32, 64 and 128 of the table, spread
//!   evenly and bunched (one run of ids from a random place), read each by `Tx::get` and
//!   by one walk of `Tx::rows` from the first to the last, as the executor's two reads
//!   do, each after a whole walk not timed, so that both start from the same blocks in the
//!   cache. Where the two cross is where `WALK_FACTOR` belongs.
//!
//! Each line gives every round's mean and the least and greatest of them, so that the
//! spread shows beside the number.

use std::ops::Bound;
use std::time::{Duration, Instant};

use magoidb::engine::{Engine, LocalConfig, TreeCaps};
use magoidb::model::tables::{self, Column, Db, Index, Table, TableDef, Tx, Type, Value};

use crate::Result;
use crate::clients::Rng;
use crate::options::Options;
use crate::report::fmt_d;

/// The rounds each line is measured in.
const ROUNDS: usize = 3;

/// The values of `few`.
const FEW: u64 = 100;

/// The crossing's spacings: 1 row in each.
const SPACINGS: [u64; 6] = [4, 8, 16, 32, 64, 128];

fn columns() -> Vec<Column> {
    vec![
        Column::new("id", Type::Integer).not_null(),
        Column::new("few", Type::Integer).not_null(),
        Column::new("many", Type::Integer).not_null(),
        Column::new("t", Type::Text).not_null(),
    ]
}

fn indexes() -> Vec<Index> {
    vec![
        Index::primary("c_pkey", &["id"]),
        Index::new("c_few", &["few"]),
        Index::new("c_many", &["many"]),
        Index::new("c_t", &["t"]),
        Index::new("c_few_many", &["few", "many"]),
    ]
}

/// SplitMix64's mixing of `i`: a bijection, so distinct for each `i`.
fn mix(i: u64) -> u64 {
    let mut z = i.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Row `i` of `c`; ids from 1, so that row `i` has id `i` in a new table.
fn row(i: u64) -> Vec<Value> {
    let mut letters = mix(i ^ 0x5555_5555);
    let t: String = (0..12)
        .map(|_| {
            let c = char::from(b'a' + (letters % 26) as u8);
            letters /= 26;
            c
        })
        .collect();
    vec![
        Value::Integer(i as i64),
        Value::Integer((mix(i ^ 0xAAAA) % FEW) as i64),
        Value::Integer(mix(i) as i64 >> 1),
        Value::text(t),
    ]
}

/// The key of row `i` in the index named `index`.
fn key(index: &str, i: u64) -> Vec<Value> {
    let r = row(i);
    match index {
        "c_pkey" => vec![r[0].clone()],
        "c_few" => vec![r[1].clone()],
        "c_many" => vec![r[2].clone()],
        "c_t" => vec![r[3].clone()],
        _ => vec![r[1].clone(), r[2].clone()],
    }
}

pub(crate) fn sql_costs_scenario(options: &Options) -> Result<()> {
    let sizes = options
        .rows
        .clone()
        .unwrap_or_else(|| vec![100_000, 1_000_000]);
    let ops = options.ops.unwrap_or(4_000);
    println!();
    println!(
        "== sql-costs: the SQL planner's reads, in rows walked; {ROUNDS} rounds of each, \
         each round {ops} calls (the crossing: every id of its spacing); a block client \
         cache of {} MiB",
        magoidb::engine::ClientConfig::default().cache_budget >> 20,
    );
    for n in sizes {
        run_size(options, n, ops)?;
    }
    Ok(())
}

fn run_size(options: &Options, n: u64, ops: usize) -> Result<()> {
    let dir = options
        .dir
        .join(format!("db-sql-costs-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut config = LocalConfig {
        registry: magoidb::model::registry(),
        ..options.local_config()
    };
    config.block_server.sync_writes = options.sync;
    config.block_server.read_workers = options.read_workers;
    config.block_server.scrub_rate = options.scrub_rate;
    config.partition_server.sync_log = options.sync;
    config.lookup.sync_journal = options.sync;
    let result = (|| {
        let engine = Engine::local(&dir, config).map_err(|e| format!("starting: {e}"))?;
        engine
            .create_partition("bench", tables::KIND, TreeCaps::DEFAULT)
            .map_err(|e| format!("creating the partition: {e}"))?;
        let partition = engine
            .partition("bench")
            .map_err(|e| format!("opening the partition: {e}"))?;
        let db = Db::new(&partition).map_err(|e| e.to_string())?;
        let started = Instant::now();
        let mut tx = db.begin().map_err(|e| e.to_string())?;
        let table = tx
            .load_table(
                &TableDef {
                    name: "c",
                    columns: &columns(),
                    indexes: &indexes(),
                },
                (1..=n).map(row),
            )
            .map_err(|e| format!("loading: {e}"))?;
        tx.commit()
            .map_err(|e| format!("committing the load: {e}"))?;
        println!();
        println!(
            "-- {n} rows, loaded and committed in {}",
            fmt_d(started.elapsed())
        );
        let mut lines = Lines::default();
        let mut rng = Rng::new(n);
        // A walk not shown, so that the first round's cache is as warm as the others'.
        walk_all(&db.begin().map_err(|e| e.to_string())?, &table, n)?;
        for round in 0..ROUNDS {
            let tx = db.begin().map_err(|e| e.to_string())?;
            let walked = walk_all(&tx, &table, n)?;
            lines.put("a row walked (Tx::rows)", round, walked);
            let by_id = mean(ops, || {
                let id = 1 + rng.below(n);
                let started = Instant::now();
                let found = tx.get(&table, id).map_err(|e| e.to_string())?;
                let took = started.elapsed();
                found.ok_or(format!("row {id} is missing"))?;
                Ok(took)
            })?;
            lines.put("a row by its id (Tx::get)", round, by_id);
            for index in ["c_pkey", "c_few", "c_many", "c_t", "c_few_many"] {
                // Each call with the cache of probed rows in a transaction of its own, begun
                // untimed, so that its cache starts empty, as a plan's first count finds it;
                // and in it, untimed, the index's length read (`fresh`), as a plan's gather
                // reads one before it counts, so that the table's schema is checked before
                // the clock starts (found by the verification of the review's fixes: the
                // first call of a transaction reads and checks the schema).
                let cached = db.clone().with_probe_cache(true);
                let search = mean(ops, || {
                    let k = key(index, 1 + rng.below(n));
                    let started = Instant::now();
                    first_of(&tx, &table, index, &k)?;
                    Ok(started.elapsed())
                })?;
                lines.put(&format!("search {index}"), round, search);
                let count = mean(ops, || {
                    let k = key(index, 1 + rng.below(n));
                    let started = Instant::now();
                    count_of(&tx, &table, index, &k)?;
                    Ok(started.elapsed())
                })?;
                lines.put(&format!("count {index}"), round, count);
                let count_cached = mean(ops, || {
                    let k = key(index, 1 + rng.below(n));
                    let tx_cached = fresh(&cached, &table, index)?;
                    let started = Instant::now();
                    count_of(&tx_cached, &table, index, &k)?;
                    Ok(started.elapsed())
                })?;
                lines.put(&format!("count {index} +c"), round, count_cached);
                // The planner's count and then the executor's search of the same key.
                let both = mean(ops, || {
                    let k = key(index, 1 + rng.below(n));
                    let tx_cached = fresh(&cached, &table, index)?;
                    let started = Instant::now();
                    count_of(&tx_cached, &table, index, &k)?;
                    first_of(&tx_cached, &table, index, &k)?;
                    Ok(started.elapsed())
                })?;
                lines.put(&format!("count+search {index} +c"), round, both);
            }
            // A range of half the table costs its two searches, as a point does.
            let wide = mean(ops, || {
                let from = rng.below(FEW / 2) as i64;
                let started = Instant::now();
                tx.index_count(
                    &table,
                    "c_few",
                    Bound::Included(&[Value::Integer(from)]),
                    Bound::Excluded(&[Value::Integer(from + FEW as i64 / 2)]),
                )
                .map_err(|e| e.to_string())?;
                Ok(started.elapsed())
            })?;
            lines.put("count c_few, half the table", round, wide);
            for spacing in SPACINGS {
                let spread: Vec<u64> = (0..n / spacing).map(|j| 1 + j * spacing).collect();
                let start = 1 + rng.below(n - n / spacing);
                let bunched: Vec<u64> = (start..start + n / spacing).collect();
                for (how, ids) in [("spread", &spread), ("bunched", &bunched)] {
                    // Each read after a whole walk, not timed, so that both start from the
                    // same blocks in the block client's cache, and neither reads what the
                    // other just loaded.
                    walk_all(&tx, &table, n)?;
                    let by_id = timed(|| {
                        for &id in ids.iter() {
                            tx.get(&table, id)
                                .map_err(|e| e.to_string())?
                                .ok_or(format!("row {id} is missing"))?;
                        }
                        Ok(())
                    })?;
                    walk_all(&tx, &table, n)?;
                    let walk = timed(|| walk_ids(&tx, &table, ids))?;
                    lines.put(&format!("1 in {spacing} {how}, by id"), round, by_id);
                    lines.put(&format!("1 in {spacing} {how}, walk"), round, walk);
                }
            }
        }
        lines.print(n);
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// Walks the whole table, and gives the time of a row.
/// A transaction of `db` begun, and the length of `index` read in it, untimed: what a
/// plan's gather has done before its first count.
fn fresh<C: magoidb::engine::Connector>(db: &Db<C>, table: &Table, index: &str) -> Result<Tx<C>> {
    let tx = db.begin().map_err(|e| e.to_string())?;
    tx.index_len(table, index).map_err(|e| e.to_string())?;
    Ok(tx)
}

fn walk_all<C: magoidb::engine::Connector>(tx: &Tx<C>, table: &Table, n: u64) -> Result<Duration> {
    let started = Instant::now();
    let mut seen = 0;
    for item in tx.rows(table, 0).map_err(|e| e.to_string())? {
        item.map_err(|e| e.to_string())?;
        seen += 1;
    }
    let took = started.elapsed();
    if seen != n {
        return Err(format!("walked {seen} rows of {n}"));
    }
    Ok(took / n as u32)
}

/// One walk of `Tx::rows` from the first of `ids` (sorted) to the last, keeping the rows
/// they name, as the executor's walk does.
fn walk_ids<C: magoidb::engine::Connector>(tx: &Tx<C>, table: &Table, ids: &[u64]) -> Result<()> {
    let (Some(&first), Some(&last)) = (ids.first(), ids.last()) else {
        return Ok(());
    };
    let mut next = ids.iter().peekable();
    let mut kept = 0;
    for item in tx.rows(table, first).map_err(|e| e.to_string())? {
        let (id, _) = item.map_err(|e| e.to_string())?;
        if next.peek() == Some(&&id) {
            next.next();
            kept += 1;
        }
        if id >= last {
            break;
        }
    }
    if kept != ids.len() {
        return Err(format!("the walk kept {kept} rows of {}", ids.len()));
    }
    Ok(())
}

fn first_of<C: magoidb::engine::Connector>(
    tx: &Tx<C>,
    table: &Table,
    index: &str,
    key: &[Value],
) -> Result<u64> {
    tx.index_range(table, index, Bound::Included(key), Bound::Included(key))
        .map_err(|e| e.to_string())?
        .next()
        .ok_or(format!("{index}: no row for {key:?}"))?
        .map_err(|e| e.to_string())
}

fn count_of<C: magoidb::engine::Connector>(
    tx: &Tx<C>,
    table: &Table,
    index: &str,
    key: &[Value],
) -> Result<u64> {
    let count = tx
        .index_count(table, index, Bound::Included(key), Bound::Included(key))
        .map_err(|e| e.to_string())?;
    if count == 0 {
        return Err(format!("{index}: no row counted for {key:?}"));
    }
    Ok(count)
}

/// The mean of `ops` calls' times, each as `op` measured it.
fn mean(ops: usize, mut op: impl FnMut() -> Result<Duration>) -> Result<Duration> {
    let mut total = Duration::ZERO;
    for _ in 0..ops {
        total += op()?;
    }
    Ok(total / ops as u32)
}

/// A time to three figures: in ns below 10 µs, where `fmt_d` would show a row walked as
/// 0.
fn short(d: Duration) -> String {
    if d < Duration::from_micros(10) {
        format!("{}ns", d.as_nanos())
    } else {
        fmt_d(d)
    }
}

fn timed(op: impl FnOnce() -> Result<()>) -> Result<Duration> {
    let started = Instant::now();
    op()?;
    Ok(started.elapsed())
}

/// Each line's time in each round, in the order first put.
#[derive(Default)]
struct Lines {
    lines: Vec<(String, [Duration; ROUNDS])>,
}

impl Lines {
    fn put(&mut self, label: &str, round: usize, took: Duration) {
        match self.lines.iter_mut().find(|(l, _)| l == label) {
            Some((_, rounds)) => rounds[round] = took,
            None => {
                let mut rounds = [Duration::ZERO; ROUNDS];
                rounds[round] = took;
                self.lines.push((label.to_string(), rounds));
            }
        }
    }

    /// Prints each line's rounds and the least and greatest, in time and in rows
    /// walked (each round against its own round's row walked), and for the crossing
    /// each spacing's reads by id over its walk.
    fn print(&self, n: u64) {
        let unit = self.lines[0].1;
        println!(
            "{:>34} {:>27}   {:>23}",
            "", "time, each round", "rows walked, each round; least-greatest"
        );
        for (label, rounds) in &self.lines {
            let crossing = label.starts_with("1 in ");
            let walked: Vec<f64> = rounds
                .iter()
                .zip(unit)
                .map(|(t, u)| t.as_secs_f64() / u.as_secs_f64().max(1e-12))
                .collect();
            let times: Vec<String> = rounds.iter().map(|t| short(*t)).collect();
            let least = walked.iter().copied().fold(f64::INFINITY, f64::min);
            let most = walked.iter().copied().fold(0.0, f64::max);
            let shown: Vec<String> = walked.iter().map(|w| format!("{w:.1}")).collect();
            if crossing {
                // A whole read: its time alone.
                println!("{label:>34} {:>27}", times.join(" "));
            } else {
                println!(
                    "{label:>34} {:>27}   {}; {least:.1}-{most:.1}",
                    times.join(" "),
                    shown.join(" "),
                );
            }
        }
        // Each spacing's reads by id over its walk: below 1 reading by id is cheaper.
        println!("   the crossing, by id over the walk, each round (n = {n}):");
        for spacing in SPACINGS {
            for how in ["spread", "bunched"] {
                let find = |what: &str| {
                    self.lines
                        .iter()
                        .find(|(l, _)| *l == format!("1 in {spacing} {how}, {what}"))
                        .map(|(_, r)| *r)
                };
                if let (Some(by_id), Some(walk)) = (find("by id"), find("walk")) {
                    let ratios: Vec<String> = by_id
                        .iter()
                        .zip(walk)
                        .map(|(a, b)| format!("{:.2}", a.as_secs_f64() / b.as_secs_f64()))
                        .collect();
                    println!(
                        "{:>34} {}",
                        format!("1 in {spacing} {how}"),
                        ratios.join(" ")
                    );
                }
            }
        }
    }
}
