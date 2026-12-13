//! Running clients against the clock: the timed run, the writers and readers, and
//! a seeded generator.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use magoidb::block_store::{BlockKey, BlockStore};

use crate::Result;
use crate::cluster::Cluster;

/// One client's work: each call does one operation and says whether to go on.
pub(crate) type Op = Box<dyn FnMut() -> Result<bool> + Send>;

/// One operation: when it started, after the clock started, and how long it took.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Sample {
    pub(crate) at: Duration,
    pub(crate) took: Duration,
}

/// Runs each op on a thread of its own until it says to stop or `duration` has passed.
/// Each op is called once first, untimed, so that clients have registered. `start`
/// runs once every thread is ready, just before the clock starts. Returns each op's
/// samples and how long the run took.
pub(crate) fn timed(
    ops: Vec<Op>,
    duration: Duration,
    start: impl FnOnce(),
) -> Result<(Vec<Vec<Sample>>, Duration)> {
    let ready = Arc::new(Barrier::new(ops.len() + 1));
    let go = Arc::new(Barrier::new(ops.len() + 1));
    let clock: Arc<OnceLock<Instant>> = Arc::new(OnceLock::new());
    let threads: Vec<JoinHandle<Result<Vec<Sample>>>> = ops
        .into_iter()
        .map(|mut op| {
            let (ready, go, clock) = (ready.clone(), go.clone(), clock.clone());
            std::thread::spawn(move || {
                // A panic in the first call is caught, so that every thread still
                // reaches both barriers and the run is not left waiting for it.
                let warm = std::panic::catch_unwind(AssertUnwindSafe(&mut op))
                    .unwrap_or_else(|_| Err("a client panicked before the run".to_string()));
                ready.wait();
                go.wait();
                let mut samples = Vec::new();
                if !warm? {
                    return Ok(samples);
                }
                let t0 = *clock.get().unwrap();
                loop {
                    let started = Instant::now();
                    let at = started - t0;
                    if at >= duration {
                        return Ok(samples);
                    }
                    let more = op()?;
                    samples.push(Sample {
                        at,
                        took: started.elapsed(),
                    });
                    if !more {
                        return Ok(samples);
                    }
                }
            })
        })
        .collect();
    ready.wait();
    start();
    let t0 = Instant::now();
    clock.set(t0).unwrap();
    go.wait();
    let mut all = Vec::new();
    let mut failed = None;
    for thread in threads {
        match thread.join() {
            Ok(Ok(samples)) => all.push(samples),
            Ok(Err(why)) => failed = failed.or(Some(why)),
            Err(_) => failed = failed.or(Some("a client panicked".to_string())),
        }
    }
    match failed {
        Some(why) => Err(why),
        None => Ok((all, t0.elapsed())),
    }
}

/// A writer of `size`-byte allocations, `batch` of them together in each call, that
/// keeps the keys it wrote and stops once `budget` bytes have been written by every
/// writer sharing it.
pub(crate) fn writer(
    cluster: &Cluster,
    size: usize,
    batch: usize,
    keys: Arc<Mutex<Vec<BlockKey>>>,
    budget: Arc<AtomicU64>,
) -> Op {
    let mut store = cluster.store();
    let mut blocks = vec![vec![0u8; size]; batch];
    let mut n = 0u64;
    Box::new(move || {
        let take = |left: u64| left.checked_sub((size * batch) as u64);
        if budget
            .try_update(Ordering::Relaxed, Ordering::Relaxed, take)
            .is_err()
        {
            return Ok(false);
        }
        for bytes in &mut blocks {
            n += 1;
            let head = bytes.len().min(8);
            bytes[..head].copy_from_slice(&n.to_le_bytes()[..head]);
        }
        let slices: Vec<&[u8]> = blocks.iter().map(Vec::as_slice).collect();
        let written = store.write_many(&slices);
        let mut keys = keys.lock().unwrap();
        for key in written {
            keys.push(key.map_err(|e| format!("write: {e}"))?);
        }
        Ok(true)
    })
}

/// A reader of random keys from `keys`, each `size` bytes long.
pub(crate) fn reader(cluster: &Cluster, keys: Arc<Vec<BlockKey>>, size: usize, seed: u64) -> Op {
    let store = cluster.store();
    let mut rng = Rng::new(seed);
    Box::new(move || {
        let key = keys[rng.below(keys.len() as u64) as usize];
        let bytes = store.read(key).map_err(|e| format!("read: {e}"))?;
        if bytes.len() != size {
            return Err(format!("read {} bytes, wrote {size}", bytes.len()));
        }
        Ok(true)
    })
}

/// A reader that reads `keys[first]`, `keys[first + step]` and so on, once each.
pub(crate) fn reader_once(
    cluster: &Cluster,
    keys: Arc<Vec<BlockKey>>,
    size: usize,
    first: usize,
    step: usize,
) -> Op {
    let store = cluster.store();
    let mut next = first;
    Box::new(move || {
        let Some(&key) = keys.get(next) else {
            return Ok(false);
        };
        next += step;
        let bytes = store.read(key).map_err(|e| format!("read: {e}"))?;
        if bytes.len() != size {
            return Err(format!("read {} bytes, wrote {size}", bytes.len()));
        }
        Ok(next < keys.len())
    })
}

pub(crate) fn unlimited() -> Arc<AtomicU64> {
    Arc::new(AtomicU64::new(u64::MAX))
}

/// A small seeded generator (SplitMix64).
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Rng(seed)
    }

    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    pub(crate) fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i as u64 + 1) as usize;
            items.swap(i, j);
        }
    }
}
