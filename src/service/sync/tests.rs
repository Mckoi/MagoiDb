//! Tests of the job, its results, and the queue of held messages.

use super::*;

/// The example of section 7 of the plan, on a block server.
#[test]
fn each_held_message_leaves_with_the_sync_that_covers_it() {
    let mut q = HeldQueue::new();
    // `WriteTo` A is appended; the batch ends and sync 1 begins.
    assert!(q.produced(["Written A"], true).is_empty());
    assert!(q.began().is_empty());
    assert!(q.in_flight());
    // A `Ping` while sync 1 is in flight, with nothing appended since it began.
    assert!(q.produced(["Pong 1"], false).is_empty());
    // `WriteTo` B is appended, then another `Ping`, which follows it.
    assert!(q.produced(["Written B"], true).is_empty());
    assert!(q.produced(["Pong 2"], true).is_empty());
    assert_eq!(q.len(), 4);
    // Sync 1 ends: it covers A and the first `Pong`.
    assert_eq!(q.ended(), ["Written A", "Pong 1"]);
    assert!(!q.in_flight());
    // Sync 2 begins as that batch ends, since B is unsynced, and covers the rest.
    assert!(q.began().is_empty());
    assert_eq!(q.ended(), ["Written B", "Pong 2"]);
    assert!(q.is_empty());
}

#[test]
fn messages_that_wait_for_no_sync_leave_when_the_next_one_begins() {
    let mut q = HeldQueue::new();
    // Produced before the batch's first append: covered by every sync so far.
    q.produced(["before"], false);
    q.produced(["after"], true);
    assert_eq!(q.began(), ["before"]);
    assert_eq!(q.ended(), ["after"]);
}

#[test]
fn a_begin_that_finds_nothing_to_sync_releases_everything() {
    let mut q = HeldQueue::new();
    q.produced([1, 2], true);
    q.produced([3], false);
    assert_eq!(q.began_nothing(), [1, 2, 3]);
    assert!(!q.in_flight());
    // The next sync is numbered on from it.
    q.produced([4], true);
    assert!(q.began().is_empty());
    assert_eq!(q.ended(), [4]);
}

#[test]
fn messages_leave_in_the_order_they_were_produced() {
    let mut q = HeldQueue::new();
    q.produced([1], true);
    q.began();
    // In flight: one covered by it, one not, and one more covered by it would come
    // after one that is not, so it waits too.
    q.produced([2], false);
    q.produced([3], true);
    q.produced([4], false);
    assert_eq!(q.ended(), [1, 2]);
    assert!(q.began().is_empty());
    assert_eq!(q.ended(), [3, 4]);
}

#[test]
fn a_failure_drops_every_message_waiting() {
    let mut q = HeldQueue::new();
    q.produced([1], true);
    q.began();
    q.produced([2], false);
    q.produced([3], true);
    q.failed();
    assert!(q.is_empty());
    assert!(!q.in_flight());
}

#[test]
#[should_panic(expected = "a sync began while one was in flight")]
fn only_one_sync_is_in_flight() {
    let mut q: HeldQueue<u32> = HeldQueue::new();
    q.began();
    q.began();
}

#[test]
fn a_job_reports_each_file_and_its_first_failure() {
    let dir = crate::test_support::TempDir::new("sync-job");
    let path = dir.path().join("f");
    std::fs::write(&path, b"x").unwrap();
    let file = Arc::new(std::fs::OpenOptions::new().write(true).open(&path).unwrap());
    let job = SyncJob::files(vec![(7, file.clone()), (9, file)]);
    assert!(!job.is_empty());
    let results = job.run().into_results();
    assert_eq!(results.iter().map(|(t, _)| *t).collect::<Vec<_>>(), [7, 9]);
    assert!(results.iter().all(|(_, r)| r.is_ok()));

    assert!(SyncJob::files(Vec::new()).is_empty());
    assert!(SyncJob::files(Vec::new()).run().into_result().is_ok());
    let done = SyncDone::new(vec![
        (1, Ok(())),
        (2, Err(io::Error::other("first"))),
        (3, Err(io::Error::other("second"))),
    ]);
    assert_eq!(done.into_result().unwrap_err().to_string(), "first");
}

/// A file being synced through its second handle, over and over on another thread,
/// can meanwhile be appended to, renamed, deleted, and replaced by a new file at its
/// path, and reads back whole (`docs/sync-thread-plan.md`, section 5).
#[test]
fn a_file_synced_through_its_second_handle_can_be_appended_renamed_and_replaced() {
    use std::io::Write;
    use std::sync::mpsc;

    let dir = crate::test_support::TempDir::new("second_handle");
    let path = dir.path().join("f.open");
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    let mut sync = FileSync::open(&path, 0, true).unwrap();
    let handle = sync.handle().expect("opened with syncing on");
    // Syncs until the test drops `ended`, and reports each sync as it ends.
    let (report, ended) = mpsc::channel();
    let syncer = std::thread::spawn(move || {
        loop {
            handle.sync_data().unwrap();
            if report.send(()).is_err() {
                break;
            }
        }
    });
    // Waits for a whole sync from now on: the next to end may have begun before.
    let synced_again = || {
        while ended.try_recv().is_ok() {}
        for _ in 0..2 {
            ended.recv().expect("the syncs go on");
        }
    };
    synced_again();
    let mut want = Vec::new();
    for i in 0..200u32 {
        let entry = [i as u8; 300];
        file.write_all(&entry).unwrap();
        want.extend_from_slice(&entry);
        sync.set_len(want.len() as u64);
        if i == 100 {
            std::fs::rename(&path, dir.path().join("f.renamed")).unwrap();
            synced_again();
        }
    }
    assert!(sync.begin());
    sync.end(Ok(())).unwrap();
    assert_eq!(sync.synced(), want.len() as u64);
    assert_eq!(std::fs::read(dir.path().join("f.renamed")).unwrap(), want);
    // Deleted, and a new file made at the first path, while the handle is still open
    // and syncing.
    drop(file);
    std::fs::remove_file(dir.path().join("f.renamed")).unwrap();
    std::fs::write(&path, b"a new file").unwrap();
    synced_again();
    drop(ended);
    syncer.join().unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"a new file");
}
