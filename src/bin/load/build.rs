//! The `index-build` scenario (`docs/schema-change-plan.md`, build step 7): what
//! building an index costs at ten thousand, a hundred thousand and a million rows
//! (`--rows`), alone and merged beside writers, for an INTEGER index with a prefix in
//! its slots (`k`) and a TEXT index without (`t`).
//!
//! For each size it starts a system, loads one table of the `tables` scenario's rows
//! with no index, and for each index:
//!
//! - **alone**: `create_index` (the client's scan, sort and write), then its commit, on
//!   the head, where the merge takes nothing;
//! - **beside writers**: `create_index` from one base, then commits of one writer, each
//!   updating one random row's indexed column, then the build's commit, which the merge
//!   catches up for the rows the writer changed: as many as the default limit allows
//!   for each form (`tables::CATCH_UP_ROWS` with a prefix, `CATCH_UP_ROWS_PLAIN`
//!   without), less a few. The build's commit time beside writers, against its time
//!   alone, is what the catch-up costs the partition's worker.

use std::time::{Duration, Instant};

use magoidb::engine::{self, Engine, LocalConfig, TreeCaps};
use magoidb::model::tables::{
    self, CATCH_UP_ROWS, CATCH_UP_ROWS_PLAIN, Db, Index, Rejection, TableDef,
};

use crate::Result;
use crate::clients::Rng;
use crate::options::Options;
use crate::report::fmt_d;
use crate::tables::{columns, row};

pub(crate) fn build_scenario(options: &Options) -> Result<()> {
    let sizes = options
        .rows
        .clone()
        .unwrap_or_else(|| vec![10_000, 100_000, 1_000_000]);
    println!();
    println!(
        "== index-build: one table, an INTEGER index with a prefix (k) and a TEXT index \
         without (t), each built alone and beside a writer changing up to {} rows (k) or \
         {} rows (t) in the indexed column",
        CATCH_UP_ROWS - 12,
        CATCH_UP_ROWS_PLAIN - 2
    );
    println!(
        "{:>9} {:>5} {:>11} {:>11} {:>9} {:>11} {:>11} {:>9}  outcome",
        "rows", "index", "alone", "its commit", "changed", "beside", "its commit", "a write"
    );
    for n in sizes {
        let dir = options
            .dir
            .join(format!("db-index-build-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let result = run(options, &dir, n);
        let _ = std::fs::remove_dir_all(&dir);
        result?;
    }
    Ok(())
}

fn run(options: &Options, dir: &std::path::Path, n: u64) -> Result<()> {
    let mut config = LocalConfig {
        registry: magoidb::model::registry(),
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
    tx.load_table(
        &TableDef {
            name: "w",
            columns: &columns(),
            indexes: &[],
        },
        (1..=n).map(row),
    )
    .map_err(|e| format!("loading: {e}"))?;
    tx.commit().map_err(|e| format!("loading: {e}"))?;
    let mut rng = Rng::new(n);
    for (name, column, position, changes) in [
        ("k", "k", 1usize, CATCH_UP_ROWS - 12),
        ("t", "t", 2usize, CATCH_UP_ROWS_PLAIN - 2),
    ] {
        let index = Index::new(name, &[column]);
        // Alone: the build, then its commit on the head.
        let table = fetch(&db)?;
        let mut tx = db.begin().map_err(|e| e.to_string())?;
        let started = Instant::now();
        tx.create_index(&table, &index)
            .map_err(|e| format!("building {name}: {e}"))?;
        let build_alone = started.elapsed();
        let started = Instant::now();
        tx.commit().map_err(|e| format!("committing {name}: {e}"))?;
        let commit_alone = started.elapsed();
        drop_index(&db, name)?;
        // Beside a writer.
        let table = fetch(&db)?;
        let mut b = db.begin().map_err(|e| e.to_string())?;
        let started = Instant::now();
        b.create_index(&table, &index)
            .map_err(|e| format!("building {name}: {e}"))?;
        let build_beside = started.elapsed();
        let mut writes = Duration::ZERO;
        let mut changed = std::collections::BTreeSet::new();
        while changed.len() < changes {
            let id = 1 + rng.below(n);
            let value = row(rng.next())[position].clone();
            let started = Instant::now();
            let mut tx = db.begin().map_err(|e| e.to_string())?;
            tx.update(&table, id, &[(column, value)])
                .map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| format!("writer: {e}"))?;
            writes += started.elapsed();
            changed.insert(id);
        }
        let started = Instant::now();
        let result = b.commit();
        let commit_beside = started.elapsed();
        let outcome = match &result {
            Ok(_) => "merged".to_string(),
            Err(err @ engine::Error::Rejected { .. }) => match Rejection::of(err) {
                Some(r) => format!("refused: {r:?}"),
                None => format!("refused: {err}"),
            },
            Err(err) => return Err(format!("the build's commit: {err}")),
        };
        println!(
            "{n:>9} {name:>5} {:>11} {:>11} {:>9} {:>11} {:>11} {:>9}  {outcome}",
            fmt_d(build_alone),
            fmt_d(commit_alone),
            changed.len(),
            fmt_d(build_beside),
            fmt_d(commit_beside),
            fmt_d(writes / changed.len() as u32)
        );
        if result.is_ok() {
            drop_index(&db, name)?;
        }
    }
    Ok(())
}

fn fetch(db: &Db) -> Result<tables::Table> {
    db.view()
        .map_err(|e| e.to_string())?
        .table("w")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no table".to_string())
}

fn drop_index(db: &Db, name: &str) -> Result<()> {
    let table = fetch(db)?;
    let mut tx = db.begin().map_err(|e| e.to_string())?;
    tx.drop_index(&table, name).map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(())
}
