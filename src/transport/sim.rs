//! A simulated network for tests: every service runs inside the simulation, and a
//! seeded generator decides each frame's latency and whether it is dropped or
//! duplicated. The network owns the clock, which moves only when a thread waits.
//!
//! A thread's [`recv`](Endpoint::recv) steps the simulation, delivering frames and
//! running ticks in time order, until a frame for that endpoint arrives or its timeout
//! passes. The same seed gives the same run.
//!
//! # Hosted threads
//!
//! # Crashes
//!
//! A service started with [`add_restartable`](SimNetwork::add_restartable) can be
//! crashed by the simulation, at a seeded rate. A crash happens inside a step, after
//! the delivery or tick and before the sync, since a crash between steps could never
//! lose anything: every step ends with a sync. The immediate messages have left, the
//! held ones are dropped, and the service is dropped. Then either the power is lost,
//! and each of the service's append-only files is cut at a random point between its
//! synced length and its length, or only the process crashed, and the files are left
//! as they are. The service is then opened again from its files.
//!
//! A test can also plan a crash with [`crash_on`](SimNetwork::crash_on): the service
//! crashes in the first step that delivers it a message the test picks and leaves
//! one of its files with bytes not yet synced. A planned power loss cuts every file
//! back to exactly its synced length.
//!
//! The network can also host real threads, for code that blocks, such as a merge
//! worker. Exactly one thread runs at a time: the one holding the *turn*. The test's
//! own thread holds it first. The turn changes hands only inside `recv` and
//! [`run_for`](SimNetwork::run_for): a thread that waits steps the simulation, and
//! after each step, if a waiting thread has a frame or has reached its deadline, the
//! turn goes to it. With several ready, the one with the earliest event goes first,
//! then the lowest address. So a run is still decided by its seed alone, and a test
//! that starts no hosted thread runs exactly as it did before threads existed.
//!
//! # Stalls
//!
//! A thread that holds the turn and never waits again stops the whole run: no other
//! thread can ever run, and no simulated time passes, so nothing times out. A thread
//! blocked outside the simulator does that, and so does a stopped thread in a loop
//! that only simulated time ends, since each of its waits ends at once with the clock
//! where it was. The threads waiting for the turn watch for it in real time. Once the
//! simulation has not moved for the *stall limit* (a minute, unless
//! [`set_stall_limit`](SimNetwork::set_stall_limit) changes it), the thread holding
//! the turn is suspected: if it goes on calling the simulator without waiting, it
//! panics inside such a call, with a report of every thread and its own stack. If it
//! calls nothing for a quarter of the limit more, and it is a hosted thread, the
//! report is raised on the test's thread instead, without a stack. Either way the test
//! fails instead of hanging. A stall of the test's own thread that calls nothing is
//! not reported: it cannot be told from a test that has ended.

use std::any::Any;
use std::backtrace::Backtrace;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::panic::{self, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::Duration;

use super::Endpoint;
use crate::service::{self, Outbox, Outgoing, Service};
use crate::test_support::Rng;
use crate::wire::{NodeId, Time, encode_frame, millis};

/// How the simulated network behaves.
#[derive(Debug, Clone)]
pub(crate) struct SimConfig {
    pub(crate) seed: u64,
    /// Each frame takes from `min_latency` to `max_latency`, chosen at random. Frames
    /// with different latencies arrive out of order.
    pub(crate) min_latency: Duration,
    pub(crate) max_latency: Duration,
    /// Drops a frame with odds of one in this many. 0 drops none.
    pub(crate) drop_one_in: u64,
    /// Delivers a frame twice with odds of one in this many. 0 duplicates none.
    pub(crate) duplicate_one_in: u64,
    /// After each delivery or tick to a restartable service, crashes it with odds of
    /// one in this many, a power loss or a process crash with even odds. 0 crashes
    /// none, and draws nothing from the seed.
    pub(crate) crash_one_in: u64,
}

impl Default for SimConfig {
    /// A network that loses nothing, with 1 ms latency, so frames arrive in order.
    fn default() -> Self {
        Self {
            seed: 0,
            min_latency: Duration::from_millis(1),
            max_latency: Duration::from_millis(1),
            drop_one_in: 0,
            duplicate_one_in: 0,
            crash_one_in: 0,
        }
    }
}

impl SimConfig {
    /// A network that drops, duplicates, delays and reorders frames.
    pub(crate) fn faulty(seed: u64) -> Self {
        Self {
            seed,
            min_latency: Duration::from_millis(1),
            max_latency: Duration::from_millis(6),
            drop_one_in: 40,
            duplicate_one_in: 30,
            crash_one_in: 0,
        }
    }

    /// [`faulty`](Self::faulty), with services crashing too.
    pub(crate) fn crashing(seed: u64, crash_one_in: u64) -> Self {
        Self {
            crash_one_in,
            ..Self::faulty(seed)
        }
    }
}

/// What a hosted thread runs. It is given two fresh endpoints.
pub(crate) type ThreadBody = Box<dyn FnOnce(SimEndpoint, SimEndpoint) + Send>;

/// The key of the thread that is not hosted: the test's own.
const MAIN: u64 = 0;

/// The first address given to a hosted thread's endpoints, far above the addresses
/// tests choose.
const FIRST_HOSTED_ADDRESS: u64 = 1 << 32;

/// How long, in real time, the simulation may stand still with the turn held before
/// the run counts as stalled. Far above any stretch a thread runs without waiting.
const STALL_LIMIT: Duration = Duration::from_secs(60);

/// How many times in a stall limit a thread waiting for the turn looks at whether the
/// simulation has moved. A stall is that many looks in a row that found it had not,
/// so one long pause of the whole process, under a debugger for one, is not a stall.
const STALL_LOOKS: u32 = 4;

/// How many calls a suspected thread may make without waiting before it counts as
/// looping.
const SPIN_CALLS: u32 = 1000;

struct Node {
    service: Box<dyn Service + Send>,
    tick_interval: Duration,
    next_tick: Time,
    /// How to start the service again after a crash, if it may crash.
    restart: Option<Restart>,
}

/// Opens a service from its files.
type Open = Box<dyn Fn() -> Box<dyn Service + Send> + Send>;

/// How a planned crash takes a service down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Crash {
    /// Every file of the service is cut back to its synced length.
    PowerLoss,
    /// The files are left as they are, unsynced tails included.
    Process,
}

/// What a planned crash waits for.
type When = Box<dyn Fn(&crate::wire::Message) -> bool + Send>;

/// How a crash cuts the files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cut {
    /// Each file at a random point between its synced length and its length.
    Random,
    /// Each file at its synced length.
    ToSynced,
    /// No file: only the process crashed.
    Nothing,
}

struct Restart {
    /// The directory that holds the service's files.
    dir: PathBuf,
    open: Open,
}

struct Flight {
    at: Time,
    /// Breaks ties between frames due at the same time, in the order they were sent.
    seq: u64,
    from: NodeId,
    to: NodeId,
    frame: Vec<u8>,
}

/// What a thread is doing, as the scheduler sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    /// It holds the turn.
    Running,
    /// In `recv` on `endpoint`, or in `run_for` with no endpoint, until `deadline`.
    /// `timed_out` once the simulation has nothing left to do before the deadline.
    Recv {
        endpoint: Option<NodeId>,
        deadline: Time,
        timed_out: bool,
    },
    /// Started and not yet given the turn.
    Starting { since: Time },
    /// Waiting for the hosted thread with this key to finish.
    Join(u64),
    /// Finished.
    Done,
}

struct Hosted {
    os: ThreadId,
    endpoints: [NodeId; 2],
    handle: Option<JoinHandle<()>>,
    /// Stopped: to this thread every endpoint is closed, not only its own two.
    stopped: bool,
    /// Who started it, for a stall's report.
    label: String,
}

struct State {
    config: SimConfig,
    rng: Rng,
    now: Time,
    services: BTreeMap<NodeId, Node>,
    /// Each endpoint's frames, with the time each arrived.
    inboxes: BTreeMap<NodeId, VecDeque<(Time, NodeId, Vec<u8>)>>,
    /// Endpoints of stopped threads. Frames to them are lost.
    closed: BTreeSet<NodeId>,
    flights: Vec<Flight>,
    next_seq: u64,
    link_delay: HashMap<(NodeId, NodeId), Duration>,
    stats: SimStats,
    /// Hosted threads by key, from 1 in the order they started.
    threads: BTreeMap<u64, Hosted>,
    /// What each thread is doing, the test's own included.
    waits: BTreeMap<u64, Wait>,
    /// The thread that may run.
    turn: u64,
    /// What each thread waiting for the turn waits on, so that handing the turn on
    /// wakes only the thread it goes to.
    wakers: BTreeMap<u64, Arc<Condvar>>,
    next_thread: u64,
    /// A panic in a hosted thread, to raise again on the test's thread.
    panic: Option<Box<dyn Any + Send>>,
    /// Crashes tests have planned, in the order they were planned, for each service.
    planned: BTreeMap<NodeId, VecDeque<(Crash, When)>>,
    /// Counts every time the simulation moves: a thread waits, a step runs, the turn
    /// changes hands or a thread ends. The threads waiting for the turn watch it.
    progress: u64,
    stall_limit: Duration,
    /// The thread that held the turn while the simulation stood still for the stall
    /// limit, with the calls it has made since without waiting.
    suspect: Option<(u64, u32)>,
    /// The report of a stall, to raise on the test's thread.
    stall: Option<String>,
    /// The service that ran last, which a thread started through a [`SimHost`] is
    /// labelled with.
    acting: Option<NodeId>,
}

/// Counts of what happened to frames.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SimStats {
    pub(crate) sent: u64,
    pub(crate) dropped: u64,
    pub(crate) duplicated: u64,
    pub(crate) delivered: u64,
    /// Crashes that cut the unsynced tails of the service's files.
    pub(crate) power_losses: u64,
    /// Crashes that left the files as they were.
    pub(crate) process_crashes: u64,
}

/// A request a service makes through a [`SimHost`], carried out when the step that
/// made it ends.
enum Request {
    Start {
        endpoints: [NodeId; 2],
        body: ThreadBody,
    },
    Stop(NodeId),
}

struct Shared {
    state: Mutex<State>,
    /// Not behind `state`, which is locked while a service runs.
    requests: Mutex<Vec<Request>>,
    next_address: AtomicU64,
}

/// A simulated network. Cloning shares it.
#[derive(Clone)]
pub(crate) struct SimNetwork(Arc<Shared>);

/// Locks a mutex, even one a panicking thread held: the simulation's state stays
/// consistent between steps, and the panic is raised on the test's thread anyway.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl SimNetwork {
    pub(crate) fn new(config: SimConfig) -> Self {
        Self(Arc::new(Shared {
            state: Mutex::new(State {
                rng: Rng::new(config.seed),
                config,
                now: Time(0),
                services: BTreeMap::new(),
                inboxes: BTreeMap::new(),
                closed: BTreeSet::new(),
                flights: Vec::new(),
                next_seq: 0,
                link_delay: HashMap::new(),
                stats: SimStats::default(),
                threads: BTreeMap::new(),
                waits: BTreeMap::from([(MAIN, Wait::Running)]),
                turn: MAIN,
                wakers: BTreeMap::new(),
                next_thread: 1,
                panic: None,
                planned: BTreeMap::new(),
                progress: 0,
                stall_limit: STALL_LIMIT,
                suspect: None,
                stall: None,
                acting: None,
            }),
            requests: Mutex::new(Vec::new()),
            next_address: AtomicU64::new(FIRST_HOSTED_ADDRESS),
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.0.state)
    }

    /// Starts `service` at `id`, replacing any service there. It ticks at once, then
    /// every `tick_interval`.
    pub(crate) fn add_service(
        &self,
        id: NodeId,
        service: impl Service + Send + 'static,
        tick_interval: Duration,
    ) {
        self.insert(id, Box::new(service), tick_interval, None);
    }

    /// Starts the service that `open` opens from the files in `dir`, replacing any
    /// service at `id`. The simulation may crash it (see the module's documentation),
    /// and then calls `open` again.
    pub(crate) fn add_restartable(
        &self,
        id: NodeId,
        tick_interval: Duration,
        dir: PathBuf,
        open: impl Fn() -> Box<dyn Service + Send> + Send + 'static,
    ) {
        let service = open();
        let restart = Restart {
            dir,
            open: Box::new(open),
        };
        self.insert(id, service, tick_interval, Some(restart));
    }

    fn insert(
        &self,
        id: NodeId,
        service: Box<dyn Service + Send>,
        tick_interval: Duration,
        restart: Option<Restart>,
    ) {
        let mut state = self.lock();
        state.acting = Some(id);
        let next_tick = state.now;
        let old = state.services.insert(
            id,
            Node {
                service,
                tick_interval: tick_interval.max(Duration::from_millis(1)),
                next_tick,
                restart,
            },
        );
        drop(old);
        self.carry_out_requests(&mut state);
    }

    /// Stops the service at `id`. Frames that reach it while it is stopped are lost.
    pub(crate) fn stop(&self, id: NodeId) -> bool {
        let mut state = self.lock();
        state.acting = Some(id);
        let old = state.services.remove(&id);
        let stopped = old.is_some();
        // Dropping a service may stop threads it started.
        drop(old);
        self.carry_out_requests(&mut state);
        stopped
    }

    /// Closes the client endpoint at `id`: frames sent to it from now on are lost, and
    /// an endpoint still at `id` acts closed. [`endpoint`](Self::endpoint) opens it
    /// again.
    pub(crate) fn close(&self, id: NodeId) {
        let mut state = self.lock();
        state.inboxes.remove(&id);
        state.closed.insert(id);
    }

    /// Connects a client at `id`.
    pub(crate) fn endpoint(&self, id: NodeId) -> SimEndpoint {
        let mut state = self.lock();
        state.closed.remove(&id);
        state.inboxes.entry(id).or_default();
        SimEndpoint {
            id,
            network: self.clone(),
        }
    }

    pub(crate) fn now(&self) -> Time {
        self.unwaited(self.lock()).now
    }

    /// Sets how long, in real time, the simulation may stand still with the turn held
    /// before the run counts as stalled (see the module's documentation).
    pub(crate) fn set_stall_limit(&self, limit: Duration) {
        self.lock().stall_limit = limit;
    }

    pub(crate) fn stats(&self) -> SimStats {
        self.lock().stats
    }

    /// Runs the network for `d`. Hosted threads run as their frames and deadlines
    /// come.
    pub(crate) fn run_for(&self, d: Duration) {
        let state = self.lock();
        let deadline = state.now.after(d);
        let me = state.me();
        let wait = Wait::Recv {
            endpoint: None,
            deadline,
            timed_out: false,
        };
        // The wait ends once nothing is due before the deadline, with the clock moved
        // to it; a stopped thread's wait ends at once, and the clock stays.
        drop(self.wait(state, me, wait));
    }

    /// Plans a crash of the restartable service at `id`: in the first step that
    /// delivers it a message `when` accepts and leaves one of its files with bytes
    /// not yet synced, after its handler and before its sync. Crashes planned for one
    /// service happen in the order they were planned.
    pub(crate) fn crash_on(
        &self,
        id: NodeId,
        crash: Crash,
        when: impl Fn(&crate::wire::Message) -> bool + Send + 'static,
    ) {
        let mut state = self.lock();
        state
            .planned
            .entry(id)
            .or_default()
            .push_back((crash, Box::new(when)));
    }

    /// How many planned crashes have not happened yet.
    pub(crate) fn planned_crashes(&self) -> usize {
        self.lock().planned.values().map(VecDeque::len).sum()
    }

    /// Adds `extra` to the latency of every frame from `from` to `to`.
    pub(crate) fn set_link_delay(&self, from: NodeId, to: NodeId, extra: Duration) {
        self.lock().link_delay.insert((from, to), extra);
    }

    /// Starts a hosted thread running `body`, which is given two fresh endpoints, and
    /// returns the address of the first. The thread first runs when the caller next
    /// waits.
    pub(crate) fn start_thread(
        &self,
        body: impl FnOnce(SimEndpoint, SimEndpoint) + Send + 'static,
    ) -> NodeId {
        let endpoints = self.0.addresses();
        let mut state = self.lock();
        let label = "started by the test".to_string();
        self.spawn(&mut state, endpoints, Box::new(body), label);
        endpoints[0]
    }

    /// Closes the endpoints of the hosted thread whose first address is `id`, hands it
    /// the turn and waits until it has finished. From then on every endpoint acts
    /// closed to it, its own and any other it uses, so its waits end at once. Called
    /// by the thread itself, it only closes: the thread finishes when its body returns.
    pub(crate) fn stop_thread(&self, id: NodeId) {
        let mut state = self.lock();
        let Some(key) = state.thread_at(id) else {
            return;
        };
        state.close_thread(key);
        if key == state.me() {
            return;
        }
        if state.waits.get(&key) != Some(&Wait::Done) {
            let me = state.me();
            state = self.wait(state, me, Wait::Join(key)).0;
        }
        let handle = state.threads.get_mut(&key).and_then(|t| t.handle.take());
        drop(state);
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    /// Whether the hosted thread whose first address is `id` has finished.
    pub(crate) fn thread_finished(&self, id: NodeId) -> bool {
        let state = self.lock();
        state
            .thread_at(id)
            .is_some_and(|key| state.waits.get(&key) == Some(&Wait::Done))
    }

    /// Stops every hosted thread. While the test's thread is panicking, it only closes
    /// their endpoints: waiting could raise a second panic.
    pub(crate) fn shutdown(&self) {
        if thread::panicking() {
            let mut state = self.lock();
            let keys: Vec<u64> = state.threads.keys().copied().collect();
            for key in keys {
                state.close_thread(key);
            }
            return;
        }
        loop {
            let next = {
                let state = self.lock();
                state
                    .threads
                    .iter()
                    .find(|(key, _)| state.waits.get(key) != Some(&Wait::Done))
                    .map(|(_, t)| t.endpoints[0])
            };
            match next {
                Some(id) => self.stop_thread(id),
                None => break,
            }
        }
        let handles: Vec<JoinHandle<()>> = self
            .lock()
            .threads
            .values_mut()
            .filter_map(|t| t.handle.take())
            .collect();
        for handle in handles {
            let _ = handle.join();
        }
    }

    /// A handle that services use to start and stop threads.
    pub(crate) fn host(&self) -> SimHost {
        SimHost(Arc::downgrade(&self.0))
    }

    /// Starts a hosted thread at `endpoints`. `label` says who started it.
    fn spawn(&self, state: &mut State, endpoints: [NodeId; 2], body: ThreadBody, label: String) {
        for id in endpoints {
            state.closed.remove(&id);
            state.inboxes.entry(id).or_default();
        }
        let key = state.next_thread;
        state.next_thread += 1;
        let [a, b] = endpoints.map(|id| SimEndpoint {
            id,
            network: self.clone(),
        });
        let network = self.clone();
        let handle = thread::Builder::new()
            .name(format!("sim-{}", endpoints[0].0))
            .spawn(move || {
                let state = network.lock();
                let mut state = network.wait_for_turn(state, key);
                state.waits.insert(key, Wait::Running);
                drop(state);
                let result = panic::catch_unwind(AssertUnwindSafe(move || body(a, b)));
                network.finish(key, result.err());
            })
            .expect("start a hosted thread");
        state.threads.insert(
            key,
            Hosted {
                os: handle.thread().id(),
                endpoints,
                handle: Some(handle),
                stopped: false,
                label,
            },
        );
        let since = state.now;
        state.waits.insert(key, Wait::Starting { since });
    }

    /// Carries out the requests services made through a [`SimHost`].
    fn carry_out_requests(&self, state: &mut State) {
        loop {
            let requests = std::mem::take(&mut *lock(&self.0.requests));
            if requests.is_empty() {
                return;
            }
            for request in requests {
                match request {
                    Request::Start { endpoints, body } => {
                        let label = match state.acting {
                            Some(id) => format!("a worker of the service at {id}"),
                            None => "a worker of a service".to_string(),
                        };
                        self.spawn(state, endpoints, body, label);
                    }
                    Request::Stop(id) => {
                        if let Some(key) = state.thread_at(id) {
                            state.close_thread(key);
                        }
                    }
                }
            }
        }
    }

    /// Blocks until the turn is `me`'s, watching in real time for a stall (see the
    /// module's documentation).
    fn wait_for_turn<'a>(
        &'a self,
        mut state: MutexGuard<'a, State>,
        me: u64,
    ) -> MutexGuard<'a, State> {
        let mut seen = state.progress;
        // Looks in a row that found the simulation where it was.
        let mut still = 0;
        let waker = state.wakers.entry(me).or_default().clone();
        while state.turn != me {
            let look = (state.stall_limit / STALL_LOOKS).max(Duration::from_millis(1));
            let (guard, timeout) = waker
                .wait_timeout(state, look)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
            if !timeout.timed_out() {
                continue;
            }
            if state.progress != seen {
                seen = state.progress;
                still = 0;
                continue;
            }
            still += 1;
            if state.stood_still(still) {
                state.wake();
            }
        }
        state
    }

    /// Called with the lock by each call that returns without waiting. A suspected
    /// thread that makes many of them is looping: it panics here, on its own stack,
    /// with the stall's report.
    fn unwaited<'a>(&'a self, mut state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        let Some((key, calls)) = state.suspect else {
            return state;
        };
        if key != state.me() {
            return state;
        }
        if calls < SPIN_CALLS {
            state.suspect = Some((key, calls + 1));
            return state;
        }
        let report = state.stall_report(key);
        // The panic ends this thread, which moves the simulation on: the threads
        // watching must not report the stall as well while the stack is taken.
        state.moved();
        drop(state);
        panic!(
            "{report}it loops, calling the simulator without waiting, at:\n{}",
            Backtrace::force_capture()
        );
    }

    /// Records that `me`, which holds the turn, is waiting as `wait`, and steps the
    /// simulation and hands the turn round until `me` is the thread picked to run.
    /// Returns with the turn and with what `me` was waiting for.
    fn wait<'a>(
        &'a self,
        mut state: MutexGuard<'a, State>,
        me: u64,
        wait: Wait,
    ) -> (MutexGuard<'a, State>, Wait) {
        if state.is_stopped(me) && matches!(wait, Wait::Recv { .. }) {
            // It ends at once, and the clock stays: not a wait at all.
            state = self.unwaited(state);
        } else {
            state.moved();
        }
        state.waits.insert(me, wait);
        loop {
            if me == MAIN
                && let Some(report) = state.stall.take()
            {
                state.waits.insert(MAIN, Wait::Running);
                drop(state);
                panic!("{report}");
            }
            if me == MAIN
                && let Some(payload) = state.panic.take()
            {
                state.waits.insert(MAIN, Wait::Running);
                drop(state);
                panic::resume_unwind(payload);
            }
            match state.pick() {
                Some(key) if key == me => {
                    let waited = state.waits.insert(me, Wait::Running).expect("a wait");
                    return (state, waited);
                }
                Some(key) => {
                    state.turn = key;
                    state.moved();
                    state.wake();
                    state = self.wait_for_turn(state, me);
                }
                None => {
                    state.advance();
                    state.moved();
                    self.carry_out_requests(&mut state);
                }
            }
        }
    }

    /// Called by a hosted thread as it ends: hands the turn on, to the test's thread
    /// at once if it panicked. Handing it on can step the simulation, which runs
    /// services, and a panic there goes to the test's thread too: the guard stays
    /// outside the unwinding, so the turn is never lost with this thread.
    fn finish(&self, key: u64, panic: Option<Box<dyn Any + Send>>) {
        let mut state = self.lock();
        state.waits.insert(key, Wait::Done);
        state.wakers.remove(&key);
        state.moved();
        if state.turn != key {
            // The turn was taken from it as stalled, so it has none to hand on.
            return;
        }
        let panic = panic
            .or_else(|| panic::catch_unwind(AssertUnwindSafe(|| self.hand_on(&mut state))).err());
        if let Some(payload) = panic {
            state.panic.get_or_insert(payload);
            state.turn = MAIN;
            state.wake();
        }
    }

    /// Steps the simulation until a thread is ready, and gives it the turn.
    fn hand_on(&self, state: &mut State) {
        loop {
            if let Some(next) = state.pick() {
                state.turn = next;
                state.moved();
                state.wake();
                return;
            }
            state.advance();
            state.moved();
            self.carry_out_requests(state);
        }
    }
}

impl Shared {
    /// Two addresses no endpoint has used.
    fn addresses(&self) -> [NodeId; 2] {
        let first = self.next_address.fetch_add(2, Ordering::Relaxed);
        [NodeId(first), NodeId(first + 1)]
    }
}

/// Starts and stops hosted threads from inside a service. The service runs inside a
/// step, so nothing here waits: a request is carried out when the step ends.
#[derive(Clone)]
pub(crate) struct SimHost(Weak<Shared>);

impl SimHost {
    /// Asks for a hosted thread running `body`, and returns the address of its first
    /// endpoint.
    pub(crate) fn start(&self, body: ThreadBody) -> NodeId {
        let Some(shared) = self.0.upgrade() else {
            return NodeId(u64::MAX);
        };
        let endpoints = shared.addresses();
        lock(&shared.requests).push(Request::Start { endpoints, body });
        endpoints[0]
    }

    /// Asks for the hosted thread at `id` to be stopped. It finishes the next time it
    /// is given the turn.
    pub(crate) fn stop(&self, id: NodeId) {
        if let Some(shared) = self.0.upgrade() {
            lock(&shared.requests).push(Request::Stop(id));
        }
    }
}

impl crate::host::WorkerHost for SimHost {
    type Endpoint = SimEndpoint;

    fn start(&self, body: ThreadBody) -> NodeId {
        SimHost::start(self, body)
    }

    fn stop(&self, worker: NodeId) {
        SimHost::stop(self, worker);
    }
}

impl State {
    /// The key of the thread calling.
    fn me(&self) -> u64 {
        let id = thread::current().id();
        self.threads
            .iter()
            .find(|(_, t)| t.os == id)
            .map_or(MAIN, |(&key, _)| key)
    }

    /// The hosted thread whose first address is `id`.
    fn thread_at(&self, id: NodeId) -> Option<u64> {
        self.threads
            .iter()
            .find(|(_, t)| t.endpoints[0] == id)
            .map(|(&key, _)| key)
    }

    /// Stops the hosted thread with this key: closes its endpoints, and from now on
    /// every endpoint it uses acts closed to it.
    fn close_thread(&mut self, key: u64) {
        if let Some(thread) = self.threads.get_mut(&key) {
            thread.stopped = true;
            for id in thread.endpoints {
                self.inboxes.remove(&id);
                self.closed.insert(id);
            }
        }
    }

    /// Whether `endpoint` acts closed to the thread calling: it is closed, or the
    /// thread has been stopped.
    fn closed_to_me(&self, endpoint: NodeId) -> bool {
        self.closed.contains(&endpoint) || self.is_stopped(self.me())
    }

    fn is_stopped(&self, key: u64) -> bool {
        self.threads.get(&key).is_some_and(|t| t.stopped)
    }

    /// Wakes the thread the turn is with, if it waits for it.
    fn wake(&self) {
        if let Some(waker) = self.wakers.get(&self.turn) {
            waker.notify_one();
        }
    }

    /// Records that the simulation moved, which clears any suspicion of a stall.
    fn moved(&mut self) {
        self.progress += 1;
        self.suspect = None;
    }

    /// Called by a thread waiting for the turn that has looked `still` times in a row
    /// and found the simulation where it was. After a stall limit of that, the thread
    /// holding the turn is suspected, so that it reports itself if it is looping. If
    /// it has not by the next look, it is blocked outside the simulator: if it is a
    /// hosted thread, it is stopped and the report goes to the test's thread, which
    /// is given the turn. True if the turn changed.
    fn stood_still(&mut self, still: u32) -> bool {
        let holder = self.turn;
        if still < STALL_LOOKS {
            return false;
        }
        if still == STALL_LOOKS {
            if self.suspect.is_none() {
                self.suspect = Some((holder, 0));
            }
            return false;
        }
        if holder == MAIN || self.stall.is_some() {
            return false;
        }
        self.stall = Some(self.stall_report(holder));
        self.close_thread(holder);
        self.turn = MAIN;
        self.moved();
        true
    }

    /// What a stall's report calls the thread with this key.
    fn thread_name(&self, key: u64) -> String {
        match self.threads.get(&key) {
            Some(thread) => format!("thread {key} at {} ({})", thread.endpoints[0], thread.label),
            None => "the test's thread".to_string(),
        }
    }

    /// The report of a stall with `holder` holding the turn: every thread, what it
    /// waits for, and whether it was stopped.
    fn stall_report(&self, holder: u64) -> String {
        let mut report = format!(
            "the simulation has stalled: {} has held the turn for {:?} of real time \
             without waiting in the simulator, at {} ms of simulated time\n",
            self.thread_name(holder),
            self.stall_limit,
            self.now.0
        );
        for (&key, wait) in &self.waits {
            let thread = self.threads.get(&key);
            let stopped = if thread.is_some_and(|t| t.stopped) {
                ", stopped"
            } else {
                ""
            };
            let ended = thread
                .and_then(|t| t.handle.as_ref())
                .is_some_and(JoinHandle::is_finished);
            let ended = if ended { ", its OS thread ended" } else { "" };
            report += &format!("  {}: {wait:?}{stopped}{ended}\n", self.thread_name(key));
        }
        report
    }

    /// The time and address by which a waiting thread is ordered, if it is ready.
    fn ready(&self, key: u64, wait: Wait) -> Option<(Time, u64)> {
        match wait {
            // A stopped thread's waits end at once, whatever they wait on.
            Wait::Recv { endpoint, .. } if self.is_stopped(key) => {
                Some((self.now, endpoint.map_or(0, |id| id.0)))
            }
            Wait::Recv {
                endpoint: Some(id),
                deadline,
                timed_out,
            } => {
                if let Some((at, _, _)) = self.inboxes.get(&id).and_then(VecDeque::front) {
                    Some((*at, id.0))
                } else if self.closed.contains(&id) {
                    Some((self.now, id.0))
                } else {
                    timed_out.then_some((deadline, id.0))
                }
            }
            Wait::Recv {
                endpoint: None,
                deadline,
                timed_out,
            } => timed_out.then_some((deadline, 0)),
            Wait::Starting { since } => Some((since, self.threads[&key].endpoints[0].0)),
            Wait::Join(other) => {
                (self.waits.get(&other) == Some(&Wait::Done)).then_some((self.now, 0))
            }
            Wait::Running | Wait::Done => None,
        }
    }

    /// The ready thread to run next: the earliest event, then the lowest address.
    fn pick(&self) -> Option<u64> {
        self.waits
            .iter()
            .filter_map(|(&key, &wait)| self.ready(key, wait).map(|(at, addr)| (at, addr, key)))
            .min()
            .map(|(_, _, key)| key)
    }

    /// Moves the simulation on when no thread is ready: delivers the next frame or
    /// runs the next tick, or, if a waiting thread's deadline comes first, moves the
    /// clock there and lets that thread time out.
    fn advance(&mut self) {
        let deadline = self
            .waits
            .iter()
            .filter_map(|(&key, &wait)| match wait {
                Wait::Recv {
                    endpoint,
                    deadline,
                    timed_out: false,
                } => Some((deadline, endpoint.map_or(0, |e| e.0), key)),
                _ => None,
            })
            .min();
        match (self.next_event(), deadline) {
            (Some(t), Some((d, _, _))) if t <= d => self.step(),
            (Some(_), None) => self.step(),
            (_, Some((d, _, key))) => {
                self.now = self.now.max(d);
                if let Some(Wait::Recv { timed_out, .. }) = self.waits.get_mut(&key) {
                    *timed_out = true;
                }
            }
            (None, None) => panic!("the simulation is stuck: no thread can ever run"),
        }
    }

    fn latency(&mut self, from: NodeId, to: NodeId) -> u64 {
        let least = millis(self.config.min_latency);
        let most = millis(self.config.max_latency).max(least);
        let extra = self.link_delay.get(&(from, to)).map_or(0, |d| millis(*d));
        least + self.rng.upto(most - least) + extra
    }

    fn send(&mut self, from: NodeId, to: NodeId, frame: Vec<u8>) {
        self.stats.sent += 1;
        if self.rng.one_in(self.config.drop_one_in) {
            self.stats.dropped += 1;
            return;
        }
        if self.rng.one_in(self.config.duplicate_one_in) {
            self.stats.duplicated += 1;
            self.push_flight(from, to, frame.clone());
        }
        self.push_flight(from, to, frame);
    }

    fn push_flight(&mut self, from: NodeId, to: NodeId, frame: Vec<u8>) {
        let at = Time(self.now.0 + self.latency(from, to));
        let seq = self.next_seq;
        self.next_seq += 1;
        self.flights.push(Flight {
            at,
            seq,
            from,
            to,
            frame,
        });
    }

    fn send_all(&mut self, from: NodeId, messages: Vec<Outgoing>) {
        for m in messages {
            let frame = encode_frame(m.request_id, from, &m.message);
            self.send(from, m.to, frame);
        }
    }

    /// Ends the batch of one that a delivery or a tick to the service at `id` makes,
    /// as the runner does: the immediate messages leave, the service syncs, and then
    /// the held ones leave. If the sync fails, the held messages are dropped and the
    /// service is stopped. A restartable service may crash before its sync instead.
    fn end_batch(&mut self, id: NodeId, out: &mut Outbox, delivered: Option<&[u8]>) {
        let immediate = out.take_immediate();
        self.send_all(id, immediate);
        let mut held = out.take();
        if crate::test_support::switches::release_held_early() {
            // Broken on purpose: held messages leave before the sync, and so before a
            // crash.
            self.send_all(id, std::mem::take(&mut held));
        }
        if let Some(crash) = self.planned_crash(id, delivered) {
            let cut = match crash {
                Crash::PowerLoss => Cut::ToSynced,
                Crash::Process => Cut::Nothing,
            };
            self.crash(id, cut);
            return;
        }
        let restartable = self
            .services
            .get(&id)
            .is_some_and(|node| node.restart.is_some());
        if restartable && self.rng.one_in(self.config.crash_one_in) {
            let cut = if self.rng.one_in(2) {
                Cut::Random
            } else {
                Cut::Nothing
            };
            self.crash(id, cut);
            return;
        }
        let synced = self
            .services
            .get_mut(&id)
            .map_or(Ok(()), |node| node.service.sync());
        match synced {
            Ok(()) => self.send_all(id, held),
            Err(_) => {
                // Dropping a service may ask for threads it started to stop, which
                // is carried out when the step ends.
                self.services.remove(&id);
            }
        }
    }

    /// The crash planned for the service at `id` that this step sets off, taken from
    /// the plan: `delivered` is the frame the step delivered, if it delivered one.
    fn planned_crash(&mut self, id: NodeId, delivered: Option<&[u8]>) -> Option<Crash> {
        let (crash, when) = self.planned.get(&id)?.front()?;
        let crash = *crash;
        let frame = crate::wire::decode_frame(delivered?).ok()?;
        if !when(&frame.message) {
            return None;
        }
        let dir = &self.services.get(&id)?.restart.as_ref()?.dir;
        let unsynced = crate::test_support::synced::under(dir)
            .into_iter()
            .any(|(path, synced)| std::fs::metadata(&path).is_ok_and(|m| m.len() > synced));
        if !unsynced {
            return None;
        }
        let plan = self.planned.get_mut(&id).expect("checked above");
        plan.pop_front();
        if plan.is_empty() {
            self.planned.remove(&id);
        }
        Some(crash)
    }

    /// Crashes the service at `id` (see the module's documentation), cutting its files
    /// as `cut` says, and starts it again from its files.
    fn crash(&mut self, id: NodeId, cut: Cut) {
        let node = self.services.remove(&id).expect("a crashing service");
        let Node {
            service,
            tick_interval,
            restart,
            ..
        } = node;
        let restart = restart.expect("a restartable service");
        // Closes its files. Threads it started are stopped when the step ends.
        drop(service);
        if cut == Cut::Nothing {
            self.stats.process_crashes += 1;
        } else {
            self.stats.power_losses += 1;
            for (path, synced) in crate::test_support::synced::under(&restart.dir) {
                let Ok(len) = std::fs::metadata(&path).map(|m| m.len()) else {
                    continue;
                };
                if len > synced {
                    let at = match cut {
                        Cut::Random => synced + self.rng.upto(len - synced),
                        _ => synced,
                    };
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(&path)
                        .and_then(|file| file.set_len(at))
                        .expect("cut a file as a power loss would");
                }
            }
        }
        let service = (restart.open)();
        self.services.insert(
            id,
            Node {
                service,
                tick_interval,
                next_tick: self.now,
                restart: Some(restart),
            },
        );
    }

    /// The earliest flight, as an index into `flights`.
    fn next_flight(&self) -> Option<usize> {
        (0..self.flights.len()).min_by_key(|&i| (self.flights[i].at, self.flights[i].seq))
    }

    /// The service that ticks next.
    fn next_tick(&self) -> Option<(NodeId, Time)> {
        self.services
            .iter()
            .map(|(id, node)| (*id, node.next_tick))
            .min_by_key(|&(id, t)| (t, id))
    }

    fn next_event(&self) -> Option<Time> {
        let flight = self.next_flight().map(|i| self.flights[i].at);
        let tick = self.next_tick().map(|(_, t)| t);
        match (flight, tick) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Delivers the earliest frame or runs the earliest tick, whichever is first.
    fn step(&mut self) {
        let flight = self.next_flight();
        let tick = self.next_tick();
        let deliver = match (flight, tick) {
            (Some(i), Some((_, t))) => self.flights[i].at <= t,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => return,
        };
        let mut out = Outbox::new();
        if deliver {
            let flight = self.flights.swap_remove(flight.expect("checked above"));
            self.now = self.now.max(flight.at);
            if let Some(node) = self.services.get_mut(&flight.to) {
                self.acting = Some(flight.to);
                self.stats.delivered += 1;
                service::deliver(
                    node.service.as_mut(),
                    flight.from,
                    &flight.frame,
                    self.now,
                    &mut out,
                );
                self.end_batch(flight.to, &mut out, Some(&flight.frame));
            } else if let Some(inbox) = self.inboxes.get_mut(&flight.to) {
                self.stats.delivered += 1;
                inbox.push_back((self.now, flight.from, flight.frame));
            }
        } else {
            let (id, at) = tick.expect("checked above");
            self.acting = Some(id);
            self.now = self.now.max(at);
            let now = self.now;
            let node = self.services.get_mut(&id).expect("a ticking service");
            node.service.tick(now, &mut out);
            node.next_tick = now.after(node.tick_interval);
            self.end_batch(id, &mut out, None);
        }
    }
}

/// A thread's connection to a [`SimNetwork`].
#[derive(Clone)]
pub(crate) struct SimEndpoint {
    id: NodeId,
    network: SimNetwork,
}

impl Endpoint for SimEndpoint {
    fn id(&self) -> NodeId {
        self.id
    }

    fn now(&self) -> Time {
        self.network.now()
    }

    fn send(&self, to: NodeId, frame: Vec<u8>) {
        let mut state = self.network.unwaited(self.network.lock());
        if !state.closed_to_me(self.id) {
            state.send(self.id, to, frame);
        }
    }

    fn recv(&self, timeout: Duration) -> Option<(NodeId, Vec<u8>)> {
        let state = self.network.lock();
        // A closed endpoint returns at once, and no time passes.
        if state.closed_to_me(self.id) {
            drop(self.network.unwaited(state));
            return None;
        }
        let deadline = state.now.after(timeout);
        let me = state.me();
        let wait = Wait::Recv {
            endpoint: Some(self.id),
            deadline,
            timed_out: false,
        };
        let (mut state, _) = self.network.wait(state, me, wait);
        // Stopped while it waited: a frame there is left for others.
        if state.is_stopped(me) {
            return None;
        }
        state
            .inboxes
            .get_mut(&self.id)
            .and_then(VecDeque::pop_front)
            .map(|(_, from, frame)| (from, frame))
    }

    fn is_closed(&self) -> bool {
        self.network
            .unwaited(self.network.lock())
            .closed_to_me(self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::tests::Echo;
    use crate::wire::{Message, decode_frame};

    /// Sends `n` pings, resending each until its pong arrives, and returns the time
    /// taken and how many stale replies arrived.
    fn ping_until_answered(network: &SimNetwork, n: u64) -> (Time, u64) {
        let client = network.endpoint(NodeId(2));
        let mut stale = 0;
        for token in 0..n {
            'resend: loop {
                client.send(
                    NodeId(1),
                    encode_frame(token, client.id(), &Message::Ping { token }),
                );
                while let Some((_, frame)) = client.recv(Duration::from_millis(40)) {
                    let frame = decode_frame(&frame).unwrap();
                    if frame.request_id == token {
                        assert_eq!(frame.message, Message::Pong { token });
                        break 'resend;
                    }
                    stale += 1;
                }
            }
        }
        (network.now(), stale)
    }

    /// Answers pings after the sync point, and fails the sync after a ping of 0.
    #[derive(Default)]
    struct FailingSync {
        fail: bool,
    }

    impl Service for FailingSync {
        fn handle(&mut self, envelope: crate::service::Envelope, _now: Time, out: &mut Outbox) {
            if let Message::Ping { token } = envelope.message {
                self.fail |= token == 0;
                out.reply(&envelope, Message::Pong { token });
            }
        }

        fn tick(&mut self, _now: Time, _out: &mut Outbox) {}

        fn sync(&mut self) -> std::io::Result<()> {
            if std::mem::take(&mut self.fail) {
                return Err(std::io::Error::other("the disk is gone"));
            }
            Ok(())
        }
    }

    /// A step's held messages leave after its sync. If the sync fails, none leaves, and
    /// the service stops, as the runner stops it.
    #[test]
    fn a_failed_sync_sends_nothing_held_and_stops_the_service() {
        let network = SimNetwork::new(SimConfig::default());
        network.add_service(NodeId(1), FailingSync::default(), Duration::from_millis(10));
        let client = network.endpoint(NodeId(2));
        let ping = |token| {
            client.send(
                NodeId(1),
                encode_frame(token, client.id(), &Message::Ping { token }),
            );
            client
                .recv(Duration::from_millis(100))
                .map(|(_, frame)| decode_frame(&frame).unwrap().message)
        };
        assert_eq!(ping(1), Some(Message::Pong { token: 1 }));
        assert_eq!(ping(0), None);
        assert_eq!(ping(2), None);
        assert!(!network.stop(NodeId(1)));
    }

    #[test]
    fn a_reliable_network_answers_every_ping_once() {
        let network = SimNetwork::new(SimConfig::default());
        network.add_service(NodeId(1), Echo::default(), Duration::from_millis(10));
        let (now, stale) = ping_until_answered(&network, 50);
        assert_eq!(stale, 0);
        // Each round trip takes two 1 ms hops.
        assert_eq!(now, Time(100));
        assert_eq!(network.stats().dropped, 0);
        assert_eq!(network.stats().delivered, 100);
    }

    #[test]
    fn a_faulty_network_still_gets_every_ping_answered() {
        let network = SimNetwork::new(SimConfig::faulty(7));
        network.add_service(NodeId(1), Echo::default(), Duration::from_millis(10));
        ping_until_answered(&network, 300);
        let stats = network.stats();
        assert!(stats.dropped > 0, "{stats:?}");
        assert!(stats.duplicated > 0, "{stats:?}");
    }

    #[test]
    fn the_same_seed_gives_the_same_run() {
        let run = |seed| {
            let network = SimNetwork::new(SimConfig::faulty(seed));
            network.add_service(NodeId(1), Echo::default(), Duration::from_millis(3));
            let result = ping_until_answered(&network, 100);
            (result, network.stats())
        };
        assert_eq!(run(11), run(11));
        assert_ne!(run(11), run(12));
    }

    /// Runs recorded before hosted threads existed. A network with no hosted thread
    /// must keep running exactly as it did, frame for frame, so that seeds keep their
    /// meaning.
    #[test]
    fn runs_match_the_recorded_baseline() {
        let run = |seed| {
            let network = SimNetwork::new(SimConfig::faulty(seed));
            network.add_service(NodeId(1), Echo::default(), Duration::from_millis(3));
            let (now, stale) = ping_until_answered(&network, 100);
            let s = network.stats();
            (now.0, stale, s.sent, s.dropped, s.duplicated, s.delivered)
        };
        assert_eq!(run(11), (965, 11, 213, 7, 11, 217));
        assert_eq!(run(12), (763, 4, 204, 2, 4, 206));
    }

    #[test]
    fn a_stopped_service_answers_nothing() {
        let network = SimNetwork::new(SimConfig::default());
        network.add_service(NodeId(1), Echo::default(), Duration::from_millis(10));
        assert!(network.stop(NodeId(1)));
        let client = network.endpoint(NodeId(2));
        client.send(
            NodeId(1),
            encode_frame(0, client.id(), &Message::Ping { token: 0 }),
        );
        assert_eq!(client.recv(Duration::from_millis(50)), None);
        assert_eq!(network.now(), Time(50));

        network.add_service(NodeId(1), Echo::default(), Duration::from_millis(10));
        client.send(
            NodeId(1),
            encode_frame(1, client.id(), &Message::Ping { token: 1 }),
        );
        assert!(client.recv(Duration::from_millis(50)).is_some());
    }

    #[test]
    fn link_delays_reorder_frames_between_nodes() {
        let network = SimNetwork::new(SimConfig::default());
        let a = network.endpoint(NodeId(1));
        let b = network.endpoint(NodeId(2));
        let c = network.endpoint(NodeId(3));
        network.set_link_delay(NodeId(1), NodeId(3), Duration::from_millis(10));
        a.send(c.id(), vec![1]);
        b.send(c.id(), vec![2]);
        assert_eq!(c.recv(Duration::from_secs(1)), Some((NodeId(2), vec![2])));
        assert_eq!(c.recv(Duration::from_secs(1)), Some((NodeId(1), vec![1])));
    }

    /// Pings `server` from `endpoint` `n` times, resending each until its pong
    /// arrives, and returns the time each pong arrived.
    fn ping_from(endpoint: &SimEndpoint, server: NodeId, n: u64) -> Vec<Time> {
        let mut times = Vec::new();
        for token in 0..n {
            'resend: loop {
                endpoint.send(
                    server,
                    encode_frame(token, endpoint.id(), &Message::Ping { token }),
                );
                while let Some((_, frame)) = endpoint.recv(Duration::from_millis(40)) {
                    let frame = decode_frame(&frame).unwrap();
                    if frame.request_id == token {
                        times.push(endpoint.now());
                        break 'resend;
                    }
                }
                if endpoint.is_closed() {
                    return times;
                }
            }
        }
        times
    }

    /// Runs the network until every thread in `ids` has finished.
    fn run_until_finished(network: &SimNetwork, ids: &[NodeId]) {
        for _ in 0..10_000 {
            if ids.iter().all(|&id| network.thread_finished(id)) {
                return;
            }
            network.run_for(Duration::from_millis(10));
        }
        panic!("the threads never finished");
    }

    #[test]
    fn a_hosted_thread_exchanges_pings_with_a_service() {
        let network = SimNetwork::new(SimConfig::default());
        network.add_service(NodeId(1), Echo::default(), Duration::from_millis(10));
        let times = Arc::new(Mutex::new(Vec::new()));
        let out = times.clone();
        let id = network.start_thread(move |a, _b| {
            *out.lock().unwrap() = ping_from(&a, NodeId(1), 20);
        });
        assert!(id.0 >= FIRST_HOSTED_ADDRESS);
        run_until_finished(&network, &[id]);
        let times = times.lock().unwrap().clone();
        // Each round trip takes two 1 ms hops, and the thread started at 0.
        assert_eq!(times, (1..=20).map(|n| Time(2 * n)).collect::<Vec<_>>());
        network.shutdown();
    }

    /// The pong times of three hosted threads and of the test's own thread, pinging two
    /// services at once on a faulty network, and the network's counts.
    type Interleaved = (Vec<Vec<Time>>, Vec<Time>, SimStats);

    fn interleaved_run(seed: u64) -> Interleaved {
        let network = SimNetwork::new(SimConfig::faulty(seed));
        network.add_service(NodeId(1), Echo::default(), Duration::from_millis(3));
        network.add_service(NodeId(2), Echo::default(), Duration::from_millis(5));
        let results: Vec<Arc<Mutex<Vec<Time>>>> = (0..3).map(|_| Arc::default()).collect();
        let ids: Vec<NodeId> = results
            .iter()
            .enumerate()
            .map(|(n, out)| {
                let out = out.clone();
                network.start_thread(move |a, b| {
                    let server = NodeId(1 + n as u64 % 2);
                    let mut times = ping_from(&a, server, 30);
                    times.extend(ping_from(&b, NodeId(1), 10));
                    *out.lock().unwrap() = times;
                })
            })
            .collect();
        let main = network.endpoint(NodeId(50));
        let mine = ping_from(&main, NodeId(2), 40);
        run_until_finished(&network, &ids);
        let stats = network.stats();
        network.shutdown();
        let threads = results.iter().map(|r| r.lock().unwrap().clone()).collect();
        (threads, mine, stats)
    }

    #[test]
    fn the_same_seed_gives_the_same_run_with_hosted_threads() {
        let first = interleaved_run(3);
        assert!(first.0.iter().all(|times| times.len() == 40));
        assert_eq!(first.1.len(), 40);
        assert_eq!(first, interleaved_run(3));
        assert_ne!(first, interleaved_run(4));
        // The threads ran at the same time: each started before every other ended.
        let ends: Vec<Time> = first.0.iter().map(|t| *t.last().unwrap()).collect();
        let starts: Vec<Time> = first.0.iter().map(|t| t[0]).collect();
        assert!(starts.iter().all(|s| ends.iter().all(|e| s < e)));
    }

    #[test]
    fn a_thread_stopped_while_waiting_returns_at_once() {
        let network = SimNetwork::new(SimConfig::default());
        let waits = Arc::new(Mutex::new(0u32));
        let out = waits.clone();
        let id = network.start_thread(move |a, b| {
            while !a.is_closed() {
                assert_eq!(a.recv(Duration::from_secs(3600)), None);
                *out.lock().unwrap() += 1;
            }
            // Closed endpoints answer at once and send nothing.
            assert_eq!(b.recv(Duration::from_secs(3600)), None);
            assert!(b.is_closed());
            b.send(NodeId(1), vec![1]);
        });
        network.run_for(Duration::from_millis(5));
        assert!(!network.thread_finished(id));
        let before = network.now();
        network.stop_thread(id);
        assert!(network.thread_finished(id));
        assert_eq!(network.now(), before, "a stop takes no simulated time");
        assert_eq!(*waits.lock().unwrap(), 1);
        assert_eq!(network.stats().sent, 0);
        network.shutdown();
    }

    /// A stopped thread sees every endpoint closed, not only its own two: a wait on
    /// another endpoint ends at once too, and sends from it are dropped. Others still
    /// use that endpoint.
    #[test]
    fn a_thread_stopped_while_waiting_on_another_endpoint_returns_at_once() {
        let network = SimNetwork::new(SimConfig::default());
        let other = network.endpoint(NodeId(7));
        let outside = network.endpoint(NodeId(7));
        let seen = Arc::new(Mutex::new(None));
        let out = seen.clone();
        let id = network.start_thread(move |_, _| {
            let got = other.recv(Duration::from_secs(3600));
            let closed = other.is_closed();
            other.send(NodeId(1), vec![1]);
            *out.lock().unwrap() = Some((got.is_none(), closed));
        });
        network.run_for(Duration::from_millis(5));
        let before = network.now();
        network.stop_thread(id);
        assert!(network.thread_finished(id));
        assert_eq!(network.now(), before, "a stop takes no simulated time");
        assert_eq!(*seen.lock().unwrap(), Some((true, true)));
        assert_eq!(network.stats().sent, 0);
        assert!(!outside.is_closed());
        outside.send(NodeId(7), vec![2]);
        assert_eq!(
            outside.recv(Duration::from_secs(1)),
            Some((NodeId(7), vec![2]))
        );
        network.shutdown();
    }

    /// A thread that stops itself is not left waiting for itself to finish: it sees
    /// its endpoints closed, and finishes when its body returns. A `run_for` it calls
    /// once stopped returns at once and does not move the clock.
    #[test]
    fn a_thread_can_stop_itself() {
        let network = SimNetwork::new(SimConfig::default());
        let inner = network.clone();
        let closed = Arc::new(Mutex::new(false));
        let out = closed.clone();
        let id = network.start_thread(move |a, _| {
            inner.stop_thread(a.id());
            inner.run_for(Duration::from_secs(3600));
            *out.lock().unwrap() = a.is_closed();
        });
        network.run_for(Duration::from_millis(10));
        assert!(network.thread_finished(id));
        assert!(*closed.lock().unwrap());
        assert_eq!(network.now(), Time(10));
        network.shutdown();
    }

    #[test]
    #[should_panic(expected = "a bug in a hosted thread")]
    fn a_panic_in_a_hosted_thread_fails_the_test() {
        let network = SimNetwork::new(SimConfig::default());
        network.start_thread(|a, _| {
            a.recv(Duration::from_millis(3));
            panic!("a bug in a hosted thread");
        });
        network.run_for(Duration::from_secs(1));
    }

    /// A hosted thread blocked outside the simulator while it holds the turn fails
    /// the test with a report, where it would hang: here it waits for a lock that the
    /// test's thread holds.
    #[test]
    #[should_panic(expected = "the simulation has stalled: thread 1 at")]
    fn a_thread_blocked_outside_the_simulator_fails_the_test() {
        let network = SimNetwork::new(SimConfig::default());
        network.set_stall_limit(Duration::from_millis(200));
        let gate = Arc::new(Mutex::new(()));
        let held = gate.lock().unwrap();
        let blocked = gate.clone();
        network.start_thread(move |_, _| drop(blocked.lock()));
        network.run_for(Duration::from_secs(1));
        drop(held);
    }

    /// A stopped thread in a loop that only simulated time ends, which no longer
    /// passes for it, fails the test with a report and its stack, where it would hang.
    #[test]
    #[should_panic(expected = "it loops, calling the simulator without waiting")]
    fn a_stopped_thread_that_loops_fails_the_test() {
        let network = SimNetwork::new(SimConfig::default());
        // Long enough that the thread makes its calls well within one look.
        network.set_stall_limit(Duration::from_secs(1));
        let id = network.start_thread(|a, _| {
            let until = a.now().after(Duration::from_secs(3600));
            while a.now() < until {
                a.recv(Duration::from_secs(1));
            }
        });
        network.run_for(Duration::from_millis(5));
        network.stop_thread(id);
    }

    /// A suspected thread that waits again was only slow: the suspicion is dropped,
    /// and its later calls are not counted.
    #[test]
    fn a_suspected_thread_that_waits_again_has_not_stalled() {
        let network = SimNetwork::new(SimConfig::default());
        network.lock().suspect = Some((MAIN, 0));
        // Calls that do not wait, fewer than a loop would make.
        for _ in 0..10 {
            network.now();
        }
        assert_eq!(network.lock().suspect, Some((MAIN, 10)));
        network.run_for(Duration::from_millis(1));
        assert_eq!(network.lock().suspect, None);
        for _ in 0..2 * SPIN_CALLS {
            network.now();
        }
    }

    /// Starts a thread on its first tick that pings it, and stops the thread when the
    /// tenth ping arrives. With `panic_after_stop`, its next tick panics.
    struct Starter {
        host: SimHost,
        thread: Option<NodeId>,
        pings: u64,
        stopped: bool,
        panic_after_stop: bool,
    }

    impl Starter {
        fn new(network: &SimNetwork, panic_after_stop: bool) -> Self {
            Self {
                host: network.host(),
                thread: None,
                pings: 0,
                stopped: false,
                panic_after_stop,
            }
        }
    }

    impl Service for Starter {
        fn handle(&mut self, envelope: crate::service::Envelope, _now: Time, out: &mut Outbox) {
            if let Message::Ping { token } = envelope.message {
                self.pings += 1;
                out.reply(&envelope, Message::Pong { token });
                if self.pings == 10
                    && let Some(id) = self.thread
                {
                    self.host.stop(id);
                    self.stopped = true;
                }
            }
        }

        fn tick(&mut self, _now: Time, _out: &mut Outbox) {
            if self.stopped && self.panic_after_stop {
                panic!("a bug in a service");
            }
            if self.thread.is_none() {
                let body: ThreadBody = Box::new(|a, _| {
                    let mut token = 0;
                    while !a.is_closed() {
                        let ping = Message::Ping { token };
                        a.send(NodeId(1), encode_frame(token, a.id(), &ping));
                        a.recv(Duration::from_millis(40));
                        token += 1;
                    }
                });
                self.thread = Some(self.host.start(body));
            }
        }
    }

    #[test]
    fn a_service_starts_and_stops_a_thread_without_waiting() {
        let network = SimNetwork::new(SimConfig::default());
        network.add_service(
            NodeId(1),
            Starter::new(&network, false),
            Duration::from_millis(10),
        );
        network.run_for(Duration::from_secs(1));
        let id = NodeId(FIRST_HOSTED_ADDRESS);
        assert!(network.thread_finished(id));
        // Ten pings and nine pongs: the tenth pong went to a closed endpoint.
        assert_eq!(network.stats().sent, 20);
        assert_eq!(network.stats().delivered, 19);
        network.shutdown();
    }

    /// The service stops its thread, and panics on its next tick, which the stopped
    /// thread runs as it hands the turn on. The panic fails the test instead of hanging
    /// it. The run is on a thread of its own, so a hang fails the test too.
    #[test]
    fn a_service_panicking_while_a_finished_thread_steps_is_raised_on_the_tests_thread() {
        let (sender, receiver) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let result = panic::catch_unwind(|| {
                let network = SimNetwork::new(SimConfig::default());
                network.add_service(
                    NodeId(1),
                    Starter::new(&network, true),
                    Duration::from_millis(10),
                );
                network.run_for(Duration::from_secs(1));
            });
            let message = result
                .err()
                .and_then(|payload| payload.downcast_ref::<&str>().map(|s| s.to_string()));
            let _ = sender.send(message);
        });
        let message = receiver
            .recv_timeout(Duration::from_secs(20))
            .expect("the run ends");
        assert_eq!(message.as_deref(), Some("a bug in a service"));
    }
}
