# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Rules

- Never run `git commit` (or anything else that creates commits, such as amend, merge or rebase). The user makes all commits. Leave changes in the working tree.

## Project

An experimental project for exploring data structures suited to database storage, written in Rust. It is meant for exploration and learning, not as a production database.

## Tech stack

- Rust, edition 2024, built and tested with Cargo
- One package named `db` with no dependencies, containing a library (`src/lib.rs`: the `block_store`, `btree`, `wire`, `transport`, `service`, `block_server`, `lookup` and `partition` modules, plus the test-only `test_support`, `cluster_tests` and `partition_tests`) and a binary (`src/main.rs`, currently Hello World)
- The data structures belong in the library and are exercised mainly through tests (`cargo test`); `cargo run` runs the binary

## Commands

```bash
cargo build                         # debug build
cargo run                           # build and run src/main.rs
cargo test                          # all tests (unit tests and doc tests)
cargo test <name_substring>         # only tests whose path contains the substring, e.g. `cargo test block_store`
cargo test -- --nocapture           # show println! output
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

Once integration tests exist under `tests/`, run one file with `cargo test --test <file_stem>`.

## Architecture

### Block store (`src/block_store.rs`)

The lowest layer. It stores immutable blocks of bytes behind the `BlockStore` trait. Its operations today:

- `write(bytes) -> BlockKey`: stores a new block
- `read(key) -> Vec<u8>`: returns a copy of a block's bytes
- `free(key)`: releases the whole block for reclaiming

Requirements set by the user:

- Keys are 128-bit. The trait is not limited to `write`, `read` and `free`: operations can be added when a layer needs them, such as the batched `write_many` in `docs/service-throughput-plan.md`.
- **No update operation, by design.** Higher layers change data by writing a new block and repointing their references to the new key. Don't add `update` or in-place mutation.
- Blocks live in main memory for now. Later backends may load them from other sources, such as disk.

First-iteration choices, open to change as the user's design develops:

- `BlockKey` is opaque and unique per write. It comes from a counter, isn't derived from the content (identical bytes get different keys), and encodes no storage location. Keys are unique only within one store, and a freed key is never reissued.
- `read` returns an owned copy (`Vec<u8>`), not a borrowed slice, so a disk backend can implement it.
- Every operation returns `Result<_, BlockStoreError>`, because future backends can fail on any of them.
- Single-threaded: `write` and `free` take `&mut self`.
- The trait has no generic methods, so it can be used as `dyn BlockStore`.

Backends live in `src/block_store/`. `MemoryBlockStore` (`memory.rs`) keeps blocks in a `HashMap<BlockKey, Box<[u8]>>`, with keys from an increasing counter. The plan is to add other backends later, such as disk, behind the same trait.

### Record B*-tree (`src/btree.rs`)

Built on the block store. It stores variable-length records, each a run of bytes identified by a 128-bit `RecordKey`. The design and its reasoning are in `docs/btree-plan.md`. The section numbers below refer to it.

Operations on `BTree<S: BlockStore>`, which owns its store:

- `write(key, offset, bytes)` inserts, `replace(key, offset, length, bytes)` removes and inserts, and `shift(key, offset, amount)` opens a hole (`amount > 0`) or removes the bytes that end at `offset` (`amount < 0`).
- `read`, `record_len` and `total_len` see pending changes. The `_at(snapshot, ...)` forms read one flushed version straight from the store.
- `flush` writes everything and returns a `Snapshot`. `discard` drops pending changes. `reopen(root)` drops them and continues from another root, and `Snapshot::at(root)` names a version by its root. `verify` and `verify_at` check the limits.
- `clone_record(from, key)` makes a record the same as in another version by grafting that version's leaves and holes, reading and writing no leaf. `same_record_at(a, b, key)` tells whether a record is stored as the same leaves and holes in two versions (neighbouring holes count as one), reading branches only and skipping subtrees the versions share. Both serve the partition service's merge functions.

Requirements set by the user (plan items marked "decided"):

- **Edits are lazy.** They change an in-memory *working tree* only. `flush` balances and writes. Under memory pressure a *partial flush* writes leaves (and legal branches) early, but only a full flush produces a valid stored tree.
- **The tree never calls `free`.** Every flushed root stays readable, which is what makes snapshots work.
- Holes are sparse: a hole is a bottom-level entry with a size and no block, marked by the top bit of the encoded size. So a tree stays below 2^63 bytes (`TooLarge`).
- A record that shrinks to 0 bytes is gone. Offsets past the record's end are `OutOfBounds`.
- Leaf, branch and root caps are configurable (`BTreeConfig`). Tests use tiny caps such as `BTreeConfig::new(8, 4)`.

Stored structure: a leaf is a headerless block of 1 to `max_leaf_size` bytes. A branch block is `[level u8][0u8][count u16]` followed by 40-byte entries `[child ref u128][size u64][key u128]`, little-endian, where `key` is the highest record key under the child. A position is found by walking down and skipping children by size. A record's start and end take two more walks (§3). Non-root branches hold `MIN = floor(2 * MAX / 3)` to `MAX` entries.

Files in `src/btree/`:

- `node.rs`: `Entry`, `Child` (`Stored`, `Hole`, `Leaf`, `Branch`), in-memory `Leaf` and `Branch`, block encoding. A node with `stored: Some(key)` is clean (identical to that block). `None` means dirty. `Branch::mem` caches the memory of its in-memory subtree.
- `access.rs`: `Access`, the only code that calls the store. `Ctx` bundles it with the config and a clock that stamps touched nodes.
- `locate.rs`: the start, end and position walks, and `read_range`. They work on the working tree and on stored versions alike. Read-only calls keep nothing they read, but an edit's start and end walks (`record_bounds_keeping`) keep the branches they read, so repeating an edit reads nothing. Also `record_grafts` (a record's bottom entries, for `clone_record`) and `same_record` (the lazy comparison behind `same_record_at`).
- `edit.rs`: `splice`, which every edit is made of. Its content is bytes, a hole, or `Insert::Entries`: grafted leaves and holes, which always go beside the entries there. A load phase reads every node the edit will change, then an apply phase changes memory only and cannot fail. Also the in-memory splits (dirty branch ≤ `2 * MAX` entries, dirty root ≤ `max(2 * MAX, ROOT_MAX)`, dirty leaf ≤ `2 * max_leaf_size` bytes). A branch over its limit is spread evenly into pieces of `MIN` to `MAX` entries, so each piece can be written early.
- `flush.rs`: leaf and hole tidying, *settling* (pooling runs of unsettled siblings, pulling in neighbours, carrying a node up when no legal split exists), root rules, and the write phase. On a failed plan it restores pools as nodes and repairs the in-memory limits.
- `pressure.rs`: memory accounting and the partial flush. It drops clean nodes, then writes dirty leaves, then writes dirty branches, least recently touched first. A branch is written whole as even blocks of `MIN` to `MAX` entries, pooled with untouched neighbours (read if need be) when it can't be split that way alone. A partial flush that can't reach its target isn't rerun until memory grows by a quarter of the budget.
- `verify.rs`: the stored-tree and working-tree checkers, including key order across sibling branches.
- `tests.rs` and `tests/`: a model test against a `BTreeMap` of byte vectors (many small configs, tiny budgets, a cold-cache mode and a random failure-injection mode), targeted cases including the plan's worked example and flush examples, memory, failure-injection and block-accounting tests. `TestStore` counts calls, tracks live blocks and can fail after N calls. The model test also clones random records from earlier snapshots, and checks at every flush that records nobody touched are `same_record_at` the last version. `tests/graft.rs` has the targeted `clone_record` and `same_record_at` cases. The test-only hooks on `BTree` (`store`, `into_store`, `drop_clean_nodes`, `take_peak_memory`, `leaves_at`) are `#[cfg(test)]`.

Where the code departs from the plan, the plan's "Implementation notes" section says so.

### Block services (`docs/block-services-plan.md`)

A cluster backend for `BlockStore`. Build steps 1 to 7 and 9 exist; compression (step 8) is skipped, so sealed chunks use the `none` codec. The plan's "Implementation notes" list where the code departs from it. Its "block" is a ~32 MiB file on a block server, and one `BlockKey` is an *allocation* inside it: `alloc_id = [block_id u64][client_id u32][seq u32]`.

Decided with the user: a write counts only when every server in the set acknowledges it; only a `full` block is sealed (a failed write just moves the client to another block); a seal keeps the *union* of what the servers hold; the lookup service coordinates every seal; one server builds the sealed file and the others copy it.

- `wire.rs`, `wire/message.rs`: `NodeId`, `Time` (ms), `AllocId`, CRC-32C, the frame header and the `Message` enum with hand-written encode and decode. Every message crosses as bytes, even in one process. `wire/runs.rs`: id lists as runs, sent in pieces with a fingerprint. `wire/chunk.rs`: the sealed chunk layout and the codec.
- `transport.rs`: the `Endpoint` trait. `transport/local.rs` is `LocalNetwork` (mpsc channels, one thread per service). `transport/sim.rs` is the test-only `SimNetwork`: seeded, with drops, duplicates, latency and link delays, and the clock moves only while a thread waits in `recv` or `run_for`. It can host real threads (`start_thread`, `stop_thread`, `shutdown`, and `SimHost` for services; to a stopped thread every endpoint acts closed), but exactly one runs at a time: the turn passes only inside a wait, to the ready thread with the earliest event, then the lowest address. So a run is still decided by its seed, and with no hosted thread it runs frame for frame as before (pinned by two baseline tests). A panic in a hosted thread, or in a service it steps, is raised again on the test's thread.
- `service.rs`: the `Service` trait (`handle(Envelope, now, &mut Outbox)` and `tick`) and the runner loop. Services never block, never read a clock and keep multi-message work as state, timed out in `tick`.
- `block_server.rs`: a block server with one directory. `open.rs`: one append-only file per open block, an in-memory index, persisted frozen and incomplete flags (incomplete: the file may lack allocations the server acknowledged), and recovery that truncates at the first bad entry. `sealed.rs`: the sealed file (chunks, chunk table, footer, whole-file checksum). `seal.rs`: freezing, building (fetching missing allocations from other servers) and copying a sealed file. It registers and sends heartbeats to the lookup service, and asks for blocks older than `max_open_age` to be sealed.
- `lookup.rs`, `lookup/journal.rs`: the lookup service. It issues client and block ids, places blocks on live servers in rotation, hands out a small open pool and keeps its state in a checksummed journal. `lookup/seal.rs`: the seal coordinator (freeze, decide the union, build, record), sealing again a block whose holders were all lost before it was copied (deciding only from lists the servers report complete), and the repair pass (copies to set members, replacements for lost servers, `Drop` for servers no longer in a set). `Freeze`, `Fetch` and `Drop` carry an increasing stamp as their request id: servers ignore one older than the last they acted on, and the lookup service ignores replies stamped before a server's latest registration.
- `block_store/cluster.rs`: `ClusterBlockStore<E: Endpoint>`, the client. Writes go to every server in the set, with resends. Reads try each server, then `Locate` again, and unpack whole chunks from sealed blocks, caching the neighbours (counted in `ClientStats`). A FIFO cache sits behind `RefCell`. `free` returns `Unsupported`.
- `test_support.rs` (`#[cfg(test)]`): `Rng`, `TempDir`, `SimCluster` (a lookup service, block servers and, with `add_partition_servers`, partition servers on a `SimNetwork`) and raw-message helpers. `cluster_tests.rs`: the seal protocol, repair, damage, the neighbour count and the model test with faults (up to two servers down, lookup restarts mid-round, on a faulty network). `cluster_tests/by_hand.rs` calls the handlers directly to deliver messages late, repeated or out of order. The B-tree's `TestStore` is generic over the store it wraps, and the B-tree model test also runs on a `SimCluster` (`model_on_a_cluster`).
- Test configs use tiny piece sizes (`cfg!(test)` constants in `wire/runs.rs` and `block_server/seal.rs`) so that every multi-frame path runs.

### Partition service (`src/partition.rs`, `docs/partition-service-plan.md`)

The third service. For each named database, a *partition*, it keeps a commit log of B-tree roots and decides which new roots may be added, so several clients can change one database. All of the plan's build steps exist; its "Implementation notes" list where the code departs from it. Section numbers below refer to that plan.

Decided with the user: a partition (name, *type*, caps) is the unit inside which commits are checked; one primary per partition, which every committing client talks to; the log is replicated to the other members (fixed at creation) and committed on a majority; the lookup service names the primary for each *epoch*, with Raft's log rules (§9) and a no-op entry at the start of each epoch; the type's *merge function* runs on every commit, on the primary, on its own worker thread, and answers accept, merge or reject; it compares the base, the head and the proposal only, never the entries in between; a client blocks on its commit; a base is limited by age (`max_base_age`), not by count; the top 65,536 record keys are system keys, and `WRITE_SET` (`u128::MAX`) holds what a commit changed, for types that merge.

- `partition.rs`: `PartitionServer<H: WorkerHost>`, a `Service` holding each partition's log and role, the commit queue and the checks on a `Commit` in the order of §4 (`NotPrimary`/`NotReady`, already committed, the per-client table of final answers, which a commit's entry also counts in once committed, already waiting, then `Superseded` for a commit below one of its client answered or queued, `UnknownBase`, `BaseTooOld`, `Busy`). One commit is evaluated at a time, each after the one before is committed. Also `PartitionServerConfig`, `tree_config(caps)` and `caps_of(config)`.
- `partition/log.rs`: a member's log file (`Meta`, `Promise`, `Vote`, `Entry` and `Truncate` records in the lookup journal's framing), replayed at startup and cut at the first bad record. A member votes at most once in each epoch. The file is created under a temporary name and renamed, so a log whose first record is not whole is damaged, and the server refuses to start. The whole log is also held in memory, and is never shortened yet (§18).
- `partition/replicate.rs`: `Primary` (a primary's in-memory state), `Promise` and `Appoint` at a member, taking over (the no-op entry, the worker), `Append` on both sides, catching a replica up in pieces of `append_batch`, stepping down on a later promise, and the commit point (a majority, and an entry of the current epoch). A server is primary only in an epoch it promised in this run.
- `partition/worker.rs`: the `WorkerHost` trait (start and stop a thread with two fresh endpoints, without waiting), `LocalHost` for `LocalNetwork`, and the worker loop: its own `ClusterBlockStore` and `BTree`, `Evaluate` in, `Verdict` out, a merged tree flushed before it answers. A worker that has not answered in twice `evaluate_timeout` is replaced and the commit rejected `Unavailable`.
- `partition/merge.rs`: `MergeFunction`, `Proposal`, `Decision`, the `Registry` from type to function (an unknown type gets `HeadOnly`), `HeadOnly` (accept only on the head, else `Stale`), `Records` (type `records`: a write set of whole record keys, conflicts found with `same_record_at`, merged with `clone_record`), and `SYSTEM_KEYS` and `WRITE_SET`.
- `partition/client.rs`: `PartitionClient<E>`: `create`, `open`, `head`, `entry`, `commit` and `resume`. It finds the primary through the lookup service, sends a commit again on silence, `Busy` or `Unavailable`, follows a new primary with the same `commit_id`, taking answers only from the primary it asks now, and returns `InDoubt` after `commit_timeout`.
- `lookup/partitions.rs`: the lookup service's side: partition servers (kept apart from block servers), `CreatePartition`, `LocatePartition`, and each epoch's steps (journal it, `Promise` with a stamp, choose the most advanced log among the members' first votes in the epoch, journal and send `Appoint`). An answer from a member that voted in the epoch already starts the epoch again above it, so an epoch is not used twice even if the journal lost its tail. New epochs start at creation, when a primary goes silent, and when it registers again without being primary. Three journal records: `PartitionCreated`, `EpochStarted` and `PrimaryAppointed`.
- `wire/partition.rs`: `TreeCaps`, `PartitionMeta`, `LogEntry` (41 bytes), `CommitRejection`, `Outcome` and the registration report. The messages are in `wire/message.rs`.
- `partition_tests.rs`: the commit protocol on a `SimCluster` (stale, merges, conflicts, system keys, repeats, late duplicates, `UnknownBase`, `Busy`, `BaseTooOld` before and after a failover, a worker cut off from the block servers, a panicking merge function, several partitions on one server) and an end-to-end run on `LocalNetwork` threads. `partition_tests/by_hand.rs`: replication and failover with a real lookup service and partition servers, every message delivered or lost by the test, and workers played by the harness. `partition_tests/model.rs`: the model test with faults, with clients on hosted threads that sometimes resume an earlier commit after a later one.

`src/main.rs` is still a Hello World and doesn't use the library.
