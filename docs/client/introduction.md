# Client Guide: Introduction

This guide is for developers writing application code that uses this database as a client. An application accesses a partition through a *data model*—such as the reference model `magoidb::model::named`—whose handle provides transactions and views on top of the lower-level client API in `magoidb::engine`.

This guide covers what client code needs: the data model, the public API, and the guarantees each operation provides. It intentionally omits internal storage and networking layers (block services, B-tree layout, and replication), which are documented in `AGENTS.md` and the design plans in `docs/`.

| File | What it covers |
| --- | --- |
| `introduction.md` (this file) | Core concepts, design trade-offs, client API overview, and partitioning strategy |
| [`transactions.md`](transactions.md) | Transaction lifecycle from `begin` to commit, handling every outcome, and writing a retry loop |
| [`merge-functions.md`](merge-functions.md) | How concurrent commits are accepted, merged, or rejected (`HeadOnly`, `named`, and writing custom data models with `magoidb::model`) |
| [`collections.md`](collections.md) | `magoidb::collections`: lists, sets, and maps stored inside individual records |
| [`tables.md`](tables.md) | `magoidb::model::tables`: typed relational tables with indexes, unique constraints, and row-level merging |
| [`sql.md`](sql.md) | `magoidb::sql`: SQL execution on a `tables` transaction (DDL, queries with expressions/functions/joins/subqueries/aggregates, and DML) |

Every code snippet in these files was compiled and run against a local system on 20 November 2026 (those in `tables.md` on 21 November 2026, and those in `sql.md` on 23 November 2026), as was every row of the two-client concurrency table in `merge-functions.md`. The only exceptions are the `InDoubt` example and the `InDoubt` arm of the commit loop in `transactions.md`, which were compile-checked only. For per-method API reference details, see the rustdoc in `src/engine.rs`, `src/engine/`, `src/model.rs`, and `src/model/`.

## 1. The model

- **Record**: A variable-length byte sequence identified by a 128-bit `RecordKey`. Records support reading, writing, extending, and truncating at any byte offset, much like files.
- **Partition**: A single named database instance consisting of a name, a *type*, and a *commit log*. Each entry in the commit log references the root of a complete tree of records, representing an entire version of the partition.
- **Head**: The most recently committed log entry. A `Head` contains an `index` (its position in the commit log) and a `root`.
- **Transaction**: Opens the record tree at the current head, buffers edits in a private in-memory copy, and submits the resulting root to be appended to the commit log as a single entry. Uncommitted edits are invisible to other clients; once committed, all changes become visible atomically.
- **Merge function**: Selected by the partition's type and invoked on every commit to decide whether the proposed root is accepted as-is, merged with commits that landed concurrently, or rejected.
- **Data model**: Owns a partition type. A data model defines the key layout, exposes the client-facing transaction and view handles, and supplies the partition type's merge function. The library ships with the reference model `named` (type `"named"`), which stores records by key with record-level merging and a catalog of names, as well as `tables` (covered in [`tables.md`](tables.md)). Application code should always interact through a data model's handle rather than the bare tree transaction underneath it (see section 4).

Stored data is never modified in place. Every edit writes new blocks and produces a new tree root, while previous roots continue to point to their original versions. All of the properties in the next section follow directly from this immutability.

## 2. What the design is for

- **Snapshots are free.** Every committed log entry is a complete, immutable version of the partition. You can save a `Head`'s `index` and reopen that exact version at any time with `view_at`, or find the version at a point in the past with `version_at`. Views are unaffected by subsequent commits, so long-running reads need no locks and never block writers. By default every version is kept indefinitely; an operator can configure a retention policy to drop older versions (`Partition::set_retention`, section 4).
- **Strong consistency within a single partition.** Each partition has one primary server, and every commit to that partition is processed sequentially by that primary's single merge worker. The commit log establishes a single total order of commits, and an entry is committed only after a majority of the partition's servers persist it. Because the merge function inspects every commit, whatever invariants it enforces hold across all data in the partition.
- **Horizontal write scaling through multiple partitions (at the cost of cross-partition guarantees).** A single merge worker bounds a partition's commit throughput. Because each partition has its own primary and merge worker, splitting data across multiple partitions (*shards*) scales aggregate commit throughput with the number of shards. The trade-off is that no invariants or transactions span partitions: an update that touches two shards is two separate commits, and one can commit while the other is rejected.

Partition type and partition count are independent choices:

| Setting | Controls | Configured via |
| --- | --- | --- |
| Partition **type** | Internal concurrency strictness: which concurrent commits can be merged and which are rejected | `create_partition(name, kind, caps)` |
| **Number of partitions** | Aggregate write throughput, and the boundary within which transactional invariants hold | Application logic (which partition stores which data) |

A looser partition type rejects fewer concurrent commits and does less merge work per commit, but it does not lift the single-worker throughput limit. Only adding more partitions increases aggregate commit throughput.

## 3. Quick start

```rust
use magoidb::engine::{LocalConfig, Engine, RecordKey, TreeCaps};
use magoidb::model::{self, named};

// Starts a whole system in this process, in the directory "data". The registry gives
// the partition servers the merge functions of the library's models.
let config = LocalConfig { registry: model::registry(), ..LocalConfig::default() };
let engine = Engine::local("data", config)?;
engine.create_partition("db1", named::KIND, TreeCaps::DEFAULT)?;
let db1 = engine.partition("db1")?;
let key = RecordKey::from_u128(7);

// One transaction, through the reference model's handle.
let mut tx = named::begin(&db1)?;
tx.put(key, b"hello")?;
let head = tx.commit()?;

// Another, on the head that one made.
let mut tx = named::begin(&db1)?;
assert_eq!(tx.get(key)?, b"hello");
tx.append(key, b" world")?;
tx.commit()?;

// The earlier version is still there, and never changes.
let old = named::view_at(&db1, head.index)?;
assert_eq!(old.get(key)?, b"hello");
assert_eq!(named::view(&db1)?.get(key)?, b"hello world");

// A name for a record: its key comes from the name.
let mut tx = named::begin(&db1)?;
let file = tx.create("/user/bob/hello.txt")?;
tx.append(file, b"Hello!")?;
tx.commit()?;
assert_eq!(named::view(&db1)?.lookup("/user/bob/hello.txt")?, Some(file));
```

A commit can be rejected if another client committed first and the partition type cannot merge the two changes, or it can return `InDoubt` when the outcome is unknown. No layer retries transactions automatically—the caller decides how to proceed. See [`transactions.md`](transactions.md) for handling each outcome, a standard retry loop (section 7), and resuming an `InDoubt` commit (section 8).

## 4. The API

The system handle, partitions, record handles, traits, and core errors live in `magoidb::engine`. The reference model's handle lives in `magoidb::model::named`. All calls are synchronous (blocking).

### The system: `Engine`

| Call | Description |
| --- | --- |
| `Engine::local(dir, LocalConfig)` | Starts a lookup service, block servers, and partition servers (three of each by default) on background threads in the current process, storing data in subdirectories of `dir`. This is the only public entry point. Reopening the same directory recovers existing data. The directory records its cluster shape, and opening it with a different shape is rejected (see below). |
| `create_partition(name, kind, caps)` | Creates a partition. `kind` is the partition type string (such as `named::KIND`); `caps` configures the tree geometry (normally `TreeCaps::DEFAULT`). Succeeds idempotently if a partition with the same name, type, and caps already exists; fails with `PartitionError::Exists` if an existing partition has the same name but a different type or caps. All three properties are immutable once created. |
| `partition(name)` | Looks up an existing partition by name, returning `PartitionError::NotFound` if it does not exist. |

- **Thread safety and lifecycle**: `Engine` is `Clone + Send + Sync` and can be cloned and shared freely across threads. Partitions, transactions, and views each hold an internal clone of `Engine`; the local system shuts down when the last handle is dropped.
- **Directory locking**: `dir` is exclusively locked while the system is running. A second `Engine::local` call on the same directory fails, whether from the same process or another.
- **Shapes**: `LocalConfig::default()` runs three block servers and three partition servers, with replication factor 3 for both blocks and partitions. `LocalConfig::single()` runs one of each with replication factor 1—the same API in a single-node topology that commits faster (no replication wait) but keeps only one copy of all data, so disk loss loses data. Construct it with the built-in registry as `LocalConfig { registry: magoidb::model::registry(), ..LocalConfig::single() }`. `LocalConfig::shape()` returns these four counts as a `Shape` (`block_servers`, `partition_servers`, `replication`, `partition_replication`). `LocalConfig::of_shape(shape)` builds a config for a given shape; combine it with `magoidb::engine::shape_of(dir)` to reopen a directory in its recorded shape.
- **The shape rule**: The first `Engine::local` call in a directory writes its shape to `magoi.shape`. Every subsequent start in that directory must supply the exact same four counts; passing any other shape (even with more servers) fails with `Error::Io` (`InvalidInput`) without starting any services. Opening an existing system directory whose `magoi.shape` is missing or corrupted fails with `Error::Io` (`InvalidData`). Changing a system's shape is an offline operational task (`docs/operators/operations.md`, not part of this guide).
- **Merge-function registry**: `LocalConfig::registry` maps partition type strings to merge functions on the partition servers. `LocalConfig::default()` uses an empty registry, which causes every partition type to fall back to `HeadOnly` ([`merge-functions.md`](merge-functions.md), section 2). Pass `magoidb::model::registry()` to register `named` and `tables` ([`tables.md`](tables.md)), as shown in the Quick Start.
- **Space reclamation**: `LocalConfig::reclaim` (`ReclaimConfig`) configures a background sweeper thread that tracks live data and reclaims unused blocks (such as those written by rejected commits or orphaned uploads) once they are older than `unfinished_for` (24 hours by default). Set `clear: false` to disable block reclamation while keeping tracking enabled. Historical versions remain untouched until a retention policy is set (below). While writes are active, the sweeper appends a periodic checkpoint entry to each partition's log roughly once an hour; this entry repeats the current root, so a partition's head index can advance even without new client commits.
- **Retention**: Controls how long a partition keeps historical versions. `ReclaimConfig::retention` sets the default for newly created partitions (all versions kept indefinitely by default). `partition.set_retention(Retention { versions, at_least, snapshots })` updates a partition's policy and persists it across restarts, overriding the config default. `versions` is either `Keep::For(duration)` or `Keep::Forever`, and at least `at_least` versions (100 by default) are retained regardless of age. `snapshots` optionally preserves selected versions older than `versions` (below). `partition.retention()` returns the active policy, and `partition.kept()` reports the readable history: all versions from index `from` onward, plus any earlier snapshots. `Engine::try_retention` previews how many versions a policy change would drop, and `Engine::change_retention` applies it to a single partition or to all existing and future partitions. Dropped versions are deleted permanently; extending the window later does not restore them. Specifying a duration shorter than the uncommitted-data protection window (24 hours by default) fails with `PartitionError::WindowTooShort`.
- **Snapshots**: Setting `snapshots` to `Some(Snapshots { every, keep, at_least })` retains one version per `every` interval for duration `keep`. Each snapshot is the latest version at an aligned multiple of `every` since the Unix epoch (1970-01-01 UTC)—for example, each UTC midnight when `every` is one day. If no commits occurred between two boundaries, they share a single snapshot. At least `at_least` snapshots are retained regardless of age. Snapshots are opened with `view_at` just like any other version. Because snapshots are promoted from versions aging out of the `versions` window, no snapshots are created or removed while `versions` is `Keep::Forever`. A partition retains at most 10,000 snapshots. Setting `every` below one hour (`LookupConfig::closest_snapshots`) fails with `PartitionError::SnapshotsTooClose`.
- **Client settings**: `LocalConfig::settings` (`Settings`) configures client-side parameters: `write_buffer`, `tree_memory_budget`, `max_idle_sets`, and the block-client and partition-client configurations (`block_client` and `partition_client`), including timeouts such as `commit_timeout`.

### Settings for speed

Keep the defaults unless you have a specific workload trade-off.

The measurements below were taken on the block servers alone (with no partitions or B-trees above them) on an older laptop with all servers sharing a single SATA SSD and `fsync` enabled. Four writer clients wrote 4 KiB chunks while reader clients performed random 4 KiB reads across a 40 GiB dataset (larger than RAM). Because a full record read or commit performs more work than a single block operation, treat these numbers as relative comparisons (reads and writes per second):

| Readers | `read_workers = 4` (default) | `read_workers = 0` |
| --- | --- | --- |
| 4 | 820–960 reads/s; 345–395 writes/s | 1,110–1,200 reads/s; 355–400 writes/s |
| 12 | 1,450–1,490 reads/s; 315–320 writes/s | 4,470–4,600 reads/s; 96–103 writes/s |
| 32 | 1,560–1,700 reads/s; 300–330 writes/s | 5,440–5,490 reads/s; 34–35 writes/s |
| 4 (no writers) | 7,130–7,150 reads/s | 4,180–4,240 reads/s |

- **`LocalConfig::block_server.read_workers`** (`magoidb::block_server::BlockServerConfig`, default `4`): Maximum number of dedicated read worker threads each block server uses in addition to its main loop thread. At `4`, write throughput holds steady at 300–400 writes/s regardless of reader count, and read-only throughput is highest. At `0`, each block server executes reads on its main thread: a few concurrent readers read slightly faster alongside writers, but higher reader counts starve writes.
- **`LocalConfig::sync_thread`** (default `false`): Runs file `fsync` calls on a dedicated thread per server so each server can continue handling messages while a sync is in flight. Under the same benchmark:
  - Reads alongside writers were 4–5x faster (3,700–3,800 reads/s with 4 readers; 7,100–7,750 reads/s with 12–32 readers), while writes dropped by ~25% with 4 readers (267–309 writes/s) and by 30–50% with 12–32 readers (159–212 writes/s), because the extra read I/O slowed disk syncs on the shared SSD.
  - Commit throughput increased from 210–285 commits/s to 320–370 commits/s for 4 clients on 4 partitions, and from ~560 commits/s to 775–790 commits/s for 16 clients on 16 partitions.
  - Enable `sync_thread` when read performance under concurrent writes matters more than raw write throughput.

**Single-node shape (`LocalConfig::single()`)**: The defaults remain recommended here as well. Measured on the same machine:

- With `read_workers = 0`, read-only throughput fell by 50–75% (1,730–1,770 reads/s vs. 7,430 reads/s for 4 KiB reads across 40 GiB), and write throughput alongside 4 readers (reading 64 KiB chunks) dropped to 14–20 writes/s (vs. ~440 writes/s).
- With `sync_thread = true`, reads alongside 4 writers were 3–27x faster (3,750–4,130 reads/s vs. 940–1,100 reads/s across 40 GiB), and commit throughput rose (860–1,040 commits/s vs. 780–800 for 16 clients on 16 partitions; 590–600 vs. 340–450 for 4 clients on 4 partitions), while writes alongside readers of the 40 GiB dataset were 12–27% slower.

### A partition: `Partition`

| Call | Description |
| --- | --- |
| `head()` | Returns the most recently committed `Head`. |
| `resume(pending)` | Resolves the final outcome of a commit that returned `InDoubt`. |
| `pause_up_to(bound)` | Sleeps for a random duration up to `bound` and returns the actual wait duration (used for backoff between commit retries). |
| `name()`, `kind()`, `caps()` | Returns the name, type string, and `TreeCaps` the partition was created with. |
| `upload()` | Starts an `Upload` for streaming bytes to storage without an open transaction: call `append(bytes)` as chunks arrive, then `finish()` to obtain an `Uploaded` handle. A model transaction can attach an `Uploaded` value to a key via `engine::Tx::adopt(key, &uploaded)` without copying bytes, across any number of transactions on the same partition. If dropped or never adopted, the data is invisible to all clients, and its space is reclaimed after `ReclaimConfig::unfinished_for` (24 hours by default). Application code typically uses uploads through `tables` ([`tables.md`](tables.md), section 4). |
| `version_at(time)` | Returns the `Head` that was current at `time` (a `std::time::SystemTime`). To read that version, pass its `index` to `named::view_at`. Fails with `PartitionError::NotFound` if the partition had no version at that time, or `PartitionError::Reclaimed` if that version has been dropped. A timestamp falling between two snapshots also fails with `PartitionError::Reclaimed`, unless no commits occurred between the earlier snapshot and `time`. Each version records the primary server's clock when committed; if the clock moves backward, new versions inherit the previous version's timestamp so timestamps are monotonic. |
| `begin()`, `view()`, `view_at(index)` | Opens a bare tree transaction or bare tree view. Intended for data-model implementations; application code should use the model's wrappers (`named::begin`, `named::view`, `named::view_at`). |

`Partition` is cheap to clone and can be sent across threads (`Send`).

### A transaction: `named::Tx`

`named::begin(&partition)` opens a transaction at the current head of a `named` partition, failing with `named::Error::WrongType` if the partition has a different type. Reads observe the transaction's base snapshot plus its own uncommitted edits; they never see commits made by other clients after `begin`.

| Call | Description |
| --- | --- |
| `get(key)`, `len(key)` | Reads the entire record or returns its byte length. A missing record reads as empty with length 0. |
| `put(key, bytes)`, `remove(key)` | Replaces or deletes the entire record. Calling `put` with empty bytes removes the record. |
| `insert(key, offset, bytes)`, `delete(key, offset, n)` | Inserts or removes bytes within a record. Offsets past the end of the record fail. |
| `overwrite(key, offset, bytes)` | Overwrites existing bytes within the record. All target bytes must already exist—unlike `RecordMut`'s `Write` implementation, `overwrite` never extends the record. |
| `append(key, bytes)` | Appends bytes to the end of the record as an *explicit append*, which merges with concurrent appends from other clients. |
| `appender(key)` | Returns a `Write` handle (`Appender`) whose writes are recorded as explicit appends, suitable for `io::copy` and `BufWriter`. |
| `compact(key)` | Rewrites a record fragmented by many small appends into full leaves without changing its byte contents. |
| `record(key)`, `record_mut(key)` | Returns a cursor-based handle (`Record` or `RecordMut`) for reading, or reading and writing. |
| `record_from(key)` | Returns a `Record` on the first record whose key is `key` or above, or `None` if there is none. System keys are excluded. |
| `keys(range)` | Iterates over existing record keys in `range` in ascending numeric order, excluding system keys (section 5). Yields `Result` items. |
| `create(name)` | Adds `name` to the catalog and returns its derived `RecordKey`. Fails if the name already exists or if its derived key already holds a record. |
| `open(name)` | Returns the `RecordKey` for `name` and records a read dependency on it: the commit will be rejected if another commit deletes `name` concurrently. Fails if `name` does not exist. |
| `lookup(name)` | Returns `Some(key)` if `name` exists, or `None` otherwise. Does not record a dependency on the name. |
| `delete_name(name)` | Removes `name` from the catalog and deletes its associated record. Fails if `name` does not exist. |
| `names(from)` | Iterates over catalog names in byte order starting at `from`. Yields `Result` items. |
| `base()` | Returns the `Head` entry the transaction started from. |
| `commit()` | Submits the transaction's changes as a single log entry and returns the new `Head`. |

- **System key protection**: Every mutating method rejects system keys (section 5).
- **A failed edit poisons the transaction**: If any mutating operation returns an error—whether called directly on the transaction (`put`, `remove`, `insert`, `delete`, `overwrite`, `append`, `compact`) or through a record handle (writes, appends, flushing buffered bytes, edit methods, `finish`, or dropping a handle with unflushed bytes)—`commit()` sends nothing to the server and returns an error: either the first failed edit's error, or `named::Error::Interrupted` if a catalog name operation also failed partway through (see [`transactions.md`](transactions.md), section 4, for precedence rules). Because an edit can fail partway through and leave partial changes in memory, any failed edit—even a rejected call that modified nothing, such as an out-of-bounds offset—poisons the transaction. Subsequent reads and edits still execute locally, but the transaction can never commit; drop it and start a new one. Failed reads, rejected seeks, and pre-check model refusals (`SystemKey`, or `Exists`/`Missing` from name calls) do **not** poison the transaction.
- **Discarding**: Dropping a transaction discards all uncommitted changes without sending anything to the server.
- **Threading**: `named::Tx` is `Send`. Record handles borrow their transaction and therefore remain on one thread.
- **Client pooling**: Each open transaction and view leases a client set from `Engine`'s pool until dropped. Avoid holding many transactions or views open unnecessarily.

### Record handles: `Record`, `RecordMut`, `Appender`

Record handles implement the standard `std::io` traits, so adapters like `BufReader`, `BufWriter`, and `io::copy` work directly on them.

```rust
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};

let mut tx = named::begin(&db1)?;
let mut rec = tx.record_mut(RecordKey::from_u128(8))?;
rec.write_all(b"line one\nline two\n")?;   // an io::Error converts into Error
rec.seek(SeekFrom::Start(5))?;
rec.write_all(b"ONE")?;                     // overwrites, as in a file
rec.finish()?;                              // applies what is gathered, reports errors
tx.commit()?;

let view = named::view(&db1)?;
let mut line = String::new();
BufReader::new(view.record(RecordKey::from_u128(8))?).read_line(&mut line)?;
assert_eq!(line, "line ONE\n");
```

- **`Record`** (from a transaction or view): implements `Read` and `Seek`, plus `len`, `seek_data`, and `seek_hole`. `next_record()` moves the handle to the next record in key order, at position 0, and returns `false`, leaving the handle where it was, when there is none (it never moves on to a system key). To read many records in key order, call `record_from` and then `next_record`: that reads each block of the tree once, where `keys` with a `record` for each key walks the tree twice per record.
- **`RecordMut`** (from a transaction): also implements `Write` (overwriting at the current cursor and extending past the end), plus `insert`, `delete`, `insert_zeros`, `truncate`, and `append`.
- **Flushing with `finish()`**: Always call `finish()` when done with a `RecordMut` or `Appender` to flush buffered writes and surface any error immediately. Dropping the handle also flushes buffered bytes, but any failure is deferred until `commit()`. In both cases, a flush failure poisons the transaction, ensuring that unflushed bytes dropped by a wrapper such as `BufWriter` are never silently lost.
- **Sparse holes**: Seeking past the end of a record is allowed. Writing past the end creates a *hole* between the previous end and the write offset; holes read back as zero bytes and consume no storage space.

### Views: `named::View`

`named::view(&partition)` opens a read-only view at the current head, and `named::view_at(&partition, index)` opens a view at an earlier log entry (failing with `PartitionError::NotFound` if that entry does not exist, or `PartitionError::Reclaimed` if that version has been dropped). A view provides `get`, `len`, `record`, `record_from` and `keys` (both excluding system keys), `lookup`, `names`, and `head` against a single committed entry. A view always sees the same immutable state for as long as its version is retained. If the version is dropped while the view is still open, any read that accesses reclaimed blocks fails with `Error::Partition(PartitionError::Reclaimed)`.

### Reading and editing through traits: `Snapshot` and `Edit`

Both `named::Tx` and `named::View` implement `Snapshot`, which provides `record(key)`, `len(key)`, `record_from(key)`, and `keys(range)`. Read-only helper functions that accept `&impl Snapshot` work on both views and transactions; when passed a transaction, they see that transaction's uncommitted edits.

```rust
use std::io::Read;
use magoidb::engine::{Error, Snapshot};

fn first_byte(s: &impl Snapshot, key: RecordKey) -> Result<Option<u8>, Error> {
    let mut byte = [0];
    let n = s.record(key)?.read(&mut byte)?;
    Ok((n == 1).then_some(byte[0]))
}

let mut tx = named::begin(&db1)?;
tx.put(RecordKey::from_u128(9), b"xyz")?;
assert_eq!(first_byte(&tx, RecordKey::from_u128(9))?, Some(b'x'));  // its own edit
tx.commit()?;
assert_eq!(first_byte(&named::view(&db1)?, RecordKey::from_u128(9))?, Some(b'x'));
```

`named::Tx` also implements `Edit`, which provides the six key-level mutation methods (`put`, `insert`, `delete`, `overwrite`, `append`, and `compact`) with the handle's validation rules. Mutating helper functions accept `&mut impl Edit`. The collections library (`magoidb::collections`) performs all reads and writes through these traits, and data-model merge functions use the same trait methods when merging trees ([`merge-functions.md`](merge-functions.md), section 4).

### The tree transaction: `engine::Tx`

`Partition::begin` returns the bare tree transaction wrapped by `named::Tx`. It exposes the same record operations (without catalog name calls), permits writing to any key (including system keys), and adds three methods for data-model commits: `edits()` (each modified key and its edit kind), `has_pending()`, and `base_len(key)`. It writes no model metadata and is intended solely for implementing data models.

**Cancellation (`StopFlag`)**: For data models with long-running operations, another thread can cancel work on a `engine::Tx` by attaching a `StopFlag` via `set_stop(Some(flag))`. Once any thread calls `flag.stop(reason)`, every subsequent read and edit fails with `Error::Tree(BTreeError::Stopped)` until `set_stop(None)` is called. `stop_flag()` returns the attached flag, `check_stop()` returns an error if the flag is set, and `flag.reason()` returns the first `StopReason` supplied. `engine::View` also provides `set_stop` and `check_stop`. See [`merge-functions.md`](merge-functions.md) (section 4) for how models handle cancellation; `tables` and `magoidb::sql` support cancellation natively, whereas `named` (whose operations are short) does not.

**Do not use `engine::Tx` on a `named` partition.** A bare `engine::Tx` writes no `named` metadata, leaving the base entry's write set and operation log in the tree—which the merge function would otherwise misinterpret as the new commit's changes. To prevent this, `named::Tx` stamps every commit with its base log index (`named::STAMP`), and `named`'s merge function rejects any proposal whose stamp does not match its base index (whether on the head or behind it) as a `Conflict` with no detail.

### Errors: `Error`

| Variant | Meaning |
| --- | --- |
| `Rejected { reason, head }` | The commit was not added to the log. All changes in the transaction are lost. |
| `UploadExpired` | A transaction attempted to adopt an upload that started longer ago than the uncommitted-data protection window (`ReclaimConfig::unfinished_for`, 24 hours by default). Retrying with the same upload will fail again; upload the bytes again. |
| `Partition(PartitionError::Reclaimed)` | The version a view or transaction is reading has been dropped, or a transaction tried to read back uncommitted data of its own that aged past the protection window. Retry from the new head. |
| `InDoubt(pending)` | No response arrived before the timeout. The commit may or may not have been added. |
| `Tree(_)` | A block could not be read or written, an edit was out of bounds, or the transaction was stopped (`BTreeError::Stopped`). When returned from `commit`, this is the error of the transaction's first failed edit or its flush error. |
| `Partition(_)` | The partition service could not be reached or rejected the request (`NotFound`, `Exists`, `NoServers`, `InvalidName`, `InvalidCaps`, `WindowTooShort`, `SnapshotsTooClose`, `Unavailable`). |
| `Model(_)` | A data-model refusal. For `named`, this wraps a `named::Error` (see below). |
| `Io(_)` | Starting the local system failed, or an external `io::Error` was returned through a record handle. |

`named` refusals are stored as a `named::Error` inside `Error::Model` and can be extracted with `named::Error::of(&err)`:

| `named::Error` | Meaning |
| --- | --- |
| `SystemKey(key)` | A mutating call targeted a reserved system key. |
| `WrongType(kind)` | `begin`, `view`, or `view_at` was called on a partition whose type is not `"named"`. |
| `Exists(name)` | `create` failed because `name` already exists or its derived key already holds a record. |
| `Missing(name)` | `open` or `delete_name` failed because `name` does not exist. |
| `NameTooLong { len, limit }` | A name longer than 1,023 bytes was passed to `create`, `open`, `lookup`, or `delete_name`. (`names(from)` accepts any starting prefix string.) |
| `Catalog(_)` | The catalog record could not be decoded as a valid set of names. |
| `Interrupted` | Returned by `commit` when a catalog name operation failed partway through (for example, a block read/write error while updating the catalog), leaving the transaction potentially half-applied. Drop the transaction and start over. |

```rust
let mut tx = named::begin(&db1)?;
let err = tx.create("/user/bob/hello.txt").unwrap_err();   // made in the quick start
assert!(matches!(named::Error::of(&err), Some(named::Error::Exists(_))));
```

`Error` converts losslessly to and from `std::io::Error`, so `?` works directly on record-handle I/O calls inside functions returning `magoidb::engine::Error`.

### SQL: `magoidb::sql`

A `tables` partition also supports SQL execution inside a caller-managed `tables::Tx` ([`sql.md`](sql.md)):

- **DDL**: `CREATE TABLE`, `DROP TABLE`, `ALTER TABLE ... ADD [COLUMN]` and `DROP [COLUMN]` (a `DEFAULT` clause on `ADD` specifies the backfill value for existing rows, not a default for future inserts), `CREATE INDEX`, and `DROP INDEX`.
- **Queries**: `SELECT [DISTINCT] <items> FROM <sources> [WHERE <expression>] [GROUP BY <keys>] [HAVING <expression>] [ORDER BY <keys>] [LIMIT <count> [OFFSET <offset>]]` over partition tables and read-only system tables (which expose schema metadata and statistics as rows). Supports comma joins, `CROSS JOIN`, `JOIN`, `LEFT JOIN`, and `RIGHT JOIN`, with join order chosen by the planner from estimated table sizes.
- **DML**: `INSERT`, `UPDATE`, and `DELETE` on a single partition table (`UPDATE` and `DELETE` support the same `ORDER BY` and `LIMIT` clauses). Each write statement collects its changes and applies them in a single batch call on `tables`, validating the entire batch before making the first edit.
- **Query planning and execution**:
  - **Index selection**: Queries, `UPDATE`s, and `DELETE`s whose `WHERE` clause compares an indexed column (or a row value of indexed columns, such as `(a, b) > (?, ?)`) against a constant—or matches a `LIKE` pattern with a literal prefix—can scan through an index. Before picking an index, the planner rewrites conditions (converting single-column `OR` point comparisons into `IN`, inferring predicates across column equalities, and pushing `HAVING` conditions on grouping keys into `WHERE`). The planner selects an index by schema rules or cost estimates, can combine multiple indexes for `OR` or `AND`, can scan past an index's leading column, and can use an index that satisfies `ORDER BY` with `LIMIT` to read in order and stop early. Otherwise, it performs a full table scan.
  - **Projections, covering indexes, and index aggregates**: Reads fetch only the columns referenced by the statement, using an index-only scan (covering index) whenever the index entries contain all needed columns. `count`, `min`, and `max` can be satisfied directly from an index, and `GROUP BY` can be computed via index hops.
  - **Joins**: Inner tables in a join are either probed via an index on the join column for each outer row, held in memory and keyed by the equality join columns, or scanned row by row.
  - **Expressions and types**: Expressions are strictly typed at plan time, `NULL` uses three-valued logic, and comparisons follow the collation ordering of `tables` indexes. Seventeen scalar functions, `LIKE`, five aggregate functions, and row values are supported.
- **Plans and statistics**: `EXPLAIN <statement>` returns the query plan as text (one row per line) without executing anything. `EXPLAIN ESTIMATE <statement>` includes the planner's estimated row count and cost for each read. `ANALYZE [table]` collects table statistics that the planner uses in place of default guesses; statistics age until the next `ANALYZE`. All other statements are rejected.

| Call | Description |
| --- | --- |
| `sql::prepare(text)` | Parses a single SQL statement into a `Prepared` handle, which can be executed across any number of transactions. |
| `Params::new()`, `Params::positional(values)`, `.named(name, value)` | Binds values for `?`, `?N`, and `:name` parameters. Each parameter inherits the type of its bound value. |
| `sql::execute(&mut tx, &prepared, &params)` | Plans and executes the statement against `tx`, returning a `ResultSet` (`columns`, `types`, `rows`, and `rows_changed` for writes). A rejected statement leaves the transaction unchanged, regardless of how many rows it would have written. |
| `sql::execute_with(&mut tx, &prepared, &params, &limits)` | Like `execute`, but can be cancelled from another thread and enforces limits on row-buffer memory and result size, failing with `sql::Error::Stopped`. When stopped, either nothing was modified or the transaction is ended (`tx.is_ended()`). |
| `sql::create_plan(&tx, &prepared, &params)` | Builds the execution plan that `execute` would run without executing it. `plan.to_string()` formats the plan as the same lines returned by `EXPLAIN`. |

Errors are returned as `sql::Error`, including `Type` (expression type mismatch), `Evaluation` (a value that could not be computed for a row), `Parameter` (a missing or unused parameter), and `Db` (wrapping errors from `tables` and lower layers).

## 5. Records and keys

- **Key space**: Every key is a `u128` (`RecordKey::from_u128(n)` and `as_u128()`). Keys are ordered numerically, and `keys(range)` iterates in ascending numeric order. Applications choose how to map domain identifiers (tables, rows, paths) onto keys.
- **System keys**: The top 65,536 keys (`magoidb::model::SYSTEM_KEYS`, starting at `u128::MAX - 0xFFFF`) are reserved for data-model metadata. Never use them for application data. The `named` handle rejects edits to system keys with `named::Error::SystemKey` and excludes them from `keys()`, although they remain readable. `named` uses four system keys:
  - `u128::MAX` (`named::WRITE_SET`): the commit's write set
  - `u128::MAX - 1` (`named::LOG`): the commit's operation log
  - `u128::MAX - 2` (`named::CATALOG`): the catalog of names
  - `u128::MAX - 3` (`named::STAMP`): the commit's base-index stamp
- **Named records**: A name's key is derived by hashing the name with `named::key_of(name)` (128-bit FNV-1a, remapped outside `SYSTEM_KEYS`), so all clients compute the same key for a name without coordination. A name is a UTF-8 `&str` of at most 1,023 bytes (`named::MAX_NAME`). Records do not require names: any non-system key can be edited directly, and the catalog records only which names exist. `create` fails if the name's derived key already holds a record.
- **No empty records**: A record with zero bytes does not exist. Removing the last byte deletes the record, and a missing record reads as empty. There is no distinction between "empty" and "absent".
- **Large sparse records**: Records can be very large and sparse. Reading or modifying a byte range traverses only the path to that range rather than scanning the whole record.
- **Size limit**: A tree's total size must stay below 2^63 bytes.

## 6. Choosing partitions

Choose your partitioning layout up front; changing it later requires copying data into new partitions.

- **Use one partition** when data must satisfy shared invariants. Every commit is checked against the entire partition, and readers observe a single consistent snapshot of all data.
- **Use multiple partitions (sharding)** when a single partition's commit throughput is not enough and the data divides into subsets that rarely change together. The application names the shards and routes requests to them:

```rust
const SHARDS: u128 = 4;

/// The partition that holds `key`.
fn shard_name(key: RecordKey) -> String {
    format!("users-{}", key.as_u128() % SHARDS)
}

for shard in 0..SHARDS {
    engine.create_partition(&format!("users-{shard}"), named::KIND, TreeCaps::DEFAULT)?;
}

// Writers on any threads, each committing to its key's shard.
let key = RecordKey::from_u128(1005);
let shard = engine.partition(&shard_name(key))?;
let mut tx = named::begin(&shard)?;
tx.put(key, b"user 1005")?;
tx.commit()?;
```

Sharding gives up the following guarantees across partition boundaries:

- **No cross-partition transactions**: Every transaction targets a single partition. Updating two shards requires two commits: one can be rejected or end `InDoubt` while the other commits, and a crash between them leaves the update half-applied.
- **No cross-partition invariants**: A merge function sees only one partition. Uniqueness constraints, references, totals, and catalog names hold within each shard, not across shards.
- **No cross-partition snapshots**: Views opened on two partitions represent two separate points in time, not a single atomic snapshot across both. A reader can observe the first commit of a two-shard update without the second.
- **Per-shard guarantees remain intact**: Nothing is weakened within an individual shard; its commit log is still totally ordered and its invariants hold.

Co-locate data that must be updated or validated together in the same partition. When an operation must span shards, handle the failure modes in application code: order commits so intermediate states are harmless (for example, write the referenced object before writing the reference), make each step idempotent, and include recovery logic to detect and complete partially applied updates.

Different partitions can also use different types—for example, a strict `HeadOnly` partition for tightly coupled records alongside a `named` partition for append-only logs shared by many writers.

## 7. What each type guarantees

| Type | Commit is accepted when | Best suited for |
| --- | --- | --- |
| Any type with no registered merge function (`HeadOnly`) | The transaction's base is still the current head (no other commit landed since `begin`). Otherwise rejected as `Stale`. | Data requiring strict serializability where every transaction must see all prior commits. Concurrent writers experience contention and must retry. |
| `"named"` (`named::KIND`) | No record modified by the transaction was modified by a concurrent commit since `begin`—except concurrent explicit appends to the same record, which merge in commit order. Every name created is still unused at the head, and every name deleted or `open`ed still exists. Otherwise rejected as `Conflict`. | Independent keyed records, append-only records written by many clients concurrently, and catalog names created once and deleted once. |
| `"tables"` (`tables::KIND`) | No row written by the transaction was modified concurrently since `begin`; every unique key written is free at the head; no table written was dropped or had its schema altered concurrently (and no table being dropped was written to concurrently); and if the transaction altered any schema (creating/dropping a table, or adding/dropping a column or index), no other commit altered any schema concurrently. Newly built indexes catch up with concurrently written rows up to a limit. Otherwise rejected as `Conflict` (classified by `tables::Rejection::of` as a serialization failure or constraint violation). | Typed relational rows queried by ID or index under concurrent writes ([`tables.md`](tables.md)). |
| Custom type | Determined by your registered merge function. | Domain invariants that the built-in models cannot express. |

**Write skew in `named`**: `named` checks writes and `open`ed names, not arbitrary reads. Two concurrent transactions can each read a record modified by the other, write to different records, and both commit (write skew). If a decision depends on a record's contents, either modify that record in the same transaction or use a stricter partition type. If it depends on a name's existence, call `open(name)`.

**Unregistered types silently default to `HeadOnly`**: Passing a type string with no registered merge function produces no error. A typo (such as `"name"` instead of `"named"`) or omitting `model::registry()` from `LocalConfig` silently creates a `HeadOnly` partition where every concurrent commit fails with `Stale`. Always use the type constants (`named::KIND`, `tables::KIND`) and pass `magoidb::model::registry()`.

See [`merge-functions.md`](merge-functions.md) for the complete merge rules and instructions for writing custom data models.

## 8. What is not there

Do not look for these features or write code that assumes them:

- Cross-partition transactions, invariants, or atomic snapshots.
- Built-in shard routing or key-to-partition mapping (routing is the application's responsibility).
- Listing, deleting, renaming, or copying partitions; changing a partition's type or `TreeCaps`; or creating a partition from another partition's snapshot.
- Connecting to a system in another process or on another host (`Engine::local` runs all services in the current process).
- Asynchronous APIs (every call blocks; use threads for concurrency).
- Automatic transaction retries (rejected commits always return to the caller; see [`transactions.md`](transactions.md), section 7).
- Read-set conflict detection on records. The only checked read is `named::Tx::open`; in a `tables` partition, no reads are checked.
- SQL features beyond what `magoidb::sql` implements. `tables` provides tables, rows, and indexes, and `magoidb::sql` supports DDL, single-table writes, and queries with `WHERE`, joins (excluding `FULL JOIN`), subqueries, row values, aggregates, `GROUP BY`, `HAVING`, `DISTINCT`, `ORDER BY`, `LIMIT`, and `UNION`/`UNION ALL` ([`sql.md`](sql.md)). There are no SQL views, and planner statistics are updated only by `ANALYZE` ([`tables.md`](tables.md), section 5).
- Renaming a catalog name. A name's key is its hash, so a different name maps to a different record.
- Rolling back to an earlier version as the new head. Read the historical version with `view_at` and write the desired state in a new transaction.
- Pinning an arbitrary historical version. Partition snapshots are selected strictly by time intervals (section 4).
- Persistent `PendingCommit` handles across process restarts. If the process terminates while a commit is `InDoubt`, inspecting the stored data is the only way to determine whether it committed.

## 9. Rules to keep

1. Always pass `magoidb::model::registry()` in `LocalConfig`, and create partitions using a model's type constant (such as `named::KIND`).
2. Always access a `named` partition through the model's handle (`named::begin`, `named::view`, `named::view_at`). Never use `Partition::begin` on a `named` partition (section 4).
3. A rejected commit discards all of its changes. To retry, open a new transaction on the new head and re-read all inputs from it. Do not carry over state from the previous attempt, and avoid non-idempotent side effects outside the transaction ([`transactions.md`](transactions.md), section 7).
4. Never blindly re-execute a transaction whose commit returned `InDoubt`. Resume it instead ([`transactions.md`](transactions.md), section 8).
5. To append to a record concurrently with other clients, use `append` or an `Appender`. Writing at the end by any other method (`insert` at the record's length, or `Write` on a `RecordMut`) conflicts with concurrent appends.
6. After a commit succeeds, read the committed state from the returned `Head` (`named::view_at(&partition, head.index)`) rather than assuming your transaction's pre-commit view is final—a merge may have placed your appended bytes after another client's appends.
7. Keep transactions short. Longer transactions are more likely to hit conflicts, and a transaction whose base has been out of date for an hour is rejected with `BaseTooOld`. A transaction whose written blocks or adopted uploads are older than 24 hours is rejected with `Expired`.
8. Never store application data under a system key.
9. To guard against another client deleting a name your transaction depends on, use `open(name)`. `lookup(name)` records no dependency: if another client deletes the name while its record is empty, a concurrent append made via `lookup` will still merge, leaving an unnamed record at that key. Subsequent `create(name)` calls will then fail until a transaction removes the orphaned record and recreates the name (`remove(key_of(name))` followed by `create(name)` in one transaction).
