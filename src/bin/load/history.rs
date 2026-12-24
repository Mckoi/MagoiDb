//! The `history` scenario (`docs/reclaim-space-plan.md`, steps 6 and 7): what the sweeper's
//! daily pass and its start cost on a history of months, with and without snapshots.
//!
//! The system's clock is set forward by an hour after each hour's commits, so that the days of
//! a long history pass in seconds. The sweeper works at its default intervals. For most days it
//! prints nothing. The columns are, for one day:
//!
//! - `look`: the median time of the sweeper's look after each hour.
//! - `pass`: the longest one, which is that of the day's pass over old versions. It has the
//!   check of the newest version in it, and no rewriting of block files.
//! - `read`: the bytes that this process read from files during the longest one.
//! - `open`: the most files that were open at once in the day.
//! - `kept`: the snapshots.
//! - `reclaim/`: the size of the sweeper's own files, and how many there are.
//!
//! Then versions get a window, and snapshots if there is a rule for them. The first clean-up is
//! timed, and more days follow. At the end the oldest, the middle and the newest snapshot are
//! read whole. Then the system is stopped and started twice, the second time with none of its
//! files in the system's cache. The first look after a start opens the sweeper's files and
//! compares the snapshots with the lookup service's list. The look an hour later adds up what is
//! in use as well.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use magoidb::engine::{
    Engine, Keep, LocalConfig, LocalConnector, Retention, RetentionChange, Space,
};
use magoidb::model;
use magoidb::wire::Time;

use crate::Result;
use crate::clearing::{block_files, load, sizes_in};
use crate::clients::Op;
use crate::options::Options;
use crate::writers::writer;

const HOUR: Duration = Duration::from_secs(3600);

struct History {
    engine: Engine<LocalConnector>,
    dir: std::path::PathBuf,
    write: Op,
    commits: usize,
    /// How far the system's clock is ahead of the computer's.
    ahead: Duration,
    open: Arc<AtomicUsize>,
}

/// What one look of the sweeper took.
#[derive(Debug, Clone, Copy, Default)]
struct Look {
    time: Duration,
    read: u64,
}

pub(crate) fn history(options: &Options) -> Result<()> {
    let rows = options.rows.as_ref().and_then(|r| r.first().copied());
    let rows = rows.unwrap_or(100_000);
    let commits = options.ops.unwrap_or(100);
    println!();
    println!(
        "== history: {} days of {commits} commits an hour on one table of {rows} rows, then \
         versions are kept for {} days",
        options.days, options.keep_days
    );
    if let Some(snapshots) = options.snapshots {
        println!("   and {snapshots}; {} more days", options.more_days);
    }
    let dir = (options.dir).join(format!("db-history-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let result = run(options, &dir, rows, commits);
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn run(options: &Options, dir: &Path, rows: u64, commits: usize) -> Result<()> {
    let mut config = LocalConfig {
        registry: model::registry(),
        ..options.local_config()
    };
    config.settings.tree_memory_budget = 256 << 20;
    config.reclaim.enabled = true;
    // The clock jumps, so a look has to come soon after by the time that really passes.
    config.reclaim.look_every = Duration::from_millis(50);
    config.reclaim.rewrite_rate = options.rewrite_rate;
    let engine = Engine::local(dir, config.clone()).map_err(|e| format!("starting: {e}"))?;
    let (db, table) = load(&engine, rows)?;
    let total = 24 * (options.days + options.more_days + 1) * commits as u64;
    db.reserve_ids(&table, total).map_err(|e| e.to_string())?;
    let next = Arc::new(AtomicU64::new(rows + 1));
    let mut h = History {
        write: writer(
            &db,
            &table,
            rows,
            0,
            &next,
            &Arc::default(),
            &Arc::default(),
        ),
        engine,
        dir: dir.to_path_buf(),
        commits,
        ahead: Duration::ZERO,
        open: Arc::default(),
    };
    // The system stops only once every handle is gone.
    drop(db);
    let stop = Arc::new(AtomicBool::new(false));
    let counting = {
        let (stop, open) = (Arc::clone(&stop), Arc::clone(&h.open));
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                open.fetch_max(open_files(), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(2));
            }
        })
    };
    let result = h.days(options).and_then(|()| {
        let h = h.start_again(config.clone(), false)?;
        h.start_again(config, true).map(|_| ())
    });
    stop.store(true, Ordering::Relaxed);
    let _ = counting.join();
    result
}

impl History {
    fn days(&mut self, options: &Options) -> Result<()> {
        let started = Instant::now();
        println!(
            "{:>6} {:>10} {:>6} {:>9} {:>9} {:>9} {:>6} {:>20}",
            "day", "versions", "kept", "look", "pass", "read", "open", "reclaim/"
        );
        for day in 1..=options.days {
            let name = is_told(day, options.days).then(|| day.to_string());
            self.day(name)?;
        }
        println!("built in {:.0} s", started.elapsed().as_secs_f64());
        self.say_space()?;

        let partition = self.engine.partition("bench").map_err(|e| e.to_string())?;
        let retention = Retention {
            versions: Keep::For(24 * HOUR * u32::try_from(options.keep_days).unwrap_or(u32::MAX)),
            at_least: 100,
            snapshots: options.snapshots,
        };
        let old = self.group()?.old;
        self.open.store(0, Ordering::Relaxed);
        let (started, read) = (Instant::now(), bytes_read());
        partition
            .set_retention(retention)
            .map_err(|e| format!("the retention: {e}"))?;
        let since = |what: &str| {
            println!(
                "    {what} after {:.2} s, {:.1} MiB read",
                started.elapsed().as_secs_f64(),
                mib(bytes_read() - read)
            );
        };
        println!("the first clean-up, once the window is set:");
        self.wait(|space| space.partitions[0].kept_from > 0)?;
        since("the cut has moved and the old links are dropped");
        self.wait(|space| space.groups[0].old < old)?;
        since("the sums are right again");
        let last = self.settled()?;
        println!(
            "    the space is back after {:.2} s, {:.1} MiB read; {} files open at the most",
            (last - started).as_secs_f64(),
            mib(bytes_read() - read),
            self.open.load(Ordering::Relaxed)
        );
        self.say_space()?;
        for day in 1..=options.more_days {
            let name = is_told(day, options.more_days).then(|| format!("+{day}"));
            self.day(name)?;
        }
        self.settled()?;
        self.say_space()?;

        let kept = partition.kept().map_err(|e| e.to_string())?.snapshots;
        for snapshot in [0, kept.len() / 2, kept.len().saturating_sub(1)] {
            let Some(snapshot) = kept.get(snapshot) else {
                break;
            };
            let failed = |e| format!("reading {snapshot:?}: {e}");
            let started = Instant::now();
            let view = partition.view_at(snapshot.index).map_err(failed)?;
            let mut records = 0u64;
            for key in view.keys(..) {
                view.get(key.map_err(failed)?).map_err(failed)?;
                records += 1;
            }
            println!(
                "snapshot {}: {records} records read in {:.1} s",
                snapshot.index,
                started.elapsed().as_secs_f64()
            );
        }
        Ok(())
    }

    /// Stops the system, starts it again, and waits for the sweeper's first look and the one
    /// an hour later. If `cold` is set, the files have to be read from the disk.
    fn start_again(self, config: LocalConfig, cold: bool) -> Result<Self> {
        let Self {
            engine,
            dir,
            write,
            ahead,
            ..
        } = self;
        drop((write, engine));
        if cold {
            forget_cached(&dir)?;
        }
        let (started, read) = (Instant::now(), bytes_read());
        let engine = Engine::local(&dir, config).map_err(|e| format!("starting again: {e}"))?;
        engine.advance_clock(ahead);
        let opened = started.elapsed();
        let mut h = Self {
            engine,
            dir,
            write: Box::new(|| Ok(false)),
            commits: 0,
            ahead,
            open: Arc::default(),
        };
        h.looked_since(SystemTime::now())?;
        let (first, first_read) = (started.elapsed(), bytes_read() - read);
        let next = h.hour()?;
        println!(
            "started again{} in {:.0} ms; the first look was over after {:.0} ms, {:.1} MiB read; \
             the look an hour later took {:.0} ms, {:.1} MiB read",
            if cold { ", nothing cached," } else { "" },
            opened.as_secs_f64() * 1e3,
            first.as_secs_f64() * 1e3,
            mib(first_read),
            next.time.as_secs_f64() * 1e3,
            mib(next.read)
        );
        Ok(h)
    }

    /// Waits until no more space has come back for 3 s. Returns when the last came back.
    fn settled(&self) -> Result<Instant> {
        let mut last = (self.group()?.given_back, Instant::now());
        while last.1.elapsed() < Duration::from_secs(3) {
            let now = self.group()?.given_back;
            if now != last.0 {
                last = (now, Instant::now());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(last.1)
    }

    /// A day of commits. Its line is printed under `name`, if it has one.
    fn day(&mut self, name: Option<String>) -> Result<()> {
        self.open.store(0, Ordering::Relaxed);
        let mut looks = Vec::new();
        for _ in 0..24 {
            for _ in 0..self.commits {
                (self.write)()?;
            }
            looks.push(self.hour()?);
        }
        let Some(name) = name else {
            return Ok(());
        };
        looks.sort_by_key(|look| look.time);
        let (median, longest) = (looks[12], looks[23]);
        let ms = |d: Duration| format!("{:.0} ms", d.as_secs_f64() * 1e3);
        let (files, bytes) = sizes_in(&self.dir.join("reclaim"))?;
        let space = self.space()?;
        println!(
            "{name:>6} {:>10} {:>6} {:>9} {:>9} {:>9} {:>6} {:>20}",
            space.partitions[0].versions,
            space.partitions[0].snapshots.count,
            ms(median.time),
            ms(longest.time),
            format!("{:.1} MiB", mib(longest.read)),
            self.open.load(Ordering::Relaxed),
            format!("{:.1} MiB in {files}", mib(bytes)),
        );
        Ok(())
    }

    /// Waits until the sweeper is between two looks. It takes up a question about a retention
    /// only then, while it answers [`Engine::space`] during a look too. While a question
    /// waits, it has no more block files rewritten in that look.
    fn between_looks(&self) -> Result<()> {
        let asked = (self.engine).try_retention(None, RetentionChange::default());
        asked.map(|_| ()).map_err(|e| format!("asking: {e}"))
    }

    /// Sets the clock forward by an hour, and waits until the sweeper has looked at everything
    /// and is waiting again. No look is under way when the clock moves, so the one that is due
    /// by the new time is measured whole.
    fn hour(&mut self) -> Result<Look> {
        self.between_looks()?;
        self.engine.advance_clock(HOUR);
        self.ahead += HOUR;
        let (started, read) = (Instant::now(), bytes_read());
        self.looked_since(SystemTime::now())?;
        Ok(Look {
            time: started.elapsed(),
            read: bytes_read() - read,
        })
    }

    /// Waits for the end of the first look that is made after `time` by the computer's clock,
    /// or up to a minute before it by the system's.
    fn looked_since(&self, time: SystemTime) -> Result<()> {
        let now = time.duration_since(UNIX_EPOCH).unwrap_or_default() + self.ahead;
        let now = Time(u64::try_from(now.as_millis()).unwrap_or(u64::MAX));
        self.wait(|space| {
            let looked_at = space.groups.first().and_then(|g| g.looked_at);
            // The two clocks are read at slightly different times.
            looked_at.is_some_and(|at| at.after(Duration::from_secs(60)) >= now)
                && space.partitions.iter().all(|p| p.marked == p.head)
        })?;
        // The report is new before the newest version has been checked.
        self.between_looks()
    }

    /// Waits for a report that is `done`.
    fn wait(&self, done: impl Fn(&Space) -> bool) -> Result<()> {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(600) {
            let space = self.space()?;
            if let Some(why) = space.groups.first().and_then(|g| g.stopped.clone()) {
                return Err(format!("stopped: {why}"));
            }
            if done(&space) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Err(format!("not done in 10 minutes:\n{}", self.space()?))
    }

    fn space(&self) -> Result<Space> {
        self.engine.space().map_err(|e| format!("space: {e}"))
    }

    fn group(&self) -> Result<magoidb::engine::GroupSpace> {
        let first = self.space()?.groups.into_iter().next();
        first.ok_or("no group".to_string())
    }

    fn say_space(&self) -> Result<()> {
        println!("{}", self.space()?);
        let (files, bytes) = block_files(&self.dir)?;
        println!("{:.1} MiB in {files} block files", mib(bytes));
        Ok(())
    }
}

/// Has the system drop what it caches of the files in `dir`, which are written out first. Only
/// Linux has the programs for it, so elsewhere this does nothing.
fn forget_cached(dir: &Path) -> Result<()> {
    if !cfg!(target_os = "linux") {
        return Ok(());
    }
    let script = "sync && find \"$1\" -type f -exec dd if={} iflag=nocache count=0 status=none \\;";
    let ran = Command::new("sh")
        .args(["-c", script, "sh"])
        .arg(dir)
        .status()
        .map_err(|e| format!("emptying the cache: {e}"))?;
    match ran.success() {
        true => Ok(()),
        false => Err("emptying the cache failed".to_string()),
    }
}

/// Whether a line is printed for `day` of `days`.
fn is_told(day: u64, days: u64) -> bool {
    day == 1 || day == days || day.is_multiple_of(if days > 100 { 30 } else { 10 })
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / f64::from(1 << 20)
}

/// The bytes this process has read from files so far, those from the system's cache included.
/// Only Linux tells, so elsewhere it is 0.
fn bytes_read() -> u64 {
    let io = std::fs::read_to_string("/proc/self/io").unwrap_or_default();
    let line = io.lines().find_map(|l| l.strip_prefix("rchar: "));
    line.and_then(|n| n.parse().ok()).unwrap_or(0)
}

/// The files this process has open. Only Linux tells, so elsewhere it is 0.
fn open_files() -> usize {
    std::fs::read_dir("/proc/self/fd").map_or(0, Iterator::count)
}
