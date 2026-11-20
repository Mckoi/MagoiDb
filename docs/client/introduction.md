# Client guide: introduction

This guide is for agents writing application code that uses this database as a client,
through the client API in `db::magoi`. It covers what a client needs: the model, the
calls, and what each guarantees. It leaves out the layers below (block services, the
B-tree's structure, replication), which `CLAUDE.md` and the plans in `docs/` describe.

| File | What it covers |
| --- | --- |
| `introduction.md` (this file) | The model, why it is shaped this way, the API, choosing partitions |
| [`transactions.md`](transactions.md) | What happens to a transaction from `begin` to the answer, every outcome and what to do about it |
| [`merge-functions.md`](merge-functions.md) | How commits made at the same time are accepted, merged or rejected: `HeadOnly`, `records`, and writing a type of your own |
| [`collections.md`](collections.md) | `db::collections`: lists, sets and maps, each stored in one record, built on this API |

Every snippet in these files was compiled against the code as of 19 November 2026, and
run on a local system, as was every row of the two-client table in
`merge-functions.md`; the `Snapshot` snippet of section 4 and those of `collections.md`
were added and run on 20 November 2026. The one exception is the `InDoubt` example,
which was compiled only. The rustdoc in `src/magoi.rs` and `src/magoi/` is the
reference for each call.

## 1. The model

- **A record** is a run of bytes named by a 128-bit `RecordKey`. It can be read, written,
  extended and cut at any offset, like a file.
- **A partition** is one named database: a name, a *type*, and a *commit log*. Each
  entry of the log is the root of a whole tree of records, so each entry is one
  complete version of the database.
- **The head** is the last committed entry. A `Head` is an `index` (the entry's place in
  the log) and a `root`.
- **A transaction** opens the tree at the head, edits a private copy in memory, and
  asks for its new root to be added to the log as one entry. Nothing it does is visible
  to anyone until that entry is committed, and then all of it is.
- **A merge function**, chosen by the partition's type, decides on every commit whether
  the new root is accepted, merged with what others committed meanwhile, or rejected.

Stored data never changes in place. An edit writes new blocks and a new root, and the
old root still names the old version. Everything below follows from that.

## 2. What the design is for

**Snapshots cost nothing.** Every committed entry is a full, unchanging version of the
partition. Keep a `Head`'s `index` and open that version at any time with `view_at`. A
view is never affected by later commits, so a long read needs no lock and blocks no
writer. Nothing is reclaimed today: every version stays readable.

**One partition gives strong consistency.** A partition has one primary, and every
commit to it goes through that primary's one merge worker, one at a time. Its log is a
single order of commits, and each entry is committed only when a majority of the
partition's servers hold it. The merge function sees every commit, so whatever rule it
enforces holds across everything in the partition.

**More partitions give more write throughput, and weaker rules between them.** The one
worker limits a partition's commit rate. Each partition has its own primary and its own
worker, so spreading data over several partitions (*shards*) raises the total commit
rate with their number. The price: nothing is checked across two partitions. A change
that touches two shards is two commits, and one can be added while the other is
rejected.

These are two separate settings:

| Setting | Decides | Chosen by |
| --- | --- | --- |
| The partition's **type** | How strict the partition is inside: which commits made at the same time are merged and which are rejected | `create_partition(name, kind, caps)` |
| The **number of partitions** | Throughput, and how much data shares one set of rules | The application: it decides which partition holds which data |

A looser type rejects fewer commits and does less work for each, but it does not lift
the one-worker limit. Only more partitions do.

## 3. Quick start

```rust
use db::magoi::{Error, LocalConfig, Magoi, RECORDS, RecordKey, TreeCaps};

// Starts a whole system in this process, in the directory "data".
let magoi = Magoi::local("data", LocalConfig::default())?;
magoi.create_partition("db1", RECORDS, TreeCaps::DEFAULT)?;
let db1 = magoi.partition("db1")?;
let key = RecordKey::from_u128(7);

// One transaction. `transact` runs the closure again if the commit is rejected.
let ((), head) = db1.transact(|tx| {
    tx.put(key, b"hello")?;
    Ok::<_, Error>(())
})?;

// The same by hand.
let mut tx = db1.begin()?;
assert_eq!(tx.get(key)?, b"hello");
tx.append(key, b" world")?;
let head2 = tx.commit()?;

// The earlier version is still there, and never changes.
let old = db1.view_at(head.index)?;
assert_eq!(old.get(key)?, b"hello");
assert_eq!(db1.view()?.get(key)?, b"hello world");
```

Prefer `transact` to `begin` and `commit`. It handles the rejections that mean "start
again from the new head" and the commit whose outcome is unknown; by hand, the caller
must handle both ([`transactions.md`](transactions.md), sections 6 to 8).

## 4. The API

Everything is in `db::magoi`. Every call blocks.

### The system: `Magoi`

| Call | What it does |
| --- | --- |
| `Magoi::local(dir, LocalConfig)` | Starts a lookup service, block servers and partition servers (three of each by default) on threads in this process, in subdirectories of `dir`. It is the only public way in. Starting again from the same directory recovers the data. |
| `create_partition(name, kind, caps)` | Creates a partition. `kind` is the type, a string; `caps` is the tree's shape, normally `TreeCaps::DEFAULT`. Creating one that exists with the same type and caps succeeds; with another type or other caps it fails `PartitionError::Exists`. All three are fixed for good. |
| `partition(name)` | Finds a partition. `PartitionError::NotFound` if there is none. |

- `Magoi` is `Clone + Send + Sync`. Clone it freely and use it from any thread.
- Partitions, transactions and views each hold a clone. The system stops when the last
  of them is dropped.
- `dir` is locked while the system runs. A second `Magoi::local` on it fails, in this
  process or another.
- `LocalConfig::settings` (`Settings`) holds the clients' settings: `max_attempts`,
  `retry_backoff`, `max_backoff`, `write_buffer`, `tree_memory_budget`, and the two
  clients' timeouts.

### A partition: `Partition`

| Call | What it does |
| --- | --- |
| `begin()` | A transaction on the head. |
| `transact(f)` | Runs `f` on a new transaction, commits it, and returns `f`'s value and the new head. Runs `f` again when the commit is rejected for a reason another attempt can cure. |
| `head()` | The last committed entry. |
| `view()` | A read-only view at the head. |
| `view_at(index)` | A read-only view at an earlier entry. `PartitionError::NotFound` if the log has no such entry. |
| `resume(pending)` | Finds the true answer of a commit that ended in doubt. |
| `name()`, `kind()`, `caps()` | What the partition was created with. |

`Partition` is cheap to clone, and can be sent to another thread.

### A transaction: `Tx`

Reads see the base version plus this transaction's own edits. They do not see commits
others make after `begin`.

| Call | What it does |
| --- | --- |
| `get(key)`, `len(key)` | The whole record, or its length. A missing record reads as empty, with length 0. |
| `put(key, bytes)`, `remove(key)` | Replaces or removes the whole record. `put` with empty bytes removes it. |
| `insert(key, offset, bytes)`, `delete(key, offset, n)` | Inserts or removes bytes inside the record. Offsets past the end fail. |
| `append(key, bytes)` | Adds bytes at the end as an *explicit append*, which merges with other clients' appends in a `records` partition. |
| `appender(key)` | A `Write` handle whose writes are explicit appends, for `io::copy` and `BufWriter`. |
| `compact(key)` | Packs a record that many small appends built up. The bytes stay the same. |
| `record(key)`, `record_mut(key)` | A handle with a position, for reading, or for reading and writing. |
| `keys(range)` | The record keys in a range, in order. Each item is a `Result`. |
| `put_system(key, bytes)` | Writes a system record, for a type of your own ([`merge-functions.md`](merge-functions.md), section 4). |
| `base()` | The entry the transaction started from. |
| `commit()` | Asks for the changes to be added as one entry, and returns the new head. |

- Dropping a transaction discards it. Nothing is sent.
- `Tx` is `Send`. A record handle borrows its transaction, so it stays on one thread.
- A transaction holds a set of clients from a pool until it ends. So does a view. Do
  not keep many of them open for no reason.

### Record handles: `Record`, `RecordMut`, `Appender`

They implement the `std::io` traits, so the standard readers and writers work on them.

```rust
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};

let ((), _) = db1.transact(|tx| {
    let mut rec = tx.record_mut(RecordKey::from_u128(8))?;
    rec.write_all(b"line one\nline two\n")?;   // an io::Error converts into Error
    rec.seek(SeekFrom::Start(5))?;
    rec.write_all(b"ONE")?;                     // overwrites, as in a file
    rec.finish()?;                              // applies what is gathered, reports errors
    Ok::<_, Error>(())
})?;

let view = db1.view()?;
let mut line = String::new();
BufReader::new(view.record(RecordKey::from_u128(8))?).read_line(&mut line)?;
assert_eq!(line, "line ONE\n");
```

- `Record` (from a `Tx` or a `View`): `Read`, `Seek`, `len`, `seek_data`, `seek_hole`.
- `RecordMut` (from a `Tx`): also `Write`, which overwrites and extends at the end, and
  `insert`, `delete`, `insert_zeros`, `truncate`, `append`.
- Call `finish()` when done with a `RecordMut` or an `Appender`. A handle that is
  dropped still applies its gathered bytes, but a failure then shows up only at
  `commit`.
- A seek past the end is allowed. A write there first opens a *hole*, which reads as
  zeros and takes no space.

### Views: `View`

`get`, `len`, `record`, `keys` and `head`, on one committed entry. A view can be kept as
long as wanted, and reads the same bytes every time.

### Reading from either: `Snapshot`

`Tx` and `View` both implement the trait `Snapshot`, whose one call is `record(key)`,
a read-only handle as above. Code that only reads takes `&impl Snapshot`, and works on
a view and on a transaction alike; from a transaction, it sees that transaction's own
edits so far.

```rust
use std::io::Read;
use db::magoi::Snapshot;

fn first_byte(s: &impl Snapshot, key: RecordKey) -> Result<Option<u8>, Error> {
    let mut byte = [0];
    let n = s.record(key)?.read(&mut byte)?;
    Ok((n == 1).then_some(byte[0]))
}

let ((), _) = db1.transact(|tx| {
    tx.put(RecordKey::from_u128(9), b"xyz")?;
    assert_eq!(first_byte(&*tx, RecordKey::from_u128(9))?, Some(b'x'));
    Ok::<_, Error>(())
})?;
assert_eq!(first_byte(&db1.view()?, RecordKey::from_u128(9))?, Some(b'x'));
```

Inside a `transact` closure, `tx` is a `&mut Tx`; `&*tx` passes it where a
`&impl Snapshot` is wanted. The collections library (`db::collections`) takes every
read this way.

### Errors: `Error`

| Variant | Meaning |
| --- | --- |
| `Rejected { reason, head }` | The commit was not added. The changes are lost. |
| `InDoubt(pending)` | No answer in time. The commit may or may not have been added. |
| `Tree(_)` | A block could not be read or written, or an edit was out of bounds. |
| `Partition(_)` | The partition service could not be reached, or refused: `NotFound`, `Exists`, `NoServers`, `InvalidName`, `InvalidCaps`, `Unavailable`. |
| `SystemKey(key)` | An edit named a system key. |
| `Io(_)` | Starting the system failed, or a foreign `io::Error` came through a handle. |

`Error` converts to and from `io::Error` without losing the error inside, so `?` works
on handle calls in a closure that returns `Error`.

## 5. Records and keys

- A key is any `u128`: `RecordKey::from_u128(n)`, and `as_u128()` back. Keys are ordered
  as numbers, and `keys(range)` walks them in that order. How an application maps its
  own names (tables, rows, paths) onto keys is its own choice.
- **The top 65,536 keys are system keys** (`SYSTEM_KEYS`, from `u128::MAX - 0xFFFF`).
  Never use them for data. Every ordinary edit refuses one with `Error::SystemKey`.
  They can be read, and `keys` leaves them out.
- A record with no bytes does not exist. Removing the last byte removes the record, and
  a missing record reads as empty. There is no "empty but present".
- A record can be very large and sparse. Reading or changing a part of it costs a walk
  to that part, not the whole record.
- A tree stays below 2^63 bytes in all.

## 6. Choosing partitions

Decide this first. It cannot be changed without copying the data.

**One partition** when the data must obey rules together. Every commit is checked
against everything else in the partition, and readers see one version of all of it.

**Several partitions** when the commit rate of one is not enough, and the data divides
into parts that rarely need to change together. The application names the shards and
routes to them itself:

```rust
const SHARDS: u128 = 4;

/// The partition that holds `key`.
fn shard_name(key: RecordKey) -> String {
    format!("users-{}", key.as_u128() % SHARDS)
}

for shard in 0..SHARDS {
    magoi.create_partition(&format!("users-{shard}"), RECORDS, TreeCaps::DEFAULT)?;
}

// Writers on any threads, each committing to its key's shard.
let key = RecordKey::from_u128(1005);
let shard = magoi.partition(&shard_name(key))?;
shard.transact(|tx| {
    tx.put(key, b"user 1005")?;
    Ok::<_, Error>(())
})?;
```

What sharding gives up, exactly:

- **No transaction spans partitions.** A `Tx` belongs to one partition. A change to two
  shards is two commits. Either can be rejected, or end in doubt, while the other is
  added, and a crash between them leaves one done.
- **No rule spans partitions.** A merge function sees one partition only. Uniqueness,
  references and totals hold within a shard and not across shards.
- **No read spans partitions.** Views of two partitions are two separate versions, not
  one moment across both. A reader can see the first commit of a two-shard change
  without the second.
- **Each key still has one order.** Within a shard nothing is weakened: its log is one
  order, and its rules hold.

So put data that must change together, or be checked together, in the same partition.
Where a change does cross shards, the application carries the cost: order the commits
so that the state between them is harmless (write the thing referred to before the
reference), make each step safe to do twice, and expect to find and finish half-done
changes.

Partitions can also differ in type. One whose records depend on each other can be
strict, while one of logs that many clients append to uses `records`.

## 7. What each type guarantees

| Type | A commit is added when | Use it for |
| --- | --- | --- |
| Any type with no function registered (`HeadOnly`) | It was built on the head: nobody else committed since its `begin`. Otherwise `Stale`. | Data where every transaction must see everything before it. Commits are fully serial. Writers at the same time each lose some rounds and run again. |
| `"records"` (`RECORDS`) | No record it changed was changed by another commit since its `begin`. Appends to the same record are the exception: they merge, landing in commit order. Otherwise `Conflict`. | Data where records are independent of each other, and append-only records that many clients add to. |
| A type of your own | Whatever its function decides. | Rules the two above cannot express. |

`records` checks writes only. It does not know what a transaction read. Two transactions
can each read a record the other changes, each write a different record, and both be
added (write skew). If a decision depends on a record, either change that record in the
same transaction, or use a stricter type.

**A type string with no function registered gets `HeadOnly`, with no error.** A typing
mistake in the type (`"record"` for `"records"`) makes a stricter partition, not a
failure. Use the constant `RECORDS`.

[`merge-functions.md`](merge-functions.md) gives the rules in full.

## 8. What is not there

Do not look for these, and do not write code that assumes them:

- A transaction, a rule or a view across partitions.
- A shard router, or any mapping from keys to partitions. The application does it.
- Listing, deleting, renaming or copying partitions, or changing a partition's type or
  caps. A partition cannot be started from another's snapshot.
- Joining a system in another process or on another machine. `Magoi::local` runs
  everything in this process.
- Async calls. Every call blocks; use threads.
- Conflicts on records a transaction only read.
- Reclaiming space. Old versions are never deleted, and rejected commits leave their
  blocks behind.
- A `PendingCommit` that survives the process. If the process dies while a commit is in
  doubt, only reading the data tells whether it was added.

## 9. Rules to keep

1. Use `transact` unless there is a reason not to.
2. The closure given to `transact` can run several times. It must read everything again
   from the `tx` it is given each time, keep nothing from an earlier run, and do nothing
   outside the transaction that cannot be done twice.
3. Never redo a commit that returned `InDoubt`. Resume it
   ([`transactions.md`](transactions.md), section 8).
4. To add to a record that others add to, use `append` or an `Appender`. A write at the
   end made any other way (`insert` at the length, `Write` on a `RecordMut`) conflicts
   with theirs.
5. After a commit, read from the head it returned (`view_at(head.index)`), not from
   what the transaction held. A merge may have placed appended bytes later than the
   transaction saw them.
6. Keep transactions short. A longer one is more likely to meet a conflict, and one
   whose base has been out of date for an hour is rejected `BaseTooOld`.
7. Never use a system key for data.
