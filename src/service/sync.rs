//! A sync split in two, so that its `fsync` calls can run off the service's thread
//! (`docs/sync-thread-plan.md`, sections 6 and 7).
//!
//! [`Service::begin_sync`](super::Service::begin_sync) returns a [`SyncJob`]: the
//! files to sync, each through a handle of its own, and nothing else. Whoever runs the
//! service runs the job, on a thread of its own or on the spot, and hands what it
//! reports, a [`SyncDone`], to [`Service::end_sync`](super::Service::end_sync).
//!
//! A [`HeldQueue`] holds each held message until the sync that covers it has ended.
//! The runner and the simulator both drive one, so the rule cannot differ between
//! them.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// The `fsync` calls of one sync: each file's handle, with a number the service chose
/// to know it by (a block id, say). It holds nothing of the service's state, so it can
/// run on another thread.
pub struct SyncJob {
    work: Work,
}

enum Work {
    Files(Vec<(u64, Arc<File>)>),
    /// A test's job: holds a sync open, or makes it fail.
    #[cfg(test)]
    Call(Box<dyn FnOnce() -> SyncDone + Send>),
}

impl SyncJob {
    /// A job that syncs each of `files`.
    pub fn files(files: Vec<(u64, Arc<File>)>) -> Self {
        Self {
            work: Work::Files(files),
        }
    }

    /// A job that runs `call` instead of syncing files.
    #[cfg(test)]
    pub(crate) fn call(call: impl FnOnce() -> SyncDone + Send + 'static) -> Self {
        Self {
            work: Work::Call(Box::new(call)),
        }
    }

    /// Whether the job names no file, as with syncing off: there is nothing for
    /// another thread to do.
    pub fn is_empty(&self) -> bool {
        match &self.work {
            Work::Files(files) => files.is_empty(),
            #[cfg(test)]
            Work::Call(_) => false,
        }
    }

    /// Syncs every file, and reports each one's result. A failure does not stop the
    /// others.
    pub fn run(self) -> SyncDone {
        match self.work {
            Work::Files(files) => SyncDone {
                results: files
                    .into_iter()
                    .map(|(token, file)| (token, file.sync_data()))
                    .collect(),
            },
            #[cfg(test)]
            Work::Call(call) => call(),
        }
    }
}

impl std::fmt::Debug for SyncJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.work {
            Work::Files(files) => {
                let tokens: Vec<u64> = files.iter().map(|(token, _)| *token).collect();
                f.debug_struct("SyncJob").field("files", &tokens).finish()
            }
            #[cfg(test)]
            Work::Call(_) => f.write_str("SyncJob(call)"),
        }
    }
}

/// What a [`SyncJob`] reported: each file's number and the result of its sync.
#[derive(Debug, Default)]
pub struct SyncDone {
    results: Vec<(u64, io::Result<()>)>,
}

impl SyncDone {
    pub fn new(results: Vec<(u64, io::Result<()>)>) -> Self {
        Self { results }
    }

    /// Each file's number and result, in the job's order.
    pub fn into_results(self) -> Vec<(u64, io::Result<()>)> {
        self.results
    }

    /// The first failure, if any file's sync failed.
    pub fn into_result(self) -> io::Result<()> {
        self.results
            .into_iter()
            .find_map(|(_, result)| result.err())
            .map_or(Ok(()), Err)
    }
}

/// Held messages, each waiting for the sync that covers it (section 7 of the plan).
///
/// Syncs are numbered from 1. `begun` is the number of the last sync begun and `ended`
/// that of the last one ended; at most one is in flight. A message produced when the
/// service has appended something no sync begun so far covers waits for the next sync
/// to begin, `begun + 1`; any other waits for the last one begun, `begun`. It leaves
/// once `ended` has reached its number. The numbers given never go down, so messages
/// leave in the order they were produced.
///
/// It has no clock, thread or file: `T` is the message, with whatever its owner keeps
/// beside it.
#[derive(Debug)]
pub struct HeldQueue<T> {
    begun: u64,
    ended: u64,
    waiting: VecDeque<(u64, T)>,
}

impl<T> Default for HeldQueue<T> {
    fn default() -> Self {
        Self {
            begun: 0,
            ended: 0,
            waiting: VecDeque::new(),
        }
    }
}

impl<T> HeldQueue<T> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues the held messages a handler or a tick produced. `unsynced` is whether the
    /// service has appended anything since the last sync began. Returns nothing,
    /// unless a test has broken the hold rule on purpose.
    pub fn produced(&mut self, messages: impl IntoIterator<Item = T>, unsynced: bool) -> Vec<T> {
        #[cfg(test)]
        if crate::test_support::switches::release_held_early() {
            // Broken on purpose: held messages leave before any sync.
            return messages.into_iter().collect();
        }
        #[cfg(test)]
        // Broken on purpose: a message after an append, produced while a sync is in
        // flight, waits only for that sync, which does not cover the append.
        let unsynced =
            unsynced && !(self.in_flight() && crate::test_support::switches::break_sync_cover());
        let number = if unsynced { self.begun + 1 } else { self.begun };
        self.waiting
            .extend(messages.into_iter().map(|m| (number, m)));
        Vec::new()
    }

    /// Whether a sync has begun and not ended.
    pub fn in_flight(&self) -> bool {
        self.begun > self.ended
    }

    /// The messages waiting.
    pub fn len(&self) -> usize {
        self.waiting.len()
    }

    pub fn is_empty(&self) -> bool {
        self.waiting.is_empty()
    }

    /// A sync has begun. Returns the messages that wait for no sync: those produced
    /// when everything was covered by syncs that have ended.
    ///
    /// # Panics
    ///
    /// If a sync is in flight.
    pub fn began(&mut self) -> Vec<T> {
        assert!(!self.in_flight(), "a sync began while one was in flight");
        self.begun += 1;
        self.release()
    }

    /// `begin_sync` found nothing to sync: every append so far is durable. That
    /// counts as a sync that began and ended at once, so every message leaves.
    ///
    /// # Panics
    ///
    /// If a sync is in flight.
    pub fn began_nothing(&mut self) -> Vec<T> {
        assert!(!self.in_flight(), "a sync began while one was in flight");
        self.begun += 1;
        self.ended = self.begun;
        self.release()
    }

    /// The sync in flight has ended. Returns the messages it covers.
    ///
    /// # Panics
    ///
    /// If no sync is in flight.
    pub fn ended(&mut self) -> Vec<T> {
        assert!(self.in_flight(), "a sync ended that had not begun");
        self.ended = self.begun;
        self.release()
    }

    /// A sync failed: the service stops, and every message waiting is dropped, those
    /// that followed the sync in flight included.
    pub fn failed(&mut self) {
        self.waiting.clear();
        self.ended = self.begun;
    }

    fn release(&mut self) -> Vec<T> {
        let n = self
            .waiting
            .iter()
            .position(|(number, _)| *number > self.ended)
            .unwrap_or(self.waiting.len());
        self.waiting.drain(..n).map(|(_, m)| m).collect()
    }
}

/// An append-only file as its syncs see it (`docs/sync-thread-plan.md`, section 10):
/// its length, how much of it is durable, and how much the sync in flight covers; the
/// second handle a job syncs it through; and whether a sync of it ever failed. The
/// open block, the lookup journal and the partition log each hold one, and it is the
/// one place their synced length moves.
#[derive(Debug)]
pub(crate) struct FileSync {
    /// Unique in the process, so that a sync's end finds the very file it began on,
    /// and not one opened since at the same path.
    id: u64,
    /// For the tests' record of synced lengths and their failing syncs.
    #[cfg_attr(not(test), allow(dead_code))]
    path: PathBuf,
    /// Opened apart from the handle the service reads and writes with, when syncing is
    /// on, and used only to sync the file.
    handle: Option<Arc<File>>,
    len: u64,
    synced: u64,
    /// The length the sync in flight covers, if one is.
    covering: Option<u64>,
    /// A sync of the file has failed, so no later one is trusted: after a failed
    /// `fsync`, a later one can succeed although the data written before was lost.
    failed: bool,
}

impl FileSync {
    /// For the file at `path`, `len` bytes long, none of it known to be durable yet.
    /// With `sync`, opens the second handle.
    pub(crate) fn open(path: &Path, len: u64, sync: bool) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let handle = match sync {
            true => Some(Arc::new(OpenOptions::new().write(true).open(path)?)),
            false => None,
        };
        Ok(Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            path: path.to_path_buf(),
            handle,
            len,
            synced: 0,
            covering: None,
            failed: false,
        })
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// The file's length.
    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    /// Notes the file's length after an append, or after a failed one was cut back.
    pub(crate) fn set_len(&mut self, len: u64) {
        self.len = len;
    }

    /// How much of the file is known to be durable.
    pub(crate) fn synced(&self) -> u64 {
        self.synced
    }

    /// Whether anything was appended that no sync begun so far covers.
    pub(crate) fn unsynced(&self) -> bool {
        self.len > self.synced.max(self.covering.unwrap_or(0))
    }

    /// Takes the file as durable to its length without syncing it: the test switch
    /// that breaks the sync at open.
    #[cfg(test)]
    pub(crate) fn assume_synced(&mut self) {
        self.synced = self.len;
    }

    /// Makes the whole file durable now, on this thread, through `file`, the service's
    /// own handle, if `sync` is on, and moves the synced length up to the file's
    /// length. For the syncs in handlers and at open. A sync in flight meanwhile ends
    /// without moving it further.
    pub(crate) fn sync_whole(&mut self, file: &File, sync: bool) -> io::Result<()> {
        if self.failed {
            return Err(failed_before());
        }
        #[cfg(test)]
        if crate::test_support::failing_syncs::contains(&self.path) {
            self.failed = true;
            return Err(io::Error::other("a sync made to fail by a test"));
        }
        if sync && let Err(err) = file.sync_data() {
            self.failed = true;
            return Err(err);
        }
        self.moved(self.len);
        Ok(())
    }

    /// Marks the file failed, as a failed sync does: every later sync of it fails. For
    /// a file replaced under the service by one it could not open.
    pub(crate) fn fail(&mut self) {
        self.failed = true;
    }

    /// Whether a sync of the file failed, or it was marked failed.
    pub(crate) fn failed(&self) -> bool {
        self.failed
    }

    /// Begins a sync of what is appended now: notes the length it covers. Returns
    /// false, and begins nothing, if all of it is durable already.
    ///
    /// # Panics
    ///
    /// If a sync of the file is in flight.
    pub(crate) fn begin(&mut self) -> bool {
        assert!(self.covering.is_none(), "a sync of the file is in flight");
        if self.synced >= self.len {
            return false;
        }
        self.covering = Some(self.len);
        true
    }

    /// The handle a sync's job names, with syncing on.
    pub(crate) fn handle(&self) -> Option<Arc<File>> {
        self.handle.clone()
    }

    /// Ends the sync begun, with its job's result for this file (`Ok` with syncing
    /// off), and moves the synced length up to the length it covers, never to the
    /// file's length now.
    pub(crate) fn end(&mut self, result: io::Result<()>) -> io::Result<()> {
        let covered = self.covering.take().unwrap_or(0);
        if self.failed {
            return Err(failed_before());
        }
        #[cfg(test)]
        if crate::test_support::failing_syncs::contains(&self.path) {
            self.failed = true;
            return Err(io::Error::other("a sync made to fail by a test"));
        }
        if let Err(err) = result {
            self.failed = true;
            return Err(err);
        }
        self.moved(covered);
        Ok(())
    }

    /// Moves the synced length up to `to`, never down.
    fn moved(&mut self, to: u64) {
        self.synced = self.synced.max(to);
        #[cfg(test)]
        crate::test_support::synced::set(&self.path, self.synced);
    }
}

fn failed_before() -> io::Error {
    io::Error::other("an earlier sync of this file failed")
}

#[cfg(test)]
mod tests;
