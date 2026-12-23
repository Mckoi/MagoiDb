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

- **Blocks:** each block's sealed file if a sound one exists, otherwise everything held by any server's open file.
- **Partitions:** the most advanced log among the members, with its old entries, all of them checked. At least a majority of the members must have a sound log. The exception is a partition that never had a primary: it has no entries, and gets a new log if it needs one.
- **The lookup journal:** rewritten to name the new servers. Each partition elects a new primary when the new system starts.

`left behind` lists source files that were not copied, such as `.corrupt` files and partly written ones.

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
- **Commit history only grows.** Each commit adds 69 bytes to its partition's `.old` file, permanently, because every version stays readable. Space is not reclaimed yet.
- **Bulk loads with syncing off can run out of open files.** A block's file stays open until it is sealed, and each block server seals one block at a time. While writing 40 GiB to a single system with syncing off, at about 190 MiB/s (`load write-data --servers 1 --no-sync`, on an older laptop), about 1,020 files were open when writes failed at the process limit of 1,024. Raise the limit for such loads, for example with `ulimit -n 65536`. With syncing on, writes are far slower than sealing.

## 8. What the space is used for

`admin space DIR` prints it for a stopped system. It starts the system, looks at every version it has not seen before, and stops the system again. On a system with a long history the first run can take long. Later runs look only at what is new.

```text
$ admin space data
one copy of the data; every version is kept
partition db (group 1): the newest version uses 208 bytes; 5 of 5 versions looked at
group 1:
  used by the newest versions          208 bytes
  used by older versions alone         208 bytes
  not used, may still be committed       0 bytes
  not used                               0 bytes
```

A *group* is a set of partitions that share block files. There is one group by default. Each size counts one copy of the data, so a system with three copies uses three times as much disk.

| Line | Meaning |
| --- | --- |
| used by the newest versions | The data as it is now |
| used by older versions alone | Data that was changed or deleted since. It stays because every version stays readable. |
| not used, may still be committed | Data that no version uses, in blocks written to in the last 24 hours. A transaction or an upload that is still open may have written it. |
| not used | Data that no version uses and no transaction can use any more. Nothing gives this space back yet. |
| waiting: ... | Printed when a group could not be looked at, with the reason. The other lines are then from the last time. |
| STOPPED by a fault: ... | A block in use was missing from the records of what is in use. Report it: this is a fault in the program. The data itself is not affected. |

**On a running system** the same report comes from `Engine::space()`, which returns the last one made, and `Engine::space_now()`, which makes a new one.

The background thread that does this is the *sweeper*. `LocalConfig::reclaim` holds its settings, and `enabled: false` turns it off. It looks for new versions once a minute. Its files are in `reclaim/`. They are 20 bytes for each block that a version added, and a commit of one row adds some 5 to 10 blocks. While data is being written, it adds one entry an hour to the log of each partition.
