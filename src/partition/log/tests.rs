//! Tests of a member's log file: replay, recovery from a cut file, votes, and moving
//! entries out to the old file.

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
        group: 1,
        line: 2,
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
        // Two entries at a time, and a line and a cut that move now and then.
        time: Time(1000 + index / 2 * 10),
        line: 2 + index / 5,
        cut: index / 7,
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
            Record::Meta(_) | Record::Moved { .. } => {}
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

/// A log of `n` entries in two epochs, created at `path`.
fn log_of(path: &Path, n: u64) -> Log {
    let mut log = Log::create(path, meta(), false).unwrap();
    assert!(log.vote(1).unwrap());
    let entries: Vec<LogEntry> = (1..=n).map(|i| entry(i, 1 + i / 10)).collect();
    log.append(&entries).unwrap();
    log
}

/// Every entry of `log`, read one at a time and as one range, with each root and epoch.
fn read_back(log: &Log) -> Vec<LogEntry> {
    let all = log.read_entries(1, log.len()).unwrap();
    assert_eq!(all.len() as u64, log.len());
    for (i, e) in all.iter().enumerate() {
        let index = i as u64 + 1;
        assert_eq!(e.index, index);
        assert_eq!(log.read_entry(index).unwrap(), Some(*e));
        assert_eq!(log.read_root(index).unwrap(), e.root);
        assert_eq!(log.read_epoch(index).unwrap(), Some(e.epoch));
    }
    assert_eq!(log.read_root(0).unwrap(), None);
    assert_eq!(log.read_epoch(0).unwrap(), Some(0));
    assert_eq!(log.read_entry(log.len() + 1).unwrap(), None);
    all
}

/// Entries moved out are read back from the old file, in memory and after the log is
/// opened again, through two moves; the length, last epoch and last root count them;
/// none of them can be replaced; and a log cut back to its start reads its last epoch
/// and root from the start.
#[test]
fn moved_entries_are_read_back() {
    let dir = TempDir::new("log_moved");
    let path = dir.path().join("p.log");
    let mut log = log_of(&path, 30);
    let whole = read_back(&log);
    log.move_out(12).unwrap();
    assert_eq!((log.start(), log.len(), log.entries().len()), (12, 30, 18));
    assert_eq!(read_back(&log), whole);
    assert_eq!(log.root_at(12), entry(12, 2).root);
    assert_eq!(log.epoch_at(12), Some(2));
    assert_eq!(log.epoch_at(11), None);
    assert_eq!(log.entry(12), None);
    assert_eq!(log.entry(13), Some(&whole[12]));
    // Moving nothing new, or past the end, changes nothing.
    log.move_out(12).unwrap();
    log.move_out(31).unwrap();
    assert_eq!(log.start(), 12);
    drop(log);

    let mut log = Log::open(&path, false).unwrap();
    assert_eq!(
        (log.start(), log.len(), log.promise(), log.voted),
        (12, 30, 1, 1)
    );
    assert_eq!(read_back(&log), whole);
    // The vote survives the move: no second vote in epoch 1.
    assert!(!log.vote(1).unwrap());
    log.set_promise(5).unwrap();
    log.move_out(25).unwrap();
    assert_eq!(read_back(&log), whole);
    drop(log);

    let mut log = Log::open(&path, false).unwrap();
    assert_eq!((log.start(), log.promise(), log.voted), (25, 5, 1));
    assert_eq!(read_back(&log), whole);
    assert_eq!(
        log.replace_from(24, &[entry(25, 9)]).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    log.replace_from(25, &[]).unwrap();
    assert_eq!((log.len(), log.entries().len()), (25, 0));
    assert_eq!(log.last_epoch(), entry(25, 3).epoch);
    assert_eq!(log.last(), Start::from(&entry(25, 3)));
    assert_eq!(log.epoch_at(25), Some(3));
    log.append(&[entry(26, 7)]).unwrap();
    drop(log);
    let log = Log::open(&path, false).unwrap();
    assert_eq!(log.len(), 26);
    assert_eq!(log.read_entry(26).unwrap(), Some(entry(26, 7)));
    assert_eq!(&read_back(&log)[..25], &whole[..25]);
    let (promise, entries) = read(&path).unwrap();
    assert_eq!(promise, 5);
    assert_eq!(&entries[..25], &whole[..25]);
}

/// A move stopped after each of its steps leaves a log that opens with every entry,
/// moved or not, once a temporary file beside the log is deleted as the server does.
/// A power loss after any step cuts nothing, though entries were appended unsynced
/// before the move: it synced them first. An old file cut anywhere in what the stopped
/// move wrote, as a power loss during it would, opens too, and the next move writes over
/// what it left. Cut short of the start it is refused.
#[test]
fn a_move_stopped_at_each_step_leaves_a_log_that_opens() {
    for step in [
        MoveStep::Old,
        MoveStep::Written,
        MoveStep::Renamed,
        MoveStep::Done,
    ] {
        let dir = TempDir::new("log_move_stopped");
        let path = dir.path().join("p.log");
        let mut log = log_of(&path, 15);
        log.move_out(5).unwrap();
        // Appended after the first move's new log, and not synced.
        log.append(&(16..=20).map(|i| entry(i, 2)).collect::<Vec<_>>())
            .unwrap();
        assert!(log.has_unsynced());
        let whole = read_back(&log);
        log.move_until(14, step).unwrap();
        drop(log);
        let tmp = temporary_path(&path);
        assert_eq!(tmp.exists(), step == MoveStep::Written, "{step:?}");
        let _ = std::fs::remove_file(&tmp);
        // A power loss now cuts nothing: the move synced the log before it wrote the
        // old file, and the old file before it renamed the new log, which it synced.
        for file in [path.clone(), old_path(&path)] {
            let synced = crate::test_support::synced::get(&file).unwrap_or(0);
            let len = std::fs::metadata(&file).unwrap().len();
            assert!(len <= synced, "{step:?}: {} {len} {synced}", file.display());
        }
        let moved = if matches!(step, MoveStep::Renamed | MoveStep::Done) {
            14
        } else {
            5
        };
        let log = Log::open(&path, false).unwrap();
        assert_eq!(log.start(), moved, "{step:?}");
        assert_eq!(read_back(&log), whole, "{step:?}");
        drop(log);
        if step != MoveStep::Old {
            continue;
        }
        // The old file cut anywhere in what the move wrote, then the move again.
        let old = old_path(&path);
        let log_bytes = std::fs::read(&path).unwrap();
        let old_bytes = std::fs::read(&old).unwrap();
        assert_eq!(old_bytes.len() as u64, 14 * OLD_ENTRY);
        for cut in 5 * OLD_ENTRY..=14 * OLD_ENTRY {
            std::fs::write(&path, &log_bytes).unwrap();
            std::fs::write(&old, &old_bytes[..cut as usize]).unwrap();
            let mut log = Log::open(&path, false).unwrap();
            assert_eq!(log.start(), 5, "cut at {cut}");
            assert_eq!(read_back(&log), whole, "cut at {cut}");
            log.move_out(10).unwrap();
            assert_eq!(read_back(&log), whole, "cut at {cut}");
            drop(log);
            assert_eq!(std::fs::metadata(&old).unwrap().len(), 10 * OLD_ENTRY);
            let log = Log::open(&path, false).unwrap();
            assert_eq!(read_back(&log), whole, "cut at {cut}");
        }
        // Short of the start.
        std::fs::write(&path, &log_bytes).unwrap();
        for cut in [0, OLD_ENTRY, 5 * OLD_ENTRY - 1] {
            std::fs::write(&old, &old_bytes[..cut as usize]).unwrap();
            let err = Log::open(&path, false).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "cut at {cut}");
        }
    }
}

/// The old file is checked against the log when it opens: one missing, holding fewer
/// entries than moved out, or holding entries past the log's last is refused. A
/// damaged entry in it costs that entry alone: the rest read, and so does the log,
/// while `check_old_file`, which reads them all, refuses it.
#[test]
fn an_old_file_out_of_step_with_its_log_is_refused() {
    let dir = TempDir::new("log_old_refused");
    let path = dir.path().join("p.log");
    let mut log = log_of(&path, 20);
    let whole = read_back(&log);
    log.move_out(8).unwrap();
    drop(log);
    let old = old_path(&path);
    let bytes = std::fs::read(&old).unwrap();
    let (file, _) = read_file(&path).unwrap();
    check_old_file(&path, &file).unwrap();
    let refused = |what: &str| {
        let err = Log::open(&path, false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{what}: {err}");
        let err = check_old_file(&path, &file).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{what}: {err}");
    };
    // Missing.
    std::fs::remove_file(&old).unwrap();
    refused("missing");
    // Short.
    std::fs::write(&old, &bytes[..bytes.len() - 1]).unwrap();
    refused("short");
    // Past the log: entries 9 to 21, one more than the log has.
    let mut long = bytes.clone();
    for i in 9..=21 {
        encode_old(&entry(i, 2), &mut long);
    }
    std::fs::write(&old, &long[..long.len() - 1]).unwrap();
    refused("past the log");
    // As far as the log, it is left from a move that did not finish.
    std::fs::write(&old, &long[..long.len() - OLD_ENTRY as usize]).unwrap();
    assert_eq!(read_back(&Log::open(&path, false).unwrap()), whole);
    check_old_file(&path, &file).unwrap();
    // A damaged entry, each byte of it in turn.
    for at in 3 * OLD_ENTRY..4 * OLD_ENTRY {
        let mut damaged = bytes.clone();
        damaged[at as usize] ^= 0x10;
        std::fs::write(&old, &damaged).unwrap();
        let log = Log::open(&path, false).unwrap();
        assert!(log.read_entry(4).is_err(), "at {at}");
        assert!(log.read_root(4).is_err(), "at {at}");
        assert!(log.read_entries(1, 20).is_err(), "at {at}");
        for i in (1..=20).filter(|&i| i != 4) {
            assert_eq!(log.read_entry(i).unwrap(), Some(whole[i as usize - 1]));
        }
        assert_eq!(
            check_old_file(&path, &file).unwrap_err().kind(),
            io::ErrorKind::InvalidData,
            "at {at}"
        );
    }
    // The last old entry not the log's start.
    let mut other = bytes[..7 * OLD_ENTRY as usize].to_vec();
    encode_old(&entry(8, 9), &mut other);
    std::fs::write(&old, &other).unwrap();
    assert_eq!(
        check_old_file(&path, &file).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

/// Each bit of the first record of a log that has moved entries out, changed: the log
/// does not open, as one whose `Meta` record is damaged does not. With the start in a
/// record of its own the log would have opened as new and empty, and its next move
/// would have written over the old file from its first entry.
#[test]
fn each_bit_of_the_first_record_changed_is_refused() {
    let dir = TempDir::new("log_first_record");
    let path = dir.path().join("p.log");
    let mut log = log_of(&path, 20);
    log.move_out(8).unwrap();
    drop(log);
    let bytes = std::fs::read(&path).unwrap();
    let Some((Record::Moved { start, .. }, first)) = parse(&bytes, 0) else {
        panic!("the first record names the start");
    };
    assert_eq!(start.index, 8);
    for bit in 0..first * 8 {
        let mut damaged = bytes.clone();
        damaged[bit / 8] ^= 1 << (bit % 8);
        std::fs::write(&path, &damaged).unwrap();
        let err = Log::open(&path, false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "bit {bit}");
    }
}

/// A move syncs the log, the old file and the new log whether or not the log syncs,
/// and a sync in flight on the log it replaces ends without touching the new one: the
/// new file has another `sync_id`, and nothing of it is left unsynced.
#[test]
fn a_move_syncs_what_it_writes() {
    use crate::test_support::synced;
    for sync in [false, true] {
        let dir = TempDir::new("log_move_syncs");
        let path = dir.path().join("p.log");
        let mut log = Log::create(&path, meta(), sync).unwrap();
        let entries: Vec<LogEntry> = (1..=12).map(|i| entry(i, 1)).collect();
        log.append(&entries).unwrap();
        let handle = log.begin_sync().expect("a sync begins");
        log.append(&[entry(13, 1)]).unwrap();
        let before = log.sync_id();
        log.move_out(9).unwrap();
        assert_ne!(log.sync_id(), before);
        assert!(!log.has_unsynced());
        assert_eq!(synced::get(&path), Some(log.lengths.len()));
        assert_eq!(
            synced::get(&old_path(&path)),
            Some(9 * OLD_ENTRY),
            "sync {sync}"
        );
        // The sync begun on the old file, ended now: the server passes over it, as the
        // log's `sync_id` changed. Its result is that file's.
        drop(handle);
        assert!(log.begin_sync().is_none(), "nothing is left to sync");
        assert_eq!(read_back(&log).len(), 13);
    }
}

/// A move whose first step fails, the log's sync, changes nothing: the entries stay in
/// memory and the log, no old file is made. The log is marked failed, as any log whose
/// sync failed, so that the server stops at its next sync point.
#[test]
fn a_move_whose_first_sync_fails_changes_nothing() {
    use crate::test_support::failing_syncs;
    let dir = TempDir::new("log_move_sync_fails");
    let path = dir.path().join("p.log");
    let mut log = log_of(&path, 12);
    let whole = read_back(&log);
    let bytes = std::fs::read(&path).unwrap();
    failing_syncs::fail(&path);
    assert!(log.move_out(8).is_err());
    failing_syncs::heal(&path);
    assert!(log.failed());
    assert_eq!((log.start(), log.len()), (0, 12));
    assert_eq!(read_back(&log), whole);
    assert!(!old_path(&path).exists());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

/// A log's name is durable once it is created, and so is its old file's once it moves.
/// A new log whose name cannot be made durable is marked failed, as by a move, so that
/// the server stops before it answers from it.
#[test]
fn a_logs_names_are_durable_once_made() {
    use crate::test_support::failing_syncs;
    use crate::test_support::names::pending;
    let dir = TempDir::new("log_names");
    let path = dir.path().join("p.log");
    let mut log = log_of(&path, 10);
    assert!(pending(dir.path()).is_empty());
    assert!(!log.failed());
    log.move_out(5).unwrap();
    assert!(pending(dir.path()).is_empty());

    // The old file's name, at a first move: the move is not tried again.
    let mut unmoved = log_of(&dir.path().join("r.log"), 10);
    failing_syncs::fail(dir.path());
    let other = Log::create(&dir.path().join("q.log"), meta(), false).unwrap();
    assert!(unmoved.move_out(5).is_err());
    failing_syncs::heal(dir.path());
    assert!(other.failed());
    assert!(unmoved.failed());
    assert_eq!(unmoved.start(), 0);
}

/// The next entry repeats the line and the cut of the last one, and its time is never
/// earlier. That holds too when the last entry has moved out of memory.
#[test]
fn the_next_entry_goes_on_from_the_last_one() {
    let dir = TempDir::new("log_next_entry");
    let path = dir.path().join("p.log");
    let mut log = Log::create(&path, meta(), false).unwrap();
    let first = log.next_entry(1, Time(500));
    assert_eq!(
        first,
        LogEntry {
            index: 1,
            epoch: 1,
            time: Time(500),
            line: 2,
            ..LogEntry::default()
        }
    );
    log.append(&(1..=9).map(|i| entry(i, 1)).collect::<Vec<_>>())
        .unwrap();
    let last = entry(9, 1);
    let next = |time| LogEntry {
        index: 10,
        epoch: 2,
        commit_id: 0,
        time,
        ..last
    };
    // A clock set back, and one that goes on.
    assert_eq!(log.next_entry(2, Time(7)), next(last.time));
    assert_eq!(log.next_entry(2, Time(5000)), next(Time(5000)));
    log.move_out(9).unwrap();
    assert!(log.entries().is_empty());
    assert_eq!(log.next_entry(2, Time(7)), next(last.time));
    drop(log);
    let log = Log::open(&path, false).unwrap();
    assert_eq!(log.next_entry(2, Time(7)), next(last.time));
}

/// `index_at` finds an entry by its time, whether it is in memory or has moved out. Some of
/// the entries share a time. No entry past the bound is found.
#[test]
fn an_entry_is_found_by_its_time() {
    let dir = TempDir::new("log_index_at");
    let mut log = Log::create(&dir.path().join("p.log"), meta(), false).unwrap();
    assert_eq!(log.index_at(Time(u64::MAX), 0).unwrap(), 0);
    let entries: Vec<LogEntry> = (1..=20).map(|i| entry(i, 1)).collect();
    log.append(&entries).unwrap();
    for moved in [0, 1, 11, 20] {
        log.move_out(moved).unwrap();
        for upto in [0, 1, 10, 19, 20] {
            for time in 995..=1105 {
                let found = log.index_at(Time(time), upto).unwrap();
                let expected = entries[..upto as usize]
                    .iter()
                    .rfind(|e| e.time.0 <= time)
                    .map_or(0, |e| e.index);
                assert_eq!(found, expected, "{moved} moved, at {time} up to {upto}");
            }
        }
    }
}
