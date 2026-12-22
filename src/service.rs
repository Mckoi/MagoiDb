//! Services and the loop that runs one.
//!
//! A [`Service`] owns its state and sees the world only through messages: it is given
//! one message and the current time, changes its state, and leaves the messages it
//! wants sent in an [`Outbox`]. It never waits for another service and never reads a
//! clock. Work that spans several messages is kept as state, and timeouts are noticed
//! in [`tick`](Service::tick). So the same service code runs on its own thread over a
//! [`LocalNetwork`](crate::transport::LocalNetwork) and inside a single-threaded,
//! seeded simulation in the tests.
//!
//! # Batches and syncs
//!
//! The runner hands a service the frames that are waiting as one *batch*, and ticks
//! it if a tick is due. Most messages are *held*: each leaves only once a sync that
//! covers it has ended, so nothing is answered or announced before the files it
//! depends on are on disk. A message sent with [`Outbox::reply_now`] is *immediate*:
//! it leaves as soon as the handler that made it returns. Only reads of data already
//! durable are immediate.
//!
//! A sync is two calls on the service's thread with a job between them:
//! [`begin_sync`](Service::begin_sync) notes what to sync and returns a [`SyncJob`],
//! the `fsync` calls, and [`end_sync`](Service::end_sync) takes what the job
//! reported. When a batch ends with no sync in flight, the runner begins one. By
//! default it then runs the job and ends the sync on the spot, so a batch ends with
//! its sync point, as before the sync thread. With
//! [`RunSettings::sync_thread`] on, it runs the job on a sync thread of its own, goes
//! on handling frames, and ends the sync once the job is done. A [`HeldQueue`] says
//! which sync covers each held message
//! (`docs/sync-thread-plan.md`, section 7). A service that overrides only
//! [`sync`](Service::sync) does the whole sync in `begin_sync`, on its own thread,
//! at the end of each batch.

use std::io;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::transport::{Endpoint, Waker};
use crate::wire::{Message, NodeId, Time, decode_frame, encode_frame};

pub(crate) mod names;
mod stats;
mod sync;

pub use stats::{Histogram, RunCounters, RunStats};
pub(crate) use sync::FileSync;
pub use sync::{HeldQueue, SyncDone, SyncJob};

/// A message as a service receives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    pub from: NodeId,
    /// The sender's id for this request. A reply repeats it.
    pub request_id: u64,
    pub message: Message,
}

/// A message a service wants sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    pub to: NodeId,
    pub request_id: u64,
    pub message: Message,
}

/// The messages a service wants sent, in the order it produced them, each held or
/// immediate.
#[derive(Debug, Default)]
pub struct Outbox {
    /// Each message, and whether it is immediate.
    messages: Vec<(bool, Outgoing)>,
}

impl Outbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// Sends a request, held until a sync that covers it has ended. The service
    /// chooses `request_id` and matches replies by it.
    pub fn send(&mut self, to: NodeId, request_id: u64, message: Message) {
        self.push(false, to, request_id, message);
    }

    /// Answers `request`, held until a sync that covers it has ended.
    pub fn reply(&mut self, request: &Envelope, message: Message) {
        self.send(request.from, request.request_id, message);
    }

    /// Answers `request` at once, before any sync. Only for a read whose answer
    /// depends on nothing that is not yet durable.
    pub fn reply_now(&mut self, request: &Envelope, message: Message) {
        self.push(true, request.from, request.request_id, message);
    }

    /// Sends a request at once, before any sync. Only for a step of a read of durable
    /// data, such as a block server's job for one of its read workers.
    pub fn send_now(&mut self, to: NodeId, request_id: u64, message: Message) {
        self.push(true, to, request_id, message);
    }

    fn push(&mut self, immediate: bool, to: NodeId, request_id: u64, message: Message) {
        let message = Outgoing {
            to,
            request_id,
            message,
        };
        self.messages.push((immediate, message));
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// Takes every message, held and immediate, in order, leaving the outbox empty.
    pub fn take(&mut self) -> Vec<Outgoing> {
        std::mem::take(&mut self.messages)
            .into_iter()
            .map(|(_, m)| m)
            .collect()
    }

    /// Takes the immediate messages, in order, and leaves the held ones.
    pub fn take_immediate(&mut self) -> Vec<Outgoing> {
        let (immediate, held) = std::mem::take(&mut self.messages)
            .into_iter()
            .partition(|(immediate, _)| *immediate);
        self.messages = held;
        immediate.into_iter().map(|(_, m)| m).collect()
    }
}

/// A service: a state machine driven by messages and the passing of time.
pub trait Service {
    /// Handles one message that arrived at `now`.
    fn handle(&mut self, envelope: Envelope, now: Time, out: &mut Outbox);

    /// Called every tick interval, so the service can notice timeouts.
    fn tick(&mut self, now: Time, out: &mut Outbox);

    /// Whether the service has appended anything that no sync begun so far covers.
    /// The default says yes, which is always safe.
    fn unsynced(&self) -> bool {
        true
    }

    /// Begins a sync of every append made so far, and returns its job. `None` means
    /// nothing is left to sync: every append made so far is durable. Never called
    /// while a sync is in flight. An error stops the service: its memory has moved on
    /// past its files, and it recovers from them when it starts again.
    ///
    /// The default does the whole sync here, through [`sync`](Self::sync).
    fn begin_sync(&mut self) -> io::Result<Option<SyncJob>> {
        self.sync().map(|()| None)
    }

    /// Ends the sync that [`begin_sync`](Self::begin_sync) began, with what its job
    /// reported. An error stops the service.
    fn end_sync(&mut self, done: SyncDone) -> io::Result<()> {
        done.into_result()
    }

    /// Makes every append durable before it returns, for callers that step a service
    /// by hand. A service that overrides `begin_sync` makes this
    /// [`sync_inline`]`(self)`; one that does not makes it the whole sync, which the
    /// default `begin_sync` calls. The default does nothing.
    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Begins a sync of `service`, runs its job here and ends it: the
/// [`sync`](Service::sync) of a service that overrides
/// [`begin_sync`](Service::begin_sync). A service that does not would call itself
/// from here without end.
pub fn sync_inline<S: Service + ?Sized>(service: &mut S) -> io::Result<()> {
    match service.begin_sync()? {
        None => Ok(()),
        Some(job) => service.end_sync(job.run()),
    }
}

/// Decodes a frame that `sender` sent and hands it to `service`. A frame that does not
/// decode, or whose header names a sender other than the one it came from, is dropped.
pub fn deliver<S: Service + ?Sized>(
    service: &mut S,
    sender: NodeId,
    frame: &[u8],
    now: Time,
    out: &mut Outbox,
) {
    let Ok(frame) = decode_frame(frame) else {
        return;
    };
    if frame.from != sender {
        return;
    }
    service.handle(
        Envelope {
            from: frame.from,
            request_id: frame.request_id,
            message: frame.message,
        },
        now,
        out,
    );
}

/// Encodes and sends `messages`.
pub fn send_all<E: Endpoint + ?Sized>(endpoint: &E, messages: Vec<Outgoing>) {
    for m in messages {
        endpoint.send(m.to, encode_frame(m.request_id, endpoint.id(), &m.message));
    }
}

/// How the runner runs a service.
#[derive(Debug, Clone)]
pub struct RunSettings {
    /// How often the service ticks: once at the start, then whenever this has passed
    /// since the last tick, whether or not messages are arriving.
    pub tick_interval: Duration,
    /// The most frames in one batch.
    pub max_batch: usize,
    /// The most bytes of frames in one batch. A batch always takes at least one frame,
    /// and a frame that would take a batch past this starts the next one. It also
    /// bounds what one sync covers, the frames handled since the last sync began:
    /// past it, the runner takes no more until the sync in flight, if one is, has
    /// ended and the next has begun.
    pub max_batch_bytes: usize,
    /// Whether a sync's job runs on a thread of its own while the service goes on
    /// handling frames. Off, the runner runs it on the service's thread between
    /// `begin_sync` and `end_sync`, at the end of each batch, as before the sync
    /// thread existed.
    ///
    /// Off by default: on the second machine it made reads beside writers four to
    /// five times as fast, but the writes beside them slower, below the bar of
    /// `docs/sync-thread-plan.md`, section 13 (its step 4 notes have the numbers).
    pub sync_thread: bool,
    /// Where the runner adds up what it does, if anywhere.
    pub stats: Option<RunStats>,
}

impl RunSettings {
    /// Ticks every `tick_interval`, batches of up to 256 frames and 8 MiB, no sync
    /// thread, and no counters.
    pub fn new(tick_interval: Duration) -> Self {
        Self {
            tick_interval,
            max_batch: 256,
            max_batch_bytes: 8 << 20,
            sync_thread: false,
            stats: None,
        }
    }
}

/// Runs `service` on `endpoint` until the endpoint is closed, or until a sync fails,
/// which returns the error.
///
/// Each turn it waits for a frame, for the next tick, or (with `sync_thread` on) for the
/// sync thread to finish a job, takes the frames already waiting up to the batch's
/// bounds, and hands them to
/// the service one at a time, sending each handler's immediate messages as it returns
/// and keeping its held ones. If a tick is then due, it first takes and handles the
/// frames that arrived meanwhile, still within the bounds, so that a service that was
/// slow sees what is waiting for it before it notices the time. Then it ticks. A sync
/// that ends, after any frame or at the end of the batch, sends the held messages it
/// covers. When the batch ends with no sync in flight, a sync begins. With
/// `sync_thread` off its job runs and it ends there and then; with it on, syncs run
/// back to back under load, each covering what arrived during the one before.
///
/// A failed sync sends no held message, those of frames handled after it began
/// included. A closed endpoint first waits for the sync in flight and ends it, then,
/// if frames were handled meanwhile, syncs once more on this thread, so a clean stop
/// leaves every append durable and every held message sent. With `sync_thread` on,
/// the sync thread is started at the first job that names a file, and is joined
/// before this returns.
pub fn run<S: Service + ?Sized, E: Endpoint + ?Sized>(
    service: &mut S,
    endpoint: &E,
    settings: &RunSettings,
) -> io::Result<()> {
    let uncounted = RunStats::new();
    let mut runner = Runner {
        service,
        endpoint,
        stats: settings.stats.as_ref().unwrap_or(&uncounted),
        out: Outbox::new(),
        held: HeldQueue::new(),
        syncs: Syncs {
            use_thread: settings.sync_thread,
            waker: endpoint.waker(),
            thread: None,
            in_flight: None,
            since_begin: 0,
        },
        handled_since_begin: false,
        ended: 0,
    };
    runner.run(settings)
}

/// The runner's state while it runs one service.
struct Runner<'a, S: ?Sized, E: ?Sized> {
    service: &'a mut S,
    endpoint: &'a E,
    stats: &'a RunStats,
    out: Outbox,
    /// Each held message, with when its handler returned.
    held: HeldQueue<(Instant, Outgoing)>,
    syncs: Syncs,
    /// Whether a frame or a tick was handled since the last sync began.
    handled_since_begin: bool,
    /// How many syncs have ended through the sync thread.
    ended: u64,
}

impl<S: Service + ?Sized, E: Endpoint + ?Sized> Runner<'_, S, E> {
    fn run(&mut self, settings: &RunSettings) -> io::Result<()> {
        let tick_interval = settings.tick_interval.max(Duration::from_millis(1));
        let mut batch = Batch::new(settings);
        let mut next_tick = self.endpoint.now();
        loop {
            if batch.carried.is_none() {
                let now = self.endpoint.now();
                let wait = if now < next_tick {
                    next_tick.since(now)
                } else {
                    Duration::ZERO
                };
                // Returns early, with nothing, when the sync thread finishes a job.
                match self.endpoint.recv(wait) {
                    Some(frame) => batch.carried = Some(frame),
                    None if self.endpoint.is_closed() => return self.close(),
                    None => {}
                }
            }
            let started = Instant::now();
            let ended_before = self.ended;
            // Time spent waiting at the byte bound, which is not busy.
            let mut waited = Duration::ZERO;
            batch.start();
            loop {
                let frames = batch.fill(self.endpoint, self.syncs.since_begin);
                let any = !frames.is_empty();
                for (sender, frame) in frames {
                    self.handle(sender, &frame);
                    self.end_if_done()?;
                }
                if batch.held_back {
                    // At the byte bound: no more frames until the sync in flight, if
                    // one is, has ended and the next has begun, at the end of this
                    // batch.
                    if self.syncs.in_flight.is_some() {
                        let waiting = Instant::now();
                        let done = self.syncs.wait();
                        let w = waiting.elapsed();
                        self.stats.record_bound_wait(w);
                        waited += w;
                        self.end(done)?;
                    }
                    break;
                }
                if !any || self.endpoint.now() < next_tick {
                    break;
                }
            }
            let now = self.endpoint.now();
            let ticked = now >= next_tick;
            if ticked {
                let ticking = Instant::now();
                self.service.tick(now, &mut self.out);
                let took = ticking.elapsed();
                let sent = self.send_out();
                self.stats.record_tick(took, sent);
                next_tick = now.after(tick_interval);
            }
            self.end_if_done()?;
            if batch.frames == 0 && !ticked && self.ended == ended_before {
                // Woken for a job whose end a poll had already taken: nothing happened.
                continue;
            }
            if self.syncs.in_flight.is_none() {
                self.begin()?;
            }
            self.stats
                .record_batch(batch.frames, started.elapsed().saturating_sub(waited));
        }
    }

    /// Hands one frame to the service and sends or keeps what it produced.
    fn handle(&mut self, sender: NodeId, frame: &[u8]) {
        let handling = Instant::now();
        deliver(
            &mut *self.service,
            sender,
            frame,
            self.endpoint.now(),
            &mut self.out,
        );
        let handled = handling.elapsed();
        let sent = self.send_out();
        let during_sync = self.syncs.handled(frame.len());
        // The kind byte follows the version byte in the header.
        self.stats
            .record_frame(frame.get(1).copied(), handled, sent, during_sync);
    }

    /// Sends the outbox's immediate messages and queues its held ones, after a
    /// handler or a tick. Returns how many immediate messages left.
    fn send_out(&mut self) -> usize {
        self.handled_since_begin = true;
        let immediate = self.out.take_immediate();
        let sent = immediate.len();
        send_all(self.endpoint, immediate);
        let returned = Instant::now();
        let unsynced = self.service.unsynced();
        let held = self.out.take().into_iter().map(|m| (returned, m));
        let early = self.held.produced(held, unsynced);
        self.release(early, false);
        sent
    }

    /// Sends held messages that may leave. `by_sync` when a sync's end released them.
    fn release(&mut self, messages: Vec<(Instant, Outgoing)>, by_sync: bool) {
        if messages.is_empty() && !by_sync {
            return;
        }
        let mut waits = Vec::with_capacity(messages.len());
        for (returned, m) in messages {
            waits.push(returned.elapsed());
            self.endpoint.send(
                m.to,
                encode_frame(m.request_id, self.endpoint.id(), &m.message),
            );
        }
        self.stats.record_release(&waits, by_sync);
    }

    /// Begins a sync. One that the service does on the spot, or whose job names no
    /// file or may not go to the sync thread, also ends here.
    fn begin(&mut self) -> io::Result<()> {
        self.handled_since_begin = false;
        self.syncs.since_begin = 0;
        let unsynced = self.service.unsynced();
        let beginning = Instant::now();
        let job = match self.service.begin_sync() {
            Ok(job) => job,
            Err(err) => {
                self.held.failed();
                return Err(err);
            }
        };
        let Some(job) = job else {
            // Nothing left to sync, or the service synced it all just now.
            if unsynced {
                self.stats.record_sync(beginning.elapsed());
            }
            let released = self.held.began_nothing();
            self.release(released, true);
            return Ok(());
        };
        let released = self.held.began();
        self.release(released, false);
        if job.is_empty() || !self.syncs.use_thread {
            let running = Instant::now();
            let done = job.run();
            self.stats.record_sync(running.elapsed());
            return self.finish(done);
        }
        if let Err(err) = self.syncs.start(job) {
            self.held.failed();
            return Err(err);
        }
        Ok(())
    }

    /// Ends the sync in flight if its job is done.
    fn end_if_done(&mut self) -> io::Result<()> {
        match self.syncs.poll() {
            Some(done) => self.end(done),
            None => Ok(()),
        }
    }

    /// Ends the sync in flight with what the sync thread reported.
    fn end(&mut self, done: io::Result<(SyncDone, Duration)>) -> io::Result<()> {
        let began = self.syncs.in_flight.take().expect("a sync in flight").began;
        self.ended += 1;
        let (done, took) = match done {
            Ok(done) => done,
            Err(err) => {
                self.held.failed();
                return Err(err);
            }
        };
        self.stats.record_sync(took);
        self.stats.record_in_flight(began.elapsed());
        self.finish(done)
    }

    /// Hands the service what a job reported, and sends what its end releases.
    fn finish(&mut self, done: SyncDone) -> io::Result<()> {
        if let Err(err) = self.service.end_sync(done) {
            self.held.failed();
            return Err(err);
        }
        let released = self.held.ended();
        self.release(released, true);
        Ok(())
    }

    /// The endpoint is closed: ends the sync in flight, and syncs on this thread what
    /// was handled during it.
    fn close(&mut self) -> io::Result<()> {
        if self.syncs.in_flight.is_some() {
            let done = self.syncs.wait();
            self.end(done)?;
        }
        if self.handled_since_begin {
            self.syncs.use_thread = false;
            self.begin()?;
        }
        Ok(())
    }
}

/// The sync in flight, and the thread its job runs on.
struct Syncs {
    use_thread: bool,
    waker: Waker,
    /// Started at the first job that goes to it.
    thread: Option<SyncThread>,
    in_flight: Option<InFlight>,
    /// The bytes of frames handled since the last sync began: what the next sync
    /// will cover.
    since_begin: usize,
}

struct InFlight {
    began: Instant,
}

impl Syncs {
    /// Counts a frame of `len` bytes handled. Returns whether a sync was in flight.
    fn handled(&mut self, len: usize) -> bool {
        self.since_begin += len;
        self.in_flight.is_some()
    }

    fn start(&mut self, job: SyncJob) -> io::Result<()> {
        if self.thread.is_none() {
            self.thread = Some(SyncThread::start(self.waker.clone())?);
        }
        let thread = self.thread.as_ref().expect("started above");
        let jobs = thread.jobs.as_ref().expect("open until dropped");
        jobs.send(job).map_err(|_| thread_gone())?;
        self.in_flight = Some(InFlight {
            began: Instant::now(),
        });
        Ok(())
    }

    /// What the job in flight reported, if it is done.
    fn poll(&self) -> Option<io::Result<(SyncDone, Duration)>> {
        self.in_flight.as_ref()?;
        match self.thread.as_ref()?.results.try_recv() {
            Ok(done) => Some(Ok(done)),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(thread_gone())),
        }
    }

    /// Waits for the job in flight.
    fn wait(&self) -> io::Result<(SyncDone, Duration)> {
        let thread = self.thread.as_ref().expect("a sync in flight");
        thread.results.recv().map_err(|_| thread_gone())
    }
}

fn thread_gone() -> io::Error {
    io::Error::other("the sync thread stopped")
}

/// A thread that runs sync jobs, one at a time, and wakes the runner after each.
/// Dropping it ends the thread and waits for it.
struct SyncThread {
    jobs: Option<Sender<SyncJob>>,
    /// Each job's report, with how long the job took.
    results: Receiver<(SyncDone, Duration)>,
    handle: Option<JoinHandle<()>>,
}

impl SyncThread {
    fn start(waker: Waker) -> io::Result<Self> {
        let (jobs, job_queue) = channel::<SyncJob>();
        let (report, results) = channel();
        let handle = std::thread::Builder::new()
            .name("sync".to_string())
            .spawn(move || {
                // A panic wakes the runner too, which then finds the thread gone.
                let reporter = Reporter {
                    report: Some(report),
                    waker: waker.clone(),
                };
                for job in job_queue {
                    let running = Instant::now();
                    let done = job.run();
                    if !reporter.send((done, running.elapsed())) {
                        break;
                    }
                    waker.wake();
                }
            })?;
        Ok(Self {
            jobs: Some(jobs),
            results,
            handle: Some(handle),
        })
    }
}

impl Drop for SyncThread {
    fn drop(&mut self) {
        // Closing the queue ends the thread's loop.
        self.jobs.take();
        if let Some(handle) = self.handle.take() {
            // A panic in it has already been reported as a failed sync.
            let _ = handle.join();
        }
    }
}

/// The sync thread's sender of results. If the thread panics, it closes the channel
/// and then wakes the runner, which so finds the thread gone at once.
struct Reporter {
    report: Option<Sender<(SyncDone, Duration)>>,
    waker: Waker,
}

impl Reporter {
    /// Sends a job's report. Returns whether the runner is still there to take it.
    fn send(&self, done: (SyncDone, Duration)) -> bool {
        self.report.as_ref().is_some_and(|r| r.send(done).is_ok())
    }
}

impl Drop for Reporter {
    fn drop(&mut self) {
        // Closed first: the fields would be dropped only after this returns.
        self.report.take();
        if std::thread::panicking() {
            self.waker.wake();
        }
    }
}

/// The frames of one batch, taken within its bounds.
struct Batch {
    max_frames: usize,
    max_bytes: usize,
    /// A frame taken from the endpoint that did not fit in the batch it was taken
    /// for. It starts the next one.
    carried: Option<(NodeId, Vec<u8>)>,
    frames: usize,
    bytes: usize,
    /// The carried frame did not fit within the bytes one sync may cover.
    held_back: bool,
}

impl Batch {
    fn new(settings: &RunSettings) -> Self {
        Self {
            max_frames: settings.max_batch.max(1),
            max_bytes: settings.max_batch_bytes,
            carried: None,
            frames: 0,
            bytes: 0,
            held_back: false,
        }
    }

    fn start(&mut self) {
        self.frames = 0;
        self.bytes = 0;
        self.held_back = false;
    }

    /// Takes the carried frame and then the frames already waiting, while they fit.
    /// The first frame of a batch always fits the batch. With `since_begin` bytes of
    /// frames handled since the last sync began, all of which the next sync covers, a
    /// frame also fits only if it keeps them within the bound, or is the first since
    /// that sync began.
    fn fill<E: Endpoint + ?Sized>(
        &mut self,
        endpoint: &E,
        since_begin: usize,
    ) -> Vec<(NodeId, Vec<u8>)> {
        let mut taken = Vec::new();
        let mut taken_bytes = 0;
        while self.frames < self.max_frames {
            let frame = match self.carried.take() {
                Some(frame) => frame,
                None => match endpoint.recv(Duration::ZERO) {
                    Some(frame) => frame,
                    None => break,
                },
            };
            let len = frame.1.len();
            if self.frames > 0 && self.bytes + len > self.max_bytes {
                self.carried = Some(frame);
                break;
            }
            let covered = since_begin + taken_bytes;
            if covered > 0 && covered + len > self.max_bytes {
                self.carried = Some(frame);
                self.held_back = true;
                break;
            }
            self.frames += 1;
            self.bytes += len;
            taken_bytes += len;
            taken.push(frame);
        }
        taken
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Answers every ping and counts its ticks.
    #[derive(Debug, Default)]
    pub(crate) struct Echo {
        pub(crate) pings: u64,
        pub(crate) ticks: u64,
    }

    impl Service for Echo {
        fn handle(&mut self, envelope: Envelope, _now: Time, out: &mut Outbox) {
            if let Message::Ping { token } = envelope.message {
                self.pings += 1;
                out.reply(&envelope, Message::Pong { token });
            }
        }

        fn tick(&mut self, _now: Time, _out: &mut Outbox) {
            self.ticks += 1;
        }
    }

    #[test]
    fn deliver_drops_bad_frames_and_forged_senders() {
        let mut echo = Echo::default();
        let mut out = Outbox::new();
        let ping = encode_frame(5, NodeId(9), &Message::Ping { token: 1 });

        deliver(
            &mut echo,
            NodeId(9),
            &ping[..ping.len() - 1],
            Time(0),
            &mut out,
        );
        deliver(&mut echo, NodeId(8), &ping, Time(0), &mut out);
        assert!(out.is_empty());

        deliver(&mut echo, NodeId(9), &ping, Time(0), &mut out);
        assert_eq!(
            out.take(),
            vec![Outgoing {
                to: NodeId(9),
                request_id: 5,
                message: Message::Pong { token: 1 },
            }]
        );
    }
}
