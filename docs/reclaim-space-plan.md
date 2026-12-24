# Reclaiming space: implementation plan

Before this plan, nothing the block servers stored was ever deleted. It deletes what no kept version of a partition uses and no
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

**Status:** written on 23 December 2026 against `05cafeb`. **All eight steps are built** (24 December 2026).
The user accepted the gates of steps 2, 5, 6 and 7 as built. The user confirmed all sixteen [assumptions](#assumptions) on
23 December 2026, after two reviews whose points are folded in ([Implementation notes](#implementation-notes)). Decided by the user: **every version is kept by default**,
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
    /// Past that, the version at each multiple of `every`, in UTC, for `keep`.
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
are joined into one for each day. A cut then falls between days there, on the side that keeps more. **A snapshot is held as what it uses and the next newer kept version does not**, since a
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

**The user accepted the gate as built** (23 December 2026).

**Deliberate breaks** of step 2, each caught: a block counted as closed at the start of its seal; the line's entry answered
before it is committed; the line not read back from the journal; a group added up though a partition lacks its line. The last
one passed all tests at first, and has a test of its own since. A walk that takes blocks of one size for the same is
caught too.

### Step 3: the line (23 December 2026)

**Built:** `CommitRejection::Expired`, `Error::UploadExpired`, the worker's oldest block in its verdict, the line in `Head`, and
the two errors in the SQL server, its protocol, its vectors and the JavaScript library.

**What the build settled:**

| Question | Answer |
| --- | --- |
| Which line a commit is checked against | The one of the last committed entry. An entry not committed yet would refuse a commit before `Head` gives that line, and a commit loop could use up its attempts on an expired upload |
| When it is checked again | Just before the job is sent to the worker. The line cannot move while a commit is evaluated |
| A merged tree whose blocks are below the line | `Unavailable`, and not `Expired`: the client's blocks are safe, and the same commit sent again is merged into new ones |
| How a client learns the line | `Message::Head` carries it. `PartitionClient::head_and_line` returns it beside the `Head`, which stays an index and a root |
| When `tables` finds an expired upload | Before the write's first edit, with `Tx::check_upload`. The transaction stays usable, as after any other refused statement |
| The server's codes | `Expired` is 406, with **retry**. `UploadExpired` is 340, without. A library that runs a transaction again by that flag needed no change to its loop |

**Tests.** The races of section 8 are driven by hand in `partition_tests/by_hand.rs`. The partition's model test with faults has a
line 50 ms behind its clients. About half its rejected commits are `Expired`, and every entry is checked to be of a commit that wrote nothing
below the line before it. `engine/tests/expiry.rs` has a transaction that wrote early, a commit resumed late and an upload that expires.
The server's test runs the last one over a socket.

**Deliberate breaks** of step 3, each caught: the check on arrival left out; the check before the job left out; the check made before the
search of the log; the line taken from the primary's memory alone; an upload's oldest block left out; the oldest block taken from the last
flush alone; the worker's oldest block ignored; an expired upload found only after the row's first edit; `adopt` that keeps no error for
the commit. The first of them passed all tests until a test sent a commit while another was being evaluated.

**A JavaScript test file failed once**, in the first run after a build of the server, as in step 2. This time it was
`test/server/large`. Node named no test and printed no error for it, and it passed in the 13 runs after. The cause is not known. A second report that
holds each file's exit code is needed to go further (`--test-reporter=tap`).

### Step 4: rewriting and deleting (23 December 2026)

**Built:** `Message::Rewrite`, its answer `RewriteEnded`, `Dropped`, `Record::Freed`, `lookup/rewrite.rs`, `block_server/rewrite.rs`,
the disk worker's job, and the reshape of a system stopped during a rewrite. Nothing sends `Rewrite` but the tests.

**What the build settled:**

| Question | Answer |
| --- | --- |
| Who checks that a block may be touched | The lookup service, from its own records: sealed in the version named, of a group, below the line, and every partition of the group has reported that line as committed |
| When a rewrite may start | While every server of the set is alive and holds the file. So it waits while a server is away. A deletion does not wait |
| A server that answers with a file it was not asked about | Its file is not taken. The first seal of a block may be decided from incomplete lists, so not every sealed file holds all that is live. The server copies the version on record |
| An answer that is lost | The server remembers its last rewrite, and gives the answer again |
| How a freed id is known | Every id below the next one was once a block, so one with no block in the journal was freed. Nothing more is kept in memory |
| How a deletion ends | A server answers `Dropped` once its files are gone. Until then it is told again every `retry_interval`, or when it registers |
| Where the rate is kept | In the lookup service (`LookupConfig::rewrite_rate`, 16 MiB a second for now). A job that waited on a server would look like a silent server |
| What a reshape copies if no server has the version on record | The open files if together they are complete, and otherwise the longest sound sealed file, which the target's journal then names |

**Departures from section 6:** the plan has a lost new file replaced through the seal protocol. That is so, and the same path serves the
single shape when the journal has not heard of a new file. A rewrite of a block with a server away was to be possible, and is not, because
fewer old files would then be left to go back to.

**Tests.** `cluster_tests/rewrite.rs` has section 8's list. The two model tests of the block services give up keys and
have blocks rewritten and freed under faults and crashes, some 240 rewrites and 50 deletions. After each round every key that is left reads back from
every server, and at the end no server has a file of a freed block.

**Deliberate breaks**, 25 in all, each of which a test now catches:

| Area | What was broken |
| --- | --- |
| What may be touched | The line not asked; the partitions not asked for it; a block of no group allowed; a rewrite started though a server lacks the file |
| Answers | A late one adopted; the version it is about ignored; one to an earlier run of the service taken; a missing id tried on another server; the last rewrite forgotten |
| Deletions | The files dropped before the journal says so; a freed block kept when its server registers; the request not repeated; confirmed with files left |
| Order on a server | A freeze, a copy, a deletion or a registration that leaves a rewrite running; two rewrites at once; no pace between them |
| Files | The old file's checksum not compared; missing ids ignored; the new name not made durable |
| Reshape | The recorded version kept though no server has it; the shorter of two files taken; an incomplete open file preferred to a sound sealed one |

Two of them got through at first, and a test was added for each: the version of an answer ignored, and two rewrites at once on a server.

**Checked:** 1,936 tests of the two crates, 90 of the server and 134 of the JavaScript library pass.

### Step 5: clearing unused blocks (23 December 2026)

**Built:** the clearing pass (`reclaim/collector/clear.rs`), the settings `clear`, `rewrite_at` and `rewrite_rate`, the line "given back so far" of
`admin space`, and the load tool's scenario `clearing`.

**The user accepted the gate** (23 December 2026): `rewrite_at` at 25% and `rewrite_rate` at 16 MiB a second, clearing on by default, and
a command that starts a stopped group again.

**The restart of a stopped group:** `admin space DIR --restart GROUP`, or `Engine::restart_group` in a running system. The markers forget the
group's partitions, and then the group's file is written anew, so a system that ends in between still has the group stopped. The links are
found again from every version, and the newest versions are checked before anything is cleared. A file that lacks something in use is no
matter of that check: the group stops again when the clearing pass gets to that file, which is left as it is. The count of what was given back goes on.

**The gate's numbers** (the laptop server, three copies of everything, syncing on). Eight writers and two readers ran on a table of
100,000 rows for 30 s. Blocks were protected for 10 s in place of 24 hours, so they were cleared at the rate at which they were written. The
settings ran in turn. In four runs, one of each setting of the first round of measurements, the disk stood still for 5 to 9 s. They gave 53 to 62 commits a second and are left out.

| | No sweeper | Only reporting | Cleared at 50% | Cleared at 25% | At 25%, 2 MiB a second |
| --- | --- | --- | --- | --- | --- |
| Runs | 6 | 6 | 3 | 6 | 3 |
| Commits a second, mean | 78.6 | 74.6 | 77.7 | 76.0 | 75.6 |
| The same, lowest and highest | 74 to 83 | 74 to 75 | 75 to 83 | 73 to 79 | 74 to 79 |
| Median commit | 96 to 98 ms | 95 to 97 ms | 95 to 97 ms | 94 to 98 ms | 95 to 98 ms |
| 99% of commits within | 160 to 242 ms | 239 to 270 ms | 168 to 246 ms | 230 to 271 ms | 237 to 246 ms |
| Median read of a row | 80 to 100 µs | 88 to 106 µs | 80 to 106 µs | 80 to 98 µs | 80 to 97 µs |
| Written to the disk for each commit | 0.27 to 0.29 MiB | 0.27 to 0.29 MiB | 0.27 to 0.29 MiB | 0.34 to 0.36 MiB | 0.35 to 0.36 MiB |
| Unused at the end, of each copy | not known | 83 to 87 MiB | 40 to 41 MiB | 2 to 4 MiB | 2 to 4 MiB |
| Block files at the end, three copies | 555 to 565 MiB | 528 to 556 MiB | 415 to 421 MiB | 298 to 305 MiB | 297 to 304 MiB |

- **Commits:** clearing cost nothing over a sweeper that only reports. Runs with a sweeper had 1 to 5% fewer commits a second than runs without one.
  Runs without one also differed by 11% among themselves, so the numbers do not settle how much of that is the sweeper.
- **Slow commits:** half of the runs without a sweeper had 99% of their commits done in some 160 ms. Every run cleared at 25% took 230 ms or more.
- **Reads:** no difference. The readers find most of what they read in the client's cache, so this says little of reads from the servers.
- **Space:** at 25% nearly all of what no version uses came back, and the block files took 46% less. At 50% about half came back.
- **Writing:** at 25% the disk took about a quarter more for each commit, some 1 byte written for each byte given back.
- **The rate:** 2 MiB a second for each server was enough here, so 16 was never the limit. The writers add some 3.5 MiB a second to each copy.
- **What the runs do not show:** the sweeper looked and added up every 2.5 s. By default it looks once a minute and adds up once an hour, so its cost
  is overstated. A table much larger than the marker's cache was not measured.

**What the build settled:**

| Question | Answer |
| --- | --- |
| Which ids to keep | The markers are asked for each block just before its rewrite. The sums only say which blocks are worth it |
| A marker that lost its files | Its answer names the line it has looked up to. If that is below the group's, the group waits |
| A long clean-up | A pass takes `look_every` at the most. The markers then look at the new versions, and the next pass follows at once |
| Blocks that cannot be cleared | They are named in the report, and go last in the next pass |
| A block that lacks something in use | The group is stopped, as by a failed check |
| Turning it off | `clear` is a setting that section 7 does not have. `enabled` turns the whole sweeper off, and the line with it |

**An overdue transaction** is refused as `Expired` at its commit. If it first reads back changes that it wrote more than
`unfinished_for` ago, and they are cleared, the read fails with the block store's `NotFound`, which a loop does not run again. The client guide says
so. Step 6 has to tell a missing block of an old version from a fault, for `Reclaimed`, and can treat this case with it.

**For step 6:** a question about one block opens only the files that can hold its links. Before that it opened all of the later ones, and took
0.2 s with 2,160 files, which is 90 days of hourly periods. It now takes 0.4 ms. The daily check still opens every file of a partition at once. A system that may
open 1,024 files cannot make it after some 40 days, and the group then waits. Joining old periods lifts that.

**Tests.** `reclaim/tests/collector.rs` runs the collector against services that the test plays. `reclaim/tests/clear.rs` has random work on two groups, with
and without faults and crashes: transactions and uploads left open, commits in doubt, merged commits, a server away. Every version is read
whole after each round, with an empty cache. Two sweepers at once are one of the cases, the second one with files of its own and slowed down. At the end the servers are measured anew, and hold below the lines exactly what the versions use.

Section 8 asks for a test for each row of section 2's table. The commit in doubt, the merged commits and the overdue transaction have one. The
other rows are met by the random work alone.

**Deliberate breaks**, 15 in all, each of which a test now catches: a partition left out of the used ids; only their first piece taken; the end
of the range included; the oldest links left out; the files that hold a block's links passed over; a marker without its files believed; blocks above the line cleared; an answer
dropped while the collector waits for another; the sums not lowered; refused blocks taken first again; a pass without an end; a pause after a pass cut short; a missing
id that does not stop the group; a stopped group cleared; clearing though it is off. Two got through at first, and their tests were made stricter. A stopped group is guarded twice, so that break took out both guards.

Seven more were made for the restart: a group that is not stopped restarted; the marker not told to forget, or keeping its files; the group's file
written first; the old checks still counted; the restart not kept when the next look is held up; the count started from 0.

### Step 6: the window and the cut (23 December 2026)

**Built:** `Retention` and its record in the lookup service's journal, `Partition::{set_retention, retention, kept}`, `Engine::{try_retention,
change_retention}`, the cut in the log, `PartitionError::Reclaimed`, the daily pass (`reclaim/collector/expire.rs`), the marker's base files and joined
periods (`reclaim/marker/files.rs`), `admin retention`, the SQL server's requests `GetSpace` and `Retention` with the codes `Reclaimed` (341) and
`WindowTooShort` (207), and the JavaScript library's `space`, `retention` and `setRetention`. Snapshots are left to step 7, so `Retention` has no field
for them yet.

**The user accepted the gate as built** (23 December 2026).

**The gate's numbers** (the laptop server). The load tool's `history` made 90 days of 100 commits an hour, 216,000 versions, on a table of 100,000 rows
and on one of a million. Then it set a window of 30 days. The system had one server of each kind and one writer, and syncing was off. The two runs went
side by side. Their files were mostly in the system's cache, so a disk that has to be read takes longer than this.

| Day | Pass, 100,000 rows | Read | `reclaim/` | Pass, 1,000,000 rows | Read | `reclaim/` |
| --- | --- | --- | --- | --- | --- | --- |
| 30 | 123 ms | 18.0 MiB | 14.5 MiB in 213 files | 164 ms | 23.5 MiB | 18.4 MiB in 213 files |
| 60 | 226 ms | 32.4 MiB | 28.6 MiB in 243 files | 292 ms | 41.4 MiB | 36.1 MiB in 243 files |
| 90 | 308 ms | 46.9 MiB | 42.9 MiB in 273 files | 403 ms | 59.4 MiB | 53.9 MiB in 274 files |
| 3 days with the window | 0.2 to 1.3 s | 19.5 MiB | 14.9 MiB in 215 files | 1.5 s | 34.1 MiB | 18.9 MiB in 216 files |

- **The pass reads the whole of `reclaim/`**, so it grows with the history. That is the daily check, which goes through every link. The links take some
  200 bytes a commit. By these numbers, 90 days of 10 commits a second would be some 16 GB, and the check would take two minutes from the cache and longer
  from a disk. That is worked out and not measured. The group clears nothing meanwhile, and commits and reports do not wait.
- **With a window, about a second of the pass** is the wait until the log holds the new cut.
- An hourly look took 7 to 17 ms. At most 13 files were open at once in the whole process.
- **The first clean-up:** the older versions could not be read after 0.8 s and 0.7 s. The space was back after 184 s and 281 s: 3.4 of 5.4 GiB, and 4.3 of
  6.6 GiB. That is the pace of `rewrite_rate`, 16 MiB a second.
- After a new line, `admin space` can say for one look that a block cannot be cleared now. The lookup service hears about a second late that the log
  holds the line.

A first run was thrown away. It took a look for over when the report was new, which is before the check, and so showed 3 MiB read where there were 47.

**What the build settled:**

| Question | Answer |
| --- | --- |
| Who moves the cut | The marker works it out, the collector asks the lookup service, and that sends it to the primary with the line. The lookup service refuses it if the retention has been set anew meanwhile |
| When a marker drops a version | Once it has read the cut in a committed entry. From then on no primary gives the version |
| Where a cut falls | On the entry that made the version, at the end of a period. A version can so stay about an hour longer than the window says |
| Which clock counts | The sweeper's `now`, against the times in the entries. It is not raised to the last entry's time. One entry from a clock years ahead would otherwise drop everything before it |
| The sums after a cut has moved | Counted again for every block up to the highest id that was dropped, before anything is cleared. The newest version is checked first |
| `RewriteEnd::Missing` with two sweepers | No fault while some partition's cut is above its marker's base: the other sweeper has cleared what this one still counts |
| Work that reads its own expired data | `Reclaimed` too. The transaction asks for the line as well as for the cut |
| How many files are open | A scan opens a file when its ids come up. The daily check needs about two at once, however many there are |
| A report from the SQL server | The last one made. A new look can take long, and a server that stops waits for its requests |

**A fault from step 3, found by the server's test.** A primary answered the lookup service only once its log held all it had been asked for. If a new
line is picked more often than the request is repeated, that is never so. The log had each line soon, and the lookup service never knew, so no block of
the group was given back. The default intervals, an hour and half a second, do not meet it. A primary now answers each time with what its log holds.

**Departures:** section 7 has the report on a running server made on request, and it is the last one instead. The lookup service does not journal a cut that it has
taken. The log holds it soon, and after a crash before that the sweeper asks again. (Step 7 changed this: the cut is journaled now.)

**Tests.** `reclaim/tests/retention.rs` reads every version soon after its commit, and again after each round through an empty cache. Each from the cut on
must be whole, and each before it must be `Reclaimed`. It runs beside random work, with faults and crashes, with two sweepers whose periods end at
different times, with a window set late and taken back, and over a simulated year. `reclaim/marker/files/tests.rs` leaves the marker's directory as a crash could
at each step of a new base and of a join. The primary's rules are driven by hand in `partition_tests/by_hand.rs`.

**Deliberate breaks**, 29 in all, each of which a test now catches:

- **What is kept:** every entry counted for `at_least`; the window left out; `at_least` left out; a cut from an old retention taken; the config set
  above the journal; a window that is too short taken; versions dropped with `clear` off.
- **The log and the primary:** later entries without the cut; a cut past the head taken; the base not checked on arrival, or not again in the queue;
  versions before the cut given; the worker told of roots before the cut; the lookup service answered only once the log holds everything.
- **Readers:** a view that never asks whether its version is gone, or that always says so; a transaction that never asks.
- **The marker's files:** old periods left at a start; the highest dropped id not told; a new marker started at the first version.
- **The collector:** the sums not counted again; no check before clearing; a dropped block taken for a fault; a new retention, or another sweeper's
  cut, left until the next day; a pass at each restart; blocks above the line cleared; a partition with no window left out when a block's used
  data is listed, or when the sums are made too.

Four got through at first. The check on arrival was hidden by the one in the queue, no test looked at what a worker is told, and two were hidden because the
tests make a pass every two seconds. Each has a test of its own now. A fifth was caught, but not by the test meant for it: in the test of an upload that
outlives its versions, no version had been dropped yet when the upload was stored again. The test now checks that they are gone.

### Step 7: snapshots (24 December 2026)

**Built:** `Retention::snapshots` and `Snapshots`, the list of snapshots in the lookup service's journal (`Record::CutMoved`), how the marker picks and
holds them (`reclaim/marker/snapshots.rs`), `Kept::snapshots`, reads of a snapshot by index and by time, `--snapshots` for `admin retention` and for
`magoidb-server admin ... retention`, the code `SnapshotsTooClose` (208), and `snapshots` and `keptSnapshots` in the JavaScript library.

**The gate's numbers** (the laptop server, the load tool's `history`, one server of each kind, one writer, syncing off, two runs side by side). The files were
mostly in the system's cache but where the table says otherwise.

**A year** of one commit every 90 seconds to 100,000 rows, with a window of 30 days. One system had no snapshots. The other kept one a day for 180 days
(`--snapshots 1d:180d:10`). The window covers the newest 30 of the 180 days, so the snapshots level off at 149:

| Days after the first clean-up | 1 | 90 | 150 | 240 | 330 |
| --- | --- | --- | --- | --- | --- |
| Snapshots | 5 | 94 | 149 | 149 | 149 |
| The daily pass, without snapshots | 1.2 s | 1.2 s | 1.2 s | 1.1 s | 1.2 s |
| and with | 1.2 s | 1.3 s | 1.4 s | 1.4 s | 1.4 s |
| Read by the pass, without snapshots | 7.9 MiB | 8.0 MiB | 8.0 MiB | 8.7 MiB | 8.8 MiB |
| and with | 8.5 MiB | 17.3 MiB | 24.4 MiB | 27.1 MiB | 32.1 MiB |
| `reclaim/`, without snapshots | 5.9 MiB, 194 files | 5.8 MiB, 194 | 5.8 MiB, 194 | 6.0 MiB, 194 | 6.0 MiB, 194 |
| and with | 6.0 MiB, 199 files | 8.2 MiB, 288 | 9.7 MiB, 343 | 10.2 MiB, 343 | 10.9 MiB, 343 |

At the end the newest version used 23 MiB. Older versions used 0.8 GiB without snapshots and 1.5 GiB with them.

**The time to start** after that year. The first look is counted from the start, and the look an hour later by itself:

| | Without snapshots | With 149 |
| --- | --- | --- |
| In the cache: started | 144 ms | 136 ms |
| The first look was over | 150 ms | 148 ms |
| The look an hour later took | 7 ms | 9 ms |
| Nothing cached: started | 1.0 s | 3.1 s |
| The first look was over | 1.0 s | 3.2 s |
| The look an hour later took | 4 ms | 12 ms |

- **The sweeper adds at most 0.1 s to a start.** The rest of the 3.1 s passes before its first look. The system with snapshots had 5,946 block files
  and the other had 3,488. Each start was measured once, and what the time went to was not traced.
- **The pass reads the snapshots' files several times over.** The collector asks for what is used in pieces of 16,384 blocks, and each piece reads at least
  a page of every file that reaches into it. These reads come from the system's cache, so they add little time here. They grow with the number of
  snapshots times the size of the data (`docs/remaining_work.md`).

**The first clean-up of 90 days** of 100 commits an hour, with a window of 30 days, as in step 6. Now 60 days before the window become a snapshot each,
all at once:

| | 100,000 rows, step 6 | with snapshots | 1,000,000 rows, step 6 | with snapshots |
| --- | --- | --- | --- | --- |
| Older versions cannot be read after | 0.75 s | 0.75 s | 0.65 s | 0.66 s |
| The sums are right again after | 0.8 s | 1.6 s | 0.9 s | 3.9 s |
| The space is back after | 184 s | 230 s | 281 s | 292 s |
| Used by older versions then | 1.9 GiB | 2.2 GiB | 2.2 GiB | 3.1 GiB |
| Files in `reclaim/` | 215 | 253 | 216 | 253 |

- **A snapshot costs one file and one walk of what differs from the next version.** Of these, one a day held some 5 MiB on the small table and 15 MiB on the large one.
- **A snapshot an hour**, 2,112 of them at once: the daily pass grew from 1.1 s to 1.5 s, a second of which is the wait for the log. `reclaim/` was 2.5 MiB
  in 2,161 files. The first look after a start took 0.3 s, and 1.5 s with nothing cached.
- At most 14 files were open at once in the whole process.
- The first, the middle and the last snapshot of each run were read whole at the end.

**What the build settled:**

| Question | Answer |
| --- | --- |
| Which version is a snapshot | The one that was the newest at a multiple of `every` since 1970, in UTC. With a day, that is each midnight. Two sweepers pick the same ones, and a stop of some days leaves no gap |
| Who has the list | The lookup service's journal alone. The marker proposes, and what counts as used goes by the list |
| What can become a snapshot | A version between the last cut and the new one. Everything before the last cut was decided on then, and its blocks may be gone |
| When a marker may say what is used | Once it has compared its files with the list and made those that are missing. It does so at each start and at each new cut |
| How a reader learns of a snapshot | The primary answers `Reclaimed` with the root. The client then asks the lookup service whether a snapshot has it |
| A window taken back | With `forever` nothing is dropped any more, snapshots included |
| How close snapshots can be | An hour (`LookupConfig::closest_snapshots`), since a cut falls between the hourly lines. A partition keeps 10,000 at most, so that the list fits in a message |

**Departures from sections 4 and 5:**

- **The chain goes backwards.** The plan held a snapshot as its links against the one *before* it. It is now what the snapshot uses and the *next newer*
  kept version does not. The oldest snapshot is the one that goes, and then one file is removed and no other changes. In the other direction the next
  snapshot would have to be walked whole each day. The price is that the newest snapshot's file is made again when the cut moves, by one walk of what differs.
- **The cut is journaled** by the lookup service, together with the snapshots, before it goes to the log.
- **A rule with moments further apart does not thin** the snapshots there are. They go as they grow too old.
- **The daily check walks the newest version alone**, as before, and no snapshot (`docs/remaining_work.md`).

**A fault that the tests found:** the marker sorts what a version uses in files of its own. It now has two such lists at once, that of the new base and that
of a snapshot, and both used the same file names. Each list has its own now.

**Tests.** `reclaim/tests/snapshots.rs` runs random work with snapshots, with faults, with two sweepers, with lost and damaged files, and over a simulated year.
Every version is read soon after its commit and again after each round, and one that a snapshot holds must be whole. The snapshots are compared with the
log: each is the version of some moment, and each moment has its version. At the end a full walk finds exactly what is stored. `marker/files/tests.rs` leaves the
directory as a crash could at each step of a change to the chain. `lookup/tests/retention.rs` has the rules of the list, and `local.rs` a reshape.

**Deliberate breaks**, 16 in all, each of which a test now catches:

- **The marker's files:** a start that does not compare the snapshots with the list; the newest snapshot's file not made again with a new base; the chain
  taken as it lies after a crash; the chain left out of what is used; the ids of removed files not told; two sorted lists in the same files.
- **What is picked:** any entry with the root taken for the snapshot; one moment left out; the version of the first moment dropped; `at_least` not looked at in a
  first clean-up; snapshots dropped where every version is kept.
- **The lookup service:** any version taken as a snapshot; snapshots too close taken.
- **Readers and the collector:** an open view that takes a snapshot for gone; the sums not counted again after a snapshot was dropped; a block cleared by another
  sweeper after it dropped a snapshot taken for a fault.

Two got through at first, the last of these and that of `at_least`. Each has a test now.

**The user accepted the gate as built** (24 December 2026).

### Step 8: documents and tidy-up (24 December 2026)

Steps 3 to 7 had changed the documents of their areas as they went. This step read every living document and the comments of
the code for what was left.

**Corrected:**

- **The client guide** said in three places that the blocks of a dropped upload or a rejected commit stay on the disk. They are given
  back after `unfinished_for`. The guide now also says that an old version cannot be made the head again.
- **The README of the project** said that space is never given back and that every version stays readable for ever.
- **The operator's document** now says that no command goes back to an old version.
- **The rules files** no longer call this plan partly built, and `client-guide.md` says which changes to the sweeper reach the guide.
- **`docs/remaining_work.md`** has what section 10 leaves, which was only here before. `AGENTS.md` lists no unbuilt plan any more.

The JavaScript library's README, the protocol and the SQL server's document needed no change.

**Two tests of section 8 were missing**, and are built:

- `reclaim/tests/short_runs.rs` has a system that runs for two minutes a day, at the default intervals. Its blocks are sealed, its unused
  space comes back and its old versions go.
- `lookup/tests/line.rs` has a group that nobody writes to, which gets no more lines.

**Deliberate breaks**, three, each caught: a line picked whether it passes a block or not; the time between two lines counted from the start of the
system; the time of the last pass counted from there too.

### After a review of all steps (24 December 2026)

The user had the finished work reviewed. Every finding was checked against the code, and all of them held.

**A fault that lost snapshots.** `Marker::pick` worked out which snapshots go from the marker's own base. The base can be behind the cut
that the lookup service has: the sweeper stopped between moving the cut and taking it up, or another sweeper moved it. If the retention was then
made longer, so that no new cut was due, the marker took the time of its old base for that of the cut. It dropped every snapshot but the
`at_least` newest, for good. A test did just that and lost all eight snapshots. The marker now starts from the lookup service's cut, and refuses to
answer if it has not looked at the version there yet. What `try_retention` says of such a partition is right now too.

**Smaller faults, each fixed:**

- **The JavaScript library** gave 1 January 1970 for `since` where no version had been dropped. It gives `null` now, and the protocol's document says
  what the 0 means. The test vector had another time than the server sends.
- **The blocks to count again** after a cut could be too few, if the marker had also gone further on in a step the collector had not seen. Unused space
  then came back later than it could. The review named one way to this, a marker that starts again at another sweeper's cut. A sweeper that stops
  between a new base and the count was another.
- **Two sweepers** could together add more than the 10,000 snapshots of a partition. The lookup service keeps to the limit itself now.
- **A search for snapshots** that the end of the system cuts short gives an error, and no longer a part of the list.
- **`admin retention`** shows a rule that is saved while every version is kept, says that versions go only if some do, and refuses an option given
  twice.
- **Documents:** how old the server's report can be, the errors of a retention in the client guide, the scenario `history` in the load tool's rules, and
  the entry on listing databases in `docs/remaining_work.md`.

**Deliberate breaks**, six, each caught: the base taken in place of the cut; an answer given before the cut was looked at; the reach of the last step taken
wherever the marker is; a step before it not noticed; no limit in the lookup service; `since` given where nothing was dropped. The search that is cut
short has no test, because a marker that is being stopped sends no answer.
