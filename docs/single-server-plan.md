# A single-server system: design plan

This is a plan for running the database as a local installation: one block server and
one partition server in one process, each on its own thread, with one copy of every
block and one member for every partition. An application uses it through the same
client API as a system with three servers of each kind. The plan also covers what
makes such a system fast, and a documented way to turn it into a replicated system
and back.

Points you accepted are marked **(agreed)**, and each names its assumption in
[Assumptions to confirm](#assumptions-to-confirm). Everything else is my choice.

**Status:** written on 24 November 2026, against the working tree with the sync-thread
plan built and not committed. Every assumption is answered: you accepted all fifteen
as written, the same day. Not reviewed against the code by a second reader. Nothing
is built.

Seven things are easy to miss:

- **Such a system already runs.** `LocalConfig` with one server of each kind and both
  replication counts at 1 starts, seals blocks, stops and starts again (section 2).
  No test covers it, nothing records what a directory was made as, and it has not
  been measured on the second machine. That is the work.
- **"Distributed" today means several servers in one process.** `Magoi::local` is the
  only way in, and there is no socket code. So promoting a system, in this plan,
  turns one server of each kind into several in the same process. Moving servers to
  other machines waits for real sockets (throughput plan, section 12). **(agreed)**
  (assumption 1.)
- **The lookup service stays, and so do epochs.** You described two services. A
  single-server system has three threads of services: the lookup service still
  issues ids, places blocks and appoints the partition's one member as primary. A
  commit on a partition with one member already skips every step of replication
  (section 2). Taking the lookup service out would be a different and much larger
  piece of work, and would give up the identical client API. **(agreed)**
  (assumption 2.)
- **Copying server directories by hand loses data.** A block's server set and a
  partition's member list are in the lookup journal and never change. A server that
  registers with a block whose set does not name it is told to drop the block
  (section 8).
- **One copy changes what damage means.** With three copies a damaged sealed file is
  replaced from another server. With one there is nothing to replace it from, and
  what the code does then has not been run (section 6).
- **A commit waits for one sync for each level of its tree, plus one.** The flush
  writes a level at a time and each level waits for the block server's sync. This is
  read from the code, not counted. It is the largest cost the plan found, and it is
  the same in every shape (section 7).
- **Every number here is a first look on the development PC.** The numbers that
  decide come from the second machine, and the load tool cannot yet start anything
  but three block servers (section 10).

## 1. Terms

| Term | Meaning |
| --- | --- |
| **Shape** | Four numbers that say how a system is made up: block servers, partition servers, copies of each block (`LookupConfig::replication`) and members of each partition (`partition_replication`). |
| **Single shape** | 1, 1, 1, 1. |
| **Whole shape** | A shape in which every server of a kind holds everything of that kind: as many copies as block servers, and as many members as partition servers. The single shape and the default (3, 3, 3, 3) are whole. Five block servers with three copies is not. |
| **Reshape** | To make a system of one whole shape from a system of another. |
| **Promote, demote** | A reshape to more servers, and to fewer. |
| **Source, target** | The directory a reshape reads and the directory it makes. |
| **Shape file** | A file in a system's directory that records its shape (section 5). |

## 2. What exists, and a first look

**The parts are there.** `LocalConfig` (`src/magoi/local.rs`) has `block_servers`,
`partition_servers` and, through `lookup`, the two replication counts. `check` refuses
fewer servers than copies. `LookupConfig::validate` accepts 1 for both counts. A
partition with one member is tested (`partition_tests/crashes.rs`,
`partition_tests/by_hand.rs`). Nothing in `src/` runs block `replication` at 1.

**A commit in the single shape**, from `magoi::Tx::commit`, read from the code:

1. The tree's flush sends every dirty leaf in one `write_many`, then each level of
   dirty branches in another, from the bottom up (`btree/flush.rs`). Each call waits
   for the block server's `Written`, which is held until the sync that covers the
   append. So the flush waits for one sync of the open block's file for each level
   written: one if the root is a leaf, two with one level of branches, and so on.
2. `Commit` goes to the primary. It always sends `Evaluate` to its merge worker,
   base on the head or not. `named` and `tables` read the proposal's stamp (and
   `named` its write set) from the block server before they accept.
3. The entry is appended to the log. With one member it is committed in memory at
   once, and `Committed` leaves after one sync of the log file.

No `Append` is sent and no majority is waited for. The lookup journal is synced only
when a client id batch or a new block is needed.

**What I ran**, on the development PC, with throwaway examples on `Magoi::local` and
`model::registry()`, syncing on unless said. One sitting; nothing was repeated beyond
what is shown.

| | Single shape | Default shape |
| --- | ---: | ---: |
| `Magoi::local` on an empty directory | 53 to 67 ms | 53 to 67 ms |
| First `named::begin` on a partition just created | 2.51 s | 2.51 s |
| First view after a restart | 127 µs | 2.51 s |
| Restart, until the partition is found | 74 ms | 65 ms |
| One commit, 1 client, p50 | 1.06 to 1.08 ms | 1.90 to 1.98 ms |
| The same with syncing off, p50 | 130 to 134 µs | 158 to 168 µs |

- A commit was one 200-byte `put` into a tree of 64 such records, each client on a
  partition of its own.
- **With 4 clients the runs disagree**, so I claim nothing: p50 was 3.3, 3.3 and
  1.6 ms in the single shape against 5.2, 2.8 and 5.1 ms in the default.
- **In two of the eight runs with 4 clients a thread lost a further 2.5 s** beyond
  the wait below, once in each shape: the run took that much longer although its p50
  was lower. Probably the same wait met twice; not looked into.
- 100 MiB in 256 KiB records over 11 commits took 3.4 s in the single shape and
  sealed two blocks with a set of one. After a clean stop, a restart read it all back
  in 0.62 s. At the stop a third block was part way through its seal (its `.build`
  file beside its `.open` file).

**The 2.5 seconds** are one wait in the partition client. While an epoch is being
decided the lookup service answers `LocatePartition` with no primary, and the client
then pauses half its `request_timeout` (5 s) before it asks again
(`partition/client.rs`, in `ask_primary` and `resume`). A partition just created is
always in that state. After a restart every partition is, since each needs a new
epoch: the single shape won the race in the one run above, and nothing says it
always will.

**What is not known.** How many syncs a commit waits for on a real table, and what
they cost on the second machine, where a sync is 3 to 7 ms
(`docs/remaining_work.md`). On that machine three block servers sync on one disk for
every write, so the single shape may gain more there than the PC shows. It may also
gain less. Nor is it known what cost the two runs above their extra 2.5 s. Build
step 2 measures the first and reports each run's slowest commit for the second.

## 3. What does not change

- **The client API.** `Magoi<LocalConnector>`, `Partition`, the models, the
  collections, `tables` and `sql` are untouched. An application chooses a shape in
  `LocalConfig` and nothing else differs.
- **The three services and their protocols.** No message is added or removed. The
  single shape runs the same lookup service, block server and partition server, with
  sets and member lists of one.
- **The hold rule.** Nothing is answered before the files it depends on are synced.
  With one copy this rule is all that stands between an acknowledged write and a
  power loss, so the tests of it get sharper (section 9).
- **The five rules of `CLAUDE.md`.** No update operation in the block store, the tree
  never calls `free`, services never block or read a clock, a module names only
  modules below it, and the client guide is updated in the same piece of work.
- **The default.** `LocalConfig::default()` stays three servers of each kind.
- **Sets and member lists never change while a system runs.** Only a reshape changes
  them, with the system stopped (section 8).

## 4. The preset

```rust
impl LocalConfig {
    /// One block server and one partition server, one copy of each block and one
    /// member for each partition.
    pub fn single() -> Self
}
```

**(agreed)** (assumption 3.) It is `LocalConfig::default()` with these changed:

| Field | Value | Why |
| --- | --- | --- |
| `block_servers`, `partition_servers` | 1 | |
| `lookup.replication`, `lookup.partition_replication` | 1 | |
| `lookup.heartbeat_timeout` | about 136 years (`u32::MAX` seconds) | Below. |
| `lookup.open_pool_size`, `block_server.read_workers`, `sync_thread` | the defaults, unless build step 2's numbers say otherwise | Section 7. |

The registry stays empty, as in the default. An application writes
`LocalConfig { registry: model::registry(), ..LocalConfig::single() }`.

**The heartbeat timeout.** The lookup service treats a server it has not heard from
for 10 seconds as lost. For a lost block server it seals that server's open blocks,
and for a lost primary it starts a new epoch. Both exist so that another server can
take over. With one server none can. Read from the code, a false alarm in the single
shape (a disk that stalls, a process stopped in a debugger, a laptop that sleeps
where the clock counts the sleep) would freeze and seal every open block early, make
the primary step down and answer its commits `NotPrimary`, and then send clients into
the wait of section 2. So the preset sets the timeout out of reach **(agreed)**
(assumption 5). A server that
has really stopped is not detected either, but nothing could have been done about
it: see section 6.

`LocalConfig::shape()` returns the four numbers as a `Shape` (section 11).

## 5. The shape file

Today nothing records what a directory was made as. A directory made with three
servers and opened with one looks like two servers down: no primary is ever
appointed (it needs a majority of three) and commits end `InDoubt` after a minute.
A directory made with one copy and opened with `replication` at 3 gives new blocks
three copies and leaves old ones at one, silently.

- **The file.** `magoi.shape`, beside `magoi.lock`: a magic number, a version, the
  four numbers as `u32`, and a CRC-32C. It is written to a temporary name, synced and
  renamed.
- **When it is written.** By `Magoi::local` in a directory that holds no `lookup`
  subdirectory, before any service starts. By a reshape, as the last thing it does
  to its target.
- **The check at start.** `Magoi::local` compares the config with the file before it
  starts anything.
  - All four numbers must be equal to the file's. Anything else is refused with
    `InvalidInput`, naming both shapes and `docs/operations.md`. **(agreed)**
    (assumption 4.)
  - **This takes something away.** Today a system may be started with more servers
    than before, and new blocks and partitions then use them. That stays possible
    only by a reshape. The other choice, letting the server counts grow and writing
    the file again, has a trap: a whole system started once with a fourth server is
    no longer whole, section 8 then refuses to reshape it, and the counts cannot go
    back down (assumption 4).
- **A directory with a `lookup` subdirectory and no shape file is refused.** That is
  every directory made before this plan, under the rule that no compatibility is
  kept. It is also a reshape's target that was not finished (section 8).
- **Which is the truth.** The lookup journal is: it holds every block's set and every
  partition's members. The shape file is what the directory was declared as, and
  what a config is checked against cheaply. A reshape and `admin shape` read both
  and report a journal that does not fit the file (a set or a member list of another
  size). `Magoi::local` does not read the journal for the check.
- **The load tool's own cluster** (`src/bin/load/cluster.rs`) does not go through
  `Magoi::local` and gets no shape file, so the data sets kept on the second machine
  are not affected. Its `tables` scenarios use `Magoi::local` in new directories.

## 6. What one copy changes

| Event | Three copies | One copy |
| --- | --- | --- |
| Power loss | A write is acknowledged once every server has synced it. | The same, with one server. The hold rule alone protects it (section 9). |
| A sealed file fails its checksum | The server sets it aside as `.corrupt` and registers again; the lookup service has another server's copy fetched. | Nothing to fetch from. Below. |
| A service stops (a failed sync, a full disk, a panic) | The others carry on; the lookup service seals and elects around it. | The system is down until the process starts it again. |
| The disk is lost | Nothing is lost while the copies are on other disks, which today they are not. | Everything is lost. The operator's backup is the only copy (section 8, the document). |

**A damaged sealed file with one copy**, read from the code and not run. The server
renames the file `.corrupt` and registers again. The lookup service finds no live
holder and one live member, so it seals the block again. The member has no file for
it, makes an empty frozen one marked incomplete, and reports its list as not
complete. A second seal decides only from a complete list, so it never decides: the
block stays `Sealing`, the freeze is sent again every second, and reads of the
block's allocations fail. Every allocation of the block is lost to readers although
most of the `.corrupt` file is probably sound.

This plan pins that behaviour with a test and documents it **(agreed)**
(assumption 12). It does not build a way
to read the sound chunks of a damaged file (section 14): that is a design of its
own, and the honest position for a single copy is that damage is repaired from a
backup.

**A stopped service** is silent today: clients wait out their timeouts and report
`Unavailable`, and the service's error is seen only when its thread is joined
(`docs/remaining_work.md`). With one server of each kind any stop takes the whole
system down, so this matters more here. Reporting it to the application is left for
later **(agreed)** (section 14, assumption 13).

## 7. Speed

Ranked by how much evidence there is.

### 7.1 The wait for a primary

Measured and located (section 2). A client that finds no primary pauses 2.5 s, while
in the single shape an appointment takes a few syncs.

- **The change** **(agreed)** (assumption 10). In `PartitionClient`, the pause after `primary: None` and after
  `NotReady` starts at 10 ms and doubles, up to half the `request_timeout`, and
  starts again at 10 ms once a primary is found. `commit_timeout` still bounds the
  whole.
- It applies to every shape. A partition just created, and the first use of each
  partition after a restart, stop costing 2.5 s.
- **Not chosen:** the lookup service keeping a `LocatePartition` until it has
  appointed someone. It is the better answer in principle (no polling), but it adds
  waiting requests to the service's state, with a timeout in `tick` and a rule for a
  client that asks again. The growing pause is ten lines in the client.
- It changes when frames are sent in simulated time, so seeded partition tests take
  other schedules (section 9).

### 7.2 One sync for a flush

Read from the code, not counted (section 2). A flush waits for the leaves' sync
before it encodes the bottom branches, because a write that fails is done again
under a new key, and a branch must hold its children's final keys. But the cluster
client chooses each allocation's id itself before it sends (`[block][client][seq]`,
in `write_window`). In the common case, nothing moving, every key is known before the
first frame leaves.

- **A new operation on `BlockStore`:**

  ```rust
  /// One block of a linked write: its bytes, and where in them the keys of blocks
  /// earlier in the same call go.
  pub struct LinkedBlock { pub bytes: Vec<u8>, pub links: Vec<Link> }
  pub struct Link { pub at: usize, pub to: usize }   // 16 bytes at `at`; `to` < own index

  fn write_linked(&mut self, blocks: &mut [LinkedBlock]) -> Vec<Result<BlockKey, BlockStoreError>>;
  ```

  The store writes each linked key into the bytes before it stores them. `Ok` for a
  block means it is stored holding the final key of every block it links to, and
  each of those is `Ok` too. A block whose link failed gets that failure.
- **The default** writes in rounds through `write_many`: every block whose links are
  all settled, then the next round. For a tree that is exactly today's level at a
  time, so the memory store, the tests' `TestStore` and every wrapper behave as now
  with no change.
- **`ClusterBlockStore`** takes ids ahead for the whole call, writes the keys in, and
  sends everything in windows as `write_many` does. Whatever was not stored is given
  new ids and sent again, together with every block that links to it, directly or
  through others, with the keys written in again. A block that was stored but links
  to one that moved is stored a second time under a new id, and its first copy is
  never referenced.
- **The tree.** `flush::write` builds one call, leaves first and then each level,
  with a dirty child's reference as a link. A node is clean as soon as its result is
  `Ok`, so a retried flush still writes nothing twice. The partial flush
  (`pressure.rs`) stays as it is.
- **What it buys.** A flush of up to 256 blocks within one window (4 MiB) waits for
  one sync whatever the tree's height. A larger one waits for one sync for each 256
  frames, since the runner's `max_batch` binds before the window does
  (`docs/remaining_work.md`), and for one a window, as its leaves do today. The
  merge worker's flush of a merged tree gains the same.
- **It adds an operation; it is not an update.** Blocks are still written once and
  never changed. The block store's rule allows new operations (as `write_many` was
  added).
- **It replaces an agreed point** **(agreed)** (assumption 11): the B-tree plan's
  item 15 and the throughput plan's section 7, writes a level at a time. Those plans are
  history and are left as they are; this plan and the rules files say what is true.
- **Gated** (build step 4): first counted with the load tool's counters, then timed
  on the second machine.

### 7.3 Settings to measure in the single shape

Nothing to build, only to run (build step 2), and the preset takes whichever value
wins clearly. Where neither does, the default stays.

- **`open_pool_size`**, 2 by default. Clients are handed the pool's blocks in turn,
  so with several writers one server appends to two files and each sync covers both.
  At 1 it would sync one file.
- **`read_workers`**, 4 by default, and **`sync_thread`**, off by default. Both were
  decided on three block servers sharing one disk. With one server the disk does a
  third of the syncs for the same writes, and reads beside writers may land
  differently.

### 7.4 Looked at and left

| What | Why it is left |
| --- | --- |
| Frames cross as bytes and each hop wakes a thread | A whole commit with syncing off is 130 µs on the PC. One sync on the second machine is 3 to 7 ms. |
| `Evaluate` on every commit, even on the head | The model's merge function must run: `named` and `tables` check the proposal's stamp. It costs no sync. |
| `GetHead` at every `begin` | One round trip with no sync (13 µs measured). |
| The seal goes through the lookup service for a set of one | The cost of a seal is building the file. The freeze and the id lists are small beside it. |
| The scrub at startup reads every sealed file | It is the only thing that finds damage. With one copy that matters more, even though nothing repairs it. |
| The flush's sync and the log's sync as one | It would need an entry to be durable before its blocks, and a rule for the entry whose blocks a power loss took. Section 14. |

## 8. Changing shape

### What stops a hand copy

Read from the code:

- A block's set is journaled once, in `BlockCreated`, and only `ServerReplaced`
  changes it, one server for another. Nothing makes a set larger or smaller. Raising
  `replication` gives only new blocks more copies.
- A server that registers holding a block whose set does not name it is sent `Drop`
  and deletes the block.
- A partition's members are journaled once, in `PartitionCreated`, and never change.
  A reply from a server that is not a member is ignored.
- No file in a block server's or a partition server's directory names the server.
  Sealed copies are byte for byte the same on every server, and a log file holds no
  address. So the files can be copied; it is the journal that must be told.

### The rule

A reshape runs **with the system stopped**, reads the source **without changing
it**, and writes **a new directory**. It goes **between whole shapes** only.
**(agreed)** (assumption 6.)

- *Stopped*, because sets and member lists then need no protocol for changing under
  load. Changing members while a system runs is Raft's membership change, which the
  partition plan leaves for later (its section 18).
- *A new directory*, because then a crash at any point leaves the source as it was,
  and the unfinished target has no shape file and cannot be started. It costs disk
  space: the source and the target exist together. Section 14 lists a reshape in
  place.
- *Whole shapes*, because then every server holds everything and there is no
  question of which blocks go where. A system that is not whole is refused.
- A reshape to the same shape is a checked copy, which is a backup.

### Two journal records

```rust
// lookup/journal.rs
BlockServers { block_id: u64, servers: Vec<NodeId> },          // the block's set, whole
PartitionMembers { partition_id: u64, members: Vec<NodeId> },  // the partition's members, whole
```

**(agreed)** (assumption 7.) On replay each replaces the list. `BlockServers` also drops the holders that are no
longer in the set. Only a reshape writes them; the lookup service never does, so the
rule that sets do not change while a system runs still holds. The target's journal
is the source's valid records followed by the new ones, so replay does the rest as
it does now.

### The steps

For a source of shape (b, p) and a target of (b', p'):

1. Take the source's lock. Refuse a missing shape file, a shape that is not whole, a
   journal that does not fit it, and a target that exists and is not empty.
2. Replay the source's journal, read-only.
3. **For each block**, settle what every target server will hold:
   - If a source server has a sealed file that passes its whole-file check, that
     file. Where the journal records a sealed version, the copy must be that
     version.
   - Otherwise the union of the source servers' open files: every allocation any of
     them holds whole, as a seal keeps the union. Two copies of an id with different
     checksums are refused. The result is frozen if any copy is, and incomplete only
     if every copy is.
   - A block the journal has as `Sealing` is handled by the same two rules, and the
     seal goes on when the target starts. A block with neither a sound sealed file
     nor an open file anywhere is refused, by id.
   - Temporary files (`.build`, `.fetch`) and `.corrupt` files are not copied, and
     the `.corrupt` ones are reported.
4. Write `block-0` to `block-(b'-1)` in the target, each with every block and with
   the lowest-numbered source server's `existing_below`. Sync each file.
5. **For each partition**, read the log from every source member that has one. At
   least a majority of the members must have one. Take the most advanced, by the
   lookup service's own rule: the later epoch of the last entry, then the longer
   log. Copy its valid records to `partition-0` to `partition-(p'-1)`. Sync each.
6. Write the target's `lookup/lookup.journal`: the source's valid records, then
   `BlockServers` for every block, `CopyHeld` for each sealed block and each target
   server not already a holder, `PartitionMembers` for every partition, and
   `EpochStarted` for every partition, with an epoch above the journal's and above
   every promise and vote in the copied logs. Sync it.
7. **Check the target** by reading it back: replay its journal, and for every block
   and every server check the sealed file's checksum or the open file's entries, and
   for every partition and member the log's last entry.
8. Write the target's shape file. Release the lock. Report what was copied, what was
   left behind, and the two shapes.

`EpochStarted` leaves each partition with no primary, and the lookup service starts
an epoch for such a partition at its first tick, so the target elects when it
starts.

### What a crash leaves

| The reshape stops | The source | The target |
| --- | --- | --- |
| At any step before 8 | Untouched | No shape file: `Magoi::local` and a second reshape both refuse it. Delete it and run again. |
| During step 8 | Untouched | The shape file is renamed into place or it is not. |

### Why the copies are right

- **Sealed blocks.** Every copy of a sealed version is the same bytes, named by
  length and checksum, and the reshape checks the copy it takes.
- **Open blocks.** A write is acknowledged only when every server of the set stored
  it, so any copy not marked incomplete holds every acknowledged allocation, and the
  union holds at least that. An allocation in the union that was never acknowledged
  is never referenced: its client wrote it again under another id.
- **Logs.** An entry is committed once a majority holds it. The most advanced log
  among a majority holds every committed entry, which is why the lookup service
  appoints its holder. It may also hold entries that were appended and never
  committed, and the reshape keeps them, exactly as a change of primary does. A
  client that was told `InDoubt` finds its answer with `resume`.
- **Votes.** A copied log carries its source's promise and vote, so every target
  member has voted alike. The new epoch is above them all.
- **Promotion from the single shape** is the simplest case of each rule: one copy of
  every file, copied to every new server.

These are arguments from the code as read. Section 9's tests are what check them,
with every case of a block part way through its seal among them.

### The tool

```
admin shape DIR                      # the recorded shape, and whether the journal fits it
admin reshape SOURCE TARGET --servers N    # to the whole shape with N servers of each kind
admin reshape SOURCE TARGET --block-servers B --partition-servers P
```

**(agreed)** (assumption 8.) A second binary, `src/bin/admin.rs`, over one library
call (section 11). The root
`Cargo.toml` gets `default-run = "load"`, so `cargo run --release -- all` still runs
the load tool.

### The document

`docs/operations.md`, for whoever runs a system **(agreed)** (assumption 9). It is
not part of the client guide, which leaves replication out on purpose. It holds:

1. The shapes: what the single shape gives up and what it costs less.
2. Starting and stopping; the lock; the shape file and the refusals of section 5.
3. **Backup**: stop the system, then `admin reshape` to the same shape (a checked
   copy), or copy the directory with any tool. How to restore.
4. **Promoting**, step by step: stop, `admin shape`, `admin reshape`, start the
   target with the matching `LocalConfig`, what to check, when the source can go.
5. **Demoting**, the same, and what is given up.
6. What each refusal means and what to do about it.
7. What a single copy means for damage (section 6), and what the `.corrupt` file is.
8. What does not exist: servers on other machines, reshaping a running system,
   reshaping in place, shapes that are not whole.

Each procedure in it is run as written before it goes in, as the client guide's
snippets are.

## 9. Tests

### The single shape

- `magoi/tests/local.rs`: `single()` starts, commits, stops, starts again and reads;
  the same with syncing on and threads committing; a restart after a stop part way
  through a seal.
- `cluster_tests/` on a `SimCluster` with one block server and one copy: the seal of
  a set of one; the server losing power while appending, while frozen, while its
  disk worker builds, and after the build before the lookup service records it; a
  block cut back by a power loss (so marked incomplete) and then sealed.
- The cluster model test and the partition model test each gain a run in the single
  shape: the one server crashes and loses power at random, and after each restart
  every acknowledged write and every committed entry must be there.
- `test_support`: `SimCluster` and `client_cluster_with` take a shape.

### The shape file

A new directory records its shape; a matching config starts; each mismatch, more
servers among them, is refused with `InvalidInput` and starts nothing; a directory
with `lookup` and no file is refused; a damaged file is refused.

### One copy and damage

A test that damages the only sealed copy and pins what happens today (section 6):
the `.corrupt` file, the block left `Sealing`, the reads that fail, and that every
other block still reads. If the run shows something else than section 6 says, the
notes say so and the document follows the run.

### The wait for a primary

On the simulator: a partition just created is usable within a few pauses, the pause
grows to its bound when no primary comes, and `commit_timeout` still ends it.

### One sync for a flush

- `block_store`: the default `write_linked` against `write_many` on the memory
  store, for chains, trees and a failure at every position.
- `block_store/cluster/tests/`: one window for a tree; a block that fills part way,
  so that some blocks move and those that link to them are sent again; a server
  silent for part of a window; every result's key read back and each link checked.
- `btree`: the model test and the failure-injection tests pass unchanged on
  `TestStore`, which keeps the default. `model_on_a_cluster` runs the new path.
- A `SimCluster` test that a flush of a tree with two levels of branches sends its
  frames before any `Written` arrives, and is covered by one sync.

### Reshape

- Single to three and back, and three to five: before and after, every partition's
  head, every entry's root and every record read the same. The promoted system then
  loses one server and still commits. The demoted one commits and seals.
- Sources stopped at awkward points: a block frozen, built and not recorded, sealed
  with one holder; a log with an entry appended and not committed; members whose
  logs differ.
- Refusals: a running source, a target that is not empty, a shape that is not whole,
  a journal that does not fit its shape file, a block with no sound copy, fewer logs
  than a majority.
- The reshape stopped after each step: the source's files are byte for byte what
  they were, and the target does not start.
- The journal's two new records: replay, and a journal cut inside one.

### Tests I expect to change

- The seeded partition tests take other schedules with the growing pause. Their
  checks should not change. The two baseline tests have no partition client
  (checked) and must pass unchanged.
- The throughput plan's test that a flush sends each level's writes together now
  checks one window for the whole flush.
- `a_directory_in_use_and_too_few_servers_are_refused` gains the shape refusals.

### Checking the tests

As the sync-thread plan did. With `DB_BREAK_HOLD_RULE=1` the single-shape crash tests
must fail, each on data it was told was safe: with one copy no other server can hide
a lost write. Then mutations of the build, one at a time: a `write_linked` that
leaves a moved child's old key in its parent; a reshape that takes the shortest log;
one that skips `BlockServers`; one that writes the shape file first.

## 10. Measuring

On the second machine, as `docs/remaining_work.md` section 6 describes: the `dd`
probe before and after each run, two rounds, and the things compared taken in turn
within one script.

- **The load tool gains `--servers N`** **(agreed)** (assumption 15; default 3): that many block servers, copies,
  partition servers and members in its own cluster, and the matching shape for the
  scenarios that use `Magoi::local`. The first line of a report shows it.
- **Build step 2**, the single shape against the default, on the code as it stands:
  - `all`, and `commits` on its own, with 1, 4 and 16 clients;
  - `tables` and `tables-writers` with their defaults;
  - reads beside writers on sets written again with `--servers 1`, at the sizes of
    the two warm sets kept there (2 GiB and 256 MiB), and at a size larger than
    memory if the disk has room for one (the kept sets have three copies, and the
    cold one is 122 GiB);
  - for each run, each server's syncs for each commit or write, from the counters
    the tool already prints, and the slowest commit;
  - then, in the single shape only, `open_pool_size` 1 against 2, `read_workers` 0
    against 4, and the sync thread on against off (section 7.3).
- **Build step 4**, `write_linked` against the binary from before it, in both shapes:
  `flushes`, `commits`, `tables` and `tables-writers`.

**Bars** **(agreed)** (assumption 14).

- Section 7.3: a setting goes into the preset only if it is better in both rounds by
  more than the probe's spread, and worse in no run. Otherwise the default stays.
- Section 7.2: counted, the block server's syncs for one commit of one client fall to
  one, on a tree with at least two levels of branches. Timed, that commit's p50 on
  the second machine falls by at least half of one sync's time for each level it no
  longer waits for, and nothing in `all` is worse beyond the disk's noise. **If it is
  missed**, the flush goes back to a level at a time, `write_linked` is taken out,
  and the notes say what was measured.

## 11. Configuration and calls

```rust
// db::magoi
pub struct Shape {
    pub block_servers: usize,
    pub partition_servers: usize,
    pub replication: usize,
    pub partition_replication: usize,
}
impl Shape {
    pub fn single() -> Self;
    pub fn whole(block_servers: usize, partition_servers: usize) -> Self;
    pub fn is_whole(&self) -> bool;
}

impl LocalConfig {
    pub fn single() -> Self;
    pub fn shape(&self) -> Shape;
}

/// The shape a directory records, and whether its journal fits it.
pub fn shape_of(dir: impl AsRef<Path>) -> Result<ShapeReport, Error>;

/// Makes `target`, a system of shape `to`, from the stopped system in `source`.
pub fn reshape(source: impl AsRef<Path>, target: impl AsRef<Path>, to: Shape)
    -> Result<Reshaped, Error>;

// BlockStore
fn write_linked(&mut self, blocks: &mut [LinkedBlock]) -> Vec<Result<BlockKey, BlockStoreError>>;
```

Every failure of `shape_of` and `reshape` is an `Error::Io`, as `Magoi::local`'s are.
No default changes but the partition client's pause (section 7.1).

## 12. Files

| File | Change |
| --- | --- |
| `src/magoi/local.rs` | `single()`, `shape()`, the shape file and its check |
| new `src/magoi/shape.rs` | `Shape`, the file's format, `shape_of` |
| new `src/magoi/reshape.rs` | `reshape` and its report |
| `src/lookup/journal.rs`, `lookup.rs`, `lookup/partitions.rs` | the two records and their replay; a read-only replay for the reshape |
| `src/block_server/open.rs`, `sealed.rs` | reading a file's entries and checking a sealed file from outside a server; writing a union |
| `src/partition/log.rs` | reading a log's last entry, promise and valid length from outside a server |
| `src/partition/client.rs` | the growing pause |
| `src/block_store.rs`, `block_store/cluster.rs` | `write_linked`, its default and the cluster client's |
| `src/btree/flush.rs`, `btree/access.rs` | the flush as one linked call |
| `src/test_support.rs` | a shape for `SimCluster` and the clients' setup |
| `src/cluster_tests/`, `src/partition_tests/`, `src/magoi/tests/` | section 9 |
| new `src/bin/admin.rs`; `Cargo.toml` | the tool; `default-run` |
| `src/bin/load/` | `--servers` |
| new `docs/operations.md` | section 8's document |
| `docs/client/introduction.md` | section 4: `single()`, the shape rule and its refusals; "Settings for speed" |
| `CLAUDE.md`, `.claude/rules/` | below, in the last build step |

No wire message is added. One file is new (`magoi.shape`) and one format changes
(the lookup journal gains two record kinds). A directory from before the plan is
refused (section 5).

## 13. Build order

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings` and
`cargo fmt --check` passing, and with a report. Steps 2 and 4 are gates: each ends
with numbers from the second machine and waits for your answer.

1. **The single shape, tested.** `Shape`, `single()`, the shape file and its check;
   the shape for `SimCluster`; section 9's tests of the single shape, of the shape
   file and of damage with one copy; the check with `DB_BREAK_HOLD_RULE`. No gate.
   The client guide's introduction is updated here, since `LocalConfig` changes.
2. **Measure.** `--servers` in the load tool, then section 10's runs. **Gate:** you
   see the single shape beside the default, the syncs for each commit, and the three
   settings, and say which of 7.2 and 7.3 go ahead.
3. **The wait for a primary** (section 7.1). It is measured already and does not
   wait for the gate; it comes after step 2 only so that step 2 measures the code as
   it stands.
4. **One sync for a flush** (section 7.2), if you said so at step 2.
   1. `write_linked` with its default, and the tree's flush on it. Every existing
      test passes with nothing behaving differently.
   2. The cluster client's own, with its tests.
   3. Count, then measure. **Gate:** the bar of section 10.
5. **The preset's settings** from step 2, and the guide's "Settings for speed".
6. **Reshape.**
   1. The two journal records and the read-only replay.
   2. Reading block files and logs from outside a server.
   3. `reshape` and `shape_of`, with section 9's tests and mutations.
   4. `admin`.
7. **The document and the tidy-up.**
   - `docs/operations.md`, each procedure run as written.
   - `CLAUDE.md`: the shapes under "Project" or "Tech stack", the second binary and
     `default-run` under "Commands", `docs/operations.md` under "Three kinds of
     work", and "Plans not built yet".
   - `.claude/rules/`: `magoi.md` (`single()`, the shape file, `reshape`),
     `block-services.md` (the journal's records, the single-shape tests),
     `block-store.md` and `btree.md` (`write_linked`, the flush), `partition.md` (the
     pause), `load-tool.md` (`--servers`), `client-guide.md` (the row for
     `LocalConfig`, and that the operator's document is outside the guide).
   - `docs/remaining_work.md`: section 1, and the items this plan closes or adds.

## 14. Later

Not part of this plan:

- **Servers on other machines.** Real sockets (throughput plan, section 12). A
  promoted system's directories are laid out one for each server, so each could move
  to a machine of its own once servers can be reached there.
- **Reshaping a running system**: changing a partition's members and a block's set
  under load (the partition plan's section 18 lists replacing lost members).
- **Reshaping in place**, for a system too large to hold twice. It needs a record of
  intent and steps that can each be run again.
- **Shapes that are not whole** as a reshape's source or target, and **adding
  servers to a system** without a reshape.
- **Reading the sound chunks of a damaged sealed file** when it is the only copy.
- **Telling the application that a service has stopped**, with its error, instead of
  timeouts.
- **The flush's sync and the log's sync as one**, with the throughput plan's
  pipelined commits.
- **The partial flush on `write_linked`.**
- **A system without the lookup service**, for a single shape that will never be
  promoted.
- **Shortening the commit log**, which the partition plan marks as one to settle
  before any use beyond exploring, and which a long-lived local installation meets
  first.

## Assumptions to confirm

**Your answers.** On 24 November 2026 you accepted all fifteen as written. Where one
offered a choice, that is the choice I proposed: the lookup service and epochs stay
(2), no number of a shape changes but by a reshape, which ends starting a system with
more servers than before (4), the preset's heartbeat timeout is out of reach (5), the
reshape's journal is the source's with two new records after it (7), and the tool is a
second binary (8). Each point is marked **(agreed)** where the plan states it.

The first two change or reinterpret what you asked for, so they come first.

1. **What promoting means.** To several servers of each kind in one process, since
   nothing else exists (section 8). Had you meant servers on several machines, the
   reshape here is the first half of that, and the second half is the sockets work.
2. **"No Raft" means no replication, not no epochs.** The lookup service stays as a
   third thread, a partition has a member list of one, and each start elects that
   member (sections 3 and 7.4). The alternative is a single shape with no lookup
   service, which breaks "the same system in another shape" and is in section 14.
3. **The preset is `LocalConfig::single()`**, and the default stays three of each.
4. **A shape file**, and the refusals of section 5: a directory from before the plan
   is refused, and none of the four numbers changes but by a reshape. That ends
   starting a system with more servers than before, which works today. The other
   choice keeps it and accepts that a system grown that way can no longer be
   reshaped.
5. **The preset's heartbeat timeout is out of reach** (section 4). The other choice
   is to leave it at 10 seconds and accept the false alarms.
6. **A reshape is offline, into a new directory, between whole shapes** (section 8).
   It needs room for both systems at once.
7. **Two journal records that only the reshape writes**, rather than a journal
   written afresh from the replayed state.
8. **A second binary, `admin`**, and `default-run = "load"` in `Cargo.toml`. The
   other choice is a library call only, with the document showing a few lines of
   Rust.
9. **`docs/operations.md`** as the place for the procedures, outside the client
   guide. The guide gains only `single()` and the shape rule.
10. **The growing pause** (section 7.1) changes the partition client for every shape,
    and the schedules of seeded partition tests.
11. **`write_linked`** (section 7.2) adds an operation to `BlockStore` and replaces
    the agreed write of a level at a time (B-tree plan, item 15; throughput plan,
    section 7).
12. **Damage with one copy is pinned and documented, not repaired** (section 6).
13. **A stopped service stays silent** in this plan (section 6).
14. **The gates and their bars** (sections 10 and 13), on the second machine. Step 2
    needs a data set written there in the single shape.
15. **The load tool's `--servers N`** sets all four numbers together, so it measures
    whole shapes only.

## Implementation notes

### Build step 1: the single shape, tested (24 November 2026)

**Built.**

- `src/magoi/shape.rs`: `Shape` (`single`, `whole`, `is_whole`, and a `Display` that
  names the four numbers), the shape file `magoi.shape` (`DBSH`, version 1 as a `u32`,
  the four numbers as `u32`, CRC-32C over the rest; written as `magoi.shape.tmp`,
  synced, renamed), and `settle`, the check. `db::magoi::Shape` is public; `shape_of`
  waits for step 6, which brings the journal's read-only replay.
- `LocalConfig::single()` and `LocalConfig::shape()`. The preset is the default with
  the four numbers at 1 and `heartbeat_timeout` at `u32::MAX` seconds; nothing else
  differs (pinned by a test).
- `Magoi::local` takes the lock, then settles the shape, then opens the lookup
  service, which makes `lookup/`. So a start that stops after writing the file
  leaves a directory with a shape file and no `lookup/`, which the next start checks
  against the file: the plan does not say; this is my choice. A shape that is not the
  whole one is accepted here (only a reshape refuses it). The refusals: another shape
  is `InvalidInput`, naming both shapes and `docs/operations.md`; a damaged file, and
  `lookup/` with no file, are `InvalidData`. The rustdoc of `Magoi::local` no longer
  says a restart may have more servers.
- `test_support`: `SimCluster::with_shape`, `client_cluster_shaped` (which
  `client_cluster_with` now calls with the default shape), `single_lookup_config`
  (the simulator's lookup settings with the preset's two counts and its heartbeat
  timeout, so that no server is ever taken as lost in the single-shape tests, as in
  the preset), and `SINGLE_CRASH_ONE_IN`.
- `SimNetwork::crash_on_step`, new: `crash_on` fires only in a step that leaves a file
  unsynced, and the steps of a seal either sync their writes in the handler (the
  freeze, the rename of the built file) or write nothing (handing the build to the
  disk worker), so it never fired there.
- `magoi/tests/support.rs` now holds `quick()`, which `local.rs` and the new
  `shapes.rs` share.

**Tests.** `magoi/tests/shapes.rs`: the preset; the single shape commits, stops and
starts again; four threads committing with syncing on, then a restart; a restart after
a stop part way through a seal; a damaged shape file and a system without one.
`magoi/tests/local.rs`'s `a_directory_in_use_and_too_few_servers_are_refused` gained
the five shape refusals (more block servers, more partition servers, fewer copies,
fewer members, the single shape), each starting nothing. `magoi/shape.rs`: the file
reads back, and a flipped byte or a cut anywhere is `InvalidData`.
`cluster_tests/single.rs`: a set of one seals; the server loses power while appending,
while frozen, while its disk worker builds, and after the build before the lookup
service records it; a block cut back by a torn entry (marked incomplete) is sealed;
damage to the only sealed copy. `cluster_tests/model.rs` and `partition_tests/model.rs`
each gained `the_model_in_the_single_shape` (six and three seeds); the partition model
test's body became `run_model(seed, single, totals)`. `cargo test` passes (860 tests
in `db`'s library), and so do clippy and `cargo fmt --check`.

**What the runs showed.**

- **Damage with one copy goes as section 6 read it** (pinned by
  `damage_to_the_only_sealed_copy_loses_the_block`): the scrub renames the file
  `.corrupt`; the block is `Sealing` ten seconds later and still twenty seconds later;
  the server holds an empty open file for it, frozen and marked incomplete; a read of
  any of its allocations is `NotFound`; every other block reads.
- **A read has two tries in the single shape.** The block client asks each server of
  the set, twice. With one server, a dropped frame each time or a server starting
  again gives `Unavailable` where three servers would have answered. The single-shape
  cluster model run asks such a read again (counted: one or two in six seeds), and
  the partition model test now reads each entry's write set through `patiently`, as
  it already read the records. Data that is lost is `NotFound` every time, and the
  checks that ask again pass. Not changed in the client: noted for the document.
- **Crash rates.** At `CRASH_ONE_IN` (one step in 4,000) the single-shape runs crashed
  too seldom to catch a broken hold rule. The partition model's single runs crash one
  step in 500 (`SINGLE_CRASH_ONE_IN`); the cluster model's one in 150, since a write
  is only one step in about seventy there. At 150 the partition model's setup helpers,
  which do not ask again, fail (`NoServers` at `create`).
- **The stop part way through a seal** is not timed by the test, which goes on for up
  to eight rounds until a stop has found a frozen block with no sealed file. On the
  development PC every one of five runs found one in each of its two rounds.

**The check with `DB_BREAK_HOLD_RULE=1`.** These fail, each on data it was told was
safe: the power loss while appending (the allocation is not on the server), the cluster
model's single run (an allocation missing from the server, seed 1 round 7) and the
partition model's single run (a block of a committed entry's tree `NotFound`). These
pass with the rule broken, as they should: the three tests of a seal's steps (nothing
in those steps waits for the hold rule: the handler syncs what it writes), the
cut-back block (its torn entry was never acknowledged), the damage test, and the tests
on `Magoi::local` (clean stops, so nothing is cut).

**The guide.** `docs/client/introduction.md` section 4: `LocalConfig::single()`,
`shape()` and `Shape`, and the shape rule with its two refusals, pointing to
`docs/operations.md` as outside the guide. The snippet and both refusals were run in a
throwaway example.

### Build step 2: measuring (24 November 2026)

**Built.** The load tool's `--servers N` (default 3): that many block servers, copies,
partition servers and members in its own cluster, and for the scenarios on
`Magoi::local` the matching config (`LocalConfig::single()` at 1, so the preset's
heartbeat timeout too). The first line of a report names the shape. Two more options,
which section 10's settings runs need and the plan did not list: `--open-pool N` (the
lookup service's `open_pool_size`, shown on the first line), and `--clients` for
`commits` (each count on one partition and on a partition each, in place of 1/1, 4/1
and 4/4). The load tool's own cluster gets no shape file, as section 5 says.

**The runs.** The tree as it stood after step 1 and `--servers` (before step 3) was
copied to the second machine as `~/db_work/db-single` and built there. The script is
`~/db_work/single-step2.sh`; results go to `~/db_work/results/single/`. It writes four
data sets in `~/db_work/single1` and `~/db_work/single3` (256 MiB of 4 KiB and 2 GiB of
64 KiB allocations, in each shape, so that the two shapes read sets of the same size;
the kept `warm` set has grown to 38 GiB on disk from earlier runs' writers) and a 40
GiB set of 4 KiB allocations in the single shape beside the kept 122 GiB cold set,
then two rounds of: `all`, `commits --clients 1,4,16`, `tables` and `tables-writers`,
each in both shapes in turn; `read-data` with 4 readers on each warm set missed and
cached and on the cold sets missed, both shapes in turn; and in the single shape,
`--open-pool 1`, `--read-workers 0` and `--sync-thread` against the single-shape runs
just made. A `dd` probe before and after every run.

**How they ran.** Not quite as above; two scripts, 13:51 to 16:07.

- **The 40 GiB single-shape set failed at the first attempt**, with "Too many open
  files" after 198 s: with syncing off the one disk worker fell behind the seals and
  about 1,020 open blocks piled up against the limit of 1,024
  (`docs/operations.md` section 9). It was written again with `ulimit -n 65536`, at
  183 to 200 MiB a second, as were all later runs.
- **A set just written in the single shape is mostly unsealed**, for the same reason,
  and reads of open blocks are answered on the server's thread, not by read workers.
  Round 1's reads of the fresh sets were set aside
  (`results/single/round1-reads-unsettled/`) and the load tool gained `settle DIR`,
  which starts a set's cluster and waits until every block is sealed. It took 25 s
  for the 2 GiB set in the single shape against 1.6 s in the default, and 734 s for
  the 40 GiB set. Every fresh set was settled before it was read.
- **The report gained each service's count of syncs** (`N syncs` on its batches
  line), from 14:29: round 1 of the four scenarios ran without it.
- The second script, `~/db_work/single-step2b.sh`, ran round 2 of the scenarios, the
  reads in two rounds on settled sets, and each setting beside a baseline run made
  just before it, in two rounds. The cold sets compared are the single shape's 40 GiB
  of 4 KiB allocations (41 GiB on disk) and the kept set (137 GiB on disk, three
  copies).
- **The disk was slower during the shape rounds than during the settings runs, and
  the probe showed it.** `all`'s writes of one client in the single shape ran at 206
  to 274 a second in the three runs whose first probe took 1.9 to 2.4 s (both shape
  rounds among them), and at 530 to 628 in the nine whose probe took 0.6 to 0.9 s,
  same binary and command. So the shapes are compared run against run, and each
  setting only with the baseline just before it. The probes, 500 synced 4 KiB writes,
  took 0.57 to 2.45 s around the compared runs (1.1 to 4.9 ms a write), most of them
  0.6 to 1.0 s.

**The single shape beside the default**, round 1 and round 2 (a second, unless said;
commits are `clients/partitions`):

| | Single shape | Default |
| --- | ---: | ---: |
| `commits` 1/1 | 156, 168 (p50 5.7, 5.4 ms) | 122, 118 (p50 7.6, 7.3 ms) |
| `commits` 4/1 | 132, 131 | 98, 42 |
| `commits` 4/4 | 256, 275 | 198, 147 |
| `commits` 16/1 | 139, 121 | 97, 98 |
| `commits` 16/16 | 612, 622 | 365, 452 |
| `all`, writes of 4 KiB: 1, 4 and 16 clients | 209, 206; 377, 391; 1,283, 1,221 | 117, 202; 217, 232; 814, 865 |
| `all`, a 16 MiB tree flushed whole: 4 MiB window; one block | 406, 252 ms; 7.5, 6.6 s | 565, 615 ms; 20.2, 20.4 s |
| `all`, seals: blocks sealed of those written in 20 s | 11 of 13, 13 of 15 | 7 of 9, 6 of 8 |
| `tables`, the eight tables loaded with 1,000,000 rows, with the commit | 3.0 to 6.7 s | 3.9 to 8.9 s |
| `tables`, `insert tx` p50 | mostly within 10% of the default's; `plain` at 100,000 rows 12.3, 11.9 ms; `three` at 100,000 rows 16.9, 27.0 ms | `plain` at 100,000 rows 26.6, 25.3 ms; `three` there 16.0, 18.9 ms |
| `tables-writers`, 1, 4 and 8 writers | 75, 76; 50, 48; 51, 52 | 69, 68; 44, 44; 46, 45 |

Reads, 4 readers, rounds 1 and 2: alone, then beside 4 writers (reads; the writes):

| Data set | Single shape | Default |
| --- | --- | --- |
| 256 MiB of 4 KiB, missed | 16,421, 16,535; 1,238; 826 and 1,181; 797 | 9,214, 9,160; 1,031; 411 and 843; 343 |
| 256 MiB of 4 KiB, cached | 28,013, 28,319; 1,041; 706 and 1,197; 799 | 26,428, 26,359; 1,052; 414 and 1,028; 394 |
| 2 GiB of 64 KiB, missed | 1,506, 1,525; 674; 462 and 652; 447 | 2,643, 2,530; 452; 215 and 415; 198 |
| 2 GiB of 64 KiB, cached | 6,208, 5,545; 670; 416 and 743; 476 | 4,828, 3,353; 479; 215 and 465; 214 |
| cold, 4 KiB, missed | 7,378, 7,379; 1,299; 849 and 1,081; 732 | 7,100, 7,107; 887; 372 and 860; 362 |

- The single shape is faster almost everywhere: commits by a quarter or more, writes
  beside readers about twice as fast, flushes 1.4 to 3 times.
- **One exception, not explained:** reads alone of the 2 GiB set of 64 KiB
  allocations, missed, run at 1,455 to 1,525 a second in the single shape in all six
  runs (the two rounds and the four settings baselines), against 2,530 to 2,643 in the
  default. Both have 4 readers, so at most 4 reads in flight, which the single
  server's 4 read workers cover as the default's 12 do; the default spread them evenly
  over its three servers. The 4 KiB sets do not show it.

**The syncs for each commit**, from round 2 and the settings baselines:

- **One client on one partition:** the block server syncs 2.80 to 2.84 times a
  commit and the partition server once. In the default each block server syncs 2.43
  to 2.77 times and each member once. A sync's p50 was 1.18 ms (single) and 1.31 ms
  (default), beside a commit's p50 of 5.4 and 7.3 ms.
- 4 clients on one partition: 4.35 to 4.43 block syncs a commit (3.52 in the
  default), since commits that lost the race flush again. 16 on 16: 0.44 to 0.51,
  shared between clients (0.61 in the default), and the partition server 0.28 to 0.34 (0.56).
- Writes of one client: one sync each in both shapes; 4 and 16 clients share them
  (0.28 and 0.08 a write in the single shape, 0.38 and 0.10 in the default).

**The slowest commit.** In the shape runs, 31 ms with one client and 173 ms with 16
on one partition (default: 35 and 221 ms); in `tables`, 414 ms (default 236), and in
`tables-writers` 281 ms (default 311). Over every single-shape run with the default
settings, the baselines included, 491 ms, with 16 clients on one partition (p50 250
ms). No commit took near the 2.5 s of section 2. With `--open-pool 1`, one of 1.29 s
(below).

**The three settings** (section 7.3), each against the baseline just before it, round
1 and round 2. The bar: better in both rounds by more than the probe's spread, and
worse in no run.

| Setting | Better | Worse | The bar |
| --- | --- | --- | --- |
| `open_pool_size` 1 (against 2) | `all`'s writes, 4 clients: 1,512, 1,420 against 1,110, 865; 16 clients: 3,640, 3,693 against 2,364, 2,404. `commits` 16/16: 713, 724 against 628, 553 | `all`'s reads beside writers in round 1: 919 against 1,252. Its 4 MiB flush in both: 449, 354 ms against 348, 301. Its commits 4/4 in round 1: 133 against 270, and 4/1 in round 2 with a p99 of 1.27 s | Missed |
| `read_workers` 0 (against 4) | Reads beside writers (the 256 MiB set: 7,297, 7,286 against 1,233, 1,054) | Reads alone fall to a quarter to a half (cold: 1,731, 1,769 against 7,429, 7,437; `all`'s 16 readers 9,563, 9,493 against 31,985, 32,027), and the writes beside readers collapse (the 2 GiB set: 20 and 14 a second against 438 and 436) | Missed |
| `sync_thread` on (against off) | Reads beside 4 writers: 256 MiB set 27,219, 27,151 against 1,012, 1,142; 2 GiB set 2,411, 2,000 against 627, 630; cold 4,131, 3,748 against 940, 1,102. `commits` 4/4: 343, 360 against 280, 162; 16/16: 786, 797 against 359, 624. `all`'s 4 MiB flush: 243, 236 ms against 434, 436 | The writes beside readers on the cold set, in both rounds: 488, 658 against 666, 749. `all`'s writes of 16 clients in round 1: 1,003 against 2,305 (round 2: 3,153 against 2,359); its commits 1/1 in round 1: 81 against 156 (round 2: 152 against 95) | Missed |

- The baselines themselves vary nearly as much as the "worse" column: `commits` 16/1
  ran at 131, 53, 62 and 67 a second in the four baselines, and `all`'s commits 4/4
  at 124 in one. So `open_pool_size` 1's and the sync thread's losses may be noise,
  except the sync thread's writes beside readers on the cold set, which are the loss
  that missed `docs/sync-thread-plan.md`'s step 4 gate. Read as written, the bar keeps
  all three defaults.

**For section 7.2.** One client's commit waits for 2.8 syncs of the block server
where `write_linked` would make it one: at about 1.2 ms a sync, some 2 ms of a 5.4 ms
commit on this machine. With many clients the syncs are already shared (0.5 a commit
with 16 on 16), so the gain would be for few clients. The height of the commits
scenario's tree was not recorded: about 4.9 writes and 2.8 syncs a commit suggest
leaves and two levels of branches written in turn for most of its commits. **Not
counted on a table:** `tables` and `tables-writers` print no service counters, so a
table's syncs a commit are still not known; their `insert tx` p50s, 6 to 28 ms at 10,000
and 100,000 rows and up to 87 ms at 1,000,000, are many times a sync's 1.2 ms.

**Gate:** you said (24 November 2026) that section 7.2 goes ahead, build step 4 with
its own gate, and that the preset keeps all three defaults (`open_pool_size` 2, 4 read
workers, the sync thread off), the bar as written. Step 5 writes the guide's "Settings
for speed" with these trade-offs.

### Build step 3: the wait for a primary (24 November 2026)

Built before step 2's numbers came back, as the plan allows: step 2 measures the copy
on the second machine, made before this step.

**Built.** `partition/client.rs`: a `Backoff` of pauses from 10 ms, doubling up to
half the `request_timeout`, used where the client paused half the `request_timeout`
before: after `primary: None` in `resume` and `ask_primary`, and after `NotReady` in
`ask_primary`. In `resume` the pauses start again once a primary is located. In
`ask_primary` they start again for a primary it has not found before in the call, not
each time the cached primary is read: a primary that keeps answering `NotReady` gets
growing pauses too. That is my reading of "once a primary is found". Every pause is
cut short at the call's deadline, so `commit_timeout` bounds the whole. Not changed:
after a pause for no primary, `ask_primary` asks the lookup service again before each
later try, `NotReady` included, as before.

**Tests.** `partition/client/tests.rs`: the pauses are 10, 20 and 40 ms, then 50 (half
of 100), and 10 and 20 ms for a primary found answering `NotReady`, measured from the
simulated times of the requests; with no primary ever, a read of the head is
`Unavailable` and a commit in doubt, each between 1,000 and 1,010 ms with a 1,000 ms
`commit_timeout`. `partition_tests/commits.rs`: a partition just created, with one
member and with three, gives its head within half the `request_timeout`, the one pause
there was before; it fails on the code before this step. The seeded partition tests,
the model tests among them, pass unchanged (their schedules moved; no check changed),
and so does the rest of `cargo test` (863 tests in the library), clippy and
`cargo fmt --check`. The client guide does not mention the pause; nothing in it
changed.

### Build step 4: one sync for a flush (24 November 2026)

The tree as it stood before this step (steps 1, 3 and 6 built) was copied to the
second machine first, as `~/db_work/db-pre4`, for 4.3's comparison.

**4.1, built.** `block_store.rs`: `LinkedBlock`, `Link` and `write_linked` as section
7.2 has them, with a fuller contract: after a failure, blocks not yet started are not
written, as with `write_many`, and each gets the error of the first block it links to
that failed, else the first failure. A link that names a later block, or bytes past
its own block, panics: the caller's mistake. The default is a public function,
`write_in_rounds`, so that a wrapper can call it through its own `write_many`: each
round is every block whose links are all written, and a round with a failure is the
last. `btree/flush.rs`: the write phase builds one call, the dirty leaves first (their
bytes lent to the call and given back), then each level of dirty branches from the
bottom up, each encoded with its unstored children's references left zero
(`node::encode_branch_linking`) and a link to each; a level's dirty children are the
dirty nodes of the level below in the same order, so each link is the next index of
that level. A node is clean as soon as its result is `Ok`. `btree/access.rs` gains
`write_linked`; the partial flush (`pressure.rs`) is unchanged.

- **One departure from "exactly today's level at a time":** a dirty branch with no
  unstored child links to nothing, so the default writes it in the first round, with
  the leaves, where a level at a time wrote it with its level. No test saw the
  difference.
- **`TestStore` forwards** `write_linked` to the store it wraps when no failure is
  armed (each block one write, as before), and otherwise runs the default's rounds
  through its own `write_many`, so that the failure-injection tests fail the same
  blocks. Without the forward, `model_on_a_cluster` would never reach the cluster
  client's own call; it now asserts that it did.
- Tests: `block_store/tests.rs` (new): the default against `write_many` on blocks
  without links, a chain, 40 seeded trees with branches over nothing now and then, a
  failure at every position of each (the results, the rounds sent, and every stored
  block read back with its links' keys checked against an oracle), and the two
  panics. The whole suite passed unchanged at the end of 4.1 (877 tests in the
  library).

**4.2, built.** `block_store/cluster.rs`: `write_window` is generic over a `Window`
(`Plain` for `write_many`, which sends exactly the frames it did, and `Linked`).

- **Ids are chosen per window, not for the whole call** (section 7.2 says "for the
  whole call"): a call larger than `max_in_flight` goes in windows, as `write_many`'s
  does, and a window's links to earlier windows get those blocks' final keys before
  it is sent. Inside a window, each attempt gives every block still to write an id in
  the current block, writes the ids in, and sends them all at once.
- After an attempt, a block is stored *for good* if it is stored and so is every block
  of the window it links to. One stored holding a key that moved is written again
  under a new id with the new key (`ClientStats::relinked`, new), and its copy stays
  behind, never referenced. Only blocks stored for good enter the cache and
  `ClientStats::writes`.
- **Termination:** a block written again only for a key that moved uses no try, and a
  `Full` is excused (the window running on into the next block) only when the block
  stored something for good, not merely stored something. So each attempt either
  stores a block for good or uses a try of every block it failed to store.
- Tests: `windows.rs`'s `a_flush_sends_each_levels_writes_together` became
  `a_flush_goes_in_one_batch` (one batch for a tree with at least two levels of
  branches, and, with 10 ms syncs, an edit's flush in under three syncs, where a level
  at a time takes one a level), and new: a tree in one window and in windows of 200
  bytes (`a_tree_goes_in_one_window_with_its_links`), a block that fills part way so
  that the middle of three blocks moves and the last, which links to it, is written
  again holding its new key while its first copy holds the old id
  (`a_block_that_fills_part_way_sends_the_moved_blocks_and_their_parents_again`), and
  a server losing power at the 1st, 3rd and 8th write of a window
  (`a_server_losing_power_part_way_through_a_window_loses_no_link`). Each reads every
  result back from every server of its block and checks each link.
- **The mutation** of section 9, a stored block counted good though a block it links
  to moved, so that its parent keeps the old key: `a_block_that_fills_part_way_...`
  and `model_on_a_cluster` fail.
- **One test changed for a reason of its own:** `sources_stopped_at_awkward_points`
  (step 6) found one of its three open-pool blocks sealed, since the commits' flushes
  now fill blocks in another order; its source now has blocks of 64 KiB, so that none
  fills and the three block clients write to the three blocks of the open pool.
- The whole suite, clippy and `cargo fmt --check` pass (880 tests in the library).

**4.3, the count, on the development PC** (`load commits`, which now prints the
height of partition `p0`'s tree at the end of each run): one client on one partition,
on a tree with two levels of branches above its leaves, made 5,184 commits in the
single shape with 5,195 block-server syncs, **1.00 a commit**, where step 2 counted
2.8; the partition server one a commit, as before. In the default shape the three
block servers synced 1.02, 1.68 and 1.07 times a commit: the frames of a commit reach
a server together, but its runner may wake for the first before the rest are queued,
and then takes them in two batches, each with its sync.

**4.3, timed on the second machine.** `~/db_work/single-step4.sh` (results in
`~/db_work/results/step4/`): the binary from before this step (`db-pre4`) against this
step's (`db-step4`), in both shapes, `all`, `commits` with 1, 4 and 16 clients,
`tables` and `tables-writers`, two rounds, pre4 first in round 1 and step4 first in
round 2, with the `dd` probe around each run.

- **The bar's row, one client on one partition.** Its threshold is half of pre4's
  block-server sync p50 for each sync a commit no longer waits for: 2.8 a commit fell
  to 1.00 in both shapes, so about 1.8 syncs, 1.1 to 1.4 ms. The script's two rounds
  disagreed. In the single shape 16.81 to 5.06 ms in round 1 (pre4's run had a slow
  disk: its probe 1.56 s, its syncs 3.41 ms at p50) and 5.61 to 4.97 ms in round 2, a
  fall of 0.64 ms, a miss; in the default shape 9.18 to 6.85 ms, a pass, and 6.62 to
  7.00 ms, a rise. So a series of that row alone followed (`~/db_work/series41.sh`,
  results in `~/db_work/results/step4-series/`): six pairs in each shape, the two
  binaries alternating, each pair's threshold computed from its pre4 run before the
  results were read.

  | Shape | Pairs that pass | Median fall | Median threshold | p50, pre4 → step4 | p99 | Commits a second |
  | --- | --- | --- | --- | --- | --- | --- |
  | single | 4 of 6 | 1.74 ms | 1.20 ms | 5.73 → 4.63 ms | 12.24 → 7.10 ms | 153 → 234 |
  | default | 4 of 6 | 1.62 ms | 1.22 ms | 7.58 → 5.94 ms | 14.42 → 10.16 ms | 122 → 166 |

  (Medians of the six runs of each.) The four misses fell 0.04 to 0.76 ms against
  thresholds of 0.85 to 1.20 ms.
- **Where the time went in the misses.** Within one run, the block server's and the
  partition server's syncs and the handlers this step does not touch (`Read`,
  `Verdict`) are fast or slow together, and they vary between runs of one binary by up
  to 70% (pre4's block sync 0.92 to 1.57 ms at p50, `Verdict` 12 to 45 µs). Each miss is
  a pair whose pre4 run fell on a fast spell (block sync 0.92 to 1.31 ms) and whose
  step4 run on a slow one (1.57 to 1.84 ms). Over the series step4's syncs were slower
  than pre4's: the block server's 1.64 against 1.31 ms (single) and 1.57 against 1.38 ms
  (default), and the partition server's, which this step does not change, 1.38 against
  1.18 ms and 1.38 against 1.31 ms. The same held for the `flushes` scenario's flush a
  block at a time, which syncs once a block with either binary (1.70 against 1.44 ms in
  round 2). So part of each saved sync comes back as slower syncs and handlers. Since
  the partition server's syncs slowed too, the cause looks like the machine (doing less
  for each commit, it runs slower) rather than the bytes a sync covers, but that was
  not measured further.
- **The rest of `commits`** (the script's rounds 1 and 2): commits a second, pre4 →
  step4.

  | Clients/partitions | Single shape | Default shape |
  | --- | --- | --- |
  | 4/1 | 87, 129 → 213, 191 | 43, 100 → 128, 57 |
  | 4/4 | 256, 270 → 439, 449 | 161, 194 → 286, 255 |
  | 16/1 | 129, 135 → 199, 192 | 96, 97 → 133, 129 |
  | 16/16 | 625, 623 → 785, 792 | 461, 458 → 555, 558 |

  With 4 or 16 clients on one partition, block syncs a commit fell from between 3.5
  and 4.4 to about 1.9.
- **`tables`**: whole-transaction inserts (`insert tx`, the median p50 of its 66 rows)
  12.74 and 12.59 to 7.46 and 7.89 ms in the single shape, 14.03 and 14.26 to 9.54 and
  9.66 ms in the default; inserts in a transaction left open unchanged (324 to 366 µs).
  **`tables-writers`**: one writer's commit p50 13.71 and 13.61 to 9.62 and 9.44 ms
  (single), 14.57 and 15.52 to 11.14 and 11.26 ms (default); with four and eight
  writers, without the cache of probed rows, lower in seven of eight runs and 6% higher
  in one (eight writers, single shape, round 1).
- **`all`: nothing worse beyond the disk's noise.** Writes, reads and seals do not call
  `write_linked`. One run's reads beside writers (single shape, step4, round 1) were
  half the other three's (660 reads and 477 writes a second against about 1,250 and
  830): its block server's syncs took 5.77 ms at p50 against 3.15 ms in the other
  three, with the same frames per batch and syncs per write, so it was the disk. The
  flushes: with 4 MiB windows, a whole flush 345 and 308 to 246 and 368 ms (single)
  and 471 and 419 to 485 and 438 ms (default), and a flush of 1% changed 15.1 and 13.3
  to 5.0 and 11.0 ms (single) and 13.0 and 18.6 to 14.7 and 11.3 ms (default); a block
  at a time, the whole flush 7.0 to 7.9 s with either binary. `all`'s own 1/1 commits
  ranged from 5.1 to 20.3 ms at p50 with either binary.

**Judged against the bar:** the count is met (1.00 a commit on a tree with two levels
of branches). Timed, one client's commit p50 fell by more than the threshold on the
series' medians in both shapes, in eight of twelve pairs, but not in the script's
round 2 in either shape. Nothing in `all` is worse beyond the disk's noise.

**The gate (24 November 2026): you kept `write_linked`**, counting the bar met on the
series' medians.

### Build step 5: the preset's settings (24 November 2026)

`LocalConfig::single()` is unchanged: at the gate you kept all three defaults. The
guide's "Settings for speed" (`docs/client/introduction.md` section 4) gains a
paragraph on the single shape, with step 2's numbers for `read_workers` 0 and the sync
thread. `open_pool_size` stays out of the guide, which names only the read workers and
the sync thread of the block services' settings (`.claude/rules/client-guide.md`);
step 2's notes hold its numbers.

### Build step 6: reshape (24 November 2026)

Built while step 2's runs went on, before the gate: it depends on neither step 4 nor
step 5.

**6.1, the journal.** `BlockServers` (kind 11) and `PartitionMembers` (kind 12), as
section 8 gives them. On replay `BlockServers` replaces the set and keeps only the
holders in it; `PartitionMembers` replaces the members and also clears a primary that
is no longer a member, and the members waiting to acknowledge an appointment that are
not (the plan says only "replaces the list"). `journal::read` reads a journal without
changing it, and `framed` gives a record's bytes. `LookupService::read_only(dir)`
replays a journal through the service's own replay, on a journal opened only to read
(`Journal::read_only`: not cut, not synced, not appendable), and `block_summaries` and
`partition_summaries` give what a reshape needs. A test pins the two records' replay
and that the read-only replay agrees with the service's and leaves a damaged tail in
the file; the journal's cut test covers cuts inside the two new records.

**6.2, files from outside a server.** `block_server::files`: `list` (a server
directory's block files, `.corrupt` and temporary files, and its `existing_below`),
`check_sealed` (the whole-file check, without the sync `sealed::check` does on the
spot), `read_open` and `write_open` (`open.rs`: an open file read as `recover` would
read it, without cutting it, and one written whole with its flags, synced), and the
paths and writers of a sealed file and the cut-off. `partition`: `read_log_file` (a log
replayed as a member replays it, with the bytes the replay used; `Log::open` now shares
that replay), `write_log_file` (under the temporary name, synced, renamed),
`log_file_name`, and, for tests, `append_to_log` and `cut_log`.

**6.3, `reshape` and `shape_of`** (`src/magoi/reshape.rs`), with `Reshaped` and
`ShapeReport`, each with a `Display` the tool prints. The steps of section 8, each a
`Step` a test can stop after. Departures and choices:

- **An open block no server has a file for is not copied.** The lookup service
  creates its open pool's blocks in the journal before any client writes to them, and
  a client creates a block on its servers at its first write, so every system has
  such blocks, and the plan's rule (a block with no file anywhere is refused) refused
  every reshape. Such a block is left with no file on any target server, as in the
  source; a block being sealed or sealed with nothing to copy is still refused.
- **The target's `lookup/` directory is made at step 1**, before its lock is taken. A
  target with only a lock file would otherwise be a directory `Magoi::local` starts as
  a new, empty system; with `lookup/` and no shape file it is refused, at every step
  before the last (tested).
- **`CopyLost`** for a target server the journal names as a holder of a block's
  sealed version when the reshape gave it no sealed file (the version recorded was not
  found sound, so it got the union of the open files): without it the journal would
  say the server holds a version it lacks. It then repairs as any system does.
- A sealed file of another version than the journal records, or that fails its check,
  is passed over and reported as left behind; for a block being sealed, the first
  sound sealed file in server order is taken. Open files with a bad header (a server
  would refuse to start on one) are reported and passed over.
- The new epoch is above the journal's and above the promise of every log read, not
  only the copied one's. A log whose creation was cut short is read from its temporary
  file, as the server would rename it. A log naming another partition is refused.
- Logs of partitions, block files of blocks, and copies the journal does not record are
  not copied, and are reported.
- **Block by block.** Step 3 settles each block's copy holding only the file names,
  the version and the union's ids; step 4 reads each source file again as it writes
  the block to every target server (a sealed file copied as it is, then synced; an open
  union built again and checked against step 3's ids), so that a system larger than
  memory can be reshaped. Step 7 checks each target file against those versions and
  ids.
- **The source's lock is released while a disk worker may still be writing.** Stopping
  a system does not wait for its block servers' disk workers, so a `.build` file can
  still grow in a source a reshape has locked. A reshape neither reads nor copies such
  files (it reports them as left behind); the tests' byte-for-byte check of the source
  leaves them out.

**Tests** (`src/magoi/tests/reshape.rs`, and a `SimCluster::in_dir` to start a system
on the simulator from a target's files): single to three and back, and three to five,
on `Magoi::local` (every partition's head root and every entry up to it read the same;
the source byte for byte as it was; the demoted system commits and seals a block it
fills); a system promoted from the single shape on the simulator loses a partition
server and still commits, and loses a block server and still reads; a source of three
of each, stopped with one block frozen, one built and not recorded, one sealed with one
holder, a member's log holding an entry appended and not committed and another's
shorter, reshaped to one and to three of each, each target reading every record and
every allocation, ending each seal, and keeping the longest log; the refusals (a
running source, a target not empty, a target shape not whole, a source shape not whole,
no shape file, a journal that does not fit its shape file, a block with no sound copy,
logs from fewer than a majority), the last two leaving a target that does not start;
a reshape stopped after each of its first seven steps leaves the source as it was and a
target that `Magoi::local` refuses (`InvalidData`) and a second reshape will not write
into (`AlreadyExists`).

**A finding for the document.** In a whole shape a lost block server stops writes: a
block's set names every block server, a write needs every server of the set, and the
lookup service places a new block only on `replication` live servers. Reads go on from
the other copies, and commits go on once the server is back. The plan's test "the
promoted system then loses one server and still commits" holds for a partition server,
and is written that way; for a block server it reads. This is true of the default
shape today, not only of a promoted system.

**Mutations**, one at a time: a reshape that takes the shortest log fails the awkward
sources' test (it kept 30 entries, not 31); one that skips `BlockServers` fails at its
own read-back (step 7), so every reshape test fails; one that writes the shape file
first fails the stopped-reshape test and the refusals (a refused reshape left a target
with a shape file).

**6.4, `admin`** (`src/bin/admin.rs`): `admin shape DIR`, `admin reshape SOURCE TARGET
--servers N`, and `--block-servers B --partition-servers P`; exit 1 with the reason on
a failure, 2 on a bad command line. `Cargo.toml` has `default-run = "load"`, so
`cargo run --release -- all` runs the load tool.

`cargo test` (871 tests in the library), clippy and `cargo fmt --check` pass.

### Build step 7: the document and the tidy-up (24 November 2026)

Most of it went in with the step that built each piece:

- `docs/operations.md`, written with step 6. Each procedure was run as written on the
  development PC, and the outputs shown are those runs'; section 9's limit comes from
  step 2's runs.
- In `CLAUDE.md`: the shapes under "Project", `admin` and `default-run` under "Tech
  stack" and "Commands", and `docs/operations.md` under "Three kinds of work".
- `.claude/rules/magoi.md`, `block-services.md` (the journal's two records, the
  single-shape tests), `partition.md` (the pause), `load-tool.md` (`--servers`,
  `--open-pool`, `settle`) and `client-guide.md` (the row for `LocalConfig`, and the
  operator's document outside the guide).

After gate 4.3:

- `CLAUDE.md`'s "Plans not built yet": none.
- `block-store.md`: `write_linked` and its default.
- `btree.md`: the flush as one linked call, and `TestStore`'s forward.
- `block-services.md`: the cluster client's `write_linked`, `relinked`, and the new
  window tests.
- `load-tool.md`: `commits`' tree height.
- `docs/remaining_work.md`:
  - section 1: nothing planned;
  - four items under "Performance": the slower missed reads of 64 KiB, a commit's
    frames in two batches, syncs slower with `write_linked`, and the open files of a
    single-shape load with syncing off;
  - the item on a server silent through a window, partly closed;
  - the test count and time;
  - in section 6, steps 2 and 4's kept sets, binaries, scripts and results on the
    second machine, and the open-file limit.

**The guide's numbers that step 4 moved.** Every number the client guide quotes for
a commit was taken before `write_linked`, and the guide was searched for them.

- **"Settings for speed": commits with the sync thread on and off, in both
  shapes.** The single shape's paragraph gave step 2's 16/16 (about 790 a second
  against 360 to 620), and the default's paragraph an older 4/4 (about 265 against
  195). With `write_linked` the default alone reaches 790 in the single shape, so
  both comparisons were made again on step 4's binary: `commits --clients 1,4,16`,
  the thread off and on, three alternating pairs in each shape.
  - The single shape (`~/db_work/thread4.sh`, results in
    `~/db_work/results/step4-thread/`): 16/16 ran at 860, 1,032 and 1,036 a second
    with the thread, against 781, 797 and 785 without; 4/4 at 593, 600 and 592
    against 444, 453 and 339.
  - The default shape (`thread4-3.sh`, results in `step4-thread3/`): 4/4 ran at 345,
    372 and 319 against 256, 214 and 284; 16/16 at 774, 787 and 788 against 557, 559
    and 559.
  - One client ran at about the same rate either way. The guide now gives these.
- **`tables.md`**, from step 4's default-shape runs above:
  - one writer about 87 commits a second (it said 71);
  - four and eight writers 56 to 63 between them (it said about 45);
  - "A commit of one insert", the median `insert tx` p50 of the tables without the
    cache of probed rows: 8, 9, and 11 to 14 ms at 10,000, 100,000 and 1,000,000 rows
    (it said 8, 13 and 14).

  Its other figures are reads and inserts inside an open transaction, which do not
  flush; they stay. `transactions.md`, `merge-functions.md`, `collections.md` and
  `sql.md` quote no commit's time or rate.

`cargo test` (880 tests in the library, 42 s), clippy and `cargo fmt --check` pass.

### After the review (24 November 2026)

A review of the whole change found no bug that loses or corrupts data, and four
minor findings. Three were fixed.

- **A refused reshape left a target behind.** The target was made, with its
  `lookup/` and its lock, before the source's journal was read. So a journal that
  did not fit its shape, or could not be read, was refused with a target left
  behind, which made the same reshape again `AlreadyExists`. The plan's step 1 puts
  that refusal first.
  - Step 1 (`Step::Checked`) now only finds the target missing or empty. The target
    is taken at the end of step 2, after the journal is found to fit.
  - The refusals test asserts that no target exists after each refusal that comes
    before a write. The stopped-reshape test expects no target after step 1.
  - A source with a shape file and no journal made `shape_of` and the reshape fail
    with a bare `NotFound`. With no server files either, it is a system stopped
    between `settle` and its lookup service's first open, which comes before any
    server starts: it now holds nothing and reshapes empty
    (`a_system_stopped_before_its_journal_was_made_reshapes_empty`). With server
    files, its journal was lost: refused `InvalidData` with a message that says so,
    before anything is written (in `refusals`).
- **A partition never given a primary blocked every reshape.**
  - `create_partition` returns once the lookup service has journaled the partition.
    Its members make their logs only when they handle the first `Promise`, so a
    system stopped at once could leave fewer than a majority of logs, which section
    8's step 5 refuses.
  - No member appends an entry before a primary is appointed, which the lookup
    service journals before it tells the member. So where the journal has no
    `PrimaryAppointed` for a partition and no log read holds an entry, the reshape
    gives each target member a new log, its `Meta` record alone
    (`partition::new_log_file`). The partition is the same as when a member first
    hears of it.
  - Tested by `a_partition_never_given_a_primary_is_copied_with_new_logs`. A
    partition given a primary is still refused when fewer than a majority of logs
    are found.
- **The test layout.** `lookup/journal.rs`'s inline tests had grown past
  `CLAUDE.md`'s 150 lines. They moved to `lookup/journal/tests.rs`.

Left as it was: with a `request_timeout` under 2 ns the partition client's `Backoff`
pauses 0 and spins until `commit_timeout`. That was already true before step 3, and
no real config comes near it.

`cargo test` (882 tests in the library, 35 to 40 s), clippy and `cargo fmt --check`
pass.

