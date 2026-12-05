# Client guide: introduction

This guide is for agents writing application code that uses this database as a client.
An application reaches a partition through a *data model*, here the reference model
`db::model::named`, whose handle gives it transactions and views over the client API in
`db::magoi`. The guide covers what a client needs: the model, the calls, and what each
guarantees. It leaves out the layers below (block services, the B-tree's structure,
replication), which `AGENTS.md` and the plans in `docs/` describe.

| File | What it covers |
| --- | --- |
| `introduction.md` (this file) | The model, why it is shaped this way, the API, choosing partitions |
| [`transactions.md`](transactions.md) | What happens to a transaction from `begin` to the answer, every outcome and what to do about it, and a commit loop |
| [`merge-functions.md`](merge-functions.md) | How commits made at the same time are accepted, merged or rejected: `HeadOnly`, `named`, and writing a data model of your own with `db::model` |
| [`collections.md`](collections.md) | `db::collections`: lists, sets and maps, each stored in one record, built on this API |
| [`tables.md`](tables.md) | `db::model::tables`: the second model, tables of typed rows with indexes and unique keys, merged row by row |
| [`sql.md`](sql.md) | `db::sql`: SQL on a `tables` transaction: the schema statements, queries on one table, a table of the partition or a system table, with typed expressions, functions and `LIKE`, aggregates, `GROUP BY`, `HAVING` and `DISTINCT`, and `INSERT`, `UPDATE` and `DELETE` |

Every snippet in these files was compiled and run on a local system on 20 November
2026 (those of `tables.md` on 21 November 2026, those of `sql.md` on 23 November 2026),
as was every row of the two-client table in `merge-functions.md`. The one
exception is the `InDoubt` example, which was compiled only, as was the `InDoubt` arm
of the commit loop in `transactions.md`. The rustdoc in `src/magoi.rs`, `src/magoi/`,
`src/model.rs` and `src/model/` is the reference for each call.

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
- **A data model** owns a type. It lays out the keys, gives the client its handle (the
  calls of a transaction and a view), and supplies the type's merge function. The
  library has one, `named` (the type `"named"`): records by key, which merge record by
  record, and a catalog of names over them. Applications go through a model's handle,
  never the bare tree transaction under it (section 4).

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
use db::magoi::{LocalConfig, Magoi, RecordKey, TreeCaps};
use db::model::{self, named};

// Starts a whole system in this process, in the directory "data". The registry gives
// the partition servers the merge functions of the library's models.
let config = LocalConfig { registry: model::registry(), ..LocalConfig::default() };
let magoi = Magoi::local("data", config)?;
magoi.create_partition("db1", named::KIND, TreeCaps::DEFAULT)?;
let db1 = magoi.partition("db1")?;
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

A commit can be rejected, when another client committed first and the type cannot put
the two together, and it can end with its outcome unknown. Nothing runs a transaction
again by itself: the caller decides. [`transactions.md`](transactions.md) says what to
do with each answer, gives a loop that runs a transaction again (section 7), and says
how to resume a commit in doubt (section 8).

## 4. The API

The system, partitions, record handles, the traits and the errors are in `db::magoi`.
The reference model's handle is in `db::model::named`. Every call blocks.

### The system: `Magoi`

| Call | What it does |
| --- | --- |
| `Magoi::local(dir, LocalConfig)` | Starts a lookup service, block servers and partition servers (three of each by default) on threads in this process, in subdirectories of `dir`. It is the only public way in. Starting again from the same directory recovers the data. The directory records its shape, and a config of another shape is refused (below). |
| `create_partition(name, kind, caps)` | Creates a partition. `kind` is the type, a string such as `named::KIND`; `caps` is the tree's shape, normally `TreeCaps::DEFAULT`. Creating one that exists with the same type and caps succeeds; with another type or other caps it fails `PartitionError::Exists`. All three are fixed for good. |
| `partition(name)` | Finds a partition. `PartitionError::NotFound` if there is none. |

- `Magoi` is `Clone + Send + Sync`. Clone it freely and use it from any thread.
- Partitions, transactions and views each hold a clone. The system stops when the last
  of them is dropped.
- `dir` is locked while the system runs. A second `Magoi::local` on it fails, in this
  process or another.
- **Shapes.** `LocalConfig::default()` is three block servers and three partition
  servers, with three copies of every block and three members for every partition.
  `LocalConfig::single()` is one of each, with one copy and one member: the same
  system and the same API in a smaller shape, which commits faster (a commit waits
  for no other server) and keeps one copy of everything, so a damaged or lost disk
  loses data. Write `LocalConfig { registry: db::model::registry(),
  ..LocalConfig::single() }`. `LocalConfig::shape()` gives the four numbers as a
  `Shape` (`block_servers`, `partition_servers`, `replication`,
  `partition_replication`), and `LocalConfig::of_shape(shape)` the config of a shape:
  with `shape_of(dir)` it opens a directory in the shape it records.
- **The shape rule.** The first `Magoi::local` in a directory records the config's
  shape in the file `magoi.shape`. Every later start must give the same four
  numbers: another shape, more servers included, fails `Error::Io` with
  `InvalidInput` and starts nothing. A directory that holds a system and no shape
  file, or a damaged one, fails with `InvalidData`. Changing a system's shape is an
  operator's job, with the system stopped (`docs/operations.md`, not part of this
  guide).
- `LocalConfig::registry` holds the merge functions the partition servers know, by
  type. `LocalConfig::default()` has none, so every type would get `HeadOnly`
  ([`merge-functions.md`](merge-functions.md), section 2). Pass
  `db::model::registry()`, which has `named` and `tables`
  ([`tables.md`](tables.md)), as the quick start does.
- `LocalConfig::settings` (`Settings`) holds the clients' settings: `write_buffer`,
  `tree_memory_budget`, `max_idle_sets`, and the two clients' configs with their
  timeouts, `commit_timeout` among them.

### Settings for speed

Keep the defaults. Measured on the block servers alone, with no partitions or trees
above them, on the second machine (an older laptop, every server on one SATA SSD)
with syncing on: four clients wrote 4 KiB pieces while others read 4 KiB pieces at
random from 40 GiB, more than its memory holds. A record read or a commit costs more
than one such read or write; the table shows how the settings compare. Reads and
writes a second:

| Readers | `read_workers` 4, the default | `read_workers` 0 |
| --- | --- | --- |
| 4 | 820 to 960 reads; 345 to 395 writes | 1,110 to 1,200; 355 to 400 |
| 12 | 1,450 to 1,490; 315 to 320 | 4,470 to 4,600; 96 to 103 |
| 32 | 1,560 to 1,700; 300 to 330 | 5,440 to 5,490; 34 to 35 |
| 4, with nothing writing | 7,130 to 7,150 reads | 4,180 to 4,240 |

- `LocalConfig::block_server.read_workers` (`db::block_server::BlockServerConfig`) is
  the most threads each block server reads data on besides its own. At 4, writes hold
  at 300 to 400 a second however many clients read, and reads with nothing writing
  are fastest. At 0 a block server reads on its own thread: a few readers beside
  writers read a little faster, but many readers starve the writes.
- `LocalConfig::sync_thread` (off by default) has every server sync its files on a
  thread of its own, going on with its messages during a sync. Measured the same way,
  it made reads beside writers four to five times as fast (3,700 to 3,800 a second
  with 4 readers, 7,100 to 7,750 with 12 and 32), but cut the writes by a quarter
  with 4 readers and by 30 to 50% with 12 to 32 (267 to 309 a second, then 159 to 212), as
  the extra reads slowed each sync on the shared disk. Commits from four clients to
  four partitions were faster with it (320 to 370 a second against 210 to 285), and
  from sixteen to sixteen 775 to 790 a second against about 560.
  Turn it on where reads beside writes matter more than the write rate.

**In the single shape** (`LocalConfig::single()`) the defaults stay too. Measured the
same way on the same machine, each setting beside a run with the defaults: with
`read_workers` 0, reads with nothing writing fell by half to three quarters (1,730 to
1,770 a second from 40 GiB of 4 KiB pieces, against 7,430), and writes beside four
readers to 14 to 20 a second (against about 440, beside reads of 64 KiB pieces). With
`sync_thread` on, reads beside four writers were three to twenty-seven times as fast
(3,750 to 4,130 a second from the 40 GiB, against 940 to 1,100), and commits faster
(from sixteen clients to sixteen partitions 860 to 1,040 a second against 780 to 800,
from four to four 590 to 600 against 340 to 450), but the writes beside readers of
the 40 GiB were 12 to 27% slower.

### A partition: `Partition`

| Call | What it does |
| --- | --- |
| `head()` | The last committed entry. |
| `resume(pending)` | Finds the true answer of a commit that ended in doubt. |
| `pause_up_to(bound)` | Waits a random time up to `bound`, and returns the wait: the wait between the attempts of a commit loop. |
| `name()`, `kind()`, `caps()` | What the partition was created with. |
| `upload()` | An `Upload`, to store bytes with no transaction open: `append(bytes)` as they come, then `finish()`, which gives an `Uploaded`. A model's transaction makes a record of it with `magoi::Tx::adopt(key, &uploaded)`, which copies no byte, in any number of transactions of the same partition. Dropped, or never adopted, it is seen by no one, and its blocks stay on disk. An application stores one through `tables` ([`tables.md`](tables.md), section 4). |
| `begin()`, `view()`, `view_at(index)` | The bare tree transaction and views of the bare tree, for code that writes a data model. Applications use the model's: `named::begin`, `named::view`, `named::view_at`. |

`Partition` is cheap to clone, and can be sent to another thread.

### A transaction: `named::Tx`

`named::begin(&partition)` begins a transaction on the head of a `named` partition. It
refuses a partition of another type (`named::Error::WrongType`). Reads see the base
version plus this transaction's own edits. They do not see commits others make after
`begin`.

| Call | What it does |
| --- | --- |
| `get(key)`, `len(key)` | The whole record, or its length. A missing record reads as empty, with length 0. |
| `put(key, bytes)`, `remove(key)` | Replaces or removes the whole record. `put` with empty bytes removes it. |
| `insert(key, offset, bytes)`, `delete(key, offset, n)` | Inserts or removes bytes inside the record. Offsets past the end fail. |
| `overwrite(key, offset, bytes)` | Replaces bytes inside the record, which must all be there: unlike a `RecordMut`'s write, it never extends the record. |
| `append(key, bytes)` | Adds bytes at the end as an *explicit append*, which merges with other clients' appends to the record. |
| `appender(key)` | A `Write` handle whose writes are explicit appends, for `io::copy` and `BufWriter`. |
| `compact(key)` | Packs a record that many small appends built up. The bytes stay the same. |
| `record(key)`, `record_mut(key)` | A handle with a position, for reading, or for reading and writing. |
| `keys(range)` | The record keys in a range, in order, without the system keys (section 5). Each item is a `Result`. |
| `create(name)` | Adds a name to the catalog, and returns its record's key. Refused if the name is there, or its key holds a record. |
| `open(name)` | The name's key, and the transaction relies on the name: its commit is rejected if another commit deleted the name first. Refused if the name is not there. |
| `lookup(name)` | The name's key if the name is there, `None` if not. The transaction does not rely on it. |
| `delete_name(name)` | Removes the name and its record. Refused if the name is not there. |
| `names(from)` | The names in byte order, from `from` on. Each item is a `Result`. |
| `base()` | The entry the transaction started from. |
| `commit()` | Asks for the changes to be added as one entry, and returns the new head. |

- Every edit refuses a system key (section 5).
- **A failed edit fails the commit.** An edit that returns an error, through the
  transaction (`put`, `remove`, `insert`, `delete`, `overwrite`, `append`, `compact`)
  or a record handle (a write, an append, gathered bytes applied, an edit by method,
  `finish`, or a handle dropped), makes `commit` send nothing and return an error:
  the first failed edit's, or `Interrupted` if a name call also failed part way
  ([`transactions.md`](transactions.md), section 4, has the order). An edit can fail
  part way and leave some of its changes. That holds for a refusal that changed nothing, such as an offset past the
  end, too. Reads and further edits still run, but the transaction cannot be
  committed: drop it and start again. A read that fails, a seek refused, and a
  refusal of the handle's own (a system key, a name call's `Exists` or `Missing`) do
  not count.
- Dropping a transaction discards it. Nothing is sent.
- `named::Tx` is `Send`. A record handle borrows its transaction, so it stays on one
  thread.
- A transaction holds a set of clients from a pool until it ends. So does a view. Do
  not keep many of them open for no reason.

### Record handles: `Record`, `RecordMut`, `Appender`

They implement the `std::io` traits, so the standard readers and writers work on them.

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

- `Record` (from a transaction or a view): `Read`, `Seek`, `len`, `seek_data`,
  `seek_hole`.
- `RecordMut` (from a transaction): also `Write`, which overwrites and extends at the
  end, and `insert`, `delete`, `insert_zeros`, `truncate`, `append`.
- Call `finish()` when done with a `RecordMut` or an `Appender`: it applies what is
  gathered and reports a failure. A handle that is dropped still applies its gathered
  bytes, and a failure then shows up only at `commit`. Either way the failure fails
  the commit, as any failed edit does, so bytes a `BufWriter` dropped unflushed could
  not write are never lost without notice.
- A seek past the end is allowed. A write there first opens a *hole*, which reads as
  zeros and takes no space.

### Views: `named::View`

`named::view(&partition)` gives a view at the head, and `named::view_at(&partition,
index)` one at an earlier entry (`PartitionError::NotFound` if the log has no such
entry). A view has `get`, `len`, `record`, `keys` (without the system keys), `lookup`,
`names` and `head`, on one committed entry. It can be kept as long as wanted, and reads
the same bytes every time.

### Reading and editing through traits: `Snapshot` and `Edit`

`named::Tx` and `named::View` both implement the trait `Snapshot`: `record(key)`, a
read-only handle as above, `len(key)` and `keys(range)`. Code that only reads takes
`&impl Snapshot`, and works on a view and on a transaction alike; from a transaction,
it sees that transaction's own edits so far.

```rust
use std::io::Read;
use db::magoi::{Error, Snapshot};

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

`named::Tx` also implements the trait `Edit`, of its six edits by key: `put`, `insert`,
`delete`, `overwrite`, `append` and `compact`, each with the handle's own rules. Code
that edits takes `&mut impl Edit`. The collections library (`db::collections`) takes
every read and edit this way, and a data model's merge function makes the same calls
on the tree it merges ([`merge-functions.md`](merge-functions.md), section 4).

### The tree transaction: `magoi::Tx`

`Partition::begin` gives the transaction that `named::Tx` wraps. It has the record
calls of the table above, but not the names, takes any key, and has three more for a
model's commit: `edits()` (each key edited, with its kind), `has_pending()` and
`base_len(key)`. It writes no model's metadata. It is for code that writes a data
model.

Another thread can stop it, for a model whose calls run long: `set_stop(Some(flag))` gives it
a `StopFlag`, and once any thread calls `flag.stop(reason)`, every read and edit fails with
`Error::Tree(BTreeError::Stopped)`, until `set_stop(None)`. `stop_flag()` gives the flag it
has, and `check_stop()` fails if it is set. A `magoi::View` has `set_stop` and `check_stop`
too. `flag.reason()` is the first `StopReason` given. What a model does with it is in
[`merge-functions.md`](merge-functions.md), section 4; `tables` and `db::sql` have it built
in, and `named`, whose calls are short, does not.

**Do not use it on a `named` partition.** It writes no metadata of its own, and its tree
still holds the base entry's write set and log, which the merge would take as this
commit's. So `named` refuses its commit, on the head and off it, as a `Conflict` with no
detail: the handle stamps each commit with the index of the entry it was built on
(`named::STAMP`), and the merge refuses a proposal whose stamp is not its base's.

### Errors: `Error`

| Variant | Meaning |
| --- | --- |
| `Rejected { reason, head }` | The commit was not added. The changes are lost. |
| `InDoubt(pending)` | No answer in time. The commit may or may not have been added. |
| `Tree(_)` | A block could not be read or written, an edit was out of bounds, or the transaction was stopped (`BTreeError::Stopped`). From `commit`, the error of the transaction's first failed edit, or of its flush. |
| `Partition(_)` | The partition service could not be reached, or refused: `NotFound`, `Exists`, `NoServers`, `InvalidName`, `InvalidCaps`, `Unavailable`. |
| `Model(_)` | A data model's own refusal. For `named`, a `named::Error`, below. |
| `Io(_)` | Starting the system failed, or a foreign `io::Error` came through a handle. |

`named`'s refusals are a `named::Error` inside `Error::Model`, which
`named::Error::of(&err)` finds:

| `named::Error` | Meaning |
| --- | --- |
| `SystemKey(key)` | An edit named a system key. |
| `WrongType(kind)` | `begin`, `view` or `view_at` was given a partition of another type. |
| `Exists(name)` | `create`: the name is there, or its key holds a record. |
| `Missing(name)` | `open` or `delete_name`: the name is not there. |
| `NameTooLong { len, limit }` | A name over 1,023 bytes, given to `create`, `open`, `lookup` or `delete_name`. (`names(from)` takes a starting point, which may be any string.) |
| `Catalog(_)` | The catalog does not read as a set of names. |
| `Interrupted` | `commit`: a name call of the transaction failed part way (a block could not be read or written while it edited the catalog), so the transaction may hold half of it, and is not committed. Drop it and start again. |

```rust
let mut tx = named::begin(&db1)?;
let err = tx.create("/user/bob/hello.txt").unwrap_err();   // made in the quick start
assert!(matches!(named::Error::of(&err), Some(named::Error::Exists(_))));
```

`Error` converts to and from `io::Error` without losing the error inside, so `?` works
on handle calls in a function that returns `Error`.

### SQL: `db::sql`

A `tables` partition takes SQL too, on a `tables::Tx` the caller begins and commits
([`sql.md`](sql.md)): `CREATE TABLE`, `DROP TABLE`, `ALTER TABLE ... ADD` and `DROP` of a
column (a `DEFAULT` there the fill of the rows before the column, not a default),
`CREATE INDEX`, `DROP INDEX`;
`SELECT [DISTINCT] <items> FROM <sources> [WHERE <expression>] [GROUP BY <keys>]
[HAVING <expression>] [ORDER BY <keys>] [LIMIT <count> [OFFSET <offset>]]` on tables of
the partition and system tables, which read the schema as rows, joined by a comma,
`CROSS JOIN`, `JOIN`, `LEFT JOIN` and `RIGHT JOIN`, the order of the tables the
planner's, by an estimate from their lengths; and `INSERT`, `UPDATE` and `DELETE` on one table of the partition, an
`UPDATE` and a `DELETE` with the same `ORDER BY` and `LIMIT`, each gathering what it
writes and then writing it with one batch call on `tables`, checked whole before its
first edit. A query, an `UPDATE` or a `DELETE` whose `WHERE` compares an indexed column,
or a row of an index's columns (`(a, b) > (?, ?)`), with a constant, or matches it with a `LIKE` pattern that starts with literal text,
reads through one index, picked by a rule from the schema after its conditions are
rewritten (an `OR` of points of one column read as an `IN`, a condition inferred through
an equality of two columns, a `HAVING` on a key moved to the `WHERE`), or by cost on the
numbers the planner has, or through several indexes for an `OR` or an `AND`, or past an
index's first column, and one with a `LIMIT` whose
`ORDER BY` an index holds can read in its order and stop; any other reads its whole
table. Each read takes only the columns the statement names, and an index alone where its
entries give them; `count`, `min` and `max` can come from an index, and a `GROUP BY` from
hops along one. A join's later table is looked up through an index on the joined column for each
row before it, or held in memory and searched by a key of the columns an equality joins it
on (else tried row by row). Expressions are typed strictly when the plan is made, NULL is three-valued, a
comparison is the order an index of `tables` keeps, and seventeen scalar functions,
`LIKE`, five aggregates and row values run. `EXPLAIN` before a statement gives its
plan as text, a row a line, and runs nothing; `EXPLAIN ESTIMATE` gives it with the
planner's estimate of each read's rows and cost. `ANALYZE [table]` keeps a table's
statistics, which the planner reads in place of its guesses and which age until the
next `ANALYZE`. Every other statement is refused.

| Call | What it does |
| --- | --- |
| `sql::prepare(text)` | Parses one statement into a `Prepared`, which runs in any transaction any number of times. |
| `Params::new()`, `Params::positional(values)`, `.named(name, value)` | The values of the parameters, `?`, `?N` and `:name`; each parameter takes its value's type. |
| `sql::execute(&mut tx, &prepared, &params)` | Plans the statement against `tx` and runs it there; a `ResultSet` (`columns`, `types`, `rows`, and `rows_changed` for a write). A refused statement changes nothing, however many rows it writes. |
| `sql::execute_with(&mut tx, &prepared, &params, &limits)` | `execute`, which another thread can stop, and which stops itself past a limit on the memory its rows take or on its result: `sql::Error::Stopped`. It changed nothing, or `tx.is_ended()`. |
| `sql::create_plan(&tx, &prepared, &params)` | The plan `execute` would run, made and not run; `plan.to_string()` is its text, the lines `EXPLAIN` gives. |

Its errors are a `sql::Error`: among them `Type`, an expression of the wrong type,
`Evaluation`, a value that cannot be computed for a row, and `Parameter`, a parameter
with no value or a value with no parameter. What `tables` and the layers below refuse
is inside `sql::Error::Db`.

## 5. Records and keys

- A key is any `u128`: `RecordKey::from_u128(n)`, and `as_u128()` back. Keys are ordered
  as numbers, and `keys(range)` walks them in that order. How an application maps its
  own names (tables, rows, paths) onto keys is its own choice.
- **The top 65,536 keys are system keys** (`db::model::SYSTEM_KEYS`, from
  `u128::MAX - 0xFFFF`), where a data model keeps its metadata. Never use them for
  data. The `named` handle refuses an edit of one with `named::Error::SystemKey`, and
  its `keys` leaves them out; they can be read. `named` uses three: its write set at
  `u128::MAX` (`named::WRITE_SET`), its log at `u128::MAX - 1` (`named::LOG`), its
  catalog of names at `u128::MAX - 2` (`named::CATALOG`) and each commit's stamp at
  `u128::MAX - 3` (`named::STAMP`).
- **A name's key is a hash of the name**, `named::key_of(name)` (FNV-1a at 128 bits,
  moved off the system keys), so every client finds the same key for a name with no
  coordination. A name is a `&str` of at most 1,023 bytes (`named::MAX_NAME`). A record
  needs no name: any key outside the system keys can be edited without one, and the
  catalog says only which names exist. `create` refuses a name whose key already holds
  a record.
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
    magoi.create_partition(&format!("users-{shard}"), named::KIND, TreeCaps::DEFAULT)?;
}

// Writers on any threads, each committing to its key's shard.
let key = RecordKey::from_u128(1005);
let shard = magoi.partition(&shard_name(key))?;
let mut tx = named::begin(&shard)?;
tx.put(key, b"user 1005")?;
tx.commit()?;
```

What sharding gives up, exactly:

- **No transaction spans partitions.** A transaction belongs to one partition. A change
  to two shards is two commits. Either can be rejected, or end in doubt, while the other
  is added, and a crash between them leaves one done.
- **No rule spans partitions.** A merge function sees one partition only. Uniqueness,
  references and totals hold within a shard and not across shards; so do names.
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
strict, while one of logs that many clients append to uses `named`.

## 7. What each type guarantees

| Type | A commit is added when | Use it for |
| --- | --- | --- |
| Any type with no function registered (`HeadOnly`) | It was built on the head: nobody else committed since its `begin`. Otherwise `Stale`. | Data where every transaction must see everything before it. Commits are fully serial. Writers at the same time each lose some rounds and run again. |
| `"named"` (`named::KIND`) | No record it changed was changed by another commit since its `begin`; appends to the same record are the exception, and merge, landing in commit order. Every name it created is still free on the head, and every name it deleted or opened is still there. Otherwise `Conflict`. | Data where records are independent of each other, append-only records that many clients add to, and names that are created once and deleted once. |
| `"tables"` (`tables::KIND`) | No row it wrote was written by another commit since its `begin`, every unique key it wrote is free on the head, no table it wrote was dropped or had its schema changed (or, for a table it drops, was written) meanwhile, and, if it changed a schema (a create, a drop, a column or an index added or dropped), nobody else changed any schema meanwhile; an index it built is brought in line with rows written meanwhile, up to a limit. Otherwise `Conflict`, which `tables::Rejection::of` reads as a serialization failure or a constraint violation. | Rows of typed columns, found by id or through indexes, that many clients write at once ([`tables.md`](tables.md)). |
| A type of your own | Whatever its function decides. | Rules the two above cannot express. |

`named` checks writes, and the names a transaction opened. It does not know what else a
transaction read. Two transactions can each read a record the other changes, each write
a different record, and both be added (write skew). If a decision depends on a record,
either change that record in the same transaction, or use a stricter type. If it
depends on a name being there, `open` the name.

**A type string with no function registered gets `HeadOnly`, with no error.** A typing
mistake in the type (`"name"` for `"named"`), or a `LocalConfig` without
`model::registry()`, makes a stricter partition, not a failure: every commit built off
the head is `Stale`. Use the constant `named::KIND`, and pass the registry.

[`merge-functions.md`](merge-functions.md) gives the rules in full, and says how to
write a type of your own.

## 8. What is not there

Do not look for these, and do not write code that assumes them:

- A transaction, a rule or a view across partitions.
- A shard router, or any mapping from keys to partitions. The application does it.
- Listing, deleting, renaming or copying partitions, or changing a partition's type or
  caps. A partition cannot be started from another's snapshot.
- Joining a system in another process or on another machine. `Magoi::local` runs
  everything in this process.
- Async calls. Every call blocks; use threads.
- A commit run again for you. No layer runs a transaction again: a rejected commit
  comes back to the caller, who writes a loop if it wants one
  ([`transactions.md`](transactions.md), section 7).
- Conflicts on records a transaction only read. A name relied on with `open` is the one
  read that is checked. In a `tables` partition no read is checked.
- A query language beyond what `db::sql` runs. `tables` gives tables, rows and
  indexes, and calls on them, and `db::sql` runs its schema statements, writes on one
  table, and queries with a `WHERE`, joins (no `FULL JOIN`), subqueries, row values, aggregates,
  `GROUP BY`, `HAVING`, `DISTINCT`, an `ORDER BY`, a `LIMIT`, and `UNION` and `UNION ALL`
  ([`sql.md`](sql.md)); there are no views, and the statistics its planner reads are kept
  by `ANALYZE` alone ([`tables.md`](tables.md), section 5).
- Renaming a name. A name's key is its hash, so another name is another record.
- Reclaiming space. Old versions are never deleted, and rejected commits leave their
  blocks behind.
- A `PendingCommit` that survives the process. If the process dies while a commit is in
  doubt, only reading the data tells whether it was added.

## 9. Rules to keep

1. Pass `db::model::registry()` in `LocalConfig`, and create partitions with a model's
   type constant (`named::KIND`).
2. Go through the model's handle: `named::begin`, `named::view`, `named::view_at`. Never
   use `Partition::begin` on a `named` partition (section 4).
3. A rejected commit has lost its changes. To try again, begin a new transaction on the
   new head and read everything again from it. Keep nothing from the attempt before,
   and do nothing outside the transaction that cannot be done twice
   ([`transactions.md`](transactions.md), section 7).
4. Never redo a commit that returned `InDoubt`. Resume it
   ([`transactions.md`](transactions.md), section 8).
5. To add to a record that others add to, use `append` or an `Appender`. A write at the
   end made any other way (`insert` at the length, `Write` on a `RecordMut`) conflicts
   with theirs.
6. After a commit, read from the head it returned (`named::view_at(&partition,
   head.index)`), not from what the transaction held. A merge may have placed appended
   bytes later than the transaction saw them.
7. Keep transactions short. A longer one is more likely to meet a conflict, and one
   whose base has been out of date for an hour is rejected `BaseTooOld`.
8. Never use a system key for data.
9. To rely on a name that another client may delete, `open` it. `lookup` relies on
   nothing: an append made through it, to the record of a name that another client
   deleted while the record was empty, is merged, and leaves a record with no name,
   whose name `create` refuses until the record is removed by key: `remove(key_of(name))`
   and then `create(name)`, in one transaction.
