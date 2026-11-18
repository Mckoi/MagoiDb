# Client API: implementation plan

This is a plan for a friendlier way for applications to use a database. Today a client
wires up a `PartitionClient`, a `ClusterBlockStore` and a `BTree` by hand, writes the
write set itself, and loops on rejected commits (the `on_local_threads` test shows how).
This plan puts those behind a small API: a system handle, partitions, transactions and
record handles that read, write and seek.

Decisions that came from you are marked **(decided)**. Points you accepted when I
proposed them are marked **(agreed)**. Everything else is my choice, and the ones worth
your attention are listed in [Assumptions to confirm](#assumptions-to-confirm).

**Status:** proposed. Nothing is built.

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
  `LocalNetwork`, wired the way `on_local_threads` wires it today:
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
endpoint.

- `begin` takes a set from the pool, or makes one if the pool is empty. The set returns
  to the pool when the transaction or view ends.
- **Their caches stay warm** across transactions, and a new transaction doesn't
  register a new client id.
- The store goes into the transaction's `BTree`, and comes back out with a public
  `BTree::into_store`. Today that function is test-only.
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
  no write set for other types. The append plan adds a second kind of entry to the
  write set.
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
  rejection is returned.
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

**Writes at the end are cheap.** A write run that starts at the record's length is
applied with `BTree::append`, so `seek(SeekFrom::End(0))` followed by `write_all` reads
no leaf. It is still an ordinary change in the write set, and conflicts with another
client's change to the record. Only the explicit `append` calls that the append plan
adds merge with other clients' appends (its section 6). Until that plan is built, a
write at the end is an ordinary write.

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

The append plan adds a walk to a record's end alone, for appends.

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
6. **Tidy-up.** Update the Architecture section of `CLAUDE.md`.

The service throughput plan's load tool (its step 1) can be written with this API if
step 2 here comes first.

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
- **1 to 5, 7 and 8** are still open.
