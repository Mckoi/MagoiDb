---
paths:
  - "src/wire.rs"
  - "src/wire/**"
  - "src/transport.rs"
  - "src/transport/**"
  - "src/service.rs"
  - "src/service/**"
  - "src/host.rs"
  - "src/block_server.rs"
  - "src/block_server/**"
  - "src/lookup.rs"
  - "src/lookup/**"
  - "src/block_store/cluster.rs"
  - "src/block_store/cluster/**"
  - "src/test_support.rs"
  - "src/cluster_tests.rs"
  - "src/cluster_tests/**"
  - "docs/block-services-plan.md"
  - "docs/service-throughput-plan.md"
  - "docs/load-findings-plan.md"
  - "docs/sync-thread-plan.md"
  - "docs/model-test-hang-plan.md"
  - "docs/single-server-plan.md"
  - "docs/directory-sync-plan.md"
---

# Block services (`src/block_server.rs`, `src/lookup.rs`, `docs/block-services-plan.md`)

The block services store the database's data on several servers. Block servers hold the data in files, and the lookup service knows which server holds what. `ClusterBlockStore` is the client, and is a backend of the `BlockStore` trait. The services run as threads of one process and talk only by messages.

The file comments and rustdoc describe what each part does, with the file formats and the steps of each protocol. This file keeps the decisions, the rules that several files share, and the traps.

## Terms

- A *block* here is a file of about 32 MiB on a block server. In the rest of the database, a block is what one `BlockKey` names. Here that is called an *allocation*, and it lies inside a block.
- An allocation's id holds its block's id, the id of the client that wrote it, and a sequence number. The client chooses it. The `BlockKey` is this id.
- A block's *set* is the servers that hold it.
- A block is *open* while it takes allocations. It is then *sealed*: rewritten into a final, read-only file. In between it is *frozen*, which means that it takes no more allocations. A *seal* is this whole change.
- A block's *holders* are the servers known to have its sealed file.
- An open block is *incomplete* on a server if the server may have lost allocations that it acknowledged.
- A *group* is a set of partitions that share block files.
- The lookup service keeps a small *pool* of open blocks for each group, and hands them out to clients in turn.
- A sealed file is copied in *pieces*. Its *metadata* is what a server needs to find an allocation in it: the header, the chunk table and the footer.
- A block server's *disk worker* is a thread that builds, checks and scrubs sealed files. Its *read workers* are threads that read them. The *scrub* reads each sealed file whole once after startup, to find damage.
- The *runner* is the loop that gives a service its messages. It takes the messages that are waiting as one *batch*.
- A group's *line* is a block id. The clean-up of old blocks looks only at blocks below it.
- A system has a *whole shape* if every server of a kind holds everything of that kind. The *single shape* has one server of each kind.

## Where the design is

These plans are built, with two exceptions. Compression, step 8 of the first plan, was skipped, so sealed files use the codec `none`. The block cache of the second plan was left out. Each plan's Implementation notes say where the code departs from it.

| Part | Plan in `docs/` |
| --- | --- |
| The services, ids, sealing, repair | `block-services-plan.md` |
| Batched syncs, the disk worker, read workers, windows of writes, the load tool | `service-throughput-plan.md` |
| Choosing the builder, checking only metadata at startup, the scrub | `load-findings-plan.md` |
| Syncs in two parts, and the sync thread | `sync-thread-plan.md` |
| The names of files after a power loss | `directory-sync-plan.md` |
| The single shape, `write_linked`, the reshape | `single-server-plan.md` |
| Stalls in the simulator | `model-test-hang-plan.md` |
| Groups, the line, and the clean-up of old blocks | `reclaim-space-plan.md`, section 5 for groups |

## Decided with the user

- A write counts only when every server in the block's set has acknowledged it. In a whole shape every block is on every block server, so losing one server stops all writes until it is back (`docs/operators/operations.md`).
- A failed write does not seal its block. The client only moves to another block.
- A seal keeps the union of what the servers hold, not the intersection.
- The lookup service coordinates every seal. One server builds the sealed file, and the others copy it.
- Appends are synced together, once for each batch. A flag write and a new file are synced at once, in the handler that makes them.
- A failed sync stops the service.
- A block server has one disk worker, which does one job at a time.
- Read workers read the sealed blocks, and answer clients themselves. Clients' reads go ahead of the pieces that other servers copy.

## Groups

Each partition and each block belongs to one group for good. To find which of a group's blocks are in use, only that group's own partitions need to be read. Groups are numbered from 1. Group 0, `NO_GROUP`, is for blocks written for no partition. Those are never cleaned up, and no commit may use them.

**Data must never be written into another group's block, because it would be deleted while in use.** Three checks prevent it:

- The client is told the group at the start of each piece of work (`begin_work`), and keeps a separate open block for each group.
- A block server refuses a `NewBlock` or a `WriteTo` that names another group than the block's (`RejectReason::WrongGroup`).
- A primary refuses a commit whose blocks were written for another group (`CommitRejection::WrongGroup`).

## Rules for every service

- **A service never blocks and never reads a clock.** It is given the time. Work that takes several messages is kept as state, and `tick` notices timeouts. The simulator can then run the same code.
- Work that waits goes to a worker thread that the service starts through a `WorkerHost`. The host's calls do not wait either. A network needs one `LocalHost`, cloned, because its clones share the counter of worker addresses.
- Every message crosses as bytes, even within one process.
- `LocalNetwork` reads the computer's clock once, when it is made, and then measures the time that has passed. The time never goes back while a system runs. After a restart it may be behind the last run's, so nothing that must never go back may rest on the clock alone.
- A stopped thread's endpoints act closed, and in the simulator no time passes for it. So every loop that waits for time to pass must also end on a closed endpoint.

### Held and immediate messages

- **A message that depends on data leaves only after the sync that covers the data.** Such a message is *held*, and `Outbox::reply` and `send` make one. This is called the hold rule.
- An *immediate* message leaves at once. `reply_now` is only for a read of data that is already durable. `send_now` is only for a step of such a read, such as a job for a read worker.
- A sync covers what was appended before it began, and nothing later. A message produced while a sync is in flight therefore waits for the next one, if something was appended meanwhile. `HeldQueue` in `service/sync.rs` keeps this rule for the runner and the simulator alike.
- A failed sync drops every held message, even one that was produced after the sync began.

### Overriding the sync

- A sync has two parts, `begin_sync` and `end_sync`, with a job of `fsync` calls between them. The block server, the lookup service and the partition server override both, and `unsynced`. Their `sync` must then be `service::sync_inline(self)`.
- A service that overrides only `sync` is synced whole in `begin_sync`. If its `sync` called `sync_inline`, it would call itself without end.
- The job can run on a thread of its own (`RunSettings::sync_thread`). This is off by default. Reads beside writers were four to five times as fast with it, but the writes were slower than the plan allowed.

### Files and their names

- Each append-only file has a `FileSync`: the open block, the lookup service's journal and the partition's log. It is the only place where a file's synced length moves.
- **A file whose sync failed once is never trusted again.** A later `fsync` can succeed although the data was lost.
- Each append-only file is synced when it is opened. It may read well and still end in data from before a crash that was never synced.
- The synced length is tracked even with syncing off, so that the tests exercise the hold rule.
- **A power loss can undo a new or renamed file's name until its directory is synced.** Before you rely on a name, by deleting another copy or by answering, call `names::sync_dir`. Call it with syncing off too, because the tests keep a record of names.
- Make a name that something relies on with `names::rename`, or note it with `names::created`. Use `std::fs` for names that nothing relies on: temporary files, `.corrupt` files and the file `existing_below`.
- A directory whose sync failed is not synced again, and the service stops.

## The block server

- A block server syncs its directory after it makes a block's file, and after it renames a sealed file into place. Only then does it answer or delete the open file. It also syncs the directory as it opens, before its first deletion.
- If the directory's sync fails, the server answers nothing and deletes nothing. After any failed sync in a handler, the server stops at its next sync.
- A read of an open block is answered at once if the data is synced. If not, the answer waits for the sync, so that nobody reads data that a crash could still take back.
- The disk worker writes only temporary files, named by job, and never renames. The server does that, because a worker that it has replaced may still be running.
- The server renames, replaces and deletes sealed files without waiting for the reads under way. This is safe because an allocation's bytes never change, and a chunk travels with its checksum. A piece is sent only if the server still holds the version that was asked for.
- If a client's read fails and its block has not changed, the server gives no answer. The client then asks another server.
- At startup only the metadata of a sealed file is checked. Damage in the rest is found by the scrub or by a read. The file is then renamed `.corrupt`, and the server registers again, so that the lookup service has its copy repaired.
- Two kinds of open file do not know their group: one that a freeze created, and one that was torn while it was created. They hold `UNKNOWN_GROUP`.
- `block_server::files` reads and writes a stopped server's directory, for the reshape.

## The lookup service

- The seal of a block starts when the block is full, when it has been open for `max_open_age`, or when a server of its set is lost.
- A pool block is journaled before any client writes to it. It may therefore have no file on any server.
- The seal's freeze, decision and build are kept in memory alone. After a restart, a block that was being sealed starts again from the freeze.
- `Freeze`, `Fetch`, `Rewrite` and `Drop` carry an increasing stamp as their request id. A server ignores one that is older than the last it acted on for the block. The lookup service ignores a reply to a request stamped before the server last registered.
- The builder is the server that holds the most ids, unless it has failed to build this block before. Ties go to the server with the fewest builds under way, and then by turns that depend on the block's id.
- If every holder of a sealed block is lost before the file was copied, the block is sealed again. That second seal decides only from a list that its server reports complete, because an incomplete list could lose acknowledged data.
- **In the single shape, damage to the only sealed copy is final.** The server's list is then incomplete, so the block stays `Sealing` and its reads fail. A test keeps this behaviour in place.
- Nothing but tests and tools sends `RequestSeal`.
- Only a reshape writes the records `BlockServers` and `PartitionMembers`.
- To read a stopped system, use `LookupService::read_only` or `read_journal`. They neither cut nor sync the journal.
- `lookup/line.rs` starts the seal of blocks that have been open too long, and picks each group's line. `.claude/rules/reclaim.md` describes that, and `.claude/rules/partition.md` the partitions.
- `lookup/retention.rs` keeps how long each partition holds its old versions. The journal has it from the partition's creation on, so the config of a later start changes nothing. The journal also has each partition's cut and the list of its snapshots (`Record::CutMoved`), and no other place has that list. The cut is journaled before it is sent to the primary, so it is sent again after a restart.

## Giving space back

The sweeper asks the lookup service to *rewrite* a sealed block: to replace its file with one that holds only the allocations still used. If none are, the block is *freed*, which deletes it. `lookup/rewrite.rs` decides and coordinates, and `block_server/rewrite.rs` does the work. The comments at the top of both give the steps.

- **A block is touched only if it is sealed, of a group, below the group's line, and every partition of the group has that line in a committed entry.** The lookup service checks this itself, whatever the sweeper has found.
- **A block may change its version now.** The journal's last `Sealed` record names it. A server away during a rewrite comes back with an older file, and copies the new one.
- The new file is in place on one server before the journal names it. So a server can hold a newer file than the journal says. Registration then corrects the record, and the server copies the journal's version. In the single shape there is nothing to copy, and the block is sealed again from the file there is.
- **A rewrite starts only while every server of the set is alive and holds the file.** Until the others have copied the new file, their old ones are what the block is restored from if the new one is lost.
- **Never take just any sealed file as the block's version.** A first seal may have been decided from incomplete lists, and a file from an attempt that was given up can then lack acknowledged data. An answer to a rewrite counts only from a server that was on record as a holder of the version it was asked about.
- **A deletion is journaled before any server hears of it.** `Drop` goes to a server until it answers `Dropped`, which it does only once its files are gone. A server that registers with a freed block is told again.
- An id below the next new one that has no block in the journal was freed. An id the journal never gave out is never dropped, because the journal may be the one at fault.
- Requests are kept in memory alone. After a restart the sweeper has to send its request again.

## The client

- `write_many` and `write_linked` send *windows* of up to `max_in_flight` bytes. A whole window goes at once, so a B-tree's flush can wait for a single sync. After a failure, no later window is sent.
- An allocation that some server did not store is written again in another block, under a new id. The copies left behind are never read.
- **`write_linked` sends an allocation together with the ones it links to, before it knows that they are stored.** If one of those then has to move to another block, its id changes. Every allocation that links to it is written again with the new id (`ClientStats::relinked`).
- An allocation's write fails after `max_attempts` blocks have not stored it. Two kinds of block do not count, because they say nothing against the servers:
  - One that stored some of the window's allocations and then took no more. The window simply runs on into the next block.
  - One that its servers say is full or closed, since other clients filled it first. This holds only until the window has taken `max_attempts` request timeouts, so that a write still ends.
- A shortage of live servers (`NoServers`) is waited out for up to `max_attempts` request timeouts.
- `written()` gives the group and the oldest block that stored something since `begin_work`. A commit sends both to the primary, which refuses it if the oldest block is below the group's line. `take_over` adds the blocks of an upload that a transaction adopts.
- `free` always fails. Only the sweeper gives space back, and it asks the lookup service.
- A read can reach a server between its rename of a new sealed file and the read worker's look at it. The chunk is then not where the worker was told, and fails its checksum. The client asks the next server, and goes round the set twice.

## Tests

Each test file's first comment says what it covers. Choose where a new test goes by what it needs:

- One service, with its handlers called by hand: `block_server/tests/` or `lookup/tests/`. Open the block server with `open_inline`, which does each job of a worker at once.
- Several services, with full control of which message arrives when: `cluster_tests/by_hand.rs`.
- A cluster on a simulated network: the rest of `cluster_tests/`, and `block_store/cluster/tests/` for the client. `SimCluster` in `test_support.rs` builds one.
- Real threads: `threads.rs` in the client's tests.

The B-tree's model test also runs on a cluster (`model_on_a_cluster` in `btree/tests/model.rs`).

`test_support.rs` also has the setup that the tests of the layers above share, such as `client_cluster` and `setup_tables`.

### The simulator

`transport/sim.rs` is a network on which a seed decides everything: delays, lost and repeated frames, and crashes. Its first comment describes it.

- A run must depend on its seed alone. Two baseline tests compare a run with a recorded one, frame for frame. A new feature of the simulator must draw nothing from the seed while it is off.
- It can host real threads, of which one runs at a time. Passing the turn costs about 65 µs of real time, so tests with many reads through workers are slow. The baseline of the cluster and most B-tree model runs use `read_workers: 0`.
- A sync takes no simulated time by default. Set `SimConfig::min_sync` and `max_sync` to test what happens while one is in flight. The model tests in `cluster_tests/model.rs` do so on their odd seeds.
- A power loss cuts each file at some point between its synced length and its end, and undoes names that are not durable. Deletions stay done, which is the worst order that POSIX allows.
- `crash_on` plans a crash for a step that leaves a file unsynced. `crash_on_step` also takes a step that does not, such as a freeze.
- A test whose thread never waits again fails after a minute with a report, and does not hang.
- `sim::START` is a real date, 1 January 2026, because the entries of a partition's log hold the time.

### Checking that the tests catch a broken rule

Each of these environment variables breaks one rule, and the tests should then fail:

| Variable | What it breaks |
| --- | --- |
| `DB_BREAK_HOLD_RULE` | Held messages leave before any sync. |
| `DB_BREAK_SYNC_COVER` | A message made during a sync leaves with that sync, which does not cover its append. |
| `DB_SKIP_SYNC_AT_OPEN` | An append-only file is not synced when it is opened. |
| `DB_SKIP_DIR_SYNC` | `sync_dir` does nothing. |
| `DB_BREAK_APPEND_HEAD_CHECK` | The merge of an append does not check that the head kept the record's first bytes (`model/merge.rs`). |

### Limits and settings

- The test configs use tiny blocks, windows and pieces, so that every path that needs several frames runs. Some piece sizes are constants with `cfg!(test)`.
- The model tests crash one step in `CRASH_ONE_IN`. Their runs in the single shape crash more often, because there are fewer services to crash. That rate is `CRASH_ONE_IN_SINGLE` for the block services and `SINGLE_CRASH_ONE_IN` for the partitions.
- `single_lookup_config` puts the heartbeat timeout out of reach, as the single preset does. A server is then never taken as lost.
- In the single shape, a model test asks a read again on `Unavailable`, because a read asks each server of a set only twice.
- Both model tests give up some of the written keys and have blocks rewritten and freed meanwhile. `wait_until_sealed` waits until every server has the version on record, since a server may hold an older one for a while.
- `failing_syncs` makes the sync of a chosen file or directory fail.

## Where things are

- `wire.rs` and `wire/`: the messages and their encoding. `message.rs` has every message, `runs.rs` lists of ids, `chunk.rs` the chunks of a sealed file, and `disk.rs` what the workers are sent. `partition.rs` belongs to `.claude/rules/partition.md`, and `sweep.rs` to `.claude/rules/reclaim.md`.
- `transport.rs`, `transport/local.rs`, `transport/sim.rs`: the networks, of threads and of the tests.
- `service.rs`: the `Service` trait and the runner. `service/sync.rs`: syncs and held messages. `service/names.rs`: the names of files. `service/stats.rs`: the counters that the load tool reads.
- `host.rs`: starting worker threads.
- `block_server.rs`: the messages and the reads of open blocks. In `block_server/`: `open.rs` and `sealed.rs` are the two kinds of file. `seal.rs` freezes, builds and copies. `jobs.rs` and `disk.rs` are the two sides of the disk worker. `reads.rs` has the read workers, `scrub.rs` the scrub, and `rewrite.rs` replaces sealed files with smaller ones.
- `lookup.rs`: ids, placement and registration. In `lookup/`: `journal.rs`, `seal.rs` for sealing and repair, `rewrite.rs` for giving space back, `line.rs`, and `partitions.rs`.
- `block_store/cluster.rs`: the client.
