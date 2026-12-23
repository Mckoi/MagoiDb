//! The scenarios, one function each.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use magoidb::block_store::{BlockKey, BlockStore};
use magoidb::btree::{BTree, BTreeConfig, RecordKey};
use magoidb::model::{Change, named};
use magoidb::partition::{CommitError, PartitionError, TreeCaps, tree_config};
use magoidb::wire::NO_GROUP;

use crate::Result;
use crate::clients::{Op, Rng, Sample, reader, reader_once, timed, unlimited, writer};
use crate::cluster::{Cluster, describe_blocks};
use crate::options::Options;
use crate::report::{Summary, fmt_d, print_services};

// ---------------------------------------------------------------------------------
// Scenario 1: writes

pub(crate) fn writes(options: &Options) -> Result<()> {
    let size = options.size.unwrap_or(4096);
    let batch = options.batch;
    let duration = options.seconds(5.0);
    println!();
    println!(
        "== writes: allocations of {size} bytes, {batch} to each write, {:.0} s for each \
         client count",
        duration.as_secs_f64()
    );
    println!("{}", Summary::header("clients"));
    let mut details = Vec::new();
    for &n in options.clients.as_deref().unwrap_or(&[1, 4, 16]) {
        let cluster = Cluster::temporary(options, 0)?;
        let keys = Arc::new(Mutex::new(Vec::new()));
        let ops = (0..n)
            .map(|_| writer(&cluster, size, batch, keys.clone(), unlimited()))
            .collect();
        let (samples, elapsed) = timed(ops, duration, || cluster.reset_counters())?;
        let counters = cluster.take_counters();
        let summary = Summary::of(samples.iter().flatten(), elapsed, size * batch);
        println!("{}", summary.row(&n.to_string()));
        let keys = keys.lock().unwrap();
        details.push((n, counters, elapsed, describe_blocks(&cluster, &keys)?));
    }
    for (n, counters, elapsed, blocks) in details {
        println!("-- {n} clients: {blocks}");
        print_services(&counters, elapsed, 4, false);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------
// Scenario 2: reads

pub(crate) fn reads(options: &Options) -> Result<()> {
    let size = options.size.unwrap_or(4096);
    let duration = options.seconds(5.0);
    let budget = options.mib.unwrap_or(64) << 20;
    println!();
    println!(
        "== reads: allocations of {size} bytes, in the page cache (just written), {:.0} s each",
        duration.as_secs_f64()
    );
    let cluster = Cluster::temporary(options, 0)?;
    let (keys, written) = write_data_set(
        &cluster,
        size,
        duration.max(Duration::from_secs(10)),
        budget,
    );
    written?;
    println!(
        "data set: {} allocations, {:.1} MiB, {}",
        keys.len(),
        (keys.len() * size) as f64 / f64::from(1 << 20),
        describe_blocks(&cluster, &keys)?
    );
    let keys = Arc::new(keys);

    println!("{}", Summary::header("readers"));
    let mut details = Vec::new();
    for &n in options.clients.as_deref().unwrap_or(&[1, 4, 16]) {
        let ops = (0..n)
            .map(|i| reader(&cluster, keys.clone(), size, i as u64))
            .collect();
        let (samples, elapsed) = timed(ops, duration, || cluster.reset_counters())?;
        let summary = Summary::of(samples.iter().flatten(), elapsed, size);
        println!("{}", summary.row(&n.to_string()));
        details.push((format!("{n} readers"), cluster.take_counters(), elapsed));
    }

    // Reads while writers write.
    let readers = 4;
    let writers = 4;
    let written = Arc::new(Mutex::new(Vec::new()));
    let mut ops: Vec<Op> = (0..readers)
        .map(|i| reader(&cluster, keys.clone(), size, 100 + i as u64))
        .collect();
    ops.extend((0..writers).map(|_| writer(&cluster, size, 1, written.clone(), unlimited())));
    let (samples, elapsed) = timed(ops, duration, || cluster.reset_counters())?;
    println!("during writes, {readers} readers and {writers} writers:");
    let reads = Summary::of(samples[..readers].iter().flatten(), elapsed, size);
    let writes = Summary::of(samples[readers..].iter().flatten(), elapsed, size);
    println!("{}", reads.row("reads"));
    println!("{}", writes.row("writes"));
    details.push((
        "reads during writes".to_string(),
        cluster.take_counters(),
        elapsed,
    ));

    for (what, counters, elapsed) in details {
        println!("-- {what}:");
        print_services(&counters, elapsed, 3, false);
    }
    Ok(())
}

/// Writes up to `budget` bytes with 16 writers for at most `duration`. Returns the
/// keys written, and an error if the run was cut short. A failed write is reported and
/// the writer carries on.
fn write_data_set(
    cluster: &Cluster,
    size: usize,
    duration: Duration,
    budget: u64,
) -> (Vec<BlockKey>, Result<()>) {
    let keys = Arc::new(Mutex::new(Vec::new()));
    let budget = Arc::new(AtomicU64::new(budget));
    let failures: Failures = Arc::new(Mutex::new(Vec::new()));
    let ops = (0..16)
        .map(|_| {
            let op = writer(cluster, size, 1, keys.clone(), budget.clone());
            tolerant(op, failures.clone())
        })
        .collect();
    let started = Instant::now();
    let done = Arc::new(AtomicBool::new(false));
    let progress = {
        let (keys, failures, done) = (keys.clone(), failures.clone(), done.clone());
        std::thread::spawn(move || progress(started, size, &keys, &failures, &done))
    };
    let result = timed(ops, duration, || {});
    done.store(true, Ordering::Relaxed);
    let _ = progress.join();
    let keys = std::mem::take(&mut *keys.lock().unwrap());
    println!(
        "wrote {} allocations in {:.1} s",
        keys.len(),
        started.elapsed().as_secs_f64()
    );
    let failures = failures.lock().unwrap();
    if !failures.is_empty() {
        println!("{} writes failed and were not kept:", failures.len());
        let at = |(when, why): &(Instant, String)| {
            format!("  at {:.1} s: {why}", (*when - started).as_secs_f64())
        };
        for failure in failures.iter().take(5) {
            println!("{}", at(failure));
        }
        if failures.len() > 10 {
            println!("  ...");
        }
        for failure in failures
            .iter()
            .skip(5.max(failures.len().saturating_sub(5)))
        {
            println!("{}", at(failure));
        }
    }
    (keys, result.map(|_| ()))
}

/// Failed operations: when each failed, and why.
type Failures = Arc<Mutex<Vec<(Instant, String)>>>;

/// `op`, except that a failure is recorded and the op carries on after a second's
/// pause, until 100 operations have failed.
fn tolerant(mut op: Op, failures: Failures) -> Op {
    Box::new(move || match op() {
        Ok(more) => Ok(more),
        Err(why) => {
            let failed = {
                let mut failures = failures.lock().unwrap();
                failures.push((Instant::now(), why.clone()));
                failures.len()
            };
            if failed >= 100 {
                return Err(format!("{failed} operations failed, the last with: {why}"));
            }
            std::thread::sleep(Duration::from_secs(1));
            Ok(true)
        }
    })
}

/// Prints every 30 seconds how much has been written, until `done`.
fn progress(
    started: Instant,
    size: usize,
    keys: &Mutex<Vec<BlockKey>>,
    failures: &Mutex<Vec<(Instant, String)>>,
    done: &AtomicBool,
) {
    let mut last = (0usize, started);
    loop {
        for _ in 0..30 {
            if done.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        let n = keys.lock().unwrap().len();
        let now = Instant::now();
        let mib = |n: usize| (n * size) as f64 / f64::from(1 << 20);
        println!(
            "  {:>5.0} s: {:>9.1} MiB written, {:>6.1} MiB/s over the last {:.0} s, {} failed",
            (now - started).as_secs_f64(),
            mib(n),
            mib(n - last.0) / (now - last.1).as_secs_f64(),
            (now - last.1).as_secs_f64(),
            failures.lock().unwrap().len()
        );
        last = (n, now);
    }
}

// ---------------------------------------------------------------------------------
// Scenario 3: writes while blocks are sealed

pub(crate) fn seals(options: &Options) -> Result<()> {
    let size = options.size.unwrap_or(64 << 10);
    let batch = options.batch;
    let n = options.clients.as_ref().map_or(4, |c| c[0]);
    let duration = options.seconds(20.0);
    println!();
    println!(
        "== seals: {n} clients writing allocations of {size} bytes, {batch} to each \
         write, for {:.0} s, filling 32 MiB blocks",
        duration.as_secs_f64()
    );
    let cluster = Cluster::temporary(options, 0)?;
    let keys = Arc::new(Mutex::new(Vec::new()));
    let ops = (0..n)
        .map(|_| writer(&cluster, size, batch, keys.clone(), unlimited()))
        .collect();
    let (samples, elapsed) = timed(ops, duration, || cluster.reset_counters())?;
    // Let the last seals finish before counting them.
    std::thread::sleep(Duration::from_secs(2));
    let counters = cluster.take_counters();
    let mut all: Vec<Sample> = samples.into_iter().flatten().collect();
    println!("{}", Summary::header(""));
    println!(
        "{}",
        Summary::of(all.iter(), elapsed, size * batch).row("all")
    );
    println!("{}", describe_blocks(&cluster, &keys.lock().unwrap())?);

    // Each second: how many writes, their median and the slowest.
    println!("second  writes      p50      max");
    all.sort_by_key(|s| s.at);
    for second in 0..elapsed.as_secs() + 1 {
        let window: Vec<Sample> = all
            .iter()
            .filter(|s| s.at.as_secs() == second)
            .copied()
            .collect();
        if window.is_empty() {
            continue;
        }
        let summary = Summary::of(window.iter(), Duration::from_secs(1), size * batch);
        println!(
            "{second:>6} {:>7} {:>8} {:>8}",
            summary.count,
            fmt_d(summary.p50),
            fmt_d(summary.max)
        );
    }
    all.sort_by_key(|s| std::cmp::Reverse(s.took));
    let slowest: Vec<String> = all
        .iter()
        .take(8)
        .map(|s| format!("{} at {:.2} s", fmt_d(s.took), s.at.as_secs_f64()))
        .collect();
    println!("slowest writes: {}", slowest.join(", "));
    println!("-- services, kinds by their slowest message:");
    print_services(&counters, elapsed, 8, true);
    Ok(())
}

// ---------------------------------------------------------------------------------
// Scenario 4: commits

pub(crate) fn commits(options: &Options) -> Result<()> {
    let duration = options.seconds(5.0);
    println!();
    println!(
        "== commits: records type, one 100-byte record each, {} partition server{}, \
         {:.0} s each",
        options.servers,
        if options.servers == 1 { "" } else { "s" },
        duration.as_secs_f64()
    );
    println!("{}  rejected", Summary::header("clients/partitions"));
    let mut details = Vec::new();
    // With `--clients`, each count on one partition, and on a partition each.
    let runs: Vec<(usize, usize)> = match &options.clients {
        None => vec![(1, 1), (4, 1), (4, 4)],
        Some(counts) => counts
            .iter()
            .flat_map(|&n| {
                if n == 1 {
                    vec![(1, 1)]
                } else {
                    vec![(n, 1), (n, n)]
                }
            })
            .collect(),
    };
    for (clients, partitions) in runs {
        let cluster = Cluster::temporary(options, options.servers as u64)?;
        let mut admin = cluster.partitions();
        let caps = TreeCaps::DEFAULT;
        let deadline = Instant::now() + Duration::from_secs(60);
        for p in 0..partitions {
            let name = format!("p{p}");
            loop {
                match admin.create(&name, named::KIND, caps) {
                    Ok(()) => break,
                    Err(PartitionError::NoServers | PartitionError::Unavailable)
                        if Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(err) => return Err(format!("creating {name}: {err}")),
                }
            }
        }
        let rejected = Arc::new(AtomicU64::new(0));
        let ops = (0..clients)
            .map(|c| {
                committer(
                    &cluster,
                    format!("p{}", c % partitions),
                    c,
                    rejected.clone(),
                )
            })
            .collect();
        let (samples, elapsed) = timed(ops, duration, || {
            cluster.reset_counters();
            rejected.store(0, Ordering::Relaxed);
        })?;
        let label = format!("{clients}/{partitions}");
        let summary = Summary::of(samples.iter().flatten(), elapsed, 0);
        println!(
            "{}  {:>8}",
            summary.row(&label),
            rejected.load(Ordering::Relaxed)
        );
        let tree = tree_height(&cluster, "p0")?;
        let counters = cluster.take_counters();
        let lag = cluster.sweeper_lag(partitions)?;
        details.push((label, counters, elapsed, tree, lag));
    }
    for (label, counters, elapsed, tree, lag) in details {
        println!("-- {label}:");
        if let Some(lag) = lag {
            println!("  the sweeper: {lag}");
        }
        println!("  the tree of p0 at the end: {tree}");
        print_services(&counters, elapsed, 4, false);
    }
    Ok(())
}

/// How tall partition `name`'s tree is at its head: how many levels of branches its
/// root has under it, the root's included. A branch block starts with its level and a
/// zero byte, then its count of 40-byte entries.
fn tree_height(cluster: &Cluster, name: &str) -> Result<String> {
    let mut partitions = cluster.partitions();
    let head = partitions.head(name).map_err(|e| format!("head: {e}"))?;
    let Some(root) = head.root else {
        return Ok("empty".to_string());
    };
    let store = cluster.store();
    let bytes = store.read(root).map_err(|e| format!("root: {e}"))?;
    let count = bytes
        .get(2..4)
        .map_or(0, |c| usize::from(u16::from_le_bytes([c[0], c[1]])));
    if count == 0 || bytes[1] != 0 || bytes.len() != 4 + 40 * count {
        return Ok("a leaf".to_string());
    }
    let levels = u32::from(bytes[0]) + 1;
    Ok(format!("{levels} levels of branches above the leaves"))
}

/// A client that commits one new record each call, as the `on_local_threads` test does:
/// edit the head's tree, write the write set, flush, commit, and on a rejection start
/// again from the newer head.
fn committer(cluster: &Cluster, name: String, client: usize, rejected: Arc<AtomicU64>) -> Op {
    let mut partitions = cluster.partitions();
    let mut store = Some(cluster.store());
    let mut tree = None;
    let mut head = None;
    let mut group = NO_GROUP;
    let mut k = 0u128;
    let bytes = [b'x'; 100];
    Box::new(move || {
        if tree.is_none() {
            let info = partitions.open(&name).map_err(|e| format!("open: {e}"))?;
            let h = partitions.head(&name).map_err(|e| format!("head: {e}"))?;
            let t = BTree::open(store.take().unwrap(), h.root, tree_config(info.caps))
                .map_err(|e| format!("tree: {e}"))?;
            tree = Some(t);
            head = Some(h);
            group = info.group;
        }
        let tree = tree.as_mut().unwrap();
        tree.store().begin_work(group);
        let key = RecordKey::from_u128(((client as u128) << 64) | k);
        k += 1;
        loop {
            let base = head.unwrap();
            tree.reopen(base.root);
            tree.write(key, 0, &bytes)
                .map_err(|e| format!("edit: {e}"))?;
            named::write_metadata(tree, base.index, &[(key, Change::Replaced)])
                .map_err(|e| format!("edit: {e}"))?;
            let root = tree.flush().map_err(|e| format!("flush: {e}"))?.root();
            match partitions.commit(&name, base, root, tree.store().written()) {
                Ok(new_head) => {
                    head = Some(new_head);
                    return Ok(true);
                }
                Err(CommitError::Rejected { head: newer, .. }) => {
                    rejected.fetch_add(1, Ordering::Relaxed);
                    head = Some(newer);
                }
                Err(err) => return Err(format!("commit: {err}")),
            }
        }
    })
}

// ---------------------------------------------------------------------------------
// Scenario 5: B-tree flushes

/// A tree of `--mib` MiB in records of `--size` bytes, flushed whole, then with 1% of
/// its records changed, five times. Once with windows of 4 MiB, so that a flush's
/// blocks are in flight together, up to 4 MiB of them, whatever their level, and once
/// with windows of one byte, so that each block is written alone.
pub(crate) fn flushes(options: &Options) -> Result<()> {
    let size = options.size.unwrap_or(4096);
    let mib = options.mib.unwrap_or(16);
    let records = ((mib << 20) / size as u64).max(100);
    let stamp = 8.min(size);
    println!();
    println!(
        "== flushes: a B-tree of {records} records of {size} bytes, flushed whole, then \
         with 1% of its records changed, 5 times"
    );
    println!(
        "{:>18} {:>10} {:>9} {:>11} {:>11}",
        "window", "whole", "MiB/s", "1% p50", "1% max"
    );
    let mut details = Vec::new();
    for (label, window) in [("4 MiB", 4 << 20), ("one block", 1)] {
        let cluster = Cluster::temporary(options, 0)?;
        let mut tree = BTree::with_config(cluster.store_with(window), BTreeConfig::default())
            .map_err(|e| format!("tree: {e}"))?;
        let mut rng = Rng::new(7);
        let mut bytes = vec![0u8; size];
        let key = |r: u64| RecordKey::from_u128(u128::from(r));
        for r in 0..records {
            bytes[..stamp].copy_from_slice(&r.to_le_bytes()[..stamp]);
            tree.write(key(r), 0, &bytes)
                .map_err(|e| format!("edit: {e}"))?;
        }
        cluster.reset_counters();
        let started = Instant::now();
        tree.flush().map_err(|e| format!("flush: {e}"))?;
        let whole = started.elapsed();
        let mut changed = Vec::new();
        for _ in 0..5 {
            for _ in 0..(records / 100).max(1) {
                let r = rng.below(records);
                let new = rng.next().to_le_bytes();
                tree.replace(key(r), 0, stamp as u64, &new[..stamp])
                    .map_err(|e| format!("edit: {e}"))?;
            }
            let started = Instant::now();
            tree.flush().map_err(|e| format!("flush: {e}"))?;
            changed.push(started.elapsed());
        }
        changed.sort_unstable();
        let mib_per_second =
            (records as f64 * size as f64) / f64::from(1 << 20) / whole.as_secs_f64().max(1e-9);
        println!(
            "{label:>18} {:>10} {:>9.1} {:>11} {:>11}",
            fmt_d(whole),
            mib_per_second,
            fmt_d(changed[changed.len() / 2]),
            fmt_d(changed[changed.len() - 1])
        );
        let elapsed = whole + changed.iter().sum::<Duration>();
        details.push((label, cluster.take_counters(), elapsed));
    }
    for (label, counters, elapsed) in details {
        println!("-- {label}:");
        print_services(&counters, elapsed, 4, false);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------
// Reads that miss the page cache: a data set written in one run, read in a later one

const KEYS_FILE: &str = "load-keys";

pub(crate) fn write_data(options: &Options, dir: &Path) -> Result<()> {
    if std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some()) {
        return Err(format!("{} exists and is not empty", dir.display()));
    }
    let size = options.size.unwrap_or(4096);
    let budget = options.mib.unwrap_or(1024) << 20;
    let duration = options.seconds(120.0);
    println!();
    println!(
        "== write-data: up to {} MiB of {size}-byte allocations, for at most {:.0} s",
        budget >> 20,
        duration.as_secs_f64()
    );
    let started = Instant::now();
    let cluster = Cluster::start(dir.to_path_buf(), false, options, 0)?;
    // The keys written are kept even if the run was cut short.
    let (keys, written) = write_data_set(&cluster, size, duration, budget);
    let mut file = Vec::with_capacity(16 + keys.len() * 16);
    file.extend_from_slice(&(size as u64).to_le_bytes());
    file.extend_from_slice(&(keys.len() as u64).to_le_bytes());
    for key in &keys {
        file.extend_from_slice(&key.as_u128().to_le_bytes());
    }
    std::fs::write(dir.join(KEYS_FILE), file).map_err(|e| format!("writing the keys: {e}"))?;
    println!(
        "data set: {} allocations, {:.1} MiB, {}",
        keys.len(),
        (keys.len() * size) as f64 / f64::from(1 << 20),
        describe_blocks(&cluster, &keys)?
    );
    println!("-- services over the whole run, kinds by their slowest message:");
    print_services(&cluster.take_counters(), started.elapsed(), 6, true);
    drop(cluster);
    println!(
        "kept in {}. Read it back with\n  cargo run --release -- read-data {}\n\
         Each block server reads only its sealed files' metadata when it starts, so these \
         reads miss the\npage cache once it no longer holds the files, as after the \
         machine restarts. Its scrub then\nreads each file once, at --scrub-rate.",
        dir.display(),
        dir.display()
    );
    written
}

/// Starts the cluster from `dir`, asks for every open block to be sealed, and waits
/// until every block is, for at most `--seconds` (an hour by default): a data set
/// written with syncing off ends with blocks still being sealed, and a block not full
/// is sealed only once it has been open for `max_open_age` in one run.
pub(crate) fn settle(options: &Options, dir: &Path) -> Result<()> {
    let duration = options.seconds(3600.0);
    println!();
    println!("== settle: every block of {} sealed", dir.display());
    let started = Instant::now();
    let cluster = Cluster::start(dir.to_path_buf(), false, options, 0)?;
    let mut last = Instant::now();
    loop {
        let states = cluster.all_block_states()?;
        let open: Vec<u64> = states
            .iter()
            .filter(|(_, s)| *s == magoidb::wire::BlockState::Open)
            .map(|(b, _)| *b)
            .collect();
        let sealed = states
            .iter()
            .filter(|(_, s)| matches!(s, magoidb::wire::BlockState::Sealed { .. }))
            .count();
        if sealed == states.len() {
            println!(
                "{} blocks, all sealed, after {:.1} s",
                states.len(),
                started.elapsed().as_secs_f64()
            );
            return Ok(());
        }
        if started.elapsed() > duration {
            return Err(format!(
                "{sealed} of {} blocks sealed after {:.0} s",
                states.len(),
                duration.as_secs_f64()
            ));
        }
        for &block in &open {
            cluster.request_seal(block);
        }
        if last.elapsed() > Duration::from_secs(30) {
            println!(
                "  {:.0} s: {sealed} of {} blocks sealed",
                started.elapsed().as_secs_f64(),
                states.len()
            );
            last = Instant::now();
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

pub(crate) fn read_data(options: &Options, dir: &Path) -> Result<()> {
    let file = std::fs::read(dir.join(KEYS_FILE))
        .map_err(|e| format!("reading the keys in {}: {e}", dir.display()))?;
    let field = |i: usize| u64::from_le_bytes(file[i * 8..i * 8 + 8].try_into().unwrap());
    if file.len() < 16 || (file.len() - 16) as u64 != field(1).saturating_mul(16) {
        return Err("the keys file is damaged".to_string());
    }
    let size = field(0) as usize;
    let mut keys: Vec<BlockKey> = file[16..]
        .as_chunks::<16>()
        .0
        .iter()
        .map(|c| BlockKey::from_u128(u128::from_le_bytes(*c)))
        .collect();
    Rng::new(7).shuffle(&mut keys);
    let readers = options.clients.as_ref().map_or(4, |c| c[0]);
    let duration = options.seconds(120.0);
    println!();
    println!(
        "== read-data: {} allocations of {size} bytes, each read once in a random order \
         by {readers} readers, half alone and half while 4 clients write",
        keys.len()
    );
    let started = Instant::now();
    let cluster = Cluster::start(dir.to_path_buf(), false, options, 0)?;
    println!(
        "the cluster started in {:.2} s (each block server reads its sealed files' metadata \
         at startup, and scrubs them at {} bytes a second)",
        started.elapsed().as_secs_f64(),
        options.scrub_rate
    );
    println!("{}", describe_blocks(&cluster, &keys)?);
    let half = keys.len() / 2;
    let alone = Arc::new(keys[..half].to_vec());
    let during = Arc::new(keys[half..].to_vec());

    println!("{}", Summary::header("pass"));
    let ops = (0..readers)
        .map(|i| reader_once(&cluster, alone.clone(), size, i, readers))
        .collect();
    let (samples, alone_elapsed) = timed(ops, duration, || cluster.reset_counters())?;
    let reads = Summary::of(samples.iter().flatten(), alone_elapsed, size);
    println!("{}", reads.row("reads alone"));
    let alone_counters = cluster.take_counters();

    // The writers stop when the last reader has read its share.
    let written = Arc::new(Mutex::new(Vec::new()));
    let budget = unlimited();
    let active = Arc::new(AtomicU64::new(readers as u64));
    let mut ops: Vec<Op> = (0..readers)
        .map(|i| {
            let mut read = reader_once(&cluster, during.clone(), size, i, readers);
            let (budget, active) = (budget.clone(), active.clone());
            Box::new(move || {
                let more = read()?;
                if !more && active.fetch_sub(1, Ordering::Relaxed) == 1 {
                    budget.store(0, Ordering::Relaxed);
                }
                Ok(more)
            }) as Op
        })
        .collect();
    ops.extend((0..4).map(|_| writer(&cluster, size, 1, written.clone(), budget.clone())));
    let (samples, elapsed) = timed(ops, duration, || cluster.reset_counters())?;
    let reads = Summary::of(samples[..readers].iter().flatten(), elapsed, size);
    let writes = Summary::of(samples[readers..].iter().flatten(), elapsed, size);
    println!("{}", reads.row("reads with writes"));
    println!("{}", writes.row("the writes"));
    let during_counters = cluster.take_counters();

    println!("-- reads alone:");
    print_services(&alone_counters, alone_elapsed, 3, false);
    println!("-- reads with writes:");
    print_services(&during_counters, elapsed, 3, false);
    Ok(())
}
