# Client API: implementation plan

This is a plan for a friendlier way for applications to use a database. Today a client
wires up a `PartitionClient`, a `ClusterBlockStore` and a `BTree` by hand, writes the
write set itself, and loops on rejected commits (the `on_local_threads` test shows how).
This plan puts those behind a small API: a system handle, partitions, transactions and
record handles that read, write and seek.

Decisions that came from you are marked **(decided)**. Points you accepted when I
proposed them are marked **(agreed)**. Everything else is my choice, and the ones worth
your attention are listed in [Assumptions to confirm](#assumptions-to-confirm).

**Status:** built. Agreed on 18 November 2026, every assumption answered; every build
step exists, the tidy-up (step 6) included, as of 19 November 2026. The
[Implementation notes](#implementation-notes) say where the code departs from the plan.

Four things are easy to miss:

- **A commit can fail in three different ways, and each needs different handling.** A
  rejection loses the changes. An in-doubt commit may or may not have been added, and
  must be resumed, never redone. A failed flush never reached the partition service.
- **The committed root can differ from the one sent**, when the merge function merged.
  A transaction never continues after its commit, so callers don't see this, but a
  record's bytes may have moved.
- **The transaction writes the write set.** For a `records` partition it notes every
  record key that is edited, writes `WRITE_SET` before the flush, and refuses system
  keys. Applications never touch either. A type of the application's own writes its
  write set itself, with `put_system`.
- **A shared lock must never be held across a blocking call.** A commit can wait up to
  `commit_timeout` (60 s by default). So each transaction takes a whole set of clients
  from a pool, instead of sharing one client behind a lock.

## 1. Terms

| Term | Meaning |
| --- | --- |
| **Magoi** | The system as a whole, and the handle an application opens to it. **(decided)** |
| **Partition handle** | `Partition`: one named database, found through the lookup service. |
| **Transaction** | `Tx`: a working tree opened at the partition's head, committed as one entry or dropped. |
| **View** | A read-only tree at one committed entry. It never changes. |
| **Record handle** | `Record` (read) or `RecordMut` (read and write): one record of a transaction or view, with a position. |
| **Client set** | One endpoint pair with its `PartitionClient` and `ClusterBlockStore`. The pool hands them out. |

## 2. What it looks like

```rust
let magoi = Magoi::local("data", LocalConfig::default())?;
magoi.create_partition("db1", RECORDS, TreeCaps::DEFAULT)?;
let db1 = magoi.partition("db1")?;

// One transaction, retried from the new head if it is rejected.
let ((), head) = db1.transact(|tx| {
    let mut rec = tx.record_mut(key)?;
    rec.seek(SeekFrom::End(0))?;          // io::Error converts into Error
    rec.write_all(b"hello")?;
    rec.finish()?;
    Ok::<_, Error>(())
})?;

// The same by hand.
let mut tx = db1.begin()?;
tx.put(other_key, b"whole record")?;
let head = tx.commit()?;

// Reading a version that never changes.
let view = db1.view()?;
let mut line = String::new();
BufReader::new(view.record(key)?).read_line(&mut line)?;
```

The shape follows your sketch: a system, then a partition, then a transaction, then a
record, then commit. **(decided)** The record has cursor and seek controls for reading
and writing, which make good use of the tree's walks. **(decided)**

## 3. Blocking, and what that asks of the design

The API is blocking for now. **(agreed)** Every layer under it blocks:
`BTree`, `ClusterBlockStore` and `PartitionClient` all wait on their endpoints. The
speed comes from sending fewer round trips (`write_many` in the service throughput
plan, and the read work in section 9), not from async. An async wrapper can be added
later at the edge, without changing this API, as long as:

1. **No lock is held during a blocking call.** The pool's lock is held only to take or
   return a client set.
2. **`Tx` is `Send`.** It owns its tree and its client set, so it can move to another
   thread. Record handles borrow the transaction, so they are not `Send`.
3. **Results are plain data.** `Head`, `PendingCommit` and the errors can cross
   threads. Nothing uses thread-local state.
4. **Every wait is bounded.** The clients' `request_timeout` and `commit_timeout`
   already bound every call this plan makes. One commit that ends in doubt and is
   resumed takes up to two `commit_timeout`s. Section 6 gives the bound for a whole
   `transact`.

## 4. The system handle

```rust
pub struct Magoi<C: Connector = LocalConnector> { /* Arc inside */ }

pub trait Connector: Send + Sync + 'static {
    type Endpoint: Endpoint + Send + 'static;
    /// A new endpoint at an address no one else uses.
    fn endpoint(&self) -> Self::Endpoint;
    /// Where the lookup service is.
    fn lookup(&self) -> NodeId;
    /// Closes an address that `endpoint` gave out, once its endpoint is dropped.
    fn release(&self, id: NodeId);
}
```

- **`Magoi::local(dir, LocalConfig)`** starts a whole system in this process, on a
  `LocalNetwork`, wired the way `on_local_threads` wires it today. It is the only
  public way in for now, in a module named `magoi`. **(agreed)**
  - a lookup service, `block_servers` block servers and `partition_servers` partition
    servers, each in its own subdirectory of `dir`, with workers through `LocalHost`;
  - the sync settings on (they can be turned off for tests);
  - the merge functions the partition servers know, as a `Registry` in `LocalConfig`
    (by default `Registry::new()`), so applications can add their own types;
  - a `LocalConnector` that gives out endpoint addresses from a counter above the
    servers' addresses and below `1 << 32`, where `LocalHost`'s worker addresses
    start.

  **It waits for the servers.** **(agreed)** They register with the lookup service in
  their first heartbeats. `Magoi::local` returns once every server it started has
  registered, or fails after `start_timeout` (default 20 s).

  - It asks the lookup service with a new message, `CountServers`, answered by
    `ServerCount` with the numbers of live block servers and partition servers.
  - Without the wait, `create_partition` would get `NoServers`, and a transaction's
    first flush would fail at once with `Unavailable`. The block client does not wait
    when the lookup service has no servers to give it. (Since then it does, within
    its budget of `max_attempts` request timeouts, 15 s by default:
    `docs/load-findings-plan.md`, section 5. `create_partition` still does not wait,
    and servers can take longer than that to register.)

  **It checks the config.** `LocalConfig` also holds the two replication counts
  (default 3 each). A config with fewer block servers than `replication`, or fewer
  partition servers than `partition_replication`, is refused.

  **It locks the directory.** **(agreed)** `Magoi::local` holds a lock file in `dir`
  while the system runs, and fails if another system holds it, in this process or
  another.

  Each of these failures is an `Error::Io`, as the services' own `open` calls return
  `io::Error`.

  **Stopping and starting again.** Partitions, transactions and views each hold a
  clone of the `Magoi`. Dropping the last of all of them closes every service and
  waits for its thread. Starting again from the same `dir` recovers from the files.
  Servers keep their addresses and subdirectories by number, so a restart needs at
  least as many servers of each kind as before. **(agreed)** One left out is a server
  that is down.
- **A `Magoi` over a `SimNetwork`** uses a test-only connector, so the tests can run
  the API under faults.
- **Joining a system elsewhere** waits for real sockets, which the block-services plan
  defers.

`Magoi` is `Clone`, `Send` and `Sync`. Every clone shares the pool.

**Partitions.**

- `create_partition(name, kind, caps)` and `partition(name) -> Partition` call
  `PartitionClient::create` and `open`.
- `TreeCaps::DEFAULT` is new. It is the shape of `BTreeConfig::default()`: 4,096-byte
  leaves, 102 entries per branch, and a root of `2 * MIN`.
- A `Partition` holds a clone of the `Magoi`, the name, the type and the caps, and is
  cheap to clone.

## 5. The pool of client sets

A client set is a `PartitionClient` and a `ClusterBlockStore`, each on its own
endpoint. Each transaction or view takes a set of its own, rather than sharing one
client behind a lock. **(agreed)**

- `begin` takes a set from the pool, or makes one if the pool is empty. The set returns
  to the pool when the transaction or view ends.
- **Their caches stay warm** across transactions, and a new transaction doesn't
  register a new client id.
- The store goes into the transaction's `BTree`, and comes back out with a public
  `BTree::into_store`. Before step 1 that function was test-only.
- The pool keeps at most `max_idle_sets` idle sets (default 8), and drops the rest.
- **A dropped set releases its two addresses** with `Connector::release`.
  `LocalNetwork` keeps an address's inbox until the address is closed, so a set
  dropped without this would leave two entries behind.
- **Each set costs memory.** Its block client has a cache of `cache_budget` bytes
  (default 16 MiB). A transaction's tree has a budget of `tree_memory_budget`
  (default 64 MiB), set on the config that `tree_config` returns, as the partition
  server does for its worker. Both are settings. With the defaults the idle pool can
  hold 128 MiB of cache, and each open transaction up to 80 MiB.

**After a commit that ended in doubt, the set's partition client is dropped**, and
the set gets a new one on a fresh endpoint. **(agreed)**

- A later commit from the same client would make the in-doubt one `Superseded`. The
  partition plan's implementation note 26 leaves open one case where a superseded
  commit can still be added after a change of primary. Dropping the client means that
  client id sends nothing more.
- The endpoint must be new too. A partition client numbers its requests from 1, so on
  the old endpoint a late reply to the in-doubt commit could be taken for the reply
  to a new request. The old address is released.
- The block client stays, with its cache. It has a client id of its own, which
  commits don't use.
- `resume` takes any set from the pool: the commit id inside the `PendingCommit`
  names the client that sent it, and the primary checks it by that id.

## 6. Transactions

```rust
impl<C: Connector> Partition<C> {
    pub fn begin(&self) -> Result<Tx<C>, Error>;
    pub fn view(&self) -> Result<View<C>, Error>;            // at the head
    pub fn view_at(&self, index: u64) -> Result<View<C>, Error>;
    pub fn transact<T, E: From<Error>>(
        &self,
        f: impl FnMut(&mut Tx<C>) -> Result<T, E>,
    ) -> Result<(T, Head), E>;
    pub fn resume(&self, pending: PendingCommit) -> Result<Head, Error>;
}

impl<C: Connector> Tx<C> {
    pub fn base(&self) -> Head;
    pub fn len(&self, key: RecordKey) -> Result<u64, Error>;
    pub fn get(&self, key: RecordKey) -> Result<Vec<u8>, Error>;   // the whole record
    pub fn put(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), Error>;
    pub fn remove(&mut self, key: RecordKey) -> Result<(), Error>;
    pub fn insert(&mut self, key: RecordKey, offset: u64, bytes: &[u8]) -> Result<(), Error>;
    pub fn delete(&mut self, key: RecordKey, offset: u64, n: u64) -> Result<(), Error>;
    pub fn put_system(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), Error>;
    pub fn record(&self, key: RecordKey) -> Result<Record<'_, C>, Error>;
    pub fn record_mut(&mut self, key: RecordKey) -> Result<RecordMut<'_, C>, Error>;
    pub fn keys(&self, range: impl RangeBounds<RecordKey>) -> Keys<'_, C>;
    pub fn commit(self) -> Result<Head, Error>;
}
```

- **`begin`** reads the head and opens a `BTree` at its root with
  `tree_config(caps)`.
- **Dropping a transaction** discards it. Nothing was sent.
- **Edits by offset** (`insert`, `delete`, `put`, `remove`) map onto the tree's
  `write`, `replace` and `shift`, for callers who don't want a handle.
- **System keys** are refused with `Error::SystemKey` by every edit, in partitions of
  every type. The one way to write one is `put_system`.
- **The write set.** In a `records` partition the transaction notes each key it
  edits, and at commit it writes them with `write_write_set`. The transaction writes
  no write set for other types. The append plan, built since, gives each entry a
  kind: replaced, appended or compacted (its section 6), decided as each key is
  noted; an edit of no bytes notes nothing.
  - A key is noted before its edit is applied. A large write is applied in pieces,
    and one that fails partway leaves the earlier pieces in the tree.
- **`put_system(key, bytes)`** replaces a whole system record. **(agreed)** It is for
  a type of the application's own, whose merge function reads a write set from system
  keys: the application writes it before `commit`.
  - It refuses a key that is not a system key.
  - In a `records` partition it refuses every key. The transaction writes `WRITE_SET`
    there. `Records` rejects a write set that names any other system key, and a
    system record the write set doesn't name would be kept by an accepted commit and
    dropped by a merged one.
  - Both refusals are `Error::SystemKey`.
- **`keys`** yields `Result<RecordKey, Error>`, because each step reads the tree.

### Committing

`commit` does these in order:

1. It returns any error a dropped handle left (section 7).
2. If the tree has no pending change (`has_pending`), it returns its base and sends
   nothing. This comes before the write set is written. Writing it changes the root,
   so the partition client's own check for an unchanged root would never fire.
3. It writes the write set, flushes the tree, and calls `PartitionClient::commit` with
   the base and the new root.

| Outcome | Meaning | What the caller does |
| --- | --- | --- |
| `Ok(head)` | Added, perhaps merged. | Carry on from `head`. |
| `Err(Error::Rejected { reason, head })` | Not added. The changes are lost. | Start again from `head`. `transact` does this. |
| `Err(Error::InDoubt(pending))` | No answer in time. It may have been added. | `Partition::resume(pending)`. Never redo the changes, or they may be applied twice. |
| `Err(Error::Tree(_))` from the flush | Never sent. | Start again. The changes are lost. |
| `Err(Error::Partition(_))` | The partition service could not be reached or refused the request. Not added. | Start again later. The changes are lost. |

- A failed flush loses the changes, as a rejection does: `commit` takes the
  transaction by value and does not give it back. **(agreed)**
- `BaseTooOld` and `Conflict` arrive as `Rejected`. So does `UnknownBase`, which a
  base read from the head should never get.
- `Superseded` can't arise, because a client whose commit ended in doubt sends
  nothing more (section 5).
- `Busy` and `Unavailable` are already sent again by `PartitionClient`.

**`Partition::resume(pending)`** sends the commit again and returns its true answer.
It refuses a pending commit of another partition with `PartitionError::NotFound`,
which needs a `PendingCommit::partition()` accessor.

Once `resume` has answered `Rejected`, the commit must not be resumed again. A
rejection is not in the log, so after a change of primary another `resume` could
still add it (notes 26 and 27 of the partition plan). `PendingCommit` is `Clone`, so
a caller who kept a copy must throw it away before redoing the changes.

### `transact`

It runs the closure on a new transaction and commits it.

- **On `Rejected`** with `Stale`, `Conflict` or `BaseTooOld`, it runs the closure again
  from the new head, up to `max_attempts` (default 10) times in all. Any other
  rejection is returned. **(agreed)**
- **Between attempts it waits** a random time, up to a bound that starts at
  `retry_backoff` (default 2 ms) and doubles with each attempt, up to `max_backoff`
  (default 250 ms). **(agreed)**
  - Without the wait, writers that keep hitting the same data each win only some of
    the rounds, and one of them can lose ten in a row. On a `HeadOnly` partition that
    is true of any writers at all.
  - The wait is made on the set's endpoint, through a public
    `PartitionClient::pause`, so that the simulator's clock moves.
  - The random numbers come from a small generator seeded with the endpoint's
    address, so a simulated run is still decided by its seed.
- **On `InDoubt`**, it calls `resume` once. `commit` has already waited
  `commit_timeout` and `resume` waits as long again, so this can take two
  `commit_timeout`s (120 s by default).
  - If `resume` answers `Ok`, that is the result.
  - If it answers `Rejected`, the commit was not added, and never will be unless
    something resumes it again. `transact` keeps the `PendingCommit` to itself, so it
    handles this as any other rejection, and may run the closure again. **(agreed)**
  - If the commit is still in doubt, `transact` returns `InDoubt`.
  - It never runs the closure again while a commit's outcome is unknown.
- **The whole call is bounded.** Every attempt can end in doubt and then be rejected,
  so the worst case is `max_attempts` times a read of the head, the closure and two
  `commit_timeout`s, plus the waits between.
- **An error from the closure** is returned as it is, and the transaction is discarded.
- It returns the closure's value and the new head.

## 7. Record handles

```rust
pub struct Record<'a, C> { /* the tree, key, position, length */ }
pub struct RecordMut<'a, C> { /* the transaction, key, position, length, write buffer */ }

impl Read for Record<'_, C> {}  impl Seek for Record<'_, C> {}
impl Read for RecordMut<'_, C> {}  impl Write for RecordMut<'_, C> {}  impl Seek for RecordMut<'_, C> {}

impl<C: Connector> RecordMut<'_, C> {
    pub fn insert(&mut self, bytes: &[u8]) -> Result<(), Error>;     // at the position
    pub fn delete(&mut self, n: u64) -> Result<(), Error>;           // from the position
    pub fn insert_zeros(&mut self, n: u64) -> Result<(), Error>;     // a hole
    pub fn truncate(&mut self, len: u64) -> Result<(), Error>;
    pub fn finish(self) -> Result<(), Error>;                        // flushes the buffer
}
```

`Read`, `Write` and `Seek` are the `std::io` traits, so a handle works with
`read_exact`, `read_to_end`, `io::copy`, `BufReader`, `BufWriter` and anything that
takes `impl Read` or `impl Write`. Errors from the trait methods are an `io::Error`
wrapping this module's `Error` (`io::Error::other`). The inherent methods return
`Error` directly.

**Semantics:**

- **`Write` overwrites, and extends at the end**, as a file does. The tree's own
  `write` inserts. Inserting, deleting and holes are inherent methods instead.
  **(agreed)**
- **Seeking past the end** is allowed, as for a file. A read there returns `Ok(0)`, which
  means the end. A write there first opens a hole with `shift`, so the gap reads as
  zeros and costs no space.
- **A record that shrinks to nothing is gone**, as the tree already does.
- `record_mut` on a missing record is fine. The record exists once something is
  written.
- **`Write::flush` applies the write buffer** to the tree. It does not flush the tree
  to the store, which only `commit` does.

**Borrowing.** `Record` borrows the transaction or view shared, and `RecordMut`
borrows the transaction exclusively.

- Only one `RecordMut` can be open at a time, and none alongside a `Record`.
  **(agreed)**
- The compiler enforces this, and it enforces that every handle is gone before
  `commit`, which takes the transaction by value.
- This is also what makes it safe for a handle to remember things about its record.
  A record's start is an absolute position in the whole tree, so an edit to any record
  with a lower key moves it. While a handle is open, nothing but the handle itself can
  edit the tree.

**Write buffer.** `RecordMut` gathers neighbouring writes, up to `write_buffer` bytes
(default 64 KiB), and applies each run as one `replace`. Every splice walks the tree
and checks memory pressure, so byte-at-a-time writing would be slow without it.

- The buffer is applied when a write doesn't start where the run ends, when it is
  full, and before a read, an inherent edit, `Write::flush` or `finish`.
- **A seek only moves the position.** `stream_position` is
  `seek(SeekFrom::Current(0))`, so a seek that applied the buffer would cut a write
  run short each time a caller asked where it was.
- The handle's length and position count the buffered bytes.
- `Drop` can't return an error. So a handle dropped with bytes still buffered applies
  them, and if that fails, it stores the error in the transaction. `commit` then
  returns that error before it flushes.
- `finish` reports the error directly, and is what code should normally call.

**Length and position.** A handle learns the record's length when it opens, and keeps
it up to date through its own edits, which nothing else can change while it is open.
`SeekFrom::End` and `stream_position` therefore cost no walk. Reading the length is a
walk that can fail, which is why `record` and `record_mut` both return a `Result`.
**(agreed)**

**Writes at the end are ordinary writes.** A write run that starts at the record's
length is applied with the tree's `write`, which joins the record's last leaf (reading
it once in a commit if it is stored and not full), so ordinary records do not gain a
leaf with every commit. It is an ordinary change in the write set, and conflicts with
another client's change to the record. This first said such a run would be applied
with `BTree::append`; the append plan's review chose instead that only declared
appends take that path **(agreed there)**, since `BTree::append` adds a leaf per commit
that a record which never merges gains nothing from. The explicit appends,
`Tx::append`, `RecordMut::append` and `Tx::appender`, use `BTree::append`, read no leaf,
and merge with other clients' appends (the append plan's section 6).

## 8. Views

A `View` is a tree opened at one committed root, which is never edited. It takes a
client set from the pool like a transaction does.

- Its `Record` handles are the same type as a transaction's.
- A view never goes stale, because blocks never change and the tree never frees
  them, so it can be kept as long as wanted.
- `view_at(index)` opens an older version through `PartitionClient::entry`.

## 9. Faster reads and walks in the tree

The first version calls the tree's public methods, and `next_key_after` (item 4),
which `keys` needs from the start. The rest come in build step 5, in `src/btree/`:

1. **Both ends of a record in one walk.** `record_bounds` today walks from the root
   twice. The walks to the start and to the end follow the same path until they
   part, so one walk can go down both and only split below that point. A record under
   one bottom-level branch then costs a single walk. Read-only calls keep nothing
   they read, so this removes one of the three walks of every `read` and one of the
   two of every `record_len`.
2. **A read cursor.** `btree/cursor.rs` would hold the path from the root to the
   current bottom-level entry: for each level, the branch, the entry index and the
   absolute start, plus the current leaf's bytes. It works over the working tree
   (borrowing it, through `locate::View`) or over a stored version. Sequential reads
   come from the cached leaf, and at its end the cursor steps to the next entry,
   climbing only as high as it must. So a scan reads each branch and leaf once. A
   short seek also climbs only until an ancestor covers the target. `Record` and
   `RecordMut` read through it.

   A `RecordMut` can't keep a cursor that borrows the tree it edits. Its cursor holds
   owned copies of the branches on its path, and is dropped whenever the handle
   applies an edit, since an edit can change any node on the path. The next read
   finds its place again.
3. **Hole-aware seeking.** `seek_data` and `seek_hole` on the handles, like
   `SEEK_DATA` and `SEEK_HOLE` in Linux `lseek`. Bottom-level entries say whether they
   are holes, so this needs no leaf read.
4. **The next key.** `next_key_after(key)` is one walk: at each level, go into the
   first entry whose key is above `key`. The bottom-level entry it reaches belongs to
   the next record. `Tx::keys` and `View::keys` iterate with it, and skip system keys.

The append plan added a walk to a record's end alone, for appends
(`locate::record_end_keeping`). It should follow whatever step 1 here does to
`record_bounds_keeping`.

All four are built. The cursor departs from item 2: it borrows nothing, and a
`RecordMut` keeps it across its edits (Implementation notes, "Step 5, faster walks").

## 10. Errors

```rust
pub enum Error {
    Tree(BTreeError),
    Partition(PartitionError),
    SystemKey(RecordKey),
    Rejected { reason: CommitRejection, head: Head },
    InDoubt(PendingCommit),
    Io(io::Error),
}
```

It implements `std::error::Error`, `Send` and `Sync`, so `io::Error::other` can wrap
it. `From` conversions come from `BTreeError`, `PartitionError` and the partition
client's `CommitError`. There is also `From<io::Error>`: an `io::Error` that wraps an
`Error` (a handle's trait methods make those) gives back the `Error` inside, and any
other becomes `Error::Io`. So `?` works on a handle's `Read`, `Write` and `Seek` calls
inside a function that returns `Error`.

## 11. Files

| File | Change |
| --- | --- |
| new `src/magoi.rs`, `src/magoi/` | `Magoi`, `Connector`, `LocalConnector`, `LocalConfig`, the pool, `Partition`, `Tx`, `View`, `Record`, `RecordMut`, `Error` |
| `src/lib.rs` | `pub mod magoi` |
| `src/btree.rs` | a public `into_store`; `next_key_after` |
| `src/partition/client.rs` | a public `pause`; `PendingCommit::partition` |
| `src/wire/message.rs`, `src/lookup.rs` | `CountServers` and `ServerCount` |
| `src/btree/locate.rs` | the combined bounds walk, the next-key walk |
| new `src/btree/cursor.rs` | the read cursor |
| `src/wire/partition.rs` | `TreeCaps::DEFAULT` |
| `src/test_support.rs` | a connector over `SimCluster` |

## 12. Tests

- **On a `SimCluster`**, with the client on the test thread:
  - `put`, `get`, `remove`, `insert` and `delete` against a model, as the B-tree's
    model test does;
  - two transactions on one base: one is merged or rejected, as the type says;
  - `transact` retries a conflict, waits between attempts, and gives up after
    `max_attempts`;
  - an in-doubt commit that `transact` resumes: one that was added, one that was
    rejected and is run again, and one still in doubt, which it returns;
  - after a commit in doubt, the set has a new partition client and the same block
    client;
  - `resume` refuses another partition's commit;
  - system keys refused;
  - `put_system` in a partition of a type made for the test, whose merge function
    reads what it wrote, and refused in a `records` partition;
  - the write set holds exactly the keys edited;
  - a transaction that changed nothing sends nothing, in a `records` partition too.
- **Lookup service:** `CountServers` counts live servers of each kind.
- **Handles:**
  - `Read`, `Write` and `Seek` against an in-memory `Vec<u8>` model of the record,
    including seeking past the end and writes there;
  - `BufReader` and `io::copy`;
  - the write buffer applies runs and keeps their order with inherent edits;
  - a seek between two writes that continue each other does not split the run;
  - a dropped handle's failure is returned by `commit`. The B-tree's `TestStore` is
    private to its tests and a transaction's tree sits on a `ClusterBlockStore`, so
    the test makes the store fail itself: the handle opens, then the block servers
    stop. The leaf it writes into must not be in the set's cache. A block client
    caches what it writes and what is stored beside what it reads, so the record is
    written through another client set, and neighbour reads are off.
- **Read cursor:** the model test reads every record through a cursor too. A test
  counts store reads during a scan: one per branch and leaf.
- **On `LocalNetwork`:**
  - `Magoi::local` with several threads each running `transact` on keys of its own in
    a `records` partition, like `on_local_threads`, so that every commit merges and
    no attempt limit can be reached;
  - a restart from the same directory;
  - a second `Magoi::local` on a directory in use is refused, and so is a config with
    too few servers.

## 13. Build order

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings` and
`cargo fmt --check` passing.

1. **Tree additions.** `into_store`, `TreeCaps::DEFAULT`, `next_key_after`.
2. **System and transactions**, in two parts, each ending with the checks above.
   - **The system.** `CountServers`, `Magoi::local` with its wait, config check and
     lock, the connector, the pool, `create_partition` and `partition`.
   - **Transactions.** `Tx` with the by-offset edits, the write set, `put_system`,
     `commit`, `transact` and `resume`.
3. **Record handles.** `Record` with `Read` and `Seek`, then `RecordMut` with `Write`,
   the inherent edits and the write buffer.
4. **Views and keys.**
5. **Faster walks.** The combined bounds walk, then the read cursor, then hole-aware
   seeking.
6. **Tidy-up.** Update the Architecture section of `AGENTS.md`.

All six steps are built (Implementation notes).

The service throughput plan's load tool (its step 1) was built first, on the clients
directly, so it does not use this API.

## 14. Later

- **An async wrapper**, which runs calls on a thread pool and awaits their replies.
- **Joining a remote system**, once there are real sockets.
- **One block cache shared by every client set in a process.** Blocks never change, so
  it can never be stale. The service throughput plan lists it too.
- **Batched reads**: a cursor reading ahead several leaves at once, with a batched read
  on `BlockStore` like `write_many`.
- **Write handles that skip the tree's bound walks** by passing the start they already
  know to the tree. That saves CPU only, because after the first edit those walks read
  nothing from the store.
- **Isolation for reads**, such as conflicts on records a transaction only read. The
  partition plan lists this as a choice for each type.
- **A `PendingCommit` that outlives the process.** Its fields are private and it has
  no encoding, so a crash while a commit is in doubt leaves the outcome unknown. With
  an encoding, and the commit id known before the commit
  (`PartitionClient::next_commit_id`), an application could store it first and resume
  after a restart.

## Assumptions to confirm

1. **`io::Write` overwrites and extends, like a file**, with inserting as an inherent
   method. The other choice is making `Write` insert, as the tree's `write` does.
2. **One writable handle at a time**, enforced by the borrow checker. Several would
   need shared state checked at run time, and every edit would invalidate what the
   other handles remember.
3. **A pool of client sets** (section 5), one taken by each transaction, rather than
   one client shared by all.
4. **A failed flush loses the changes**, and the caller starts again, as after a
   rejection. Giving the transaction back would let it retry the flush, at the cost of
   a more awkward `commit` signature.
5. **`transact` retries `Stale`, `Conflict` and `BaseTooOld`**, up to 10 times, and
   resumes an in-doubt commit once itself before giving up.
6. **System keys are refused for every partition type**, not only for types that
   merge, except through `put_system`, which a `records` partition refuses too. A
   type of the application's own writes its write set with it. The other choice is a
   hook for each type on the client, which notes the edits and writes the write set
   as the transaction does for `records`.
7. **The module is `magoi`**, with `Magoi::local` as the only way in for now.
8. **The defaults:** `write_buffer` 64 KiB, `max_idle_sets` 8, `max_attempts` 10,
   `retry_backoff` 2 ms, `max_backoff` 250 ms, `start_timeout` 20 s,
   `tree_memory_budget` 64 MiB, `cache_budget` 16 MiB, and `LocalConfig` with 3 block
   servers and 3 partition servers, replicated 3 ways.
9. **After a commit that ended in doubt, only the set's partition client is
   replaced** (section 5), and the block client is kept. The other choices are
   dropping the whole set, or reusing the client once the commit is resolved.
10. **`transact` waits between attempts**, a random time that grows from 2 ms to
    250 ms. The other choice is no wait, which is simpler but lets one writer lose
    every attempt under contention.
11. **`transact` runs the closure again when a resumed commit is rejected.** That is
    safe because nothing else holds the `PendingCommit`. The stricter choice is never
    to run the closure again after any in-doubt commit.
12. **`Magoi::local` waits for its servers to register**, with a new `CountServers`
    message to the lookup service. The other choice is no new message, with
    `create_partition` and a transaction's first flush retried until the servers
    are there.
13. **`Magoi::local` locks its directory**, and a restart needs at least as many
    servers of each kind as before.
14. **`record` returns a `Result`**, because the handle reads the record's length
    when it opens. The other choice is reading the length at first use, which keeps
    `record` infallible and moves the error to the first read or seek.

Your answers:

- **6, 9, 10, 11, 12, 13 and 14:** accepted. These seven were my choices in the fixes
  that followed the review of 18 November 2026, and are marked **(agreed)** where the
  plan states them.
- **1 to 5, 7 and 8:** accepted as written, on 18 November 2026, and also marked
  **(agreed)** where the plan states them. The defaults of 8 are agreed as listed.

## Implementation notes

Checked against the code on 18 November 2026, before building, after the service
throughput and load-findings work:

- **`BTree::append` does not exist yet.** It comes with the append plan's step 2, so
  until then a write run at a record's end is applied with the tree's `write` (section
  7 now says so). The append plan then kept it so: only its explicit appends use
  `BTree::append`.
- **The load tool** was built first, on the clients directly (section 13 now says so).
- **The partition client** keeps where it found each primary, and `commit` starts from
  that cached location. Nothing here depends on it: `resume` from any set of the pool
  finds the primary again through the lookup service, as section 5 assumes.
  `PendingCommit` already holds the partition's name, so `PendingCommit::partition` is
  an accessor only. `pause` exists, private.
- **The block client writes through `write_many`** in windows of `max_in_flight`
  bytes, and waits out `NoServers` within its budget. The transaction's tree uses it
  as it is.
- **One `Registry` in `LocalConfig` serves every partition server**: it is `Clone`,
  and its factories are shared.
- **`CountServers` and `ServerCount` are two messages**, so the wire tests' count of
  variants goes from 67 to 69.

Step 1, the tree additions, is built:

- **`BTree::into_store`** is public, and documented as dropping the working tree and
  any pending change.
- **`TreeCaps::DEFAULT`** is 4,096-byte leaves, 102 entries a branch and a root of 136
  (`2 * MIN`). The test `the_default_caps_are_the_default_tree_shape` checks that
  `tree_config` and `caps_of` map it to `BTreeConfig::default()` and back. The load
  tool's `commits` uses it in place of `caps_of(&BTreeConfig::default())`.
- **`next_key_after` takes an `Option<RecordKey>`**, where section 9 has a key:
  `None` asks for the lowest key of all, so the first step of `keys` needs no call of
  its own. It returns `Result<Option<RecordKey>, BTreeError>`. There is also
  `next_key_after_at(snapshot, after)`, as the tree's other reads have an `_at` form,
  for a stored version. The walk (`locate::next_key`) goes into the first entry whose
  key is above `after` at each level. A child under such an entry that holds no key
  above `after` is reported `Corrupt`.
- **Tests:** `assert_matches` and `assert_snapshot_matches` now also walk every key
  from the start and check the next key after each key, so every model run and every
  targeted case that uses them checks the walk, on the working tree and on each
  version. `next_key_walks` covers a record that spans two bottom branches, pending
  removals, a record of one hole, an older version, the empty tree, and counts the
  walk's reads (the root and one bottom branch) with nothing kept in memory.

Step 2, the system and transactions, is built (`src/magoi.rs`, `src/magoi/`). Its two
parts were built one after the other and the checks run once, at the end of the step,
not after each part. Where it departs from the plan or fills in what it leaves open:

- **Settings.** The clients' settings are one `Settings` struct, the same for every
  way in: `block_client` (a `ClientConfig`, whose `cache_budget` is the plan's
  `cache_budget`), `partition_client`, `tree_memory_budget`, `write_buffer`,
  `max_idle_sets`, `max_attempts`, `retry_backoff` and `max_backoff`, with the agreed
  defaults. `Magoi::settings` returns them.
- **`LocalConfig`** holds each service's whole config rather than a few fields:
  `lookup` (with the two replication counts), `block_server`, `partition_server`,
  plus `block_servers`, `partition_servers`, `registry`, `settings`, `start_timeout`
  and `tick` (10 ms). The sync settings are those configs' own (`sync_journal`,
  `sync_writes`, `sync_log`), on by default, so a test turns them off there, with
  quicker heartbeats.
- **Addresses** are fixed, because the lookup journal and the partition logs keep
  them: the lookup service at 0, block server `i` at `1 + i`, partition server `i` at
  `2^16 + i`, clients from `2^24` to below `2^32`, where `LocalHost`'s workers start.
  Directories are `lookup`, `block-<i>` and `partition-<i>`. `LocalConnector` never
  gives an address out twice, and panics once all of them are used. The config check
  refuses counts that would overlap the ranges, a zero tick, and a `LookupConfig` that
  fails its own `validate`, besides too few servers for the replication counts.
- **The lock** is the file `magoi.lock` in `dir`, held with `File::try_lock`. One that
  is held fails `ErrorKind::ResourceBusy`, in this process too. Every failure of
  `Magoi::local` is an `Error::Io`, as agreed: `InvalidInput` for a config,
  `ResourceBusy` for the lock, `TimedOut` for servers that do not register.
- **Stopping.** The services are held by one value that the last handle drops last,
  after the idle sets have released their addresses: it closes each service's address
  and waits for its thread, partition servers first and the lookup service last, then
  drops the lock. A start that fails part way stops what it had started the same way.
- **Workers are told to stop, not waited for.** A block server's disk worker and a
  partition server's merge workers are stopped by closing their endpoints when their
  service is dropped (`WorkerHost::stop` does not wait), so one in the middle of a job
  may still run for a moment after `Magoi::local`'s system has stopped and released
  its lock. A restart in the same process straight away could then meet a temporary
  file that an old disk worker is still writing.
- **The pool.** A set's block client is moved into the transaction's tree and back out
  with `into_store`. Every way out of a call gives the set back (a guard, `Lease`, and
  `Tx`'s `Drop`), an error from `begin` or the closure and a panic included.
- **After a commit in doubt** the partition client is replaced, as agreed, and also
  after a `resume` that is still in doubt, so the rule is the same for both.
- **The wait between attempts** is uniform from zero to the bound, the bound being
  `retry_backoff` doubled for each attempt after the first, up to `max_backoff`. The
  generator is splitmix64, seeded with the set's first partition-client address and
  kept in the set, so successive calls go on with the sequence.
- **Reads of system keys** (`len`, `get`) are allowed; only edits refuse them.
- **A key is noted before its edit is applied**, as the plan says, so a key whose edit
  then fails (an out-of-bounds `delete`, say) is still in the write set. That can only
  make a commit conflict more often, never less.
- **Small additions:** `Partition::head`, `name`, `kind` and `caps`; `Tx::partition`;
  `From<Error> for io::Error` (an `Error::Io` gives back its own error), for the
  record handles.
- **A new partition's head is at index 1**, the no-op entry of its first epoch, on the
  empty tree, and each restart adds another no-op entry. The tests had assumed
  `Head::EMPTY` at first.
- **Around the module:** `PartitionClient::pause` is public and
  `PendingCommit::partition` exists. For the tests, `SimNetwork::close` closes a client
  address, `test_support::SimConnector` gives out addresses from `2^20` on a
  `SimCluster`'s network, and `SimCluster::magoi` makes a handle over it. The
  simulator's baseline tests pass unchanged.
- **For the tests**, `SimConnector` records the addresses it releases
  (`SimCluster::released`), so the pool's bound and the replacement after a commit in
  doubt are checked by the addresses closed, not only by the idle sets.
- **Tests** (`src/magoi/tests.rs`, `tests/local.rs`; the lookup's is in
  `lookup/tests.rs`): `CountServers` counting live servers of each kind; the
  thread-safety bounds; the `io::Error` conversion; partitions created and found; the
  by-offset edits against a model in a `records` partition and a `HeadOnly` one, with
  dropped transactions; two transactions on one base, merged or rejected as the type
  says; `transact` retrying a conflict, its waits on the network's clock within their
  doubling bounds, and giving up after `max_attempts`; an error from the closure;
  the three in-doubt cases (added, then rejected and run again, still in doubt and
  then resumed by hand once the servers are back), with the set's new partition
  client and same block client; `resume` refusing another partition's commit; system
  keys; `put_system` for a type made for the test; the write set; a transaction that
  changed nothing sending no frame; the pool's bound; and on `LocalNetwork` four
  threads transacting on records of their own, a restart from the same directory, and
  a directory in use and too few servers refused.

Step 3, the record handles, is built (`src/magoi/record.rs`). What it fills in:

- **Both handles** have `key`, `len` and `is_empty`, and `Debug`. `RecordMut::len`
  counts the gathered bytes.
- **The write buffer.** A run is applied as one `replace` of the bytes it overwrites,
  or as a `write` when it starts at the record's end (section 7). Since the append
  plan, `RecordMut::append` gathers its bytes as a run of its own, applied as one
  `BTree::append`. A write at least as large as the buffer is applied as it is,
  without being copied, so `write_buffer` 0 applies every write as it comes.
- **Holes for writes past the end** are opened when a run starts there, with a
  `shift` at the record's end, so the run itself always starts within the record.
- **Edits by method.** `insert` and `insert_zeros` move the position past what they
  add, as a write does; `delete` and `truncate` leave it. Past the end, `insert` and
  `insert_zeros` open a hole to the position first. `delete` of bytes not all in the
  record fails `OutOfBounds`, as the tree's edits do. `truncate` beyond the length
  extends the record with a hole, as a file's `set_len` does.
- **System keys.** `record_mut` refuses one when it opens (`Error::SystemKey`);
  `record` reads one.
- **The write set.** A handle notes its key before its first applied edit, not when
  it opens, so a handle that only reads and seeks notes nothing.
- **A failed apply** drops the gathered bytes and reads the record's length again,
  since an edit applied in pieces may have left some of them (since the review below,
  every failed edit of a handle does, and the position goes back). `finish` reports the
  failure and leaves nothing for `Drop` to apply; `Drop` keeps the transaction's first
  stored error.
- **Seeks before the start** (and past `u64::MAX`) fail `InvalidInput` and leave the
  position as it was.
- **A bug the model test found**, fixed before the step ended: `RecordMut::len`
  counted where the last run had started even once it was applied, so a `truncate`
  after a run reported the old length.
- **Tests** (`src/magoi/tests/handles.rs`): `Read`, `Write` and `Seek` with every
  edit by method against a model of a file, with write buffers of 0, 5 and 64 bytes;
  `BufReader`, `BufWriter`, `read_to_end` and `io::copy` both ways; runs applied in
  order with edits by method and before reads; a seek between two writes that
  continue each other keeping one run, an empty write past the end doing nothing and
  a write there opening a hole; seeks before the start and reads past the end; a
  record cut to nothing being gone; a handle that only reads noting nothing; and a
  failure left by a dropped handle and one reported by `finish`. For those two the
  record is written through another set, held meanwhile, with neighbour reads off;
  the handle opens before the block servers stop (opening reads branches); and the
  servers start again before the commit, so that the error the commit returns can
  only be the handle's.

Step 4, views and keys, is built (`src/magoi/view.rs`):

- **`View`** has `head` (the entry it reads), `partition`, `len`, `get`, `record` and
  `keys`, and holds a client set while it lives. `view_at` of an index the log does
  not have fails `PartitionError::NotFound`, as `PartitionClient::entry` does.
- **`Keys`** is the iterator of `Tx::keys` and `View::keys`, over
  `BTree::next_key_after`. It ends at the first system key, since those are the
  highest of all, and after the first error, and is a `FusedIterator`. A start of
  `Included(0)` asks for the lowest key, and one of `Excluded(u128::MAX)` yields
  nothing. A transaction's keys include its pending changes.
- **Tests** (`src/magoi/tests/views.rs`): a view that does not change while later
  commits land; `view_at` for each of several versions, through a `BufReader` and
  its keys, and past the end of the log; keys in every combination of bounds at the
  edges (0, the last key below the system keys, `u128::MAX` and random ones) against
  the expected keys, in a `records` partition, whose write set is present and not
  yielded, and a `HeadOnly` one, and a transaction's keys with pending changes; the
  iterator ending after an error, on a set that has read nothing once the block
  servers stop; and views taking and giving back sets.

Steps 1 to 4 end with 358 tests passing, and clippy and fmt clean. `AGENTS.md` has a
short section on the module now; the tidy-up after step 5 brings it up to date.

After a review of steps 1 to 4 (by an agent, on 18 November 2026), these were fixed,
each with a test that fails without its fix where it is a code change. 363 tests pass.

- **A failed edit by a handle left its length wrong.** An insert larger than a quarter
  of the tree's budget is applied in pieces, and the pieces before a failed one stay,
  but `RecordMut::insert` returned without reading the length again, so reads, seeks
  from the end and a later `delete` (which could underflow) went wrong. Now every
  failed edit of a handle reads the length again; if that fails too, the handle marks
  it stale and its next operation reads it first
  (`a_failed_insert_in_pieces_leaves_the_length_the_tree_has`,
  `a_length_that_cannot_be_read_again_is_read_at_the_next_operation`).
- **A dropped run left the position past it.** When a gathered run fails to apply, a
  position at its end now goes back to where it started, so a write there again does
  not open a hole over the lost bytes
  (`a_dropped_run_takes_the_position_back_to_its_start`). A position the caller moved
  elsewhere stays.
- **`edits_by_offset_against_a_model` held only for its seed.** It took a transaction
  whose edits cancel out (a `put` then a `remove` of a missing record) to send
  nothing, but such a transaction has changes pending and adds an entry, as section 6
  says. The test now tracks whether an edit changed the tree, and runs seeds 7 and 13,
  where 13 failed before.
- **Failure paths now tested:** each edit by method failing on a leaf no server can
  give (`failed_edits_by_method_leave_the_handle_as_it_was`); `Magoi::local` timing
  out and failing part way, each stopping what it started and freeing the directory
  (`a_start_that_fails_stops_what_it_started_and_frees_the_directory`); and the
  partition client replaced after a `resume` that is still in doubt, checked by the
  addresses released.
- **The doc of `Head::EMPTY`** said a new partition's head is index 0; it is the
  first epoch's no-op entry, at index 1.

The review found no departure from a decided or agreed point.

### After the append plan

The append plan (`docs/append-plan.md`, built on 19 November 2026) added to this API:
`Tx::append`, `RecordMut::append`, `Tx::appender` (an `Appender`, whose `Write`
appends) and `Tx::compact`; a kind for each key of the write set, decided when the key
is noted; and no noting for edits of no bytes, through `Tx` as through a handle.
Writes at a record's end made any other way stay ordinary writes (section 7). The
append plan's Implementation notes give the details and the tests.

### Step 5, faster walks

Built on 19 November 2026: the combined bounds walk, the read cursor and hole-aware
seeking. Checked against the code first: section 9 has no point marked decided or
agreed, and nothing here changes one elsewhere.

- **The combined bounds walk** (`locate::record_bounds`, with `record_split`). At each
  level it takes the first entry whose highest key is at least the record's and the
  first whose highest key is above it. While they are the same entry, one child holds
  both ends and the walk goes down one way; where they differ, the start is under the
  first and the end under the second, or at the node's end, and only below that are
  both taken. A record under one bottom branch costs one walk, so `record_len` is one
  walk and `read` two, from two and three.
- **`record_bounds_keeping` takes the same walk**, keeping what it reads. That saves
  CPU only: the old second walk read nothing that the first had not kept. Its end half
  is `end_keeping`, the walk `record_end_keeping` takes from the root, so the append's
  walk follows it as section 9 asks; what was `bytes_before_keeping` is now only the
  start half, `start_keeping`.
- **The cursor borrows nothing**, where section 9 has one that borrows the tree for
  `Record` and one holding owned copies for `RecordMut`. Copies were the problem: a
  branch in memory owns its children, and a dirty leaf has no block to point at. So
  `Cursor` (`btree/cursor.rs`, public as `btree::Cursor`, made by `BTree::cursor` and
  `BTree::cursor_at`) takes the tree in every call, and between calls keeps only what
  it read from the store: the stored branches on its path and the last stored leaf. A
  branch of the working tree in memory is found again from the root by the entry
  indices on the path; a branch read from the store has only stored children, so a
  path is branches in memory from the root, then stored ones. `Record` and `RecordMut`
  use the same cursor.
- **`RecordMut` keeps its cursor across edits**, rather than dropping it. A cursor on
  the working tree notes the tree's state, a number from a global counter that the
  tree takes again in every call that may change the working tree (loading nodes
  included: every edit, `append`, `flush`, `discard` and `reopen`). Its first call after
  a change finds its place again from the root, taking the stored branches it holds
  instead of reading them, since blocks never change. `RecordMut::read` checks in debug
  builds that the cursor's length is the handle's.
- **Finding its place** is one walk as the bounds walk takes. It keeps the way to the
  record's first byte as the path, and the stored branches on the way to the end as
  spares (at most 8, found again by block), so a scan reaches the end without reading
  them again. Making a cursor costs what `record_len` does, so `record` and
  `record_mut` cost what they did.
- **Moves.** A read at an offset climbs until a branch on the path covers it, moves
  along that branch, and goes down. Branches it climbs out of are dropped, so a scan
  holds one branch a level. A read fills the buffer across entries, holes reading as
  zeros. If the store fails after some bytes, it returns those, as `io::Read` asks, and
  the failure comes again at the next call; the path stays a path from the root, which
  the next call goes on from.
- **What finding its place again costs.** It walks to the record's start, so a stored
  branch the cursor left meanwhile is read again. In a `RecordMut` an edit's own walks
  keep the record's start, its end and the edited place in memory, so a read after an
  edit close by reads nothing new.
- **Hole-aware seeking:** `Cursor::next_data` and `next_hole`, and `seek_data` and
  `seek_hole` on `Record` and `RecordMut`, which move the position. Each takes an
  offset, as `lseek` does, and returns `Option<u64>`: `None`, the position left as it
  was, where `lseek` fails with `ENXIO` (no data at or after the offset, or an offset
  at or past the end). The record's end counts as a hole. A search steps through the
  record's bottom-level entries from the offset and reads no leaf; neighbouring holes
  in different bottom branches are one hole to it. `RecordMut`'s two apply the gathered
  bytes first, as a read does: the one exception to "a seek only moves the position".
  The answers follow how the bytes are stored, so a short hole that the commit's flush
  stores as zeros is a hole before the commit and data after it.
- **Item 4 of section 9**, the next-key walk, was built in step 1.
- **Left as they were:** `BTree::read` keeps its two walks (the bounds, then the range),
  and `Tx::get` and `View::get` read the length first, three walks in all. Reading
  through a cursor would take them to about one.
- **Tests.** `btree/tests/cursor.rs`: a scan in small pieces reads each branch and leaf
  once, exactly the record's blocks when the ways to its ends part at the root, and in
  a four-level tree each record's blocks with at most three branches more (the walk to
  the end going down the first branches of the subtree after the record); a move
  climbs only as high as it must, with each step's reads counted; a cursor finds its
  place again after an edit elsewhere reading nothing, and after edits that move and
  change its record, a flush, a discard and a reopen, while a cursor on a flushed
  version keeps reading it; pending changes and holes in memory; a read failing at
  every point leaves the cursor usable; missing records (below, between and above the
  others, and in an empty tree); and holes found from every offset, both ways, without
  a leaf read. `assert_matches` and `assert_snapshot_matches` also read every record
  through a cursor, in pieces forward, back and whole, and check `next_data` and
  `next_hole` at the edges of its entries against the bottom-level entries
  (`record_spans`), so the model tests and every targeted test that uses them check the
  cursor, on the working tree and on each version. They draw nothing from the model
  test's generator, so its calls are the same; but `compact` reads through `read`, which
  now takes fewer store reads, so the model test's injected failures can land at other
  points, and on the cluster run the cursor checks add reads through the block client.
  `record_len_and_read_walk_once_to_the_bounds` counts the reads of `record_len` and
  `read` on a cold tree: one walk to the bounds, parting where the ways to the ends
  part. `magoi/tests/handles.rs`: `seek_data` and `seek_hole` on a `RecordMut` against
  a model of which bytes are holes, with write buffers of 0 and 64, and on a committed
  record through a view and a transaction. 419 unit tests and 3 doc tests pass; clippy
  and fmt are clean, with one `#[allow(clippy::vec_box)]` on the cursor's spares, which
  move to and from the path as boxes.
- **A check** in the cursor's move that the entry it reaches holds the position. Without
  it, a mistake in the climb made a search step round for ever rather than fail
  (mutation 4 below). It was a debug assertion; since the review below, it fails
  `Corrupt` in every build, as a stored branch with keys out of order could also reach
  it.
- **Mutation checks**, each run against the B-tree tests and the handle tests, the
  source restored after each:
  1. `record_split` taking the first entry above the key for the first at it: 98 B-tree
     and 16 handle tests fail.
  2. The read-only walk's end half going down the start's child: 55 and 7 fail.
  3. The keeping walk's end half taking the start walk: 51 and 3 fail.
  4. The cursor climbing one level short: before the debug assertion, tests went round
     for ever and were stopped by hand (two handle tests had failed); with it, 68
     B-tree tests fail.
  5. No new state in `splice` alone: nothing fails, as `edit_bounds` and `append` take
     one before every splice. With none in `splice`, `edit_bounds` or `append`:
     `a_cursor_finds_its_place_again_after_an_edit` and 4 handle tests fail, reading
     wrong bytes or lengths. The model tests make a new cursor at each check, so they
     cannot see this one.
  6. The walk to the end keeping no spares: 3 cursor tests fail, on their read counts.
  7. A hole search running past the record's end: 1 B-tree and 2 handle tests fail.
  8. The read-only walk giving an empty record when one child holds both ends: 52 B-tree
     tests fail.
  9. A move that cannot go back along a branch: 71 B-tree tests fail.
  10. The read-only bounds in two walks, as before this step:
      `record_len_and_read_walk_once_to_the_bounds` fails, and only it, since the old
      walks gave the same answers.
- **The checks cost time:** the cursor checks take the B-tree model tests from about 1
  to 3.5 seconds each on their own, and `model_on_a_cluster` from 7 to 12; the whole
  suite runs in about 15 seconds on the development PC, from 11. To keep it there, the
  cursor checks read a record in at most a dozen or so pieces, check each key once, and
  search from the edges of the first few holes' entries and of the last entries only.

### After a review of steps 5 and 6

An agent reviewed the working tree on 19 November 2026, running its own checks in a
copy: the one-walk bounds against the old two walks for every key of every model run,
cursors kept through whole model runs, holes of 2^62 bytes, and reads through handles
after failed edits. It found no bug. It found test gaps, which are now closed:

- **Nothing needed the new state that `flush` and `reopen` take.** Removing either
  passed every test, and mutation 5 above had shown the same for `splice`. A flush
  reorganises branches in memory, and a cursor made on an empty tree has no path for
  `found_again` to compare, so both are needed. The B-tree model test now keeps a
  cursor on each record for its whole run and checks it after every step (its read
  from the middle on and up to the middle, its length, and both searches from its start
  and middle), and `a_cursor_made_on_an_empty_tree_sees_a_root_reopened_under_it`
  covers `reopen`. Removing the state in `flush` now fails 4 model tests; in `reopen`,
  the new test and 4 model tests. The state taken in `splice`, `edit_bounds`, `append`
  or `drop_clean_nodes`, each removed alone, still fails nothing: every edit takes one
  in `edit_bounds` or `append` and again in `splice`, and a node loaded or dropped
  without a new state changes no content, which `found_again` notices as a branch in
  memory where the path held a stored one, or the other way round.
- **The partial read on failure was not tested.** Removing it passed every test;
  `a_read_that_fails_part_way_returns_what_it_read` now fails without it.
- **No handle test read after a failed edit.** The tests of failed edits by method, of
  an insert in pieces, of a length read again and of a dropped run now read the record
  back through the handle once the servers are back, and the first also searches it,
  so the cursor after a failed edit, and the length check in `RecordMut::read`, run.
- **No test counted the reads after a nearby edit.**
  `a_read_beside_an_edit_reads_nothing_new` does.
- **The check in the cursor's move was a debug assertion**, so in a release build a
  stored branch with keys out of order could make a search loop for ever. It now fails
  `Corrupt`. Mutation 4 (the climb one level short) now fails 76 tests with it, and no
  test hangs.
- **Docs:** the B-tree plan's "three walks" (section 4) and "two more walks"
  (assumption 20) now point to its note 16; `locate.rs`'s module doc no longer says
  every walk keeps nothing; `cursor.rs`'s says it also keeps spares; and
  `RecordMut::seek_data` and `seek_hole` say that a failed apply of the gathered bytes
  takes the position back to their start, as any failed apply does.

It could not make `partition_tests::on_local_threads` fail, in 25 runs of the suite
with this work and 25 without it run alongside, and 40 runs of the test alone.

With the fixes, 422 unit tests and 3 doc tests pass, clippy and fmt are clean, and the
suite takes about 16 seconds on the development PC.

### Step 6, the tidy-up

Done on 19 November 2026. `AGENTS.md`'s Architecture section describes the module as
it now is, the cursor (`btree/cursor.rs`), the one-walk bounds, the handles' searches
for holes and the tests, and lists the throughput plan's step 5 as the one plan step
left. Notes in the other plans: the B-tree plan's section 3 and its note 16 (the start
and end walks are one walk, and the cursor), the append plan's closing note
(`record_end_keeping` and the bounds walk now share their end half), and the throughput
plan's section 12 (the cursor exists, without read-ahead).
