# Hand-off: continuing the plans

This is for whoever continues the work, a person or a new session. It says what the
original request asked for, what is done, and how to do the rest. Read `CLAUDE.md`
first for the architecture, then this, then each plan before you build from it.

Written on 18 November 2026. Nothing in this work is committed. The last commit is
`5270999`, and about 50 files are changed or new in the working tree. The user makes
every commit.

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
| 2. Client API steps 1 to 4 | Not started. Blocked on assumptions 1 to 5, 7 and 8. |
| 3. Append steps 1 to 5 | Not started. Its review is unfinished, and assumptions 1, 2, 4, 5 and 6 are open. |
| 4. Client API step 5 and tidy-up | Not started. |
| 5. Throughput step 5 and tidy-up | Not started. Step 5 waits on the gate in section 8 of that plan. |

Work done beyond the request, at the user's direction:

- **`docs/load-findings-plan.md`**, all six steps, tidy-up included: builds spread over
  servers, sealed files of version 2 with a startup that reads only their metadata and
  a scrub on the disk worker, a client that waits out `NoServers`, commits that start
  from the cached primary, and primaries spread over the members. After a review the
  user also chose that a server registers again after it sets a sealed file aside.
- **A bound on open sealed files** (`max_open_files`), after `write-data` ran out of
  file handles (block-services plan, "After the build: a bound on open sealed files").
- **Targeted crash tests**, per server and cluster-wide, after the throughput plan's two
  checks found that the model tests passed with a rule broken on purpose.

`CLAUDE.md`'s Architecture section describes the code as it is now, throughput steps 1
to 4 included. Each plan's Implementation notes say where the code departs from it,
with the numbers measured.

## 3. How to continue

### First: the review's bugs (done)

Section 6 lists the four bugs the review found and the small fixes. All are fixed,
with a test for each, and recorded in the throughput and load-findings plans'
Implementation notes. 323 tests pass. Nothing of it is committed.

### Item 2: the client API plan, steps 1 to 4

1. **Ask the user** about the open assumptions in `docs/client-api-plan.md`
   ("Assumptions to confirm"): 1 (`io::Write` overwrites and extends, inserting is a
   method of its own), 2 (one writable handle at a time), 3 (a pool of client sets),
   4 (a failed flush loses the changes), 5 (`transact` retries `Stale`, `Conflict` and
   `BaseTooOld` up to 10 times and resumes an in-doubt commit once), 7 (the module is
   `magoi`, with `Magoi::local` as the only way in) and 8 (the defaults). Record the
   answers in that section, and change the Status line from "proposed".
2. **Check the plan against the code as it now is.** It was written before the work
   above. Two notes are already in it: the block client now waits out `NoServers`
   (section 4, the `CountServers` wait is still needed), and the throughput plan's
   load tool exists already. Also check what it says about `PartitionClient` against
   the cached location, and anything about the block client against `write_many`.
3. **Build steps 1 to 4** of its section 13, one at a time, stopping after each:
   1. tree additions (`into_store`, `TreeCaps::DEFAULT`, `next_key_after`);
   2. the system (`CountServers`, `Magoi::local`, the connector, the pool,
      `create_partition`, `partition`), then transactions (`Tx`, the write set,
      `put_system`, `commit`, `transact`, `resume`), each part ending with the checks;
   3. record handles (`Record` with `Read` and `Seek`, then `RecordMut` with `Write`);
   4. views and keys.
   `CountServers` is a new message: the wire tests count message variants (67 now) and
   need a sample of it.

### Item 3: the append plan, steps 1 to 5

1. **Finish its review first**, as the request says: read it against the code (the
   B-tree's flush and partial flush changed in throughput step 4, and the `records`
   merge is as in `partition/merge.rs`), list problems, and let the user accept fixes.
2. **Ask about assumptions 1, 2, 4, 5 and 6.**
3. **Build steps 1 to 5** of its section 11. Step 4 needs the client API plan's steps 2
   and 3.
4. **Carry the `appended` flag through the partial flush.** Throughput step 4 is built,
   so this plan is the second of the two that touch the leaf writer: the leaves a
   `write_many` batch did not write are put back in `write_marked_leaves`
   (`btree/pressure.rs`), where unwritten pieces of one leaf next to each other go back
   as one dirty leaf. That is where the flag must survive. The plan's section 4 says
   so, and its failed-partial-flush test must cover it.
5. **Then its tidy-up** (its step 6): `CLAUDE.md`, and the partition plan's description
   of the `records` write set.

### Item 4: the client API plan, step 5, then its tidy-up

The combined bounds walk, then the read cursor, then hole-aware seeking (its section
9). Then the tidy-up: `CLAUDE.md`'s Architecture section, and the notes in the other
plans.

### Item 5: throughput step 5, then its tidy-up

1. **Decide the gate with the user.** Section 8 of the throughput plan runs only if
   reads that miss the page cache wait behind the disk. The evidence so far is in its
   Implementation notes, "After step 4: reads that miss the page cache, for step 5's
   gate": a 4 KiB `Read` took 328 to 360 µs on the service thread with its pages
   dropped against 98 µs cached, and on the 122 GiB data set 492 µs at p50 with each
   server 73% busy at 1,500 reads a second. Present it, and let the user decide. Take
   fresh numbers on the second machine first if the code has changed much since.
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
  sealed files, larger than memory), `~/db_work/warm` (2 GiB of 64 KiB allocations) and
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
   now asserts that both ways open the file.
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
