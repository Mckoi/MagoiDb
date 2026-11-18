# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Rules

- Never run `git commit` (or anything else that creates commits, such as amend, merge or rebase). The user makes all commits. Leave changes in the working tree.

## Project

An experimental project for exploring data structures suited to database storage, written in Rust. It is meant for exploration and learning, not as a production database.

## Tech stack

- Rust, edition 2024, built and tested with Cargo
- One package named `db` with no dependencies, containing a library (`src/lib.rs`: the `block_store`, `btree`, `wire`, `transport`, `service`, `block_server` and `lookup` modules, plus the test-only `test_support` and `cluster_tests`) and a binary (`src/main.rs`, currently Hello World)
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

The lowest layer. It stores immutable blocks of bytes behind the `BlockStore` trait, which has exactly three operations:

- `write(bytes) -> BlockKey`: stores a new block
- `read(key) -> Vec<u8>`: returns a copy of a block's bytes
- `free(key)`: releases the whole block for reclaiming

Requirements set by the user:

- Exactly three operations: `write`, `read` and `free`. Keys are 128-bit.
- **No update operation, by design.** Higher layers change data by writing a new block and repointing their references to the new key. Don't add `update` or in-place mutation.
- Blocks live in main memory for now. Later backends may load them from other sources, such as disk.

First-iteration choices, open to change as the user's design develops:

- `BlockKey` is opaque and unique per write. It comes from a counter, isn't derived from the content (identical bytes get different keys), and encodes no storage location. Keys are unique only within one store, and a freed key is never reissued.
- `read` returns an owned copy (`Vec<u8>`), not a borrowed slice, so a disk backend can implement it.
- All three operations return `Result<_, BlockStoreError>`, because future backends can fail on any of them.
- Single-threaded: `write` and `free` take `&mut self`.
- The trait has no generic methods, so it can be used as `dyn BlockStore`.

Backends live in `src/block_store/`. `MemoryBlockStore` (`memory.rs`) keeps blocks in a `HashMap<BlockKey, Box<[u8]>>`, with keys from an increasing counter. The plan is to add other backends later, such as disk, behind the same trait.

### Record B*-tree (`src/btree.rs`)

Built on the block store. It stores variable-length records, each a run of bytes identified by a 128-bit `RecordKey`. The design and its reasoning are in `docs/btree-plan.md`. The section numbers below refer to it.

Operations on `BTree<S: BlockStore>`, which owns its store:

- `write(key, offset, bytes)` inserts, `replace(key, offset, length, bytes)` removes and inserts, and `shift(key, offset, amount)` opens a hole (`amount > 0`) or removes the bytes that end at `offset` (`amount < 0`).
- `read`, `record_len` and `total_len` see pending changes. The `_at(snapshot, ...)` forms read one flushed version straight from the store.
- `flush` writes everything and returns a `Snapshot`. `discard` drops pending changes. `verify` and `verify_at` check the limits.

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
- `locate.rs`: the start, end and position walks, and `read_range`. They work on the working tree and on stored versions alike. Read-only calls keep nothing they read, but an edit's start and end walks (`record_bounds_keeping`) keep the branches they read, so repeating an edit reads nothing.
- `edit.rs`: `splice`, which every edit is made of. A load phase reads every node the edit will change, then an apply phase changes memory only and cannot fail. Also the in-memory splits (dirty branch ≤ `2 * MAX` entries, dirty root ≤ `max(2 * MAX, ROOT_MAX)`, dirty leaf ≤ `2 * max_leaf_size` bytes). A branch over its limit is spread evenly into pieces of `MIN` to `MAX` entries, so each piece can be written early.
- `flush.rs`: leaf and hole tidying, *settling* (pooling runs of unsettled siblings, pulling in neighbours, carrying a node up when no legal split exists), root rules, and the write phase. On a failed plan it restores pools as nodes and repairs the in-memory limits.
- `pressure.rs`: memory accounting and the partial flush. It drops clean nodes, then writes dirty leaves, then writes dirty branches, least recently touched first. A branch is written whole as even blocks of `MIN` to `MAX` entries, pooled with untouched neighbours (read if need be) when it can't be split that way alone. A partial flush that can't reach its target isn't rerun until memory grows by a quarter of the budget.
- `verify.rs`: the stored-tree and working-tree checkers, including key order across sibling branches.
- `tests.rs` and `tests/`: a model test against a `BTreeMap` of byte vectors (many small configs, tiny budgets, a cold-cache mode and a random failure-injection mode), targeted cases including the plan's worked example and flush examples, memory, failure-injection and block-accounting tests. `TestStore` counts calls, tracks live blocks and can fail after N calls. The test-only hooks on `BTree` (`store`, `into_store`, `drop_clean_nodes`, `take_peak_memory`) are `#[cfg(test)]`.

Where the code departs from the plan, the plan's "Implementation notes" section says so.

### Block services (`docs/block-services-plan.md`)

A cluster backend for `BlockStore`. Build steps 1 to 7 and 9 exist; compression (step 8) is skipped, so sealed chunks use the `none` codec. The plan's "Implementation notes" list where the code departs from it. Its "block" is a ~32 MiB file on a block server, and one `BlockKey` is an *allocation* inside it: `alloc_id = [block_id u64][client_id u32][seq u32]`.

Decided with the user: a write counts only when every server in the set acknowledges it; only a `full` block is sealed (a failed write just moves the client to another block); a seal keeps the *union* of what the servers hold; the lookup service coordinates every seal; one server builds the sealed file and the others copy it.

- `wire.rs`, `wire/message.rs`: `NodeId`, `Time` (ms), `AllocId`, CRC-32C, the frame header and the `Message` enum with hand-written encode and decode. Every message crosses as bytes, even in one process. `wire/runs.rs`: id lists as runs, sent in pieces with a fingerprint. `wire/chunk.rs`: the sealed chunk layout and the codec.
- `transport.rs`: the `Endpoint` trait. `transport/local.rs` is `LocalNetwork` (mpsc channels, one thread per service). `transport/sim.rs` is the test-only `SimNetwork`: single-threaded, seeded, with drops, duplicates, latency and link delays, and the clock moves only while a client waits in `recv`.
- `service.rs`: the `Service` trait (`handle(Envelope, now, &mut Outbox)` and `tick`) and the runner loop. Services never block, never read a clock and keep multi-message work as state, timed out in `tick`.
- `block_server.rs`: a block server with one directory. `open.rs`: one append-only file per open block, an in-memory index, persisted frozen and incomplete flags (incomplete: the file may lack allocations the server acknowledged), and recovery that truncates at the first bad entry. `sealed.rs`: the sealed file (chunks, chunk table, footer, whole-file checksum). `seal.rs`: freezing, building (fetching missing allocations from other servers) and copying a sealed file. It registers and sends heartbeats to the lookup service, and asks for blocks older than `max_open_age` to be sealed.
- `lookup.rs`, `lookup/journal.rs`: the lookup service. It issues client and block ids, places blocks on live servers in rotation, hands out a small open pool and keeps its state in a checksummed journal. `lookup/seal.rs`: the seal coordinator (freeze, decide the union, build, record), sealing again a block whose holders were all lost before it was copied (deciding only from lists the servers report complete), and the repair pass (copies to set members, replacements for lost servers, `Drop` for servers no longer in a set). `Freeze`, `Fetch` and `Drop` carry an increasing stamp as their request id: servers ignore one older than the last they acted on, and the lookup service ignores replies stamped before a server's latest registration.
- `block_store/cluster.rs`: `ClusterBlockStore<E: Endpoint>`, the client. Writes go to every server in the set, with resends. Reads try each server, then `Locate` again, and unpack whole chunks from sealed blocks, caching the neighbours (counted in `ClientStats`). A FIFO cache sits behind `RefCell`. `free` returns `Unsupported`.
- `test_support.rs` (`#[cfg(test)]`): `Rng`, `TempDir`, `SimCluster` (a lookup service plus block servers on a `SimNetwork`) and raw-message helpers. `cluster_tests.rs`: the seal protocol, repair, damage, the neighbour count and the model test with faults (up to two servers down, lookup restarts mid-round, on a faulty network). `cluster_tests/by_hand.rs` calls the handlers directly to deliver messages late, repeated or out of order. The B-tree's `TestStore` is generic over the store it wraps, and the B-tree model test also runs on a `SimCluster` (`model_on_a_cluster`).
- Test configs use tiny piece sizes (`cfg!(test)` constants in `wire/runs.rs` and `block_server/seal.rs`) so that every multi-frame path runs.

`src/main.rs` is still a Hello World and doesn't use the library.
