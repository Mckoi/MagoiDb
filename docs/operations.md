# Running a system: shapes, backups and reshaping

For whoever runs a system made with `Engine::local`: how big it is, how to back it up,
how to change its size, and how to serve SQL on it over TCP (section 10). It is not part of the client guide (`docs/client/`), which
leaves replication out on purpose; an application chooses a shape in its `LocalConfig`
and sees nothing else of it. Every procedure here was run as written, on the
development PC, on 24 November 2026.

## 1. Shapes

A system's *shape* is four numbers: block servers, partition servers, copies of each
block, and members of each partition (`magoidb::engine::Shape`). `LocalConfig::shape()`
gives a config's.

| Shape | Config | What it is |
| --- | --- | --- |
| The default | `LocalConfig::default()` | Three block servers and three partition servers, each block on all three, each partition on all three. |
| The single shape | `LocalConfig::single()` | One block server and one partition server, one copy of each block, one member for each partition. |

Both are *whole*: every server of a kind holds everything of that kind. A shape such as
five block servers with three copies is not whole; `Engine::local` runs one, but it
cannot be reshaped (section 8).

Every shape runs the same three services in one process, each on its own thread: the
lookup service, the block servers and the partition servers. The client API is the
same in every shape.

**What the single shape costs less.** A commit waits for no other server: no copy of a
write on another block server, no majority of partition members. There are fewer
threads and one copy of the data on disk.

**What it gives up.**

- **One copy.** Data the hold rule says is safe survives a power loss, as in every
  shape: nothing is acknowledged before it is synced. But a damaged file or a lost disk
  loses data, and nothing in the system can repair it (section 7). The backup is the
  only other copy.
- **No failover.** A service that stops (a failed sync, a full disk, a panic) stops the
  system until the process starts it again. Clients see timeouts (`Unavailable`, or a
  commit in doubt), not the service's error.
- **No heartbeat timeout.** `LocalConfig::single()` sets the lookup service's
  `heartbeat_timeout` out of reach (about 136 years), since no other server could take
  over from one that went silent, and a false alarm (a disk that stalls, a process
  stopped in a debugger, a machine that sleeps) would seal every open block early.

**What three copies give, and what they do not.** With three of each kind, a lost
partition server is passed over: the other two members elect a primary and commits go
on. A lost block server is not: every block's set names all three block servers, a
write needs every server of its block's set, and a new block is placed only on three
live servers. So in a whole shape **a lost block server stops writes** until it comes
back, while every block is still read from the other two copies. All three copies are
on one disk in one process today, so the copies guard against damage to a file, not
against the loss of the disk.

## 2. Starting and stopping

A system starts with `Engine::local(dir, config)` and stops when the last handle of it
is dropped. While it runs it holds a lock on `dir/magoi.lock`; a second start fails:

```text
data is in use by another system
```

**The shape file.** The first start in a directory writes `dir/magoi.shape`, which
records the config's shape, before any service starts. Every later start must give the
same four numbers. Another shape, more servers included, is refused with
`InvalidInput`, and nothing starts:

```text
refused (InvalidInput): data3 was made as a system of 3 block servers, 3 partition
servers, 3 copies of each block and 3 members for each partition, and the config asks
for 1 block server, 1 partition server, 1 copy of each block and 1 member for each
partition: start it with the shape it was made with, or reshape it (docs/operations.md)
```

A damaged shape file, and a directory with a `lookup` subdirectory and no shape file,
are refused with `InvalidData`. The second is a system made before shape files, or the
target of a reshape that did not finish (section 4).

The only way to change a system's shape is a reshape, with the system stopped.

**The files.** In `dir`: `magoi.lock`, `magoi.shape`, `lookup/` (the lookup service's
journal), `block-0` to `block-(b-1)` (one directory for each block server), and
`partition-0` to `partition-(p-1)`. A block server's directory holds `.open` and
`.sealed` files named by block id, `existing_below`, and now and then:

- a `.corrupt` file: a sealed file the server found damaged and set aside (section 7);
- a `.build` or `.fetch` file: a sealed file part way through being written, which the
  server deletes when it starts. Stopping a system does not wait for a block server's
  disk worker, so one may still be growing just after a stop, in the same process.

A partition server's directory holds a `.log` file for each partition, named by
partition id, with its recent entries, and beside it, once the log has held 16,384
entries, an `.old` file with every entry before the last 8,192 or so, 45 bytes each,
only ever added to (`docs/commit-log-plan.md`). Now and then it holds a `.tmp` file: a
log part way through being created or written again, which the server deletes or puts
in place when it starts. Copy the three together: a `.log` without its `.old` stops the
server from starting (section 7).

## 3. Backup and restore

**Back up** with the system stopped, either way:

- **A checked copy:** a reshape to the same shape.

  ```text
  $ admin reshape data backup --servers 1
  from: 1 block server, 1 partition server, 1 copy of each block and 1 member for each partition
  to:   1 block server, 1 partition server, 1 copy of each block and 1 member for each partition
  copied 4 sealed blocks and 1 open ones, and 1 partitions (41 log entries); 1386270 bytes written
  left behind: nothing
  ```

  It reads every file it copies and checks each sealed file whole, and refuses a
  system with a block it cannot copy (section 6). `backup` must not exist, or be
  empty. It is a system: start it with the same config.
- **A plain copy** of the whole directory with any tool, which checks nothing.

`admin` is the second binary of the crate: `cargo build --release` builds it as
`target/release/admin`, or run it as `cargo run --release --bin admin -- ...`.

**Restore** with the system stopped: move the system's directory aside and put the
backup in its place (or start the system from the backup's directory). Everything
committed after the backup is lost.

## 4. Promoting

From the single shape to three of each, say. With the system in `data`:

1. **Stop** the system: drop every handle, or end the process.
2. **Look** at what the directory records:

   ```text
   $ admin shape data
   shape: 1 block server, 1 partition server, 1 copy of each block and 1 member for each partition
   whole: yes
   journal: 6 blocks, 1 partitions, fits the shape
   ```

   It changes nothing, and may be run while the system runs.
3. **Reshape** into a new directory:

   ```text
   $ admin reshape data data3 --servers 3
   from: 1 block server, 1 partition server, 1 copy of each block and 1 member for each partition
   to:   3 block servers, 3 partition servers, 3 copies of each block and 3 members for each partition
   copied 4 sealed blocks and 1 open ones, and 1 partitions (41 log entries); 4157514 bytes written
   left behind: nothing
   ```

   `--block-servers B --partition-servers P` makes a whole shape with a different
   number of each. It needs room for the source and the target at once. It reads the
   source and changes nothing in it.
4. **Start** the target with the matching config: three of each is
   `LocalConfig::default()` with the application's registry and settings. Starting it
   with the old config is refused (section 2).
5. **Check**: read what matters, and commit. Each partition's head has the root it had
   (its index grows by one, the no-op entry of the new epoch), and every older entry
   reads the same. `admin shape data3` says the journal fits the new shape.
6. **The source** is the system as it was before the reshape: keep it until the target
   has run well, then delete it.

What a reshape copies: each block's sealed file if a sound one exists (the version the
journal records), else the union of the servers' open files; each partition's most
advanced log with its old entries, from at least a majority of its members, each of
whose old entries is read and checked (a partition that was never given a primary holds
no entries, and where fewer than a majority of its members had made their logs it gets
new ones); and the lookup service's
journal, with every block's set and every partition's members rewritten to the new
servers and a new epoch for every partition, so that each elects a primary when the
target starts. The target's shape file is written last.

**A reshape that stops part way** (a crash, a power loss, or one of section 6's
refusals of a block or a partition) leaves the source as it was and a target with
`lookup/` and no shape file, which neither `Engine::local` nor another reshape will
take. Delete the target and run the reshape again. The other refusals come before
anything is written, and leave no target.

## 5. Demoting

The same steps, to a smaller shape:

```text
$ admin reshape data3 data1 --servers 1
from: 3 block servers, 3 partition servers, 3 copies of each block and 3 members for each partition
to:   1 block server, 1 partition server, 1 copy of each block and 1 member for each partition
copied 4 sealed blocks and 2 open ones, and 1 partitions (43 log entries); 1391031 bytes written
left behind: nothing
```

Then start `data1` with `LocalConfig::single()` and the application's registry and
settings. What is given up is section 1's list: the target keeps one copy of
everything.

## 6. What each refusal means

| `admin` says | Why | What to do |
| --- | --- | --- |
| `data is in use by another system` | The source is running. | Stop it first. |
| `data1 exists and is not empty` | The target holds something. | Choose a new directory, or delete a target left by a reshape that did not finish. |
| `give --servers, or both --block-servers and --partition-servers` | The shape asked for is not whole. | Ask for a whole shape. |
| `... has no shape file: it holds no system, or one whose reshape did not finish` | Not a system's directory, a system made before shape files, or an unfinished target. | Point at the system's directory. |
| `... is a system of ..., which is not a whole shape` | The source runs copies or members on fewer servers than it has. | Not reshapable today (section 8). |
| `.../lookup.journal is missing, and ... holds files: the journal was lost` | The lookup service's journal was deleted or lost, and the servers hold data. | Restore a backup. |
| `the journal in ... does not fit its shape` | A block's set or a partition's members do not name every server of the recorded shape: the shape file was replaced by hand, or the system was started with another shape before shape files. | Restore the shape file, or the directory from a backup. |
| `block N: no sound sealed file and no open file on any server` | Every copy of block N is damaged or missing. In the single shape, damage the scrub has not yet found looks like this (section 7). | Start and stop the system once (its scrub sets the file aside), then reshape, knowing the block is lost; or restore a backup. |
| `block N: two copies of allocation (c, s) differ` | Two servers hold different bytes under one id, each matching its checksum. | Restore a backup; this should not happen. |
| `partition N (name): logs from k of its m members, fewer than a majority` | Log files of a partition that has had a primary are missing or damaged, or their old entries (the `.old` files) are missing, damaged in any entry, or out of step with their logs. | Restore a backup. |

Every failure of the library calls, `magoidb::engine::reshape` and `magoidb::engine::shape_of`, is
an `Error::Io` with the same text.

## 7. One copy and damage

A sealed file whose metadata fails its checksum when its server starts, or whose
contents fail when the scrub reads it soon after, is renamed `.corrupt` and set aside.
With three copies the lookup service then has another server's copy fetched, and
nothing is lost. **With one copy there is nothing to fetch from.** The lookup service
seals the block again, the server has no file for it and makes an empty one, and the
block stays `Sealing` for good: every record whose data was in it fails to read, with
the block store's `NotFound`. Every other block reads. Run on a single system with one
sealed file damaged:

```text
9 of 40 records do not read; the first: Some((0, "block store error: no block with key 00000000000000010000000100000000"))
```

The `.corrupt` file is most of the block and probably sound in most of its chunks, but
nothing reads it today. Keep it with the backup until the loss is understood.

A reshape of such a system, or a backup by reshape, takes the loss with it:

- **Before the damage is found** (the system has not started since), the reshape
  refuses: `block 1: no sound sealed file and no open file on any server`.
- **After** (the system has started and set the file aside), the reshape copies the
  block as the server now holds it, empty, and lists the `.corrupt` file as left
  behind; the copy loses the same records. So keep the source, and its `.corrupt`
  file.

The repair is a backup taken before the damage.

**A partition's old entries** (its `.old` file) have a checksum each. One that fails
costs that version alone: a `view_at` of it is unavailable, and so is a commit begun on
it, while every other version reads and commits go on. A member that needs it to bring
another member up to date leaves that member behind until another member is primary.
An `.old` file that is missing, shorter than its log says, or holding entries past its
log's last stops the partition server from starting, as a damaged first record of a
`.log` file does: restore a backup. A damaged entry in the middle of a `.log` file is
not told from a torn end: the server drops every entry after it when it starts, and with
one copy those commits are lost. Since entries move out, those are the recent ones
alone, 8,192 to 16,384 of them.

## 8. What does not exist

- **Servers on other machines.** Every service runs in the one process; a promoted
  system is more servers in the same process, on the same disk. A promoted system's
  directories are one for each server, so each could move to a machine of its own once
  servers can be reached over a network.
- **Reshaping a running system**, or adding a server to one: a block's set and a
  partition's members change only by a reshape, with the system stopped.
- **Reshaping in place**: a reshape always writes a new directory.
- **Shapes that are not whole**, as a reshape's source or target.
- **Reading the sound chunks of a damaged sealed file**, the only copy.
- **Being told that a service has stopped**: clients see timeouts.
- **Cutting the old entries.** Each partition's `.old` file grows by 45 bytes a commit
  for ever, so that every version stays readable; cutting it waits for reclaiming
  space, which nothing does yet.

## 9. Limits seen

- **Open files.** A block server keeps every open block's file open until the block is
  sealed, and one disk worker builds every sealed file, one at a time. In the single
  shape every block's seal falls to that one worker. Writing a 40 GiB data set with
  syncing off on the second machine (`load write-data --servers 1 --no-sync`, about
  190 MiB a second), the seals fell behind and about 1,020 open files piled up, past
  the process's limit of 1,024: writes failed. With syncing on, writes are far slower
  than seals. Raise the limit (`ulimit -n`) for bulk loads with syncing off.

## 10. The SQL server

`magoidb-server` runs a system and serves SQL on it to clients over TCP. It is a crate of its own: build it in
`server/` with `cargo build --release`. What a client speaks is in `docs/client-implementors/sql-protocol.md`.

### Running it

The first administrator is made with the server stopped. Passwords come from standard input, a line each,
never from the command line:

```text
$ echo secret | magoidb-server profile data root
making a new system in data, of one block server and one partition server
root is an administrator
$ magoidb-server data
listening on 127.0.0.1:5480
```

It opens the system in the shape its directory records, and makes a missing one single. **A directory has one
owner**: while the server runs, the `sql` shell, `admin reshape` and a plain copy of the files are refused or
wrong. Everything an operator does live goes through the server:

```text
$ echo secret | magoidb-server admin 127.0.0.1:5480 --as root create-database shop
ok
$ printf 'secret\nhers\n' | magoidb-server admin 127.0.0.1:5480 --as root put-profile ann
ok
$ echo secret | magoidb-server admin 127.0.0.1:5480 --as root profiles
ann
root, an administrator
$ echo secret | magoidb-server admin 127.0.0.1:5480 --as root stop
the server is stopping
```

`put-profile` also takes `--admin`, `--disabled` and `--keep-password`, and changes a profile there is. A change
applies at the profile's next transaction; those open run to their end. Every profile that is enabled can use
every database. An administrator's lost password is set again with `magoidb-server profile`, the server stopped.

### Encryption

A listener on any address but a loopback one needs a certificate, since the password crosses the connection. With
OpenSSL, an authority of your own and a certificate it signs for the names and addresses clients connect to:

```text
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 3650 \
    -subj "/CN=our authority" -keyout ca.key -out ca.pem
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
    -subj "/CN=db.example" -keyout server.key -out server.csr
printf 'basicConstraints=CA:FALSE\nsubjectAltName=DNS:localhost,DNS:db.example,IP:127.0.0.1\n' > names
openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 3650 \
    -extfile names -out server.pem
```

```text
$ magoidb-server data --listen 0.0.0.0:5480 --cert server.pem --key server.key
$ echo secret | magoidb-server admin localhost:5480 --as root --ca ca.pem profiles
```

Clients get `ca.pem`. Keep `ca.key` elsewhere, and `server.key` readable by the server alone.

### Stopping it, and backups

`stop` begins no more transactions, waits up to 10 s for those open, stops the statements still running, and ends
the program once every commit that had started has ended. Then back up the directory as section 3 says. Ctrl+C ends
it at once, which loses no acknowledged commit: each is synced first.

### Limits

Settings of the program (`magoidb_server::Limits`), not of the command line:

| Limit | Default |
| --- | --- |
| Connections; open transactions on one; on the server | 256; 32; 64 |
| Login after connecting | 10 s |
| A transaction with no request; a connection with no frame and nothing running | 5 minutes; 10 minutes |
| A write to a client that does not read | 30 s |
| The rows a statement holds in memory; a transaction's results held | 128 MiB; 64 MiB |
| Uploads at once on a connection; bytes ahead of what was taken; length | 4; 1 MiB; no limit |

At 64 transactions the memory that is counted can reach about 21 GiB, if each takes all that it may.

**Large values.** Storing one makes other commits to its database wait: on a laptop with a SATA disk 1.3 s at the
most for 4 GiB, and 4.9 s for 16 GiB, where the server's memory peaked at 591 MiB and 914 MiB. A merge may take 30 s
at the most, so past some 60 GiB (worked out, not run) a commit beside others may never go through. An upload no row
uses stays on disk, since nothing reclaims space yet.
