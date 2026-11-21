# Fixes from the load tool: implementation plan

This is a plan for the problems the load tool found while the service throughput plan's
step 1 was measured (`docs/service-throughput-plan.md`, Implementation notes). Each is
small and touches its own files, so each is one build step, and each says which
throughput step it goes with.

Decisions that came from you are marked **(decided)**. Points you accepted when I
proposed them are marked **(agreed)**. Everything else is my choice, and the ones worth
your attention are listed in [Assumptions to confirm](#assumptions-to-confirm).

**Status:** proposed on 18 November 2026, and every assumption is answered: you
accepted all six. Every build step is built, the tidy-up included: 1, 2 and 4 with
throughput steps 2, 3 and 4, and 3 and 5 after throughput step 4. See
[Implementation notes](#implementation-notes). Each step is built beside the
throughput step it touches (assumption 1).

One fix from the same runs is already made: a block server keeps at most
`max_open_files` sealed files open (the block-services plan's Implementation notes,
"After the build: a bound on open sealed files"). It is not repeated here.

Three things are easy to miss:

- **Only the open-file limit made anything fail**, and it is fixed. Sections 1 to 4
  were seen in the numbers. Sections 5 to 7 were found while reading the code to
  explain the failure, and have not been seen to happen.
- **Section 1 and the format of section 4 change the cluster baseline**: another
  server builds, and every sealed file is four bytes longer. So both go with
  throughput step 3, the one step where the baseline may be recorded again.
  Sections 2, 3 and 5 change the frames of partition and client tests, which have no
  baseline.
- **Section 4 changes the sealed file format and what a server checks at startup**,
  both of which the block-services plan states. Damage inside a chunk is then found
  later, by a scrub or a read, not before the server registers.

## 1. One server builds every sealed block

**What happens.** The lookup service gives the build to the server that holds the
most ids, and on a tie to the lowest address (`lookup/seal.rs`, where it sorts
`complete`). Every server in a set usually holds the same ids, so the lowest address
builds every block. In `write-data` on the second machine, `block-1` built all 1,283
blocks and was 80% busy, while the other two were 48% busy. A build takes 300 ms on
the service thread there.

**Change.** **(agreed)** After the most ids and the failed builders, prefer the server
with the fewest builds under way, then go round the set by block id:
`(block_id + position in the set) % set size`. The order is still decided only by
the lookup service's state, so a run is still decided by its seed.

**Tests.**
- A `SimCluster` test seals several blocks whose servers all hold the same ids and
  checks that every server builds some.
- The seal tests that expect a particular builder may need their expectations changed.
  Each will be named when it changes.
- The cluster baseline (`a_cluster_run_matches_the_recorded_baseline`) changes, since
  another server builds. That is why this goes with throughput step 3.

## 2. Every new partition gets the same primary

**What happens.** When the members' logs are equally advanced, the lookup service keeps
the previous primary, then takes the lowest address (`lookup/partitions.rs`, step 3).
Every new partition starts with empty logs, so all partitions held by the same members
get the same primary. In the load tool's "4 clients, 4 partitions" case, every commit
went through `partition-0`, so it measured one primary, not four.

**Change.** **(agreed)** On that tie, after the previous primary, prefer the member
that is primary for the fewest partitions, then the lowest address. The rule for choosing among logs,
the most advanced log first, does not change. Any member with a log as advanced as
the others' is a safe choice, so this changes only which safe choice is made.

**Tests.**
- A `SimCluster` test creates three partitions held by the same three servers and
  checks that each has a different primary.
- The by-hand tests in `partition_tests/by_hand.rs` that expect the lowest address to
  win may need their expectations changed. Each will be named when it changes.

## 3. Every commit asks the lookup service where its partition is

**What happens.** `PartitionClient::resume` starts with no target, so each commit
sends `LocatePartition` before it sends `Commit`. `head` and `entry` already use the
client's cached location. In the load tool this was one request to the lookup
service for every commit. It costs the lookup service about 1 µs, but every client's
every commit then depends on the one lookup service, and over a real network it adds
a round trip.

**Change.** **(agreed)** `resume` starts from the cached location when there is one.
- A primary that is no longer primary in that epoch answers `NotPrimary` (the first
  check in `on_commit`), and the client locates again, as it does now.
- A target that came from the cache is dropped after one silent window, not two. So
  when the cached primary has failed, the commit waits one `request_timeout` longer
  than it does now, not two.
- Only an answer from the primary asked now counts, as before.

**Tests.**
- A test counts `LocatePartition` requests over several commits: one at the first
  commit, none after.
- A test where the cached primary has stopped: the commit locates again after one
  silent window and is committed by the new primary.
- The by-hand tests that deliver a `LocatePartition` before every `Commit` may need
  their expectations changed.

## 4. A block server reads every sealed file whole at startup

**What happens.** `BlockServer::open` reads each sealed file whole to check its
checksum (`SealedBlock::open`).
- On the second machine, the cluster took 242 s to start with 121 GiB on disk. At the
  rate of that SATA disk, a server holding 1 TB would take about half an hour.
- The lookup service hears nothing from a server while it opens, and counts it lost
  after `heartbeat_timeout`.
- It also fills the page cache with the whole data set, which is why a restart could
  not give the load tool reads that miss the cache.

**Change.** **(agreed)**
- **Sealed files get version 2.** Its footer adds a *metadata checksum*: CRC-32C over
  the header, the dictionary, the chunk table and the footer's other fields, which is
  everything a server reads at startup. It is about 28 KiB of a 32 MiB block.
- **At startup**, a server reads only those parts of each sealed file and checks the
  metadata checksum, then the structure: the magic, the version, the block id, the
  table inside the file, the rows in order and the chunks inside the file. A file
  that fails is set aside, as now. On the second machine that would be a second or two
  for 1,283 blocks.
- **The whole-file checksum is checked by a scrub** on the disk worker that throughput
  step 3 adds. It reads each sealed file once after startup, at a limited rate, and
  sets aside a file that fails, as `check_sealed_file` does now. The whole-file
  checksum still names a sealed version for the lookup service and for copies.
- **Version 1 files are still read**, with the structural check only, since some exist
  (the cold-read data set on the second machine). The builder writes only version 2.

Why version 2 and not the structural check alone: chunk checksums do not cover the
chunk table. A damaged row can send a read to the wrong chunk, and the server then
answers `NotFound` for an allocation it holds, which a client takes as an answer, not
an error. The table is read at startup anyway, so checking it costs one CRC and four
bytes a file, and a damaged table is found before the server registers. Repair then
copies a good version from another holder.

What remains unchecked until it is read or scrubbed is damage inside a chunk's bytes.
A read finds it through the chunk's checksum and answers `Corrupt`, and the client
asks another server. A copy is checked whole by the server that copies it.

Open blocks are still scanned at startup, since the scan rebuilds their index. They
are few.

**Tests.**
- Startup with a version 2 file whose chunk bytes are damaged: the server starts and
  serves the block's other chunks, a read of the damaged chunk is answered `Corrupt`,
  and the scrub then sets the file aside.
- Startup with a version 2 file whose header, chunk table or footer is damaged, byte
  by byte: the file is set aside at once.
- A version 1 file is still opened and read, and the scrub checks it whole.
- The existing sealed-file tests in `block_server/sealed.rs` run on version 2 files,
  and the round trip covers both versions.
- The tests in `block_server/tests.rs` that expect a damaged file to be set aside at
  startup may need their expectations changed, to "after the scrub".

## 5. A write gives up at once on `NoServers`

**What happens.** The lookup service answers `NextBlock` with `NoServers` when its pool
is empty and too few servers are alive to refill it. The client turns that into
`Unavailable` at once (`Client::next_block`), while silence and refusals are retried.
With three servers and three copies, one server that is briefly lost (a restart, or
silence past `heartbeat_timeout`) makes every write that needs a new block fail at
once.

**Change.** **(agreed)** Treat `NoServers` like silence: wait half a
`request_timeout` and ask again, within the budget a write already has (`max_attempts` sends of
`request_timeout`). A write still fails once the budget is spent. The partition
client already waits like this when a partition has no primary.

Throughput step 4 rewrites `Client::write` into windows of several allocations, so
this goes with it, applied to the window's first `NextBlock` and any later ones.

**Tests.**
- A `SimCluster` test that empties the pool, stops one of three servers until it is
  lost, and starts it again within the budget: the write succeeds.
- The same, with the server not started again: the write fails `Unavailable` once the
  budget is spent, not before.

## 6. A stalled service ticks before it handles what is waiting

**What happens.** `service::run` checks the tick at the top of each turn, before it
takes the next frame. When a handler or a tick has taken a long time, the frames that
arrived meanwhile are still waiting, but the tick runs first. For the lookup service,
a stall longer than `heartbeat_timeout` then counts every block server lost, with their
heartbeats waiting in its channel. It was not seen in the runs, where the lookup
service's slowest message took 108 ms (a `Fetched`, in the seals scenario on the
second machine).

**Change.** None of its own. The runner of throughput step 2 takes the waiting frames
first and ticks after them, up to `max_batch` frames. This section adds a test to that
step, so the order is kept:

- A service on `LocalNetwork` whose handler sleeps past the tick interval, with
  frames sent during the sleep: every waiting frame is handled before the next tick.

## 7. The load tool hangs if a client panics before the clock starts

**What happens.** `timed` in `src/main.rs` starts each client on a thread that waits at
two barriers. A client that panics in its untimed first call never reaches them, and
the tool waits for ever.

**Change.** Catch a panic in the client's thread, still pass both barriers, and report
it as the client's error. It goes with the next change to the load tool, in throughput
step 2.

## 8. Files

| File | Change |
| --- | --- |
| `src/lookup/seal.rs` | the builder's tie-break (section 1) |
| `src/lookup/partitions.rs` | the primary's tie-break (section 2) |
| `src/partition/client.rs` | `resume` starts from the cached location (section 3) |
| `src/block_server.rs`, `block_server/sealed.rs` | sealed files of version 2 with a metadata checksum, and a startup that reads only the metadata (section 4) |
| `src/block_server/disk.rs` (from throughput step 3) | the scrub (section 4) |
| `src/block_store/cluster.rs` | `NoServers` waited out within the budget (section 5) |
| `src/service.rs` (tests) | the order of waiting frames and the tick (section 6) |
| `src/main.rs` | a panic in a client is reported (section 7) |
| `src/cluster_tests.rs`, `src/partition_tests.rs` and the by-hand tests | the new tests, and expectations changed where named |

## 9. Build order **(agreed)**

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings` and
`cargo fmt --check` passing.

1. **With throughput step 2:** the runner-order test (section 6) and the load tool's
   panic (section 7).
2. **With throughput step 3:** spreading the builds (section 1) and sealed files of
   version 2 (the format in section 4). Both change the cluster baseline, the builds by
   choosing another server and the format by adding four bytes to every sealed file,
   whose length and checksum go in seal messages. So the baseline is recorded again
   once, in the one step where that is allowed.
3. **After throughput step 3:** a startup that reads only the sealed files' metadata,
   and the scrub (section 4). The scrub checks the files found at startup, and the
   baseline's servers start empty, so neither should change the baseline. If one
   does, I stop and ask before recording it again. Then run `read-data` again on the
   second machine after a restart of its block servers: it should start in seconds,
   and its reads should miss the page cache without a data set larger than memory.
4. **With throughput step 4:** waiting out `NoServers` (section 5).
5. **After throughput step 4, before the client API plan:** the commit's cached
   location (section 3) and spreading the primaries (section 2). The client API wraps
   `PartitionClient`, so it gets both. Run the load tool's commit scenario again
   afterwards, on the second machine.
6. **Tidy-up.** Update the Architecture section of `CLAUDE.md`, and the notes in the
   block-services and partition plans that these steps change.

## Assumptions to confirm

Your answers, on 18 November 2026: you accepted all six as proposed.

1. **Where this plan goes in the order of work:** each step beside the throughput step
   it touches, as the build order says, with sections 2 and 3 after throughput step 4
   and before the client API plan. Accepted.
2. **Builds go to the server with the fewest under way, then round the set by block id**
   (section 1). Accepted.
3. **Primaries go to the member that is primary for the fewest partitions** (section 2),
   among the members whose logs are equally advanced. Accepted.
4. **A cached primary is dropped after one silent window** (section 3), not the two that
   a located one gets. Accepted.
5. **Sealed files of version 2, with a metadata checksum checked at startup, and the
   whole-file checksum checked by a scrub** (section 4). Version 1 files are still read,
   with the structural check only. Accepted. The plan first proposed the structural
   check alone, with version 2 as the other choice. I changed the proposal when you
   asked about it, because a damaged chunk table can make a server answer `NotFound`
   for an allocation it holds.
6. **`NoServers` is waited out within the write's existing budget** (section 5), not a
   budget of its own. Accepted.

## Implementation notes

- **Version 1 sealed files are no longer read** (19 November 2026, at the user's
  direction: nothing is deployed, so compatibility between versions is not kept).
  Section 4's "Version 1 files are still read" and decision 5 no longer hold: a file
  of any version but 2 is refused, and so set aside at startup. The cold-read data set
  on the second machine is version 1 and must be written again before it is read
  (`CLAUDE.md`, "Project": no compatibility between versions).
- **Section 6 needed a change after all.** The runner as throughput section 4 describes
  it ticks at the end of the batch it took, so frames that arrive while a handler of
  that batch stalls still wait behind the tick. Built with throughput step 2: when a
  tick is due at the end of a batch, the runner first takes and handles the frames
  already waiting, within the batch's bounds. More than `max_batch` frames waiting
  still tick after the first `max_batch`. The test is
  `a_tick_that_is_due_waits_for_the_frames_already_waiting`, and it fails without the
  rule.
- **Section 7** is built with throughput step 2: `timed` catches a panic in a client's
  first call, still passes both barriers, and reports the panic as that client's error.
- **Section 1 and the format of section 4** are built with throughput step 3. The
  builder's turn takes the set in address order, not in the order it was placed:
  placed sets already start one server further round for each block, which cancelled
  `(block_id + position) % set size` and sent every block to one server. Details are
  in the throughput plan's notes for step 3.
- **Section 5** is built with throughput step 4, as the plan says: `next_block` has the
  budget of a `call`, `max_attempts` sends `request_timeout` apart, and on `NoServers`
  waits half a `request_timeout` and asks again within it. Its two tests are
  `a_write_waits_out_no_servers_while_a_lost_server_comes_back` and
  `a_write_gives_up_on_no_servers_once_its_budget_is_spent`, in
  `block_store/cluster/tests.rs`. The cluster baseline passes unchanged, so its run
  never gets `NoServers`.
- **Section 4, the startup and the scrub,** is built after throughput step 4. Where it
  differs, and what the second machine showed:
  - **Startup reads three pieces of each sealed file**: the header, the last 36 bytes,
    and the dictionary with the chunk table, about 28 KiB of a 32 MiB block
    (`SealedBlock::open_metadata`). It checks the metadata checksum of a version 2
    file and the structure of any file, and renames one that fails `.corrupt`, as
    before. The file checksum is taken as the footer gives it, unchecked until the
    scrub, and is still what names the version the server reports. A test checks
    that the metadata alone accepts the same files as reading them whole, with the
    same table, in both versions.
  - **Four bytes of the footer cannot be checked at startup**: the file checksum. It
    comes after the metadata checksum, so the metadata checksum cannot cover it.
    Damage there is found by the scrub. The test the plan describes as "header,
    chunk table or footer, byte by byte, set aside at once" checks those four bytes
    separately: set aside after the scrub.
  - **The scrub** is a disk worker job, `ScrubSealed`, answered `Scrubbed { whole }`.
    The worker reads `<block>.sealed` whole, parses it, and compares its length and
    file checksum with the version the server holds.
    - It takes one file at a time, and only when the worker has no other job, so
      builds and copies go first. After a file of `n` bytes, the next waits
      `n / scrub_rate` seconds.
    - It checks only the files found at startup. A block dropped or replaced since
      is passed over: a new version was checked whole when it was built or copied.
      A dropped one has its file deleted again when the answer comes, in case the
      first deletion failed while the worker read it.
    - A file the worker could not read, or a job that timed out, is kept and not
      tried again.
    - A damaged file is set aside by `set_aside`, which `check_sealed_file` now
      calls too. The server then registers again (your decision, below).
  - **`scrub_rate`** is a new `BlockServerConfig` field, which no plan lists: 16 MiB
    a second by default. At that rate a server scrubs a 32 MiB block every 2 s: the
    second machine's 1,285 blocks a server take about 43 minutes, and 1 TiB about 18
    hours. Three servers on one disk read 48 MiB a second from it between them. The
    load tool has `--scrub-rate`.
  - **The scrub's limits**: a failed scrub is not tried again, and the scrub waits
    whenever the worker has another job, so under seals that never stop it would
    never run. A file passed over because its block was dropped or replaced while it
    waited has no test of its own.
  - **A server registers again after it sets a file aside** (your decision, on
    18 November 2026), so that the lookup service sees the copy is gone and has it
    repaired. Built as the plan first said, "as `check_sealed_file` does now", the
    lookup service was never told: the server had registered with the block by the
    time the scrub found the damage, and 10 s later the copy was not back. Before
    this step, startup set a damaged file aside before the server registered, so
    the copy was repaired at once. `set_aside` now clears the registration, and the
    next tick sends `RegisterServer` with what the server holds. `check_sealed_file`
    calls it too, which closes the same gap on the read path, where it had always
    been. Registering again also makes the lookup service ignore this server's
    replies stamped before it, so a seal of another block under way then waits for
    its retry. `a_chunk_damaged_on_one_server_is_set_aside_by_its_scrub` checks that
    the copy comes back the same as another server's.
  - No test's expectation changed: none relied on damage inside a chunk being found
    at startup. The cluster baseline passes unchanged.
  - New tests: in `block_server/sealed.rs`, the metadata against the whole file (both
    versions) and damage byte by byte; in `block_server/tests.rs`, a damaged chunk
    served as it is until the scrub, damage outside the chunks at startup byte by
    byte, a version 1 file scrubbed, and the scrub's pace, its order behind a build,
    a failed scrub and a block dropped during one; and the cluster test above. The
    plan's "a read of the damaged chunk is answered `Corrupt`" is tested as the
    server passing on the damaged chunk as it is stored, which the client then
    reports as `Corrupt` if every server's copy is damaged.
  - **Beyond the plan's file table**: a `ScrubSealed` message (kind 58), a `Scrubbed`
    disk outcome, and `block_server/scrub.rs`.

  On the second machine, 18 November 2026:

  - **The 122 GiB cold data set started in 1.67 s and 1.36 s**, against 242 to 254 s
    when every file was read whole.
  - **Its reads, with the scrub held back** (`--scrub-rate 1`, so one file a server):
    4,505 a second alone, p50 788 µs (step 3: 4,524, p50 780 µs). That data set is
    larger than memory, so its reads missed the cache before too. With 4 writers:
    1,078 reads a second, p50 2.96 ms, slowest 133 ms, and 352 writes a second,
    slowest 138 ms (step 3: 1,014 reads, slowest 90 ms; 321 writes, slowest 160 ms).
  - **The same with the scrub at 16 MiB a second** on each server, 60 files a server
    scrubbed in the first 120 s: 4,207 reads a second alone, slowest 111 ms (29 ms
    without); with writers, reads p99 17.6 ms (12.9) and writes p99 72 ms (27 ms),
    slowest 159 and 171 ms. That is one pair of runs.
  - **A data set smaller than memory now misses the cache after a restart of the
    machine.** The restart was imitated without root: a 2 GiB data set of 64 KiB
    allocations, 7.8 GiB on disk, had its pages dropped file by file with
    `dd iflag=nocache count=0`, and the page cache shrank by 4.9 GiB. Started then
    (0.49 s), its servers read it at 1,140 allocations a second, 2.10 ms a read on
    the service thread at p50. After every file had been read once with `cat`, as
    the old startup read them, the same run read 3,850 a second at 492 µs. A 256 MiB
    data set of 4 KiB allocations gave 6,007 reads a second at 328 to 360 µs with
    its pages dropped, and 21,097 at 98 µs after `cat`. The machine was not
    restarted, and the two data sets are kept in `~/db_work/warm` and
    `~/db_work/warm4k` there.
- **Sections 2 and 3** are built after throughput step 4, as the plan says, with no
  departure.
  - **Section 3:** `resume` starts from the location the client last found for the
    partition. It asks the lookup service again when it has none, when the primary
    answers `NotPrimary`, and when the primary is silent: for one window if the target
    came from the cache, two if it was just located.
  - **Section 2:** among members whose logs are as advanced, after the previous
    primary, the member that is primary for the fewest partitions now is chosen, then
    the lowest address. The count is taken from the lookup service's own table when
    it chooses, so a run is still decided by its seed.
  - No test's expectation changed, and no by-hand test needed its deliveries
    changed: none commits twice from one client with a `LocatePartition` expected
    before the second.
  - New tests: `a_commit_starts_from_where_the_partition_was_last_located` and
    `a_silent_primary_from_the_cache_is_given_up_after_one_window` in
    `partition/client.rs`, with the client on a hosted thread and the lookup service
    and primaries played by the test, and
    `partitions_held_by_the_same_servers_spread_their_primaries` in
    `partition_tests.rs`. Each fails with its change undone.

  The commit scenario on the second machine, 18 November 2026, run twice, with the
  disk probe at 1.3 ms a synchronous write before and 1.7 ms after:

  | Commits a second | Step 4 | Run 1 | Run 2 |
  | --- | ---: | ---: | ---: |
  | 1 client, 1 partition | 115 | 121 | 118 |
  | 4 clients, 1 partition | 102 | 45 | 99 |
  | 4 clients, 4 partitions | 197 | 116 | 190 |

  - **The lookup service is off the commit path.** It handled 30 frames in each 5 s
    run, the six servers' heartbeats, against 1,010 for 980 commits with 4
    partitions in step 4. Each client located its partition once, in its first
    commit, which the load tool does not time.
  - **The primaries are spread**: with 4 partitions on 3 partition servers, the
    servers handled commits for 2, 1 and 1 of them, where in step 4 one server had
    all 4.
  - **The rate with 4 partitions did not rise**, because the primaries were not what
    limited it: the block servers were 92 to 94% busy in both runs, as they were (91%)
    in step 4. Each commit writes its tree's blocks, and the worker flushes a merged
    tree.
  - **Run 1's lower rates with 4 clients** came with slower syncs on the block
    servers: p50 2.9 ms against 1.3 ms in run 2, and slowest 85 ms against 23 ms. I
    take it to be the disk's state, which has varied this much before; it was not
    shown.
- **The tidy-up** (step 6): `CLAUDE.md`'s Architecture section now describes the code
  as it is, including what throughput steps 1 to 4 changed, since this plan's changes
  sit on them. The passages of the block-services and partition plans that this plan
  changed point here: the recovery and sealed file format sections, the builder,
  `NoServers`, the read path's set-aside, the choice of primary and the client's
  commit steps.
- **After the review** of 18 November 2026, two fixes, each with a test that fails
  without it:
  - **The registration after a set-aside could be lost.** A `ServerRegistered`
    answering any registration of this run marked the server registered. If the scrub
    set a file aside after the first `RegisterServer` left and before its answer came,
    that answer stopped the server registering again, and the copy was never
    repaired. Now only an answer to a registration sent since the last set-aside
    counts: `an_answer_to_a_registration_from_before_a_set_aside_does_not_count`.
  - **A cached primary that answered `Busy`, `NotReady` or `Unavailable` was given
    up** at the end of its window, as if silent, so under contention a commit asked
    the lookup service again. An answer now keeps it:
    `a_cached_primary_that_answers_busy_is_kept`.
