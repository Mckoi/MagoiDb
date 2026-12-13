//! Reporting what the clients saw and what each service's runner counted.

use std::time::Duration;

use magoidb::service::{Histogram, RunCounters};
use magoidb::wire::Message;

use crate::clients::Sample;

/// What the clients of one run saw.
pub(crate) struct Summary {
    pub(crate) count: usize,
    per_second: f64,
    mib_per_second: f64,
    pub(crate) p50: Duration,
    p99: Duration,
    pub(crate) max: Duration,
}

impl Summary {
    pub(crate) fn of<'a>(
        samples: impl Iterator<Item = &'a Sample>,
        elapsed: Duration,
        size: usize,
    ) -> Self {
        let mut took: Vec<Duration> = samples.map(|s| s.took).collect();
        took.sort_unstable();
        let at = |q: f64| match took.len() {
            0 => Duration::ZERO,
            n => took[((q * n as f64).ceil() as usize).clamp(1, n) - 1],
        };
        let seconds = elapsed.as_secs_f64().max(1e-9);
        Summary {
            count: took.len(),
            per_second: took.len() as f64 / seconds,
            mib_per_second: (took.len() * size) as f64 / f64::from(1 << 20) / seconds,
            p50: at(0.5),
            p99: at(0.99),
            max: took.last().copied().unwrap_or_default(),
        }
    }

    pub(crate) fn header(label: &str) -> String {
        format!(
            "{label:>18} {:>8} {:>9} {:>7} {:>9} {:>9} {:>9}",
            "ops", "ops/s", "MiB/s", "p50", "p99", "max"
        )
    }

    pub(crate) fn row(&self, label: &str) -> String {
        format!(
            "{label:>18} {:>8} {:>9.1} {:>7.2} {:>9} {:>9} {:>9}",
            self.count,
            self.per_second,
            self.mib_per_second,
            fmt_d(self.p50),
            fmt_d(self.p99),
            fmt_d(self.max)
        )
    }
}

pub(crate) fn fmt_d(d: Duration) -> String {
    let micros = d.as_secs_f64() * 1e6;
    if micros < 1000.0 {
        format!("{micros:.0}us")
    } else if micros < 1e6 {
        format!("{:.2}ms", micros / 1000.0)
    } else {
        format!("{:.2}s", micros / 1e6)
    }
}

/// Each service's counters: frames, how busy its thread was, and its `top` message
/// kinds, by total time in `handle` or, with `by_max`, by the slowest one.
pub(crate) fn print_services(
    counters: &[(String, RunCounters)],
    elapsed: Duration,
    top: usize,
    by_max: bool,
) {
    let seconds = elapsed.as_secs_f64().max(1e-9);
    for (name, c) in counters {
        if c.frames == 0 {
            continue;
        }
        println!(
            "  {name:<12} {:>8} frames {:>9.0}/s  busy {:>5.1}%  tick max {}",
            c.frames,
            c.frames as f64 / seconds,
            100.0 * c.busy.as_secs_f64() / seconds,
            fmt_d(c.ticks.max())
        );
        println!(
            "    {:<18} {:>8}  {:.1} frames each, largest {}; {} syncs, p50 {}  p99 {}  max {}",
            "batches",
            c.batches,
            c.frames as f64 / c.batches.max(1) as f64,
            c.largest_batch,
            c.syncs.count(),
            fmt_d(c.syncs.quantile(0.5)),
            fmt_d(c.syncs.quantile(0.99)),
            fmt_d(c.syncs.max())
        );
        if c.syncing > Duration::ZERO || c.frames_during_sync > 0 {
            println!(
                "    {:<18} {:>7.1}%  {} frames during them, largest release {}; byte bound: \
                 {} waits, max {}",
                "syncs in flight",
                100.0 * c.syncing.as_secs_f64() / seconds,
                c.frames_during_sync,
                c.largest_release,
                c.bound_waits.count(),
                fmt_d(c.bound_waits.max())
            );
        }
        if c.released > 0 {
            println!(
                "    {:<18} {:>8}  mean {:>9}  p50 {:>9}  p99 {:>9}  max {:>9}",
                "held, waited",
                c.released,
                fmt_d(c.held_waits.mean()),
                fmt_d(c.held_waits.quantile(0.5)),
                fmt_d(c.held_waits.quantile(0.99)),
                fmt_d(c.held_waits.max())
            );
        }
        let mut kinds: Vec<(&u8, &Histogram)> = c.handle.iter().collect();
        if by_max {
            kinds.sort_by_key(|(_, h)| std::cmp::Reverse(h.max()));
        } else {
            kinds.sort_by_key(|(_, h)| std::cmp::Reverse(h.total()));
        }
        for (&kind, h) in kinds.into_iter().take(top) {
            println!(
                "    {:<18} {:>8}  mean {:>9}  p50 {:>9}  p99 {:>9}  max {:>9}",
                Message::kind_name(kind),
                h.count(),
                fmt_d(h.mean()),
                fmt_d(h.quantile(0.5)),
                fmt_d(h.quantile(0.99)),
                fmt_d(h.max())
            );
        }
    }
}
