# Shortening the commit log: implementation plan

Every commit adds an entry to its partition's commit log, and every member keeps the whole log in
memory for ever. This plan keeps only the recent entries in memory. The older ones move to a second
file and are read from it when someone asks.

```text
             today                          with this plan
             -----                          --------------
<id>.log     every entry                    the last 8,192 to 16,384 entries
<id>.old     -                              every entry before them
memory       every entry, and three         what <id>.log holds, and two small tables
             tables that grow with them
start        reads the whole log            reads <id>.log
```

**Status:** written on 5 December 2026 against `7bd0a98`, and **built the same day, its four steps**
([Implementation notes](#implementation-notes)). You confirmed all nine [assumptions](#assumptions) as written
the same day, so none is open. Most of the design was built in a scratch copy and measured first (section 12).
What it leaves (section 11) is entered in `docs/remaining_work.md`, section 5.

In short:

1. **Memory stops growing.** After 10 million commits a primary holds 1.1 MB for its log, where it
   holds 1,630 MB today.
2. **Starting and taking over stop slowing down**: 7 ms and under 1 ms, where they take 0.9 s and 1.4 s.
3. **No version is lost.** `view_at` opens any version, as today.
4. **The files on disk still grow**, by 45 bytes a commit. That is 0.3% of what a small commit writes:
   the rest is blocks, which nothing frees yet. Cutting the files is left to reclaiming space
   (assumption 1).

Seven things are easy to miss:

- **The entries are not the largest part.** They take 64 bytes each in memory, not 41 as our notes say.
  With its tables, a primary takes 120 to 490 bytes a commit.
- **Only the primary knows which entries are committed**, and an entry that is not can still be replaced.
  A replica has to be told before it moves any out (section 4). Our tests do not catch this rule being
  broken, so it gets a test of its own.
- **A commit sent again must be found however old it is.** Answering `BaseTooOld` for one that was added
  would be wrong. Finding it rests on the client sending it again on its first base, as ours does (section 5).
- **A changed bit near the start of the log** made the member start with no entries, in 76 of 110 tries, and
  the next move would then have emptied `<id>.old`. So the first record holds what that needs (section 2).
- **A rename can be undone by a power loss on Linux** unless the directory is synced. Entries acknowledged
  since would go with it (section 3).
- **A sync can be in flight on the log while it is replaced** (section 3).
- **A damaged byte in the log drops every entry after it**, at the next start, with no error. One changed bit
  half way through 1,000 entries left 499. With one copy those commits are lost. This plan limits it to the
  recent entries.

## 1. What it costs today

On the development PC, in a release build, one member. "A client" is one client id.

| Commits | File | Start | Memory, a replica | Memory, the primary |
| --- | --- | --- | --- | --- |
| 1 million, 1,000 a client | 50 MB | 86 ms | 67 MB | 120 MB |
| 1 million, 1 a client | 50 MB | 84 ms | 67 MB | 491 MB |
| 10 million, 1,000 a client | 500 MB | 874 ms | 1,074 MB | 1,630 MB |

Starting the last one takes 1,574 MB for a moment, since the file is read whole. At 100 commits a second,
a day is 8.6 million commits.

## 2. The two files

**`<id>.log`** keeps its form, but its first record changes once entries have moved out. It holds `Meta`, the
promise, the vote and `Start(index, epoch, root)`: the last entry that moved out, which stands for that entry
wherever the next one is checked against it. A damaged first record stops the server from starting, as today,
so damage there can no longer make the log look new. The log's length and its last epoch count the entries
that moved out, so choosing a primary does not change.

**`<id>.old`** holds entries 1 to `Start`, 45 bytes each: the entry as today, and its checksum. Entry `n` is
at `(n - 1) * 45`, so reading one is one read and nothing has to be indexed. It is only added to.

At the start, two things stop the server, as a damaged log does today:

- `<id>.old` holds fewer entries than `Start` says, or is missing.
- `<id>.old` reaches past the log's last entry. The log has then lost committed entries.

Entries past `Start` and within the log are left from a move that did not finish. The next move writes over
them.

## 3. Moving entries out

`tick` does it, once the log holds `2 * log_tail` entries. `log_tail` is new in `PartitionServerConfig`,
8,192 by default. Committed entries move, and the last `log_tail` stay.

1. Sync the log, so that `<id>.old` never holds an entry the log could still lose. Add the entries to
   `<id>.old` and sync it. When this creates `<id>.old`, sync the directory too.
2. Write a new log as `<id>.tmp` (its first record, then the entries that stay) and sync it.
3. Rename it over `<id>.log`, and on Linux sync the directory.
4. Drop the moved entries from memory.

| Stopped | At the next start |
| --- | --- |
| During 1, or before 2 | The old log is whole. `<id>.old` holds some entries past its `Start`. |
| During 2, or before 3 | The same, and `<id>.tmp` is deleted, as today when there is a log beside it. |
| After 3 | The new log is whole. |

- **These syncs are made in `tick`**, as file creation is synced in its handler today. They take 9 ms on the
  laptop server, once in 8,192 commits.
- **They are made with `sync_log` off too**, as creating a log is.
- **A sync in flight** on the old file ends without touching the new one, since the two have different
  `sync_id`s. The new file is synced and holds everything the old one did.
- **A failure before the rename** changes nothing, and it is tried again after `retry_interval`. One after it
  marks the log failed, so the next sync stops the server.
- `<id>.old` has a `FileSync`, so that the simulator's power losses reach it.

## 4. Replicas learn what is committed

`Append` gains `commit`: entries up to there are committed. A replica notes the lower of that and the last
entry it was sent, in memory. After a restart it knows `Start` alone, until the next `Append`.

- **Only committed entries move out**, so no entry in `<id>.old` is ever replaced. A request to replace one is
  refused.
- **A replica does not check an entry at or before `Start`** against an `Append`. It is committed, so the
  primary has the same one.

## 5. What a primary keeps in memory

| Today | With this plan |
| --- | --- |
| `committed_ids`: every commit id | Gone. The log is searched. |
| `answers`, `queued`: one for every client there has been | One table, for clients heard from in the last one to two hours (`max_base_age`) |
| `changes`: when each entry was committed | At most about 1,000 times, each for a thousandth of `max_base_age` |

**Finding a commit sent again.** Its entry comes after its base, and the request names the base. So the primary
searches from the base to the head for an entry of that client with that number or a later one.

- The same number: `Committed`, as today.
- A later one: the commit was never added, since a client's numbers only rise along the log. `Superseded`, as today.
- Neither: the checks go on as today.

**This rests on a commit being sent again on the base it was first sent on.** `PartitionClient` does so, since
`PendingCommit` keeps the base. Then a later commit of the same client always comes after it. In the prototype, sent
by hand on a later base, a commit already added was answered `Superseded`, and an earlier one was added after a
later one. Had the client been forgotten, the first would have been added twice (assumption 8).

A base is nearly always recent, so this reads a few entries in memory. A transaction left open for a million
commits costs 8 ms, read from `<id>.old`. A longer search goes on in `tick`, a million entries at a time, and the
commit counts as waiting meanwhile. A base that is not in the log is not searched for: nothing can have been
added on it.

**Clients forgotten.** The table holds each client's latest number and its last rejection. Forgetting one means a
copy of a rejected commit that arrives over an hour late is looked at again. The guide already says a rejected
commit must not be resumed.

**The age of a base** can come out up to 3.5 seconds too young, for an hour's `max_base_age`. A base with the head's
root has no age.

**Taking over** reads the entries in memory, not the log from entry 1. Older bases count as out of date from then,
as today.

## 6. Who reads old entries

| Reader | What it reads |
| --- | --- |
| `view_at` (`GetEntry`) | One entry: 4 µs |
| A commit on an old base | That entry, then the search of section 5 |
| A replica far behind | `append_batch` entries at a time |
| An `Evaluate` whose base is old | Up to `max_between` roots, as one read |

These reads, and the search of section 5, run on the partition server's own thread, as its log writes do
(assumption 9). Read from the disk and not the page cache, each is a seek.

**An entry that cannot be read** costs that version alone. `view_at` gives `Unavailable`, and a commit that needs
it is answered `Unavailable`, which the client sends again. A replica that needs it stays behind until another
member is primary.

## 7. Reshapes and backups

- **A reshape** copies both files, and checks every old entry in the copy. It streams them, where today it reads
  every log into memory. A member whose old entries are damaged counts as one with no log.
- **A plain copy** of a stopped system needs nothing new: the files are in the same directory.

## 8. Tests

**Every simulated cluster uses a `log_tail` of 4**, so that its tests cross moves all the time. In the prototype
the model test with faults made 120. A test that needs the log unsynced at a step it chooses sets `log_tail` high,
since a move syncs the log. At a `log_tail` of 1 one did not lose power: the move had synced the entry it needed
unsynced. New tests:

- **Uncommitted entries stay.** A primary gathers more entries than its log keeps over five epochs, none of them
  sent, and then another primary's log replaces them. Written, and run on the prototype.
- **A move stopped at each step**, with `<id>.old` cut at any byte; a short `<id>.old`, a missing one and one
  past the log; a damaged entry in it.
- **Each bit of the first record changed**: the server refuses to start. Run on the prototype: all 83.
- **A sync in flight** across a move, on the sync thread; a power loss of every member just after one.
- **A commit sent again** with its entry in `<id>.old`, after a change of primary too; a search of several pieces,
  with the commit sent again during it. Two of today's tests send one by hand on a later base
  (`a_new_primary_supersedes_a_commit_below_the_clients_latest_in_the_log` among them): their bases change.
- **A replica** that was down while the entries it needs moved out.
- **A client forgotten**: its last commit is still found, and an earlier one still `Superseded`.
- **Reshapes** of logs whose members moved different numbers of entries.

Two tests change, since they read a log's entries by position and write an `Append` by hand:
`sources_stopped_at_awkward_points` and `partition_fields_are_checked_on_decode`.

**Deliberate breaks**, each seen to fail a named test: entries moved that are not known to be committed; the old
entries not synced before the rename; `Start`'s epoch left out of the check of the next entry; the search stopping
at the entries in memory; the search ending at the head as it was when it began; a client's later number not
superseding; the last expired time dropped from `changes`; `Start` as a record of its own after the first; the log
not synced before a move; `<id>.old` past the log taken.

## 9. Build order

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check` and a report. No
step makes a commit.

1. **The two files** (sections 2, 3, 6 and 7): the log, its reads and the reshape. Only the tests move entries.
2. **The primary's memory** (section 5).
3. **The commit point, and moving entries in `tick`** (sections 3 and 4), with `log_tail`. `PartitionServerConfig`
   is public, so `server/` is built too.
4. **Measured on the laptop server, documentation and tidy-up.** The load tool's `commits`, before and after, and
   the table of section 1 again.
   *Gate, yours, only if it fails:* commits a second at most 2% lower.

The work is mostly in `src/partition/log.rs`, `src/partition/replicate.rs` and `src/partition.rs`. The prototype
came to about 260 lines more.

## 10. Documentation

- `docs/operations.md`: `<id>.old` among the files, and the reshape's new refusal.
- `.claude/rules/partition.md`, `.claude/rules/magoi.md` (the reshape), `AGENTS.md` and `docs/remaining_work.md`.
- `docs/client/transactions.md`: how long a rejection is remembered. Nothing else a client sees changes.

## 11. Later

Entered in `docs/remaining_work.md` once this is built:

- **Cutting `<id>.old`**, once reclaiming space says which versions are kept. A replica behind the cut then starts
  from an entry's index, epoch and root, which is what `Start` holds.
- **A damaged old entry fetched from another member.**
- **A damaged entry in `<id>.log` told from a torn end**, so that the good entries after it are not dropped.

## 12. What I checked

**Built in a scratch copy**, since deleted: sections 2 to 5, but for the search in pieces, the directory's sync, a
file that cannot be read (it panicked), `FileSync` on `<id>.old`, and a reshape that streams. The first record
was fixed after a review found the damage of section 2; the runs below are from before, but for the last three.

- **The library's tests**, with a `log_tail` of 4: 1,578 passed, 9 were ignored, and the two of section 8 failed.
- **The break that moves uncommitted entries** passed every test in `partition_tests`, and fails the new one.
- **After the fix**: every test of `partition` and of the reshape, with the same two failing; the 83 bits; and a
  commit sent again on its first base, `Committed` or `Superseded` as it should be, after 40 commits of another
  client and a change of primary.
- **The same costs as section 1**, after 10 million commits: the log 0.4 MB, the old entries 450 MB, a start 7 ms,
  and 1.1 MB held by the primary. One commit a client, a million of them: 4.2 MB.

**Timed on their own**, on 20 million entries of 45 bytes, in the page cache:

| | Development PC | Laptop server |
| --- | --- | --- |
| One entry read | 2 µs | 4 µs |
| A search of 1 million entries | 6 ms | 8 ms |
| A search of 20 million | 119 ms | 109 ms |
| A move of 8,192 entries, syncs and all (median, slowest of 200) | 2 ms, 4 ms | 9 ms, 11 ms |

**What a commit writes**: 13,930 bytes for one record of 100 bytes among 20,000, in the single shape, 50 of them the
log's (3,000 commits).

**Not checked:** the rate of commits; a search that reads from the disk and not the cache; the parts the prototype
left out; a rename over an open file on a Windows drive that is not NTFS.

## Assumptions

**Confirmed by you as written**, 5 December 2026, each with its other choice.

1. **The files are not cut**, so every version stays readable. *Other choice:* a setting for how many versions are
   kept, older ones `NotFound`. It would save 0.3% of the disk, since the blocks stay.
2. **`<id>.old` is one file.** *Other choice:* a file for each million entries, which a later cut could delete whole
   and a backup tool would copy once.
3. **8,192 entries stay in memory**, and up to 16,384: about 1 MB for each busy partition. *Other choice:* fewer,
   where a server holds thousands of partitions.
4. **A client is forgotten after one to two hours**, with its last rejection. *Other choice:* kept for ever, as
   today, at some 200 to 400 bytes a client.
5. **A long search goes on in `tick`**, a million entries at a time. *Other choice:* all at once, which is less code.
   But a transaction left open over 100 million commits could stop its server for seconds.
6. **A replica is told what is committed.** *Other choice:* `Append` stays as it is and `<id>.old` can be cut back,
   which means undoing a move part way through a change of primary.
7. **A reshape refuses a partition unless a majority of its members have sound old entries**, as it refuses a
   block it cannot copy. *Other choice:* copied as they are, and reported.
8. **A commit is sent again on the base it was first sent on**, as `PartitionClient` does. *Other choice:* the
   search from entry 1 whatever the base, with no rule for the client to keep. That is the whole old file for
   every commit not found in memory, and 8 ms a million entries.
9. **Old entries are read on the partition server's thread.** *Other choice:* a read worker, as block servers
   have, so that a read from the disk keeps no other partition waiting.

## Implementation notes

Built on 5 December 2026, all four steps, the tests of section 8 among them. The whole `cargo test`
passed after step 1, the partition tests after step 2, and the whole `cargo test` (the library's 1,593
tests, the doc tests and the `sql` shell's), clippy and `cargo fmt --check` after step 3, closed with
step 2, and again at the end; so did `server/`'s build, clippy, fmt and tests. The partition and reshape
tests also pass on the laptop server, the only place the directory's sync compiles, with no warning.
One test failed once in four whole runs, `magoi::tests::shapes::a_restart_after_a_stop_part_way_through_a_seal`,
on real threads with the default `log_tail`, and passed alone three times straight after: entered in
`docs/remaining_work.md`, section 4. No step made a commit.

### Steps

1. **The two files** (`src/partition/log.rs`, `src/magoi/reshape.rs`). `Log` holds a `Start` and the
   entries after it, and the old file open to read. The first record of a log that has moved
   entries is `Moved`: the meta, the promise, the vote and the start, in one record. `read_entries`,
   `read_entry`, `read_root` and `read_epoch` read moved entries; `move_out` is section 3's four
   steps, `move_until` stops it after one for the tests. Every reader of the log in
   `partition.rs` and `replicate.rs` reads through them: a `GetEntry`, a commit's base, an
   `Evaluate`'s roots between, an `Append` to a replica behind. The reshape copies and checks the
   old entries, a piece of 65,536 at a time. Only the tests moved entries.
2. **The primary's memory** (`replicate.rs`, `partition.rs`): no `committed_ids`; `clients` in place
   of `answers` and `queued`; `Changes` in place of the list of every change; the search, inline up
   to `SEARCH_PIECE` and the rest in `tick`. Two tests changed (below).
3. **The commit point and moves** (`wire/message.rs`, `partition.rs`, `replicate.rs`): `Append`'s
   `commit`, `Partition::committed`, `move_entries` in `tick`, `PartitionServerConfig::log_tail`
   (`LOG_TAIL`, 8,192), and `sim_partition_config`'s `log_tail` of 4. `server/` built and tested.
4. **Measured on the laptop server, documentation** (below).

### Where the code departs from the plan

- **The order of the checks.** Section 5 puts the search where today's "already committed" check
  is, second. It comes fourth here, after the client's last rejection and the commits waiting, so
  that a commit being searched for counts as waiting, and a rejection answered again costs no
  search. Each of the two can only match a commit not in the log, so no answer changes.
- **A client's last rejection is answered again only while it is the client's latest seq**, as
  today's table did by keeping only the latest answer: after a later commit of the client is
  answered or queued, a copy of the rejected one is searched for and found superseded.
  `a_late_duplicate_of_a_rejected_commit_is_not_evaluated_again` pins it.
- **A replica checks the entry before an `Append` at the start too**, against the start's epoch,
  and leaves out only those before it, so the start stands for its entry as section 2 says. An
  `Append`'s entries at or before the start are left out.
- **A base before the start counts as out of date from the takeover** (`Changes` is given the start
  at that time), unless it has the head's root, as section 5's last paragraph has it for bases older
  than the entries in memory.
- **The spans of `Changes` are a thousandth of `max_base_age`**, 3.6 seconds of an hour, not 3.5.
- **A `GetEntry` whose entry cannot be read** is answered `Rejected { reason: Io }`, the block
  servers' message, which `PartitionClient::entry` takes as `Unavailable` at once. No new message.
- **A move writes the old file at its places and cuts it after the last**, so entries a move that
  did not finish left past the start are written over, and the file ends where the log's start
  says. It is synced through a `FileSync` of its own each move, not one kept open, so that after a
  failed sync a retry is not taken as covering what it wrote again; the old file is held open only
  to read.
- **A failure after the rename** marks the log's file failed (`FileSync::fail`, new): the next sync
  of it stops the server.
- **`sync_dir`** syncs a directory on Unix only; on Windows there is no such call. It also runs
  after the reshape writes a log or an old file.
- **Searching**: a later entry of the client found is `Superseded` and kept as its rejection; the
  entry itself found is `Committed`, not kept. `SEARCH_PIECE` is 16 in tests.
- **Clients are forgotten in `tick`**, every `max_base_age`, those not heard from in it, but any with
  a commit waiting.
- **The reshape refuses a member's log whose old file reaches past it, or whose last old entry is
  not its start**, as well as one missing or damaged in any entry: each counts as no log.

### Tests

The tests of section 8, by where they are:

- `partition/log/tests.rs`: `moved_entries_are_read_back` (two moves, open again, the vote kept, a
  replace before the start refused, a log cut back to its start); `a_move_stopped_at_each_step_leaves_a_log_that_opens`
  (each step, a power loss after it cutting nothing, the old file cut at every byte of what the move
  wrote and the next move writing over it, and cut short of the start refused);
  `an_old_file_out_of_step_with_its_log_is_refused` (missing, short, past the log, as far as the log,
  each byte of one entry damaged, and the last not the start); `each_bit_of_the_first_record_changed_is_refused`
  (all 664 bits of a `Moved` record's 83 bytes); `a_move_syncs_what_it_writes` (both ways of syncing, and a sync
  begun on the file the move replaces).
- `partition_tests/by_hand.rs`: `uncommitted_entries_stay_in_the_log` (five epochs, P0's `Append`s
  lost, its log of eight with none moved, then replaced by another primary's);
  `a_replica_down_while_its_entries_moved_out_catches_up`; `a_commit_sent_again_is_found_among_the_old_entries`
  (in two pieces, a copy sent during the search, an earlier commit superseded, and after a change of
  primary); `a_client_forgotten_is_still_answered_from_the_log`; `an_old_entry_that_cannot_be_read_costs_that_version_alone`.
- `partition_tests/bases.rs`: `a_base_passed_long_ago_stays_too_old_after_later_commits`.
- `partition_tests/crashes.rs`: `every_member_losing_power_just_after_a_move_keeps_every_commit`.
- `partition_tests/local.rs`: `on_local_threads_with_a_sync_thread_across_moves` (syncing on, the sync
  thread, a `log_tail` of 4, on real threads). As first written it asked every member to hold every
  committed entry, and failed once in 24 runs: a member a commit did not wait for was behind when the
  servers stopped. It asks a majority now, and the others to agree as far as they go: 30 runs of 30 pass.
- `magoi/tests/reshape.rs`: `logs_whose_members_moved_different_numbers_of_entries`.

**Changed:** `a_new_primary_supersedes_a_commit_below_the_clients_latest_in_the_log` sends its commit
on its first base, as section 8 says. The second test of section 8's two "on a later base" was not
needed: no other test sends one so. `sources_stopped_at_awkward_points` reads the copied log with
`read_log`, every entry; `partition_fields_are_checked_on_decode` and the encoding test write
`Append`'s `commit`.

**Every simulated cluster moves entries**, at a `log_tail` of 4. The model test with faults made
120 moves across its three seeds, as the prototype's did. The planned power losses of
`crashes.rs` still fire (each test asserts its count).

### Deliberate breaks

Each made on the final code by a script, the files put back byte for byte after it.

| Break | Fails |
| --- | --- |
| Entries moved that are not known to be committed (all but the last `log_tail`) | `uncommitted_entries_stay_in_the_log` |
| The old entries not synced before the rename | `a_move_stopped_at_each_step_leaves_a_log_that_opens` |
| `Start`'s epoch left out of the check of the next entry (0 in its place) | `moved_entries_are_read_back`, `a_move_stopped_at_each_step_leaves_a_log_that_opens`, `an_old_file_out_of_step_with_its_log_is_refused`, `a_move_syncs_what_it_writes` |
| The search stopping at the entries in memory | `a_commit_sent_again_is_found_among_the_old_entries` |
| The search ending at the head as it was when it began | **none** (below) |
| A client's later number not superseding (the search going on to the other checks) | `a_client_forgotten_is_still_answered_from_the_log`, `a_new_primary_supersedes_a_commit_below_the_clients_latest_in_the_log`, `a_commit_sent_again_is_found_among_the_old_entries` |
| The last expired time dropped from `changes` | `a_base_passed_long_ago_stays_too_old_after_later_commits` |
| `Start` as a record of its own after the first | `each_bit_of_the_first_record_changed_is_refused` |
| The log not synced before a move | `a_move_stopped_at_each_step_leaves_a_log_that_opens` |
| `<id>.old` past the log taken | `an_old_file_out_of_step_with_its_log_is_refused` |

Three notes:

- **The search ending at the head as it began fails nothing, and cannot.** Every entry this primary adds
  while a search waits passed through its queue, which notes the client's seq; the checks after the search
  then answer `Superseded` for a commit below it, the same answer the search would have given. The commit
  being searched for cannot itself be added meanwhile, since it is waiting. And a change of primary drops the
  search. So the search still goes to the head as it is at each piece, as section 5 says, but no test can
  tell.
- **`Start`'s epoch left out** fails the log's own tests, not a cluster's: a replica told the wrong epoch at
  its start answers `Mismatch`, the primary backs off one entry, and an entry before the start is not checked,
  so it catches up anyway. `partition_tests`, the model test with faults among them, passes with it.
- **Two of the breaks failed nothing until a test changed.** The log not synced before a move passed
  `a_move_stopped_at_each_step_leaves_a_log_that_opens` while the test's entries had all been written before an
  earlier move, which synced them: it now appends five more, unsynced, first. And the old entries not synced
  before the rename pass `every_member_losing_power_just_after_a_move_keeps_every_commit`: the simulator cuts
  only files whose synced length a sync has recorded, and with the break nothing records the old file's. The
  log's test catches it. **`Start` as a record of its own** fails its test on the test's check that the first
  record names the start; a log written so would still be refused by the check of the old file against the
  log (not run).

### Section 1's table again (step 4)

On the laptop server, in release, by `partition_tests::measure::the_log_s_costs`, a harness written for
this step (the prototype's was gone): it drives one partition server of one member by hand, with no
network, lookup service or worker, `sync_log` off, and a millisecond for every ten commits. One process adds
the commits; a second starts the server on its files, as a replica, then takes over as primary. Memory is the
resident set's growth, so it counts what the allocator kept; the files were in the page cache. "Before" is the
same harness on `7bd0a98`.

| Commits | Files | Start | Take over | Replica | Primary, taken over | Primary, live |
| --- | --- | --- | --- | --- | --- | --- |
| 1 million, 1,000 a client, before | 50.0 MB | 164 ms | 183 ms | 62.5 MB | 113.8 MB | 114.1 MB |
| after | 0.4 MB and 44.6 MB | 2.0 ms | 0.17 ms | 2.0 MB | 3.2 MB | 5.2 MB |
| 1 million, 1 a client, before | 50.0 MB | 164 ms | 611 ms | 62.3 MB | 485.9 MB | 524.9 MB |
| after | 0.4 MB and 44.6 MB | 2.0 ms | 0.23 ms | 2.2 MB | 3.3 MB | 71.8 MB |
| 10 million, 1,000 a client, before | 500.0 MB | 1.6 s | 2.4 s | 611.7 MB | 1,043.3 MB | 1,043.6 MB |
| after | 0.7 MB and 449.4 MB | 2.7 ms | 0.24 ms | 2.4 MB | 3.5 MB | 5.7 MB |

The start's peak, before, was 116 MB at a million and 1,095 MB at ten million; after, 9 MB.

- **One commit a client keeps memory at a live primary**: a million clients, all heard from in the run's
  100 seconds, are all remembered, some 70 bytes each, until they are an hour or two quiet (assumption 4).
  **It was 391 MB as first built**: each client held its last rejection inline, as large as any `Message`.
  The rejection is boxed now, since few clients have one.
- **The harness's own rate fell**, 339,000 commits a second to 214,000 at a million: the moves' syncs, some
  120 of them a million commits, where the harness syncs nothing else. It is not a system's rate, which the
  gate below measures.

### The gate of step 4

**You accepted the gate** (5 December 2026), with the numbers below: one line is over 2% lower on the
laptop server, by every measure taken, and level on the development PC. Every other line is within 2% by its
median, or above. The load tool's `commits`, 10 seconds a line, `7bd0a98` and the built code interleaved round by round
(each round's first alternating), on the laptop server. Commits a second, the median of the rounds and the
best. The disk's stalls (a p99 of 30 ms to 1 s) hit both builds' runs, which is why the medians and the bests
disagree.

| Line, syncing on | Rounds | Before | After |
| --- | --- | --- | --- |
| Three servers, 1/1 | 5 | 123.1, 158.2 | 159.2, 166.5 |
| Three servers, 4/1 | 5 | 128.7, 132.6 | 129.4, 133.1 |
| Three servers, 4/4 | 5 | 282.3, 284.8 | 278.7, 281.2 |
| One server, 1/1 | 8 | 210.8, 254.5 | 211.2, 225.8 |
| One server, 4/1 | 6 | 172.9, 204.6 | 177.1, 197.7 |
| One server, 4/4 | 12 | 449.2, 463.9 | 434.5, 451.4 |

| Line, `--no-sync` | Rounds | Before | After |
| --- | --- | --- | --- |
| Three servers, 1/1 | 4 | 494.7, 744.3 | 470.0, 490.5 |
| Three servers, 4/1 | 4 | 1,040.8, 1,101.8 | 1,050.8, 1,084.8 |
| Three servers, 4/4 | 4 | 6,048.1, 6,066.9 | 6,071.5, 6,084.8 |
| One server, 1/1 | 10 | 1,212.3, 1,553.5 | 1,036.8, 1,414.5 |
| One server, 4/1 | 4 | 1,612.0, 2,052.1 | 1,581.5, 1,976.3 |
| One server, 4/4 | 4 | 8,607.3, 8,709.3 | 8,596.6, 8,690.8 |

- **No entry moves in a synced run**: none reaches 16,384 entries in a partition in 10 seconds. The one-server
  4/4 line without syncing does, some 21,000 entries a partition, and is 0.1% lower by its median.
- **One server, 4/4, synced, is the line in doubt**: 3.3% lower by the median, 2.7% by the best, and 2.4% by
  the mean of the runs with no stall (p99 under 20 ms; nine before, seven after), the runs' spreads
  overlapping (448 to 464 before, 434 to 451 after). Nothing this plan adds writes to the disk in it, and its
  work a commit (a search of no entries, two lookups of the client table) shows in no line without syncing.
- **One server, 1/1, without syncing, is bimodal in both builds**: a run either has a p50 near 0.4 ms or
  near 1.3 ms. Five of ten after runs were slow, two of ten before; in the fast runs the two agree, a mean of
  1,265 after and 1,252 before.
- **On the development PC** (NVMe), the same build pair, one server, synced, four rounds each: 1/1 1,186.3 and
  1,185.4, 4/1 878.0 and 881.2, 4/4 1,817.7 and 1,816.5 (medians, before and after), each within 0.4% by its
  best too.
- **The same binary against itself** (`7bd0a98`, one server, 4/4, synced, 12 rounds of two copies, on the laptop
  straight after): the first copy 1.3% lower by its median (439.7 and 445.5), 1.0% by its best (450.5 and 454.7)
  and 1.3% by the mean of its runs with no stall (441.6 of eight, 447.5 of nine). The level of the whole session
  was some 2% below that of the runs above. So the laptop moves this line by 1 to 2% with no change at all, and
  the 2.4 to 3.3% measured is beyond that, though not by much.

### The review

A review after the gate (5 December 2026) found six points. Each was checked against the code, and each was
fixed, the first five with a test (each test fails with its fix undone, but the directory's sync, which runs
on Unix alone):

- **A new primary could move entries its commit point had not walked, and panic.** It moved by the higher of
  what it knew as a replica and its own commit point, which starts at the log's start until the no-op entry is
  committed; `advance_commit` then asked for an entry that had moved out (`committed entries exist`, confirmed
  with the fix undone). A primary moves by its own commit point alone now.
  `a_new_primary_moves_nothing_past_its_own_commit_point`.
- **A log marked failed stopped the server only at its next write.** `begin` begins nothing with nothing left to
  sync, failed or not, so the sync point after a move that failed past its rename, or whose sync of the log
  failed, released its held messages and went on. They covered only what the move's first step had synced, so
  nothing unsynced was told; but `begin_sync` now fails while any log is failed, as the block server's does
  after a sync in a handler failed. `a_log_marked_failed_stops_the_server_at_the_next_sync`, and
  `a_move_whose_first_sync_fails_changes_nothing` for the log.
- **The client table never gave memory back, and a commit's arrival alone made an entry** that changed no
  answer. The table is shrunk once a quarter full (not tested), and only a queued commit or a final rejection
  makes an entry. `a_client_with_nothing_queued_or_rejected_is_not_remembered`.
- **A first move tried again did not sync the directory** when an earlier try had made `<id>.old`: it now does on
  every try while the log's start is 0.
- **Searches were not bounded, and each read a whole piece a tick.** A tick's `SEARCH_PIECE` is shared by every
  search now, each waiting one an equal share and searches begun on arrival what is left, and while `max_queue`
  commits wait for theirs, another whose search would wait is `Busy`.
  `searches_waiting_are_bounded_and_share_each_tick` (its first version passed with the share undone: it did not
  deliver to the worker, so no search that ended could be answered).
- **`check_old_file`'s comment** said a missing file was `NotFound`; it is `InvalidData`.

### Not checked

- A search, or a `view_at`, that reads `<id>.old` from the disk and not the page cache: every read measured
  was cached.
- A rename over an open file on a Windows drive that is not NTFS.
- `Start` as a record of its own refused by the old file's check (the break's last note): reasoned, not run.
- The `--sync-thread` runs of the load tool: the sync thread across moves is tested
  (`on_local_threads_with_a_sync_thread_across_moves`), not measured.
