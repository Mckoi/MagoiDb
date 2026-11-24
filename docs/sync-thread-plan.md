# A sync thread: design plan

This is a plan for moving each service's sync point off the service's own thread. A
service would go on handling frames while its files are synced, and would send each
held message when the sync that covers it has ended. It is built, all six steps;
the sync thread is off by default, since step 4's gate was missed.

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
as written, the same day. Not reviewed against the code by a second reader. Built
on 24 November 2026, all six steps (Implementation notes). Step 1's gate passed:
appends do not wait for a sync through a second handle on either machine. Step 4's
gate was missed: with the thread, reads beside 4 writers went from about 900 a second
to about 3,800, but the writes fell from about 375 to 267 and 309, under the bar's
335, because the `fsync` slowed with the extra reads. So `RunSettings::sync_thread` is
off by default. Step 5 (the lookup service and the partition server) was built while
step 4 was measured, and you kept it on 24 November 2026. With the thread off, the
default, it measured within a few percent of the code before the plan in an
interleaved run: the gap between sittings was mostly the disk, and eleven pairs of
the case with no read workers lean to a loss of 3 to 5% beside writers without showing
it (step 4's notes). Afterwards, at your request, `LocalConfig::sync_thread` (off by
default) lets an application turn the thread on through `Magoi::local`, and the client
guide's introduction gives the settings for speed.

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

### Step 1: the probe

Built on 24 November 2026: `load sync-probe DIR` (`src/bin/load/probe.rs`), with one
new option, `--rate` (appends a second, 1,000 by default). It departs from section
5's description in these ways, each so that it answers the gate:

- **Five ways, not three.** Besides the three kinds of handle, *alone* (appends and
  no sync) and *inline* (on one thread, the appends that are due, then one sync of
  them, as `service::run` does today). Inline is the only way an `fsync` runs with
  nothing beside it, so it answers whether an `fsync` gets slower with appends beside
  it.
- **The appends are paced**, at `--rate` a second, as a block server's arrive. An
  appender that falls behind catches up at once. An unpaced loop fills the page cache
  faster than the disk drains it, and Linux then makes `write` wait for write-back
  whatever any `fsync` is doing, which would confound the gate.
- **Each append is an open block's**: a seek to the end, then one write of a 16-byte
  entry header and `--size` bytes (4,112 in all), so appends extend the file and
  straddle pages, as in a block file. Each way has a new file, created and synced as
  `OpenBlock::create` does, and deleted after.
- **The syncing thread begins a sync whenever anything was appended since the last
  began**, as a sync thread would under load, and sleeps 100 µs otherwise. The second
  handle is opened for writing, which `FlushFileBuffers` needs on Windows.
- **Besides each way's p50, p99 and slowest**, it reports the appends over 1 ms and
  each thread's share of the run spent in its calls ("busy"), since a wait that hits
  only the appends that overlap a sync hides in a median.
- **Two rounds**, the second in the reverse order, since the second machine's disk
  drifts within minutes.

#### Step 1: the numbers

**The second machine** (ext4 on the SATA SSD, Linux 7.0.0), with
`~/db_work/sync-step1.sh` (results in `~/db_work/results/sync-step1.txt`): the probe
before and after the runs of the case to beat below, each of two rounds, so four rows
for each way, 10 s each at 1,000 appends a second. Ranges over the four:

| Way | Append p50 | p99 | Over 1 ms (of 10,000) | Appender busy | Sync p50 | Sync p99 | Appends a sync |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| alone | 37 to 74 µs | 82 to 90 µs | 0 to 1 | 4.3 to 6.8% | | | |
| inline | 18 µs | 90 to 115 µs | 0 | 2.5 to 3.1% | 1.31 to 1.44 ms | 2.62 to 2.88 ms | 1.4 to 1.6 |
| shared | 12 to 31 µs | 147 to 229 µs | 0 | 2.0 to 4.3% | 1.18 to 1.44 ms | 2.36 to 2.62 ms | 1.3 to 1.4 |
| cloned | 15 to 31 µs | 164 to 213 µs | 0 to 1 | 2.4 to 4.0% | 1.18 to 1.44 ms | 2.36 to 2.62 ms | 1.2 to 1.5 |
| reopened | 18 to 37 µs | 147 to 328 µs | 0 to 1 | 2.4 to 5.3% | 1.18 to 1.44 ms | 2.36 to 2.62 ms | 1.2 to 1.5 |

The syncing thread was 99 to 100% busy beside the appends: syncs ran back to back.
Every run had a slowest sync of 18 to 24 ms (one of 78 ms), inline ones too. The
slowest appends beside a sync were 19 ms (cloned) and 2.5 ms (reopened), once each,
and alone had one of about 1 ms in three of its four runs.

**The development PC** (NTFS on NVMe, Windows 11, in the system temp directory), the
same probe, once at 1,000
appends a second and once at 4,000, two rounds each:

| Way | 1,000/s: p99 | over 1 ms | busy | 4,000/s: p99 | over 1 ms | busy |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| alone | 123 to 131 µs | 0 to 2 | 1.8 to 1.9% | 90 µs | 0 to 3 | 3.8 to 3.9% |
| inline | 98 to 106 µs | 0 | 1.5 to 1.7% | 66 µs | 0 | 3.1 to 3.4% |
| shared | 459 to 492 µs | 10 to 12 | 4.4 to 4.5% | 492 to 655 µs | 9 to 37 | 28.2 to 29.5% |
| cloned | 459 to 524 µs | 8 to 17 | 5.0% | 492 to 524 µs | 18 to 20 | 23.7 to 29.8% |
| reopened | 98 to 115 µs | 0 to 2 | 1.6 to 1.8% | 106 µs | 0 to 1 | 4.8 to 5.4% |

(Over 1 ms counts appends of 10,000 and 40,000.) Append p50 was 9 to 11 µs and 4 to
5 µs every way, and a sync took 295 to 360 µs at p50 every way.

- **The gate passes: on both machines appends do not wait for a sync made through a
  second open of the file.** So the design stands, with section 5's choice of handle.
- **On the second machine no kind of handle makes appends wait.** Beside a sync the
  appender spends 2 to 5% of the run in its calls, against 4 to 7% alone, and an
  append over 1 ms is as rare as with no sync at all.
- **On the PC a shared or duplicated handle does make them wait**, as section 5
  expected: at 4,000 a second the appender spends 24 to 30% of the run in its calls,
  against 5% through a second open and 4% alone. Of the three kinds only the second
  open works on both machines.
- **An `fsync` is no slower with appends beside it**, on one file in one process:
  1.18 to 1.44 ms at p50 beside them on the second machine, 1.31 to 1.44 ms inline.
  That answers the worry of this plan's sixth point, that appends during a sync would
  slow it further. It says nothing about why the sync point's `fsync` is already
  slower with read workers (below), since no append runs during a sync point today;
  that stays unexplained.
- **The probe's syncs are not a server's.** One file in one process synced in 1.2 to
  1.4 ms at p50, where a block server's sync point, with three servers and the lookup
  service sharing the disk, takes 3 to 6 ms. Step 4 measures the real load.

#### Step 1: the case to beat, again

In the same sitting: `read-data` on the cold set with its pages dropped,
`--scrub-rate 1`, 4 readers, 60 s a pass, `--read-workers` 0 and 4 in turn, two
rounds. The `dd` probe gave 2.4 to 3.2 MB/s, faster than the 1.0 to 2.3 MB/s of
throughput step 5's runs. Both rounds are shown:

| Read workers | Reads alone | Beside 4 writers (reads; writes) | Reads' p50 beside | Block servers' sync p50 | Held replies' p50 |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 0 | 4,178 / 4,245 | 1,203; 401 / 1,196; 395 | 2.84 / 2.85 ms | 2.88 to 3.15 ms | 5.77 ms |
| 4 | 7,127 / 7,135 | 901; 375 / 971; 402 | 4.26 / 3.98 ms | 5.24 to 5.77 ms | 5.77 to 6.29 ms |

Beside the writers the block servers were 96% busy with no workers and 99.3 to 99.7%
with four.

- **Sections 2 and 13 quote, for 4 workers, numbers from before workers answered
  clients themselves** (391 reads; 341 writes, through the server). The code measured
  here has direct answers (the throughput plan's answer 16), and gives 901 to 971.
  Section 2's wait 3 no longer delays a client, and section 4's "a read worker that
  answers the client itself" is built. What the sync thread still has to remove is
  wait 1, and the server's handing out of each worker's next job only after its
  `ReadDone`, which waits behind the `fsync`.
- **The bar as written is met today by `--read-workers 0`**: 1,196 to 1,203 reads with
  395 to 401 writes, against the bar's 1,046 and 335, which were step 5's numbers on a
  slower day for the disk. Section 13 takes the first two columns again in the same
  runs as the third, so the bar would better be read as: more reads beside the
  writers than the same sitting's `--read-workers 0` run, with no fewer writes, in
  both rounds. That is for you to confirm at this gate.
- **The sync point's `fsync` is still slower with workers**: 5.24 to 5.77 ms at p50,
  against 2.88 to 3.15 ms without.

**Gate:** you said to go on to step 2 (24 November 2026). The reading of the bar is
still open, for step 4.

### Step 2: the runner, with no service moved

Built on 24 November 2026, as sections 6 to 8 describe: `service/sync.rs` (`SyncJob`,
`SyncDone`, `HeldQueue`), the trait's four methods with their defaults and
`service::sync_inline`, `Endpoint::waker`, the runner's loop with its sync thread,
`RunSettings::sync_thread`, the counters, and the simulator's `end_batch` through a
`HeldQueue` for each service, with every sync begun, run and ended in its own step.
Every service still overrides only `sync`, so nothing behaves differently: both
baselines pass unchanged, and so does every test that was there.

Choices the plan left open:

- **`busy`.** Section 8 and the files table read two ways. Taken as the table has it:
  `busy` leaves out the sync thread's time and the runner's waits at the byte bound,
  and counts the syncs the service's thread runs itself, so that step 4's two
  settings compare.
- **`syncs`** counts a job's time, wherever it ran, or `begin_sync`'s when that did the
  whole sync, but not a `begin_sync` that found nothing appended (`unsynced()` false
  before it), so a service that has moved does not fill it with empty samples. A
  service on the defaults says it is always unsynced, so it still gets one sample a
  batch, and `a_measured_runner_counts_frames_ticks_and_messages` holds unchanged.
- **The sync at a closed endpoint** runs only if a frame or a tick was handled since
  the last sync began. `unsynced()` alone would not do: its default is always true,
  so every service on the defaults would sync once more at the end of every run.
- **At the byte bound** the runner blocks on the sync thread's results, not in
  `recv`, so it does not spin on a frame it carries. A tick that falls due meanwhile
  waits, as it waits behind an inline `fsync` now. `largest_release` counts only the
  messages the end of a sync released, not those a sync's beginning let go (a sync
  whose beginning found nothing to sync ends as it begins, and counts).
- **The sync thread** wakes the runner after each result, and once more if it panics
  (a drop guard), so that the runner finds the closed results channel at once and
  stops with "the sync thread stopped". As first built the guard woke the runner
  before the channel closed, so this was not sure; the review fixed it (see "After
  the review").
- **`LocalEndpoint`'s inbox** now carries frames and wake markers. A `recv` with a zero
  timeout passes over markers, so the runner also looks for a finished job after each
  frame and at the end of each batch, not only when woken.
- **`HeldQueue::failed`**, which the plan does not name, drops every message waiting.
  The runner and the simulator both call it on a failure.
- **`DB_BREAK_HOLD_RULE`** is read in `HeldQueue::produced`, so it now breaks the runner
  as well as the simulator. Under it the same five targeted crash tests fail as
  before the move, and the same one passes
  (`a_replica_restarted_with_an_unsynced_tail_keeps_the_entries_it_then_acknowledges`,
  which passed under it before too).
- `--no-sync-thread` and the load tool's printing of the new counters wait for step 3,
  where the first service has a job.

**Tests.** Seven in `service/sync/tests.rs` (section 7's example, a begin that finds
nothing, the order, a failure, the job's results). Seven of the runner on
`LocalNetwork` (`transport/local/tests.rs`), with a service whose jobs wait for the
test: the six of section 12 and one of the waker. One in the simulator, of a service
that syncs through a job, a failed one included. 818 tests in the library, all
passing; the runner's tests were run 25 times more without a failure.

### Step 3: the block server and the simulator's syncs

Built on 24 November 2026.

**The file's lengths** are `service::FileSync` (section 10's type), in
`service/sync.rs`: the length, the synced length, the length the sync in flight
covers, the second handle, the failed mark, and the tests' registry and failing syncs,
judged in `end` and in `sync_whole`. `OpenBlock` holds one in place of its `len`,
`synced`, `sync_failed` and `path`. The lookup journal and the partition log will hold
one in step 5.

- **The second handle is opened only with syncing on.** With it off a job names no
  file, so the handle would never be used, and the tests, which run with syncing off,
  would open every block file twice for nothing. So the handle cannot tell a block's
  file from another opened at the same path later: each `FileSync` has an id unique in
  the process instead, and `end_sync` acts on a block only if its file has the id
  noted at the beginning. A block dropped and created again during a sync is left
  alone by that sync's end.
- **`begin_sync`** fails if a handler's sync failed, takes `appended`, and for each
  block still open whose length is past its synced length notes the length, and names
  its second handle in the job. `end_sync` looks each noted block up again, passes over
  one no longer held or no longer the same file (its result with it), ends the rest,
  and fails if any of them failed or a handler's sync did. `sync` is
  `service::sync_inline(self)`. `unsynced` is whether `appended` holds a block.
- **Reads, the read workers, the disk worker, `BuildSealed` and the freeze** are
  unchanged, as section 10 expected.

**The simulator.** `SimConfig::min_sync` and `max_sync`, both zero by default and in
`faulty` and `crashing`. Above zero, a sync whose job a service hands over is in
flight for a length drawn from the seed (nothing is drawn when the two are equal),
and its end is a third kind of event, first of those due at the same time, then in
address order. At its end the job runs, `end_sync` is called, the queue's release is
sent, and the next sync begins if the service is unsynced; a failure drops the held
messages and stops the service. A sync begins at the end of a step only if none is in
flight. A crash with a sync in flight drops the job with the service. A service on the
defaults syncs in `begin_sync` and never has one in flight, so the lookup service and
the partition servers are untouched by the setting until step 5.

**`DB_BREAK_SYNC_COVER`** (`test_support::switches::break_sync_cover`, read in
`HeldQueue::produced`): every message is numbered as if nothing were unsynced.

**The load tool** gains `--no-sync-thread`, shows the setting on its first line, and
prints, for a service that had syncs in flight, the share of the run they were in
flight, the frames handled during them, the largest release and the waits at the
byte bound.

**Tests.**

- `block_server/tests/begin_end.rs`, by hand, with `begin_sync` and `end_sync` called
  apart: the synced length moves only at the end and only to the length noted; a job
  run on another thread through the second handle while the server appends, the
  appends reading back after a reopen; a read held until the sync that covers it
  ends, and one appended after the sync began not covered by its end; a freeze during
  a sync, with the job run before the freeze and after it; a block dropped, a block
  sealed, and a block dropped and created again during a sync; a failed sync at its
  end, marking the file, and one for a dropped block passed over; a handler's failed
  sync failing the end of the sync in flight and the next begin.
- `service/sync/tests.rs`: the platform test. A file synced over and over through
  its second handle on another thread is appended to, renamed, read back whole,
  deleted, and replaced by a new file at its first path, all while the handle is
  open. It passes on the development PC; the second machine's run is with step 4.
- `transport/sim/tests.rs`: a sync that takes time holds its messages until it ends,
  and a frame handled during it waits for the next (at 12 and 22 ms, exactly); a
  failed sync that took time drops what was handled during it; the same seed gives
  the same run with syncs of 0 to 8 ms on a faulty network.
- `cluster_tests/crashes.rs`, with fixed 10 ms syncs: one server and every holder
  losing power while a sync is in flight (on the second write of a window), and one
  server and every holder losing power just after a sync ends with the next in
  flight (a ping with a 14 ms link delay); and a read of sealed data answered within
  20 ms during a 100 ms sync, while a read of the allocation the sync covers waits for
  its end.
- `many_writers_share_the_sync_points_of_servers_that_sync` runs with `sync_thread`
  off, and its twin, `many_writers_share_the_syncs_of_servers_with_a_sync_thread`,
  with it on asserts that a sync released more than one held message and that frames
  were handled during syncs.
- The cluster model test's odd seeds run with syncs of 0 to 8 ms. They pass. Both
  baselines pass unchanged.

834 tests in the library, all passing.

**The checks.** As first written, these were wrong for the cover switch (the review
found it; see "After the review"): with it on, the two "just after a sync" tests
failed only because their planned power loss never came, and the read test passed.
Since the review, with `DB_BREAK_SYNC_COVER=1` both "just after a sync" tests fail on
an allocation the client was told was written and the server lost, and the read test
fails on a read of the second orphan answered at the first sync's end. With
`DB_BREAK_HOLD_RULE=1` all nine targeted crash tests fail. The two "during a sync"
tests pass under the cover switch: the crash comes in the step of the second write,
before any sync releases it. Both model tests pass under both switches, as in
throughput step 2.

**Mutations**, one at a time, the whole library run for each; each was caught:

| Mutation | Caught by |
| --- | --- |
| `FileSync::end` moves the synced length to the file's length now | 3 in `begin_end`, both "just after a sync" crash tests |
| `end_sync` does not check that the file is the one the sync began on | `blocks_dropped_or_sealed_during_a_sync_are_passed_over` |
| `FileSync::end` ignores the job's result | `a_failed_sync_fails_at_its_end_and_marks_the_file` |
| `begin_sync` ignores a handler's failed sync | the handler test in `begin_end`, `a_failed_sync_in_a_freeze_stops_the_service` |
| The simulator does not begin the next sync at a sync's end | `a_sync_that_takes_time_holds_its_messages_until_it_ends` |
| `HeldQueue::began` releases what the sync begun covers | 15 tests |
| The runner takes frames past the byte bound during a sync | `the_byte_bound_stops_the_runner_taking_frames_until_the_sync_ends` |

### Step 4: measuring, and the gate

Taken on the second machine on 24 November 2026 with `~/db_work/sync-step4.sh`
(results in `~/db_work/results/sync-step4*.txt`), the binary of step 3 (block servers
moved, the lookup service and the partition servers not yet), as section 13 says: the
cold set and the two small sets with their pages dropped before a "missed" run and read
whole before a "cached" one, `--scrub-rate 1`, 60 s a pass, the `dd` probe before each
group, two rounds, the sync thread on and off in turn in one binary. The probe gave
1.9 to 3.5 MB/s, with one reading of 0.79 MB/s before round 2's small sets.

**The case to beat**, the cold set beside 4 writers, reads; writes a second, both
rounds:

| Readers | Workers 0, no thread | Workers 4, no thread | Workers 4, sync thread |
| ---: | ---: | ---: | ---: |
| 4 | 1,097; 355 / 1,088; 352 | 926; 383 / 878; 367 | 3,719; 267 / 3,819; 309 |
| 12 | 4,596; 103 / 4,473; 96 | 1,493; 321 / 1,452; 315 | 7,096; 188 / 7,096; 173 |
| 32 | 5,441; 35 / 5,487; 34 | 1,704; 330 / 1,558; 303 | 7,747; 159 / 7,688; 212 |

| Readers, workers 4 | Read p50 / p99, no thread | With the thread | Write p50 / p99, no thread | With the thread | Block servers' sync p50, no thread | With the thread |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 | 4.2 / 9.7 to 13.9 ms | 1.0 / 1.8 ms | 10.1 / 17.9 to 27.3 ms | 12.8 to 13.8 / 18.2 to 22.7 ms | 5.77 ms | 6.82 to 8.39 ms |
| 12 | 7.5 / 20.4 to 22.6 ms | 1.5 / 3.4 to 4.7 ms | 12.3 / 20.1 to 23.6 ms | 22.3 to 22.7 / 28.3 to 29.6 ms | 7.34 ms | 11.53 ms |
| 32 | 16.4 to 17.5 / 52 to 73 ms | 3.7 / 9.6 to 10.2 ms | 11.9 to 12.5 / 19.8 to 28.3 ms | 18.4 to 24.8 / 25.6 to 30.1 ms | 6.82 to 7.34 ms | 11.53 to 12.58 ms |

With the thread each block server's thread was 6.4 to 8.7% busy beside the writers,
against 99.6% without it, its syncs were in flight 99.5 to 99.9% of the time, and
nearly every frame was handled during a sync. Reads alone did not change (7,123 to
7,153, 13,840 to 13,871 and 15,344 to 15,351 a second with 4, 12 and 32 readers,
thread on or off).

- **The bar is missed.** With 4 readers, reads beside the writers rose from 878 to
  926 a second to 3,719 and 3,819, but the writes fell to 267 and 309, under 335 in
  both rounds. Read as the same sitting's `--read-workers 0` run instead (1,088 to
  1,097 reads; 352 to 355 writes), it is missed too, on the writes. With 12 and 32
  readers reads rose more than fourfold, past what `--read-workers 0` gave, and writes
  fell to 159 to 212 a second, under the "about 300" of section 13.
- **Why the writes fell.** The service's thread is no longer the queue: a read is
  answered in 1 ms at p50 where it took 4.2. The disk is: with four times the reads
  on it, each block server's `fsync` took 6.8 to 8.4 ms at p50 with 4 readers, against
  5.8 without the thread, and 11.5 ms against 7.3 with 12 and 32. A write waits for the
  rest of the sync in flight and then a whole one, so its latency rose with the
  `fsync`'s. This is section 2's last expectation, the `fsync` getting slower, and it
  outweighs the rest.
- `held_waits` is not comparable across the two: without the thread a frame waited in
  the channel during the `fsync`, which `held_waits` never counted; with it the frame
  is handled at once, and its reply waits in the queue, which it does.

**Nothing else may get worse**, the other runs (reads; writes a second, both rounds):

| Data set, 4 readers | Beside 4 writers, no thread | With the thread |
| --- | ---: | ---: |
| 256 MiB of 4 KiB, missed | 943; 404 / 914; 377 | 17,740; 399 / 15,762; 306 |
| 256 MiB of 4 KiB, cached | 960; 401 / 1,012; 399 | 25,346; 477 / 24,598; 376 |
| 2 GiB of 64 KiB, missed | 516; 248 / 498; 240 | 1,503; 180 / 1,413; 168 |
| 2 GiB of 64 KiB, cached | 511; 243 / 449; 214 | 1,493; 200 / 2,046; 196 |

(With the thread the 256 MiB set's readers finished its 32,764 keys in about 2 s,
so its writes there are 500 to 700 a run, too few to weigh.) Reads alone of those
sets moved only with the disk's noise: the pass has no writers, so no syncs, and the
thread plays no part in it (the 2 GiB set cached went from 2,174 to 3,035 a second in
round 2, and from 2,147 to 2,365 in round 1).

**The default path against the code before this plan.** Step 4 compares the thread
on and off in one binary. The binary with the thread off, now the default, was then
run against HEAD's, the code before the plan (built in `~/db_work/db-head`), on 24
November 2026: each scenario on both back to back, the order flipping each round,
three rounds, with a disk probe before every run (`~/db_work/sync-ab.sh`,
`results/sync-ab*.txt`). They measured within a few percent of each other:

| 4 readers beside 4 writers | Before the plan (reads; writes a second) | Thread off |
| --- | --- | --- |
| `--read-workers 0` | 1,150 to 1,196; 378 to 399 | 1,111 to 1,195; 357 to 400 |
| `--read-workers 4` | 824 to 961; 349 to 395 | 822 to 879; 346 to 376 |

HEAD's did better in 4 of the 6 pairs, and the thread-off binary's means of reads and
writes are 2.5 to 4% under HEAD's, less than either binary's spread across rounds (in
rounds 1 and 2 whichever ran second did better; the thread-off binary's last 4-worker
run came with the slowest probe, 4.8 ms a write against 1.1 to 2.3). Two of its three
`--read-workers 0` runs (1,111 to 1,116 reads, 357 to 364 writes) sit near step 4's
sitting, and all three of HEAD's near step 1's. So the drop between those sittings
(1,196 to 1,203 reads and 395 to 401 writes, then 1,088 to 1,097 and 352 to 355) was
mostly the disk's; up to 3 or 4% of it could be the code, which three rounds cannot
separate from the noise.

Eight more pairs of the `--read-workers 0` case, the same day (`~/db_work/sync-ab2.sh`,
`results/sync-ab2.txt`), lean that way without settling it. The disk was noisier: five
of the 16 runs came after probes of 3.6 to 14.2 ms a write, against 1.2 to 2.2 for the
rest, and pairs with one slow probe swung by up to 18% either way. Over all eleven
pairs the thread-off binary's reads beside the writers were 1.6% lower on average and
its writes 2.2% lower, with standard errors of 2.6 and 2.9; adjusted for the probes'
difference, 3.0 and 3.8% lower (2.6 and 2.9); in the six pairs where both probes were
under 2.5 ms, 3.4 and 4.9% lower (1.6 and 2.5), lower in five of the six, and its held
replies' p50 was one bucket higher (6.29 ms against 5.77) in four of those six and
level in the other two. Reads alone were 0.5% lower (standard error 0.2), in 8 of 11.
So a cost of 3 to 5% beside the writers, and about 0.5% on reads alone, is likely but
not shown. The code shows no cause: both binaries sync an open block with `sync_data`,
the job through its second handle, and with the thread off the runner begins, runs and
ends the sync at the end of each batch as before. Settling it on this disk would take
some thirty pairs with clean probes.

Three figures were lower in all three rounds: reads alone with no workers, by about 1%
(4,176 to 4,198 a second against 4,207 to 4,242); `all`'s reads in the page cache
with 4 readers, by 0.4 to 1.5% (134,656 to 137,060 against 136,130 to 137,682); and
`all`'s writes with 4 clients, 5 s a run (450 to 460 against 463 to 505). The first
two do no sync at all, so they may show a small cost on each frame, which the run
does not prove. The rest went either way or favoured the thread-off binary: reads
alone with 4 workers (7,127 to 7,154 between them); `commits` on its own (1 client
113 to 125 a second against 100 to 121, 4 clients on one partition 97 to 98 against
96 to 102, on four 192 to 194 both); `all`'s seals (220 to 296 a second against 189
to 298); and its flushes, a whole tree in 4 MiB windows in 399 to 461 ms against 412
to 590, and one block at a time in 7.9 to 8.0 s against 8.3 to 14.4 (the slowing of
steps 4 and 5 was with the thread on). `all`'s commits were slow in some runs of each
binary, the known issue in `docs/remaining_work.md`.

**The block servers' sync p50 is not comparable across this plan.** Before it, the
runner recorded a sync for every batch, one with nothing to sync as 0; now it records
only a sync that had something to sync. In the same runs with no read workers it read
2.88 ms before the plan and 4.72 to 5.24 ms after, while the held replies' p50, whose
meaning did not change, was 5.77 ms before and 5.77 to 6.29 ms after. The old figure
reads lowest where most batches have nothing to sync, as with no read workers; with 4
it was 5.24 to 6.29 ms, overlapping the new count's 5.77 to 6.82. So step 1's "still
slower with workers" (5.24 to 5.77 ms against 2.88 to 3.15), and likewise the
throughput plan's step 5 figures, overstate the slowing: counted the new way, the
`fsync` took 5.77 to 6.82 ms at p50 with 4 workers against 4.72 to 5.24 ms with none.
Step 4's comparison of the thread on and off is from one binary, and stands.

`all`, thread off → on, round 1 / round 2 (round 2's run without the thread came
just after the probe's slowest reading, and is slower throughout):

| Scenario | Round 1 | Round 2 |
| --- | ---: | ---: |
| Writes, 1 / 4 / 16 clients, a second | 387 / 390 / 1,254 → 470 / 537 / 1,468 | 385 / 382 / 958 → 381 / 376 / 1,156 |
| Reads in the page cache beside writes; the writes | 1,131; 366 → 77,941; 485 | 1,043; 382 → 125,005; 534 |
| Commits, 1/1, 4/1, 4/4 a second | 90, 74, 154 → 47, 110, 262 | 44, 41, 82 → 129, 110, 259 |
| Flushes, 4 MiB windows; one block at a time | 491 ms; 7.88 s → 312 ms; 8.68 s | 622 ms; 18.88 s → 278 ms; 9.05 s |

Single-client commits went from 90 to 47 a second in round 1 and from 44 to 129 in
round 2, so that row says nothing either way. Flushing one block at a time was 10%
slower with the thread in round 1, the one clean comparison of it.

**Descriptors**: a `write-data` run of 512 MiB of 64 KiB allocations held at most 30
open at once, with the second handles and without the sync thread alike, far below
the limit of 1,024.

**Gate:** missed. As section 13 and assumption 10 say, `RunSettings::sync_thread` is
now off by default, and the load tool follows it, so its option became `--sync-thread`
(on) in place of `--no-sync-thread`. The thread stays in the code, with all its
tests, which set it on themselves. The other ways on from throughput step 5's notes
remain: a worker that answers the client itself is built (answer 16), so what is left
is the block cache, and `--read-workers 0` for a mix where writes matter most. A way
this plan's numbers suggest, not in any plan: syncing less often while reads are
heavy, so that more writes share a sync.

### Step 5: the lookup service and the partition server

Built on 24 November 2026, while step 4's runs were under way, so that the gate's
answer would find it ready either way. The bar was then missed (step 4 above), which
made this step yours to call; you kept it, the same day.

- **The lookup journal** and **each partition log** hold a `FileSync` in place of
  their `len`, `synced` and `path`, with `begin_sync`, `end_sync` and, for the log,
  `sync_id`. They gain the failed mark the open block had, so a journal or log whose
  sync once failed is never trusted to sync again. Their syncs at creation and open
  stay as they were.
- **The lookup service**'s job names the journal (number 0); `unsynced` is whether the
  journal has records no sync begun covers. Everything it sends stays held, as
  before.
- **The partition server**'s `begin_sync` names every log written to since the last
  sync began, noting each one's `sync_id`, and `end_sync` ends each log that is still
  the same file. `unsynced` looks at every log, which is one comparison for each
  partition the server holds, after every handler. The commit rule needs nothing
  else: an `Append` to the replicas is produced after the primary's own entry, so it
  waits for the sync that covers that entry.

**Tests.** By hand: the journal (`lookup/tests/journal.rs`) and a log
(`partition/log/tests.rs`, with syncing off and on, the second syncing through the
second handle) each with a record written between the begin and the end, then a
failed end that marks the file. The partition's targeted test
(`partition_tests/crashes.rs`): the only member of two partitions loses power just
after a sync ends. One partition's commit begins a 30 ms sync, and the other's,
sent by hand a millisecond later, is appended to the other log during it; a ping
sent when the first is answered reaches the member during the next sync. The test
uses two partitions because a second commit to the same partition needs a merge,
and the merge's own block writes wait for 30 ms syncs too, so it ended long after the
first sync (about 150 ms). It passes, and fails under `DB_BREAK_SYNC_COVER` and under
`DB_BREAK_HOLD_RULE`, each on a commit a client was told had been added. The
partition model test's odd seed (seed 1) runs with syncs of 0 to 8 ms and passes.
838 tests in the library, all passing; both baselines unchanged.

#### Step 5: the numbers

On the second machine with `~/db_work/sync-step5.sh` (results in
`~/db_work/results/sync-step5*.txt`), every service moved, the thread off (the default
now) and on (`--sync-thread`) in turn, two rounds; the probe gave 2.2 to 2.7 MB/s.
Thread off → on, round 1 / round 2:

| Scenario | Round 1 | Round 2 |
| --- | ---: | ---: |
| `commits` alone, 1/1, 4/1, 4/4 a second | 126, 96, 194 → 121, 110, 266 | 112, 102, 194 → 133, 107, 265 |
| `all`: writes, 1 / 4 / 16 clients | 508 / 444 / 822 → 485 / 406 / 1,459 | 528 / 483 / 1,513 → 453 / 413 / 1,484 |
| `all`: reads in the page cache beside writes; the writes | 1,348; 465 → 82,807; 502 | 1,376; 461 → 84,806; 541 |
| `all`: commits, 1/1, 4/1, 4/4 | 47, 94, 198 → 46, 102, 267 | 56, 100, 195 → 56, 110, 263 |
| `all`: flushes, 4 MiB windows; one block at a time | 303 ms; 7.50 s → 306 ms; 8.89 s | 451 ms; 7.75 s → 453 ms; 11.81 s |

- **Commits to several partitions** are a third faster with the thread (about 265 a
  second against 195), and to one partition from 4 clients about a tenth; from one
  client, the same.
- **Writes from 1 and 4 clients** were 5 to 15% slower with the thread here, where in
  step 4's first round they were 21 to 38% faster: within the disk's noise, and not a
  finding either way.
- **Flushing one block at a time** was slower with the thread in every clean
  comparison: 7.88 → 8.68 s in step 4, 7.50 → 8.89 s and 7.75 → 11.81 s here. A guess,
  not measured: a round of one block's allocations arrives over a little time, and
  with the thread the first frames begin a sync while the rest are handled during it
  and wait for the next, where without it they waited in the channel and joined one
  batch with them, so a round may cost two syncs more often.

### Step 6: tidy-up

Done on 24 November 2026: the architecture files under `.claude/rules/`
(`block-services.md`: the runner, the endpoint's waker, the simulator's syncs, each
append-only file's `FileSync`, the block server's and the lookup service's syncs, the
switches and the crash tests; `partition.md`: the partition server's syncs and its
crash test; `load-tool.md`: `sync-probe` and `--sync-thread`); `CLAUDE.md`'s "Plans not
built yet"; the throughput plan's Status line, a note in its section 4 on the hold
rule's new wording and the bounds, and one in section 5 that this plan took it up;
and `docs/remaining_work.md`: the plan's item gone from section 1, step 5's call in
section 3, the performance issues on reads beside writes and the slower `fsync`, and
the scripts kept on the second machine. Once you kept step 5, its call left section
3 and `CLAUDE.md`'s line, and this plan's Status line says so.

### After the review

On 24 November 2026 a second reader reviewed the built plan against the code at your
request. It found no fault in durability, ordering or liveness, and these, all
fixed the same day:

- **The cover switch was too blunt.** `DB_BREAK_SYNC_COVER` numbered every held
  message as if nothing were unsynced, so with no sync in flight one left when the
  next sync began, before its data was durable: it broke the hold rule too, and moved
  the schedule of the tests it was meant to check. The two block-server "just after a
  sync" tests then failed only because their planned power loss never came, the
  partition test failed on its first commit, never reaching the check of the second
  it was written for, and the read test passed. The switch now breaks only the cover
  rule: a message produced while a sync is in flight, after an append that sync does
  not cover, is numbered for that sync. Under it the three crash tests fail on data
  a client was told was safe, the second commit's for the partition.
- **The read test did not test the cover rule**, since its orphan's read was handled
  with nothing unsynced. It now also appends a second orphan during the sync and
  reads it then, which must wait for the next sync's end (200 ms, not 100).
- **The sync thread's panic.** The guard that wakes the runner was a local of the
  thread's closure, dropped before the results' sender it captured, so a runner woken
  by it could find the channel still open and wait for the next frame or tick. A
  `Reporter` now owns the sender, and closes it before it wakes the runner.
- **The byte bound was soft.** It counted the frames handled while a sync was in
  flight, so once one ended part way through a batch, the frames the batch took after
  it (when a tick fell due) went uncounted, and one sync could cover up to twice
  `max_batch_bytes`. It now counts the frames handled since the last sync began, all
  of which the next sync covers, so assumption 3 holds as written.
- **A wake marker left behind** by a job whose end a poll had already taken made one
  empty turn: an empty batch counted, and a sync begun with nothing to sync. A turn in
  which no frame, tick or sync's end happened now does nothing.
- **The simulator** took a config with `min_sync` above zero and `max_sync` zero as
  untimed, though `sync_length` reads the larger; either above zero now times syncs.
- **Tests added:** a panic on the sync thread stopping the service at once, a sync
  failing as the endpoint closes, a frame past the byte bound taken alone during a
  sync, and a tick's held messages waiting for the sync in flight (the runner); the
  simulator's timed tests with a ping that appends nothing, which leaves with the sync
  in flight, and is dropped with one that fails; and `LocalConfig::run_settings`,
  which carries the tick and the sync thread to every runner (the system test with
  the thread on passes with or without it).
- **Docs corrected:** the stats `syncing` (measured until the runner ends the sync)
  and `largest_release`, the simulator's `end_batch`, the checks of step 3 above, and
  the guide's "by half", which the runs put at 30 to 50%.
