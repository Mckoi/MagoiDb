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

**Status:** written on 5 December 2026 against `7bd0a98`, not built. You confirmed all nine
[assumptions](#assumptions) as written the same day, so none is open. Most of the design was built in a
scratch copy and measured (section 12).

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
