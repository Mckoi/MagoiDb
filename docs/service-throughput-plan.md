# Service throughput: implementation plan

This is a plan for making the three services answer more requests, and answer them
sooner, under load. It comes from the discussion of whether the system needs an async
API. The conclusion was that the services' waits are disk waits on a single thread, and
that threads and messages fix them better than async does.

Decisions that came from you are marked **(decided)**. Points you accepted when I
proposed them are marked **(agreed)**. Everything else is my choice, and the ones worth
your attention are listed in [Assumptions to confirm](#assumptions-to-confirm).

**Status:** reviewed against the code on 18 November 2026, and the fixes from that
review are in. Every assumption is answered, 9 to 11 included. Build steps 1 to 4
are built; see [Implementation notes](#implementation-notes).
Step 2's two checks found the random crash model too weak, and targeted crash tests
now make them fail. Step 5's gate was decided on 19 November 2026 (answers 12 and
13): build the read pool first, without the cache. Step 5 is built (answers 14 to 16)
and reviewed, and the tidy-up, step 6, is done: every step of this plan is built.
`docs/sync-thread-plan.md` (built 24 November 2026) took up section 5 and changed the
runner of section 4; the notes at both sections say how.

Five things are easy to miss:

- **Batching syncs changes when messages leave, not what services decide.** Each
  service still handles one message at a time and changes its memory at once. Only the
  messages it sends wait, until the files they depend on are synced.
- **Seal work is the largest stall that is certain to happen.** Building a sealed
  block writes and syncs a whole ~32 MiB file on the service thread, and finishing a
  copy reads the whole file back. In discussion I ranked disk work after client
  pipelining. Having read the seal code, I have moved it ahead (section 6).
  **(agreed)**
- **Batched syncs cannot help a single client's flush on their own.** A client sends
  one allocation and waits for every server to acknowledge it before it sends the
  next. Until it sends several at once (section 7), only many clients writing together
  fill a batch.
- **Tests run with syncing off**, so "synced" must be tracked whether or not `fsync`
  is called. Otherwise the new rules are never exercised.
- **A file that opens cleanly is not a synced file.** After a process crash the
  unsynced tail is still in the file. So each append-only file is synced once when it
  is opened (section 4).

## 1. Terms

| Term | Meaning |
| --- | --- |
| **Batch** | The frames a runner takes from its endpoint in one go, and the tick if one is due. |
| **Sync point** | The end of a batch, where the service makes every append in it durable. |
| **Held message** | A message that leaves only after the batch's sync point. The default. |
| **Immediate message** | A message that may leave before the sync point. Only some reads. |
| **Synced length** | How much of an append-only file is known to be synced, by a completed sync point or by the sync when the file was opened. Tracked even when syncing is off. |
| **Disk worker** | A thread that does a service's slow file work and answers with a message, as the partition worker does for merges. |

"Batched syncs" is what databases usually call *group commit*.

## 2. Where the time goes today

- **One frame at a time.** `service::run` waits for a frame, calls `handle`, sends
  the outbox and waits again. Every file operation a handler makes happens before the
  next frame is looked at.
- **A sync for every change.** With syncing on (the default everywhere):
  - the block server syncs after each allocation (`OpenBlock::append`), each flag
    change (`OpenBlock::write_flags`) and the cut-off file (`take_cut_off`);
  - the lookup service syncs after each journal record (`Journal::append`, through
    `LookupService::record`);
  - a partition server syncs after each log write (`Log::append`, `replace_from`,
    `vote` and `set_promise`).

  So a service accepts at most one change per `fsync`, whatever its network can carry.
- **Seals on the service thread.**
  - *Build:* `finish_build` reads every allocation of the open block
    (`read_checked`), then `SealedBlock::build` encodes the whole file in memory,
    writes it, syncs it and renames it.
  - *Copy:* pieces are written as they arrive, which is cheap. At the end the file is
    synced, then `SealedBlock::open` reads all of it back to check its checksum.
- **Reads go to the file.** `BlockServer::read` seeks and reads each allocation, or
  each chunk of a sealed block. The server keeps no cache and relies on the OS page
  cache.
- **One write in flight per client.** `Client::write_to` sends one allocation to every
  server in the set and waits for all of them before the client writes the next. The
  B-tree's write phase (`flush::write`) writes one node at a time, children before
  parents.

The block-services plan left two of these for later: grouping writes into one sync
(its assumption 11) and moving file work off the service thread (its assumption 12). This plan
takes them up.

What it does not change:

- **One thread per service.** **(decided)**
- **No async runtime.** **(agreed)** Disk waits are solved with threads and messages.
  Async I/O does not cover regular files anyway: `epoll` and `kqueue` always report a
  file ready, and the read still blocks.
- **Services never block, never read a clock, and keep work that spans several
  messages as state.** The runner may read a clock to measure.

## 3. Measuring first

Nothing measures throughput or latency today. Step 1 builds the tools that decide how
far to take the later steps.

**Counters in the runner.** For each service:

- frames handled, and frames per batch;
- time spent in `handle`, by message kind;
- sync points, the time each one took, and the messages each one released;
- how long held messages waited.

The runner measures with `std::time::Instant`. The simulator steps services itself and
does not use `run`, so it has no counters. They exist under `LocalNetwork`: in the load
tool and in the `LocalNetwork` tests.

**A load tool.** It runs a real cluster on `LocalNetwork`, in temporary directories,
with syncing on. Scenarios:

1. N clients writing allocations of S bytes. Reports writes per second, and the median
   and 99th-percentile acknowledgement time.
2. Reads that hit and reads that miss the page cache, alone and during scenario 1.
3. Scenario 1 while blocks are sealed, to see the stalls that seals cause.
4. Commits per second, to one partition and to many.

It is `src/main.rs`, which is still Hello World, run with `cargo run --release`.
**(decided)**

**Reads that miss the page cache.** The standard library has no way to empty the
operating system's page cache, so the tool cannot arrange a miss by itself. It gets two
modes: one writes a data set and exits, and one reads a data set that an earlier run
wrote. A miss is then a read in a later run, after the machine has restarted or with a
data set larger than its memory. Until that has been run, the gate on section 8 is not
measured. This is assumption 9.

**Expectations, not measurements.** An `fsync` usually takes from about 0.1 ms to a
few ms on an SSD, and around 10 ms on a spinning disk. So I expect step 1 to show a
block server capped at a few hundred to a few thousand writes a second, and pauses of
tens to hundreds of milliseconds while a block is sealed.

## 4. Batched syncs

### Which writes are deferred **(agreed)**

Only appends to the append-only files:

- a block server's open block files (allocations);
- the lookup service's journal;
- a partition server's log files. Votes, promises, entries and truncations are all
  records appended to the log.

Everything else stays as it is, synced in the handler when syncing is on: in-place flag
writes, creating a file with its header, the cut-off file, sealed files, renames and
deletes. These are rare. Keeping them inline means a crash can lose only the unsynced
tail of each append-only file, which is also what the tests model (section 4,
"Tests").

A flag write syncs the whole file (`sync_data`), so it covers the appends before it,
and the file's synced length moves up with it.

### The service trait

```rust
pub trait Service {
    fn handle(&mut self, envelope: Envelope, now: Time, out: &mut Outbox);
    fn tick(&mut self, now: Time, out: &mut Outbox);

    /// Makes every append since the last call durable. Called at each sync point.
    /// The default does nothing.
    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }
}
```

Each service tracks which files it has appended to since the last call.
`sync` always moves those files' synced lengths up to their lengths, and calls
`sync_data` only when the service's sync setting is on. If nothing was appended, `sync`
returns at once, so a batch of reads costs nothing extra.

A file's synced length starts at its length when the file is created, since creating a
file syncs it.

**Opening a file syncs it.** Recovery cuts a file at its first bad record. That makes
the file valid. It does not make it synced.

- After a process crash, the operating system still holds the tail that was never
  synced, and recovery reads it back as good records.
- A resent `WriteTo` for one of those allocations is then answered `Written` from the
  index, with no append. So no sync point would ever cover it. A replica would
  acknowledge log entries in the same way.
- So `OpenBlock::recover`, `Journal::open` and `Log::open` sync the file once before
  they return, when syncing is on. Only then is the synced length the file's length.
  Today they sync only when they cut the file.

The same gap exists today for a single append. Batching widens it to a whole batch.

One function in each service moves a synced length up, and calls `sync_data` when
syncing is on. Opening a file and the sync point both go through it, so a synced length
cannot move without the call.

### Held and immediate messages

`Outbox::send` and `Outbox::reply` produce held messages, as they are called now. A new
`Outbox::reply_now` produces an immediate one. Held is the default because a message
sent too early is a correctness bug, and one held too long only costs latency.

**The hold rule.** Every message waits for its batch's sync point unless it is
immediate. That covers replies and requests alike, and what `tick` sends: for example
`Appoint`, `Evaluate`, `Append` and the lookup service's seal requests.

**Immediate messages.** **(agreed)** Only block data reads, and only when the data is
durable:

- `Allocation` and `Chunk` from a sealed block, which is always synced;
- `Allocation` from an open block, when the allocation ends within the file's synced
  length;
- `NotFound`;
- since step 5, a block server's `ReadJob` for one of its read workers, which reads
  only a sealed file (answer 14).

These are held:

- **A resent `WriteTo` for an allocation the server already holds.** `write_to`
  answers it `Written` from its index, and that allocation may be appended but not yet
  synced.
- **Every other block server reply**, including freeze lists and `Allocations`. Seal
  traffic is not sensitive to latency, so it does not need an exemption.
- **Everything the lookup and partition services send.** For example, `GetHead` on a
  partition with one member can report an entry that is not yet synced.

**Order.** The runner sends an immediate message as soon as the handler that produced
it returns, so a read does not wait behind the writes handled after it in the batch.
Held messages leave after the sync point, in the order the handlers produced them. Only
a read produces immediate messages, and a read produces nothing else. So in a batch of
one, messages leave in the same order as today. (Since step 5, read jobs are immediate
too, made by a read, by a worker's answer, by another server's read of a piece or by a
tick, and a worker's answer can also make a held piece or `NotFound`; nothing held goes
to a worker, so the order to any one destination is unchanged.)

### The runner

```text
loop
    wait for a frame, or for the next tick
    take frames that are already waiting (recv with a zero timeout), up to
        max_batch frames or max_batch_bytes of frames, whichever comes first
    handle each of them, sending its immediate messages at once
    if the tick is due, tick
    sync
    if that worked, send the held messages
```

- **`max_batch`** (default 256) and **`max_batch_bytes`** (default 8 MiB, assumption
  10) bound how long a held reply can wait behind other frames. A count alone is not
  enough: 256 frames of 1 MiB allocations would be 256 MiB written before one sync. A
  batch always takes at least one frame.
- **Ticks** are checked once per batch, so a busy service still ticks on time, to
  within one batch.
- `LocalEndpoint::recv` with a zero timeout returns at once when nothing is waiting.

### When a sync fails **(agreed)**

A failed sync cannot be undone. Memory has already moved on for every message in the
batch. So the runner drops the held messages, and `run` returns the error, which stops
the service. When it starts again it recovers from its files, which already cut at the
first bad record. Clients see silence and retry, as they do for a crash.

A failure while appending, before the sync point, is handled as now: the block server
cuts the file back and rejects that one write with `Io`.

### What each service changes

- **Block server.**
  - `OpenBlock::append` writes without syncing, and each open block tracks its synced
    length.
  - `sync` syncs every open file appended to since the last call.
  - `OpenBlock::recover` syncs the file before it returns.
  - `read` uses `reply_now` when the rule above allows it.
- **Lookup service.**
  - `LookupService::record` appends without syncing and applies the record at once, as
    it does now.
  - `Journal::open` syncs the file before it returns.
  - The doc comment of `LookupConfig::sync_journal`, "synced to disk before the change
    it records takes effect", becomes "synced to disk before any message that depends
    on it is sent".
- **Partition server.**
  - `Log::append`, `replace_from`, `vote` and `set_promise` write without syncing.
  - `Log::open` syncs the file before it returns.
  - The commit rule does not change. The `Append` that carries an entry to the
    replicas is itself held until the primary's sync point, so no replica can
    acknowledge an entry before the primary has it on disk. With one member, the reply
    to the client is held the same way.

The promises the other plans make still hold, batched:

- the block-services plan, section 5: a `Written` reply is sent only after the entry is
  in the file, and after it is synced when syncing is on;
- the partition plan, section 8: a replica writes and syncs, then replies.

### Tests

- **Simulator.**
  - After each delivery and each tick, `SimNetwork::step` sends the immediate
    messages, calls `sync`, then sends the held ones. So every batch is a batch of one.
    If `sync` fails, it drops the held messages and stops the service, as `run` does.
  - The two baseline tests must pass unchanged: `runs_match_the_recorded_baseline` and
    `a_cluster_run_matches_the_recorded_baseline`. A crash rate of zero draws nothing
    from the seed, so the crash model below does not shift them either.
  - A test can choose to deliver every frame due at the same instant to a service as
    one batch. That runs new schedules under new seeds.
- **By-hand tests.** The helpers in `cluster_tests/by_hand.rs` and
  `partition_tests/by_hand.rs` call `sync` before they take the outbox, and
  `Outbox::take` returns both kinds of message in order. New cases:
  - a failed sync releases nothing;
  - a resent `WriteTo` for an unsynced allocation is answered only after the sync;
  - a read of an unsynced allocation is held;
  - a server stopped with an unsynced tail and started again has synced the file
    before it answers a resent `WriteTo` for an allocation in that tail.
- **Crashes that lose the unsynced tail.**
  - A crash between two steps could never lose anything, because the simulator syncs
    at the end of every step. So the crash has to happen inside a step.
  - The simulator gets a seeded crash rate. After a delivery or a tick, and before the
    sync, it may crash that service instead. The immediate messages have left. It
    drops the held ones and stops the service. Then it does one of two things:
    - *power loss*: it cuts each of the service's append-only files at a random point
      between the file's synced length and its length;
    - *process crash*: it leaves the files as they are, unsynced tails included.
  - Services record their synced lengths in a test-only registry for this. The
    registry is keyed by file path and outlives the service. Starting a service again
    does not reset it, and only the function that syncs moves a length up. So after a
    process crash and a restart, a power loss still cuts back to the old synced
    length, unless opening the file synced it.
  - `SimCluster` gets `crash_server`, `crash_lookup` and `crash_partition_server` to
    start a crashed service again from its files.
  - The model tests with faults use both kinds of crash as well as stops. They must
    still find every acknowledged allocation, every committed entry and no epoch used
    twice.
- **Checking the tests.** Run the model tests once with each of two test-only
  switches. They must fail with either. If they don't, the crash model is too weak to
  protect the rule the switch breaks.
  - One releases held messages before the sync point, which breaks the hold rule.
  - One skips the sync when a file is opened.
- **`LocalNetwork`.** Many writers against one server with syncing on, to exercise
  batches larger than one with real `fsync` calls.

**Since `docs/sync-thread-plan.md`** (24 November 2026): the hold rule is worded "every
held message waits for the sync that covers it" (that plan's section 7): a message
produced after an append waits for the next sync to begin and end, any other for the
last one begun, which with the sync thread off is the batch's own sync point, as here.
A sync is begun with `begin_sync` and ended with `end_sync` around a job of `fsync`
calls; with the thread off the runner runs the three in a row at the end of each
batch, which is this section's loop. With it on, `max_batch_bytes` also bounds the
frames handled while one sync is in flight, and `max_batch` bounds only a batch.

## 5. Why not a sync thread

A different design gives the sync to a thread and lets the service carry on handling
frames during the `fsync`. It overlaps more work, but it needs locking around the files
or a second handle to each, and a way to tell the service when a sync point is done. The
runner's loop gets most of the gain more simply. While an `fsync` runs, new frames wait
in the channel, and they all join the next batch, so batches grow on their own as load
rises. Revisit this only if step 1 shows the service idle during its syncs while frames
queue up.

**Taken up by `docs/sync-thread-plan.md`** (24 November 2026), once step 5's numbers
showed the service's thread waiting in `fsync` while frames queued. It is built, as a
thread the runner owns that does nothing but `sync_data` through a second handle on
each append-only file, but off by default (`RunSettings::sync_thread`): it made reads
beside writers four to five times as fast and the writes beside them slower, since
the `fsync` itself slowed with the extra reads on the one disk. Its step 4 notes have
the numbers.

## 6. Seal work on a disk worker

Each block server starts one disk worker **(agreed)** through a `WorkerHost`, the
trait the partition server uses for merge workers.

- `WorkerHost` and `LocalHost` move out of `partition/worker.rs` into a module both
  servers use, so the block server does not depend on the layer above it.
- `BlockServer` becomes generic over its host, as `PartitionServer<H: WorkerHost>` is.
- `LocalHost` runs the worker on a `LocalNetwork` thread. `SimHost` runs it on a
  hosted thread, so a run is still decided by its seed.
- Its messages are new variants in `wire/message.rs`, as `Evaluate` and `Verdict` are.

**Building.** Where `finish_build` now reads and builds:

1. The service sends the worker a `BuildSealed` job:
   - the job id, the block id and the open file's path;
   - the seal's contents as one row for each allocation, taken from the open block's
     index: `[id u64][offset u64][length u32][checksum u32]`, 24 bytes, in id order.
     The rows go in pieces when they don't fit in one frame, with a total and a
     fingerprint, as id lists have;
   - the chunk size and the sync setting.

   The rows come from the index because a scan of the file, as recovery does, stops at
   the first damaged entry and hides everything after it. That includes the copy of a
   damaged allocation that was fetched again and appended at the end, so such a build
   could never finish. A block of 4 KiB allocations has about 8,000 rows, which fit in
   one frame. The worst case is a block of empty allocations at the hard limit: about
   2.4 million rows, or 54 MiB in about 28 frames.

   The allocations fetched from other servers are already in the open file:
   `on_allocations` appends them to it. Those appends are deferred like any other
   (section 4), and the job is a held message, so the worker never reads past the
   synced length.
2. The worker reads each allocation at its offset and checks it against its checksum,
   as `read_checked` does now. It builds the sealed file under a temporary name of its
   own, `<block id>.<job id>.build`, syncs it and closes it. It does not rename it. It
   replies `SealedBuilt`, with the length, checksum, codec and chunk table, or with the
   ids it found damaged.
3. The service takes the reply only if the job is still pending. Then it goes on as
   `finish_build` does now:
   - damaged ids are taken out of the index and the block is marked incomplete, as
     `read_checked` does now, then fetched again;
   - otherwise it renames the temporary file to `.sealed`, makes the `SealedBlock`
     from the reply, with no read, replaces the open block and replies `Built`.

The service renames the file, not the worker, because `WorkerHost::stop` does not wait
for the thread. A worker that was replaced, or one whose job was cancelled, can still
be running. If it renamed, it could put a sealed file in place for a block the service
has dropped or is sealing again. The temporary name is the job's own for the same
reason: two workers never write one file.

While the job runs, the service keeps answering reads from the open file. That is
already the rule.

**Copying.** Each copy writes to a temporary file of its own,
`<block id>.<request id>.fetch`, named by a fresh request id. Pieces are still written
in the handler. When the last piece arrives, the service closes the file and sends a
`CheckSealed` job. The worker syncs the file, reads it to check the checksum and parse
the chunk table, closes it, and replies with the same fields as `SealedBuilt`. The
rename and the swap stay in the service.

**A job with the worker is still a job.** `BuildJob` and `FetchJob` each get a phase
for it, and stay in `builds` and `fetches` until the answer arrives. Today the last
piece removes the copy from `fetches`, so a repeated `Fetch` would start the copy
again over the file being checked. While a job is with the worker:

- `retry_jobs` resends the job. It does not ask a source for allocations or for a
  piece.
- A repeated `Build` of the same attempt changes nothing. A repeated `Fetch` of the
  same version updates the stamp to echo, as now, and nothing else.
- `Allocations` and `SealedPiece` for it are ignored.
- `Freeze`, a `Build` with a later attempt, a `Fetch` of another version and `Drop`
  cancel it. So does a copy that completes while a build of the same block is
  pending, since `replace_with_sealed` removes the build. The job leaves `builds` or
  `fetches`, and the service then does what it does now. A new copy starts under its
  own temporary name.
- The service keeps a cancelled job's id and paths until its answer arrives or
  `disk_timeout` passes. The answer is used only to clean up.
- The service deletes a job's temporary file when it cancels the job, and again when
  the cancelled job answers or times out, because the first delete can fail while the
  worker still holds the file. Startup clears what is left: it deletes every `.build`
  and `.fetch` file, whatever comes before the extension.
- `Drop` deletes the open file, which the worker may be reading. If that delete fails,
  the service tries it again when the cancelled job answers or times out.

**One job at a time.** The service hands the worker one job and keeps the others in a
queue of its own, as section 8 does for reads. A cancelled job that has not answered
still counts as the one the worker has. `disk_timeout` runs from when a job is handed
over, so a job is never timed out for waiting behind another, and a healthy worker is
not replaced.

**Jobs cross the network like any message.** On `SimNetwork` they can be dropped,
repeated and delayed.

- The service resends a job that has had no answer every `retry_interval`, as a
  partition server resends an unanswered `Evaluate`.
- A worker that has not answered within `disk_timeout` is replaced. Then the build
  answers `BuildFailed`, or the copy is abandoned as it is after a read error now. The
  lookup service already retries both. `disk_timeout` defaults to 10 s (assumption
  11). The lookup service gives a builder its `seal_timeout`, 30 s, for fetching and
  building together. At 30 s the two timeouts would fire together. At 10 s the server
  reports the failure first, unless the fetching took most of the time.
- Each job carries an id, which is a request id of this run, so no id is used twice. A
  reply to a job that is no longer pending is ignored. The worker keeps its last
  answer and gives it again for a repeated job, as the merge worker does. A job done
  twice writes the same temporary file again, which does no harm: no other job uses
  that name, and the worker renames nothing.
- The worker holds no file open between jobs. The service already closes a file before
  it renames or deletes it, because Windows refuses or delays both while another
  handle is open.

The bytes of a sealed file never cross a message. Only its chunk table does: about
1,000 rows of 28 bytes for a 32 MiB block of 32 KiB chunks, well within `MAX_FRAME`
(2 MiB). `BlockServerConfig::validate` allows a `chunk_size` as small as 1, and a
table can then be larger than a frame. Such a table goes in pieces, as the job's rows
do.

Jobs and their answers are new frames, so this step changes the frame sequence of any
run that seals. The cluster baseline may need to be recorded again in this step, and
only in this one.

## 7. Several writes in flight from each client

**The block store.** It gains one operation, with a default that loops over `write`,
so `MemoryBlockStore` and other stores need no change. **(agreed)**

```rust
/// Writes several blocks. One result per block, in order. After a block fails,
/// blocks not yet started are not written, and get the same error.
fn write_many(&mut self, blocks: &[&[u8]]) -> Vec<Result<BlockKey, BlockStoreError>> {
    let mut results = Vec::with_capacity(blocks.len());
    let mut failed: Option<BlockStoreError> = None;
    for block in blocks {
        let result = match failed.clone() {
            Some(err) => Err(err),
            None => self.write(block),
        };
        if let Err(err) = &result {
            failed.get_or_insert_with(|| err.clone());
        }
        results.push(result);
    }
    results
}
```

There is one result per block, so the B-tree can mark each node clean as soon as its
write succeeds, as `flush::write` does now. A retried flush then writes nothing twice.
`TestStore` counts each block as one write, and its fail-after-N fails the Nth and
every write after it.

**Stopping at a failure is part of the contract.** `flush::write` and the partial flush
both stop at the first failed write today. Without the rule, a flush against a cluster
that is down would wait out every retry for each block that remains. Blocks already
sent when one fails may still succeed, and keep their own results.

**The cluster client.**

1. It gives the allocations ids in the current block, in order, up to `max_in_flight`
   bytes.
2. It sends every `WriteTo` to every server in the set, and waits for the replies, as
   `call_all` does now for one message.
3. Any allocation that not every server stored is written again in a new block, with a
   new id, and the old block is retired as now.
4. It sends one window of `max_in_flight` bytes at a time. An allocation that is still
   not stored after `max_attempts` blocks fails, as a single write does now. The other
   allocations of its window keep their own results. Later windows are not sent, and
   their blocks get the same error.

Servers already accept a block's allocations in any order: the open block's index is
keyed by client id and sequence number, and `write_to` does not check their order.

The default `max_in_flight` is 4 MiB, the gap between the soft and hard limits, so a
batch that reaches a block's soft limit rarely runs past the hard one. Allocations that
do are rejected `Full` and written again elsewhere.

**The B-tree.** `flush::write` writes a level at a time:

1. all dirty leaves with one `write_many`;
2. then each level of dirty branches, from the bottom up. A branch is encoded only
   once its children's keys are final, which matters because a write that fails and is
   redone gets a new key.

The partial flush in `pressure.rs` does the same for the leaves and branches it writes.

**The append plan touches the same leaf writer.** It adds an `appended` flag to
in-memory leaves (`docs/append-plan.md`, section 4), and a leaf that the partial flush
puts back after a failed write must keep it. Whichever plan is built second carries
the other's change: every leaf that a `write_many` batch didn't write goes back with
its flag.

**Tests.**
- The B-tree's tests run with `write_many` through `TestStore`.
  `a_retried_flush_carries_on_from_where_it_stopped` must still pass as it is, since
  it checks that a retried flush writes nothing twice. Writing a level at a time
  changes the order of writes, so a failure test that expects a particular write to
  fail may need its expectations changed.
- A new `SimCluster` test checks that a flush sends each level's writes together. It
  counts batches in `ClientStats`.
- A new `SimCluster` test checks that a batch with some failed allocations rewrites
  only those.

## 8. Disk reads on workers, and a block cache

Only if the measurements show read misses waiting behind the disk, which mostly
happens once the data outgrows memory. That means step 1's numbers and the ones taken
again after steps 2 to 4. They need the load tool's reads that miss the page cache
(section 3, assumption 9).

- **The cache.** It holds allocations and sealed chunks, up to `cache_budget` bytes.
  Allocations never change, so nothing in it goes stale. `Drop`, and replacing an open
  block with its sealed file, remove a block's entries.
- **A read pool.** A cache miss becomes a job for one of `read_workers` disk workers,
  started through the same `WorkerHost`.
  - The service keeps the request as pending, and replies when the worker answers.
  - Reads can finish in any order.
  - Jobs beyond the pool's capacity wait in a queue in the service, not in the
    workers.
- **Opening files.** Workers open a file for each job and close it before replying.
  The service may append to a file while a worker reads it. It must not rename or
  delete one: it already closes its own handle first, because Windows refuses or
  delays both while another handle is open. So the service waits for the read jobs on
  a file to finish, or for `disk_timeout`, before it replaces an open block with its
  sealed file or deletes a block. Whether waiting or abandoning those reads works
  better is for this step to find out.
- **A read that fails** gives the service an error, and it answers nothing. The client
  asks another server, as for a read error now.

The cache and the pool come together. Without the cache, the service can't tell a read
the OS would answer from its page cache from one that needs the disk, so every read
would go to the pool.

## 9. Configuration **(agreed)**

```rust
// The runner (service::run gains a settings argument)
pub max_batch: usize,           // default 256
pub max_batch_bytes: usize,     // default 8 MiB, section 4 (assumption 10)

// BlockServerConfig
pub disk_timeout: Duration,     // default 10 s, section 6 (assumption 11)
pub cache_budget: usize,        // default 64 MiB, section 8; left out of step 5 (answer 12)
pub read_workers: usize,        // default 4, section 8; 0 reads on the service thread (answer 13)

// ClientConfig
pub max_in_flight: usize,       // default 4 MiB, section 7
```

The existing sync settings keep their names and defaults (`sync_writes`,
`sync_journal`, `sync_log`, all on). They now choose whether a sync point calls `fsync`.

## 10. Files

| File | Change |
| --- | --- |
| `src/service.rs` | `Service::sync`, held and immediate messages in `Outbox`, the batching runner, its counters |
| `src/transport/sim.rs` | `step` calls `sync`; batches of several frames, by choice |
| `src/block_server.rs`, `block_server/open.rs` | appends without syncing, synced lengths, `sync`, a sync at open, `reply_now` for reads; startup deletes every `.build` and `.fetch` file |
| `src/block_server/seal.rs`, new `block_server/disk.rs` | the disk worker and its jobs, the phase of a job that is with the worker, temporary files named by job; `BlockServer<H: WorkerHost>` |
| `src/partition/worker.rs`, a new shared module | `WorkerHost` and `LocalHost` move to the shared module |
| `src/block_server/sealed.rs` | a `SealedBlock` made from a worker's reply |
| `src/lookup.rs`, `lookup/journal.rs` | appends without syncing, `sync`, a sync at open |
| `src/partition.rs`, `partition/log.rs` | appends without syncing, `sync`, a sync at open |
| `src/wire/message.rs` | the disk worker's messages, with the job's rows and the chunk table in pieces |
| `src/block_store.rs`, `block_store/cluster.rs` | `write_many`, writes in flight together |
| `src/btree/flush.rs`, `btree/pressure.rs` | writes a level at a time |
| `src/btree/tests/support.rs` | `TestStore::write_many` |
| `src/test_support.rs` | crash helpers for both kinds of crash, and the synced-length registry |
| `src/main.rs` | the load tool |

## 11. Build order

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings` and
`cargo fmt --check` passing.

1. **Measuring.** The runner's counters and the load tool. Record the first numbers in
   this plan's Implementation notes.
2. **Batched syncs.**
   1. `Service::sync`, `Outbox` and the runner, with the simulator unchanged in
      effect. The baselines must pass.
   2. The block server, then the lookup service, then the partition server, each with
      its sync at open.
   3. The crash helpers, and the two checks that the tests fail: with the hold rule
      broken, and with the sync at open skipped.
   4. Measure again.
3. **Seal work on a disk worker.** Move `WorkerHost` first. Record the cluster
   baseline again if the new frames change it. Measure the stalls again.
4. **Several writes in flight.** `write_many` and the client first, then the B-tree's
   write phase.
5. **Disk reads on workers and the block cache**, only if the numbers from steps 2 to
   4 call for it.
6. **Tidy-up.**
   - Update the Architecture section of `CLAUDE.md`.
   - Note in the block-services plan that its assumptions 11 and 12 are taken up here.
   - Add pipelined commits to section 18 of the partition plan (section 12 here).

## 12. Later

Not part of this plan:

- **Pipelined commits.** Evaluate the next commit against the last appended entry
  instead of waiting for the last commit. That is sound under Raft's log rules, because
  an entry commits only if every entry before it does. It changes a decided rule of the
  partition service: one commit is evaluated at a time, each after the one before is
  committed. That plan's section 18 lists it (added in build step 6).
- **A sync thread** (section 5): planned in `docs/sync-thread-plan.md`, after step 5's
  numbers showed reads beside writers waiting for the sync point's `fsync`.
- **The block cache of section 8**, left out of step 5 (answer 12): it would answer
  its hits on the server's thread with no job.
- **Read workers that hold more than one job**, so that a server hands out more than
  `read_workers` reads in a sync cycle (step 5's notes); it departs from section 8,
  where waiting jobs stay in the service.
- **Real sockets.** Threads that read whole frames from many connections and pass them
  into a service's channel, so the service stays one thread that never blocks.
- **Several service threads for one block server**, each holding the blocks of some
  block ids, if one thread's CPU becomes the limit.
- **Batched reads in the B-tree.** `read_range` and a cursor's read-ahead would ask for
  several leaves at once. This belongs with the client API discussion, as does one
  block cache shared by every client in a process. (The client API plan's step 5 has
  since built the cursor, `btree::Cursor`, without read-ahead: it reads one leaf at a
  time, and each branch and leaf once in a scan.)
- **An async runtime.** Not planned. Reconsider it with real sockets, together with the
  no-dependencies rule.

## Assumptions to confirm

Your answers:

- **1, `write_many` on `BlockStore`, with a default implementation:** accepted. There
  is no rule limiting the trait to three operations. `CLAUDE.md` said there was, and
  now no longer does.
- **2, a failed sync stops the service** (section 4), rather than carrying on with
  memory ahead of its files: accepted.
- **4, where the load tool lives:** `src/main.rs`.
- **5, seal work before client pipelining:** accepted.
- **3, only appends are deferred:** accepted. Flag writes, file creation, sealed
  files, renames and deletes stay synced in the handler.
- **6, immediate messages for block data reads only:** accepted. The lookup and
  partition services hold everything.
- **7, the defaults:** accepted. `max_batch` 256, `max_in_flight` 4 MiB,
  `disk_timeout` 30 s, `cache_budget` 64 MiB, `read_workers` 4. Assumption 11 has since
  changed `disk_timeout` to 10 s.
- **8, one disk worker for seals per block server:** accepted. Two seals at once on
  one server take turns.

From the review of 18 November 2026. You accepted its fixes together:

- a sync when an append-only file is opened, and a registry of synced lengths that
  outlives a restart (section 4);
- a `BuildSealed` job that carries rows from the index, where it had the worker scan
  the file (section 6);
- the service renames the built file, and each job has a temporary file of its own
  (section 6);
- a phase for a job that is with the worker, what cancels it, and one job handed to
  the worker at a time (section 6);
- `write_many` stops at a failure (section 7);
- immediate messages leave as each read is handled, and a batch is bounded in bytes as
  well as in frames (section 4);
- the smaller ones: the chunk table in pieces, the gate on section 8, a crash rate of
  zero, no counters in the simulator, and the reference to the partition plan.

Three choices in those fixes were mine. You accepted all three:

- **9, how the load tool gets reads that miss the page cache** (section 3): a mode
  that writes a data set and a mode that reads one back in a later run, with the miss
  arranged outside the tool by a restart or by size. The alternative is to open files
  without the operating system's cache, which needs aligned reads and code for each
  platform.
- **10, `max_batch_bytes` defaults to 8 MiB** (section 4): twice `max_in_flight`, so
  two clients' full windows share one sync.
- **11, `disk_timeout` defaults to 10 s, not the 30 s you accepted in 7** (section 6):
  at 30 s it equals the lookup service's `seal_timeout`, so a slow build and the
  lookup service giving up on the builder would happen together. It runs from when a
  job is handed to the worker, and the worker is handed one job at a time, so a job
  that waits behind another is not timed out.

At step 5's gate, on 19 November 2026. The evidence put to you: on the second machine
a read that misses the page cache keeps a block server's only thread waiting about
0.5 ms, so a server tops out near 2,100 such reads a second and writes wait behind
them, while its SSD gives 2,339 random 32 KiB reads a second one at a time and about
17,000 with 12 or more under way. A 64 MiB cache would almost never hit on the
cold-read set, whose keys are read once each at random over 122 GiB.

- **12, the gate:** build step 5, the read pool first. Reads of sealed blocks go to
  `read_workers` workers; reads of open blocks stay on the service thread. The cache
  (`cache_budget`) is left out, and is to be added only if the before-and-after runs
  on the data sets the page cache holds show that the pool made those reads slower.
  This departs from section 8, which has the cache and the pool come together.
- **13, the cluster baseline:** `read_workers: 0` keeps today's reads on the service
  thread, and `a_cluster_run_matches_the_recorded_baseline` sets it, so its recorded
  numbers stay as they are. The other tests use the pool.
- The old cold-read set, version 1 sealed files that the code no longer reads, was
  deleted once the set written again as version 2 was checked.

After step 5 was built, on 19 November 2026:

- **14, read jobs leave at once:** accepted. A block server's job for a read worker
  goes out with `Outbox::send_now`, before the sync point, since it reads only sealed
  files, which are durable. Section 4's list of immediate messages gains it.
- **15, clients' reads first:** accepted. With one worker a server, a server that
  several others copied from after a power loss queued their pieces ahead of a
  client's read, which timed out (`the_model_with_faults`, seed 6). Clients' reads now
  go ahead of pieces, a piece that has waited `retry_interval` goes ahead of them, and
  a repeated request for a piece shares the job already reading it. (Built as: once a
  piece has waited, pieces and clients' reads take turns.)
- **16, workers answer clients directly:** accepted, after the numbers showed reads
  beside writers 2.2 to 4 times slower. A worker sends a client's reply itself and
  tells the server only that the job is done.

## Implementation notes

### Step 1: measuring

- **The counters** are in `src/service/stats.rs`. `RunStats` is a shared handle to a
  runner's `RunCounters`: frames taken, time in `handle` by message kind (decoding
  included), time in `tick`, messages sent, and busy time (everything but waiting for
  a frame). Durations go in a `Histogram`: count, total, exact maximum, and buckets
  that give any quantile to within an eighth. `RunStats::take` returns the counters
  and starts them again, so a tool can measure one phase while the services run.
  `Message::kind_name` names a kind for reports.
- **Not counted yet: frames per batch, sync points and how long held messages
  waited.** Today every frame is a batch of one with no sync point: services sync
  inside `handle`, so a sync's time is part of the time of the message that caused
  it, `WriteTo` for example. These counters come with step 2.1, which builds batches
  and sync points.
- **Plumbing.** `service::run` keeps its signature and calls the new
  `service::run_measured(service, endpoint, tick, &stats)`.
  `LocalNetwork::spawn_measured` runs a service with counters. The settings argument
  `run` gains is left to step 2. The simulator does not change.
- **The load tool** is `src/main.rs`: `cargo run --release -- [all|writes|reads|seals|commits|write-data DIR|read-data DIR]`,
  with `--clients`, `--size`, `--seconds`, `--mib`, `--dir` and `--no-sync`. Each
  measurement starts a fresh cluster (a lookup service, three block servers with three
  copies of each block, and for commits three partition servers) in a temporary
  directory under `--dir`, with default configs and syncing on. Client latencies are
  measured with `Instant` around each call, after one untimed call per client. Read
  clients have no cache and ask for no neighbours, so every read reaches a server.
  The commit scenario is wired by hand as the `on_local_threads` test is.
- **Reads that miss the page cache (assumption 9) do not work as section 3 expects.**
  `BlockServer::open` reads every sealed file whole to check its checksum, and
  `OpenBlock::recover` reads every open file entry by entry. So a cluster started
  after a restart has read the whole data set into the page cache before the first
  read arrives, and a restart alone gives no misses. Only a data set larger than
  memory does, and each of the three block servers reads its own copy, so what has to
  exceed memory is three times the data set. `write-data` and `read-data` are built as
  planned. `read-data` reports how long startup took, then reads half of the keys
  alone and the other half while four clients write (section 3's "alone and during
  scenario 1"), each key once, so neither half reads what the other has cached.

### Step 1: the first numbers

Taken on 18 November 2026: built with `cargo build --release`, then the binary that
`cargo run --release` runs was started directly as `target/release/db all` (every
scenario, syncing on, default configs). The machine, with memory and load sampled
just after the run:

- an Intel Core i5-13600KF (14 cores, 20 threads) and 31.9 GiB of memory, 12.2 GiB of
  it free; Windows 11 Home 10.0.26200, the Balanced power plan; rustc 1.100.0;
- the data on `C:`, an NTFS volume on a WD Blue SN570 1 TB NVMe SSD, in the system
  temporary directory. Every service and client shared that one disk and one process;
- Windows Defender real-time protection on, and about 20% CPU load from other
  programs.

**Writes**, 4 KiB allocations, 5 s each:

| Clients | Writes/s | p50 | p99 | Max |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 1,669 | 0.50 ms | 1.71 ms | 235 ms |
| 4 | 1,897 | 2.03 ms | 3.16 ms | 11.9 ms |
| 16 | 1,890 | 8.22 ms | 14.7 ms | 22.5 ms |

From 4 clients on, every block server's thread is 99% busy, and `WriteTo` takes
0.52 ms on average. With `--no-sync` it takes 15 µs, so the `fsync` is about 97% of
it. So one server is capped near 1,900 writes a second, whatever the number of
clients. With `--no-sync`, 4 clients write 18,169 a second (p50 74 µs). The 235 ms write with one client
waited behind a 232 ms `Build` on the same server.

**Reads**, 4 KiB allocations from a 64 MiB data set just written (in the page cache;
two sealed blocks hold all of it), 5 s each:

| Readers | Reads/s | p50 | p99 | Max |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 11,656 | 78 µs | 136 µs | 102 ms |
| 4 | 33,559 | 107 µs | 253 µs | 0.84 ms |
| 16 | 43,129 | 326 µs | 937 µs | 1.62 ms |
| 4, with 4 writers | 2,846 | 1.50 ms | 2.55 ms | 14.9 ms |

- A `Read` takes 63 µs on the server. Every key here is in a sealed block, where a
  read reads a whole 32 KiB chunk. In a trial run with an 8 MiB data set in open
  blocks only, a `Read` took 5 µs.
- The 102 ms read with one reader waited behind a 102 ms `SealedPiece`: the last
  piece of a copy, which syncs the file and reads it back.
- With writers running, reads wait behind `fsync`s. The median read goes from
  107 µs to 1.5 ms. The writers alongside got 1,905 writes a second, p50 2.03 ms.

**Seals**: 4 clients writing 64 KiB allocations for 20 s, which filled and sealed 28
blocks. 742 writes/s (46 MiB/s), p50 2.42 ms, p99 116 ms, max 479 ms. Every second
had a slowest write of 230 to 256 ms. On the builder, `Build` took 235 ms on average
(249 ms at most), all on the service thread. On the two servers copying, the last
`SealedPiece` took 125 to 139 ms.

**Commits**: type `records`, one new 100-byte record a commit, three partition
servers, 5 s each:

| Clients / partitions | Commits/s | p50 | p99 | Max |
| ---: | ---: | ---: | ---: | ---: |
| 1 / 1 | 367 | 2.64 ms | 4.32 ms | 17.8 ms |
| 4 / 1 | 251 | 16.4 ms | 23.4 ms | 25.2 ms |
| 4 / 4 | 497 | 8.05 ms | 12.4 ms | 16.8 ms |

No commit was rejected: concurrent ones were merged. Each commit is about four block
writes (each to three servers), a merge and a log write on the three members.

Two things the numbers show that this plan does not change. Both are now in
`docs/load-findings-plan.md` (sections 2 and 3), with the other follow-ups from these
runs:

- **Every commit asks the lookup service where the partition is.**
  `PartitionClient::resume` starts with no primary, so each commit sends a
  `LocatePartition` first. It costs the lookup service about 1 µs, and the client a
  round trip.
- **Every partition here had the same primary**, `partition-0`. With equal logs the
  lookup service chooses the lowest address, so new partitions held by the same
  servers all get the same primary. The "4 / 4" row measures one primary with four
  partitions, not four primaries.

### Step 1: the same scenarios on a second machine

This machine is closer to the hardware the system is meant to run on than the first
one, so its numbers are the ones that decide the later steps: measuring again after
steps 2 to 4, and whether to build step 5.

Taken on 18 November 2026 with `cargo run --release -- all` on a laptop used as a
server: an Intel Core i7-4700MQ (4 cores, 8 threads), 15 GiB of memory (14 GiB
available), Ubuntu 24.04.4 on Linux 7.0, ext4 on a Crucial MX500 500 GB SATA SSD,
otherwise idle. Same configs, syncing on. The tests pass there too: 275, since one
test is for Windows only.

| Scenario | Ops/s | p50 | p99 | Max |
| --- | ---: | ---: | ---: | ---: |
| Writes, 1 client | 497 | 2.05 ms | 3.38 ms | 24.6 ms |
| Writes, 4 clients | 411 | 9.10 ms | 16.1 ms | 93.9 ms |
| Writes, 16 clients | 400 | 38.9 ms | 70.4 ms | 216 ms |
| Reads, 1 reader | 23,534 | 45 µs | 59 µs | 315 µs |
| Reads, 4 readers | 139,591 | 28 µs | 42 µs | 2.07 ms |
| Reads, 16 readers | 163,786 | 90 µs | 230 µs | 1.06 ms |
| Reads, 4 readers with 4 writers | 525 | 7.13 ms | 13.3 ms | 36.3 ms |
| Seals: 64 KiB writes, 4 clients | 217 | 13.6 ms | 230 ms | 735 ms |
| Commits, 1 client / 1 partition | 101 | 9.21 ms | 18.0 ms | 38.8 ms |
| Commits, 4 / 1 | 86 | 48.1 ms | 77.9 ms | 80.8 ms |
| Commits, 4 / 4 | 150 | 26.3 ms | 44.0 ms | 59.4 ms |

- The `fsync` is about 4.5 times slower than on the first machine. `WriteTo` takes
  1.8 to 2.5 ms, so a block server is capped near 410 writes a second. With
  `--no-sync`, 16 clients write 15,811 a second.
- The reads' data set is only 17 MiB, because writing it is bounded by time, and it
  is all in open blocks. So a `Read` takes 3 to 5 µs here, against 63 µs for the
  sealed chunks on the first machine. The two read rows are not comparable.
- Seals stall writes for 390 to 420 ms in about half of the seconds. `Build` takes
  373 ms, and the last `SealedPiece` of a copy up to 293 ms.

The tool now opens the three block servers together and starts them only once all
three have opened. Each reads all of its files when it opens, and opening them one
after another would leave the lookup service without word from the later ones for
minutes when the data set is large.

### Step 1: a block server keeps a file open for every sealed block it has read

Found while writing the cold-read data set on the second machine, 40 GiB of 4 KiB
allocations with `--no-sync`. Two runs wrote at a steady 52 MiB/s, then failed at the
same point, after about 31.5 GiB in about 1,000 sealed blocks. Writes slowed to
0.4 MiB/s and failed `Unavailable`, and in the second run the tool could not then
write its keys file: `Too many open files (os error 24)`.

- `SealedBlock` opens its file on the first read and keeps it open until the block is
  replaced or deleted (`block_server/sealed.rs`, `read_chunk`). The server that
  builds a sealed file also serves the copies from it, through `ReadSealed`, so it
  ends up holding one open file for every block it has sealed.
- Linux allows a process 1,024 open files by default, and the load tool runs the
  three block servers and the lookup service in one process. Once the limit is
  reached, new block files cannot be created, so writes fail.
- Windows allows far more, so the first machine never showed it.
- So the open files of a block server grow with every sealed block it has been read
  from, with no bound. A server holding 1 TB in 32 MiB blocks would need about 30,000.

This plan does not bound them. Step 3's disk worker opens a file for each job and
closes it before answering, and so would step 5's read workers. But the reads the
service thread answers itself keep their files open, and with step 5 not built every
read is one of those. So it got its own fix, made before the cold-read run: a block
server keeps at most `max_open_files` sealed files open (default 256) and closes the
one read least recently. It is described in the block-services plan's Implementation
notes. With the default, the load tool's process holds at most about 800 files.

The third run of `write-data`, which started before the fix, ran with the limit
raised in its own shell (`ulimit -n 65536`). The data set does not depend on the fix,
since the files' layout is unchanged, and `read-data` runs with the fix and the
default limit. The tool now also:

- carries on after a failed write while it writes a data set, and records when each
  failed, giving up after 100;
- saves the keys it wrote even when the run is cut short;
- prints progress every 30 seconds, and each service's slowest messages and ticks at
  the end of `write-data`.

Before the cause was found, I guessed the failures came from Linux making the threads
wait for the disk to catch up. They did not: writing was steady until the limit was
reached.

### Step 1: reads that miss the page cache, on the second machine

Taken on 18 November 2026 on the second machine, with the open-file bound in place
and the default limit of 1,024 open files. The data set: 40 GiB of 4 KiB allocations
(10,485,760), written by `write-data` with `--no-sync` in 780 s at a steady 52 MiB/s
with no failed writes, in 1,285 blocks, 1,283 of them sealed. With three copies that
is 121 GiB on disk, against about 13 GiB of page cache, so most reads miss. Then
`read-data`, syncing on:

- **Startup took 242 s**, the time the three block servers take to read their 121 GiB
  between them. Without the bound on open files, the reads below would have needed
  about 3,850 open files in one process.
- Each pass reads keys once each, in a random order, for 120 s, with 4 readers.

| Pass | Ops/s | p50 | p99 | Max |
| --- | ---: | ---: | ---: | ---: |
| Reads alone | 4,627 | 760 µs | 1.97 ms | 12.8 ms |
| Reads with 4 writers | 201 | 17.5 ms | 72.2 ms | 552 ms |
| The 4 writers | 131 | 26.4 ms | 80.3 ms | 586 ms |

- **A cold `Read` takes 465 µs on the server**, against 3 to 5 µs for a read of an open
  block in the page cache on this machine. It reads a whole 32 KiB chunk to answer a
  4 KiB read, and the service thread waits for the disk. Each block server answered
  about 1,540 reads a second and was 73% busy, so one thread tops out near 2,100 cold
  reads a second, whatever the disk could do with several reads at once.
- **With writes, reads and writes wait behind each other** on one thread: reads drop
  from 4,627 to 201 a second (p50 17.5 ms), and writes from about 410 a second with
  4 clients and no reads to 131. `WriteTo` takes 6.5 ms against 2.4 ms with no reads,
  and the servers are 98% busy. Two seals during the pass stalled them for up to
  532 ms (`Build`).

The gate on step 5 (section 8) asks whether read misses wait behind the disk. They
do: every miss blocks its server's only thread for about half a millisecond. The
decision is still meant to use the numbers taken again after steps 2 to 4, which
change what reads wait behind. The data set is kept in `~/db_work/cold` on the second
machine, so `read-data` can be run against it again then. (The set was version 1
sealed files, and on 19 November 2026 the version 1 reader was removed. The same day
it was written again as version 2, with the same settings, in 375 s rather than
780 s, and the old set deleted: the same 10,485,760 allocations in 1,285 blocks,
1,283 of them sealed.)

### Step 3: seal work on a disk worker

Built as section 6 describes, together with build step 2 of
`docs/load-findings-plan.md` (the builder's tie-break, and version 2 of the sealed
file format). Where it differs:

- **`WorkerHost` and `LocalHost` are in `src/host.rs`** (`crate::host`), and
  `partition` re-exports them. `BlockServer<H: WorkerHost>` takes its host in
  `BlockServer::open(dir, config, lookup, host)`. A network needs one host, cloned, so
  that workers get addresses of their own: the load tool and the tests on
  `LocalNetwork` now share one.
- **No file paths cross a message.** The worker is started with the server's
  directory, and finds a job's files from the block id and the job id:
  `<block>.open`, `<block>.<job>.build` and `<block>.<job>.fetch`. So `BuildSealed`
  carries the job id, the block id, the chunk size, the sync setting and the rows in
  pieces, and `CheckSealed` the job id, the block id and the sync setting. A copy's
  own request id names its temporary file and is the id of its check.
- **One answer for both jobs**, `SealedBuilt { job, outcome }`, where the outcome is
  the sealed file's length, checksum, codec and one piece of its chunk table, or the
  damaged ids, or a failure. Rows and table pieces are in `wire/disk.rs`
  (`RowPiece`, `RowPieces`), with a total and a fingerprint as id lists have, and
  three rows a piece in tests.
- **Damaged ids** in one answer are cut to what fits in a frame. The rest are found
  when the build runs again.
- **The worker reads the open file whole**, which is at most the hard limit, rather
  than one read for each allocation.
- **A repeated build job** is answered again from the worker's last answer, once for
  its whole resend: only its first piece brings the answer.
- **A cancelled job's clean-up** deletes its temporary file again and, if the block
  has been dropped meanwhile, its open file, whose first deletion may have failed
  while the worker read it.
- **Tests that call the handlers directly** use `BlockServer::open_inline`, with the
  test-only `NoHost`: each job is done at once, in the handler, by the same
  `DiskWorker` the thread runs, so these tests see a build finish within the
  message that starts it, as before.
- **`disk_timeout`** is a field of `BlockServerConfig`, 10 s by default and 1 s in
  `tiny_server_config`.
- **Builds spread over the servers** (load-findings section 1): after the most ids
  and the failed builders, the server with the fewest builds under way, then
  `(block_id + position) % set size`. **The position is in address order**, not in
  the order the set was placed. The lookup service places each block's set one
  server further round, so taking the position in the placed order cancels the turn
  and every block goes to the same server. `builds_spread_over_the_servers` found
  this.
- **Sealed files are version 2** (load-findings section 4, its format only): the
  footer gains a metadata checksum over the header, the dictionary, the chunk table
  and the footer's other fields. The builder writes only version 2. Version 1 files
  are still read. Startup still reads every file whole; reading only the metadata,
  and the scrub, are load-findings build step 3.

New tests: the rows in pieces (2), the metadata checksum and reading version 1 (2),
the worker's jobs with a host that starts no thread so the test plays the worker (a
build put in place, one job at a time with resends and a replaced worker, cancelled
jobs that only clean up, a copy checked before it is put in place), and the spread of
builds. Every seal test in `cluster_tests.rs` now runs with a real worker on a hosted
thread. Two more tests cover the cancellations: a `Build` with a later attempt, and
`Allocations` ignored, while the worker has the build; a `Fetch` of another version
while it checks a copy; and a copy landing while a build of the same block waits. Not
covered: a copy that lands while the worker has the build itself, which one job at a
time cannot bring about, and a failed deletion of the open file when a copy replaces
it, which is tried again only at startup.

Expectations changed:

- **The cluster baseline is recorded again**, the one time this plan allows: from
  `(5564, 819, 19, 23, 773)` to `(5854, 902, 23, 27, 859)`. The jobs and answers are
  new frames, builds go to other servers, and sealed files are four bytes longer.
- **Five tests find a copy's temporary file by its block's prefix**, since its name
  now carries the copy's id: `a_source_without_the_file_is_reported_and_another_is_named`,
  `a_drop_stops_a_copy_under_way_and_removes_its_file`,
  `a_freeze_stops_a_copy_of_an_older_version`, `a_copy_from_a_silent_source_gives_up`
  and `a_copy_counts_its_resends_afresh_after_progress_or_a_new_source`.
- **Server 1 holds the most where a test needs it to build.** Ties no longer go to the
  lowest address, so the setups that sealed a block "as if server 1 built it" now give
  server 1 one id more than the others: `seal_by_hand` (used by eight tests),
  `seal_four_ids` (two), and the setups of
  `blocks_no_client_had_written_yet_can_be_sealed_again` and
  `a_sole_holder_whose_file_is_cut_short_is_sealed_again_once`. Each still asserts
  that server 1 builds, and every scenario is otherwise as it was.
- **The partition model's checker retries a read that fails `Unavailable`**, up to ten
  times, as `check` already did for the head. With builds spread, the run's frames
  changed, and in one of them a reader lost three `Locate` round trips in a row to the
  faulty network's drops (seen in a trace: two replies and one request dropped), which
  the checker took as fatal. What it checks is unchanged.
- `startup_tidies_the_directory` also plants temporary files named by job, which are
  deleted too.

#### Step 3: the numbers

On the second machine, 18 November 2026, `all` and a second `seals` run, with the disk
probe at 1.3 ms a synchronous write before and 1.7 ms after, a faster state than
during step 2.

| Seals: 64 KiB writes, 4 clients | Step 1 | Step 2 | Step 3 |
| --- | ---: | ---: | ---: |
| Writes a second | 217 | 202 | 240, 237 |
| p99 | 230 ms | 236 ms | 75 ms, 78 ms |
| Slowest write | 735 ms | 441 ms | 162 ms, 188 ms |
| `Build` on the service thread | 373 ms | 397 ms | 0.15 to 0.35 ms |
| Last `SealedPiece` of a copy | up to 293 ms | up to 304 ms | up to 9 ms (once 56 ms) |
| Servers that built | one | one | all three (2, 3, 3) |

- The service thread now spends at most about 10 ms on a seal message:
  `SealedBuilt`, which renames the file and swaps the block, takes 4 to 10 ms.
- **The writes that still wait 100 to 190 ms** wait at the sync point, not in a
  handler: the block servers' slowest syncs took 151 and 180 ms in the two runs, and
  their held replies waited 152 and 181 ms, against 162 and 188 ms for the slowest
  writes. The likely reason is that the worker writes and syncs 32 MiB on the same
  SATA disk at the time; that was not measured.
- **Commits in `all` depend on what ran before them**, for a reason not established.
  In `all`, commits come straight after the seal scenario, which leaves a temporary
  cluster of about 1 GiB to delete and its files to write back, and 1 client committed
  42 a second. Run on their own just after, commits
  were 110 and 113 a second with 1 client (step 1: 101), 88 and 85 with 4 clients on
  1 partition (86), and 160 and 162 on 4 partitions (150). Commits on the first
  machine are unchanged (342, 253 and 491 a second).
- Writes on their own: 526, 509 and 1,528 a second with 1, 4 and 16 clients (step 1:
  497, 411 and 400), with the disk in its faster state.
- **`read-data` on the cold data set**, whose sealed files were all written before
  step 3, in version 1: every read was answered, so version 1 files read in practice
  as well as in the unit test. Reads alone: 4,524 a second, p50 780 µs, as in step 2.
  Reads with 4 writers: 1,014 a second, p50 3.21 ms, slowest 90 ms (step 2: 906 a
  second, slowest 473 ms), and the writes beside them 321 a second, slowest 160 ms
  (step 2: 278, slowest 505 ms). Starting the cluster still took 254 s.

### Step 4: several writes in flight

Built as section 7 describes, together with build step 4 of
`docs/load-findings-plan.md` (waiting out `NoServers`). Where it differs:

- **A window runs on into the next block without using up an attempt.** Section 7
  says an allocation fails once `max_attempts` blocks have not stored it. A block that
  stored some of the window and then had no room for the rest (`Full`) does not count
  against the rest. Taken as written, the rule fails any window that needs more than
  `max_attempts` blocks: the partition worker's client and the threaded partition test
  use the default 4 MiB window against test servers whose blocks hold 1.5 KiB, so their
  flushes would fail. Each block that counts this way stores at least one allocation,
  so a window still ends. A window of one is unchanged, since a block that stored
  nothing always counts.
- **`write` is a window of one**, and sends the same frames as before, in the same
  order and with the same request ids, so the cluster baseline passes unchanged. The
  check for a block too large for any frame still comes before registering.
- **Within a window, every frame is encoded before the first is sent**, so they reach
  the servers close together and share their sync points.
- **`ClientStats::batches`** counts each block a window tried, and each single write.
- **The partial flush makes its blocks first, then writes them with one
  `write_many`.** Leaves: the marked leaves' pieces are gathered in one pass and put in
  place in a second pass over the same paths. Pieces of one leaf that were not written
  stay in memory as one dirty leaf, never larger than the leaf they came from.
  Branches: the parts are made as *queued* branches (a `queued` flag on `Branch`, set
  only while the partial flush runs), then written together. Marked branches have no
  dirty child, so all of them can go in one batch, whatever their level.
  - A part that is not written stays in memory as a dirty, settled branch, since it is
    already a legal block. Before, what was left of a branch after a failed write
    stayed as one unsettled branch.
  - A queued part counts as an untouched neighbour when a later branch is pooled, as a
    written part did. The pool then takes its entries from memory and the part is never
    written, where before the part was written, read back from the store and written
    again inside the pool, which left its first block unreferenced. In the B-tree
    tests this happened 31 times.
  - After a failed read of a neighbour nothing more is queued, as before, but what was
    queued is still written.
- **Test clients' windows are 512 bytes** (`sim_client_config`), the gap between
  `tiny_server_config`'s soft and hard limits, as the default 4 MiB is the gap between
  32 and 36 MiB. So B-tree flushes in the cluster tests use several windows.
- **`NoServers`** (load-findings section 5): `next_block` has the budget a `call`
  has, `max_attempts` sends `request_timeout` apart, taken as time for each
  `NextBlock`. On `NoServers` it waits half a `request_timeout` and asks again, within
  that time, so it can send more than `max_attempts` requests: up to six with three
  attempts. Silence is handled as before, `max_attempts` sends.
- **The append plan's `appended` flag** is not built yet, so there is nothing to carry.
  The leaves that a `write_many` batch did not write are put back in
  `write_marked_leaves` (`btree/pressure.rs`), which is where the append plan has to
  carry the flag.
- **The load tool** gains `--batch N`, the allocations each client writes together in
  `writes` and `seals`, and a `flushes` scenario: a tree of `--mib` MiB (16 by default)
  flushed whole, then with 1% of its records changed, five times, once with 4 MiB
  windows and once with windows of one byte, which writes one block at a time as every
  flush did before. `all` runs it last.

No test's expectation changed. The 303 tests from step 3 pass as they were, the two
baselines and `a_retried_flush_carries_on_from_where_it_stopped` among them. The
plan expected that writing a level at a time might move which write a failure test
sees fail. None of the B-tree's failure tests depends on it: they check the contents
and the retry, not which write failed. On the partial flush, batching keeps the order
of the writes, except that a part pooled into a later branch is no longer written
first.

New tests, in `block_store/cluster/tests.rs`:

- `write_many_sends_each_window_together_and_keeps_the_order`: windows of five, one
  batch each, sequence numbers in order, and an empty `write_many` that does not
  register.
- `a_window_runs_on_into_as_many_blocks_as_it_needs`: 40 allocations over more blocks
  than `max_attempts`.
- `a_window_writes_again_only_what_not_every_server_stored` (the plan's test of a batch
  with some failed allocations): one server has room for two of four, and only the
  other two go to a new block.
- `a_failure_stops_the_windows_after_it`: the windows after a refused allocation are
  not sent; in the same window, an `Ok` follows the `Err`; a block too large for a
  frame ends the window before it.
- `a_flush_sends_each_levels_writes_together` (the plan's test of a flush): one batch
  for the leaves and one for each level of branches, for a whole tree and for one
  edit.
- `a_write_waits_out_no_servers_while_a_lost_server_comes_back` and
  `a_write_gives_up_on_no_servers_once_its_budget_is_spent` (load-findings section 5):
  the client on a hosted thread while the lost server starts again, and the budget of
  three 100 ms timeouts spent before it fails, and less than another one.

Not covered by a targeted test: a window of several allocations in which a server
does not answer, the case in which a block does count against the window's
allocations. Only the model tests on a faulty network and the worker cut off from the
block servers reach it.

The queued-part code runs often in the B-tree tests: counted with prints that were then
removed, 83,187 parts were written, 249 writes of a part failed, and 31 times a branch
was pooled with a queued part.

#### Step 4: the numbers

On the second machine, 18 November 2026: `all`, then `writes` and `seals` with
`--batch 16`, `flushes --mib 64` and `seals` again, then `commits` on its own. The
disk probe gave 1.2 ms a synchronous write before the first set and 3.1 ms after it,
then 1.5 and 1.8 ms around the commits.

Flushes, what this step is for. One block at a time is how every flush wrote before
this step.

| Flush | 4 MiB windows | One block at a time |
| --- | ---: | ---: |
| A 16 MiB tree, whole | 452 ms (35 MiB/s) | 12.9 s (1.2 MiB/s) |
| The same, 1% of its records changed, p50 of 5 | 20 ms | 106 ms |
| A 64 MiB tree, what the edits' partial flushes left | 904 ms | 21.0 s |
| The same, 1% changed, p50 of 5 | 38 ms | 528 ms |

- One block at a time, each block waited for a sync on all three servers: about 3 ms
  a block in the 16 MiB tree's whole flush. With windows, the servers took 75 to 83
  frames a batch over the six flushes, and at most 256, `max_batch`. A 4 MiB window of
  4 KiB leaves is 1,024 frames to each server, so it shares four syncs, not the one
  that assumption 10's `max_batch_bytes` of 8 MiB was chosen for: `max_batch` binds
  first. Both defaults are (agreed), so they are as they were.
- The 64 MiB tree is as large as the tree's memory budget, so partial flushes wrote
  part of it during the edits, which were not timed. Its rows are the flush of the
  rest, not of 64 MiB, so no rate is given.
- On the first machine, the 16 MiB tree flushed in 143 ms against 2.09 s, and with 1%
  changed in 3.8 ms against 34 ms.

Writes of 4 KiB allocations, 16 to each `write_many` (`writes --batch 16`):

| Clients | 1 | 4 | 16 |
| --- | ---: | ---: | ---: |
| Allocations a second, one a write | 527 | 503 | 1,457 |
| Allocations a second, 16 a write | 2,862 | 4,525 | 8,275 |
| p50 of a write of 16 | 5.7 ms | 12.9 ms | 27.5 ms |
| Frames a server batch, 16 a write | 11 | 32 | 124 |

On the first machine: 10,256, 19,909 and 30,741 allocations a second with 16 a write,
against 1,773, 1,875 and 7,350 with one.

Seals with 16 allocations of 64 KiB to each write (1 MiB), 4 clients: 47.8 MiB/s,
against 16.4 and 15.3 MiB/s with one a write in the same set, and 28 blocks sealed in
20 s. A write of 16 took 62 ms at p50, 265 ms at p99 and 399 ms at most.

- **The slow ones wait in three places**, each seen in the counters, though no single
  write was traced through all three. The lookup service's syncs took up to 162 ms,
  and its held replies waited as long. `NewBlock`, which creates and syncs a block's
  file in the handler, took up to 141 ms. `WriteTo`, which only appends, took up to
  94 ms in its handler, so the append itself waited in the operating system. A window
  that runs on into a new block meets all three: `NextBlock` behind the lookup
  service's sync, `NewBlock`, then the sync for its writes. All three servers and the
  lookup service share the one SATA disk with the disk workers' 32 MiB sealed files,
  and at 1 MiB a write the blocks fill about three times as fast as with one
  allocation a write.

The scenarios that write one allocation at a time are as in step 3, as expected:
writes 527, 503 and 1,457 a second (step 3: 526, 509 and 1,528); seals 262 and 244 a
second, p99 77 and 81 ms, slowest 145 and 156 ms (step 3: 240 and 237, 75 and 78 ms,
162 and 188 ms); reads as before.

Commits flush through a B-tree, so they gain a little. On their own: 115, 102 and 197
a second with 1 client, 4 clients on 1 partition and 4 on 4 (step 3 on their own: 110
to 113, 85 to 88, 160 to 162). In `all`: 69, 102 and 195. The 1-client dip in `all`,
straight after the seal scenario, is smaller than step 3's 42 a second, and still not
explained.

### After step 4: reads that miss the page cache, for step 5's gate

Build step 3 of `docs/load-findings-plan.md` makes a block server read only its sealed
files' metadata at startup, so a restart no longer fills the page cache with them. Its
notes have the numbers. For section 8's gate, on the second machine:

- **A read that misses the cache keeps the block server's thread waiting for the
  disk.** Measured on small data sets whose pages were dropped file by file, as a
  restart of the machine would, then read again once every file had been read:

  | Data set | `Read` on the service thread, p50, missed | The same, in the cache |
  | --- | ---: | ---: |
  | 256 MiB of 4 KiB allocations | 328 to 360 µs | 98 µs |
  | 2 GiB of 64 KiB allocations | 2.10 ms | 492 µs |

  Reads alone of the 4 KiB set: 6,007 a second missed, 21,097 in the cache.
- **On the 122 GiB data set**, larger than memory, with the scrub held back, a 4 KiB
  `Read` took 492 µs at p50, and each server was 73% busy at 1,500 reads a second.
  That these were misses is inferred: it is more than the dropped 4 KiB set's 360 µs
  and five times its cached 98 µs. With 4 clients writing beside the readers, a
  `Read` took 852 µs at p50, and the writes' held replies waited 5.8 ms at p50 and
  19 ms at p99.
- **With the scrub at its default of 16 MiB a second** on each of the three servers,
  48 MiB a second from the one disk, reads alone fell from 4,505 to 4,207 a second,
  and the writes' p99 rose from 27 ms to 72 ms. That is one pair of runs.

### Step 5: read workers

Built on 19 November 2026, after the gate (answers 12 and 13): the read pool, without
the cache.

- **`BlockServerConfig::read_workers`**, 4 by default and 2 in the tests' tiny config.
  At 0 a server reads sealed blocks on its own thread, by the code that did so before.
- **`block_server/reads.rs`**: the pool's state in the server, the worker's loop
  (`run`) and the job itself (`read_job`). Workers start through the server's
  `WorkerHost` as they are needed, up to `read_workers`; each has one job at a time,
  and the jobs beyond wait in the service, as section 8 says, in the order below. A
  job not answered is sent again every `retry_interval`, and a worker that has not
  answered within `disk_timeout` of being handed its job is stopped and replaced, as
  the disk worker is. A worker opens the file for each job and holds none between
  jobs.
- **Two messages**, `ReadJob` and `ReadDone` (tags 38 and 39, 71 variants), with
  `ReadTask` and `ReadOutcome` in `wire/disk.rs`. A job names the file by block id and
  a range of it, and says what to make of the bytes: either the bytes as stored, sent
  back to the server, or the answer to a client's read, which the worker sends the
  client itself (answer 16, below): the chunk as stored, or the allocation found in
  it, which the worker checks, decompresses and searches, so that the chunk's
  checksum is taken off the server's thread too.
- **What goes to the pool**: a client's `Read` of a sealed block, and another server's
  `ReadSealed`, a piece of a sealed file it copies. Section 8 speaks only of clients'
  reads; pieces are reads of the same files, and took 517 µs each on the server's
  thread during the `write-data` run (14,926 of them on one server). Reads of open
  blocks stay on the server's thread: they are of data written lately, so they are
  likely in the page cache, and an answer may have to wait for the sync point. So do
  `FetchAllocations` and the check of a sealed file that a failed piece makes.
- **Answers**: a client's comes from the worker (answer 16), a piece's from the server
  at the sync point, as before. An allocation id before a sealed block's first chunk
  is answered `NotFound` at once, with no job.

#### Workers answer clients directly (answer 16)

Built after the first numbers below showed reads beside writers 2.2 to 4 times
slower. A worker sends its reply to a client's read straight to the client, from its
own address, under the client's request id, and then tells the server only that the
job is done (`ReadOutcome::Answered`), so the reply no longer waits for the server's
thread. The client needed no change: it takes a reply by its request id from
whichever address sends it, and so do the test helpers that read from one server.
A read that fails still goes back to the server, which decides as before: no answer
if the block is unchanged, the read done again if it changed. Pieces still go
through the server, which checks the version. A job sent again may be answered
twice, and the client takes the first answer. The worker still gets its next job only
once the server has heard it is done, which beside writers waits for the sync; so a
server hands out at most `read_workers` reads in a sync cycle. With real sockets, a
worker would write to the client's connection.

#### The order jobs wait in (answer 15)

Clients' reads go ahead of pieces, each kind in the order it came. Once the first
piece waiting has waited `retry_interval`, after which its copier asks again, pieces
and clients' reads take turns, one each, so that a copy is not starved by constant
reads and a backlog of pieces holds a client's read up by one piece at most. A server
that asks again for a
piece a job already reads for it, waiting or with a worker, gets no second job: that
job answers once, under the latest request's id, which is the one the copier matches
a `NotFound` to (it matches a piece by block and offset).

At first all jobs waited in one queue in arrival order. With one worker a server, the
cluster model test failed on seed 6 with a read `Unavailable`: a server back from a
power loss copied many blocks from one source at once, one piece of each at a time,
and asked again for those not answered, so 29 pieces queued ahead of a client's read
on the source, whose 50 ms request timeout ran out on every server it tried. In the
simulator a job costs two frame latencies of 1 to 6 ms, so a worker does far fewer
jobs a second than a real one, but a copy holding up clients' reads is a real risk.
The first version of this order sent every piece that had waited `retry_interval`
ahead of clients' reads. With the whole suite run once with one worker a server it
passed, but with both model tests run over 8 times their seeds (64 for the cluster's,
24 for the partition's) it failed on seed 28: about nine pieces had all waited, and
all went ahead of a client's read. Taking turns fixed that seed. Seed 6 then failed
for another reason: the simulator drops one frame in 40 on every link, the link
between a server and its worker included, and a lost job waits `retry_interval`
(100 ms in the tests) for its resend while the test client gives a server 50 ms. With
one worker the server has none other to give the client's read to. In the real system
that link is a channel in one process and loses nothing; making the simulator's
lossless would change the frames the cluster baseline counts. With the tests' two
workers both model tests passed over the 64 and 24 seeds, and the whole suite passed
ten runs in a row.

After answer 16 the cluster model test fails over the wide seeds on one, seed 42,
with two workers; with none it passes all 64. A read through a worker crosses one
more of the simulator's lossy links than a read on the server's thread (the job), and
in seed 42 the one holder up lost a frame of each of the client's two tries, each
then waiting `retry_interval` for its resend, while the other holders did not answer
within the client's 50 ms either. Tried and not kept: making the simulator's links
between a service and its own workers lossless, as channels in one process are. With
it two workers pass all the wide seeds, but one still fails (seed 9), and the cluster
baseline counts different frames, `(5705, 889, 22, 26, 847)` against the recorded
`(5854, 902, 23, 27, 859)`. The test's own 8 seeds pass, and the suite passed ten runs
in a row.

#### Wait or abandon (section 8's open question)

The server does not wait for the reads under way before it renames, replaces or
deletes a sealed file. The standard library opens files with `FILE_SHARE_DELETE` on
Windows, so a set-aside, a copy put in place over another version and a delete all
work while a worker holds the file, and the worker goes on reading the version it
opened, on Linux as on Windows: `a_sealed_file_can_be_set_aside_replaced_and_deleted_while_a_reader_holds_it`
checks both and passes on the development PC and the second machine. Section 8's worry
came from the server's own handles, which it still closes first. What a worker reads
after a change is still safe to send: an allocation's bytes never change, and a chunk
goes to the client with the checksum it is checked against, so a chunk read from
another version at an old offset is found damaged and the client asks another server.
Two cases are answered differently from a worker's outcome:

- a client's read that **fails** after its block changed is done again as a new read,
  so it is answered `NotFound` once the block is gone, from the open block after a
  set-aside, or by a job on the new version. Silence would cost the client its whole
  `request_timeout`. A failed read of a block unchanged gets no answer, as on the
  server's thread.
- a **piece** is sent only if the version it was asked from is still held when the
  worker answers, and is otherwise answered `NotFound`. A piece whose worker timed out
  gets no answer while the version is held, and the file is not checked, since a slow
  disk is not damage.

#### Read jobs leave at once (answer 14)

`Outbox::send_now` is new, and a read job goes out with it rather than waiting for
the batch's sync point. At first jobs were held like every other request, and each
read then waited for the sync point before its worker saw it: under writes that sync
is an `fsync`, so reads waited behind the disk exactly as before. On the development
PC, with 4 readers and 4 writers, reads went from 1,542 to 2,454 a second with the
jobs sent at once. A job reads only sealed files, which are durable, so it breaks
nothing the hold rule protects; but section 4's list of immediate messages, marked
agreed, names only replies to reads. This adds the step of a read that goes to a
worker. Built before asking; you accepted it once built (answer 14).

#### The simulator: a waker for each thread

The pool made the B-tree's `model_on_a_cluster` take 107 s rather than 14 s on the
development PC. Every read of a sealed block now passes the turn to a worker's thread
and back, and the simulator woke every waiting thread (`notify_all` on one condition
variable) each time the turn changed hands, with five more threads for each block
server. Each thread now waits on a condition variable of its own, and handing the turn
on wakes only the thread it goes to. Which thread gets the turn is decided as before,
so seeded runs are unchanged, and both baseline tests pass unchanged. That took the
test to 64 s. The rest is the hand-offs themselves, two for each read, which cost real
time on the development PC: 49 s with one worker a server.

#### Tests

New, in `block_server/tests/reads.rs`: the platform check above; jobs one to a worker,
at most `read_workers`, the rest waiting and handed out in order as workers answer,
answers in the order workers give them; reads of open blocks and before a sealed
block's first chunk answered at once with no worker, and all reads with
`read_workers` at 0; every kind of read (allocation, chunk with its neighbours, an id
missing inside a chunk's range, a damaged chunk) answered the same through a worker
as on the server's thread; a silent worker sent its job again and replaced, with late
answers, answers from another address and answers for another job ignored; a read
whose block is dropped meanwhile; a worker on its own thread answering and ending
when closed; a piece cut at the file's end, held for the sync point and sent only
while its version is held; a piece whose worker times out; clients' reads ahead of
pieces until a piece has waited; a backlog of pieces taking turns with clients'
reads; and a repeated request for a piece read once. With answer 16 the tests that
play workers take a client's reply from the worker, check that the server then sends
the client nothing, and check a worker on its own thread replying to the client from
its own address under the client's request id.

Tests that call the handlers directly (`open_inline`) do each read job at once in the
handler, as they do disk jobs, so they now go through the pool's answers. The
simulated clusters use hosted worker threads.

**Tests changed**, none weakened, no expectation changed:

- `a_cluster_run_matches_the_recorded_baseline` sets `read_workers: 0` (answer 13);
  its recorded numbers are unchanged, and it passes.
- `model_on_a_cluster` reads through two workers in one run in 8, and on the servers'
  threads in the others, as all its runs did before: with workers in every run it took
  64 s. It now takes 20 s.
- `a_build_waits_for_the_worker_and_the_server_puts_the_file_in_place` and
  `a_copy_is_checked_by_the_worker_before_it_is_put_in_place` set `read_workers: 0`:
  they play the disk worker by hand, and their reads of the sealed block would go to
  a read worker nobody plays.
- `a_server_keeps_at_most_max_open_files_sealed_files_open` sets `read_workers: 0`:
  through workers, clients' reads hold no file, so the bound would be checked only for
  the other reads.
- `a_sealed_file_held_by_another_program_is_kept` (Windows) and
  `an_unreadable_sealed_file_is_set_aside` now run with no workers and with two.

**Mutations**, each caught (and for the turns, six more: never a piece's turn, the
turn kept after a piece, waited pieces always first, pieces first, no ageing, ageing at
once, all by the turn tests; and for answer 16, eight: the worker sending the client
nothing, the reply under the job's id rather than the client's, an answered read
taken for a failed one, neighbours ignored, a damaged chunk reported missing, the
reply sent to the wrong address, a failed read after a change not done again, and a
job held for the sync point): an answer accepted for a job the worker does not have, or
from an address that is no worker; a failed read after a change not done again; a
piece sent whatever the version; a timed-out piece's file checked; no resend; no
timeout; one worker more than `read_workers`; a busy worker handed a job; a damaged
chunk reported missing; a client's answer held for the sync point (before answer 16); a job held for the
sync point; a piece not cut at the file's end; waiting jobs not handed out at a tick;
pieces ahead of clients' reads, no ageing, ageing at once, no sharing of a repeated
piece, sharing under the old id, and sharing across servers (all by the new tests);
and a worker sending a byte short (by 8 of the cluster tests, so the simulated
clusters do read through workers).

The suite takes 25 to 28 s on the development PC, from 16.8 s at `173ced2`. The time
goes to the two model tests on simulated clusters: `model_on_a_cluster` from 13.6 to
20.3 s, and `the_model_with_faults` from 4.0 to 8.3 s; no other test changed. Each
read through a worker hands the simulator's turn to the worker's thread and back, and
each hand-off wakes an OS thread: counted in `the_model_with_faults`, 35,244 jobs
added about 64,000 hand-offs and 4.1 s, about 65 µs each on the development PC.
434 unit tests and 3 doc tests pass (433 on the second machine, where one Windows test
does not run), ten runs in a row on the development PC, and clippy and fmt are
clean.

The load tool has `--read-workers N` (4 by default), and prints the count with the
machine.

#### Step 5: the numbers

Taken on the second machine on 19 November 2026 with `~/db_work/step5-ab.sh`: the
load tool built from `173ced2` (kept as `~/db_work/db-before`) against the read pool
with its default 4 workers a server, interleaved, twice, with each data set's pages
dropped before a "missed" run and read whole before a "cached" one, and the scrub held
back. The binary measured predates answer 15: the pass with writers seals blocks, so
it read some pieces (17 to 34 for each server and pass), in arrival order with
clients' reads. Each pass reads for up to 60 s; the writers are 4 clients writing
4 KiB allocations one at a time. Both rounds are shown, before → after. The `dd` probe
gave 1.1 to 2.3 MB/s over the runs.

Reads alone, a second, and their p50:

| Data set | Readers | Before | After |
| --- | ---: | ---: | ---: |
| Cold, 122 GiB of 4 KiB, missed | 4 | 4,363 / 4,381 (839 µs) | 7,251 / 7,278 (550 µs) |
| | 12 | 5,517 / 5,522 (1.95 ms) | 14,128 / 14,126 (818 µs) |
| | 32 | 5,995 / 5,958 (4.7 ms) | 15,629 / 15,604 (1.87 ms) |
| 256 MiB of 4 KiB, missed | 4 | 4,984 / 4,919 | 8,802 / 8,838 |
| 256 MiB of 4 KiB, cached | 4 | 21,150 / 20,916 (173 µs) | 25,135 / 25,042 (154 µs) |
| 2 GiB of 64 KiB, missed | 4 | 975 / 1,037 | 1,943 / 2,086 |
| 2 GiB of 64 KiB, cached | 4 | 1,076 / 1,152 | 2,912 / 2,028 |

- **Reads that miss the cache** go 1.7 to 2.6 times as fast. With 32 readers the
  three servers read about 15,600 a second from the one disk, near the 17,000 the
  `pread` probe found it gives, with the machine 42% busy and 46% waiting for I/O, so
  the disk is the limit. A read on the server's thread took 492 µs at p50 before (918
  µs beside writers); it now takes 7 µs there, and 8 µs for the worker's answer.
- **Reads alone in the page cache got faster too**, by 19% for 4 KiB, since the
  chunk's checksum and unpacking left the server's thread. Beside writers they got
  slower, below, which is answer 12's condition for the cache in that case.

Reads beside 4 writers, a second (reads; writes):

| Data set | Readers | Before | After |
| --- | ---: | ---: | ---: |
| Cold, missed | 4 | 1,086; 361 / 1,012; 320 | 376; 330 / 375; 330 |
| | 12 | 4,532; 96 / 4,592; 96 | 1,176; 357 / 1,010; 311 |
| | 32 | 5,633; 35 / 5,600; 35 | 1,437; 290 / 1,406; 282 |
| 256 MiB of 4 KiB, missed | 4 | 1,357; 438 / 1,119; 354 | 380; 325 / 408; 345 |
| 256 MiB of 4 KiB, cached | 4 | 1,132; 365 / 1,066; 337 | 411; 345 / 413; 352 |
| 2 GiB of 64 KiB, missed | 4 | 531; 145 / 546; 152 | 255; 203 / 248; 200 |
| 2 GiB of 64 KiB, cached | 4 | 589; 148 / 574; 149 | 265; 205 / 247; 198 |

- **Writes beside many readers are no longer starved**: with 12 and 32 readers they
  rose from 96 and 35 a second to about 300.
- **Reads beside writes got slower**, by a factor of 2.2 to 4, whether they miss
  the page cache or not: with 4 readers on the cold set, from about 1,050 a second at
  3.0 to 3.3 ms p50 to 375 at 9 to 10 ms, and on the 256 MiB set in the cache from
  about 1,100 to 410. The servers are 99.6% busy, against 95.6%, nearly all of it in
  the sync point's `fsync`, which took 6.29 ms at p50 against 3.41 ms.

With the final code, the cold set, 4 readers, by `--read-workers` (one run each;
reads a second alone, and reads; writes beside 4 writers; block-1's sync at p50 beside
the writers):

| Read workers | Alone | Beside writers | Sync p50 |
| ---: | ---: | ---: | ---: |
| 0 | 4,336 (844 µs) | 1,046; 335 | 3.41 ms |
| 1 | 4,389 (828 µs) | 343; 389 | 5.24 ms |
| 4 | 7,291 (546 µs) | 391; 341 | 5.24 ms |

(The final binary differs from the code here only in the order pieces wait: it sent
pieces that had waited ahead of clients' reads.)

- **0 workers gives the old numbers**, so `--read-workers 0` is a fallback for a mix
  of reads and writes today.
- **The slowdown beside writes is not the disk doing more at once**: one worker reads
  no more at once than the server's thread did, and gives the same rates as four. It
  is in how a read crosses the server's thread. On the thread a read waited for the
  sync under way, then was answered. Through a worker it crosses twice: its job leaves
  at once, the worker answers in well under a millisecond, and the answer then waits
  for nearly the whole `fsync` of the batch that handed the job out. The `fsync` is
  also slower with any worker, one included: a server's reads now run during its own
  sync, which on its thread they never did. Why that slows it by half is not isolated.
- **Section 5's condition to revisit a sync thread is met**: it says to revisit it if
  the service sits in its syncs while frames queue, and beside writers the servers are
  nearly always in an `fsync` while workers' answers wait.

Ways on, then: workers answering clients themselves, which was built (answer 16);
the cache, which answers its hits on the thread with no job, for the reads that hit
it (64 MiB a server); a sync thread (section 5); or `--read-workers 0` where writes
and reads mix.

#### Step 5: the numbers with direct answers

The same interleaved runs (`~/db_work/step5-ab2.sh`, results in
`~/db_work/results/step5-ab2.txt`), the old binary against the final code with
answer 16, twice. The `dd` probe gave 1.0 to 1.8 MB/s.

Reads alone, a second:

| Data set | Readers | Before | After |
| --- | ---: | ---: | ---: |
| Cold, missed | 4 | 4,349 / 4,368 | 7,394 / 7,411 |
| | 12 | 5,573 / 5,603 | 14,216 / 14,227 |
| | 32 | 5,960 / 5,910 | 15,661 / 15,654 |
| 256 MiB of 4 KiB, missed | 4 | 4,936 / 4,900 | 9,373 / 9,244 |
| 256 MiB of 4 KiB, cached | 4 | 20,955 / 10,222 | 23,197 / 15,910 |
| 2 GiB of 64 KiB, missed | 4 | 1,003 / 1,040 | 2,110 / 2,094 |
| 2 GiB of 64 KiB, cached | 4 | 1,008 / 1,073 | 2,569 / 2,575 |

(The cached 256 MiB runs varied between rounds on both sides.)

Beside 4 writers, a second (reads; writes), with the first numbers, whose answers went
through the server, for comparison:

| Data set | Readers | Before | Through the server | Direct |
| --- | ---: | ---: | ---: | ---: |
| Cold, missed | 4 | 1,069; 346 / 1,011; 321 | 376; 330 / 375; 330 | 764; 327 / 746; 320 |
| | 12 | 4,569; 97 / 4,623; 99 | 1,176; 357 / 1,010; 311 | 1,387; 303 / 1,509; 327 |
| | 32 | 5,649; 35 / 5,548; 35 | 1,437; 290 / 1,406; 282 | 1,661; 322 / 1,581; 310 |
| 256 MiB, missed | 4 | 1,119; 354 / 1,160; 369 | 380; 325 / 408; 345 | 797; 335 / 809; 343 |
| 256 MiB, cached | 4 | 1,075; 341 / 1,071; 338 | 411; 345 / 413; 352 | 818; 341 / 806; 336 |
| 2 GiB, missed | 4 | 540; 151 / 561; 153 | 255; 203 / 248; 200 | 422; 201 / 427; 203 |
| 2 GiB, cached | 4 | 526; 146 / 561; 153 | 265; 205 / 247; 198 | 407; 192 / 428; 204 |

- **Reads alone keep the pool's gains**, and are a little faster again.
- **With 4 readers beside writers, reads are back to 70 to 80% of the old rate**
  (about 750 a second on the cold set, against about 1,040 before and 375 with
  answers through the server), at 5.0 ms p50 against 3.1 ms before, and writes are as
  before or faster (by a third on the 64 KiB set).
- **With many readers beside writers the old rate is far off** (about 1,500 a second
  against 4,600 to 5,600), though writes are no longer starved (about 320 a second
  against 35 to 99). Here the server hands out at most `read_workers` reads in a sync
  cycle: block-1's sync took 6.8 ms at p50, so three servers with 4 workers each
  reach about 1,700 a second, which is what they did.
- **The sync point's `fsync` stays slower with workers**: 6.3 to 6.8 ms at p50 beside
  4 readers, against 2.9 to 3.4 ms before.

What would close the rest: letting a worker hold more than one job, so that the cap
per sync cycle rises (it departs from section 8, where waiting jobs stay in the
service); and the sync thread of section 5, which takes the sync off the server's
thread and so the cap with it.

#### After a review of step 5

An agent reviewed the whole step on 19 November 2026, with the code and the plan but
not these notes' conclusions. It found no severe bug, found the simulator's wakers,
the hold rule, `read_workers: 0`, the queues and the direct answers sound, and found:

- **A worker redid every resent job.** The server sends a job again every
  `retry_interval` until it hears it is done, and a worker remembered nothing, so
  with a disk slower than that, each repeat waiting in its inbox was another full
  read and another reply to the client, ahead of the next job, whose own repeats then
  grew, until the worker passed `disk_timeout` and was replaced (with reads of 1.5 s
  and the defaults, at about the fifth job). Fixed: a worker remembers its last job
  and what it sent (`ReadWorker`), as the disk worker does, and answers a repeat from
  that without reading.
- **No test replaced a block's version**, so three version checks could be dropped
  with every test passing. Two tests now do: a failed read of a replaced version is
  done again on the new one, and a piece of the old version is answered `NotFound`
  while a request for the new version's piece at the same offset gets a job of its
  own.
- **A shared piece took the request that arrived last**, so a late repeat of an older
  request could leave the job answering a `NotFound` under an id the copier no longer
  matches. Fixed: it keeps the newest request id.
- **Left as documented:** a client's read queued before a version replacement can
  read the new file at the old chunk's offset; the client finds the chunk damaged and
  asks another server, but if that pass fails too, its read ends `Corrupt` rather than
  `Unavailable`. It needs a replacement and every other holder failing; checking each
  chunk's checksum on the worker would cost every read with its neighbours.
- **Docs:** a doc comment in the simulator moved onto the new function, the `Order`
  paragraph of section 4 (read jobs are immediate too), the doc of `read_workers`
  (workers also read pieces) and a test's doc. `CLAUDE.md` waited for the tidy-up.

Each fix has a test that fails without it (mutations run: the version check of a
failed read, of a piece and of a shared piece dropped, the latest request kept, the
worker's memory dropped).

### Step 6: tidy-up

Done on 19 November 2026: `CLAUDE.md`'s Architecture section covers step 5 (the read
workers, `send_now`, the simulator's wakers, the tests, the load tool's
`--read-workers`) and lists `docs/sync-thread-plan.md` as the plan not built yet; the
block-services plan's assumptions 11 and 12 say where this plan took them up; the
partition plan's section 18 lists pipelined commits; and section 12 here lists what
step 5 left (the block cache, workers holding more than one job) and the sync thread.

### After the review of steps 1 to 4: fixes

A review of steps 1 to 4 and of the load-findings plan, on 18 November 2026, found
these in this plan's steps. Each fix has a test that fails without it.

- **Step 3 refused empty version 1 sealed files.** `parse` and `open_metadata` asked
  for 52 bytes, the shortest version 2 file, before reading the version. An empty
  block's version 1 file is 48 bytes, which the code before step 3 accepted. They now
  ask for 48, then for what the version needs. **An expectation changed:**
  `the_metadata_alone_opens_what_the_whole_file_opens` asserted that such a file is
  refused, as if that were the old behaviour; it now asserts that both ways open it.
  (Since overtaken: on 19 November 2026 the user had the version 1 reader removed,
  since nothing is deployed. Where these notes say version 1 files are still read,
  they no longer are: `CLAUDE.md`, "Project".)
- **Step 2: a failed sync inside a freeze was swallowed.** `freeze` syncs the block's
  file, appends included, and the handlers ignored its error. The sync point then
  synced the file again, and on Linux a second `fsync` after a write-back error can
  succeed, so a held `Written` could leave for an allocation that was lost. Now a
  failed sync of an open block's file makes every later sync of it fail, and a failed
  sync in a handler makes the service's next `sync` fail, so it stops, as the agreed
  rule says. `a_failed_sync_in_a_freeze_stops_the_service` makes the sync fail
  through a test-only registry, `test_support::failing_syncs`.
- **Small fixes:** the builder's turn computed `at + block_id` and could overflow for
  ids near `u64::MAX` (it now reduces the id first, which gives the same turns); the
  disk worker's doc said it never deletes, though it deletes its own temporary file
  after a failed write; and the flush and the partial flush now assert in debug builds
  that `write_many` gave one result for each block.
- The risks the review noted and that were not fixed are listed in
  `docs/remaining_work.md`, section 4.

### Follow-ups from step 1

The problems these runs found, other than the open-file bound, are planned in
`docs/load-findings-plan.md`: builds that all go to one server, primaries that all go
to one server, a location lookup for every commit, a startup that reads every sealed
file whole, writes that give up at once on `NoServers`, the order of waiting frames
and the tick in the runner, and a hang in the load tool. Its build order, which you
accepted, puts two of them beside step 2 of this plan; the builder's tie-break and
version 2 of the sealed file format beside step 3, where the cluster baseline is
recorded again once for those and this plan's own changes; the rest of the startup
change after step 3; one beside step 4; and two after step 4, before the client API
plan.

### Step 2: batched syncs

Built as sections 4 and 9 describe, with these differences. You accepted the first
three below, the settings, the restart after a crash and the tick that waits for
waiting frames, on 18 November 2026.

- **`RunSettings`** holds `tick_interval`, `max_batch`, `max_batch_bytes` and an
  optional `RunStats`, so `service::run(service, endpoint, &settings)` replaces both
  `run` and step 1's `run_measured`. `run` returns `io::Result<()>`, and
  `LocalNetwork::spawn` returns `JoinHandle<(S, io::Result<()>)>`: the service and
  why it stopped. `LocalNetwork::spawn_with` takes the settings and replaces
  `spawn_measured`.
- **A tick that is due waits for the frames already waiting.** Section 4's runner
  ticks at the end of the batch it took. Then a handler that stalls still has the tick
  run before the frames that arrived during the stall, which is section 6 of
  `docs/load-findings-plan.md`: a lookup service that stalled past
  `heartbeat_timeout` would count servers lost whose heartbeats wait in its channel.
  So when a tick is due at the end of a batch, the runner first takes the frames that
  are waiting and handles them, within the same bounds, then ticks. A stall with more
  than `max_batch` frames waiting still ticks after the first `max_batch`. The test is
  `a_tick_that_is_due_waits_for_the_frames_already_waiting`, which fails without the
  rule.
- **The byte bound is exact.** A frame that would take a batch past
  `max_batch_bytes` is kept and starts the next batch.
- **The counters of step 1 gained** `batches`, `largest_batch`, `syncs` (one sample a
  sync point), `immediate`, `released` and `held_waits`. The load tool prints them.
- **Flag writes.** `freeze` writes the flag, then syncs the whole file through the
  one function. The incomplete mark that `read_checked` sets on finding damage was
  written without a sync before, and still is, so it does not move the synced length.
  `mark_incomplete`, which only that call used, is gone.
- **Opening a file** cuts it if need be and then syncs it through the one function,
  with `sync_data` and only when syncing is on. Before, a file that was cut was synced
  with `sync_all` even with syncing off. A new log file is still synced under its
  temporary name whatever the setting, as before, and the one function runs after the
  rename.
- **Crashes restart the service at once.** Section 4 asked for `crash_server`,
  `crash_lookup` and `crash_partition_server` on `SimCluster`. Instead the simulator
  decides when a service crashes and how, so it also starts it again:
  `SimNetwork::add_restartable(id, tick, dir, open)` keeps the directory, whose files
  a power loss cuts, and the function that opens the service from them.
  `SimCluster::start_server`, `start_lookup` and `start_partition_server` use it. The
  crash rate is `SimConfig::crash_one_in`, 0 by default, and
  `SimConfig::crashing(seed, n)` is the faulty network with crashes. The model tests
  with faults use `CRASH_ONE_IN = 4000` (in `cluster_tests.rs`). `SimStats` counts
  `power_losses` and `process_crashes`.
- **The switches are environment variables** read when the tests start:
  `DB_BREAK_HOLD_RULE` makes the simulator send held messages before it may crash the
  service, and `DB_SKIP_SYNC_AT_OPEN` makes opening a file take it as synced without
  syncing it.
- **Not built:** delivering every frame due at the same instant to a service as one
  batch, which section 4 lists as something a test can choose. Every simulator batch
  is a batch of one.

New tests: the runner's held and immediate messages, a failed sync, batch bounds and
the tick order (on `LocalNetwork`); many writers against three block servers that
sync, on `LocalNetwork` threads, where each server's largest batch holds more than one
frame and every write reads back; a failed sync in the simulator; held replies for an
unsynced write, a resent write and a read of an unsynced allocation, and the sync when
a block server, a journal and a log are opened. Both baselines pass unchanged.

#### The two checks: the model tests do not fail

Run with `DB_BREAK_HOLD_RULE=1` and with `DB_SKIP_SYNC_AT_OPEN=1`, both model tests
with faults (`cluster_tests::the_model_with_faults` and
`partition_tests::model::the_model_with_faults`) **pass**. So the crash model, at the
rate the tests use, is too weak to protect either rule.

- The switches work. With `DB_SKIP_SYNC_AT_OPEN=1` the three tests of the sync at
  open fail, and with `DB_BREAK_HOLD_RULE=1` the simulator's failed-sync test fails.
- At one crash in 4,000 steps, each seed of the cluster model has 3 to 13 crashes,
  and each seed of the partition model 3 to 6. Most steps are ticks. To lose an
  acknowledged allocation with the hold rule broken, a power loss must strike the step
  that appended it and released its reply. The sync at open needs a longer sequence: a
  process crash with an unsynced tail, a resent write answered from the index, then a
  power loss before anything else syncs that file. How often either happens in a run
  was not measured.
- Even then, a loss on one member is probably repaired before the checks look. In the
  cluster model, blocks fill or age within a round or two, and a seal's union restores
  the allocation from the other two servers; a client's read finds it on another server
  meanwhile. In the partition model, a new primary is chosen by the most advanced log,
  so a member that lost an entry is outvoted. This reading is not verified.
- Raising the rate does not help. At one in 500 and one in 100, the models fail with
  the rules intact, on their progress checks, not on lost data: the cluster model
  keeps fewer than 50 writes, and the partition model cannot create its partition or
  find a primary. They fail the same way with the switches.

#### The two checks: targeted crash tests

You chose targeted tests, for one server and for the whole cluster, to make the two
checks fail. They are built on a hook in the simulator,
`SimNetwork::crash_on(id, crash, when)`. It crashes the service at `id` in the first
step that delivers it a message `when` accepts and leaves one of its files with bytes
not yet synced, after the handler and before the sync. A planned power loss
(`Crash::PowerLoss`) cuts every file back to exactly its synced length. A planned
process crash (`Crash::Process`) leaves them as they are.

| Test | What crashes | Rule |
| --- | --- | --- |
| `a_server_that_loses_power_while_appending_never_acknowledged_the_allocation` | one block server, power, in the step that appends; its own copy is read | hold |
| `every_holder_losing_power_while_appending_loses_nothing_acknowledged` | all three block servers, the same way; a client reads | hold |
| `a_server_restarted_with_an_unsynced_tail_keeps_what_it_then_acknowledges` | one block server: process, then power at its next write; its own copy is read | sync at open |
| `every_holder_restarted_with_an_unsynced_tail_keeps_what_it_then_acknowledges` | all three block servers, the same way; a client reads | sync at open |
| `a_member_losing_power_while_appending_has_told_no_client` | the only member of a partition, power, in the step that appends and commits | hold |
| `a_replica_restarted_with_an_unsynced_tail_keeps_the_entries_it_then_acknowledges` | a replica whose acknowledgement the commit needs: process, then power in its vote once the primary has stopped | sync at open |

- With the rules intact, all six pass. With `DB_BREAK_HOLD_RULE=1`, the three hold
  tests fail, and so do the two block-server sync-at-open tests, which rely on the
  hold rule too. With `DB_SKIP_SYNC_AT_OPEN=1`, the three sync-at-open tests fail, and
  so do the three earlier tests of the sync at open. Each fails on the data it was
  told was safe: the allocation or the committed record is gone.
- **For partitions, a power loss of every member cannot show the hold rule with three
  members.** A primary that lost power in the step that appends an entry is gone
  before it could collect acknowledgements, and one that did not lose power has synced
  the entry, and the election chooses the most advanced log. So the hold test uses a
  partition with one member, where the step that appends the entry also commits it.
- **For partitions, the sync at open shows only through a replica.** A restarted
  member is primary again only after an election, and its vote is a write whose sync
  covers the old tail. A replica that answers a resent `Append` from its log writes
  nothing, so that is where an unsynced tail can be acknowledged. The test stops the
  other replica, so the commit needs this one, and stops the primary before the power
  loss, so nothing repairs the replica.
- **The model tests with faults still pass with either switch.** The targeted tests
  are what makes the two checks fail.

#### Step 2: the numbers

On the second machine, the deciding one, `all` and `read-data` were run on 18 November
2026 with step 2 built. Its disk's speed moved a lot over the evening: a probe of 500
synchronous 4 KiB writes (`dd ... oflag=dsync`) took 1.9 ms a write before the second
run of `all` and 3.5 ms after it, and the first run of `all` was slower throughout. The
rows from `all` come from its second run. `read-data` ran once, just after the first,
slower run of `all`, so its cold-read rows come from that slower period. Differences of
tens of percent at low load are within that noise.

| Scenario | Step 1 | Step 2 |
| --- | ---: | ---: |
| Writes, 1 client | 497/s, p50 2.05 ms | 395/s, p50 2.53 ms |
| Writes, 4 clients | 411/s, p50 9.10 ms | 383/s, p50 10.5 ms |
| Writes, 16 clients | 400/s, p50 38.9 ms | **1,257/s**, p50 12.7 ms |
| Hot reads, 4 readers, with 4 writers | 525/s, p50 7.13 ms | 693/s, p50 5.78 ms |
| Cold reads alone (`read-data`) | 4,627/s, p50 760 µs | 4,524/s, p50 779 µs |
| Cold reads with 4 writers | 201/s, p50 17.5 ms | **906/s**, p50 3.48 ms |
| The writes beside them | 131/s, p50 26.4 ms | 278/s, p50 13.0 ms |
| Seals: 64 KiB writes, 4 clients | 217/s, max 735 ms | 202/s, max 441 ms |
| Commits, 1 / 1, 4 / 1, 4 / 4 | 101, 86, 150 /s | 72, 67, 104 /s |

- **With many writers, batches fill.** With 16 clients a block server's batch held 9
  to 10 writes on average and up to 16, so one sync answered them all: three times
  the writes of step 1.
- **One writer gains nothing**, as section 7 says: a client waits for each write
  before it sends the next. To check that step 2 costs nothing there, the same build
  with an extra inline sync in `append` ran at 339/s against 404/s for the build as
  it is, at the same moment.
- **Cold reads now leave at once** from sealed blocks: a reply is sent when its read
  returns, not after the batch's sync. A read that arrives during a sync still waits for
  the server's thread. With writers running: 4.5 times the reads, and twice the writes
  beside them.
- **Commits** are one chain of syncs each, so batching cannot help them. Their lower
  numbers here were taken inside `all`, which step 3 found makes commits slower for a
  reason not established (see its notes): take them from a run of `commits` on its
  own. On the first machine, whose disk is steady, they are
  unchanged: 357, 257 and 507 a second against 367, 251 and 497.
- **Seals still stall writes** for about 400 ms (`Build` 397 ms on average), which is
  step 3's job.

On the first machine, writes with 16 clients went from 1,890 to 5,485 a second, and
with 1 client stayed at 1,683 (1,669 in step 1).
