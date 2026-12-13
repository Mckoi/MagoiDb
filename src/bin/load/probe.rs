//! The `sync-probe DIR` scenario (`docs/sync-thread-plan.md`, section 5 and build
//! step 1): whether one thread can append to a file while another syncs it, and
//! through which kind of handle the syncing thread should do it.
//!
//! One thread appends entries the size of an open block's (`--size` bytes, 4096 by
//! default, after a 16-byte entry header), at `--rate` a second (1,000 by default),
//! each to the end of the file, as `OpenBlock::append` does, for `--seconds` (10 by
//! default). Each append is timed. It does that five ways, each on a new file in DIR:
//!
//! - **alone**: no sync at all;
//! - **inline**: on the one thread, the appends that are due, then a sync of them, as
//!   the runner does today; the only place an `fsync` runs with nothing beside it;
//! - **shared**: a second thread syncs the same handle (`Arc<File>`);
//! - **cloned**: it syncs a duplicate (`File::try_clone`);
//! - **reopened**: it syncs a handle of its own, the file opened a second time.
//!
//! The syncing thread begins a sync whenever anything was appended since the last one
//! began, as a sync thread would under load. Two rounds are run, the second in the
//! reverse order, since the second machine's disk drifts within minutes.
//!
//! If the appends of the three last ways wait for the syncs whichever handle is used,
//! the file system makes them wait, and the plan stops at its gate.

use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use magoidb::service::Histogram;

use crate::Result;
use crate::options::Options;
use crate::report::fmt_d;

/// The bytes before the first entry, and before each entry's bytes, as in an open
/// block's file.
const HEADER_LEN: usize = 16;

/// An append slower than this counts as one that waited.
const SLOW: Duration = Duration::from_millis(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    Alone,
    Inline,
    Shared,
    Cloned,
    Reopened,
}

impl Way {
    const ALL: [Way; 5] = [
        Way::Alone,
        Way::Inline,
        Way::Shared,
        Way::Cloned,
        Way::Reopened,
    ];

    fn name(self) -> &'static str {
        match self {
            Way::Alone => "alone",
            Way::Inline => "inline",
            Way::Shared => "shared",
            Way::Cloned => "cloned",
            Way::Reopened => "reopened",
        }
    }
}

/// What one way measured.
struct Probe {
    appends: Histogram,
    /// Appends slower than [`SLOW`].
    slow: u64,
    syncs: Histogram,
    elapsed: Duration,
}

pub(crate) fn sync_probe(options: &Options, dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    let size = options.size.unwrap_or(4096);
    let rate = options.rate.unwrap_or(1000);
    let duration = options.seconds(10.0);
    let entry_len = HEADER_LEN + size;
    println!();
    println!(
        "== sync-probe: appends of {entry_len} bytes (an open block's entry of {size}), \
         {rate} a second, {:.0} s each way, to a new file in {}",
        duration.as_secs_f64(),
        dir.display()
    );
    println!(
        "   (\"slow\": appends that took over {}; \"busy\": the share of the run spent in \
         the calls; \"each\": appends a sync)",
        fmt_d(SLOW)
    );
    println!(
        "{:>11} {:>7} {:>6} {:>8} {:>8} {:>8} {:>6} {:>6} | {:>6} {:>8} {:>8} {:>8} {:>6} {:>6}",
        "way",
        "appends",
        "a sec",
        "p50",
        "p99",
        "max",
        "slow",
        "busy",
        "syncs",
        "p50",
        "p99",
        "max",
        "each",
        "busy"
    );
    for round in 1..=2 {
        let mut ways = Way::ALL.to_vec();
        if round == 2 {
            ways.reverse();
        }
        for way in ways {
            let path = dir.join(format!("sync-probe.{}.dat", way.name()));
            let probe = run_way(way, &path, entry_len, rate, duration);
            let _ = std::fs::remove_file(&path);
            print_row(&format!("{} {round}", way.name()), &probe?);
        }
    }
    Ok(())
}

fn print_row(label: &str, p: &Probe) {
    let seconds = p.elapsed.as_secs_f64().max(1e-9);
    let busy = |h: &Histogram| 100.0 * h.total().as_secs_f64() / seconds;
    let sync_cols = if p.syncs.count() == 0 {
        format!("{:>6}", "none")
    } else {
        format!(
            "{:>6} {:>8} {:>8} {:>8} {:>6.1} {:>5.1}%",
            p.syncs.count(),
            fmt_d(p.syncs.quantile(0.5)),
            fmt_d(p.syncs.quantile(0.99)),
            fmt_d(p.syncs.max()),
            p.appends.count() as f64 / p.syncs.count() as f64,
            busy(&p.syncs)
        )
    };
    println!(
        "{label:>11} {:>7} {:>6.0} {:>8} {:>8} {:>8} {:>6} {:>5.1}% | {sync_cols}",
        p.appends.count(),
        p.appends.count() as f64 / seconds,
        fmt_d(p.appends.quantile(0.5)),
        fmt_d(p.appends.quantile(0.99)),
        fmt_d(p.appends.max()),
        p.slow,
        busy(&p.appends)
    );
}

fn run_way(
    way: Way,
    path: &Path,
    entry_len: usize,
    rate: u64,
    duration: Duration,
) -> Result<Probe> {
    let at = |what: &'static str| {
        let path = path.display().to_string();
        move |e: std::io::Error| format!("{what} {path}: {e}")
    };
    let _ = std::fs::remove_file(path);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(at("creating"))?;
    // As an open block's file is created: a header, synced.
    file.write_all(&[0xB0; HEADER_LEN])
        .map_err(at("writing to"))?;
    file.sync_data().map_err(at("syncing"))?;
    let file = Arc::new(file);
    let syncer = match way {
        Way::Alone | Way::Inline => None,
        // The very handle the appender uses.
        Way::Shared => Some(file.clone()),
        Way::Cloned => Some(Arc::new(file.try_clone().map_err(at("duplicating"))?)),
        Way::Reopened => Some(Arc::new(
            OpenOptions::new()
                .write(true)
                .open(path)
                .map_err(at("opening again"))?,
        )),
    };
    let schedule = Schedule::new(rate, duration);
    let mut appender = Appender::new(entry_len);

    if way == Way::Inline {
        let mut syncs = Histogram::new();
        while let Some(due) = schedule.next(appender.count) {
            let now = Instant::now();
            if due > now {
                std::thread::sleep(due - now);
                continue;
            }
            // Every append that is due, then one sync of them.
            while schedule.next(appender.count).is_some_and(|d| d <= now) {
                appender.append(&file).map_err(at("appending to"))?;
            }
            let t = Instant::now();
            file.sync_data().map_err(at("syncing"))?;
            syncs.record(t.elapsed());
        }
        return Ok(appender.probe(syncs, schedule.start.elapsed()));
    }

    let appended = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let sync_thread = syncer.map(|handle| spawn_syncer(handle, appended.clone(), stop.clone()));
    let mut result = Ok(());
    while let Some(due) = schedule.next(appender.count) {
        let now = Instant::now();
        if due > now {
            std::thread::sleep(due - now);
        }
        if let Err(e) = appender.append(&file) {
            result = Err(e);
            break;
        }
        appended.store(appender.count, Ordering::Release);
    }
    let elapsed = schedule.start.elapsed();
    stop.store(true, Ordering::Release);
    let syncs = match sync_thread {
        Some(t) => t
            .join()
            .map_err(|_| "the syncing thread panicked".to_string())?
            .map_err(at("syncing"))?,
        None => Histogram::new(),
    };
    result.map_err(at("appending to"))?;
    Ok(appender.probe(syncs, elapsed))
}

/// The syncing thread: a sync whenever anything was appended since the last began.
fn spawn_syncer(
    handle: Arc<File>,
    appended: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
) -> JoinHandle<std::io::Result<Histogram>> {
    std::thread::spawn(move || {
        let mut syncs = Histogram::new();
        let mut covered = 0;
        while !stop.load(Ordering::Acquire) {
            let now = appended.load(Ordering::Acquire);
            if now == covered {
                std::thread::sleep(Duration::from_micros(100));
                continue;
            }
            let t = Instant::now();
            handle.sync_data()?;
            syncs.record(t.elapsed());
            covered = now;
        }
        Ok(syncs)
    })
}

/// When each append is due: `rate` a second from the start, for `duration`.
struct Schedule {
    start: Instant,
    interval: Duration,
    end: Instant,
}

impl Schedule {
    fn new(rate: u64, duration: Duration) -> Self {
        let start = Instant::now();
        Schedule {
            start,
            interval: Duration::from_secs(1) / u32::try_from(rate.max(1)).unwrap_or(u32::MAX),
            end: start + duration,
        }
    }

    /// When append `n` (from 0) is due, or `None` once the run has ended. An appender
    /// that is late catches up by appending at once.
    fn next(&self, n: u64) -> Option<Instant> {
        let due = self.start + self.interval * u32::try_from(n).unwrap_or(u32::MAX);
        (due < self.end && Instant::now() < self.end).then_some(due)
    }
}

/// Appends entries to the end of a file, as an open block does: a seek to the end,
/// then one write of the entry header and its bytes.
struct Appender {
    entry: Vec<u8>,
    len: u64,
    count: u64,
    took: Histogram,
    slow: u64,
}

impl Appender {
    fn new(entry_len: usize) -> Self {
        Appender {
            entry: (0..entry_len).map(|i| (i * 7 + 3) as u8).collect(),
            len: HEADER_LEN as u64,
            count: 0,
            took: Histogram::new(),
            slow: 0,
        }
    }

    fn append(&mut self, mut file: &File) -> std::io::Result<()> {
        let n = self.entry.len().min(8);
        self.entry[..n].copy_from_slice(&self.count.to_le_bytes()[..n]);
        let t = Instant::now();
        file.seek(SeekFrom::Start(self.len))?;
        file.write_all(&self.entry)?;
        let took = t.elapsed();
        self.took.record(took);
        if took > SLOW {
            self.slow += 1;
        }
        self.len += self.entry.len() as u64;
        self.count += 1;
        Ok(())
    }

    fn probe(self, syncs: Histogram, elapsed: Duration) -> Probe {
        Probe {
            appends: self.took,
            slow: self.slow,
            syncs,
            elapsed,
        }
    }
}
