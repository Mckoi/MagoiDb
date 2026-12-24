---
paths:
  - "src/partition.rs"
  - "src/partition/**"
  - "src/partition_tests.rs"
  - "src/partition_tests/**"
  - "src/lookup/partitions.rs"
  - "src/wire/partition.rs"
  - "docs/partition-service-plan.md"
  - "docs/single-server-plan.md"
  - "docs/reclaim-space-plan.md"
---

# Partition service (`src/partition.rs`, `docs/partition-service-plan.md`)

The partition service lets several clients change one database. For each database it keeps a log of B-tree roots, and it decides which new roots may be added to that log. It is built on the block services.

These terms are used below:

- A *partition* is one named database. It has a type, a commit log, and *caps*, which are the size limits of its trees' nodes.
- The partition's *members* are the partition servers that hold a copy of its log. One member is the *primary*, and the others are *replicas*.
- An *epoch* is a numbered period in which one server at most is the primary. The lookup service starts each epoch and names its primary.
- The *head* is the last committed entry. The *commit point* is its index, as far as a server knows it.
- The *base* of a commit is the entry its client started from.
- The *proposal* is the tree whose root a commit asks to have added.
- A *no-op entry* repeats the root of the entry before it. A new primary adds one at the start of its epoch.
- The log's *start* is the last entry that has moved out of memory and into the log's old file.
- A *group* is a set of partitions that share block files. A partition's trees use only the blocks of its own group.
- The *line* and the *cut* are in every entry, for the clean-up of old blocks. The line is a block id: a block below it may be deleted once no kept version uses it. The cut is the index of an entry: every version from that entry on is kept.

The file comments and rustdoc describe what each part does. This file keeps the decisions, the rules that several files share, and the traps. `docs/partition-service-plan.md` is the original design, and its Implementation notes say where the code departs from it. `docs/commit-log-plan.md` is the design of the old file and of the primary's memory.

## Decided with the user

- Commits are checked within one partition, never across two.
- Every client that commits to a partition talks to its one primary. The client blocks until its commit is answered.
- The members are fixed when the partition is created, and only a reshape changes them. An entry is committed once a majority of them hold it. The log follows the rules of the Raft protocol, but the lookup service chooses the primary in place of a vote among the members.
- The type's *merge function* runs on every commit, on the primary's worker thread. It accepts, merges or rejects.
- A merge function compares the base, the head and the proposal. It may also read the entries between the base and the head, which was a later exception to this decision. Only the catch-up of `tables` uses it (`docs/schema-change-plan.md`, section 9).
- A base is limited by how long it has been out of date (`max_base_age`), not by how many commits have passed it.

## Committing

### The checks on a commit

`on_commit`, `search_from` and `after_search` in `partition.rs` make these checks, in this order. The numbers in the comments of that code are different ones.

1. The server is not the primary in the commit's epoch: `NotPrimary`. It is, but its no-op entry is not committed yet: `NotReady`.
2. This primary has already rejected the commit for good: the same answer again. It keeps only the last such rejection of each client, and gives it only while nothing later from that client has been answered or queued.
3. The commit is already waiting: no new answer. The answer goes to the latest request when it is ready.
4. The base's root cannot be read from the old file: `Unavailable`.
5. The log is searched from the base to the head for an entry of the same client. An entry with the same `commit_id` means `Committed`. A later commit of the client means `Superseded`. This step is skipped if the base is not an entry of the log.
6. This primary has answered or queued a later commit of the client: `Superseded`.
7. The base is not an entry of the log: `UnknownBase`.
8. The commit's blocks were written for another group: `WrongGroup`.
9. The commit wrote to a block below the line: `Expired`.
10. The base has been out of date for longer than `max_base_age`: `BaseTooOld`.
11. `max_queue` commits are queued already: `Busy`.

A commit that passes them all is queued. The line can move while it waits, so check 9 is made again just before the commit is given to the worker.

### The search for a commit sent again

- **A commit must be sent again on the base it was first sent on.** The search starts from the base, so it can miss the commit's entry if the base has changed. The commit could then be added twice. `PartitionClient` keeps the base in its `PendingCommit` for this reason.
- The primary keeps no table of commit ids. The search is the only way it finds a commit that it added before.
- A primary's searches together read at most `SEARCH_PIECE` entries between two ticks. A search that needs more goes on in `tick`, where the waiting searches share the budget equally. It then runs to the head as it is at that time.
- At most `max_queue` commits wait for their search. Another one whose search would have to wait is answered `Busy`.

### Evaluating and adding

- The primary works on one commit at a time. It does not evaluate the next until the entry before is committed, so the head that a worker is given is always a committed entry.
- An entry that moves the *line* takes its turn between two commits, so no commit is being evaluated when it is added. The primary answers the lookup service's `MoveLine` only when a committed entry holds that line. `.claude/rules/reclaim.md` says how the line is chosen.
- **The line's check compares with the line of the last committed entry, and comes after the search.** The line then never depends on what one primary remembers. A commit that was added before the line moved is still answered `Committed`. A client that is told `Expired` also gets a line at least as high from the next `Head`, so `Tx::adopt` finds an expired upload on the next attempt.
- A merged tree names the oldest block that the worker wrote it to. If that is below the line, the commit is answered `Unavailable` and not `Expired`. The client's own blocks are still safe, and a new merge writes new ones.
- Every entry that a primary adds is made from `Log::next_entry`. This keeps the times from going down, and carries the line and the cut forward.
- `Evaluate` carries the roots between the base and the head, up to `max_between` of them. If there are more, it carries none, and `Proposal::between` is `None`. A commit whose roots cannot be read from the old file is answered `Unavailable`.
- A worker calls `begin_work` with its partition's group before each job, so that a merged tree is written to blocks of that group.
- A worker flushes a merged tree before it answers, so that no entry names a root that cannot be read.
- A worker that has not answered within twice `evaluate_timeout` is replaced, and its commit is answered `Unavailable`.
- A partition whose type is not in the server's `Registry` gets `HeadOnly`, which rejects every commit whose base is not the head. `Registry::new()` is empty. `model::registry()` has the library's types.
- This layer knows no record key and no type but `HeadOnly`. The rules for keys and for merging records belong to the model library (`.claude/rules/model.md`). `docs/append-plan.md`, sections 6 to 8, is the design for merging appends.

### The cut

- The lookup service asks for a cut as it does for a line, and one entry can move both. A cut above the primary's commit point was not worked out from this log, so it is left out.
- `GetEntry` and `GetVersion` answer `Reclaimed` for a version before the cut, with its index and root. A primary knows nothing of snapshots. The client asks the lookup service whether one has that root (`GetSnapshots`), and gives the version if so. It compares the root and not the index, since an entry can repeat the root of the one before it.
- `GetEntries` still gives the entries themselves, because a marker that starts again needs the one at the cut.
- A commit whose base is before the cut is refused as `BaseTooOld`, unless the head has the base's root. This is checked by the index when the commit arrives and again when its turn comes. The age alone would not do, because a new primary counts every base's age from its own start.
- The worker is told of no version before the cut, since their trees may be gone.

### The age of a base

- A base with the same root as the head has no age, even if no-op entries have been added after it.
- The primary keeps about 1,000 commit times, not one for each entry. A base can therefore seem younger than it is by up to a thousandth of `max_base_age`. It never seems older.
- A new primary does not know when earlier entries were committed. It treats them all as committed when it took over.

### What the primary remembers of clients

The primary remembers a client only once it has queued a commit of that client or rejected one for good. It forgets a client that it has not heard from for one to two `max_base_age`s, but never one with a commit waiting.

## The log and its files

The comment at the top of `partition/log.rs` gives the format of both files. `Log::move_out` gives the steps of a move.

### Syncing

- Nothing that depends on the log leaves the server until the sync that covers it has ended. This holds for the `Append`s to replicas too, so no member counts an entry before the primary has it on disk.
- A log marked *failed* stops the server when it next begins or ends a sync, even if nothing is left to sync. Three things mark it: a failed sync of the log's own file, a move that fails after its rename, and a failure to make the name of a new log or a new old file durable.
- Creating a log and moving entries sync their files even when `sync_log` is off.
- `open` syncs the directory before it deletes or renames anything, since a crash may have left a rename that is not durable yet. `docs/directory-sync-plan.md` is the design of these directory syncs.

### Moving entries to the old file

- `tick` moves entries once a log holds `2 * log_tail` of them in memory. The last `log_tail` always stay.
- **Only entries that this server knows to be committed may move**, because an entry in the old file is never replaced. What it knows depends on its role:
  - A primary uses its own commit point alone. That begins at the log's start when it takes over, and may be behind what the server knew as a replica.
  - A replica uses the commit point that the primary's `Append`s carry, but never past the entries it has matched. If it was the primary before, it also keeps the commit point it had then.
  - After a restart, a server knows only the log's start.
- A move that fails before its rename moves nothing, and is tried again after `retry_interval`. Two of these early failures mark the log failed instead: the sync of the log itself, which comes first, and the sync of the directory on the log's first move.

### Reading the log

- `entry`, `root_at`, `epoch_at` and `line_at` read memory only. Use them at the start or after it, but `entry` only after it. The `read_` calls also read the old file, and can fail.
- One damaged entry in the old file does not stop the partition. A read that needs it fails with `Rejected { Io }`, which the client reports as `Unavailable`. A replica that needs it stays behind.
- A replica does not check an entry at or before its start against an `Append`. Such an entry is committed, so the primary has the same one.

### When a server refuses to start

A server refuses to start if a log is damaged, because the member could have voted or acknowledged entries that it would then have forgotten. There are two cases:

- The log's first record is not whole. A log is written under a temporary name and then renamed, so a crash cannot cause this.
- The old file is missing although entries have moved out, holds fewer entries than have moved out, or reaches past the log's last entry.

A damaged record later in the log is not such a case. The log is cut there, since a crash can leave one. Entries in the old file past the start are not one either, if they are within the log. A move that did not finish leaves them, and the next move writes over them.

### Other users of the log's files

The reshape (`engine/reshape.rs`) reads, checks, copies and writes these files in a stopped system. It uses the functions that `partition.rs` re-exports from `log.rs`. A change to the format reaches it too.

## Epochs and choosing a primary

The comment at the top of `lookup/partitions.rs` gives the steps of an epoch and the order in which a primary is chosen.

- **A member votes at most once in an epoch**, so two elections in one epoch cannot both reach a majority. If a member has already voted in the epoch, the lookup service starts a later one. An epoch is therefore never used twice, even if the lookup service's journal has lost its last records.
- A server becomes primary only in an epoch that it promised since it last started. A late `Appoint` therefore cannot make it primary again after a restart.
- An entry of an earlier epoch is committed only when an entry of the current epoch after it is. This is why a new primary adds a no-op entry, and answers `NotReady` until that is committed.
- A primary steps down when it learns of a later epoch. It answers its waiting commits `NotPrimary`.
- A new partition goes to the group with the fewest partitions, and keeps that group for good.
- The lookup service keeps partition servers apart from block servers.
- Only the reshape writes the journal record `PartitionMembers`.

## The client

`PartitionClient` is in `partition/client.rs`.

- A caller with a block client of its own passes `PartitionInfo::group` to `begin_work` before it writes, and passes the block client's `written()` to `commit`.
- `resume` sends a commit again with the same `commit_id`, and follows it to a new primary. `commit` itself runs through `resume`.
- **Only an answer from the primary asked now counts.** A late rejection from an earlier primary can be about a commit that the new primary has added.
- A commit is sent again on silence, `Busy`, `Unavailable` and `NotReady`. After `commit_timeout` it returns `InDoubt`.
- The client starts from where it last found the primary. It asks the lookup service again on `NotPrimary`. For a commit, it also asks again after one silent `request_timeout`. It allows two if it located the primary, or had an answer from it, during the same call.
- While a partition has no primary, the client pauses for 10 ms at first and up to half the `request_timeout`. `docs/single-server-plan.md`, section 7.1, gives the reasons.

## Where things are

- `partition.rs`: `PartitionServer`, its settings, the checks on a commit, the queue, the worker's jobs, and when entries move.
- `partition/replicate.rs`: the primary's state in memory, `Append` on both sides, promising, taking over, and the commit point. `search` and `roots_between` are here too.
- `partition/log.rs`: a member's log and its two files.
- `partition/worker.rs`: the worker's loop. `WorkerHost` and `LocalHost` are in `host.rs`.
- `partition/merge.rs`: `MergeFunction`, `Proposal`, `Decision`, `HeadOnly` and `Registry`.
- `partition/client.rs`: `PartitionClient`.
- `lookup/partitions.rs`: the lookup service's part, which is the table of partitions and their epochs.
- `wire/partition.rs`: the values that the messages carry. The messages are in `wire/message.rs`.

## Tests

The comment at the top of each test file says what it covers. The tests that span services are in `partition_tests/`.

- `by_hand.rs` is the place for a test of replication or failover that depends on which message arrives. The test itself delivers or loses each message, and the harness plays the workers.
- The other files run on a `SimCluster`, except `local.rs`, which runs on real threads, and `measure.rs`. `measure.rs` holds an ignored test that measures what a log costs.
- `model.rs` is the model test with faults. `run_model` runs it with several servers, and with one of each. Its waits fail the test after `PATIENCE` of simulated time.
- Some limits are smaller in tests, so that ordinary tests cross them. `log_tail` is 4 in `sim_partition_config`, and `SEARCH_PIECE` is 16.
- A test that commits to a `named` partition without its handle writes the model's own records with `named::write_metadata`. These are the write set, which lists the changed records, and the stamp, which is the index of the base.
- Cases of the record-level merge belong in `model/tests/records.rs`, not here.
