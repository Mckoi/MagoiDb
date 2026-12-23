# Reclaiming space: implementation plan

Nothing the block servers store is ever deleted. This plan deletes what no kept version of a partition uses and no
unfinished work can still commit. **Every version is kept until an administrator sets a window**, of days or months. Blocks
that no version ever used are cleared from the start.

```text
  a block on disk                                    today    with this plan
  ---------------                                    -----    --------------
  used by the newest version                         kept     kept
  used by an old version, no window set              kept     kept: the default
  used by an old version, within the window          kept     kept
  used by an old version, past the window            kept     deleted, unless it is among the newest 100 versions
                                                              or a kept snapshot uses it
  written by work that may still commit              kept     kept for `unfinished_for` (24 hours) at the least
  written and never used by any version              kept     deleted once that time is past, whatever the window
```

**Status:** written on 23 December 2026 against `05cafeb`. **Steps 1 and 2 are built** (23 December 2026), and step 2 waits at its gate for the user. Nothing is deleted yet. The user
confirmed all sixteen [assumptions](#assumptions) the same day, after two reviews whose points are folded in
([Implementation notes](#implementation-notes)). Decided by the user: **every version is kept by default**,
and an administrator sets a window later, at which point old versions are cleaned up; blocks no version ever used are
cleared by default; how long old
versions are kept is a setting, from short to months; a minimum number of them is kept however old they are, so that a
quiet database has something to go back to; blocks that partial flushes and the like left unused are
cleared too; they are never cleared while the transaction that wrote them can still commit; and the work can be spread
over many servers, by the split and the groups of section 5.

In short:

- **By default it clears unused blocks and keeps every version** (section 4).

1. **Two settings, for two questions.** `unfinished_for` protects work not committed yet. The *retention* says how long
   old versions stay readable, and how many are kept whatever their age. Unused blocks go after the first, even where versions are kept for ever.
2. **A commit can never land on deleted blocks.** Each commit names the oldest block it wrote. A *line* in the
   partition's log says how far the clean-up has gone, and a commit from below it is refused (section 3). **So a
   transaction or an upload that lives longer than 24 hours can no longer commit**, and is run again. The setting can be
   raised.
3. **Sealed files are rewritten under the same block id** without their dead allocations, so no reference changes
   (section 6). Deleting only wholly dead files would often give back nothing (section 1).
4. **Each version is looked at once**, so months of history cost no more a sweep than a day of it (section 5).
5. **It can be spread over many servers** (section 5). Finding what is used is done for each partition alone. Partitions are
   put in *groups* that share no block file, so each group is cleaned up apart from the others. One server has one group.
6. **It first only reports.** Steps 1 and 2 delete nothing, and step 2 has a gate.

Seven things are easy to miss:

- **`max_base_age` does not protect unfinished work.** A transaction on a base that is still the head has no age, and
  an upload never expires. So "older than an hour" says nothing about whether blocks may still be committed.
- **An entry that is not committed yet can be, later**, by a new primary. The line must therefore be in the log, in
  order with the commits, and not in a primary's memory.
- **A block can come back.** An upload may be stored, deleted and stored again. Remembering only when a block was first
  used would delete live blocks: up to 4,101 at one cut in the prototype (section 11).
- **Block files are shared by the partitions of a group**, by all partitions today, so one partition that cannot be read
  holds up the clean-up of its group.
- **A client that wrote into another group's file would lose what it wrote**, since that group's partitions do not use it. A
  pooled client set writes for one partition after another and keeps its open block today, so this must be guarded
  (section 5).
- **There is no rollback today.** `view_at` reads an old version, and no call makes one the head again. This plan keeps
  the versions a rollback needs and finds one by its time. The call itself is left out (section 10).
- **The retention must be stored with the data.** Were it a setting of whichever program opens the directory, opening a
  system once with a tool that has a shorter one would delete months of history.

## 1. What is on the disk today

Measured on 23 December 2026 on the development PC: one server, syncing off, a table of 100,000 rows with one index,
each commit changing one row, read back from the files by a tool outside the repository. The shares carry over to other
machines; the times would not, and none is given.

| | |
| --- | --- |
| Written by a commit of one row | about 28 KB a copy (17 KB in a table of 2,000 rows) |
| Used by the newest version after 30,000 commits | 24 MB of 885 MB (2.7%) |
| Never used by any version, 8 writers at once | 46% |
| The same, one writer | 0.2% or less |

The 46% is mostly merged commits, I take it: the client's tree and the worker's merged tree are both written, and one is
used. I infer that from there being next to no rejected commit in the run, and did not count them.

How much of the garbage is in files that are wholly dead, if only the newest version is kept:

| Workload | Share |
| --- | --- |
| 100,000 rows, one writer, blocks of 4 MiB or of 32 MiB, updates or inserts | 0% |
| 100,000 rows, 8 writers | 31% |
| 2,000 rows, one writer | 94% |

**What a window costs**, at 28 KB a commit, for each copy:

| Commits a second, on average | 7 days | 30 days | 90 days | A year |
| --- | --- | --- | --- | --- |
| 1 | 17 GB | 73 GB | 218 GB | 880 GB |
| 10 | 170 GB | 730 GB | 2.2 TB | 8.8 TB |
| 130 (the laptop server, one writer, flat out) | 2.2 TB | 9.4 TB | 28 TB | 115 TB |

So months of *every* version suit a quiet system. For a busy one there are snapshots: every version for some days, then
one a day (section 4).

## 2. Blocks written and not used

Every way it happens today, found by reading each place that writes blocks. "May commit" says whether the work can still
make a version that uses them.

| # | Source | May commit | What clears or protects it |
| --- | --- | --- | --- |
| 1 | A partial flush of an open transaction, under memory pressure | Yes, hours later | The line |
| 2 | The same, and the transaction was dropped, failed or its process died | No | Unused past the line |
| 3 | The same, and the transaction edited those leaves again | No, but its others may | The line, then unused |
| 4 | A commit's flush, before the commit is answered | Yes | The line |
| 5 | A commit in doubt, whose `PendingCommit` is resumed later | Yes, for as long as it is held | The line |
| 6 | A commit rejected, or refused by a check | No: running it again writes new blocks | Unused past the line |
| 7 | A merged commit: the client's own branches, and leaves the merge wrote again | No | Unused past the line |
| 8 | The worker's merged tree, its verdict not yet in the log | Yes | The line |
| 9 | The same, the verdict lost, late or its worker replaced | No | Unused past the line |
| 10 | An entry in a log that is not committed | Yes, by this primary or the next | The line, being in the same log |
| 11 | An entry a new primary's log replaced | No; its commit sent again is evaluated anew | Unused past the line |
| 12 | An upload under way, or finished and not stored | Yes: `Uploaded` never expires | The line |
| 13 | An upload dropped, or stored by a transaction that did not commit | As 12, while its `Uploaded` is held | The line, then unused |
| 14 | An upload stored, its row deleted, and stored again | Yes, until the line passes it | Kept while a kept version uses it, and by the line |
| 15 | A write that failed on some servers and was made again in another block | No: its key was never given out | Unused past the line |
| 16 | A block written again because a key in it moved (`relinked`) | No | Unused past the line |

"Unused" is one test for all of them: no committed version ever pointed at the block. Nothing has to know which of the
sixteen it was. Each row gets a test (section 8).

## 3. Protecting work that can still commit

**The line** is a block id. Every block below it stopped taking writes at least `unfinished_for` ago, 24 hours by
default. So work that wrote a block below it began writing more than 24 hours ago.

1. The lookup service picks the line, one for each group: the group's lowest block id that is open, or that took its last
   write less than `unfinished_for` ago. A block takes writes until one of its servers has frozen it, which can be long
   after its seal started. So the service journals when each block is created and when a server first says it is frozen. It
   starts the seal of any block open for longer than 10 minutes (`max_open_age`, which moves to its settings). Before
   this plan the block servers asked for that, and two kinds of block would have held the line for good: one never written
   has no file, so no server asked; and a server counted a block's age from its own start, so on a system run for five
   minutes a day none ever got old.
2. The line is written into the log of every partition of the group as an entry of its own, a no-op that repeats the root. It goes through
   the queue commits go through, so none is being evaluated when it is added.
3. Once that entry is **committed**, the partition's versions up to it are looked at (section 5).
4. Only then may an unused block below the line be deleted.

**A commit names the oldest block written for it**: the lowest block id its block client wrote to since the transaction
began, partial flushes included. The primary refuses it if that is below the line, with a new
`CommitRejection::Expired`. The commit names the group it wrote in too, and is refused if that is not the partition's.

- `PendingCommit` keeps the number, so a commit resumed days later is checked by it.
- `Uploaded` carries its own, and `adopt` lowers the transaction's to it.
- The worker's verdict on a merged tree carries the worker's.
- It is checked when the commit arrives and again as it is given to the worker, since a line can come between.
- **It is checked after the search of the log.** A commit in doubt that was in fact added is answered `Committed`,
  however old it is.

**Why this is enough.** An entry before the line's entry has been looked at. One after it was checked against the line.
There is no third kind, and a change of primary keeps the order, since both are in the log. It rests on no clock: a clock
that is wrong can refuse a commit too early, but cannot let one land on deleted blocks.

**A partition created after the line was picked** gets the line in its first record.

**An entry is written only when it says something new**: when the group's line or the partition's cut has moved. A group
nobody writes to has no new blocks, so its entries stop. A quiet partition in a busy group still gets one an hour, since it
is what refuses a late commit there.

**An upload that has expired fails as itself.** Run again, a transaction that stores one would be `Expired` every time, until
its tries run out. So `Head` gives the line, a transaction notes it as it begins, and `adopt` refuses an upload from below it
with an error of its own, `UploadExpired`, which no loop runs again: the bytes have to be uploaded anew. An upload that
expires after that is refused at the commit, and by `adopt` on the next try.

**Work older than 24 hours is refused, not damaged.** The transaction is run again, as after `BaseTooOld`. A system with
longer transactions or uploads raises the setting, at the price of unused blocks staying longer.

## 4. How long versions are kept

```rust
pub struct Retention {
    /// Every version that was the newest at some moment within this long, or all of them.
    pub versions: Keep,               // Keep::For(Duration) or Keep::Forever
    /// And never fewer than this many of the newest versions, however old.
    pub at_least: u64,
    /// Past that, one version for each `every`, for `keep`.
    /// And never fewer than its own `at_least`.
    pub snapshots: Option<Snapshots>, // Snapshots { every: Duration, keep: Keep, at_least: u64 }
}
```

| A system that wants | `versions` | `snapshots` |
| --- | --- | --- |
| Its space back soon | 1 day | none |
| To go back to any moment for three months | 90 days | none |
| To go back months on a busy system | 7 days | one a day, for 180 days |
| **The default:** all its history | for ever | none |

### The default, and setting a window later

**A new partition keeps every version.** Blocks that no version ever used are cleared, once `unfinished_for` is past: 46% of
the disk with 8 writers (section 1). No version loses anything by that.

**Setting a window** deletes what has gathered before it:

1. The command first only says what would happen: the oldest version that would be left, how many versions would go and that
   they cannot be had back. It changes nothing without `--yes`. The same holds for a window made shorter.
2. The cut goes into the partition's log. From then on the versions before it are `Reclaimed`.
3. The daily pass finds what only they used. The links are there already, so it walks one version, at the cut, and no other.
   Snapshots kept from before the cut are looked at each once.
4. The files are rewritten at `rewrite_rate`, the oldest first. After a long time this first clean-up is large, and
   `admin space` shows how far it is. A stop and a start in the middle are harmless.

Other partitions, of the same group too, keep every version of theirs.

**Taking it back**, with `--versions forever`, keeps every version from then on. What has gone stays gone.

### The settings

- **A minimum, for a quiet database.** With the time alone, one last changed a month ago would keep its newest version and
  nothing to go back to. So the newest `at_least` versions stay too, 100 by default, whatever their age: whichever of the
  two keeps more holds.
  - **Only versions that changed something count.** An entry that repeats the root before it does not: a change of primary
    adds one, and the sweeper up to one an hour, which would push every real version out in four days.
  - **It costs at most what those commits wrote**: some 3 MB for 100 commits of one row, more where each rewrites much.
  - **0 is taken**, and keeps the newest version alone past the window, as 1 does. It suits a partition whose commits each
    rewrite much, where 100 old versions could hold tens of gigabytes.
  - **100 commits made in one afternoon are all from that afternoon.** The version before them goes a week later. Where
    that matters, snapshots reach further back, and their own `at_least`, 10 by default, keeps the newest ten of them past
    their time too.
- **Each partition has its own**, kept in the lookup service's journal. `Partition::set_retention` and `admin retention DIR`
  set it, the command for every partition unless one is named, and for those made later. A program that makes a system can
  give new partitions another, `ReclaimConfig::retention`, for ever by default. **It counts only until the command, or the
  call behind it, has set one for later partitions.** That one is in the journal and wins from then on, so starting the
  system with other settings does not undo what the administrator chose.
- **A longer one brings nothing back.** It holds from then on.
- **Nothing shorter than `unfinished_for` or `max_base_age` is accepted**, since a transaction reads its base until it
  commits.
- **The *cut*** is the oldest version kept without a gap: the older of the one the time gives and the one `at_least` gives. It goes into the log with the line, before anything is deleted,
  and only moves up. A commit on a base below the cut is `BaseTooOld`, by the index: `base_age` starts again at each
  change of primary, so it would let one through. A base with the head's root is still taken.
- **Time.** An entry gains the time it was added, as milliseconds since 1970. Services still read no clock:
  `LocalNetwork::now` starts from the computer's clock where it starts from 0 today, and the simulator from a fixed date.
  The clock is read once, as the network is made, and the time since then comes from `Instant`, as today. So a clock set
  while the system runs moves no heartbeat or timeout. An entry never has an earlier time than the one before it.
  - **A clock absurdly far ahead** is taken as 2^43 ms, the year 2248, once, where it is read at the start. `now` goes on from
    there, or heartbeats and timeouts would stand still. Stamps and request ids are the time shifted by 16 and
    20 bits. The second would wrap round from the year 2527 on, and the first overflow later.
- **Finding a version:** `Partition::version_at(time)`, and `Partition::kept()`, which gives the cut and the snapshots.
- **Reading a version that is gone** is `PartitionError::Reclaimed`, by `view_at`, and by a view that was open when its
  version went, where a read fails. `NotFound` still means there never was one.
  - **A read that fails is not taken as `Reclaimed` on its own word.** The view first asks whether its version is before the
    cut and not a kept snapshot. If it is kept, the error stays what it was: a block is lost, and must not pass for
    ordinary cleaning up. A transaction that reads its base does the same.

An entry holds its time, the line and the cut, 65 bytes where it is 41. **The log's files are not cut**: at 0.2% of
what a commit writes they are not worth it, and a commit sent again must be found however old it is.

## 5. Finding what is used

The **sweeper** does it (`src/reclaim.rs`). It has two parts, which speak to each other in messages alone:

| Part | One for each | What it does |
| --- | --- | --- |
| *Marker* | partition | Reads the partition's versions and answers which blocks they use |
| *Collector* | group | Starts the passes, joins its markers' answers and orders the rewrites |

Both are clients: they read entries from the primaries and branches from the block servers, and are on no commit's path. If
one stops, space is no longer given back where it worked, and nothing else changes.

**Each version is looked at once, in order**, against the version before it. The walk goes down both trees level by level,
drops what they share, and notes every block the newer one has and the older one lacks. That note is a *link*.
It reads branches and no leaf: the size of a leaf is in the branch above it.

**What is used**, for a cut at version `c`:

```text
  used  =  what version c reaches  +  every link of a version after c  +  what each kept snapshot reaches

  may be deleted  =  below the line, and not used
```

**Both halves are needed, in both passes.** A block above the line is never deleted, even if every version that used it is
gone. Otherwise an upload that was stored and deleted again, with a short window, could lose its blocks and then be stored
once more, which the line would let through.

- **Why the links are enough:** if a later version uses a block that `c` does not, there is a first version after `c`
  where it came in. Every block on the way down to it was new to that version, so the walk went there and noted it.
- **Noting a block twice does no harm**, so after a crash a marker takes up again from the last version it is sure of.

**On disk**, in `reclaim/` in the system's directory, each marker's files apart: for its partition, a file of links for each *period*, the versions
between two lines, sorted by block id. A cut falls between periods. When it moves, one walk of the version there makes a
new base file, and the older periods' files go. Where no window is set they are never dropped, so periods more than a week old
are joined into one for each day. A cut then falls between days there, on the side that keeps more. **A snapshot is held as its links against the snapshot before it**, since a
whole list for each would take some 4 GB for a terabyte. The rule above holds along any chain of kept versions. Links take some 100 to 200 bytes a
commit, under 1% of what the commit writes: at 10 commits a second for 90 days, up to 15 GB beside 2.2 TB. A period's
links are written out in sorted pieces past 64 MiB, so memory is bounded. A marker answers in order of block id, a piece at
a time, so the collector joins them without holding them.

**If the files are lost**, they are made again by looking at every kept version. That is slow with months of them, and
safe: until it is done nothing is deleted.

**Two passes:**

| Pass | How often | What goes |
| --- | --- | --- |
| Unused blocks | Every hour (`sweep_every`) | Allocations below the line in no links, base or snapshot file |
| Old versions | Every day (`expire_every`), for a partition whose cut can move | The cut moves up, then allocations below the line that only the versions before it used |

The first looks only at blocks the line has passed since the last time, and so only at the links made since those blocks
were created. The second merges the links kept, and reads every branch of one version: 65 for the 24 MB of section 1, some 11 GB for a partition of a terabyte.
That is why it runs less often. Where no cut moves, as in every partition with no window, none of that is done. The day's
work is then joining old periods, and the check below.

**When a pass is due** goes by when the last one ended, noted in `reclaim/`, and not by how long the system has run.
Otherwise one that is only ever started for minutes would never give space back. The first look is a minute after the
start, so a single `sql` command or a test pays for a thread that waits, and a stop cuts a pass short at once: it goes on
where it was the next time.

**A check of the marker's own work.** Once a day, each marker walks its partition's newest version whole and looks up all it
reaches among the blocks noted as used. If one is not there, the group's collector stops, the hourly pass included, reports
it, and stays stopped until an operator starts it again.

- It is left out for a partition with no new version since the last time.
- It is made with no window set too. The hourly pass deletes there as well, and this is what would show a fault in it within
  a day. For a partition of a terabyte it is some 11 GB of reads, 0.1 MB/s over the day; step 6's gate measures it.

### Over many servers

A block may go once every partition that could have written to it has said that it does not use it. With one set of files
for all, that is every partition there is: with many servers one of them is often away, and nothing would be deleted. So:

- **A partition belongs to a group**, given by the lookup service when it is created (the group with the fewest) and kept
  for good. `LookupConfig::groups` says how many there are, 1 by default. A higher number later holds for new partitions.
- **A block belongs to a group**, noted in the journal as it is created. `NextBlock` names the group, and each has open
  blocks of its own (`open_pool_size`). A partition's trees never point at another partition's blocks, so a group's
  partitions are all that can use its blocks.
- **Each group has its own line, passes and collector**, and shares nothing with the others but the lookup service.
- **The price** is more open files, and more sealed before they are full. So groups, and not a set of files for each
  partition.

**Keeping data in its own group.** Three guards, each cheap:

1. A client set is told the group with the partition it is lent for, and keeps an open block for each group. A
   merge worker serves one partition, and is told its group as it starts.
2. A write names its group, and a block server refuses it if the block has another.
3. A commit names its group, and the primary refuses it if the partition has another.

**Blocks of no group are never cleaned up.** A block client that is told no group writes there, and cannot commit. The load
tool's `writes`, `reads`, `flushes` and the like store blocks with no partition, and stay safe that way.

**What each part costs**, for commits of one row:

| | Read or sent for a commit | At 130 commits a second a partition |
| --- | --- | --- |
| Marker | Up to 19 KB of new branches, and as much again if the version before is no longer in its cache | 2.5 MB/s for each partition |
| Collector | Some 100 to 200 bytes | 100 partitions: 2.6 MB/s |

One marker for the whole system would fill a network link of 1 Gbit/s at some 50 such partitions, so the markers are what
has to be spread. A collector has room for some thousands.

**Two at once do no harm**, as after a failover that left the old one running:

- Two markers of one partition find the same.
- A collector with an old answer keeps too much and never too little. What is unused below the line can never be used
  again: no commit from below the line is taken, and none on a base below the cut.
- A rewrite names the version of the file it was worked out for, and is refused if the file has another by now.

**No clocks have to agree.** The line rests on none. The time in an entry is its primary's, and never goes back within a
partition.

**What is built now, and what is not.** The system runs in one process today, with no transport between machines. This plan
builds the groups, since files once shared cannot be parted later, and the two parts, all of them started by
`Engine::local` on `markers` threads (1 by default). What it leaves for the plan that spreads the system is in section 10.

## 6. Giving the space back

A sealed file is rewritten when a quarter of it or more is dead (`rewrite_at`), and deleted when all of it is.

1. The collector sends the lookup service the ids to keep, for one version of the sealed file (its length and checksum).
2. The lookup service has one holder build the new file on its disk worker, as in a seal, under a temporary name.
3. It journals the new length and checksum. From then on that is the block's version.
4. The other servers copy it, by the repair that exists today.

- **Keys do not change**, so neither trees nor entries nor client caches do.
- **Reads go on.** A sealed file is already replaced under its readers when a damaged copy is repaired, on Windows too.
- **If the new file is lost** before it was copied, the old one, which holds all of it and more, is taken again by the seal
  protocol as it is. The next pass rewrites it.
- **A deleted block** is journaled as `Freed` first, and then dropped by its servers. A server that comes back with one is
  told to drop it. Today it would keep it, since a block the journal does not know is never dropped. That rule stays for
  ids the journal never freed.
- **An open or half-sealed block is never touched.** One that cannot finish sealing is passed over and reported.
- **`ClusterBlockStore::free` stays `Unsupported`**, and the tree still never calls it. Only the sweeper gives space back.
- **One rewrite at a time for each server**, at most `rewrite_rate` bytes a second, as the scrub is limited.

**What it leaves on disk:** many files with little in them. In section 1's table most 4 MiB files were under 10% live, so
they become files of some 100 KB. Their number falls only as they die whole. Each costs the lookup service some memory
and each start a read of its metadata. Section 10 says what would join them; step 7's gate measures how soon it matters.

## 7. What an operator sees

- `admin space DIR`: for each partition, the versions and snapshots kept and since when; and for the system, the bytes
  live, held by old versions, unfinished, dead, and given back, for each group, with whatever holds it up: the partition
  that does not answer, or the block that cannot be sealed.
- `admin retention DIR [--partition NAME] [--versions 90d|forever] [--at-least 100] [--snapshots 1d:180d:10|none] [--yes]`.
  With no setting it shows the one there is.
- **On a running SQL server**, both as administrators' requests, beside those for profiles. The commands need the system
  stopped, since a running one holds the directory's lock, and it is the running one whose clean-up is to be watched.
- `ReclaimConfig` in `LocalConfig`: `enabled` (on by default; off, nothing is looked at or deleted), `markers`, `unfinished_for`, `sweep_every`, `expire_every`, `rewrite_at`,
  `rewrite_rate`, and the retention of new partitions.
- **A reshape** carries the groups, the retention and the freed ids with the journal, and copies the rewritten files as they are. It
  leaves `reclaim/` out, to be made again. It refuses a sealed block today if no server has a sound file of the
  journal's version. It then takes a sound file of an older version, which holds more, and journals that one.

## 8. Tests

- **The oracle:** in a simulated cluster, after every pass, each kept version is read whole against a model, and each block
  that is gone is checked, by a full mark of every kept version, to have been unused.
- **The model test with faults** gains the sweeper, with times so short that the line and the cut pass running
  transactions, uploads and commits in doubt all the time. A commit then either lands whole or is `Expired` or
  `BaseTooOld`.
- **One test for each row of section 2**: it is kept while it may commit, commits, and is cleared once it cannot.
- **Races, by hand:** a line between a commit's arrival and its evaluation; a change of primary just before and just after
  the line's entry; an uncommitted entry that a new primary commits after the line was sent; a commit in doubt that had
  landed, resumed below the line.
- **Groups:** the model test with two, a client set lent to a partition of each in turn; a partition that cannot be read
  holds up its own group and not the other; each of the three guards alone; blocks of no group left whole.
- **Two at once:** a second collector, and a second marker, started beside the first and held back by random times.
- **Rewriting:** a power loss at each step; the only holder of the new file lost; a server away during a rewrite and
  during a deletion; reads and copies under way; a reshape of a system stopped during a rewrite.
- **The default:** the model test's longest run with no window: every version from the first is read whole at its end, and
  no block that none of them used is left below the line.
- **A window set after a long run:** the first clean-up against the oracle, stopped and started part way, beside running
  transactions; on one partition of a group and not the other; taken back.
- **Retention:** each row of section 4's table on a simulated year; opening with another setting in the config changes nothing, for partitions made
  after it too, once the administrator has set one; a database
  left alone for a year beside a busy one, so with an entry an hour, still has its 100 versions, each read whole; a clock
  set back, one set forward, and one past the year 2527; a system started for five minutes a day, whose blocks are sealed and cleared all the same; `at_least` at 0.
- **Errors:** a block of a kept version removed by hand, read through an open view, is not `Reclaimed`; an expired upload is
  refused once and not tried again; a group nobody writes to gets no more entries.
- **Deliberate breaks**, each of which a test must catch: the line kept in memory alone; an open block kept from one group to the next; the daily pass deleting above the line; the oldest block taken from the
  last flush; an upload's left out; links noted at first use alone; `at_least` counting entries that changed nothing; a partition with no window left out of its group's marking; the check made before the search of the log; a file
  deleted before the journal says so.

## 9. Build steps

Each ends with the tests passing and the documents of its area updated.

1. **What the records hold.** The entry's three new fields, `LocalNetwork`'s clock, `version_at`; and the groups: in the
   journal's records, the messages, the open blocks and the three guards, tested with two.
2. **The sweeper, only reporting.** The markers and the collector, the list of a group's partitions, reading entries many at a
   time, the links, `admin space`.
   **Gate:** on the laptop server, whether it keeps up with the load tool's `commits`, and what it costs them. It reads
   some 5 new branches a version, and as many of the version before, which it has just read. The bar I suggest: it keeps
   up, and commits are at most 5% slower.
3. **The line**: the oldest block carried by commits, uploads and verdicts, and `Expired` and `UploadExpired`. They reach the SQL server too: its error codes, its
   vectors, `docs/client-implementors/sql-protocol.md` and the JavaScript library.
4. **Rewriting and deleting** in the block services, driven by tests alone.
5. **Clearing unused blocks**, on by default. From here space is given back, and every version is still kept.
   **Gate:** the space given back and the cost to commits and reads, with 8 writers; `rewrite_at` and `rewrite_rate`.
6. **The window and the cut**, the first clean-up after a long time, `Reclaimed` (in the same places as `Expired`), `admin retention`, and the server's two
   requests, with their vectors and the JavaScript library's calls. **Gate:** the daily pass on
   the laptop server over a history built to stand for months: its time, its reads and the size of `reclaim/`.
7. **Snapshots.** **Gate:** a long run on the laptop server, the number of files, and the time to start.
8. **Documents and tidy-up**: the client guide's promise that every version stays readable, the operator's documents, the
   rules under `.claude/rules/`, and the README of the JavaScript library.

## 10. What it leaves

- **Rolling back**: making an old version the head again. The version would be there, and the entry is easy to add. What is
  not easy is what clients hold: a `tables::Db` has row ids leased from the versions rolled away, and the table's counter
  would go back and hand them out again. It needs a plan of its own.
- **Joining thin files** into one, so that their number falls too.
- **Space that is reachable and useless**: the records of dropped tables, dropped columns, and short leaves
  (`docs/remaining_work.md`, section 5).
- **Keeping one named version** until it is released, such as the one before an upgrade.
- **Transactions that hold the line back** while they run, in place of a time.
- **Spreading it over machines**, which waits for a transport between them. The parts speak in messages, so what is left is:
  the lookup service giving each marker and collector to a server, and to another when that one is lost; and a marker's files
  kept on more than one server, such as in the block servers under a partition of their own. Without that, a marker that
  moves makes them again from every kept version, which is safe and slow. The lookup service itself is one server with no
  other to take over, for everything and not for this alone.
- **Moving a partition to another group**, which means writing all it holds again.
- **Cutting `<id>.old`**, and shortening the lookup service's journal, which only grows.

## 11. What I checked

- **The rule of section 5, in a prototype** outside the repository, on the files of three runs of 8,000 commits (100,000
  rows with one writer and with eight, and 2,000 rows), with two old versions put back into each history. At 12 cuts in
  each, the blocks found were exactly those a full mark of every later version finds: none missing, none extra. The same
  with "first used" in place of links lost live blocks at 14 of the 36 cuts, up to 4,101 at one.
- **Snapshots as a chain of differences**, on three shorter runs of 4,000 commits: 54 chains tried, with the first snapshots
  dropped in half of them, and all exact. They held 1.6 to 11 times fewer ids than a whole list for each.
- **Its cost there:** 4.6 new branches and 4.6 old ones a version (1 and 1 in the small table), 6 to 12 links.
- **In the code:** what writes blocks (section 2); that `after_search` is where a commit is refused after the log was
  searched, and `drive_queue` where it goes to the worker; that `base_age` starts again with a new primary; that a seal
  taken up again adopts another holder's sealed file, whatever its version; that `register_server` drops no block unknown
  to the journal; that no rollback exists; that times of milliseconds since 1970 fit where a time is shifted to make a
  stamp (`<< 16` in the lookup service, `<< 20` in the servers).
- **For the groups, in the code:** a block client keeps one open block (`current`), whatever partition its set is lent to
  next; the lookup service has one pool of open blocks for all; and no call stores a block of one partition in another's
  tree: `Tx::adopt` refuses an upload of another partition, and a merge sees its own partition's versions alone.
- **Not checked:** the groups in a running system, the sweeper beside one, any rewrite, and all of it on the laptop server.

## Assumptions

**The user confirmed all sixteen on 23 December 2026**, 4 and 14 being decisions of the user's own. Each is given with its other
choice.

1. **Files are rewritten under the same ids**, by the block servers. *Other choice:* live data moved by ordinary commits, so
   that whole files die. That leaves fewer files, but writes more, and an open append to a record being moved is refused.
2. **`unfinished_for` is 24 hours.** *Other choice:* longer, such as 7 days, which refuses less and leaves unused blocks,
   up to half of what is written, on disk for that long.
3. **Work older than that is refused.** *Other choice:* running transactions and uploads are registered and hold the line
   back for as long as they live. Nothing running is then refused, but one forgotten transaction stops the clean-up, and
   every client must keep saying that it is alive.
4. **Every version is kept by default** (decided by the user, 23 December 2026), and an administrator sets a window when it
   suits the storage there is. *Put aside:* 7 days, which would have deleted history nobody had said could go.
5. **Snapshots are part of this work** (step 7), since months of every version cost terabytes on a busy system.
   *Other choice:* one window alone, and step 7 left for later.
6. **The retention is each partition's own**, kept with the data. *Other choice:* one for the system, simpler to state.
7. **A version's age counts from when it was replaced**, not from when it was committed, so any moment within the window can
   be gone back to. *Other choice:* from its commit, which loses the version in force at the window's start.
8. **`view_at` may fail with `Reclaimed`**, which ends the promise that every version stays readable. *Other choice:* none
   with this plan, but for `Keep::Forever`.
9. **An entry holds the computer's time**, and a clock set far forward can make versions expire early. The newest 100
   versions are kept whatever the clock says, and unfinished work can at worst be refused. *Other choice:* count only the time the system ran, which
   no clock can hurry, but "90 days" would then mean 90 days of running.
10. **A marker for each partition and a collector for each group, with files of their own.** *Other choices:* one sweeper for
    the system, simpler, and too slow past some 50 busy partitions; or the marking done by each partition's primary, which
    would be made again from every kept version at each change of primary.
11. **A file is rewritten at a quarter dead**, which can write three bytes for each one given back; step 5's gate decides.
    *Other choice:* at a half, which writes one at the most. With eight writers most files
    were between a tenth and a half dead with every version kept, and would stay as they are.
12. **The log's files are not cut.** *Other choice:* cut with the versions, which gives back 0.2% and loses the answer to a
    commit sent again.
13. **Rolling back is a plan of its own.** *Other choice:* added here as a last step, with the row ids settled first.
14. **Blocks no version ever used are cleared by default** (decided by the user, 23 December 2026), with the settings above:
    24 hours of protection, a pass an hour, files rewritten at a quarter dead. An operator can turn it off. *Put aside:*
    nothing deleted until told to.
15. **At least 100 versions and 10 snapshots are kept, whatever their age**, once a window is set. *Other choices:* another number; or a size, such as
    1 GB of old versions, which bounds the disk and not the number.
16. **Groups are built now, with one by default.** *Other choices:* none, so that any partition that is away stops all
    clean-up, and files already shared stay so; or files for each partition alone, the simplest to clean up, with many small
    files where there are many quiet partitions.

## Implementation notes

### A review before the build (23 December 2026)

It recommends all sixteen assumptions as written. Its points, each checked against the code:

| Point | What became of it |
| --- | --- |
| An expired upload would be `Expired` at every try | Section 3: `UploadExpired`, from `adopt` |
| No entry each hour where the line stands still | Section 3, for a group nobody writes to. A quiet partition in a busy group still needs them |
| `at_least` at 0 | Section 4 |
| The clock read once, then `Instant` | Section 4 |
| Stamps with a clock far ahead | Section 4: the time is capped. `now.0 << 20` wraps without a word today |
| A lost block in an open view taken for `Reclaimed` | Section 4: the view asks first |
| Little cost to short runs | Section 5. Looking at it showed a gap: by running time alone, short runs would never have given space back |
| Assumptions 4 and 14 together delete history older than 7 days with nobody asking | The user decided against it: every version is kept until a window is set (section 4) |

### A second review (23 December 2026)

Of the plan with the user's defaults in it. It recommends all sixteen assumptions again. Its four points, checked against
the code:

| Point | What became of it |
| --- | --- |
| A block's age starts again with its server (`opened_at`), so short runs never seal it | Section 3: the lookup service journals the time and starts the seals |
| The administrator's retention for later partitions against the config's | Section 4: the journal's wins |
| No daily pass where no cut moves | Section 5, for the merge. The walk of the newest version stays: it is a check, and the hourly pass deletes by default |
| The clock capped where it is read, not in `now` | Section 4 |

### Step 1: what the records hold (23 December 2026)

**Built:** the entry's time, line and cut; the clock; `version_at`; the groups with their three guards.

**The clock.** `LocalNetwork` reads the computer's clock once, when it is made, and goes on from there with an `Instant`. The
start is capped at 2^43 ms, in the year 2248, because a time is shifted left by up to 20 bits to make a request id. The
simulator starts at 1 January 2026. Both recorded runs of the simulator came out as before.

**The entry** takes 65 bytes in a log record, 69 in `<id>.old` and 80 in memory. A primary's entry repeats the line and the
cut of the one before, and its time is never before that one's. `version_at` finds an entry by a binary search.

**Groups** are numbered from 1. Group 0 (`NO_GROUP`) is for blocks written for no partition.

- A partition's group, and its group's line as it was created, are in `PartitionMeta`, so the journal, the log's first
  record, `Promise`, `Appoint` and the reshape all carry them.
- An open block's file holds its group. Two kinds of file do not know theirs. A file made by a freeze takes no writes. A
  file torn while it was created takes the group of the first client that names one. If it refused every client, the pool
  would keep a block that nobody can write to.
- `PartitionClient::commit` takes what the block client wrote (`Written`): the group, which the primary checks, and the oldest
  block, which it does not check before step 3.
- The oldest block is the lowest one that *stored* something. A pooled client may try a block that was sealed long ago, and
  move on from it. Its commit must not be `Expired` for that.

**A gap in the plan, and where its work goes.** No step names the lookup service's side of section 3. The journal's records
hold the times from this step on. Picking the line, writing its entries and starting seals by age come in step 2, since
the markers' periods are the versions between two lines. Step 3 is then what refuses a commit or an upload.

**A commit for another group** is `CommitRejection::WrongGroup`, which only a fault in the code can cause. The SQL server
answers it with its `CommitRefused`, so the protocol did not change.

**Deliberate breaks**, each caught: one open block for all groups in the client; that with the block servers' guard off
(four tests); the primary's guard off; a worker told no group.

### Step 2: the sweeper, only reporting (23 December 2026)

**Built:** seals by age and the line in the lookup service (`lookup/line.rs`), the walk that finds links
(`btree/links.rs`), the markers and the collector (`src/reclaim/`), `Engine::space`, and `admin space`.

**Where the build departs from the plan:**

| Plan | Built | Why |
| --- | --- | --- |
| A block is unfinished for a time counted from the start of its seal | Counted from the first server that says it is frozen | A block takes writes until then. A seal can start long before, for example with every block server down |
| `RequestSeal` goes | Block servers no longer send it. Tests and the load tool still do | About thirty tests seal a block at a chosen moment with it |
| A new line whenever the lowest block has moved | Only when the line passes a further block of the group | Otherwise a quiet group whose next block has a higher id would get an entry that says nothing new |
| Link files hold ids | They hold ids and lengths, 20 bytes a link | The bytes in use of a block can be added up without asking a block server |
| The collector asks for the group's line, then joins | It lists the group's partitions after it has read the line | A partition made between the two would be missed. One made after the line starts with it |
| Jobs of a marker are short | About 2 seconds, but one version is never divided, and neither is the check | A version is walked in one piece. For a partition of a terabyte the check keeps its marker busy for long. Step 6's gate measures it |
| Periods more than a week old are joined into days | Not yet: one file for each period with links in it | It is the daily pass's work, step 6 |

**A fault the check found in the build.** A marker that was stopped and started again dropped some of its files. They had been
written part way through a version, and were taken for ones of the period before. The daily check of the newest version
named the missing block in the first test that restarted a marker.

**Tests.** The report is compared to the byte with a full walk of every version, for three partitions in two groups, with
uploads that were never stored. The sweeper is stopped and started in between, and once loses all its files. The same runs
with lost messages and crashing services. The model test with faults has two groups and lines half a second behind, and
checks that no line was above a block when a write to it began.

**The gate's numbers** (23 December 2026, the laptop server). The load tool's `commits` ran with and without the sweeper in
turn, three copies of everything, syncing on. The bar was: it keeps up, and commits are at most 5% slower.

| Clients / partitions | Runs | Commits a second without | With | Median difference of the pairs |
| --- | --- | --- | --- | --- |
| 1 / 1, a look every second | 8 pairs of 4 s | 157.8 | 165.1 | 3.5% faster |
| 4 / 1, a look every second | 8 pairs of 4 s | 133.3 | 133.1 | 0.9% slower |
| 4 / 4, a look every second | 8 pairs of 4 s | 287.8 | 287.4 | 0.2% faster |
| 1 / 1, a look every minute | 2 pairs of 130 s | 133.3 and 141.9 | 140.2 and 137.9 | within the runs' own spread |

- The two middle columns are medians. Pairs of one kind differ by up to 10% either way. One pair had a disk stall in the run without
  the sweeper.
- **It keeps up.** With a look every second it was at most 174 versions behind when the clients stopped, about a second of
  commits. It then looked at 4,700 to 10,000 versions a second, over 16 times what the clients commit.
- **A larger tree**, on the development PC alone: 5,000 commits of one row at random keys among 100,000 took 1.0 s to look at,
  the sums and the check included. The links took 161 bytes a commit.
- **Not measured:** a tree much larger than the marker's 16 MiB cache of blocks, where the branches of the older version
  have to be read from the block servers again.

**Deliberate breaks** of step 2, each caught: a block counted as closed at the start of its seal; the line's entry answered
before it is committed; the line not read back from the journal; a group added up though a partition lacks its line. The last
one passed all tests at first, and has a test of its own since. A walk that takes blocks of one size for the same is
caught too.
