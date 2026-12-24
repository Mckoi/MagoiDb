//! Which snapshots are due and which go, by the clock alone.

use std::time::Duration;

use super::*;

fn rule(every: u64, keep: Keep, at_least: u64) -> Snapshots {
    Snapshots {
        every: Duration::from_millis(every),
        keep,
        at_least,
    }
}

fn lasting(ms: u64) -> Keep {
    Keep::For(Duration::from_millis(ms))
}

#[test]
fn moments_are_the_multiples_of_the_interval() {
    let moments = Moments::new(&rule(10, lasting(25), 0), Time(100));
    assert_eq!(moments.first, 80);
    for (time, before) in [(0, None), (1, Some(0)), (10, Some(0)), (11, Some(10))] {
        assert_eq!(moments.before(Time(time)), before);
    }
    for (keep, now, first) in [
        (lasting(20), 100, 80),
        (lasting(19), 100, 90),
        (lasting(200), 100, 0),
        (Keep::Forever, 100, 0),
    ] {
        assert_eq!(Moments::new(&rule(10, keep, 0), Time(now)).first, first);
    }
}

#[test]
fn the_oldest_snapshots_go() {
    let all: Vec<KeptSnapshot> = (1..=5)
        .map(|n| KeptSnapshot {
            index: n,
            time: Time(n * 10),
            root: None,
        })
        .collect();
    let keep = |at_least| rule(10, Keep::Forever, at_least);
    let cut = Time(60);
    // The version of the moment 30 or 39 is the one committed at 30, the third.
    for (first, gone) in [(0, 0), (10, 0), (30, 2), (39, 2), (40, 3), (59, 4), (60, 5)] {
        assert_eq!(dropped(&all, &keep(0), first, cut), gone, "from {first}");
        assert_eq!(dropped(&all, &keep(3), first, cut), gone.min(2));
        assert_eq!(dropped(&all, &keep(u64::MAX), first, cut), 0);
    }
    assert_eq!(dropped(&[], &keep(0), 50, cut), 0);
    let many = vec![KeptSnapshot::default(); MOST_SNAPSHOTS as usize + 3];
    assert_eq!(dropped(&many, &keep(u64::MAX), 0, cut), 3);
}
