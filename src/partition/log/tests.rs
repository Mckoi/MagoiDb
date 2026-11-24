//! Tests of a member's log file: replay, recovery from a cut file, and votes.

use super::*;
use crate::test_support::TempDir;
use crate::wire::TreeCaps;

fn meta() -> PartitionMeta {
    PartitionMeta {
        name: "users-db".to_string(),
        kind: "records".to_string(),
        caps: TreeCaps {
            max_leaf_size: 8,
            max_branch_entries: 4,
            max_root_entries: 4,
        },
    }
}

fn entry(index: u64, epoch: u64) -> LogEntry {
    LogEntry {
        index,
        epoch,
        commit_id: if index.is_multiple_of(3) {
            0
        } else {
            (7 << 32) | index
        },
        root: (!index.is_multiple_of(4)).then_some(u128::from(index) << 70),
    }
}

/// A log opened again has synced what was written before, even if nothing synced it
/// then. A new log is synced as it is created.
#[test]
fn opening_a_log_syncs_it() {
    use crate::test_support::synced;
    let dir = TempDir::new("log_sync_at_open");
    let path = dir.path().join("log");
    let mut log = Log::create(&path, meta(), false).unwrap();
    assert_eq!(synced::get(&path), Some(log.lengths.len()));
    log.append(&[entry(1, 1), entry(2, 1)]).unwrap();
    assert!(log.vote(2).unwrap());
    assert!(log.has_unsynced());
    let len = log.lengths.len();
    assert!(synced::get(&path).unwrap() < len);
    drop(log);
    let log = Log::open(&path, false).unwrap();
    assert!(!log.has_unsynced());
    assert_eq!(synced::get(&path), Some(len));
}

/// Writes a log with a promise, a vote, entries and a truncation, and returns the file
/// length after each record with what the log held then.
fn write_sample(path: &Path) -> Vec<(u64, u64, Vec<LogEntry>)> {
    let mut log = Log::create(path, meta(), false).unwrap();
    let mut states = vec![(log.lengths.len(), 0, Vec::new())];
    let mut note = |log: &Log| states.push((log.lengths.len(), log.promise, log.entries.clone()));
    log.set_promise(1).unwrap();
    note(&log);
    for i in 1..=4 {
        log.append(&[entry(i, 1)]).unwrap();
        note(&log);
    }
    assert!(log.vote(2).unwrap());
    note(&log);
    // A conflict at 3: a truncation and two entries in one write, which replay as
    // three records.
    log.replace_from(2, &[entry(3, 2), entry(4, 2)]).unwrap();
    states.push((log.lengths.len(), log.promise, log.entries.clone()));
    log.append(&[entry(5, 2), entry(6, 2)]).unwrap();
    states.push((log.lengths.len(), log.promise, log.entries.clone()));
    states
}

#[test]
fn replay_gives_back_the_entries_and_the_promise() {
    let dir = TempDir::new("log_replay");
    let path = dir.path().join("p.log");
    let states = write_sample(&path);
    let log = Log::open(&path, true).unwrap();
    let (_, promise, entries) = states.last().unwrap();
    assert_eq!(log.meta(), &meta());
    assert_eq!(log.promise(), *promise);
    assert_eq!(log.entries(), &entries[..]);
    assert_eq!(log.last_epoch(), 2);
    assert_eq!(log.epoch_at(0), Some(0));
    assert_eq!(log.root_at(5), entry(5, 2).root);
    // The truncation was honoured: entry 3 is the later one.
    assert_eq!(log.entry(3), Some(&entry(3, 2)));
    assert_eq!(log.entry(7), None);
    assert_eq!(log.entry(0), None);
}

#[test]
fn a_file_cut_anywhere_recovers_to_its_last_whole_record() {
    let dir = TempDir::new("log_cut");
    let path = dir.path().join("p.log");
    let states = write_sample(&path);
    let whole = std::fs::read(&path).unwrap();
    // Every record boundary, and what the log held there. A write of several
    // records cut between them keeps the ones before the cut.
    let mut ends: Vec<(u64, u64, Vec<LogEntry>)> = Vec::new();
    let mut pos = 0;
    let mut promise = 0;
    let mut entries: Vec<LogEntry> = Vec::new();
    while let Some((record, next)) = parse(&whole, pos) {
        match record {
            Record::Meta(_) => {}
            Record::Promise(e) | Record::Vote(e) => promise = e,
            Record::Entry(e) => entries.push(e),
            Record::Truncate(n) => entries.truncate(n as usize),
        }
        pos = next;
        ends.push((pos as u64, promise, entries.clone()));
    }
    assert_eq!(ends.last().unwrap(), states.last().unwrap());
    for cut in 0..=whole.len() {
        std::fs::write(&path, &whole[..cut]).unwrap();
        match Log::open(&path, false) {
            Ok(mut log) => {
                let (len, promise, entries) = ends
                    .iter()
                    .rev()
                    .find(|(end, _, _)| *end <= cut as u64)
                    .unwrap();
                assert_eq!(log.lengths.len(), *len, "cut at {cut}");
                assert_eq!(log.promise(), *promise, "cut at {cut}");
                assert_eq!(log.entries(), &entries[..], "cut at {cut}");
                // Appending after a cut makes a log that replays cleanly.
                let next = log.len() + 1;
                log.append(&[entry(next, 9)]).unwrap();
                drop(log);
                let log = Log::open(&path, false).unwrap();
                assert_eq!(log.len(), next, "cut at {cut}");
            }
            Err(err) => {
                assert_eq!(err.kind(), io::ErrorKind::InvalidData);
                assert!(cut < ends[0].0 as usize, "cut at {cut}");
            }
        }
    }
}

/// A member votes once in each epoch, and its votes survive a restart. A promise
/// is not a vote, and no vote is given below a promise.
#[test]
fn a_member_votes_once_in_each_epoch() {
    let dir = TempDir::new("log_vote");
    let path = dir.path().join("p.log");
    let mut log = Log::create(&path, meta(), false).unwrap();
    assert!(log.vote(1).unwrap());
    assert!(!log.vote(1).unwrap());
    log.set_promise(2).unwrap();
    assert!(log.vote(2).unwrap());
    log.set_promise(4).unwrap();
    assert!(!log.vote(3).unwrap());
    assert_eq!(log.promise(), 4);
    drop(log);
    let mut log = Log::open(&path, false).unwrap();
    assert_eq!(log.promise(), 4);
    assert!(!log.vote(2).unwrap());
    assert!(log.vote(4).unwrap());
    drop(log);
    let mut log = Log::open(&path, false).unwrap();
    assert!(!log.vote(4).unwrap());
    assert!(log.vote(5).unwrap());
}

#[test]
fn a_record_that_does_not_fit_ends_replay() {
    let dir = TempDir::new("log_misfit");
    let path = dir.path().join("p.log");
    let mut log = Log::create(&path, meta(), false).unwrap();
    log.append(&[entry(1, 1)]).unwrap();
    // An entry out of place, written by hand.
    log.write(&[Record::Entry(entry(3, 1))]).unwrap();
    log.write(&[Record::Promise(4)]).unwrap();
    drop(log);
    let log = Log::open(&path, false).unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log.promise(), 0);
}

/// A sync of the log begun and ended apart, as the runner's sync thread runs it:
/// records written meanwhile are not covered by its end. A failed end fails, and
/// every later sync of the log fails too. With syncing on, the job syncs the file
/// through the second handle.
#[test]
fn a_sync_of_the_log_covers_what_was_written_before_it_began() {
    use crate::test_support::{failing_syncs, synced};
    for sync in [false, true] {
        let dir = TempDir::new("log_begin_end");
        let path = dir.path().join("log");
        let mut log = Log::create(&path, meta(), sync).unwrap();
        log.append(&[entry(1, 1)]).unwrap();
        let noted = log.lengths.len();
        let handle = log.begin_sync().expect("a sync begins");
        assert_eq!(handle.is_some(), sync);
        assert!(!log.has_unsynced());
        assert!(log.vote(2).unwrap());
        assert!(log.has_unsynced());
        let result = handle.map_or(Ok(()), |h| h.sync_data());
        log.end_sync(result).unwrap();
        assert_eq!(synced::get(&path), Some(noted));
        assert!(log.begin_sync().is_some());
        log.end_sync(Ok(())).unwrap();
        assert_eq!(synced::get(&path), Some(log.lengths.len()));
        assert!(log.begin_sync().is_none(), "nothing is left to sync");

        log.append(&[entry(2, 2)]).unwrap();
        assert!(log.begin_sync().is_some());
        failing_syncs::fail(&path);
        assert!(log.end_sync(Ok(())).is_err());
        failing_syncs::heal(&path);
        log.append(&[entry(3, 2)]).unwrap();
        assert!(log.begin_sync().is_some());
        assert!(
            log.end_sync(Ok(())).is_err(),
            "a log whose sync failed is never trusted"
        );
    }
}
