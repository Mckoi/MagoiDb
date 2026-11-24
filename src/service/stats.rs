//! Counters a runner keeps while it runs a service, for measuring throughput and
//! latency under load.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// Sub-buckets in each power of two, as a power of two: 8 sub-buckets, so a bucket
/// spans at most an eighth of its lower bound.
const SUB_BITS: u32 = 3;
const SUB: usize = 1 << SUB_BITS;
/// Enough buckets for any `u64` of nanoseconds.
const BUCKETS: usize = (64 - SUB_BITS as usize + 1) * SUB;

/// A distribution of durations: their count, total and largest, and buckets that give
/// any quantile to within an eighth.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Histogram {
    count: u64,
    total_nanos: u128,
    max_nanos: u64,
    /// Empty until the first sample.
    buckets: Vec<u64>,
}

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// The bucket that holds `n` nanoseconds. Values below `SUB` have a bucket each. Above
/// that, each power of two is split into `SUB` equal parts.
fn bucket_of(n: u64) -> usize {
    if n < SUB as u64 {
        return n as usize;
    }
    let msb = 63 - n.leading_zeros();
    let sub = ((n >> (msb - SUB_BITS)) as usize) & (SUB - 1);
    (msb - SUB_BITS + 1) as usize * SUB + sub
}

/// The smallest value in bucket `i`.
fn bucket_floor(i: usize) -> u64 {
    if i < SUB {
        return i as u64;
    }
    let msb = (i / SUB) as u32 + SUB_BITS - 1;
    ((SUB + i % SUB) as u64) << (msb - SUB_BITS)
}

impl Histogram {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&mut self, d: Duration) {
        let n = nanos(d);
        if self.buckets.is_empty() {
            self.buckets = vec![0; BUCKETS];
        }
        self.buckets[bucket_of(n)] += 1;
        self.count += 1;
        self.total_nanos += u128::from(n);
        self.max_nanos = self.max_nanos.max(n);
    }

    /// Adds every sample of `other`.
    pub fn merge(&mut self, other: &Histogram) {
        if other.count == 0 {
            return;
        }
        if self.buckets.is_empty() {
            self.buckets = vec![0; BUCKETS];
        }
        for (mine, theirs) in self.buckets.iter_mut().zip(&other.buckets) {
            *mine += theirs;
        }
        self.count += other.count;
        self.total_nanos += other.total_nanos;
        self.max_nanos = self.max_nanos.max(other.max_nanos);
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    pub fn total(&self) -> Duration {
        Duration::from_nanos(u64::try_from(self.total_nanos).unwrap_or(u64::MAX))
    }

    /// The mean, or zero with no samples.
    pub fn mean(&self) -> Duration {
        match self.count {
            0 => Duration::ZERO,
            n => Duration::from_nanos(u64::try_from(self.total_nanos / u128::from(n)).unwrap()),
        }
    }

    /// The largest sample, exactly.
    pub fn max(&self) -> Duration {
        Duration::from_nanos(self.max_nanos)
    }

    /// The `q` quantile (0 to 1), to within an eighth: the upper end of the bucket that
    /// holds it, but never more than the largest sample. Zero with no samples.
    pub fn quantile(&self, q: f64) -> Duration {
        if self.count == 0 {
            return Duration::ZERO;
        }
        // The rank of the sample wanted, from 1.
        let rank = ((q.clamp(0.0, 1.0) * self.count as f64).ceil() as u64).max(1);
        let mut seen = 0;
        for (i, &n) in self.buckets.iter().enumerate() {
            seen += n;
            if seen >= rank {
                let top = match i + 1 {
                    next if next < BUCKETS => bucket_floor(next) - 1,
                    _ => u64::MAX,
                };
                return Duration::from_nanos(top.min(self.max_nanos));
            }
        }
        self.max()
    }
}

/// What a runner has done since it started, or since its counters were last taken.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunCounters {
    /// Frames taken from the endpoint, including any that did not decode.
    pub frames: u64,
    /// Batches handled: each is the frames taken in one go and the tick if one was
    /// due.
    pub batches: u64,
    /// The most frames in one batch.
    pub largest_batch: u64,
    /// Time in `handle`, decoding the frame included, by the message kind in the
    /// frame's header (see [`Message::kind_name`](crate::wire::Message::kind_name)).
    pub handle: BTreeMap<u8, Histogram>,
    /// Time in `tick`.
    pub ticks: Histogram,
    /// The time of each sync: its job's, on the sync thread or on the service's, or
    /// `begin_sync`'s when that did the whole sync. A `begin_sync` that found nothing
    /// appended is not counted.
    pub syncs: Histogram,
    /// The time syncs were in flight on the sync thread, from when each job was handed
    /// to it until the runner ended the sync, which may be a little after the job
    /// finished: the sync thread's share of the run.
    pub syncing: Duration,
    /// Frames handled while a sync was in flight.
    pub frames_during_sync: u64,
    /// Immediate messages sent as their handlers returned.
    pub immediate: u64,
    /// Held messages sent.
    pub released: u64,
    /// The most held messages the end of one sync released. A sync whose beginning
    /// found nothing to sync, or that the service did on the spot, ends as it begins,
    /// and counts; what a sync's beginning released before its job ran does not.
    pub largest_release: u64,
    /// How long each held message waited, from when its handler returned until it
    /// was sent.
    pub held_waits: Histogram,
    /// How long the runner waited at the byte bound for the sync in flight to end, a
    /// sample each time.
    pub bound_waits: Histogram,
    /// Time the service's thread was not waiting: handling, ticking, the syncs it ran
    /// itself, encoding and sending. Not the sync thread's time, nor the waits at the
    /// byte bound.
    pub busy: Duration,
}

impl RunCounters {
    /// The time in `handle` over every kind.
    pub fn handle_all(&self) -> Histogram {
        let mut all = Histogram::new();
        for h in self.handle.values() {
            all.merge(h);
        }
        all
    }

    /// Adds `other`'s counts to these.
    pub fn merge(&mut self, other: &RunCounters) {
        self.frames += other.frames;
        self.batches += other.batches;
        self.largest_batch = self.largest_batch.max(other.largest_batch);
        for (&kind, h) in &other.handle {
            self.handle.entry(kind).or_default().merge(h);
        }
        self.ticks.merge(&other.ticks);
        self.syncs.merge(&other.syncs);
        self.syncing += other.syncing;
        self.frames_during_sync += other.frames_during_sync;
        self.immediate += other.immediate;
        self.released += other.released;
        self.largest_release = self.largest_release.max(other.largest_release);
        self.held_waits.merge(&other.held_waits);
        self.bound_waits.merge(&other.bound_waits);
        self.busy += other.busy;
    }
}

/// A runner's counters, shared with whoever reads them. Cloning shares them.
#[derive(Debug, Clone, Default)]
pub struct RunStats(Arc<Mutex<RunCounters>>);

impl RunStats {
    pub fn new() -> Self {
        Self::default()
    }

    /// A copy of the counters.
    pub fn snapshot(&self) -> RunCounters {
        self.lock().clone()
    }

    /// The counters, which start again from zero.
    pub fn take(&self) -> RunCounters {
        std::mem::take(&mut *self.lock())
    }

    pub(super) fn record_frame(
        &self,
        kind: Option<u8>,
        handled: Duration,
        immediate: usize,
        during_sync: bool,
    ) {
        let mut c = self.lock();
        c.frames += 1;
        if let Some(kind) = kind {
            c.handle.entry(kind).or_default().record(handled);
        }
        c.immediate += immediate as u64;
        c.frames_during_sync += u64::from(during_sync);
    }

    pub(super) fn record_tick(&self, ticked: Duration, immediate: usize) {
        let mut c = self.lock();
        c.ticks.record(ticked);
        c.immediate += immediate as u64;
    }

    /// Records a batch of `frames` frames, and how long the service's thread was busy
    /// with it.
    pub(super) fn record_batch(&self, frames: usize, busy: Duration) {
        let mut c = self.lock();
        c.batches += 1;
        c.largest_batch = c.largest_batch.max(frames as u64);
        c.busy += busy;
    }

    pub(super) fn record_sync(&self, took: Duration) {
        self.lock().syncs.record(took);
    }

    /// Records a sync that was in flight for `took`.
    pub(super) fn record_in_flight(&self, took: Duration) {
        self.lock().syncing += took;
    }

    /// Records held messages sent, with how long each waited. `by_sync` when the end
    /// of a sync released them.
    pub(super) fn record_release(&self, waits: &[Duration], by_sync: bool) {
        let mut c = self.lock();
        c.released += waits.len() as u64;
        if by_sync {
            c.largest_release = c.largest_release.max(waits.len() as u64);
        }
        for &wait in waits {
            c.held_waits.record(wait);
        }
    }

    pub(super) fn record_bound_wait(&self, waited: Duration) {
        self.lock().bound_waits.record(waited);
    }

    fn lock(&self) -> MutexGuard<'_, RunCounters> {
        // The counters are valid even if a thread panicked while holding the lock.
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_cover_every_value_in_order() {
        let mut last = 0;
        for i in 0..BUCKETS {
            let floor = bucket_floor(i);
            assert_eq!(bucket_of(floor), i, "bucket {i}");
            if i > 0 {
                assert!(floor > last, "bucket {i}");
                assert_eq!(bucket_of(floor - 1), i - 1, "bucket {i}");
            }
            last = floor;
        }
        assert_eq!(bucket_of(u64::MAX), BUCKETS - 1);
    }

    #[test]
    fn quantiles_are_within_an_eighth() {
        let mut h = Histogram::new();
        for micros in 1..=1000u64 {
            h.record(Duration::from_micros(micros));
        }
        assert_eq!(h.count(), 1000);
        assert_eq!(h.max(), Duration::from_micros(1000));
        assert_eq!(h.mean(), Duration::from_nanos(500_500));
        for (q, want) in [(0.5, 500u64), (0.99, 990), (0.001, 1), (1.0, 1000)] {
            let got = h.quantile(q).as_nanos() as f64;
            let want = (want * 1000) as f64;
            assert!(
                got >= want && got <= want * 1.125,
                "q {q}: {got} for {want}"
            );
        }

        let mut other = Histogram::new();
        other.record(Duration::from_secs(2));
        h.merge(&other);
        assert_eq!(h.count(), 1001);
        assert_eq!(h.max(), Duration::from_secs(2));
        assert_eq!(h.quantile(1.0), Duration::from_secs(2));
        assert_eq!(Histogram::new().quantile(0.5), Duration::ZERO);
    }
}
