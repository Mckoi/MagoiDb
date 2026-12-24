//! The files of one partition on their own: periods joined, a new base, where a cut falls, and
//! what is found after a crash at any point.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::*;
use crate::test_support::{Rng, TempDir};
use crate::wire::{KeptSnapshot, LogEntry};

const HOUR: u64 = 3600 * 1000;

/// A partition's history: for each version its time, and the links that came in with it.
struct History {
    p: Partition,
    entries: Vec<(LogEntry, Vec<Link>)>,
    /// The id of the next allocation.
    next: u128,
    line: u64,
}

impl History {
    fn new(dir: &Path) -> Self {
        Self {
            p: Partition::open(dir.to_path_buf()).unwrap(),
            entries: Vec::new(),
            next: 1,
            line: 0,
        }
    }

    /// Adds an entry at `time`, which changes something if `links` is above 0.
    fn add(&mut self, time: u64, links: u64) {
        let index = self.entries.len() as u64 + 1;
        let new: Vec<Link> = (0..links).map(|n| (self.next + u128::from(n), 9)).collect();
        self.next += u128::from(links);
        let entry = LogEntry {
            index,
            root: if links > 0 {
                Some(self.next)
            } else {
                self.p.at.root
            },
            time: Time(time),
            line: self.line,
            ..LogEntry::default()
        };
        self.p.memory.extend(&new);
        self.p.at = self.p.at.after(&entry);
        self.entries.push((entry, new));
    }

    /// Adds an entry that moves the line, and ends the period.
    fn end_period(&mut self, time: u64) {
        self.line += 1;
        self.add(time, 0);
        self.p.end_period().unwrap();
    }

    /// The links of the versions after `cut`.
    fn after(&self, cut: u64) -> Vec<u128> {
        let entries = self.entries.iter().filter(|(e, _)| e.index > cut);
        entries
            .flat_map(|(_, links)| links.iter().map(|l| l.0))
            .collect()
    }

    fn set_base(&mut self, cut: u64, used: &[Link]) -> Option<u128> {
        let at = self.p.end_at(cut).unwrap();
        let mut sorter = self.p.sorter(3).unwrap();
        used.iter().rev().for_each(|&link| sorter.push(link));
        let used = sorter.finish().unwrap();
        self.p.set_base(at, &used).unwrap()
    }
}

fn ids(p: &mut Partition) -> Vec<u128> {
    p.links(0, u128::MAX).map(|link| link.unwrap().0).collect()
}

fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let listed = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap());
    listed
        .map(|e| {
            let name = e.file_name().into_string().unwrap();
            (name, std::fs::read(e.path()).unwrap())
        })
        .collect()
}

fn write_all(dir: &Path, files: &BTreeMap<String, Vec<u8>>) {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    for (name, bytes) in files {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
}

/// The states of a directory that a crash can leave on the way from `before` to `after`: the
/// new files first, and then the old ones removed one by one, in any order.
fn crashes(
    before: &BTreeMap<String, Vec<u8>>,
    after: &BTreeMap<String, Vec<u8>>,
    rng: &mut Rng,
) -> Vec<BTreeMap<String, Vec<u8>>> {
    let mut state = before.clone();
    let mut states = vec![state.clone()];
    state.insert("0000.tmp".to_string(), vec![1; 7]);
    state.insert("1-0.run".to_string(), vec![1; 7]);
    states.push(state.clone());
    for (name, bytes) in after {
        state.insert(name.clone(), bytes.clone());
    }
    states.push(state.clone());
    let mut old: Vec<&String> = before.keys().filter(|n| !after.contains_key(*n)).collect();
    while !old.is_empty() {
        state.remove(old.swap_remove(rng.below(old.len() as u64) as usize));
        states.push(state.clone());
    }
    states
}

/// Periods of the same day, more than a week old, become one file. Nothing is lost or added,
/// also if a crash comes at any point. A second pass finds nothing to do, and a scan of years
/// has a few files open.
#[test]
fn the_periods_of_old_days_are_joined() {
    let dir = TempDir::new("periods_joined");
    let at = dir.path().join("p");
    let mut h = History::new(&at);
    for hour in 0..24 * 20 {
        h.add(hour * HOUR, hour % 3);
        h.end_period(hour * HOUR + 1);
    }
    let whole = h.after(0);
    let before = files(&at);
    assert_eq!(before.len(), 320);
    let now = Time(20 * 24 * HOUR + 5 * HOUR);
    h.p.join_periods(now).unwrap();
    // The days 0 to 12 ended a week before. The seven after them stay as they are.
    let after = files(&at);
    assert_eq!(after.len(), 13 + 7 * 16);
    assert_eq!(ids(&mut h.p), whole);
    let mut links = h.p.links(0, u128::MAX);
    assert_eq!(links.by_ref().count(), whole.len());
    assert!(links.most_open <= 2, "{} files open", links.most_open);

    let end = h.p.at;
    let mut rng = Rng::new(1);
    let mut states = crashes(&before, &after, &mut rng);
    // Every state but the first and the last few would say the same again.
    states.drain(4..states.len() - 3);
    for state in states {
        write_all(&at, &state);
        let mut p = Partition::open(at.clone()).unwrap();
        assert_eq!((p.at, p.first), (end, end.through + 1));
        assert_eq!(ids(&mut p), whole);
        p.join_periods(now).unwrap();
        assert_eq!(files(&at), after);
        p.join_periods(now).unwrap();
        assert_eq!(files(&at), after);
    }
}

/// With a new base the older periods go and all after them stay, whatever state a crash
/// leaves. The highest id that may have gone out of use is told.
#[test]
fn a_new_base_takes_the_place_of_older_periods() {
    let dir = TempDir::new("periods_base");
    let at = dir.path().join("p");
    let mut rng = Rng::new(2);
    for case in 0..12 {
        let _ = std::fs::remove_dir_all(&at);
        let mut h = History::new(&at);
        for hour in 0..12 {
            for _ in 0..rng.below(4) {
                h.add(hour * HOUR, 1 + rng.below(4));
            }
            h.end_period(hour * HOUR);
        }
        // The period under way, part of it in a piece.
        h.add(12 * HOUR, 2);
        let here = h.p.at;
        h.p.write_piece(here).unwrap();
        h.add(12 * HOUR, 2);
        let mut cut = 0;
        for _ in 0..2 {
            let ends: Vec<u64> = h.p.periods.iter().map(|f| f.at.version).collect();
            cut = ends[rng.below(ends.len() as u64) as usize].max(cut);
            if h.p.base().version == cut {
                break;
            }
            // The version at the cut uses some of what came in up to it.
            let all: Vec<Link> = (h.entries.iter().filter(|(e, _)| e.index <= cut))
                .flat_map(|(_, links)| links.clone())
                .collect();
            let used: Vec<Link> = all.iter().copied().filter(|_| rng.one_in(2)).collect();
            let mut want: Vec<u128> = used.iter().map(|l| l.0).collect();
            want.extend(h.after(cut));
            want.sort_unstable();
            let before = files(&at);
            let whole = ids(&mut h.p);
            let highest = h.set_base(cut, &used);
            assert_eq!(ids(&mut h.p), want, "case {case}");
            let gone = whole.iter().filter(|id| !want.contains(id)).max();
            assert!(highest >= gone.copied(), "case {case}");
            assert_eq!(h.p.base().version, cut);
            let versions = h
                .entries
                .iter()
                .filter(|(e, l)| e.index >= cut && !l.is_empty());
            assert_eq!(h.p.versions(), versions.count() as u64);

            let after = files(&at);
            for state in crashes(&before, &after, &mut rng) {
                let is_done = state.keys().any(|name| *name == format!("{cut:016x}.base"));
                write_all(&at, &state);
                let mut p = Partition::open(at.clone()).unwrap();
                // What was in memory alone is found again from here on.
                assert_eq!(p.at, here, "case {case}");
                p.memory.extend(h.entries.last().unwrap().1.iter());
                assert_eq!(ids(&mut p), *if is_done { &want } else { &whole });
            }
            write_all(&at, &after);
        }
    }
}

/// Snapshots are added each time the cut moves, and the oldest go. All that a snapshot uses counts
/// as used, and nothing that only dropped versions use. After a crash at any point, the
/// snapshots that are still in the chain are whole, and the rest can be made again.
#[test]
fn the_chain_holds_all_that_a_snapshot_uses() {
    let dir = TempDir::new("periods_chain");
    let at = dir.path().join("p");
    let mut rng = Rng::new(3);
    for case in 0..8 {
        let _ = std::fs::remove_dir_all(&at);
        let mut h = History::new(&at);
        // What each version uses: some of what the one before it did, and what came with it.
        let mut uses: Vec<BTreeSet<u128>> = vec![BTreeSet::new()];
        let mut listed: Vec<u64> = Vec::new();
        for round in 0..6 {
            for _ in 0..4 {
                for _ in 0..1 + rng.below(3) {
                    h.add(round * HOUR, 1 + rng.below(4));
                    let mut now = uses.last().unwrap().clone();
                    now.retain(|_| !rng.one_in(6));
                    now.extend(h.entries.last().unwrap().1.iter().map(|l| l.0));
                    uses.push(now);
                }
                h.end_period(round * HOUR);
                uses.push(uses.last().unwrap().clone());
            }
            let (before, last) = (files(&at), h.p.base().version);
            let old_chain = listed.clone();
            // In one round the oldest go and the cut stays.
            let ends: Vec<u64> = h.p.periods.iter().map(|f| f.at.version).collect();
            let cut = match round {
                4 => last,
                _ => ends[rng.below(ends.len() as u64 - 1) as usize],
            };
            listed.extend((last.max(1)..cut).filter(|_| rng.one_in(3)));
            listed.drain(..(rng.below(3) as usize).min(listed.len()));

            let sorted = |h: &mut History, ids: &mut dyn Iterator<Item = u128>| {
                let mut sorter = h.p.sorter(3).unwrap();
                ids.for_each(|id| sorter.push((id, 9)));
                sorter.finish().unwrap()
            };
            let (mut chain, mut next) = (Vec::new(), cut);
            for &version in listed.iter().rev() {
                let known = h.p.snapshot(version, next);
                chain.push(known.unwrap_or_else(|| {
                    let (new, old) = (&uses[next as usize], &uses[version as usize]);
                    let links = sorted(&mut h, &mut old.difference(new).copied());
                    let snapshot = KeptSnapshot {
                        index: version,
                        ..KeptSnapshot::default()
                    };
                    h.p.write_snapshot(snapshot, next, &links).unwrap()
                }));
                next = version;
            }
            chain.reverse();
            let written = files(&at);
            let whole: BTreeSet<u128> = ids(&mut h.p).into_iter().collect();
            let mut highest = None;
            if cut > last {
                let used = sorted(&mut h, &mut uses[cut as usize].iter().copied());
                let end = h.p.end_at(cut).unwrap();
                highest = h.p.set_base(end, &used).unwrap();
            }
            highest = highest.max(h.p.set_snapshots(chain).unwrap());
            let after = files(&at);
            let found = ids(&mut h.p);

            let all = |chain: &[u64], cut: u64| {
                let mut all: BTreeSet<u128> = h.after(cut).into_iter().collect();
                all.extend(&uses[cut as usize]);
                for &version in chain {
                    all.extend(&uses[version as usize]);
                }
                all
            };
            let want = all(&listed, cut);
            assert!(found.iter().eq(&want), "case {case}, round {round}");
            let gone = whole.difference(&want).max();
            assert!(highest >= gone.copied(), "case {case}, round {round}");
            assert_eq!(h.p.snapshots().count, listed.len() as u64);

            // The files of the snapshots come first. Then the base, and then the old ones go.
            let mut states = crashes(&before, &written, &mut rng);
            states.extend(crashes(&written, &after, &mut rng));
            for state in states {
                write_all(&at, &state);
                let mut p = Partition::open(at.clone()).unwrap();
                let base = p.base().version;
                assert!(base == cut || base == last);
                let chain: Vec<u64> = p.snapshots.iter().map(|f| f.at.version).collect();
                assert!(ids(&mut p).into_iter().eq(all(&chain, base)));
                assert!(!p.settled);
                // No snapshot is missing. Some that were dropped may still be there.
                match base == cut {
                    true => assert!(chain.ends_with(&listed), "{chain:?}, not {listed:?}"),
                    false => assert_eq!(chain, old_chain),
                }
            }
            write_all(&at, &after);
            h.p = Partition::open(at.clone()).unwrap();
        }
    }
}

/// The newest version is the oldest one kept. Nothing but the base is left, and the partition
/// goes on from there, also after a start.
#[test]
fn a_base_at_the_newest_version() {
    let dir = TempDir::new("periods_newest");
    let at = dir.path().join("p");
    let mut h = History::new(&at);
    h.add(1, 3);
    h.end_period(2);
    h.add(3, 3);
    h.end_period(4);
    // Entries that change nothing. The version at the cut is older than they are.
    h.add(5, 0);
    h.add(6, 0);
    let cut = h.p.at.version;
    assert_eq!((cut, h.p.at.through), (3, 6));
    assert_eq!(h.set_base(cut, &[(2, 9), (6, 9)]), Some(6));
    assert_eq!(files(&at).len(), 1);
    for start in [false, true] {
        if start {
            h.p = Partition::open(at.clone()).unwrap();
        }
        assert_eq!((h.p.at.through, h.p.at.version, h.p.versions()), (6, 3, 1));
        assert_eq!(ids(&mut h.p), [2, 6]);
    }
    // Periods in which nothing changes come first, and one is under way at a start.
    h.end_period(7);
    h.end_period(7);
    h.add(7, 1);
    h.end_period(8);
    h.add(8, 0);
    for _ in 0..2 {
        h.p = Partition::open(at.clone()).unwrap();
        assert_eq!((h.p.at.version, h.p.at.through), (9, 10));
        assert_eq!(ids(&mut h.p), [2, 6, 7]);
        assert_eq!(h.p.versions(), 2);
    }
}

/// A period file that is gone is found out, and so is one between the base and the rest.
#[test]
fn a_missing_period_is_found() {
    let dir = TempDir::new("periods_missing");
    let at = dir.path().join("p");
    let mut h = History::new(&at);
    for n in 0..5 {
        h.add(n, 2);
        h.end_period(n);
    }
    let whole = files(&at);
    h.set_base(3, &[(1, 9)]);
    let based = files(&at);
    for (state, needed) in [(whole, 1..4), (based, 1..3)] {
        for (n, name) in state.keys().enumerate() {
            let mut state = state.clone();
            state.remove(name);
            write_all(&at, &state);
            let is_found = Partition::open(at.clone()).is_err();
            // The last one is found again from the log, and a base from the cut.
            assert_eq!(is_found, needed.contains(&n) || n == 0, "without {name}");
        }
    }
}

/// Where the cut falls. The version kept was the newest as the window began, or is older, and
/// enough versions stay. Entries that change nothing do not count.
#[test]
fn a_cut_keeps_what_the_retention_says() {
    let dir = TempDir::new("periods_pick");
    let mut h = History::new(&dir.path().join("p"));
    // A change an hour in the hours 1 to 10. Then lines alone, for a week.
    for hour in 1..=10 {
        h.add(hour * HOUR, 1);
        h.end_period(hour * HOUR + HOUR / 2);
    }
    for hour in 11..=24 * 7 {
        h.end_period(hour * HOUR);
    }
    let pick = |hours: u64, at_least: u64, now: u64| {
        let retention = Retention {
            versions: Keep::For(std::time::Duration::from_secs(hours * 3600)),
            at_least,
            snapshots: None,
        };
        let picked = h.p.pick(&retention, Time(now), h.p.base());
        assert_eq!(picked.left + picked.gone, 10);
        // The version of the hour n is the entry 2n - 1.
        assert!(picked.cut == 0 || picked.since == Time(picked.cut.div_ceil(2) * HOUR));
        (picked.cut.div_ceil(2), picked.left)
    };
    // Five hours before 10:59 the newest version is that of 5:00.
    assert_eq!(pick(5, 1, 11 * HOUR - 1), (5, 6));
    assert_eq!(pick(5, 1, 11 * HOUR), (6, 5));
    assert_eq!(pick(5, 6, 11 * HOUR), (5, 6));
    // Long after, all but the newest are too old. The number holds them.
    let late = 24 * 7 * HOUR;
    for (at_least, left) in [(0, 1), (1, 1), (4, 4), (10, 10)] {
        assert_eq!(pick(5, at_least, late), (11 - left, left));
    }
    assert_eq!(pick(5, 100, late), (0, 10));
    // A clock that was set back keeps more, and one absurdly far ahead no less than asked.
    assert_eq!(pick(5, 1, 3 * HOUR), (0, 10));
    assert_eq!(pick(5, 3, (1 << 43) + 1), (8, 3));
    assert_eq!(pick(u64::from(u32::MAX), 1, late), (0, 10));
    let forever = h.p.pick(&Retention::default(), Time(1 << 43), h.p.base());
    assert_eq!((forever.cut, forever.left, forever.gone), (0, 10, 0));
}
