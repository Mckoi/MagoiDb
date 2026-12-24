---
paths:
  - "src/bin/load/**"
---

# Load tool (`src/bin/load/`, `docs/service-throughput-plan.md`)

The load tool measures how fast the database is. It is the binary `load`, which `cargo run --release` runs. It starts a real system, with its services on threads and its files on disk, runs clients against it for a while, and prints what they saw.

The first comment of `main.rs` lists the scenarios and the options. The first comment of each larger scenario's file says what it measures and how. This file keeps what those do not say: how to take numbers that can be trusted, the traps, and what to change together.

## Terms

- A *scenario* is one kind of measurement, named on the command line, such as `writes`. With no name, the tool runs `all`: `writes`, `reads`, `seals`, `commits` and `flushes`. The others run only by name.
- A service's *runner* is the loop that gives it its messages. It keeps *counters*, such as the frames it handled and the time of each sync.
- The words of the block services (allocation, open and sealed block, open pool, group, shape) are defined in `.claude/rules/block-services.md`. The *sweeper* finds the space that no version of a partition uses (`.claude/rules/reclaim.md`).
- A *data set* is a directory of allocations that `write-data` writes and keeps, for a later run to read.
- The *laptop server* is the older, slower machine that is closest to the hardware the system is meant for. Some plans and comments call it the second machine.

## Two kinds of system

- **The tool's own cluster** (`cluster.rs`) runs the scenarios of `scenarios.rs`: those of `all`, and `write-data`, `read-data` and `settle`. The tool opens each service itself and reads its counters.
- **A system made with `Engine::local`** runs seven scenarios, each in a file of its own: `tables`, `tables-writers` (`writers.rs`), `clearing`, `history`, `catch-up-reads` (`catch_up.rs`), `index-build` (`build.rs`) and `sql-costs`. These measure the calls of the table model, and print no counters.
- `sync-probe` (`probe.rs`) starts no system. It only appends to files and syncs them.

`--servers N` sets the shape of both kinds: N servers of each kind, N copies of each block and N members of each partition.

## Taking measurements

- **Decide from numbers taken on the laptop server.** Its syncs are several times slower than the development PC's, so the two can point to different conclusions. Give the PC's numbers only beside them.
- Its disk changes speed within minutes. Run what you compare in turns, more than once, and suspect the disk before the code when one run stands out.
- Record the numbers in the Implementation notes of the plan that they decide. The first line of the output says what machine and settings they are for.
- New numbers from `read-data`, or from `commits` with `--sync-thread`, also update `docs/client/introduction.md`, section 4.

### Reads that miss the page cache

A read of a data set just written comes from the operating system's page cache, and the tool cannot empty that cache. So one run writes the data set and a later run reads it, after a restart of the machine or with a data set larger than its memory.

1. `write-data DIR` writes the data set. A large one can be written with `--no-sync`.
2. `settle DIR` has every open block sealed, and waits until all are. Without it, some of the later reads would come from open blocks.
3. `read-data DIR` reads each allocation once at most, half of them alone and half beside writers.

- **`read-data` adds to the data set.** Its writers write into the same directory, and those allocations are never read.
- Give all three the same `--servers`. The tool's own cluster writes no shape file, so the directory does not record its shape.
- The scrub reads every sealed file once after the start, which also brings it into the page cache. `--scrub-rate` sets how fast.

### `commits`

- The clients build their trees by hand and do not go through a model. So each one calls `begin_work` with its partition's group before a commit, or the primary refuses the commit. It also writes the commit's write set and stamp, with `named::write_metadata`.
- After each run it prints the height of the first partition's tree. A flush writes at least one block for each level, so read the number of block syncs for each commit against the height.
- With `--sweep S`, the run also says how many versions the sweeper was behind when the clients stopped, and how long it took to catch up.

### `clearing`

- It compares settings of the sweeper on the same work, each on a new system. Blocks are protected for seconds and not for a day, so that they are cleared at the rate at which they are written, as in a system that has run for days.
- The sweeper looks, adds up and checks every few seconds there, and once a minute, an hour and a day by default. So the cost it shows is higher than a real system's.
- The bytes written to the disk come from `/proc/self/io`, so they are 0 on Windows.

### `history`

- It sets the system's clock forward by an hour after each hour's commits (`Engine::advance_clock`), so that months of hourly periods and daily passes take minutes. The sweeper's intervals are the defaults, but for `look_every`, which is a real wait.
- The clock may only jump while nothing is under way, since every timeout ends at once. So there is one client, and the tool waits for the sweeper after each hour. The shape should be single (`--servers 1`), where no server can be taken for lost.
- The time of a look is measured from outside, with a poll each millisecond. `Engine::space` is answered during a look too, and its report is new before the daily check has begun. So the tool ends each measurement with a question that the sweeper takes up only between two looks (`Engine::try_retention`). The bytes read are the process's `rchar`, so they include what the block servers read, and what came from the system's cache.
- `--snapshots` gives the window a rule for snapshots, and `--more-days` says how many days follow. With `--days` a little above `--keep-days` and many more days, the snapshots come one by one, as in a system that runs for a year. With many `--days` they are all made in the first clean-up.
- At the end it stops the system and starts it again, twice. The sweeper's clock is set forward at once. The first look after a start adds nothing up, because the sums are in the group's file, so the look an hour later is timed too. Before the second start the system's cache is emptied of the files (`dd iflag=nocache`), on Linux alone.

### The cost of reads for the SQL planner

`sql-costs` measures single reads through the public calls of `tables`. To time a whole statement with a plan that the planner did not choose, use the ignored tests of `src/sql/tests/costs.rs` instead. Only the crate's own tests can force a choice (`Choices`).

## Traps

- **There is no sweeper without `--sweep`**, on either kind of system, but for `clearing`, which starts its own. A system made with `LocalConfig::default()` has one, so turn it on to measure what an application gets.
- `timed` has each client make one call before the clock starts, so that its first contact with the services is not in the numbers.
- The block clients of the tool's own cluster have no cache, so that every read goes to a server. Those of an `Engine::local` system have one.
- `take_counters` returns each service's counters since the last call, and sets them to zero. `timed` takes a function that runs just before the clock starts: call `reset_counters` there.

## Changing the tool

**To add a scenario:**

1. Add it to `Command`, and to `parse` and `run` in `options.rs`.
2. If it takes a directory, add it to `print_machine`, so that the first line names that directory.
3. Describe it twice in `main.rs`: in the first comment, and in `usage`, which `--help` prints.
4. If it is large, give it a file of its own, whose first comment says what it measures.

**To add an option:** add it to `Options` and `parse`, and describe it twice in `main.rs` as above. An option that changes a setting of the services must reach both kinds of system. Set it in `Options::local_config` for the scenarios on `Engine::local`, and in `Cluster` for the tool's own cluster. `Cluster` takes only the lookup service's settings from `local_config`.

## Where things are

- `main.rs`: the entry point and the two descriptions of the command line.
- `options.rs`: the command line, and the first lines of the output.
- `cluster.rs`: the tool's own cluster, its clients and its sweeper.
- `clients.rs`: the timed run, the writers and readers, and a seeded generator.
- `report.rs`: the summary of the clients' times, and the tables of counters.
- `scenarios.rs`: the scenarios on the tool's own cluster.
- The other files each hold one scenario, as listed above.

These plans say why each scenario was made, and hold its numbers:

| Scenario | Plan in `docs/` |
| --- | --- |
| Those of `scenarios.rs` | `service-throughput-plan.md` |
| `tables`, `tables-writers` | `table-model-plan.md` |
| `clearing`, `history` | `reclaim-space-plan.md` |
| `catch-up-reads`, `index-build` | `schema-change-plan.md` |
| `sql-costs` | `sql-counts-plan.md`, section 9 |
| `sync-probe`, and `--sync-thread` | `sync-thread-plan.md` |
| `--servers` | `single-server-plan.md` |
| `--sweep` | `reclaim-space-plan.md` |
