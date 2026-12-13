//! The `catch-up-reads` scenario (`docs/schema-change-plan.md`, build step 1): what the
//! reads of an index's catch-up cost, measured before the catch-up is built.
//!
//! It loads one table of `--rows` rows (1,000,000 by default) with an INTEGER index
//! that has a prefix (`k`) and a TEXT index that has none (`t`), then commits `--ops`
//! entries (10,000 by default), one writer, each updating one random row's `t`. Then,
//! each run on a client whose block cache starts empty and is the merge worker's size
//! (16 MiB), as a catch-up's would:
//!
//! - **the log of each of a run of entries**, the last 100, 1,000 and 10,000: a view
//!   of each entry, oldest first, and its log read whole and its row entries found; and
//!   the same run with the views alone, since a worker is given the roots and a client
//!   asks the partition server for each;
//! - **a changed row from two entries**: each row the last 1,000 entries changed (up to
//!   `--ops`' first 400), read at the entry before the run (as the proposal has it) and
//!   at the last (as the merged tree has it);
//! - **a search of each index** for that row's key at the entry before the run, as
//!   step 3 of the catch-up searches the proposal's index.
//!
//! "Cold" here is the block client's cache: the servers' disks are the ones the
//! entries were just written to, so the operating system's page cache may hold them, as
//! it would for a catch-up of entries committed while the index was built.

use std::collections::BTreeSet;
use std::io::Read;
use std::time::{Duration, Instant};

use magoidb::engine::{Engine, LocalConfig, Snapshot, TreeCaps};
use magoidb::model::tables::{self, Db, Index, LOG, TableDef, Value};
use magoidb::partition::PartitionServerConfig;

use crate::Result;
use crate::clients::{Rng, Sample};
use crate::options::Options;
use crate::report::{Summary, fmt_d};
use crate::tables::{columns, row};

/// The kind byte of a `Row` entry in the table model's log.
const ROW_ENTRY: u8 = 4;

pub(crate) fn catch_up_scenario(options: &Options) -> Result<()> {
    let n = options
        .rows
        .as_ref()
        .and_then(|r| r.first().copied())
        .unwrap_or(1_000_000);
    let entries = options.ops.unwrap_or(10_000) as u64;
    let cache = PartitionServerConfig::default().worker_cache_budget;
    println!();
    println!(
        "== catch-up-reads: one table of {n} rows, an INTEGER index with a prefix (k) and a \
         TEXT index without (t); {entries} entries, each updating one row's t; every run on \
         a block client whose {} MiB cache starts empty",
        cache >> 20
    );
    let dir = options
        .dir
        .join(format!("db-catch-up-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let result = run(options, &dir, n, entries, cache);
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn run(options: &Options, dir: &std::path::Path, n: u64, entries: u64, cache: usize) -> Result<()> {
    let mut config = LocalConfig {
        registry: magoidb::model::registry(),
        ..options.local_config()
    };
    config.settings.tree_memory_budget = 256 << 20;
    config.settings.block_client.cache_budget = cache;
    // One idle client set, so that a run's views share one block client, and a view held
    // open while the run starts makes the run's client a new one.
    config.settings.max_idle_sets = 1;
    config.block_server.sync_writes = options.sync;
    config.block_server.read_workers = options.read_workers;
    config.block_server.scrub_rate = options.scrub_rate;
    config.partition_server.sync_log = options.sync;
    config.lookup.sync_journal = options.sync;
    let engine = Engine::local(dir, config).map_err(|e| format!("starting: {e}"))?;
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
                name: "w",
                columns: &columns(),
                indexes: &[Index::new("k", &["k"]), Index::new("t", &["t"])],
            },
            (1..=n).map(row),
        )
        .map_err(|e| format!("loading: {e}"))?;
    tx.commit().map_err(|e| format!("loading: {e}"))?;
    println!("   loaded in {}", fmt_d(started.elapsed()));

    // The entries: one update each, the row and its new text noted.
    let started = Instant::now();
    let mut rng = Rng::new(n);
    let mut changed: Vec<(u64, u64)> = Vec::new();
    for _ in 0..entries {
        let id = 1 + rng.below(n);
        let t = row(rng.next())[2].clone();
        let mut tx = db.begin().map_err(|e| e.to_string())?;
        tx.update(&table, id, &[("t", t)])
            .map_err(|e| e.to_string())?;
        let head = tx.commit().map_err(|e| format!("commit: {e}"))?;
        changed.push((head.index, id));
    }
    let elapsed = started.elapsed();
    println!(
        "   {entries} entries committed in {} ({:.1} a second)",
        fmt_d(elapsed),
        entries as f64 / elapsed.as_secs_f64()
    );
    let last = changed.last().map_or(0, |&(i, _)| i);

    println!("{}  {:>10}", Summary::header("read"), "per entry");
    for run in [100u64, 1_000, 10_000] {
        if run > entries {
            continue;
        }
        let first = last - run + 1;
        let expect: Vec<u64> = changed
            .iter()
            .filter(|&&(i, _)| i >= first)
            .map(|&(_, id)| id)
            .collect();
        // The views alone, then the views and their logs, each on a new client.
        for with_log in [false, true] {
            let blocker = db.view().map_err(|e| e.to_string())?;
            let mut found = Vec::new();
            let t0 = Instant::now();
            let mut samples = Vec::new();
            for index in first..=last {
                let at = t0.elapsed();
                let started = Instant::now();
                let view = db.view_at(index).map_err(|e| e.to_string())?;
                if with_log {
                    let mut bytes = Vec::new();
                    view.record(LOG)
                        .map_err(|e| e.to_string())?
                        .read_to_end(&mut bytes)
                        .map_err(|e| e.to_string())?;
                    found.extend(rows_in_log(&bytes, table.id())?);
                }
                drop(view);
                samples.push(Sample {
                    at,
                    took: started.elapsed(),
                });
            }
            let elapsed = t0.elapsed();
            drop(blocker);
            if with_log && found != expect {
                return Err(format!(
                    "the logs of {run} entries named {} rows, not {}",
                    found.len(),
                    expect.len()
                ));
            }
            let label = format!("{run} {}", if with_log { "logs" } else { "views" });
            let summary = Summary::of(samples.iter(), elapsed, 0);
            println!(
                "{}  {:>10}",
                summary.row(&label),
                fmt_d(elapsed / run as u32)
            );
        }
    }

    // A changed row from two entries, and a search of each index, for the rows the
    // last 1,000 entries changed.
    let run = entries.min(1_000);
    let first = last - run + 1;
    let ids: BTreeSet<u64> = changed
        .iter()
        .filter(|&&(i, _)| i >= first)
        .map(|&(_, id)| id)
        .take(400)
        .collect();
    let blocker = db.view().map_err(|e| e.to_string())?;
    let base = db.view_at(first - 1).map_err(|e| e.to_string())?;
    let head = db.view_at(last).map_err(|e| e.to_string())?;
    let base_table = base
        .table("w")
        .map_err(|e| e.to_string())?
        .ok_or("no table at the base")?;
    let head_table = head
        .table("w")
        .map_err(|e| e.to_string())?
        .ok_or("no table at the head")?;
    let mut two_rows = Vec::new();
    let mut search_k = Vec::new();
    let mut search_t = Vec::new();
    let t0 = Instant::now();
    for &id in &ids {
        let at = t0.elapsed();
        let started = Instant::now();
        let old = base
            .get(&base_table, id)
            .map_err(|e| e.to_string())?
            .ok_or(format!("row {id} missing at the base"))?;
        head.get(&head_table, id)
            .map_err(|e| e.to_string())?
            .ok_or(format!("row {id} missing at the head"))?;
        two_rows.push(Sample {
            at,
            took: started.elapsed(),
        });
        for (index, column, samples) in [("k", 1, &mut search_k), ("t", 2, &mut search_t)] {
            let key: Vec<Value> = vec![old[column].clone()];
            let at = t0.elapsed();
            let started = Instant::now();
            let mut rows = base
                .index_from(&base_table, index, &key)
                .map_err(|e| e.to_string())?;
            let mut hit = false;
            // Rows of an equal key follow in row id order: the search ends at the first.
            for found in rows.by_ref().take(4) {
                if found.map_err(|e| e.to_string())? == id {
                    hit = true;
                    break;
                }
            }
            samples.push(Sample {
                at,
                took: started.elapsed(),
            });
            if !hit && index == "k" {
                return Err(format!("row {id} not found by k"));
            }
        }
    }
    let elapsed = t0.elapsed();
    drop((base, head, blocker));
    println!();
    println!(
        "-- {} rows changed by the last {run} entries, read at entry {} and at {last} (two \
         row reads) and searched for in each index at entry {}",
        ids.len(),
        first - 1,
        first - 1
    );
    println!("{}  ", Summary::header("read"));
    for (label, samples) in [
        ("two rows", &two_rows),
        ("search k", &search_k),
        ("search t", &search_t),
    ] {
        let busy: Duration = samples.iter().map(|s| s.took).sum();
        let summary = Summary::of(samples.iter(), busy.min(elapsed), 0);
        println!("{}", summary.row(label));
    }
    Ok(())
}

/// The row ids of table `table`'s `Row` entries in a log record: `[len u32 LE][entry]`
/// one after another, a `Row` entry `[4][table u32][row u64][seen u32]`, big-endian.
fn rows_in_log(bytes: &[u8], table: u32) -> Result<Vec<u64>> {
    let mut rows = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let len = bytes
            .get(at..at + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize)
            .ok_or("a log cut inside a length")?;
        let entry = bytes
            .get(at + 4..at + 4 + len)
            .ok_or("a log cut inside an entry")?;
        if entry.first() == Some(&ROW_ENTRY) && entry.len() == 17 {
            let t = u32::from_be_bytes(entry[1..5].try_into().unwrap());
            if t == table {
                rows.push(u64::from_be_bytes(entry[5..13].try_into().unwrap()));
            }
        }
        at += 4 + len;
    }
    Ok(rows)
}
