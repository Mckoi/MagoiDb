# Hand-off: continuing the plans

This is for whoever continues the work, a person or a new session. It says what the
original request asked for, what is done, and how to do the rest. Read `CLAUDE.md`
first for the architecture, then this, then each plan before you build from it.

Written on 18 November 2026, and kept up to date as the work goes on; last updated on
19 November 2026, after item 4, build step 5 and the tidy-up. Committed: throughput steps 1 to 4 and
their review's fixes (section 6) as `046278b`, the client API plan's steps 1 to 4 with
their review's fixes (section 7) as `2fa7d76`, the append plan, built, reviewed and
every question it raised answered by the user (section 8), as `677e2a2`, and the
partition model test hang found and fixed (section 9) with the removal of the sealed
file's version 1 reader (section 10) as `c09dd17`. Not committed: item 4, the client
API plan's build step 5 (the faster walks) and its tidy-up (step 6), which wait for the
user's review (section 3). Item 5 is next after that. The user makes every commit.

## 1. The original request

Build five things, in this order:

1. The service throughput plan (`docs/service-throughput-plan.md`), build steps 1 to 4.
2. The client API plan (`docs/client-api-plan.md`, the `magoi` module), build steps 1
   to 4.
3. The append plan (`docs/append-plan.md`), build steps 1 to 5.
4. The client API plan's step 5 (faster walks), then its tidy-up.
5. The service throughput plan's step 5 (read workers and the block cache), only if
   the measurements call for it, then its tidy-up.

The rules that came with it, to keep following:

- **Never run `git commit`**, or anything else that creates commits (amend, merge,
  rebase). Leave changes in the working tree. `CLAUDE.md` says so too.
- **One numbered build step at a time.** A step is done when `cargo test`,
  `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check` all pass.
- **Stop at the end of each numbered build step and report**: what was built, what the
  three checks printed, and anything that departs from the plan. Then wait for the
  user, who reviews and commits before the next step.
- **Departures go in the plan's "Implementation notes".** If a departure would change a
  point marked **(decided)** or **(agreed)**, stop and ask first.
- **Do not weaken or delete a test to make it pass.** If a test's expectation has to
  change, say which test and why. The two simulator baseline tests
  (`runs_match_the_recorded_baseline` in `transport/sim.rs` and
  `a_cluster_run_matches_the_recorded_baseline` in `cluster_tests.rs`) must pass
  unchanged. The cluster one was recorded again once, in throughput step 3, the one
  step that allowed it.
- **Report results as they are**, failures and surprises included.
- **Before each plan, check its Status line and its open assumptions.** If any is open,
  stop and ask. The append plan's review must be finished before it is built.
- **At the end of each plan, do its tidy-up**: update `CLAUDE.md`'s Architecture
  section and the notes in the other plans, then give a short summary.

## 2. What is done

| Item | State |
| --- | --- |
| 1. Throughput steps 1 to 4 | Done. Step 5 and the tidy-up (step 6) are items 5 below. |
| 2. Client API steps 1 to 4 | Done and committed as `2fa7d76`: every assumption answered (all accepted as written), steps 1 to 4 built, then reviewed and the review's findings fixed (section 7). 363 tests pass, clippy and fmt are clean. |
| 3. Append steps 1 to 5 | Done and committed as `677e2a2`, all six steps, tidy-up included. The user asked on 19 November 2026 to build every remaining step and to review and commit once the plan was done. Every assumption answered (all accepted as written), the build reviewed and every finding fixed or left for the user (section 8), and the user accepted `compact`'s three readings of section 8 as built. 406 unit tests and 3 doc tests pass, clippy and fmt are clean, and both simulator baseline tests pass unchanged. A final review found nothing serious, and its one open point was settled by the user (section 8). |
| 4. Client API step 5 and tidy-up | Done on 19 November 2026, not committed, waiting for the user's review: step 5 built, then the tidy-up at the user's request, then reviewed by an agent and the test gaps it found closed (section 3). 422 unit tests and 3 doc tests pass, clippy and fmt are clean, both simulator baseline tests pass unchanged. |
| 5. Throughput step 5 and tidy-up | Not started. Step 5 waits on the gate in section 8 of that plan. |

Work done beyond the request, at the user's direction:

- **`docs/load-findings-plan.md`**, all six steps, tidy-up included: builds spread over
  servers, sealed files of version 2 with a startup that reads only their metadata and
  a scrub on the disk worker, a client that waits out `NoServers`, commits that start
  from the cached primary, and primaries spread over the members. After a review the
  user also chose that a server registers again after it sets a sealed file aside.
- **A bound on open sealed files** (`max_open_files`), after `write-data` ran out of
  file handles (block-services plan, "After the build: a bound on open sealed files").
- **`docs/model-test-hang-plan.md`**, built, all its steps, committed as `c09dd17`: the
  stall that could hang the partition model test, found and fixed, and a stall
  detector in the simulator (section 9).
- **No compatibility between versions** (section 10), committed as `c09dd17`: the sealed
  file's version 1 reader is removed.
- **Targeted crash tests**, per server and cluster-wide, after the throughput plan's two
  checks found that the model tests passed with a rule broken on purpose.

`CLAUDE.md`'s Architecture section describes the code as it is now, throughput steps 1
to 4, the whole append plan and the whole client API plan included. Each plan's Implementation notes say where the
code departs from it, with the numbers measured.

## 3. How to continue

### First: the review's bugs (done)

Section 6 lists the four bugs the review found and the small fixes. All are fixed,
with a test for each, and recorded in the throughput and load-findings plans'
Implementation notes. 323 tests passed. All of it is committed in `046278b`.

### Item 2: the client API plan, steps 1 to 4 (done, committed as `2fa7d76`)

1. **Ask the user** about the open assumptions. *Done:* the user accepted 1 to 5, 7
   and 8 as written, on 18 November 2026. The plan's "Your answers" records it, the
   points are marked **(agreed)** where the plan states them, and the Status line says
   agreed.
2. **Check the plan against the code as it now is.** *Done:* nothing conflicts with a
   decided or agreed point. The plan's Implementation notes list what was found
   (`BTree::append` comes only with the append plan, so end writes use `write` until
   then; the two new messages take the variant count to 69; one `Registry` can serve
   every partition server).
3. **Build steps 1 to 4** of its section 13. *Done.* The user asked, after step 1, to
   go on through step 4 and review all of it together, so steps 2 to 4 ran one after
   another, each ending with the three checks:
   1. tree additions (`into_store`, `TreeCaps::DEFAULT`, `next_key_after`). *Built:*
      325 tests pass, clippy and fmt are clean. `next_key_after`
      takes an `Option<RecordKey>` (`None` for the first key), and has an `_at` form;
      the plan's Implementation notes say so. `CLAUDE.md` already lists both, and no
      longer counts `into_store` among the test-only hooks;
   2. the system (`CountServers`, `Magoi::local`, the connector, the pool,
      `create_partition`, `partition`), then transactions (`Tx`, the write set,
      `put_system`, `commit`, `transact`, `resume`). *Built:* 344 tests pass, clippy
      and fmt are clean, and the `magoi` tests passed five runs in a row. The plan's
      Implementation notes list what it fills in (the `Settings` and `LocalConfig`
      shapes, the address scheme, the lock, the wait between attempts);
   3. record handles (`Record` with `Read` and `Seek`, then `RecordMut` with `Write`).
      *Built:* 353 tests pass, clippy and fmt are clean;
   4. views and keys. *Built:* 358 tests pass, clippy and fmt are clean.
   `CLAUDE.md` has a short "Client API" section and lists the module; the plan's
   tidy-up (item 4) brings it fully up to date. The directory lock uses
   `std::fs::File::try_lock` (stable in Rust 1.100; a second lock fails, in the same
   process too).

### Item 3: the append plan, steps 1 to 5 (done, committed as `677e2a2`)

1. **Finish its review first**, as the request says: read it against the code (the
   B-tree's flush and partial flush changed in throughput step 4, and the `records`
   merge is as in `partition/merge.rs`), list problems, and let the user accept fixes.
   *Done:* the findings are the plan's last section, "Review against the code". On 19
   November 2026 the user accepted all of them, with the proposed answer to each of
   the three choices: only declared appends take the new-leaf path (other end-writes
   keep today's), `RecordMut::append` gathers its bytes and `Tx::appender` is added,
   and `compact` packs leaves itself, keeping holes of at least `small_hole_cutoff`.
   The fixes are folded into the plan's sections, and its "Your answers" records them.
   Build step 3 now also moves the six callers of the write-set functions, and the
   partition model test's write-set expectation changes (the plan says so).
2. **Ask about assumptions 1, 2, 4, 5 and 6.** *Done:* on 19 November 2026 the user
   accepted all five as written. The plan's "Your answers" records it, the points are
   marked **(agreed)** where the plan states them, and the Status line says agreed.
3. **Build steps 1 to 5** of its section 11. *Done.* Step 1 was built and reported on
   its own; the user then asked to build every remaining step and review and commit the
   plan as a whole, so steps 2 to 5 ran one after another, each ending with the three
   checks passing. The plan's Implementation notes have a part for each step, with its
   tests and the mutation checks run on it:
   1. prefix compare and suffix grafts (`same_prefix_at`, `clone_suffix`): 371 unit
      tests;
   2. `BTree::append`, the end walk, `joins_record`, the `appended` flag and the tidy
      exemptions: 378;
   3. the write set's kinds and the merge rule, with every caller of the write-set
      functions moved: 388;
   4. the client API (`Tx::append`, `RecordMut::append`, `Tx::appender`, the kinds, no
      noting for edits of no bytes): 392;
   5. compaction (`BTree::compact`, `Tx::compact` and its merge case): 402.
   Each with 3 doc tests, clippy and fmt clean.
4. **Carry the `appended` flag through the partial flush.** *Done*: unwritten pieces
   that `write_marked_leaves` (`btree/pressure.rs`) puts back keep the flag of the leaf
   they came from, with a test of a failed partial flush's put-back. (One put-back path,
   unwritten pieces before a written piece of one leaf, has no test; see section 8.)
5. **Then its tidy-up** (its step 6): `CLAUDE.md`, and the partition plan's description
   of the `records` write set. *Done*, and the client API plan's description of writes
   at a record's end too.
6. **Review the build.** *Done*: two agents reviewed it, and their findings were fixed,
   with a test for each, taking the count to 405 (section 8). On 19 November 2026 the
   user accepted `compact`'s three readings of the plan's section 8 as built; the plan's
   "Your answers" records it and its Status line says built.

### Item 4: the client API plan, step 5, then its tidy-up

1. **Check the plan first.** *Done:* its Status line says agreed, no assumption is
   open, and section 9 has no point marked decided or agreed. Read against the code as
   the append plan left it.
2. **Build step 5.** *Built on 19 November 2026, not committed:* the combined bounds
   walk, the read cursor and hole-aware seeking. The plan's Implementation notes, "Step
   5, faster walks", say what was built, where it departs from section 9, the tests and
   what they cost. In short:
   - `record_bounds` and `record_bounds_keeping` are one walk each, parting only where
     the ways to the record's start and end part; the keeping one's end half is the
     walk `record_end_keeping` takes, so the append's walk follows it.
   - **A departure from section 9:** the cursor (`btree::Cursor`, from `BTree::cursor`
     and `cursor_at`) borrows nothing. Each call takes the tree; between calls it holds
     only the stored branches on its path and the last stored leaf, and finds the
     branches in memory again by index. So `Record` and `RecordMut` share one cursor,
     and `RecordMut` keeps it across edits: the tree stamps its state, and a cursor's
     first call after a change finds its place again, reusing the stored branches it
     holds. The plan had a borrowing cursor for `Record` and owned copies of the path,
     dropped at each edit, for `RecordMut`.
   - `seek_data` and `seek_hole` on both handles, and `next_data` and `next_hole` on
     the cursor, as `lseek`'s `SEEK_DATA` and `SEEK_HOLE`, with `None` for `ENXIO`.
   - Ten mutation checks were run on it, and the plan's notes list what caught each.
     Each of the ten was caught, but they did not cover everything: the review (item 4
     below) found three lines that no test needed.
   - No test was weakened or deleted, and no existing test's expectation changed.
3. **The tidy-up** (step 6). *Done on 19 November 2026, not committed*, which the user
   asked for after step 5's report, to review both together: `CLAUDE.md`'s Architecture
   section (the cursor, the one-walk bounds, the handles' searches for holes, the tests,
   and "Plans not built yet", which now lists only the throughput plan's step 5), the
   client API plan's Status line, section 9 and a closing note, and notes in the B-tree
   plan (section 3 and note 16), the append plan (a closing note) and the throughput
   plan (its section 12, on the cursor).
4. **A review** of steps 5 and 6, by an agent at the user's request, on 19 November
   2026. *Done, and its findings fixed, not committed.* It found no bug. It found that
   the new state taken by `flush` and by `reopen`, and the partial read after a failed
   store read, could each be removed with no test failing; that no handle test read
   after a failed edit; that no test counted the reads after a nearby edit; that the
   cursor's check of its position was a debug assertion only; and some doc mismatches.
   All are fixed: the B-tree model test keeps a cursor on each record through its whole
   run, three targeted tests and reads in four handle tests are added, the check fails
   `Corrupt` in every build, and the docs are corrected. The plan's notes, "After a
   review of steps 5 and 6", give the details and the mutations run again. 422 unit
   tests and 3 doc tests pass, clippy and fmt are clean, both simulator baseline tests
   pass unchanged, and the suite takes about 16 seconds on the development PC, from 11
   before item 4.

### Item 5: throughput step 5, then its tidy-up

1. **Decide the gate with the user.** Section 8 of the throughput plan runs only if
   reads that miss the page cache wait behind the disk. The evidence so far is in its
   Implementation notes, "After step 4: reads that miss the page cache, for step 5's
   gate": a 4 KiB `Read` took 328 to 360 µs on the service thread with its pages
   dropped against 98 µs cached, and on the 122 GiB data set 492 µs at p50 with each
   server 73% busy at 1,500 reads a second. Present it, and let the user decide. Take
   fresh numbers on the second machine first if the code has changed much since.
   **To do first, not done:** that 122 GiB set (`~/db_work/cold`) is version 1 sealed
   files, which the code no longer reads (section 10). Write it again with
   `write-data` before any `read-data` on it, and ask the user before deleting the old
   set.
2. **If built:** the cache (`cache_budget`, 64 MiB) and the read pool (`read_workers`,
   4) through the same `WorkerHost`, the queue in the service, and the rule on renames
   and deletes while reads are under way (section 8 leaves waiting against abandoning
   to be found out).
3. **The tidy-up** (its step 6): bring `CLAUDE.md` up to date for step 5 if built (it
   already covers steps 1 to 4); note in the block-services plan that its assumptions
   11 and 12 are taken up by the throughput plan; and add pipelined commits to section
   18 of the partition plan (the throughput plan's section 12 explains them).

## 4. Measuring

Throughput decisions are taken from the second machine's numbers, not the development
PC's: the user said the second machine is closer to the hardware the system will run
on.

- **Access:** `ssh 192.168.0.12` works without a prompt. Rust is installed with rustup
  (`. ~/.cargo/env` before `cargo`). The project copy is `~/db_work/db` (copy `src`,
  `Cargo.toml` and `Cargo.lock` over with tar before building there), temporary
  clusters go in `~/db_work/tmp`, results in `~/db_work/results`. There is no sudo.
- **Data sets kept there:** `~/db_work/cold` (the 122 GiB cold-read set, version 1
  sealed files, larger than memory; **the code no longer reads version 1, and a block
  server started on it would rename every file `.corrupt`**: write the set again with
  `write-data` before the next `read-data`, section 10), `~/db_work/warm` (2 GiB of 64 KiB allocations) and
  `~/db_work/warm4k` (256 MiB of 4 KiB allocations).
- **Its disk varies a lot**: probe before and after each run with
  `dd if=/dev/zero of=~/db_work/tmp/dd.probe bs=4k count=500 oflag=dsync`, repeat runs,
  and check a suspected regression on the PC too.
- **Reads that miss the cache without root**: drop a data set's pages file by file with
  `dd if=FILE iflag=nocache count=0`, then run `read-data` with `--scrub-rate 1` so the
  scrub does not read the files meanwhile. `cat` the files to warm them for the
  comparison.
- **Long runs**: start them with `nohup` and a script that touches a `.done` file at the
  end, and wait for that file. A `pgrep -f` check matches itself and never finishes.
- The Linux open-file limit there is 1024; the `max_open_files` bound keeps the tool
  under it.

## 5. Things found and not yet acted on

From the measurements and the steps' reports. None blocks the next item, but some may
matter to the user's choices.

- **Commits measured inside `all` run slower** than on their own (1 client: 42 to 69 a
  second against 110 to 121), straight after the seal scenario. Not explained.
- **`max_batch` (256 frames) binds before `max_batch_bytes`** (8 MiB): a 4 MiB window of
  4 KiB leaves shares four syncs, not one. Both defaults are agreed, so unchanged.
- **Handlers that wait on the disk under heavy writes**: at 16 allocations a write,
  `NewBlock` (which creates and syncs a file in the handler) took up to 141 ms, the
  lookup service's syncs up to 162 ms, and `WriteTo` appends up to 94 ms.
- **Commits are limited by the block servers** (92 to 94% busy with 4 partitions), not
  by the primaries, so spreading primaries did not raise the rate.
- **The scrub's limits**: a failed scrub is not tried again, and the scrub waits while
  the disk worker has other jobs, so constant seals would starve it. Its cost at the
  default 16 MiB a second was measured once.
- **A failed delete of an open file**, when a copy replaces it, is retried only at the
  next startup.
- **Throughput step 4**: a window of several allocations in which a server stays silent
  has no targeted test.
- **From the append plan** (section 8 has the details): a failed apply inside `write` or
  `append` on a record handle drops the gathered bytes and reports only to that caller,
  as writes did before; and one put-back path of the partial flush has no test. (The
  partition model test's hang is found and fixed, section 9.)
- **`partition_tests::on_local_threads` failed once** in 21 runs of the whole suite on
  the development PC, on 19 November 2026, after item 4: a client thread's
  `tree.flush().unwrap()` panicked, so a flush to the block servers failed. The error
  text was not captured. It passed alone five times and in the next 20 runs of the
  suite. The test runs on real threads with 500 ms request timeouts, and the suite now
  loads the machine more (item 4's cursor checks), so a timeout under load is the
  likely cause; nothing in item 4 touches the flush or the block client, but this is not
  confirmed. The review of item 4 could not make it fail either: 25 runs of the suite
  with item 4 and 25 without it, run alongside each other, and 40 runs of the test
  alone.
- **The cold-read data set on the second machine cannot be read**, not fixed: it is
  version 1 sealed files, and the version 1 reader was removed (section 10). It has to
  be written again before throughput step 5's gate is measured (item 5 in section 3).

## 6. The review of this work

Three agents reviewed the work, one on each of: batched syncs and durability; the disk
worker, sealed files and the scrub; and writes in flight, the B-tree's batched writes
and the partition client. Each finding below was checked against the code. The user
agreed to fix the four bugs and the small fixes before item 2, and they are fixed:
each has a test that fails without its fix, and the plans' Implementation notes record
them.

### Bugs, fixed

1. **Empty version 1 sealed files were refused.** `parse` and `open_metadata`
   (`block_server/sealed.rs`) required 52 bytes, the shortest version 2 file, before
   reading the version. An empty block's version 1 file is 48 bytes, which the code
   before throughput step 3 accepted, so every holder would have set it aside at
   startup. Whether any such file exists on the second machine is not known. They now
   require 48 bytes, then what the version needs. The test
   `the_metadata_alone_opens_what_the_whole_file_opens` had asserted the refusal, and
   now asserts that both ways open the file. (Since overtaken: version 1 is no longer
   read at all, section 10, and that test runs on version 2 files only.)
2. **The registration after a set-aside could be lost.** A `ServerRegistered`
   answering any registration of this run marked the server registered, so an answer
   to a registration sent before a set-aside stopped the server registering again,
   and the copy was never repaired. Now only an answer to a registration sent since
   the last set-aside counts
   (`an_answer_to_a_registration_from_before_a_set_aside_does_not_count`).
3. **A failed sync inside `freeze` was swallowed**, so the sync point could sync the
   file again, have a second `fsync` succeed after a write-back error on Linux, and
   release a `Written` for a lost allocation. Now a failed sync of an open block's file
   makes every later sync of it fail, and a failed sync in a handler makes the
   service's next `sync` fail, so it stops (`a_failed_sync_in_a_freeze_stops_the_service`,
   with the test-only registry `test_support::failing_syncs`).
4. **A cached primary that answered `Busy`, `NotReady` or `Unavailable` was given
   up** at the end of its window. An answer now keeps it
   (`a_cached_primary_that_answers_busy_is_kept`).

### Small fixes, made

- The builder's turn in `lookup/seal.rs` reduces the block id first, so it cannot
  overflow; it gives the same turns.
- `block_server/disk.rs`'s doc says the worker deletes only its own temporary file,
  after a failed write.
- `CLAUDE.md` gives the builder order as the code has it: servers that have not failed
  to build the block first, then the most ids.
- The flush and the partial flush assert in debug builds that `write_many` gave one
  result for each block.

### Risks and gaps noted, not fixed

- A build whose worker timed out can create its temporary file after the server
  deleted it; it stays until the next startup.
- On `SimNetwork` only, a late duplicate of an old `BuildSealed` makes the worker build
  it again, leaving a temporary file until startup.
- No directory is ever synced after a file is created or renamed (since before this
  work), so on Linux a new or renamed file's name may not survive a power loss.
- When a tick is due, the runner refills until the inbox is empty or a bound is
  reached, so it can take frames that arrived during the refill, not only those
  already waiting. Within the bounds.
- `many_writers_share_the_sync_points_of_servers_that_sync` needs two frames to arrive
  during one handle and sync on each server, and could fail on a very fast disk.
- Tests that prove less than their names: the sync-at-open tests check the synced
  length, not that `fsync` ran (tests run with syncing off); no test makes a real
  service's sync fail; `one_job_at_a_time_and_a_silent_worker_is_replaced` cannot tell
  the worker-address guard from the job being gone; `a_cancelled_job_only_cleans_up_after_itself`
  does not exercise the second delete; the scrub's version guard has no test of a
  block replaced meanwhile.
- In the cluster client, `Written { full: true }` from one server with silence from
  another counts as `Full`, so with the run-on rule it uses no try; bounded. An empty
  server set from `Locate` would report a write stored; no path returns one.
- Counters: tick-only batches are counted, and a batch whose sync failed is not.
- A service stopped by a failed sync looks silent in the load tool; its error is seen
  only at join.

## 7. The review of item 2

Committed with item 2, as `2fa7d76`. An agent reviewed the client API work (steps 1 to 4) against the plan and the code
under it. Each finding was checked against the code, and the user chose to fix them
all. The client API plan's Implementation notes ("After a review of steps 1 to 4")
record each fix and its test.

- **Bug, fixed:** a failed `RecordMut::insert` applied in pieces (larger than a
  quarter of the tree's budget) left the handle's length stale, so a later `delete`
  could underflow. Every failed edit of a handle now reads the length again, or marks
  it stale for the next operation.
- **Minor, fixed:** a gathered run that failed to apply left the position past the
  lost bytes; it now goes back to the run's start.
- **Test defect, fixed:** the transaction model test assumed edits that cancel out
  send nothing; it now tracks whether an edit changed the tree, on two seeds.
- **Gaps, filled:** tests for each edit by method failing, for `Magoi::local` failing
  (time-out, and a server that cannot open part way), and for the partition client
  replaced after a `resume` still in doubt.
- **Doc, fixed:** `Head::EMPTY` no longer says a new partition's head is index 0.
- **Found sound:** the commit order and `transact`'s rules, the write set on every
  edit path, the pool on every path and its addresses, `Keys` and `next_key_after`,
  startup and shutdown order, the wire messages, and that the in-doubt, wait and
  handle-failure tests take the paths they are named for. No departure from a decided
  or agreed point.

## 8. The append plan's build (item 3)

Built on 19 November 2026, all six steps, at the user's request to finish the plan and
review and commit it as a whole, and committed by the user as `677e2a2`. The plan's
Implementation notes have a part for each step, with its tests and the mutation checks
run on it, and parts on the reviews.

Final checks: 406 unit tests and 3 doc tests pass, `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check` are clean, and both simulator baseline tests pass
unchanged. The load tool's `commits` scenario ran cleanly on the development PC (no
rejections), as a smoke test of the new write set on real threads and disk.

New files: `src/btree/tests/append.rs` (the `append` and `compact` cases) and
`src/magoi/tests/appends.rs` (appends and compaction through the client API).

### Where the build reads the plan freely (accepted)

None of these changes an outcome the plan states. The first two touch the wording of
points marked **(agreed)** in section 8, and were built before asking, against the
rule in section 1. On 19 November 2026 the user accepted the three readings put to
them: `compact` writes the zeros itself and starts back from the first fragment (1),
and rewrites in same-length pieces (2). The plan records it in "Your answers" and at
each point. Entering a split long hole again as one (in 1) keeps the agreed rule that
long holes stay holes, so it needed no answer. Items 3 to 5 fill in cases the plan
does not address and were not put to the user one by one; item 3 widens the wording of
the agreed start rule, for dirty leaves in memory only:

1. **`compact` writes short holes as zeros itself** (section 8 says "by the flush's own
   rule"). The flush tidies only within one pool of bottom branches, so a short hole it
   zeroed at a pool boundary would leave a short leaf before a leaf, and a second
   compaction would not be a no-op. The outcome is the one the plan states: holes of at
   least `small_hole_cutoff` stay, shorter ones next to a rewritten run become zeros.
   To make it hold at every boundary, `compact` also starts back from the first
   fragment over the short holes, short leaves and dirty leaves just before it, to the
   last clean full leaf or long hole: the review found that taking in less leaves a
   fragment once flushed. So in that case it rewrites a little before "the first leaf
   below the cap with another leaf after it". And a long hole whose pieces lie in
   different bottom branches is entered again as one entry, so that the flush keeps it
   a hole. The other choice was the plan's wording exactly, with a second compaction
   sometimes finding a little more to do; the user chose the build's reading.
2. **`compact` rewrites in pieces of the same length** (`replace` of whole entries),
   rather than removing a run and inserting its bytes again. A failure part way then
   loses nothing; with remove-then-insert, the bytes not yet put back would be lost
   from the working tree.
3. **A fragment** is a leaf that is not a whole number of full leaves, which for
   stored leaves is "below the cap", and also covers a dirty leaf in memory over the
   cap.
4. **`Tx::compact` notes the key when the compaction fails too**, as for every other
   edit, since part of the record may be rewritten; one that changes nothing notes
   nothing, as the plan says.
5. **`clone_suffix` reads the path to the record's start** as well as the branches over
   the suffix (one branch a level), since where `offset` lies is known only from there.

### Also found

- **Two tests' expectations changed with the write-set format**, both in `magoi`:
  `the_write_set_holds_exactly_the_keys_edited` (pairs, then kinds) and
  `a_record_cut_to_nothing_is_gone_and_system_keys_open_for_reading_only` (a one-entry
  write set is 25 bytes, not 16). The partition model test's expectation changed as
  the plan said.
- **Three model tests do more each run**, so their sequences of calls differ from
  before: the B-tree model test (now also grafting suffixes, appending and compacting;
  its roll is 132 values, from 110), the record handle model test (now also appending;
  13 values, from 12) and the partition model test (now also appending). No assertion
  was removed or weakened.
- **The partition model test could hang rather than fail (fixed, section 9)**, seen
  with the merge broken on purpose. As first written here, an assertion in its `check` while hosted client
  threads run did not end the test; a later look showed that wrong. A check made to
  fail on purpose fails the test in seconds. The hang was a stall in the simulator: a
  stopped merge worker held the turn in a loop of the block client that only simulated
  time ended. It is found and fixed (section 9, `docs/model-test-hang-plan.md`).
- **No test reaches one put-back path** of the partial flush (unwritten pieces before a
  written piece of one leaf): `TestStore`'s `write_many` never answers `Ok` after an
  `Err`.

### The review of item 3

Two agents reviewed the build, one on the tree and one on the merge and the client
API. No wrong bytes, panics, lost edits or broken invariants. Fixed: `compact` could
leave a fragment once flushed (above), and could let the flush fill a long hole whose
pieces lay under different parents (now entered again as one hole); a boundary test
that proved less for a missing record; a missing test of failing appends; and three
comments. Left for the user, not decided yet: a failed apply inside `write` or
`append` drops the gathered bytes and reports only to that caller (a `BufWriter`
dropped unflushed loses them; a retried append that failed part way repeats its first
pieces), as writes already did; making every such failure fail `commit` is a change to
the client API's error handling. The plan's Implementation notes, "After a review of
the whole build", list each point.

### The final review

One more agent reviewed the whole working tree: nothing serious, the three checks
passed, no test weakened or deleted. Its points, as the append plan's Implementation
notes ("After a final review") record them: the documents now agree on what the user
accepted about `compact`; the account of the model test hang is corrected (above);
and a test now checks that a failed append or compaction is noted with its kind (406
unit tests). One point needed the user: `compact` can leave a fragment once flushed
when the record has another pending edit before its first fragment (a dirty leaf
beside a short hole, ahead of a clean full leaf). Bytes and declarations are
unaffected. The user chose not to move the start rule for it, since one short leaf in
a rare case matters little and the next compaction packs it; the promise of a packed
record once flushed is narrowed to records with no other pending edit, in the code's
docs and `CLAUDE.md`, and the B-tree model test's after-flush check (new in this work)
is narrowed to match.

## 9. The partition model test hang (found and fixed, committed as `c09dd17`)

Found while item 3 was built, and planned on 19 November 2026 at the user's request in
`docs/model-test-hang-plan.md`. It is not part of the original request. The user then
asked for the investigation and the fix in one request, and both were done the same
day. Step 0, the correction of the account in this document and the append plan, was
committed with item 3, and the rest as `c09dd17`. The plan's Implementation notes have
the details.

- **The cause:** `ClusterBlockStore::next_block` asked for a block in a loop that only
  a budget of simulated time ended. To a stopped hosted thread every endpoint is
  closed, so its waits end at once and the clock never moves: a merge worker stopped
  while it flushed a merged tree looped there for ever, holding the turn. It spins (a
  whole core, memory growing); the plan's experiment 3, "no CPU", was wrong, and so
  were its four hypotheses. A correct build can reach it; the broken merge only made
  merges, and so flushes, more common.
- **The fix:** `next_block` ends `Unavailable` on a closed endpoint. One line.
  `a_thread_stopped_in_a_write_gives_up_at_once` reproduces it in miniature.
- **A stall detector in the simulator** (`transport/sim.rs`, "Stalls"): threads
  waiting for the turn watch in real time whether the simulation moves. After the
  limit (60 seconds; `set_stall_limit`), a thread that goes on calling the simulator
  without waiting panics with a report of every thread and its own stack, and a hosted
  thread blocked outside the simulator has the report raised on the test's thread. It
  found the cause without a debugger. Not covered: the test's own thread blocked
  outside the simulator, and a service that never returns from a handler.
- **A switch,** `DB_BREAK_APPEND_HEAD_CHECK`, drops the head's prefix check of an
  append in the `records` merge, as the reproduction.
- **The partition model test did not notice that broken merge:** with the fix in, it
  passed under the switch. It now checks that a merged append's record still starts
  with the bytes it had in the commit's base, and fails under the switch in a tenth of
  a second. A new assertion in a model test; none was removed or weakened.
- **Step 5**, built after the user accepted assumption 5: the model test's own waits
  (for the partition to open, for its head, for the clients to end a round) fail the
  test after 60 seconds of simulated time, saying what was waited for. The longest
  over seeds 0 to 99 was 4.5 seconds.

## 10. No compatibility between versions (committed as `c09dd17`)

The user said on 19 November 2026 that nothing is deployed, so compatibility between
versions has no priority, and asked for the two things kept for it to be removed.
`CLAUDE.md` now says so under "Project".

- **The sealed file's version 1 reader is removed** (`block_server/sealed.rs`).
  Version 2 is the only version written and read; a file of any other version is
  refused, which at startup means it is renamed `.corrupt`. The format written did
  not change, so both baseline tests pass unchanged. Two tests of version 1 went
  (`a_version_one_file_is_still_read`,
  `a_version_one_file_is_opened_read_and_scrubbed_whole`) and one came
  (`a_file_of_another_version_is_refused`), and
  `the_metadata_alone_opens_what_the_whole_file_opens` and
  `the_metadata_alone_finds_damage_outside_the_chunks` lost their version 1 parts.
  409 tests pass, with clippy and fmt.
- **The cold-read data set on the second machine is version 1** (section 4). Do not
  start block servers on `~/db_work/cold` with this code: write the set again first.
  It is the set throughput step 5's gate is measured on.
- **The old 16-byte write-set format had no code to remove**: `decode_write_set`
  never read it. Its two tests checked that a write set that does not decode is a
  conflict with no detail, and are kept under names that say so
  (`a_write_set_that_does_not_decode_is_a_conflict_with_no_detail`,
  `records_rejects_a_write_set_that_does_not_decode`).
