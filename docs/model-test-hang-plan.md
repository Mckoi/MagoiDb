# The partition model test that hangs: investigation and fix plan

This is a plan for finding and fixing why `partition_tests::model::the_model_with_faults`
can hang instead of failing. It was seen while the append plan was built
(`docs/append-plan.md`, Implementation notes, step 3), and noted in `docs/handoff.md`
sections 5 and 8.

Decisions that came from you are marked **(decided)**. Points you accepted when I
proposed them are marked **(agreed)**. Everything else is my choice, and the ones worth
your attention are listed in [Assumptions to confirm](#assumptions-to-confirm).

**Status:** proposed on 19 November 2026, and built the same day at your request:
the cause is found and fixed. Every build step is done: steps 0 to 4 and 6 first, then
step 5 (bounds on the test's own waits) once you accepted assumption 5. Assumptions 1
to 4 were taken as written, with the departures the
[Implementation notes](#implementation-notes) list. Not committed.

**The cause, in short:** `ClusterBlockStore::next_block` asked for a block in a loop
that only a budget of simulated time ended. To a stopped hosted thread every endpoint
is closed, so each wait ends at once and the clock never moves: a merge worker stopped
while it flushed a merged tree looped there for ever, holding the turn. Sections 2
and 3 below are kept as they were written, before that was known: experiment 3 is
wrong (the thread spins, it is not parked), and none of the four hypotheses is the
cause.

Four things are easy to miss. They are as written before the cause was known: the
second and third are now known to be wrong (a correct build reaches the stall, and
the stalled thread uses a whole core).

- **The account in the other documents is wrong.** They say an assertion in the
  test's `check`, while hosted client threads run, does not end the test. A check
  made to fail on purpose (section 2, experiment 1) failed the test in 4 seconds. The
  hang is something else: a stall in the simulator (section 2).
- **It has only been seen with the merge broken on purpose.** Whether a correct build
  can reach it is not known. Breaking the merge changes which trees are built, so the
  run takes another path through the same simulator, and that path stalls. The cause
  is most likely in the simulator or a worker, and could be reached by other runs.
- **A stall uses no CPU.** Every thread is parked, so nothing times out in simulated
  time, and the test runs forever. Only a check against real time can turn it into a
  failure.
- **The baselines must not move.** Whatever changes in `transport/sim.rs` must leave
  `runs_match_the_recorded_baseline` and `a_cluster_run_matches_the_recorded_baseline`
  passing unchanged.

## 1. Terms

| Term | Meaning |
| --- | --- |
| **Hosted thread** | A real thread the simulator runs, one at a time: a test's client, or a worker a service starts through `SimHost` (a block server's disk worker, a partition server's merge worker). |
| **The turn** | Which thread may run (`State::turn`). It passes only inside a simulator wait. |
| **Stopped** | A hosted thread whose endpoints are closed (`close_thread`): to it, every endpoint acts closed, so its waits end at once. |
| **Stall** | The thread with the turn is blocked outside the simulator, so no thread ever runs again. |

## 2. What is known

All of this was found in a scratch copy of the working tree; the repository was not
changed.

**Experiment 1: a failing check fails the test.** `check` was made to assert false
after round 1. The test failed in 4 seconds, and `SimCluster`'s `Drop` ran to its end
each time. So a panic on the test's thread while hosted threads run is handled:
`SimNetwork::shutdown` only closes the hosted threads' endpoints while the test's
thread is panicking, and the test thread does not wait for them.

**Experiment 2: the hang, with the merge broken.** With `Records::evaluate`'s check that
the head kept the base's first `from` bytes removed, the test ran rounds 0 to 10 of
seed 0 with every `check` passing, then stopped in round 11, part way through the
clients' transactions. No panic, no timeout on the test's thread (its two-second
`recv` never returned), and no line printed for 100 seconds.

**Experiment 3: the process is idle.** Sampled 60 and 75 seconds in, the test process
had used 0.5 seconds of CPU both times, with 8 threads. Nothing spins: every thread is
parked.

**Experiment 4: who holds the turn.** `wait_for_turn` was made to report the state
when the test's thread had waited 20 real seconds for the turn:

- `turn = 10`, and hosted thread 10 shows `Running`;
- thread 10 is **stopped** (`stopped = true`), and its OS thread has not finished;
- the test's thread waits in `recv` on its control endpoint; the two hosted clients
  (threads 1 and 2) and four live workers wait in `recv`; eight finished threads are
  `Done`.

`Running` is set when a thread takes the turn and leaves the simulator's wait, so
thread 10 is in its own code, outside any simulator call, and blocked there: it uses
no CPU. It never waits in the simulator again, so the turn never passes on. Thread 10
was started by a service through `SimHost`, so it is a disk worker or a merge worker,
and it had been stopped: its service crashed or stopped, or the partition server
replaced it after `evaluate_timeout`.

**What is not known:** which worker thread 10 is, where it is blocked, and on what.

## 3. Hypotheses

In the order to test them. Each says what would show it.

1. **The stopped thread is blocked on a lock that a parked thread holds.** A parked
   thread holds a `std::sync::Mutex` while it waits for the turn, and thread 10 asks
   for it. Candidates: the test's `history` mutex (only the clients take it); the
   test-only registries `test_support::synced` and `failing_syncs` (taken briefly by
   services and the simulator's crash code); the simulator's own `state` and
   `requests` mutexes. *Shown by:* thread 10's stack in `Mutex::lock`, and the holder's
   stack in `wait_for_turn`.
2. **The stopped thread has ended its body, and `finish` is blocked** before it marks
   itself `Done`: its first statement locks `state`. *Shown by:* a stack in `finish`.
   This would be a fault in the simulator's own locking.
3. **A worker blocks on the operating system**, in a file call the disk worker makes on
   Windows (a delete, rename or open of a file another thread has open). *Shown by:* a
   stack in a file call. The same run on Linux would not stall.
4. **The simulator's bookkeeping is wrong for a stopped thread**: `State::me` finds a
   thread by its OS thread id, and a stopped thread's waits end at once. If thread 10
   was handed the turn while it was not in a simulator wait (for example while it was
   starting, or after `stop_thread` closed it), it would show `Running` without
   running. *Shown by:* thread 10's stack in `wait_for_turn`, waiting for a turn that
   already names it, which would mean a lost wakeup.

## 4. Investigation

**Step A: a stall detector (assumption 1).** Test-only, in `transport/sim.rs`.
`wait_for_turn` waits on the condition variable with a real-time timeout. If the turn
has not changed for `STALL_LIMIT` of real time (60 seconds, assumption 2), the thread
that notices panics with a report: the simulated time, the turn, every thread's wait,
whether it is stopped and finished, and a **label** for each hosted thread. The label
says who started it: the test, or `SimHost` for which service and address, recorded
when the thread is spawned. The panic reaches the test's thread as any other does, so
the test fails with the report instead of hanging. That turns the symptom into a
failure on its own, whatever the cause.

**Step B: a reproduction that stays.** The broken merge is the only known trigger. Add
a test-only switch, as `DB_BREAK_HOLD_RULE` is (`test_support`), that drops the head's
prefix check in `Records::evaluate` (assumption 3), so the hang can be reproduced from
the repository at any time: `DB_BREAK_APPEND_HEAD_CHECK=1 cargo test --lib
partition_tests::model`. With step A in, it should fail with the stall report.

**Step C: find where thread 10 is blocked (assumption 4).** In order, stopping at the
first that answers:

1. The label from step A says which worker it is, and what had stopped it.
2. **Stacks of every thread.** On Linux: run the reproduction on the second machine
   (`ssh 192.168.0.12`, see `docs/handoff.md` section 4), and attach
   `gdb -p PID -batch -ex "thread apply all bt"` when it stalls (check first that gdb
   is installed; there is no sudo). On Windows: a dump with `procdump -ma` or a
   debugger attach (`cdb`), if either is installed. A Linux run also tests hypothesis
   3: if it does not stall there, the cause is a Windows file call.
3. If no stack can be taken: markers in the worker loops (`partition/worker.rs`,
   `block_server/disk.rs`) and in `ClusterBlockStore`'s request loop, printed by the
   reproduction only, to narrow the place down.

**Step D: confirm the cause** with a test that reproduces it in miniature, on a bare
`SimNetwork` where possible: the smallest hosted threads and services that stall the
same way. It must fail (with the step A report) before the fix.

## 5. Fixes

What the fix is depends on step C. What can be said now:

- **Step A stays whatever the cause** (assumption 1): a stall in any test fails it
  with a report.
- **For hypotheses 1 and 2:** no thread holds a lock across a simulator wait, and the
  simulator takes no lock a parked thread holds. The fix is in whichever code holds it.
- **For hypothesis 3:** the disk worker's file calls must not block on files a parked
  thread has open; for example, close a file before handing over the turn, or retry
  later instead of waiting.
- **For hypothesis 4:** the simulator hands the turn only to a thread waiting in it, and
  a stopped thread that leaves its body is always marked `Done` before the turn moves.
  A unit test in `transport/sim.rs` for each case.
- **The test's own `recv` loops** (`check`'s `head` loop, the wait for the clients'
  `Pong`) loop without a bound while the partition is unavailable. That is right under
  faults, but could hang if a fault never heals. Bound each by a number of simulated
  seconds, failing the test with what it was waiting for (assumption 5).

## 6. Tests

- **The stall detector:** a test in `transport/sim.rs` whose hosted thread blocks on a
  `Mutex` the test's thread holds, which must fail with the report, not hang. It runs
  with a short limit (the limit is a field, set small for this test).
- **The cause:** the miniature reproduction of step D, failing before the fix and
  passing after.
- **The reproduction:** the model test under the switch of step B, which before the fix
  fails with the stall report, and after it fails on the wrong head, as it should.
- **No change elsewhere:** both simulator baseline tests pass unchanged, and the whole
  suite, clippy and fmt pass at each step. The model test passes five runs in a row
  without the switch.

## 7. Files

| File | Change |
| --- | --- |
| `src/transport/sim.rs` | the stall detector, thread labels, the report; the fix if the simulator is at fault; their tests |
| `src/test_support.rs` | the switch that breaks the merge's head check |
| `src/partition/merge.rs` | read the switch (test builds only) |
| `src/partition_tests/model.rs` | bounds on its `recv` loops, if agreed |
| the worker or service at fault | the fix |
| `docs/handoff.md`, `docs/append-plan.md` | correct the account of the hang |
| `CLAUDE.md` | the stall detector and the switch, in the simulator's description |

## 8. Build order

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings` and
`cargo fmt --check` passing, and both baseline tests unchanged.

0. **Correct the account** in `docs/handoff.md` (sections 5 and 8) and
   `docs/append-plan.md` (step 3's notes): a stall in the simulator, not an assertion
   that fails to end the test. (After the append plan is committed, or with it.)
1. **The stall detector**, its labels and its test (step A).
2. **The switch** and the reproduction under it (step B).
3. **The investigation** (step C): find the blocked thread and its cause; write it in
   this plan's Implementation notes, and stop to report before fixing.
4. **The fix**, with the miniature reproduction (step D) and the unit tests for it.
5. **Bounds on the test's own waits**, if assumption 5 is accepted.
6. **Tidy-up:** `CLAUDE.md`, the handoff, and this plan's notes.

## Assumptions to confirm

1. **A real-time stall detector in the simulator**, kept after the fix, so that any
   future stall fails its test with a report. The other choice is a time limit on each
   test from outside (none is built into `cargo test`), which would say nothing about
   the cause.
2. **A limit of 60 seconds of real time without the turn moving.** The slowest test
   steps the simulation without long real pauses, so this is far above anything
   normal, but it would add a minute to a stalled run before it fails.
3. **A switch that breaks the merge's head check on purpose**, kept in the code like
   `DB_BREAK_HOLD_RULE`, as the one known trigger. The other choice is a reproduction
   only in a scratch copy, which a later session would have to make again.
4. **Taking stacks on the second machine** with gdb, if it is installed there, since it
   is the simplest way to get every thread's stack, and a Linux run also tests
   hypothesis 3.
5. **Bounding the test's own `recv` loops** in simulated time, failing with what they
   waited for. This is not the cause of this hang, but the same kind of silent loop.

## Implementation notes

- **Step 0** (19 November 2026): `docs/handoff.md` (sections 5 and 8) and
  `docs/append-plan.md` (step 3's notes) now describe the hang as a stall in the
  simulator and point here; `CLAUDE.md` lists this plan.

### The findings (19 November 2026)

- **The thread spins; it is not parked.** Experiment 3 is wrong. Run again from the
  repository (step 2's switch, the test binary run directly), the test process used a
  whole core and grew by about 11 MiB a second: 43 seconds of CPU and 460 MiB after 45
  seconds, 54 seconds and 570 MiB ten seconds later. Whatever was sampled for
  experiment 3, it was not the test's process. So none of the four hypotheses is the
  cause: nothing is blocked on a lock, in `finish` or in a file call, and the
  simulator's bookkeeping is right.
- **Which thread, and where.** The stall detector's report, on seed 0 at 30,460 ms of
  simulated time: thread 10 is a worker of the service at node 500, partition server
  0's merge worker, stopped and `Running`. Its stack: `worker::run` → `evaluate` →
  `BTree::flush` → `Access::write_many` → `ClusterBlockStore::write_many` →
  `write_window` → `next_block` (`block_store/cluster.rs`).
- **The cause.** `next_block` sent `NextBlock` and waited for the reply in a loop that
  ended only on a reply or once its budget of simulated time (`max_attempts` request
  timeouts) was spent. A stopped thread's endpoints act closed: `send` drops the frame
  and `recv` returns at once, with the clock where it was, since the clock moves only
  in a wait. So the budget never ran out, and the loop ran for ever with the turn,
  adding a request id to its list each time round (the growing memory). Every other
  loop of the block client is bounded by a count of attempts, and the partition
  client's loops by time already check `is_closed`.
- **How it is reached.** A merge worker is stopped while it writes: the write to the
  current block fails at once (closed), the client moves on, and asks for another
  block. A worker is stopped when its partition server stops, crashes or replaces it
  after `evaluate_timeout`, and it writes only when a merge grafted something, in the
  flush before it answers.
- **A correct build can reach it.** Nothing in the path needs the broken merge. With
  the head's check dropped more commits are merged, so more flushes are under way when
  a partition server stops, which is why it showed there. Shown by a run: with the
  merge as it should be, the fix taken out and the model test widened to 100 seeds,
  seed 34 stalled with the same stack (partition server 1's merge worker, in
  `next_block` under `evaluate`'s flush). Seeds 0 to 2, the ones the test runs, do not
  reach it, which is why it had not been seen. With the fix, all 100 seeds pass, the
  model test's new assertion included (the test itself still runs seeds 0 to 2).
- **On a real network** (`LocalNetwork`) the same loop on a closed endpoint ended once
  its budget of real time was spent, after spinning for that long. It now ends at once.

### What was built

- **Step 1, the stall detector** (`transport/sim.rs`, "Stalls" in the module's
  documentation). It departs from section 4's step A in four ways:
  - **It watches whether the simulation moved, not whether the turn changed.** A
    counter (`State::progress`) goes up when a thread waits, a step runs, the turn
    changes hands or a thread ends. The turn alone is no measure: a thread that waits
    and is picked again keeps it.
  - **A stall is four looks in a row**, a quarter of the limit apart, that found the
    counter where it was, not one comparison of real times. So a pause of the whole
    process (under a debugger, say) is not taken for a stall.
  - **A thread that loops reports itself.** After the limit, the thread holding the
    turn is *suspected*. If it then makes 1,000 simulator calls without waiting
    (`send`, `now`, `is_closed`, a `recv` or `run_for` that ends at once), it panics
    inside the call, with the report of every thread and its own stack
    (`Backtrace::force_capture`). The panic unwinds the thread with the turn, and
    reaches the test's thread as any other hosted panic does. A suspected thread that
    waits again was only slow, and the suspicion is dropped. This is what found the
    cause: the machine has no debugger, so assumption 4 (gdb on the second machine)
    was not needed.
  - **A thread blocked outside the simulator** makes no call, so one look later (a
    quarter of the limit more) a waiting thread stops it, puts the report in
    `State::stall` and gives the turn to the test's thread, which panics with it. No
    stack can be given. A waiting hosted thread never panics itself: its unwinding
    would run destructors without the turn. `finish` hands nothing on for a thread the
    turn was taken from.
  - **Not covered:** the test's own thread blocked outside the simulator (no other
    thread can fail the test, and a hosted thread left waiting by a test that has ended
    looks the same), and a service that never returns from a handler (it runs with the
    simulator's lock held, so no thread can even look).
  - The limit is `STALL_LIMIT`, 60 seconds, a field that `set_stall_limit` changes.
    Each hosted thread has a label: "started by the test" or "a worker of the service
    at node N", from the service whose step, start or stop made the request.
  - Nothing here draws from the seed or moves the clock, and both baseline tests pass
    unchanged.
- **Step 2, the switch.** `DB_BREAK_APPEND_HEAD_CHECK` (`test_support::switches`,
  read by `merge::head_check_broken`, which is `false` outside the tests) drops the
  head's prefix check of an append in `Records::evaluate`. Before the fix,
  `DB_BREAK_APPEND_HEAD_CHECK=1 cargo test --lib partition_tests::model` failed after
  76 seconds with the stall report above.
- **Step 3, the investigation:** the findings above. It was not stopped to report
  before the fix, since you asked for the fix in the same request.
- **Step 4, the fix.** `next_block` also ends, `Unavailable`, when its endpoint is
  closed. One line; no other loop needed it. The miniature reproduction is
  `a_thread_stopped_in_a_write_gives_up_at_once` (`block_store/cluster/tests.rs`): a
  hosted thread writing through a `ClusterBlockStore` on a `SimCluster`, stopped in
  the middle of a write, ends at once with no simulated time passed. Without the fix
  it failed after 60 seconds with the stall report, the stack in `next_block`.
- **The partition model test did not notice the broken merge**, so section 6's "after
  it fails on the wrong head, as it should" was not true: with the fix in and the
  switch on it passed. Its model put an append's bytes after whatever the record held,
  which is also what the broken merge does after a head that replaced the record.
  (Three targeted tests did fail under the switch: two in `partition/merge.rs` and
  `records_merges_appends_to_one_record_in_commit_order`.) The model test now records
  the entry each commit was built on, and checks for each merged append that the
  record still starts with the bytes it had in that entry, and that the declared
  `from` is its length there. Under the switch it now fails in a tenth of a second
  ("an append merged after its base's bytes were changed", seed 0, round 1), and it
  passes without. This is a new assertion in a model test, beyond what this plan
  listed.
- **Tests:** in `transport/sim.rs`,
  `a_thread_blocked_outside_the_simulator_fails_the_test` (section 6's lock test),
  `a_stopped_thread_that_loops_fails_the_test` (the loop, in miniature on a bare
  network) and `a_suspected_thread_that_waits_again_has_not_stalled`; the first runs
  with a limit of 200 ms and the second with one second, so that the looping thread
  makes its calls well within one look. 410 tests pass, with clippy and fmt; the model
  test passed on 100 seeds without the switch.
- **Step 5, bounds on the test's own waits** (built after you accepted assumption 5).
  The stall detector does not cover these loops: each waits, so the simulation moves.
  In `partition_tests/model.rs`, three waits now fail the test once they have lasted
  `PATIENCE`, 60 seconds of simulated time, saying what was waited for with the seed
  and round: `check`'s wait for the partition's head, the wait for the hosted clients'
  `Pong`, and `Client::new`'s wait to open the partition, which section 5 did not
  list but is the same kind of loop. The longest of them over seeds 0 to 99 was 4.5
  seconds, so the bound is 13 times that. With the bound set to 2 seconds the test
  failed as it should ("waited 2.71s of simulated time for clients {..} to end the
  round: seed 0 round 2"). `Client::new` now returns `None` on a closed endpoint, and
  a hosted client then ends: no simulated time passes for a stopped thread, so the
  bound alone would not end that wait.
- **Step 6:** `CLAUDE.md`, `docs/handoff.md` (sections 5, 8 and 9) and
  `docs/append-plan.md` (step 3's notes) say what was found and built.
