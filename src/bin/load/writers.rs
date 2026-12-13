//! The `tables-writers` scenario (`docs/table-model-plan.md`, build step 7): several
//! writers on one table of `--rows` rows (100,000 by default), each committing one
//! change at a time: half update a random row's `t`, which moves it in an index whose
//! comparisons read rows, and half insert a row. Commits from the same base are merged
//! by the four passes on the partition's one worker. It runs for each count of
//! `--clients` (1, 4 and 8 by default), with the merge's cache of probed rows off and
//! then on, each on a system of its own. A refused commit counts as a call, and in
//! the `refused` column.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use magoidb::engine::{self, Engine, LocalConfig, TreeCaps};
use magoidb::model::named::Named;
use magoidb::model::tables::{self, Collations, Db, Index, TableDef, Tables};
use magoidb::partition::Registry;

use crate::Result;
use crate::clients::{Op, Rng, timed};
use crate::options::Options;
use crate::report::Summary;
use crate::tables::{columns, row};

pub(crate) fn writers_scenario(options: &Options) -> Result<()> {
    let n = options
        .rows
        .as_ref()
        .and_then(|r| r.first().copied())
        .unwrap_or(100_000);
    let counts = options.clients.clone().unwrap_or_else(|| vec![1, 4, 8]);
    let duration = options.seconds(10.0);
    println!();
    println!(
        "== tables-writers: one table of {n} rows, a unique INTEGER index and a TEXT index \
         with no prefix; each commit updates a row's text or inserts a row; {:.0} s each \
         (+c: the merge keeps a cache of probed rows)",
        duration.as_secs_f64()
    );
    println!(
        "{}  {:>7} {:>8}",
        Summary::header("writers"),
        "merged",
        "refused"
    );
    for cache in [false, true] {
        let dir = options
            .dir
            .join(format!("db-tables-writers-{}-{cache}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let result = run(options, &dir, n, &counts, duration, cache);
        let _ = std::fs::remove_dir_all(&dir);
        result?;
    }
    Ok(())
}

fn run(
    options: &Options,
    dir: &std::path::Path,
    n: u64,
    counts: &[usize],
    duration: std::time::Duration,
    cache: bool,
) -> Result<()> {
    let mut registry = Registry::new();
    magoidb::model::register::<Named>(&mut registry);
    Tables::new(Collations::new())
        .with_probe_cache(cache)
        .register(&mut registry);
    let mut config = LocalConfig {
        registry,
        ..options.local_config()
    };
    config.settings.tree_memory_budget = 256 << 20;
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
    let mut tx = db.begin().map_err(|e| e.to_string())?;
    let table = tx
        .load_table(
            &TableDef {
                name: "w",
                columns: &columns(),
                indexes: &[Index::new("k", &["k"]).unique(), Index::new("t", &["t"])],
            },
            (1..=n).map(row),
        )
        .map_err(|e| format!("loading: {e}"))?;
    tx.commit().map_err(|e| format!("loading: {e}"))?;
    let next = Arc::new(AtomicU64::new(n + 1));
    for &clients in counts {
        db.reserve_ids(&table, 50_000 * clients as u64)
            .map_err(|e| e.to_string())?;
        let merged = Arc::new(AtomicU64::new(0));
        let refused = Arc::new(AtomicU64::new(0));
        let ops: Vec<Op> = (0..clients)
            .map(|c| {
                let (db, table) = (db.clone(), table.clone());
                let (next, merged, refused) = (next.clone(), merged.clone(), refused.clone());
                let mut rng = Rng::new(n ^ ((c as u64) << 32));
                let op: Op = Box::new(move || {
                    let mut tx = db.begin().map_err(|e| e.to_string())?;
                    let base = tx.base();
                    if rng.below(2) == 0 {
                        let id = 1 + rng.below(n);
                        let t = row(rng.next())[2].clone();
                        tx.update(&table, id, &[("t", t)])
                            .map_err(|e| e.to_string())?;
                    } else {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        tx.insert(&table, &row(i)).map_err(|e| e.to_string())?;
                    }
                    match tx.commit() {
                        Ok(head) => {
                            if head.index > base.index + 1 {
                                merged.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Err(engine::Error::Rejected { reason, .. })
                            if tables::worth_another_attempt(&reason) =>
                        {
                            refused.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(err) => return Err(format!("commit: {err}")),
                    }
                    Ok(true)
                });
                op
            })
            .collect();
        let (samples, elapsed) = timed(ops, duration, || {
            merged.store(0, Ordering::Relaxed);
            refused.store(0, Ordering::Relaxed);
        })?;
        let summary = Summary::of(samples.iter().flatten(), elapsed, 0);
        let label = format!("{clients}{}", if cache { " +c" } else { "" });
        println!(
            "{}  {:>7} {:>8}",
            summary.row(&label),
            merged.load(Ordering::Relaxed),
            refused.load(Ordering::Relaxed)
        );
    }
    Ok(())
}
