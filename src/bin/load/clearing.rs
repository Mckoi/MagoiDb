//! The `clearing` scenario (`docs/reclaim-space-plan.md`, step 5): what it costs commits and
//! reads that the space of unused blocks is given back meanwhile, and how much comes back.
//!
//! Several writers change one table as in `tables-writers`, and two readers read single rows.
//! Merged commits leave many blocks that no version uses. Each setting of `--clear` runs on a
//! system of its own:
//!
//! - `off`: there is no sweeper.
//! - `report`: the sweeper adds up what is unused, and gives nothing back.
//! - A number: blocks are written again once that many percent of them are unused.
//!
//! In a real system a block may be cleared after a day. Here it is `--unfinished` seconds.
//! Every block is then cleared at the rate at which it was written, as in a system that has
//! run for more than a day. The run before the measurement is long enough to get there.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use magoidb::engine::{self, Engine, LocalConfig, LocalConnector, TreeCaps};
use magoidb::model;
use magoidb::model::tables::{self, Db, Index, Table, TableDef};
use magoidb::reclaim::GroupSpace;

use crate::Result;
use crate::clients::{Op, Rng, timed};
use crate::options::{Clear, Options};
use crate::report::Summary;
use crate::tables::{columns, row};
use crate::writers::writer;

const READERS: usize = 2;

pub(crate) fn clearing(options: &Options) -> Result<()> {
    let rows = options.rows.as_ref().and_then(|r| r.first().copied());
    let rows = rows.unwrap_or(100_000);
    let writers = options.clients.as_ref().and_then(|c| c.first().copied());
    let writers = writers.unwrap_or(8);
    let duration = options.seconds(30.0);
    println!();
    println!(
        "== clearing: {writers} writers and {READERS} readers on one table of {rows} rows, \
         {:.0} s each; blocks may be cleared after {:?}, at {} bytes a second",
        duration.as_secs_f64(),
        options.unfinished,
        options.rewrite_rate
    );
    println!("{}", Summary::header("clear"));
    for &clear in &options.clear {
        let dir = (options.dir).join(format!("db-clearing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let result = run(options, &dir, clear, rows, writers, duration);
        let _ = std::fs::remove_dir_all(&dir);
        result?;
    }
    Ok(())
}

fn run(
    options: &Options,
    dir: &Path,
    clear: Clear,
    rows: u64,
    writers: usize,
    duration: Duration,
) -> Result<()> {
    let mut config = LocalConfig {
        registry: model::registry(),
        ..options.local_config()
    };
    config.settings.tree_memory_budget = 256 << 20;
    let quarter = options.unfinished / 4;
    config.lookup.max_open_age = quarter;
    config.reclaim.enabled = clear != Clear::Off;
    config.reclaim.unfinished_for = options.unfinished;
    config.reclaim.sweep_every = quarter;
    config.reclaim.look_every = quarter;
    config.reclaim.rewrite_rate = options.rewrite_rate;
    config.reclaim.clear = matches!(clear, Clear::At(_));
    if let Clear::At(percent) = clear {
        config.reclaim.rewrite_at = percent;
    }
    let engine = Engine::local(dir, config).map_err(|e| format!("starting: {e}"))?;
    let (db, table) = load(&engine, rows)?;
    let next = Arc::new(AtomicU64::new(rows + 1));
    let ops = || -> Result<Vec<Op>> {
        db.reserve_ids(&table, 50_000 * writers as u64)
            .map_err(|e| e.to_string())?;
        let (merged, refused) = (Arc::default(), Arc::default());
        let writing = (0..writers).map(|c| writer(&db, &table, rows, c, &next, &merged, &refused));
        let reading = (0..READERS).map(|c| reader(&db, &table, rows, c));
        Ok(writing.chain(reading).collect())
    };
    // Until blocks are cleared as fast as they are written.
    timed(ops()?, options.unfinished * 2, || {})?;
    let space = |fresh: bool| -> Result<Option<GroupSpace>> {
        if clear == Clear::Off {
            return Ok(None);
        }
        let space = if fresh {
            engine.space_now()
        } else {
            engine.space()
        };
        Ok(space.map_err(|e| format!("space: {e}"))?.groups.pop())
    };
    let before = space(false)?;
    let written = written_by_this_process();
    let (samples, elapsed) = timed(ops()?, duration, || {})?;
    let written = written_by_this_process() - written;
    let commits = Summary::of(samples[..writers].iter().flatten(), elapsed, 0);
    let reads = Summary::of(samples[writers..].iter().flatten(), elapsed, 0);
    println!("{}", commits.row(&format!("{clear} commits")));
    println!("{}", reads.row(&format!("{clear} reads")));
    let mib = |bytes: u64| bytes as f64 / f64::from(1 << 20);
    println!(
        "    {:.1} MiB/s written to the disk",
        mib(written) / elapsed.as_secs_f64()
    );
    if let (Some(before), Some(after)) = (before, space(false)?) {
        println!(
            "    given back in that time: {:.1} MiB of each copy; not used and not cleared: \
             {:.1} MiB",
            mib(after.given_back - before.given_back),
            mib(after.dead)
        );
    }
    // The clients are done. What they left is cleared within the time a block is protected.
    let started = Instant::now();
    while started.elapsed() < options.unfinished * 2 + Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(500));
    }
    if let Some(end) = space(true)? {
        println!(
            "    at the end, of each copy: newest version {:.1} MiB, older versions {:.1}, not \
             used {:.1}, given back {:.1}{}",
            mib(end.live),
            mib(end.old),
            mib(end.dead + end.unfinished),
            mib(end.given_back),
            match end.held_by.or(end.stopped) {
                Some(why) => format!("; {why}"),
                None => String::new(),
            }
        );
    }
    let (files, bytes) = block_files(dir)?;
    println!(
        "    on the disk: {:.1} MiB in {files} block files",
        mib(bytes)
    );
    Ok(())
}

pub(crate) fn load(
    engine: &Engine<LocalConnector>,
    rows: u64,
) -> Result<(Db<LocalConnector>, Table)> {
    let failed = |e: engine::Error| format!("loading: {e}");
    engine
        .create_partition("bench", tables::KIND, TreeCaps::DEFAULT)
        .map_err(|e| format!("creating the partition: {e}"))?;
    let partition = engine.partition("bench").map_err(|e| e.to_string())?;
    let db = Db::new(&partition).map_err(failed)?;
    let mut tx = db.begin().map_err(failed)?;
    let def = TableDef {
        name: "w",
        columns: &columns(),
        indexes: &[Index::new("k", &["k"]).unique(), Index::new("t", &["t"])],
    };
    let table = tx.load_table(&def, (1..=rows).map(row)).map_err(failed)?;
    tx.commit().map_err(failed)?;
    Ok((db, table))
}

/// Reads random rows of the first `rows`, each on the newest version.
fn reader(db: &Db<LocalConnector>, table: &Table, rows: u64, c: usize) -> Op {
    let (db, table) = (db.clone(), table.clone());
    let mut rng = Rng::new(rows ^ ((c as u64 + 100) << 32));
    Box::new(move || {
        let view = db.view().map_err(|e| e.to_string())?;
        let id = 1 + rng.below(rows);
        match view.get(&table, id).map_err(|e| e.to_string())? {
            Some(_) => Ok(true),
            None => Err(format!("row {id} is gone")),
        }
    })
}

/// The bytes this process has had written to disks so far. Only Linux tells, so elsewhere it
/// is 0.
fn written_by_this_process() -> u64 {
    let io = std::fs::read_to_string("/proc/self/io").unwrap_or_default();
    let line = io.lines().find_map(|l| l.strip_prefix("write_bytes: "));
    line.and_then(|n| n.parse().ok()).unwrap_or(0)
}

/// The number of files in the block servers' directories, and their bytes.
pub(crate) fn block_files(dir: &Path) -> Result<(usize, u64)> {
    let failed = |e: std::io::Error| format!("{}: {e}", dir.display());
    let mut sum = (0, 0);
    for entry in std::fs::read_dir(dir).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        if entry.file_name().to_string_lossy().starts_with("block-") {
            let (files, bytes) = sizes_in(&entry.path())?;
            sum = (sum.0 + files, sum.1 + bytes);
        }
    }
    Ok(sum)
}

/// The number of files in `dir` and in the directories below it, and their bytes.
pub(crate) fn sizes_in(dir: &Path) -> Result<(usize, u64)> {
    let failed = |e: std::io::Error| format!("{}: {e}", dir.display());
    let (mut files, mut bytes) = (0, 0);
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(next) = dirs.pop() {
        for entry in std::fs::read_dir(&next).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            // A file may be replaced or deleted while they are listed.
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                dirs.push(entry.path());
            } else {
                files += 1;
                bytes += metadata.len();
            }
        }
    }
    Ok((files, bytes))
}
