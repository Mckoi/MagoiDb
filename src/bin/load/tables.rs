//! The `tables` scenario (`docs/table-model-plan.md`, build step 4): what the table
//! model's client calls cost at ten thousand, a hundred thousand and a million rows.
//!
//! For each size it starts a system with `Engine::local`, and loads eight tables of the
//! same rows with `tables::Tx::load_table`: one with no index, six with one index each
//! (an INTEGER column with and without a prefix, a TEXT column of distinct leads with
//! and without, and a TEXT column whose values share their first 8 bytes with and
//! without), and one with three (the INTEGER and both TEXT columns, each in its default
//! form). Then it times:
//!
//! - a row by id, through one view;
//! - an index read: the first row id from a random row's key, through one view;
//! - an insert, the call alone, many in one transaction;
//! - an insert as a whole transaction: begin, insert, commit.
//!
//! The index reads and inserts run, table by table, once to warm the block client's
//! cache (not shown), then without the cache of probed rows, with it, and without it
//! again, so that what the order of the runs does shows beside what the cache does. A view
//! or a transaction has a cache of its own, so the reads through one view and the
//! inserts in one transaction are the cache's best case, and one insert a transaction
//! its worst. Ids are reserved before each timed run, so that no measured commit is
//! rejected for its own lease.

use std::time::{Duration, Instant};

use magoidb::engine::{Engine, LocalConfig, TreeCaps};
use magoidb::model::tables::{self, Column, Db, Index, LEASE_IDS, TableDef, Type, Value};

use crate::Result;
use crate::clients::{Rng, Sample};
use crate::options::Options;
use crate::report::{Summary, fmt_d};

/// The tables, each named for its index and holding it as `ix_` and the table's name
/// ([`index_of`]), since an index's name is unique in the partition (`three` holds `k`,
/// `t` and `s`).
fn tables() -> Vec<(&'static str, Vec<Index>)> {
    vec![
        ("plain", vec![]),
        ("k", vec![Index::new(index_of("k"), &["k"])]),
        (
            "k_np",
            vec![Index::new(index_of("k_np"), &["k"]).without_prefix()],
        ),
        (
            "t_p",
            vec![Index::new(index_of("t_p"), &["t"]).with_prefix()],
        ),
        ("t", vec![Index::new(index_of("t"), &["t"])]),
        (
            "s_p",
            vec![Index::new(index_of("s_p"), &["s"]).with_prefix()],
        ),
        ("s", vec![Index::new(index_of("s"), &["s"])]),
        (
            "three",
            vec![
                Index::new("k", &["k"]),
                Index::new("t", &["t"]),
                Index::new("s", &["s"]),
            ],
        ),
    ]
}

/// The name of the one index of the table `table`.
fn index_of(table: &str) -> String {
    format!("ix_{table}")
}

pub(crate) fn columns() -> Vec<Column> {
    vec![
        Column::new("id", Type::Integer).not_null(),
        Column::new("k", Type::Integer).not_null(),
        Column::new("t", Type::Text).not_null(),
        Column::new("s", Type::Text).not_null(),
    ]
}

/// SplitMix64's mixing of `i`: a bijection, so distinct for each `i`.
fn mix(i: u64) -> u64 {
    let mut z = i.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The row of number `i`: its number; a random INTEGER, distinct; 12 random letters,
/// whose first 8 bytes tell rows apart; and `U0000000` then 10 digits of `i`, whose
/// first 8 bytes are the same in every row.
pub(crate) fn row(i: u64) -> Vec<Value> {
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
        Value::Integer(mix(i) as i64),
        Value::text(t),
        Value::text(format!("U0000000{i:010}")),
    ]
}

/// The key of row `i` in the index of table `name` (the first index of `three`).
fn key(name: &str, i: u64) -> Vec<Value> {
    let r = row(i);
    match name {
        "k" | "k_np" | "three" => vec![r[1].clone()],
        "t" | "t_p" => vec![r[2].clone()],
        _ => vec![r[3].clone()],
    }
}

pub(crate) fn tables_scenario(options: &Options) -> Result<()> {
    let sizes = options
        .rows
        .clone()
        .unwrap_or_else(|| vec![10_000, 100_000, 1_000_000]);
    let ops = options.ops.unwrap_or(400);
    let limit = options.seconds(5.0);
    let budget = magoidb::engine::Settings::default().tree_memory_budget;
    println!();
    println!(
        "== tables: {} KiB leaves, a tree memory budget of {} MiB, a block client cache of \
         {} MiB, leases of {LEASE_IDS}; each run up to {ops} calls ({} whole \
         transactions) or {:.0} s",
        TreeCaps::DEFAULT.max_leaf_size >> 10,
        budget >> 20,
        magoidb::engine::ClientConfig::default().cache_budget >> 20,
        ops / 4,
        limit.as_secs_f64()
    );
    for n in sizes {
        run_size(options, n, ops, limit, budget)?;
    }
    Ok(())
}

fn run_size(options: &Options, n: u64, ops: usize, limit: Duration, budget: usize) -> Result<()> {
    let dir = options
        .dir
        .join(format!("db-tables-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut config = LocalConfig {
        registry: magoidb::model::registry(),
        ..options.local_config()
    };
    config.settings.tree_memory_budget = budget;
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
        // A first commit, so that the first load's time does not include the
        // partition's start.
        let mut tx = db.begin().map_err(|e| e.to_string())?;
        tx.create_table(&TableDef {
            name: "warm",
            columns: &columns(),
            indexes: &[],
        })
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| format!("warming up: {e}"))?;
        println!();
        println!(
            "-- {n} rows (+c: with the cache of probed rows; .2: without it again, after the \
             run with it; each table's runs follow one that is not shown)"
        );
        let cols = columns();
        let mut handles = Vec::new();
        for (name, indexes) in tables() {
            let started = Instant::now();
            let mut tx = db.begin().map_err(|e| e.to_string())?;
            let table = tx
                .load_table(
                    &TableDef {
                        name,
                        columns: &cols,
                        indexes: &indexes,
                    },
                    (1..=n).map(row),
                )
                .map_err(|e| format!("loading {name}: {e}"))?;
            let loaded = started.elapsed();
            tx.commit().map_err(|e| format!("committing {name}: {e}"))?;
            println!(
                "   loaded {name:>6}: {} building, {} with the commit",
                fmt_d(loaded),
                fmt_d(started.elapsed())
            );
            handles.push((name, table));
        }
        println!("{}  ", Summary::header("call"));
        let mut rng = Rng::new(n);
        let plain = &handles[0].1;
        let view = db.view().map_err(|e| e.to_string())?;
        let samples = repeat(ops, limit, || {
            let id = 1 + rng.below(n);
            let started = Instant::now();
            let found = view.get(plain, id).map_err(|e| e.to_string())?;
            let took = started.elapsed();
            if found.is_none() {
                return Err(format!("row {id} is missing"));
            }
            Ok(took)
        })?;
        print_row("get by id", &samples);
        drop(view);
        // New rows' numbers, past every loaded one, so that no key repeats.
        let mut next = n + 1;
        // Each table with and without the cache, one after the other, so that the
        // block client's cache and the disk are in about the same state for both.
        for (name, table) in &handles {
            // A warm-up run, not shown, so that the block client's cache is as warm for
            // the first run shown as for the others; then without the cache, with it,
            // and without it again, so that what the runs' order does shows.
            for (cache, mark) in [
                (false, None),
                (false, Some("")),
                (true, Some("+c")),
                (false, Some(".2")),
            ] {
                let db = db.clone().with_probe_cache(cache);
                if *name == "plain" && mark != Some("") && mark.is_some() {
                    continue;
                }
                let show = |label: &str, samples: &(Vec<Sample>, Duration)| {
                    if let Some(mark) = mark {
                        print_row(&format!("{label} {name}{mark}"), samples);
                    }
                };
                if *name != "plain" && *name != "three" {
                    let view = db.view().map_err(|e| e.to_string())?;
                    let index = &index_of(name);
                    let samples = repeat(ops, limit, || {
                        let i = 1 + rng.below(n);
                        let k = key(name, i);
                        let started = Instant::now();
                        let first = view
                            .index_from(table, index, &k)
                            .map_err(|e| e.to_string())?
                            .next()
                            .transpose()
                            .map_err(|e| e.to_string())?;
                        let took = started.elapsed();
                        if first != Some(i) {
                            return Err(format!("{name}: row {i} found as {first:?}"));
                        }
                        Ok(took)
                    })?;
                    show("read", &samples);
                }
                db.reserve_ids(table, ops as u64 + ops as u64 / 4 + 2)
                    .map_err(|e| e.to_string())?;
                let mut tx = db.begin().map_err(|e| e.to_string())?;
                let samples = repeat(ops, limit, || {
                    let values = row(next);
                    next += 1;
                    let started = Instant::now();
                    tx.insert(table, &values).map_err(|e| e.to_string())?;
                    Ok(started.elapsed())
                })?;
                tx.commit().map_err(|e| format!("insert {name}: {e}"))?;
                show("insert", &samples);
                let samples = repeat(ops / 4, limit, || {
                    let values = row(next);
                    next += 1;
                    let started = Instant::now();
                    let mut tx = db.begin().map_err(|e| e.to_string())?;
                    tx.insert(table, &values).map_err(|e| e.to_string())?;
                    tx.commit().map_err(|e| format!("insert {name}: {e}"))?;
                    Ok(started.elapsed())
                })?;
                show("insert tx", &samples);
            }
        }
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// Runs `op` up to `count` times, or until `limit` has passed, and returns each run's
/// time as `op` measured it.
fn repeat(
    count: usize,
    limit: Duration,
    mut op: impl FnMut() -> Result<Duration>,
) -> Result<(Vec<Sample>, Duration)> {
    let t0 = Instant::now();
    let mut samples = Vec::new();
    while samples.len() < count && t0.elapsed() < limit {
        let at = t0.elapsed();
        let took = op()?;
        samples.push(Sample { at, took });
    }
    Ok((samples, t0.elapsed()))
}

fn print_row(label: &str, (samples, elapsed): &(Vec<Sample>, Duration)) {
    // The rate is of the calls' own time, not of the time between them.
    let busy: Duration = samples.iter().map(|s| s.took).sum();
    let summary = Summary::of(
        samples.iter(),
        busy.min(*elapsed).max(Duration::from_nanos(1)),
        0,
    );
    println!("{}", summary.row(label));
}
