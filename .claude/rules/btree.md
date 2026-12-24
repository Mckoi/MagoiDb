---
paths:
  - "src/btree.rs"
  - "src/btree/**"
  - "docs/btree-plan.md"
  - "docs/append-plan.md"
  - "docs/sql-stop-plan.md"
---

# Record B*-tree (`src/btree.rs`, `docs/btree-plan.md`)

`BTree` stores records in a block store. A record is a run of bytes of any length, named by a 128-bit `RecordKey`. Bytes can be inserted, replaced and removed anywhere in a record. Each flush makes a new version of the tree, and the older versions stay readable.

The rustdoc of `BTree` and `Cursor` describes each call. The comments in `src/btree/` describe how each part works. This file keeps the decisions, the rules that several files share, and the traps.

## Terms

- A *leaf* is a block of record bytes, with no header. A *branch* is a block of entries, one for each child. A *bottom branch* is one whose children are leaves.
- An *entry* holds the child's block key, the number of record bytes under the child, and the highest record key under it.
- A *hole* is an entry of a bottom branch that has a size and no block. It reads as zeros.
- `MAX` is the most entries that a branch may have, and `MIN` is two thirds of it. The *caps* are the most bytes in a leaf, `MAX`, and the most entries in the root.
- A *version* is a flushed tree, named by its root. A `Snapshot` is a root.
- The *working tree* is the tree in memory with the pending changes. A node of it is *clean* if it is the same as a stored block, and *dirty* if not.
- A *partial flush* writes some dirty nodes early to free memory. It makes no version.
- A dirty branch is *settled* once a flush has decided its final contents, which are then within the limits.
- A *splice* is one change at one position: some bytes removed, and something put in their place. Every edit is one or more splices.
- To *graft* is to put another version's entries into the working tree, so that both point at the same blocks.
- A *legal block* is a branch with `MIN` to `MAX` entries. In memory a dirty branch may have up to twice `MAX`.
- A *merge* applies one transaction's changes to a newer version, on the partition's worker (`.claude/rules/model.md`).
- A *cursor* reads a record from place to place. Its *path* is the branches from the root to the entry that it reached last.
- The *stop flag* (`StopFlag`) tells work on a tree to stop. Any thread may set it, and the work then fails with `Stopped`.
- An *appended leaf* is a leaf that `append` made and that is not yet written.

## Where the design is

All of these plans are built. The Implementation notes of each say where the code departs from it.

| Part | Plan in `docs/` |
| --- | --- |
| The structure, edits, flush, memory and failures | `btree-plan.md`, sections 2 to 8 |
| `append`, `compact`, `clone_suffix`, `same_prefix_at` | `append-plan.md`, sections 3 to 5 and 8 |
| `clone_record`, `same_record_at` | `partition-service-plan.md` |
| The cursor, and finding both ends of a record in one walk | `client-api-plan.md`, step 5 |
| `cursor_from`, `next_record`, `changed_records_at` | `chunked-rows-plan.md` |
| Stopping from another thread | `sql-stop-plan.md`, sections 3 and 4 |
| `clone_record_as`, which adopts an upload | `sql-server-plan.md`, section 10 |
| Writing a whole flush in one call | `single-server-plan.md`, section 7.2 |

`links_at` serves the clean-up of old blocks (`.claude/rules/reclaim.md`).

## Decided with the user

- **Edits are lazy.** They change only the working tree. `flush` balances the tree and writes it. A partial flush may write early, but only a full flush has to leave a valid stored tree.
- Under memory pressure, leaves are written before branches.
- **The tree never calls `free`.** A committed root stays readable for as long as its version is kept, and snapshots
  depend on that. Only the sweeper has blocks deleted (`.claude/rules/reclaim.md`).
- A forward shift stores no zeros. It adds a hole.
- A record that shrinks to 0 bytes is gone, so a missing record and an empty one are the same.
- An offset past the record's end is an error, `OutOfBounds`.
- A branch other than the root is at least two thirds full.
- The caps are settings. A tree must always be opened with the caps it was built with.

## Rules for the stored tree

- A position is found by the sizes in the entries. A key only finds the record, because all the leaves of a record have the same key.
- A leaf has no header, so only its parent tells that it is a leaf, and how long it is.
- The top bit of an entry's size marks a hole. The whole tree must therefore stay below 2^63 bytes (`TooLarge`).
- **A branch is written only when it is a legal block by itself, also in a partial flush.** A flush then never has to repair a block that is already stored.
- Children are written before their parents, or in the same call. `flush` sends all its blocks in one `write_linked` call, so that the cluster client can wait for a single sync.
- A node becomes clean as soon as its own write succeeds, even if another write of the call failed. A retried flush then writes nothing twice.

## Rules for changing the code

- **Only `access.rs` calls the block store.** It is also where the stop flag is looked at for each block read.
- **An edit first reads, then changes.** `splice` loads every node that it will change, and only then changes memory, which cannot fail. A failed read therefore leaves the working tree as it was.
- `Splice::joins_record` must be right. It says whether the byte before the position belongs to the record. If it is wrong, the load takes another path than the change does, and the change panics on a node that was not loaded.
- **Every call that may change the working tree must set `state` to a new value**, even if it only loads or drops nodes. A cursor compares it to know whether its path still holds. Without the new value it would go on along a path that is no longer right.
- A call that may read no block must look at the stop flag itself (`check_stop`), because the look at each block read would then never happen.
- Keep `StopFlag::reason` cheap and inlined. The SQL layer calls it for every row.
- `Branch::mem` caches the memory of what lies below. Refresh it after a change, also when a read fails half way.
- Read-only walks keep nothing that they read. An edit's walks keep the branches, so that a second edit at the same place reads nothing.
- A long write, append, compaction or graft is applied in pieces of a quarter of the memory budget. If one piece fails, those before it stay pending. `replace` is always one splice, so it is never half done.

### Appends

- **An append leaves the record's stored leaves as they are.** A merge can then tell that the start of a record is unchanged, and graft what was added, by reading branches alone.
- The flush must leave them alone too. It does not merge an appended leaf into the leaf before it, and does not fill a short hole before it. Code that builds a leaf from an appended one must therefore keep the mark `Leaf::appended`, until the leaf is written.
- Only `append` does this. A `write` at the record's end still joins a short last leaf.
- Many small appends leave many short leaves. `compact` packs them, and a second `compact` after the flush finds nothing to do. The exception is a record with another pending edit.

### Comparing versions

`same_record_at`, `same_prefix_at`, `changed_records_at` and `links_at` compare how two versions are stored. They read branches only, and skip what the versions share.

- **They may report a difference where there is none, and never the reverse.** A record that was written again with the same bytes has new leaves. A caller must be correct with either answer.
- How a run of zeros is cut into holes makes no difference to `same_record_at` and `same_prefix_at`. To `changed_records_at` it does.
- When two subtrees differ, read the taller one first. Otherwise a subtree that both versions share lower down would be missed.

### The cursor

- A cursor borrows nothing, so every call is given the tree. With another tree it gives wrong answers.
- Between calls it keeps only what it read from the store, and finds the branches in memory again from the root. A cursor on the working tree may therefore outlive edits.
- A failed read or move leaves the cursor on its record, and it can be used again.

## Memory

- The budget is a target and not a limit. A partial flush starts above the budget and stops at half of it. It cannot write the root, or a branch that has children in memory, so memory can stay above the target until the next flush.
- If a partial flush cannot reach its target, it is not run again until memory has grown by a quarter of the budget. Otherwise each edit would scan the whole working tree for nothing.
- A branch over its limit in memory is split evenly, into parts that are each a legal block. An uneven split leaves a part that is too large for one block and too small for two, and it could never be written early.
- A block that was written early, and changed again before the flush, belongs to no version. The tree does not free it. The sweeper clears it later, and also the blocks of a flush that was never committed.

## Tests

They are in `src/btree/tests/`, and each file's first comment says what it covers. Use tiny caps, such as `BTreeConfig::new(8, 4)`, so that a few bytes make a deep tree.

- **The model test** (`model.rs`) makes random calls on a tree and on a plain map, and compares them. It runs with many small caps, tiny budgets and a store that fails. One mode drops all clean nodes after each flush, so that edits read from the store. `model_on_a_cluster` runs it on simulated block servers. A new operation belongs in it.
- `failure.rs` lets the store fail after N calls, for every N. Afterwards the tree must read as before, and a retry must succeed. A new kind of work that reads or writes belongs in it.
- `stop.rs` has a test for each place that looks at the stop flag, which fails if the look is taken out.
- `targeted.rs` has the plan's examples and the single cases. The other files each cover one feature.

The helpers are in `support.rs`:

- `TestStore` counts calls, logs reads, and can fail after N calls. With no failure set, it passes `write_linked` to the store it wraps, so that the cluster client's own version is tested.
- `assert_matches` and `assert_snapshot_matches` check every record against the model, by plain reads, by a cursor and by a walk over all records. The model test and most targeted cases check with them.
- `dump` reads a whole stored tree. The tests of the comparisons work out the right answer from it, without the code under test.

`verify` and `verify_at` check every limit of the working tree and of a version. Only tests call them. In use, the tree does not check that it was opened with the right caps. A partition keeps its caps, and `partition::tree_config` makes the config from them.

## Where things are

- `btree.rs`: the public calls, `BTreeConfig` and the errors.
- `node.rs`: nodes in memory, and the encoding of branches. `access.rs`: the calls of the block store.
- `locate.rs`: walks that find positions, read bytes, collect a record's entries and compare a record. `cursor.rs`: the cursor.
- `edit.rs`: splices, and splitting nodes in memory.
- `flush.rs`: the full flush. `pressure.rs`: memory and the partial flush.
- `changed.rs`: `changed_records_at`. `links.rs`: `links_at`.
- `stop.rs`: the stop flag. `verify.rs`: the checkers.

The partition service, the engine's transactions and views, and the merge functions of the models use the tree. `StopFlag` is part of the client's API too, through the engine.
