# A sync thread: design plan

This is a plan for moving each service's sync point off the service's own thread. A
service would go on handling frames while its files are synced, and would send each
held message when the sync that covers it has ended. It is design only: nothing here
is built.

It takes up section 5 of `docs/service-throughput-plan.md`, "Why not a sync thread".
That section chose the simpler runner and said to revisit the question if a service
sits in its syncs while frames queue. Step 5's measurements show that it does
(section 2 here).

Decisions that came from you are marked **(decided)**. Points you accepted are marked
**(agreed)**: those carried over from the throughput plan name the section they come
from, and those you accepted for this plan name their assumption in
[Assumptions to confirm](#assumptions-to-confirm). Everything else is my choice. One
assumption touched a decision (one thread per service) and three changed the wording
of points you had agreed.

**Status:** written on 19 November 2026, against the working tree with throughput
step 5 built and not committed. Every assumption is answered: you accepted all twelve
as written, the same day. Not reviewed against the code by a second reader. Nothing
is built.

Six things are easy to miss:

- **The thread belongs to the runner, not to the service.** A service still has one
  thread that touches its state. It splits its sync into a part that begins it and a
  part that ends it, both on its own thread. The runner puts the `fsync` between them
  on a thread of its own. The simulator puts nothing between them but simulated time
  (section 4).
- **A sync covers what was appended before it began, and nothing after.** A write
  handled while a sync is in flight is not made durable by that sync, so its reply
  waits for the next one. Getting this wrong acknowledges data a power loss can still
  take (section 7).
- **Writes are not expected to get faster.** A write still waits for one `fsync` that
  begins after it was appended, as it does now. The gain is for everything that today
  waits behind a sync it does not depend on: read workers' answers, reads, heartbeats.
- **The simulator gets no thread.** A sync's end is an event at a simulated time. By
  default that time is the step the sync began in, so every seeded run is frame for
  frame what it is now, the two baselines included (section 11).
- **A failed sync is learned late.** By the time the service hears of it, it has
  handled more frames. It still stops, and every held message is dropped, those of the
  later frames too (section 9).
- **Step 5 left one thing unexplained, and this plan may not fix it.** With read
  workers the sync point's `fsync` itself takes half as long again (3.41 ms to 5.24 ms
  at p50). With appends running during it as well, it may get slower still. The plan
  measures this before it builds anything (section 5, build step 1).

## 1. Terms

The throughput plan's terms (its section 1) stand. These are new:

| Term | Meaning |
| --- | --- |
| **Sync** | One pass that makes durable every append a service made before the pass began. Numbered from 1 in each run of the service. |
| **Begin, end** | The two parts of a sync that run on the service's thread. Begin notes how long each appended file is. End moves the synced lengths up to what was noted. |
| **Job** | What happens between them: the `fsync` of each file. Under `service::run` it runs on the sync thread. |
| **In flight** | Begun and not yet ended. A service has at most one sync in flight. |
| **Covers** | A sync covers an append made before it began. It covers a held message when it covers every append made before the message's handler returned. |
| **Sync thread** | A thread the runner starts for its service, which does nothing but run jobs. |
| **Second handle** | A handle on an append-only file that is opened apart from the one the service reads and writes with, and used only to sync it. |

The throughput plan's *sync point*, the end of a batch, becomes two points: where a
sync begins and where it ends.

## 2. What the measurements show

From the throughput plan's "Step 5: the numbers", on the second machine, the cold set
(122 GiB of 4 KiB allocations), 4 readers beside 4 writers:

| Read workers | Reads a second | Writes a second | Block server's sync, p50 |
| ---: | ---: | ---: | ---: |
| 0 | 1,046 | 335 | 3.41 ms |
| 1 | 343 | 389 | 5.24 ms |
| 4 | 391 | 341 | 5.24 ms |

Alone, the same 4 readers do 4,336 a second with no workers and 7,291 with four.
Beside the writers the servers are 99.6% busy, nearly all of it inside the sync
point's `fsync`.

A read through a worker crosses the server's thread twice, and waits for it both
times:

1. The `Read` frame arrives while the thread is in an `fsync`, and waits for the rest
   of it. That is about half an `fsync` on average.
2. The job leaves at once, and the worker answers in well under a millisecond.
3. The answer, `ReadDone`, arrives while the thread is in the next `fsync`, which
   began as soon as the batch ended. It waits for nearly all of it.

Half an `fsync` and then a whole one, at 5.24 ms, is about 8 ms. The reads measured
9 to 10 ms at p50. With no workers a read waits only at 1, and is answered when it is
handled.

So the service's thread is the queue. It does almost no work (a read costs it 7 µs,
a worker's answer 8 µs), and frames wait for it only because it is inside `fsync`.
That is the condition section 5 of the throughput plan set for coming back to a sync
thread.

**What a sync thread should change.** Neither wait above remains: the thread handles
a `Read` and a `ReadDone` as they arrive, whatever the disk is doing. The same goes
for reads of open blocks, heartbeats, pieces for a copying server and everything the
lookup service answers.

**Expectations, not measurements.**

- Reads beside writers should move toward the rate of reads alone (7,291 a second
  with four workers), less what the one disk loses to the writers' syncs. How much
  less is not known.
- Writes should stay about where they are. A write handled during a sync waits for
  the next one, which is how long it waits now in the channel.
- The `fsync` may get slower, since more runs beside it. Why it is already slower
  with workers was not isolated in step 5.

## 3. What does not change

- **One thread per service.** **(decided)** (throughput plan, section 2.) One thread
  still handles every frame and is the only one to touch the service's state. The
  sync thread is given file handles and nothing else, and calls only `sync_data`. It
  is a helper of the same kind as the disk worker, the read workers and the merge
  workers. You accepted that this keeps the decision (assumption 1).
- **No async runtime.** **(agreed)** (section 2.)
- **Services never block, never read a clock, and keep work that spans several
  messages as state.** The runner may read a clock to measure.
- **Which writes are deferred.** **(agreed)** (section 4.) Only appends to the open
  block files, the lookup journal and the partition logs. Flag writes, file creation,
  the cut-off file, sealed files, renames and deletes stay synced in the handler, on
  the service's thread.
- **Which messages are immediate.** **(agreed)** (section 4, with answer 14.) Reads of
  durable block data, `NotFound`, and a read worker's job. Everything else is held.
- **A failed sync stops the service.** **(agreed)** (section 4.)
- **Opening a file syncs it**, on the thread that opens it, before the service runs.
- **The guarantee behind the hold rule**: nothing is answered or announced before the
  files it depends on are on disk. The rule's wording changes (section 7, assumption
  2). The guarantee does not.

## 4. Where the thread lives

**In the runner.** `Service::sync` splits in two (section 6):

- `begin_sync` runs on the service's thread. It notes, for each file appended to, the
  file's length now, and returns a job that names those files' second handles.
- The job is the `fsync` calls. It touches no service state.
- `end_sync` runs on the service's thread with the job's results. It moves each synced
  length up to the length noted at the beginning, or reports the failure.

Who runs the job differs:

- `service::run` hands it to a sync thread it owns, and goes on taking frames.
- The simulator runs it on the thread that is stepping, at the simulated time the
  sync ends (section 11).
- A test that calls handlers directly calls `sync()`, which does all three on the
  spot, as now.

**Why not a worker like the disk worker.** The other helpers are threads a service
starts through its `WorkerHost` and talks to in frames. A sync worker of that kind
was considered and is not proposed:

- In the simulator each sync would be two frames on a link that delays every frame
  1 to 6 ms and loses one in 40. A lost job needs a resend and a timeout, and a sync
  cannot be given up and handed to another worker as a read can.
- The cluster baseline counts frames, so it would have to be recorded again.
- Every hand-off between hosted threads costs real time, about 65 µs on the
  development PC. The read workers took the suite from 16 s to 27 s. Each simulated
  write would add two more hand-offs on every server.
- The lookup service has no `WorkerHost`.
- A file handle cannot cross as bytes, so the worker would open each file by path for
  each job. A file opened after the appends is the weaker choice for learning of a
  failed write-back (section 5).

**Why not let a read worker answer the client itself.** Step 5's notes list that as
another way on. It removes only wait 3 of section 2. Reads of open blocks, the `Read`
frame's own wait, pieces and heartbeats still queue behind the `fsync`. It also
changes who a client hears from. It stays possible after this plan, and may then not
be needed.

## 5. Syncing a file while appends go on

Two things are needed, not one or the other: a length taken when the sync begins,
and a handle the sync thread can use while the service's thread writes.

### The length a sync covers

`begin_sync` notes each file's length. `fsync` makes durable at least what was
written before it was called, so when the job reports success the file is durable up
to the noted length. `end_sync` moves the synced length up to that, never to the
file's length at the end, which appends made meanwhile have moved on.

- The synced length still moves in one place for each file, and only up.
- A read of an open block is still immediate only when its allocation ends within
  the synced length (`block_server.rs`, `read_reply`). That rule needs no change: the
  length it reads simply moves later than it does now.
- The tests' registry of synced lengths (`test_support::synced`) is moved by
  `end_sync`, so a simulated power loss cuts a file whose sync is in flight back
  toward the length before that sync.

### The handle

Three ways to give the sync thread a handle:

| Way | Extra descriptors | Linux | Windows |
| --- | --- | --- | --- |
| Share the service's handle (`Arc<File>`) | none | expected to work | expected to make appends wait for the flush |
| Duplicate it (`File::try_clone`) | one a file | as sharing: one open file underneath | as sharing |
| Open the file a second time | one a file | works; see failures below | expected to work |

The plan takes **the third: a second handle, opened when the file is created or
recovered, kept, and used only for `sync_data`**. **(agreed)** (assumption 6; the
probe below may still change it.)

- **Windows.** The standard library opens files for synchronous I/O. I expect
  Windows to run one operation at a time on such a handle, and a duplicate is the
  same handle underneath. An append would then wait for the flush, and the service's
  thread with it. The Microsoft pages I read do not say so in terms, so build step 1
  measures it. A second open is a separate handle and should not wait.
- **Failures on Linux.** `fsync(2)` says that since Linux 4.13 a write-back error is
  reported to every descriptor that was open on the file when the error was recorded
  (for local file systems), and that the error "may relate to data written to some
  other file descriptor on the same file". A second handle that was open before the
  appends therefore hears of their failure. A handle opened for each job would rely
  on the kernel's rule for errors nobody has seen yet, which I could not confirm for
  files from the kernel's documentation. So the handle is kept, not opened for each
  job. No failure can be injected without root on the second machine, so this rests
  on the manual page and is not tested.
- **Descriptors.** The second machine allows 1,024 open files for the whole load
  tool. The second handle costs one more for each open block, one for the journal
  and one for each partition log. A block's second handle lives as long as its open
  file does, until the sealed file replaces it. It cannot be closed at the freeze:
  a builder appends the allocations it fetches from other servers to its frozen
  file (`on_allocations` in `block_server/seal.rs`), and those appends are synced
  like any others. Build step 3 counts the descriptors in a `write-data` run before
  anything is measured.

### What else touches a file during a sync

- **Syncs in a handler** (a freeze, a file's creation) stay on the service's thread
  and its own handle. One can run while a job on the same file is in flight. Both are
  `fsync` calls on one file from two threads, which is allowed. The handler's sync
  moves the synced length to the file's length; the job's end then moves it to the
  larger of the two, which changes nothing.
- **A block dropped, sealed or set aside** while a job holds its second handle. The
  server deletes or renames the file without waiting, as it does while a read worker
  holds a sealed file. The standard library opens files so that this works on
  Windows; step 5 checked it for sealed files, and a test checks it here for a file
  being synced. The job reports a result for each file, and `end_sync` ignores the
  result for a file the server no longer holds.
- **A failed append** cuts the file back to its length before (`set_len`), as now.
  The length noted for a sync in flight is never above that.

### The probe (build step 1)

Before anything is built, a small scenario in the load tool, `sync-probe DIR`, run
on both machines and kept in the repository. **(agreed)** (assumption 12.) One thread appends 4 KiB to a file in a loop. Another calls
`sync_data` in a loop, through each of the three kinds of handle in turn. It reports
how long the appends took (p50, p99, slowest) with and without the syncing thread,
and how long the syncs took.

- If appends through the second handle's file do not wait for the sync on the second
  machine, the design stands.
- If they wait whichever handle is used, the file system is making them wait. The
  service's thread would then block in `write` for as long as it blocks in `fsync`
  today, and this plan gains nothing as designed. Stop and report. The way on from
  there is to keep appends in memory while a sync is in flight, which changes how
  open blocks are read (section 17).
- It also shows whether an `fsync` takes longer while appends run beside it.

## 6. The service trait

```rust
pub trait Service {
    fn handle(&mut self, envelope: Envelope, now: Time, out: &mut Outbox);
    fn tick(&mut self, now: Time, out: &mut Outbox);

    /// Whether the service has appended anything that no sync begun so far covers.
    /// The default says yes, which is always safe.
    fn unsynced(&self) -> bool {
        true
    }

    /// Begins a sync of every append made so far. `None` means nothing is left to
    /// sync: every append made so far is durable. Never called while a sync is in
    /// flight. An error stops the service.
    ///
    /// The default syncs on this thread, through `sync`.
    fn begin_sync(&mut self) -> io::Result<Option<SyncJob>> {
        self.sync().map(|()| None)
    }

    /// Ends the sync that `begin_sync` began, with what its job reported. An error
    /// stops the service.
    fn end_sync(&mut self, done: SyncDone) -> io::Result<()> {
        done.into_result()
    }

    /// Makes every append durable before it returns: begin, job and end on this
    /// thread. For callers that step a service by hand. The default does nothing.
    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }
}
```

- **`SyncJob`** is a list of `(token, Arc<File>)`: second handles, each with a number
  the service chose (a block id, say). `SyncJob::run(self) -> SyncDone` calls
  `sync_data` on each and keeps every result. It is `Send` and holds nothing else. In
  tests a job can also be made from a closure, to hold a sync open or make it fail.
- **`SyncDone`** is the list of `(token, io::Result<()>)`.
- **A service that overrides only `sync` is synced on its own thread, as now.**
  **(agreed)** (assumption 7: this default stays for good.) Its
  `begin_sync` does the whole sync and returns `None`, and no sync of its is ever in
  flight. So the three services can move one at a time, and the test services that
  block or fail inside `sync` (`Gated` in `transport/local/tests.rs`, the one in
  `transport/sim/tests.rs`) keep testing that path unchanged.
- **A service that has moved** overrides all four. Its `sync` is one line,
  `service::sync_inline(self)`, which calls begin, runs the job and calls end. If it
  forgot to, the dozens of tests that call `sync()` by hand would see no synced
  length move, and fail.
- With syncing off (`sync_writes`, `sync_journal`, `sync_log`), a service's job names
  no files. Begin and end still run and still move the synced lengths, so the tests,
  which run with syncing off, exercise every rule here.

## 7. Held messages and the sync that covers them

### The rule **(agreed)**

(Assumption 2. It replaces the wording of the hold rule in section 4 of the
throughput plan.)

Syncs are numbered. `begun` is the number of the last sync begun and `ended` the
number of the last one ended. At most one is in flight, so `begun` is `ended` or
`ended + 1`.

When a handler or a tick returns, each held message it produced is given a number:

- `begun + 1` if the service has appended anything since the last sync began
  (`unsynced()`);
- `begun` otherwise.

A held message leaves once `ended` has reached its number, and messages leave in the
order they were produced.

When `begin_sync` returns `None`, nothing is unsynced and nothing is in flight. That
counts as a sync that began and ended at once, so every waiting message leaves.

**Why this is the hold rule.** A message numbered `begun` was produced when every
append so far was covered by a sync already begun, so the end of that sync makes
durable all it can depend on. A message numbered `begun + 1` follows an append that
no sync covers yet, and the next sync to begin will cover it.

**Why order holds.** `begun` only rises, and `unsynced()` turns true at an append
and false again only when a sync begins. So the numbers given never go down, and
releasing every message up to a number is releasing a prefix.

**An example**, on a block server:

| In order | In flight | Held message | Leaves when |
| --- | --- | --- | --- |
| `WriteTo` A is appended. The batch ends and sync 1 begins. | 1 | `Written` A | sync 1 ends |
| A `Read` of a sealed block. | 1 | none: its job is immediate | at once |
| A `Ping`. | 1 | `Pong` | sync 1 ends: nothing was appended since it began |
| `WriteTo` B is appended. | 1 | `Written` B | sync 2 ends |
| Another `Ping`. | 1 | `Pong` | sync 2 ends: it follows B, and order is kept |
| Sync 1 ends. Sync 2 begins as that batch ends, since B is unsynced. | 2 | | |
| Sync 2 ends. | none | | |

Today the second `Pong` would also wait for the sync after B's. The first would have
waited in the channel for sync 1 and then for the sync of its own batch.

### One piece of code for it

The numbering and the release are one small type, `HeldQueue`, in
`service/sync.rs`. It has no thread, clock or file: it is told "these messages were
produced, and the service is or is not unsynced", "a sync began", "a sync ended", and
gives back the messages to send. `service::run` and the simulator's `end_batch` both
drive it, so the rule cannot differ between them, as the two copies of today's
simpler rule could.

Two test-only switches live in it:

- `DB_BREAK_HOLD_RULE`, which exists, moves here from `end_batch`: held messages
  leave before any sync.
- `DB_BREAK_SYNC_COVER` is new: every message is numbered `begun`, so a message
  leaves with the sync in flight although it follows an append that sync does not
  cover. **(agreed)** (assumption 9.)

## 8. The runner

```text
loop
    wait for a frame, for the next tick, or to be woken by the sync thread
    take the frames already waiting, up to max_batch frames or max_batch_bytes
    handle each: send its immediate messages at once, queue its held ones
        after each frame, if the sync in flight has ended, end it (below)
    if the tick is due, tick, in the same way
    if the sync in flight has ended, end it
    if no sync is in flight, begin one (below)

to end a sync:    end_sync with the job's results; on an error, stop
                  send the held messages it covers
to begin a sync:  begin_sync; on an error, stop
                  None: send every waiting held message
                  a job: give it the next number, send it to the sync thread,
                      and send the held messages that wait for no sync
```

- **A sync begins only at the end of a batch**, never part way through one, so it
  covers every frame that was already waiting. A sync that ends part way through a
  batch releases its held messages there and then, and the next begins when that
  batch ends. When the sync thread wakes a runner that has no frame waiting, the
  batch is empty and the next sync begins at once. While a sync is in flight,
  appends gather for the next. So syncs run back to back under load and each covers
  all that arrived during the one before, which is the way batches grow on their
  own in section 5 of the throughput plan.
- **Waking the runner.** It blocks in `Endpoint::recv`, and the standard library
  cannot wait on two channels. So `Endpoint` gains `waker()`, which returns a handle
  another thread can use to make a blocked `recv` return `None` early. The sync
  thread puts a job's results in a channel and wakes the endpoint. `LocalEndpoint`
  does it with a marker in its own inbox. `SimEndpoint` gets the default, which does
  nothing: the simulator does not use `run`. A `recv` that returns `None` before its
  timeout is harmless to every caller, since each works out its wait again. Two
  details keep today's behaviour:
  - The waker reaches the inbox through the network's table of senders, as `send`
    does, and holds no sender of its own. `LocalNetwork::close` works by dropping
    the only sender, so a waker that kept one would stop a closed endpoint from ever
    reporting that it is closed.
  - Only a `recv` that waits returns early for a marker. One with a zero timeout,
    which is how a batch takes the frames already waiting, skips markers. Otherwise
    a marker ahead of waiting frames would end the batch early, and a tick that is
    due could run before them, which
    `a_tick_that_is_due_waits_for_the_frames_already_waiting` forbids.
- **Not frames.** The job holds file handles and its results hold `io::Error`s, so
  the runner and its sync thread exchange them through two standard channels, not as
  frames. This is inside the runner. No service sees it, and nothing a service sends
  or receives stops being bytes. It is still the first thing in the system that
  crosses between threads another way. **(agreed)** (assumption 5.)
- **The sync thread** is started at the first job, so a service that never has one
  (a test's `Echo`) gets no thread. It loops: take a job, run it, send the results,
  wake the endpoint. It ends when its channel closes. `run` joins it before it
  returns, however it returns, so that every second handle is closed by then.
- **The bounds.** **(agreed)** (throughput plan, section 4, and in the new meaning
  here, assumption 3.) `max_batch` and
  `max_batch_bytes` bound a batch as now. Today that also bounds what one sync
  covers, because a batch is handled and then synced. With frames handled during a
  sync it no longer would. So `max_batch_bytes` also bounds the frames handled since
  the sync in flight began: past it, the runner takes no more frames until that sync
  ends and the next begins. At most twice `max_batch_bytes` of frames are then
  unsynced at once. `max_batch` gets no such second use. It was there to bound how
  long a held reply waits behind other frames being handled, and handling frames no
  longer delays the sync in flight.
- **Ticks** are checked once a batch, after the frames already waiting, as now.
- **A closed endpoint.** Today `run` returns between batches, with everything synced
  and sent. It will first wait for the sync in flight, end it, and run one more on
  its own thread if anything is unsynced. A clean stop still leaves every append
  durable.
- **A job with no files** (syncing off) is ended at once on the runner's thread, so
  `--no-sync` runs as it does now.
- **`RunSettings::sync_thread`**, on by default. Off, the runner runs every job on
  its own thread between begin and end, which is exactly today's loop. It is there
  for measuring the two against each other in one binary, and as a fallback.

**Counters** (`service/stats.rs`). `busy` no longer includes the time of a sync that
ran on the thread. `syncs` stays the time of each job or inline sync. New:

- `syncing`: the total time a sync was in flight, for the sync thread's share of the
  run;
- `frames_during_sync`: frames handled while a sync was in flight;
- `largest_release`: the most held messages one sync released;
- `bound_waits`: how long the runner waited at the byte bound, a sample each time.

`held_waits` is unchanged and is the number to watch.

## 9. When a sync fails

**A failed sync stops the service.** **(agreed)** (throughput plan, section 4.) The
rule is kept. What changes is when the service learns of it.

- **From the job.** `end_sync` is given the failure and returns it. `run` drops every
  held message, those of frames handled after the sync began included, and returns
  the error. The service has handled frames in between. Their immediate messages
  have left, and those report only data that was durable before, so nothing that
  left was wrong.
- **From a sync in a handler** (a freeze). As now the server notes it
  (`sync_failed`). Both `begin_sync` and `end_sync` return it, whichever the runner
  calls next. No held message can leave in between, because held messages leave only
  after one of those two has succeeded.
- **A file whose sync once failed is never trusted again**, as now: `end_sync` marks
  it, and every later sync of it fails.
- **A failure for a file the server no longer holds** is ignored (section 5). Its
  data no longer matters to anyone. This narrows the rule above. **(agreed)**
  (assumption 4.)
- **The sync thread gone** (a panic in it): the runner treats a closed results
  channel as a failed sync.

Clients see silence and retry, as for a crash. When it starts again the service
recovers from its files.

## 10. What each service changes

One small type, in `service/sync.rs` beside `SyncJob` and `HeldQueue`, holds an
append-only file's three lengths (its length, its synced length and the length the
sync in flight covers), its failed mark and the tests' registry call. The open block,
the journal and the log each hold one. It is the "one function that moves a synced
length" of the throughput plan, as a type.

- **Block server.**
  - `OpenBlock` opens its second handle in `create` and `recover`, and holds it as
    long as it holds the file. A frozen block keeps it, for the allocations a build
    appends.
  - `unsynced()` is whether any block is in `appended`.
  - `begin_sync` fails if a handler's sync failed. Otherwise it takes `appended`,
    notes each block's length, and names each block's second handle in the job. A
    block a freeze has since synced whole is skipped.
  - `end_sync` moves each block's synced length to what was noted, marks a block
    whose sync failed, ignores blocks no longer held, and fails if any held block's
    sync failed or a handler's did.
  - `sync_whole` stays, for the syncs in handlers and at open.
  - Reads, the read workers, the disk worker and its `BuildSealed` (which is held, so
    that the worker never reads past what is synced) need no change.
- **Lookup service.** The journal gets a second handle. `begin_sync` and `end_sync`
  cover the one file. Everything it sends stays held.
- **Partition server.** Each log gets a second handle. `begin_sync` names every log
  written to since the last. The commit rule does not change: an `Append` to the
  replicas is held until the sync that covers the primary's own entry ends, so no
  replica can acknowledge an entry before the primary has it on disk.

The tests' failing syncs (`test_support::failing_syncs`) are judged in `end_sync`
and in `sync_whole`, on the service's thread, so that they fail at the same point in
the simulator and under `run`.

## 11. The simulator

The simulator steps services itself and does not use `run`. It must stay decided by
its seed, and by default it must not change at all.

**No thread.** A sync in flight is state in the simulator: for each service, its
`HeldQueue`, and the job with the simulated time it ends. The job runs on whichever
thread is stepping when that time comes. Tests run with syncing off, so the job does
nothing; what a sync does in a test is move the registry's lengths, in `end_sync`.

**A sync's time.** **(agreed)** (assumption 8.) `SimConfig` gains `min_sync` and
`max_sync`, both zero by default.

- **Zero** (the default, and what `default`, `faulty` and `crashing` give): a sync
  ends in the step that began it. `end_batch` sends the immediate messages, may
  crash the service, begins the sync, runs the job, ends it and sends the held
  messages, in that order, which is the order it does things in now. Nothing is
  drawn from the seed for it, as a crash rate of zero draws nothing. So
  `runs_match_the_recorded_baseline` and
  `a_cluster_run_matches_the_recorded_baseline` must pass unchanged, and every other
  seeded test runs frame for frame as before.
- **Above zero**: when a sync begins, its length is drawn from the seed, between the
  two. Its end joins the frames and ticks as a third kind of event. Of events due at
  the same time, a sync's end goes first, then frames, then ticks, as now; several
  ends go in address order. At its end the simulator runs the job, calls `end_sync`,
  sends what the queue releases, and begins the next sync if the service is
  unsynced. A failed end drops the held messages and stops the service.

**Crashes.** The crash model's places do not move.

- A crash still happens after a delivery or a tick, where `end_batch` rolls for it
  today, and a planned crash (`crash_on`) in the step that delivers its message. With
  a sync in flight, the crash drops the job without running it and drops every held
  message. The registry was not moved, so a power loss cuts each file between the
  length before that sync and its length now, and a planned one cuts to exactly the
  length before. That models a power loss part way through an `fsync`.
- No crash is rolled at a sync's end. A crash there would leave the same files and
  the same lost messages as one at the last delivery before it, which the model
  already makes.
- A service stopped by a test with a sync in flight loses the job and its held
  messages, and its files keep their unsynced tails, as after a process crash. With
  zero-length syncs that cannot happen, as now.

**`crash_on` needs no change** for the new tests. A fixed sync length (`min_sync`
equal to `max_sync`) and a link delay place a message inside a sync or just after
its end.

**Real time.** No hosted thread is added, so no hand-offs, and the suite's time
should not move.

## 12. Tests

### Tests that must pass unchanged

- Both baseline tests.
- Every test that calls `sync()` by hand: the block server's and lookup service's
  handler tests and the helpers in `cluster_tests/by_hand.rs` and
  `partition_tests/by_hand.rs`.
- The runner's tests on `Gated` and `Ordered` in `transport/local/tests.rs`, and the
  simulator's `a_failed_sync_sends_nothing_held_and_stops_the_service`: their services
  override only `sync`, so they stay on their own threads.
- `a_failed_sync_in_a_freeze_stops_the_service` and the six targeted crash tests of
  throughput step 2.

### Tests I expect to change

None is weakened. Each change is for the reason given.

- `many_writers_share_the_sync_points_of_servers_that_sync`
  (`block_store/cluster/tests/threads.rs`) asserts that some batch held more than one frame,
  which happens because frames pile up in the channel during an `fsync`. With the
  sync thread they are taken as they come. It keeps its assertion with
  `sync_thread` off, and gains a twin with it on that asserts a sync released more
  than one held message (`largest_release`).
- `a_measured_runner_counts_frames_ticks_and_messages` asserts one sync sample for
  each batch. That holds for its `Echo`, which stays on its own thread. If it does
  not hold once built, the assertion becomes one sample for each sync, and the notes
  say so.
- **The two model tests with faults** (`cluster_tests::model::the_model_with_faults` and
  `partition_tests::model::the_model_with_faults`) run their odd seeds with syncs of
  0 to 8 ms, about a frame's latency, and their even seeds as now. The odd seeds'
  schedules change. No check changes. **(agreed)** (assumption 8.)

### New tests

- **`HeldQueue`**, as plain unit tests: the numbers given, releases in order, a
  begin that finds nothing, a failure dropping everything.
- **The runner**, on `LocalNetwork`, with a test service whose job waits for a gate:
  - frames that arrive during a sync are handled before it ends, and their immediate
    messages leave;
  - a held message with nothing appended since the sync began leaves when it ends,
    and one that follows an append leaves with the next;
  - a job that fails drops every held message and stops the service;
  - closing the endpoint during a sync ends it and syncs what is left;
  - the byte bound stops the runner taking frames until the sync ends;
  - with `sync_thread` off, the same service is synced on its own thread.
- **The block server**, by hand, calling `begin_sync` and `end_sync` apart:
  - the synced length does not move until the end, and then only to the length noted;
  - a read of an allocation the sync in flight covers is held, and one appended
    after it began is not covered by its end;
  - a freeze during a sync, with each of the two ending first;
  - a block dropped, and a block sealed, during a sync;
  - a failing sync fails at the end and marks the file; one for a dropped block does
    not.
- **A platform test**, as step 5's was, run on both machines: a file being synced
  through its second handle can be appended to, renamed, deleted and replaced
  meanwhile, and reads back whole.
- **Targeted crash tests** on a `SimCluster` with fixed sync lengths:

  | Test | What happens | Rule |
  | --- | --- | --- |
  | A server loses power during a sync | the allocation it covers is cut; it was never acknowledged | hold |
  | A server loses power just after a sync ends | an allocation appended during that sync is cut; it was never acknowledged | cover |
  | Every holder, each of the two above | a client's read finds everything it was told was stored | hold, cover |
  | The only member of a partition loses power just after a sync ends | an entry appended during it was reported to no client | cover |
  | A read of sealed data during a sync | it is answered before the sync ends | (the point of the plan) |

- **The lookup service and the partition server**, by hand: begin, more records, end;
  a failed end.
- **The simulator**: the same seed gives the same run with syncs that take time; a
  failed sync with time drops the held messages of later frames too.

### Checking the tests

As step 2 did. With `DB_BREAK_SYNC_COVER=1` the "cover" tests above must fail, each
on data it was told was safe. With `DB_BREAK_HOLD_RULE=1` the "hold" tests must fail,
with the switch in its new place. Step 2 found that the model tests pass with a rule
broken, and I expect the same here; the targeted tests are what protect the rules.
Then mutations of the build, one at a time, as in step 5.

## 13. Measuring

On the second machine, as `docs/remaining_work.md` section 6 describes: the cold set
(`~/db_work/cold`) with its pages dropped, `--scrub-rate 1`, the `dd` probe before
and after each run, two rounds, and the sync thread on and off in turn within one
script, as `~/db_work/step5-ab.sh` ran the two binaries. The load tool gains
`--no-sync-thread`, and prints the setting with the machine as it prints the read
workers.

**The case to beat** is `read-data` on the cold set beside 4 writers. All three
columns come from one binary:

| Readers | Read workers 0, no sync thread | Read workers 4, no sync thread | Read workers 4, sync thread |
| ---: | ---: | ---: | ---: |
| 4 | 1,046; 335 | 391; 341 | to measure |
| 12 | 4,532; 96 | 1,176; 357 | to measure |
| 32 | 5,633; 35 | 1,437; 290 | to measure |

(Reads; writes a second. The first two columns are from step 5's runs, one round of
each. In the first, the 4-reader figure is `--read-workers 0` and the 12- and
32-reader figures are the binary from before the pool, which reads the same way.
All are taken again in the same runs as the third.)

- **The bar**, with 4 readers: more than 1,046 reads a second with no fewer than 335
  writes, in both rounds. That beats the best the code can do today for a mix.
  **(agreed)** (assumption 10, with what follows if it is missed.)
- With 12 and 32 readers neither side should be starved: reads above the pool's
  1,176 and 1,437, writes no lower than about 300. Whether reads can also reach the
  4,532 and 5,633 that starved the writers depends on the one disk, and is not part
  of the bar.
- **For each run**: reads and writes a second, their p50 and p99, each block
  server's sync p50, `held_waits`, `frames_during_sync`, and how busy the service's
  thread and the sync thread were.

**Nothing else may get worse.** The same pairs for:

- reads alone on the cold set, with 4, 12 and 32 readers;
- the 256 MiB and 2 GiB sets, missed and in the cache, alone and beside writers;
- `all`: writes with 1, 4 and 16 clients, seals, commits and flushes.

"Worse" allows for the disk's noise, which the `dd` probe has shown at tens of
percent.

**If the bar is missed**, `sync_thread` stays in the code, off by default, the
notes say what was measured, and the other ways on in step 5's notes remain: a
worker that answers the client itself, the cache, or `--read-workers 0` for a mix.

## 14. Configuration

```rust
// RunSettings
pub sync_thread: bool,          // default true, section 8

// SimConfig (tests)
pub(crate) min_sync: Duration,  // default 0, section 11
pub(crate) max_sync: Duration,  // default 0
```

`max_batch`, `max_batch_bytes`, `sync_writes`, `sync_journal` and `sync_log` keep
their names and defaults. The load tool gains `--no-sync-thread` and the
`sync-probe DIR` scenario.

## 15. Files

| File | Change |
| --- | --- |
| `src/service.rs` | the trait's new methods, `sync_inline`, the runner's loop, the sync thread, `RunSettings::sync_thread` |
| new `src/service/sync.rs` | `SyncJob`, `SyncDone`, `HeldQueue`, the type that holds a file's lengths |
| `src/service/stats.rs` | the new counters; `busy` without the sync thread's time |
| `src/transport.rs`, `transport/local.rs`, `transport/local/tests.rs` | `Endpoint::waker`, the marker in a `LocalEndpoint`'s inbox, the runner's new tests |
| `src/transport/sim.rs` | a `HeldQueue` and a sync in flight for each service, a sync's end as an event, `min_sync` and `max_sync` |
| `src/block_server.rs`, `block_server/open.rs` | the second handle, `begin_sync`, `end_sync`, `unsynced` |
| `src/lookup.rs`, `lookup/journal.rs` | the same, for the journal |
| `src/partition.rs`, `partition/log.rs` | the same, for each log |
| `src/test_support.rs` | `DB_BREAK_SYNC_COVER`; `DB_BREAK_HOLD_RULE` read by `HeldQueue` |
| `src/cluster_tests/` and `src/partition_tests/` (`crashes.rs`, `model.rs`) | the targeted crash tests; odd seeds with syncs that take time |
| `src/bin/load/` | `sync-probe`, `--no-sync-thread`, the new counters |

No wire message is added, and no file format changes.

## 16. Build order

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings` and
`cargo fmt --check` passing, and with a report. Steps 1 and 4 are gates: each ends
with numbers from the second machine and waits for your answer.

1. **The probe.** `sync-probe` in the load tool, run on both machines (section 5).
   It decides the kind of handle, and whether appends go on during an `fsync` at all.
   Take the case to beat again in the same sitting, with `--read-workers` 0 and 4.
   **Gate:** if appends wait for the sync whichever handle is used, stop.
2. **The runner, with no service moved.**
   1. `service/sync.rs`: `SyncJob`, `SyncDone`, `HeldQueue` and its unit tests.
   2. The trait's methods with their defaults, `Endpoint::waker`, the runner's loop,
      the sync thread, `sync_thread`, the counters, and the runner's new tests.
   3. The simulator's `end_batch` through `HeldQueue`, with every sync ending in its
      own step.

   Every service still syncs on its own thread, so nothing behaves differently. Both
   baselines must pass unchanged.
3. **The block server and the simulator's syncs.**
   1. The second handle, `begin_sync`, `end_sync`, `unsynced`, the by-hand tests and
      the platform test. Count the descriptors in a `write-data` run.
   2. `min_sync` and `max_sync`, a sync's end as an event, the crash model with a
      sync in flight.
   3. `DB_BREAK_SYNC_COVER`, the targeted crash tests for block servers, the two
      checks, and the cluster model test's odd seeds.
4. **Measure** (section 13). **Gate:** the bar. If it is missed, `sync_thread`
   defaults to off, and step 5 is yours to call.
5. **The lookup service and the partition server** **(agreed)** (assumption 11: they
   move too, so that there is one way of syncing): their second handles and the two
   methods, their by-hand tests, the partition targeted test, and the partition model
   test's odd seeds. Measure `commits` and `all` again.
6. **Tidy-up.**
   - `CLAUDE.md`: the `service.rs` and `transport/sim.rs` paragraphs, the paragraph on
     append-only files, each service's sync, the load tool's options, the switches in
     `test_support.rs`, and "Plans not built yet".
   - The throughput plan: a note in section 5 that this plan takes it up, a note in
     section 4 on the hold rule's new wording and the bounds, and its Status line.
   - `docs/remaining_work.md`: the item, and "Reads beside writes" under its
     performance issues.

## 17. Later

Not part of this plan:

- **Appends kept in memory during a sync**, written when it ends. Only if the probe
  shows the file system makes appends wait for an `fsync`. Reads of open blocks would
  then have to look in memory first.
- **File creation off the service's thread.** `NewBlock` creates and syncs a file in
  its handler, which took up to 141 ms under heavy writes (`docs/remaining_work.md`, section 4).
  It is not an append, so it is outside the agreed set of deferred writes.
- **More than one sync in flight**, one for each file, on several threads. One at a
  time is simpler, and the second machine has one disk.
- **A read worker that answers the client itself**, and **the block cache**, both
  from step 5's notes, if the numbers after this plan still call for them.
- **Syncing directories** after a file is created or renamed, which nothing does
  today (`docs/remaining_work.md`, section 4).

## Assumptions to confirm

**Your answers.** On 19 November 2026 you accepted all twelve as written. Where one
offered a choice, that is the choice I proposed: a failed sync for a dropped file is
ignored (4), the default that syncs through `sync` stays for good (7), and the lookup
service and the partition server move too (11). Each point is marked **(agreed)**
where the plan states it.

The first four change or reinterpret something you had decided or agreed, so they
come first: one decision, then three agreed points.

1. **One thread per service** **(decided)**: a sync thread for each service keeps
   it, because the thread touches no service state and only calls `sync_data` on
   handles it is given, as the workers are threads beside the service's own
   (section 3). Had you read the decision as "no second thread at all", this plan
   could not be built as it is.
2. **The hold rule's wording** **(agreed)** changes from "every message waits for its
   batch's sync point" to "every held message waits for the sync that covers it"
   (section 7). Two effects: a message handled during a sync, with nothing appended
   since that sync began, leaves when that sync ends; and a message produced in a
   batch before the batch's first append leaves when the batch ends, not after its
   sync.
3. **`max_batch` and `max_batch_bytes`** **(agreed)** change in meaning (section 8).
   `max_batch_bytes` also bounds the frames handled during one sync, so one sync
   covers at most that much and at most twice that is unsynced at once. `max_batch`
   bounds only a batch, and no longer what one sync covers. The defaults stay.
4. **A failed sync for a file the server has since dropped is ignored**, where the
   rule you agreed stops the service for any failed sync (section 9). The other
   choice is to stop for every failure, which is simpler and stops a server over
   data nobody needs.
5. **Something other than frames crosses between two threads**: the job and its
   results, between the runner and its sync thread, over standard channels, and a
   wake through the new `Endpoint::waker` (section 8). `CLAUDE.md` says every message
   crosses as bytes; these are not messages between services, but it is the first
   exception of any kind.
6. **A second handle for each append-only file**, opened with the file and kept as
   long as the file is (section 5). It costs one descriptor for each open block,
   frozen ones included, the journal and each log, against the second machine's
   limit of 1,024. The probe may change the choice.
7. **`Service::sync` stays** as the form that does everything on the spot, and a
   service that overrides only it is synced on its own thread (section 6). That lets
   the services move one at a time and leaves the hand-driven tests alone. The
   question was whether that default stays for good, as I proposed, or goes in the
   tidy-up once all three services have moved, leaving one way. It stays.
8. **The simulator**: syncs take no time by default, so both baselines and every
   seeded test are untouched; the two model tests with faults run their odd seeds
   with syncs of 0 to 8 ms, which changes those seeds' schedules and no check
   (sections 11 and 12).
9. **A third switch, `DB_BREAK_SYNC_COVER`**, and targeted crash tests that must fail
   under it (section 12).
10. **The bar** (section 13): on the cold set with 4 readers beside 4 writers, more
    than 1,046 reads a second with no fewer than 335 writes, in both rounds, and
    nothing else worse beyond the disk's noise. If it is missed, the sync thread is
    kept in the code and off by default.
11. **The lookup service and the partition server move too** (build step 5), after
    the gate, although the measured gain is in the block servers. It keeps one way of
    syncing. The other choice is to leave them on their own threads, which costs
    nothing to build and leaves two ways for good.
12. **The probe is a scenario in the load tool**, `sync-probe`, kept in the
    repository, where step 5's `pread` probe was a script on the second machine.

## Implementation notes

None yet.
