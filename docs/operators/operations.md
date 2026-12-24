# Operator Guide: Shapes, Backups, and Reshaping

This guide is for operators of a system created with `Engine::local` or `magoidb-server`: choosing its size, backing it up, changing its size, and dealing with damage.

| File | What it covers |
| --- | --- |
| `operations.md` (this file) | System shapes, files on disk, backup and restore, reshaping, error messages, damage and repair |
| [`sql-server.md`](sql-server.md) | Running `magoidb-server`: profiles, databases, TLS, shutdown, and limits |

Application code is covered by the [client guide](../client/introduction.md), which leaves replication and backups to this one.

The `admin` commands and their output below were run as written on 21 December 2026. The damage results in section 6 and the measurements in section 7 are from November 2026.

**The `admin` tool.** `cargo build --release` builds it as `target/release/admin`. You can also run it with `cargo run --release --bin admin -- ...`. It exits with `0` on success, `1` on failure, and `2` for a command line it does not understand.

## 1. Shapes

A system's *shape* is four counts: block servers, partition servers, copies of each block, and members of each partition. In code it is `magoidb::engine::Shape`, and `LocalConfig::shape()` returns the shape of a config.

| Shape | Config | Layout |
| --- | --- | --- |
| Default | `LocalConfig::default()` | Three block servers and three partition servers. Every block and every partition is on all three. |
| Single | `LocalConfig::single()` | One block server and one partition server. One copy of each block, one member per partition. |

Both shapes are *whole*: every server of a kind holds everything of that kind. A shape such as five block servers with three copies of each block is not whole. `Engine::local` runs it, but it cannot be reshaped (section 7).

Every shape runs the same three kinds of service (lookup, block, and partition), each server on its own thread in one process, and offers the same client API.

### Choosing a shape

| | Single | Three of each |
| --- | --- | --- |
| **Commit cost** | Waits for no other server | Waits for every copy of a block write and a majority of the partition's members |
| **Threads and disk** | Fewest threads, one copy of the data | More threads, three copies of the data |
| **Power loss** | Acknowledged commits survive | Acknowledged commits survive |
| **A damaged block file** | Its data is lost unless you have a backup (section 6) | Repaired from another server's copy |
| **A partition server stops** | The system stops working until the process is restarted | The other two elect a primary and commits continue |
| **A block server stops** | The system stops working until the process is restarted | **Writes stop** until it returns; reads continue from the other copies |
| **The disk is lost** | Everything is lost | Everything is lost: all copies are on the same disk |

- **Why losing one block server stops writes:** in a whole shape every block is placed on every block server, and a write needs all of its block's servers.
- **How a stopped service appears to clients:** a failed sync, a full disk, or a panic stops a service. Clients see timeouts (`Unavailable`, or a commit in doubt), not the service's own error.
- **Heartbeats in the single shape:** `LocalConfig::single()` sets the lookup service's `heartbeat_timeout` to about 136 years. No other server could take over, and a false alarm (a stalled disk, a debugger, a sleeping machine) would seal every open block early.

## 2. Starting, stopping, and files

A system starts with `Engine::local(dir, config)` and stops when its last handle is dropped. While it runs it holds a lock on `dir/magoi.lock`, so a second start fails:

```text
data is in use by another system
```

### The shape rule

The first start in a directory records the config's shape in `dir/magoi.shape`. Every later start must use the same four counts. Any other shape, even one with more servers, is refused with `InvalidInput` before any service starts:

```text
data3 was made as a system of 3 block servers, 3 partition servers, 3 copies of each block
and 3 members for each partition, and the config asks for 1 block server, 1 partition server,
1 copy of each block and 1 member for each partition: start it with the shape it was made
with, or reshape it (docs/operators/operations.md)
```

Two other cases are refused with `InvalidData`:

- The shape file is damaged.
- The directory has a `lookup` subdirectory but no shape file. It is the target of a reshape that did not finish (section 4), or a system made before shape files existed.

The only way to change a system's shape is to stop it and reshape it into a new directory (section 4). `magoidb-server` and the `sql` shell read the recorded shape and open the system with it.

### Files in a system's directory

| Path | Contents |
| --- | --- |
| `magoi.lock` | The lock held while the system runs |
| `magoi.shape` | The recorded shape |
| `lookup/` | The lookup service's journal, `lookup.journal` |
| `block-0`, `block-1`, ... | One directory per block server |
| `partition-0`, `partition-1`, ... | One directory per partition server |
| `reclaim/` | What the sweeper has found out about the use of space (section 8). It can be deleted while the system is stopped, and is made again. |

In a **block server's** directory:

| File | Contents |
| --- | --- |
| `<block id>.open`, `<block id>.sealed` | A block still being written, and a finished block |
| `existing_below` | The server's own bookkeeping |
| `.corrupt` | A sealed file found damaged and set aside (section 6) |
| `.build`, `.fetch` | A sealed file part way through being written. The server deletes it on its next start. Stopping a system does not wait for the disk worker, so one may still be growing just after a stop in the same process. |

In a **partition server's** directory:

| File | Contents |
| --- | --- |
| `<partition id>.log` | The partition's recent commit log entries |
| `<partition id>.old` | Older entries, 69 bytes each. It appears once the log has held 16,384 entries, takes all but the latest 8,192 or so, and only ever grows. |
| `<partition id>.tmp` | A log part way through being created or rewritten. The server deletes it or puts it in place on its next start. |

Always copy a partition's `.log`, `.old`, and `.tmp` files together. A `.log` without its `.old` stops the partition server from starting.

## 3. Backup and restore

### Back up

**Stop the system first.** Then use either method:

- **A checked copy (recommended):** reshape to the same shape.

  ```text
  $ admin reshape data backup --servers 1
  from: 1 block server, 1 partition server, 1 copy of each block and 1 member for each partition
  to:   1 block server, 1 partition server, 1 copy of each block and 1 member for each partition
  copied 0 sealed blocks and 2 open ones, and 1 partitions (5 log entries); 2639 bytes written
  left behind: nothing
  ```

  This checks everything it copies, and fails if there is a block it cannot copy (section 5). Use `--servers 3` for a system of the default shape. `backup` must not exist, or must be empty. The result is a complete system that starts with the same config.

- **A plain copy** of the whole directory with any tool. Nothing is checked.

### Restore

With the system stopped, move its directory aside and put the backup in its place, or start the system from the backup's directory. Everything committed after the backup is lost.

## 4. Changing the shape

A reshape reads a stopped system and writes a new one in another directory. The source is not changed. You need enough disk space for both at once.

### Procedure

This example promotes a single system in `data` to three of each.

1. **Stop** the system by dropping every handle or ending the process.

2. **Check** what the directory records. This changes nothing and is safe while the system runs.

   ```text
   $ admin shape data
   shape: 1 block server, 1 partition server, 1 copy of each block and 1 member for each partition
   whole: yes
   journal: 2 blocks, 1 partitions, fits the shape
   ```

3. **Reshape** into a new directory.

   ```text
   $ admin reshape data data3 --servers 3
   from: 1 block server, 1 partition server, 1 copy of each block and 1 member for each partition
   to:   3 block servers, 3 partition servers, 3 copies of each block and 3 members for each partition
   copied 0 sealed blocks and 2 open ones, and 1 partitions (5 log entries); 7245 bytes written
   left behind: nothing
   ```

   To use a different number of each kind, replace `--servers N` with `--block-servers B --partition-servers P`.

4. **Start** the new system with the matching config. For three of each, that is `LocalConfig::default()` with your application's registry and settings. `magoidb-server` needs no change except the directory.

5. **Verify** it: read the data that matters and make a commit. `admin shape data3` should say the journal fits the shape. Each partition's head has the same root as before, with its index one higher (electing a primary adds an empty entry). Every older version still reads the same.

6. **Keep the source** until the new system has run well, then delete it.

### Demoting to a single system

The steps are the same with a smaller shape. Start the result with `LocalConfig::single()` and your application's registry and settings. It keeps one copy of everything, with the trade-offs in section 1.

```text
$ admin reshape data3 data1 --servers 1
from: 3 block servers, 3 partition servers, 3 copies of each block and 3 members for each partition
to:   1 block server, 1 partition server, 1 copy of each block and 1 member for each partition
copied 0 sealed blocks and 2 open ones, and 1 partitions (6 log entries); 2924 bytes written
left behind: nothing
```

### What is copied

- **Blocks:** each block's sealed file if a sound one exists, otherwise everything held by any server's open file. Deleted blocks are skipped.
- **Partitions:** the most advanced log among the members, with its old entries, all of them checked. At least a majority of the members must have a sound log. The exception is a partition that never had a primary: it has no entries, and gets a new log if it needs one.
- **The lookup journal:** rewritten to name the new servers. Each partition elects a new primary when the new system starts.

`left behind` lists source files that were not copied, such as `.corrupt` files, partially written files, and stale copies of blocks deleted while their server was offline.

### If a reshape stops part way

The source is untouched. The target has no shape file, so neither `Engine::local` nor another reshape accepts it. Delete the target and run the reshape again.

## 5. Error messages

Library callers get the same text from `magoidb::engine::reshape` and `magoidb::engine::shape_of` as an `Error::Io`.

**Refused before anything is written:**

| Message | Cause | What to do |
| --- | --- | --- |
| `data is in use by another system` | The source is running. | Stop it first. |
| `data1 exists and is not empty` | The target directory holds something. | Choose a new directory, or delete a target left by an unfinished reshape. |
| `give --servers, or both --block-servers and --partition-servers` | The command line does not name a whole shape. | Use one of the two forms. |
| `... has no shape file: it holds no system, or one whose reshape did not finish` | Not a system's directory, an unfinished target, or a system made before shape files. `admin shape` says only `... has no shape file`. | Point at the system's directory. |
| `.../magoi.shape is damaged` | The shape file fails its checksum. | Restore the shape file or the directory from a backup. |
| `... is a system of ..., which is not a whole shape` | The source has fewer copies or members than servers. | It cannot be reshaped today (section 7). |
| `.../lookup.journal is missing, and ... holds files: the journal was lost` | The lookup journal is gone but the servers hold data. | Restore a backup. |
| `the journal in ... does not fit its shape` | The shape file was replaced by hand, or the system was started with another shape before shape files. | Restore the shape file or the directory from a backup. |

**Refused part way, leaving a target to delete:**

| Message | Cause | What to do |
| --- | --- | --- |
| `block N: no sound sealed file and no open file on any server` | Every copy of block N is damaged or missing. | Restore a backup. To continue without the block instead, start and stop the system once so that it sets the damaged file aside, then reshape (section 6). |
| `block N: two copies of allocation (c, s) differ` | Two servers hold different bytes under one id, each matching its own checksum. This should never happen. | Restore a backup. |
| `partition N (name): logs from k of its m members, fewer than a majority` | Too many of the partition's `.log` or `.old` files are missing, damaged, or out of step with each other. | Restore a backup. |

## 6. Damage and repair

### A damaged sealed block

A block server checks each sealed file's metadata when it starts, and its contents in a background scrub soon after. It renames a damaged file to `.corrupt` and sets it aside.

- **With three copies**, the file is fetched again from another server and nothing is lost.
- **With one copy**, there is nothing to fetch. The block stays unreadable, and every record with data in it fails to read with the block store's `NotFound`. All other blocks still read. In a test with one damaged file:

  ```text
  9 of 40 records do not read; the first: Some((0, "block store error: no block with key 00000000000000010000000100000000"))
  ```

**The repair is a backup taken before the damage.** Keep the `.corrupt` file too, until you understand the loss. Most of its contents are probably sound, although nothing reads them today.

Reshaping a damaged single system does not repair it:

- **Before the system has found the damage**, the reshape refuses with `no sound sealed file and no open file on any server`.
- **After the system has set the file aside**, the reshape succeeds, but the block is copied empty and the same records are lost in the copy. The `.corrupt` file is listed under `left behind`, so keep the source.

### Damaged partition logs

| Damage | Effect | What to do |
| --- | --- | --- |
| One entry in an `.old` file | Only that version is lost: `view_at` it fails, and so does a commit begun on it. Other versions and new commits work. A member that needs the entry to bring another member up to date leaves that member behind until another becomes primary. | Restore a backup if you need that version. |
| An `.old` file that is missing, too short, or longer than its log allows | The partition server does not start. | Restore a backup. |
| The first record of a `.log` file | The partition server does not start. | Restore a backup. |
| An entry in the middle of a `.log` file | The server cannot tell this from a write cut short, and drops every entry after it on its next start. **With one copy, those commits are lost.** A `.log` file holds only the most recent 8,192 to 16,384 entries. | With one copy, restore a backup. |

## 7. Limitations

- **One machine.** Every service runs in one process, on one disk. Each server has a directory of its own so that it can move to another machine once servers can be reached over a network.
- **No live reshaping.** Servers cannot be added to a running system, and a reshape always writes a new directory.
- **Whole shapes only** as the source or target of a reshape.
- **No recovery from `.corrupt` files**, even where parts of them are sound.
- **No notice that a service has stopped.** Clients see timeouts.
- **No rollback to earlier versions.** Historical versions can be read, but no command can promote one back to the current head. To revert the entire system to an earlier point in time, restore a backup.
- **Commit history only grows.** Each commit permanently appends 69 bytes to its partition's `.old` file, even after that version is dropped. Only the block data belonging to dropped versions is reclaimed (section 8).
- **Bulk loads with syncing off can run out of open files.** A block's file stays open until it is sealed, and each block server seals one block at a time. While writing 40 GiB to a single system with syncing off, at about 190 MiB/s (`load write-data --servers 1 --no-sync`, on an older laptop), about 1,020 files were open when writes failed at the process limit of 1,024. Raise the limit for such loads, for example with `ulimit -n 65536`. With syncing on, writes are far slower than sealing.

## 8. Space usage and retention

`admin space DIR` reports storage usage for a stopped system. It starts the system briefly, scans any commit log entries not yet processed, prints the report, and shuts down again. On a system with a long history, the first run may take a while; subsequent runs only scan new entries.

```text
$ admin space data
one copy of the data
partition shop (group 1): the newest version uses 769 bytes; 12 of 12 log entries looked at
  keeps every version: all 7 versions so far
group 1:
  used by the newest versions          769 bytes
  used by older versions alone           2.7 KiB
  not used, may still be committed       1.2 KiB
  not used                               0 bytes
  given back so far                      0 bytes
```

A *group* is a set of partitions that share block files (there is one group by default). Every size counts a single replica, so a system with replication factor 3 uses three times as much disk space.

| Line | Meaning |
| --- | --- |
| used by the newest versions | Live data referenced by the current head versions. |
| used by older versions alone | Historical data overwritten or deleted in later commits. Retained until a retention policy drops those versions (below). |
| not used, may still be committed | Unreferenced data in blocks written within the last 24 hours, which may still belong to an open transaction or upload. |
| not used | Unreferenced data that can no longer be committed. Reclaimed in the background while the system runs (below). |
| given back so far | Cumulative space reclaimed per replica. Resets to 0 if the files in `reclaim/` are removed. |
| waiting: ... | Shown when a group could not be scanned or some blocks could not be cleared, along with the reason. Retried automatically. |
| STOPPED by a fault: ... | Live data was missing from the sweeper's tracking records or from its block file. Reclamation halts for this group (even across restarts) to prevent data loss. This indicates a bug—see "Recovering a stopped group" below. |

**On a running system**, `Engine::space()` returns the most recently computed report and `Engine::space_now()` triggers a fresh scan. By default, cached group totals are refreshed hourly (`sweep_every`) and live head sizes daily (`check_every`).

### Reclaiming unused space

While the system is running, space reported as `not used` is reclaimed in the background. Set `LocalConfig::reclaim.clear = false` to disable reclamation. Reclaimed space comes from dropped historical versions as well as unreferenced blocks left behind by rejected commits, merged commits, and discarded uploads.

| Setting | Default | Meaning |
| --- | --- | --- |
| `unfinished_for` | 24 hours | Grace period protecting uncommitted blocks from reclamation. Transactions or uploads whose blocks age past this window can no longer commit. |
| `rewrite_at` | 25 | Dead-byte percentage threshold at which a sealed block file is rewritten without its unused data. Files with no live data are deleted outright. Lower values reclaim more space at the cost of extra rewrite I/O. |
| `rewrite_rate` | 16 MiB | Read-rate cap (bytes per second) per block server when rewriting block files. |

- A block file is rewritten only when all of its replica servers are online. An offline server delays rewriting for its blocks, without blocking other work.
- During a rewrite, both the old block file and its replacement briefly occupy disk space simultaneously.
- `admin space` and `Engine::space_now()` are read-only diagnostics; neither reclaims space.

### Version retention

Every commit creates a new version, and by default all versions are kept indefinitely. `admin retention DIR` displays each partition's active retention policy. Passing `--versions`, `--at-least`, or `--snapshots` previews what the change would keep and drop; adding `--yes` applies the change. (The numbers below are illustrative.)

```text
$ admin retention data --versions 90d --at-least 100
partition shop: versions for 90 days, 100 at least
  212 versions are kept, from 1840 of 2026-09-24 08:15 UTC on
  1622 other versions go, for good
partitions made later: versions for 90 days, 100 at least
Nothing was changed. Give --yes to make the change.
```

| Option | Meaning |
| --- | --- |
| `--partition NAME` | Restricts the change to a single partition. Without it, applies to all existing partitions and sets the default for future partitions. |
| `--versions WINDOW` | Duration to retain all historical versions: e.g. `90d`, `36h`, or `forever`. |
| `--at-least N` | Minimum number of versions retained regardless of age (default: `100`), so low-traffic partitions keep a baseline history. |
| `--snapshots RULE` | Periodic snapshot schedule beyond `--versions` (below), or `none` to disable snapshots. |
| `--yes` | Applies the change. |

- **Dropped versions are permanent.** Extending the retention window later only affects versions that still exist; older versions can only be recovered from a prior backup.
- **Boundary preservation:** The version that was current when the retention window began is also retained, ensuring point-in-time reads work for any timestamp within the window.
- **Timing:** Versions excluded by a new policy are dropped within minutes once the system is running, and their disk space is reclaimed afterward at `rewrite_rate`. If the system stops mid-reclamation, it resumes on restart. Ongoing expiration then runs daily (`expire_every`).
- **Minimum window:** The retention window cannot be shorter than `unfinished_for` (24 hours by default). A view or transaction held open after its base version is dropped fails with `Reclaimed` on subsequent reads.
- **Persistence:** Retention policies are stored with the cluster metadata and survive restarts, overriding `LocalConfig::reclaim.retention` (which only applies to partitions created before a global default is set). `admin reshape` preserves retention policies.
- **Partial updates:** Omitted options keep their current values (for example, passing only `--at-least` leaves the retention window unchanged).

### Periodic snapshots

`--snapshots 1d:180d:10` keeps one snapshot per day for 180 days, retaining at least 10 snapshots regardless of age. Snapshots extend `--versions`—for example, keeping full commit history for 90 days plus daily snapshots before that. (Illustrative output.)

```text
$ admin retention data --partition shop --versions 90d --snapshots 1d:180d:10
partition shop: versions for 90 days, 100 at least; a snapshot every 24 hours for 180 days, 10 at least
  212 versions are kept, from 1840 of 2026-09-24 08:15 UTC on
  64 snapshots are kept from before that; the oldest is 231 of 2026-06-26 17:40 UTC
  1558 other versions go, for good
Nothing was changed. Give --yes to make the change.
```

- **Aligned UTC boundaries:** Each snapshot is the version that was current at an aligned UTC interval—for `1d`, UTC midnight; for `6h`, 00:00, 06:00, 12:00, and 18:00 UTC. If no commits occurred between two boundaries, they share a single snapshot.
- **Reading snapshots:** Snapshots are opened like any other version, by log index (`view_at`) or timestamp (`version_at`). Querying a timestamp between two snapshots fails with `Reclaimed` unless no commits occurred between the earlier snapshot and that timestamp.
- **Window overlap:** Both durations count backward from the current time. With `--versions 90d`, `1d:180d` retains daily snapshots covering the 90 days preceding the full-history window.
- **Minimum count:** The third number (default `10` if omitted) sets the minimum number of snapshots retained regardless of age.
- **Promotion from aging versions:** Snapshots are promoted from versions as they age out of the `--versions` window. Setting a snapshot rule does not restore already-dropped versions, and widening the snapshot interval does not immediately prune existing snapshots—they expire naturally with age.
- **Disabling and saving rules:** `--snapshots none` disables snapshots and drops all existing ones. While `--versions` is `forever`, all versions are retained and no snapshots are created or dropped; any snapshot rule set during that time is saved (shown in parentheses in the report) and takes effect once a finite window is configured.
- **Limits:** Snapshot intervals must be at least one hour (`LookupConfig::closest_snapshots`). Each partition keeps at most 10,000 snapshots; older snapshots are dropped once that limit is exceeded.
- **Disk usage:** Each snapshot retains only the blocks overwritten or deleted since it was taken, reported under `used by older versions alone` in `admin space`.

On a running system, manage retention with `Engine::try_retention` and `Engine::change_retention`, or via `magoidb-server admin ... retention` ([`sql-server.md`](sql-server.md), section 2).

### Recovering a stopped group

If `admin space` reports a group as `STOPPED by a fault`:

1. Preserve your latest backup and file a bug report including the text after `STOPPED`.
2. Verify that your live data is readable, since some space may have been reclaimed before the fault was detected.
3. With the system stopped, restart the group using its number from the report:

   ```text
   $ admin space data --restart 1
   ```

   This discards the sweeper's tracking state for that group, re-scans all retained versions of its partitions (which may take a while), verifies the current head versions, and prints a fresh report. No space is reclaimed until verification passes. On a running system, `Engine::restart_group(1)` performs the same operation.
4. Check the resulting report. If `STOPPED` appears again, the underlying fault persists—leave the group stopped.

A block file missing live data is only detected when that file is selected for rewriting, so a group can still transition to `STOPPED` later after a clean report.

A stopped group does not affect normal reads or writes; it only suspends space reclamation for that group. Reshaping into a new directory starts with fresh sweeper state, so no groups carry over as stopped.

### The sweeper

Space tracking, version expiration, and block reclamation are handled by a background thread called the *sweeper*. Configure it via `LocalConfig::reclaim` (set `enabled: false` to disable it completely). By default, the sweeper scans for new commits once a minute and stores its metadata under `reclaim/` (20 bytes per newly added block; a single-row commit typically adds 5–10 blocks). While writes are active, it appends a checkpoint entry to each partition's log roughly once an hour. Daily metadata files older than one week are merged into one file per day.
